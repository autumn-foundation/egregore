//! `eg query drift-reach`: rank semantically drifted symbols by how many
//! callers their drift can reach.
//!
//! A read-time JOIN of two lanes that never met: semantic drift
//! (`eg query drift`, over the `SemanticDrift` records of a graph file) and the transitive inbound call closure (`eg query
//! transitive-callers`, issue #139). `eg query drift` answers "which symbols
//! changed meaning the most?"; this lane answers the follow-up an agent
//! actually needs: "which of those meaning changes can reach the most code,
//! and which callers should I re-test first?"
//!
//! # Spec
//!
//! For every drifted target symbol `s` still live in the walk corpus:
//!
//! ```text
//! reach_weight(s) = max_drift_score(s) × transitive_caller_count(s)
//! ```
//!
//! where `max_drift_score` is the largest score among the live `SemanticDrift`
//! records targeting `s`, and `transitive_caller_count` is the number of
//! distinct nodes reaching `s` over inbound `CALLS`/`REFERENCES` edges within
//! `max_depth` hops — exactly the row count `eg query transitive-callers`
//! returns for the same anchor and bound (the walk is reused, not re-derived).
//!
//! Invariants (pinned by tests):
//!
//! - **I1 live targets only.** Every ranked row's target is a live record in
//!   the walk corpus; a drift whose target is absent there is reported under
//!   `absent_targets`, never ranked and never given a fabricated zero reach.
//! - **I2 partition.** Every distinct live drift record lands in exactly one
//!   place: a ranked row's `drift_record_ids`, an `absent_targets` entry, or
//!   `invalid_scores_skipped`. Their sizes sum to `total_drift_records`.
//! - **I3 total order.** Rows sort by `reach_weight` descending, then
//!   `transitive_caller_count` descending, then `max_drift_score` descending,
//!   then target record ID ascending (`f64::total_cmp`), so no two rows can swap
//!   across runs. Only finite, non-negative scores are admitted, so every
//!   weight is finite and `>= 0`.
//! - **I4 resolution tally.** `callers_by_path_resolution` sums to
//!   `transitive_caller_count`: every caller is counted under the weakest call
//!   resolution on its shortest path, so ambiguous/unresolved leads are visible
//!   rather than silently mixed into the reach.
//! - **I5 retest leads.** `retest_first` is the nearest `callers_per_row`
//!   callers in `(hop, record_id)` order — a prefix of the transitive-callers
//!   row order, never a re-ranking.
//!
//! Mints no edge, adds no node kind, edge label, or trust class. Pure and
//! deterministic: no I/O, no wall clock, byte-identical across runs.

use std::collections::BTreeMap;

use serde::Serialize;

use super::liveness::Liveness;
use super::transitive_callers::InboundCalls;
use super::{RepositoryIndex, TransitiveCallerRow, semantic_drift};
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, SourceSpan};

/// Always-present advisory carried on every `drift-reach` answer.
pub const DRIFT_REACH_DISCLAIMER: &str = "Rows are re-test PRIORITIZATION LEADS: a SemanticDrift \
score is an embedding-distance measurement between two versions of a symbol, never proof its \
behavior changed, and a caller is a call path that exists in the graph, never proof that caller \
breaks. reach_weight = max_drift_score x transitive_caller_count ranks where a meaning change could \
travel furthest; absence of drift or of callers is not proof of safety.";

/// Default `--max-depth` for the caller walk (matches `transitive-callers`).
pub const DRIFT_REACH_DEFAULT_MAX_DEPTH: usize = 5;
/// Default ranked-row cap.
pub const DRIFT_REACH_DEFAULT_LIMIT: usize = 20;
/// Maximum ranked-row cap.
pub const DRIFT_REACH_MAX_LIMIT: usize = 500;
/// Default number of `retest_first` callers listed per row.
pub const DRIFT_REACH_DEFAULT_CALLERS_PER_ROW: usize = 5;
/// Maximum number of `retest_first` callers listed per row.
pub const DRIFT_REACH_MAX_CALLERS_PER_ROW: usize = 50;

/// Options for [`drift_reach`].
#[derive(Debug, Clone, Copy)]
pub struct DriftReachOptions<'q> {
    /// Restrict drift records to one repository record ID.
    pub repo_scope: Option<&'q str>,
    /// Hop bound for the inbound caller walk (`>= 1`).
    pub max_depth: usize,
    /// Maximum ranked rows (`1..=DRIFT_REACH_MAX_LIMIT`).
    pub limit: usize,
    /// Callers listed under `retest_first` per row
    /// (`0..=DRIFT_REACH_MAX_CALLERS_PER_ROW`).
    pub callers_per_row: usize,
}

