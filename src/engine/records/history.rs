//! The commits of a repository and what they changed, as records.
//!
//! `churn`, `coupling`, `hidden-coupling` and `ownership` read these. A commit
//! that a merge brought in is here too: the merge has it packed.

use std::collections::{HashMap, HashSet};

use crate::engine::store::ValidTime;
use crate::engine::store::pack::{MergedCommit, unpack_merged};
use crate::engine::store::read::Entry;
use crate::engine::tools::ToolError;
use crate::engine::tools::time;
use crate::ir::{
    EdgeLabel, GraphRecord, HistoryDeltaPayload, NodeKind, TemporalMetadata, stable_id,
};

use super::Window;
use super::code::{Code, Outcome};

/// The commits whose files an answer needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trees {
    /// That of the code now.
    Head,
    /// Those whose SHA starts with this.
    Sha(String),
    /// The last ones at or before a time.
    Until(ValidTime),
}

impl Trees {
    /// The places of these commits in `commits`.
    fn of(
        &self,
        heads: &HashMap<String, String>,
        commits: &[(String, MergedCommit)],
    ) -> Vec<usize> {
        let is_one = |repository: &str, commit: &MergedCommit| match self {
            Self::Head => heads.get(repository) == Some(&commit.sha),
            Self::Sha(prefix) => commit.sha.starts_with(&prefix.to_lowercase()),
            Self::Until(time) => {
                let last = commits
                    .iter()
                    .filter(|(other, _)| other == repository)
                    .map(|(_, commit)| ValidTime::from_seconds(commit.committed))
                    .filter(|committed| committed <= time)
                    .max();
                last == Some(ValidTime::from_seconds(commit.committed))
            }
        };
        let all = commits.iter().enumerate();
        all.filter(|(_, (repository, commit))| is_one(repository, commit))
            .map(|(place, _)| place)
            .collect()
    }
}

/// Every repository, file and commit, and which commit changed which file. A
/// deleted file is here as it was last, because its commits count. It has the
/// stamp of the last commit that had it, so no reader takes it for code of now.
/// One that `HEAD` still has, because nobody committed the deletion, also has a
/// tombstone.
pub fn changes(code: &Code<'_>, trees: &Trees, window: Window<'_>) -> Outcome<Vec<GraphRecord>> {
    let mut records = Vec::new();
    let mut all_files = Vec::new();
    // The ID of each file, by its repository and path.
    let mut files = HashMap::new();
    let mut heads = HashMap::new();
    for (repository, head) in code.repositories()? {
        heads.extend(head.map(|head| (repository.id().to_owned(), head)));
        records.push(repository);
    }
    let mut gone = Vec::new();
    for (repository, file, deleted) in code.files()? {
        if let GraphRecord::Node {
            id,
            repo_relative_path: Some(path),
            ..
        } = &file
        {
            if let Some(since) = deleted {
                gone.push((repository.clone(), path.clone(), file.clone(), since));
            } else {
                records.push(edge(EdgeLabel::Contains, &repository, id, "contains", None));
            }
            files.insert((repository, path.clone()), id.clone());
        }
        all_files.push(file);
    }
    let mut all = Vec::new();
    for (repository, entry) in code.commits()? {
        for commit in commits(&entry)? {
            all.push((repository.clone(), commit));
        }
    }
    let known: HashSet<(&str, &str)> = all.iter().map(|(r, c)| (&**r, &*c.sha)).collect();
    let is_in = |repository: &str, sha: &str| {
        window.is_none_or(|window| window.contains(&(repository.to_owned(), sha.to_owned())))
    };
    for (repository, commit) in all.iter().filter(|(r, c)| is_in(r, &c.sha)) {
        // The first commit of a store can have a parent that is not there.
        let known =
            |parent: &str| known.contains(&(repository, parent)) && is_in(repository, parent);
        write(repository, commit, known, &files, &mut records);
    }
    let mut written = HashSet::new();
    for place in trees.of(&heads, &all) {
        let (repository, commit) = &all[place];
        if !is_in(repository, &commit.sha) {
            continue;
        }
        let tree = Tree::at(repository, commit, &all);
        let temporal = temporal(commit);
        for ((owner, path), id) in &files {
            if owner == repository && tree.has(path) {
                written.insert((id.clone(), commit.sha.clone()));
                let file = all_files.iter().find(|file| file.id() == id);
                records.extend(file.map(|file| file.clone().with_temporal(temporal.clone())));
            }
        }
    }
    let gone_ids: HashSet<&str> = gone.iter().map(|(_, _, file, _)| file.id()).collect();
    all_files.retain(|file| !gone_ids.contains(file.id()));
    records.extend(all_files);
    let lasts = heads.iter().map(|(repository, head)| {
        let last = Last::of(repository, head, &all);
        (&**repository, last)
    });
    let lasts: HashMap<&str, Last<'_>> = lasts.collect();
    for (repository, path, file, since) in &gone {
        // Without commits, no link names the file.
        let Some(commit) = lasts.get(&**repository).and_then(|last| last.had(path)) else {
            continue;
        };
        let at = temporal(commit);
        let contains = EdgeLabel::Contains;
        records.push(edge(contains, repository, file.id(), "contains", Some(&at)));
        if !written.contains(&(file.id().to_owned(), commit.sha.clone())) {
            records.push(file.clone().with_temporal(at));
        }
        if heads.get(repository) == Some(&commit.sha) {
            records.push(super::tombstone(file.id(), *since));
        }
    }
    Ok(records)
}

