//! Deleted-symbol discovery for the current-state `query symbol` lane.
//!
//! A current-state answer reads what the code looks like NOW, so a symbol
//! the code no longer has is not a live row. But finding deleted code is one
//! of the hardest questions to answer from Git alone, so the lane must never
//! make a deletion UNSEARCHABLE: a symbol that existed and was removed is
//! returned as its own row, marked `status: "deleted"`, carrying how and
//! where it was removed. This module finds those rows.
//!
//! Two deletion shapes exist:
//!
//! * **Committed** — the symbol has history snapshots, none of them current
//!   at the repository's stamped HEAD. The removing commit comes from the
//!   same change detection `eg query lifeline` uses (its last `removed`
//!   event), over the commits that lead to HEAD only: a store can hold other
//!   branches, and what those removed says nothing about HEAD (issue #838).
//!   A symbol absent at HEAD with no such removal on record (it only ever
//!   lived on another branch) is reported as `absent_at_head`, never given a
//!   fabricated commit.
//! * **Refresh** — `eg refresh` retired the symbol: the working tree it
//!   scanned no longer has it (its file was deleted, or the symbol was
//!   removed or renamed). Tombstones carry no clock and the refresh does not
//!   record whether the removal was committed, so neither is claimed; the row
//!   cites the tombstone and the HEAD the scanned tree sat on.
//!
//! Records evicted with `eg forget-repo` are never surfaced: eviction is a
//! privacy action, not a deletion to search for.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{
    RepositoryIndex,
    lifeline::code_lifeline,
    window_anchor::{HistoryLine, repository_lines},
};
use crate::ir::{GraphRecord, NodeKind};

/// How a deleted symbol left the current code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionBasis {
    /// Removed by a recorded commit at or before the stamped HEAD.
    Commit,
    /// Retired by `eg refresh`: the scanned working tree no longer has it.
    Refresh,
    /// Not present at the stamped HEAD, and no commit that the store can place
    /// before it removed the symbol (for example, it only existed on another branch).
    AbsentAtHead,
}

impl DeletionBasis {
    /// The stable snake-case label of this basis.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Refresh => "refresh",
            Self::AbsentAtHead => "absent_at_head",
        }
    }

    const fn note(self) -> &'static str {
        match self {
            Self::Commit => {
                "removed by deleted_in_commit; the row shows the last recorded version before removal"
            }
            Self::Refresh => {
                "retired by eg refresh: the working tree scanned on top of scanned_head_commit no \
                 longer has it (whether the removal is committed is not recorded); the row shows \
                 the last recorded version"
            }
            Self::AbsentAtHead => {
                "not present at the stamped HEAD, and no commit that the store can place \
                 before it removed the code; \
                 the row shows the last recorded version"
            }
        }
    }
}

/// The deletion marker carried by a deleted `query symbol` row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SymbolDeletion {
    /// How the symbol left the current code.
    pub basis: DeletionBasis,
    /// The commit that removed the symbol (`commit` basis only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_in_commit: Option<String>,
    /// The removing commit's valid time (`commit` basis only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
    /// The HEAD the refreshed working tree sat on (`refresh` basis, when the
    /// store carries one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scanned_head_commit: Option<String>,
    /// The tombstone that retired the symbol (`refresh` basis).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tombstone_record_id: Option<String>,
    /// One-line human reading of the marker.
    pub note: &'static str,
}

impl SymbolDeletion {
    /// The deletion by a commit that the store names itself.
    #[must_use]
    pub fn by_commit(commit: &str, at: &str) -> Self {
        Self {
            basis: DeletionBasis::Commit,
            deleted_in_commit: Some(commit.to_owned()),
            deleted_at: Some(at.to_owned()),
            scanned_head_commit: None,
            tombstone_record_id: None,
            note: DeletionBasis::Commit.note(),
        }
    }

    /// The deletion by a scan of a working tree on top of `head`, in a store
    /// that keeps no tombstones.
    #[must_use]
    pub const fn by_scan(head: Option<String>) -> Self {
        Self {
            basis: DeletionBasis::Refresh,
            deleted_in_commit: None,
            deleted_at: None,
            scanned_head_commit: head,
            tombstone_record_id: None,
            note: DeletionBasis::Refresh.note(),
        }
    }