/// Stable machine-readable failures of [`drift_reach`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum DriftReachError {
    /// The (scoped) corpus holds no live `SemanticDrift` record.
    NoDrift {
        /// Human-readable cause ([`super::NO_DRIFT_RECORDS_MESSAGE`]).
        message: String,
    },
    /// The store has no vectors, so it cannot know of a drift.
    NoVectors {
        /// Human-readable cause ([`super::NO_VECTORS_MESSAGE`]).
        message: String,
    },
    /// `--max-depth` was zero.
    InvalidMaxDepth {
        /// The rejected value.
        max_depth: usize,
    },
    /// `--limit` was outside `1..=DRIFT_REACH_MAX_LIMIT`.
    InvalidLimit {
        /// The rejected value.
        limit: usize,
        /// Inclusive upper bound.
        max: usize,
    },
    /// `--callers-per-row` exceeded `DRIFT_REACH_MAX_CALLERS_PER_ROW`.
    InvalidCallersPerRow {
        /// The rejected value.
        callers_per_row: usize,
        /// Inclusive upper bound.
        max: usize,
    },
}

impl DriftReachError {
    /// CLI exit code: `2` for an absent capability, `1` for malformed input.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::NoDrift { .. } | Self::NoVectors { .. } => 2,
            Self::InvalidMaxDepth { .. }
            | Self::InvalidLimit { .. }
            | Self::InvalidCallersPerRow { .. } => 1,
        }
    }
}

/// Callers counted under the weakest call resolution on their shortest path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CallersByPathResolution {
    /// Every `CALLS` step on the path is `resolved`.
    pub resolved: usize,
    /// The weakest step is `ambiguous`.
    pub ambiguous: usize,
    /// The weakest step is `unresolved` (or an unresolved trait dispatch).
    pub unresolved: usize,
    /// No step carries the call-resolution contract (e.g. a `REFERENCES`
    /// chain or a pre-#152 edge).
    pub unlabeled: usize,
}

/// One nearest caller to re-test first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetestLead {
    /// Caller record ID.
    pub record_id: String,
    /// Caller node kind.
    pub kind: String,
    /// Caller name, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Repo-relative path, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_relative_path: Option<String>,
    /// Source span, when recorded.
    pub span: Option<SourceSpan>,
    /// Shortest hop distance to the drifted symbol (`>= 1`).
    pub hop: usize,
    /// Weakest call resolution on the shortest path, when labeled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_resolution: Option<&'static str>,
}

/// One ranked drifted symbol.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DriftReachRow {
    /// 1-based rank in the total order (I3).
    pub rank: usize,
    /// Drifted symbol record ID (live in the walk corpus, I1).
    pub target_record_id: String,
    /// Drifted symbol node kind.
    pub kind: String,
    /// Drifted symbol name, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Repo-relative path, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_relative_path: Option<String>,
    /// Source span in the walk corpus, when recorded.
    pub span: Option<SourceSpan>,
    /// Owning repository record ID, when resolvable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Largest score among this symbol's drift records.
    pub max_drift_score: f64,
    /// Number of distinct drift records targeting this symbol.
    pub drift_count: usize,
    /// The drift records, score descending then ID ascending.
    pub drift_record_ids: Vec<String>,
    /// Callers at hop 1.
    pub direct_caller_count: usize,
    /// Distinct callers within `max_depth` hops.
    pub transitive_caller_count: usize,
    /// Callers that exist beyond `max_depth` and were counted, not walked.
    pub callers_beyond_max_depth: usize,
    /// `max_drift_score × transitive_caller_count`.
    pub reach_weight: f64,
    /// I4 tally; sums to `transitive_caller_count`.
    pub callers_by_path_resolution: CallersByPathResolution,
    /// I5 nearest callers to re-test first.
    pub retest_first: Vec<RetestLead>,
}

/// A drifted target that is not live in the walk corpus (I1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AbsentDriftTarget {
    /// The target record ID the drift records name.
    pub target_record_id: String,
    /// The drift records naming it, ID ascending.
    pub drift_record_ids: Vec<String>,
}

