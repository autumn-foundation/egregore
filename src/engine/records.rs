//! Reads code as the records that `eg scan` writes.
//!
//! ADR `the-database-is-the-engine`, step 6. The lanes of `eg query` take
//! records. This module gives a lane the ones that its answer needs: it finds
//! the nodes through an index and follows their links. A record ID is a hash of
//! what the store has, so it is the same ID that a scan gives.
//!
//! `docs/schema/lanes.md` lists the differences from a scan.

mod code;
mod history;
mod make;
mod past;
mod reports;

pub use history::Trees;
pub use past::{Cited, Past};

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, NodeRef, Store, ValidTime};
use crate::engine::tools::view::record_key;
use crate::engine::tools::{ToolError, questions, time};
use crate::graph_index::{IndexView, Selector, Table, closure_offsets_in};
use crate::ir::{GraphRecord, NodeKind, SCHEMA_VERSION, stable_id};
use crate::query::Held;

use code::Code;

/// The records that `selectors` name, as an index of a scan would give them,
/// and the repositories.
///
/// # Errors
///
/// When the store cannot be read, or its code came from an `eg` that did not
/// keep what a record ID needs.
pub fn read(store: &Store, selectors: &[Selector]) -> Result<Vec<GraphRecord>, ToolError> {
    named(Code::of_head(store)?, selectors)
}

/// Whether the store has the commit of the code of some repository.
///
/// # Errors
///
/// When the store cannot be read.
pub fn has_commit(store: &Store) -> Result<bool, ToolError> {
    Ok(Code::of_head(store)?.has_stamps())
}

/// The record ID of the node that a tool names `<Label>:<key>`, deleted or
/// not. `None` for a text of another form, for a node that the store does not
/// have, and for a node that stands for no record.
///
/// # Errors
///
/// As [`read`].
pub fn id_of(store: &Store, node: &str) -> Result<Option<String>, ToolError> {
    match NodeRef::from_tool(node) {
        Some(node) => Code::new(store)?.id_of_node(&node),
        None => Ok(None),
    }
}

/// The records of `code` that `selectors` name, and its repositories.
fn named(code: Code<'_>, selectors: &[Selector]) -> Result<Vec<GraphRecord>, ToolError> {
    let mut offsets: BTreeSet<u64> = code
        .postings(Table::Kind, NodeKind::Repository.as_str())
        .into_iter()
        .collect();
    for selector in selectors {
        match closure_offsets_in(&code, selector) {
            Some(closure) => offsets.extend(closure),
            None => offsets.extend(code.everything()),
        }
    }
    code.take(&offsets)
}

/// The commits of every repository and the files that they changed, with the
/// commits that merges brought in. The commits of `trees` have their files too.
///
/// # Errors
///
/// As [`read`], and when an older `eg` wrote a commit.
pub fn changes(
    store: &Store,
    trees: &Trees,
    window: Window<'_>,
) -> Result<Vec<GraphRecord>, ToolError> {
    let code = Code::new(store)?;
    let records = history::changes(&code, trees, window)?;
    code.without_edits(records)
}

/// The commits that an answer is about, each with the record ID of its
/// repository and its SHA. `None` for all: a window makes the history begin
/// later.
pub type Window<'w> = Option<&'w HashSet<(String, String)>>;

/// Every commit, also those that a merge brought in, for the choice of a
/// [`Window`]. Each one has the mark of a commit whose code can be left out.
///
/// # Errors
///
/// As [`changes`].
pub fn commits(store: &Store) -> Result<Vec<GraphRecord>, ToolError> {
    history::every_commit(&Code::new(store)?)
}

/// The commits of every repository that have code in the store, and the code
/// that `past` names as it was at them. The second part says for which commits
/// each record stands.
///
/// # Errors
///
/// As [`changes`], and when a merge brought in a commit that `past` names.
pub fn past(
    store: &Store,
    past: &Past,
    window: Window<'_>,
) -> Result<(Vec<GraphRecord>, Held), ToolError> {
    past::past(&Code::new(store)?, past, window)
}

/// The symbols of every repository as the store had them at a time: what it
/// knew then, whatever it learned later.
///
/// # Errors
///
/// As [`changes`].
pub fn known(store: &Store, at: ValidTime) -> Result<Vec<GraphRecord>, ToolError> {
    past::known(&Code::new(store)?, at)
}

/// The commits of every repository that have code in the store, and what
/// `selectors` name in the code as it was at the commit of `trees`.
///
/// # Errors
///
/// As [`past`].
pub fn at(
    store: &Store,
    trees: &Trees,
    selectors: &[Selector],
) -> Result<Vec<GraphRecord>, ToolError> {
    past::at(&Code::new(store)?, store, trees, selectors)
}