    /// The code at `HEAD` does not have it, and no commit is known to have
    /// removed it.
    #[must_use]
    pub const fn absent_at_head() -> Self {
        Self {
            basis: DeletionBasis::AbsentAtHead,
            deleted_in_commit: None,
            deleted_at: None,
            scanned_head_commit: None,
            tombstone_record_id: None,
            note: DeletionBasis::AbsentAtHead.note(),
        }
    }
}

/// A deleted symbol, or another deleted code node: its last recorded version
/// plus the deletion marker.
#[derive(Debug, Clone)]
pub struct DeletedSymbol<'r> {
    /// The last recorded version of the symbol.
    pub record: &'r GraphRecord,
    /// How and where it was removed.
    pub deletion: SymbolDeletion,
}

/// Every deleted symbol named `name`, one per record ID, sorted by record ID.
///
/// `records` is the WHOLE store in write order (not a corpus-narrowed slice:
/// a deleted symbol is exactly what the narrowing removes). `retired_nodes`
/// supplies the last version of retired code nodes a store's serving read
/// drops (embedded stores; empty for a JSONL graph, which keeps them). With
/// `committed` false only working-tree deletions are reported — the lane
/// sets it when its corpus is not HEAD-anchored, because a union corpus
/// already returns every historical version and a snapshot store has no
/// commits.
#[must_use]
pub fn deleted_symbols_named<'r>(
    records: &'r [GraphRecord],
    retired_nodes: &'r [GraphRecord],
    name: &str,
    index: &RepositoryIndex,
    committed: bool,
) -> Vec<DeletedSymbol<'r>> {
    deleted_symbols_matching(records, retired_nodes, |n| n == name, index, committed)
}

/// Every deleted symbol whose name satisfies `matches`, one per record ID.
///
/// The predicate form of [`deleted_symbols_named`], used by the partial-name
/// `eg query symbols` lane (issue #585): same sort order and the same
/// `records` / `retired_nodes` / `committed` contract.
#[must_use]
pub fn deleted_symbols_matching<'r>(
    records: &'r [GraphRecord],
    retired_nodes: &'r [GraphRecord],
    matches: impl Fn(&str) -> bool,
    index: &RepositoryIndex,
    committed: bool,
) -> Vec<DeletedSymbol<'r>> {
    let wanted = |kind: NodeKind, _: &str, name: Option<&str>| {
        kind == NodeKind::Symbol && name.is_some_and(&matches)
    };
    deleted_code_matching(records, retired_nodes, wanted, index, committed)
}

/// Whether a version leads to HEAD, then its valid time.
type VersionRank = (bool, Option<chrono::DateTime<chrono::FixedOffset>>);

/// Every deleted code node whose kind, record ID and name satisfy `wanted`,
/// one per record ID.
///
/// The form of [`deleted_symbols_matching`] for any kind of code node.
pub(super) fn deleted_code_matching<'r>(
    records: &'r [GraphRecord],
    retired_nodes: &'r [GraphRecord],
    wanted: impl Fn(NodeKind, &str, Option<&str>) -> bool,
    index: &RepositoryIndex,
    committed: bool,
) -> Vec<DeletedSymbol<'r>> {
    let evicted = crate::repo_evict::active_eviction_tombstoned_ids(records);
    let retired = super::as_of::worktree_retired_code_ids(records);
    let off_head: HashSet<String> = if committed {
        super::as_of::non_head_current_record_ids(records, index)
    } else {
        HashSet::new()
    };
    let repo_heads = super::as_of::collect_repo_heads(records);
    let committed_at_head = if committed {
        super::as_of::committed_at_head_ids(records, index)
    } else {
        HashSet::new()
    };

    let mut tombstone_of: HashMap<&str, &str> = HashMap::new();
    for record in records {
        if let GraphRecord::Tombstone { id, deleted_id, .. } = record {
            tombstone_of.insert(deleted_id.as_str(), id.as_str());
        }
    }

    let lines = if committed {
        lines_to_head(records, index)
    } else {
        BTreeMap::new()
    };

    // The last recorded version per deleted ID: one that leads to HEAD before
    // one of another branch (issue #838), then latest valid time, then latest
    // write. Valid time leads because a `--graph` JSONL is written
    // with sorted lines, so position alone says nothing about recency there.
    let mut latest: BTreeMap<&str, (usize, &'r GraphRecord, VersionRank)> = BTreeMap::new();
    for (i, record) in records.iter().chain(retired_nodes).enumerate() {
        let GraphRecord::Node {
            kind,
            id,
            name: node_name,
            temporal,
            valid_time,
            ..
        } = record
        else {
            continue;
        };
        if !wanted(*kind, id, node_name.as_deref()) || evicted.contains(id.as_str()) {
            continue;
        }
        if !retired.contains(id.as_str()) && !off_head.contains(id.as_str()) {
            continue;
        }
        let vt = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        let on_line = temporal.as_ref().is_none_or(|t| {
            lines
                .get(&index.owner_of(id))
                .is_none_or(|line| line.contains(&t.git_commit))
        });
        // A version with no valid time sorts before every dated one.
        let rank = (on_line, vt);
        if latest
            .get(id.as_str())
            .is_none_or(|(prev_i, _, prev)| (rank, i) > (*prev, *prev_i))
        {
            latest.insert(id.as_str(), (i, record, rank));
        }
    }

    latest
        .into_iter()
        .map(|(id, (_, record, _))| {
            let refresh = || SymbolDeletion {
                basis: DeletionBasis::Refresh,
                deleted_in_commit: None,
                deleted_at: None,
                scanned_head_commit: scanned_head(id, index, &repo_heads),
                tombstone_record_id: tombstone_of.get(id).map(|t| (*t).to_owned()),
                note: DeletionBasis::Refresh.note(),
            };
            let deletion = if !retired.contains(id) {
                committed_deletion(records, record, index, &lines)
            } else if committed && !committed_at_head.contains(id) {
                // A refresh that also caught history up (ADR 0012) replayed
                // the removing commit: name it, as a fresh `eg init` would.
                // A symbol the committed HEAD still has (for example kept by
                // a merge after a side branch removed it) left only the
                // working tree, and a removal no commit records stays
                // `refresh`.
                Some(committed_deletion(records, record, index, &lines))
                    .filter(|d| d.basis == DeletionBasis::Commit)
                    .unwrap_or_else(refresh)
            } else {
                refresh()
            };
            DeletedSymbol { record, deletion }
        })
        .collect()
}

