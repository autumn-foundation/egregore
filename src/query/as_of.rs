use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use chrono::DateTime;

use super::RepositoryIndex;
use super::window_anchor::{window_anchors, window_lineage_tips};
use crate::ir::{GraphRecord, NodeKind, SnapshotHead, TemporalMetadata};

// ---------------------------------------------------------------------------
// Shared corpus-mode selection for current-state code lanes (issue #427)
// ---------------------------------------------------------------------------

/// The corpus a current-state code lane reads over a store.
///
/// Over a `scan-history` store with no `--at`/`--as-of`, lanes historically
/// disagreed on which records to read: some walked the UNION of every commit
/// snapshot (an edge deleted at HEAD still contributed), others HEAD-anchored
/// to the `Repository` `source_snapshot`. Issue #427 unifies this: current-state
/// code lanes DEFAULT to [`CorpusMode::HeadAnchored`] when a snapshot exists and
/// expose the union behind an opt-in flag.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum CorpusMode {
    /// Records filtered to those current at each repository's stamped HEAD
    /// commit (`source_snapshot`, issue #82), or at its newest indexed commit
    /// when a `scan-history` window leaves that HEAD out (issue #616). A
    /// dependency removed at HEAD does not appear. This is the new default when
    /// a snapshot exists.
    HeadAnchored,
    /// The union of all commit snapshots — no head anchoring. An edge or target
    /// removed at a later commit can still appear. Opt-in via `--all-history`.
    Union,
    /// The union of the commit snapshots inside a `--max-commits` /
    /// `--commits-since` window that left older commits out (ADR 0016).
    WindowedUnion,
    /// A single commit's snapshot selected by `--at`/`--as-of`.
    CommitPinned,
    /// A snapshot-less store (plain `scan`): keep-last-per-id current state.
    /// Equivalent to the pre-#427 default for such stores.
    SingleSnapshot,
}

impl CorpusMode {
    /// Stable wire string for the envelope `corpus_mode` field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HeadAnchored => "head_anchored",
            Self::Union => "union",
            Self::WindowedUnion => "windowed_union",
            Self::CommitPinned => "commit_pinned",
            Self::SingleSnapshot => "single_snapshot",
        }
    }

    /// One-line human description of what the corpus includes, for the
    /// envelope `corpus_disclaimer` field.
    #[must_use]
    pub const fn disclaimer(self) -> &'static str {
        match self {
            Self::HeadAnchored => {
                "Corpus: records current at each repository's stamped HEAD commit \
                 (its newest indexed commit when a scan-history window leaves HEAD \
                 out); an edge or target removed at HEAD is excluded. Pass --all-history \
                 for the union of all commit snapshots."
            }
            Self::Union => {
                "Corpus: the union of all commit snapshots; an edge or target removed \
                 at a later commit still appears in the corpus."
            }
            Self::WindowedUnion => {
                "Corpus: the union of the commit snapshots inside the --max-commits / \
                 --commits-since window; older commits were not read, so a fact dated to \
                 the window's first commits may be older."
            }
            Self::CommitPinned => "Corpus: the single-commit snapshot selected by --at/--as-of.",
            Self::SingleSnapshot => {
                "Corpus: the single scanned snapshot (no commit history); \
                 keep-last-per-id current state."
            }
        }
    }
}

/// How the effective [`CorpusMode`] was chosen, for the envelope
/// `corpus_mode_source` field.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum CorpusModeSource {
    /// No corpus flag or temporal selector supplied — the lane's default.
    Default,
    /// An explicit `--at-head`/`--all-history` flag chose the mode.
    ExplicitFlag,
    /// An `--at`/`--as-of` temporal selector chose the mode.
    Selector,
}

impl CorpusModeSource {
    /// Stable wire string for the envelope `corpus_mode_source` field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::ExplicitFlag => "explicit_flag",
            Self::Selector => "selector",
        }
    }
}

/// Resolves the effective corpus mode for a current-state code lane from the
/// four selector inputs (issue #427).
///
/// Precedence: an `--at`/`--as-of` temporal pin → [`CorpusMode::CommitPinned`];
/// otherwise `--all-history` → [`CorpusMode::Union`]; otherwise `--at-head` →
/// [`CorpusMode::HeadAnchored`]; otherwise the DEFAULT — `HeadAnchored` when a
/// `source_snapshot` exists (`has_snapshot`), else [`CorpusMode::SingleSnapshot`]
/// (plain `scan`/snapshot-less store, equivalently keep-last).
///
/// `--at-head` and `--all-history` are mutually exclusive with each other and
/// with any temporal pin.
///
/// # Errors
///
/// Returns a human-readable message when the flags conflict; callers surface it
/// as a machine-readable `unsupported_combination` diagnostic and exit 1.
#[allow(clippy::fn_params_excessive_bools)]
pub fn resolve_corpus_mode(
    has_temporal_pin: bool,
    at_head: bool,
    all_history: bool,
    has_snapshot: bool,
) -> Result<(CorpusMode, CorpusModeSource), String> {
    if at_head && all_history {
        return Err(
            "--at-head cannot be combined with --all-history; pass at most one corpus selector"
                .to_owned(),
        );
    }
    if has_temporal_pin && (at_head || all_history) {
        return Err(
            "--at-head/--all-history cannot be combined with --at/--as-of; a temporal pin \
             already selects a single-commit corpus"
                .to_owned(),
        );
    }
    if has_temporal_pin {
        return Ok((CorpusMode::CommitPinned, CorpusModeSource::Selector));
    }
    if all_history {
        return Ok((CorpusMode::Union, CorpusModeSource::ExplicitFlag));
    }
    if at_head {
        return Ok((CorpusMode::HeadAnchored, CorpusModeSource::ExplicitFlag));
    }
    if has_snapshot {
        Ok((CorpusMode::HeadAnchored, CorpusModeSource::Default))
    } else {
        Ok((CorpusMode::SingleSnapshot, CorpusModeSource::Default))
    }
}

/// The versions stamped at their own repository's HEAD commit.
///
/// [`non_head_current_record_ids`] drops IDs with no current version, but keeps
/// every VERSION of the IDs that survive — lanes pick the current one
/// themselves. A consumer that must read one field off "the current record"
/// (the issue #117 package catalog) therefore needs this second, version-level
/// test, or a superseded version's stale value speaks for the ID.
///
/// A record with no temporal stamp is current by fallback, matching
/// [`non_head_current_record_ids`]; so is any record in a store with no stamped
/// repository head at all.
#[must_use]
pub fn head_current_versions<'records>(
    records: &'records [GraphRecord],
    index: &RepositoryIndex,
) -> Vec<&'records GraphRecord> {
    let repo_heads = collect_anchor_heads(records, index);
    let retired = if repo_heads.is_empty() {
        HashSet::new()
    } else {
        worktree_retired_code_ids(records)
    };
    records
        .iter()
        .filter(|record| {
            // No stamped head anywhere: every version is current by fallback,
            // exactly as `non_head_current_record_ids` treats that store.
            if repo_heads.is_empty() {
                return true;
            }
            if retired.contains(record.id()) {
                return false;
            }
            let Some(t) = record_temporal(record) else {
                return true;
            };
            index.owner_of(record.id()).map_or_else(
                || repo_heads.values().any(|head| *head == t.git_commit),
                |owner| {
                    repo_heads
                        .get(owner)
                        .is_none_or(|head| t.git_commit == **head)
                },
            )
        })
        .collect()
}

