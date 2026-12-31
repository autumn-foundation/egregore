//! Per-commit delta encoding of `scan-history` graphs.
//!
//! A full history replay extracts the whole tree at every commit, but most
//! records are identical from one commit to the next. A delta-encoded graph
//! writes a record at a commit only when it differs (temporal provenance
//! aside) from the record of the same ID at the commit replayed just before,
//! and lists on the commit's `Commit` node the IDs that disappeared
//! ([`HistoryDeltaPayload`]). On Egregore's own history this turns about
//! 527k records per commit into a few thousand.
//!
//! Readers keep their per-commit view: [`materialize`] rebuilds every
//! commit's full state from the deltas, stamping each carried record with the
//! commit's own temporal metadata, so the result is the graph a full-copy
//! replay would have written. It is idempotent: a graph that already repeats
//! every record at every commit (a legacy replay, or one already
//! materialized) comes back with the same records.
//!
//! # Encoding rule
//!
//! For a commit `C` replayed right after `B` (`base_commit`), with `S(X)` the
//! set of records stamped with commit `X` in a full-copy replay, grouped by
//! stable ID:
//!
//! * every group of `S(C)` whose content differs from the group of the same
//!   ID in `S(B)`, or has no group in `S(B)`, is written stamped with `C`;
//! * every ID with a group in `S(B)` and none in `S(C)` is listed in `C`'s
//!   `retired`;
//! * the first commit of a replay has no base and writes all of `S(C)`.
//!
//! Content means the record with its `temporal` and `producer` fields
//! removed; the replay stamps every record of a commit with that commit's
//! temporal metadata, so nothing else varies between two identical records.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
};

use crate::ir::{
    EdgeLabel, GraphRecord, HistoryDeltaPayload, NodeKind, SnapshotHead, TemporalMetadata,
};
use crate::shared_value::Shared;

/// Content fingerprint of one record group: a BLAKE3 hash.
pub type Fingerprint = [u8; 32];

/// Per-ID content fingerprints of one commit's state.
pub type DeltaState = HashMap<String, Fingerprint>;

/// The temporal metadata a record carries, if any.
fn record_temporal(record: &GraphRecord) -> Option<&TemporalMetadata> {
    match record {
        GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
            temporal.as_deref()
        }
        GraphRecord::Tombstone { .. } => None,
    }
}

/// The commit SHA a record is stamped with, if any.
fn record_commit(record: &GraphRecord) -> Option<&str> {
    record_temporal(record).map(|temporal| temporal.git_commit.as_str())
}

/// The commit in the `source_snapshot` of a `Repository` node.
fn stamped_head(record: &GraphRecord) -> Option<&str> {
    match &record.source_snapshot()?.head {
        SnapshotHead::Commit { sha } => Some(sha),
        SnapshotHead::NoGit | SnapshotHead::UnbornHead => None,
    }
}

/// Whether `record` is a fact a `scan-history` replay writes, and so takes
/// part in delta inheritance.
///
/// Only replay-owned code facts are carried from commit to commit. A record
/// another producer wrote with a commit stamp (a captured `BenchmarkRun`, a
/// commit-pinned agent-memory evidence edge, a semantic drift measurement)
/// describes that one commit and is never copied to later ones, even when
/// its SHA is a delta-chain commit. The matches have no wildcard arm, so a
/// new kind or label fails to compile until it is classified.
pub(crate) fn is_replay_owned(record: &GraphRecord) -> bool {
    match record {
        GraphRecord::Node { kind, domain, .. } => is_replay_owned_node(*kind, domain.as_deref()),
        GraphRecord::Edge { label, .. } => is_replay_edge_label(*label),
        GraphRecord::Tombstone { .. } => false,
    }
}

/// [`is_replay_owned`] of a node of this kind and domain.
fn is_replay_owned_node(kind: NodeKind, domain: Option<&str>) -> bool {
    domain.is_none_or(|domain| domain == "codegraph") && is_replay_node_kind(kind)
}

/// Whether the head view keeps a record's last version once its ID is
/// retired: every node (deleted symbols stay searchable, and `Commit` /
/// `Change` nodes carry the deletion basis), and the containment edges
/// (`CONTAINS`, `DEFINES`) that tie a deleted node to its file and
/// repository. Other retired edges (calls, imports, references, change
/// links) describe code that is no longer there; HEAD-anchored lanes never
/// read them, and they are most of what history churns.
const fn kept_when_retired(record: &GraphRecord) -> bool {
    match record {
        GraphRecord::Node { .. } | GraphRecord::Tombstone { .. } => true,
        GraphRecord::Edge { label, .. } => edge_label_kept(*label),
    }
}

/// [`kept_when_retired`] of an edge with this label.
const fn edge_label_kept(label: EdgeLabel) -> bool {
    matches!(label, EdgeLabel::Contains | EdgeLabel::Defines)
}

/// What a `scan-history` replay says with a kind of record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayRole {
    /// A part of the code at a commit. When `HEAD` lacks it, it is deleted.
    Code,
    /// The repository, or its history. A later commit does not end it.
    History,
    /// A replay does not write it.
    NotReplayed,
}

/// Whether a node of this kind and domain is code, which a commit can delete.
pub(crate) fn is_code_node(kind: NodeKind, domain: Option<&str>) -> bool {
    is_replay_owned_node(kind, domain) && node_role(kind) == ReplayRole::Code
}

/// Whether an edge with this label is a part of the code, which a commit can
/// remove.
pub(crate) fn is_code_edge(label: EdgeLabel) -> bool {
    edge_role(label) == ReplayRole::Code
}

/// Node kinds a `scan-history` replay writes.
fn is_replay_node_kind(kind: NodeKind) -> bool {
    node_role(kind) != ReplayRole::NotReplayed
}

const fn node_role(kind: NodeKind) -> ReplayRole {
    match kind {
        NodeKind::File
        | NodeKind::Module
        | NodeKind::Symbol
        | NodeKind::Import
        | NodeKind::Diagnostic
        | NodeKind::PanicRiskSite
        | NodeKind::DebtMarker
        | NodeKind::UnsafeSite
        | NodeKind::LintSuppression
        | NodeKind::DependencyDeclaration => ReplayRole::Code,
        NodeKind::Repository
        | NodeKind::ScanCoverage
        | NodeKind::HistoryReplayWindow
        | NodeKind::HistoryReplayTip
        | NodeKind::Commit
        | NodeKind::Change => ReplayRole::History,
        NodeKind::SemanticDrift
        | NodeKind::EmbeddingModel
        | NodeKind::EmbeddingVector
        | NodeKind::Observation
        | NodeKind::Decision
        | NodeKind::Failure
        | NodeKind::Verification
        | NodeKind::CommandEvidence
        | NodeKind::CommandRun
        | NodeKind::TestRun
        | NodeKind::CIStatus
        | NodeKind::BenchmarkRun
        | NodeKind::CoverageReport
        | NodeKind::ProofResult
        | NodeKind::Task
        | NodeKind::AcceptanceCriterion
        | NodeKind::ExternalLink
        | NodeKind::Product
        | NodeKind::Project
        | NodeKind::Plan
        | NodeKind::GitHubIssue
        | NodeKind::PR
        | NodeKind::Review
        | NodeKind::ExternalIdentity
        | NodeKind::ReviewStateTransition
        | NodeKind::LocalTask
        | NodeKind::Artifact
        | NodeKind::PatchArtifact
        | NodeKind::Adr
        | NodeKind::Prd
        | NodeKind::PlanDoc
        | NodeKind::FileEdit
        | NodeKind::LogSource
        | NodeKind::ErrorSignature
        | NodeKind::LogEvent
        | NodeKind::LogOccurrenceBucket
        | NodeKind::SpanSignature
        | NodeKind::SpanBucket
        | NodeKind::Agent
        | NodeKind::AgentSession
        | NodeKind::AgentRun
        | NodeKind::AgentTurn
        | NodeKind::ToolCall
        | NodeKind::CostUsage
        | NodeKind::Retraction
        | NodeKind::PromoteCandidate
        | NodeKind::PromotionPrompt
        | NodeKind::PromotionDecision
        | NodeKind::Preference
        | NodeKind::WorkflowRule
        | NodeKind::NamingDecision
        | NodeKind::Constraint
        | NodeKind::RetirementReceipt
        | NodeKind::ReinstatementReceipt => ReplayRole::NotReplayed,
    }
}

/// Edge labels a `scan-history` replay writes.
fn is_replay_edge_label(label: EdgeLabel) -> bool {
    edge_role(label) != ReplayRole::NotReplayed
}

const fn edge_role(label: EdgeLabel) -> ReplayRole {
    match label {
        EdgeLabel::Contains
        | EdgeLabel::Defines
        | EdgeLabel::Imports
        | EdgeLabel::References
        | EdgeLabel::Calls
        | EdgeLabel::Implements
        | EdgeLabel::Mentions
        | EdgeLabel::Constructs
        | EdgeLabel::RegistersRoute => ReplayRole::Code,
        EdgeLabel::ChangedIn | EdgeLabel::ParentOf => ReplayRole::History,
        EdgeLabel::DriftsFrom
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
        | EdgeLabel::EmittedDuring => ReplayRole::NotReplayed,
    }
}

/// Serialized content of a record: the record without its `temporal` and
/// `producer` fields.
fn content_json(record: &GraphRecord) -> String {
    let mut stripped = record.clone();
    match &mut stripped {
        GraphRecord::Node {
            temporal, producer, ..
        }
        | GraphRecord::Edge {
            temporal, producer, ..
        } => {
            *temporal = None;
            *producer = None;
        }
        GraphRecord::Tombstone { producer, .. } => *producer = None,
    }
    // Serializing a `GraphRecord` cannot fail: every field is a plain
    // string, number, or nested struct of them, with no non-string map keys.
    serde_json::to_string(&stripped).unwrap_or_default()
}

/// Runs `view` on `record` with its `temporal` and `producer` fields
/// removed, then puts them back: the in-place equivalent of serializing
/// [`content_json`]'s clone, without cloning the record.
fn with_content_view<R>(record: &mut GraphRecord, view: impl FnOnce(&GraphRecord) -> R) -> R {
    let (temporal, producer) = match record {
        GraphRecord::Node {
            temporal, producer, ..
        }
        | GraphRecord::Edge {
            temporal, producer, ..
        } => (temporal.take(), producer.take()),
        GraphRecord::Tombstone { producer, .. } => (None, producer.take()),
    };
    let result = view(record);
    match record {
        GraphRecord::Node {
            temporal: slot_temporal,
            producer: slot_producer,
            ..
        }
        | GraphRecord::Edge {
            temporal: slot_temporal,
            producer: slot_producer,
            ..
        } => {
            *slot_temporal = temporal;
            *slot_producer = producer;
        }
        GraphRecord::Tombstone {
            producer: slot_producer,
            ..
        } => *slot_producer = producer,
    }
    result
}

/// [`group_fingerprint`] over records the caller owns, computed in place.
///
/// Byte-for-byte the same hash: a one-record group hashes its content JSON
/// and a newline, streamed straight into the hasher; a larger group sorts its
/// content lines first, exactly as [`group_fingerprint`] does. Encoding a
/// commit fingerprints every record of the tree, so skipping the per-record
/// clone and `String` matters.
fn owned_group_fingerprint(records: &mut [GraphRecord], indices: &[usize]) -> Fingerprint {
    let mut hasher = blake3::Hasher::new();
    if let [index] = indices {
        with_content_view(&mut records[*index], |record| {
            // Writing into a hasher cannot fail, and serializing a
            // `GraphRecord` cannot either (see `content_json`).
            let _ = serde_json::to_writer(&mut hasher, record);
        });
        hasher.update(b"\n");
        return *hasher.finalize().as_bytes();
    }
    let mut lines: Vec<String> = indices
        .iter()
        .map(|&index| {
            with_content_view(&mut records[index], |record| {
                serde_json::to_string(record).unwrap_or_default()
            })
        })
        .collect();
    lines.sort_unstable();
    for line in &lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    *hasher.finalize().as_bytes()
}