/// The HEAD the refreshed working tree sat on: the owning
/// repository's HEAD, or — when the retired symbol's containment edges were
/// retired with it, so no owner resolves — the store's HEAD when it holds
/// exactly one repository. Never guessed across several repositories.
fn scanned_head(
    id: &str,
    index: &RepositoryIndex,
    repo_heads: &HashMap<&str, &str>,
) -> Option<String> {
    let head = match index.owner_of(id) {
        Some(repo) => repo_heads.get(repo).copied(),
        None if repo_heads.len() == 1 => repo_heads.values().next().copied(),
        None => None,
    };
    head.map(str::to_owned)
}

/// The commits that lead to the HEAD of each repository.
///
/// None for a repository whose working tree was scanned at a HEAD that is not
/// indexed: `eg refresh` on a branch that left the recorded history replays
/// nothing, so the newest recorded commit may be one of another branch.
fn lines_to_head<'r>(
    records: &'r [GraphRecord],
    index: &'r RepositoryIndex,
) -> BTreeMap<Option<&'r str>, HistoryLine<'r>> {
    let heads = super::as_of::collect_anchor_heads(records, index);
    let mut lines = repository_lines(records, index);
    lines.retain(|owner, line| {
        owner
            .and_then(|repo| heads.get(repo))
            .is_none_or(|head| *head == line.anchor)
    });
    lines
}

/// The removing commit of a code node absent at HEAD: the last event of its
/// lifeline over the commits that lead to HEAD. `absent_at_head` when that
/// event is not a removal.
fn committed_deletion(
    records: &[GraphRecord],
    record: &GraphRecord,
    index: &RepositoryIndex,
    lines: &BTreeMap<Option<&str>, HistoryLine<'_>>,
) -> SymbolDeletion {
    let kind = match record {
        GraphRecord::Node { kind, .. } => *kind,
        GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => NodeKind::Symbol,
    };
    let id = record.id();
    let owner = index.owner_of(id);
    let removal = lines
        .get(&owner)
        .and_then(|line| code_lifeline(records, index, kind, id, owner, Some(line)).ok())
        .and_then(|events| events.into_iter().last())
        .filter(|event| event.event_type == super::LifelineEventKind::Removed);
    removal.map_or(SymbolDeletion::absent_at_head(), |event| SymbolDeletion {
        basis: DeletionBasis::Commit,
        deleted_in_commit: Some(event.commit),
        deleted_at: Some(event.valid_time).filter(|vt| !vt.is_empty()),
        scanned_head_commit: None,
        tombstone_record_id: None,
        note: DeletionBasis::Commit.note(),
    })
}