/// Structured `drift-reach` answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DriftReach {
    /// Hop bound used for every caller walk.
    pub max_depth: usize,
    /// `retest_first` cap used for every row.
    pub callers_per_row: usize,
    /// Distinct live drift records considered (after `--repo` scoping).
    pub total_drift_records: usize,
    /// Distinct drifted symbols live in the walk corpus (pre-truncation).
    pub total_drifted_symbols: usize,
    /// Whether `--limit` cut the ranked rows.
    pub truncated: bool,
    /// Ranked rows (I3).
    pub rows: Vec<DriftReachRow>,
    /// Drift targets not live in the walk corpus, target ID ascending.
    pub absent_targets: Vec<AbsentDriftTarget>,
    /// Drift records whose score is non-finite or negative, ID ascending.
    pub invalid_scores_skipped: Vec<String>,
    /// Stable advisory codes (`no_live_drift_targets`).
    pub diagnostics: Vec<&'static str>,
    /// Always-present advisory.
    pub disclaimer: &'static str,
}

/// Ranks drifted symbols by how many callers their drift can reach.
///
/// `drift_records` is the corpus the `SemanticDrift` records are read from
/// (normally the full history-inclusive view, since drift records anchor to
/// past commit pairs); `walk_records` is the corpus the caller walk runs over
/// (normally the HEAD-anchored view, so reach counts callers that exist NOW).
/// `index` attributes drift records to repositories for `repo_scope`.
///
/// # Errors
///
/// [`DriftReachError::NoDrift`] when the (scoped) corpus has no live drift
/// record; an `Invalid*` variant for an out-of-range option.
pub fn drift_reach(
    drift_records: &[GraphRecord],
    walk_records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &DriftReachOptions<'_>,
) -> Result<DriftReach, DriftReachError> {
    validate_options(options)?;

    // ── collect distinct live drift records (max score per ID) ───────────────
    let liveness = Liveness::new(drift_records);
    let mut drifts_from: BTreeMap<&str, &str> = BTreeMap::new();
    for record in drift_records {
        if let GraphRecord::Edge {
            label: EdgeLabel::DriftsFrom,
            source,
            target,
            ..
        } = record
        {
            drifts_from
                .entry(source.as_str())
                .or_insert(target.as_str());
        }
    }
    // drift ID -> (score, target ID). A drift ID recurring across temporal
    // versions keeps its maximum score (total order, so deterministic).
    let mut drifts: BTreeMap<&str, (f64, &str)> = BTreeMap::new();
    for record in drift_records {
        let Some(drift) = semantic_drift(record) else {
            continue;
        };
        let id = record.id();
        if liveness.deleted(id) {
            continue;
        }
        if let Some(repo) = options.repo_scope
            && index.owner_of(id) != Some(repo)
        {
            continue;
        }
        let target = drifts_from
            .get(id)
            .copied()
            .unwrap_or(drift.target_record_id.as_str());
        drifts
            .entry(id)
            .and_modify(|(score, _)| {
                if drift.score.total_cmp(score).is_gt() {
                    *score = drift.score;
                }
            })
            .or_insert((drift.score, target));
    }
    if drifts.is_empty() {
        return Err(DriftReachError::NoDrift {
            message: super::NO_DRIFT_RECORDS_MESSAGE.to_owned(),
        });
    }
    let total_drift_records = drifts.len();

    // ── group by target, split off invalid scores ────────────────────────────
    let mut invalid_scores_skipped: Vec<String> = Vec::new();
    let mut by_target: BTreeMap<&str, Vec<(&str, f64)>> = BTreeMap::new();
    for (&id, &(score, target)) in &drifts {
        if score.is_finite() && score >= 0.0 {
            by_target.entry(target).or_default().push((id, score));
        } else {
            invalid_scores_skipped.push(id.to_owned());
        }
    }

    // ── walk callers once per distinct target ────────────────────────────────
    let mut rows: Vec<DriftReachRow> = Vec::new();
    let mut absent_targets: Vec<AbsentDriftTarget> = Vec::new();
    let callers = InboundCalls::new(walk_records);
    for (target, mut members) in by_target {
        members.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let Some(walk) = callers.walk(target, options.max_depth) else {
            let mut ids: Vec<String> = members.iter().map(|(id, _)| (*id).to_owned()).collect();
            ids.sort();
            absent_targets.push(AbsentDriftTarget {
                target_record_id: target.to_owned(),
                drift_record_ids: ids,
            });
            continue;
        };
        let max_drift_score = members[0].1;
        let transitive_caller_count = walk.rows.len();
        #[allow(clippy::cast_precision_loss)]
        let reach_weight = max_drift_score * transitive_caller_count as f64;
        let (kind, name, path, span) = node_handle(walk.anchor);
        rows.push(DriftReachRow {
            rank: 0,
            target_record_id: target.to_owned(),
            kind,
            name,
            repo_relative_path: path,
            span,
            repository_id: index.owner_of(target).map(str::to_owned),
            max_drift_score,
            drift_count: members.len(),
            drift_record_ids: members.iter().map(|(id, _)| (*id).to_owned()).collect(),
            direct_caller_count: walk.rows.iter().filter(|r| r.hop == 1).count(),
            transitive_caller_count,
            callers_beyond_max_depth: walk.truncation.as_ref().map_or(0, |t| t.dropped_total),
            reach_weight,
            callers_by_path_resolution: tally_resolutions(&walk.rows),
            retest_first: walk
                .rows
                .iter()
                .take(options.callers_per_row)
                .map(retest_lead)
                .collect(),
        });
    }

    // ── I3 total order, rank, truncate ───────────────────────────────────────
    rows.sort_by(|a, b| {
        b.reach_weight
            .total_cmp(&a.reach_weight)
            .then_with(|| b.transitive_caller_count.cmp(&a.transitive_caller_count))
            .then_with(|| b.max_drift_score.total_cmp(&a.max_drift_score))
            .then_with(|| a.target_record_id.cmp(&b.target_record_id))
    });
    let total_drifted_symbols = rows.len();
    let truncated = rows.len() > options.limit;
    rows.truncate(options.limit);
    for (index, row) in rows.iter_mut().enumerate() {
        row.rank = index + 1;
    }

    let mut diagnostics = Vec::new();
    if total_drifted_symbols == 0 {
        diagnostics.push("no_live_drift_targets");
    }

    Ok(DriftReach {
        max_depth: options.max_depth,
        callers_per_row: options.callers_per_row,
        total_drift_records,
        total_drifted_symbols,
        truncated,
        rows,
        absent_targets,
        invalid_scores_skipped,
        diagnostics,
        disclaimer: DRIFT_REACH_DISCLAIMER,
    })
}