/// A short hash of what the delta encoding compares: the record without its
/// `temporal` and `producer` fields. The hashes of the records that share an ID
/// are added up, so their order does not count.
///
/// Only hashes of one ID are ever compared with each other, so 64 bits are
/// plenty.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn content_hash(record: &mut GraphRecord) -> u64 {
    let fingerprint = owned_group_fingerprint(std::slice::from_mut(record), &[0]);
    let mut head = [0; 8];
    head.copy_from_slice(&fingerprint[..8]);
    u64::from_le_bytes(head)
}

/// Sorts records of a graph into the order of a canonical graph file: by
/// type, by ID, then by line.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn sort_in_file_order(records: &mut [GraphRecord]) {
    let origins: Vec<usize> = (0..records.len()).collect();
    let mut slots = origins.clone();
    sort_by_line(records, &origins, &mut slots);
    permute_in_place(records, &slots);
}

/// Fingerprint of a group of records that share one stable ID. Independent
/// of the order the group's records arrive in.
fn group_fingerprint<'a>(records: impl Iterator<Item = &'a GraphRecord>) -> Fingerprint {
    lines_fingerprint(records.map(content_json).collect())
}

/// [`group_fingerprint`] of a group whose records are already
/// [`content_json`] lines.
fn lines_fingerprint(mut lines: Vec<String>) -> Fingerprint {
    lines.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for line in &lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    *hasher.finalize().as_bytes()
}

/// Encodes a replay commit by commit (see the module docs for the rule).
///
/// Feed it each commit's records in replay order. It keeps one fingerprint
/// per stable ID of the previous commit, so its memory tracks one tree, not
/// the history.
#[derive(Debug, Default)]
pub struct DeltaEncoder {
    previous: Option<(String, DeltaState)>,
}

impl DeltaEncoder {
    /// An encoder for a replay's first commit, which has no base.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An encoder that continues a replay whose last commit was `base_sha`
    /// with state `state` (a resumed replay).
    #[must_use]
    pub const fn resume(base_sha: String, state: DeltaState) -> Self {
        Self {
            previous: Some((base_sha, state)),
        }
    }

    /// Encodes one commit. `records` holds everything the replay produced
    /// for the commit; records not stamped with `sha` pass through untouched
    /// and are not part of the delta. The commit's `Commit` node gets the
    /// [`HistoryDeltaPayload`]. Output order is input order, minus the
    /// records the delta leaves out.
    ///
    /// A batch with no `Commit` node stamped with `sha` cannot carry a
    /// delta marker, so it is passed through whole and the next commit
    /// starts a new chain with no base.
    pub fn encode_commit(&mut self, sha: &str, mut records: Vec<GraphRecord>) -> Vec<GraphRecord> {
        let commit_index = records.iter().position(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::Commit,
                    ..
                }
            ) && record_commit(record) == Some(sha)
        });
        let Some(commit_index) = commit_index else {
            self.previous = None;
            return records;
        };

        // The commit's records grouped by stable ID: indices sorted by
        // (ID, input position), so each group is a run that keeps input order.
        // Sorting `(ID, index)` keys, not indices that dereference the
        // (multi-kilobyte) records on every comparison, keeps the sort in cache.
        let mut keyed: Vec<(&str, usize)> = records
            .iter()
            .enumerate()
            .filter(|(_, record)| record_commit(record) == Some(sha))
            .map(|(index, record)| (record.id(), index))
            .collect();
        keyed.sort_unstable();
        let stamped: Vec<usize> = keyed.into_iter().map(|(_, index)| index).collect();
        let mut state: DeltaState = HashMap::with_capacity(stamped.len());
        let mut keep = vec![true; records.len()];
        let (base_commit, previous_state) = match self.previous.take() {
            Some((base, state)) => (Some(base), state),
            None => (None, DeltaState::new()),
        };
        let mut start = 0;
        while start < stamped.len() {
            let id = records[stamped[start]].id();
            let end = start
                + stamped[start..]
                    .iter()
                    .take_while(|&&index| records[index].id() == id)
                    .count();
            let indices = &stamped[start..end];
            let fingerprint = owned_group_fingerprint(&mut records, indices);
            let id = records[indices[0]].id();
            if previous_state.get(id) == Some(&fingerprint) {
                for &index in indices {
                    keep[index] = false;
                }
            }
            state.insert(id.to_owned(), fingerprint);
            start = end;
        }
        let mut retired: Vec<String> = previous_state
            .into_keys()
            .filter(|id| !state.contains_key(id))
            .collect();
        retired.sort_unstable();
        // The commit node's ID names its SHA, so it is never unchanged; keep
        // it unconditionally anyway, since it carries the marker.
        keep[commit_index] = true;

        let payload = HistoryDeltaPayload {
            base_commit,
            retired,
        };
        if let GraphRecord::Node { history_delta, .. } = &mut records[commit_index] {
            *history_delta = Some(Box::new(payload));
        }
        // In place: records are several kilobytes inline, so rebuilding the
        // vector would copy every kept one.
        let mut keep = keep.into_iter();
        records.retain(|_| keep.next().unwrap_or(true));
        self.previous = Some((sha.to_owned(), state));
        records
    }
}

/// What the delta-chain logic reads of a stored record.
///
/// [`GraphRecord`] implements it, and so does [`ChainStub`], a few fields of
/// one graph line, so a reader can plan a rebuild over a graph it never holds
/// whole in memory ([`head_view_from_lines`]).
trait ChainRecord {
    /// The record's stable ID.
    fn chain_id(&self) -> &str;
    /// Whether the record is a `Commit` node.
    fn is_commit_node(&self) -> bool;
    /// `(source, target)` when the record is a `CONTAINS` edge.
    fn contains_edge(&self) -> Option<(&str, &str)>;
    /// The delta marker and the temporal metadata it is stamped with.
    fn marker(&self) -> Option<(&HistoryDeltaPayload, &TemporalMetadata)>;
    /// The commit SHA the record is stamped with, if any.
    fn commit_sha(&self) -> Option<&str>;
    /// The checkout HEAD that a `Repository` node is stamped with.
    fn stamped_head(&self) -> Option<&str>;
    /// [`is_replay_owned`].
    fn replay_owned(&self) -> bool;
    /// The record's [`RecordKind`].
    fn record_kind(&self) -> RecordKind;
    /// Whether the head view keeps the record's last version when its ID
    /// is retired ([`kept_when_retired`]).
    fn kept_when_retired(&self) -> bool;
    /// [`record_owners`] over `records`; `None` when this representation does
    /// not carry the edges it needs.
    fn owners(records: &[Self]) -> Option<HashMap<String, String>>
    where
        Self: Sized;
}

impl ChainRecord for GraphRecord {
    fn chain_id(&self) -> &str {
        self.id()
    }

    fn is_commit_node(&self) -> bool {
        matches!(
            self,
            Self::Node {
                kind: NodeKind::Commit,
                ..
            }
        )
    }

    fn contains_edge(&self) -> Option<(&str, &str)> {
        match self {
            Self::Edge {
                label: EdgeLabel::Contains,
                source,
                target,
                ..
            } => Some((source.as_str(), target.as_str())),
            _ => None,
        }
    }

    fn marker(&self) -> Option<(&HistoryDeltaPayload, &TemporalMetadata)> {
        Some((self.history_delta()?, record_temporal(self)?))
    }

    fn commit_sha(&self) -> Option<&str> {
        record_commit(self)
    }

    fn stamped_head(&self) -> Option<&str> {
        stamped_head(self)
    }

    fn replay_owned(&self) -> bool {
        is_replay_owned(self)
    }

    fn record_kind(&self) -> RecordKind {
        RecordKind::of(self)
    }

    fn kept_when_retired(&self) -> bool {
        kept_when_retired(self)
    }

    fn owners(records: &[Self]) -> Option<HashMap<String, String>> {
        Some(record_owners(records))
    }
}

/// One delta-encoded commit found in a graph.
#[derive(Debug)]
struct ChainNode {
    repository: String,
    sha: String,
    base: Option<String>,
    retired: Vec<String>,
    temporal: TemporalMetadata,
}

/// The delta chains of a graph: every delta-marked `Commit` node, its base
/// link, and the records stamped with it.
#[derive(Debug)]
struct Chains {
    nodes: Vec<ChainNode>,
    /// Parent chain node (the base commit's node) of each node.
    parent: Vec<Option<usize>>,
    /// Each repository's node at its stamped `HEAD`; none for a repository
    /// whose `HEAD` is unknown or not a node.
    heads: HashMap<String, usize>,
    /// Records routed to each node, by index into the graph.
    routed: Vec<Vec<usize>>,
    /// Whether each record of the graph was routed to some node.
    is_routed: Vec<bool>,
    /// Routing needed record ownership that the record type does not carry
    /// ([`ChainRecord::owners`] returned `None`); the routing is then not
    /// the one a [`GraphRecord`] read makes.
    missing_owners: bool,
}

/// The delta-marked `Commit` nodes of a graph ([`collect_chain_nodes`]).
struct ChainNodes {
    nodes: Vec<ChainNode>,
    /// `(repository, sha)` → index into `nodes`.
    by_key: BTreeMap<(String, String), usize>,
    /// The repository of each `Commit` node that carries no delta marker
    /// (empty when none owns it).
    unmarked_owners: HashSet<String>,
}

/// One [`ChainNode`] per delta-marked commit of `records`; `None` when no
/// `Commit` node carries a delta marker.
fn collect_chain_nodes<R: ChainRecord>(records: &[R]) -> Option<ChainNodes> {
    if !records.iter().any(|record| record.marker().is_some()) {
        return None;
    }
    // Commit node ID → owning repository, from `Repository CONTAINS
    // Commit` edges.
    let commit_ids: HashSet<&str> = records
        .iter()
        .filter(|record| record.is_commit_node())
        .map(ChainRecord::chain_id)
        .collect();
    let mut repository_of_commit: HashMap<&str, &str> = HashMap::new();
    for record in records {
        if let Some((source, target)) = record.contains_edge()
            && commit_ids.contains(target)
        {
            repository_of_commit.insert(target, source);
        }
    }

    // One node per (repository, sha); a later marker wins, as a later
    // write does in a store.
    let mut by_key: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut nodes: Vec<ChainNode> = Vec::new();
    for record in records {
        let Some((delta, temporal)) = record.marker() else {
            continue;
        };
        let repository = repository_of_commit
            .get(record.chain_id())
            .copied()
            .unwrap_or_default()
            .to_owned();
        let node = ChainNode {
            repository: repository.clone(),
            sha: temporal.git_commit.clone(),
            base: delta.base_commit.clone(),
            retired: delta.retired.clone(),
            temporal: temporal.clone(),
        };
        match by_key.entry((repository, temporal.git_commit.clone())) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(nodes.len());
                nodes.push(node);
            }
            std::collections::btree_map::Entry::Occupied(entry) => {
                nodes[*entry.get()] = node;
            }
        }
    }
    let marked: HashSet<&str> = records
        .iter()
        .filter(|record| record.marker().is_some())
        .map(ChainRecord::chain_id)
        .collect();
    let unmarked_owners = commit_ids
        .difference(&marked)
        .map(|id| repository_of_commit.get(id).copied().unwrap_or_default())
        .map(str::to_owned)
        .collect();
    Some(ChainNodes {
        nodes,
        by_key,
        unmarked_owners,
    })
}