/// Every commit, each with its repository and the mark of a commit in a chain.
pub fn every_commit(code: &Code<'_>) -> Outcome<Vec<GraphRecord>> {
    let mut records = Vec::new();
    for (repository, _) in code.repositories()? {
        records.push(repository);
    }
    let files = HashMap::new();
    for (repository, entry) in code.commits()? {
        for mut commit in commits(&entry)? {
            commit.changed = String::new();
            write(&repository, &commit, |_| false, &files, &mut records);
        }
    }
    let mark = |record: GraphRecord| match record {
        GraphRecord::Node {
            kind: NodeKind::Commit,
            ..
        } => record.with_history_delta(HistoryDeltaPayload {
            base_commit: None,
            retired: Vec::new(),
        }),
        _ => record,
    };
    Ok(records.into_iter().map(mark).collect())
}

/// Which files a commit has. The commits before it say it: each one lists what
/// it changed against its first parent.
struct Tree<'c> {
    /// How the last change before it left a file: there or not.
    changed: HashMap<&'c str, bool>,
    /// The files that a later commit brought.
    later: HashSet<&'c str>,
}

impl<'c> Tree<'c> {
    fn at(repository: &str, commit: &'c MergedCommit, all: &'c [(String, MergedCommit)]) -> Self {
        let own = all.iter().filter(|(owner, _)| owner == repository);
        let own: HashMap<&str, &MergedCommit> = own.map(|(_, c)| (&*c.sha, c)).collect();
        let mut changed = HashMap::new();
        let mut before = HashSet::new();
        let mut next = Some(commit);
        while let Some(commit) = next.filter(|commit| before.insert(&*commit.sha)) {
            for (how, path) in commit.changes() {
                changed.entry(path).or_insert(how != "D");
            }
            let parent = commit.parents.first();
            next = parent.and_then(|parent| own.get(&**parent).copied());
        }
        let others = own.values().filter(|commit| !before.contains(&*commit.sha));
        let brought = others.flat_map(|commit| commit.changes());
        let later = brought.filter(|(how, _)| *how == "A").map(|(_, path)| path);
        Self {
            later: later.collect(),
            changed,
        }
    }

    /// Whether a file of the store is in it. A file that no commit before it
    /// changed was there before the first one, unless a later one brought it.
    fn has(&self, path: &str) -> bool {
        let changed = self.changed.get(path).copied();
        changed.unwrap_or_else(|| !self.later.contains(path))
    }
}

/// Which commit had a deleted file last.
struct Last<'c> {
    own: HashMap<&'c str, &'c MergedCommit>,
    head: Option<&'c MergedCommit>,
    /// The last change of each file on the line of `HEAD`.
    on_line: HashMap<&'c str, (&'c str, &'c MergedCommit)>,
    /// The newest other commit that left a file there.
    elsewhere: HashMap<&'c str, &'c MergedCommit>,
}

impl<'c> Last<'c> {
    fn of(repository: &str, head: &str, all: &'c [(String, MergedCommit)]) -> Self {
        let own = all.iter().filter(|(owner, _)| owner == repository);
        let own: HashMap<&str, &MergedCommit> = own.map(|(_, c)| (&*c.sha, c)).collect();
        let head = own.get(head).copied();
        let (mut on_line, mut line) = (HashMap::new(), HashSet::new());
        let mut next = head;
        while let Some(commit) = next.filter(|commit| line.insert(&*commit.sha)) {
            for (how, path) in commit.changes() {
                on_line.entry(path).or_insert((how, commit));
            }
            let parent = commit.parents.first();
            next = parent.and_then(|parent| own.get(&**parent).copied());
        }
        let mut others: Vec<&MergedCommit> = own.values().copied().collect();
        others.retain(|commit| !line.contains(&*commit.sha));
        others.sort_by_key(|commit| (commit.committed, &commit.sha));
        let mut elsewhere = HashMap::new();
        for commit in others {
            let left = commit.changes().filter(|(how, _)| *how != "D");
            elsewhere.extend(left.map(|(_, path)| (path, commit)));
        }
        Self {
            own,
            head,
            on_line,
            elsewhere,
        }
    }

    /// `None` when the store does not have the commit of `HEAD`.
    fn had(&self, path: &str) -> Option<&'c MergedCommit> {
        let on_line = match self.on_line.get(path) {
            Some(("D", commit)) => {
                let parent = commit.parents.first();
                parent.and_then(|parent| self.own.get(&**parent).copied())
            }
            Some(_) => self.head,
            None => None,
        };
        // A file that no commit changed was there before the first one.
        let elsewhere = || self.elsewhere.get(path).copied();
        on_line.or_else(elsewhere).or(self.head)
    }
}