const fn validate_options(options: &DriftReachOptions<'_>) -> Result<(), DriftReachError> {
    if options.max_depth == 0 {
        return Err(DriftReachError::InvalidMaxDepth { max_depth: 0 });
    }
    if options.limit == 0 || options.limit > DRIFT_REACH_MAX_LIMIT {
        return Err(DriftReachError::InvalidLimit {
            limit: options.limit,
            max: DRIFT_REACH_MAX_LIMIT,
        });
    }
    if options.callers_per_row > DRIFT_REACH_MAX_CALLERS_PER_ROW {
        return Err(DriftReachError::InvalidCallersPerRow {
            callers_per_row: options.callers_per_row,
            max: DRIFT_REACH_MAX_CALLERS_PER_ROW,
        });
    }
    Ok(())
}

type NodeHandle = (String, Option<String>, Option<String>, Option<SourceSpan>);

fn node_handle(record: &GraphRecord) -> NodeHandle {
    match record {
        GraphRecord::Node {
            kind,
            name,
            repo_relative_path,
            span,
            ..
        } => (
            kind.as_str().to_owned(),
            name.clone(),
            repo_relative_path.clone(),
            *span,
        ),
        _ => ("edge".to_owned(), None, None, None),
    }
}

fn retest_lead(row: &TransitiveCallerRow<'_>) -> RetestLead {
    let (kind, name, repo_relative_path, span) = node_handle(row.record);
    RetestLead {
        record_id: row.record.id().to_owned(),
        kind,
        name,
        repo_relative_path,
        span,
        hop: row.hop,
        path_resolution: row.path_resolution.map(CallResolution::as_str),
    }
}

fn tally_resolutions(rows: &[TransitiveCallerRow<'_>]) -> CallersByPathResolution {
    let mut tally = CallersByPathResolution::default();
    for row in rows {
        match row.path_resolution {
            Some(CallResolution::Resolved) => tally.resolved += 1,
            Some(CallResolution::Ambiguous) => tally.ambiguous += 1,
            Some(CallResolution::Unresolved | CallResolution::UnresolvedDispatch) => {
                tally.unresolved += 1;
            }
            None => tally.unlabeled += 1,
        }
    }
    tally
}