/// The HEAD-anchored corpus: exactly ONE observation per live record ID, the
/// one current at its repository's stamped HEAD (issue #558).
///
/// History replay re-emits a record at every commit under the same stable ID.
/// [`non_head_current_record_ids`] drops the IDs with no HEAD version but keeps
/// every version of the IDs that survive, so a lane that renders records
/// rather than keep-last deduping them (`context`, `subsystem`) listed every
/// historical span of every live symbol, and a lane that picks one version
/// could pick a stale one (issue #529). This view keeps only the versions
/// [`head_current_versions`] calls current (HEAD-commit stamped, or unstamped
/// — a working-tree `eg refresh` writes unstamped records), then keeps the
/// LAST write of each node ID and, separately, of each edge ID, so a refresh
/// written after the replay speaks for the ID. Tombstones are all kept, in
/// write order, so the downstream liveness gate still sees every retirement.
///
/// A store with no stamped repository head is returned whole (fallback b of
/// [`non_head_current_record_ids`]: its keep-last view is the lane's own job).
#[must_use]
pub fn head_anchored_view<'records>(
    records: &'records [GraphRecord],
    index: &RepositoryIndex,
) -> Vec<&'records GraphRecord> {
    if collect_repo_heads(records).is_empty() {
        return records.iter().collect();
    }
    let current = head_current_versions(records, index);
    // Nodes and edges are versioned separately: the graph lets a node and an
    // edge share one stable id (issue #391), and a later write of one kind
    // must never supersede the other (`liveness` keeps separate maps too).
    let mut seen_nodes: HashSet<&str> = HashSet::with_capacity(current.len());
    let mut seen_edges: HashSet<&str> = HashSet::new();
    let mut kept: Vec<&GraphRecord> = current
        .into_iter()
        .rev()
        .filter(|record| match record {
            GraphRecord::Node { id, .. } => seen_nodes.insert(id),
            GraphRecord::Edge { id, .. } => seen_edges.insert(id),
            GraphRecord::Tombstone { .. } => true,
        })
        .collect();
    kept.reverse();
    kept
}

/// The records of a store with no stamped head, without the unstamped node and
/// edge versions that a later unstamped version of the same ID replaces, or
/// `None` when it holds no such version.
///
/// A store read already leaves those versions out; a graph file written by
/// `eg export` or by appending scans carries them (issue #713). Commit-stamped
/// versions stay, and so does every version of a project node, which a store
/// read also returns. Error signatures and occurrence buckets stay too: each
/// version is the observation of one scan, and readers sum them (issue #363).
#[must_use]
pub fn without_superseded_versions(records: &[GraphRecord]) -> Option<Vec<&GraphRecord>> {
    let mut seen_nodes: HashSet<&str> = HashSet::with_capacity(records.len());
    let mut seen_edges: HashSet<&str> = HashSet::with_capacity(records.len());
    let mut kept: Vec<&GraphRecord> = records
        .iter()
        .rev()
        .filter(|record| match record {
            GraphRecord::Node {
                kind: NodeKind::ErrorSignature | NodeKind::LogOccurrenceBucket,
                ..
            } => true,
            GraphRecord::Node {
                id, temporal: None, ..
            } => seen_nodes.insert(id) || id.starts_with("project:v1:"),
            GraphRecord::Edge {
                id, temporal: None, ..
            } => seen_edges.insert(id),
            GraphRecord::Node { .. } | GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => {
                true
            }
        })
        .collect();
    if kept.len() == records.len() {
        return None;
    }
    kept.reverse();
    Some(kept)
}

/// Code-graph record IDs a working-tree tombstone retired AFTER their last
/// write — a file deleted (or a symbol removed) in the working tree and then
/// `eg refresh`ed.
///
/// The HEAD anchor reads a record's commit-stamped history version at the
/// stamped HEAD, and a tombstone never suppresses a history version (that
/// exemption keeps `--at`/`--as-of` honest). Without this set, a symbol the
/// working tree no longer has was therefore resurrected from the HEAD commit
/// snapshot on every store `eg init` built (it replays history), even though
/// `eg refresh` had tombstoned it — while additions and edits from the same
/// refresh did show. The anchor is a CURRENT-state view, so a retirement
/// written after the last write of the id wins there; commit-pinned views are
/// untouched.
///
/// Only `codegraph:` IDs qualify: `eg forget` refuses code facts, so a code
/// tombstone always comes from a working-tree refresh (or a repository
/// eviction, which suppresses everywhere anyway) — never from the issue #231
/// retraction path whose temporal exemption must hold. History replay mints no
/// tombstones. `records` must be in write order.
pub(super) fn worktree_retired_code_ids(records: &[GraphRecord]) -> HashSet<&str> {
    super::liveness::Liveness::new(records)
        .active_tombstoned_ids()
        .into_iter()
        .filter(|id| id.starts_with("codegraph:"))
        .collect()
}

/// The commit each live repository's current state is read at: its stamped
/// HEAD, or its newest indexed commit when a `scan-history` window left that
/// HEAD out (issue #616).
pub(super) fn collect_anchor_heads<'r>(
    records: &'r [GraphRecord],
    index: &RepositoryIndex,
) -> HashMap<&'r str, &'r str> {
    let mut repo_heads = collect_repo_heads(records);
    if !repo_heads.is_empty() {
        for (repo, tip) in window_anchors(records, index) {
            if let Some(head) = repo_heads.get_mut(repo) {
                *head = tip;
            }
        }
    }
    repo_heads
}

/// The stamped HEAD commit SHA of each live repository (`source_snapshot`,
/// issue #82), keyed by `Repository` record ID. Tombstoned repositories and
/// repositories with a non-`Commit` head (`no_git`/`unborn_head`) are absent.
pub(super) fn collect_repo_heads(records: &[GraphRecord]) -> HashMap<&str, &str> {
    let tombstoned: HashSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            GraphRecord::Tombstone { deleted_id, .. } => Some(deleted_id.as_str()),
            _ => None,
        })
        .collect();
    let mut repo_heads = HashMap::new();
    for record in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::Repository,
            source_snapshot: Some(snapshot),
            ..
        } = record
            && !tombstoned.contains(id.as_str())
            && let SnapshotHead::Commit { sha } = &snapshot.head
        {
            repo_heads.insert(id.as_str(), sha.as_str());
        }
    }
    repo_heads
}

/// Extracts the temporal provenance of a node or edge record, if any.
fn record_temporal(record: &GraphRecord) -> Option<&TemporalMetadata> {
    match record {
        GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
            temporal.as_deref()
        }
        GraphRecord::Tombstone { .. } => None,
    }
}

/// Whether ANY live `Repository` node carries a `source_snapshot` HEAD commit,
/// i.e. whether HEAD-anchoring is even possible (issue #427).
///
/// Used to pick the default corpus mode: [`CorpusMode::HeadAnchored`] when true,
/// [`CorpusMode::SingleSnapshot`] (keep-last) when false.
#[must_use]
pub fn store_has_source_snapshot(records: &[GraphRecord]) -> bool {
    !collect_repo_heads(records).is_empty()
}

/// Discloses the corpus a lane actually read, WITHOUT changing its behavior
/// (issue #427, disclosure-only wave).
///
/// This is for "latent Category-A" lanes: lanes designed as current-state that
/// today read the UNION over a scan-history store. They gain no `--at-head`/
/// `--all-history` flags this wave — they only become HONEST by disclosing the
/// corpus they read. `history_behavior` is what the lane does over a
/// scan-history store today (`Union` for these lanes).
///
/// Rule: over a snapshot-less store (plain `scan`, or any store with no
/// `Repository` `source_snapshot`) the store is a single snapshot where
/// head == union, so the disclosure is [`CorpusMode::SingleSnapshot`].
/// Otherwise the disclosure is `history_behavior` (the corpus the lane actually
/// traverses). The source is always [`CorpusModeSource::Default`]; a lane with
/// an `--at`/`--as-of` selector in effect discloses `CommitPinned` +
/// [`CorpusModeSource::Selector`] itself rather than calling this helper.
#[must_use]
pub fn disclose_corpus(
    records: &[GraphRecord],
    history_behavior: CorpusMode,
) -> (CorpusMode, CorpusModeSource, String) {
    let mode = if store_has_source_snapshot(records) {
        history_behavior
    } else {
        CorpusMode::SingleSnapshot
    };
    (
        mode,
        CorpusModeSource::Default,
        mode.disclaimer().to_owned(),
    )
}

