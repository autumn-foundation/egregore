//! `eg query hidden-coupling`: file pairs that keep changing together while
//! the code graph shows no edge between them.
//!
//! `eg query coupling` (#153) ranks one target file's co-change partners.
//! `eg query load-bearing` and `deps` see the static edges. Neither answers
//! the question in between: *which files are coupled by history alone?* A
//! serializer and its fixture, a schema and the code that mirrors it, two
//! hand-synchronized tables: the next edit to one silently needs the other,
//! and nothing in the import or call graph says so. This lane joins the two
//! signals repository-wide:
//!
//! 1. **Co-change** (union of every commit of a `scan-history` store): per
//!    commit, the files it changed (`CHANGED_IN` edges, plus `Change` records
//!    so a deletion counts, exactly as `coupling` counts them). Three kinds of
//!    commit are skipped, and counted: merges (more than one parent, so a
//!    branch's change is not counted twice), **boundary** commits (no parent
//!    inside the store: the root commit, or the first commit of a
//!    `--max-commits` window, which "adds" every file at once), and commits
//!    that changed more than `max_commit_files` files (bulk reformat, rename,
//!    vendoring). Every other commit adds one to each pair of files it changed.
//! 2. **Structure** (the HEAD-anchored view, issue #558): two files are
//!    **linked** when a live code edge whose label [`links_files`] admits has
//!    its source in one and its target in the other, in either direction,
//!    whatever its call resolution (an ambiguous call is still a lead that the
//!    pair is visible in the graph, so it is never called hidden).
//! 3. A pair is **hidden** when both files are live at HEAD, it co-changed in
//!    at least `min_support` counted commits, and it is not linked. Pairs with
//!    a file retired at HEAD are counted as `retired_pair_count`, never listed.
//!
//! Rows are ranked by Jaccard strength `co / (a + b - co)` over counted
//! commits, compared exactly by integer cross-multiplication, then co-change
//! count descending, then the two paths and the repository ID ascending, so
//! the answer is byte-identical across runs and record orders.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, FixedOffset};

use super::liveness::Liveness;
use super::{RepositoryIndex, head_anchored_view, path_is_under_prefix};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind};

/// Default `--min-support`: shared counted commits a pair needs.
pub const HIDDEN_COUPLING_DEFAULT_MIN_SUPPORT: usize = 3;
/// Largest accepted `--min-support`.
pub const HIDDEN_COUPLING_MAX_MIN_SUPPORT: usize = 100;
/// Default `--max-commit-files`: a commit changing more files is skipped.
pub const HIDDEN_COUPLING_DEFAULT_MAX_COMMIT_FILES: usize = 30;
/// Smallest accepted `--max-commit-files` (a pair needs two files).
pub const HIDDEN_COUPLING_MIN_MAX_COMMIT_FILES: usize = 2;
/// Largest accepted `--max-commit-files`.
pub const HIDDEN_COUPLING_MAX_MAX_COMMIT_FILES: usize = 1000;
/// Default `--limit`.
pub const HIDDEN_COUPLING_DEFAULT_LIMIT: usize = 20;
/// Largest accepted `--limit`.
pub const HIDDEN_COUPLING_MAX_LIMIT: usize = 500;

/// Stable name of the ranking metric (the `coupling` lane's Jaccard).
pub const HIDDEN_COUPLING_METRIC: &str = "jaccard_v1";

/// Trust label on every row.
pub const HIDDEN_COUPLING_TRUST: &str = "historical_co_change_lead";

/// The lane's standing disclaimer, carried on every answer.
pub const HIDDEN_COUPLING_DISCLAIMER: &str = "Leads, not proof: a hidden pair co-changed in \
     the recorded history and has no direct extracted code edge between its files at HEAD. \
     The dependency may be real but indirect, textual (a format, a table, a fixture), or \
     outside the graph; the co-change may also be coincidence. Absence of an edge is not \
     proof of independence, and absence of a row is not proof of none.";

