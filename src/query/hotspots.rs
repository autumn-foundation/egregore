//! `eg query hotspots`: rank live callables by how often they change times how
//! complex they are.
//!
//! Issues #128 (`eg query churn`) and #162 (`eg query complexity`) shipped the
//! two halves of the classic code-hotspot signal and left the fusion out of
//! scope. This lane is that fusion, at symbol granularity instead of file
//! granularity, over a `scan-history` temporal store:
//!
//! - `change_count`: commits at which the symbol's recorded body differs from
//!   **every** parent snapshot present in the store. A commit with no parent
//!   snapshot introduces the symbol and is not a change. A merge counts only
//!   when its body matches none of its parents (the merge itself wrote new
//!   content), so a branch edit is never counted twice.
//! - `complexity`: the source-derived structural complexity (#162) of the
//!   symbol's snapshot at the anchor commit.
//! - `hotspot_score = change_count x complexity` (saturating).
//!
//! The anchor is the current commit per repository (the stamped HEAD when it
//! is indexed, else the newest indexed commit), the same anchor `eg query
//! recency` and `eg query churn` use, never wall-clock time. Only the anchor
//! and its ancestors count (issue #795). Only symbols with
//! a snapshot at their repository's anchor are live; a symbol deleted before
//! the anchor never ranks. A score of `0` (never changed after introduction)
//! is not a hotspot and never ranks.
//!
//! Each row also carries the complexity the symbol was introduced with and
//! the growth since, so a reader can tell a hotspot that is getting worse from
//! one that was always dense.
//!
//! Ordering is byte-stable: `hotspot_score` descending, then `change_count`
//! descending, then `complexity` descending, then `repo_relative_path`
//! ascending, then `record_id` ascending.

use std::collections::BTreeMap;

use super::held::{Held, Snaps};
use super::liveness::Liveness;
use super::window_anchor::{CommitFacts, HistoryLine, IndexedCommits, history_lines, is_zero};
use super::{CommitOrder, RepositoryIndex};
use crate::ir::{GraphRecord, NodeKind, SourceSpan};

/// Default `--limit` for `eg query hotspots`.
pub const HOTSPOTS_DEFAULT_LIMIT: usize = 20;

/// Maximum accepted `--limit` for `eg query hotspots`.
pub const HOTSPOTS_MAX_LIMIT: usize = 500;

/// The lane's standing disclaimer, carried on every answer.
pub const HOTSPOTS_DISCLAIMER: &str = "Leads, not proof: hotspot_score = commits that changed \
     the symbol's body x its structural complexity at the anchor commit. A high score \
     says where change and decision density meet, not that the code is wrong.";

/// The current commit a repository scope's hotspots are measured at.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct HotspotAnchor {
    /// Repository record ID; `None` groups rows the store topology cannot
    /// attribute (legacy records without repository containment).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Human-usable repository identity handle, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The stamped HEAD when it is indexed, else the newest indexed commit.
    pub commit_sha: String,
    /// Indexed commits of this repository that do not lead to the anchor: a
    /// line from before a force push, or a window with a gap after it. Their
    /// changes are not counted. Absent when there are none.
    #[serde(skip_serializing_if = "is_zero")]
    pub off_line_commit_count: usize,
}

impl HotspotAnchor {
    /// The anchor of `line`, the history of the repository scope `owner`.
    pub(super) fn new(
        index: &RepositoryIndex,
        owner: Option<&str>,
        line: &HistoryLine<'_>,
    ) -> Self {
        Self {
            repository_id: owner.map(ToOwned::to_owned),
            repository: owner
                .and_then(|o| index.display_of(o))
                .map(ToOwned::to_owned),
            commit_sha: line.anchor.to_owned(),
            off_line_commit_count: line.off_line_commit_count,
        }
    }
}