impl Chains {
    /// Finds the delta chains of `records`; `None` when no `Commit` node
    /// carries a delta marker.
    fn build<R: ChainRecord>(records: &[R]) -> Option<Self> {
        let ChainNodes { nodes, by_key, .. } = collect_chain_nodes(records)?;
        let parent: Vec<Option<usize>> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                node.base
                    .as_ref()
                    .and_then(|base| by_key.get(&(node.repository.clone(), base.clone())))
                    .copied()
                    .filter(|&parent| parent != index)
            })
            .collect();

        // A later write of a `Repository` node wins, as for the lanes.
        let stamped: HashMap<&str, &str> = records
            .iter()
            .filter_map(|record| Some((record.chain_id(), record.stamped_head()?)))
            .collect();
        let heads = stamped
            .into_iter()
            .filter_map(|(repository, sha)| {
                let node = *by_key.get(&(repository.to_owned(), sha.to_owned()))?;
                Some((repository.to_owned(), node))
            })
            .collect();

        let (routed, is_routed, missing_owners) = route_records(records, &nodes);
        Some(Self {
            nodes,
            parent,
            heads,
            routed,
            is_routed,
            missing_owners,
        })
    }

    /// Applies node `node`'s delta to `state` (ID → record indices).
    fn apply<'a, R: ChainRecord>(
        &self,
        node: usize,
        records: &'a [R],
        state: &mut HashMap<&'a str, Vec<usize>>,
    ) {
        self.apply_only(node, records, None, state);
    }

    /// [`Self::apply`], tracking only the records whose ID is in `only`
    /// (every record when `None`).
    fn apply_only<'a, R: ChainRecord>(
        &self,
        node: usize,
        records: &'a [R],
        only: Option<&HashSet<&str>>,
        state: &mut HashMap<&'a str, Vec<usize>>,
    ) {
        for id in &self.nodes[node].retired {
            state.remove(id.as_str());
        }
        let mut upserts: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for &index in &self.routed[node] {
            let id = records[index].chain_id();
            if only.is_none_or(|only| only.contains(id)) {
                upserts.entry(id).or_default().push(index);
            }
        }
        state.extend(upserts);
    }

    /// The node at the stamped `HEAD` of `node`'s repository.
    fn head_of(&self, node: usize) -> Option<usize> {
        self.heads.get(&self.nodes[node].repository).copied()
    }

    /// Each node's merge parents other than its base: chain nodes of the same
    /// repository whose SHA is a Git parent of the node's commit.
    fn side_parents(&self) -> Vec<Vec<usize>> {
        let by_sha: HashMap<(&str, &str), usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| ((node.repository.as_str(), node.sha.as_str()), index))
            .collect();
        self.nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let mut parents: Vec<usize> = node
                    .temporal
                    .git_parent_commits
                    .iter()
                    .filter_map(|sha| by_sha.get(&(node.repository.as_str(), sha.as_str())))
                    .copied()
                    .filter(|&parent| Some(parent) != self.parent[index] && parent != index)
                    .collect();
                parents.sort_unstable();
                parents.dedup();
                parents
            })
            .collect()
    }

    /// Children of every node, in node order.
    fn children(&self) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); self.nodes.len()];
        for (node, parent) in self.parent.iter().enumerate() {
            if let Some(parent) = parent {
                children[*parent].push(node);
            }
        }
        children
    }

    /// The path from a root to `node`, root first; `None` when the base
    /// links loop.
    fn path_to(&self, node: usize) -> Option<Vec<usize>> {
        let mut path = vec![node];
        let mut seen = HashSet::from([node]);
        let mut current = node;
        while let Some(parent) = self.parent[current] {
            if !seen.insert(parent) {
                return None;
            }
            path.push(parent);
            current = parent;
        }
        path.reverse();
        Some(path)
    }
}

/// Routes each replay-owned record stamped with a chain SHA to that SHA's
/// node(s); returns the records of each node and whether each record was
/// routed.
///
/// When another repository in the graph has a `Commit` node at a chain SHA
/// (a second delta chain, or a legacy full-copy replay with no marker), a
/// record goes only to the chain of the repository that owns it; a record
/// owned by a repository with no chain node at that SHA is left as stored.
fn route_records<R: ChainRecord>(
    records: &[R],
    nodes: &[ChainNode],
) -> (Vec<Vec<usize>>, Vec<bool>, bool) {
    let mut nodes_by_sha: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        nodes_by_sha
            .entry(node.sha.as_str())
            .or_default()
            .push(index);
    }
    let shared = nodes_by_sha.values().any(|nodes| nodes.len() > 1)
        || shares_sha_with_unmarked_commit(records, &nodes_by_sha);
    let (owners, missing_owners) = if shared {
        R::owners(records).map_or_else(|| (HashMap::new(), true), |owners| (owners, false))
    } else {
        (HashMap::new(), false)
    };
    let mut routed = vec![Vec::new(); nodes.len()];
    let mut is_routed = vec![false; records.len()];
    for (index, record) in records.iter().enumerate() {
        let Some(sha) = record.commit_sha() else {
            continue;
        };
        let Some(candidates) = nodes_by_sha.get(sha) else {
            continue;
        };
        if !record.replay_owned() {
            continue;
        }
        // Owned by a known repository: only that repository's chain node,
        // and none when it has no chain node at this SHA. No single owner
        // (or ownership not needed): every candidate.
        let targets: Vec<usize> = owners.get(record.chain_id()).map_or_else(
            || candidates.clone(),
            |owner| {
                candidates
                    .iter()
                    .copied()
                    .filter(|&node| nodes[node].repository == *owner)
                    .collect()
            },
        );
        if targets.is_empty() {
            continue;
        }
        is_routed[index] = true;
        for node in targets {
            routed[node].push(index);
        }
    }
    (routed, is_routed, missing_owners)
}

/// Whether some `Commit` node at a chain SHA carries no delta marker: a
/// repository whose replay of that commit is not part of any chain.
fn shares_sha_with_unmarked_commit<R: ChainRecord>(
    records: &[R],
    nodes_by_sha: &HashMap<&str, Vec<usize>>,
) -> bool {
    let marked: HashSet<&str> = records
        .iter()
        .filter(|record| record.marker().is_some())
        .map(ChainRecord::chain_id)
        .collect();
    records.iter().any(|record| {
        record.is_commit_node()
            && !marked.contains(record.chain_id())
            && record
                .commit_sha()
                .is_some_and(|sha| nodes_by_sha.contains_key(sha))
    })
}

/// Owning repository of each record, by undirected reachability over edges
/// from each `Repository` node. Only needed when two repositories in one
/// graph share a commit SHA; a record reachable from several repositories
/// (or none) gets no owner and is routed to every candidate.
fn record_owners(records: &[GraphRecord]) -> HashMap<String, String> {
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for record in records {
        match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::Repository,
                ..
            } => roots.push(id.as_str()),
            GraphRecord::Edge {
                id, source, target, ..
            } => {
                for (from, to) in [
                    (id.as_str(), source.as_str()),
                    (id.as_str(), target.as_str()),
                    (source.as_str(), id.as_str()),
                    (target.as_str(), id.as_str()),
                ] {
                    adjacency.entry(from).or_default().push(to);
                }
            }
            GraphRecord::Node { .. } | GraphRecord::Tombstone { .. } => {}
        }
    }
    roots.sort_unstable();
    roots.dedup();
    let root_set: HashSet<&str> = roots.iter().copied().collect();
    let mut owner: HashMap<String, String> = HashMap::new();
    let mut contested: HashSet<String> = HashSet::new();
    for root in roots {
        let mut seen: HashSet<&str> = HashSet::from([root]);
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            match owner.get(id) {
                Some(existing) if existing != root => {
                    contested.insert(id.to_owned());
                }
                Some(_) => {}
                None => {
                    owner.insert(id.to_owned(), root.to_owned());
                }
            }
            if let Some(neighbors) = adjacency.get(id) {
                for &next in neighbors {
                    // Another repository's node bounds this one's walk.
                    if !root_set.contains(next) && seen.insert(next) {
                        stack.push(next);
                    }
                }
            }
        }
    }
    for id in contested {
        owner.remove(&id);
    }
    owner
}

/// Rebuilds every commit's full state from a delta-encoded graph.
///
/// Each record routed to a delta chain is emitted once per commit it is
/// part of, stamped with that commit's temporal metadata, in place of the
/// one stored copy; every other record passes through unchanged. A graph
/// with no delta-marked `Commit` node is returned as is.
#[must_use]
pub fn materialize(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    Rebuilt::of(records, &HistoryView::EveryCommit).in_stored_order()
}

/// Which copies of the stored records a delta-graph rebuild emits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryView {
    /// Every commit's full state: one copy of a record per commit it is part
    /// of, stamped with that commit (what a full-copy replay wrote).
    EveryCommit,
    /// The head view: the full state at the commit that the `Repository`
    /// node is stamped with, plus the last live version of every ID that
    /// `HEAD` does not have, in about one tree's records. HEAD-anchored lanes
    /// answer from it as they do from [`Self::EveryCommit`] (ADR 0015).
    ///
    /// Such an ID was deleted along the way, or is of a branch that `HEAD`
    /// does not have. An ID that `HEAD` has is here once, at `HEAD`, also
    /// when a newer branch holds another version of it (issue #779).
    ///
    /// When the stamped `HEAD` is not a commit of the graph, or none is
    /// stamped, each chain tip stands for it.
    Head,
    /// Every commit's full state, but only at the commits and of the record
    /// kinds the window keeps (ADR 0016).
    Window(HistoryWindow),
}

/// Where a rebuild puts one stored record.
#[derive(Debug)]
enum Placement {
    /// Emitted once, as stored (not part of a reached chain).
    Stored,
    /// Emitted once per listed chain node, stamped with that node's commit.
    At(Vec<u32>),
    /// Left out (a superseded version, under [`HistoryView::Head`]).
    Dropped,
}

/// The head view's merge bookkeeping. The lifeline reads an ID present at
/// any Git parent of a merge and absent at the merge as removed there, so
/// the head view keeps each non-base merge parent's version of such IDs (a
/// base parent already keeps them as retired by the merge).
struct MergeParents<'records> {
    /// Each node's non-base merge parents (empty outside the head view).
    side_parents: Vec<Vec<usize>>,
    /// Merges still to visit, per side parent.
    pending: HashMap<usize, usize>,
    /// Kept-when-retired state of each side parent, held until its merges.
    states: HashMap<usize, Vec<(&'records str, Vec<usize>)>>,
}

impl<'records> MergeParents<'records> {
    fn new(chains: &Chains, view: &HistoryView) -> Self {
        let side_parents = match view {
            HistoryView::Head => chains.side_parents(),
            HistoryView::EveryCommit | HistoryView::Window(_) => {
                vec![Vec::new(); chains.nodes.len()]
            }
        };
        let mut pending: HashMap<usize, usize> = HashMap::new();
        for &parent in side_parents.iter().flatten() {
            *pending.entry(parent).or_default() += 1;
        }
        Self {
            side_parents,
            pending,
            states: HashMap::new(),
        }
    }

    /// At `node` (its `state` applied): remember the state if a later merge
    /// names `node` as a side parent, and tag at each of `node`'s own side
    /// parents the kept records of IDs that `node` no longer has.
    fn visit<R: ChainRecord>(
        &mut self,
        node: usize,
        records: &[R],
        state: &HashMap<&'records str, Vec<usize>>,
        copies: &mut [Vec<u32>],
    ) {
        if self.pending.contains_key(&node) {
            let kept = state
                .iter()
                .filter_map(|(&id, indices)| {
                    let kept = kept_when_retired_of(records, indices);
                    (!kept.is_empty()).then_some((id, kept))
                })
                .collect();
            self.states.insert(node, kept);
        }
        for &parent in &self.side_parents[node] {
            if let Some(parent_state) = self.states.get(&parent) {
                let parent_tag = u32::try_from(parent).unwrap_or(u32::MAX);
                for (id, indices) in parent_state {
                    if state.contains_key(id) {
                        continue;
                    }
                    for &index in indices {
                        if !copies[index].contains(&parent_tag) {
                            copies[index].push(parent_tag);
                        }
                    }
                }
            }
            if let Some(count) = self.pending.get_mut(&parent) {
                *count -= 1;
                if *count == 0 {
                    self.pending.remove(&parent);
                    self.states.remove(&parent);
                }
            }
        }
    }
}