/// Computes the set of record IDs that are NOT part of a store's current HEAD
/// state (issue #427), for current-state code lanes that head-anchor by default.
///
/// A record ID is returned (NON-current, to be dropped) only when it has at
/// least one temporal version AND **none** of its versions is current at HEAD.
/// This ID-level grouping matters because history replay re-emits a record at
/// every commit under the SAME stable ID: a symbol that still exists at HEAD is
/// retained (its HEAD version is current) even though earlier off-HEAD versions
/// exist, while a symbol removed before HEAD — whose every version is off-HEAD —
/// is dropped. Callers keep-last dedupe the retained versions, so the surviving
/// version is the HEAD one; a per-version stale record (e.g. a `CALLS` edge that
/// existed only at an earlier commit, whose unique edge ID has no HEAD version)
/// is dropped whole.
///
/// A single version is current under the shared generalization of the inlined
/// `owned_record_is_current` / `unowned_record_is_current` gates in
/// `public_api`/`unreferenced` (so those lanes can be retrofitted to call this
/// in a later phase):
///
/// * No temporal provenance → the ID is always current (fallback a).
/// * No repository carries a snapshot → every ID is current (fallback b: a
///   plain `scan`/snapshot-less store keeps its keep-last-per-id view and is
///   never head-filtered — an empty set is returned).
/// * Owner resolvable and stamped → current iff `git_commit` equals that
///   repository's stamped HEAD.
/// * Owner resolvable but its repository carries no snapshot → current
///   (fallback b, applied per repository).
/// * Owner unresolvable (edges, diagnostics) but some snapshot exists → current
///   iff `git_commit` equals ANY repository's stamped HEAD. Commit SHAs do not
///   collide across repositories in practice; this mirrors the existing
///   `unowned_record_is_current` gate.
///
/// Callers subtract the returned set from their working record set BEFORE
/// traversal.
#[must_use]
pub fn non_head_current_record_ids(
    records: &[GraphRecord],
    index: &RepositoryIndex,
) -> HashSet<String> {
    let repo_heads = collect_anchor_heads(records, index);
    // Fallback (b): snapshot-less store keeps everything (keep-last-per-id).
    if repo_heads.is_empty() {
        return HashSet::new();
    }
    // Group by stable ID: an ID is current if ANY of its versions is current
    // (a HEAD-commit temporal version, or a non-temporal version — fallback a).
    let mut has_current: HashSet<&str> = HashSet::new();
    let mut has_off_head_only: HashSet<&str> = HashSet::new();
    for record in records {
        let id = record.id();
        let Some(t) = record_temporal(record) else {
            has_current.insert(id); // fallback a
            continue;
        };
        if version_at_head(id, t, index, &repo_heads) {
            has_current.insert(id);
        } else {
            has_off_head_only.insert(id);
        }
    }
    let mut not_current: HashSet<String> = has_off_head_only
        .into_iter()
        .filter(|id| !has_current.contains(id))
        .map(str::to_owned)
        .collect();
    not_current.extend(
        worktree_retired_code_ids(records)
            .into_iter()
            .map(str::to_owned),
    );
    not_current
}

/// The records of a history store that are current at HEAD: `records` without
/// the IDs of [`non_head_current_record_ids`], in the same order.
///
/// Borrows when nothing is left out, or when the left-out records come first,
/// as [`put_head_records_last`] leaves them. A copy of a large store is
/// gigabytes, once for each call that runs.
#[must_use]
pub fn head_view<'r>(
    records: &'r [GraphRecord],
    index: &RepositoryIndex,
) -> std::borrow::Cow<'r, [GraphRecord]> {
    let non_current = non_head_current_record_ids(records, index);
    let is_current = |record: &GraphRecord| !non_current.contains(record.id());
    let left_out = records.iter().take_while(|r| !is_current(r)).count();
    let rest = &records[left_out..];
    if rest.iter().all(is_current) {
        return rest.into();
    }
    rest.iter()
        .filter(|r| is_current(r))
        .cloned()
        .collect::<Vec<_>>()
        .into()
}

/// The corpus that a current-state answer reads by default.
///
/// Over a history store that is one version per live ID, the one at `HEAD`
/// ([`head_anchored_view`]). Over any other store it is the last version of
/// each ID ([`without_superseded_versions`]). The order of `records` stays.
///
/// Borrows when nothing is left out, or when the left-out records come first,
/// as [`put_head_records_last`] and [`put_head_versions_last`] leave them. A
/// server that answers over a whole store must not copy it for each call.
#[must_use]
pub fn current_state_view<'r>(
    records: &'r [GraphRecord],
    index: &RepositoryIndex,
) -> std::borrow::Cow<'r, [GraphRecord]> {
    let view = if store_has_source_snapshot(records) {
        head_anchored_view(records, index)
    } else {
        match without_superseded_versions(records) {
            Some(view) => view,
            None => return records.into(),
        }
    };
    // A view keeps the order, so it is the end of `records` exactly when its
    // first record stands where that end begins.
    let end = &records[records.len() - view.len()..];
    let is_end = match (view.first(), end.first()) {
        (Some(kept), Some(first)) => std::ptr::eq(*kept, first),
        _ => true,
    };
    if is_end {
        return end.into();
    }
    view.into_iter().cloned().collect::<Vec<_>>().into()
}

/// Moves the records that are not current at HEAD to the front, so that
/// [`head_view`] is a slice of `records` and not a copy.
///
/// Liveness reads the write order of an ID and of the tombstones that delete
/// it. All versions of an ID move together in their order, and a tombstone
/// stays behind them, so an active one stays active. An ID that was written
/// again after its tombstone would be deleted by the move. Records with such an
/// ID off HEAD keep their order, and the view is a copy.
pub fn put_head_records_last(records: &mut Vec<GraphRecord>) {
    let non_current = non_head_current_record_ids(records, &RepositoryIndex::build(records));
    if non_current.is_empty() {
        return;
    }
    let liveness = super::liveness::Liveness::new(records);
    let written_again = records.iter().any(|record| {
        matches!(record, GraphRecord::Tombstone { deleted_id, .. }
            if non_current.contains(deleted_id) && !liveness.tombstone_active(deleted_id))
    });
    if written_again {
        return;
    }
    let mut left_out: Vec<GraphRecord> = records
        .extract_if(.., |record| non_current.contains(record.id()))
        .collect();
    let moved = left_out.len();
    records.append(&mut left_out);
    records.rotate_right(moved);
}

/// Moves the versions of an ID from other commits in front of the version at
/// HEAD, so that a lane that keeps the last version of an ID reads HEAD.
///
/// A head view holds both when code was deleted and came back: the version
/// that was deleted, and the one of now. An ID that a tombstone names keeps
/// its order, which says whether the tombstone still holds.
pub fn put_head_versions_last(records: &mut Vec<GraphRecord>) {
    let index = RepositoryIndex::build(records);
    let repo_heads = collect_anchor_heads(records, &index);
    if repo_heads.is_empty() {
        return;
    }
    let mut at_head: HashSet<&str> = HashSet::new();
    let mut elsewhere: HashSet<&str> = HashSet::new();
    let mut deleted: HashSet<&str> = HashSet::new();
    for record in &*records {
        if let GraphRecord::Tombstone { deleted_id, .. } = record {
            deleted.insert(deleted_id);
        } else if let Some(t) = record_temporal(record) {
            if version_at_head(record.id(), t, &index, &repo_heads) {
                at_head.insert(record.id());
            } else {
                elsewhere.insert(record.id());
            }
        }
    }
    let moved: HashSet<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| {
            let id = record.id();
            elsewhere.contains(id)
                && at_head.contains(id)
                && !deleted.contains(id)
                && record_temporal(record)
                    .is_some_and(|t| !version_at_head(id, t, &index, &repo_heads))
        })
        .map(|(position, _)| position)
        .collect();
    if moved.is_empty() {
        return;
    }
    let mut position = 0;
    let mut front: Vec<GraphRecord> = records
        .extract_if(.., |_| {
            position += 1;
            moved.contains(&(position - 1))
        })
        .collect();
    let count = front.len();
    records.append(&mut front);
    records.rotate_right(count);
}

