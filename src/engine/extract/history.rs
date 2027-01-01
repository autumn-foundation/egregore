//! Writes the commits of a repository, one after the other.
//!
//! The commits are those along the first parents of `HEAD`, as the code feed
//! reads them: what a merge brought in is one step. A commit is a node, and
//! what it changed is true from its time.

use std::collections::BTreeSet;
use std::path::Path;

use crate::engine::store::pack::{MergedCommit, pack_merged};
use crate::engine::store::{
    Found, NodeLabel, NodeRef, Properties, Receipt, Store, ValidTime, Value,
};
use crate::extract::language_of;
use crate::manifest_deps::{scan_dependency_records, scan_manifest_package_facts};
use crate::redaction::redact_secret_spans;
use crate::scan_scope;

use crate::engine::extract::error::ExtractError;
use crate::engine::extract::git::{self, Commit, Contents, Listing, Manifests};
use crate::engine::extract::write::{self, LastWrite};
use crate::engine::extract::{Extractor, Report, Repository, Snapshot, key};

/// What a replay did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Replayed {
    /// The commits that it wrote. A branch that went back to a commit of the
    /// store writes none, and `last` says what changed.
    pub written: usize,
    /// The commits that it left for the next call, because it had to stop.
    pub left: usize,
    /// What the last write did.
    pub last: Option<Report>,
    /// What all of the writes did together.
    pub receipt: Receipt,
}

/// A commit to write, next to the code.
#[derive(Debug, Clone)]
pub struct Point {
    pub node: NodeRef,
    /// The commit before it, when the store has it.
    pub parent: Option<NodeRef>,
    /// When it was committed.
    pub time: ValidTime,
    /// Its content, without the time from which its code is true.
    pub properties: Properties,
}

impl Repository {
    /// The node of a commit. Two repositories can have the same commit.
    #[must_use]
    pub fn commit(&self, sha: &str) -> NodeRef {
        let key = key::of_parts(NodeLabel::Commit, &[&self.key, sha]);
        NodeRef::new(NodeLabel::Commit, key)
    }
}

/// What a store has of a repository under one of its identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Former {
    /// Whether the commit of its code is in the clone. When not, the code is
    /// that of another repository, or of a line that Git no longer has.
    pub is_here: bool,
    /// How many of the newest commits of `HEAD` the store has of it. `None`
    /// when it has none.
    pub commits: Option<usize>,
    /// Whether its code is that of a commit.
    pub has_head: bool,
    /// The commits that the store has of it and that `HEAD` does not come from,
    /// such as those of another branch. Only the store can have their code.
    pub elsewhere: Vec<String>,
    /// Whether its last write came to its end.
    pub is_whole: bool,
}

/// Looks for `repository` in the store, next to the clone in `root`. `None` when
/// the store does not have it.
///
/// # Errors
///
/// When Git or the store refuses.
pub fn former(
    store: &Store,
    repository: &Repository,
    root: &Path,
) -> Result<Option<Former>, ExtractError> {
    let Some(last) = write::last_write(store, repository)? else {
        return Ok(None);
    };
    let Some(head) = last.head else {
        return Ok(Some(Former {
            is_here: true,
            commits: None,
            has_head: false,
            elsewhere: Vec::new(),
            is_whole: last.whole,
        }));
    };
    let mut former = Former {
        is_here: git::has(root, &head),
        commits: None,
        has_head: true,
        elsewhere: Vec::new(),
        is_whole: last.whole,
    };
    if former.is_here {
        let line = git::commits(root, None)?;
        for (position, commit) in line.iter().enumerate() {
            let node = repository.commit(&commit.sha);
            if store.get(&node)?.and_then(Found::live).is_some() {
                former.commits = Some(line.len() - position);
                break;
            }
        }
        // A store without the history has the code of one commit, and no node.
        let mut stored = BTreeSet::from([head]);
        let own = Value::from(repository.key.as_str());
        for commit in store.with(NodeLabel::Commit, "repo", &own)? {
            let commit = store.get(&commit)?.and_then(Found::live);
            let sha = commit.and_then(|mut commit| commit.properties.remove("sha"));
            if let Some(Value::Text(sha)) = sha {
                stored.insert(sha);
            }
        }
        for commit in &line {
            stored.remove(&commit.sha);
        }
        former.elsewhere.extend(stored);
    }
    Ok(Some(former))
}