/// Those of `indices` whose last version the head view keeps when its ID is
/// not at `HEAD`.
fn kept_when_retired_of<R: ChainRecord>(records: &[R], indices: &[usize]) -> Vec<usize> {
    indices
        .iter()
        .copied()
        .filter(|&index| records[index].kept_when_retired())
        .collect()
}

/// The commits whose full state the head view shows, and the IDs live there.
struct HeadAnchors<'c, 'records> {
    chains: &'c Chains,
    /// Whether each node is an anchor (all `false` outside the head view).
    is_anchor: Vec<bool>,
    /// The IDs live at each stamped `HEAD`, by its node.
    live: HashMap<usize, HashSet<&'records str>>,
}

impl<'c, 'records> HeadAnchors<'c, 'records> {
    fn new(chains: &'c Chains, view: &HistoryView) -> Self {
        let mut is_anchor = vec![false; chains.nodes.len()];
        if *view == HistoryView::Head {
            for (node, kids) in chains.children().iter().enumerate() {
                is_anchor[node] = chains
                    .head_of(node)
                    .map_or(kids.is_empty(), |head| head == node);
            }
        }
        Self {
            chains,
            is_anchor,
            live: HashMap::new(),
        }
    }

    fn is_anchor(&self, node: usize) -> bool {
        self.is_anchor[node]
    }

    /// Notes the IDs of `state`, the full state at the anchor `node`.
    fn note(&mut self, node: usize, state: &HashMap<&'records str, Vec<usize>>) {
        if self.chains.head_of(node) == Some(node) {
            self.live.insert(node, state.keys().copied().collect());
        }
    }

    /// Takes from `copies` each version of an ID that its repository's `HEAD`
    /// has, except the one at `HEAD`.
    fn keep_head_versions<R: ChainRecord>(&self, records: &[R], copies: &mut [Vec<u32>]) {
        if self.live.is_empty() {
            return;
        }
        for (record, tags) in records.iter().zip(copies) {
            tags.retain(|&tag| {
                let node = tag as usize;
                self.chains.head_of(node).is_none_or(|head| {
                    head == node
                        || self
                            .live
                            .get(&head)
                            .is_none_or(|live| !live.contains(record.chain_id()))
                })
            });
        }
    }
}

/// Plans a rebuild of `records` under `view`.
fn plan_placements<R: ChainRecord>(
    records: &[R],
    chains: &Chains,
    view: &HistoryView,
) -> Vec<Placement> {
    plan_placements_of(records, chains, view, None)
}

/// [`plan_placements`] for the records whose ID is in `only` (every record
/// when `None`). The placement of any other record is meaningless.
///
/// The filter is by ID, never by version: a version ends when a later commit
/// replaces or retires its ID, so every version of a tracked ID is walked.
fn plan_placements_of<R: ChainRecord>(
    records: &[R],
    chains: &Chains,
    view: &HistoryView,
    only: Option<&HashSet<&str>>,
) -> Vec<Placement> {
    let children = chains.children();
    let window = match view {
        HistoryView::Window(window) => Some(window::resolve(window, chains, records)),
        HistoryView::EveryCommit | HistoryView::Head => None,
    };
    // Commits each routed record is emitted at, in visit order.
    let mut copies: Vec<Vec<u32>> = vec![Vec::new(); records.len()];
    let mut merges = MergeParents::new(chains, view);
    let mut anchors = HeadAnchors::new(chains, view);
    let mut visited = vec![false; chains.nodes.len()];
    let roots: Vec<usize> = (0..chains.nodes.len())
        .filter(|&node| chains.parent[node].is_none())
        .collect();
    for root in roots {
        // Depth-first; a node with several children hands each a copy of
        // its state (only after a rewritten history shares a prefix).
        let mut stack: Vec<(usize, HashMap<&str, Vec<usize>>)> = vec![(root, HashMap::new())];
        while let Some((node, mut state)) = stack.pop() {
            visited[node] = true;
            chains.apply_only(node, records, only, &mut state);
            merges.visit(node, records, &state, &mut copies);
            let node_tag = u32::try_from(node).unwrap_or(u32::MAX);
            let kids = &children[node];
            let mut tag = |indices: &Vec<usize>| {
                for &index in indices {
                    if copies[index].last() != Some(&node_tag) {
                        copies[index].push(node_tag);
                    }
                }
            };
            match view {
                HistoryView::EveryCommit => state.values().for_each(&mut tag),
                HistoryView::Window(_) => {
                    if let Some(window) = &window {
                        let sha = chains.nodes[node].sha.as_str();
                        tag(&window.emitted_at(window.selected[node], sha, records, &state));
                    }
                }
                HistoryView::Head if anchors.is_anchor(node) => {
                    state.values().for_each(&mut tag);
                    anchors.note(node, &state);
                }
                // The tip of a branch that is not checked out.
                HistoryView::Head if kids.is_empty() => {
                    for indices in state.values() {
                        tag(&kept_when_retired_of(records, indices));
                    }
                }
                HistoryView::Head => {
                    for &kid in kids {
                        for id in &chains.nodes[kid].retired {
                            if let Some(indices) = state.get(id.as_str()) {
                                tag(&kept_when_retired_of(records, indices));
                            }
                        }
                    }
                }
            }
            if let Some((last, rest)) = kids.split_last() {
                for &kid in rest {
                    stack.push((kid, state.clone()));
                }
                stack.push((*last, state));
            }
        }
    }
    anchors.keep_head_versions(records, &mut copies);
    // A routed record stored at a visited node was live there; with no copy
    // it was superseded before any tip or retirement. Records of nodes no
    // root reaches (a base loop) stay as stored.
    let mut reached = vec![false; records.len()];
    for (node, indices) in chains.routed.iter().enumerate() {
        if visited[node] {
            for &index in indices {
                reached[index] = true;
            }
        }
    }
    copies
        .into_iter()
        .enumerate()
        .map(|(index, tags)| {
            if !chains.is_routed[index] {
                let kept = window
                    .as_ref()
                    .is_none_or(|window| window.keeps_unrouted(records[index].commit_sha()));
                if kept {
                    Placement::Stored
                } else {
                    Placement::Dropped
                }
            } else if !tags.is_empty() {
                Placement::At(tags)
            } else if reached[index] && *view != HistoryView::EveryCommit {
                Placement::Dropped
            } else {
                Placement::Stored
            }
        })
        .collect()
}

/// Rebuilt records, each with the index of the stored record that it was
/// rebuilt from ([`HistoryReadPlan::place`]).
#[derive(Debug, Default)]
pub struct PlacedRecords {
    records: Vec<GraphRecord>,
    origins: Vec<usize>,
}

impl PlacedRecords {
    /// Room for `count` records. A record is large, so a vector that doubles
    /// as it grows holds hundreds of megabytes that it does not need.
    #[must_use]
    pub fn with_capacity(count: usize) -> Self {
        Self {
            records: Vec::with_capacity(count),
            origins: Vec::with_capacity(count),
        }
    }

    fn push(&mut self, origin: usize, record: GraphRecord) {
        self.records.push(record);
        self.origins.push(origin);
    }
}

/// The records of a rebuild, made in the vector that held the stored records.
///
/// A record is a kilobyte and a half without its strings, and a large store
/// has hundreds of thousands, so each more vector of them costs hundreds of
/// megabytes. The rebuild drops and stamps the records where they are, and
/// the order is worked out on indexes. [`permute_in_place`] then moves each
/// record once.
struct Rebuilt {
    records: Vec<GraphRecord>,
    /// The index of the stored record that each of `records` comes from.
    origins: Vec<usize>,
    /// How many of `records`, from the front, are stored records. The rest
    /// are copies of those, for the other commits they are part of.
    kept: usize,
}

impl Rebuilt {
    /// Rebuilds the stored `records` under `view`.
    fn of(mut records: Vec<GraphRecord>, view: &HistoryView) -> Self {
        let Some(chains) = Chains::build(&records) else {
            return Self {
                origins: (0..records.len()).collect(),
                kept: records.len(),
                records,
            };
        };
        let mut placements = plan_placements(&records, &chains, view);
        let temporals = shared_temporals(chains.nodes);

        let is_dropped = |placement: &Placement| matches!(placement, Placement::Dropped);
        let mut origins: Vec<usize> = (0..records.len())
            .filter(|&index| !is_dropped(&placements[index]))
            .collect();
        let mut dropped = placements.iter().map(is_dropped);
        records.retain(|_| !dropped.next().unwrap_or(false));
        placements.retain(|placement| !is_dropped(placement));

        let kept = records.len();
        let copies = placements.iter().map(|placement| match placement {
            Placement::At(tags) => tags.len().saturating_sub(1),
            Placement::Stored | Placement::Dropped => 0,
        });
        let copies = copies.sum();
        records.reserve_exact(copies);
        origins.reserve_exact(copies);
        for (slot, placement) in placements.iter().enumerate() {
            let Placement::At(tags) = placement else {
                continue;
            };
            let Some((last, rest)) = tags.split_last() else {
                continue;
            };
            for &tag in rest {
                let mut copy = records[slot].clone();
                copy.set_temporal(temporals[tag as usize].clone());
                records.push(copy);
                origins.push(origins[slot]);
            }
            records[slot].set_temporal(temporals[*last as usize].clone());
        }
        Self {
            records,
            origins,
            kept,
        }
    }

    /// Records that are already apart from the stored ones.
    fn placed(placed: PlacedRecords) -> Self {
        Self {
            records: placed.records,
            origins: placed.origins,
            kept: 0,
        }
    }

    /// Where the record at `slot` stands among the records rebuilt from the
    /// same stored one: the stored record has the newest commit, so it comes
    /// after its copies.
    const fn turn(&self, slot: usize) -> (bool, usize) {
        (slot < self.kept, slot)
    }

    /// The records in the order of the stored ones.
    fn in_stored_order(mut self) -> Vec<GraphRecord> {
        let mut source: Vec<usize> = (0..self.records.len()).collect();
        source.sort_unstable_by_key(|&slot| (self.origins[slot], self.turn(slot)));
        permute_in_place(&mut self.records, &source);
        self.records
    }

    /// The records in canonical graph-file order.
    fn in_file_order(mut self) -> Vec<GraphRecord> {
        let mut source: Vec<usize> = (0..self.records.len()).collect();
        sort_by_line(&mut self.records, &self.origins, &mut source);
        permute_in_place(&mut self.records, &source);
        self.records
    }
}

/// The temporal metadata of each chain node, held once for all the records
/// that are stamped with it.
fn shared_temporals(nodes: Vec<ChainNode>) -> Vec<Shared<TemporalMetadata>> {
    nodes.into_iter().map(|node| node.temporal.into()).collect()
}

/// The few fields of one stored record the delta-chain logic reads
/// ([`ChainRecord`]), so a reader can plan a rebuild without holding every
/// stored record ([`HistoryReadPlanner`]).
#[derive(Debug, PartialEq, Eq)]
struct ChainStub {
    id: Box<str>,
    commit_node: bool,
    replay_owned: bool,
    kind: RecordKind,
    kept_when_retired: bool,
    commit: Option<std::sync::Arc<str>>,
    head: Option<std::sync::Arc<str>>,
    contains: Option<Box<(Box<str>, Box<str>)>>,
    marker: Option<Box<(HistoryDeltaPayload, TemporalMetadata)>>,
}

/// The commit SHAs the stubs are stamped with, each held once.
#[derive(Debug, Default)]
struct SharedShas(HashSet<std::sync::Arc<str>>);

impl SharedShas {
    fn share(&mut self, sha: &str) -> std::sync::Arc<str> {
        if let Some(shared) = self.0.get(sha) {
            return shared.clone();
        }
        let shared: std::sync::Arc<str> = sha.into();
        self.0.insert(shared.clone());
        shared
    }
}