/// Which of two versions of one ID speaks for the current state.
///
/// [`non_head_current_record_ids`] keeps every version of an ID that is live
/// at HEAD. A lane that wants one of them must take the version of HEAD, not
/// the newest: a store can also hold a branch whose commits are newer than
/// HEAD (issue #779).
#[derive(Debug)]
pub(super) struct VersionRanks<'r> {
    index: &'r RepositoryIndex,
    repo_heads: HashMap<&'r str, &'r str>,
}

/// A version's rank; the greatest one of an ID is current.
pub(super) type VersionRank<'r> = (u8, Option<DateTime<chrono::FixedOffset>>, &'r str);

impl<'r> VersionRanks<'r> {
    /// The ranks at HEAD of the versions in `records`.
    pub(super) fn at_head(records: &'r [GraphRecord], index: &'r RepositoryIndex) -> Self {
        Self {
            index,
            repo_heads: collect_anchor_heads(records, index),
        }
    }

    /// The ranks by age alone, for a lane that is pinned to a commit.
    pub(super) fn by_age(index: &'r RepositoryIndex) -> Self {
        Self {
            index,
            repo_heads: HashMap::new(),
        }
    }

    /// The rank of `record`. A version with no commit stamp (a working-tree
    /// scan) comes first, then the one at HEAD, then the others by valid time.
    ///
    /// Valid times compare as instants, not as text: history keeps the
    /// committer's local offset. One that does not parse ranks lowest, and the
    /// commit SHA breaks a tie.
    pub(super) fn of<'v>(&self, record: &'v GraphRecord) -> VersionRank<'v> {
        record_temporal(record).map_or((2, None, ""), |t| {
            (
                u8::from(version_at_head(
                    record.id(),
                    t,
                    self.index,
                    &self.repo_heads,
                )),
                DateTime::parse_from_rfc3339(&t.valid_time).ok(),
                t.git_commit.as_str(),
            )
        })
    }
}

/// Whether a temporal version of `id` was recorded at its owning repository's
/// stamped HEAD commit (any repository's HEAD when no owner resolves; a
/// repository with no stamped HEAD counts every version as current).
fn version_at_head(
    id: &str,
    t: &TemporalMetadata,
    index: &RepositoryIndex,
    repo_heads: &HashMap<&str, &str>,
) -> bool {
    index.owner_of(id).map_or_else(
        || repo_heads.values().any(|head| *head == t.git_commit),
        |owner| {
            repo_heads
                .get(owner)
                .is_none_or(|head| t.git_commit == **head)
        },
    )
}

/// The IDs that have a commit-stamped version at their repository's stamped
/// HEAD: present in the COMMITTED HEAD snapshot, whatever a working-tree
/// refresh later retired. Non-temporal (working-tree) versions never count.
pub(super) fn committed_at_head_ids<'r>(
    records: &'r [GraphRecord],
    index: &RepositoryIndex,
) -> HashSet<&'r str> {
    let repo_heads = collect_anchor_heads(records, index);
    records
        .iter()
        .filter(|record| {
            record_temporal(record)
                .is_some_and(|t| version_at_head(record.id(), t, index, &repo_heads))
        })
        .map(GraphRecord::id)
        .collect()
}

/// Finds a symbol record by name at the most recent commit at or before `as_of`.
///
/// `as_of` must be an RFC 3339 timestamp string. Returns an error string if the
/// timestamp cannot be parsed. Returns `None` when no record exists at or before
/// the given instant.
///
/// # Errors
///
/// Returns an error string when `as_of` is not a valid RFC 3339 timestamp.
pub fn symbol_as_of_valid_time<'records>(
    records: &'records [GraphRecord],
    symbol_name: &str,
    as_of: &str,
) -> Result<Option<&'records GraphRecord>, String> {
    let as_of_dt = DateTime::parse_from_rfc3339(as_of)
        .map_err(|e| format!("invalid --as-of timestamp '{as_of}': {e}"))?;

    let mut best: Option<(&GraphRecord, DateTime<chrono::FixedOffset>)> = None;

    for record in records {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            name,
            temporal,
            valid_time,
            ..
        } = record
        else {
            continue;
        };
        if name.as_deref() != Some(symbol_name) {
            continue;
        }
        // Resolve valid_time from history temporal block (history records) or
        // node-level field (current-tree records stamped by with_valid_time_inferred).
        let vt_str = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref());
        let Some(vt_str) = vt_str else {
            continue;
        };
        let Ok(vt) = DateTime::parse_from_rfc3339(vt_str) else {
            continue;
        };
        if vt > as_of_dt {
            continue;
        }
        let is_better = best.as_ref().is_none_or(|(prev_r, prev_vt)| {
            vt > *prev_vt || (vt == *prev_vt && record.id() < prev_r.id())
        });
        if is_better {
            best = Some((record, vt));
        }
    }

    Ok(best.map(|(r, _)| r))
}

/// Resolves the symbol nodes representing the current HEAD state of their respective repositories.
/// Fallbacks to maximum-timestamp matching if Repository metadata or Git context is missing.
#[must_use]
pub fn resolve_head_symbols<'records>(
    records: &'records [GraphRecord],
    symbol_name: &str,
    index: &RepositoryIndex,
    repo: Option<&str>,
) -> Vec<&'records GraphRecord> {
    let mut repo_heads = HashMap::new();
    for record in records {
        if let GraphRecord::Node {
            kind: NodeKind::Repository,
            id,
            source_snapshot: Some(snapshot),
            ..
        } = record
        {
            if let SnapshotHead::Commit { sha } = &snapshot.head {
                repo_heads.insert(id.as_str(), sha.as_str());
            }
        }
    }
    repo_heads.extend(window_anchors(records, index));

    let retired = if repo_heads.is_empty() {
        HashSet::new()
    } else {
        worktree_retired_code_ids(records)
    };
    let mut best: BTreeMap<Option<&str>, &GraphRecord> = BTreeMap::new();
    let mut repos_with_match = HashSet::new();

    for record in records {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            name,
            temporal: Some(t),
            ..
        } = record
        else {
            continue;
        };
        if retired.contains(record.id()) {
            continue;
        }
        if name.as_deref() != Some(symbol_name) {
            continue;
        }
        let owner = index.owner_of(record.id());
        if let Some(repo_id) = repo {
            if owner != Some(repo_id) {
                continue;
            }
        }
        if let Some(owner_id) = owner {
            if let Some(&head_sha) = repo_heads.get(owner_id) {
                if t.git_commit == head_sha {
                    let is_better = best
                        .get(&owner)
                        .is_none_or(|prev_r| record.id() < prev_r.id());
                    if is_better {
                        best.insert(owner, record);
                        repos_with_match.insert(owner_id);
                    }
                }
            }
        }
    }

    let mut matched: Vec<&GraphRecord> = best.into_values().collect();

    let mut fallback_repos = Vec::new();
    if let Some(repo_id) = repo {
        if !repos_with_match.contains(repo_id) {
            fallback_repos.push(Some(repo_id));
        }
    } else {
        for record in records {
            if let GraphRecord::Node {
                kind: NodeKind::Symbol,
                name,
                ..
            } = record
            {
                if name.as_deref() == Some(symbol_name) {
                    let owner = index.owner_of(record.id());
                    if let Some(o) = owner {
                        if !repos_with_match.contains(o) {
                            fallback_repos.push(Some(o));
                        }
                    } else if repos_with_match.is_empty() {
                        fallback_repos.push(None);
                    }
                }
            }
        }
    }

    fallback_repos.sort();
    fallback_repos.dedup();

    for r_opt in fallback_repos {
        let mut best: Option<(&GraphRecord, DateTime<chrono::FixedOffset>)> = None;
        for record in records {
            let GraphRecord::Node {
                kind: NodeKind::Symbol,
                name,
                temporal,
                valid_time,
                ..
            } = record
            else {
                continue;
            };
            if name.as_deref() != Some(symbol_name) || retired.contains(record.id()) {
                continue;
            }
            let owner = index.owner_of(record.id());
            if owner != r_opt {
                continue;
            }
            let vt_str = temporal
                .as_ref()
                .map(|t| t.valid_time.as_str())
                .or(valid_time.as_deref());
            let Some(vt_str) = vt_str else {
                continue;
            };
            let Ok(vt) = DateTime::parse_from_rfc3339(vt_str) else {
                continue;
            };
            let is_better = best.as_ref().is_none_or(|(prev_r, prev_vt)| {
                vt > *prev_vt || (vt == *prev_vt && record.id() < prev_r.id())
            });
            if is_better {
                best = Some((record, vt));
            }
        }
        if let Some((r, _)) = best {
            matched.push(r);
        }
    }

    matched.sort_by(|left, right| left.id().cmp(right.id()));
    matched
}

