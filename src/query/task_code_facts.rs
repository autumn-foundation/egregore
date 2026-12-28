//! The code rows of a task answer (issue #767).
//!
//! History replay stores a symbol once per commit under one record ID. A task
//! answer that lists every stored version of the code it cites gives old line
//! numbers beside the current ones, and deleted code as if it were live. These
//! rows hold one corpus instead: at `HEAD`, each cited record once, and each
//! one that the current code no longer has marked as deleted.

use std::collections::{BTreeSet, HashSet};

use super::{
    CorpusMode, RepositoryIndex, SymbolDeletion, as_of::worktree_retired_code_ids,
    deleted_symbols::deleted_code_matching, head_anchored_view, liveness::Liveness,
    store_has_source_snapshot, without_superseded_versions,
};
use crate::ir::GraphRecord;

/// One code row of a task answer.
#[derive(Debug, Clone)]
pub struct TaskCodeFact<'a> {
    /// The version that the row shows.
    pub record: &'a GraphRecord,
    /// How the record left the current code; `None` for a live row.
    pub deletion: Option<SymbolDeletion>,
}

impl TaskCodeFact<'_> {
    /// The `status` of the row; a live row has none.
    #[must_use]
    pub const fn status(&self) -> Option<&'static str> {
        if self.deletion.is_some() {
            Some("deleted")
        } else {
            None
        }
    }

    /// Adds the `status` and `deletion` of a deleted record to its JSON row.
    pub fn mark(&self, row: &mut serde_json::Value) {
        if let Some(deletion) = &self.deletion {
            row["status"] = serde_json::json!(self.status());
            row["deletion"] = serde_json::json!(deletion);
        }
    }
}

/// The rows of the code records `cited` in the corpus `mode`: live rows first,
/// then deleted ones, each by record ID and commit.
///
/// `records` is the whole store in write order, or its head view, and
/// `retired_nodes` holds the retired code nodes that a store read leaves out,
/// as for [`deleted_symbols_named`](super::deleted_symbols_named). A union or
/// pinned corpus lists every version in `records` and marks none. An evicted
/// repository has no row.
#[must_use]
pub fn task_code_facts<'a>(
    records: &'a [GraphRecord],
    retired_nodes: &'a [GraphRecord],
    cited: &BTreeSet<&str>,
    index: &RepositoryIndex,
    mode: CorpusMode,
) -> Vec<TaskCodeFact<'a>> {
    if cited.is_empty() {
        return Vec::new();
    }
    let every_version = || records.iter().collect::<Vec<_>>();
    // `--at-head` over a store that knows no `HEAD` asks for its default.
    let mode = if mode == CorpusMode::HeadAnchored && !store_has_source_snapshot(records) {
        CorpusMode::SingleSnapshot
    } else {
        mode
    };
    // `None`: the corpus marks no deletion. Else whether it knows of commits.
    let (corpus, marks) = match mode {
        CorpusMode::HeadAnchored => (head_anchored_view(records, index), Some(true)),
        CorpusMode::SingleSnapshot => (
            without_superseded_versions(records).unwrap_or_else(every_version),
            Some(false),
        ),
        CorpusMode::Union | CorpusMode::WindowedUnion | CorpusMode::CommitPinned => {
            (every_version(), None)
        }
    };
    let evicted = crate::repo_evict::active_eviction_tombstoned_ids(records);
    let liveness = Liveness::new(records);
    let retired = if marks.is_some() {
        worktree_retired_code_ids(records)
    } else {
        HashSet::new()
    };

    let mut rows: Vec<TaskCodeFact<'a>> = corpus
        .into_iter()
        .filter(|record| {
            let id = record.id();
            matches!(record, GraphRecord::Node { .. })
                && cited.contains(id)
                && !evicted.contains(id)
                && !retired.contains(id)
                && (commit_of(record).is_some() || !liveness.tombstone_active(id))
        })
        .map(|record| TaskCodeFact {
            record,
            deletion: None,
        })
        .collect();
    rows.sort_by_key(|row| (row.record.id(), commit_of(row.record)));

    let live: HashSet<&str> = rows.iter().map(|row| row.record.id()).collect();
    if let Some(committed) = marks
        && cited.iter().any(|id| !live.contains(id))
    {
        let deleted = deleted_code_matching(
            records,
            retired_nodes,
            |_, id, _| cited.contains(id) && !live.contains(id),
            index,
            committed,
        );
        rows.extend(deleted.into_iter().map(|deleted| TaskCodeFact {
            record: deleted.record,
            deletion: Some(deleted.deletion),
        }));
    }
    rows
}

fn commit_of(record: &GraphRecord) -> Option<&str> {
    match record {
        GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
            temporal.as_ref().map(|t| t.git_commit.as_str())
        }
        GraphRecord::Tombstone { .. } => None,
    }
}