pub fn temporal(commit: &MergedCommit) -> TemporalMetadata {
    let committed = seconds(commit.committed);
    TemporalMetadata {
        git_commit: commit.sha.clone(),
        git_parent_commits: commit.parents.clone(),
        valid_time: committed.clone(),
        author_time: Some(seconds(commit.authored)),
        observed_at: committed,
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

/// What the records of the code at a commit say about it.
pub fn stamp(entry: &Entry) -> TemporalMetadata {
    let micros = |name| entry.stored.integer(name);
    let when = |at: i64| time(ValidTime::from_micros(at)).unwrap_or_default();
    let committed = when(
        micros("committed")
            .or_else(|| micros("time"))
            .unwrap_or_default(),
    );
    let parents = entry.stored.text("parents").unwrap_or_default();
    TemporalMetadata {
        git_commit: entry.stored.text("sha").unwrap_or_default().to_owned(),
        git_parent_commits: parents.split_whitespace().map(str::to_owned).collect(),
        valid_time: committed.clone(),
        author_time: micros("authored").map(when),
        observed_at: committed,
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

fn seconds(at: i64) -> String {
    time(ValidTime::from_seconds(at)).unwrap_or_default()
}

/// The commit of a node, and those that it brought in.
pub fn commits(entry: &Entry) -> Outcome<Vec<MergedCommit>> {
    let text = |name| entry.stored.text(name).unwrap_or_default().to_owned();
    let when = |name| {
        entry
            .stored
            .integer(name)
            .map(|at| at.div_euclid(1_000_000))
    };
    let sha = text("sha");
    let (Some(parents), Some(authored)) = (entry.stored.text("parents"), when("authored")) else {
        // An older `eg` wrote it, and did not keep what its merge brought in.
        return Err(ToolError::NoMerged(sha));
    };
    let mut found = match entry.stored.text("merged") {
        Some(merged) => unpack_merged(merged)?,
        None => Vec::new(),
    };
    found.push(MergedCommit {
        parents: parents.split_whitespace().map(str::to_owned).collect(),
        committed: when("committed")
            .or_else(|| when("time"))
            .unwrap_or_default(),
        authored,
        author: text("author"),
        email: text("email"),
        summary: text("summary"),
        changed: text("changed"),
        sha,
    });
    Ok(found)
}

pub fn write(
    repository: &str,
    commit: &MergedCommit,
    known: impl Fn(&str) -> bool,
    files: &HashMap<(String, String), String>,
    records: &mut Vec<GraphRecord>,
) {
    let temporal = temporal(commit);
    let short = commit.sha.get(..12).unwrap_or(&commit.sha);
    let named = |sha: &str| stable_id(&["node", "commit", repository, sha]);
    let id = named(&commit.sha);
    records.push(
        GraphRecord::node(
            id.clone(),
            NodeKind::Commit,
            None,
            None,
            Some(commit.sha.clone()),
            format!(
                "Git commit {short} at {}: {}",
                temporal.valid_time, commit.summary
            ),
        )
        .with_temporal(temporal.clone())
        .with_author(Some(commit.author.clone()), Some(commit.email.clone())),
    );
    records.push(edge(EdgeLabel::Contains, repository, &id, "contains", None));
    for parent in commit.parents.iter().filter(|parent| known(parent)) {
        let at = Some(&temporal);
        records.push(edge(
            EdgeLabel::ParentOf,
            &named(parent),
            &id,
            "is parent of",
            at,
        ));
    }
    for (how, path) in commit.changes() {
        let change = stable_id(&["node", "change", repository, &commit.sha, how, path]);
        records.push(
            GraphRecord::node(
                change.clone(),
                NodeKind::Change,
                Some(path.to_owned()),
                None,
                Some(format!("{how} {path}")),
                format!("Git change {how} to {path} in commit {short}"),
            )
            .with_temporal(temporal.clone()),
        );
        let at = Some(&temporal);
        records.push(edge(EdgeLabel::Contains, &id, &change, "contains", at));
        // A commit that deletes a file has no version of it.
        let file = files.get(&(repository.to_owned(), path.to_owned()));
        if let Some(file) = file.filter(|_| how != "D") {
            for target in [&id, &change] {
                records.push(edge(EdgeLabel::ChangedIn, file, target, "changed in", at));
            }
        }
    }
}

/// The link from what a commit changed to the commit.
pub fn changed_in(repository: &str, source: &str, at: &TemporalMetadata) -> GraphRecord {
    let commit = stable_id(&["node", "commit", repository, &at.git_commit]);
    edge(
        EdgeLabel::ChangedIn,
        source,
        &commit,
        "changed in",
        Some(at),
    )
}

fn edge(
    label: EdgeLabel,
    source: &str,
    target: &str,
    verb: &str,
    at: Option<&TemporalMetadata>,
) -> GraphRecord {
    let edge = GraphRecord::edge(
        label,
        source.to_owned(),
        target.to_owned(),
        Some("1.0".to_owned()),
        format!("{source} {verb} {target}"),
    );
    match at {
        Some(at) => edge.with_temporal(at.clone()),
        None => edge,
    }
}