/// Resolves the symbol nodes representing the state of their respective repositories as of a specific valid time.
///
/// Strictly filters candidate symbol commits by repository HEAD lineage before picking the newest.
/// Fallbacks to maximum-timestamp matching if Repository metadata or Git context is missing.
///
/// # Errors
///
/// Returns an error if the `--as-of` timestamp is not a valid RFC3339 string.
#[allow(clippy::implicit_hasher)]
pub fn resolve_as_of_symbols<'records>(
    records: &'records [GraphRecord],
    symbol_name: &str,
    as_of: &str,
    index: &RepositoryIndex,
    repo: Option<&str>,
    commit_parents: &HashMap<&str, &'records [String]>,
    commit_nodes: &HashMap<&str, Vec<&'records GraphRecord>>,
) -> Result<Vec<&'records GraphRecord>, String> {
    let as_of_dt = DateTime::parse_from_rfc3339(as_of)
        .map_err(|e| format!("invalid --as-of timestamp '{as_of}': {e}"))?;

    // Find HEAD commit of each repository
    let mut repo_heads = HashMap::new();
    for record in records {
        if let GraphRecord::Node {
            kind: NodeKind::Repository,
            id,
            source_snapshot: Some(snapshot),
            ..
        } = record
        {
            if let SnapshotHead::Commit { sha } = &snapshot.head {
                repo_heads.insert(id.as_str(), sha.as_str());
            }
        }
    }
    repo_heads.extend(window_lineage_tips(records, index));

    // For each repository owner, compute its filtered lineage (ancestors of HEAD as of as_of_dt)
    let mut repo_lineages = HashMap::new();
    for (&repo_id, &head_sha) in &repo_heads {
        if let Some(repo_filter) = repo {
            if repo_id != repo_filter {
                continue;
            }
        }

        // Traverse ancestry from head_sha
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(head_sha);

        while let Some(sha) = queue.pop_front() {
            if visited.insert(sha) {
                if let Some(&parents) = commit_parents.get(sha) {
                    for parent in parents {
                        let p_str = parent.as_str();
                        if !visited.contains(p_str) {
                            queue.push_back(p_str);
                        }
                    }
                }
            }
        }

        // Filter visited commits by valid_time <= as_of_dt
        let mut filtered = HashSet::new();
        for sha in visited {
            if let Some(c_nodes) = commit_nodes.get(sha) {
                let has_valid_node = c_nodes.iter().any(|c_node| {
                    let owner = index.owner_of(c_node.id());
                    if owner.is_some_and(|o| o != repo_id) {
                        return false;
                    }
                    if let GraphRecord::Node {
                        temporal: Some(t), ..
                    } = c_node
                    {
                        if let Ok(vt) = DateTime::parse_from_rfc3339(&t.valid_time) {
                            return vt <= as_of_dt;
                        }
                    }
                    false
                });
                if has_valid_node {
                    filtered.insert(sha);
                }
            }
        }
        repo_lineages.insert(repo_id, filtered);
    }

    // Now, find all candidate symbols that are on the computed lineages and <= as_of_dt
    let mut best: BTreeMap<Option<&str>, (&GraphRecord, DateTime<chrono::FixedOffset>)> =
        BTreeMap::new();

    for record in records {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            name,
            temporal,
            valid_time,
            ..
        } = record
        else {
            continue;
        };
        if name.as_deref() != Some(symbol_name) {
            continue;
        }
        let owner = index.owner_of(record.id());
        if let Some(repo_id) = repo {
            if owner != Some(repo_id) {
                continue;
            }
        }

        // Must be on the lineage of its owner repository
        if let Some(owner_id) = owner {
            if let Some(lineage) = repo_lineages.get(owner_id) {
                let Some(t) = temporal else {
                    continue;
                };
                if !lineage.contains(t.git_commit.as_str()) {
                    continue;
                }
            }
        }

        let vt_str = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref());
        let Some(vt_str) = vt_str else {
            continue;
        };
        let Ok(vt) = DateTime::parse_from_rfc3339(vt_str) else {
            continue;
        };
        if vt > as_of_dt {
            continue;
        }

        let is_better = best.get(&owner).is_none_or(|(prev_r, prev_vt)| {
            vt > *prev_vt || (vt == *prev_vt && record.id() < prev_r.id())
        });
        if is_better {
            best.insert(owner, (record, vt));
        }
    }

    let mut results: Vec<&GraphRecord> = best.into_values().map(|(r, _)| r).collect();
    results.sort_by(|left, right| left.id().cmp(right.id()));
    Ok(results)
}

#[cfg(test)]
mod corpus_tests {
    //! Unit coverage for the shared corpus-mode selection (issue #427):
    //! flag-precedence resolution, the HEAD-current record-id gate and its
    //! documented fallbacks, and snapshot detection.
    use super::*;
    use crate::ir::{EdgeLabel, SnapshotHead, SourceSnapshotPayload, SourceSpan};

    const T1: &str = "2026-01-01T00:00:00Z";
    const T2: &str = "2026-02-01T00:00:00Z";
    const C1: &str = "aaaa1111";
    const C2: &str = "bbbb2222";

    fn temporal(commit: &str, vt: &str) -> TemporalMetadata {
        TemporalMetadata {
            git_commit: commit.to_owned(),
            git_parent_commits: Vec::new(),
            valid_time: vt.to_owned(),
            author_time: Some(vt.to_owned()),
            observed_at: vt.to_owned(),
            valid_time_source: Some("git_commit_committer_date".to_owned()),
        }
    }

    fn repo_node(id: &str, head: Option<&str>) -> GraphRecord {
        let node = GraphRecord::node(
            id.to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "Repository".to_owned(),
        );
        match head {
            Some(sha) => node.with_source_snapshot(SourceSnapshotPayload {
                head: SnapshotHead::Commit {
                    sha: sha.to_owned(),
                },
                dirty: false,
                repository_id: id.to_owned(),
                scanned_at: T2.to_owned(),
            }),
            None => node,
        }
    }