/// The commits of every repository that have code in the store, and what
/// `selectors` name at each of them. `None` when that is more than `budget`
/// records.
///
/// # Errors
///
/// As [`past`].
pub fn at_each(
    store: &Store,
    selectors: &[Selector],
    budget: usize,
    window: Window<'_>,
) -> Result<Option<Vec<GraphRecord>>, ToolError> {
    past::at_each(&Code::new(store)?, store, selectors, budget, window)
}

/// The record ID that the file, symbol or dependency of `entry` has at `path` in
/// the repository with the ID `repository`.
pub(in crate::engine) fn id_in(repository: &str, path: &str, entry: &Entry) -> String {
    match entry.label {
        NodeLabel::File => stable_id(&["node", "file", repository, path]),
        NodeLabel::Dependency => make::dependency_id(repository, path, entry),
        _ => make::symbol_id(repository, path, entry),
    }
}

/// The records of the reports.
#[derive(Debug, Default)]
pub struct Reports {
    /// The records, as their feeds gave them.
    pub records: Vec<GraphRecord>,
    /// How many reports an older `eg` wrote, which kept no records.
    pub unkept: usize,
}

/// Every report: tasks, reviews, checks, runs, claims, posts, errors and spans,
/// with the records around them.
///
/// # Errors
///
/// When the store cannot be read.
pub fn reports(store: &Store) -> Result<Reports, ToolError> {
    reports::reports(store)
}

/// Deleted code, as its last records.
#[derive(Debug, Default)]
pub struct Deleted {
    /// The nodes.
    pub nodes: Vec<GraphRecord>,
    /// The tombstone of each of them.
    pub tombstones: Vec<GraphRecord>,
    /// What held each of them, by record ID, up to the repository.
    pub parents: BTreeMap<String, String>,
    /// What deleted each of them, by record ID.
    pub deletions: BTreeMap<String, crate::query::SymbolDeletion>,
}

/// The repository with this record ID, also when somebody removed it. It is then
/// as it was last: `eg forget-repo` must know it again.
///
/// # Errors
///
/// As [`read`].
pub fn repository(store: &Store, id: &str) -> Result<Option<GraphRecord>, ToolError> {
    let mut repos = questions::REPOS.ask(store, &[])?;
    repos.retain(|repo| record_key(id) == Some(repo.key()));
    let Some(repo) = repos.pop() else {
        return Ok(None);
    };
    Ok(Some(make::repository(&before_erased(store, repo)?, id)))
}

/// The last content of an entry that somebody forgot, and another one as it is.
///
/// This is only for finding the record ID again, so that the same command can
/// run twice. An answer never shows the content.
fn before_erased(store: &Store, entry: Entry) -> Result<Entry, ToolError> {
    if !entry.is_erased() {
        return Ok(entry);
    }
    let last = store.past(entry.id())?.into_iter().rfind(|then| then.live);
    Ok(last.unwrap_or(entry))
}

/// Says that the record with this ID is gone since a time.
fn tombstone(id: &str, since: ValidTime) -> GraphRecord {
    let at = time(since).unwrap_or_default();
    GraphRecord::Tombstone {
        id: stable_id(&["tombstone", id, &at]),
        schema_version: SCHEMA_VERSION,
        summary: format!("{id} was deleted at {at}"),
        deleted_id: id.to_owned(),
        producer: None,
    }
}

/// The deleted code that `selectors` name by ID, name or path, or all of it.
/// Another selector names none.
///
/// # Errors
///
/// As [`read`].
pub fn deleted(store: &Store, selectors: &[Selector]) -> Result<Deleted, ToolError> {
    let code = Code::new(store)?;
    let mut found = Deleted::default();
    let mut seen = HashSet::new();
    for selector in selectors {
        let entries = match selector {
            Selector::ById(id) | Selector::Anchored(id) | Selector::Lineage(id) => {
                code.with_id(id)?.into_iter().collect()
            }
            Selector::ByName(name) => code.named(name)?,
            Selector::ByPath(path) => code.at_path(path)?,
            Selector::Whole => code.deleted()?,
            _ => Vec::new(),
        };
        for entry in entries.iter().filter(|entry| !entry.live) {
            if seen.insert(entry.id()) {
                let node = code.last_record(entry)?;
                let id = node.id().to_owned();
                if let Some(gone) = code.gone(entry)? {
                    found.deletions.insert(id.clone(), gone.deletion);
                }
                found.tombstones.push(tombstone(&id, entry.since));
                found.nodes.push(node);
                code.holders(entry, &mut found.parents)?;
            }
        }
    }
    Ok(found)
}