impl ChainStub {
    fn of(record: &GraphRecord, shas: &mut SharedShas) -> Self {
        Self {
            id: record.id().into(),
            commit_node: record.is_commit_node(),
            replay_owned: is_replay_owned(record),
            kind: RecordKind::of(record),
            kept_when_retired: kept_when_retired(record),
            commit: record_commit(record).map(|sha| shas.share(sha)),
            head: stamped_head(record).map(|sha| shas.share(sha)),
            contains: record
                .contains_edge()
                .map(|(source, target)| Box::new((source.into(), target.into()))),
            marker: record
                .marker()
                .map(|(delta, temporal)| Box::new((delta.clone(), temporal.clone()))),
        }
    }
}

impl ChainRecord for ChainStub {
    fn chain_id(&self) -> &str {
        &self.id
    }

    fn is_commit_node(&self) -> bool {
        self.commit_node
    }

    fn contains_edge(&self) -> Option<(&str, &str)> {
        self.contains
            .as_deref()
            .map(|(source, target)| (&**source, &**target))
    }

    fn marker(&self) -> Option<(&HistoryDeltaPayload, &TemporalMetadata)> {
        self.marker
            .as_deref()
            .map(|(delta, temporal)| (delta, temporal))
    }

    fn commit_sha(&self) -> Option<&str> {
        self.commit.as_deref()
    }

    fn stamped_head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    fn replay_owned(&self) -> bool {
        self.replay_owned
    }

    fn record_kind(&self) -> RecordKind {
        self.kind
    }

    fn kept_when_retired(&self) -> bool {
        self.kept_when_retired
    }

    fn owners(_records: &[Self]) -> Option<HashMap<String, String>> {
        // Ownership walks every edge; a stub keeps only `CONTAINS` edges.
        None
    }
}

/// Plans a history read of a graph that is streamed rather than held.
///
/// Feed every stored record once ([`Self::push_line`], or [`Self::push`] for
/// a decoded one), then [`Self::plan`] says which to parse again and how to
/// stamp them.
///
/// The plan is exactly [`materialize_head_view_in_file_order`]'s choice,
/// computed by the same chain logic over a few fields per record.
#[derive(Debug, Default)]
pub struct HistoryReadPlanner {
    stubs: Vec<ChainStub>,
    shas: SharedShas,
}

impl HistoryReadPlanner {
    /// Notes the next stored record (in graph order).
    pub fn push(&mut self, record: &GraphRecord) {
        self.stubs.push(ChainStub::of(record, &mut self.shas));
    }

    /// Notes the next stored record from its graph line, `line_number`
    /// counting from 1, decoding only the fields a plan reads. Returns the
    /// record's kind.
    ///
    /// A malformed line, a bad planning field and an unknown schema version
    /// give the error of [`crate::adapters::record_from_jsonl_line`]. A fault
    /// in any other field is not reported here: it is found when the plan
    /// keeps the line and it is decoded whole, and by `eg validate`
    /// (ADR 0015).
    ///
    /// # Errors
    ///
    /// As above.
    pub fn push_line(
        &mut self,
        line: &str,
        line_number: usize,
    ) -> crate::adapters::AdapterResult<RecordKind> {
        let stub = if let Some(stub) = stub::stub_from_line(line, &mut self.shas) {
            stub
        } else {
            let record = crate::adapters::record_from_jsonl_line(line, line_number)?;
            ChainStub::of(&record, &mut self.shas)
        };
        let kind = stub.kind;
        self.stubs.push(stub);
        Ok(kind)
    }

    /// The plan; `None` when the graph has no delta chain, or its chains
    /// share commit SHAs across repositories (ownership routing needs every
    /// edge): read it whole instead.
    #[must_use]
    pub fn plan(self, view: &HistoryView) -> Option<HistoryReadPlan> {
        let chains = Chains::build(&self.stubs)?;
        if chains.missing_owners {
            return None;
        }
        let placements = plan_placements(&self.stubs, &chains, view);
        Some(HistoryReadPlan {
            placements,
            coverage: coverage_of(&chains, view),
            temporals: shared_temporals(chains.nodes),
        })
    }
}

impl HistoryReadPlanner {
    /// [`window_gap`] over the records pushed so far.
    #[must_use]
    pub fn window_gap(
        &self,
        window: &CommitFilter,
        selector: Option<&CommitSelector>,
        targeted: bool,
        repository: Option<&str>,
    ) -> Option<WindowGap> {
        window::gap(&self.stubs, window, selector, targeted, repository)
    }

    /// Which stored records make up the full state of `repository_id` at
    /// `tip_sha`, for a resume that streams its frontier (issue #651).
    ///
    /// It is [`chain_state_at`] computed over the stubs, so a resume holds a
    /// few fields per frontier record instead of every record.
    #[must_use]
    pub fn resume_state(self, repository_id: &str, tip_sha: &str) -> ResumeStatePlan {
        let Some(chains) = Chains::build(&self.stubs) else {
            return ResumeStatePlan::NoChain;
        };
        if chains.missing_owners {
            return ResumeStatePlan::NeedsOwners;
        }
        let Some(path) = chains
            .nodes
            .iter()
            .position(|node| node.sha == tip_sha && node.repository == repository_id)
            .and_then(|node| chains.path_to(node))
        else {
            return ResumeStatePlan::NoChain;
        };
        let mut state: HashMap<&str, Vec<usize>> = HashMap::new();
        for node in path {
            chains.apply(node, &self.stubs, &mut state);
        }
        let mut members = HashMap::with_capacity(state.len());
        let mut groups = HashMap::with_capacity(state.len());
        for (id, indices) in state {
            let id: std::sync::Arc<str> = id.into();
            for &index in &indices {
                members.insert(index, id.clone());
            }
            groups.insert(id, (indices.len(), Vec::new()));
        }
        let done = DeltaState::with_capacity(groups.len());
        ResumeStatePlan::State(ResumeState {
            members,
            groups,
            done,
        })
    }
}

/// A stored record of a delta chain as a plan sees it, before it is decoded.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) struct UnreadRecord<'r> {
    pub(crate) id: &'r str,
    pub(crate) kind: RecordKind,
    /// The commit that it is stamped with.
    pub(crate) sha: &'r str,
    /// The source and the target of a `CONTAINS` edge.
    pub(crate) contains: Option<(&'r str, &'r str)>,
}

#[cfg(feature = "embedded-aletheiadb")]
impl HistoryReadPlanner {
    /// [`Self::push`] for a tree record of a replay that is not decoded yet.
    pub(crate) fn push_unread(&mut self, record: &UnreadRecord<'_>) {
        self.stubs.push(ChainStub {
            id: record.id.into(),
            commit_node: false,
            replay_owned: true,
            kind: record.kind,
            kept_when_retired: match record.kind {
                RecordKind::Node(_) | RecordKind::Tombstone => true,
                RecordKind::Edge(label) => edge_label_kept(label),
            },
            commit: Some(self.shas.share(record.sha)),
            head: None,
            contains: record
                .contains
                .map(|(source, target)| Box::new((source.into(), target.into()))),
            marker: None,
        });
    }

    /// [`Self::plan`] for the records of a store, fed in store order.
    pub(crate) fn store_plan(self, view: &HistoryView) -> Option<StoreReadPlan> {
        let order = StoreOrder::of(&self.stubs)?;
        Some(StoreReadPlan {
            order,
            plan: self.plan(view)?,
        })
    }
}

/// The plan of a store read whose records are not decoded yet.
#[cfg(feature = "embedded-aletheiadb")]
#[derive(Debug)]
pub(crate) struct StoreReadPlan {
    pub(crate) plan: HistoryReadPlan,
    order: StoreOrder,
}

#[cfg(feature = "embedded-aletheiadb")]
impl StoreReadPlan {
    /// The placed records in store order, as
    /// [`materialize_in_store_order_with`] returns them.
    pub(crate) fn in_store_order(&self, placed: PlacedRecords) -> Vec<GraphRecord> {
        self.order.arrange(Rebuilt::placed(placed))
    }
}

/// What [`HistoryReadPlanner::resume_state`] found.
#[derive(Debug)]
pub enum ResumeStatePlan {
    /// No delta chain node names the tip (a legacy full-copy frontier, or
    /// none at all): a resume starts a new chain.
    NoChain,
    /// Two repositories share a commit SHA, so routing needs every edge,
    /// which a stub does not keep: resume from the whole frontier instead.
    NeedsOwners,
    /// The records of the tip state, to fingerprint in a second read.
    State(ResumeState),
}

/// The tip state of a streamed resume: feed it the stored records it
/// [`wants`](Self::wants), then [`finish`](Self::finish) gives the
/// [`DeltaState`] that [`chain_state_at`] gives.
#[derive(Debug)]
pub struct ResumeState {
    /// The stored record indices of the state, with the ID of each.
    members: HashMap<usize, std::sync::Arc<str>>,
    /// Each ID's records still to come, and the content lines read so far.
    groups: HashMap<std::sync::Arc<str>, (usize, Vec<String>)>,
    /// The fingerprints of the groups read whole.
    done: DeltaState,
}

impl ResumeState {
    /// Whether the stored record at `index` is part of the state.
    #[must_use]
    pub fn wants(&self, index: usize) -> bool {
        self.members.contains_key(&index)
    }

    /// Reads the stored record at `index`. A group is fingerprinted, and
    /// its lines dropped, once its last record is read.
    pub fn push(&mut self, index: usize, record: &GraphRecord) {
        let Some(id) = self.members.get(&index) else {
            return;
        };
        let Some((remaining, lines)) = self.groups.get_mut(id) else {
            return;
        };
        lines.push(content_json(record));
        *remaining = remaining.saturating_sub(1);
        if *remaining == 0
            && let Some((id, (_, lines))) = self.groups.remove_entry(id)
        {
            self.done.insert(id.to_string(), lines_fingerprint(lines));
        }
    }

    /// The fingerprint of every group of the state.
    #[must_use]
    pub fn finish(mut self) -> DeltaState {
        // Every record was fed in a whole read; a group left over is
        // fingerprinted from what came, as a read that missed one would.
        for (id, (_, lines)) in self.groups.drain() {
            self.done.insert(id.to_string(), lines_fingerprint(lines));
        }
        self.done
    }
}

/// Which stored records a [`HistoryView::Head`] read keeps, and how each is
/// stamped ([`HistoryReadPlanner::plan`]).
#[derive(Debug)]
pub struct HistoryReadPlan {
    placements: Vec<Placement>,
    temporals: Vec<Shared<TemporalMetadata>>,
    coverage: Option<Vec<RepositoryCoverage>>,
}

impl HistoryReadPlan {
    /// What a [`HistoryView::Window`] read keeps of each repository's
    /// commits; `None` for the other views.
    #[must_use]
    pub fn window_coverage(&self) -> Option<&[RepositoryCoverage]> {
        self.coverage.as_deref()
    }

    /// How many records the read emits: one per stored record kept as is,
    /// plus one per commit a routed record is stamped at. A reader checks
    /// it against its budget before building anything.
    #[must_use]
    pub fn emitted(&self) -> usize {
        self.placements
            .iter()
            .map(|placement| match placement {
                Placement::Stored => 1,
                Placement::At(tags) => tags.len(),
                Placement::Dropped => 0,
            })
            .sum()
    }

    /// Whether the stored record at `index` appears in the view.
    #[must_use]
    pub fn keeps(&self, index: usize) -> bool {
        !matches!(self.placements.get(index), Some(Placement::Dropped))
    }

    /// Adds the view's copies of the stored record at `index` to `out` (none
    /// when it is dropped).
    pub fn place(&self, index: usize, record: GraphRecord, out: &mut PlacedRecords) {
        match self.placements.get(index) {
            None | Some(Placement::Stored) => out.push(index, record),
            Some(Placement::Dropped) => {}
            Some(Placement::At(tags)) => {
                let (last, rest) = tags.split_last().unwrap_or((&tags[0], &[]));
                for &tag in rest {
                    out.push(
                        index,
                        record
                            .clone()
                            .with_temporal(self.temporals[tag as usize].clone()),
                    );
                }
                out.push(
                    index,
                    record.with_temporal(self.temporals[*last as usize].clone()),
                );
            }
        }
    }