/// Whether an edge label counts as a structural link between two files.
///
/// Exhaustive (#247): a new [`EdgeLabel`] must be classified here. The code
/// dependency labels `load-bearing` counts, plus the two containment labels
/// (`mod foo;` in one file containing another file's module is a visible link).
#[must_use]
pub const fn links_files(label: EdgeLabel) -> bool {
    match label {
        EdgeLabel::Contains
        | EdgeLabel::Defines
        | EdgeLabel::Imports
        | EdgeLabel::References
        | EdgeLabel::Calls
        | EdgeLabel::Implements
        | EdgeLabel::Mentions
        | EdgeLabel::Constructs
        | EdgeLabel::RegistersRoute => true,
        EdgeLabel::ChangedIn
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

/// Every linking label, as sorted wire strings (echoed as `link_labels`).
fn linking_labels() -> Vec<&'static str> {
    let mut labels: Vec<&'static str> = [
        EdgeLabel::Contains,
        EdgeLabel::Defines,
        EdgeLabel::Imports,
        EdgeLabel::References,
        EdgeLabel::Calls,
        EdgeLabel::Implements,
        EdgeLabel::Mentions,
        EdgeLabel::Constructs,
        EdgeLabel::RegistersRoute,
    ]
    .into_iter()
    .filter(|label| links_files(*label))
    .map(EdgeLabel::as_str)
    .collect();
    labels.sort_unstable();
    labels
}

/// Options for [`hidden_coupling`].
#[derive(Debug, Clone)]
pub struct HiddenCouplingOptions<'a> {
    /// Resolved repository record ID to restrict to.
    pub repo_scope: Option<&'a str>,
    /// Keep a pair only when at least one of its files is at or under this
    /// repo-relative prefix.
    pub under: Option<&'a str>,
    /// Shared counted commits a pair needs (1..=100).
    pub min_support: usize,
    /// Skip commits that changed more files than this (2..=1000).
    pub max_commit_files: usize,
    /// Row cap (1..=500).
    pub limit: usize,
    /// List linked pairs too (`structural_link: "direct"`).
    pub include_linked: bool,
}

impl Default for HiddenCouplingOptions<'_> {
    fn default() -> Self {
        Self {
            repo_scope: None,
            under: None,
            min_support: HIDDEN_COUPLING_DEFAULT_MIN_SUPPORT,
            max_commit_files: HIDDEN_COUPLING_DEFAULT_MAX_COMMIT_FILES,
            limit: HIDDEN_COUPLING_DEFAULT_LIMIT,
            include_linked: false,
        }
    }
}

/// One file of a pair.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct HiddenCouplingFile {
    /// Repo-relative path.
    pub repo_relative_path: String,
    /// Stable record ID of the live `File` node at HEAD.
    pub record_id: String,
    /// Counted commits that changed this file.
    pub change_count: usize,
}

/// One ranked pair.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct HiddenCouplingPair {
    /// 1-based rank.
    pub rank: usize,
    /// The file whose path sorts first.
    pub a: HiddenCouplingFile,
    /// The other file.
    pub b: HiddenCouplingFile,
    /// Counted commits that changed both files.
    pub co_change_count: usize,
    /// Jaccard strength in basis points (`co * 10000 / (a + b - co)`, floored).
    pub coupling_basis_points: u32,
    /// The newest shared commit (by parsed valid time, then SHA).
    pub last_co_change_commit: String,
    /// Its recorded valid time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_co_change_valid_time: Option<String>,
    /// `none` (hidden) or `direct` (an edge links the files; listed only
    /// with `include_linked`).
    pub structural_link: &'static str,
    /// The labels of the linking edges (empty when hidden), sorted.
    pub link_labels: Vec<&'static str>,
    /// Owning repository record ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Owning repository display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Always [`HIDDEN_COUPLING_TRUST`].
    pub trust: &'static str,
}

/// A stable diagnostic on an otherwise successful answer.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct HiddenCouplingDiagnostic {
    /// Stable code: `no_co_changing_pair` or `every_co_changing_pair_is_linked`.
    pub code: &'static str,
    /// Bounded detail (counts and thresholds only).
    pub detail: String,
}

