//! `eg query load-bearing`: rank files by how much of the codebase rests on
//! them.
//!
//! Joins the file sizes the extractor already stamps on every `File` node
//! (its span) with the cross-file dependency edges the code graph already
//! holds. Per file:
//!
//! - `lines` / `bytes`: the file span's `end_line` / `end_byte`;
//! - `symbol_count`: live `Symbol` nodes at the same repository and path;
//! - `fan_in_files`: distinct other files of the same repository holding the
//!   source of a counted edge whose target lives in this file;
//! - `load = lines x fan_in_files` (saturating).
//!
//! Every measure is a source-derived code fact; the ranking is a lead for
//! where a change is both large and widely felt, never proof of breakage.
//! Ordering is byte-stable: the chosen key descending, then path ascending,
//! then file record ID ascending.

use std::collections::{BTreeMap, BTreeSet};

use super::RepositoryIndex;
use super::liveness::Liveness;
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, NodeKind};

/// Default `--limit` for `eg query load-bearing`.
pub const LOAD_BEARING_DEFAULT_LIMIT: usize = 20;

/// Maximum accepted `--limit` for `eg query load-bearing`.
pub const LOAD_BEARING_MAX_LIMIT: usize = 500;

/// Default `--dependents-per-row`.
pub const LOAD_BEARING_DEFAULT_DEPENDENTS_PER_ROW: usize = 5;

/// Maximum accepted `--dependents-per-row`.
pub const LOAD_BEARING_MAX_DEPENDENTS_PER_ROW: usize = 50;

/// The lane's standing disclaimer, carried on every answer.
pub const LOAD_BEARING_DISCLAIMER: &str = "Leads, not proof: load = lines x distinct dependent \
     files, counted from extracted code edges. A high load means a change here is large and \
     widely referenced in the graph, not that it will break anything.";

/// The key `eg query load-bearing` ranks by.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum LoadBearingSort {
    /// `lines x fan_in_files` (the default).
    #[default]
    Load,
    /// The file span's last line.
    Lines,
    /// The file span's end byte.
    Bytes,
    /// Live symbols defined at the file's path.
    Symbols,
    /// Distinct dependent files.
    FanIn,
}

impl LoadBearingSort {
    /// Stable wire name, echoed as `ranking_basis`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Lines => "lines",
            Self::Bytes => "bytes",
            Self::Symbols => "symbols",
            Self::FanIn => "fan_in",
        }
    }

    const fn key(self, row: &LoadBearingRow) -> u64 {
        match self {
            Self::Load => row.load,
            Self::Lines => row.lines,
            Self::Bytes => row.bytes,
            Self::Symbols => row.symbol_count as u64,
            Self::FanIn => row.fan_in_files as u64,
        }
    }
}

/// Options for [`load_bearing_files`].
#[derive(Debug, Clone, Copy)]
pub struct LoadBearingOptions<'a> {
    /// Restrict ranked files to one repository record ID.
    pub repo_scope: Option<&'a str>,
    /// The ranking key.
    pub by: LoadBearingSort,
    /// Maximum rows returned after ordering.
    pub limit: usize,
    /// Dependent files listed per row.
    pub dependents_per_row: usize,
}

/// A file that depends on a ranked file.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct LoadBearingDependent {
    /// Repository-relative path of the dependent file.
    pub repo_relative_path: String,
    /// Counted edges from that file into the ranked file.
    pub edges: usize,
}

/// One ranked file.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct LoadBearingRow {
    /// 1-based rank after ordering.
    pub rank: usize,
    /// Repository-relative file handle.
    pub repo_relative_path: String,
    /// Stable record ID of the cited `File` node.
    pub file_record_id: String,
    /// Record schema version of the cited `File` node.
    pub schema_version: u32,
    /// `production` / `test`, when the extractor stamped a role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// The file span's last line (1-based).
    pub lines: u64,
    /// The file span's end byte.
    pub bytes: u64,
    /// Live symbols at the same repository and path.
    pub symbol_count: usize,
    /// Distinct other files holding the source of a counted edge into this file.
    pub fan_in_files: usize,
    /// Counted edges into this file from other files.
    pub fan_in_edges: usize,
    /// `lines x fan_in_files`, saturating.
    pub load: u64,
    /// Up to `dependents_per_row` dependents, most edges first, then path.
    pub top_dependents: Vec<LoadBearingDependent>,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Human-usable repository handle, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// The ranked answer.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct LoadBearing {
    /// The key rows are ordered by (see [`LoadBearingSort::as_str`]).
    pub ranking_basis: &'static str,
    /// The documented tie-break key.
    pub tie_break: &'static str,
    /// The limit applied after ordering.
    pub limit: usize,
    /// Ranked files before truncation.
    pub total_file_count: usize,
    /// Rows returned.
    pub returned_file_count: usize,
    /// Whether `limit` cut rows.
    pub truncated: bool,
    /// Live in-scope `File` nodes with no span: unmeasurable, never ranked.
    pub files_without_span: usize,
    /// Counted-label edges across files left out because their resolution is
    /// `ambiguous`, `unresolved` or `unresolved_dispatch`: a guessed target
    /// never inflates fan-in.
    pub skipped_unresolved_edges: usize,
    /// The edge labels that count toward fan-in, sorted.
    pub counted_edge_labels: Vec<&'static str>,
    /// Standing disclaimer.
    pub disclaimer: &'static str,
    /// Ranked rows.
    pub files: Vec<LoadBearingRow>,
}