    /// The placed records in canonical graph-file order, as
    /// [`materialize_head_view_in_file_order`] returns them.
    #[must_use]
    pub fn into_file_order(placed: PlacedRecords) -> Vec<GraphRecord> {
        Rebuilt::placed(placed).in_file_order()
    }
}

/// [`materialize_in_file_order`] under [`HistoryView::Head`].
///
/// The full state at `HEAD` plus the last live version of every node and
/// containment edge that `HEAD` does not have, in canonical graph-file order. A graph
/// with no delta marker is returned as is.
#[must_use]
pub fn materialize_head_view_in_file_order(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    materialize_view_in_file_order(records, &HistoryView::Head)
}

/// [`materialize_in_file_order`] under `view`. A graph with no delta marker
/// is returned as is.
#[must_use]
pub fn materialize_view_in_file_order(
    records: Vec<GraphRecord>,
    view: &HistoryView,
) -> Vec<GraphRecord> {
    if !records
        .iter()
        .any(|record| record.history_delta().is_some())
    {
        return records;
    }
    Rebuilt::of(records, view).in_file_order()
}

/// How many records rebuilding `records` under `view` emits, without
/// building them: what a reader checks against its budget first. A graph
/// with no delta chain emits its stored records.
#[must_use]
pub fn planned_emission(records: &[GraphRecord], view: &HistoryView) -> usize {
    let Some(chains) = Chains::build(records) else {
        return records.len();
    };
    HistoryReadPlan {
        placements: plan_placements(records, &chains, view),
        temporals: Vec::new(),
        coverage: None,
    }
    .emitted()
}

/// What a [`HistoryView::Window`] read of `records` keeps of each
/// repository's commits. `None` for the other views, and for a graph with no
/// delta chain: a window cuts nothing out of one.
#[must_use]
pub fn window_coverage(
    records: &[GraphRecord],
    view: &HistoryView,
) -> Option<Vec<RepositoryCoverage>> {
    if !matches!(view, HistoryView::Window(_)) {
        return None;
    }
    coverage_of(&Chains::build(records)?, view)
}

/// The commits that `window` keeps, each with the ID of its repository.
#[must_use]
pub fn window_commits(records: &[GraphRecord], window: &CommitFilter) -> HashSet<(String, String)> {
    collect_chain_nodes(records)
        .map(|chains| window::kept(window, &chains.nodes))
        .unwrap_or_default()
}

fn coverage_of(chains: &Chains, view: &HistoryView) -> Option<Vec<RepositoryCoverage>> {
    match view {
        HistoryView::Window(window) => Some(window::coverage(window, chains)),
        HistoryView::EveryCommit | HistoryView::Head => None,
    }
}

/// What `window` leaves out of `records` that a query naming `selector` needs.
///
/// `targeted` says the read rebuilds every commit `selector` names whatever
/// the window; with several repositories in scope, one whose named commits are
/// all in the window is then enough.
/// `repository` (a `Repository` record ID) limits the check to one
/// repository. `None` when the window can answer the query.
#[must_use]
pub fn window_gap(
    records: &[GraphRecord],
    window: &CommitFilter,
    selector: Option<&CommitSelector>,
    targeted: bool,
    repository: Option<&str>,
) -> Option<WindowGap> {
    window::gap(records, window, selector, targeted, repository)
}

/// The `git_commit` of the placeholder [`TemporalMetadata`] a record is
/// serialized with to find where its `temporal` field sits in its line. The
/// NUL bytes are escaped as `\u0000` in JSON, so a commit SHA (hex) or any
/// other structural text never spells the placeholder's serialization.
const SPLICE_COMMIT: &str = "\u{0}egregore-line-splice\u{0}";

/// The placeholder temporal metadata [`SPLICE_COMMIT`] names.
fn splice_temporal() -> TemporalMetadata {
    TemporalMetadata {
        git_commit: SPLICE_COMMIT.to_owned(),
        git_parent_commits: Vec::new(),
        valid_time: String::new(),
        author_time: None,
        observed_at: String::new(),
        valid_time_source: None,
    }
}

/// A stored record's serialized line, cut around its `temporal` value.
enum LineSplit {
    /// `prefix + json(temporal) + suffix` is the line of every copy rebuilt
    /// from the record, whatever temporal metadata the copy carries.
    Around { prefix: String, suffix: String },
    /// The record has no temporal slot (a tombstone), or the placeholder
    /// did not occur exactly once: each copy is serialized whole.
    Whole,
}

/// The sort key of one materialized record: exactly its serialized line,
/// built from shared pieces where it can be.
enum LineKey {
    /// The line is `prefix + temporal + suffix` of the stored record at
    /// `origin` and the serialized temporal metadata numbered `temporal`.
    Spliced { origin: usize, temporal: usize },
    /// The full serialized line.
    Whole(String),
}

/// Builds [`LineKey`]s for materialized records without serializing every
/// rebuilt copy.
///
/// A rebuild emits each routed record once per commit as a clone
/// of the stored record with only its `temporal` field replaced. The
/// compact JSON serializer writes each field independently of the others, so
/// a copy's line is the stored record's line with the temporal value
/// swapped: this serializes each stored record once (with a placeholder
/// temporal value, cut out again) and each distinct temporal value once,
/// instead of serializing every copy. The keys compare exactly as the
/// serialized lines do ([`LineKeys::compare`]).
#[derive(Default)]
struct LineKeys {
    /// The cut line of each stored record seen, by origin index.
    splits: HashMap<usize, LineSplit>,
    /// Serialized temporal metadata, numbered.
    temporals: Vec<String>,
    /// Temporal values already numbered, grouped by commit SHA.
    temporal_ids: HashMap<String, Vec<(TemporalMetadata, usize)>>,
    /// The placeholder temporal value's serialization.
    splice_json: String,
}

impl LineKeys {
    fn new() -> Self {
        Self {
            splice_json: serde_json::to_string(&splice_temporal()).unwrap_or_default(),
            ..Self::default()
        }
    }

    /// The key of `record`, a copy rebuilt from the stored record at
    /// `origin` (equal to it in every field but `temporal`).
    fn key(&mut self, origin: usize, record: &mut GraphRecord) -> LineKey {
        if record_temporal(record).is_none() {
            return LineKey::Whole(serialized_line(record));
        }
        if !self.splits.contains_key(&origin) {
            let split = self.split(record);
            self.splits.insert(origin, split);
        }
        if matches!(self.splits.get(&origin), Some(LineSplit::Whole)) {
            return LineKey::Whole(serialized_line(record));
        }
        record_temporal(record).map_or_else(
            || LineKey::Whole(serialized_line(record)),
            |temporal| LineKey::Spliced {
                origin,
                temporal: self.temporal_id(temporal),
            },
        )
    }

    /// Cuts `record`'s line around its temporal value.
    fn split(&self, record: &mut GraphRecord) -> LineSplit {
        let slot = match record {
            GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => temporal,
            GraphRecord::Tombstone { .. } => return LineSplit::Whole,
        };
        let saved = slot.replace(splice_temporal().into());
        let line = serialized_line(record);
        if let GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } = record {
            *temporal = saved;
        }
        let mut found = line.match_indices(self.splice_json.as_str());
        match (found.next(), found.next()) {
            (Some((at, _)), None) => LineSplit::Around {
                prefix: line[..at].to_owned(),
                suffix: line[at + self.splice_json.len()..].to_owned(),
            },
            _ => LineSplit::Whole,
        }
    }

    /// The number of `temporal`'s serialization, serializing it on first
    /// sight.
    fn temporal_id(&mut self, temporal: &TemporalMetadata) -> usize {
        if let Some((_, id)) = self
            .temporal_ids
            .get(temporal.git_commit.as_str())
            .and_then(|same_commit| same_commit.iter().find(|(seen, _)| seen == temporal))
        {
            return *id;
        }
        let id = self.temporals.len();
        self.temporals
            .push(serde_json::to_string(temporal).unwrap_or_default());
        self.temporal_ids
            .entry(temporal.git_commit.clone())
            .or_default()
            .push((temporal.clone(), id));
        id
    }

    /// The pieces whose concatenation is `key`'s line.
    fn pieces<'a>(&'a self, key: &'a LineKey) -> [&'a [u8]; 3] {
        match key {
            LineKey::Whole(line) => [line.as_bytes(), &[], &[]],
            LineKey::Spliced { origin, temporal } => match self.splits.get(origin) {
                Some(LineSplit::Around { prefix, suffix }) => [
                    prefix.as_bytes(),
                    self.temporals[*temporal].as_bytes(),
                    suffix.as_bytes(),
                ],
                // `key` only builds `Spliced` over an `Around` split.
                Some(LineSplit::Whole) | None => [&[], &[], &[]],
            },
        }
    }

    /// Orders two keys exactly as their serialized lines compare.
    fn compare(&self, left: &LineKey, right: &LineKey) -> Ordering {
        compare_concatenated(self.pieces(left), self.pieces(right))
    }
}

/// A record's serialized graph-file line.
fn serialized_line(record: &GraphRecord) -> String {
    serde_json::to_string(record).unwrap_or_default()
}

/// Compares the concatenation of `left`'s pieces with the concatenation of
/// `right`'s, bytewise, as `str::cmp` compares the joined strings.
fn compare_concatenated(left: [&[u8]; 3], right: [&[u8]; 3]) -> Ordering {
    let (mut left_piece, mut left_at, mut right_piece, mut right_at) = (0, 0, 0, 0);
    loop {
        while left_piece < left.len() && left_at == left[left_piece].len() {
            left_piece += 1;
            left_at = 0;
        }
        while right_piece < right.len() && right_at == right[right_piece].len() {
            right_piece += 1;
            right_at = 0;
        }
        let (left_rest, right_rest) = match (left.get(left_piece), right.get(right_piece)) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(l), Some(r)) => (&l[left_at..], &r[right_at..]),
        };
        let common = left_rest.len().min(right_rest.len());
        match left_rest[..common].cmp(&right_rest[..common]) {
            Ordering::Equal => {
                left_at += common;
                right_at += common;
            }
            unequal => return unequal,
        }
    }
}

/// Sorts `slots`, positions in `records`, by the serialized lines of the
/// records there. `origins` has the index of the stored record that each of
/// `records` was rebuilt from.
///
/// The same order as sorting the records by `serde_json::to_string` of each.
/// A line starts with the record type and the ID ([`compare_line_heads`]), so
/// only the records that share both are serialized, one ID at a time. Records
/// whose lines tie are equal (a `GraphRecord` serializes every field it has,
/// with no skipped fields and no unordered maps), so how ties land cannot
/// show.
///
/// The versions of an ID that also has an unstamped version (a working-tree
/// scan or refresh) then go back to the order of the file: a reader takes the
/// last one as current (issue #713).
fn sort_by_line(records: &mut [GraphRecord], origins: &[usize], slots: &mut [usize]) {
    slots.sort_unstable_by(|&left, &right| compare_line_heads(&records[left], &records[right]));
    let mut keys = LineKeys::new();
    let mut start = 0;
    while start < slots.len() {
        let first = &records[slots[start]];
        let end = start
            + slots[start..]
                .iter()
                .take_while(|&&slot| compare_line_heads(first, &records[slot]).is_eq())
                .count();
        if end - start > 1 {
            let mut versions: Vec<(LineKey, usize)> = Vec::with_capacity(end - start);
            for &slot in &slots[start..end] {
                versions.push((keys.key(origins[slot], &mut records[slot]), slot));
            }
            versions.sort_unstable_by(|left, right| keys.compare(&left.0, &right.0));
            for (place, (_, slot)) in slots[start..end].iter_mut().zip(versions) {
                *place = slot;
            }
            keys.splits.clear();
        }
        start = end;
    }
    restore_write_order(records, origins, slots);
}