/// The answer of [`hidden_coupling`].
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct HiddenCoupling {
    /// The applied `min_support`.
    pub min_support: usize,
    /// The applied `max_commit_files`.
    pub max_commit_files: usize,
    /// The applied `limit`.
    pub limit: usize,
    /// Whether linked pairs are listed.
    pub include_linked: bool,
    /// Always [`HIDDEN_COUPLING_METRIC`].
    pub coupling_metric: &'static str,
    /// The edge labels that count as a structural link, sorted.
    pub link_labels: Vec<&'static str>,
    /// Commits in scope.
    pub commit_count: usize,
    /// Commits that added to pair counts.
    pub counted_commit_count: usize,
    /// Merge commits skipped.
    pub merge_commits_skipped: usize,
    /// Root or window-start commits skipped (no parent in the store).
    pub boundary_commits_skipped: usize,
    /// Commits skipped for changing more than `max_commit_files` files.
    pub large_commits_skipped: usize,
    /// Pairs at or above `min_support` with both files live at HEAD (and in
    /// `under`).
    pub co_changing_pair_count: usize,
    /// Of those, pairs an edge links.
    pub linked_pair_count: usize,
    /// Of those, pairs no edge links.
    pub hidden_pair_count: usize,
    /// Pairs at or above `min_support` with a file retired at HEAD (not listed).
    pub retired_pair_count: usize,
    /// Rows eligible before the cap.
    pub total_pair_count: usize,
    /// Rows returned.
    pub returned_pair_count: usize,
    /// Whether `limit` cut rows.
    pub truncated: bool,
    /// Explicit-empty diagnostics.
    pub diagnostics: Vec<HiddenCouplingDiagnostic>,
    /// The co-change side reads every commit (`union`); the structure side
    /// reads the HEAD-anchored view.
    pub corpus_mode: &'static str,
    /// Always `head_anchored`.
    pub structure_corpus_mode: &'static str,
    /// Always [`HIDDEN_COUPLING_DISCLAIMER`].
    pub disclaimer: &'static str,
    /// Ranked rows.
    pub pairs: Vec<HiddenCouplingPair>,
}

/// Typed failure of [`hidden_coupling`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HiddenCouplingError {
    /// No `Commit` node in scope.
    #[error("store has no commit history; run `eg scan-history` first")]
    NoHistory,
    /// No live `File` node in scope at HEAD.
    #[error("no live file in scope at HEAD")]
    NoMatch,
}

impl HiddenCouplingError {
    /// Stable machine-readable outcome code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoHistory => "no_history",
            Self::NoMatch => "no_match",
        }
    }

    /// Process exit code for the typed outcome.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::NoHistory | Self::NoMatch => 2,
        }
    }
}

/// A file's identity across versions: (owning repository, path).
type FileKey<'r> = (Option<&'r str>, &'r str);
/// A commit's identity: (owning repository, SHA).
type CommitKey<'r> = (Option<&'r str>, &'r str);

/// One commit's facts.
struct CommitFacts<'r> {
    parents: &'r [String],
    valid_time: Option<&'r str>,
}

/// A pair's running tally.
#[derive(Default)]
struct PairTally<'r> {
    co: usize,
    last: Option<(Option<DateTime<FixedOffset>>, &'r str)>,
}