/// Typed failure of [`load_bearing_files`].
#[derive(thiserror::Error, Debug, Clone, Copy, Eq, PartialEq)]
pub enum LoadBearingError {
    /// No live `File` node in scope.
    #[error("no live File node in scope")]
    NoMatch,
}

impl LoadBearingError {
    /// Stable machine-readable outcome code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoMatch => "no_match",
        }
    }

    /// Process exit code for the typed outcome.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::NoMatch => 2,
        }
    }
}

/// Whether an edge label is a code dependency that counts toward fan-in.
///
/// Exhaustive by design (#247): a new [`EdgeLabel`] fails to compile here
/// until someone decides whether it is a dependency.
#[must_use]
pub const fn counts_toward_fan_in(label: EdgeLabel) -> bool {
    match label {
        EdgeLabel::Calls
        | EdgeLabel::References
        | EdgeLabel::Implements
        | EdgeLabel::Constructs
        | EdgeLabel::RegistersRoute
        | EdgeLabel::Imports
        | EdgeLabel::Mentions => true,
        EdgeLabel::Contains
        | EdgeLabel::Defines
        | EdgeLabel::ChangedIn
        | EdgeLabel::ParentOf
        | EdgeLabel::DriftsFrom
        | EdgeLabel::DriftsPrior
        | EdgeLabel::MeasuredBy
        | EdgeLabel::SessionOf
        | EdgeLabel::AuthoredBy
        | EdgeLabel::HasEvidence
        | EdgeLabel::Observes
        | EdgeLabel::MentionsSymbol
        | EdgeLabel::TouchedFile
        | EdgeLabel::ProducedPatch
        | EdgeLabel::ProducedEvidence
        | EdgeLabel::ValidatedBy
        | EdgeLabel::ClosesAcceptanceCriterion
        | EdgeLabel::OwnedByTask
        | EdgeLabel::ExternalHandle
        | EdgeLabel::DependsOn
        | EdgeLabel::TouchesFile
        | EdgeLabel::MergedAs
        | EdgeLabel::ReviewsCommit
        | EdgeLabel::ReviewedBy
        | EdgeLabel::RequestedReviewFrom
        | EdgeLabel::TransitionsReview
        | EdgeLabel::FailedOn
        | EdgeLabel::ExplainsChange
        | EdgeLabel::ReferencesTask
        | EdgeLabel::Contradicts
        | EdgeLabel::Supersedes
        | EdgeLabel::ProposedBy
        | EdgeLabel::PromptedFor
        | EdgeLabel::DecidedOn
        | EdgeLabel::MaterializedAs
        | EdgeLabel::RevokedBy
        | EdgeLabel::ScopedToRepo
        | EdgeLabel::RelatesTo
        | EdgeLabel::FingerprintedAs
        | EdgeLabel::CapturedFrom
        | EdgeLabel::Aggregates
        | EdgeLabel::FrameResolvesTo
        | EdgeLabel::EmittedDuring => false,
    }
}

/// Whether an edge's call resolution is firm enough to count.
///
/// Exhaustive (#247): a new [`CallResolution`] must be classified here.
pub(super) const fn resolution_counts(resolution: Option<CallResolution>) -> bool {
    match resolution {
        None | Some(CallResolution::Resolved) => true,
        Some(
            CallResolution::Ambiguous
            | CallResolution::Unresolved
            | CallResolution::UnresolvedDispatch,
        ) => false,
    }
}