/// One ranked hotspot row.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct HotspotRow {
    /// 1-based rank position after the documented ordering.
    pub rank: usize,
    /// Stable record ID of the `Symbol` node (ADR-0004 identity).
    pub record_id: String,
    /// The symbol's qualified name at the anchor commit.
    pub symbol_name: String,
    /// The symbol kind (`function`, `method`, `test`).
    pub symbol_kind: String,
    /// Record schema version of the cited snapshot.
    pub schema_version: u32,
    /// Repository-relative file handle at the anchor commit.
    pub repo_relative_path: String,
    /// Source span at the anchor commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// `change_count x complexity`, saturating.
    pub hotspot_score: u64,
    /// Commits that changed the symbol's body after it was introduced.
    pub change_count: u32,
    /// Structural complexity at the anchor commit.
    pub complexity: u32,
    /// Structural complexity at the earliest recorded snapshot.
    pub introduced_complexity: u32,
    /// `complexity - introduced_complexity`; positive means the symbol grew
    /// more decision points while it churned.
    pub complexity_growth: i64,
    /// The most recent commit that changed the body.
    pub last_change_commit: String,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Human-usable repository identity handle, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// Deterministic hotspot ranking over a `scan-history` temporal store.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct HotspotReport {
    /// Documented ranking basis.
    pub ranking_basis: &'static str,
    /// Documented stable tie-break chain.
    pub tie_break: &'static str,
    /// How a change is counted.
    pub change_basis: &'static str,
    /// The limit the ranking was truncated to.
    pub limit: usize,
    /// Total ranked symbols before truncation.
    pub total_symbol_count: usize,
    /// Symbols returned after truncation.
    pub returned_symbol_count: usize,
    /// Whether `symbols` was truncated by `limit`.
    pub truncated: bool,
    /// The anchor commit per repository scope, sorted by repository record ID.
    pub anchors: Vec<HotspotAnchor>,
    /// Ranked rows, hottest first.
    pub symbols: Vec<HotspotRow>,
    /// Corpus this history-analysis lane read (issue #427).
    pub corpus_mode: &'static str,
    /// How the corpus mode was chosen: always `default` for this lane.
    pub corpus_mode_source: &'static str,
    /// One-line human description of the corpus that was read.
    pub corpus_disclaimer: String,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Errors returned by the hotspot query.
#[derive(thiserror::Error, Debug, Clone, Eq, PartialEq)]
pub enum HotspotError {
    /// No `Commit` node in scope: change counts are undefined over a
    /// current-tree-only scan.
    #[error("store has no commit history; run `eg scan-history` first")]
    NoHistory,
    /// Commits exist but no live callable with a complexity score changed
    /// after its introduction.
    #[error("no live callable with a complexity score changed after it was introduced")]
    NoMatch,
}

/// One recorded snapshot of a symbol at one commit.
struct Snap<'a> {
    body: &'a str,
    name: Option<&'a str>,
    symbol_kind: Option<&'a str>,
    path: Option<&'a str>,
    span: Option<SourceSpan>,
    schema_version: u32,
    complexity: Option<u32>,
}

/// Ranks live callables by `change_count x complexity` over the commit
/// history captured by `eg scan-history`. See the module docs for the
/// definitions and the ordering.
///
/// # Errors
///
/// [`HotspotError::NoHistory`] when no `Commit` node exists in scope, and
/// [`HotspotError::NoMatch`] when nothing scores above zero.
pub fn symbol_hotspots(
    records: &[GraphRecord],
    repo_id: Option<&str>,
    limit: usize,
) -> Result<HotspotReport, HotspotError> {
    symbol_hotspots_held(records, &Held::default(), repo_id, limit)
}