    fn sym(id: &str, name: &str, commit: &str, vt: &str) -> GraphRecord {
        GraphRecord::syntax_node(
            id.to_owned(),
            NodeKind::Symbol,
            "src/h.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 2,
                start_column: None,
                end_column: None,
            },
            name.to_owned(),
            "rust",
            format!("fn {name}"),
        )
        .with_temporal(temporal(commit, vt))
    }

    /// A version from a working-tree scan: no commit.
    fn tree_sym(id: &str) -> GraphRecord {
        let mut record = sym(id, "s", C2, T2);
        if let GraphRecord::Node { temporal, .. } = &mut record {
            *temporal = None;
        }
        record
    }

    // ── refresh-retired symbols vs the HEAD anchor ──────────────────────────
    fn retire(deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("codegraph:tomb:{deleted_id}"),
            schema_version: 1,
            deleted_id: deleted_id.to_owned(),
            summary: "retired".to_owned(),
            producer: None,
        }
    }

    /// A tombstone written after a symbol's HEAD snapshot (an `eg refresh`
    /// of a working tree that deleted it) takes the symbol out of the
    /// current HEAD view, while the history version survives for `--at`.
    /// Before, the HEAD snapshot kept answering as live.
    #[test]
    fn refresh_retired_symbol_is_not_current_at_head_but_is_reported_deleted() {
        let records = vec![
            repo_node("codegraph:repo", Some(C2)),
            sym("codegraph:gone", "gone", C2, T2),
            sym("codegraph:kept", "kept", C2, T2),
            retire("codegraph:gone"),
        ];
        let index = RepositoryIndex::build(&records);

        let not_current = non_head_current_record_ids(&records, &index);
        assert!(not_current.contains("codegraph:gone"));
        assert!(!not_current.contains("codegraph:kept"));
        let current: Vec<&str> = head_current_versions(&records, &index)
            .into_iter()
            .map(GraphRecord::id)
            .collect();
        assert!(!current.contains(&"codegraph:gone"));
        assert!(current.contains(&"codegraph:kept"));

        let deleted = crate::query::deleted_symbols_named(&records, &[], "gone", &index, true);
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0].record.id(), "codegraph:gone");
        assert_eq!(
            deleted[0].deletion.basis,
            crate::query::DeletionBasis::Refresh
        );
        assert_eq!(deleted[0].deletion.scanned_head_commit.as_deref(), Some(C2));
        assert_eq!(
            deleted[0].deletion.tombstone_record_id.as_deref(),
            Some("codegraph:tomb:codegraph:gone")
        );
        assert!(
            crate::query::deleted_symbols_named(&records, &[], "kept", &index, true).is_empty(),
            "a live symbol is never reported deleted"
        );
    }

    /// A re-added symbol (written AFTER its tombstone) is live again and is
    /// not reported deleted.
    #[test]
    fn re_added_symbol_is_not_reported_deleted() {
        let records = vec![
            repo_node("codegraph:repo", Some(C2)),
            sym("codegraph:back", "back", C1, T1),
            retire("codegraph:back"),
            sym("codegraph:back", "back", C2, T2),
        ];
        let index = RepositoryIndex::build(&records);
        assert!(!non_head_current_record_ids(&records, &index).contains("codegraph:back"));
        assert!(
            crate::query::deleted_symbols_named(&records, &[], "back", &index, true).is_empty()
        );
    }

    /// A node the serving read dropped (supplied as a retired node) is still
    /// found and marked; a non-code retracted record never is.
    #[test]
    fn retired_nodes_from_the_store_are_reported_but_only_code_records() {
        let gone = GraphRecord::syntax_node(
            "codegraph:flat".to_owned(),
            NodeKind::Symbol,
            "src/f.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 1,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "flat".to_owned(),
            "rust",
            "fn flat".to_owned(),
        );
        let mut agent = gone.clone();
        if let GraphRecord::Node { id, .. } = &mut agent {
            *id = "agent_memory:v1:flat".to_owned();
        }
        let records = vec![retire("codegraph:flat"), retire("agent_memory:v1:flat")];
        let retired = vec![gone, agent];
        let index = RepositoryIndex::build(&records);
        let deleted =
            crate::query::deleted_symbols_named(&records, &retired, "flat", &index, false);
        assert_eq!(deleted.len(), 1, "{deleted:?}");
        assert_eq!(deleted[0].record.id(), "codegraph:flat");
        assert_eq!(
            deleted[0].deletion.scanned_head_commit, None,
            "no HEAD recorded"
        );
    }

    // ── resolve_corpus_mode precedence ──────────────────────────────────────
    #[test]
    fn temporal_pin_is_commit_pinned_via_selector() {
        assert_eq!(
            resolve_corpus_mode(true, false, false, true).unwrap(),
            (CorpusMode::CommitPinned, CorpusModeSource::Selector)
        );
    }

    #[test]
    fn all_history_flag_is_union() {
        assert_eq!(
            resolve_corpus_mode(false, false, true, true).unwrap(),
            (CorpusMode::Union, CorpusModeSource::ExplicitFlag)
        );
    }

    #[test]
    fn at_head_flag_is_head_anchored() {
        assert_eq!(
            resolve_corpus_mode(false, true, false, false).unwrap(),
            (CorpusMode::HeadAnchored, CorpusModeSource::ExplicitFlag)
        );
    }

    #[test]
    fn default_head_anchors_when_snapshot_present() {
        assert_eq!(
            resolve_corpus_mode(false, false, false, true).unwrap(),
            (CorpusMode::HeadAnchored, CorpusModeSource::Default)
        );
    }

    #[test]
    fn default_single_snapshot_without_snapshot() {
        assert_eq!(
            resolve_corpus_mode(false, false, false, false).unwrap(),
            (CorpusMode::SingleSnapshot, CorpusModeSource::Default)
        );
    }

    #[test]
    fn at_head_and_all_history_conflict() {
        assert!(resolve_corpus_mode(false, true, true, true).is_err());
    }

    #[test]
    fn temporal_pin_and_corpus_flag_conflict() {
        assert!(resolve_corpus_mode(true, true, false, true).is_err());
        assert!(resolve_corpus_mode(true, false, true, true).is_err());
    }

    #[test]
    fn mode_and_source_wire_strings_are_stable() {
        assert_eq!(CorpusMode::HeadAnchored.as_str(), "head_anchored");
        assert_eq!(CorpusMode::Union.as_str(), "union");
        assert_eq!(CorpusMode::CommitPinned.as_str(), "commit_pinned");
        assert_eq!(CorpusMode::SingleSnapshot.as_str(), "single_snapshot");
        assert_eq!(CorpusModeSource::Default.as_str(), "default");
        assert_eq!(CorpusModeSource::ExplicitFlag.as_str(), "explicit_flag");
        assert_eq!(CorpusModeSource::Selector.as_str(), "selector");
    }

    // ── store_has_source_snapshot ───────────────────────────────────────────
    #[test]
    fn snapshot_detection() {
        assert!(store_has_source_snapshot(&[repo_node("repo", Some(C2))]));
        assert!(!store_has_source_snapshot(&[repo_node("repo", None)]));
        assert!(!store_has_source_snapshot(&[]));
    }

    // ── non_head_current_record_ids ─────────────────────────────────────────
    #[test]
    fn snapshotless_store_filters_nothing_fallback_b() {
        // No Repository snapshot: keep-last, never head-filter.
        let records = vec![
            sym("codegraph:v5:a", "a", C1, T1),
            sym("codegraph:v5:b", "b", C2, T2),
        ];
        let index = RepositoryIndex::build(&records);
        assert!(non_head_current_record_ids(&records, &index).is_empty());
    }

    /// The view borrows once the records are ordered, and holds the same
    /// records as the copy did before.
    #[test]
    fn ordered_records_give_the_head_view_without_a_copy() {
        use std::borrow::Cow;

        let mut records = vec![
            sym("codegraph:old", "old", C1, T1),
            sym("codegraph:a", "a", C1, T1),
            repo_node("repo", Some(C2)),
            sym("codegraph:old2", "old2", C1, T1),
            sym("codegraph:a", "a", C2, T2),
            sym("codegraph:b", "b", C2, T2),
        ];
        let index = RepositoryIndex::build(&records);
        let copied = head_view(&records, &index).into_owned();
        assert_eq!(copied.len(), 4);
        assert!(matches!(head_view(&records, &index), Cow::Owned(_)));

        let before = records.clone();
        put_head_records_last(&mut records);
        let Cow::Borrowed(view) = head_view(&records, &index) else {
            panic!("the view of ordered records is a slice");
        };
        assert_eq!(view, copied, "same records, same order");
        assert_eq!(
            records[..2],
            [before[0].clone(), before[3].clone()],
            "nothing is lost"
        );
    }

    /// Whatever the order of commits, refreshes and tombstones, ordering the
    /// records changes no view and revives or deletes nothing.
    #[test]
    fn ordering_the_records_changes_no_answer() {
        use rand::{Rng, SeedableRng, rngs::StdRng};

        let mut rng = StdRng::seed_from_u64(22);
        let ids = ["codegraph:a", "codegraph:b", "codegraph:c"];
        let mut borrowed = 0;
        for _ in 0..4_000 {
            let mut records = vec![repo_node("repo", Some(C2))];
            for _ in 0..rng.gen_range(0..8) {
                let id = ids[rng.gen_range(0..ids.len())];
                records.push(match rng.gen_range(0..4) {
                    0 => sym(id, "s", C1, T1),
                    1 => sym(id, "s", C2, T2),
                    2 => tree_sym(id),
                    _ => retire(id),
                });
            }
            let answers = |records: &[GraphRecord]| {
                let index = RepositoryIndex::build(records);
                let live = super::super::liveness::Liveness::new(records);
                (
                    head_view(records, &index).into_owned(),
                    ids.map(|id| (live.deleted(id), live.tombstone_active(id))),
                )
            };
            let before = answers(&records);
            put_head_records_last(&mut records);
            assert_eq!(answers(&records), before, "{records:?}");
            let index = RepositoryIndex::build(&records);
            borrowed += usize::from(matches!(
                head_view(&records, &index),
                std::borrow::Cow::Borrowed(_)
            ));
        }
        assert!(borrowed > 2_000, "only {borrowed} of 4000 views are shared");
    }

    #[test]
    fn the_version_at_head_speaks_for_code_that_came_back() {
        let mut records = vec![
            repo_node("repo", Some(C2)),
            sym("codegraph:a", "a", C2, T2),
            sym("codegraph:a", "a", C1, T1),
            sym("codegraph:b", "b", C1, T1),
            sym("codegraph:c", "c", C2, T2),
            retire("codegraph:c"),
            sym("codegraph:c", "c", C1, T1),
        ];
        let kept = records.clone();
        put_head_versions_last(&mut records);
        assert_eq!(records[0], kept[2], "the old version of `a` goes first");
        assert_eq!(records[1..3], kept[..2]);
        assert_eq!(records[3..], kept[3..], "a tombstoned ID keeps its order");
    }

    /// A store with no HEAD stamp keeps its order and is its own view.
    #[test]
    fn a_store_without_a_snapshot_is_its_own_head_view() {
        let mut records = vec![
            sym("codegraph:a", "a", C1, T1),
            sym("codegraph:b", "b", C2, T2),
        ];
        let before = records.clone();
        put_head_records_last(&mut records);
        assert_eq!(records, before);
        let index = RepositoryIndex::build(&records);
        assert!(matches!(
            head_view(&records, &index),
            std::borrow::Cow::Borrowed(view) if view.len() == 2
        ));
    }

    #[test]
    fn owned_symbol_off_head_is_non_current() {
        // Repo HEAD is C2. An owned symbol stamped at C1 is non-current; one at
        // C2 is current. An unowned CALLS edge is head-anchored by any-head.
        let repo_id = "codegraph:v5:repo";
        let file_id = "codegraph:v5:file";
        let a_id = "codegraph:v5:a";
        let b_id = "codegraph:v5:b";
        let records = vec![
            repo_node(repo_id, Some(C2)),
            GraphRecord::syntax_node(
                file_id.to_owned(),
                NodeKind::File,
                "src/h.rs".to_owned(),
                SourceSpan {
                    start_byte: 0,
                    end_byte: 10,
                    start_line: 1,
                    end_line: 2,
                    start_column: None,
                    end_column: None,
                },
                "h.rs".to_owned(),
                "rust",
                "file".to_owned(),
            ),
            GraphRecord::edge(
                EdgeLabel::Contains,
                repo_id.to_owned(),
                file_id.to_owned(),
                None,
                "contains".to_owned(),
            ),
            GraphRecord::edge(
                EdgeLabel::Defines,
                file_id.to_owned(),
                a_id.to_owned(),
                None,
                "defines a".to_owned(),
            ),
            GraphRecord::edge(
                EdgeLabel::Defines,
                file_id.to_owned(),
                b_id.to_owned(),
                None,
                "defines b".to_owned(),
            ),
            sym(a_id, "a", C1, T1),
            sym(b_id, "b", C2, T2),
            GraphRecord::edge(
                EdgeLabel::Calls,
                a_id.to_owned(),
                b_id.to_owned(),
                Some("1.0".to_owned()),
                "stale call".to_owned(),
            )
            .with_temporal(temporal(C1, T1)),
        ];
        let index = RepositoryIndex::build(&records);
        let non_current = non_head_current_record_ids(&records, &index);
        assert!(non_current.contains(a_id), "C1 symbol is off HEAD");
        assert!(!non_current.contains(b_id), "C2 symbol is at HEAD");
        // The stale CALLS edge (git_commit C1, unowned) is head-anchored out.
        let stale_edge_id = records
            .iter()
            .find_map(|r| match r {
                GraphRecord::Edge {
                    id,
                    label: EdgeLabel::Calls,
                    ..
                } => Some(id.as_str()),
                _ => None,
            })
            .expect("calls edge");
        assert!(
            non_current.contains(stale_edge_id),
            "an unowned stale-commit edge is filtered by the any-head rule"
        );
    }

    #[test]
    fn record_without_temporal_is_always_current() {
        // A snapshot exists, but a record with no temporal provenance is kept.
        let repo_id = "codegraph:v5:repo";
        let mut records = vec![repo_node(repo_id, Some(C2))];
        records.push(GraphRecord::syntax_node(
            "codegraph:v5:notemporal".to_owned(),
            NodeKind::Symbol,
            "src/h.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 2,
                start_column: None,
                end_column: None,
            },
            "n".to_owned(),
            "rust",
            "fn n".to_owned(),
        ));
        let index = RepositoryIndex::build(&records);
        assert!(!non_head_current_record_ids(&records, &index).contains("codegraph:v5:notemporal"));
    }

    // ── disclose_corpus ─────────────────────────────────────────────────────
    #[test]
    fn disclose_corpus_snapshotless_is_single_snapshot() {
        // A plain scan / snapshot-less store: head == union, disclose single.
        let records = vec![
            sym("codegraph:v5:a", "a", C1, T1),
            sym("codegraph:v5:b", "b", C2, T2),
        ];
        let (mode, source, disclaimer) = disclose_corpus(&records, CorpusMode::Union);
        assert_eq!(mode, CorpusMode::SingleSnapshot);
        assert_eq!(source, CorpusModeSource::Default);
        assert_eq!(disclaimer, CorpusMode::SingleSnapshot.disclaimer());
    }

    #[test]
    fn disclose_corpus_with_snapshot_is_history_behavior() {
        // A scan-history store with a source_snapshot: disclose the corpus the
        // lane actually reads (Union for latent Cat-A lanes).
        let records = vec![
            repo_node("codegraph:v5:repo", Some(C2)),
            sym("codegraph:v5:a", "a", C1, T1),
        ];
        let (mode, source, disclaimer) = disclose_corpus(&records, CorpusMode::Union);
        assert_eq!(mode, CorpusMode::Union);
        assert_eq!(source, CorpusModeSource::Default);
        assert_eq!(disclaimer, CorpusMode::Union.disclaimer());
    }

    // ── head_anchored_view (issue #558) ─────────────────────────────────────
    fn unstamped(mut record: GraphRecord) -> GraphRecord {
        if let GraphRecord::Node { temporal, .. } = &mut record {
            *temporal = None;
        }
        record
    }

    /// A live symbol re-emitted at every commit keeps ONLY its HEAD version;
    /// the union-equivalent "every version of a surviving ID" was the bug.
    #[test]
    fn head_anchored_view_keeps_one_head_version_per_live_id() {
        let records = vec![
            repo_node("codegraph:repo", Some(C2)),
            sym("codegraph:alpha", "alpha", C1, T1),
            sym("codegraph:alpha", "alpha", C2, T2),
            sym("codegraph:gone", "gone", C1, T1),
        ];
        let index = RepositoryIndex::build(&records);
        let view = head_anchored_view(&records, &index);
        let alpha: Vec<&GraphRecord> = view
            .iter()
            .copied()
            .filter(|r| r.id() == "codegraph:alpha")
            .collect();
        assert_eq!(alpha.len(), 1, "one observation per live id: {alpha:?}");
        assert_eq!(
            record_temporal(alpha[0]).map(|t| t.git_commit.as_str()),
            Some(C2),
            "the surviving observation is the HEAD one"
        );
        assert!(
            view.iter().all(|r| r.id() != "codegraph:gone"),
            "an id with no HEAD version is dropped"
        );
    }

    /// A working-tree refresh writes an unstamped version after the replay;
    /// as the last write it speaks for the id, and the HEAD replay version
    /// is not listed beside it.
    #[test]
    fn head_anchored_view_last_unstamped_refresh_write_wins() {
        let refreshed = unstamped(sym("codegraph:alpha", "alpha_refreshed", C2, T2));
        let records = vec![
            repo_node("codegraph:repo", Some(C2)),
            sym("codegraph:alpha", "alpha", C1, T1),
            sym("codegraph:alpha", "alpha", C2, T2),
            refreshed.clone(),
        ];
        let index = RepositoryIndex::build(&records);
        let view = head_anchored_view(&records, &index);
        let alpha: Vec<&GraphRecord> = view
            .iter()
            .copied()
            .filter(|r| r.id() == "codegraph:alpha")
            .collect();
        assert_eq!(alpha, vec![&refreshed]);
    }

    /// The view of [`current_state_view`] is [`head_anchored_view`]. It is a
    /// slice once the left-out versions stand in front, and its own view.
    #[test]
    fn current_state_view_copies_only_when_a_left_out_version_is_between() {
        use std::borrow::Cow;

        let mut records = vec![
            sym("codegraph:alpha", "alpha", C1, T1),
            repo_node("codegraph:repo", Some(C2)),
            sym("codegraph:gone", "gone", C1, T1),
            sym("codegraph:alpha", "alpha", C2, T2),
        ];
        let index = RepositoryIndex::build(&records);
        let expected: Vec<GraphRecord> = head_anchored_view(&records, &index)
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(expected.len(), 2);
        let view = current_state_view(&records, &index);
        assert!(matches!(view, Cow::Owned(_)));
        assert_eq!(*view, *expected);

        put_head_versions_last(&mut records);
        put_head_records_last(&mut records);
        let view = current_state_view(&records, &index);
        assert!(matches!(view, Cow::Borrowed(_)));
        assert_eq!(*view, *expected);
        assert_eq!(*current_state_view(&expected, &index), *expected);
    }

    /// Without a stamped head the last unstamped write of an ID is its state.
    #[test]
    fn current_state_view_of_a_plain_store_keeps_the_last_write() {
        let old = unstamped(sym("codegraph:alpha", "old", C1, T1));
        let new = unstamped(sym("codegraph:alpha", "new", C1, T1));
        let beta = unstamped(sym("codegraph:beta", "beta", C1, T1));
        for (records, expected) in [
            (vec![], vec![]),
            (vec![beta.clone()], vec![beta.clone()]),
            (vec![old.clone(), new.clone()], vec![new.clone()]),
            (vec![beta.clone(), old, new.clone()], vec![beta, new]),
        ] {
            let index = RepositoryIndex::build(&records);
            assert_eq!(*current_state_view(&records, &index), *expected);
        }
    }

    /// Tombstones survive in write order, and a refresh-retired id is out.
    #[test]
    fn head_anchored_view_keeps_tombstones_and_drops_retired_ids() {
        let records = vec![
            repo_node("codegraph:repo", Some(C2)),
            sym("codegraph:gone", "gone", C2, T2),
            sym("codegraph:kept", "kept", C2, T2),
            retire("codegraph:gone"),
        ];
        let index = RepositoryIndex::build(&records);
        let ids: Vec<&str> = head_anchored_view(&records, &index)
            .into_iter()
            .map(GraphRecord::id)
            .collect();
        assert_eq!(
            ids,
            vec![
                "codegraph:repo",
                "codegraph:kept",
                "codegraph:tomb:codegraph:gone"
            ]
        );
    }

    /// A node and an edge sharing one stable id are versioned separately: a
    /// later node write must not drop the edge (issue #391 shadowing case).
    #[test]
    fn head_anchored_view_keeps_node_and_edge_sharing_an_id() {
        let edge = GraphRecord::edge(
            EdgeLabel::Calls,
            "codegraph:a".to_owned(),
            "codegraph:b".to_owned(),
            None,
            "call".to_owned(),
        );
        let shared = edge.id().to_owned();
        let shadow = sym(&shared, "shadow", C2, T2);
        let records = vec![repo_node("codegraph:repo", Some(C2)), edge, shadow];
        let index = RepositoryIndex::build(&records);
        let view = head_anchored_view(&records, &index);
        assert!(
            view.iter()
                .any(|r| matches!(r, GraphRecord::Edge { id, .. } if *id == shared))
        );
        assert!(
            view.iter()
                .any(|r| matches!(r, GraphRecord::Node { id, .. } if *id == shared))
        );
    }

    /// The last unstamped version of an ID stays; commit-stamped versions,
    /// project nodes and log observations do not replace each other.
    #[test]
    fn without_superseded_versions_keeps_the_last_unstamped_write() {
        let unstamped = |id: &str, summary: &str| {
            let kind = match id {
                "log:v1:signature" => NodeKind::ErrorSignature,
                "log:v1:bucket" => NodeKind::LogOccurrenceBucket,
                _ => NodeKind::Symbol,
            };
            GraphRecord::node(id.to_owned(), kind, None, None, None, summary.to_owned())
        };
        let records = vec![
            sym("codegraph:alpha", "alpha", C1, T1),
            unstamped("codegraph:alpha", "old"),
            unstamped("project:v1:task", "open"),
            unstamped("project:v1:task", "closed"),
            unstamped("log:v1:signature", "scan 1"),
            unstamped("log:v1:signature", "scan 2"),
            unstamped("log:v1:bucket", "scan 1"),
            unstamped("log:v1:bucket", "scan 2"),
            unstamped("codegraph:alpha", "new"),
        ];
        let kept: Vec<GraphRecord> = without_superseded_versions(&records)
            .expect("one version is superseded")
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(kept[..1], records[..1]);
        assert_eq!(kept[1..], records[2..]);
        assert!(without_superseded_versions(&kept).is_none());
    }

    /// A store with no stamped head is returned whole, every version kept.
    #[test]
    fn head_anchored_view_snapshotless_store_is_unchanged() {
        let records = vec![
            sym("codegraph:alpha", "alpha", C1, T1),
            sym("codegraph:alpha", "alpha", C2, T2),
        ];
        let index = RepositoryIndex::build(&records);
        assert_eq!(head_anchored_view(&records, &index).len(), 2);
    }
}