/// Compares two records by the start of their serialized lines, which is
/// `{"record_type":"<type>","id":"<id>"`.
fn compare_line_heads(left: &GraphRecord, right: &GraphRecord) -> Ordering {
    const fn record_type(record: &GraphRecord) -> &'static str {
        match record {
            GraphRecord::Edge { .. } => "edge",
            GraphRecord::Node { .. } => "node",
            GraphRecord::Tombstone { .. } => "tombstone",
        }
    }
    record_type(left)
        .cmp(record_type(right))
        .then_with(|| compare_as_json(left.id(), right.id()))
}

/// Compares two strings as their JSON forms compare.
///
/// The forms differ where the first unequal byte, or the closing quote, is
/// written. No written form of a byte starts another one's, so that place
/// decides.
fn compare_as_json(left: &str, right: &str) -> Ordering {
    fn written(byte: Option<&u8>) -> Vec<u8> {
        match byte {
            None => b"\"".to_vec(),
            Some(&byte) if byte.is_ascii() => serde_json::to_string(&char::from(byte))
                .map(|quoted| quoted.as_bytes()[1..quoted.len() - 1].to_vec())
                .unwrap_or_default(),
            Some(&byte) => vec![byte],
        }
    }
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let shared = left.iter().zip(right).take_while(|(l, r)| l == r).count();
    match (left.get(shared), right.get(shared)) {
        (None, None) => Ordering::Equal,
        // The common case, in short: neither byte is escaped.
        (Some(l), Some(r)) if l.is_ascii_alphanumeric() && r.is_ascii_alphanumeric() => l.cmp(r),
        (l, r) => written(l).cmp(&written(r)),
    }
}

/// Reorders the slots of `source`, a line-sorted permutation of `records`: the
/// versions of a node or edge ID that has an unstamped one stand in the order
/// of the stored records they come from. Copies of one stored record keep
/// their line order, and so does every other ID.
fn restore_write_order(records: &[GraphRecord], origins: &[usize], source: &mut [usize]) {
    let same_id = |left: &usize, right: &usize| {
        let (left, right) = (&records[*left], &records[*right]);
        std::mem::discriminant(left) == std::mem::discriminant(right) && left.id() == right.id()
    };
    for versions in source.chunk_by_mut(same_id) {
        let unstamped = |slot: &usize| match &records[*slot] {
            GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
                temporal.is_none()
            }
            GraphRecord::Tombstone { .. } => false,
        };
        if versions.len() > 1 && versions.iter().any(unstamped) {
            versions.sort_by_key(|&slot| origins[slot]);
        }
    }
}

/// Rearranges `items` so position `i` holds the item that was at
/// `source[i]`. `source` is a permutation of `0..items.len()`; each cycle
/// is walked once with swaps.
fn permute_in_place<T>(items: &mut [T], source: &[usize]) {
    let mut placed = vec![false; items.len()];
    for start in 0..items.len() {
        if placed[start] {
            continue;
        }
        let mut current = start;
        loop {
            placed[current] = true;
            let next = source[current];
            if next == start {
                break;
            }
            items.swap(current, next);
            current = next;
        }
    }
}

/// [`materialize`], in canonical graph-file order.
///
/// When anything was rebuilt, the records are sorted by their serialized
/// line: the order a full-copy `scan-history` file read back in. A graph
/// with no delta marker is returned as is, in its own order.
#[must_use]
pub fn materialize_in_file_order(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    materialize_view_in_file_order(records, &HistoryView::EveryCommit)
}

/// [`materialize`] for a store read.
///
/// The store returns code nodes, then code edges, each in write order. The
/// stored chain records form runs in each of the two streams, split where
/// another version of a chain record's ID was written between them (a plain
/// `eg scan` ingested between two history replays). Each rebuilt chain record goes to a run: the last run
/// holding a stored record of its own commit, or else the run of the stored
/// record it was rebuilt from. Each run is put in canonical graph-file order
/// (sorted by serialized line) at its own place, and every other record
/// keeps its place. So a lane that breaks ties by input order picks among a
/// commit's copies exactly as it does over the `--graph` file, and a keep-last
/// lane still sees a later replay after an earlier scan. A graph with no delta
/// marker is returned as is.
#[must_use]
pub fn materialize_in_store_order(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    materialize_in_store_order_with(records, &HistoryView::EveryCommit)
}

/// [`materialize_in_store_order`] under `view`: with
/// [`HistoryView::Head`], the same records and order minus every copy the
/// head view leaves out.
#[must_use]
pub fn materialize_in_store_order_with(
    records: Vec<GraphRecord>,
    view: &HistoryView,
) -> Vec<GraphRecord> {
    let Some(order) = StoreOrder::of(&records) else {
        return records;
    };
    order.arrange(Rebuilt::of(records, view))
}

/// Where the rebuilt chain records of a store read go
/// ([`materialize_in_store_order`]).
#[derive(Debug)]
struct StoreOrder {
    /// The SHAs of the delta-marked commits.
    chain_shas: HashSet<String>,
    /// The run of each stored chain record; `None` for any other record.
    run_of: Vec<Option<usize>>,
    /// The index of each run's first stored record.
    run_start: Vec<usize>,
    /// Last run holding a stored record of each commit, per stream (`true`:
    /// edges).
    commit_run: HashMap<(bool, String), usize>,
}

impl StoreOrder {
    /// The runs of `records`; `None` when no record carries a delta marker.
    fn of<R: ChainRecord>(records: &[R]) -> Option<Self> {
        let chain_shas: HashSet<String> = records
            .iter()
            .filter(|record| record.marker().is_some())
            .filter_map(|record| record.commit_sha().map(str::to_owned))
            .collect();
        if chain_shas.is_empty() {
            return None;
        }
        let is_chain = |record: &R| {
            record
                .commit_sha()
                .is_some_and(|sha| chain_shas.contains(sha))
        };

        // Runs of stored chain records, per stream (false: nodes, true:
        // edges), split by a stored non-chain record that shares an ID with a
        // chain record: another version of a code record (a plain scan)
        // written between two replays. Other records (a replay's own unstamped
        // `Repository CONTAINS Commit` edges, project records) keep their
        // place without splitting a run. `run_of[index]` is the run a stored
        // chain record belongs to; runs are numbered across both streams.
        let chain_ids: HashSet<&str> = records
            .iter()
            .filter(|record| is_chain(record))
            .map(ChainRecord::chain_id)
            .collect();
        let mut run_of: Vec<Option<usize>> = vec![None; records.len()];
        let mut run_start: Vec<usize> = Vec::new();
        let mut open_run: [Option<usize>; 2] = [None, None];
        let mut commit_run: HashMap<(bool, String), usize> = HashMap::new();
        for (index, record) in records.iter().enumerate() {
            let edge = matches!(record.record_kind(), RecordKind::Edge(_));
            let open = &mut open_run[usize::from(edge)];
            if is_chain(record) {
                let run = *open.get_or_insert_with(|| {
                    run_start.push(index);
                    run_start.len() - 1
                });
                run_of[index] = Some(run);
                if let Some(sha) = record.commit_sha() {
                    let entry = commit_run.entry((edge, sha.to_owned())).or_insert(run);
                    *entry = (*entry).max(run);
                }
            } else if chain_ids.contains(record.chain_id()) {
                *open = None;
            }
        }
        Some(Self {
            chain_shas,
            run_of,
            run_start,
            commit_run,
        })
    }

    /// Puts rebuilt records in store order.
    ///
    /// Each run goes to the place of its first *stored* record, whether or
    /// not that record was rebuilt, so a rebuild of fewer records gives a
    /// subsequence of the full one.
    fn arrange(&self, rebuilt: Rebuilt) -> Vec<GraphRecord> {
        /// What stands at one place of the store order.
        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        enum Slot {
            /// All the records of a run.
            Run(usize),
            /// One record that keeps its place, by its turn there.
            Record((bool, usize)),
        }

        let mut runs: Vec<Vec<usize>> = vec![Vec::new(); self.run_start.len()];
        // Each slot is keyed by the stored index it stands at.
        let mut layout: Vec<(usize, Slot)> = self
            .run_start
            .iter()
            .enumerate()
            .map(|(run, &start)| (start, Slot::Run(run)))
            .collect();
        for (slot, record) in rebuilt.records.iter().enumerate() {
            let origin = rebuilt.origins[slot];
            let commit = record_commit(record).filter(|sha| self.chain_shas.contains(*sha));
            let (Some(origin_run), Some(sha)) = (self.run_of[origin], commit) else {
                layout.push((origin, Slot::Record(rebuilt.turn(slot))));
                continue;
            };
            let run = self
                .commit_run
                .get(&(is_edge(record), sha.to_owned()))
                .copied()
                .unwrap_or(origin_run);
            runs[run].push(slot);
        }
        layout.sort_unstable();
        let Rebuilt {
            mut records,
            origins,
            ..
        } = rebuilt;
        let mut source = Vec::with_capacity(records.len());
        for (_, slot) in layout {
            match slot {
                Slot::Record((_, slot)) => source.push(slot),
                Slot::Run(run) => {
                    let mut slots = std::mem::take(&mut runs[run]);
                    sort_by_line(&mut records, &origins, &mut slots);
                    source.append(&mut slots);
                }
            }
        }
        permute_in_place(&mut records, &source);
        records
    }
}

const fn is_edge(record: &GraphRecord) -> bool {
    matches!(record, GraphRecord::Edge { .. })
}

/// The delta chains of a store read, worked out once so that many small
/// rebuilds can share them (issue #638).
///
/// A long-lived reader keeps the stored records and this plan, then rebuilds
/// only the records an answer needs, instead of every record at every commit.
#[derive(Debug)]
pub struct StoreHistory {
    chains: Chains,
    order: StoreOrder,
}

impl StoreHistory {
    /// Works out the chains of `records` (a store read, in store order);
    /// `None` when it holds no delta-encoded history.
    #[must_use]
    pub fn of(records: &[GraphRecord]) -> Option<Self> {
        Some(Self {
            order: StoreOrder::of(records)?,
            chains: Chains::build(records)?,
        })
    }

    /// The records of [`materialize_in_store_order_with`] over `records`
    /// under `view` that satisfy `wanted`, in the same order. The rest are
    /// never built.
    ///
    /// `records` must be the slice this plan was made of. `wanted` is asked
    /// about stored records, so it must not look at `temporal`: that is the
    /// one field in which a rebuilt copy differs from its stored record.
    #[must_use]
    pub fn rebuild(
        &self,
        records: &[GraphRecord],
        view: &HistoryView,
        wanted: impl Fn(&GraphRecord) -> bool,
    ) -> Vec<GraphRecord> {
        let hits: Vec<bool> = records.iter().map(wanted).collect();
        let ids: HashSet<&str> = records
            .iter()
            .zip(&hits)
            .filter(|(_, hit)| **hit)
            .map(|(record, _)| record.id())
            .collect();
        let plan = HistoryReadPlan {
            placements: plan_placements_of(records, &self.chains, view, Some(&ids)),
            temporals: self
                .chains
                .nodes
                .iter()
                .map(|node| node.temporal.clone().into())
                .collect(),
            coverage: None,
        };
        let mut rebuilt = PlacedRecords::default();
        for (index, record) in records.iter().enumerate() {
            if hits[index] && plan.keeps(index) {
                plan.place(index, record.clone(), &mut rebuilt);
            }
        }
        self.order.arrange(Rebuilt::placed(rebuilt))
    }
}

/// The encoder state at `tip_sha` of `repository_id`'s delta chain.
///
/// For resuming a replay: the content fingerprint of every record group the
/// commit's full state holds. `None` when the graph has no delta chain
/// node for that commit (a legacy full-copy graph): a resume then starts a
/// new chain.
#[must_use]
pub fn chain_state_at(
    records: &[GraphRecord],
    repository_id: &str,
    tip_sha: &str,
) -> Option<DeltaState> {
    let chains = Chains::build(records)?;
    let node = chains
        .nodes
        .iter()
        .position(|node| node.sha == tip_sha && node.repository == repository_id)?;
    let path = chains.path_to(node)?;
    let mut state: HashMap<&str, Vec<usize>> = HashMap::new();
    for node in path {
        chains.apply(node, records, &mut state);
    }
    Some(
        state
            .into_iter()
            .map(|(id, indices)| {
                (
                    id.to_owned(),
                    group_fingerprint(indices.iter().map(|&index| &records[index])),
                )
            })
            .collect(),
    )
}