/// [`symbol_hotspots`] of snapshots that can stand for several commits.
///
/// # Errors
///
/// As [`symbol_hotspots`].
pub fn symbol_hotspots_held(
    records: &[GraphRecord],
    stands: &Held,
    repo_id: Option<&str>,
    limit: usize,
) -> Result<HotspotReport, HotspotError> {
    let index = RepositoryIndex::build(records);
    let is_owned =
        |id: &str| -> bool { repo_id.is_none_or(|r_id| index.owner_of(id) == Some(r_id)) };

    // Latest-write-wins (#421/#432): a tombstone followed by a later write of
    // the same id is stale, matching the embedded read. `tombstone_active`
    // rather than `deleted`, so an explicit tombstone still removes a symbol
    // that carries history snapshots.
    let tombstoned = Liveness::new(records).active_tombstoned_ids();

    let mut parent_map: BTreeMap<&str, &[String]> = BTreeMap::new();
    let mut commits_by_owner: BTreeMap<Option<&str>, IndexedCommits<'_>> = BTreeMap::new();
    let mut symbol_snaps: BTreeMap<&str, Snaps<'_, Snap>> = BTreeMap::new();

    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            name,
            symbol_kind,
            repo_relative_path,
            span,
            schema_version,
            summary,
            complexity,
            temporal: Some(t),
            ..
        } = record
        else {
            continue;
        };
        if tombstoned.contains(id.as_str()) || !is_owned(id) {
            continue;
        }
        match kind {
            NodeKind::Commit => {
                parent_map.insert(t.git_commit.as_str(), t.git_parent_commits.as_slice());
                commits_by_owner
                    .entry(index.owner_of(id))
                    .or_default()
                    .insert(t.git_commit.as_str(), CommitFacts::from(&**t));
            }
            NodeKind::Symbol => {
                let snaps = symbol_snaps.entry(id.as_str());
                snaps.or_insert_with(|| Snaps::new(stands, id)).insert(
                    t.git_commit.as_str(),
                    Snap {
                        body: summary.as_str(),
                        name: name.as_deref(),
                        symbol_kind: symbol_kind.as_deref(),
                        path: repo_relative_path.as_deref(),
                        span: *span,
                        schema_version: *schema_version,
                        complexity: *complexity,
                    },
                );
            }
            _ => {}
        }
    }

    if parent_map.is_empty() {
        return Err(HotspotError::NoHistory);
    }

    let commit_order = CommitOrder::build(records);
    let by_rank = |a: &&str, b: &&str| {
        commit_order
            .rank(a)
            .cmp(&commit_order.rank(b))
            .then_with(|| a.cmp(b))
    };

    let lines = history_lines(records, &commits_by_owner);
    let anchors = lines
        .iter()
        .map(|(owner, line)| HotspotAnchor::new(&index, *owner, line))
        .collect();

    let mut rows = Vec::new();
    for (sym_id, snaps) in &mut symbol_snaps {
        let owner = index.owner_of(sym_id);
        let Some(line) = lines.get(&owner) else {
            continue;
        };
        snaps.retain(|sha| line.contains(sha));
        // Live means present at the anchor: history replay writes no
        // tombstone for a deletion between commits.
        let Some(head) = snaps.get(line.anchor) else {
            continue;
        };
        let (Some(name), Some(kind), Some(path), Some(complexity)) =
            (head.name, head.symbol_kind, head.path, head.complexity)
        else {
            continue;
        };

        let mut changes: Vec<&str> = snaps
            .iter()
            .filter(|(sha, snap)| body_changed(parent_map.get(sha).copied(), snap.body, &*snaps))
            .map(|(sha, _)| sha)
            .collect();
        changes.sort_by(by_rank);
        let Some(&last_change) = changes.last() else {
            continue;
        };
        let change_count = u32::try_from(changes.len()).unwrap_or(u32::MAX);

        let introduced_complexity = snaps
            .iter()
            .map(|(sha, _)| sha)
            .min_by(by_rank)
            .and_then(|sha| snaps.get(sha))
            .and_then(|s| s.complexity)
            .unwrap_or(complexity);

        rows.push(HotspotRow {
            rank: 0,
            record_id: (*sym_id).to_owned(),
            symbol_name: name.to_owned(),
            symbol_kind: kind.to_owned(),
            schema_version: head.schema_version,
            repo_relative_path: path.to_owned(),
            span: head.span,
            hotspot_score: u64::from(change_count).saturating_mul(u64::from(complexity)),
            change_count,
            complexity,
            introduced_complexity,
            complexity_growth: i64::from(complexity) - i64::from(introduced_complexity),
            last_change_commit: last_change.to_owned(),
            repository_id: owner.map(ToOwned::to_owned),
            repository: owner
                .and_then(|o| index.display_of(o))
                .map(ToOwned::to_owned),
        });
    }

    if rows.is_empty() {
        return Err(HotspotError::NoMatch);
    }

    rows.sort_by(|a, b| {
        b.hotspot_score
            .cmp(&a.hotspot_score)
            .then_with(|| b.change_count.cmp(&a.change_count))
            .then_with(|| b.complexity.cmp(&a.complexity))
            .then_with(|| a.repo_relative_path.cmp(&b.repo_relative_path))
            .then_with(|| a.record_id.cmp(&b.record_id))
    });
    for (position, row) in rows.iter_mut().enumerate() {
        row.rank = position + 1;
    }
    let total_symbol_count = rows.len();
    rows.truncate(limit);

    let (corpus_mode, corpus_mode_source, corpus_disclaimer) =
        super::disclose_corpus(records, super::CorpusMode::Union);

    Ok(HotspotReport {
        ranking_basis: "change_count_x_complexity",
        tie_break: "hotspot_score_desc,change_count_desc,complexity_desc,repo_relative_path_asc,record_id_asc",
        change_basis: "commits whose recorded body differs from every parent snapshot; introductions are not changes",
        limit,
        total_symbol_count,
        returned_symbol_count: rows.len(),
        truncated: total_symbol_count > rows.len(),
        anchors,
        symbols: rows,
        corpus_mode: corpus_mode.as_str(),
        corpus_mode_source: corpus_mode_source.as_str(),
        corpus_disclaimer,
        disclaimer: HOTSPOTS_DISCLAIMER,
    })
}

