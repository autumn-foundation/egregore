//! The deleted code that a refused handle names (issue #756).
//!
//! `context` and `failures` answer about the code at `HEAD`, so a handle to
//! code that is gone is a miss. A bare miss would hide the deletion. These
//! rows say that the code was there, where it was, and how it left.

use std::collections::BTreeSet;

use super::{
    DeletedSymbol, RepositoryIndex, deleted_symbols::deleted_code_matching,
    store_has_source_snapshot,
};
use crate::ir::{GraphRecord, NodeKind};

/// The code that a lane resolves a handle to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleScope {
    /// A symbol: its record ID, its exact name, or `file:start-end`.
    Symbols,
    /// Also a file by its path, and any code record by its ID.
    AnyCode,
}

/// The deleted code that `handle` names, one row per record ID, by ID.
///
/// `records` is the whole store in write order, or its head view, before the
/// cut to `HEAD`: the cut drops the rows that this finds. `retired_nodes` is
/// as for [`deleted_symbols_named`](super::deleted_symbols_named). An evicted
/// repository has no row.
#[must_use]
pub fn deleted_code_of_handle<'r>(
    records: &'r [GraphRecord],
    retired_nodes: &'r [GraphRecord],
    handle: &str,
    scope: HandleScope,
    index: &RepositoryIndex,
) -> Vec<DeletedSymbol<'r>> {
    let ids: BTreeSet<&str> = records
        .iter()
        .chain(retired_nodes)
        .filter(|record| names(record, handle, scope))
        .map(GraphRecord::id)
        .collect();
    if ids.is_empty() {
        return Vec::new();
    }
    deleted_code_matching(
        records,
        retired_nodes,
        |_, id, _| ids.contains(id),
        index,
        store_has_source_snapshot(records),
    )
}

fn names(record: &GraphRecord, handle: &str, scope: HandleScope) -> bool {
    let GraphRecord::Node {
        id,
        kind,
        name,
        repo_relative_path,
        span,
        ..
    } = record
    else {
        return false;
    };
    let path = repo_relative_path.as_deref();
    match (scope, *kind) {
        (_, NodeKind::Symbol) => {
            id == handle
                || name.as_deref() == Some(handle)
                || (scope == HandleScope::Symbols
                    && path.zip(span.as_ref()).is_some_and(|(path, span)| {
                        handle == format!("{path}:{}-{}", span.start_line, span.end_line)
                    }))
        }
        (HandleScope::AnyCode, NodeKind::File) => id == handle || path == Some(handle),
        (HandleScope::AnyCode, _) => id == handle && id.starts_with("codegraph:"),
        (HandleScope::Symbols, _) => false,
    }
}

/// Adds the `deleted` rows of a refusal: `error.deleted` is absent when
/// `deleted` is empty.
pub fn add_deleted_code(envelope: &mut serde_json::Value, deleted: &[DeletedSymbol<'_>]) {
    let rows: Vec<serde_json::Value> = deleted
        .iter()
        .filter_map(|deleted| {
            let GraphRecord::Node {
                id,
                kind,
                name,
                repo_relative_path,
                span,
                temporal,
                ..
            } = deleted.record
            else {
                return None;
            };
            Some(serde_json::json!({
                "record_id": id,
                "kind": kind.as_str(),
                "name": name,
                "repo_relative_path": repo_relative_path,
                "span": span,
                "git_commit": temporal.as_ref().map(|t| t.git_commit.as_str()),
                "status": "deleted",
                "deletion": deleted.deletion,
            }))
        })
        .collect();
    if !rows.is_empty()
        && let Some(error) = envelope
            .get_mut("error")
            .and_then(serde_json::Value::as_object_mut)
    {
        error.insert("deleted".to_owned(), rows.into());
    }
}