/// Delta-encodes the commits `new_commits` (in replay order) of a resumed
/// replay whose prior part ends at `tip_sha`.
///
/// `records` holds the prior graph plus every record of the new commits as a
/// full-copy replay wrote them. When the prior graph is delta-encoded the
/// first new commit is encoded against the tip's state; otherwise (a legacy
/// full-copy frontier) the new commits start a chain of their own.
///
/// Only `repository_id`'s records are encoded. In a shared multi-repository
/// frontier another repository may already hold records (its own `Commit`
/// node and marker included) at a SHA this replay adds; a record reachable
/// from another repository's `Repository` node passes through untouched.
#[must_use]
pub fn encode_resumed(
    records: Vec<GraphRecord>,
    repository_id: &str,
    tip_sha: &str,
    new_commits: &[String],
) -> Vec<GraphRecord> {
    if new_commits.is_empty() {
        return records;
    }
    let mut encoder = chain_state_at(&records, repository_id, tip_sha)
        .map_or_else(DeltaEncoder::new, |state| {
            DeltaEncoder::resume(tip_sha.to_owned(), state)
        });
    let new: HashSet<&str> = new_commits.iter().map(String::as_str).collect();
    let repositories = records
        .iter()
        .filter(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::Repository,
                    ..
                }
            )
        })
        .count();
    let owners = if repositories > 1 {
        record_owners(&records)
    } else {
        HashMap::new()
    };
    // Unattributed records count as the resumed repository's own, as the
    // producer re-stamp of a resumed replay treats them.
    let foreign = |record: &GraphRecord| {
        owners
            .get(record.id())
            .is_some_and(|owner| owner != repository_id)
    };
    let mut kept: Vec<GraphRecord> = Vec::with_capacity(records.len());
    let mut by_commit: HashMap<String, Vec<GraphRecord>> = HashMap::new();
    for record in records {
        match record_commit(&record) {
            Some(sha) if new.contains(sha) && !foreign(&record) => {
                by_commit.entry(sha.to_owned()).or_default().push(record);
            }
            _ => kept.push(record),
        }
    }
    for sha in new_commits {
        let batch = by_commit.remove(sha).unwrap_or_default();
        kept.extend(encoder.encode_commit(sha, batch));
    }
    kept
}

/// One chain node of a [`DeltaChainIndex`] (a commit SHA with the base it
/// was encoded against): its parent, root, and depth.
#[derive(Debug, Clone)]
struct IndexNode {
    parent: Option<usize>,
    root: usize,
    depth: usize,
}

/// The chain structure of a [`DeltaChainIndex`], rebuilt after a
/// registration.
#[derive(Debug, Default)]
struct IndexGraph {
    nodes: Vec<IndexNode>,
    by_sha: HashMap<String, Vec<usize>>,
    /// Record ID → chain nodes whose marker retired it.
    retired_at: HashMap<String, Vec<usize>>,
    /// Whether any node is the parent of two others.
    branched: bool,
}

impl IndexGraph {
    /// Builds the chain nodes from every registered marker.
    ///
    /// Markers are grouped by `(sha, base_commit)`. Two repositories that
    /// replayed the same SHA against the same base share one chain node;
    /// their retirement lists are unioned, which is safe because record IDs
    /// are minted per repository, so neither list can name the other's
    /// records. Two repositories that replayed one SHA against different
    /// bases (different replay windows) get one node each. A node's parent
    /// is the node at its base SHA with the longest ancestry: every shorter
    /// window's chain is a suffix of it.
    fn build(markers: &HashMap<String, (String, HistoryDeltaPayload)>) -> Self {
        let mut groups: BTreeMap<(&str, Option<&str>), Vec<&HistoryDeltaPayload>> = BTreeMap::new();
        for (sha, payload) in markers.values() {
            groups
                .entry((sha.as_str(), payload.base_commit.as_deref()))
                .or_default()
                .push(payload);
        }
        let mut graph = Self::default();
        let mut bases: Vec<Option<&str>> = Vec::with_capacity(groups.len());
        for (index, ((sha, base), payloads)) in groups.iter().enumerate() {
            graph.nodes.push(IndexNode {
                parent: None,
                root: index,
                depth: 0,
            });
            bases.push(*base);
            graph
                .by_sha
                .entry((*sha).to_owned())
                .or_default()
                .push(index);
            for payload in payloads {
                for id in &payload.retired {
                    let at = graph.retired_at.entry(id.clone()).or_default();
                    if !at.contains(&index) {
                        at.push(index);
                    }
                }
            }
        }
        graph.link_parents(&bases);
        graph
    }

    /// Picks every node's parent and computes depths and roots, without
    /// recursion (a chain can be thousands of commits long). A base link
    /// that loops back onto the walk is ignored, so the loop entry becomes
    /// a root.
    fn link_parents(&mut self, bases: &[Option<&str>]) {
        const UNSEEN: u8 = 0;
        const ACTIVE: u8 = 1;
        const DONE: u8 = 2;
        let count = self.nodes.len();
        let mut state = vec![UNSEEN; count];
        let candidates = |node: usize| -> Vec<usize> {
            bases[node]
                .and_then(|base| self.by_sha.get(base))
                .map(|nodes| nodes.iter().copied().filter(|&n| n != node).collect())
                .unwrap_or_default()
        };
        let mut parents: Vec<Option<usize>> = vec![None; count];
        let mut depths = vec![0usize; count];
        for start in 0..count {
            if state[start] != UNSEEN {
                continue;
            }
            let mut stack = vec![start];
            state[start] = ACTIVE;
            while let Some(&node) = stack.last() {
                let options = candidates(node);
                if let Some(&next) = options.iter().find(|&&n| state[n] == UNSEEN) {
                    state[next] = ACTIVE;
                    stack.push(next);
                    continue;
                }
                // Deepest finished candidate; ties go to the lower index,
                // which is the BTreeMap order of `(sha, base)`.
                let parent = options
                    .iter()
                    .copied()
                    .filter(|&n| state[n] == DONE)
                    .max_by(|&a, &b| depths[a].cmp(&depths[b]).then(b.cmp(&a)));
                parents[node] = parent;
                depths[node] = parent.map_or(0, |p| depths[p] + 1);
                state[node] = DONE;
                stack.pop();
            }
        }
        // Parents are strictly shallower, so a pass in depth order sees
        // every parent's root before its children.
        let mut order: Vec<usize> = (0..count).collect();
        order.sort_by_key(|&node| depths[node]);
        let mut children = vec![0usize; count];
        for node in order {
            let root = parents[node].map_or(node, |parent| self.nodes[parent].root);
            if let Some(parent) = parents[node] {
                children[parent] += 1;
            }
            let entry = &mut self.nodes[node];
            entry.parent = parents[node];
            entry.depth = depths[node];
            entry.root = root;
        }
        self.branched = children.iter().any(|&count| count > 1);
    }

    /// Whether `ancestor` is `node` or one of its parents.
    fn is_ancestor(&self, ancestor: usize, node: usize) -> bool {
        let (ancestor_node, at) = (&self.nodes[ancestor], &self.nodes[node]);
        if ancestor_node.root != at.root || ancestor_node.depth > at.depth {
            return false;
        }
        if !self.branched {
            return true;
        }
        let mut current = node;
        while self.nodes[current].depth > ancestor_node.depth {
            match self.nodes[current].parent {
                Some(parent) => current = parent,
                None => return false,
            }
        }
        current == ancestor
    }

    /// The version live at chain node `at`, among `versions`.
    fn live_at<'a>(&self, record_id: &str, at: usize, versions: &[&'a str]) -> Option<&'a str> {
        let (live, live_depth) = versions
            .iter()
            .filter_map(|&sha| {
                self.by_sha.get(sha).and_then(|nodes| {
                    nodes
                        .iter()
                        .copied()
                        .filter(|&node| self.is_ancestor(node, at))
                        .map(|node| self.nodes[node].depth)
                        .max()
                        .map(|depth| (sha, depth))
                })
            })
            .max_by_key(|(_, depth)| *depth)?;
        let retired_since = self.retired_at.get(record_id).is_some_and(|nodes| {
            nodes
                .iter()
                .any(|&node| self.nodes[node].depth > live_depth && self.is_ancestor(node, at))
        });
        (!retired_since).then_some(live)
    }
}

/// Delta-chain lookups for a store that ingests a delta-encoded graph.
///
/// An edge stamped with commit `C` links to its endpoints' versions live at
/// `C`. In a delta-encoded graph an endpoint that did not change at `C` has
/// no version stamped `C`; its live version is the one written at the
/// nearest earlier commit of the chain, unless the endpoint was retired in
/// between. [`Self::live_version_at`] finds it.
///
/// Markers are registered per `Commit` node, so two repositories that share
/// a SHA (a fork and its upstream) keep their own markers; see
/// [`IndexGraph::build`] for how their chains are combined.
#[derive(Debug, Default)]
pub struct DeltaChainIndex {
    /// Each registered `Commit` node's SHA and marker, by node record ID.
    markers: HashMap<String, (String, HistoryDeltaPayload)>,
    /// Chain structure, rebuilt after a registration.
    graph: std::sync::Mutex<Option<IndexGraph>>,
}

impl DeltaChainIndex {
    /// Registers the marker of `Commit` node `commit_id` (stamped with
    /// `sha`), replacing an earlier marker of the same node.
    pub fn register(&mut self, commit_id: &str, sha: &str, payload: &HistoryDeltaPayload) {
        self.markers
            .insert(commit_id.to_owned(), (sha.to_owned(), payload.clone()));
        *self
            .graph
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Whether no commit is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.markers.is_empty()
    }

    /// The commit, among `version_shas` (the commits `record_id` has a
    /// stored version at), whose version is live at `commit`: the nearest
    /// one at or before `commit` on its chain, with no retirement of
    /// `record_id` in between. `None` when `commit` is not a registered
    /// chain commit, no version is live there, or two chains through
    /// `commit` disagree on the live version.
    pub fn live_version_at<'a>(
        &self,
        record_id: &str,
        commit: &str,
        version_shas: impl IntoIterator<Item = &'a str>,
    ) -> Option<&'a str> {
        let versions: Vec<&'a str> = version_shas.into_iter().collect();
        let mut cache = self
            .graph
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let graph = cache.get_or_insert_with(|| IndexGraph::build(&self.markers));
        let mut live: Option<&'a str> = None;
        for &at in graph.by_sha.get(commit)? {
            if let Some(found) = graph.live_at(record_id, at, &versions) {
                if live.is_some_and(|existing| existing != found) {
                    return None;
                }
                live = Some(found);
            }
        }
        drop(cache);
        live
    }
}

/// The IDs `materialize` would list as present at each delta-chain commit,
/// keyed by commit SHA. Test and diagnostic helper.
#[cfg(test)]
fn ids_by_commit(records: &[GraphRecord]) -> BTreeMap<String, std::collections::BTreeSet<String>> {
    let mut by_commit: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    for record in records {
        if let Some(sha) = record_commit(record) {
            by_commit
                .entry(sha.to_owned())
                .or_default()
                .insert(record.id().to_owned());
        }
    }
    by_commit
}

#[cfg(feature = "embedded-aletheiadb")]
pub(crate) mod file;
mod stub;
mod window;

pub use window::{
    CommitFilter, CommitSelector, HistoryWindow, RecordClasses, RecordKind, RepositoryCoverage,
    WindowGap, unix_seconds,
};

#[cfg(test)]
mod tests;