/// The counted labels, as sorted wire strings.
pub(super) fn counted_edge_labels() -> Vec<&'static str> {
    let mut labels: Vec<&'static str> = [
        EdgeLabel::Calls,
        EdgeLabel::References,
        EdgeLabel::Implements,
        EdgeLabel::Constructs,
        EdgeLabel::RegistersRoute,
        EdgeLabel::Imports,
        EdgeLabel::Mentions,
    ]
    .into_iter()
    .filter(|l| counts_toward_fan_in(*l))
    .map(EdgeLabel::as_str)
    .collect();
    labels.sort_unstable();
    labels
}

/// The temporal version key of a node or edge, when it carries one.
const fn version_key(record: &GraphRecord) -> Option<(&str, &str)> {
    match record {
        GraphRecord::Node {
            temporal: Some(t), ..
        }
        | GraphRecord::Edge {
            temporal: Some(t), ..
        } => Some((t.valid_time.as_str(), t.git_commit.as_str())),
        _ => None,
    }
}

/// Whether `candidate` should speak for its ID instead of `current`.
///
/// Two temporal versions compare by `(valid_time, git_commit)`, so the pick
/// is independent of record order; otherwise the later write wins.
pub(super) fn supersedes(candidate: &GraphRecord, current: &GraphRecord) -> bool {
    match (version_key(candidate), version_key(current)) {
        (Some(c), Some(k)) => c > k,
        _ => true,
    }
}

/// Record ID to the one version that speaks for it.
pub(super) type LiveVersions<'r> = BTreeMap<&'r str, &'r GraphRecord>;

/// One live version per record ID, split into nodes and edges.
///
/// Tombstoned IDs are dropped by the shared latest-write-wins gate. Temporal
/// versions are picked by (valid_time, git_commit), never by slice position:
/// the embedded store returns history versions in commit-SHA order, so a
/// position rule would answer differently over `--graph` and `--data-dir`.
/// Non-temporal rewrites keep last-write-wins.
pub(super) fn latest_live_versions(
    records: &[GraphRecord],
) -> (LiveVersions<'_>, LiveVersions<'_>) {
    let liveness = Liveness::new(records);
    let tombstoned: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            GraphRecord::Tombstone { deleted_id, .. } if liveness.deleted(deleted_id) => {
                Some(deleted_id.as_str())
            }
            _ => None,
        })
        .collect();

    let mut nodes: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
    let mut edges: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
    for record in records {
        let slot = match record {
            GraphRecord::Node { id, .. } => nodes.entry(id.as_str()),
            GraphRecord::Edge { id, .. } => edges.entry(id.as_str()),
            GraphRecord::Tombstone { .. } => continue,
        };
        if tombstoned.contains(slot.key()) {
            continue;
        }
        match slot {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(record);
            }
            std::collections::btree_map::Entry::Occupied(mut o) => {
                if supersedes(record, o.get()) {
                    o.insert(record);
                }
            }
        }
    }
    (nodes, edges)
}

/// A file's identity for joins: (owning repository, path).
pub(super) type FileKey<'r> = (Option<&'r str>, &'r str);

