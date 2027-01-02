//! `eg collide`: what breaks when two branches that each work are merged?
//!
//! Git merges lines. One branch adds a field to a struct, the other writes a
//! new literal of that struct in another file: no line meets, Git is content,
//! and the result does not build. Here both branches and their merge are read,
//! and what does not fit together **only in the merge** is told.
//!
//! This module reads and explains. It builds nothing and writes nothing to the
//! repository ([`trees`] says where the merge goes).

#![allow(clippy::redundant_pub_crate)]

pub(crate) mod breaks;
pub(crate) mod facts;
pub(crate) mod judge;
pub(crate) mod numbers;
#[cfg(test)]
mod tests;
pub(crate) mod trees;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use serde::Serialize;

use crate::ir::{GraphRecord, NodeKind};
use crate::languages::{Language, rust_parse::parse_rust};
use crate::risk::{Listed, base_tree, patch};
use crate::scan_scope::ScanScope;
use breaks::{Break, Sides};
use facts::Facts;
use judge::{Code, Problem};
use trees::{Entry, GitTooOld, Scratch};

/// Breaks, conflicts and unread files printed for each pair.
const MAX_ROWS: usize = 20;

/// The reason of a file that has a syntax error, or code too deep to read.
const PARSED_IN_PART: &str = "parsed_in_part";

/// Printed with every answer.
pub(crate) const DISCLAIMER: &str = "Breaks are leads from names and shapes in the source, not proof: nothing was built. No break is no promise that the merge works. Build and test it.";

/// Why no answer could be given.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CollideError {
    /// A revision names no commit in this repository.
    #[error("no commit named {0:?} in this repository")]
    MissingCommit(String),
    /// Two revisions share no history.
    #[error("{0:?} and {1:?} share no commit")]
    NoMergeBase(String, String),
    /// This Git cannot merge without a checkout.
    #[error(transparent)]
    GitTooOld(GitTooOld),
    /// Reading the repository failed.
    #[error(transparent)]
    Read(anyhow::Error),
}

impl From<anyhow::Error> for CollideError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<GitTooOld>() {
            Ok(old) => Self::GitTooOld(old),
            Err(error) => Self::Read(error),
        }
    }
}

/// How the commits of a pair stand to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Relation {
    /// Each has commits that the other has not.
    Diverged,
    /// One has all commits of the other, so there is nothing to merge.
    Contained,
}

/// A changed file that was not read, or not all of it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct NotRead {
    pub path: String,
    pub reason: &'static str,
}

/// One revision, as asked and as found.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Revision {
    pub name: String,
    pub commit: String,
}

/// Two revisions, merged.
#[derive(Debug, Serialize)]
pub(crate) struct Pair {
    pub left: String,
    pub right: String,
    pub merge_base: String,
    pub relation: Relation,
    pub breaks: Listed<Break>,
    /// Files that Git itself cannot merge. They are not judged.
    pub conflicts: Listed<String>,
    pub not_read: Listed<NotRead>,
}

/// The answer.
#[derive(Debug, Serialize)]
pub(crate) struct Answer {
    pub revisions: Vec<Revision>,
    /// Every two revisions, in the order given.
    pub pairs: Vec<Pair>,
    pub disclaimer: &'static str,
}

/// Merges every two of `revisions` in the repository rooted at `repo`, and
/// says what breaks.
pub(crate) fn collide(repo: &Path, revisions: &[String]) -> Result<Answer, CollideError> {
    let revisions = revisions
        .iter()
        .map(|name| {
            let commit = patch::resolve_commit(repo, name)
                .ok_or_else(|| CollideError::MissingCommit(name.clone()))?;
            Ok(Revision {
                name: name.clone(),
                commit,
            })
        })
        .collect::<Result<Vec<_>, CollideError>>()?;
    let mut reader = Reader {
        repo,
        scratch: Scratch::new(repo)?,
        scope: crate::scan_scope::current(),
        facts: HashMap::new(),
        commits: HashMap::new(),
    };
    let mut pairs = Vec::new();
    for (at, left) in revisions.iter().enumerate() {
        for right in &revisions[at + 1..] {
            pairs.push(reader.pair(left, right)?);
        }
    }
    reader.cite(&revisions, &mut pairs)?;
    Ok(Answer {
        revisions,
        pairs,
        disclaimer: DISCLAIMER,
    })
}

/// A tree whose Rust files have been read.
pub(crate) struct Tree {
    /// Every file, by path, with its object ID.
    pub files: BTreeMap<String, String>,
    /// The Rust files in the scan scope.
    pub rust: BTreeMap<String, Arc<Facts>>,
}