/// Ranks file pairs that co-change in history with no code edge between them
/// at HEAD. See the module docs for every rule.
///
/// `history` is the commit corpus (its `Commit`, `File`, `Change` nodes and
/// `CHANGED_IN` edges are read) and `structure` the corpus the HEAD-anchored
/// view is taken from; each comes with its own [`RepositoryIndex`]. The CLI
/// loads them separately (a narrow windowed rebuild and the head view, ADR
/// 0015/0016); a caller holding one full corpus passes it twice.
///
/// Bounds are the caller's job (the CLI refuses an out-of-range flag first);
/// values outside them are clamped here so the function is total.
///
/// # Errors
///
/// [`HiddenCouplingError::NoHistory`] with no `Commit` node in scope;
/// [`HiddenCouplingError::NoMatch`] with no live `File` node in scope at HEAD
/// (within `repo_scope` and, when set, at or under `under`).
#[allow(clippy::too_many_lines)]
pub fn hidden_coupling(
    history: &[GraphRecord],
    index: &RepositoryIndex,
    structure: &[GraphRecord],
    structure_index: &RepositoryIndex,
    options: &HiddenCouplingOptions<'_>,
) -> Result<HiddenCoupling, HiddenCouplingError> {
    let records = history;
    let min_support = options
        .min_support
        .clamp(1, HIDDEN_COUPLING_MAX_MIN_SUPPORT);
    let max_commit_files = options.max_commit_files.clamp(
        HIDDEN_COUPLING_MIN_MAX_COMMIT_FILES,
        HIDDEN_COUPLING_MAX_MAX_COMMIT_FILES,
    );
    let limit = options.limit.clamp(1, HIDDEN_COUPLING_MAX_LIMIT);
    let in_repo = |owner: Option<&str>| options.repo_scope.is_none_or(|r| owner == Some(r));

    // ── history side: commits, file identities, per-commit change sets ──────
    let mut commits: BTreeMap<CommitKey<'_>, CommitFacts<'_>> = BTreeMap::new();
    let mut commit_by_id: BTreeMap<&str, CommitKey<'_>> = BTreeMap::new();
    let mut file_by_id: BTreeMap<&str, FileKey<'_>> = BTreeMap::new();
    let mut known_files: BTreeSet<FileKey<'_>> = BTreeSet::new();
    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            name,
            repo_relative_path,
            temporal,
            ..
        } = record
        else {
            continue;
        };
        let owner = index.owner_of(id);
        if !in_repo(owner) {
            continue;
        }
        match (kind, name, repo_relative_path) {
            (NodeKind::Commit, Some(sha), _) => {
                let key = (owner, sha.as_str());
                commit_by_id.insert(id.as_str(), key);
                let facts = CommitFacts {
                    parents: temporal
                        .as_ref()
                        .map_or(&[][..], |t| t.git_parent_commits.as_slice()),
                    valid_time: temporal.as_ref().map(|t| t.valid_time.as_str()),
                };
                // A commit re-emitted under one key keeps its first facts;
                // every emission of one SHA carries the same parents.
                commits.entry(key).or_insert(facts);
            }
            (NodeKind::File, _, Some(path)) => {
                let key = (owner, path.as_str());
                file_by_id.insert(id.as_str(), key);
                known_files.insert(key);
            }
            _ => {}
        }
    }
    if commits.is_empty() {
        return Err(HiddenCouplingError::NoHistory);
    }

    let mut changed: BTreeMap<CommitKey<'_>, BTreeSet<FileKey<'_>>> = BTreeMap::new();
    for record in records {
        match record {
            GraphRecord::Edge {
                label: EdgeLabel::ChangedIn,
                source,
                target,
                ..
            } => {
                if let (Some(file), Some(commit)) = (
                    file_by_id.get(source.as_str()),
                    commit_by_id.get(target.as_str()),
                ) {
                    changed.entry(*commit).or_default().insert(*file);
                }
            }
            // A deletion has a `Change` record but no `File` snapshot (and no
            // `CHANGED_IN` edge) at the deleting commit: fold it in, as
            // `coupling` does, when its path names a known file.
            GraphRecord::Node {
                id,
                kind: NodeKind::Change,
                repo_relative_path: Some(path),
                temporal: Some(t),
                ..
            } => {
                let owner = index.owner_of(id);
                let file = (owner, path.as_str());
                let commit = (owner, t.git_commit.as_str());
                if known_files.contains(&file) && commits.contains_key(&commit) {
                    changed.entry(commit).or_default().insert(file);
                }
            }
            _ => {}
        }
    }

    let mut merge_commits_skipped = 0usize;
    let mut boundary_commits_skipped = 0usize;
    let mut large_commits_skipped = 0usize;
    let mut counted_commit_count = 0usize;
    let mut change_counts: BTreeMap<FileKey<'_>, usize> = BTreeMap::new();
    let mut tallies: BTreeMap<(FileKey<'_>, FileKey<'_>), PairTally<'_>> = BTreeMap::new();
    for (key, facts) in &commits {
        if facts.parents.len() > 1 {
            merge_commits_skipped += 1;
            continue;
        }
        let has_parent_in_store = facts
            .parents
            .iter()
            .any(|parent| commits.contains_key(&(key.0, parent.as_str())));
        if !has_parent_in_store {
            boundary_commits_skipped += 1;
            continue;
        }
        let Some(files) = changed.get(key) else {
            counted_commit_count += 1;
            continue;
        };
        if files.len() > max_commit_files {
            large_commits_skipped += 1;
            continue;
        }
        counted_commit_count += 1;
        let when = facts
            .valid_time
            .and_then(|vt| DateTime::parse_from_rfc3339(vt).ok());
        let files: Vec<FileKey<'_>> = files.iter().copied().collect();
        for (position, a) in files.iter().enumerate() {
            *change_counts.entry(*a).or_default() += 1;
            for b in &files[position + 1..] {
                let tally = tallies.entry((*a, *b)).or_default();
                tally.co += 1;
                let candidate = (when, key.1);
                if tally.last.is_none_or(|last| candidate > last) {
                    tally.last = Some(candidate);
                }
            }
        }
    }

    // ── structure side: the HEAD-anchored view ───────────────────────────────
    let head: Vec<&GraphRecord> = head_anchored_view(structure, structure_index);
    let liveness = Liveness::new(structure);
    let mut head_key_of: BTreeMap<&str, FileKey<'_>> = BTreeMap::new();
    let mut live_files: BTreeMap<FileKey<'_>, &str> = BTreeMap::new();
    for record in &head {
        let GraphRecord::Node {
            id,
            kind,
            repo_relative_path: Some(path),
            ..
        } = record
        else {
            continue;
        };
        if liveness.deleted(id) {
            continue;
        }
        let owner = structure_index.owner_of(id);
        head_key_of.insert(id.as_str(), (owner, path.as_str()));
        if matches!(kind, NodeKind::File) && in_repo(owner) {
            live_files
                .entry((owner, path.as_str()))
                .or_insert(id.as_str());
        }
    }
    // `--under` is part of the scope: a prefix naming no live file is
    // `no_match`, never an empty answer claiming no pair co-changed.
    let in_under = |path: &str| options.under.is_none_or(|p| path_is_under_prefix(path, p));
    if !live_files.keys().any(|key| in_under(key.1)) {
        return Err(HiddenCouplingError::NoMatch);
    }
    let mut links: BTreeMap<(FileKey<'_>, FileKey<'_>), BTreeSet<&'static str>> = BTreeMap::new();
    for record in head.iter().copied() {
        let GraphRecord::Edge {
            id,
            label,
            source,
            target,
            ..
        } = record
        else {
            continue;
        };
        if !links_files(*label) || liveness.deleted(id) {
            continue;
        }
        let (Some(from), Some(to)) = (
            head_key_of.get(source.as_str()),
            head_key_of.get(target.as_str()),
        ) else {
            continue;
        };
        if from == to || from.0 != to.0 {
            continue;
        }
        if !live_files.contains_key(from) || !live_files.contains_key(to) {
            continue;
        }
        let pair = if from < to {
            (*from, *to)
        } else {
            (*to, *from)
        };
        links.entry(pair).or_default().insert(label.as_str());
    }

    // ── join ─────────────────────────────────────────────────────────────────
    let under_ok = |key: &FileKey<'_>| in_under(key.1);
    let mut co_changing_pair_count = 0usize;
    let mut linked_pair_count = 0usize;
    let mut retired_pair_count = 0usize;
    let mut rows: Vec<(u128, u128, HiddenCouplingPair)> = Vec::new();
    for ((a, b), tally) in &tallies {
        if tally.co < min_support || !(under_ok(a) || under_ok(b)) {
            continue;
        }
        let (Some(a_id), Some(b_id)) = (live_files.get(a), live_files.get(b)) else {
            retired_pair_count += 1;
            continue;
        };
        co_changing_pair_count += 1;
        let labels = links.get(&(*a, *b));
        if labels.is_some() {
            linked_pair_count += 1;
            if !options.include_linked {
                continue;
            }
        }
        let a_count = change_counts.get(a).copied().unwrap_or(0);
        let b_count = change_counts.get(b).copied().unwrap_or(0);
        let union = (a_count + b_count - tally.co) as u128;
        let Some((_, sha)) = tally.last else {
            continue; // unreachable: co >= min_support >= 1 set `last`
        };
        let valid_time = commits.get(&(a.0, sha)).and_then(|facts| facts.valid_time);
        let file = |key: &FileKey<'_>, id: &str, count: usize| HiddenCouplingFile {
            repo_relative_path: key.1.to_owned(),
            record_id: id.to_owned(),
            change_count: count,
        };
        let basis_points =
            u32::try_from((tally.co as u128 * 10_000) / union.max(1)).unwrap_or(u32::MAX);
        rows.push((
            tally.co as u128,
            union,
            HiddenCouplingPair {
                rank: 0,
                a: file(a, a_id, a_count),
                b: file(b, b_id, b_count),
                co_change_count: tally.co,
                coupling_basis_points: basis_points,
                last_co_change_commit: sha.to_owned(),
                last_co_change_valid_time: valid_time.map(ToOwned::to_owned),
                structural_link: if labels.is_some() { "direct" } else { "none" },
                link_labels: labels
                    .map(|set| set.iter().copied().collect())
                    .unwrap_or_default(),
                repository_id: a.0.map(ToOwned::to_owned),
                repository: a.0.and_then(|o| index.display_of(o)).map(ToOwned::to_owned),
                trust: HIDDEN_COUPLING_TRUST,
            },
        ));
    }
    rows.sort_by(|(a_co, a_union, a), (b_co, b_union, b)| {
        (b_co * a_union)
            .cmp(&(a_co * b_union))
            .then_with(|| b.co_change_count.cmp(&a.co_change_count))
            .then_with(|| a.a.repo_relative_path.cmp(&b.a.repo_relative_path))
            .then_with(|| a.b.repo_relative_path.cmp(&b.b.repo_relative_path))
            .then_with(|| a.repository_id.cmp(&b.repository_id))
    });
    let total_pair_count = rows.len();
    let mut pairs: Vec<HiddenCouplingPair> = rows
        .into_iter()
        .take(limit)
        .map(|(_, _, pair)| pair)
        .collect();
    for (position, pair) in pairs.iter_mut().enumerate() {
        pair.rank = position + 1;
    }

    let hidden_pair_count = co_changing_pair_count - linked_pair_count;
    let mut diagnostics = Vec::new();
    if co_changing_pair_count == 0 {
        diagnostics.push(HiddenCouplingDiagnostic {
            code: "no_co_changing_pair",
            detail: format!(
                "no pair of live files changed together in at least {min_support} of the \
                 {counted_commit_count} counted commit(s)"
            ),
        });
    } else if total_pair_count == 0 {
        diagnostics.push(HiddenCouplingDiagnostic {
            code: "every_co_changing_pair_is_linked",
            detail: format!(
                "all {co_changing_pair_count} co-changing pair(s) have a direct code edge at \
                 HEAD; pass --include-linked to list them"
            ),
        });
    }

    let (corpus_mode, _, _) = super::disclose_corpus(records, super::CorpusMode::Union);
    Ok(HiddenCoupling {
        min_support,
        max_commit_files,
        limit,
        include_linked: options.include_linked,
        coupling_metric: HIDDEN_COUPLING_METRIC,
        link_labels: linking_labels(),
        commit_count: commits.len(),
        counted_commit_count,
        merge_commits_skipped,
        boundary_commits_skipped,
        large_commits_skipped,
        co_changing_pair_count,
        linked_pair_count,
        hidden_pair_count,
        retired_pair_count,
        total_pair_count,
        returned_pair_count: pairs.len(),
        truncated: total_pair_count > pairs.len(),
        diagnostics,
        corpus_mode: corpus_mode.as_str(),
        structure_corpus_mode: super::CorpusMode::HeadAnchored.as_str(),
        disclaimer: HIDDEN_COUPLING_DISCLAIMER,
        pairs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linking_labels_are_the_code_dependency_and_containment_labels() {
        assert_eq!(
            linking_labels(),
            [
                "CALLS",
                "CONSTRUCTS",
                "CONTAINS",
                "DEFINES",
                "IMPLEMENTS",
                "IMPORTS",
                "MENTIONS",
                "REFERENCES",
                "REGISTERS_ROUTE"
            ]
        );
        assert!(!links_files(EdgeLabel::ChangedIn));
        assert!(!links_files(EdgeLabel::TouchedFile));
        assert!(!links_files(EdgeLabel::ParentOf));
    }

    #[test]
    fn error_codes_and_exit_codes_are_stable() {
        assert_eq!(HiddenCouplingError::NoHistory.code(), "no_history");
        assert_eq!(HiddenCouplingError::NoMatch.code(), "no_match");
        assert_eq!(HiddenCouplingError::NoHistory.exit_code(), 2);
        assert_eq!(HiddenCouplingError::NoMatch.exit_code(), 2);
    }

    #[test]
    fn a_store_without_commits_is_no_history() {
        let index = RepositoryIndex::build(&[]);
        assert_eq!(
            hidden_coupling(&[], &index, &[], &index, &HiddenCouplingOptions::default()),
            Err(HiddenCouplingError::NoHistory)
        );
    }
}