/// Whether a snapshot is a change: at least one parent snapshot exists and the
/// body differs from every parent snapshot that exists. No parent snapshot
/// means the commit introduced the symbol, which is not a change.
fn body_changed(parents: Option<&[String]>, body: &str, snaps: &Snaps<'_, Snap>) -> bool {
    let mut present = parents
        .unwrap_or_default()
        .iter()
        .filter_map(|p| snaps.get(p.as_str()))
        .peekable();
    present.peek().is_some() && present.all(|parent| parent.body != body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::TemporalMetadata;

    fn temporal(sha: &str, parents: &[&str]) -> TemporalMetadata {
        TemporalMetadata {
            git_commit: sha.to_owned(),
            git_parent_commits: parents.iter().map(|&p| p.to_owned()).collect(),
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        }
    }

    fn commit(sha: &str, parents: &[&str]) -> GraphRecord {
        GraphRecord::node(
            format!("commit:{sha}"),
            NodeKind::Commit,
            None,
            None,
            Some(sha.to_owned()),
            format!("commit {sha}"),
        )
        .with_temporal(temporal(sha, parents))
    }

    fn snap(id: &str, sha: &str, body: &str, complexity: u32) -> GraphRecord {
        let mut node = GraphRecord::node(
            id.to_owned(),
            NodeKind::Symbol,
            Some(format!("src/{id}.rs")),
            None,
            Some(id.to_owned()),
            body.to_owned(),
        )
        .with_temporal(temporal(sha, &[]));
        if let GraphRecord::Node {
            symbol_kind,
            complexity: score,
            ..
        } = &mut node
        {
            *symbol_kind = Some("function".to_owned());
            *score = Some(complexity);
        }
        node
    }

    fn linear() -> Vec<GraphRecord> {
        vec![
            commit("c1", &[]),
            commit("c2", &["c1"]),
            commit("c3", &["c2"]),
        ]
    }

    #[test]
    fn introduction_is_not_a_change_and_unchanged_code_never_ranks() {
        let mut records = linear();
        for sha in ["c1", "c2", "c3"] {
            records.push(snap("cold", sha, "same", 9));
        }
        assert_eq!(
            symbol_hotspots(&records, None, 10),
            Err(HotspotError::NoMatch)
        );
    }

    #[test]
    fn score_is_changes_times_anchor_complexity_with_growth() {
        let mut records = linear();
        records.push(snap("hot", "c1", "a", 2));
        records.push(snap("hot", "c2", "b", 3));
        records.push(snap("hot", "c3", "c", 5));
        let out = symbol_hotspots(&records, None, 10).expect("ranks");
        let row = &out.symbols[0];
        assert_eq!(
            (row.change_count, row.complexity, row.hotspot_score),
            (2, 5, 10)
        );
        assert_eq!((row.introduced_complexity, row.complexity_growth), (2, 3));
        assert_eq!(row.last_change_commit, "c3");
    }

    #[test]
    fn symbol_absent_at_anchor_never_ranks() {
        let mut records = linear();
        records.push(snap("gone", "c1", "a", 4));
        records.push(snap("gone", "c2", "b", 4));
        assert_eq!(
            symbol_hotspots(&records, None, 10),
            Err(HotspotError::NoMatch)
        );
    }

    #[test]
    fn merge_does_not_count_a_branch_edit_twice() {
        // c1 -> c2 (edit) ; c1 -> c3 (no edit) ; c4 merges c2 + c3 keeping c2's body.
        let mut records = vec![
            commit("c1", &[]),
            commit("c2", &["c1"]),
            commit("c3", &["c1"]),
            commit("c4", &["c2", "c3"]),
        ];
        records.push(snap("f", "c1", "a", 2));
        records.push(snap("f", "c2", "b", 2));
        records.push(snap("f", "c3", "a", 2));
        records.push(snap("f", "c4", "b", 2));
        let out = symbol_hotspots(&records, None, 10).expect("ranks");
        assert_eq!(out.symbols[0].change_count, 1);
        assert_eq!(out.symbols[0].last_change_commit, "c2");
    }

    #[test]
    fn merge_that_writes_new_content_counts_once() {
        let mut records = vec![
            commit("c1", &[]),
            commit("c2", &["c1"]),
            commit("c3", &["c1"]),
            commit("c4", &["c2", "c3"]),
        ];
        records.push(snap("f", "c1", "a", 2));
        records.push(snap("f", "c2", "b", 2));
        records.push(snap("f", "c3", "c", 2));
        records.push(snap("f", "c4", "d", 2));
        let out = symbol_hotspots(&records, None, 10).expect("ranks");
        assert_eq!(out.symbols[0].change_count, 3);
    }

    #[test]
    fn ordering_breaks_ties_on_changes_then_complexity_then_path() {
        let mut records = linear();
        // a: 2 changes x 3 = 6 ; b: 1 change x 6 = 6 ; c: 2 x 3 = 6 (path after a)
        for (id, bodies, cx) in [
            ("a", ["1", "2", "3"], 3),
            ("b", ["1", "1", "2"], 6),
            ("c", ["1", "2", "3"], 3),
        ] {
            for (sha, body) in ["c1", "c2", "c3"].into_iter().zip(bodies) {
                records.push(snap(id, sha, body, cx));
            }
        }
        let out = symbol_hotspots(&records, None, 10).expect("ranks");
        let order: Vec<&str> = out.symbols.iter().map(|r| r.record_id.as_str()).collect();
        assert_eq!(order, ["a", "c", "b"]);
        assert!(out.symbols.iter().all(|r| r.hotspot_score == 6));
    }

    #[test]
    fn ranking_ignores_record_order() {
        let mut records = linear();
        for (id, bodies) in [("x", ["1", "2", "3"]), ("y", ["1", "2", "2"])] {
            for (sha, body) in ["c1", "c2", "c3"].into_iter().zip(bodies) {
                records.push(snap(id, sha, body, 2));
            }
        }
        let forward = symbol_hotspots(&records, None, 10).expect("ranks");
        records.reverse();
        let backward = symbol_hotspots(&records, None, 10).expect("ranks");
        assert_eq!(forward, backward);
    }

    fn tombstone(id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("tombstone:{id}"),
            schema_version: 1,
            deleted_id: id.to_owned(),
            summary: String::new(),
            producer: None,
        }
    }

    #[test]
    fn active_tombstone_removes_a_symbol_and_a_later_rewrite_revives_it() {
        let mut records = linear();
        for (sha, body) in [("c1", "a"), ("c2", "b"), ("c3", "c")] {
            records.push(snap("f", sha, body, 2));
        }
        records.push(tombstone("f"));
        assert_eq!(
            symbol_hotspots(&records, None, 10),
            Err(HotspotError::NoMatch)
        );
        // Re-ingested history after the tombstone makes it stale.
        for (sha, body) in [("c1", "a"), ("c2", "b"), ("c3", "c")] {
            records.push(snap("f", sha, body, 2));
        }
        let out = symbol_hotspots(&records, None, 10).expect("revived symbol ranks");
        assert_eq!(out.symbols[0].record_id, "f");
    }

    #[test]
    fn no_commits_is_no_history() {
        let records = vec![snap("f", "c1", "a", 2)];
        assert_eq!(
            symbol_hotspots(&records, None, 10),
            Err(HotspotError::NoHistory)
        );
    }

    #[test]
    fn symbols_without_a_complexity_score_never_rank() {
        let mut records = linear();
        for (sha, body) in [("c1", "a"), ("c2", "b"), ("c3", "c")] {
            let mut node = snap("py", sha, body, 1);
            if let GraphRecord::Node { complexity, .. } = &mut node {
                *complexity = None;
            }
            records.push(node);
        }
        assert_eq!(
            symbol_hotspots(&records, None, 10),
            Err(HotspotError::NoMatch)
        );
    }
}