impl Tree {
    pub(crate) fn code(&self) -> Code<'_> {
        self.rust
            .iter()
            .map(|(path, facts)| (path.as_str(), &**facts))
            .collect()
    }
}

/// A commit, with what does not fit together in it already.
struct Commit {
    tree: Tree,
    known: HashSet<Problem>,
}

struct Reader<'r> {
    repo: &'r Path,
    scratch: Scratch,
    scope: &'r ScanScope,
    /// By object ID.
    facts: HashMap<String, Arc<Facts>>,
    commits: HashMap<String, Arc<Commit>>,
}

impl Reader<'_> {
    fn pair(&mut self, left: &Revision, right: &Revision) -> Result<Pair, CollideError> {
        let merge_base = patch::merge_base(self.repo, &left.commit, &right.commit)
            .ok_or_else(|| CollideError::NoMergeBase(left.name.clone(), right.name.clone()))?;
        let mut pair = Pair {
            left: left.name.clone(),
            right: right.name.clone(),
            relation: Relation::Diverged,
            breaks: Listed::new(Vec::new(), MAX_ROWS),
            conflicts: Listed::new(Vec::new(), MAX_ROWS),
            not_read: Listed::new(Vec::new(), MAX_ROWS),
            merge_base,
        };
        if pair.merge_base == left.commit || pair.merge_base == right.commit {
            pair.relation = Relation::Contained;
            return Ok(pair);
        }
        let merged = self.scratch.merge(&left.commit, &right.commit)?;
        let sides = [self.commit(&left.commit)?, self.commit(&right.commit)?];
        let base = self.tree(&pair.merge_base)?;
        let mut tree = self.tree(&merged.tree)?;
        // A file with conflict marks is no Rust, and is told as a conflict.
        let not_read: Vec<NotRead> = self
            .not_read(&base, [&sides[0].tree, &sides[1].tree], &tree)
            .into_iter()
            .filter(|gap| !merged.conflicts.contains(&gap.path))
            .collect();
        let partial = not_read.iter().filter(|gap| gap.reason == PARSED_IN_PART);
        for path in merged.conflicts.iter().chain(partial.map(|gap| &gap.path)) {
            if tree.rust.contains_key(path) {
                // The merged text counts too: a side that moved the file has it
                // at another path.
                let merged = self.without_marks(&tree.files[path])?;
                let versions = sides.iter().filter_map(|side| side.tree.rust.get(path));
                let facts = Facts::of_any(versions.map(|facts| &**facts).chain([&merged]));
                tree.rust.insert(path.clone(), Arc::new(facts));
            }
        }

        let found = judge::only_merged(&tree.code(), [&sides[0].known, &sides[1].known]);
        let sides = Sides {
            names: [&left.name, &right.name],
            trees: [&sides[0].tree, &sides[1].tree],
        };
        let mut rows = breaks::explain(&sides, &tree, found);
        rows.extend(numbers::taken_twice(&base, &sides, self.scope));
        rows.sort_by(Break::order);
        pair.breaks = Listed::new(rows, MAX_ROWS);
        pair.conflicts = Listed::new(merged.conflicts, MAX_ROWS);
        pair.not_read = Listed::new(not_read, MAX_ROWS);
        Ok(pair)
    }

    /// Reads a file with both versions of each conflict one after the other.
    fn without_marks(&self, oid: &str) -> Result<Facts> {
        let text: String = self
            .scratch
            .read(&[oid])?
            .concat()
            .split_inclusive('\n')
            .filter(|line| {
                !["<<<<<<< ", "=======\n", ">>>>>>> "]
                    .iter()
                    .any(|mark| line.starts_with(mark))
            })
            .collect();
        read_rust(&mut tree_sitter::Parser::new(), &text)
    }

    fn commit(&mut self, commit: &str) -> Result<Arc<Commit>> {
        if let Some(known) = self.commits.get(commit) {
            return Ok(Arc::clone(known));
        }
        let tree = self.tree(commit)?;
        let known = judge::problems(&tree.code())
            .into_iter()
            .map(|found| found.problem)
            .collect();
        let commit_read = Arc::new(Commit { tree, known });
        self.commits
            .insert(commit.to_owned(), Arc::clone(&commit_read));
        Ok(commit_read)
    }

    /// Reads a tree. Files that were read before, in any tree, are not read again.
    fn tree(&mut self, tree: &str) -> Result<Tree> {
        let entries = self.scratch.list(tree)?;
        let rust: Vec<&Entry> = entries
            .iter()
            .filter(|entry| {
                crate::languages::detect(&entry.path) == Some(Language::Rust)
                    && self.scope.admits(&entry.path)
            })
            .collect();
        let wanted: BTreeSet<&str> = rust
            .iter()
            .map(|entry| entry.oid.as_str())
            .filter(|oid| !self.facts.contains_key(*oid))
            .collect();
        let wanted: Vec<&str> = wanted.into_iter().collect();
        let texts = self.scratch.read(&wanted)?;
        let read =
            crate::parallel::parallel_map_with(texts, tree_sitter::Parser::new, |parser, text| {
                read_rust(parser, &text)
            });
        for (oid, facts) in wanted.into_iter().zip(read) {
            self.facts.insert(oid.to_owned(), Arc::new(facts?));
        }
        let rust = rust
            .into_iter()
            .filter_map(|entry| {
                let facts = self.facts.get(&entry.oid)?;
                Some((entry.path.clone(), Arc::clone(facts)))
            })
            .collect();
        let files = entries
            .into_iter()
            .map(|entry| (entry.path, entry.oid))
            .collect();
        Ok(Tree { files, rust })
    }

    /// The files that a side changes and that were not read as Rust.
    fn not_read(&self, base: &Tree, sides: [&Tree; 2], merged: &Tree) -> Vec<NotRead> {
        let mut gaps = BTreeSet::new();
        for side in sides {
            for (path, oid) in &side.files {
                if base.files.get(path) == Some(oid) || !self.scope.admits(path) {
                    continue;
                }
                let partial = |tree: &Tree| tree.rust.get(path).is_some_and(|facts| facts.partial);
                let reason = match crate::languages::detect(path) {
                    Some(Language::Rust) if partial(side) || partial(merged) => PARSED_IN_PART,
                    Some(Language::Python | Language::TypeScript | Language::Go) => {
                        "language_not_supported"
                    }
                    Some(Language::Rust) | None => continue,
                };
                gaps.insert(NotRead {
                    path: path.clone(),
                    reason,
                });
            }
        }
        gaps.into_iter().collect()
    }

    /// Gives each place that is printed the symbol it is in.
    ///
    /// The ID of a symbol depends on its own file and the manifests, so only
    /// the files that are cited are scanned.
    fn cite(&self, revisions: &[Revision], pairs: &mut [Pair]) -> Result<()> {
        let identity = crate::identity::compute_repository_identity(self.repo, None);
        for revision in revisions {
            let mut places: Vec<&mut breaks::Cited> = pairs
                .iter_mut()
                .flat_map(|pair| &mut pair.breaks.rows)
                .flat_map(|row| row.changed.iter_mut().chain(&mut row.places.rows))
                .filter(|place| place.revision == revision.name)
                .collect();
            let mut files: BTreeSet<String> = places
                .iter()
                .filter(|place| crate::languages::detect(&place.path).is_some())
                .map(|place| exactly(&place.path))
                .collect();
            if files.is_empty() {
                continue;
            }
            files.extend(["Cargo.toml", "**/Cargo.toml"].map(str::to_owned));
            let files: Vec<String> = files.into_iter().collect();
            let scope = ScanScope::new(Some(&files), None).map_err(anyhow::Error::from)?;
            let graph = base_tree::scan_commit(self.repo, &revision.commit, &identity, &scope)?;
            for place in &mut places {
                if let Some((id, name)) = symbol_at(graph.records(), &place.path, place.line) {
                    place.record_id = Some(id.to_owned());
                    place.name = Some(name.to_owned());
                }
            }
        }
        Ok(())
    }
}

fn read_rust(parser: &mut tree_sitter::Parser, text: &str) -> Result<Facts> {
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
    let Some(syntax) = parse_rust(parser, text) else {
        return Ok(Facts {
            partial: true,
            ..Facts::default()
        });
    };
    Ok(facts::read(&syntax.tree, text, parser))
}

/// A glob that matches `path` alone.
fn exactly(path: &str) -> String {
    let mut glob = String::new();
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '!' | '\\') {
            glob.extend(['[', c, ']']);
        } else {
            glob.push(c);
        }
    }
    glob
}

/// The innermost symbol around a line.
fn symbol_at<'g>(
    records: &'g [GraphRecord],
    path: &str,
    line: usize,
) -> Option<(&'g str, &'g str)> {
    records
        .iter()
        .filter_map(|record| {
            let GraphRecord::Node {
                id,
                kind: NodeKind::Symbol,
                repo_relative_path: Some(file),
                span: Some(span),
                name: Some(name),
                ..
            } = record
            else {
                return None;
            };
            (file == path && span.start_line <= line && line <= span.end_line).then_some((
                span.end_line - span.start_line,
                id.as_str(),
                name.as_str(),
            ))
        })
        .min()
        .map(|(_, id, name)| (id, name))
}