/// Ranks live files by size x distinct dependent files.
///
/// `records` is the corpus to read (the CLI passes the HEAD-anchored view by
/// default). When one record ID appears several times, the last-written
/// version speaks for it; tombstoned IDs are dropped by the shared
/// latest-write-wins gate.
///
/// # Errors
///
/// [`LoadBearingError::NoMatch`] when no live `File` node is in scope.
pub fn load_bearing_files(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &LoadBearingOptions<'_>,
) -> Result<LoadBearing, LoadBearingError> {
    let (nodes, edges) = latest_live_versions(records);

    let key_of = |id: &str| -> Option<FileKey<'_>> {
        let GraphRecord::Node {
            repo_relative_path: Some(path),
            ..
        } = nodes.get(id)?
        else {
            return None;
        };
        Some((index.owner_of(id), path.as_str()))
    };

    let mut files: BTreeMap<FileKey<'_>, &GraphRecord> = BTreeMap::new();
    let mut files_without_span = 0usize;
    let mut symbol_counts: BTreeMap<FileKey<'_>, usize> = BTreeMap::new();
    for (&id, record) in &nodes {
        let GraphRecord::Node {
            kind,
            repo_relative_path: Some(path),
            span,
            ..
        } = record
        else {
            continue;
        };
        let owner = index.owner_of(id);
        match kind {
            NodeKind::File if options.repo_scope.is_none_or(|r| owner == Some(r)) => {
                if span.is_some() {
                    // Two File IDs at one (repo, path) cannot happen in one
                    // scan; if a store holds both, the lower ID is kept.
                    files.entry((owner, path.as_str())).or_insert(record);
                } else {
                    files_without_span += 1;
                }
            }
            NodeKind::Symbol => *symbol_counts.entry((owner, path.as_str())).or_default() += 1,
            _ => {}
        }
    }
    if files.is_empty() && files_without_span == 0 {
        return Err(LoadBearingError::NoMatch);
    }

    let mut dependents: BTreeMap<FileKey<'_>, BTreeMap<&str, usize>> = BTreeMap::new();
    let mut skipped_unresolved_edges = 0usize;
    for edge in edges.values() {
        let GraphRecord::Edge {
            label,
            resolution,
            source,
            target,
            ..
        } = edge
        else {
            continue;
        };
        let (label, resolution) = (*label, *resolution);
        if !counts_toward_fan_in(label) {
            continue;
        }
        let (Some(to), Some(from)) = (key_of(target.as_str()), key_of(source.as_str())) else {
            continue;
        };
        if to == from || to.0 != from.0 || !files.contains_key(&to) {
            continue;
        }
        if !resolution_counts(resolution) {
            skipped_unresolved_edges += 1;
            continue;
        }
        *dependents.entry(to).or_default().entry(from.1).or_default() += 1;
    }

    let mut rows: Vec<LoadBearingRow> = files
        .iter()
        .filter_map(|(key, record)| {
            let GraphRecord::Node {
                id,
                schema_version,
                span: Some(span),
                role,
                ..
            } = record
            else {
                return None;
            };
            let deps = dependents.get(key);
            let fan_in_files = deps.map_or(0, BTreeMap::len);
            let fan_in_edges = deps.map_or(0, |d| d.values().sum());
            let lines = span.end_line as u64;
            let mut top: Vec<LoadBearingDependent> = deps
                .into_iter()
                .flatten()
                .map(|(path, edges)| LoadBearingDependent {
                    repo_relative_path: (*path).to_owned(),
                    edges: *edges,
                })
                .collect();
            top.sort_by(|a, b| {
                b.edges
                    .cmp(&a.edges)
                    .then_with(|| a.repo_relative_path.cmp(&b.repo_relative_path))
            });
            top.truncate(options.dependents_per_row);
            Some(LoadBearingRow {
                rank: 0,
                repo_relative_path: key.1.to_owned(),
                file_record_id: id.clone(),
                schema_version: *schema_version,
                role: role.map(crate::ir::SymbolRole::as_str),
                lines,
                bytes: span.end_byte as u64,
                symbol_count: symbol_counts.get(key).copied().unwrap_or(0),
                fan_in_files,
                fan_in_edges,
                load: lines.saturating_mul(fan_in_files as u64),
                top_dependents: top,
                repository_id: key.0.map(ToOwned::to_owned),
                repository: key
                    .0
                    .and_then(|o| index.display_of(o))
                    .map(ToOwned::to_owned),
            })
        })
        .collect();

    rows.sort_by(|a, b| {
        options
            .by
            .key(b)
            .cmp(&options.by.key(a))
            .then_with(|| a.repo_relative_path.cmp(&b.repo_relative_path))
            .then_with(|| a.file_record_id.cmp(&b.file_record_id))
    });
    for (position, row) in rows.iter_mut().enumerate() {
        row.rank = position + 1;
    }
    let total_file_count = rows.len();
    rows.truncate(options.limit);

    Ok(LoadBearing {
        ranking_basis: options.by.as_str(),
        tie_break: "repo_relative_path",
        limit: options.limit,
        total_file_count,
        returned_file_count: rows.len(),
        truncated: total_file_count > rows.len(),
        files_without_span,
        skipped_unresolved_edges,
        counted_edge_labels: counted_edge_labels(),
        disclaimer: LOAD_BEARING_DISCLAIMER,
        files: rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counted_labels_are_the_code_dependency_labels() {
        assert_eq!(
            counted_edge_labels(),
            [
                "CALLS",
                "CONSTRUCTS",
                "IMPLEMENTS",
                "IMPORTS",
                "MENTIONS",
                "REFERENCES",
                "REGISTERS_ROUTE"
            ]
        );
        assert!(!counts_toward_fan_in(EdgeLabel::Defines));
        assert!(!counts_toward_fan_in(EdgeLabel::Contains));
        assert!(!counts_toward_fan_in(EdgeLabel::TouchedFile));
    }

    #[test]
    fn sort_wire_names_are_stable() {
        let names: Vec<&str> = [
            LoadBearingSort::Load,
            LoadBearingSort::Lines,
            LoadBearingSort::Bytes,
            LoadBearingSort::Symbols,
            LoadBearingSort::FanIn,
        ]
        .into_iter()
        .map(LoadBearingSort::as_str)
        .collect();
        assert_eq!(names, ["load", "lines", "bytes", "symbols", "fan_in"]);
    }
}