impl Extractor<'_> {
    /// Writes the commits of the Git repository in `root` that the store does
    /// not have, the oldest first. `newest` limits how far back a first call
    /// goes. A later call starts after the last commit that the store has, also
    /// when that is further back. `go_on` runs after each commit, with the number of those left. A
    /// call that it stops has written whole commits, and the next call goes on
    /// after them.
    ///
    /// A store that was scanned before it knew any commit takes only the
    /// newest one, because a write is never true before an earlier write.
    ///
    /// # Errors
    ///
    /// When Git or the store refuses.
    pub fn replay(
        &mut self,
        root: &Path,
        newest: Option<usize>,
        mut go_on: impl FnMut(usize) -> bool,
    ) -> Result<Replayed, ExtractError> {
        let mut commits = git::commits(root, newest)?;
        let mut start = self.first_unknown(&commits)?;
        let last_write = write::last_write(self.store, &self.repository)?;
        if let Some(last_write) = last_write.as_ref().filter(|_| start == 0) {
            // The last commit of the store can be older than the window.
            if newest.is_some() {
                commits = git::commits(root, None)?;
                start = self.first_unknown(&commits)?;
            }
            if start == 0 {
                // The first commit can have stopped half way, and then the
                // store has its code and not its node.
                let stopped = last_write.head.as_ref().filter(|_| !last_write.whole);
                start = stopped
                    .and_then(|head| commits.iter().position(|commit| commit.sha == *head))
                    .unwrap_or_else(|| commits.len().saturating_sub(1));
            }
        }
        if let Some(head) = commits.last().filter(|_| start == commits.len()) {
            let same = |last: &LastWrite| {
                last.whole && last.clean && last.head.as_ref() == Some(&head.sha)
            };
            let last = if last_write.as_ref().is_some_and(same) {
                None
            } else {
                // The branch went back to a commit that the store has. Its node
                // stays as it is, because its time is the first time.
                Some(self.write_tree_of(root, head)?)
            };
            return Ok(Replayed {
                receipt: last.map(|last| last.receipt).unwrap_or_default(),
                last,
                ..Replayed::default()
            });
        }
        let commits = commits.split_off(start);
        let mut replayed = Replayed {
            left: commits.len(),
            ..Replayed::default()
        };
        let Some(first) = commits.first() else {
            return Ok(replayed);
        };
        let mut before = match first.parent() {
            Some(parent) if git::has(root, parent) => git::listing(root, parent)?,
            _ => Listing::new(),
        };
        let mut tree = CommittedTree::open(root)?;
        self.correct(root, &mut tree)?;
        for commit in &commits {
            let files = git::listing(root, &commit.sha)?;
            let snapshot = tree.read(self, &commit.sha, &files)?;
            let merged = git::merged(root, commit)?;
            let point = self.point(commit, merged, &before, &files)?;
            let report = self.write_commit(&snapshot, point)?;
            before = files;
            replayed.written += 1;
            replayed.left -= 1;
            replayed.receipt.nodes.add(report.receipt.nodes);
            replayed.receipt.edges.add(report.receipt.edges);
            replayed.last = Some(report);
            if replayed.left > 0 && !go_on(replayed.left) {
                break;
            }
        }
        Ok(replayed)
    }

    /// Reads the commit of the last write again, when this extractor has read
    /// nothing yet. It can be a newer one than the one that wrote. Then what it
    /// says otherwise is a correction, and no change of the next commit.
    fn correct(&mut self, root: &Path, tree: &mut CommittedTree) -> Result<(), ExtractError> {
        if !self.parsed.is_empty() || !self.unread.is_empty() {
            return Ok(());
        }
        let last = write::last_write(self.store, &self.repository)?;
        let last = last.filter(|last| last.clean && last.whole);
        let Some(head) = last.and_then(|last| last.head) else {
            return Ok(());
        };
        if git::has(root, &head) {
            let files = git::listing(root, &head)?;
            let snapshot = tree.read(self, &head, &files)?;
            // A correction has its own time.
            self.write(&snapshot, ValidTime::now())?;
        }
        Ok(())
    }

    /// The position after the newest commit that the store has. After a push
    /// that replaced commits, that is the last one before them.
    fn first_unknown(&self, commits: &[Commit]) -> Result<usize, ExtractError> {
        for (position, commit) in commits.iter().enumerate().rev() {
            if self.has_commit(&commit.sha)? {
                return Ok(position + 1);
            }
        }
        Ok(0)
    }

    fn write_tree_of(&mut self, root: &Path, commit: &Commit) -> Result<Report, ExtractError> {
        let files = git::listing(root, &commit.sha)?;
        let mut tree = CommittedTree::open(root)?;
        self.correct(root, &mut tree)?;
        let snapshot = tree.read(self, &commit.sha, &files)?;
        self.write(&snapshot, ValidTime::from_seconds(commit.time))
    }

    fn point(
        &self,
        commit: &Commit,
        merged: Vec<(Commit, String)>,
        before: &Listing,
        files: &Listing,
    ) -> Result<Point, ExtractError> {
        let clean = |text: &str| Value::from(redact_secret_spans(text).0);
        let mut properties = Properties::from([
            ("sha", Value::from(commit.sha.as_str())),
            ("repo", Value::from(self.repository.key.as_str())),
            ("author", clean(&commit.author)),
            ("email", clean(&commit.email)),
            ("summary", clean(&commit.subject)),
            ("parents", Value::from(commit.parents.join(" "))),
            (
                "authored",
                Value::from(ValidTime::from_seconds(commit.authored).micros()),
            ),
        ]);
        if !merged.is_empty() {
            let clean = |text: &str| redact_secret_spans(text).0;
            let merged = merged.into_iter().map(|(commit, changed)| MergedCommit {
                author: clean(&commit.author),
                email: clean(&commit.email),
                summary: clean(&commit.subject),
                sha: commit.sha,
                parents: commit.parents,
                committed: commit.time,
                authored: commit.authored,
                changed,
            });
            let merged: Vec<MergedCommit> = merged.collect();
            properties.insert(
                "merged",
                Value::from(pack_merged(&merged).map_err(ExtractError::Merged)?),
            );
        }
        let changed = changed(before, files);
        if !changed.is_empty() {
            properties.insert("changed", Value::from(changed));
        }
        let parent = commit.parent().map(|p| self.repository.commit(p));
        let parent = match parent {
            Some(parent) => self.store.get(&parent)?.map(|_| parent),
            None => None,
        };
        Ok(Point {
            node: self.repository.commit(&commit.sha),
            parent,
            time: ValidTime::from_seconds(commit.time),
            properties,
        })
    }
}

/// `A path`, `M path` or `D path` for each file that differs, a line each. A
/// path with a line feed in it is left out.
fn changed(before: &Listing, after: &Listing) -> String {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut lines = Vec::new();
    for path in paths {
        let how = match (before.get(path), after.get(path)) {
            (None, Some(_)) => 'A',
            (Some(_), None) => 'D',
            (Some(old), Some(new)) if old != new => 'M',
            _ => continue,
        };
        if !path.contains(['\n', '\r']) {
            lines.push(format!("{how} {path}"));
        }
    }
    lines.join("\n")
}

/// Whether `eg scan` would look at this file in a checkout.
fn in_scope(path: &str) -> bool {
    if path.split('/').any(|part| part == "target") {
        return false;
    }
    let admitted = scan_scope::current().admits(path);
    if !admitted {
        scan_scope::record_exclusion();
    }
    admitted
}

/// The files of the last commit that was read.
struct CommittedTree {
    contents: Contents,
    manifests: Manifests,
    /// The files that the extractor and `manifests` have.
    read: Listing,
    /// What the manifests of the last commit say.
    snapshot: Snapshot,
}

impl CommittedTree {
    fn open(root: &Path) -> Result<Self, ExtractError> {
        Ok(Self {
            contents: Contents::open(root)?,
            manifests: Manifests::new()?,
            read: Listing::new(),
            snapshot: Snapshot::default(),
        })
    }

    /// Gives the extractor the files that differ from the last commit.
    fn read(
        &mut self,
        extractor: &mut Extractor<'_>,
        sha: &str,
        files: &Listing,
    ) -> Result<Snapshot, ExtractError> {
        if self.read.is_empty() {
            // An extractor that was used before knows files of another tree.
            let known = extractor.parsed.keys().chain(extractor.unread.keys());
            let gone: Vec<String> = known
                .filter(|path| !files.contains_key(*path) || !in_scope(path))
                .cloned()
                .collect();
            for path in gone {
                extractor.forget(&path);
            }
        }
        let mut manifests_differ = false;
        for path in self.read.keys().filter(|path| !files.contains_key(*path)) {
            extractor.forget(path);
            if Manifests::takes(path) {
                self.manifests.put(path, None)?;
                manifests_differ = true;
            }
        }
        for (path, object) in files {
            let is_manifest = Manifests::takes(path);
            let wanted = is_manifest || language_of(path).is_some();
            if !wanted || self.read.get(path) == Some(object) || !in_scope(path) {
                continue;
            }
            let content = self.contents.read(object)?;
            if is_manifest {
                self.manifests.put(path, content.as_deref())?;
                manifests_differ = true;
            } else {
                extractor.read(path, content.as_deref())?;
            }
        }
        if manifests_differ {
            let root = self.manifests.root();
            self.snapshot.manifests = scan_manifest_package_facts(root)?;
            self.snapshot.dependencies = scan_dependency_records(root, &extractor.repository.id)?;
        }
        self.read.clone_from(files);
        Ok(Snapshot {
            commit: Some(sha.to_owned()),
            dirty: false,
            edited: false,
            manifests: self.snapshot.manifests.clone(),
            dependencies: self.snapshot.dependencies.clone(),
            walk: None,
        })
    }
}

#[cfg(test)]
mod tests;
