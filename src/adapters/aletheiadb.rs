//! Embedded `AletheiaDB` adapter.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use chrono::{DateTime, Utc};

#[cfg(feature = "embeddings")]
use crate::embeddings::{EmbeddingVectorKey, EmbeddingVectorMap};
use crate::{
    adapters::{
        AdapterError, AdapterResult, ExpectedRecordState, GraphSink, InspectStoreReport,
        WriteOutcome, validate_adapter_record_version, write_and_verify,
    },
    daemon::StoreLease,
    identity::{is_local_remote_url, repository_id_matches_payload},
    ir::{
        CrateAttribution, DeprecationMark, EdgeLabel, EmbeddingModel, EntryPointMark, EvidenceLink,
        GraphRecord, IdentitySource, LintSuppressionFacts, MetricKind, NodeKind, Producer,
        RouteAnnotation, SelectionBasis, SemanticDriftMetadata, SourceSpan, SymbolRole,
        TemporalMetadata, UserContextFields,
    },
    schema_constraints::{
        ConformanceStatus, ConstraintProfile, DeclarationOutcome, DeclaredConstraint,
        DeclaredProperty, DeclaredTypeToken, DropOutcome, EntityKindToken, LabelConformance,
        ViolationRow,
    },
    shared_value::Shared,
};
use ::aletheiadb::api::transaction::WriteOps;

#[cfg(feature = "embeddings")]
mod code_texts;
mod index_saves;
mod lookup;
mod neighborhood;
#[cfg(feature = "embeddings")]
pub use code_texts::{CodeCursor, CodeText};
pub use neighborhood::{Question, Reach};
mod overview;
mod physical;
mod string_table;
mod undecodable;
mod versions;

use index_saves::SavedIndexes;
use lookup::{EdgeLookupIndex, NodeLookupIndex, shared_text};

pub use physical::{StoredVersion, StoredVersionBody, StoredVersionClass};
pub use undecodable::{
    RecordRepairAction, StoredRecordRepairReport, StoredRecordScan, StoredRecordType,
    UndecodableReason, UndecodableRecord, repair_stored_records, scan_stored_records,
};
pub use versions::{HISTORY_VERSIONS_REFUSED_CODE, PlacedHistory, PlannedRead, PlannedView};

#[cfg(feature = "embeddings")]
const SEMANTIC_INITIAL_CANDIDATE_MULTIPLIER: usize = 8;
#[cfg(feature = "embeddings")]
const SEMANTIC_MAX_CANDIDATE_MULTIPLIER: usize = 64;

/// Node property the semantic vector index is built over. One store has exactly
/// one such index, so this name is the whole vocabulary.
#[cfg(feature = "embeddings")]
const EMBEDDING_INDEX_PROPERTY: &str = "embedding";

/// `AletheiaDB`'s persisted per-property vector-index files, in the fixed order
/// they are reported (issue #489).
///
/// Named upstream in `AletheiaDB::rebuild_vector_index`'s contract as exactly
/// the files whose corruption causes an index to be SKIPPED at load. Matching
/// against this fixed table (rather than listing the directory) is what lets a
/// probe result be `&'static str` and therefore reach a diagnostic without any
/// operator-controlled filename riding along.
#[cfg(feature = "embeddings")]
const VECTOR_INDEX_ARTIFACT_FILES: [&str; 4] = [
    "meta.idx",
    "mappings.idx",
    "current.usearch",
    "current.usearch.mappings",
];

/// A node selected for re-embedding: it already carries a persisted
/// `embedding` vector, which is exactly the previously-embedded set
/// (issue #167).
#[cfg(feature = "embeddings")]
#[derive(Debug, Clone)]
pub struct ReembedNode {
    /// Stable graph record ID.
    pub record_id: String,
    /// Full vector key (record ID + temporal identity): two observations of
    /// the same stable symbol at different commits are different nodes with
    /// different vectors, and re-embed must recover each one's own text.
    pub vector_key: crate::embeddings::EmbeddingVectorKey,
    /// Engine node to patch.
    pub node_id: ::aletheiadb::NodeId,
    /// Dimension of the currently-persisted vector.
    pub vector_dim: usize,
}

/// One replacement vector for [`EmbeddedAletheiaSink::reembed_commit`].
#[cfg(feature = "embeddings")]
#[derive(Debug, Clone)]
pub struct ReembedVectorUpdate {
    /// Stable graph record ID (for diagnostics).
    pub record_id: String,
    /// Engine node to patch.
    pub node_id: ::aletheiadb::NodeId,
    /// Replacement vector; must match the target model's dimension.
    pub vector: Vec<f32>,
}

/// One semantic search plus whether the vector index answered at all.
#[cfg(feature = "embeddings")]
#[derive(Debug, Clone, Default)]
pub struct SemanticSearchOutcome {
    /// Filtered, canonically ordered, `limit`-truncated rows.
    pub matches: Vec<SemanticMatch>,
    /// Whether the raw vector index returned at least one hit before
    /// Egregore's liveness/version/kind filters.
    pub raw_hits: bool,
}

/// What enabling the temporal vector index on a transaction-time view built.
#[cfg(feature = "embeddings")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemporalIndexReport {
    /// Snapshots the temporal index holds after its rebuild from history.
    pub snapshots: usize,
}

/// A single result from a semantic similarity search.
#[cfg(feature = "embeddings")]
#[derive(Debug, Clone)]
pub struct SemanticMatch {
    /// Stable codegraph record ID.
    pub record_id: String,
    /// Node kind name (e.g. `File`, `Symbol`, `Observation`), enabling
    /// trust-class separation between deterministic code hits and agent-authored
    /// memory hits at query time (issue #91).
    pub kind: Option<String>,
    /// Human-readable name when available.
    pub name: Option<String>,
    /// Repository-relative path when available.
    pub repo_relative_path: Option<String>,
    /// Cosine similarity score (higher = more similar).
    pub score: f32,
    /// Source span when available.
    pub span: Option<SourceSpan>,
}

/// Canonical total order for semantic result rows (issue #199).
///
/// Score descending, then record ID ascending. Scores compare with
/// [`f32::total_cmp`] (not `partial_cmp`), so NaN takes a deterministic
/// position instead of collapsing to `Equal`; record IDs are unique per
/// result row, so this is a true total order — no two distinct records can
/// ever swap positions across runs, and the order is observable from the
/// output (both keys are printed on every row).
///
/// This is the single definition of the semantic tiebreak: every lane that
/// emits semantic results sorts by this comparator
/// ([`EmbeddedAletheiaSink::semantic_search`] applies it to the full
/// candidate pool before the limit truncation; the CLI lanes re-apply it
/// after their kind/scope filters as belt-and-braces).
#[cfg(feature = "embeddings")]
#[must_use]
pub fn compare_semantic_matches(left: &SemanticMatch, right: &SemanticMatch) -> Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left.record_id.cmp(&right.record_id))
}

/// What a daemon checks about the store before a write to a shared store
/// ([`EmbeddedAletheiaSink::shared_store_facts`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedStoreFacts {
    /// The live `Repository` IDs, sorted.
    pub repository_ids: Vec<String>,
    /// The live `Repository` IDs with a local-path, missing or mismatched
    /// identity, sorted.
    pub local_path_repository_ids: Vec<String>,
    /// Whether the store holds a live record outside the codegraph domain.
    pub has_non_codegraph_records: bool,
}

/// Graph sink backed by an embedded `AletheiaDB` store.
pub struct EmbeddedAletheiaSink {
    db: ::aletheiadb::AletheiaDB,
    node_lookup: NodeLookupIndex,
    tombstone_ids: BTreeMap<String, ::aletheiadb::NodeId>,
    record_handles: BTreeMap<Arc<str>, StoredRecord>,
    /// Monotonically increasing sequence counter stamped on every edge and tombstone write.
    /// Enables detecting whether an edge was re-ingested after its tombstone.
    write_seq: u64,
    /// Every physical `AletheiaDB` edge carrying each edge `codegraph_id`,
    /// in creation order, and the latest `egregore_seq` stored for the ID.
    /// Rebuilt from a full scan at open and appended on
    /// every successful `create_edge`, so it always equals what a full scan
    /// of the store's edges would find for that ID (edges are append-only).
    /// Lets [`Self::compare_edge_record`] classify one edge, and
    /// [`Self::read_back_until`] resolve one stable ID, without scanning
    /// every stored edge.
    edge_ids_by_record: EdgeLookupIndex,
    /// `egregore_seq` stored on each tombstone node, keyed by `AletheiaDB` `NodeId`.
    tombstone_node_seqs: BTreeMap<::aletheiadb::NodeId, u64>,
    /// Count of physical current-state (not commit-stamped) `AletheiaDB` edges per
    /// `codegraph_id` that were written before the `egregore_seq` system was
    /// introduced (i.e., they have no `egregore_seq` property).
    /// Used as a fallback staleness check when both the edge and tombstone lack sequence metadata.
    legacy_edge_counts: BTreeMap<Arc<str>, usize>,
    /// Whether the bulk (batched-transaction) write path serves
    /// `write_and_verify_records`. On by default; `eg ingest --no-bulk`
    /// disables it, restoring one transaction per record.
    bulk_enabled: bool,
    /// Records committed per bulk transaction (the JSONL analog of
    /// `AletheiaDB`'s bulk-import `batch_size`).
    bulk_batch_size: usize,
    /// Root the store was opened from, retained so the vector-index state probe
    /// (issue #489) can tell a skipped-at-load index from one that never
    /// existed. Read-only: never written through, never re-persisted.
    #[cfg_attr(not(feature = "embeddings"), allow(dead_code))]
    data_dir: PathBuf,
    saved_indexes: SavedIndexes,
    _lease: Option<StoreLease>,
    /// Transaction-time read pin (`AletheiaDB` 0.3.0 temporal vector
    /// index). `None` is the ordinary current-state view. `Some(t)` makes every
    /// node/edge read in this adapter answer from the bi-temporal store AS OF
    /// commit time `t` (`get_node_at_time`/`get_edge_at_time` with valid time
    /// and transaction time both `t`): a node or edge committed after `t` is
    /// invisible, and an in-place patch committed after `t` (a re-embed's
    /// vectors, the `#104` identity record) reads as its pre-patch version.
    /// Only ever set by [`Self::open_unleased_as_of`]; such a sink is a
    /// read-only view and is never written through.
    read_as_of: Option<::aletheiadb::Timestamp>,
    /// The code history that is kept as versions (ADR 0025).
    history: versions::HistoryVersions,
    #[cfg(feature = "embeddings")]
    embedding_vectors: EmbeddingVectorMap,
    /// Bounds how many embedded stores run concurrently during in-crate tests
    /// so each store's `GroupCommit` background flush thread stays schedulable.
    /// Held for the store's lifetime; released on drop. Test-only.
    #[cfg(test)]
    _store_gate_permit: embedded_store_gate::StorePermit,
    /// Records the bulk driver routed to the exact per-record path (one
    /// transaction each) instead of a chunk transaction. Test-only probe.
    #[cfg(test)]
    per_record_fallback_writes: usize,
    /// Physical edges `read_back` read while resolving a stable ID to an
    /// edge. Test-only probe.
    #[cfg(test)]
    read_back_edge_reads: std::sync::atomic::AtomicUsize,
}

/// Default number of records committed per bulk transaction, matching
/// `AletheiaDB`'s bulk importer default (`ImportConfig::batch_size`).
const DEFAULT_BULK_BATCH_SIZE: usize = 1000;

#[derive(Debug, Clone, Copy)]
enum StoredRecord {
    Node(::aletheiadb::NodeId),
    Edge(::aletheiadb::EdgeId),
    Tombstone(::aletheiadb::NodeId),
}

/// A node write prepared for commit: label plus the full property map
/// (including the `egregore_seq` stamp, assigned at prepare time so
/// prepares happen in write order). Built by
/// [`EmbeddedAletheiaSink::prepare_node_write`], shared by the per-record
/// and bulk write paths; committing and bookkeeping stay with the caller.
struct PreparedNodeWrite {
    label: &'static str,
    properties: ::aletheiadb::PropertyMap,
}

/// An edge write prepared for commit, built by
/// [`EmbeddedAletheiaSink::prepare_edge_write`].
struct PreparedEdgeWrite {
    label: String,
    properties: ::aletheiadb::PropertyMap,
    seq: u64,
}

/// A tombstone write prepared for commit, built by
/// [`EmbeddedAletheiaSink::prepare_tombstone_write`].
struct PreparedTombstoneWrite {
    properties: ::aletheiadb::PropertyMap,
    seq: u64,
}

/// One record's write prepared for a bulk chunk commit
/// ([`EmbeddedAletheiaSink::commit_prepared`]).
enum PreparedWrite {
    /// A node (or tombstone-node) creation.
    Node {
        /// Stable record ID, used to resolve deferred edge endpoints.
        record_id: String,
        /// `AletheiaDB` node label.
        label: &'static str,
        /// Full property map.
        properties: ::aletheiadb::PropertyMap,
    },
    /// An edge creation.
    Edge {
        /// `AletheiaDB` edge label.
        label: String,
        /// Full property map.
        properties: ::aletheiadb::PropertyMap,
        /// The `egregore_seq` stamped into the properties, kept for
        /// post-commit bookkeeping.
        seq: u64,
        /// Source endpoint.
        source: EndpointRef,
        /// Target endpoint.
        target: EndpointRef,
    },
    /// A tombstone (stored as a node with the tombstone label).
    Tombstone {
        /// Full property map.
        properties: ::aletheiadb::PropertyMap,
        /// The `egregore_seq` stamped into the properties.
        seq: u64,
    },
}

/// How a prepared edge's endpoint is resolved at chunk commit time.
enum EndpointRef {
    /// A physical node that already exists (resolved against the store's
    /// lookup index before the chunk commits).
    Known(::aletheiadb::NodeId),
    /// The stable record ID of a node created earlier in the same chunk;
    /// resolved from the transaction's own creations.
    Deferred(String),
}

/// The outcome of resolving one edge endpoint for a bulk chunk.
enum BulkEndpoint {
    /// The endpoint is settled: a stored physical node, or deferred to a
    /// node created earlier in the same chunk (provably the node the
    /// sequential path would pick — see `bulk_endpoint_ref`).
    Resolved(EndpointRef),
    /// The endpoint's resolution depends on a node write pending in this
    /// chunk, so no classification made now can be trusted: the edge must
    /// go through the exact per-record path at its stream position, after
    /// the pending writes commit.
    PerRecord,
    /// Resolution failed and no in-chunk write can change that: this is
    /// the record's failure, identical to the per-record path's.
    Failed(AdapterError),
}

/// The outcome of one bulk chunk pass.
enum ChunkPass {
    /// Every record in the chunk has a result.
    Done(Vec<AdapterResult<WriteOutcome>>),
    /// The record at this slot must be written per-record (its endpoint
    /// resolution is order-sensitive); the partial pass committed
    /// nothing, and the caller re-drives the surrounding records.
    SplitAt(usize),
}

/// One record's classification outcome inside a bulk chunk, before the
/// chunk commits.
enum BulkChunkItem {
    /// The sink already holds byte-identical state; nothing to write.
    Unchanged,
    /// A prepared write, taken out when the chunk's ops are assembled.
    Write(Option<PreparedWrite>),
    /// Classification failed; this is the record's result.
    Failed(AdapterError),
}

/// A physical write created by a bulk chunk commit, handed back for
/// post-commit bookkeeping.
enum CreatedWrite {
    /// A created node.
    Node(::aletheiadb::NodeId),
    /// A created edge with its resolved endpoints and `egregore_seq`.
    Edge {
        /// Physical edge ID.
        edge_id: ::aletheiadb::EdgeId,
        /// Resolved source node.
        source: ::aletheiadb::NodeId,
        /// Resolved target node.
        target: ::aletheiadb::NodeId,
        /// The `egregore_seq` stamped at prepare time.
        seq: u64,
    },
    /// A created tombstone node with its `egregore_seq`.
    Tombstone {
        /// Physical node ID.
        node_id: ::aletheiadb::NodeId,
        /// The `egregore_seq` stamped at prepare time.
        seq: u64,
    },
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct TemporalReadKey {
    valid_time: DateTime<Utc>,
    observed_at: DateTime<Utc>,
    git_commit: String,
}

#[derive(Debug, Clone)]
struct ReadBackCandidate<Id> {
    storage_id: Id,
    temporal_key: Option<TemporalReadKey>,
}

#[cfg(test)]
thread_local! {
    /// Read snapshots this thread opened ([`EmbeddedAletheiaSink::open_read_snapshot`]).
    /// Each one is a full store copy plus an engine open, so tests use it as
    /// the per-answer store round-trip counter.
    static READ_SNAPSHOT_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Number of read snapshots the current thread has opened (test-only).
#[cfg(test)]
pub fn read_snapshot_opens_for_test() -> usize {
    READ_SNAPSHOT_OPENS.with(std::cell::Cell::get)
}

/// A read-only [`EmbeddedAletheiaSink`] over a private copy of a store,
/// from [`EmbeddedAletheiaSink::open_read_snapshot`]. Dereferences to the
/// sink; dropping it closes the sink, then removes the copy.
pub struct StoreReadSnapshot {
    // Field order is drop order: the sink must close (and finish any
    // background persistence) before its directory is removed.
    sink: EmbeddedAletheiaSink,
    _copy: super::read_copy::ReadCopyDir,
}

impl std::ops::Deref for StoreReadSnapshot {
    type Target = EmbeddedAletheiaSink;

    fn deref(&self) -> &Self::Target {
        &self.sink
    }
}

/// What closing a sink does to the index files of the store under it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexesOnClose {
    /// Persist every index, so the next open replays less of the WAL.
    Persist,
    /// Leave them alone: the directory is a copy nobody opens again.
    Leave,
}

/// Copies the store at `data_dir` into a private temporary directory, holding
/// the write lease for the duration when it is free. Returns the temporary
/// directory guard and the copied store root.
fn copy_store_for_read(data_dir: &Path) -> AdapterResult<(super::read_copy::ReadCopyDir, PathBuf)> {
    let rejected = |message: String| AdapterError::Rejected {
        record_id: "embedded-store".to_owned(),
        message,
    };
    let copy = super::read_copy::ReadCopyDir::claim(data_dir)
        .map_err(|e| rejected(format!("failed to create a temporary store copy: {e}")))?;
    let root = copy.path().join("store");
    if !data_dir.exists() {
        // A store that does not exist yet reads as an empty one, as a direct
        // open would, without creating the operator's directory as a side
        // effect of a read.
        return Ok((copy, root));
    }
    if !data_dir.is_dir() {
        return Err(rejected(format!(
            "embedded store {} is not a directory",
            data_dir.display()
        )));
    }
    // Best effort: a held lease (a live writer) or an I/O failure taking it
    // (read-only media) still proceeds, because the live directory is never
    // opened either way.
    let _lease = crate::daemon::StoreLease::try_acquire(data_dir)
        .ok()
        .flatten();
    super::read_copy::copy_store_tree(data_dir, &root).map_err(|e| {
        rejected(format!(
            "failed to copy store {} for a read-only open: {e}",
            data_dir.display()
        ))
    })?;
    Ok((copy, root))
}

/// Takes the records of a store in the order of
/// [`EmbeddedAletheiaSink::read_all_records_physical`].
trait PhysicalRead {
    /// Told once how many records come decoded, about.
    fn expect(&mut self, records: usize);
    /// The next record.
    fn record(&mut self, record: GraphRecord);
    /// The next records are those of `slots`, which come in no order.
    fn history(&mut self, slots: Vec<versions::HistorySlot>) -> AdapterResult<()>;
}

/// Decodes every record.
struct DecodedRead<'s> {
    sink: &'s EmbeddedAletheiaSink,
    /// Whether to leave a record of an unknown schema version out.
    served: bool,
    records: Vec<GraphRecord>,
}

impl PhysicalRead for DecodedRead<'_> {
    fn expect(&mut self, records: usize) {
        self.records.reserve_exact(records);
    }

    fn record(&mut self, record: GraphRecord) {
        self.records.push(record);
    }

    fn history(&mut self, slots: Vec<versions::HistorySlot>) -> AdapterResult<()> {
        let mut refused = None;
        let records = self.sink.read_slots(slots, &mut |unknown| {
            refused.get_or_insert(unknown);
        })?;
        if let Some(unknown) = refused.filter(|_| !self.served) {
            return Err(read_back_error(&unknown.id, unknown.version.to_string()));
        }
        self.records.extend(records);
        Ok(())
    }
}

impl EmbeddedAletheiaSink {
    /// Opens an embedded `AletheiaDB` store rooted at `data_dir` and acquires
    /// the Egregore store lease.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Contended`] when another live writer (embedded
    /// peer or daemon) holds the write lease, or [`AdapterError::Rejected`]
    /// when stale daemon metadata requires repair (run `eg repair run
    /// --confirm`) or `AletheiaDB` cannot open the requested data dir.
    pub fn open(data_dir: impl AsRef<Path>) -> AdapterResult<Self> {
        let data_dir = data_dir.as_ref();
        // AC 8: block embedded opens when stale non-stopped daemon metadata exists.
        // The operator must run `eg repair run --confirm` first to prove exclusive
        // ownership and clean up the stale runtime state.
        if let Some(msg) = crate::repair::embedded_open_repair_gate(data_dir) {
            return Err(AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: msg,
            });
        }
        let lease = acquire_write_lease(data_dir)?;
        Self::open_inner(data_dir, Some(lease))
    }

    /// Opens a store WITHOUT the write lease, IN PLACE.
    ///
    /// `AletheiaDB` has no read-only open: opening replays the WAL and its
    /// background persistence rewrites the index files under `data_dir`. So
    /// this is only sound over a store whose lease the caller already holds. A
    /// private copy opens with [`Self::open_private_copy`]. Every read of an
    /// operator's store goes through [`Self::open_read_snapshot`] instead: opening the live directory while a writer (an ingest, a
    /// refresh, a running daemon) works in it let both persist the same files
    /// at once and left the store permanently unreadable.
    pub(crate) fn open_unleased(data_dir: impl AsRef<Path>) -> AdapterResult<Self> {
        let data_dir = data_dir.as_ref();
        Self::open_inner(data_dir, None)
    }

    /// Opens a throwaway private copy of a store, for reading only.
    ///
    /// Closing the sink leaves the copy's index files as they were copied.
    /// `AletheiaDB` would otherwise rewrite the whole index set on close, into
    /// a directory the caller is about to delete (issue #645).
    pub(crate) fn open_private_copy(copy_root: impl AsRef<Path>) -> AdapterResult<Self> {
        Self::open_inner_at(copy_root.as_ref(), None, None, IndexesOnClose::Leave)
    }

    /// Opens a read-only view of `data_dir` over a PRIVATE COPY of the store,
    /// so the read never writes into the operator's directory.
    ///
    /// The copy is taken while holding the write lease when it is free, so
    /// no writer can start halfway through it. When another writer holds the
    /// lease the copy is still taken (the live store is never opened, so it
    /// cannot be damaged), but it may catch that writer mid-write; such a
    /// read can fail or miss the in-flight records — route reads that must
    /// run alongside a writer through the daemon.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] when `data_dir` is not a directory,
    /// the copy fails, or the copied store cannot be opened.
    pub(crate) fn open_read_snapshot(
        data_dir: impl AsRef<Path>,
    ) -> AdapterResult<StoreReadSnapshot> {
        #[cfg(test)]
        READ_SNAPSHOT_OPENS.with(|opens| opens.set(opens.get() + 1));
        let (copy, root) = copy_store_for_read(data_dir.as_ref())?;
        let sink = Self::open_private_copy(&root)?;
        Ok(StoreReadSnapshot { sink, _copy: copy })
    }

    /// Opens an unleased, read-only view of the store AS OF commit time
    /// `as_of` (see the `read_as_of` field).
    ///
    /// Every lookup index this adapter keeps (record → node versions,
    /// tombstones, write sequences) is rebuilt from only the nodes and edges
    /// the store held at `as_of`, and every property read returns the value
    /// committed at or before `as_of`. So "latest version", "tombstoned", and
    /// "what does this row say" all mean what they meant to the store at that
    /// instant — the read side of the transaction-time axis.
    ///
    /// The view is the caller's responsibility to keep read-only: open it over
    /// a throwaway copy of the store when anything else (such as enabling the
    /// temporal vector index, which persists a config sidecar) could touch the
    /// directory. Closing it leaves the index files as they are, as
    /// [`Self::open_private_copy`] does.
    ///
    /// # Errors
    ///
    /// Same as [`Self::open_unleased`].
    pub(crate) fn open_unleased_as_of(
        data_dir: impl AsRef<Path>,
        as_of: DateTime<Utc>,
    ) -> AdapterResult<Self> {
        Self::open_inner_at(
            data_dir.as_ref(),
            None,
            Some(commit_clock_cutoff(as_of)),
            IndexesOnClose::Leave,
        )
    }

    /// The node as this view sees it: current state, or as of the pinned
    /// transaction time.
    fn view_node(&self, node_id: ::aletheiadb::NodeId) -> ::aletheiadb::Result<::aletheiadb::Node> {
        self.read_as_of.map_or_else(
            || self.db.get_node(node_id),
            |at| self.db.get_node_at_time(node_id, at, at),
        )
    }

    /// The edge as this view sees it (see [`Self::view_node`]).
    fn view_edge(&self, edge_id: ::aletheiadb::EdgeId) -> ::aletheiadb::Result<::aletheiadb::Edge> {
        self.read_as_of.map_or_else(
            || self.db.get_edge(edge_id),
            |at| self.db.get_edge_at_time(edge_id, at, at),
        )
    }

    /// Every node id visible to this view. Under a transaction-time pin a node
    /// committed after the pin is not part of the store yet.
    ///
    /// The nodes of the version layout are left out: they are no records of
    /// their own ([`Self::history_records`] reads them).
    fn view_node_ids(&self) -> Vec<::aletheiadb::NodeId> {
        let mut ids = self.stored_node_ids();
        ids.retain(|&id| !self.history.hides_node(id));
        ids
    }

    /// [`Self::view_node_ids`] with the nodes of the version layout.
    fn stored_node_ids(&self) -> Vec<::aletheiadb::NodeId> {
        let ids = self.db.get_all_node_ids();
        match self.read_as_of {
            Some(at) => ids
                .into_iter()
                .filter(|&id| self.db.get_node_at_time(id, at, at).is_ok())
                .collect(),
            None => ids,
        }
    }

    /// Drops edges this view cannot see (committed after the pin), and those
    /// of the version layout.
    fn visible_edges(&self, edges: Vec<::aletheiadb::EdgeId>) -> Vec<::aletheiadb::EdgeId> {
        let mut edges = self.stored_edges(edges);
        edges.retain(|&id| !self.history.hides_edge(id));
        edges
    }

    fn stored_edges(&self, edges: Vec<::aletheiadb::EdgeId>) -> Vec<::aletheiadb::EdgeId> {
        match self.read_as_of {
            Some(at) => edges
                .into_iter()
                .filter(|&id| self.db.get_edge_at_time(id, at, at).is_ok())
                .collect(),
            None => edges,
        }
    }

    fn view_outgoing_edges(&self, node_id: ::aletheiadb::NodeId) -> Vec<::aletheiadb::EdgeId> {
        self.visible_edges(self.db.get_outgoing_edges(node_id))
    }

    fn view_outgoing_edges_with_label(
        &self,
        node_id: ::aletheiadb::NodeId,
        label: &str,
    ) -> Vec<::aletheiadb::EdgeId> {
        self.visible_edges(self.db.get_outgoing_edges_with_label(node_id, label))
    }

    fn view_incoming_edges_with_label(
        &self,
        node_id: ::aletheiadb::NodeId,
        label: &str,
    ) -> Vec<::aletheiadb::EdgeId> {
        self.visible_edges(self.db.get_incoming_edges_with_label(node_id, label))
    }

    /// Enable encrypted-at-rest mode on an already-open store (issue #54).
    ///
    /// Flips the engine's durable encryption authority (`encryption.state`)
    /// via [`AletheiaDB::enable_encryption`](::aletheiadb::AletheiaDB::enable_encryption),
    /// then writes Egregore's storage-mode marker. The marker is written only
    /// *after* the authority flip, so the marker never leads the authority.
    /// Called exactly once per store, at creation, by `eg ingest --encrypted`.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] when the key source is a KMS/Vault
    /// variant Egregore does not offer, when the engine refuses the flip, or
    /// when the marker cannot be written.
    pub fn enable_store_encryption(
        &mut self,
        key_source: &::aletheiadb::encryption::KeyProviderConfig,
    ) -> AdapterResult<()> {
        // Issue #54: for fresh stores, `prepare_encrypted_ingest` already
        // wrote the authority file and marker before the first open, so the
        // engine enabled encryption from the start. Skip the migration path.
        if crate::encrypted_store::read_marker(&self.data_dir)
            .map_err(|error| error.to_adapter_error())?
            .is_some()
        {
            return Ok(());
        }
        let descriptor =
            crate::encrypted_store::KeySourceDescriptor::from_provider_config(key_source)
                .ok_or_else(|| AdapterError::Rejected {
                    record_id: "embedded-store".to_owned(),
                    message: "unsupported key source: Egregore supports key files and \
                              passphrase-wrapped key files only, not KMS/Vault sources"
                        .to_owned(),
                })?;
        self.db
            .enable_encryption(key_source.clone())
            .map_err(|error| AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: format!("failed to enable encryption on the store: {error}"),
            })?;
        let marker = crate::encrypted_store::StoreMarker::new(descriptor);
        crate::encrypted_store::write_marker(&self.data_dir, &marker)
            .map_err(|error| error.to_adapter_error())?;
        Ok(())
    }

    fn open_inner(data_dir: &Path, lease: Option<StoreLease>) -> AdapterResult<Self> {
        Self::open_inner_at(data_dir, lease, None, IndexesOnClose::Persist)
    }

    fn open_inner_at(
        data_dir: &Path,
        lease: Option<StoreLease>,
        read_as_of: Option<::aletheiadb::Timestamp>,
        indexes_on_close: IndexesOnClose,
    ) -> AdapterResult<Self> {
        let mut sink = Self::open_unindexed(data_dir, lease, read_as_of, indexes_on_close)?;
        sink.rebuild_lookup_indexes()?;
        Ok(sink)
    }

    /// Opens the store without reading its records into the lookup indexes,
    /// which fails on a record that does not decode. Only a scan of the
    /// physical records may use the result: every lookup answers "absent".
    fn open_unindexed(
        data_dir: &Path,
        lease: Option<StoreLease>,
        read_as_of: Option<::aletheiadb::Timestamp>,
        indexes_on_close: IndexesOnClose,
    ) -> AdapterResult<Self> {
        // Test-only: cap concurrent embedded stores (and serialise under disk
        // pressure) before spinning up the store's background flush thread.
        #[cfg(test)]
        let store_gate_permit = embedded_store_gate::acquire();
        let mut config = ::aletheiadb::config::durable_config_for_data_dir(data_dir);
        if is_fresh_data_dir(data_dir) {
            config.persistence.load_on_startup = false;
        }
        config.persistence.persist_on_shutdown = indexes_on_close == IndexesOnClose::Persist;
        // Issue #54: resolve the store's storage mode from the Egregore
        // marker cross-checked against the engine's durable encryption
        // authority, fail-closed. Absent marker = legacy plaintext; the
        // default workflow is unchanged.
        let resolved = crate::encrypted_store::resolve_encryption_config(data_dir)
            .map_err(|error| error.to_adapter_error())?;
        config.encryption = resolved.config;
        string_table::pin_string_ids(&config);
        let db = ::aletheiadb::AletheiaDB::with_unified_config(config).map_err(|error| {
            // Issue #54: the key material loaded (checked pre-open), so a
            // failed open under an encrypted marker means a wrong key.
            if let (crate::encrypted_store::StorageMode::Encrypted, Some(descriptor)) =
                (resolved.mode, &resolved.key_source)
            {
                return crate::encrypted_store::classify_encrypted_open_error(
                    data_dir,
                    descriptor,
                    &error.to_string(),
                )
                .to_adapter_error();
            }
            AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: classify_open_error(data_dir, &error.to_string()),
            }
        })?;
        Ok(Self {
            db,
            node_lookup: NodeLookupIndex::default(),
            tombstone_ids: BTreeMap::new(),
            record_handles: BTreeMap::new(),
            write_seq: 0,
            edge_ids_by_record: EdgeLookupIndex::default(),
            tombstone_node_seqs: BTreeMap::new(),
            legacy_edge_counts: BTreeMap::new(),
            bulk_enabled: true,
            bulk_batch_size: DEFAULT_BULK_BATCH_SIZE,
            data_dir: data_dir.to_path_buf(),
            saved_indexes: SavedIndexes::of(data_dir),
            _lease: lease,
            read_as_of,
            history: versions::HistoryVersions::default(),
            #[cfg(feature = "embeddings")]
            embedding_vectors: BTreeMap::new(),
            #[cfg(test)]
            _store_gate_permit: store_gate_permit,
            #[cfg(test)]
            per_record_fallback_writes: 0,
            #[cfg(test)]
            read_back_edge_reads: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Opens a store and pre-loads embedding vectors so they are stored in each
    /// node during ingest. Enables an HNSW vector index on the `"embedding"`
    /// property for semantic search when the store does not already have one.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be opened, the existing embedding
    /// index is incompatible, the store's persisted vector index exists but was
    /// skipped at load (issue #489), or the vector index fails to initialise.
    #[cfg(feature = "embeddings")]
    pub fn open_with_embeddings(
        data_dir: impl AsRef<std::path::Path>,
        vectors: EmbeddingVectorMap,
        dimensions: usize,
    ) -> AdapterResult<Self> {
        if dimensions == 0 {
            return Err(AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: "embedding vector dimensions must be greater than zero".to_owned(),
            });
        }
        let data_dir = data_dir.as_ref();
        // AC 8: block embedded opens when stale non-stopped daemon metadata exists,
        // including the `--embed` ingest path. The operator must run
        // `eg repair run --confirm` first to prove exclusive ownership.
        if let Some(msg) = crate::repair::embedded_open_repair_gate(data_dir) {
            return Err(AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: msg,
            });
        }
        let lease = acquire_write_lease(data_dir)?;
        let mut sink = Self::open_inner(data_dir, Some(lease))?;
        sink.embedding_vectors = vectors;
        let metric = ::aletheiadb::index::vector::DistanceMetric::Cosine;
        if let Some(existing) = sink
            .db
            .list_vector_indexes()
            .into_iter()
            .find(|index| index.property_name == EMBEDDING_INDEX_PROPERTY)
        {
            if existing.dimensions != dimensions {
                return Err(AdapterError::Rejected {
                    record_id: "embedded-store".to_owned(),
                    message: format!(
                        "existing embedding vector index has {} dimensions but ingest generated {}",
                        existing.dimensions, dimensions
                    ),
                });
            }
            if existing.distance_metric != metric {
                return Err(AdapterError::Rejected {
                    record_id: "embedded-store".to_owned(),
                    message: format!(
                        "existing embedding vector index uses {:?} but ingest requires {:?}",
                        existing.distance_metric, metric
                    ),
                });
            }
        } else {
            // The store holds persisted index files the engine skipped at load
            // (issue #489). Enabling the index here would register an EMPTY one
            // whose next persistence cycle OVERWRITES those files, permanently
            // destroying vectors that upstream's `rebuild_vector_index` could
            // otherwise have recovered — upstream documents this exact footgun.
            // So refuse before enabling anything: nothing is registered, so
            // nothing is persisted, and the damaged store stays repairable.
            if let crate::embeddings::VectorIndexState::Unreadable { artifacts } =
                probe_persisted_vector_index(data_dir, EMBEDDING_INDEX_PROPERTY)
            {
                return Err(AdapterError::Rejected {
                    record_id: "embedded-store".to_owned(),
                    message: format!(
                        "semantic_index_unreadable: this store's persisted `{EMBEDDING_INDEX_PROPERTY}` vector index \
                         exists on disk ({}) but was skipped at load as corrupted or unreadable; \
                         refusing to embed into it because enabling a fresh index over those files \
                         would overwrite them and permanently lose the indexed vectors. {}",
                        if artifacts.is_empty() {
                            "its index directory is present but holds none of the expected files"
                                .to_owned()
                        } else {
                            format!("persisted index files: {}", artifacts.join(", "))
                        },
                        crate::embeddings::SEMANTIC_INDEX_UNREADABLE_REMEDY
                    ),
                });
            }
            let hnsw = ::aletheiadb::index::vector::hnsw::HnswConfig {
                dimensions,
                metric,
                ..Default::default()
            };
            sink.db
                .enable_vector_index(EMBEDDING_INDEX_PROPERTY, hnsw)
                .map_err(|error| AdapterError::Rejected {
                    record_id: "embedded-store".to_owned(),
                    message: error.to_string(),
                })?;
        }
        Ok(sink)
    }

    /// Returns what the store's `"embedding"` vector index actually IS: loaded,
    /// present-on-disk-but-unreadable, or absent (issue #489).
    ///
    /// `AletheiaDB` 0.2.0 loads per-property vector indexes with error
    /// isolation — a corrupted or unreadable index is SKIPPED with a warning
    /// rather than aborting the load — and a skipped index is simply missing
    /// from `list_vector_indexes()`. So the engine handle alone cannot tell
    /// "never `--embed`ed" from "embedded, and the index is damaged"; the
    /// on-disk probe below supplies the missing bit. The upstream skip warning
    /// goes to the process's stderr as plain text, not through an installable
    /// observability seam, so it is not capturable here.
    ///
    /// This REPLACED a bare `embedding_index_dimensions() -> Option<usize>`
    /// accessor. The `Option` was the bug's shape: every caller had to invent a
    /// meaning for `None`, and all of them chose "never embedded". Callers that
    /// only need "can I search this?" use
    /// [`crate::embeddings::VectorIndexState::dimensions`]; callers that report
    /// to an operator must match the state.
    #[cfg(feature = "embeddings")]
    #[must_use]
    pub fn embedding_index_state(&self) -> crate::embeddings::VectorIndexState {
        use crate::embeddings::VectorIndexState;

        if let Some(index) = self
            .db
            .list_vector_indexes()
            .into_iter()
            .find(|index| index.property_name == EMBEDDING_INDEX_PROPERTY)
        {
            return VectorIndexState::Loaded {
                dimensions: index.dimensions,
            };
        }
        probe_persisted_vector_index(&self.data_dir, EMBEDDING_INDEX_PROPERTY)
    }

    /// The directory this store was opened from.
    ///
    /// The daemon's transaction-time semantic search copies the store it
    /// serves from here (while holding its read lock) into a throwaway
    /// directory, because enabling the temporal vector index persists a
    /// sidecar that must never land in the operator's store.
    #[cfg(feature = "embeddings")]
    #[must_use]
    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Enables `AletheiaDB`'s temporal vector index over the `embedding`
    /// property and rebuilds it from the store's history.
    ///
    /// `AletheiaDB` 0.3.0 (upstream ADR-0063) made this possible: the enable
    /// replays the property's vector timeline out of historical storage and
    /// cuts one snapshot per commit that changed a vector, so an as-of search
    /// covers data written long before this call. Before 0.3.0 the index was
    /// in-memory only and started EMPTY at every open, so it could never answer
    /// for the past of an existing store.
    ///
    /// Egregore enables it on demand, per query, and never on the write path:
    /// an enabled index is recorded in a persisted sidecar and rebuilt at EVERY
    /// later open, which would tax every unrelated command. Callers therefore
    /// call this only on a throwaway copy of the store (the sidecar lands in the
    /// copy and is discarded with it). The snapshots are built from commit
    /// timestamps in history order, so the same store yields the same
    /// snapshots on every run.
    ///
    /// Uses upstream's defaults (snapshot retention `KeepAll`, the newest
    /// `DEFAULT_MAX_SNAPSHOTS` vector-changing commits) and the store's
    /// existing HNSW configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the store has no loaded `embedding` vector index
    /// (the caller must gate that first — enabling over a skipped index would
    /// create an empty one) or the rebuild fails.
    #[cfg(feature = "embeddings")]
    pub(crate) fn enable_temporal_embedding_index(&self) -> AdapterResult<TemporalIndexReport> {
        if !matches!(
            self.embedding_index_state(),
            crate::embeddings::VectorIndexState::Loaded { .. }
        ) {
            return Err(AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: "the temporal vector index needs a loaded `embedding` vector index"
                    .to_owned(),
            });
        }
        self.db
            .enable_temporal_vector_index(
                EMBEDDING_INDEX_PROPERTY,
                ::aletheiadb::index::vector::TemporalVectorConfig::default_temporal_only(),
            )
            .map_err(|error| AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: format!("failed to rebuild the temporal vector index: {error}"),
            })?;
        Ok(TemporalIndexReport {
            snapshots: self
                .db
                .temporal_vector_snapshot_count(EMBEDDING_INDEX_PROPERTY)
                .unwrap_or_default(),
        })
    }

    /// Whether any node visible to this view carries an `embedding` vector.
    ///
    /// On a transaction-time view this answers "did the store hold embedded
    /// nodes at the pin?" from the bi-temporal node versions themselves —
    /// independent of the temporal vector index — so an empty as-of search can
    /// be classified: no embedded nodes then (an honest empty answer) versus
    /// embedded nodes the temporal index could not reach (a coverage gap that
    /// must never be reported as "nothing matched").
    #[cfg(feature = "embeddings")]
    pub(crate) fn view_has_embedded_nodes(&self) -> bool {
        self.view_node_ids().into_iter().any(|node_id| {
            self.view_node(node_id).is_ok_and(|node| {
                node.get_property(EMBEDDING_INDEX_PROPERTY)
                    .and_then(::aletheiadb::PropertyValue::as_vector)
                    .is_some_and(|vector| !vector.is_empty())
            })
        })
    }

    /// Searches for nodes whose stored embedding is most similar to `query_vector`.
    ///
    /// Returns up to `limit` results in the canonical total order
    /// ([`compare_semantic_matches`]: score descending, then record ID
    /// ascending). The order is imposed on the full filtered candidate pool
    /// BEFORE the `limit` truncation, so both the row sequence and the set of
    /// rows kept at the truncation boundary are stable across runs against an
    /// unchanged store (issue #199).
    ///
    /// # Errors
    ///
    /// Returns an error if no vector index exists or the search fails.
    #[cfg(feature = "embeddings")]
    pub fn semantic_search(
        &self,
        query_vector: &[f32],
        limit: usize,
    ) -> AdapterResult<Vec<SemanticMatch>> {
        self.semantic_search_inner(query_vector, limit)
            .map(|outcome| outcome.matches)
    }

    /// [`Self::semantic_search`] that also reports whether the vector index
    /// returned ANY raw hit before Egregore's liveness/version filters.
    ///
    /// On a transaction-time view (see [`Self::open_unleased_as_of`]) the
    /// ranking comes from `AletheiaDB`'s temporal vector index as of the pin
    /// (`SimilarityQuery::at_time`), so [`Self::enable_temporal_embedding_index`]
    /// must have been called first. `raw_hits == false` on such a view is the
    /// signal that the index held no vectors at the pin — which a caller must
    /// tell apart from "the store held no embedded nodes then" via
    /// [`Self::view_has_embedded_nodes`].
    ///
    /// # Errors
    ///
    /// Returns an error if no (temporal) vector index exists or the search fails.
    #[cfg(feature = "embeddings")]
    pub(crate) fn semantic_search_inner(
        &self,
        query_vector: &[f32],
        limit: usize,
    ) -> AdapterResult<SemanticSearchOutcome> {
        let mut outcome = SemanticSearchOutcome::default();
        if limit == 0 {
            return Ok(outcome);
        }
        let candidate_limits = semantic_candidate_fetch_limits(limit, self.view_node_ids().len());
        if candidate_limits.is_empty() {
            return Ok(outcome);
        }
        let active_tombstoned = self.active_deleted_ids()?;

        let mut results = Vec::with_capacity(limit);
        for raw_limit in candidate_limits {
            // `similarity_search` is AletheiaDB's unified vector-search entry
            // point; an embedding-sourced query with no label/time filter
            // dispatches to exactly the `find_similar_by_embedding` path this
            // call used before the 0.2.0 upgrade, so ranking and scores are
            // unchanged. A transaction-time view adds `at_time`, which routes
            // the same query to the temporal vector index's snapshot at the pin.
            let mut query =
                ::aletheiadb::SimilarityQuery::from_embedding(query_vector).k(raw_limit);
            if let Some(at) = self.read_as_of {
                query = query.at_time(at);
            }
            let raw = self
                .db
                .similarity_search(query)
                .map_err(|error| AdapterError::ReadBack {
                    record_id: "semantic-search".to_owned(),
                    message: error.to_string(),
                })?;
            let raw_len = raw.len();
            outcome.raw_hits |= raw_len > 0;
            // Collect the WHOLE filtered pool for this fetch window: truncating
            // to `limit` in raw HNSW order would bake the engine's tie-order
            // instability into the result SET at the boundary (issue #199).
            // The deterministic dedupe below keeps, per record ID, the row
            // that sorts first canonically (highest score) rather than
            // whichever raw hit the index happened to surface first.
            let mut pool = Vec::new();
            for (node_id, score) in raw {
                let Ok(node) = self.view_node(node_id) else {
                    continue;
                };
                let Some(record_id) = node
                    .get_property("codegraph_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if active_tombstoned.contains(record_id.as_str()) {
                    continue;
                }
                if node
                    .get_property("superseded_by")
                    .and_then(|v| v.as_str())
                    .is_some_and(|superseded_by| !superseded_by.is_empty())
                {
                    continue;
                }
                // The HNSW vector index is keyed by the physical node version
                // that carried the vector (the tree batch's non-temporal
                // versions). History ingest appends temporal versions that
                // supersede in `latest_node`, which would orphan every vector
                // and break semantic search after `eg init` (issue #229).
                // Accept the hit when it is the latest version OR the
                // non-temporal (working-tree) version of the record.
                let is_current = self.node_lookup.latest_node(&record_id) == Some(node_id)
                    || self.node_lookup.non_temporal_node(&record_id) == Some(node_id);
                if !is_current {
                    continue;
                }
                let kind = node
                    .get_property("kind")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let name = node
                    .get_property("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let repo_relative_path = node
                    .get_property("repo_relative_path")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let span = span_from_properties(|key| node.get_property(key));
                pool.push(SemanticMatch {
                    record_id,
                    kind,
                    name,
                    repo_relative_path,
                    score,
                    span,
                });
            }
            // Canonical total order BEFORE truncation (issue #199): equal-score
            // HNSW hits arrive in an unstable raw order, so the rows kept at
            // the `limit` boundary — and their sequence — are decided here by
            // (score desc, record ID asc), never by index traversal order.
            pool.sort_by(compare_semantic_matches);
            // Deterministic dedupe: one row per record ID. The same record can
            // surface via two node versions (latest + non-temporal, issue
            // #229); after the canonical sort those rows are adjacent and the
            // first is the highest-scored, so keeping it is deterministic.
            let mut seen_record_ids = BTreeSet::new();
            pool.retain(|m| seen_record_ids.insert(m.record_id.clone()));
            pool.truncate(limit);
            results = pool;
            if results.len() == limit || raw_len < raw_limit {
                break;
            }
        }
        outcome.matches = results;
        Ok(outcome)
    }

    /// Persists embedded indexes so a subsequent process can reopen without
    /// replaying from scratch.
    ///
    /// # Errors
    ///
    /// Returns an error when `AletheiaDB` cannot persist its index manifest.
    pub fn persist_indexes(&self) -> AdapterResult<()> {
        self.db
            .persist_indexes()
            .map_err(|error| store_error("embedded-store", error.to_string()))?;
        self.saved_indexes.note(self.write_seq);
        Ok(())
    }

    /// Whether enough was written since the last [`Self::persist_indexes`]
    /// that another is worth its time. The write-ahead log keeps every write
    /// either way.
    #[must_use]
    pub fn owes_an_index_persist(&self) -> bool {
        self.saved_indexes.are_due(self.write_seq)
    }

    /// Configures the bulk (batched-transaction) write path that serves
    /// [`GraphSink::write_and_verify_records`] for this sink.
    ///
    /// Enabled by default with [`DEFAULT_BULK_BATCH_SIZE`]. `enabled =
    /// false` restores the historical one-transaction-per-record behavior
    /// (`eg ingest --no-bulk`); `batch_size` is clamped to at least 1, where
    /// 1 degenerates to per-record commits through the bulk machinery. The
    /// per-record result contract is identical either way.
    pub fn set_bulk_writes(&mut self, enabled: bool, batch_size: usize) {
        self.bulk_enabled = enabled;
        self.bulk_batch_size = batch_size.max(1);
    }

    /// Reads all records from the embedded store for query purposes.
    ///
    /// Returns the latest observation of each node (by `codegraph_id`), all
    /// tombstones, and all edges (deduplicated by `codegraph_id`). The result
    /// mirrors a JSONL graph slice and can be passed directly to the CLI query
    /// helpers: code nodes and edges each come back in write (`egregore_seq`)
    /// order, so a keep-last consumer picks the same version of an ID as it
    /// would over the append-ordered JSONL. A delta-encoded `scan-history`
    /// ingest is read back as every commit's full state
    /// ([`crate::history_delta::materialize_in_store_order`]), with the
    /// rebuilt copies in the order a `--graph` read of the same deltas gives.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded store cannot read a node or edge.
    pub fn read_all_records(&self) -> AdapterResult<Vec<GraphRecord>> {
        Ok(Self::current_state_from_physical(
            self.read_all_records_physical()?,
        ))
    }

    /// [`Self::read_all_records`]'s answer, rebuilt from the records
    /// [`Self::read_all_records_physical`] returned.
    ///
    /// A pure function of those records: it reads nothing from the store, so
    /// a caller that shares the sink behind a lock can release the lock after
    /// the physical read and rebuild without it. Over a `scan-history` ingest
    /// this rebuild of every commit's full state is most of the read.
    #[must_use]
    pub fn current_state_from_physical(physical: Vec<GraphRecord>) -> Vec<GraphRecord> {
        crate::history_delta::materialize_in_store_order(physical)
    }

    /// [`Self::read_all_records`] with delta-encoded history rebuilt under
    /// `view` ([`crate::history_delta::HistoryView::Head`]: the state at each
    /// chain tip plus the last version of every retired ID, ADR 0015).
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded store cannot read a node or edge.
    pub fn read_all_records_with_view(
        &self,
        view: &crate::history_delta::HistoryView,
    ) -> AdapterResult<Vec<GraphRecord>> {
        // Versioned history is read by plan: only what the view shows.
        if let Some(planned) = self.plan_read(view)?.and_then(PlannedRead::plan) {
            return planned.read();
        }
        Ok(crate::history_delta::materialize_in_store_order_with(
            self.read_all_records_physical()?,
            view,
        ))
    }

    /// [`Self::read_all_records`] without rebuilding delta-encoded history:
    /// one record per stored commit observation, as ingested.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded store cannot read a node or edge.
    pub fn read_all_records_physical(&self) -> AdapterResult<Vec<GraphRecord>> {
        self.read_physical(None, false)
    }

    /// [`Self::read_all_records_physical`], or only its nodes and edges with a
    /// selected ID, in the same order. Every tombstone is read either way.
    ///
    /// `served` reads what a client may see, as
    /// [`Self::visit_current_records`] does: no commit observation of a record
    /// of a repository that `eg forget-repo` evicted, and no record of a
    /// schema version that this build does not know.
    fn read_physical(
        &self,
        only: Option<&neighborhood::Selection>,
        served: bool,
    ) -> AdapterResult<Vec<GraphRecord>> {
        let mut read = DecodedRead {
            sink: self,
            served,
            records: Vec::new(),
        };
        self.walk_physical(only, served, |_| true, &mut read)?;
        Ok(read.records)
    }

    /// Hands the records of [`Self::read_physical`] to `read`, in its order.
    /// Those of versioned history come undecoded, as
    /// [`Self::history_slots`] gives them for `changed_in`.
    #[allow(clippy::too_many_lines)]
    fn walk_physical(
        &self,
        only: Option<&neighborhood::Selection>,
        served: bool,
        changed_in: impl Fn(crate::history_lines::CommitNo) -> bool,
        read: &mut impl PhysicalRead,
    ) -> AdapterResult<()> {
        let evicted = if served {
            self.active_eviction_tombstoned_ids()?
        } else {
            BTreeSet::new()
        };
        let left_out = |id: &str, node: ::aletheiadb::NodeId| -> AdapterResult<bool> {
            Ok(served && !self.is_known_node(id, node)?)
        };
        let wanted_node = |id: &str| only.is_none_or(|only| only.nodes.contains(id));
        // active_deleted_ids uses egregore_seq to correctly detect whether a tombstone has
        // been superseded by a later node or edge write (seq comparison beats a simple count).
        let active_tombstoned = self.active_deleted_ids()?;

        // Determine which tombstone *records* are stale so they are not re-emitted.
        // Each tombstone is judged by itself: an ID deleted, restored and deleted again
        // has a superseded tombstone beside the active one, and a deleted row must cite
        // the active one (issue #713).
        let mut stale_tombstone_record_ids = std::collections::BTreeSet::new();
        for tombstone_record_id in self.tombstone_ids.keys() {
            if self.stored_tombstone_is_stale(tombstone_record_id)? {
                stale_tombstone_record_ids.insert(tombstone_record_id.as_str());
            }
        }

        let mut emitted_project_node_ids = BTreeSet::new();

        // Project records are mutable and append-with-same-entity-id. Include every
        // physical project node so status/body mutations remain visible through
        // transaction-time queries once that selector is wired up.
        let project_candidates = only.map_or_else(
            || self.view_node_ids(),
            |only| {
                let mut nodes: Vec<_> = only
                    .nodes
                    .iter()
                    .filter(|id| id.starts_with("project:v1:"))
                    .flat_map(|id| self.node_lookup.nodes_of(id))
                    .collect();
                nodes.sort_unstable();
                nodes
            },
        );
        for node_id in project_candidates {
            let node = self
                .view_node(node_id)
                .map_err(|error| read_back_error("read_all_records", error.to_string()))?;
            let Some(record_id) = optional_str_property(
                "read_all_records",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )?
            else {
                continue;
            };
            if !record_id.starts_with("project:v1:")
                || active_tombstoned.contains(record_id.as_str())
                || optional_str_property(
                    "read_all_records",
                    "record_type",
                    node.get_property("record_type"),
                )?
                .as_deref()
                    != Some("node")
                || left_out(&record_id, node_id)?
            {
                continue;
            }
            emitted_project_node_ids.insert(node_id);
            read.record(self.read_node_record(&record_id, node_id)?);
        }

        // Code nodes, temporal and non-temporal together, in WRITE order
        // (issue #558 follow-up). A keep-last consumer (the HEAD-anchored
        // view, `query symbol`) decides which version of a stable ID speaks
        // for it by input order, exactly as over the append-ordered JSONL
        // graph. Emitting every temporal observation before every
        // non-temporal node made an unstamped `eg scan` ingested BEFORE a
        // `scan-history` replay win over the later HEAD observation.
        let mut code_nodes: Vec<(u64, ::aletheiadb::NodeId, &str)> = Vec::new();
        // Temporal observations: include ALL commit snapshots even for tombstoned records so
        // that `--at <commit>` queries can resolve past state after a deletion.
        for (record_id, node_id) in self.node_lookup.commit_nodes() {
            if !wanted_node(record_id)
                || emitted_project_node_ids.contains(&node_id)
                || evicted.contains(record_id)
                || left_out(record_id, node_id)?
            {
                continue;
            }
            let seq = self.node_write_seq("read_all_records", node_id)?;
            code_nodes.push((seq, node_id, record_id));
        }

        // Non-temporal (current-state) nodes: skip records that have been tombstoned.
        for (record_id, node_id) in self.node_lookup.non_temporal_nodes() {
            if !wanted_node(record_id) || active_tombstoned.contains(record_id) {
                continue;
            }
            if emitted_project_node_ids.contains(&node_id) || left_out(record_id, node_id)? {
                continue;
            }
            let seq = self.node_write_seq("read_all_records", node_id)?;
            code_nodes.push((seq, node_id, record_id));
        }
        // Ascending write sequence. Legacy nodes predating it read as 0 and
        // order among themselves by storage id, which the store assigns in
        // write order, so the tie-break is deterministic and still a write
        // order.
        code_nodes.sort_by_key(|&(seq, node_id, _)| (seq, node_id));
        let edges = self.latest_edge_versions(&active_tombstoned, only)?;
        // Records are large, so a vector that doubles as it grows holds
        // hundreds of megabytes that it does not need.
        read.expect(code_nodes.len() + self.tombstone_ids.len() + edges.len());
        let mut history_edges = Vec::new();
        let mut batches = self
            .history_slots(only, &evicted, changed_in)
            .into_iter()
            .peekable();
        for (seq, node_id, record_id) in code_nodes {
            while let Some(batch) = batches.next_if(|batch| batch.batch <= seq) {
                read.history(batch.nodes)?;
                history_edges.push((batch.batch, batch.edges));
            }
            read.record(self.read_node_record(record_id, node_id)?);
        }

        for batch in batches {
            read.history(batch.nodes)?;
            history_edges.push((batch.batch, batch.edges));
        }

        // Tombstones: skip stale ones so the CLI deleted_id filter doesn't re-suppress restored records.
        for (record_id, &node_id) in &self.tombstone_ids {
            if stale_tombstone_record_ids.contains(record_id.as_str())
                || left_out(record_id, node_id)?
            {
                continue;
            }
            read.record(self.read_tombstone_record(record_id, node_id)?);
        }

        // An edge written after an ingest of versioned history comes after
        // the edges of that history, as the nodes do.
        let mut history_edges = history_edges.into_iter().peekable();
        for (seq, codegraph_id, edge_id) in self.edges_in_write_order(edges) {
            while let Some((_, batch)) = history_edges.next_if(|&(batch, _)| batch <= seq) {
                read.history(batch)?;
            }
            if served && !self.is_known_edge(&codegraph_id, edge_id)? {
                continue;
            }
            read.record(self.read_edge_record(&codegraph_id, edge_id)?);
        }
        history_edges.try_for_each(|(_, batch)| read.history(batch))
    }

    /// Every node of this view with its write sequence, and in that order when
    /// the store has versioned history (see [`Self::edges_in_write_order`]).
    fn nodes_in_write_order(&self) -> AdapterResult<Vec<(u64, ::aletheiadb::NodeId)>> {
        let ids = self.view_node_ids();
        if !self.has_versioned_history() {
            return Ok(ids.into_iter().map(|id| (0, id)).collect());
        }
        let mut nodes = ids
            .into_iter()
            .map(|id| Ok((self.node_write_seq("inspect_current_records", id)?, id)))
            .collect::<AdapterResult<Vec<_>>>()?;
        nodes.sort_unstable();
        Ok(nodes)
    }

    /// Adds every stored edge of a schema version this build does not know.
    fn tally_unknown_edges(
        &self,
        unknown_schema_versions: &mut Vec<crate::schema_version::UnknownSchemaVersion>,
    ) -> AdapterResult<()> {
        for node_id in self.view_node_ids() {
            for edge_id in self.view_outgoing_edges(node_id) {
                let edge = self.view_edge(edge_id).map_err(|error| {
                    read_back_error("inspect_current_records", error.to_string())
                })?;
                let Some(codegraph_id) = optional_str_property(
                    "inspect_current_records",
                    "codegraph_id",
                    edge.get_property("codegraph_id"),
                )?
                else {
                    continue;
                };
                let version = Self::edge_record_version_from_properties(&edge, &codegraph_id)?;
                if !crate::schema_version::is_known_record_version(&version) {
                    unknown_schema_versions
                        .push(crate::schema_version::UnknownSchemaVersion::new(version));
                }
            }
        }
        Ok(())
    }

    /// The edges of a store with versioned history by their write sequence,
    /// so that a reader can put the edges of that history between them. A
    /// store without one keeps their order.
    fn edges_in_write_order(
        &self,
        edges: impl IntoIterator<Item = (String, ::aletheiadb::EdgeId)>,
    ) -> Vec<(u64, String, ::aletheiadb::EdgeId)> {
        let mut edges: Vec<_> = edges
            .into_iter()
            .map(|(id, edge)| {
                let seq = self.edge_ids_by_record.seqs(&id).any().unwrap_or(0);
                (seq, id, edge)
            })
            .collect();
        if self.has_versioned_history() {
            edges.sort_by_key(|&(seq, ..)| seq);
        }
        edges
    }

    /// Whether this build knows the schema version of a stored node.
    fn is_known_node(&self, record_id: &str, node: ::aletheiadb::NodeId) -> AdapterResult<bool> {
        let node = self
            .view_node(node)
            .map_err(|error| read_back_error(record_id, error.to_string()))?;
        let record_type =
            optional_str_property(record_id, "record_type", node.get_property("record_type"))?;
        Self::node_record_version_from_properties(&node, record_id, record_type.as_deref())
            .map(|version| crate::schema_version::is_known_record_version(&version))
    }

    /// Whether this build knows the schema version of a stored edge.
    fn is_known_edge(&self, record_id: &str, edge: ::aletheiadb::EdgeId) -> AdapterResult<bool> {
        let edge = self
            .view_edge(edge)
            .map_err(|error| read_back_error(record_id, error.to_string()))?;
        Self::edge_record_version_from_properties(&edge, record_id)
            .map(|version| crate::schema_version::is_known_record_version(&version))
    }

    /// Reads the last current-state version of every code-graph node an
    /// active tombstone retired — the nodes [`Self::read_all_records`] drops.
    ///
    /// A working-tree deletion (`eg refresh` retiring a deleted file's
    /// symbols) leaves no history snapshot on a store built without
    /// `scan-history`, so without this read the deleted symbol is simply
    /// absent and cannot be searched for. Only `codegraph:` IDs are returned:
    /// agent records retracted with `eg forget` stay hidden, and so do
    /// records evicted with `eg forget-repo` (the caller filters those, since
    /// eviction is decided from the eviction events in the serving read).
    ///
    /// # Errors
    ///
    /// Returns an error when a physical node cannot be read.
    pub fn read_retired_code_nodes(&self) -> AdapterResult<Vec<GraphRecord>> {
        let active_tombstoned = self.active_deleted_ids()?;
        let mut records = Vec::new();
        for (record_id, node_id) in self.node_lookup.non_temporal_nodes() {
            if record_id.starts_with("codegraph:") && active_tombstoned.contains(record_id) {
                records.push(self.read_node_record(record_id, node_id)?);
            }
        }
        Ok(records)
    }

    /// Collapses physical edges to one `AletheiaDB` edge per `codegraph_id`,
    /// skipping tombstoned current-state edges and preserving first-encounter
    /// emit order.
    ///
    /// Edges are append-only: a re-ingest with changed properties (e.g. a
    /// resolution-only upgrade of a pre-existing CALLS edge, issue #152)
    /// appends a second physical edge with the same `codegraph_id` and a
    /// higher `egregore_seq`. Duplicates collapse to the LATEST write —
    /// highest `egregore_seq` wins; a seq-stamped edge beats a legacy edge
    /// without the property; ties (and legacy-vs-legacy) fall back to the
    /// higher `EdgeId`, which the store assigns in write order.
    ///
    /// A `scan-history` edge observed at several commits shares one
    /// `codegraph_id` across them, so the collapse is per `(codegraph_id,
    /// git_commit)`, mirroring the per-commit node candidates: every commit
    /// observation survives, as it does in the JSONL graph. Collapsing them to
    /// one write-ordered survivor made an edge that disappeared at one commit
    /// and came back later read as absent at HEAD over `--data-dir`.
    fn latest_edge_versions(
        &self,
        active_tombstoned: &BTreeSet<String>,
        only: Option<&neighborhood::Selection>,
    ) -> AdapterResult<Vec<(String, ::aletheiadb::EdgeId)>> {
        type EdgeKey = (String, Option<String>);
        let mut latest_edges: BTreeMap<EdgeKey, (Option<u64>, ::aletheiadb::EdgeId)> =
            BTreeMap::new();
        let mut edge_emit_order: Vec<EdgeKey> = Vec::new();
        // The winner of each key does not depend on the order of the visit.
        let candidates: Box<dyn Iterator<Item = ::aletheiadb::EdgeId> + '_> = match only {
            Some(only) => Box::new(
                only.edges
                    .iter()
                    .filter_map(|id| self.edge_ids_by_record.get(id))
                    .flatten()
                    .copied(),
            ),
            None => Box::new(
                self.view_node_ids()
                    .into_iter()
                    .flat_map(|node_id| self.view_outgoing_edges(node_id)),
            ),
        };
        for edge_id in candidates {
            let edge = self
                .view_edge(edge_id)
                .map_err(|error| read_back_error("latest_edge_versions", error.to_string()))?;
            let Some(codegraph_id) = optional_str_property(
                "latest_edge_versions",
                "codegraph_id",
                edge.get_property("codegraph_id"),
            )?
            else {
                continue;
            };
            let commit = optional_str_property(
                "latest_edge_versions",
                "git_commit",
                edge.get_property("git_commit"),
            )?;
            // A tombstone retires the current-state edge only. Its commit
            // observations stay, as the per-commit node snapshots do, so
            // the history of a symbol that `eg refresh` deleted still
            // links to its file and repository (`eg query lifeline`).
            if commit.is_none() && active_tombstoned.contains(codegraph_id.as_str()) {
                continue;
            }
            let seq = optional_str_property(
                "latest_edge_versions",
                "egregore_seq",
                edge.get_property("egregore_seq"),
            )?
            .and_then(|s| s.parse::<u64>().ok());
            let key = (codegraph_id, commit);
            match latest_edges.entry(key.clone()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert((seq, edge_id));
                    edge_emit_order.push(key);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let (current_seq, current_edge_id) = *entry.get();
                    let candidate_is_later = match (seq, current_seq) {
                        (Some(new), Some(current)) => {
                            new > current || (new == current && edge_id > current_edge_id)
                        }
                        (Some(_), None) => true,
                        (None, Some(_)) => false,
                        (None, None) => edge_id > current_edge_id,
                    };
                    if candidate_is_later {
                        *entry.get_mut() = (seq, edge_id);
                    }
                }
            }
        }
        // Emit in WRITE order (issue #558 follow-up), as the nodes are: a
        // keep-last consumer must see a later write of an edge ID after an
        // earlier one, as it does over the append-ordered JSONL graph.
        // Legacy edges without a sequence read as 0 and order among
        // themselves by the write-ordered `EdgeId`.
        let mut ordered: Vec<(u64, ::aletheiadb::EdgeId, String)> = edge_emit_order
            .into_iter()
            .map(|key| {
                let (seq, edge_id) = latest_edges[&key];
                (seq.unwrap_or(0), edge_id, key.0)
            })
            .collect();
        ordered.sort_by_key(|&(seq, edge_id, _)| (seq, edge_id));
        Ok(ordered
            .into_iter()
            .map(|(_, edge_id, codegraph_id)| (codegraph_id, edge_id))
            .collect())
    }

    /// The `egregore_seq` write sequence of a physical node; legacy nodes
    /// written before the sequence system read as 0.
    fn node_write_seq(&self, operation: &str, node_id: ::aletheiadb::NodeId) -> AdapterResult<u64> {
        let node = self
            .view_node(node_id)
            .map_err(|error| read_back_error(operation, error.to_string()))?;
        Ok(
            optional_str_property(operation, "egregore_seq", node.get_property("egregore_seq"))?
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0),
        )
    }

    /// Maps each actively tombstoned record's stable ID to its attribution
    /// parent: a tombstoned edge to its recorded source node, and a
    /// tombstoned containment-edge target to that same source.
    ///
    /// The current-state read ([`Self::read_all_records`]) suppresses
    /// tombstoned edge records entirely — and tombstoned non-temporal nodes
    /// with them — so a consumer holding only that record slice cannot
    /// resolve a tombstone's `deleted_id` to the repository owning it
    /// (issue #234 `--repo` scoping): a deleted *edge* ID needs the edge's
    /// source node, and a deleted *node* ID needs the containment topology
    /// (`CONTAINS`/`DEFINES`/`IMPORTS`) that was tombstoned along with it.
    /// This read-only sweep recovers both from the physical edges the
    /// append-only store still holds: every actively tombstoned edge maps to
    /// its recorded source node, and every tombstoned containment edge
    /// additionally maps its target node to that source, so a consumer can
    /// chase `deleted node → parent → … → repository`. Every physical
    /// version of a stable edge ID shares its endpoints (they participate in
    /// edge identity), so version collapse is unnecessary. Deterministic:
    /// `BTreeMap` ordering, property reads only, no writes.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record cannot be read.
    pub fn tombstoned_record_parents(&self) -> AdapterResult<BTreeMap<String, String>> {
        let active_tombstoned = self.active_deleted_ids()?;
        let mut parents = BTreeMap::new();
        for node_id in self.view_node_ids() {
            for edge_id in self.view_outgoing_edges(node_id) {
                let edge = self.view_edge(edge_id).map_err(|error| {
                    read_back_error("tombstoned_record_parents", error.to_string())
                })?;
                let Some(codegraph_id) = optional_str_property(
                    "tombstoned_record_parents",
                    "codegraph_id",
                    edge.get_property("codegraph_id"),
                )?
                else {
                    continue;
                };
                if !active_tombstoned.contains(codegraph_id.as_str()) {
                    continue;
                }
                let Some(source) = optional_str_property(
                    "tombstoned_record_parents",
                    "source_codegraph_id",
                    edge.get_property("source_codegraph_id"),
                )?
                else {
                    continue;
                };
                // The ownership topology mirrors `RepositoryIndex::build`'s
                // containment adjacency: a tombstoned containment edge is
                // exactly the link the current-state view withheld from the
                // index, so its target's attribution parent is its source.
                let label = optional_str_property(
                    "tombstoned_record_parents",
                    "label",
                    edge.get_property("label"),
                )?;
                if matches!(label.as_deref(), Some("CONTAINS" | "DEFINES" | "IMPORTS"))
                    && let Some(target) = optional_str_property(
                        "tombstoned_record_parents",
                        "target_codegraph_id",
                        edge.get_property("target_codegraph_id"),
                    )?
                {
                    parents.insert(target, source.clone());
                }
                parents.insert(codegraph_id, source);
            }
        }
        Ok(parents)
    }

    /// Like [`Self::read_all_records`], but also emits *superseded* non-temporal
    /// physical nodes — older versions of a stable ID that a later re-ingest
    /// replaced in the current-state index. Non-temporal node versions and
    /// active tombstones are emitted in write (`egregore_seq`) order relative to
    /// each other, so slice order mirrors the append-only JSONL write order that
    /// order-based consumers (the tx resolver's tie-break, evidence freshness's
    /// tombstone-restoration inference) rely on (issues #66, #205).
    ///
    /// Each write creates a new physical node and only repoints the current-state
    /// index, so prior non-temporal versions remain in the database. Current-state
    /// reads ([`Self::read_all_records`]) intentionally collapse to the latest
    /// version per stable ID; transaction-time queries (issue #66) instead need
    /// the prior versions to reconstruct a past store view. This method is used
    /// only by the transaction-time read paths, so non-tx query behaviour is
    /// unchanged.
    ///
    /// Temporal snapshots (already fully emitted via the commit index) and
    /// project nodes (already emitted in full) are not duplicated here.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record cannot be read.
    pub fn read_all_records_including_superseded(&self) -> AdapterResult<Vec<GraphRecord>> {
        // Start from the current-state read, then drop its current non-temporal
        // node versions and its (active) tombstones: every non-temporal physical
        // version (current, superseded, and active-tombstoned) and every active
        // tombstone is re-emitted below in write order.
        //
        // Ordering matters twice over. First, the transaction-time resolver
        // breaks equal-transaction-time ties between two versions of one stable
        // ID by input order (later wins). `read_all_records` emits the current
        // version first and a naive append would place older superseded versions
        // after it, so a `--tx-as-of` at/after a shared timestamp (e.g. a batch
        // ingest reusing one stamp) would resolve to the stale row. Re-emitting
        // all versions sorted by `egregore_seq` (the store's monotonic write
        // sequence) puts the latest write last, so the resolver's tie-break
        // picks it. Second (issue #205), order-based consumers such as evidence
        // freshness decide whether a tombstone is active by whether any version
        // of its deleted ID appears *after* it, mirroring the append-only JSONL
        // contract. Leaving tombstones in the current-state prefix would place
        // them before the write-ordered node suffix, making every genuine
        // deletion of a non-temporal record look like a restoration; tombstones
        // therefore join the same `egregore_seq`-ordered stream. Stale
        // tombstones (deleted ID re-emitted later) stay dropped, exactly as in
        // `read_all_records`, so the CLI `deleted_id` filter never re-suppresses
        // a restored record.
        let mut tombstones: Vec<GraphRecord> = Vec::new();
        let mut records: Vec<GraphRecord> = Vec::new();
        for record in self.read_all_records()? {
            match &record {
                GraphRecord::Tombstone { .. } => tombstones.push(record),
                // Keep project nodes (emitted in full), temporal nodes and
                // edges; drop current non-temporal node versions, which are
                // re-emitted in write order below.
                GraphRecord::Node {
                    temporal: None, id, ..
                } if !id.starts_with("project:v1:") => {}
                _ => records.push(record),
            }
        }

        // Temporal commit candidates already emitted by read_all_records (one per
        // commit). Their non-latest observations and every non-temporal physical
        // node are (re)collected in the write-ordered sweep below.
        let emitted_temporal: BTreeSet<::aletheiadb::NodeId> = self
            .node_lookup
            .commit_nodes()
            .map(|(_, node_id)| node_id)
            .collect();

        // Sweep every physical node that is not an already-emitted current
        // temporal candidate or a project node, tagging each with its write
        // sequence. This surfaces superseded non-temporal versions, active-
        // tombstoned non-temporal nodes (the tx resolver ignores tombstones, so a
        // view predating a deletion must still see the pre-delete node), and the
        // non-latest temporal observations of a commit.
        let mut versioned: Vec<(u64, GraphRecord)> = Vec::new();
        for node_id in self.view_node_ids() {
            if emitted_temporal.contains(&node_id) {
                continue;
            }
            let node = self.view_node(node_id).map_err(|error| {
                read_back_error("read_all_records_including_superseded", error.to_string())
            })?;
            let Some(record_id) = optional_str_property(
                "read_all_records_including_superseded",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )?
            else {
                continue;
            };
            // Node records only (tombstones and edges are not "node"); project
            // nodes are already emitted in full.
            if optional_str_property(
                "read_all_records_including_superseded",
                "record_type",
                node.get_property("record_type"),
            )?
            .as_deref()
                != Some("node")
                || record_id.starts_with("project:v1:")
            {
                continue;
            }
            // `egregore_seq` is the monotonic per-write sequence; legacy nodes
            // predating it sort first (seq 0), which is the correct write order
            // for any version written before the sequence system existed.
            let seq = optional_str_property(
                "read_all_records_including_superseded",
                "egregore_seq",
                node.get_property("egregore_seq"),
            )?
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
            versioned.push((seq, self.read_node_record(&record_id, node_id)?));
        }
        // Active tombstones re-enter at their own write sequence. An active
        // tombstone is by definition the latest write for its deleted ID, so it
        // sorts after every re-emitted physical version of that ID and the
        // order-based restoration inference stays sound (issue #205). Legacy
        // tombstones predating the sequence system sort at 0 alongside legacy
        // nodes; the stable sort keeps them after equal-seq node versions
        // because they are appended below, matching the store's own
        // active/stale determination.
        for tombstone in tombstones {
            let seq = self
                .tombstone_ids
                .get(tombstone.id())
                .and_then(|node_id| self.tombstone_node_seqs.get(node_id))
                .copied()
                .unwrap_or(0);
            versioned.push((seq, tombstone));
        }
        // Stable sort by ascending write sequence: the latest write of any stable
        // ID lands last, so the resolver's later-input-wins tie-break prefers it.
        versioned.sort_by_key(|(seq, _)| *seq);
        records.extend(versioned.into_iter().map(|(_, record)| record));

        Ok(records)
    }

    /// Maps each retracted stable ID to the HIGHEST `egregore_seq` among the
    /// tombstones that retracted it — the retraction boundary the log-retained
    /// reads enforce (issue #363).
    ///
    /// A `forget` retraction of a log-domain ID writes a tombstone. When a later
    /// `scan-logs` re-observes the SAME stable ID it appends a new physical
    /// version with a higher `egregore_seq`, superseding the tombstone; the
    /// current-state read then correctly exposes only that post-retraction
    /// observation. The append-only store still holds the pre-retraction physical
    /// version, though, so the retained log sweep must suppress any version at or
    /// below this boundary to avoid resurrecting the forgotten observation. The
    /// MAX seq per deleted ID handles a record retracted more than once.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical tombstone node cannot be read.
    fn log_tombstone_boundary(&self) -> AdapterResult<BTreeMap<String, u64>> {
        let mut boundary: BTreeMap<String, u64> = BTreeMap::new();
        for &tombstone_node_id in self.tombstone_ids.values() {
            let node = self
                .view_node(tombstone_node_id)
                .map_err(|error| read_back_error("log_tombstone_boundary", error.to_string()))?;
            let Some(deleted_id) = optional_str_property(
                "log_tombstone_boundary",
                "deleted_id",
                node.get_property("deleted_id"),
            )?
            else {
                continue;
            };
            let seq = self
                .tombstone_node_seqs
                .get(&tombstone_node_id)
                .copied()
                .unwrap_or(0);
            boundary
                .entry(deleted_id)
                .and_modify(|current| *current = (*current).max(seq))
                .or_insert(seq);
        }
        Ok(boundary)
    }

    /// Returns the complete, retraction-boundary-correct set of non-temporal
    /// **log-domain** node records (`ErrorSignature` / `LogOccurrenceBucket`) for
    /// the retained read lanes — the single shared implementation behind both
    /// [`Self::read_all_records_log_retained`] and
    /// [`Self::read_all_records_including_superseded_log_retained`] (issue #363).
    ///
    /// Each lane strips its own log-domain node records and appends this set, so
    /// the two can never drift in how they retain, collapse, or suppress log
    /// observations.
    ///
    /// # What the set contains
    ///
    /// Every DISTINCT scan observation of every non-tombstoned log signature /
    /// bucket, keyed by [`log_observation_key`], keeping the LATEST physical
    /// version per `(record_id, observation_key)`. Enrichment-only rewrites
    /// (identical log payload, `FRAME_RESOLVES_TO` / `EMITTED_DURING` /
    /// `REFERENCES_TASK` evidence links added by `resolve-frames` / `link-logs`)
    /// share their scan payload's key and collapse to the single latest (enriched)
    /// version, so occurrence counts are never doubled and resolved frames /
    /// evidence links are preserved. Genuinely distinct scan payloads (differing
    /// `first_seen` / `last_seen` / `occurrence_count`, or differing #322 captured
    /// frames) have distinct keys and are all retained, so the #326 / #324
    /// cross-scan coalescers reconstruct on `--data-dir` exactly what they do on
    /// the concatenated `--graph` JSONL.
    ///
    /// # Retraction boundary (issue #363, Codex P2)
    ///
    /// A physical version whose `egregore_seq` is at or below the LATEST tombstone
    /// written for its stable ID ([`Self::log_tombstone_boundary`]) was written at
    /// or before a `forget` retraction and is suppressed: a re-scan after `forget`
    /// never resurrects a pre-retraction observation. A fully-retracted ID (an
    /// active tombstone with no later re-observation) is in `active_tombstoned`
    /// and skipped entirely, matching the current-state read.
    ///
    /// The set is sorted by `(egregore_seq, record_id)` for determinism; the log
    /// coalescers group by stable ID and are order-insensitive.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record cannot be read.
    fn retained_log_observation_records(&self) -> AdapterResult<Vec<GraphRecord>> {
        let active_tombstoned = self.active_deleted_ids()?;
        let boundary = self.log_tombstone_boundary()?;
        // Latest-seq record per (stable_id, observation_key). Distinct scan
        // payloads have distinct keys and are all kept; enrichment rewrites share
        // a key and collapse to the newest (enriched) version.
        let mut latest: BTreeMap<(String, String), (u64, GraphRecord)> = BTreeMap::new();
        // Defensive: a log-kind node with no coalesce-relevant payload cannot be
        // an enrichment duplicate of a payload-bearing observation, so retain it.
        let mut keyless: Vec<(u64, GraphRecord)> = Vec::new();
        for node_id in self.view_node_ids() {
            let node = self.view_node(node_id).map_err(|error| {
                read_back_error("retained_log_observation_records", error.to_string())
            })?;
            // Node records only — tombstones and edges are not "node".
            if optional_str_property(
                "retained_log_observation_records",
                "record_type",
                node.get_property("record_type"),
            )?
            .as_deref()
                != Some("node")
            {
                continue;
            }
            // Restrict to the two non-temporal log-domain kinds.
            if !matches!(
                optional_str_property(
                    "retained_log_observation_records",
                    "kind",
                    node.get_property("kind"),
                )?
                .as_deref(),
                Some("ErrorSignature" | "LogOccurrenceBucket")
            ) {
                continue;
            }
            let Some(record_id) = optional_str_property(
                "retained_log_observation_records",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )?
            else {
                continue;
            };
            // Non-temporal only (log signatures/buckets are non-temporal;
            // defensive against a stray temporal log node).
            if self.node_lookup.non_temporal_node(&record_id).is_none() {
                continue;
            }
            // Fully retracted (active tombstone, no later re-observation) → skip.
            if active_tombstoned.contains(record_id.as_str()) {
                continue;
            }
            let seq = optional_str_property(
                "retained_log_observation_records",
                "egregore_seq",
                node.get_property("egregore_seq"),
            )?
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
            // Retraction boundary: suppress any version written at or before the
            // latest tombstone for this stable ID (a re-scan after `forget` must
            // not resurrect a pre-retraction observation).
            if boundary
                .get(record_id.as_str())
                .is_some_and(|&max_seq| seq <= max_seq)
            {
                continue;
            }
            let record = self.read_node_record(&record_id, node_id)?;
            match log_observation_key(&record) {
                Some(key) => match latest.entry((record_id, key)) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert((seq, record));
                    }
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        if seq >= entry.get().0 {
                            *entry.get_mut() = (seq, record);
                        }
                    }
                },
                None => keyless.push((seq, record)),
            }
        }
        let mut out: Vec<(u64, GraphRecord)> = latest.into_values().collect();
        out.extend(keyless);
        out.sort_by(|(a_seq, a_record), (b_seq, b_record)| {
            a_seq
                .cmp(b_seq)
                .then_with(|| a_record.id().cmp(b_record.id()))
        });
        Ok(out.into_iter().map(|(_, record)| record).collect())
    }

    /// Like [`Self::read_all_records`], but additionally re-emits every
    /// superseded (non-current) physical version of a non-temporal **log-domain**
    /// node (`kind` `ErrorSignature` or `LogOccurrenceBucket`) that is a
    /// **distinct scan observation** (issue #363).
    ///
    /// # Why the log domain needs this
    ///
    /// `ErrorSignature` and `LogOccurrenceBucket` are non-temporal nodes whose
    /// stable ID is content-independent of the `LogSource` they were captured
    /// from: a signature's ID is `(repository, fingerprint_algorithm, template,
    /// severity)` and a bucket's is `(repository, signature, hour, width)`. A
    /// second `scan-logs` ingest of the *same* fingerprint from a *different*
    /// captured log therefore mints another physical node with the SAME stable
    /// ID but its own `first_seen` / `last_seen` / `occurrence_count`. The
    /// current-state read ([`Self::read_all_records`]) collapses those to the
    /// latest write (last-write-wins), which is exactly the duplicate slice the
    /// `--graph` cross-scan coalescers (#326 `log-deltas`, #324 `error-context`)
    /// need to reconstruct the true `first_seen`/`last_seen`/summed occurrence
    /// counts. This method surfaces the superseded physical versions so those
    /// coalescers operate on `--data-dir` exactly as they do on the concatenated
    /// `--graph` JSONL for scans whose captured content differs.
    ///
    /// # Distinct scan observations only — enrichment rewrites are not re-counted
    ///
    /// The standard pipeline `scan-logs -> resolve-frames -> link-logs` ingests
    /// the SAME `ErrorSignature` node more than once into one store: `scan-logs`
    /// writes it bare, then `resolve-frames` / `link-logs` re-emit it enriched
    /// with `FRAME_RESOLVES_TO` / `EMITTED_DURING` / `REFERENCES_TASK` evidence
    /// links while leaving the log payload (`first_seen`/`last_seen`/
    /// `occurrence_count`) untouched. That enriched node differs in content, so
    /// the write appends a new physical version — but it is the SAME scan
    /// observation, not a new one. Re-emitting it would make the coalescers SUM
    /// `occurrence_count` twice (double-counting the most common workflow).
    ///
    /// A superseded version is therefore retained only when its coalesce-relevant
    /// log-payload "observation key" ([`log_observation_key`]) differs from the
    /// current version and from every already-retained superseded version of the
    /// same stable ID. The key is derived from exactly the fields the coalescers
    /// merge (`first_seen`/`last_seen`/`occurrence_count` for signatures,
    /// `bucket_start`/`occurrence_count` for buckets) and deliberately excludes
    /// evidence links and other node metadata, so an enrichment-only rewrite maps
    /// to the same key and is dropped. The current version emitted by
    /// [`Self::read_all_records`] is always the latest write (highest node id),
    /// i.e. the enriched one, so evidence links / resolved frames are preserved.
    ///
    /// # What stays the same
    ///
    /// * Every OTHER non-temporal kind keeps its single current-state record —
    ///   only `ErrorSignature` / `LogOccurrenceBucket` versions are re-emitted —
    ///   so non-log query behaviour over `--data-dir` is byte-for-byte unchanged.
    /// * Byte-identical re-ingests of the same `scan-logs` output are deduped to
    ///   one physical node by [`GraphSink::write_record`]'s idempotent no-op path
    ///   (an unchanged non-temporal write creates no new node), so identical
    ///   re-scans do NOT multiply counts here — the one residual divergence from
    ///   the `--graph` path, where concatenating identical JSONL does.
    /// * Actively tombstoned IDs stay suppressed, matching
    ///   [`Self::read_all_records`].
    /// * A `forget`-retracted log observation is NOT resurrected by a later
    ///   re-scan: [`Self::retained_log_observation_records`] suppresses every
    ///   physical version at or below the latest tombstone for its stable ID
    ///   (the retraction boundary), so only post-retraction re-observations
    ///   survive into the coalesced sum.
    ///
    /// # Implementation
    ///
    /// The log-domain node records are stripped from the current-state read and
    /// replaced by [`Self::retained_log_observation_records`] — the single shared
    /// set both retained lanes append, so the current-state and history-inclusive
    /// variants cannot drift. The set is appended in `(egregore_seq, record_id)`
    /// order after the non-log records; the log coalescers group by stable ID and
    /// are order-insensitive, so no consumer depends on interleaving.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record cannot be read.
    pub fn read_all_records_log_retained(&self) -> AdapterResult<Vec<GraphRecord>> {
        // Strip the current-state read's log-domain node records and replace them
        // with the shared, retraction-boundary-correct set. This keeps the two
        // retained lanes byte-for-byte identical in log handling and lets the
        // helper suppress pre-retraction observations a naive superseded-version
        // sweep would resurrect (issue #363). Tombstones, edges, temporal
        // snapshots, project nodes and every non-log record pass through
        // untouched.
        let mut records: Vec<GraphRecord> = self
            .read_all_records()?
            .into_iter()
            .filter(|record| !is_log_domain_node(record))
            .collect();
        records.extend(self.retained_log_observation_records()?);
        Ok(records)
    }

    /// Like [`Self::read_all_records_including_superseded`], but collapses
    /// enrichment-only rewrites of a non-temporal **log-domain** node
    /// (`ErrorSignature` / `LogOccurrenceBucket`) to a single physical version
    /// while leaving every OTHER superseded/temporal record fully intact (issue
    /// #363).
    ///
    /// # Why the temporal lane needs its own log-retained variant
    ///
    /// The history-inclusive read
    /// ([`Self::read_all_records_including_superseded`]) is the transaction-time /
    /// valid-time reconstruction surface: it deliberately re-emits EVERY physical
    /// non-temporal node version so a `--tx-as-of` / `--at` / `--as-of` view can
    /// pick the version live at that point. That is exactly right for versioned
    /// facts, but it also re-emits the SAME log observation twice whenever the
    /// standard pipeline `scan-logs -> resolve-frames -> link-logs` rewrites an
    /// `ErrorSignature` to attach `FRAME_RESOLVES_TO` / `EMITTED_DURING` /
    /// `REFERENCES_TASK` evidence links while leaving the log payload
    /// (`first_seen`/`last_seen`/`occurrence_count`) untouched. Both physical
    /// versions share the same scan observation, so the `error-context` (#324)
    /// coalescer — which SUMS `occurrence_count` across duplicate-ID signatures —
    /// double-counts them on the `--at`/`--as-of` `--data-dir` lane, the residual
    /// hole the non-temporal [`Self::read_all_records_log_retained`] already
    /// closes for the current-state lane.
    ///
    /// # What this variant does — and does not — change
    ///
    /// This is a POST-FILTER over
    /// [`Self::read_all_records_including_superseded`], applying the SAME
    /// observation-key dedup ([`log_observation_key`]) that
    /// [`Self::read_all_records_log_retained`] uses, but ONLY to log-domain node
    /// records that carry a coalesce-relevant log payload
    /// (`ErrorSignature` / `LogOccurrenceBucket`). For each such record it keeps
    /// only the LAST occurrence of a given `(stable_id, observation_key)` pair in
    /// the returned order. The wrapped read already emits every non-temporal node
    /// version in ascending `egregore_seq` write order, so the last occurrence is
    /// the LATEST write — i.e. the ENRICHED version carrying the evidence links —
    /// and the earlier bare rewrite is dropped.
    ///
    /// Net effect:
    ///
    /// * Distinct scan OBSERVATIONS survive: two `scan-logs` ingests with
    ///   differing `first_seen`/`last_seen`/`occurrence_count` map to different
    ///   observation keys, so both are retained and the coalescer reconstructs the
    ///   true earliest/latest/summed values exactly as on `--graph`.
    /// * Enrichment-only rewrites (identical log payload, evidence links added)
    ///   collapse to their single latest (enriched) version, so occurrence counts
    ///   are never doubled and the resolved frames / evidence links are preserved.
    /// * Every NON-log record — temporal snapshots, tombstones, edges, project
    ///   nodes, superseded non-log versions — is passed through untouched, so
    ///   `--at`/`--as-of` valid-time reconstruction is byte-for-byte unaffected.
    ///   A log node carrying no coalesce-relevant payload (`LogSource` /
    ///   `LogEvent`, whose [`log_observation_key`] is `None`) is likewise passed
    ///   through unchanged.
    ///
    /// The shared [`Self::read_all_records_including_superseded`] is intentionally
    /// left untouched: its other callers (transaction-time views) require the full
    /// unfiltered version stream.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record cannot be read.
    pub fn read_all_records_including_superseded_log_retained(
        &self,
    ) -> AdapterResult<Vec<GraphRecord>> {
        // Strip the history-inclusive read's log-domain node records and replace
        // them with the SAME shared, retraction-boundary-correct set the
        // current-state lane uses, so the two lanes cannot drift (issue #363).
        // Non-log temporal snapshots, superseded non-log versions, tombstones,
        // edges and project nodes pass through untouched, so `--at` / `--as-of`
        // valid-time reconstruction is byte-for-byte unaffected. The shared
        // helper also enforces the `forget` retraction boundary, which the raw
        // history read cannot (it deliberately re-emits every physical version,
        // including pre-retraction ones, for transaction-time views).
        let mut records: Vec<GraphRecord> = self
            .read_all_records_including_superseded()?
            .into_iter()
            .filter(|record| !is_log_domain_node(record))
            .collect();
        records.extend(self.retained_log_observation_records()?);
        Ok(records)
    }

    // -----------------------------------------------------------------------
    // Schema constraints (issue #486)
    // -----------------------------------------------------------------------

    /// The store-side node labels and edge types actually present, sorted.
    ///
    /// Read from `AletheiaDB`'s own observed-schema summary in ONE call, so
    /// discovering which of the inventoried labels a store contains costs a
    /// single pass rather than one probe per label.
    ///
    /// # Errors
    ///
    /// Returns an error if the store's schema summary cannot be read.
    pub fn observed_labels(&self) -> AdapterResult<(Vec<String>, Vec<String>)> {
        let schema = self
            .db
            .schema()
            .map_err(|error| read_back_error("observed_labels", error.to_string()))?;
        let mut nodes: Vec<String> = schema
            .node_labels
            .into_iter()
            .map(|entry| entry.label)
            .collect();
        let mut edges: Vec<String> = schema
            .edge_types
            .into_iter()
            .map(|entry| entry.edge_type)
            .collect();
        nodes.sort();
        edges.sort();
        Ok((nodes, edges))
    }

    /// The schema constraints this store currently has declared, sorted.
    #[must_use]
    pub fn declared_schema_constraints(&self) -> Vec<DeclaredConstraint> {
        let mut declared: Vec<DeclaredConstraint> = self
            .db
            .list_schema_constraints()
            .into_iter()
            .map(|descriptor| {
                // The COMPLETE descriptor, not just the key: `dropped_constraints`
                // is a restorable before-image, and a foreign declaration retracted
                // by `--drop --include-foreign` is one Egregore's own `--declare`
                // can never rebuild. See `DeclaredProperty`.
                let mut properties: Vec<DeclaredProperty> = descriptor
                    .properties
                    .into_iter()
                    .map(|property| DeclaredProperty {
                        property: property.property,
                        declared_type: property
                            .declared_type
                            .map(|declared| declared.type_name().to_string()),
                        // `type_name()` collapses `Vector { dim }` to `vector`,
                        // so the pinned dimension is preserved separately.
                        vector_dim: match property.declared_type {
                            Some(::aletheiadb::core::constraint::DeclaredType::Vector { dim }) => {
                                dim
                            }
                            _ => None,
                        },
                        required: property.required,
                        nullable: property.nullable,
                    })
                    .collect();
                properties.sort_by(|a, b| a.property.cmp(&b.property));
                DeclaredConstraint {
                    entity_kind: descriptor.entity_kind,
                    label: descriptor.label,
                    properties,
                }
            })
            .collect();
        declared.sort_by(|a, b| (&a.entity_kind, &a.label).cmp(&(&b.entity_kind, &b.label)));
        declared
    }

    /// Runs the upstream `.dry_run()` conformance scan for `profile` over every
    /// label in `labels`, returning one row per label.
    ///
    /// `dry_run` computes the report and declares NOTHING, so this is safe on a
    /// store opened without the write lease. Only labels the store actually
    /// holds should be passed: upstream's scan is per-label, and a label with
    /// no entities yields a vacuous zero-checked report the caller can
    /// synthesise for free (see [`LabelConformance::not_present`]).
    ///
    /// Upstream samples offending entities by engine-internal `u64` id. Those
    /// are neither citable nor stable across a re-ingest, so each is resolved
    /// back to its `codegraph_id` here; a sample that has no resolvable handle
    /// is COUNTED rather than emitted, so an unstable internal identifier never
    /// reaches the report.
    ///
    /// # Errors
    ///
    /// Returns an error if a conformance scan itself fails.
    pub fn schema_constraint_dry_run(
        &self,
        profile: ConstraintProfile,
        entity_kind: EntityKindToken,
        labels: &[&str],
    ) -> AdapterResult<Vec<LabelConformance>> {
        let mut rows = Vec::with_capacity(labels.len());
        for label in labels {
            let report = self
                .run_schema_constraint(profile, entity_kind, label, true)
                .map_err(|error| {
                    read_back_error(
                        "schema_constraint_dry_run",
                        format!("conformance scan of {label} failed: {error}"),
                    )
                })?;
            rows.push(self.conformance_row(entity_kind, label, &report));
        }
        Ok(rows)
    }

    /// Declares `profile` on every label in `labels`, returning how many
    /// declarations were made.
    ///
    /// Upstream's `enable()` is atomic per label: a non-conforming current
    /// state declares nothing and returns `NonConformingOnEnable`. This method
    /// declares labels one at a time and stops at the first refusal, so a
    /// partial declaration is possible across labels; the caller reports the
    /// count and the refusal together, and `drop_all_schema_constraints`
    /// retracts whatever landed.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] naming the refusing label when the
    /// store's current state does not conform.
    #[must_use]
    pub fn declare_schema_constraints(
        &self,
        profile: ConstraintProfile,
        entity_kind: EntityKindToken,
        labels: &[&str],
    ) -> DeclarationOutcome {
        let mut declared = 0usize;
        for label in labels {
            if let Err(error) = self.run_schema_constraint(profile, entity_kind, label, false) {
                return DeclarationOutcome {
                    declared,
                    refusal: Some(format!(
                        "declaring the {} profile on {} {label} was refused: {error}",
                        profile.as_str(),
                        entity_kind.as_str()
                    )),
                };
            }
            declared += 1;
        }
        DeclarationOutcome {
            declared,
            refusal: None,
        }
    }

    /// Drops every schema constraint declared on this store, returning how many
    /// labels were retracted.
    ///
    /// Retracts what is actually DECLARED (read back from the store) rather
    /// than what the current inventory would declare, so a store declared by an
    /// older or newer Egregore is still fully cleaned.
    ///
    /// # Errors
    ///
    /// Returns an error if a retraction fails.
    pub fn drop_schema_constraints(&self, include_foreign: bool) -> AdapterResult<DropOutcome> {
        let mut outcome = DropOutcome::default();
        for descriptor in self.declared_schema_constraints() {
            let kind = match descriptor.entity_kind.as_str() {
                "node" => ::aletheiadb::EntityKind::Node,
                "edge" => ::aletheiadb::EntityKind::Edge,
                // Upstream's tokens are exactly `node`/`edge`. Anything else
                // came from a crafted or future sidecar; guessing `Node` would
                // silently fail to drop a real constraint and under-report, so
                // it is retained and disclosed instead.
                _ => {
                    outcome.foreign_retained.push(descriptor);
                    continue;
                }
            };
            if !include_foreign && !Self::is_writable_label(&descriptor) {
                outcome.foreign_retained.push(descriptor);
                continue;
            }
            // A failure here leaves every EARLIER label already retracted, and the
            // sidecar rewritten. Bailing with `?` would drop `outcome` on the
            // floor, destroying the only surviving before-image of those labels -
            // the precise loss the before-image exists to prevent. Report the
            // partial progress instead, mirroring the declaration path.
            match self.db.drop_schema_constraint(kind, &descriptor.label) {
                Ok(true) => outcome.dropped.push(descriptor),
                Ok(false) => {}
                Err(error) => {
                    outcome.refusal = Some(format!(
                        "dropping schema constraints failed at {}: {error}",
                        descriptor.label
                    ));
                    return Ok(outcome);
                }
            }
        }
        Ok(outcome)
    }

    /// Whether a declaration sits on a label Egregore itself can write.
    fn is_writable_label(descriptor: &DeclaredConstraint) -> bool {
        let inventory = match descriptor.entity_kind.as_str() {
            "edge" => crate::schema_constraints::writable_edge_types(),
            _ => crate::schema_constraints::writable_node_labels(),
        };
        inventory.contains(&descriptor.label.as_str())
    }

    /// Builds and runs the upstream constraint declaration for one
    /// `(profile, kind, label)`, either as a dry run or for real.
    ///
    /// Single point of translation from Egregore's `PropertySpec` vocabulary to
    /// upstream's, and the single point at which `dry_run` is chosen, so the
    /// conformance scan and the real declaration can never evaluate different
    /// constraint sets. (Upstream's builder type is not exported, so the
    /// builder cannot be handed back to the two call sites separately.)
    fn run_schema_constraint(
        &self,
        profile: ConstraintProfile,
        entity_kind: EntityKindToken,
        label: &str,
        dry_run: bool,
    ) -> ::aletheiadb::Result<::aletheiadb::core::constraint::ConformanceReport> {
        let kind = match entity_kind {
            EntityKindToken::Node => ::aletheiadb::EntityKind::Node,
            EntityKindToken::Edge => ::aletheiadb::EntityKind::Edge,
        };
        let mut builder = self.db.schema_constraint(kind, label);
        for spec in profile.specs(entity_kind) {
            let declared = match spec.declared_type {
                DeclaredTypeToken::String => ::aletheiadb::core::constraint::DeclaredType::String,
                DeclaredTypeToken::Integer => ::aletheiadb::core::constraint::DeclaredType::Integer,
            };
            builder = if spec.required {
                builder.require_typed(spec.property, declared)
            } else {
                builder.typed(spec.property, declared)
            };
        }
        if dry_run {
            builder = builder.dry_run();
        }
        builder.enable()
    }

    /// Translates an upstream conformance report into an Egregore row, citing
    /// offending entities by `codegraph_id`.
    fn conformance_row(
        &self,
        entity_kind: EntityKindToken,
        label: &str,
        report: &::aletheiadb::core::constraint::ConformanceReport,
    ) -> LabelConformance {
        let status = if report.total_checked == 0 {
            ConformanceStatus::NotPresent
        } else if report.conforms {
            ConformanceStatus::Conforms
        } else {
            ConformanceStatus::Violates
        };

        let violations = report
            .violations
            .iter()
            .map(|violation| {
                let mut sample_record_ids = Vec::new();
                let mut unresolved_samples = 0usize;
                for id in &violation.sample_ids {
                    match self.resolve_sample_record_id(entity_kind, *id) {
                        Some(record_id) => sample_record_ids.push(record_id),
                        None => unresolved_samples += 1,
                    }
                }
                sample_record_ids.sort();
                sample_record_ids.dedup();
                // Upstream keeps only the first `MAX_CONFORMANCE_SAMPLE_IDS`
                // offenders per group, in the iteration order of a per-process
                // randomly-seeded `DashMap`. Hitting that bound therefore means
                // the SUBSET is arbitrary and varies between runs; falling short
                // of it means every offender was captured, so the sorted list is
                // stable. Only the latter is citable.
                let sample_complete =
                    violation.sample_ids.len() < crate::schema_constraints::ENGINE_SAMPLE_BOUND;
                ViolationRow {
                    property: violation.property.clone(),
                    reason: violation.reason.clone(),
                    sample_record_ids,
                    unresolved_samples,
                    sample_complete,
                }
            })
            .collect();

        LabelConformance {
            entity_kind,
            label: label.to_owned(),
            status,
            checked: report.total_checked,
            non_conforming: report.total_non_conforming,
            violations,
        }
    }

    /// Resolves one engine-internal entity id to its `codegraph_id` handle.
    ///
    /// Returns `None` when the entity carries no `codegraph_id` — which is the
    /// common case here, since a MISSING `codegraph_id` is itself one of the
    /// violations being reported.
    fn resolve_sample_record_id(&self, entity_kind: EntityKindToken, id: u64) -> Option<String> {
        let value = match entity_kind {
            EntityKindToken::Node => {
                let node_id = ::aletheiadb::NodeId::new(id).ok()?;
                let node = self.view_node(node_id).ok()?;
                node.get_property("codegraph_id")?.as_str()?.to_owned()
            }
            EntityKindToken::Edge => {
                let edge_id = ::aletheiadb::EdgeId::new(id).ok()?;
                let edge = self.view_edge(edge_id).ok()?;
                edge.get_property("codegraph_id")?.as_str()?.to_owned()
            }
        };
        Some(value)
    }

    /// Reads the transaction-time-current serving view of the store with the
    /// same record selection as [`Self::read_all_records`]: the latest
    /// physical version per stable non-temporal ID (superseded prior versions
    /// are never serialized), every current per-commit temporal candidate,
    /// every physical project-node version, active tombstones, and the latest
    /// physical version of each edge. Records suppressed by an active
    /// tombstone (issue #231 retraction) are dropped; stale tombstones —
    /// whose target was revived by a later re-ingest — are dropped too, so
    /// neither the pre-retraction physical version nor a tombstone that
    /// downstream `deleted_id` filters would use to re-suppress the revived
    /// record ever reaches a caller. Unlike `read_all_records`, unknown
    /// `(domain, kind, schema_version)` physical records are tolerated: they
    /// are tallied per physical occurrence (they cannot be version-collapsed
    /// because they never deserialize), never serialized and never an error.
    /// This is the bulk analog of [`Self::read_back_current_until`] and must
    /// back any surface that hands raw records to clients (e.g. the daemon's
    /// `GET /v1/records`).
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record, tombstone, or edge cannot be
    /// read.
    pub fn inspect_current_records(&self) -> AdapterResult<InspectStoreReport> {
        let mut records = Vec::new();
        let unknown_schema_versions = self.visit_current_records(|record| {
            records.push(record);
            Ok(())
        })?;
        Ok(InspectStoreReport {
            records,
            unknown_schema_versions,
        })
    }

    /// [`Self::inspect_current_records`], one record at a time: `visit` gets
    /// each record in the order of the report, and the unknown-version tally
    /// comes back.
    ///
    /// A reader that turns each record into something smaller never holds the
    /// store as records. On a store of 760,000 records that list alone is
    /// over 2 GB.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record, tombstone, or edge cannot be
    /// read, or the first error of `visit`.
    pub fn visit_current_records(
        &self,
        mut visit: impl FnMut(GraphRecord) -> AdapterResult<()>,
    ) -> AdapterResult<Vec<crate::schema_version::UnknownSchemaVersion>> {
        let active_tombstoned = self.active_deleted_ids()?;
        // Issue #472: record IDs whose ACTIVE tombstone is a repository-eviction
        // tombstone (self-verifying). Their temporal candidates are suppressed
        // from this current-state view; ordinary `forget` tombstones keep
        // serving temporal candidates (issue #231).
        let eviction_suppressed = self.active_eviction_tombstoned_ids()?;
        // Physical IDs of the current per-commit temporal candidates:
        // `read_all_records` serves every per-commit candidate (even for
        // tombstoned records, so `--at <commit>` views can resolve past
        // state); non-candidate temporal observations are superseded within
        // their commit and stay unserved.
        let current_temporal: BTreeSet<::aletheiadb::NodeId> = self
            .node_lookup
            .commit_nodes()
            .map(|(_, node_id)| node_id)
            .collect();

        let mut unknown_schema_versions = Vec::new();
        let history = self.history_records(None, &eviction_suppressed)?;
        unknown_schema_versions.extend(history.unknown.into_iter().map(|row| row.version));
        let mut history_edges = Vec::new();
        // The records of versioned history go between the others by write
        // sequence, as in `read_physical`: a later observation comes later.
        let mut batches = history.batches.into_iter().peekable();
        for (seq, node_id) in self.nodes_in_write_order()? {
            while let Some(batch) = batches.next_if(|batch| batch.batch <= seq) {
                history_edges.push((batch.batch, batch.edges));
                batch.nodes.into_iter().try_for_each(&mut visit)?;
            }
            let node = self
                .view_node(node_id)
                .map_err(|error| read_back_error("inspect_current_records", error.to_string()))?;
            let Some(record_id) = optional_str_property(
                "inspect_current_records",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )?
            else {
                continue;
            };
            let record_type = optional_str_property(
                "inspect_current_records",
                "record_type",
                node.get_property("record_type"),
            )?;
            let version = Self::node_record_version_from_properties(
                &node,
                &record_id,
                record_type.as_deref(),
            )?;
            if !crate::schema_version::is_known_record_version(&version) {
                unknown_schema_versions
                    .push(crate::schema_version::UnknownSchemaVersion::new(version));
                continue;
            }
            if record_type.as_deref() == Some("tombstone") {
                // Serve only the indexed (latest) physical version of an
                // active tombstone. A stale tombstone's target has been
                // revived by a later write; re-serving it would let
                // order-based `deleted_id` consumers re-suppress the revived
                // record (mirrors `read_all_records`).
                if self.tombstone_ids.get(&record_id) != Some(&node_id)
                    || self.stored_tombstone_is_stale(&record_id)?
                {
                    continue;
                }
                visit(self.read_tombstone_record_internal(&record_id, node_id)?)?;
                continue;
            }
            let is_current = if record_id.starts_with("project:v1:") {
                // Project records are mutable append-with-same-entity-id;
                // every physical version is part of the current view unless
                // the record is actively tombstoned (mirrors
                // `read_all_records`).
                record_type.as_deref() == Some("node")
                    && !active_tombstoned.contains(record_id.as_str())
            } else if current_temporal.contains(&node_id) {
                // Issue #472: a temporal candidate targeted by an ACTIVE
                // repository-eviction tombstone is suppressed from the current
                // view. Ordinary `forget` tombstones keep serving temporal
                // candidates (issue #231 bi-temporal honesty).
                !eviction_suppressed.contains(record_id.as_str())
            } else {
                !active_tombstoned.contains(record_id.as_str())
                    && self.node_lookup.non_temporal_node(&record_id) == Some(node_id)
            };
            if is_current {
                visit(self.read_node_record_internal(&record_id, node_id)?)?;
            }
        }

        for batch in batches {
            history_edges.push((batch.batch, batch.edges));
            batch.nodes.into_iter().try_for_each(&mut visit)?;
        }

        // Edges: tally every unknown-version physical edge, then serve the
        // latest physical version of each stable edge ID (skipping actively
        // tombstoned IDs), mirroring `read_all_records`' edge collapse.
        self.tally_unknown_edges(&mut unknown_schema_versions)?;
        let mut history_edges = history_edges.into_iter().peekable();
        let edges = self.latest_edge_versions(&active_tombstoned, None)?;
        for (seq, codegraph_id, edge_id) in self.edges_in_write_order(edges) {
            while let Some((_, batch)) = history_edges.next_if(|&(batch, _)| batch <= seq) {
                batch.into_iter().try_for_each(&mut visit)?;
            }
            let edge = self
                .view_edge(edge_id)
                .map_err(|error| read_back_error("inspect_current_records", error.to_string()))?;
            let version = Self::edge_record_version_from_properties(&edge, &codegraph_id)?;
            if !crate::schema_version::is_known_record_version(&version) {
                // Already tallied in the physical sweep above.
                continue;
            }
            visit(self.read_edge_record_internal(&codegraph_id, edge_id)?)?;
        }
        for (_, batch) in history_edges {
            batch.into_iter().try_for_each(&mut visit)?;
        }
        Ok(unknown_schema_versions)
    }

    fn node_record_version_from_properties(
        node: &::aletheiadb::Node,
        record_id: &str,
        record_type: Option<&str>,
    ) -> AdapterResult<crate::schema_version::RecordVersion> {
        let schema_version = required_u32_property(
            record_id,
            "schema_version",
            node.get_property("schema_version"),
        )?;

        if record_type == Some("tombstone") {
            let deleted_id =
                optional_str_property(record_id, "deleted_id", node.get_property("deleted_id"))?;
            let domain = crate::schema_version::domain_from_record_id(record_id)
                .or_else(|| {
                    deleted_id
                        .as_ref()
                        .and_then(|d| crate::schema_version::domain_from_record_id(d))
                })
                .unwrap_or_else(|| "codegraph".to_owned());
            Ok(crate::schema_version::RecordVersion::new(
                domain,
                "Tombstone",
                schema_version,
            ))
        } else {
            let kind = required_str_property(record_id, "kind", node.get_property("kind"))?;
            let domain = optional_str_property(record_id, "domain", node.get_property("domain"))?;
            let domain = domain
                .map(|d| crate::schema_version::normalize_domain_name(&d))
                .or_else(|| crate::schema_version::domain_from_record_id(record_id))
                .unwrap_or_else(|| crate::schema_version::domain_for_node_kind(&kind).to_owned());
            Ok(crate::schema_version::RecordVersion::new(
                domain,
                kind,
                schema_version,
            ))
        }
    }

    fn edge_record_version_from_properties(
        edge: &::aletheiadb::Edge,
        record_id: &str,
    ) -> AdapterResult<crate::schema_version::RecordVersion> {
        let label = required_str_property(record_id, "label", edge.get_property("label"))?;
        let schema_version = required_u32_property(
            record_id,
            "schema_version",
            edge.get_property("schema_version"),
        )?;

        let domain = crate::schema_version::domain_from_record_id(record_id)
            .unwrap_or_else(|| crate::schema_version::domain_for_edge_label(&label).to_owned());
        Ok(crate::schema_version::RecordVersion::new(
            domain,
            label,
            schema_version,
        ))
    }

    /// Whether the store holds an observation of the node `record_id` at some
    /// commit. A record without one is live in one state only.
    pub(crate) fn has_commit_observation(&self, record_id: &str) -> bool {
        self.node_lookup.has_commit_version(record_id)
            || self.history.observation_count(record_id) > 0
    }

    /// Reads a graph record back by stable ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded store cannot perform read-back.
    pub fn read_back(&self, record_id: &str) -> AdapterResult<Option<GraphRecord>> {
        <Self as GraphSink>::read_back(self, record_id)
    }

    pub(crate) fn read_back_until(
        &self,
        record_id: &str,
        deadline: Option<Instant>,
    ) -> AdapterResult<Option<GraphRecord>> {
        check_read_deadline(record_id, deadline)?;
        if let Some(node_id) = self.node_lookup.latest_node(record_id) {
            return self.read_node_record(record_id, node_id).map(Some);
        }
        if let Some(node_id) = self.tombstone_ids.get(record_id).copied() {
            return self.read_tombstone_record(record_id, node_id).map(Some);
        }
        if let Some(edge_id) = self.find_edge_id_by_codegraph_id_until(record_id, deadline)? {
            return self.read_edge_record(record_id, edge_id).map(Some);
        }
        self.read_back_tree_record(record_id)
    }

    /// Like [`Self::read_back_until`], but scoped to the
    /// transaction-time-current view (issue #231): a record whose stable ID
    /// is suppressed by an active (non-stale) tombstone resolves to `None`
    /// instead of its physical latest bytes, matching the exclusion
    /// [`Self::read_all_records`] applies to current-state slices. Tombstone
    /// records themselves (and retraction events) resolve normally — active
    /// tombstones are part of the current view and the audit trail.
    ///
    /// Direct-lookup read surfaces (the daemon's `GET /v1/records/{id}` and
    /// the `get_records` query verb) must use this method so a retracted
    /// record cannot be fetched by anyone who still knows its handle.
    /// Write-path verification and internal existence checks keep using
    /// [`Self::read_back`], which reads physical latest state regardless of
    /// tombstones.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded store cannot perform read-back or
    /// the caller-supplied deadline expires.
    pub(crate) fn read_back_current_until(
        &self,
        record_id: &str,
        deadline: Option<Instant>,
    ) -> AdapterResult<Option<GraphRecord>> {
        let record = match self.read_back_until(record_id, deadline)? {
            None => self.read_back_changed_in(record_id),
            found => found,
        };
        let Some(record) = record else {
            return Ok(None);
        };
        if !matches!(record, GraphRecord::Tombstone { .. })
            && self.active_deleted_ids()?.contains(record_id)
        {
            return Ok(None);
        }
        Ok(Some(record))
    }

    #[cfg(test)]
    pub(crate) fn node_observation_count_for_test(&self, record_id: &str) -> usize {
        self.node_lookup.candidate_count(record_id)
    }

    #[cfg(test)]
    pub(crate) fn edge_observation_count_for_test(&self, record_id: &str) -> usize {
        let mut count = 0;
        for node_id in self.view_node_ids() {
            for edge_id in self.view_outgoing_edges(node_id) {
                if self
                    .view_edge(edge_id)
                    .ok()
                    .and_then(|edge| {
                        edge.get_property("codegraph_id")
                            .and_then(::aletheiadb::PropertyValue::as_str)
                            .map(str::to_owned)
                    })
                    .as_deref()
                    == Some(record_id)
                {
                    count += 1;
                }
            }
        }
        count
    }

    /// Forces the schema version of the latest node for a given record ID.
    /// Used only for testing.
    ///
    /// # Errors
    ///
    /// Returns an error if the node cannot be found or if updating the node fails.
    pub fn force_latest_node_schema_version_for_test(
        &self,
        record_id: &str,
        schema_version: u32,
    ) -> AdapterResult<()> {
        let node_id = self
            .node_lookup
            .latest_node(record_id)
            .ok_or_else(|| read_back_error(record_id, "test fixture node is not indexed"))?;
        let properties = ::aletheiadb::PropertyMapBuilder::new()
            .insert("schema_version", i64::from(schema_version))
            .build();
        self.db
            .write(|tx| tx.update_node(node_id, properties))
            .map_err(|error| AdapterError::Rejected {
                record_id: record_id.to_owned(),
                message: error.to_string(),
            })
    }

    pub(crate) fn expected_record_state(
        &self,
        record: &GraphRecord,
    ) -> AdapterResult<ExpectedRecordState> {
        if let Some(state) = self.history_record_state(record)? {
            return Ok(state);
        }
        match record {
            GraphRecord::Node { id, temporal, .. } => {
                if let Some(temporal) = temporal {
                    let Some(temporal_key) = temporal_read_key_from_metadata(id, temporal) else {
                        return self.compare_latest_record(record);
                    };
                    if let Some(node_id) = self.node_lookup.node_for_observation(id, &temporal_key)
                    {
                        return self.compare_node_record(id, node_id, record);
                    }
                    return Ok(ExpectedRecordState::Missing);
                }
                self.compare_latest_record(record)
            }
            GraphRecord::Edge { id, .. } => self.compare_edge_record(id, record),
            GraphRecord::Tombstone { .. } => self.compare_latest_record(record),
        }
    }

    /// Returns true if the embedded graph contains a Repository -> File -> Symbol path.
    ///
    /// # Errors
    ///
    /// Returns an error if an embedded read operation fails.
    pub fn has_repository_file_symbol_path(&self, repository_id: &str) -> AdapterResult<bool> {
        let Some(repo_node_id) = self.lookup_node_id_by_codegraph_id(repository_id) else {
            return Ok(false);
        };

        for contains_edge_id in self.view_outgoing_edges_with_label(repo_node_id, "CONTAINS") {
            let file_node_id = self.db.get_edge_target(contains_edge_id).map_err(|error| {
                AdapterError::ReadBack {
                    record_id: repository_id.to_owned(),
                    message: error.to_string(),
                }
            })?;
            for defines_edge_id in self.view_outgoing_edges_with_label(file_node_id, "DEFINES") {
                let symbol_node_id = self.db.get_edge_target(defines_edge_id).map_err(|error| {
                    AdapterError::ReadBack {
                        record_id: repository_id.to_owned(),
                        message: error.to_string(),
                    }
                })?;
                let symbol =
                    self.view_node(symbol_node_id)
                        .map_err(|error| AdapterError::ReadBack {
                            record_id: repository_id.to_owned(),
                            message: error.to_string(),
                        })?;
                if symbol.get_property("kind").and_then(|value| value.as_str()) == Some("Symbol") {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Returns the codegraph IDs of all live `Repository` nodes, sorted.
    ///
    /// # Errors
    ///
    /// Returns an error if an embedded read operation fails.
    pub fn stored_repository_ids(&self) -> AdapterResult<Vec<String>> {
        let tombstoned = self.active_deleted_ids()?;
        Ok(self
            .live_repositories(&tombstoned)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    /// Returns the codegraph IDs of all `Repository` nodes with `identity_source = local_path`.
    ///
    /// # Errors
    ///
    /// Returns an error if an embedded read operation fails.
    pub fn stored_local_path_repository_ids(&self) -> AdapterResult<Vec<String>> {
        let tombstoned = self.active_deleted_ids()?;
        Ok(Self::local_path_ids(self.live_repositories(&tombstoned)?))
    }

    /// The facts the daemon checks before each write to a shared store: the
    /// live `Repository` IDs, those of them with a local-path identity, and
    /// whether the store holds a record outside the codegraph domain.
    ///
    /// One pass for all three, with one read of the active tombstones.
    /// [`Self::stored_repository_ids`], [`Self::stored_local_path_repository_ids`]
    /// and [`Self::has_non_codegraph_records`] each answer one of them.
    ///
    /// # Errors
    ///
    /// Returns an error if an embedded read operation fails.
    pub fn shared_store_facts(&self) -> AdapterResult<SharedStoreFacts> {
        let tombstoned = self.active_deleted_ids()?;
        let repositories = self.live_repositories(&tombstoned)?;
        let repository_ids = repositories.iter().map(|(id, _)| id.clone()).collect();
        Ok(SharedStoreFacts {
            repository_ids,
            local_path_repository_ids: Self::local_path_ids(repositories),
            has_non_codegraph_records: self.has_non_codegraph_records_given(&tombstoned)?,
        })
    }

    /// Every live `Repository` record with its identity payload, sorted by
    /// ID.
    ///
    /// Starts from the label index of `AletheiaDB` (the node label is the
    /// kind), so it reads the few `Repository` nodes, not every node. The
    /// walk over every node ID it replaces read each node back, twice per
    /// daemon write: a second and more on a store of 140,000 records.
    fn live_repositories(
        &self,
        tombstoned: &std::collections::BTreeSet<String>,
    ) -> AdapterResult<Vec<(String, Option<Box<crate::ir::RepositoryIdentityPayload>>)>> {
        let mut candidates = std::collections::BTreeSet::new();
        for node_id in self
            .db
            .scan_nodes_by_label(node_label(NodeKind::Repository))
        {
            let Ok(node) = self.view_node(node_id) else {
                // Not visible in this view.
                continue;
            };
            if let Some(record_id) = optional_str_property(
                "live_repositories",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )? {
                candidates.insert(record_id);
            }
        }
        let mut repositories = Vec::new();
        for record_id in candidates {
            if tombstoned.contains(record_id.as_str()) || !self.node_lookup.contains(&record_id) {
                continue;
            }
            // The latest version decides, as in a walk over every ID.
            if let Some(GraphRecord::Node {
                kind: NodeKind::Repository,
                repository_identity,
                ..
            }) = self.read_back(&record_id)?
            {
                repositories.push((record_id, repository_identity));
            }
        }
        Ok(repositories)
    }

    /// The windows of the bounded history replays stored for
    /// `repository_id`, oldest write first. Empty for a store with full
    /// history or none.
    ///
    /// Reads only the few `HistoryReplayWindow` nodes, through the label
    /// index.
    ///
    /// # Errors
    ///
    /// Returns an error if an embedded read operation fails.
    pub fn history_replay_windows(
        &self,
        repository_id: &str,
    ) -> AdapterResult<Vec<crate::ir::HistoryReplayWindowPayload>> {
        let tombstoned = self.active_deleted_ids()?;
        let mut windows = BTreeMap::new();
        for node_id in self
            .db
            .scan_nodes_by_label(node_label(NodeKind::HistoryReplayWindow))
        {
            let Ok(node) = self.view_node(node_id) else {
                // Not visible in this view.
                continue;
            };
            let Some(record_id) = optional_str_property(
                "history_replay_windows",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )?
            else {
                continue;
            };
            if tombstoned.contains(record_id.as_str()) {
                continue;
            }
            let record = self.read_node_record(&record_id, node_id)?;
            if let Some(window) = record.history_replay_window()
                && crate::history::history_replay_window_id(repository_id, window) == record_id
            {
                let seq = self.node_write_seq("history_replay_windows", node_id)?;
                windows.insert((seq, record_id), window.clone());
            }
        }
        Ok(windows.into_values().collect())
    }

    /// The IDs among `repositories` whose identity is local, missing, or
    /// does not match the ID.
    fn local_path_ids(
        repositories: Vec<(String, Option<Box<crate::ir::RepositoryIdentityPayload>>)>,
    ) -> Vec<String> {
        repositories
            .into_iter()
            .filter(|(record_id, identity)| {
                identity.as_deref().is_none_or(|payload| {
                    identity_payload_is_local(payload)
                        || !repository_id_matches_payload(record_id, payload)
                })
            })
            .map(|(record_id, _)| record_id)
            .collect()
    }

    /// Returns the set of record IDs that have active (non-stale) tombstones.
    fn active_deleted_ids(&self) -> AdapterResult<std::collections::BTreeSet<String>> {
        let mut deleted = std::collections::BTreeSet::new();
        for &tombstone_node_id in self.tombstone_ids.values() {
            let node = self
                .view_node(tombstone_node_id)
                .map_err(|e| read_back_error("active_deleted_ids", e.to_string()))?;
            let Some(deleted_id) = optional_str_property(
                "active_deleted_ids",
                "deleted_id",
                node.get_property("deleted_id"),
            )?
            else {
                continue;
            };
            let tombstone_id = optional_str_property(
                "active_deleted_ids",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )?;
            if !self.tombstone_node_is_stale(
                tombstone_node_id,
                &deleted_id,
                tombstone_id.is_some_and(|id| is_eviction_tombstone_id(&id, &deleted_id)),
            ) {
                deleted.insert(deleted_id);
            }
        }
        Ok(deleted)
    }

    /// Returns the set of record IDs whose ACTIVE tombstone is a
    /// repository-eviction tombstone (issue #472).
    ///
    /// Mirrors [`Self::active_deleted_ids`] but keeps only self-verifying
    /// eviction tombstones: the stored tombstone record's own ID must equal
    /// `repo_evict::eviction_tombstone_id(deleted_id)` recomputed from its
    /// target — no schema field, no summary marker. Ordinary `forget`
    /// tombstones are excluded so they keep the issue #231 temporal exemption.
    /// A tombstone superseded by a later write of its target (stale) suppresses
    /// nothing, so re-ingest revives the ID under latest-write-wins.
    fn active_eviction_tombstoned_ids(&self) -> AdapterResult<std::collections::BTreeSet<String>> {
        let mut suppressed = std::collections::BTreeSet::new();
        for &tombstone_node_id in self.tombstone_ids.values() {
            let node = self
                .view_node(tombstone_node_id)
                .map_err(|e| read_back_error("active_eviction_tombstoned_ids", e.to_string()))?;
            let Some(tombstone_id) = optional_str_property(
                "active_eviction_tombstoned_ids",
                "codegraph_id",
                node.get_property("codegraph_id"),
            )?
            else {
                continue;
            };
            let Some(deleted_id) = optional_str_property(
                "active_eviction_tombstoned_ids",
                "deleted_id",
                node.get_property("deleted_id"),
            )?
            else {
                continue;
            };
            if is_eviction_tombstone_id(&tombstone_id, &deleted_id)
                && !self.tombstone_node_is_stale(tombstone_node_id, &deleted_id, true)
            {
                suppressed.insert(deleted_id);
            }
        }
        Ok(suppressed)
    }

    /// Returns true when the physical tombstone at `tombstone_node_id` no
    /// longer suppresses `deleted_id` because a newer write of that record
    /// supersedes it.
    ///
    /// Only a current-state write does. A commit observation says what one
    /// commit held, not what the code holds now, so replaying history after a
    /// deletion must not bring the deleted edge back (issue #714). A
    /// repository-eviction tombstone also hides commit observations, so for
    /// `is_eviction` a later one of those supersedes it too.
    fn tombstone_node_is_stale(
        &self,
        tombstone_node_id: ::aletheiadb::NodeId,
        deleted_id: &str,
        is_eviction: bool,
    ) -> bool {
        // Tombstone is stale if the node record was re-ingested after it (higher NodeId).
        let node_stale = self
            .node_lookup
            .non_temporal_node(deleted_id)
            .is_some_and(|live_node_id| live_node_id > tombstone_node_id);
        // Tombstone is stale if an edge with the same codegraph_id was written AFTER the
        // tombstone (higher egregore_seq). Using seq rather than a simple count correctly
        // handles updates: an edge that was re-written before being tombstoned has a higher
        // write count but a lower seq than the tombstone, so the tombstone is not stale.
        //
        // Four cases based on whether seq metadata is present:
        //   (edge_seq, tombstone_seq): comparison
        //   (Some(e), Some(t)):        e > t   — compare directly
        //   (Some(e), None):           true    — edge written after upgrade ⇒ newer than tombstone
        //   (None, Some(_)):           false   — edge written before upgrade ⇒ older than tombstone
        //   (None, None):              legacy  — fall back to count-based duplicate detection
        let tombstone_seq = self.tombstone_node_seqs.get(&tombstone_node_id).copied();
        let edge_seqs = self.edge_ids_by_record.seqs(deleted_id);
        let edge_seq = if is_eviction {
            edge_seqs.any()
        } else {
            edge_seqs.current_state()
        };
        let edge_stale = match (edge_seq, tombstone_seq) {
            (Some(es), Some(ts)) => es > ts,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => self
                .legacy_edge_counts
                .get(deleted_id)
                .is_some_and(|&count| count > 1),
        };
        node_stale || edge_stale
    }

    /// Returns true when the tombstone record stored under
    /// `tombstone_record_id` is stale: a newer write of its deleted ID
    /// supersedes it, so it no longer suppresses anything.
    fn stored_tombstone_is_stale(&self, tombstone_record_id: &str) -> AdapterResult<bool> {
        let Some(&tombstone_node_id) = self.tombstone_ids.get(tombstone_record_id) else {
            return Ok(false);
        };
        let node = self
            .view_node(tombstone_node_id)
            .map_err(|e| read_back_error(tombstone_record_id, e.to_string()))?;
        let Some(deleted_id) = optional_str_property(
            tombstone_record_id,
            "deleted_id",
            node.get_property("deleted_id"),
        )?
        else {
            return Ok(false);
        };
        Ok(self.tombstone_node_is_stale(
            tombstone_node_id,
            &deleted_id,
            is_eviction_tombstone_id(tombstone_record_id, &deleted_id),
        ))
    }

    /// Whether an active repository-eviction tombstone hides `record_id`.
    fn is_actively_evicted(&self, record_id: &str) -> bool {
        self.tombstone_ids
            .get(&crate::repo_evict::eviction_tombstone_id(record_id).0)
            .is_some_and(|&node_id| !self.tombstone_node_is_stale(node_id, record_id, true))
    }

    /// Whether `record`, already stored byte for byte, must be written again
    /// because a tombstone hides the stored copy.
    ///
    /// `deleted` is [`Self::active_deleted_ids`]. A commit observation is
    /// hidden by an eviction only: under any other tombstone it stays
    /// readable, so writing it again would only add a duplicate on every
    /// ingest (issue #714).
    fn needs_revival(&self, record: &GraphRecord, deleted: &BTreeSet<String>) -> bool {
        deleted.contains(record.id())
            && (!is_commit_stamped(record) || self.is_actively_evicted(record.id()))
    }

    /// [`Self::needs_revival`] for one record, without a set at hand.
    fn needs_revival_now(&self, record: &GraphRecord) -> AdapterResult<bool> {
        if is_commit_stamped(record) {
            return Ok(self.is_actively_evicted(record.id()));
        }
        Ok(self.active_deleted_ids()?.contains(record.id()))
    }

    /// Returns true if the store contains any records whose ID does not start with `codegraph:`.
    ///
    /// Scans both node and edge records; edge records are not indexed in `node_lookup`
    /// but may carry `agent_memory:v1:` IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if an embedded read or edge operation fails.
    pub fn has_non_codegraph_records(&self) -> AdapterResult<bool> {
        let tombstoned = self.active_deleted_ids()?;
        self.has_non_codegraph_records_given(&tombstoned)
    }

    /// [`Self::has_non_codegraph_records`] over the active tombstones
    /// `tombstoned`, read once by the caller.
    fn has_non_codegraph_records_given(
        &self,
        tombstoned: &std::collections::BTreeSet<String>,
    ) -> AdapterResult<bool> {
        // Check node records (skip tombstoned).
        if self
            .node_lookup
            .record_ids()
            .any(|id| !tombstoned.contains(id) && !id.starts_with("codegraph:"))
        {
            return Ok(true);
        }
        // Check non-stale tombstone records whose own codegraph_id is outside the codegraph:
        // namespace (e.g. agent_memory:v1: tombstones).  A non-stale tombstone is emitted by
        // read_all_records(), so it counts as a live non-codegraph record in the store.
        for (tombstone_record_id, &tombstone_node_id) in &self.tombstone_ids {
            if tombstone_record_id.starts_with("codegraph:") {
                continue;
            }
            let node = self
                .view_node(tombstone_node_id)
                .map_err(|e| read_back_error("has_non_codegraph_records", e.to_string()))?;
            let Some(deleted_id) = optional_str_property(
                "has_non_codegraph_records",
                "deleted_id",
                node.get_property("deleted_id"),
            )?
            else {
                continue;
            };
            // The tombstone is non-stale when its deleted_id appears in the active tombstoned set.
            if tombstoned.contains(deleted_id.as_str()) {
                return Ok(true);
            }
        }
        // Also check edge records (evidence links can carry agent_memory:v1: IDs).
        // `edge_ids_by_record` holds every stored edge by its record ID, so
        // only an edge outside the codegraph domain is read, to see that this
        // view holds it. The walk over every node's edges that this replaces
        // read every edge of a codegraph-only store on each daemon write.
        for (edge_record_id, edge_ids) in self.edge_ids_by_record.iter() {
            if edge_record_id.starts_with("codegraph:") || tombstoned.contains(edge_record_id) {
                continue;
            }
            if !self.visible_edges(edge_ids.to_vec()).is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns true if the embedded graph contains a Commit -> Change -> Symbol path.
    ///
    /// # Errors
    ///
    /// Returns an error if an embedded read operation fails.
    pub fn has_commit_change_symbol_path(&self, commit_id: &str) -> AdapterResult<bool> {
        let Some(commit_node_id) = self.lookup_node_id_by_codegraph_id(commit_id) else {
            return Ok(false);
        };

        for contains_edge_id in self.view_outgoing_edges_with_label(commit_node_id, "CONTAINS") {
            let change_node_id = self.db.get_edge_target(contains_edge_id).map_err(|error| {
                AdapterError::ReadBack {
                    record_id: commit_id.to_owned(),
                    message: error.to_string(),
                }
            })?;
            let change =
                self.view_node(change_node_id)
                    .map_err(|error| AdapterError::ReadBack {
                        record_id: commit_id.to_owned(),
                        message: error.to_string(),
                    })?;
            if change.get_property("kind").and_then(|value| value.as_str()) != Some("Change") {
                continue;
            }

            for changed_edge_id in self.view_incoming_edges_with_label(change_node_id, "CHANGED_IN")
            {
                let symbol_node_id = self.db.get_edge_source(changed_edge_id).map_err(|error| {
                    AdapterError::ReadBack {
                        record_id: commit_id.to_owned(),
                        message: error.to_string(),
                    }
                })?;
                let symbol =
                    self.view_node(symbol_node_id)
                        .map_err(|error| AdapterError::ReadBack {
                            record_id: commit_id.to_owned(),
                            message: error.to_string(),
                        })?;
                if symbol.get_property("kind").and_then(|value| value.as_str()) == Some("Symbol") {
                    return Ok(true);
                }
            }
        }

        Ok(false)
    }
}

impl GraphSink for EmbeddedAletheiaSink {
    fn has_observation_at_commit(&self, record_id: &str, git_commit: &str) -> bool {
        self.node_lookup
            .node_for_commit(record_id, git_commit)
            .is_some()
            || self.history.holds_at(record_id, git_commit)
    }

    fn temporal_observation_count(&self, record_id: &str) -> usize {
        self.node_lookup.candidate_count(record_id) + self.history.observation_count(record_id)
    }

    fn write_record(&mut self, record: &GraphRecord) -> AdapterResult<WriteOutcome> {
        validate_adapter_record_version(record)?;
        let stored = match self.take_history_record(record)? {
            versions::Taken::Held(outcome) => return Ok(outcome),
            versions::Taken::As(stored) => Some(stored),
            versions::Taken::Ordinary => None,
        };
        let record = stored.as_deref().unwrap_or(record);
        match record {
            GraphRecord::Node { .. } => self.write_node(record),
            GraphRecord::Edge { .. } => self.write_edge(record),
            GraphRecord::Tombstone { .. } => self.write_tombstone(record),
        }
    }

    fn read_back(&self, record_id: &str) -> AdapterResult<Option<GraphRecord>> {
        self.read_back_until(record_id, None)
    }

    fn write_and_verify_records(
        &mut self,
        records: &[&GraphRecord],
    ) -> Vec<AdapterResult<WriteOutcome>> {
        if !self.has_versioned_history() {
            return self.write_records_bulk(records);
        }
        self.write_with_versions(records)
    }

    fn verify_record(&self, record: &GraphRecord) -> AdapterResult<()> {
        let Some(handle) = self.record_handles.get(record.id()).copied() else {
            // The write was skipped because `expected_record_state` reported
            // `Matched`. Re-check that exact condition instead of comparing
            // against `read_back`: one stable ID can name several physical
            // versions — the history batch re-emits tree edges with temporal
            // metadata under the same IDs — and `read_back` prefers the
            // temporal variant, which is not necessarily the version that
            // matched. Comparing against it spuriously failed verification
            // for correctly skipped writes on every tree re-ingest that
            // followed a history ingest.
            return match self.expected_record_state(record)? {
                ExpectedRecordState::Matched => Ok(()),
                ExpectedRecordState::Mismatched | ExpectedRecordState::Missing => {
                    Err(AdapterError::ReadBack {
                        record_id: record.id().to_owned(),
                        message: "record missing after write".to_owned(),
                    })
                }
            };
        };

        if self.read_handle(record.id(), handle)? == *record {
            return Ok(());
        }
        // The handle names the last version this sink wrote. One stable ID
        // can name several physical versions, and a long-lived sink (the
        // daemon) keeps handles from earlier batches. So a record the
        // store holds under another version still verifies, through the
        // same `Matched` check a skipped write uses.
        match self.expected_record_state(record)? {
            ExpectedRecordState::Matched => Ok(()),
            ExpectedRecordState::Mismatched | ExpectedRecordState::Missing => {
                Err(AdapterError::ReadBack {
                    record_id: record.id().to_owned(),
                    message: "record mismatch".to_owned(),
                })
            }
        }
    }
}

impl EmbeddedAletheiaSink {
    fn rebuild_lookup_indexes(&mut self) -> AdapterResult<()> {
        for node_id in self.stored_node_ids() {
            self.index_stored_node(node_id, "embedded-store")
                .map_err(|error| name_stored_record(error, "node", node_id.as_u64()))?;
            // Rebuild edge_seqs: track the latest egregore_seq stored on each edge.
            // A higher seq means the edge was written later than something with a lower seq.
            for edge_id in self.stored_edges(self.db.get_outgoing_edges(node_id)) {
                let edge = self
                    .view_edge(edge_id)
                    .map_err(|e| read_back_error("rebuild_lookup_indexes", e.to_string()))?;
                if self.history.note_edge(&edge)? {
                    continue;
                }
                let Some(id) = optional_str_property(
                    "rebuild_lookup_indexes",
                    "codegraph_id",
                    edge.get_property("codegraph_id"),
                )?
                else {
                    continue;
                };
                let id = shared_text(&id);
                self.edge_ids_by_record.push(Arc::clone(&id), edge_id);
                let commit = edge.get_property("git_commit");
                let commit_stamped = commit.is_some();
                if let Some(sha) = commit.and_then(::aletheiadb::PropertyValue::as_str) {
                    self.history.note_about(&id, sha);
                }
                let seq_str = optional_str_property(
                    "rebuild_lookup_indexes",
                    "egregore_seq",
                    edge.get_property("egregore_seq"),
                )?;
                match seq_str.as_deref().and_then(|s| s.parse::<u64>().ok()) {
                    Some(seq) => {
                        self.edge_ids_by_record.note_seq(id, seq, commit_stamped);
                        if seq > self.write_seq {
                            self.write_seq = seq;
                        }
                    }
                    None if commit_stamped => {}
                    None => {
                        // Edge predates egregore_seq; count it for the legacy staleness fallback.
                        *self.legacy_edge_counts.entry(id).or_default() += 1;
                    }
                }
            }
        }
        self.write_seq = self.write_seq.max(self.history.finish_open()?);
        // Second pass: rebuild tombstone_node_seqs from egregore_seq stored on tombstone nodes.
        let tombstone_node_ids: Vec<::aletheiadb::NodeId> =
            self.tombstone_ids.values().copied().collect();
        for tombstone_node_id in tombstone_node_ids {
            let node = self
                .view_node(tombstone_node_id)
                .map_err(|e| read_back_error("rebuild_lookup_indexes", e.to_string()))?;
            let Some(seq_str) = optional_str_property(
                "rebuild_lookup_indexes",
                "egregore_seq",
                node.get_property("egregore_seq"),
            )?
            else {
                continue;
            };
            if let Ok(seq) = seq_str.parse::<u64>() {
                self.tombstone_node_seqs.insert(tombstone_node_id, seq);
                if seq > self.write_seq {
                    self.write_seq = seq;
                }
            }
        }
        Ok(())
    }

    fn index_stored_node(
        &mut self,
        node_id: ::aletheiadb::NodeId,
        error_record_id: &str,
    ) -> AdapterResult<()> {
        let node = self
            .view_node(node_id)
            .map_err(|error| read_back_error(error_record_id, error.to_string()))?;
        if self.history.note_node(&node)? {
            return Ok(());
        }
        let Some(record_id) = optional_str_property(
            error_record_id,
            "codegraph_id",
            node.get_property("codegraph_id"),
        )?
        else {
            return Ok(());
        };
        let record_type = optional_str_property(
            error_record_id,
            "record_type",
            node.get_property("record_type"),
        )?;
        match record_type.as_deref() {
            Some("node") => {
                let temporal_key =
                    temporal_read_key_from_properties(&record_id, |key| node.get_property(key))?;
                if let Some(key) = &temporal_key
                    && let Some(json) = optional_str_property(
                        error_record_id,
                        "history_delta_json",
                        node.get_property("history_delta_json"),
                    )?
                {
                    let payload: crate::ir::HistoryDeltaPayload = serde_json::from_str(&json)
                        .map_err(|e| {
                            read_back_error(&record_id, format!("history_delta_json invalid: {e}"))
                        })?;
                    self.node_lookup
                        .delta_chains
                        .register(&record_id, &key.git_commit, &payload);
                }
                if let Some(key) = &temporal_key {
                    self.history.note_about(&record_id, &key.git_commit);
                }
                self.node_lookup
                    .insert(shared_text(&record_id), node_id, temporal_key);
                // Restore the write-sequence high-water mark so a re-opened store
                // keeps assigning strictly increasing `egregore_seq` to new node
                // writes (matching the edge/tombstone recovery below).
                if let Some(seq) = optional_str_property(
                    error_record_id,
                    "egregore_seq",
                    node.get_property("egregore_seq"),
                )?
                .and_then(|value| value.parse::<u64>().ok())
                    && seq > self.write_seq
                {
                    self.write_seq = seq;
                }
            }
            Some("tombstone") => {
                // A record ID can have several physical tombstone versions
                // (e.g. a retraction tombstone re-issued after its target was
                // revived by a re-ingest). Keep the latest write — highest
                // NodeId, mirroring the non-temporal node index — regardless
                // of storage iteration order, so staleness comparisons see
                // the newest deletion marker after a reopen.
                self.tombstone_ids
                    .entry(record_id)
                    .and_modify(|current| {
                        if node_id > *current {
                            *current = node_id;
                        }
                    })
                    .or_insert(node_id);
            }
            Some(_) | None => {}
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn write_node(&mut self, record: &GraphRecord) -> AdapterResult<WriteOutcome> {
        // Same revive-after-tombstone guard as `write_edge` (#333 Codex round-7):
        // a byte-identical node whose stable ID is actively tombstoned must write
        // a fresh version so the newer NodeId supersedes the tombstone and the
        // current read view surfaces the node again. Without this, an identical
        // re-emit would match and short-circuit, leaving the tombstone latest.
        if self.expected_record_state(record)? == ExpectedRecordState::Matched
            && !self.needs_revival_now(record)?
        {
            #[cfg(feature = "embeddings")]
            self.backfill_embedding_for_matched_node(record)?;
            return Ok(WriteOutcome::Unchanged);
        }
        let prepared = self.prepare_node_write(record);
        let node_id = self
            .db
            .create_node(prepared.label, prepared.properties)
            .map_err(|error| store_error(record.id(), error.to_string()))?;
        self.bookkeep_node_write(record, node_id)?;
        Ok(WriteOutcome::Inserted)
    }

    /// Builds the physical write for a node record without committing it:
    /// assigns the `egregore_seq` stamp and builds the full property map
    /// (including the embedding vector when the sink carries one for the
    /// record). Shared by the per-record write path and the bulk write
    /// path; committing and bookkeeping stay with the caller.
    #[allow(clippy::too_many_lines)]
    fn prepare_node_write(&mut self, record: &GraphRecord) -> PreparedNodeWrite {
        let GraphRecord::Node {
            id,
            kind,
            schema_version,
            repo_relative_path,
            span,
            name,
            language,
            symbol_kind,
            disambiguator,
            visibility,
            signature,
            doc,
            call_context,
            note,
            content_signature,
            route,
            deprecated,
            lint_suppression,
            cfg,
            entry_point,
            role,
            complexity,
            crate_attribution,
            temporal,
            semantic_drift,
            evidence_links,
            repository_identity,
            source_snapshot,
            dependency,
            log,
            scan_coverage,
            history_replay_window,
            history_replay_tip,
            history_delta,
            embedding_model,
            text,
            // Issue #191: decision-only fields, bound for exhaustiveness.
            decision_text,
            rationale_summary,
            superseded_by,
            agent_id,
            agent_kind,
            session_id,
            observed_at,
            ingested_at,
            confidence,
            source_handle,
            redaction_policy_version,
            author_name,
            author_email,
            valid_time,
            valid_time_source,
            entity_id,
            title,
            body_handle,
            source_kind,
            source_external_link_id,
            assignees,
            labels,
            priority,
            parent_task_id,
            ordinal,
            verification_link_id,
            head_sha,
            head_ref,
            base_ref,
            merge_commit_sha,
            merged_at,
            draft,
            system,
            url,
            system_native_id,
            repository_remote,
            discovered_at,
            transaction_time,
            summary,
            domain,
            importer_id,
            importer_version,
            source_artifact_path,
            source_artifact_hash,
            patch_status,
            base_commit,
            unknown_base_reason,
            target_files,
            patch_bytes_hash,
            patch_bytes_size,
            patch_handle,
            validation_summary,
            producer_session_id,
            edit_kind,
            before_hash,
            after_hash,
            rename_to,
            hunk_count,
            linked_patch_id,
            linked_turn_id,
            tool_name,
            tool_kind,
            arguments_summary,
            arguments_handle,
            result_handle,
            produced_evidence_id,
            started_at,
            finished_at,
            failure_kind,
            exit_code,
            turn_index,
            stdout_handle,
            stderr_handle,
            evidence_quality,
            executed_at,
            verification_kind,
            status,
            review_kind,
            review_state,
            in_reply_to_id,
            author,
            diff_hunk_handle,
            review_side,
            review_commit_sha,
            identity_system,
            transition_kind,
            user_context,
            producer,
        } = record
        else {
            unreachable!("write_node called with non-node record");
        };

        // Stamp each physical node write with the store's monotonic write
        // sequence so superseded versions of one stable ID can be ordered by
        // write order on read (the transaction-time resolver breaks equal-
        // transaction-time ties by input order).
        self.write_seq += 1;
        let seq_str = self.write_seq.to_string();
        let mut builder = base_properties(id, "node", *schema_version, summary)
            .insert("kind", kind.as_str())
            .insert("egregore_seq", seq_str.as_str());
        builder = insert_optional(builder, "repo_relative_path", repo_relative_path.as_deref());
        builder = insert_optional(builder, "name", name.as_deref());
        builder = insert_optional(builder, "author_name", author_name.as_deref());
        builder = insert_optional(builder, "author_email", author_email.as_deref());
        builder = insert_optional(builder, "language", language.as_deref());
        builder = insert_optional(builder, "symbol_kind", symbol_kind.as_deref());
        if let Some(disambiguator) = disambiguator {
            builder = builder.insert("disambiguator", disambiguator.to_string().as_str());
        }
        builder = insert_optional(builder, "visibility", visibility.as_deref());
        builder = insert_optional(builder, "signature", signature.as_deref());
        builder = insert_optional(builder, "doc", doc.as_deref());
        builder = insert_optional(builder, "call_context", call_context.as_deref());
        builder = insert_optional(builder, "note", note.as_deref());
        builder = insert_optional(builder, "content_signature", content_signature.as_deref());
        if let Some(route) = route
            && let Ok(json) = serde_json::to_string(route)
        {
            builder = builder.insert("route_json", json.as_str());
        }
        // Deprecation facts (issue #249). Paired with the read at
        // `read_node_record_internal`; the two MUST stay symmetric.
        if let Some(mark) = deprecated
            && let Ok(json) = serde_json::to_string(mark)
        {
            builder = builder.insert("deprecated_json", json.as_str());
        }
        // Lint-suppression facts (issue #227). Paired with the read at
        // `read_node_record_internal`; the two MUST stay symmetric.
        if let Some(facts) = lint_suppression
            && let Ok(json) = serde_json::to_string(facts)
        {
            builder = builder.insert("lint_suppression_json", json.as_str());
        }
        // Conditional-compilation gates (issue #190). Paired with the read
        // at `read_node_record_internal`; the two MUST stay symmetric.
        if let Some(gates) = cfg
            && let Ok(json) = serde_json::to_string(gates)
        {
            builder = builder.insert("cfg_json", json.as_str());
        }
        // Entry-point facts (issue #240). Paired with the read at
        // `read_node_record_internal`; the two MUST stay symmetric.
        if let Some(mark) = entry_point
            && let Ok(json) = serde_json::to_string(mark)
        {
            builder = builder.insert("entry_point_json", json.as_str());
        }
        // Test-vs-production role (issue #238). Paired with the read at
        // `read_node_record_internal`; the two MUST stay symmetric.
        if let Some(role) = role
            && let Ok(json) = serde_json::to_string(role)
        {
            builder = builder.insert("role_json", json.as_str());
        }
        // Structural complexity (issue #162). Paired with the read at
        // `read_node_record_internal`; the two MUST stay symmetric: the
        // read is full structural equality of the reconstructed record, so
        // a written-but-unread property would make every re-ingest write a
        // new physical version forever.
        if let Some(score) = complexity {
            builder = builder.insert("complexity", score.to_string().as_str());
        }
        // Owning-package attribution (issue #117). Paired with the read at
        // `read_node_record_internal`; the two MUST stay symmetric.
        if let Some(attribution) = crate_attribution
            && let Ok(json) = serde_json::to_string(attribution)
        {
            builder = builder.insert("crate_attribution_json", json.as_str());
        }
        builder = insert_temporal(builder, temporal.as_deref());
        builder = insert_semantic_drift(builder, semantic_drift.as_deref());
        builder = insert_optional(builder, "node_valid_time", valid_time.as_deref());
        builder = insert_optional(
            builder,
            "node_valid_time_source",
            valid_time_source.as_deref(),
        );
        builder = insert_optional(builder, "entity_id", entity_id.as_deref());
        builder = insert_optional(builder, "title", title.as_deref());
        if let Some(handle) = body_handle
            && let Ok(json) = serde_json::to_string(handle.as_ref())
        {
            builder = builder.insert("body_handle_json", json.as_str());
        }
        builder = insert_optional(builder, "source_kind", source_kind.as_deref());
        builder = insert_optional(
            builder,
            "source_external_link_id",
            source_external_link_id.as_deref(),
        );
        if let Some(values) = assignees
            && let Ok(json) = serde_json::to_string(values)
        {
            builder = builder.insert("assignees_json", json.as_str());
        }
        if let Some(values) = labels
            && let Ok(json) = serde_json::to_string(values)
        {
            builder = builder.insert("labels_json", json.as_str());
        }
        builder = insert_optional(builder, "priority", priority.as_deref());
        builder = insert_optional(builder, "parent_task_id", parent_task_id.as_deref());
        if let Some(value) = ordinal {
            builder = builder.insert("ordinal", value.to_string().as_str());
        }
        builder = insert_optional(
            builder,
            "verification_link_id",
            verification_link_id.as_deref(),
        );
        // GitHub PR-promoted flat Task fields (issue #333). Plaintext substrate.
        builder = insert_optional(builder, "head_sha", head_sha.as_deref());
        builder = insert_optional(builder, "head_ref", head_ref.as_deref());
        builder = insert_optional(builder, "base_ref", base_ref.as_deref());
        builder = insert_optional(builder, "merge_commit_sha", merge_commit_sha.as_deref());
        builder = insert_optional(builder, "merged_at", merged_at.as_deref());
        if let Some(value) = draft {
            builder = builder.insert("draft", if *value { "true" } else { "false" });
        }
        builder = insert_optional(builder, "system", system.as_deref());
        builder = insert_optional(builder, "url", url.as_deref());
        builder = insert_optional(builder, "system_native_id", system_native_id.as_deref());
        builder = insert_optional(builder, "repository_remote", repository_remote.as_deref());
        builder = insert_optional(builder, "discovered_at", discovered_at.as_deref());
        builder = insert_optional(builder, "transaction_time", transaction_time.as_deref());
        if let Some(span) = span {
            builder = insert_span(builder, *span);
        }
        if let Some(links) = evidence_links
            && let Ok(json) = serde_json::to_string(links)
        {
            builder = builder.insert("evidence_links_json", json.as_str());
        }
        if let Some(identity) = repository_identity
            && let Ok(json) = serde_json::to_string(identity.as_ref())
        {
            builder = builder.insert("repository_identity_json", json.as_str());
        }
        if let Some(snapshot) = source_snapshot
            && let Ok(json) = serde_json::to_string(snapshot.as_ref())
        {
            builder = builder.insert("source_snapshot_json", json.as_str());
        }
        if let Some(payload) = dependency
            && let Ok(json) = serde_json::to_string(payload.as_ref())
        {
            builder = builder.insert("dependency_json", json.as_str());
        }
        if let Some(payload) = log
            && let Ok(json) = serde_json::to_string(payload.as_ref())
        {
            builder = builder.insert("log_json", json.as_str());
        }
        if let Some(payload) = scan_coverage
            && let Ok(json) = serde_json::to_string(payload.as_ref())
        {
            builder = builder.insert("scan_coverage_json", json.as_str());
        }
        // History-replay window summary (issue #256): persisted beside the
        // scan-coverage summary so a windowed store round-trips its window.
        if let Some(payload) = history_replay_window
            && let Ok(json) = serde_json::to_string(payload.as_ref())
        {
            builder = builder.insert("history_replay_window_json", json.as_str());
        }
        // History-replay resume marker (issue #224): persisted beside the
        // window summary so a resumed store round-trips its tip.
        if let Some(payload) = history_replay_tip
            && let Ok(json) = serde_json::to_string(payload.as_ref())
        {
            builder = builder.insert("history_replay_tip_json", json.as_str());
        }
        // Per-commit delta marker: persisted beside the tip so a
        // delta-encoded history store can rebuild each commit's state.
        if let Some(payload) = history_delta
            && let Ok(json) = serde_json::to_string(payload.as_ref())
        {
            builder = builder.insert("history_delta_json", json.as_str());
        }
        // Vector-index embedding-model identity (issue #104): the queryable
        // index's producing model, persisted so `eg query semantic` can prove
        // the query embedder shares the index's vector space.
        if let Some(payload) = embedding_model
            && let Ok(json) = serde_json::to_string(payload.as_ref())
        {
            builder = builder.insert("embedding_model_json", json.as_str());
        }
        builder = insert_optional(builder, "text", text.as_deref());
        // Decision-only fields (issue #191). Paired with the read at
        // `read_node_record_internal`; the two MUST stay symmetric.
        builder = insert_optional(builder, "decision_text", decision_text.as_deref());
        builder = insert_optional(builder, "rationale_summary", rationale_summary.as_deref());
        builder = insert_optional(builder, "superseded_by", superseded_by.as_deref());
        builder = insert_optional(builder, "agent_id", agent_id.as_deref());
        builder = insert_optional(builder, "agent_kind", agent_kind.as_deref());
        builder = insert_optional(builder, "session_id", session_id.as_deref());
        // Use "prov_observed_at" to avoid collision with temporal "observed_at".
        builder = insert_optional(builder, "prov_observed_at", observed_at.as_deref());
        builder = insert_optional(builder, "ingested_at", ingested_at.as_deref());
        builder = insert_optional(builder, "confidence", confidence.as_deref());
        builder = insert_optional(builder, "source_handle", source_handle.as_deref());
        builder = insert_optional(
            builder,
            "redaction_policy_version",
            redaction_policy_version.as_deref(),
        );
        builder = insert_optional(builder, "domain", domain.as_deref());
        builder = insert_optional(builder, "importer_id", importer_id.as_deref());
        builder = insert_optional(builder, "importer_version", importer_version.as_deref());
        builder = insert_optional(
            builder,
            "source_artifact_path",
            source_artifact_path.as_deref(),
        );
        builder = insert_optional(
            builder,
            "source_artifact_hash",
            source_artifact_hash.as_deref(),
        );
        builder = insert_optional(builder, "patch_status", patch_status.as_deref());
        builder = insert_optional(builder, "base_commit", base_commit.as_deref());
        builder = insert_optional(
            builder,
            "unknown_base_reason",
            unknown_base_reason.as_deref(),
        );
        if let Some(files) = target_files
            && let Ok(json) = serde_json::to_string(files)
        {
            builder = builder.insert("target_files_json", json.as_str());
        }
        builder = insert_optional(builder, "patch_bytes_hash", patch_bytes_hash.as_deref());
        if let Some(size) = patch_bytes_size {
            builder = builder.insert("patch_bytes_size", size.to_string().as_str());
        }
        if let Some(handle) = patch_handle
            && let Ok(json) = serde_json::to_string(handle.as_ref())
        {
            builder = builder.insert("patch_handle_json", json.as_str());
        }
        builder = insert_optional(builder, "validation_summary", validation_summary.as_deref());
        builder = insert_optional(
            builder,
            "producer_session_id",
            producer_session_id.as_deref(),
        );
        builder = insert_optional(builder, "edit_kind", edit_kind.as_deref());
        builder = insert_optional(builder, "before_hash", before_hash.as_deref());
        builder = insert_optional(builder, "after_hash", after_hash.as_deref());
        builder = insert_optional(builder, "rename_to", rename_to.as_deref());
        if let Some(count) = hunk_count {
            builder = builder.insert("hunk_count", count.to_string().as_str());
        }
        builder = insert_optional(builder, "linked_patch_id", linked_patch_id.as_deref());
        builder = insert_optional(builder, "linked_turn_id", linked_turn_id.as_deref());
        builder = insert_optional(builder, "tool_name", tool_name.as_deref());
        builder = insert_optional(builder, "tool_kind", tool_kind.as_deref());
        builder = insert_optional(builder, "arguments_summary", arguments_summary.as_deref());
        if let Some(handle) = arguments_handle
            && let Ok(json) = serde_json::to_string(handle.as_ref())
        {
            builder = builder.insert("arguments_handle_json", json.as_str());
        }
        if let Some(handle) = result_handle
            && let Ok(json) = serde_json::to_string(handle.as_ref())
        {
            builder = builder.insert("result_handle_json", json.as_str());
        }
        builder = insert_optional(
            builder,
            "produced_evidence_id",
            produced_evidence_id.as_deref(),
        );
        builder = insert_optional(builder, "started_at", started_at.as_deref());
        builder = insert_optional(builder, "finished_at", finished_at.as_deref());
        builder = insert_optional(builder, "failure_kind", failure_kind.as_deref());
        if let Some(code) = exit_code {
            builder = builder.insert("exit_code", code.to_string().as_str());
        }
        if let Some(idx) = turn_index {
            builder = builder.insert("turn_index", idx.to_string().as_str());
        }
        if let Some(handle) = stdout_handle
            && let Ok(json) = serde_json::to_string(handle.as_ref())
        {
            builder = builder.insert("stdout_handle_json", json.as_str());
        }
        if let Some(handle) = stderr_handle
            && let Ok(json) = serde_json::to_string(handle.as_ref())
        {
            builder = builder.insert("stderr_handle_json", json.as_str());
        }
        builder = insert_optional(builder, "evidence_quality", evidence_quality.as_deref());
        builder = insert_optional(builder, "executed_at", executed_at.as_deref());
        builder = insert_optional(builder, "verification_kind", verification_kind.as_deref());
        builder = insert_optional(builder, "status", status.as_deref());
        builder = insert_optional(builder, "review_kind", review_kind.as_deref());
        builder = insert_optional(builder, "review_state", review_state.as_deref());
        builder = insert_optional(builder, "in_reply_to_id", in_reply_to_id.as_deref());
        builder = insert_optional(builder, "author", author.as_deref());
        if let Some(handle) = diff_hunk_handle
            && let Ok(json) = serde_json::to_string(handle.as_ref())
        {
            builder = builder.insert("diff_hunk_handle_json", json.as_str());
        }
        builder = insert_optional(builder, "review_side", review_side.as_deref());
        builder = insert_optional(builder, "review_commit_sha", review_commit_sha.as_deref());
        builder = insert_optional(builder, "identity_system", identity_system.as_deref());
        builder = insert_optional(builder, "transition_kind", transition_kind.as_deref());
        if !user_context.is_empty()
            && let Ok(json) = serde_json::to_string(user_context)
        {
            builder = builder.insert("user_context_json", json.as_str());
        }
        if let Some(p) = producer
            && let Ok(json) = serde_json::to_string(p)
        {
            builder = builder.insert("producer_json", json.as_str());
        }
        #[cfg(feature = "embeddings")]
        if let Some(vector) = self.embedding_for_node_write(record) {
            builder = builder.insert_vector("embedding", &vector);
        }

        PreparedNodeWrite {
            label: node_label(*kind),
            properties: share_strings(&builder.build()),
        }
    }

    /// Post-commit bookkeeping for a created node: verifies the stored
    /// `codegraph_id` and registers the record in the lookup index and the
    /// handle map. Shared by the per-record and bulk write paths.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::ReadBack`] when the created node cannot be
    /// read back or carries a different `codegraph_id`.
    fn bookkeep_node_write(
        &mut self,
        record: &GraphRecord,
        node_id: ::aletheiadb::NodeId,
    ) -> AdapterResult<()> {
        let id = record.id().to_owned();
        let node = self
            .view_node(node_id)
            .map_err(|error| AdapterError::ReadBack {
                record_id: id.clone(),
                message: error.to_string(),
            })?;
        if node
            .get_property("codegraph_id")
            .and_then(|value| value.as_str())
            != Some(id.as_str())
        {
            return Err(AdapterError::ReadBack {
                record_id: id,
                message: "embedded node codegraph_id mismatch".to_owned(),
            });
        }

        let temporal_key = temporal_read_key_from_properties(&id, |key| node.get_property(key))?;
        if let (Some(key), Some(payload)) = (&temporal_key, record.history_delta()) {
            self.node_lookup
                .delta_chains
                .register(&id, &key.git_commit, payload);
        }
        let id = shared_text(&id);
        self.node_lookup
            .insert(Arc::clone(&id), node_id, temporal_key);
        self.record_handles.insert(id, StoredRecord::Node(node_id));
        Ok(())
    }

    #[cfg(feature = "embeddings")]
    fn embedding_for_node_write(&self, record: &GraphRecord) -> Option<Vec<f32>> {
        let key = EmbeddingVectorKey::from_record(record)?;
        if let Some(vector) = self.embedding_vectors.get(&key) {
            return Some(vector.clone());
        }
        self.existing_embedding_for_record(record)
    }

    #[cfg(feature = "embeddings")]
    fn existing_embedding_for_record(&self, record: &GraphRecord) -> Option<Vec<f32>> {
        let GraphRecord::Node { id, temporal, .. } = record else {
            return None;
        };
        let node_id = self.node_id_for_observation(id, temporal.as_deref())?;
        self.view_node(node_id)
            .ok()?
            .get_property("embedding")
            .and_then(::aletheiadb::PropertyValue::as_vector)
            .map(<[f32]>::to_vec)
    }

    /// Returns the embedding vector the store holds for `record`, if any
    /// (issue #163).
    ///
    /// Recall-time observation collapse reuses the existing vector index
    /// instead of re-embedding text: the pairwise cosine test reads each
    /// candidate's stored vector through this accessor. Read-only: it
    /// performs no writes, triggers no backfill, and creates no index
    /// entries — `None` (never embedded, or an unvectorized record) is a
    /// normal outcome the caller must handle by failing closed.
    #[cfg(feature = "embeddings")]
    #[must_use]
    pub fn stored_embedding_vector(&self, record: &GraphRecord) -> Option<Vec<f32>> {
        let GraphRecord::Node { id, temporal, .. } = record else {
            return None;
        };
        // A delta-encoded history read back through `read_all_records` holds
        // copies of an unchanged record stamped with commits it has no
        // physical node at; those copies share the vector of the version
        // live at their commit.
        let node_id = self
            .node_id_for_observation(id, temporal.as_deref())
            .or_else(|| {
                temporal
                    .as_ref()
                    .and_then(|temporal| self.node_lookup.delta_live_node(id, &temporal.git_commit))
            })?;
        self.view_node(node_id)
            .ok()?
            .get_property("embedding")
            .and_then(::aletheiadb::PropertyValue::as_vector)
            .map(<[f32]>::to_vec)
    }

    #[cfg(feature = "embeddings")]
    fn backfill_embedding_for_matched_node(&self, record: &GraphRecord) -> AdapterResult<()> {
        let GraphRecord::Node { id, temporal, .. } = record else {
            return Ok(());
        };
        let Some(key) = EmbeddingVectorKey::from_record(record) else {
            return Ok(());
        };
        let Some(vector) = self.embedding_vectors.get(&key).cloned() else {
            return Ok(());
        };
        let Some(node_id) = self.node_id_for_observation(id, temporal.as_deref()) else {
            return Ok(());
        };

        let node = self
            .view_node(node_id)
            .map_err(|error| read_back_error(id, error.to_string()))?;
        if node
            .get_property("embedding")
            .and_then(::aletheiadb::PropertyValue::as_vector)
            .is_some_and(|existing| existing == vector.as_slice())
        {
            return Ok(());
        }

        let properties = ::aletheiadb::PropertyMapBuilder::new()
            .insert_vector("embedding", &vector)
            .build();
        self.db
            .write(|tx| tx.update_node(node_id, properties))
            .map_err(|error| AdapterError::Rejected {
                record_id: id.clone(),
                message: error.to_string(),
            })?;

        let node = self
            .view_node(node_id)
            .map_err(|error| read_back_error(id, error.to_string()))?;
        if node
            .get_property("embedding")
            .and_then(::aletheiadb::PropertyValue::as_vector)
            != Some(vector.as_slice())
        {
            return Err(AdapterError::ReadBack {
                record_id: id.clone(),
                message: "embedded node embedding was not persisted".to_owned(),
            });
        }
        Ok(())
    }

    /// One node selected for re-embedding: the node already carries a
    /// persisted `embedding` vector, which is exactly the previously-embedded
    /// set (issue #167).
    ///
    /// The fixed #104 identity record is excluded even if it ever carried a
    /// vector: it has no embeddable text (its kind is never an embedding
    /// candidate), and re-embedding supersedes it via the identity patch in
    /// [`reembed_commit`], not via a vector replacement.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] when a candidate's vector property
    /// cannot be decoded.
    #[cfg(feature = "embeddings")]
    pub fn reembed_candidate_nodes(&self) -> AdapterResult<Vec<ReembedNode>> {
        let identity_id = crate::embeddings::embedding_index_identity_id();
        // Physical observations: a rebuilt per-commit copy has no node of its
        // own to carry a vector.
        let records = self.read_all_records_physical()?;
        let mut nodes = Vec::new();
        for record in &records {
            let GraphRecord::Node { id, temporal, .. } = record else {
                continue;
            };
            if id == &identity_id {
                continue;
            }
            let Some(node_id) = self.node_id_for_observation(id, temporal.as_deref()) else {
                continue;
            };
            let node = self
                .view_node(node_id)
                .map_err(|error| read_back_error(id, error.to_string()))?;
            let Some(vector) = node
                .get_property("embedding")
                .and_then(::aletheiadb::PropertyValue::as_vector)
            else {
                continue;
            };
            let Some(vector_key) = crate::embeddings::EmbeddingVectorKey::from_record(record)
            else {
                continue;
            };
            nodes.push(ReembedNode {
                record_id: id.clone(),
                vector_key,
                node_id,
                vector_dim: vector.len(),
            });
        }
        // Deterministic order: record ID ascending, mirroring the candidate
        // ordering in `crate::embeddings::embedding_candidates`.
        nodes.sort_by(|left, right| left.record_id.cmp(&right.record_id));
        Ok(nodes)
    }

    /// Reads every persisted `embedding` vector, keyed by record ID, in
    /// deterministic (record-ID ascending) order.
    ///
    /// This is an introspection helper for issue #167 verification: it lets a
    /// test prove the stored vectors are all at the target dimension with no
    /// mixed vector spaces, and byte-identical across deterministic runs.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] when a vector property cannot be
    /// decoded.
    #[cfg(feature = "embeddings")]
    pub fn read_persisted_vectors(&self) -> AdapterResult<Vec<(String, Vec<f32>)>> {
        let mut vectors = Vec::new();
        for node in self.reembed_candidate_nodes()? {
            let stored = self
                .view_node(node.node_id)
                .map_err(|error| read_back_error(&node.record_id, error.to_string()))?;
            let Some(vector) = stored
                .get_property("embedding")
                .and_then(::aletheiadb::PropertyValue::as_vector)
            else {
                return Err(AdapterError::Rejected {
                    record_id: node.record_id,
                    message: "node lost its embedding vector".to_owned(),
                });
            };
            vectors.push((node.record_id, vector.to_vec()));
        }
        Ok(vectors)
    }

    /// Commits a re-embedding in ONE transaction: every node's `embedding`
    /// property is replaced and the fixed identity record is superseded with
    /// the target model's identity (issue #167).
    ///
    /// Single-transaction is the whole point: a crash can never leave the
    /// store with identity B and vectors A (or the reverse), the two states
    /// that would silently misrank. Every vector is validated against the
    /// target dimension BEFORE the transaction opens, so a dimension slip
    /// fails closed without touching the store.
    ///
    /// Returns the number of node vectors replaced.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] when the store has no #104
    /// identity record, when any vector's dimension differs from the
    /// target's, or when the transaction fails (it is rolled back).
    #[cfg(feature = "embeddings")]
    pub fn reembed_commit(
        &self,
        updates: &[ReembedVectorUpdate],
        target_model: &EmbeddingModel,
    ) -> AdapterResult<usize> {
        for update in updates {
            if update.vector.len() != target_model.dim as usize {
                return Err(AdapterError::Rejected {
                    record_id: update.record_id.clone(),
                    message: format!(
                        "re-embed vector for {} has {} dimensions but the target model {} has {}; \
                         refusing before any write",
                        update.record_id,
                        update.vector.len(),
                        target_model.name,
                        target_model.dim,
                    ),
                });
            }
        }
        let identity_id = crate::embeddings::embedding_index_identity_id();
        let identity_node_id = self
            .node_id_for_observation(&identity_id, None)
            .ok_or_else(|| AdapterError::Rejected {
                record_id: identity_id.clone(),
                message: "re-embed requires the #104 identity record; \
                              the store was never --embed'ed under a recorded model"
                    .to_owned(),
            })?;
        let identity_patch = reembed_identity_patch(target_model)?;

        self.db
            .write(|tx| {
                for update in updates {
                    let properties = ::aletheiadb::PropertyMapBuilder::new()
                        .insert_vector("embedding", &update.vector)
                        .build();
                    tx.update_node(update.node_id, properties)?;
                }
                tx.update_node(identity_node_id, identity_patch)?;
                Ok::<(), ::aletheiadb::Error>(())
            })
            .map_err(|error| AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: format!("re-embed transaction failed and was rolled back: {error}"),
            })?;
        Ok(updates.len())
    }

    /// Rebuilds the `embedding` vector index at `dimensions` from the node
    /// vector properties currently in the store (issue #167).
    ///
    /// This is the dimension-change path: after [`remove_persisted_vector_index`]
    /// deleted the old-dimension artifacts and [`reembed_commit`] replaced
    /// every node vector, the fresh index is backfilled from those vectors.
    /// `enable_vector_index` alone would create an EMPTY index (upstream
    /// documents the overwrite footgun); `rebuild_vector_index` backfills.
    /// Returns the number of node vectors indexed.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] when `dimensions` is zero or the
    /// index rebuild fails.
    #[cfg(feature = "embeddings")]
    pub fn reembed_rebuild_vector_index(&self, dimensions: usize) -> AdapterResult<usize> {
        if dimensions == 0 {
            return Err(AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: "embedding vector dimensions must be greater than zero".to_owned(),
            });
        }
        let config = ::aletheiadb::index::vector::hnsw::HnswConfig {
            dimensions,
            metric: ::aletheiadb::index::vector::DistanceMetric::Cosine,
            ..Default::default()
        };
        self.db
            .rebuild_vector_index(EMBEDDING_INDEX_PROPERTY, config)
            .map_err(|error| AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: error.to_string(),
            })
    }

    #[cfg(feature = "embeddings")]
    fn node_id_for_observation(
        &self,
        record_id: &str,
        temporal: Option<&TemporalMetadata>,
    ) -> Option<::aletheiadb::NodeId> {
        if let Some(temporal) = temporal
            && let Some(temporal_key) = temporal_read_key_from_metadata(record_id, temporal)
            && let Some(node_id) = self
                .node_lookup
                .node_for_observation(record_id, &temporal_key)
        {
            return Some(node_id);
        }
        if temporal.is_some() {
            None
        } else {
            self.node_lookup.latest_node(record_id)
        }
    }

    fn write_tombstone(&mut self, record: &GraphRecord) -> AdapterResult<WriteOutcome> {
        // A byte-identical tombstone is only a no-op while the stored copy is
        // still active. Once a newer write of the deleted ID supersedes it
        // (a revived record), re-issuing the same tombstone must land as a
        // fresh write so the deletion becomes the latest write again — this
        // is what the `eg forget` repair path relies on (issue #231).
        if self.expected_record_state(record)? == ExpectedRecordState::Matched
            && !self.stored_tombstone_is_stale(record.id())?
        {
            return Ok(WriteOutcome::Unchanged);
        }
        let prepared = self.prepare_tombstone_write(record);
        let node_id = self
            .db
            .create_node(
                crate::schema_constraints::TOMBSTONE_LABEL,
                prepared.properties,
            )
            .map_err(|error| AdapterError::Rejected {
                record_id: record.id().to_owned(),
                message: error.to_string(),
            })?;
        self.bookkeep_tombstone_write(record, node_id, prepared.seq)?;
        Ok(WriteOutcome::Inserted)
    }

    /// Builds the physical write for a tombstone record without committing
    /// it. Shared by the per-record write path and the bulk write path.
    fn prepare_tombstone_write(&mut self, record: &GraphRecord) -> PreparedTombstoneWrite {
        let GraphRecord::Tombstone {
            id,
            schema_version,
            deleted_id,
            summary,
            producer,
        } = record
        else {
            unreachable!("write_tombstone called with non-tombstone record");
        };
        self.write_seq += 1;
        let seq = self.write_seq;
        let seq_str = seq.to_string();
        let mut builder = base_properties(id, "tombstone", *schema_version, summary)
            .insert("deleted_id", deleted_id.as_str())
            .insert("egregore_seq", seq_str.as_str());
        if let Some(p) = producer
            && let Ok(json) = serde_json::to_string(p)
        {
            builder = builder.insert("producer_json", json.as_str());
        }
        let properties = share_strings(&builder.build());
        PreparedTombstoneWrite { properties, seq }
    }

    /// Post-commit bookkeeping for a created tombstone node. Shared by the
    /// per-record and bulk write paths.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::ReadBack`] when the created tombstone node
    /// cannot be read back or carries a different `codegraph_id`.
    fn bookkeep_tombstone_write(
        &mut self,
        record: &GraphRecord,
        node_id: ::aletheiadb::NodeId,
        seq: u64,
    ) -> AdapterResult<()> {
        let id = record.id().to_owned();
        let node = self
            .view_node(node_id)
            .map_err(|error| AdapterError::ReadBack {
                record_id: id.clone(),
                message: error.to_string(),
            })?;
        if node
            .get_property("codegraph_id")
            .and_then(|value| value.as_str())
            != Some(id.as_str())
        {
            return Err(AdapterError::ReadBack {
                record_id: id,
                message: "embedded tombstone codegraph_id mismatch".to_owned(),
            });
        }

        self.tombstone_ids.insert(id, node_id);
        self.tombstone_node_seqs.insert(node_id, seq);
        self.record_handles
            .insert(shared_text(record.id()), StoredRecord::Tombstone(node_id));
        Ok(())
    }

    fn write_edge(&mut self, record: &GraphRecord) -> AdapterResult<WriteOutcome> {
        // A re-emitted edge whose bytes match an existing physical edge is
        // normally a no-op. But when the edge's stable ID is CURRENTLY actively
        // tombstoned, that matching physical edge is being SUPPRESSED by the
        // tombstone; short-circuiting would leave the tombstone the latest event
        // and keep the edge dead (revive-after-tombstone, #333 Codex round-7; cf.
        // the #318 stale-tombstone fix). Force a fresh write so the new
        // observation post-dates the tombstone (higher `egregore_seq`) and the
        // current read view (`read_all_records`) surfaces the edge again. Mirrors
        // the `write_tombstone` staleness short-circuit convention.
        if self.expected_record_state(record)? == ExpectedRecordState::Matched
            && !self.needs_revival_now(record)?
        {
            return Ok(WriteOutcome::Unchanged);
        }

        let GraphRecord::Edge {
            id,
            source,
            target,
            temporal,
            ..
        } = record
        else {
            unreachable!("write_edge called with non-edge record");
        };
        let source_id = self.resolve_node_id(id, source, temporal.as_deref(), "source")?;
        let target_id = self.resolve_node_id(id, target, temporal.as_deref(), "target")?;
        let prepared = self.prepare_edge_write(record);
        let edge_id = self
            .db
            .create_edge(source_id, target_id, &prepared.label, prepared.properties)
            .map_err(|error| AdapterError::Rejected {
                record_id: id.clone(),
                message: error.to_string(),
            })?;
        self.note_created_edge(id, edge_id);
        self.bookkeep_edge_write(record, edge_id, source_id, target_id, prepared.seq)?;
        Ok(WriteOutcome::Inserted)
    }

    /// Builds the physical write for an edge record without committing it:
    /// assigns the `egregore_seq` stamp and builds the full property map.
    /// Endpoint resolution and bookkeeping stay with the caller. Shared by
    /// the per-record write path and the bulk write path.
    fn prepare_edge_write(&mut self, record: &GraphRecord) -> PreparedEdgeWrite {
        let GraphRecord::Edge {
            id,
            schema_version,
            label,
            source,
            target,
            confidence,
            resolution,
            frame_resolution,
            frame_index,
            basis,
            call_site_spans,
            is_exhaustive,
            import_scope,
            temporal,
            summary,
            producer,
        } = record
        else {
            unreachable!("write_edge called with non-edge record");
        };
        self.write_seq += 1;
        let seq = self.write_seq;
        let seq_str = seq.to_string();
        let mut builder = base_properties(id, "edge", *schema_version, summary)
            .insert("label", label.as_str())
            .insert("source_codegraph_id", source.as_str())
            .insert("target_codegraph_id", target.as_str())
            .insert("egregore_seq", seq_str.as_str());
        builder = insert_optional(builder, "confidence", confidence.as_deref());
        builder = insert_optional(
            builder,
            "resolution",
            resolution.map(crate::ir::CallResolution::as_str),
        );
        builder = insert_optional(
            builder,
            "frame_resolution",
            frame_resolution.map(crate::ir::FrameResolution::as_str),
        );
        let frame_index_str = frame_index.map(|i| i.to_string());
        builder = insert_optional(builder, "frame_index", frame_index_str.as_deref());
        builder = insert_optional(
            builder,
            "basis",
            basis.map(crate::ir::CorrelationBasis::as_str),
        );
        // Struct-literal exhaustiveness marker on `CONSTRUCTS` edges (issue #443).
        let is_exhaustive_str = is_exhaustive.map(|value| if value { "true" } else { "false" });
        builder = insert_optional(builder, "is_exhaustive", is_exhaustive_str);
        // Declaring scope of a file-level `IMPORTS` edge (issue #659).
        builder = insert_optional(
            builder,
            "import_scope",
            import_scope.map(crate::ir::ImportScope::as_str),
        );
        // Retained per-call-site spans on resolved `CALLS` edges (issue #462),
        // stored as a JSON array of `SourceSpan`s, mirroring `producer_json`.
        let call_site_spans_json = call_site_spans
            .as_deref()
            .and_then(|spans| serde_json::to_string(spans).ok());
        builder = insert_optional(
            builder,
            "call_site_spans_json",
            call_site_spans_json.as_deref(),
        );
        builder = insert_temporal(builder, temporal.as_deref());
        if let Some(p) = producer
            && let Ok(json) = serde_json::to_string(p)
        {
            builder = builder.insert("producer_json", json.as_str());
        }

        PreparedEdgeWrite {
            label: label.as_str().to_owned(),
            properties: share_strings(&builder.build()),
            seq,
        }
    }

    /// Post-commit bookkeeping for a created edge: verifies the stored
    /// endpoints and registers the handle and write sequence. Shared by the
    /// per-record and bulk write paths.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::ReadBack`] when the created edge's endpoints
    /// cannot be read back or differ from the resolved endpoints.
    fn bookkeep_edge_write(
        &mut self,
        record: &GraphRecord,
        edge_id: ::aletheiadb::EdgeId,
        source_id: ::aletheiadb::NodeId,
        target_id: ::aletheiadb::NodeId,
        seq: u64,
    ) -> AdapterResult<()> {
        let id = record.id().to_owned();
        let stored_source =
            self.db
                .get_edge_source(edge_id)
                .map_err(|error| AdapterError::ReadBack {
                    record_id: id.clone(),
                    message: error.to_string(),
                })?;
        let stored_target =
            self.db
                .get_edge_target(edge_id)
                .map_err(|error| AdapterError::ReadBack {
                    record_id: id.clone(),
                    message: error.to_string(),
                })?;
        if stored_source != source_id || stored_target != target_id {
            return Err(AdapterError::ReadBack {
                record_id: id,
                message: "embedded edge endpoint mismatch".to_owned(),
            });
        }

        let id = shared_text(&id);
        self.record_handles
            .insert(Arc::clone(&id), StoredRecord::Edge(edge_id));
        self.edge_ids_by_record
            .note_seq(id, seq, is_commit_stamped(record));
        Ok(())
    }

    fn resolve_node_id(
        &self,
        edge_id: &str,
        record_id: &str,
        temporal: Option<&TemporalMetadata>,
        endpoint: &str,
    ) -> AdapterResult<::aletheiadb::NodeId> {
        let edge_git_commit = temporal.map(|metadata| metadata.git_commit.as_str());
        // At a commit the versions say what was there.
        if let Some(commit) = edge_git_commit
            && self.history.holds_at(record_id, commit)
            && let Some(node_id) = self.history.node_at(record_id, Some(commit))
        {
            return Ok(node_id);
        }
        let stored = match self.node_lookup.endpoint_node(record_id, edge_git_commit) {
            // The commit that such an edge was resolved at, if any, is on the
            // evidence link of its source (issue #766).
            Err(_) if edge_git_commit.is_none() && names_a_record_not_a_version(edge_id) => {
                self.node_lookup.latest_node(record_id)
            }
            stored => stored.map_err(|message| AdapterError::Rejected {
                record_id: edge_id.to_owned(),
                message: format!("{endpoint} node {record_id} {message}"),
            })?,
        };
        if let Some(node_id) = stored {
            return Ok(node_id);
        }
        if let Some(node_id) = self.history.node_at(record_id, edge_git_commit) {
            return Ok(node_id);
        }

        Err(AdapterError::Rejected {
            record_id: edge_id.to_owned(),
            message: format!("{endpoint} node {record_id} has not been written"),
        })
    }

    /// Commits a chunk of prepared writes in ONE `AletheiaDB` transaction.
    ///
    /// This is the JSONL analog of the upstream bulk importer's chunked
    /// commit (`api::import`'s `commit_node_chunk` / `commit_edge_chunk`,
    /// the mechanism under `nodes_from_csv` / `edges_from_csv`): the whole
    /// chunk flows through a single `db.write` — one WAL batch and one
    /// commit — instead of one transaction per record. Edges whose
    /// endpoints are [`EndpointRef::Deferred`] resolve against nodes
    /// created earlier in the same chunk. On any error the transaction
    /// rolls back, nothing is written, and the caller falls back to
    /// per-record writes for the chunk.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Rejected`] when the transaction fails; the
    /// chunk is rolled back in full.
    fn commit_prepared(
        &self,
        ops: Vec<(usize, PreparedWrite)>,
    ) -> AdapterResult<Vec<(usize, CreatedWrite)>> {
        self.db
            .write(|tx| {
                let mut chunk_nodes: std::collections::HashMap<String, ::aletheiadb::NodeId> =
                    std::collections::HashMap::new();
                let mut created = Vec::with_capacity(ops.len());
                for (position, op) in ops {
                    match op {
                        PreparedWrite::Node {
                            record_id,
                            label,
                            properties,
                        } => {
                            let node_id = tx.create_node(label, properties)?;
                            chunk_nodes.insert(record_id, node_id);
                            created.push((position, CreatedWrite::Node(node_id)));
                        }
                        PreparedWrite::Edge {
                            label,
                            properties,
                            seq,
                            source,
                            target,
                        } => {
                            let resolve = |endpoint: EndpointRef,
                                           chunk_nodes: &std::collections::HashMap<
                                String,
                                ::aletheiadb::NodeId,
                            >| {
                                match endpoint {
                                    EndpointRef::Known(node_id) => Ok(node_id),
                                    EndpointRef::Deferred(record_id) => {
                                        chunk_nodes.get(&record_id).copied().ok_or_else(|| {
                                            ::aletheiadb::Error::other(
                                                "bulk edge endpoint was not created \
                                                     earlier in the chunk",
                                            )
                                        })
                                    }
                                }
                            };
                            let source_id = resolve(source, &chunk_nodes)?;
                            let target_id = resolve(target, &chunk_nodes)?;
                            let edge_id =
                                tx.create_edge(source_id, target_id, &label, properties)?;
                            created.push((
                                position,
                                CreatedWrite::Edge {
                                    edge_id,
                                    source: source_id,
                                    target: target_id,
                                    seq,
                                },
                            ));
                        }
                        PreparedWrite::Tombstone { properties, seq } => {
                            let node_id = tx.create_node(
                                crate::schema_constraints::TOMBSTONE_LABEL,
                                properties,
                            )?;
                            created.push((position, CreatedWrite::Tombstone { node_id, seq }));
                        }
                    }
                }
                Ok::<_, ::aletheiadb::Error>(created)
            })
            .map_err(|error| AdapterError::Rejected {
                record_id: "embedded-store".to_owned(),
                message: format!("bulk chunk transaction failed and was rolled back: {error}"),
            })
    }

    /// Builds the bulk classification edge index: stable record ID → every
    /// physical edge ID carrying it, in storage order. One pass over the
    /// store replaces the per-edge full scan `compare_edge_record`
    /// performs; the bulk driver maintains the index incrementally as
    /// chunks commit, so it stays exact for the whole bulk call.
    ///
    /// # Errors
    ///
    /// Returns an error when an edge cannot be read; the caller degrades
    /// the affected chunk to per-record writes.
    fn build_edge_index(&self) -> AdapterResult<BTreeMap<String, Vec<::aletheiadb::EdgeId>>> {
        let mut index: BTreeMap<String, Vec<::aletheiadb::EdgeId>> = BTreeMap::new();
        for node_id in self.view_node_ids() {
            for edge_id in self.view_outgoing_edges(node_id) {
                let edge = self
                    .view_edge(edge_id)
                    .map_err(|error| read_back_error("bulk-edge-index", error.to_string()))?;
                if let Some(record_id) = optional_str_property(
                    "bulk-edge-index",
                    "codegraph_id",
                    edge.get_property("codegraph_id"),
                )? {
                    index.entry(record_id).or_default().push(edge_id);
                }
            }
        }
        Ok(index)
    }

    /// Classifies an edge record against the bulk edge index. Semantics
    /// mirror [`Self::compare_edge_record`] exactly: `Matched` when any
    /// physical edge with the record's stable ID reconstructs to the same
    /// record in convergence form (`GraphRecord::convergence_form`), `Mismatched` when the ID
    /// exists but no version matches, `Missing` when it does not.
    fn classify_edge_with_index(
        &self,
        record: &GraphRecord,
        edge_index: &BTreeMap<String, Vec<::aletheiadb::EdgeId>>,
    ) -> AdapterResult<ExpectedRecordState> {
        let mut saw_same_id = false;
        if let Some(candidates) = edge_index.get(record.id()) {
            let expected_commit = edge_record_git_commit(record);
            for &edge_id in candidates {
                saw_same_id = true;
                if !self.edge_version_commit_matches(record.id(), edge_id, expected_commit)? {
                    continue;
                }
                if self
                    .read_edge_record(record.id(), edge_id)?
                    .converges_with(record)
                {
                    return Ok(ExpectedRecordState::Matched);
                }
            }
        }
        if saw_same_id {
            Ok(ExpectedRecordState::Mismatched)
        } else {
            Ok(ExpectedRecordState::Missing)
        }
    }

    /// Resolves one edge endpoint for a bulk chunk. The resolution is
    /// exact only when it cannot depend on a node write pending in the
    /// same chunk: the sequential path resolves the endpoint AFTER those
    /// writes, against the post-write lookup, so any endpoint with a
    /// pending in-chunk write is order-sensitive unless deferral is
    /// provably identical (see [`BulkEndpoint`]).
    fn bulk_endpoint_ref(
        &self,
        edge: &GraphRecord,
        endpoint_id: &str,
        edge_temporal: Option<&TemporalMetadata>,
        endpoint: &str,
        chunk_node_writes: &BTreeMap<&str, &GraphRecord>,
    ) -> BulkEndpoint {
        let has_pending_write = chunk_node_writes.contains_key(endpoint_id);
        match self.resolve_node_id(edge.id(), endpoint_id, edge_temporal, endpoint) {
            Ok(node_id) => {
                if has_pending_write {
                    // The lookup still maps the endpoint to its pre-chunk
                    // physical version; the sequential path would resolve
                    // to the version the pending write creates.
                    BulkEndpoint::PerRecord
                } else {
                    BulkEndpoint::Resolved(EndpointRef::Known(node_id))
                }
            }
            Err(error) => {
                // Deferring is exact only when the endpoint has no stored
                // candidate at all (so no older version can be picked) and
                // neither record is temporal (so no commit-keyed candidate
                // selection can pick a different version).
                let no_stored_candidate = matches!(
                    self.node_lookup.endpoint_node(
                        endpoint_id,
                        edge_temporal.map(|temporal| temporal.git_commit.as_str()),
                    ),
                    Ok(None)
                );
                let deferrable = edge_temporal.is_none()
                    && no_stored_candidate
                    && chunk_node_writes.get(endpoint_id).is_some_and(|node| {
                        matches!(node, GraphRecord::Node { temporal: None, .. })
                    });
                if deferrable {
                    BulkEndpoint::Resolved(EndpointRef::Deferred(endpoint_id.to_owned()))
                } else if has_pending_write {
                    BulkEndpoint::PerRecord
                } else {
                    BulkEndpoint::Failed(error)
                }
            }
        }
    }

    /// Records a per-record-path edge write in the bulk classification
    /// index, keeping the index exact across the whole bulk call.
    fn note_bulk_edge_write(
        &self,
        edge_index: &mut Option<BTreeMap<String, Vec<::aletheiadb::EdgeId>>>,
        record: &GraphRecord,
    ) {
        if let Some(index) = edge_index.as_mut()
            && let Some(StoredRecord::Edge(edge_id)) = self.record_handles.get(record.id())
        {
            index
                .entry(record.id().to_owned())
                .or_default()
                .push(*edge_id);
        }
    }

    /// Writes one record through the exact per-record path from inside the
    /// bulk driver (its own transaction) and keeps the bulk edge index exact.
    fn bulk_fallback_write(
        &mut self,
        record: &GraphRecord,
        edge_index: &mut Option<BTreeMap<String, Vec<::aletheiadb::EdgeId>>>,
    ) -> AdapterResult<WriteOutcome> {
        #[cfg(test)]
        {
            self.per_record_fallback_writes += 1;
        }
        let result = write_and_verify(record, self);
        if matches!(result, Ok(WriteOutcome::Inserted)) {
            self.note_bulk_edge_write(edge_index, record);
        }
        result
    }

    /// Runs a chunk through the exact per-record path (the degradation
    /// used whenever a bulk snapshot cannot be built), maintaining the
    /// bulk edge index for later chunks.
    fn per_record_chunk(
        &mut self,
        chunk: &[&GraphRecord],
        edge_index: &mut Option<BTreeMap<String, Vec<::aletheiadb::EdgeId>>>,
    ) -> Vec<AdapterResult<WriteOutcome>> {
        chunk
            .iter()
            .map(|record| self.bulk_fallback_write(record, edge_index))
            .collect()
    }

    /// The bulk write path behind [`GraphSink::write_and_verify_records`]
    /// for the embedded sink.
    ///
    /// Records are classified against shared snapshots (one active-tombstone
    /// set per chunk; one edge index per call, maintained as chunks commit)
    /// and committed in [`Self::bulk_batch_size`]-sized transactions —
    /// replacing the per-record costs of one transaction commit per record
    /// and, for edges, one full store scan per record.
    ///
    /// Records whose outcome can depend on another record in the same call
    /// — a stable ID occurring more than once (unless every occurrence is a
    /// temporal observation at a distinct commit, see
    /// [`independent_temporal_observation_ids`]), and a tombstone whose
    /// target is part of the call — are *interference* records: they are written
    /// through the exact per-record path at their stream position, with
    /// pending chunks committed first, so sequential semantics (supersede,
    /// revive-after-tombstone, staleness) are preserved bit for bit. A
    /// chunk whose transaction fails is likewise redone per record. Every
    /// record's result is the per-record composition (validate → write →
    /// verify) with identical messages and accounting.
    fn write_records_bulk(&mut self, records: &[&GraphRecord]) -> Vec<AdapterResult<WriteOutcome>> {
        if !self.bulk_enabled || records.len() < 2 {
            return records
                .iter()
                .map(|record| write_and_verify(record, self))
                .collect();
        }
        let mut id_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for record in records {
            *id_counts.entry(record.id()).or_default() += 1;
        }
        let input_ids: BTreeSet<&str> = id_counts.keys().copied().collect();
        // An actively evicted ID is order-sensitive even across distinct
        // commits: the first revival makes the tombstone stale, so later
        // matching observations become `unchanged`. Keep those on the
        // per-record path. No other tombstone reacts to a commit observation.
        let mut independent = independent_temporal_observation_ids(records);
        independent.retain(|id| !self.is_actively_evicted(id));
        // A tombstone in this call does the same for its target once it
        // commits, so its target keeps the per-record path too.
        for record in records {
            if let GraphRecord::Tombstone { deleted_id, .. } = record {
                independent.remove(deleted_id.as_str());
            }
        }
        let interference: Vec<bool> = records
            .iter()
            .map(|record| {
                (id_counts[record.id()] > 1 && !independent.contains(record.id()))
                    || matches!(
                        record,
                        GraphRecord::Tombstone { deleted_id, .. }
                            if input_ids.contains(deleted_id.as_str())
                    )
            })
            .collect();

        let mut results: Vec<Option<AdapterResult<WriteOutcome>>> =
            records.iter().map(|_| None).collect();
        let mut edge_index: Option<BTreeMap<String, Vec<::aletheiadb::EdgeId>>> = None;
        let mut position = 0;
        while position < records.len() {
            if interference[position] {
                let result = self.bulk_fallback_write(records[position], &mut edge_index);
                results[position] = Some(result);
                position += 1;
                continue;
            }
            let start = position;
            while position < records.len()
                && !interference[position]
                && position - start < self.bulk_batch_size
            {
                position += 1;
            }
            let chunk_results = self.write_chunk_bulk(&records[start..position], &mut edge_index);
            for (slot, result) in results[start..position].iter_mut().zip(chunk_results) {
                *slot = Some(result);
            }
        }
        results
            .into_iter()
            .map(|result| result.expect("every record is processed exactly once"))
            .collect()
    }

    /// Classifies, commits, and verifies one bulk chunk. An edge whose
    /// endpoint resolution is order-sensitive (see [`BulkEndpoint`])
    /// splits the chunk: the records before it go through this path, the
    /// edge itself goes through the exact per-record path once the
    /// pending writes have committed, and the rest follow in a fresh
    /// chunk pass — stream order (and therefore sequential semantics) is
    /// preserved exactly. See [`Self::write_records_bulk`] for the
    /// contract.
    fn write_chunk_bulk(
        &mut self,
        chunk: &[&GraphRecord],
        edge_index: &mut Option<BTreeMap<String, Vec<::aletheiadb::EdgeId>>>,
    ) -> Vec<AdapterResult<WriteOutcome>> {
        match self.write_chunk_bulk_pass(chunk, edge_index) {
            ChunkPass::Done(results) => results,
            ChunkPass::SplitAt(slot) => {
                let mut results = self.write_chunk_bulk(&chunk[..slot], edge_index);
                let single = self.bulk_fallback_write(chunk[slot], edge_index);
                results.push(single);
                results.extend(self.write_chunk_bulk(&chunk[slot + 1..], edge_index));
                results
            }
        }
    }

    /// One classification/commit pass over a chunk; reports
    /// [`ChunkPass::SplitAt`] instead of a result vector when an edge in
    /// the chunk must be written per-record (nothing from the partial
    /// pass is committed in that case).
    #[allow(clippy::too_many_lines)]
    fn write_chunk_bulk_pass(
        &mut self,
        chunk: &[&GraphRecord],
        edge_index: &mut Option<BTreeMap<String, Vec<::aletheiadb::EdgeId>>>,
    ) -> ChunkPass {
        // The active-tombstone snapshot is exact for the whole chunk: chunk
        // records have unique IDs, and a chunk write can only add a
        // tombstone for an ID outside this call's inputs (in-call targets
        // are interference records), which no chunk classification consults.
        let Ok(deleted) = self.active_deleted_ids() else {
            return ChunkPass::Done(self.per_record_chunk(chunk, edge_index));
        };

        let mut items: Vec<BulkChunkItem> = Vec::with_capacity(chunk.len());
        let mut chunk_node_writes: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
        for &record in chunk {
            if let Err(error) = validate_adapter_record_version(record) {
                items.push(BulkChunkItem::Failed(error));
                continue;
            }
            match record {
                GraphRecord::Node { .. } => match self.expected_record_state(record) {
                    Err(error) => items.push(BulkChunkItem::Failed(error)),
                    Ok(state) => {
                        if state == ExpectedRecordState::Matched
                            && !self.needs_revival(record, &deleted)
                        {
                            #[cfg(feature = "embeddings")]
                            if let Err(error) = self.backfill_embedding_for_matched_node(record) {
                                items.push(BulkChunkItem::Failed(error));
                                continue;
                            }
                            items.push(BulkChunkItem::Unchanged);
                        } else {
                            let prepared = self.prepare_node_write(record);
                            chunk_node_writes.insert(record.id(), record);
                            items.push(BulkChunkItem::Write(Some(PreparedWrite::Node {
                                record_id: record.id().to_owned(),
                                label: prepared.label,
                                properties: prepared.properties,
                            })));
                        }
                    }
                },
                GraphRecord::Edge {
                    source,
                    target,
                    temporal,
                    ..
                } => {
                    if edge_index.is_none() {
                        match self.build_edge_index() {
                            Ok(index) => *edge_index = Some(index),
                            Err(_) => {
                                return ChunkPass::Done(self.per_record_chunk(chunk, edge_index));
                            }
                        }
                    }
                    let index = edge_index.as_ref().expect("edge index available");
                    match self.classify_edge_with_index(record, index) {
                        Err(error) => items.push(BulkChunkItem::Failed(error)),
                        Ok(state) => {
                            if state == ExpectedRecordState::Matched
                                && !self.needs_revival(record, &deleted)
                            {
                                items.push(BulkChunkItem::Unchanged);
                            } else {
                                let source_ref = match self.bulk_endpoint_ref(
                                    record,
                                    source,
                                    temporal.as_deref(),
                                    "source",
                                    &chunk_node_writes,
                                ) {
                                    BulkEndpoint::Resolved(endpoint_ref) => endpoint_ref,
                                    BulkEndpoint::PerRecord => {
                                        return ChunkPass::SplitAt(items.len());
                                    }
                                    BulkEndpoint::Failed(error) => {
                                        items.push(BulkChunkItem::Failed(error));
                                        continue;
                                    }
                                };
                                let target_ref = match self.bulk_endpoint_ref(
                                    record,
                                    target,
                                    temporal.as_deref(),
                                    "target",
                                    &chunk_node_writes,
                                ) {
                                    BulkEndpoint::Resolved(endpoint_ref) => endpoint_ref,
                                    BulkEndpoint::PerRecord => {
                                        return ChunkPass::SplitAt(items.len());
                                    }
                                    BulkEndpoint::Failed(error) => {
                                        items.push(BulkChunkItem::Failed(error));
                                        continue;
                                    }
                                };
                                let prepared = self.prepare_edge_write(record);
                                items.push(BulkChunkItem::Write(Some(PreparedWrite::Edge {
                                    label: prepared.label,
                                    properties: prepared.properties,
                                    seq: prepared.seq,
                                    source: source_ref,
                                    target: target_ref,
                                })));
                            }
                        }
                    }
                }
                GraphRecord::Tombstone { .. } => match self.expected_record_state(record) {
                    Err(error) => items.push(BulkChunkItem::Failed(error)),
                    Ok(state) => {
                        // Mirrors the per-record guard exactly: a matched
                        // tombstone is a no-op only while it is not stale,
                        // and a staleness read error fails the record.
                        let needs_write = if state == ExpectedRecordState::Matched {
                            match self.stored_tombstone_is_stale(record.id()) {
                                Ok(is_stale) => is_stale,
                                Err(error) => {
                                    items.push(BulkChunkItem::Failed(error));
                                    continue;
                                }
                            }
                        } else {
                            true
                        };
                        if needs_write {
                            let prepared = self.prepare_tombstone_write(record);
                            items.push(BulkChunkItem::Write(Some(PreparedWrite::Tombstone {
                                properties: prepared.properties,
                                seq: prepared.seq,
                            })));
                        } else {
                            items.push(BulkChunkItem::Unchanged);
                        }
                    }
                },
            }
        }

        // Commit every prepared write in one transaction.
        let mut ops: Vec<(usize, PreparedWrite)> = Vec::new();
        for (slot, item) in items.iter_mut().enumerate() {
            if let BulkChunkItem::Write(prepared) = item
                && let Some(prepared) = prepared.take()
            {
                ops.push((slot, prepared));
            }
        }
        let mut created: BTreeMap<usize, CreatedWrite> = BTreeMap::new();
        let mut tx_failed = false;
        if !ops.is_empty() {
            match self.commit_prepared(ops) {
                Ok(writes) => {
                    for (slot, write) in writes {
                        if let CreatedWrite::Edge { edge_id, .. } = write {
                            self.note_created_edge(chunk[slot].id(), edge_id);
                            if let Some(index) = edge_index.as_mut() {
                                index
                                    .entry(chunk[slot].id().to_owned())
                                    .or_default()
                                    .push(edge_id);
                            }
                        }
                        created.insert(slot, write);
                    }
                }
                Err(_) => tx_failed = true,
            }
        }

        // Bookkeep and verify, composing each record's result exactly as
        // the per-record path does.
        let mut results: Vec<Option<AdapterResult<WriteOutcome>>> =
            chunk.iter().map(|_| None).collect();
        for (slot, item) in items.into_iter().enumerate() {
            let record = chunk[slot];
            match item {
                BulkChunkItem::Failed(error) => results[slot] = Some(Err(error)),
                BulkChunkItem::Unchanged => {
                    results[slot] = Some(if self.record_handles.contains_key(record.id()) {
                        self.verify_record(record).map(|()| WriteOutcome::Unchanged)
                    } else {
                        // With no handle, `verify_record` falls back to the
                        // expected-state check — the very classification this
                        // chunk just performed with a `Matched` outcome.
                        Ok(WriteOutcome::Unchanged)
                    });
                }
                BulkChunkItem::Write(_) => {
                    if tx_failed {
                        // The chunk transaction rolled back: redo this
                        // record through the exact per-record path.
                        results[slot] = Some(self.bulk_fallback_write(record, edge_index));
                        continue;
                    }
                    let write = created
                        .remove(&slot)
                        .expect("every committed write returns a created handle");
                    let bookkept = match write {
                        CreatedWrite::Node(node_id) => self.bookkeep_node_write(record, node_id),
                        CreatedWrite::Edge {
                            edge_id,
                            source,
                            target,
                            seq,
                        } => self.bookkeep_edge_write(record, edge_id, source, target, seq),
                        CreatedWrite::Tombstone { node_id, seq } => {
                            self.bookkeep_tombstone_write(record, node_id, seq)
                        }
                    };
                    results[slot] = Some(match bookkept {
                        Ok(()) => self.verify_record(record).map(|()| WriteOutcome::Inserted),
                        Err(error) => Err(error),
                    });
                }
            }
        }
        ChunkPass::Done(
            results
                .into_iter()
                .map(|result| result.expect("every chunk record is processed exactly once"))
                .collect(),
        )
    }

    fn read_handle(&self, record_id: &str, handle: StoredRecord) -> AdapterResult<GraphRecord> {
        match handle {
            StoredRecord::Node(node_id) => self.read_node_record(record_id, node_id),
            StoredRecord::Edge(edge_id) => self.read_edge_record(record_id, edge_id),
            StoredRecord::Tombstone(node_id) => self.read_tombstone_record(record_id, node_id),
        }
    }

    fn lookup_node_id_by_codegraph_id(&self, record_id: &str) -> Option<::aletheiadb::NodeId> {
        self.node_lookup.latest_node(record_id)
    }

    /// The physical edge [`Self::read_back_until`] resolves `record_id` to:
    /// the preferred candidate (see [`should_replace_read_back_candidate`])
    /// among every edge carrying that stable ID that this view can see.
    ///
    /// Candidates come from [`Self::edge_ids_by_record`], which holds
    /// exactly the edges a full store scan would find for the ID, and the
    /// preference is a total order, so the answer is the full-scan answer
    /// without reading every stored edge. The write path classifies every
    /// new non-temporal node and every new tombstone through `read_back`,
    /// so a scan here made ingest into a populated store cost one read of
    /// every stored edge per new record.
    fn find_edge_id_by_codegraph_id_until(
        &self,
        record_id: &str,
        deadline: Option<Instant>,
    ) -> AdapterResult<Option<::aletheiadb::EdgeId>> {
        let Some(stored) = self.edge_ids_by_record.get(record_id) else {
            return Ok(None);
        };
        let mut found = None;
        for edge_id in self.visible_edges(stored.to_vec()) {
            check_read_deadline(record_id, deadline)?;
            #[cfg(test)]
            self.read_back_edge_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let edge = self
                .view_edge(edge_id)
                .map_err(|error| read_back_error(record_id, error.to_string()))?;
            let candidate = ReadBackCandidate {
                storage_id: edge_id,
                temporal_key: temporal_read_key_from_properties(record_id, |key| {
                    edge.get_property(key)
                })?,
            };
            if should_replace_read_back_candidate(found.as_ref(), &candidate) {
                found = Some(candidate);
            }
        }
        Ok(found.map(|candidate| candidate.storage_id))
    }

    fn compare_latest_record(&self, record: &GraphRecord) -> AdapterResult<ExpectedRecordState> {
        let Some(read_back) = self.read_back(record.id())? else {
            return Ok(ExpectedRecordState::Missing);
        };
        if read_back.converges_with(record) {
            Ok(ExpectedRecordState::Matched)
        } else {
            Ok(ExpectedRecordState::Mismatched)
        }
    }

    fn compare_node_record(
        &self,
        record_id: &str,
        node_id: ::aletheiadb::NodeId,
        expected: &GraphRecord,
    ) -> AdapterResult<ExpectedRecordState> {
        let read_back = self.read_node_record(record_id, node_id)?;
        if self.same_placed_record(&read_back, expected) || read_back.converges_with(expected) {
            Ok(ExpectedRecordState::Matched)
        } else {
            Ok(ExpectedRecordState::Mismatched)
        }
    }

    /// Records a committed physical edge in [`Self::edge_ids_by_record`].
    fn note_created_edge(&mut self, record_id: &str, edge_id: ::aletheiadb::EdgeId) {
        self.edge_ids_by_record
            .push(shared_text(record_id), edge_id);
    }

    /// Classifies an edge record against every physical edge carrying its
    /// stable ID: `Matched` when any of them reconstructs to `expected`
    /// (in convergence form, `GraphRecord::convergence_form`), `Mismatched` when the ID is stored but
    /// no version matches, `Missing` when it is not stored. Candidates come
    /// from [`Self::edge_ids_by_record`], which holds exactly the edges a full
    /// store scan would find, so the verdict is the full-scan verdict.
    fn compare_edge_record(
        &self,
        record_id: &str,
        expected: &GraphRecord,
    ) -> AdapterResult<ExpectedRecordState> {
        // Under a transaction-time pin, keep only the edges the view can see,
        // exactly as the full view scan would.
        let candidates = self.visible_edges(
            self.edge_ids_by_record
                .get(record_id)
                .unwrap_or_default()
                .to_vec(),
        );
        let saw_same_id = !candidates.is_empty();
        let expected_commit = edge_record_git_commit(expected);
        for edge_id in candidates {
            if !self.edge_version_commit_matches(record_id, edge_id, expected_commit)? {
                continue;
            }
            if self
                .read_edge_record(record_id, edge_id)?
                .converges_with(expected)
            {
                return Ok(ExpectedRecordState::Matched);
            }
        }
        if saw_same_id {
            Ok(ExpectedRecordState::Mismatched)
        } else {
            Ok(ExpectedRecordState::Missing)
        }
    }

    fn read_node_record_internal(
        &self,
        record_id: &str,
        node_id: ::aletheiadb::NodeId,
    ) -> AdapterResult<GraphRecord> {
        self.view_node(node_id)
            .map_err(|error| read_back_error(record_id, error.to_string()))
            .and_then(|node| Self::decode_node(record_id, &node))
            .map(|record| self.with_history_marker(record))
            .map_err(|error| name_stored_record(error, "node", node_id.as_u64()))
    }

    #[allow(clippy::too_many_lines)]
    fn decode_node(record_id: &str, node: &::aletheiadb::Node) -> AdapterResult<GraphRecord> {
        let id =
            required_str_property(record_id, "codegraph_id", node.get_property("codegraph_id"))?;
        if id != record_id {
            return Err(read_back_error(
                record_id,
                format!("embedded node codegraph_id mismatch: {id}"),
            ));
        }

        let record = GraphRecord::Node {
            id,
            kind: parse_node_kind(
                record_id,
                &required_str_property(record_id, "kind", node.get_property("kind"))?,
            )?,
            schema_version: required_u32_property(
                record_id,
                "schema_version",
                node.get_property("schema_version"),
            )?,
            repo_relative_path: optional_str_property(
                record_id,
                "repo_relative_path",
                node.get_property("repo_relative_path"),
            )?,
            span: source_span_from_properties(record_id, |key| node.get_property(key))?,
            name: optional_str_property(record_id, "name", node.get_property("name"))?,
            language: optional_str_property(record_id, "language", node.get_property("language"))?,
            symbol_kind: optional_str_property(
                record_id,
                "symbol_kind",
                node.get_property("symbol_kind"),
            )?,
            disambiguator: optional_str_property(
                record_id,
                "disambiguator",
                node.get_property("disambiguator"),
            )?
            .as_deref()
            .map(str::parse::<u64>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("disambiguator parse error: {e}")))?,
            visibility: optional_str_property(
                record_id,
                "visibility",
                node.get_property("visibility"),
            )?,
            signature: optional_str_property(
                record_id,
                "signature",
                node.get_property("signature"),
            )?,
            doc: optional_str_property(record_id, "doc", node.get_property("doc"))?,
            call_context: optional_str_property(
                record_id,
                "call_context",
                node.get_property("call_context"),
            )?,
            note: optional_str_property(record_id, "note", node.get_property("note"))?
                .map(Into::into),
            content_signature: optional_str_property(
                record_id,
                "content_signature",
                node.get_property("content_signature"),
            )?,
            route: optional_str_property(record_id, "route_json", node.get_property("route_json"))?
                .as_deref()
                .map(serde_json::from_str::<Vec<RouteAnnotation>>)
                .transpose()
                .map_err(|e| read_back_error(record_id, format!("route_json invalid: {e}")))?,
            // Deprecation facts (issue #249). The read MUST mirror the
            // write: `compare_node_record` is full structural equality of the
            // reconstructed record, so a written-but-unread property would make
            // every re-ingest write a new physical version forever.
            deprecated: optional_str_property(
                record_id,
                "deprecated_json",
                node.get_property("deprecated_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<DeprecationMark>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("deprecated_json invalid: {e}")))?,
            // Lint-suppression facts (issue #227). The read MUST mirror the
            // write, for the same structural-equality reason as above.
            lint_suppression: optional_str_property(
                record_id,
                "lint_suppression_json",
                node.get_property("lint_suppression_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<LintSuppressionFacts>)
            .transpose()
            .map_err(|e| {
                read_back_error(record_id, format!("lint_suppression_json invalid: {e}"))
            })?,
            // Conditional-compilation gates (issue #190). The read MUST
            // mirror the write, for the same structural-equality reason as
            // above.
            cfg: optional_str_property(record_id, "cfg_json", node.get_property("cfg_json"))?
                .as_deref()
                .map(serde_json::from_str::<Vec<String>>)
                .transpose()
                .map_err(|e| read_back_error(record_id, format!("cfg_json invalid: {e}")))?,
            // Entry-point facts (issue #240). The read MUST mirror the
            // write: `compare_node_record` is full structural equality of the
            // reconstructed record, so a written-but-unread property would make
            // every re-ingest write a new physical version forever.
            entry_point: optional_str_property(
                record_id,
                "entry_point_json",
                node.get_property("entry_point_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<EntryPointMark>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("entry_point_json invalid: {e}")))?,
            // Test-vs-production role (issue #238). The read MUST mirror the
            // write, for the same structural-equality reason as above.
            role: optional_str_property(record_id, "role_json", node.get_property("role_json"))?
                .as_deref()
                .map(serde_json::from_str::<SymbolRole>)
                .transpose()
                .map_err(|e| read_back_error(record_id, format!("role_json invalid: {e}")))?,
            // Structural complexity (issue #162). The read MUST mirror the
            // write, for the same structural-equality reason as above.
            complexity: optional_str_property(
                record_id,
                "complexity",
                node.get_property("complexity"),
            )?
            .as_deref()
            .map(str::parse::<u32>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("complexity invalid: {e}")))?,
            // Owning-package attribution (issue #117). The read MUST mirror the
            // write: `compare_node_record` is full structural equality of the
            // reconstructed record, so a written-but-unread property would make
            // every re-ingest write a new physical version forever.
            crate_attribution: optional_str_property(
                record_id,
                "crate_attribution_json",
                node.get_property("crate_attribution_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<CrateAttribution>)
            .transpose()
            .map_err(|e| {
                read_back_error(record_id, format!("crate_attribution_json invalid: {e}"))
            })?,
            temporal: temporal_from_properties(record_id, |key| node.get_property(key))?
                .map(Into::into),
            semantic_drift: semantic_drift_from_properties(record_id, |key| {
                node.get_property(key)
            })?,
            evidence_links: optional_str_property(
                record_id,
                "evidence_links_json",
                node.get_property("evidence_links_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<Vec<EvidenceLink>>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("evidence_links_json invalid: {e}")))?,
            text: optional_str_property(record_id, "text", node.get_property("text"))?
                .map(Into::into),
            // Decision-only fields (issue #191); symmetric with `write_node`.
            decision_text: optional_str_property(
                record_id,
                "decision_text",
                node.get_property("decision_text"),
            )?
            .map(Into::into),
            rationale_summary: optional_str_property(
                record_id,
                "rationale_summary",
                node.get_property("rationale_summary"),
            )?
            .map(Into::into),
            superseded_by: optional_str_property(
                record_id,
                "superseded_by",
                node.get_property("superseded_by"),
            )?
            .map(Into::into),
            agent_id: optional_str_property(record_id, "agent_id", node.get_property("agent_id"))?
                .map(Into::into),
            agent_kind: optional_str_property(
                record_id,
                "agent_kind",
                node.get_property("agent_kind"),
            )?
            .map(Into::into),
            session_id: optional_str_property(
                record_id,
                "session_id",
                node.get_property("session_id"),
            )?
            .map(Into::into),
            // Stored under "prov_observed_at" to avoid collision with temporal "observed_at".
            observed_at: optional_str_property(
                record_id,
                "prov_observed_at",
                node.get_property("prov_observed_at"),
            )?
            .map(Into::into),
            ingested_at: optional_str_property(
                record_id,
                "ingested_at",
                node.get_property("ingested_at"),
            )?
            .map(Into::into),
            confidence: optional_str_property(
                record_id,
                "confidence",
                node.get_property("confidence"),
            )?
            .map(Into::into),
            source_handle: optional_str_property(
                record_id,
                "source_handle",
                node.get_property("source_handle"),
            )?
            .map(Into::into),
            redaction_policy_version: optional_str_property(
                record_id,
                "redaction_policy_version",
                node.get_property("redaction_policy_version"),
            )?,
            author_name: optional_str_property(
                record_id,
                "author_name",
                node.get_property("author_name"),
            )?
            .map(Into::into),
            author_email: optional_str_property(
                record_id,
                "author_email",
                node.get_property("author_email"),
            )?
            .map(Into::into),
            repository_identity: optional_str_property(
                record_id,
                "repository_identity_json",
                node.get_property("repository_identity_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::RepositoryIdentityPayload>)
            .transpose()
            .map_err(|e| {
                read_back_error(record_id, format!("repository_identity_json invalid: {e}"))
            })?
            .map(Box::new),
            source_snapshot: optional_str_property(
                record_id,
                "source_snapshot_json",
                node.get_property("source_snapshot_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::SourceSnapshotPayload>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("source_snapshot_json invalid: {e}")))?
            .map(Box::new),
            dependency: optional_str_property(
                record_id,
                "dependency_json",
                node.get_property("dependency_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::DependencyDeclarationPayload>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("dependency_json invalid: {e}")))?
            .map(Box::new),
            log: optional_str_property(record_id, "log_json", node.get_property("log_json"))?
                .as_deref()
                .map(serde_json::from_str::<crate::ir::LogPayload>)
                .transpose()
                .map_err(|e| read_back_error(record_id, format!("log_json invalid: {e}")))?
                .map(Box::new),
            scan_coverage: optional_str_property(
                record_id,
                "scan_coverage_json",
                node.get_property("scan_coverage_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::ScanCoveragePayload>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("scan_coverage_json invalid: {e}")))?
            .map(Box::new),
            history_replay_window: optional_str_property(
                record_id,
                "history_replay_window_json",
                node.get_property("history_replay_window_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::HistoryReplayWindowPayload>)
            .transpose()
            .map_err(|e| {
                read_back_error(
                    record_id,
                    format!("history_replay_window_json invalid: {e}"),
                )
            })?
            .map(Box::new),
            history_replay_tip: optional_str_property(
                record_id,
                "history_replay_tip_json",
                node.get_property("history_replay_tip_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::HistoryReplayTipPayload>)
            .transpose()
            .map_err(|e| {
                read_back_error(record_id, format!("history_replay_tip_json invalid: {e}"))
            })?
            .map(Box::new),
            history_delta: optional_str_property(
                record_id,
                "history_delta_json",
                node.get_property("history_delta_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::HistoryDeltaPayload>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("history_delta_json invalid: {e}")))?
            .map(Box::new),
            embedding_model: optional_str_property(
                record_id,
                "embedding_model_json",
                node.get_property("embedding_model_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<EmbeddingModel>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("embedding_model_json invalid: {e}")))?
            .map(Box::new),
            valid_time: optional_str_property(
                record_id,
                "node_valid_time",
                node.get_property("node_valid_time"),
            )?,
            valid_time_source: optional_str_property(
                record_id,
                "node_valid_time_source",
                node.get_property("node_valid_time_source"),
            )?,
            entity_id: optional_str_property(
                record_id,
                "entity_id",
                node.get_property("entity_id"),
            )?
            .map(Into::into),
            title: optional_str_property(record_id, "title", node.get_property("title"))?
                .map(Into::into),
            body_handle: optional_str_property(
                record_id,
                "body_handle_json",
                node.get_property("body_handle_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::OutputHandle>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("body_handle_json invalid: {e}")))?
            .map(Box::new),
            source_kind: optional_str_property(
                record_id,
                "source_kind",
                node.get_property("source_kind"),
            )?
            .map(Into::into),
            source_external_link_id: optional_str_property(
                record_id,
                "source_external_link_id",
                node.get_property("source_external_link_id"),
            )?
            .map(Into::into),
            assignees: optional_str_property(
                record_id,
                "assignees_json",
                node.get_property("assignees_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<Vec<String>>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("assignees_json invalid: {e}")))?,
            labels: optional_str_property(
                record_id,
                "labels_json",
                node.get_property("labels_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<Vec<String>>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("labels_json invalid: {e}")))?,
            priority: optional_str_property(record_id, "priority", node.get_property("priority"))?
                .map(Into::into),
            parent_task_id: optional_str_property(
                record_id,
                "parent_task_id",
                node.get_property("parent_task_id"),
            )?
            .map(Into::into),
            ordinal: optional_str_property(record_id, "ordinal", node.get_property("ordinal"))?
                .as_deref()
                .map(str::parse::<u32>)
                .transpose()
                .map_err(|e| read_back_error(record_id, format!("ordinal parse error: {e}")))?,
            verification_link_id: optional_str_property(
                record_id,
                "verification_link_id",
                node.get_property("verification_link_id"),
            )?
            .map(Into::into),
            // GitHub PR-promoted flat Task fields (issue #333).
            head_sha: optional_str_property(record_id, "head_sha", node.get_property("head_sha"))?
                .map(Into::into),
            head_ref: optional_str_property(record_id, "head_ref", node.get_property("head_ref"))?
                .map(Into::into),
            base_ref: optional_str_property(record_id, "base_ref", node.get_property("base_ref"))?
                .map(Into::into),
            merge_commit_sha: optional_str_property(
                record_id,
                "merge_commit_sha",
                node.get_property("merge_commit_sha"),
            )?
            .map(Into::into),
            merged_at: optional_str_property(
                record_id,
                "merged_at",
                node.get_property("merged_at"),
            )?
            .map(Into::into),
            draft: optional_str_property(record_id, "draft", node.get_property("draft"))?
                .as_deref()
                .map(|s| s == "true"),
            system: optional_str_property(record_id, "system", node.get_property("system"))?
                .map(Into::into),
            url: optional_str_property(record_id, "url", node.get_property("url"))?.map(Into::into),
            system_native_id: optional_str_property(
                record_id,
                "system_native_id",
                node.get_property("system_native_id"),
            )?
            .map(Into::into),
            repository_remote: optional_str_property(
                record_id,
                "repository_remote",
                node.get_property("repository_remote"),
            )?
            .map(Into::into),
            discovered_at: optional_str_property(
                record_id,
                "discovered_at",
                node.get_property("discovered_at"),
            )?
            .map(Into::into),
            transaction_time: optional_str_property(
                record_id,
                "transaction_time",
                node.get_property("transaction_time"),
            )?
            .map(Into::into),
            summary: required_str_property(record_id, "summary", node.get_property("summary"))?,
            domain: optional_str_property(record_id, "domain", node.get_property("domain"))?
                .map(Into::into),
            importer_id: optional_str_property(
                record_id,
                "importer_id",
                node.get_property("importer_id"),
            )?
            .map(Into::into),
            importer_version: optional_str_property(
                record_id,
                "importer_version",
                node.get_property("importer_version"),
            )?
            .map(Into::into),
            source_artifact_path: optional_str_property(
                record_id,
                "source_artifact_path",
                node.get_property("source_artifact_path"),
            )?
            .map(Into::into),
            source_artifact_hash: optional_str_property(
                record_id,
                "source_artifact_hash",
                node.get_property("source_artifact_hash"),
            )?
            .map(Into::into),
            patch_status: optional_str_property(
                record_id,
                "patch_status",
                node.get_property("patch_status"),
            )?
            .map(Into::into),
            base_commit: optional_str_property(
                record_id,
                "base_commit",
                node.get_property("base_commit"),
            )?
            .map(Into::into),
            unknown_base_reason: optional_str_property(
                record_id,
                "unknown_base_reason",
                node.get_property("unknown_base_reason"),
            )?
            .map(Into::into),
            target_files: optional_str_property(
                record_id,
                "target_files_json",
                node.get_property("target_files_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<Vec<String>>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("target_files_json invalid: {e}")))?,
            patch_bytes_hash: optional_str_property(
                record_id,
                "patch_bytes_hash",
                node.get_property("patch_bytes_hash"),
            )?
            .map(Into::into),
            patch_bytes_size: optional_str_property(
                record_id,
                "patch_bytes_size",
                node.get_property("patch_bytes_size"),
            )?
            .as_deref()
            .map(str::parse::<u64>)
            .transpose()
            .map_err(|e| {
                read_back_error(record_id, format!("patch_bytes_size parse error: {e}"))
            })?,
            patch_handle: optional_str_property(
                record_id,
                "patch_handle_json",
                node.get_property("patch_handle_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::PatchHandle>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("patch_handle_json invalid: {e}")))?
            .map(Box::new),
            validation_summary: optional_str_property(
                record_id,
                "validation_summary",
                node.get_property("validation_summary"),
            )?
            .map(Into::into),
            producer_session_id: optional_str_property(
                record_id,
                "producer_session_id",
                node.get_property("producer_session_id"),
            )?
            .map(Into::into),
            edit_kind: optional_str_property(
                record_id,
                "edit_kind",
                node.get_property("edit_kind"),
            )?
            .map(Into::into),
            before_hash: optional_str_property(
                record_id,
                "before_hash",
                node.get_property("before_hash"),
            )?
            .map(Into::into),
            after_hash: optional_str_property(
                record_id,
                "after_hash",
                node.get_property("after_hash"),
            )?
            .map(Into::into),
            rename_to: optional_str_property(
                record_id,
                "rename_to",
                node.get_property("rename_to"),
            )?
            .map(Into::into),
            hunk_count: optional_str_property(
                record_id,
                "hunk_count",
                node.get_property("hunk_count"),
            )?
            .as_deref()
            .map(str::parse::<u32>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("hunk_count parse error: {e}")))?,
            linked_patch_id: optional_str_property(
                record_id,
                "linked_patch_id",
                node.get_property("linked_patch_id"),
            )?
            .map(Into::into),
            linked_turn_id: optional_str_property(
                record_id,
                "linked_turn_id",
                node.get_property("linked_turn_id"),
            )?
            .map(Into::into),
            tool_name: optional_str_property(
                record_id,
                "tool_name",
                node.get_property("tool_name"),
            )?
            .map(Into::into),
            tool_kind: optional_str_property(
                record_id,
                "tool_kind",
                node.get_property("tool_kind"),
            )?
            .map(Into::into),
            arguments_summary: optional_str_property(
                record_id,
                "arguments_summary",
                node.get_property("arguments_summary"),
            )?
            .map(Into::into),
            arguments_handle: optional_str_property(
                record_id,
                "arguments_handle_json",
                node.get_property("arguments_handle_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::OutputHandle>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("arguments_handle_json invalid: {e}")))?
            .map(Box::new),
            result_handle: optional_str_property(
                record_id,
                "result_handle_json",
                node.get_property("result_handle_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::OutputHandle>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("result_handle_json invalid: {e}")))?
            .map(Box::new),
            produced_evidence_id: optional_str_property(
                record_id,
                "produced_evidence_id",
                node.get_property("produced_evidence_id"),
            )?
            .map(Into::into),
            started_at: optional_str_property(
                record_id,
                "started_at",
                node.get_property("started_at"),
            )?
            .map(Into::into),
            finished_at: optional_str_property(
                record_id,
                "finished_at",
                node.get_property("finished_at"),
            )?
            .map(Into::into),
            failure_kind: optional_str_property(
                record_id,
                "failure_kind",
                node.get_property("failure_kind"),
            )?
            .map(Into::into),
            exit_code: optional_str_property(
                record_id,
                "exit_code",
                node.get_property("exit_code"),
            )?
            .as_deref()
            .map(str::parse::<i64>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("exit_code parse error: {e}")))?,
            turn_index: optional_str_property(
                record_id,
                "turn_index",
                node.get_property("turn_index"),
            )?
            .as_deref()
            .map(str::parse::<u64>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("turn_index parse error: {e}")))?,
            stdout_handle: optional_str_property(
                record_id,
                "stdout_handle_json",
                node.get_property("stdout_handle_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::OutputHandle>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("stdout_handle_json invalid: {e}")))?
            .map(Box::new),
            stderr_handle: optional_str_property(
                record_id,
                "stderr_handle_json",
                node.get_property("stderr_handle_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::OutputHandle>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("stderr_handle_json invalid: {e}")))?
            .map(Box::new),
            evidence_quality: optional_str_property(
                record_id,
                "evidence_quality",
                node.get_property("evidence_quality"),
            )?
            .map(Into::into),
            executed_at: optional_str_property(
                record_id,
                "executed_at",
                node.get_property("executed_at"),
            )?
            .map(Into::into),
            verification_kind: optional_str_property(
                record_id,
                "verification_kind",
                node.get_property("verification_kind"),
            )?
            .map(Into::into),
            status: optional_str_property(record_id, "status", node.get_property("status"))?
                .map(Into::into),
            review_kind: optional_str_property(
                record_id,
                "review_kind",
                node.get_property("review_kind"),
            )?
            .map(Into::into),
            review_state: optional_str_property(
                record_id,
                "review_state",
                node.get_property("review_state"),
            )?
            .map(Into::into),
            in_reply_to_id: optional_str_property(
                record_id,
                "in_reply_to_id",
                node.get_property("in_reply_to_id"),
            )?
            .map(Into::into),
            author: optional_str_property(record_id, "author", node.get_property("author"))?
                .map(Into::into),
            diff_hunk_handle: optional_str_property(
                record_id,
                "diff_hunk_handle_json",
                node.get_property("diff_hunk_handle_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<crate::ir::OutputHandle>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("diff_hunk_handle_json invalid: {e}")))?
            .map(Box::new),
            review_side: optional_str_property(
                record_id,
                "review_side",
                node.get_property("review_side"),
            )?
            .map(Into::into),
            review_commit_sha: optional_str_property(
                record_id,
                "review_commit_sha",
                node.get_property("review_commit_sha"),
            )?
            .map(Into::into),
            identity_system: optional_str_property(
                record_id,
                "identity_system",
                node.get_property("identity_system"),
            )?
            .map(Into::into),
            transition_kind: optional_str_property(
                record_id,
                "transition_kind",
                node.get_property("transition_kind"),
            )?
            .map(Into::into),
            user_context: optional_str_property(
                record_id,
                "user_context_json",
                node.get_property("user_context_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<UserContextFields>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("user_context_json invalid: {e}")))?
            .unwrap_or_else(UserContextFields::empty),
            producer: optional_str_property(
                record_id,
                "producer_json",
                node.get_property("producer_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<Shared<Producer>>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("producer_json invalid: {e}")))?,
        };
        Ok(record)
    }

    fn read_node_record(
        &self,
        record_id: &str,
        node_id: ::aletheiadb::NodeId,
    ) -> AdapterResult<GraphRecord> {
        let record = self.read_node_record_internal(record_id, node_id)?;
        validate_adapter_record_version(&record)?;
        Ok(record)
    }

    fn read_tombstone_record_internal(
        &self,
        record_id: &str,
        node_id: ::aletheiadb::NodeId,
    ) -> AdapterResult<GraphRecord> {
        self.decode_tombstone_record(record_id, node_id)
            .map_err(|error| name_stored_record(error, "node", node_id.as_u64()))
    }

    fn decode_tombstone_record(
        &self,
        record_id: &str,
        node_id: ::aletheiadb::NodeId,
    ) -> AdapterResult<GraphRecord> {
        let node = self
            .view_node(node_id)
            .map_err(|error| read_back_error(record_id, error.to_string()))?;
        let id =
            required_str_property(record_id, "codegraph_id", node.get_property("codegraph_id"))?;
        if id != record_id {
            return Err(read_back_error(
                record_id,
                format!("embedded tombstone codegraph_id mismatch: {id}"),
            ));
        }
        let record_type =
            required_str_property(record_id, "record_type", node.get_property("record_type"))?;
        if record_type != "tombstone" {
            return Err(read_back_error(
                record_id,
                format!("embedded tombstone record_type mismatch: {record_type}"),
            ));
        }

        let record = GraphRecord::Tombstone {
            id,
            schema_version: required_u32_property(
                record_id,
                "schema_version",
                node.get_property("schema_version"),
            )?,
            deleted_id: required_str_property(
                record_id,
                "deleted_id",
                node.get_property("deleted_id"),
            )?,
            summary: required_str_property(record_id, "summary", node.get_property("summary"))?,
            producer: optional_str_property(
                record_id,
                "producer_json",
                node.get_property("producer_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<Shared<Producer>>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("producer_json invalid: {e}")))?,
        };
        Ok(record)
    }

    fn read_tombstone_record(
        &self,
        record_id: &str,
        node_id: ::aletheiadb::NodeId,
    ) -> AdapterResult<GraphRecord> {
        let record = self.read_tombstone_record_internal(record_id, node_id)?;
        validate_adapter_record_version(&record)?;
        Ok(record)
    }

    fn read_edge_record_internal(
        &self,
        record_id: &str,
        edge_id: ::aletheiadb::EdgeId,
    ) -> AdapterResult<GraphRecord> {
        self.view_edge(edge_id)
            .map_err(|error| read_back_error(record_id, error.to_string()))
            .and_then(|edge| Self::decode_edge(record_id, &edge))
            .map_err(|error| name_stored_record(error, "edge", edge_id.as_u64()))
    }

    // A long but flat field-by-field edge reconstruction; each optional edge
    // property (resolution, frame_resolution, frame_index, basis,
    // call_site_spans_json, is_exhaustive, …) is parsed inline, so the line
    // count exceeds the default lint threshold.
    #[allow(clippy::too_many_lines)]
    fn decode_edge(record_id: &str, edge: &::aletheiadb::Edge) -> AdapterResult<GraphRecord> {
        let id =
            required_str_property(record_id, "codegraph_id", edge.get_property("codegraph_id"))?;
        if id != record_id {
            return Err(read_back_error(
                record_id,
                format!("embedded edge codegraph_id mismatch: {id}"),
            ));
        }

        let record = GraphRecord::Edge {
            id,
            schema_version: required_u32_property(
                record_id,
                "schema_version",
                edge.get_property("schema_version"),
            )?,
            label: parse_edge_label(
                record_id,
                &required_str_property(record_id, "label", edge.get_property("label"))?,
            )?,
            source: required_str_property(
                record_id,
                "source_codegraph_id",
                edge.get_property("source_codegraph_id"),
            )?,
            target: required_str_property(
                record_id,
                "target_codegraph_id",
                edge.get_property("target_codegraph_id"),
            )?,
            confidence: optional_str_property(
                record_id,
                "confidence",
                edge.get_property("confidence"),
            )?,
            resolution: optional_str_property(
                record_id,
                "resolution",
                edge.get_property("resolution"),
            )?
            .as_deref()
            .map(|value| {
                crate::ir::CallResolution::from_wire(value).ok_or_else(|| {
                    read_back_error(record_id, format!("resolution invalid: {value}"))
                })
            })
            .transpose()?,
            frame_resolution: optional_str_property(
                record_id,
                "frame_resolution",
                edge.get_property("frame_resolution"),
            )?
            .as_deref()
            .map(|value| {
                crate::ir::FrameResolution::from_wire(value).ok_or_else(|| {
                    read_back_error(record_id, format!("frame_resolution invalid: {value}"))
                })
            })
            .transpose()?,
            frame_index: optional_str_property(
                record_id,
                "frame_index",
                edge.get_property("frame_index"),
            )?
            .as_deref()
            .map(|value| {
                value.parse::<u32>().map_err(|_| {
                    read_back_error(record_id, format!("frame_index invalid: {value}"))
                })
            })
            .transpose()?,
            basis: optional_str_property(record_id, "basis", edge.get_property("basis"))?
                .as_deref()
                .map(|value| {
                    crate::ir::CorrelationBasis::from_wire(value).ok_or_else(|| {
                        read_back_error(record_id, format!("basis invalid: {value}"))
                    })
                })
                .transpose()?,
            is_exhaustive: parse_is_exhaustive_property(
                record_id,
                optional_str_property(
                    record_id,
                    "is_exhaustive",
                    edge.get_property("is_exhaustive"),
                )?
                .as_deref(),
            )?,
            import_scope: optional_str_property(
                record_id,
                "import_scope",
                edge.get_property("import_scope"),
            )?
            .as_deref()
            .map(|value| {
                crate::ir::ImportScope::from_wire(value).ok_or_else(|| {
                    read_back_error(record_id, format!("import_scope invalid: {value}"))
                })
            })
            .transpose()?,
            call_site_spans: optional_str_property(
                record_id,
                "call_site_spans_json",
                edge.get_property("call_site_spans_json"),
            )?
            .as_deref()
            .map(|json| {
                serde_json::from_str::<Vec<SourceSpan>>(json).map_err(|error| {
                    read_back_error(record_id, format!("call_site_spans_json invalid: {error}"))
                })
            })
            .transpose()?,
            temporal: temporal_from_properties(record_id, |key| edge.get_property(key))?
                .map(Into::into),
            summary: required_str_property(record_id, "summary", edge.get_property("summary"))?,
            producer: optional_str_property(
                record_id,
                "producer_json",
                edge.get_property("producer_json"),
            )?
            .as_deref()
            .map(serde_json::from_str::<Shared<Producer>>)
            .transpose()
            .map_err(|e| read_back_error(record_id, format!("producer_json invalid: {e}")))?,
        };
        Ok(record)
    }

    /// Whether the stored edge version `edge_id` carries the Git commit
    /// `expected_commit` (`None`: no `git_commit` property, a non-temporal
    /// version).
    ///
    /// Edge classification asks whether ANY stored version of an ID
    /// reconstructs to the incoming record. The reconstructed
    /// `temporal.git_commit` is exactly this property
    /// ([`temporal_from_properties`]) and both sides of that comparison keep
    /// it, so a version whose commit differs can never be equal: checking one
    /// property here rules it out without rebuilding the whole record. A
    /// history store keeps one version per observing commit, so this is what
    /// keeps classification from rebuilding every version of every edge.
    ///
    /// # Errors
    ///
    /// Returns an error when the edge cannot be read or its `git_commit`
    /// property is not a string, exactly as the full read would.
    fn edge_version_commit_matches(
        &self,
        record_id: &str,
        edge_id: ::aletheiadb::EdgeId,
        expected_commit: Option<&str>,
    ) -> AdapterResult<bool> {
        let edge = self
            .view_edge(edge_id)
            .map_err(|error| read_back_error(record_id, error.to_string()))?;
        let stored = match edge.get_property("git_commit") {
            None => None,
            Some(value) => Some(value.as_str().ok_or_else(|| {
                read_back_error(record_id, "embedded property git_commit is not a string")
            })?),
        };
        Ok(stored == expected_commit)
    }

    fn read_edge_record(
        &self,
        record_id: &str,
        edge_id: ::aletheiadb::EdgeId,
    ) -> AdapterResult<GraphRecord> {
        let record = self.read_edge_record_internal(record_id, edge_id)?;
        validate_adapter_record_version(&record)?;
        Ok(record)
    }
}

/// Returns `true` if the identity payload indicates that the Repository is machine-local
/// and therefore unsafe for use in a shared store.
///
/// A `Remote` payload is only considered safe when `remote_url` is present and non-local.
/// A `LocalRootCommit` payload is only considered safe when `root_commit_sha` is present and
/// non-empty. A missing payload is treated as unsafe (legacy/unverifiable write path).
fn identity_payload_is_local(payload: &crate::ir::RepositoryIdentityPayload) -> bool {
    match payload.identity_source {
        IdentitySource::LocalPath => true,
        IdentitySource::Remote => payload
            .remote_url
            .as_deref()
            .is_none_or(is_local_remote_url),
        IdentitySource::LocalRootCommit => {
            payload.root_commit_sha.as_deref().is_none_or(str::is_empty)
        }
        IdentitySource::OperatorOverride => false,
    }
}

/// Converts a caller's transaction-time instant into the engine commit-clock
/// cutoff a bi-temporal read compares against.
///
/// `AletheiaDB` commit timestamps are hybrid logical clocks: whole
/// microseconds plus a logical counter that orders commits inside one
/// microsecond. The cutoff keeps the instant's microsecond and takes the
/// HIGHEST logical value, so "as of T" includes every commit whose wall clock
/// is at or before T — never a prefix of the commits that share T's
/// microsecond. Sub-microsecond precision in `as_of` is truncated (the engine
/// clock cannot resolve it). An instant past the engine's maximum valid
/// timestamp clamps to that maximum, which reads the whole store.
#[must_use]
pub fn commit_clock_cutoff(as_of: DateTime<Utc>) -> ::aletheiadb::Timestamp {
    let micros = as_of
        .timestamp_micros()
        .min(::aletheiadb::core::temporal::MAX_VALID_TIMESTAMP);
    ::aletheiadb::Timestamp::new(micros, u32::MAX).unwrap_or_else(|_| {
        // Unreachable: `micros` was clamped to the validated maximum above.
        ::aletheiadb::Timestamp::from(::aletheiadb::core::temporal::MAX_VALID_TIMESTAMP)
    })
}

fn read_back_error(record_id: &str, message: impl Into<String>) -> AdapterError {
    AdapterError::ReadBack {
        record_id: record_id.to_owned(),
        message: message.into(),
    }
}

/// Adds to a decode error what an operator needs to find the stored record
/// (issue #613): its domain, its storage ID and the command that lists it.
///
/// A stored record ID of no known domain is not repeated: damage can put any
/// stored text in its place, so the storage ID names the record instead.
fn name_stored_record(error: AdapterError, entity: &str, storage_id: u64) -> AdapterError {
    let AdapterError::ReadBack { record_id, message } = error else {
        return error;
    };
    let (record_id, domain) = match (
        undecodable::known_record_id(&record_id),
        crate::daemon::IngestDomain::of_id(&record_id),
    ) {
        (Some(_), Some(domain)) => (record_id, domain.as_str()),
        _ => (format!("(stored {entity} {storage_id})"), "unknown"),
    };
    AdapterError::ReadBack {
        record_id,
        message: format!(
            "{message} (domain {domain}, stored {entity} {storage_id}; `eg repair run --data-dir \
             <dir> --records` lists every stored record that does not decode)"
        ),
    }
}

/// Coalesce-relevant "observation key" of a log-domain node: the FULL scan
/// payload of the node, excluding only post-scan enrichment metadata. Two
/// physical versions of the same stable ID that share this key are the SAME
/// scan observation — e.g. an enrichment rewrite from `resolve-frames` /
/// `link-logs` that adds node-level `evidence_links` but leaves the log payload
/// (`LogPayload`) untouched — and must never be re-counted by
/// [`EmbeddedAletheiaSink::read_all_records_log_retained`]. Returns `None` for a
/// node that carries no coalesce-relevant log payload.
///
/// # Why the full payload, not just the occurrence triple
///
/// Two GENUINELY DISTINCT scan observations of one signature ID can share
/// identical `first_seen`/`last_seen`/`occurrence_count` yet differ in a
/// non-identity SCAN payload field — most notably the `frames` backtrace chain
/// captured at scan time (#322). A key on the occurrence triple alone would
/// treat those as one observation and drop the superseded version, so
/// `--data-dir` would UNDER-SUM versus the `--graph` path which retains and sums
/// both. Keying on the whole payload keeps every distinct scan payload while
/// still collapsing enrichment-only rewrites.
///
/// # Why `evidence_links` is excluded for free
///
/// `evidence_links` is a NODE-level field on [`GraphRecord::Node`], NOT part of
/// [`crate::ir::LogPayload`]. `resolve-frames` / `link-logs` enrichment mutates
/// only that node-level field (via `GraphRecord::with_evidence_links`), never
/// the payload, so serializing the payload naturally excludes enrichment
/// metadata: an enrichment rewrite has an identical payload → identical key →
/// collapses, while a distinct scan payload has a distinct key → is retained.
///
/// # Determinism
///
/// The key is `serde_json::to_string` of the matched payload variant. All log
/// payload structs (and `StackFrame`) are plain scalar/`Option` fields in a
/// fixed declaration order with no maps, so serialization is byte-stable across
/// runs — the same machinery that makes the graph JSONL byte-stable. The enum's
/// `#[serde(tag = "log_kind")]` discriminant keeps signature and bucket keyspaces
/// disjoint. `serde_json` cannot fail for these map-free structs; `.ok()` degrades
/// a theoretically-impossible failure to `None` (retain — never a silent
/// double-count).
///
/// * `ErrorSignature`: the full [`crate::ir::ErrorSignaturePayload`], including
///   the `frames` chain, so two observations differing only in captured frames
///   are retained.
/// * `LogOccurrenceBucket`: the full bucket payload, which since issue #361
///   carries the owning `source_id` as an identity input — so distinct sources
///   get distinct payload keys AND distinct record IDs, while a byte-identical
///   rescan is already write-deduped. This is effectively a no-op for buckets
///   (same ID ⟹ same content), but the rule is applied uniformly.
fn log_observation_key(record: &GraphRecord) -> Option<String> {
    let payload = record.log_payload()?;
    match payload {
        crate::ir::LogPayload::ErrorSignature(_)
        | crate::ir::LogPayload::LogOccurrenceBucket(_) => serde_json::to_string(payload).ok(),
        crate::ir::LogPayload::LogSource(_)
        | crate::ir::LogPayload::LogEvent(_)
        | crate::ir::LogPayload::SpanSignature(_)
        | crate::ir::LogPayload::SpanBucket(_) => None,
    }
}

/// Returns `true` for a `GraphRecord::Node` whose kind is one of the two
/// non-temporal log-domain kinds (`ErrorSignature` / `LogOccurrenceBucket`) —
/// exactly the node records the retained reads strip and replace with
/// [`EmbeddedAletheiaSink::retained_log_observation_records`] (issue #363).
/// Edges and tombstones report `None` from `node_kind_name` and are never
/// matched, so `LogSource` / `LogEvent` nodes and all non-log records pass
/// through untouched.
fn is_log_domain_node(record: &GraphRecord) -> bool {
    matches!(
        record.node_kind_name(),
        Some("ErrorSignature" | "LogOccurrenceBucket")
    )
}

fn check_read_deadline(record_id: &str, deadline: Option<Instant>) -> AdapterResult<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(AdapterError::TimedOut {
            record_id: record_id.to_owned(),
        });
    }
    Ok(())
}

fn required_str_property(
    record_id: &str,
    key: &str,
    value: Option<&::aletheiadb::PropertyValue>,
) -> AdapterResult<String> {
    optional_str_property(record_id, key, value)?.ok_or_else(|| {
        read_back_error(record_id, format!("missing embedded string property {key}"))
    })
}

fn optional_str_property(
    record_id: &str,
    key: &str,
    value: Option<&::aletheiadb::PropertyValue>,
) -> AdapterResult<Option<String>> {
    value.map_or(Ok(None), |value| {
        value
            .as_str()
            .map(|value| Some(value.to_owned()))
            .ok_or_else(|| {
                read_back_error(
                    record_id,
                    format!("embedded property {key} is not a string"),
                )
            })
    })
}

fn required_u32_property(
    record_id: &str,
    key: &str,
    value: Option<&::aletheiadb::PropertyValue>,
) -> AdapterResult<u32> {
    let raw = value
        .and_then(::aletheiadb::PropertyValue::as_int)
        .ok_or_else(|| {
            read_back_error(
                record_id,
                format!("missing embedded integer property {key}"),
            )
        })?;
    u32::try_from(raw).map_err(|error| {
        read_back_error(
            record_id,
            format!("embedded integer property {key} is out of range: {error}"),
        )
    })
}

fn optional_usize_property(
    record_id: &str,
    key: &str,
    value: Option<&::aletheiadb::PropertyValue>,
) -> AdapterResult<Option<usize>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let raw = value.as_int().ok_or_else(|| {
        read_back_error(
            record_id,
            format!("embedded property {key} is not an integer"),
        )
    })?;
    usize::try_from(raw).map(Some).map_err(|error| {
        read_back_error(
            record_id,
            format!("embedded integer property {key} is out of range: {error}"),
        )
    })
}

fn source_span_from_properties<'a>(
    record_id: &str,
    get: impl Fn(&str) -> Option<&'a ::aletheiadb::PropertyValue>,
) -> AdapterResult<Option<SourceSpan>> {
    let start_byte = optional_usize_property(record_id, "start_byte", get("start_byte"))?;
    let end_byte = optional_usize_property(record_id, "end_byte", get("end_byte"))?;
    let start_line = optional_usize_property(record_id, "start_line", get("start_line"))?;
    let end_line = optional_usize_property(record_id, "end_line", get("end_line"))?;

    match (start_byte, end_byte, start_line, end_line) {
        (None, None, None, None) => Ok(None),
        (Some(start_byte), Some(end_byte), Some(start_line), Some(end_line)) => {
            // Columns are optional extras: present when the producer recorded
            // them, absent (UNKNOWN) on legacy records; they never participate
            // in the all-or-nothing span check (issue #463).
            let start_column =
                optional_usize_property(record_id, "start_column", get("start_column"))?;
            let end_column = optional_usize_property(record_id, "end_column", get("end_column"))?;
            Ok(Some(SourceSpan {
                start_byte,
                end_byte,
                start_line,
                end_line,
                start_column,
                end_column,
            }))
        }
        _ => Err(read_back_error(
            record_id,
            "embedded source span is only partially present",
        )),
    }
}

/// Whether `record` is an observation of one commit (`scan-history`) rather
/// than a current-state record.
const fn is_commit_stamped(record: &GraphRecord) -> bool {
    matches!(
        record,
        GraphRecord::Node {
            temporal: Some(_),
            ..
        } | GraphRecord::Edge {
            temporal: Some(_),
            ..
        }
    )
}

/// Whether `tombstone_id` is the repository-eviction tombstone of `deleted_id`.
fn is_eviction_tombstone_id(tombstone_id: &str, deleted_id: &str) -> bool {
    tombstone_id == crate::repo_evict::eviction_tombstone_id(deleted_id).0
}

/// Whether an edge with no commit names a code record, not one of its versions.
///
/// True for every domain but the code graph: a log, a review or an agent says
/// which symbol or file it means. A code edge with no commit beside code at
/// several commits is a fact about an unknown one of them, so it is refused.
fn names_a_record_not_a_version(edge_id: &str) -> bool {
    crate::schema_version::domain_from_record_id(edge_id)
        .is_some_and(|domain| domain != crate::ir::Domain::CodeGraph.as_str())
}

fn edge_record_git_commit(record: &GraphRecord) -> Option<&str> {
    match record {
        GraphRecord::Edge {
            temporal: Some(temporal),
            ..
        } => Some(temporal.git_commit.as_str()),
        GraphRecord::Edge { temporal: None, .. }
        | GraphRecord::Node { .. }
        | GraphRecord::Tombstone { .. } => None,
    }
}

fn temporal_from_properties<'a>(
    record_id: &str,
    get: impl Fn(&str) -> Option<&'a ::aletheiadb::PropertyValue>,
) -> AdapterResult<Option<TemporalMetadata>> {
    let Some(git_commit) = optional_str_property(record_id, "git_commit", get("git_commit"))?
    else {
        return Ok(None);
    };
    let parents =
        optional_str_property(record_id, "git_parent_commits", get("git_parent_commits"))?
            .map(|parents| parents.split_whitespace().map(ToOwned::to_owned).collect())
            .unwrap_or_default();

    Ok(Some(TemporalMetadata {
        git_commit,
        git_parent_commits: parents,
        valid_time: required_str_property(record_id, "valid_time", get("valid_time"))?,
        author_time: optional_str_property(record_id, "author_time", get("author_time"))?,
        observed_at: required_str_property(record_id, "observed_at", get("observed_at"))?,
        valid_time_source: optional_str_property(
            record_id,
            "valid_time_source",
            get("valid_time_source"),
        )?,
    }))
}

fn temporal_read_key_from_properties<'a>(
    record_id: &str,
    get: impl Fn(&str) -> Option<&'a ::aletheiadb::PropertyValue>,
) -> AdapterResult<Option<TemporalReadKey>> {
    let Some(git_commit) = optional_str_property(record_id, "git_commit", get("git_commit"))?
    else {
        return Ok(None);
    };

    Ok(Some(TemporalReadKey {
        valid_time: required_rfc3339_property(record_id, "valid_time", get("valid_time"))?,
        observed_at: required_rfc3339_property(record_id, "observed_at", get("observed_at"))?,
        git_commit,
    }))
}

/// Stable IDs whose repeated occurrences in one bulk call are provably
/// order-independent, so the bulk driver may batch them instead of
/// degrading each to its own per-record transaction.
///
/// An ID qualifies when EVERY occurrence is a temporal node or edge whose
/// observation key parses, and no two occurrences share a `git_commit` —
/// the shape `eg scan-history` emits for one record observed at many
/// commits. Such occurrences never influence each other's write:
///
/// - a temporal node is classified against its own observation key
///   ([`NodeLookupIndex::node_for_observation`]); distinct commits are
///   distinct keys, so a pending sibling can never be the version it
///   matches;
/// - an edge is classified `Matched` only against a stored version EQUAL to
///   it, and a sibling with a different commit is never equal, so a pending
///   sibling can only turn `Mismatched` into `Missing` — both write;
/// - edge endpoints resolve against nodes, never against other edges, and a
///   pending in-chunk endpoint write still splits the chunk
///   ([`BulkEndpoint::PerRecord`]);
/// - writes, sequence stamps, bookkeeping, and verification still run in
///   stream order, so physical IDs and handles match the sequential path.
///
/// Anything else repeated — a same-commit duplicate, a non-temporal
/// occurrence, an unparseable key, a tombstone — stays interference, and the
/// caller also removes IDs that are actively tombstoned in the store or
/// targeted by a tombstone in the same call (the first revival makes the
/// tombstone stale, which changes how every later observation classifies).
fn independent_temporal_observation_ids<'a>(records: &[&'a GraphRecord]) -> BTreeSet<&'a str> {
    let mut commits_by_id: BTreeMap<&'a str, Option<BTreeSet<&'a str>>> = BTreeMap::new();
    for &record in records {
        let commit = match record {
            GraphRecord::Node {
                temporal: Some(temporal),
                ..
            }
            | GraphRecord::Edge {
                temporal: Some(temporal),
                ..
            } if temporal_read_key_from_metadata(record.id(), temporal).is_some() => {
                Some(temporal.git_commit.as_str())
            }
            _ => None,
        };
        let entry = commits_by_id
            .entry(record.id())
            .or_insert_with(|| Some(BTreeSet::new()));
        let still_independent = match (entry.as_mut(), commit) {
            (Some(seen), Some(commit)) => seen.insert(commit),
            _ => false,
        };
        if !still_independent {
            *entry = None;
        }
    }
    commits_by_id
        .into_iter()
        .filter_map(|(id, commits)| commits.map(|_| id))
        .collect()
}

fn temporal_read_key_from_metadata(
    _record_id: &str,
    temporal: &TemporalMetadata,
) -> Option<TemporalReadKey> {
    Some(TemporalReadKey {
        valid_time: DateTime::parse_from_rfc3339(&temporal.valid_time)
            .map(|timestamp| timestamp.with_timezone(&Utc))
            .ok()?,
        observed_at: DateTime::parse_from_rfc3339(&temporal.observed_at)
            .map(|timestamp| timestamp.with_timezone(&Utc))
            .ok()?,
        git_commit: temporal.git_commit.clone(),
    })
}

fn required_rfc3339_property(
    record_id: &str,
    key: &str,
    value: Option<&::aletheiadb::PropertyValue>,
) -> AdapterResult<DateTime<Utc>> {
    let raw = required_str_property(record_id, key, value)?;
    DateTime::parse_from_rfc3339(&raw)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|error| {
            read_back_error(
                record_id,
                format!("embedded timestamp property {key} is not RFC3339: {error}"),
            )
        })
}

fn should_replace_read_back_candidate<Id: Ord>(
    current: Option<&ReadBackCandidate<Id>>,
    candidate: &ReadBackCandidate<Id>,
) -> bool {
    let Some(current) = current else {
        return true;
    };

    match (&current.temporal_key, candidate.temporal_key.as_ref()) {
        (None, None) => candidate.storage_id > current.storage_id,
        (None, Some(_)) => true,
        (Some(current_key), Some(candidate_key)) => {
            candidate_key > current_key
                || (candidate_key == current_key && candidate.storage_id > current.storage_id)
        }
        (Some(_), None) => false,
    }
}

fn semantic_drift_from_properties<'a>(
    record_id: &str,
    get: impl Fn(&str) -> Option<&'a ::aletheiadb::PropertyValue>,
) -> AdapterResult<Option<Box<SemanticDriftMetadata>>> {
    let Some(provider) = optional_str_property(
        record_id,
        "embedding_model_provider",
        get("embedding_model_provider"),
    )?
    else {
        return Ok(None);
    };

    Ok(Some(Box::new(SemanticDriftMetadata {
        embedding_model: EmbeddingModel {
            provider,
            name: required_str_property(
                record_id,
                "embedding_model_name",
                get("embedding_model_name"),
            )?,
            version: required_str_property(
                record_id,
                "embedding_model_version",
                get("embedding_model_version"),
            )?,
            dim: required_u32_property(
                record_id,
                "embedding_model_dim",
                get("embedding_model_dim"),
            )?,
            content_hash: required_str_property(
                record_id,
                "embedding_model_content_hash",
                get("embedding_model_content_hash"),
            )?,
        },
        target_record_id: required_str_property(
            record_id,
            "drift_target_record_id",
            get("drift_target_record_id"),
        )?,
        prior_record_id: required_str_property(
            record_id,
            "drift_prior_record_id",
            get("drift_prior_record_id"),
        )?,
        before_git_commit: required_str_property(
            record_id,
            "before_git_commit",
            get("before_git_commit"),
        )?,
        after_git_commit: required_str_property(
            record_id,
            "after_git_commit",
            get("after_git_commit"),
        )?,
        before_valid_time: required_str_property(
            record_id,
            "before_valid_time",
            get("before_valid_time"),
        )?,
        after_valid_time: required_str_property(
            record_id,
            "after_valid_time",
            get("after_valid_time"),
        )?,
        metric_kind: parse_metric_kind(
            record_id,
            &required_str_property(record_id, "drift_metric_kind", get("drift_metric_kind"))?,
        )?,
        score: required_f64_text_property(record_id, "drift_score", get("drift_score"))?,
        selection_threshold: required_f64_text_property(
            record_id,
            "drift_selection_threshold",
            get("drift_selection_threshold"),
        )?,
        selection_basis: parse_selection_basis(
            record_id,
            &required_str_property(
                record_id,
                "drift_selection_basis",
                get("drift_selection_basis"),
            )?,
        )?,
    })))
}

fn required_f64_text_property(
    record_id: &str,
    key: &str,
    value: Option<&::aletheiadb::PropertyValue>,
) -> AdapterResult<f64> {
    required_str_property(record_id, key, value)?
        .parse::<f64>()
        .map_err(|error| read_back_error(record_id, format!("{key} parse error: {error}")))
}

fn parse_metric_kind(record_id: &str, metric: &str) -> AdapterResult<MetricKind> {
    match metric {
        "cosine_distance" => Ok(MetricKind::CosineDistance),
        "l2_distance" => Ok(MetricKind::L2Distance),
        "learned_delta_v1" => Ok(MetricKind::LearnedDeltaV1),
        _ => Err(read_back_error(
            record_id,
            format!("unknown semantic drift metric_kind {metric}"),
        )),
    }
}

fn parse_selection_basis(record_id: &str, basis: &str) -> AdapterResult<SelectionBasis> {
    match basis {
        "threshold_only" => Ok(SelectionBasis::ThresholdOnly),
        "top_k_per_pair" => Ok(SelectionBasis::TopKPerPair),
        "top_k_per_symbol" => Ok(SelectionBasis::TopKPerSymbol),
        _ => Err(read_back_error(
            record_id,
            format!("unknown semantic drift selection_basis {basis}"),
        )),
    }
}

fn parse_node_kind(record_id: &str, kind: &str) -> AdapterResult<NodeKind> {
    match kind {
        "Repository" => Ok(NodeKind::Repository),
        "File" => Ok(NodeKind::File),
        "Module" => Ok(NodeKind::Module),
        "Symbol" => Ok(NodeKind::Symbol),
        "Import" => Ok(NodeKind::Import),
        "Diagnostic" => Ok(NodeKind::Diagnostic),
        "PanicRiskSite" => Ok(NodeKind::PanicRiskSite),
        "DebtMarker" => Ok(NodeKind::DebtMarker),
        "UnsafeSite" => Ok(NodeKind::UnsafeSite),
        // Lint-suppression facts (issue #227): written by `node_label` from
        // the start but missing here, so every embedded read-back of a
        // LintSuppression node failed with "unknown embedded node kind".
        "LintSuppression" => Ok(NodeKind::LintSuppression),
        "Commit" => Ok(NodeKind::Commit),
        "Change" => Ok(NodeKind::Change),
        "SemanticDrift" => Ok(NodeKind::SemanticDrift),
        "EmbeddingModel" => Ok(NodeKind::EmbeddingModel),
        "EmbeddingVector" => Ok(NodeKind::EmbeddingVector),
        "Agent" => Ok(NodeKind::Agent),
        "AgentSession" => Ok(NodeKind::AgentSession),
        "Observation" => Ok(NodeKind::Observation),
        "Task" => Ok(NodeKind::Task),
        "AcceptanceCriterion" => Ok(NodeKind::AcceptanceCriterion),
        "ExternalLink" => Ok(NodeKind::ExternalLink),
        "Product" => Ok(NodeKind::Product),
        "Project" => Ok(NodeKind::Project),
        "Plan" => Ok(NodeKind::Plan),
        "GitHubIssue" => Ok(NodeKind::GitHubIssue),
        "PR" => Ok(NodeKind::PR),
        "Review" => Ok(NodeKind::Review),
        "ExternalIdentity" => Ok(NodeKind::ExternalIdentity),
        "ReviewStateTransition" => Ok(NodeKind::ReviewStateTransition),
        "LocalTask" => Ok(NodeKind::LocalTask),
        "Artifact" => Ok(NodeKind::Artifact),
        "Verification" => Ok(NodeKind::Verification),
        "CommandEvidence" => Ok(NodeKind::CommandEvidence),
        "AgentRun" => Ok(NodeKind::AgentRun),
        "AgentTurn" => Ok(NodeKind::AgentTurn),
        "ToolCall" => Ok(NodeKind::ToolCall),
        "CommandRun" => Ok(NodeKind::CommandRun),
        "FileEdit" => Ok(NodeKind::FileEdit),
        "PatchArtifact" => Ok(NodeKind::PatchArtifact),
        "ADR" => Ok(NodeKind::Adr),
        "PRD" => Ok(NodeKind::Prd),
        "PlanDoc" => Ok(NodeKind::PlanDoc),
        "Failure" => Ok(NodeKind::Failure),
        "Decision" => Ok(NodeKind::Decision),
        "TestRun" => Ok(NodeKind::TestRun),
        "CIStatus" => Ok(NodeKind::CIStatus),
        "BenchmarkRun" => Ok(NodeKind::BenchmarkRun),
        "CoverageReport" => Ok(NodeKind::CoverageReport),
        "ProofResult" => Ok(NodeKind::ProofResult),
        "PromoteCandidate" => Ok(NodeKind::PromoteCandidate),
        "PromotionPrompt" => Ok(NodeKind::PromotionPrompt),
        "PromotionDecision" => Ok(NodeKind::PromotionDecision),
        "Preference" => Ok(NodeKind::Preference),
        "WorkflowRule" => Ok(NodeKind::WorkflowRule),
        "NamingDecision" => Ok(NodeKind::NamingDecision),
        "Constraint" => Ok(NodeKind::Constraint),
        "CostUsage" => Ok(NodeKind::CostUsage),
        "Retraction" => Ok(NodeKind::Retraction),
        "RetirementReceipt" => Ok(NodeKind::RetirementReceipt),
        "ReinstatementReceipt" => Ok(NodeKind::ReinstatementReceipt),
        "DependencyDeclaration" => Ok(NodeKind::DependencyDeclaration),
        "ScanCoverage" => Ok(NodeKind::ScanCoverage),
        // History-replay window summary (issue #256).
        "HistoryReplayWindow" => Ok(NodeKind::HistoryReplayWindow),
        // History-replay resume marker (issue #224).
        "HistoryReplayTip" => Ok(NodeKind::HistoryReplayTip),
        // Log-signature node kinds (issues #319 / #320).
        "LogSource" => Ok(NodeKind::LogSource),
        "ErrorSignature" => Ok(NodeKind::ErrorSignature),
        "LogEvent" => Ok(NodeKind::LogEvent),
        "LogOccurrenceBucket" => Ok(NodeKind::LogOccurrenceBucket),
        // Span rollups ride the log domain (ADR spans-in-the-index).
        "SpanSignature" => Ok(NodeKind::SpanSignature),
        "SpanBucket" => Ok(NodeKind::SpanBucket),
        _ => Err(read_back_error(
            record_id,
            format!("unknown embedded node kind {kind}"),
        )),
    }
}

/// Parses the persisted `is_exhaustive` marker string on a `CONSTRUCTS` edge
/// (issue #443) back into `Option<bool>`. `None` when absent (every
/// non-`CONSTRUCTS` edge, or a legacy record); a malformed value fails closed.
fn parse_is_exhaustive_property(
    record_id: &str,
    value: Option<&str>,
) -> AdapterResult<Option<bool>> {
    match value {
        None => Ok(None),
        Some("true") => Ok(Some(true)),
        Some("false") => Ok(Some(false)),
        Some(other) => Err(read_back_error(
            record_id,
            format!("is_exhaustive invalid: {other}"),
        )),
    }
}

fn parse_edge_label(record_id: &str, label: &str) -> AdapterResult<EdgeLabel> {
    match label {
        "CONTAINS" => Ok(EdgeLabel::Contains),
        "DEFINES" => Ok(EdgeLabel::Defines),
        "IMPORTS" => Ok(EdgeLabel::Imports),
        "REFERENCES" => Ok(EdgeLabel::References),
        "CALLS" => Ok(EdgeLabel::Calls),
        "IMPLEMENTS" => Ok(EdgeLabel::Implements),
        "MENTIONS" => Ok(EdgeLabel::Mentions),
        "CHANGED_IN" => Ok(EdgeLabel::ChangedIn),
        "PARENT_OF" => Ok(EdgeLabel::ParentOf),
        "DRIFTS_FROM" => Ok(EdgeLabel::DriftsFrom),
        "DRIFTS_PRIOR" => Ok(EdgeLabel::DriftsPrior),
        "MEASURED_BY" => Ok(EdgeLabel::MeasuredBy),
        "SESSION_OF" => Ok(EdgeLabel::SessionOf),
        "AUTHORED_BY" => Ok(EdgeLabel::AuthoredBy),
        "HAS_EVIDENCE" => Ok(EdgeLabel::HasEvidence),
        "OBSERVES" => Ok(EdgeLabel::Observes),
        "MENTIONS_SYMBOL" => Ok(EdgeLabel::MentionsSymbol),
        "TOUCHED_FILE" => Ok(EdgeLabel::TouchedFile),
        "PRODUCED_PATCH" => Ok(EdgeLabel::ProducedPatch),
        "PRODUCED_EVIDENCE" => Ok(EdgeLabel::ProducedEvidence),
        "VALIDATED_BY" => Ok(EdgeLabel::ValidatedBy),
        "CLOSES_ACCEPTANCE_CRITERION" => Ok(EdgeLabel::ClosesAcceptanceCriterion),
        "OWNED_BY_TASK" => Ok(EdgeLabel::OwnedByTask),
        "EXTERNAL_HANDLE" => Ok(EdgeLabel::ExternalHandle),
        "DEPENDS_ON" => Ok(EdgeLabel::DependsOn),
        "TOUCHES_FILE" => Ok(EdgeLabel::TouchesFile),
        "MERGED_AS" => Ok(EdgeLabel::MergedAs),
        "REVIEWS_COMMIT" => Ok(EdgeLabel::ReviewsCommit),
        "REVIEWED_BY" => Ok(EdgeLabel::ReviewedBy),
        "REQUESTED_REVIEW_FROM" => Ok(EdgeLabel::RequestedReviewFrom),
        "TRANSITIONS_REVIEW" => Ok(EdgeLabel::TransitionsReview),
        "FAILED_ON" => Ok(EdgeLabel::FailedOn),
        "EXPLAINS_CHANGE" => Ok(EdgeLabel::ExplainsChange),
        "REFERENCES_TASK" => Ok(EdgeLabel::ReferencesTask),
        "CONTRADICTS" => Ok(EdgeLabel::Contradicts),
        "SUPERSEDES" => Ok(EdgeLabel::Supersedes),
        "PROPOSED_BY" => Ok(EdgeLabel::ProposedBy),
        "PROMPTED_FOR" => Ok(EdgeLabel::PromptedFor),
        "DECIDED_ON" => Ok(EdgeLabel::DecidedOn),
        "MATERIALIZED_AS" => Ok(EdgeLabel::MaterializedAs),
        "REVOKED_BY" => Ok(EdgeLabel::RevokedBy),
        "SCOPED_TO_REPO" => Ok(EdgeLabel::ScopedToRepo),
        "RELATES_TO" => Ok(EdgeLabel::RelatesTo),
        // Log-signature edge labels (issues #319 / #320).
        "FINGERPRINTED_AS" => Ok(EdgeLabel::FingerprintedAs),
        "CAPTURED_FROM" => Ok(EdgeLabel::CapturedFrom),
        "AGGREGATES" => Ok(EdgeLabel::Aggregates),
        "FRAME_RESOLVES_TO" => Ok(EdgeLabel::FrameResolvesTo),
        "EMITTED_DURING" => Ok(EdgeLabel::EmittedDuring),
        // Struct-literal construction edge (issue #443).
        "CONSTRUCTS" => Ok(EdgeLabel::Constructs),
        // Route-registration edge (issue #445).
        "REGISTERS_ROUTE" => Ok(EdgeLabel::RegistersRoute),
        _ => Err(read_back_error(
            record_id,
            format!("unknown embedded edge label {label}"),
        )),
    }
}

/// Marker text `AletheiaDB` 0.2.0 emits when it refuses to open a data
/// directory holding an unreplayed pre-v13 WAL tail.
///
/// Upstream this is `StorageError::PreV13WalTailRequiresMigration`, whose
/// `Display` is `"pre-v13 (0.1.x) WAL tail cannot be replayed safely: {reason}"`.
/// Matched on the stable leading phrase rather than the variable `reason`.
const PRE_V13_WAL_TAIL_MARKER: &str = "pre-v13";

/// Augments an embedded-store OPEN failure with Egregore-specific remediation.
///
/// The case that matters is `AletheiaDB` 0.2.0's refusal to replay a pre-v13
/// WAL tail. Upstream's own message is accurate but speaks in `AletheiaDB`
/// terms; an Egregore operator hitting it has a concrete cause — the data dir
/// was last written by an `eg` binary linked against `AletheiaDB` 0.1.x and was
/// not shut down cleanly — and a concrete remedy, so the raw string is prefixed
/// with both rather than passed through bare.
///
/// This is a refusal, not corruption: 0.1.x stored WAL labels as process-local
/// interner ids, and replaying them under 0.2.0's differently-ordered interner
/// would resolve them to unrelated strings. Upstream refuses instead of
/// silently corrupting every entity recovered from the tail. Nothing in the
/// directory is modified by the failed open.
///
/// Any other open error passes through verbatim.
fn classify_open_error(data_dir: &Path, message: &str) -> String {
    if message.contains(PRE_V13_WAL_TAIL_MARKER) {
        return format!(
            "embedded store {} was written by an older Egregore build (AletheiaDB 0.1.x) and \
             still holds an unreplayed write-ahead-log tail, which AletheiaDB 0.2.0 refuses to \
             replay because doing so would silently corrupt every recovered record's labels; \
             nothing was modified. Remedy: re-open the directory once with the previous `eg` \
             build so it drains its own WAL and shuts down cleanly, then re-run this command; \
             if that build is unavailable, re-ingest from JSONL into a FRESH --data-dir \
             (`eg export` against the old store still requires the old build). Upstream detail: \
             {message}",
            data_dir.display()
        );
    }
    message.to_owned()
}

/// The error for a write or a persist that the store refused.
fn store_error(record_id: &str, message: String) -> AdapterError {
    AdapterError::Rejected {
        record_id: record_id.to_owned(),
        message,
    }
}

fn base_properties(
    id: &str,
    record_type: &str,
    schema_version: u32,
    summary: &str,
) -> ::aletheiadb::PropertyMapBuilder {
    ::aletheiadb::PropertyMapBuilder::new()
        .insert("codegraph_id", id)
        .insert("record_type", record_type)
        .insert("schema_version", i64::from(schema_version))
        .insert("summary", summary)
}

/// `properties` with each string as the engine's shared copy of it.
///
/// A property built from a record owns its text, and the engine makes a second
/// copy of each text when it first persists its indexes. A store that was just
/// written then took far more memory than the same store after a reopen.
fn share_strings(properties: &::aletheiadb::PropertyMap) -> ::aletheiadb::PropertyMap {
    properties
        .iter()
        .map(|(key, value)| {
            let value = value.as_str().map_or_else(
                || value.clone(),
                |text| ::aletheiadb::PropertyValue::String(shared_text(text)),
            );
            (*key, value)
        })
        .collect()
}

fn insert_optional(
    builder: ::aletheiadb::PropertyMapBuilder,
    key: &str,
    value: Option<&str>,
) -> ::aletheiadb::PropertyMapBuilder {
    if let Some(value) = value {
        builder.insert(key, value)
    } else {
        builder
    }
}

#[cfg(feature = "embeddings")]
fn span_from_properties<'a, F>(get: F) -> Option<SourceSpan>
where
    F: Fn(&str) -> Option<&'a ::aletheiadb::PropertyValue>,
{
    let start_byte = usize::try_from(get("start_byte")?.as_int()?).ok()?;
    let end_byte = usize::try_from(get("end_byte")?.as_int()?).ok()?;
    let start_line = usize::try_from(get("start_line")?.as_int()?).ok()?;
    let end_line = usize::try_from(get("end_line")?.as_int()?).ok()?;
    // Columns are optional: legacy records carry none (issue #463).
    let start_column = get("start_column")
        .and_then(::aletheiadb::PropertyValue::as_int)
        .and_then(|raw| usize::try_from(raw).ok());
    let end_column = get("end_column")
        .and_then(::aletheiadb::PropertyValue::as_int)
        .and_then(|raw| usize::try_from(raw).ok());
    Some(SourceSpan {
        start_byte,
        end_byte,
        start_line,
        end_line,
        start_column,
        end_column,
    })
}

fn insert_span(
    builder: ::aletheiadb::PropertyMapBuilder,
    span: SourceSpan,
) -> ::aletheiadb::PropertyMapBuilder {
    let builder = builder
        .insert(
            "start_byte",
            i64::try_from(span.start_byte).unwrap_or(i64::MAX),
        )
        .insert("end_byte", i64::try_from(span.end_byte).unwrap_or(i64::MAX))
        .insert(
            "start_line",
            i64::try_from(span.start_line).unwrap_or(i64::MAX),
        )
        .insert("end_line", i64::try_from(span.end_line).unwrap_or(i64::MAX));
    // Column properties are only written when the producer recorded them;
    // their absence on read-back means UNKNOWN (issue #463).
    let builder = match span.start_column {
        Some(column) => builder.insert("start_column", i64::try_from(column).unwrap_or(i64::MAX)),
        None => builder,
    };
    match span.end_column {
        Some(column) => builder.insert("end_column", i64::try_from(column).unwrap_or(i64::MAX)),
        None => builder,
    }
}

fn insert_temporal(
    mut builder: ::aletheiadb::PropertyMapBuilder,
    temporal: Option<&crate::ir::TemporalMetadata>,
) -> ::aletheiadb::PropertyMapBuilder {
    if let Some(temporal) = temporal {
        builder = builder
            .insert("git_commit", temporal.git_commit.as_str())
            .insert("valid_time", temporal.valid_time.as_str())
            .insert("observed_at", temporal.observed_at.as_str());
        if let Some(author_time) = &temporal.author_time {
            builder = builder.insert("author_time", author_time.as_str());
        }
        if !temporal.git_parent_commits.is_empty() {
            builder = builder.insert("git_parent_commits", temporal.git_parent_commits.join(" "));
        }
        if let Some(source) = &temporal.valid_time_source {
            builder = builder.insert("valid_time_source", source.as_str());
        }
    }
    builder
}

fn insert_semantic_drift(
    mut builder: ::aletheiadb::PropertyMapBuilder,
    drift: Option<&crate::ir::SemanticDriftMetadata>,
) -> ::aletheiadb::PropertyMapBuilder {
    if let Some(drift) = drift {
        let score = drift.score.to_string();
        let threshold = drift.selection_threshold.to_string();
        builder = builder
            .insert(
                "embedding_model_provider",
                drift.embedding_model.provider.as_str(),
            )
            .insert("embedding_model_name", drift.embedding_model.name.as_str())
            .insert(
                "embedding_model_version",
                drift.embedding_model.version.as_str(),
            )
            .insert("embedding_model_dim", i64::from(drift.embedding_model.dim))
            .insert(
                "embedding_model_content_hash",
                drift.embedding_model.content_hash.as_str(),
            )
            .insert("drift_target_record_id", drift.target_record_id.as_str())
            .insert("drift_prior_record_id", drift.prior_record_id.as_str())
            .insert("before_git_commit", drift.before_git_commit.as_str())
            .insert("after_git_commit", drift.after_git_commit.as_str())
            .insert("before_valid_time", drift.before_valid_time.as_str())
            .insert("after_valid_time", drift.after_valid_time.as_str())
            .insert("drift_metric_kind", drift.metric_kind.as_str())
            .insert("drift_score", score.as_str())
            .insert("drift_selection_threshold", threshold.as_str())
            .insert("drift_selection_basis", drift.selection_basis.as_str());
    }
    builder
}

const fn node_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Repository
        | NodeKind::File
        | NodeKind::Module
        | NodeKind::Symbol
        | NodeKind::Import
        | NodeKind::Diagnostic
        | NodeKind::PanicRiskSite
        | NodeKind::DebtMarker
        | NodeKind::UnsafeSite
        | NodeKind::LintSuppression
        | NodeKind::Commit
        | NodeKind::Change
        | NodeKind::SemanticDrift
        | NodeKind::EmbeddingModel
        | NodeKind::EmbeddingVector
        | NodeKind::Agent
        | NodeKind::AgentSession
        | NodeKind::Observation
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
        | NodeKind::Verification
        | NodeKind::CommandEvidence
        | NodeKind::AgentRun
        | NodeKind::AgentTurn
        | NodeKind::ToolCall
        | NodeKind::CommandRun
        | NodeKind::FileEdit
        | NodeKind::PatchArtifact
        | NodeKind::Adr
        | NodeKind::Prd
        | NodeKind::PlanDoc
        | NodeKind::Failure
        | NodeKind::Decision
        | NodeKind::TestRun
        | NodeKind::CIStatus
        | NodeKind::BenchmarkRun
        | NodeKind::CoverageReport
        | NodeKind::ProofResult
        | NodeKind::PromoteCandidate
        | NodeKind::PromotionPrompt
        | NodeKind::PromotionDecision
        | NodeKind::Preference
        | NodeKind::WorkflowRule
        | NodeKind::NamingDecision
        | NodeKind::Constraint
        | NodeKind::CostUsage
        | NodeKind::Retraction
        | NodeKind::RetirementReceipt
        | NodeKind::ReinstatementReceipt
        | NodeKind::DependencyDeclaration
        | NodeKind::ScanCoverage
        | NodeKind::HistoryReplayWindow
        | NodeKind::HistoryReplayTip
        | NodeKind::LogSource
        | NodeKind::ErrorSignature
        | NodeKind::LogEvent
        | NodeKind::LogOccurrenceBucket
        | NodeKind::SpanSignature
        | NodeKind::SpanBucket => kind.as_str(),
    }
}

#[allow(dead_code)]
const fn _edge_label(label: EdgeLabel) -> &'static str {
    label.as_str()
}

/// Acquires the exclusive embedded write lease for `data_dir`.
///
/// A lease held by another live writer maps to the structured
/// [`AdapterError::Contended`] contract (issue #200): the refusal names the
/// holder when identifiable and always names the remedy, and no partial or
/// interleaved write is performed. Real I/O failures stay
/// [`AdapterError::Rejected`].
fn acquire_write_lease(data_dir: &Path) -> AdapterResult<StoreLease> {
    match StoreLease::try_acquire(data_dir) {
        Ok(Some(lease)) => Ok(lease),
        Ok(None) => Err(AdapterError::Contended {
            data_dir: data_dir.display().to_string(),
            message: write_lease_contention_message(data_dir),
        }),
        Err(error) => Err(AdapterError::Rejected {
            record_id: "embedded-store".to_owned(),
            message: error.to_string(),
        }),
    }
}

/// Builds the contention diagnosis for a held write lease.
///
/// When runtime metadata identifies a running daemon as the holder, the
/// message says so and points writes at the daemon adapter. Otherwise the
/// holder is an unidentified live embedded peer and the message names both
/// remedies: route concurrent writers through the daemon, or retry after the
/// current writer releases the store.
fn write_lease_contention_message(data_dir: &Path) -> String {
    let dir = data_dir.display();
    crate::daemon::live_daemon_holder_hint(data_dir).map_or_else(
        || {
            format!(
                "another live writer holds the exclusive embedded write lease for store {dir}; \
                 no write was performed. Remedy: route concurrent writers through the daemon \
                 (`eg daemon start --data-dir {dir}`, then re-run with `--adapter daemon`), or \
                 retry after the current writer releases the store"
            )
        },
        |holder| {
            format!(
                "{holder} holds the exclusive embedded write lease for store {dir}; \
                 no write was performed. Remedy: route this write through the daemon \
                 (re-run with `--adapter daemon`), or stop it \
                 (`eg daemon stop --data-dir {dir}`) and retry"
            )
        },
    )
}

/// Candidate on-disk directories holding a persisted vector index for
/// `property`, most-likely first (issue #489).
///
/// The `indexes/` segment comes from `durable_config_for_data_dir` — the SAME
/// call `open_inner` configures the store with, so the probe and the engine
/// cannot disagree about which root they are talking about. The inner
/// `indexes/vector/<property>` layout is `IndexPersistenceManager`'s, which is
/// not public API; both the nested and the flattened form are probed so an
/// upstream layout change degrades this to the pre-#489 behavior (report
/// `absent`) rather than to a wrong answer.
#[cfg(feature = "embeddings")]
fn persisted_vector_index_dirs(data_dir: &Path, property: &str) -> Vec<PathBuf> {
    let persistence_root = ::aletheiadb::config::durable_config_for_data_dir(data_dir)
        .persistence
        .data_dir;
    vec![
        persistence_root
            .join("indexes")
            .join("vector")
            .join(property),
        persistence_root.join("vector").join(property),
    ]
}

/// Classifies a store's vector index for `property` when the engine did NOT
/// register it (issue #489).
///
/// A registered index is `Loaded` and never reaches here. What is left is the
/// pair `AletheiaDB` 0.2.0's skip-on-load made indistinguishable through the
/// engine handle: persisted index state present (the index was built and then
/// corrupted, truncated, or made unreadable) versus nothing there at all (the
/// store was never `--embed`ed).
///
/// The property DIRECTORY existing is the deciding signal, not any single file:
/// upstream's loader requires `meta.idx`, so a property directory that survives
/// with any subset of the artifacts — including none — is exactly a directory
/// the loader skipped. Only a store with no such directory is honestly `Absent`.
///
/// Strictly read-only, and deterministic: artifacts are reported in the fixed
/// [`VECTOR_INDEX_ARTIFACT_FILES`] order, never in directory-iteration order.
#[cfg(feature = "embeddings")]
fn probe_persisted_vector_index(
    data_dir: &Path,
    property: &str,
) -> crate::embeddings::VectorIndexState {
    use crate::embeddings::VectorIndexState;

    for dir in persisted_vector_index_dirs(data_dir, property) {
        if !dir.is_dir() {
            continue;
        }
        return VectorIndexState::Unreadable {
            artifacts: VECTOR_INDEX_ARTIFACT_FILES
                .iter()
                .copied()
                .filter(|name| dir.join(name).exists())
                .collect(),
        };
    }
    VectorIndexState::Absent
}

/// Deletes the persisted `embedding` vector-index artifacts for a data dir
/// (issue #167).
///
/// Used when re-embedding changes the vector dimension: `AletheiaDB` 0.2.0
/// has no API to change a loaded vector index's dimension, so the old
/// artifacts are removed and a fresh index is enabled at the new dimension.
/// Only the `embedding` property directory is removed — graph data, the WAL,
/// and every other index are untouched.
///
/// Returns the number of property directories removed (0, 1, or 2).
///
/// # Errors
///
/// Returns the underlying [`std::io::Error`] when a directory cannot be
/// removed.
#[cfg(feature = "embeddings")]
pub fn remove_persisted_vector_index(data_dir: &Path) -> std::io::Result<usize> {
    let mut removed = 0;
    for dir in persisted_vector_index_dirs(data_dir, EMBEDDING_INDEX_PROPERTY) {
        if dir.is_dir() {
            std::fs::remove_dir_all(&dir)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Builds the property PATCH that supersedes the fixed #104 identity record
/// with a new model's identity (issue #167).
///
/// The identity record's shape is fixed — it is always built by
/// [`crate::embeddings::embedding_index_identity_record`] — so patching the
/// four model-derived properties (`name`, `summary`, `embedding_model_json`,
/// `producer_json`) is exactly equivalent to a full node rewrite: every other
/// property (id, kind, domain, schema version) is identical between the old
/// and new record.
#[cfg(feature = "embeddings")]
fn reembed_identity_patch(
    target_model: &EmbeddingModel,
) -> AdapterResult<::aletheiadb::PropertyMap> {
    let record = crate::embeddings::embedding_index_identity_record(target_model);
    let GraphRecord::Node {
        name,
        summary,
        embedding_model: Some(model),
        producer: Some(producer),
        ..
    } = &record
    else {
        return Err(AdapterError::Rejected {
            record_id: crate::embeddings::embedding_index_identity_id(),
            message: "embedding_index_identity_record did not produce the expected node shape"
                .to_owned(),
        });
    };
    let mut builder = ::aletheiadb::PropertyMapBuilder::new();
    if let Some(name) = name {
        builder = builder.insert("name", name.as_str());
    }
    builder = builder.insert("summary", summary.as_str());
    let model_json =
        serde_json::to_string(model.as_ref()).map_err(|error| AdapterError::Rejected {
            record_id: crate::embeddings::embedding_index_identity_id(),
            message: format!("failed to serialize target model identity: {error}"),
        })?;
    builder = builder.insert("embedding_model_json", model_json.as_str());
    let producer_json =
        serde_json::to_string(producer).map_err(|error| AdapterError::Rejected {
            record_id: crate::embeddings::embedding_index_identity_id(),
            message: format!("failed to serialize identity producer: {error}"),
        })?;
    builder = builder.insert("producer_json", producer_json.as_str());
    Ok(builder.build())
}

fn is_fresh_data_dir(data_dir: &Path) -> bool {
    match fs::read_dir(data_dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

#[cfg(feature = "embeddings")]
fn semantic_candidate_fetch_limits(limit: usize, total_nodes: usize) -> Vec<usize> {
    if limit == 0 || total_nodes == 0 {
        return Vec::new();
    }

    let initial_limit = limit
        .saturating_mul(SEMANTIC_INITIAL_CANDIDATE_MULTIPLIER)
        .max(limit)
        .min(total_nodes);
    let max_limit = limit
        .saturating_mul(SEMANTIC_MAX_CANDIDATE_MULTIPLIER)
        .max(initial_limit)
        .min(total_nodes);

    let mut limits = vec![initial_limit];
    let mut current = initial_limit;
    while current < max_limit {
        current = current.saturating_mul(2).min(max_limit);
        if limits.last().copied() == Some(current) {
            break;
        }
        limits.push(current);
    }
    limits
}

/// Test-only concurrency gate for embedded stores.
///
/// Each embedded `AletheiaDB` store runs a `GroupCommit` background flush
/// thread whose write-acknowledgement path has a hard ~10s timeout (a
/// "deadlock detector", not a performance SLA). Under heavy parallel test load
/// — especially when the disk is near-full and `fsync` stalls — that timeout
/// can fire and surface as a spurious `"Group commit timeout"` WAL write
/// failure even though nothing is actually deadlocked.
///
/// This gate bounds how many embedded stores are open at once during in-crate
/// tests, and serialises store opens further when free disk space is low, so
/// the flush threads stay schedulable and `fsync` pressure stays bounded. It
/// is compiled only for `cargo test` of this crate; production code paths and
/// the standalone binary never see it.
#[cfg(test)]
mod embedded_store_gate {
    use std::cell::Cell;
    use std::sync::{Condvar, Mutex};

    /// Default ceiling on concurrently open embedded stores.
    const MAX_CONCURRENT: usize = 2;
    /// Ceiling used when free disk space is below `LOW_DISK_THRESHOLD_BYTES`.
    const MAX_CONCURRENT_LOW_DISK: usize = 1;
    /// Free-space threshold (2 GiB) below which store opens are serialised.
    const LOW_DISK_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

    static OPEN_STORES: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

    thread_local! {
        /// Number of gate permits the current thread already holds. A thread
        /// that holds at least one permit is re-entrant (see [`acquire`]).
        static PERMITS_HELD: Cell<usize> = const { Cell::new(0) };
    }

    /// RAII permit; releases its slot when the owning store is dropped.
    pub struct StorePermit {
        /// Whether this permit owns one of the global slots. Re-entrant permits
        /// (a second store on a thread that already holds one) own none.
        owns_slot: bool,
    }

    impl Drop for StorePermit {
        fn drop(&mut self) {
            PERMITS_HELD.with(|held| held.set(held.get().saturating_sub(1)));
            if !self.owns_slot {
                return;
            }
            let (lock, cvar) = &OPEN_STORES;
            if let Ok(mut count) = lock.lock() {
                *count = count.saturating_sub(1);
                // `notify_all`, not `notify_one`: the ceiling is read per
                // acquire and can differ between waiters (the low-disk probe),
                // so a single notify can be consumed by a waiter whose own
                // ceiling is still unmet — losing the wakeup for a waiter that
                // could have proceeded.
                cvar.notify_all();
            }
        }
    }

    /// Blocks until an embedded-store slot is available, then claims it.
    ///
    /// Re-entrant per thread: a thread that already holds a permit takes a
    /// second one WITHOUT claiming another slot and without blocking. Some
    /// in-crate tests legitimately hold two stores at once on distinct data
    /// dirs (comparing a write-path store against a CLI-path store, for
    /// instance), and a blocking second acquire made the gate a hold-and-wait
    /// cycle: one such test self-deadlocked outright at the low-disk ceiling of
    /// one, and two of them deadlocked against each other at the default
    /// ceiling of two. Because a thread only ever blocks while holding zero
    /// slots, no wait cycle can form.
    ///
    /// The trade: the ceiling now bounds concurrently store-owning THREADS
    /// rather than open stores, so a nesting thread can run more than one flush
    /// thread against a single slot. That is the deliberate cost of making
    /// deadlock impossible — an over-tight bound that hangs for the full CI job
    /// timeout is worse than a slightly loose one.
    pub fn acquire() -> StorePermit {
        if PERMITS_HELD.with(Cell::get) > 0 {
            PERMITS_HELD.with(|held| held.set(held.get() + 1));
            return StorePermit { owns_slot: false };
        }
        let limit = if low_disk() {
            MAX_CONCURRENT_LOW_DISK
        } else {
            MAX_CONCURRENT
        };
        let (lock, cvar) = &OPEN_STORES;
        let mut count = lock.lock().expect("store gate mutex poisoned");
        while *count >= limit {
            count = cvar.wait(count).expect("store gate condvar poisoned");
        }
        *count += 1;
        drop(count);
        PERMITS_HELD.with(|held| held.set(held.get() + 1));
        StorePermit { owns_slot: true }
    }

    fn low_disk() -> bool {
        available_bytes().is_some_and(|bytes| bytes < LOW_DISK_THRESHOLD_BYTES)
    }

    /// Best-effort free-space probe for the temp filesystem used by store
    /// fixtures. Returns `None` (treated as "not low") when it cannot be
    /// determined, so an unknown environment never over-serialises.
    #[cfg(unix)]
    fn available_bytes() -> Option<u64> {
        use std::process::Command;
        let dir = std::env::temp_dir();
        let output = Command::new("df").arg("-kP").arg(&dir).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        // Header line, then one data line whose 4th column is available 1K blocks.
        let avail_kb: u64 = text
            .lines()
            .nth(1)?
            .split_whitespace()
            .nth(3)?
            .parse()
            .ok()?;
        Some(avail_kb.saturating_mul(1024))
    }

    #[cfg(not(unix))]
    fn available_bytes() -> Option<u64> {
        None
    }

    #[test]
    fn permits_bound_concurrent_stores() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;
        use std::time::Duration;

        // Each thread holds a permit briefly; the peak number of permits this
        // test ever holds at once must not exceed the gate ceiling, even though
        // it shares the global gate with any concurrently running store tests.
        let peak = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        // All threads must be spawned before any is joined, otherwise the
        // permits would be acquired and released one at a time.
        let mut handles = Vec::new();
        for _ in 0..16 {
            let peak = Arc::clone(&peak);
            let live = Arc::clone(&live);
            handles.push(thread::spawn(move || {
                let _permit = acquire();
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(5));
                live.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.join().expect("gate test thread should not panic");
        }
        assert!(
            peak.load(Ordering::SeqCst) <= MAX_CONCURRENT,
            "gate must bound concurrently held permits to at most {MAX_CONCURRENT}"
        );
    }

    /// Regression: nested acquires on ONE thread must never block, even past the
    /// gate ceiling. Before the gate was made re-entrant, a test holding two
    /// stores at once (distinct data dirs) formed a hold-and-wait cycle: it
    /// self-deadlocked at the low-disk ceiling of one, and two such tests
    /// deadlocked against each other at the default ceiling of two, hanging the
    /// whole test binary until the CI job timeout killed it.
    ///
    /// The nesting depth deliberately exceeds `MAX_CONCURRENT`, so a
    /// non-re-entrant gate cannot pass by luck. The work runs on a spawned
    /// thread behind a channel deadline so a regression FAILS this test rather
    /// than hanging the suite it is meant to protect.
    #[test]
    fn nested_acquires_on_one_thread_never_block() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let depth = MAX_CONCURRENT + 1;
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let permits: Vec<StorePermit> = (0..depth).map(|_| acquire()).collect();
            // Report only after every nested permit is held simultaneously.
            let _ = tx.send(permits.len());
            drop(permits);
        });

        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(held) => assert_eq!(
                held, depth,
                "every nested permit must be held at once, got {held} of {depth}"
            ),
            Err(error) => panic!(
                "nested acquire past the ceiling of {MAX_CONCURRENT} must not block, \
                 but {depth} nested permits were never all held: {error}"
            ),
        }
        worker.join().expect("gate nesting thread should not panic");
    }

    /// Nesting depth must unwind exactly, so a thread that has released every
    /// permit is once again a first-acquire thread that claims a real slot.
    /// Asserted on the thread-local depth only: the global slot count is shared
    /// with every concurrently running store test, so reading it here would be
    /// racy.
    #[test]
    fn nested_permit_depth_unwinds_to_zero() {
        assert_eq!(
            PERMITS_HELD.with(Cell::get),
            0,
            "a fresh test thread must start at depth zero"
        );
        {
            let _outer = acquire();
            let inner = acquire();
            assert_eq!(PERMITS_HELD.with(Cell::get), 2, "both permits held");
            drop(inner);
            assert_eq!(
                PERMITS_HELD.with(Cell::get),
                1,
                "dropping the nested permit must leave the outer one held"
            );
        }
        assert_eq!(
            PERMITS_HELD.with(Cell::get),
            0,
            "thread-local permit depth must unwind to zero"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{GraphRecord, SourceSpan, TemporalMetadata, stable_id};

    /// The Repository nodes found through the label index match a walk over
    /// every record ID that reads each one back, as the daemon did before
    /// each write: remote, override and local-path identities, a tombstoned
    /// repository, and a store with records outside the codegraph domain.
    #[test]
    fn shared_store_facts_match_a_walk_over_every_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut sink = EmbeddedAletheiaSink::open(temp.path()).expect("sink opens");
        let lines = [
            r#"{"record_type":"node","id":"codegraph:v12:3d198ee966b5d38d7e7e8e5a82ae22ac8bf817b107a7aaa63e9fb2ac9a0356cb","kind":"Repository","schema_version":12,"name":"wheelhorsedev/zerg","repository_identity":{"identity_source":"remote","remote_url":"https://github.com/wheelhorsedev/zerg","basename":"wheelhorsedev/zerg"},"summary":"Repository wheelhorsedev/zerg"}"#,
            r#"{"record_type":"node","id":"codegraph:v12:ef74f7a556e260a040bcf06679a864b05f33fd155f9706902289087b28a9f142","kind":"Repository","schema_version":12,"name":"bench/tiny","repository_identity":{"identity_source":"operator_override","basename":"bench/tiny"},"summary":"Repository bench/tiny"}"#,
            r#"{"record_type":"node","id":"codegraph:v12:00000000000000000000000000000000000000000000000000000000000000aa","kind":"Repository","schema_version":12,"name":"local","repository_identity":{"identity_source":"local_path","basename":"local"},"summary":"Repository local"}"#,
            r#"{"record_type":"node","id":"codegraph:v12:00000000000000000000000000000000000000000000000000000000000000bb","kind":"Repository","schema_version":12,"name":"gone","repository_identity":{"identity_source":"operator_override","basename":"gone"},"summary":"Repository gone"}"#,
            r#"{"record_type":"node","id":"codegraph:v12:00000000000000000000000000000000000000000000000000000000000000cc","kind":"File","schema_version":12,"name":"lib.rs","repo_relative_path":"lib.rs","summary":"File lib.rs"}"#,
            r#"{"record_type":"tombstone","id":"codegraph:v12:00000000000000000000000000000000000000000000000000000000000000dd","schema_version":12,"deleted_id":"codegraph:v12:00000000000000000000000000000000000000000000000000000000000000bb","summary":"removed"}"#,
        ];
        let records: Vec<GraphRecord> = lines
            .iter()
            .map(|line| serde_json::from_str(line).expect("a record parses"))
            .collect();
        let report = crate::adapters::ingest_records(&records, &mut sink);
        assert!(report.is_success(), "{report:?}");

        // The reference: every live record ID, read back.
        let tombstoned = sink.active_deleted_ids().expect("tombstones read");
        let mut walked = Vec::new();
        for record_id in sink.node_lookup.record_ids() {
            if tombstoned.contains(record_id) {
                continue;
            }
            if let Some(GraphRecord::Node {
                kind: NodeKind::Repository,
                repository_identity,
                ..
            }) = sink.read_back(record_id).expect("reads back")
            {
                walked.push((record_id.to_owned(), repository_identity));
            }
        }
        let walked_ids: Vec<String> = walked.iter().map(|(id, _)| id.clone()).collect();
        let walked_local = EmbeddedAletheiaSink::local_path_ids(walked);

        let facts = sink.shared_store_facts().expect("facts read");
        assert_eq!(facts.repository_ids, walked_ids);
        assert_eq!(facts.local_path_repository_ids, walked_local);
        assert_eq!(facts.repository_ids.len(), 3, "the tombstoned one is gone");
        assert_eq!(
            facts.local_path_repository_ids,
            vec!["codegraph:v12:00000000000000000000000000000000000000000000000000000000000000aa"]
        );
        assert_eq!(
            facts.has_non_codegraph_records,
            sink.has_non_codegraph_records().expect("reads")
        );
        assert_eq!(
            sink.stored_repository_ids().expect("reads"),
            facts.repository_ids
        );
        assert_eq!(
            sink.stored_local_path_repository_ids().expect("reads"),
            facts.local_path_repository_ids
        );
    }

    /// The walk over every node's outgoing edges that
    /// `has_non_codegraph_records` used to make.
    fn walked_non_codegraph_edge(sink: &EmbeddedAletheiaSink) -> bool {
        let tombstoned = sink.active_deleted_ids().expect("tombstones read");
        sink.view_node_ids().into_iter().any(|node_id| {
            sink.view_outgoing_edges(node_id)
                .into_iter()
                .any(|edge_id| {
                    let edge = sink.view_edge(edge_id).expect("edge reads");
                    optional_str_property("test", "codegraph_id", edge.get_property("codegraph_id"))
                        .expect("property reads")
                        .is_some_and(|id| {
                            !tombstoned.contains(&id) && !id.starts_with("codegraph:")
                        })
                })
        })
    }

    /// A store of code records only has no record outside the codegraph
    /// domain; an edge outside it makes one. The lookup by edge record ID
    /// answers as the walk over every edge did.
    #[test]
    fn a_non_codegraph_edge_is_found_without_a_walk_over_every_edge() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut sink = EmbeddedAletheiaSink::open(temp.path()).expect("sink opens");
        let file = |n: &str| {
            format!(
                r#"{{"record_type":"node","id":"codegraph:v12:{n}","kind":"File","schema_version":12,"name":"{n}.rs","repo_relative_path":"{n}.rs","summary":"File {n}"}}"#
            )
        };
        let a = "00000000000000000000000000000000000000000000000000000000000000a1";
        let b = "00000000000000000000000000000000000000000000000000000000000000b2";
        let code_edge = format!(
            r#"{{"record_type":"edge","id":"codegraph:v12:00000000000000000000000000000000000000000000000000000000000000e1","schema_version":12,"label":"IMPORTS","source":"codegraph:v12:{a}","target":"codegraph:v12:{b}","summary":"a imports b"}}"#
        );
        let records: Vec<GraphRecord> = [file(a), file(b), code_edge]
            .iter()
            .map(|line| serde_json::from_str(line).expect("a record parses"))
            .collect();
        let report = crate::adapters::ingest_records(&records, &mut sink);
        assert!(report.is_success(), "{report:?}");
        assert!(!sink.has_non_codegraph_records().expect("reads"));
        assert!(!walked_non_codegraph_edge(&sink));

        let project_edge: GraphRecord = serde_json::from_str(&format!(
            r#"{{"record_type":"edge","id":"project:v1:edge-1","schema_version":1,"label":"IMPORTS","source":"codegraph:v12:{a}","target":"codegraph:v12:{b}","summary":"outside codegraph"}}"#
        ))
        .expect("a record parses");
        let report = crate::adapters::ingest_records(&[project_edge], &mut sink);
        assert!(report.is_success(), "{report:?}");
        assert!(walked_non_codegraph_edge(&sink), "the reference sees it");
        assert!(sink.has_non_codegraph_records().expect("reads"));
    }

    /// Issue #489: a data dir with no persisted vector-index directory is the
    /// honest "never `--embed`ed" case. Absence must stay absence — inventing
    /// an unreadable-index diagnostic for a store that simply has no index
    /// would be the mirror-image dishonesty of the bug being fixed.
    #[cfg(feature = "embeddings")]
    #[test]
    fn probe_reports_absent_when_no_vector_index_directory_exists() {
        let temp = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            probe_persisted_vector_index(temp.path(), EMBEDDING_INDEX_PROPERTY),
            crate::embeddings::VectorIndexState::Absent
        );
        // A store directory that exists but was never embedded is also absent.
        fs::create_dir_all(temp.path().join("indexes").join("indexes").join("vector"))
            .expect("vector root");
        assert_eq!(
            probe_persisted_vector_index(temp.path(), EMBEDDING_INDEX_PROPERTY),
            crate::embeddings::VectorIndexState::Absent
        );
    }

    /// Issue #489: a per-property index directory that the engine did not
    /// register is exactly the skip condition, and the surviving artifacts are
    /// reported in the fixed declared order — never in directory-iteration
    /// order, which would make the diagnostic non-deterministic.
    #[cfg(feature = "embeddings")]
    #[test]
    fn probe_reports_surviving_artifacts_in_fixed_order() {
        let temp = tempfile::tempdir().expect("temp dir");
        let dir = temp
            .path()
            .join("indexes")
            .join("indexes")
            .join("vector")
            .join(EMBEDDING_INDEX_PROPERTY);
        fs::create_dir_all(&dir).expect("index dir");
        // Written in reverse declared order, plus a file outside the table.
        fs::write(dir.join("current.usearch"), b"x").expect("write");
        fs::write(dir.join("meta.idx"), b"x").expect("write");
        fs::write(dir.join("something-else.bin"), b"x").expect("write");
        assert_eq!(
            probe_persisted_vector_index(temp.path(), EMBEDDING_INDEX_PROPERTY),
            crate::embeddings::VectorIndexState::Unreadable {
                artifacts: vec!["meta.idx", "current.usearch"],
            },
            "artifacts follow the declared table order, and unknown filenames never leak"
        );
    }

    /// Issue #489: upstream's loader requires `meta.idx`, so a property
    /// directory that survives with none of the expected files is still a
    /// directory the loader skipped — reported as unreadable with an empty
    /// artifact list rather than degraded back to "absent".
    #[cfg(feature = "embeddings")]
    #[test]
    fn probe_reports_an_empty_index_directory_as_unreadable() {
        let temp = tempfile::tempdir().expect("temp dir");
        fs::create_dir_all(
            temp.path()
                .join("indexes")
                .join("indexes")
                .join("vector")
                .join(EMBEDDING_INDEX_PROPERTY),
        )
        .expect("index dir");
        assert_eq!(
            probe_persisted_vector_index(temp.path(), EMBEDDING_INDEX_PROPERTY),
            crate::embeddings::VectorIndexState::Unreadable { artifacts: vec![] }
        );
    }

    /// Issue #200 AC2: a second embedded writer is refused with the typed
    /// contention error while a live embedded peer holds the write lease, and
    /// the store opens normally once the peer releases it.
    #[test]
    fn second_embedded_open_is_refused_with_contended_error_then_recovers() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("contended-store");
        let first =
            EmbeddedAletheiaSink::open(&data_dir).expect("first embedded open should succeed");

        let error = EmbeddedAletheiaSink::open(&data_dir)
            .err()
            .expect("second concurrent embedded open must be refused");
        let AdapterError::Contended {
            data_dir: contended_dir,
            message,
        } = &error
        else {
            panic!("live-peer contention must be typed AdapterError::Contended, got: {error:?}");
        };
        assert_eq!(contended_dir, &data_dir.display().to_string());
        assert!(
            message.contains("--adapter daemon"),
            "contention error must name the daemon remedy: {message}"
        );
        assert!(
            message.contains("retry"),
            "contention error must name the retry remedy: {message}"
        );
        assert!(
            error
                .to_string()
                .starts_with(crate::adapters::STORE_CONTENDED_CODE),
            "contention display must carry the stable machine code: {error}"
        );

        drop(first);
        EmbeddedAletheiaSink::open(&data_dir)
            .expect("embedded open must succeed after the peer releases the lease");
    }

    /// Issue #200 AC3: an embedded write attempt while a live daemon holds the
    /// exclusive lease is refused with the same contention contract, and the
    /// error names the daemon holder so the remedy is unambiguous.
    #[test]
    fn contention_error_names_live_daemon_when_running_metadata_exists() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("daemon-held-store");
        let _lease = crate::daemon::StoreLease::acquire(&data_dir)
            .expect("test should hold the store lease like a live daemon");
        let runtime_dir = crate::daemon::runtime_dir_for_data_dir(&data_dir);
        std::fs::write(
            runtime_dir.join("egregored.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "pid": 4_242,
                "address": "127.0.0.1:9",
                "token": "contention-test-token",
                "data_dir": data_dir,
                "version": "test",
                "started_at_unix_ms": 0_u64,
                "state": "running",
            }))
            .expect("daemon metadata should serialize"),
        )
        .expect("daemon metadata should write");

        let error = EmbeddedAletheiaSink::open(&data_dir)
            .err()
            .expect("embedded open must be refused while a live daemon holds the lease");
        let AdapterError::Contended { message, .. } = &error else {
            panic!("live-daemon contention must be typed AdapterError::Contended, got: {error:?}");
        };
        assert!(
            message.contains("egregored daemon") && message.contains("4242"),
            "contention error must name the live daemon holder: {message}"
        );
        assert!(
            message.contains("--adapter daemon"),
            "contention error must name the daemon remedy: {message}"
        );
    }

    #[test]
    fn open_rebuilds_endpoint_index_from_persisted_nodes() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("endpoint-index-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let older_symbol = symbol_record(
            &symbol_id,
            "older observed symbol",
            temporal_observed("zzzzzzzz", "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z"),
        );
        let later_symbol = symbol_record(
            &symbol_id,
            "later observed symbol",
            temporal_observed("aaaaaaaa", "2026-01-01T00:00:00Z", "2026-01-01T00:00:02Z"),
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        sink.write_record(&older_symbol)
            .expect("older symbol should write");
        sink.write_record(&later_symbol)
            .expect("later symbol should write");
        sink.persist_indexes()
            .expect("embedded indexes should persist");
        drop(sink);

        let reopened = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");

        assert_eq!(reopened.node_lookup.candidate_count(&symbol_id), 2);
        assert!(
            reopened
                .node_lookup
                .node_for_commit(&symbol_id, "aaaaaaaa")
                .is_some(),
            "reopened sink should resolve exact commit endpoints from a rebuilt index"
        );
        assert!(
            reopened
                .node_lookup
                .node_for_commit(&symbol_id, "zzzzzzzz")
                .is_some(),
            "reopened sink should index every persisted temporal observation once"
        );
    }

    #[test]
    fn duplicate_non_temporal_nodes_replace_endpoint_index_candidate() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("duplicate-current-node-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let original_file = file_record(&file_id, "original current file");
        let updated_file = file_record(&file_id, "updated current file");
        let original_symbol = current_symbol_record(&symbol_id, "original current symbol", 20);
        let updated_symbol = current_symbol_record(&symbol_id, "updated current symbol", 42);
        let edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id,
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "updated current edge".to_owned(),
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        sink.write_record(&original_file)
            .expect("original file should write");
        sink.write_record(&original_symbol)
            .expect("original symbol should write");
        sink.write_record(&updated_file)
            .expect("updated file should write");
        sink.write_record(&updated_symbol)
            .expect("updated symbol should write");
        let StoredRecord::Node(updated_symbol_node_id) = sink.record_handles[updated_symbol.id()]
        else {
            panic!("updated symbol handle should point at a node");
        };

        assert_eq!(
            sink.node_lookup.latest_node(&symbol_id),
            Some(updated_symbol_node_id)
        );

        sink.write_record(&edge).expect("edge should write");
        let StoredRecord::Edge(edge_id) = sink.record_handles[edge.id()] else {
            panic!("edge handle should point at an edge");
        };
        let edge_target = sink
            .db
            .get_edge_target(edge_id)
            .expect("edge target should be readable");

        assert_eq!(edge_target, updated_symbol_node_id);
    }

    /// Builds an `ErrorSignature` log-domain node with the given valid-time
    /// bounds. Distinct `first_seen`/`last_seen`/`occurrence_count` values keep
    /// the node CONTENT distinct while the caller reuses one stable record ID —
    /// exactly what two `scan-logs` outputs for one repo produce (issue #363).
    fn error_signature_record(
        id: &str,
        first_seen: &str,
        last_seen: &str,
        occurrence_count: u64,
    ) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::ErrorSignature,
            None,
            None,
            Some("error signature".to_owned()),
            format!("Error signature x{occurrence_count}"),
        )
        .with_domain("log", crate::ir::LOG_SCHEMA_VERSION)
        .with_log(crate::ir::LogPayload::ErrorSignature(
            crate::ir::ErrorSignaturePayload {
                fingerprint_algorithm: "template-v1".to_owned(),
                template_excerpt: "template boom".to_owned(),
                severity: "error".to_owned(),
                occurrence_count,
                first_seen: first_seen.to_owned(),
                last_seen: last_seen.to_owned(),
                frames: None,
                repository_id: String::new(),
            },
        ))
        .with_valid_time(first_seen, "log_event_timestamp")
    }

    /// Like [`error_signature_record`] but with a caller-supplied captured
    /// backtrace `frames` chain. Two `scan-logs` observations of the same
    /// signature ID can share identical `first_seen`/`last_seen`/
    /// `occurrence_count` yet differ ONLY in their scan-time captured frames
    /// (a #322 non-identity payload field) — a genuinely distinct observation
    /// the retained read must keep, not an enrichment rewrite (issue #363).
    fn error_signature_record_with_frames(
        id: &str,
        first_seen: &str,
        last_seen: &str,
        occurrence_count: u64,
        frames: Vec<crate::ir::StackFrame>,
    ) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::ErrorSignature,
            None,
            None,
            Some("error signature".to_owned()),
            format!("Error signature x{occurrence_count}"),
        )
        .with_domain("log", crate::ir::LOG_SCHEMA_VERSION)
        .with_log(crate::ir::LogPayload::ErrorSignature(
            crate::ir::ErrorSignaturePayload {
                fingerprint_algorithm: "template-v1".to_owned(),
                template_excerpt: "template boom".to_owned(),
                severity: "error".to_owned(),
                occurrence_count,
                first_seen: first_seen.to_owned(),
                last_seen: last_seen.to_owned(),
                frames: Some(frames),
                repository_id: String::new(),
            },
        ))
        .with_valid_time(first_seen, "log_event_timestamp")
    }

    #[test]
    fn read_all_records_log_retained_surfaces_superseded_log_signature_versions() {
        // Issue #363: two `scan-logs` ingests of the same fingerprint (identical
        // stable ID, DIFFERING captured content) each append a physical
        // `ErrorSignature` node. The current-state read collapses them to the
        // latest, but the log-retained read must surface BOTH so the #326/#324
        // cross-scan coalescers reconstruct on `--data-dir` what they do on the
        // concatenated `--graph` JSONL.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("log-retained-store");
        let sig_id = "log:v3:retained-boom";
        let v1 = error_signature_record(sig_id, "2026-01-01T00:00:00Z", "2026-01-01T05:00:00Z", 3);
        let v2 = error_signature_record(sig_id, "2026-01-02T12:00:00Z", "2026-01-02T13:00:00Z", 5);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&v2).expect("v2 should write");

        let count = |records: &[GraphRecord]| {
            records
                .iter()
                .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
                .count()
        };

        let current = sink.read_all_records().expect("current read");
        assert_eq!(
            count(&current),
            1,
            "current-state read collapses to the latest signature version"
        );

        let retained = sink
            .read_all_records_log_retained()
            .expect("log-retained read");
        assert_eq!(
            count(&retained),
            2,
            "log-retained read surfaces both physical signature versions"
        );
    }

    #[test]
    fn read_all_records_log_retained_dedupes_byte_identical_reingest() {
        // Issue #363 residual divergence: a byte-identical re-ingest of the same
        // `scan-logs` output is an idempotent no-op (no new physical node), so the
        // log-retained read still surfaces exactly ONE record — identical rescans
        // never multiply counts on `--data-dir`.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("log-retained-idempotent-store");
        let sig_id = "log:v3:idempotent-boom";
        let sig = error_signature_record(sig_id, "2026-01-01T00:00:00Z", "2026-01-01T05:00:00Z", 3);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&sig).expect("first write should succeed");
        sink.write_record(&sig)
            .expect("identical re-ingest should be a no-op");

        let retained = sink
            .read_all_records_log_retained()
            .expect("log-retained read");
        let count = retained
            .iter()
            .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
            .count();
        assert_eq!(
            count, 1,
            "a byte-identical re-ingest is deduped to one physical record"
        );
    }

    #[test]
    fn read_all_records_log_retained_retains_distinct_payload_same_window() {
        // Issue #363 (Codex P2): two GENUINELY DISTINCT scan observations of the
        // same signature ID with IDENTICAL first_seen/last_seen/occurrence_count
        // but DIFFERING scan-time captured frames (#322, non-identity) are
        // distinct observations — the retained read must surface BOTH so the
        // #326/#324 coalescers sum both occurrence sets exactly as on the
        // concatenated `--graph` JSONL. A key on the occurrence triple alone
        // collapses them to one (under-count); a key on the full scan payload
        // keeps both.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("log-retained-distinct-payload-store");
        let sig_id = "log:v3:distinct-payload-boom";
        let frames_a = vec![crate::ir::StackFrame {
            frame_index: 0,
            module_path: Some("app::alpha".to_owned()),
            file_path: Some("src/alpha.rs".to_owned()),
            line: Some(10),
        }];
        let frames_b = vec![crate::ir::StackFrame {
            frame_index: 0,
            module_path: Some("app::beta".to_owned()),
            file_path: Some("src/beta.rs".to_owned()),
            line: Some(20),
        }];
        let v1 = error_signature_record_with_frames(
            sig_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T05:00:00Z",
            3,
            frames_a,
        );
        let v2 = error_signature_record_with_frames(
            sig_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T05:00:00Z",
            3,
            frames_b,
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&v2).expect("v2 should write");

        let retained = sink
            .read_all_records_log_retained()
            .expect("log-retained read");
        let count = retained
            .iter()
            .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
            .count();
        assert_eq!(
            count, 2,
            "two distinct scan payloads (same occurrence window, different frames) both survive"
        );
    }

    /// Issue #363: a non-log non-temporal kind re-ingested with differing content
    /// keeps its SINGLE current-state record in the log-retained read — only
    /// `ErrorSignature` / `LogOccurrenceBucket` versions are retained, so non-log
    /// query behaviour is unchanged.
    #[test]
    fn read_all_records_log_retained_leaves_non_log_kinds_collapsed() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("log-retained-nonlog-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&current_symbol_record(&symbol_id, "v1", 20))
            .expect("v1 should write");
        sink.write_record(&current_symbol_record(&symbol_id, "v2", 42))
            .expect("v2 should write");

        let retained = sink
            .read_all_records_log_retained()
            .expect("log-retained read");
        let count = retained
            .iter()
            .filter(|r| r.id() == symbol_id && r.node_kind_name() == Some("Symbol"))
            .count();
        assert_eq!(
            count, 1,
            "non-log non-temporal kinds keep their single current-state record"
        );
    }

    /// Issue #363 (Codex P2): the history-inclusive log-retained read collapses
    /// an enrichment-only `ErrorSignature` rewrite (identical log payload,
    /// evidence links added) to its single latest (enriched) version, while the
    /// unfiltered history read re-emits both — the exact double-count source on
    /// the `error-context --at`/`--as-of` `--data-dir` temporal lane.
    #[test]
    fn read_all_records_including_superseded_log_retained_collapses_enrichment_rewrite() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("temporal-enrichment-store");
        let sig_id = "log:v3:enrich-boom";
        let bare =
            error_signature_record(sig_id, "2026-01-01T00:00:00Z", "2026-01-01T05:00:00Z", 7);
        // Same log payload, an evidence link added (as resolve-frames emits).
        let enriched = bare.clone().with_evidence_links(vec![EvidenceLink {
            target_record_id: Some("codegraph:v1:target".to_owned()),
            target_domain: "codegraph".to_owned(),
            relation: "FRAME_RESOLVES_TO".to_owned(),
            confidence: "1.0".to_owned(),
            as_of_commit: None,
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        }]);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&bare).expect("bare should write");
        sink.write_record(&enriched)
            .expect("enrichment rewrite should write a new physical version");

        let count = |records: &[GraphRecord]| {
            records
                .iter()
                .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
                .count()
        };

        let unfiltered = sink
            .read_all_records_including_superseded()
            .expect("history read");
        assert_eq!(
            count(&unfiltered),
            2,
            "the unfiltered history read re-emits both physical versions (double-count source)"
        );

        let retained = sink
            .read_all_records_including_superseded_log_retained()
            .expect("log-retained history read");
        let versions: Vec<&GraphRecord> = retained
            .iter()
            .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
            .collect();
        assert_eq!(
            versions.len(),
            1,
            "the enrichment rewrite collapses to one physical version"
        );
        assert!(
            versions[0]
                .evidence_links()
                .is_some_and(|links| !links.is_empty()),
            "the retained version is the ENRICHED one (carries the evidence links)"
        );
    }

    /// Issue #363: distinct scan observations (differing log payload) both survive
    /// the log-retained history read — only same-observation rewrites collapse.
    #[test]
    fn read_all_records_including_superseded_log_retained_retains_distinct_observations() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("temporal-distinct-store");
        let sig_id = "log:v3:distinct-boom";
        let v1 = error_signature_record(sig_id, "2026-01-01T00:00:00Z", "2026-01-01T05:00:00Z", 3);
        let v2 = error_signature_record(sig_id, "2026-01-02T12:00:00Z", "2026-01-02T13:00:00Z", 5);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&v2).expect("v2 should write");

        let retained = sink
            .read_all_records_including_superseded_log_retained()
            .expect("log-retained history read");
        let count = retained
            .iter()
            .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
            .count();
        assert_eq!(
            count, 2,
            "two distinct scan observations both survive the log-retained history read"
        );
    }

    /// Issue #363 (Codex P2): the history-inclusive log-retained read keeps two
    /// scan observations that share `first_seen`/`last_seen`/`occurrence_count` but
    /// differ in captured scan payload (#322 frames) — a key on the occurrence
    /// triple alone would collapse them (under-count), a full-scan-payload key
    /// retains both.
    #[test]
    fn read_all_records_including_superseded_log_retained_retains_distinct_payload_same_window() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("temporal-distinct-payload-store");
        let sig_id = "log:v3:temporal-distinct-payload-boom";
        let frames_a = vec![crate::ir::StackFrame {
            frame_index: 0,
            module_path: Some("app::alpha".to_owned()),
            file_path: Some("src/alpha.rs".to_owned()),
            line: Some(10),
        }];
        let frames_b = vec![crate::ir::StackFrame {
            frame_index: 0,
            module_path: Some("app::beta".to_owned()),
            file_path: Some("src/beta.rs".to_owned()),
            line: Some(20),
        }];
        let v1 = error_signature_record_with_frames(
            sig_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T05:00:00Z",
            4,
            frames_a,
        );
        let v2 = error_signature_record_with_frames(
            sig_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T05:00:00Z",
            4,
            frames_b,
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&v2).expect("v2 should write");

        let retained = sink
            .read_all_records_including_superseded_log_retained()
            .expect("log-retained history read");
        let count = retained
            .iter()
            .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
            .count();
        assert_eq!(
            count, 2,
            "two distinct scan payloads (same occurrence window, different frames) both survive \
             the log-retained history read"
        );
    }

    /// Issue #363: the log-retained history read leaves non-log temporal versions
    /// fully intact — `--at`/`--as-of` valid-time reconstruction is unaffected.
    #[test]
    fn read_all_records_including_superseded_log_retained_leaves_temporal_versions_intact() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("temporal-nonlog-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let v1 = symbol_record(
            &symbol_id,
            "v1",
            TemporalMetadata {
                git_commit: "c1".to_owned(),
                git_parent_commits: vec![],
                valid_time: "2026-01-01T00:00:00Z".to_owned(),
                author_time: Some("2026-01-01T00:00:00Z".to_owned()),
                observed_at: "2026-01-01T00:00:00Z".to_owned(),
                valid_time_source: Some("git_commit_committer_date".to_owned()),
            },
        );
        let v2 = symbol_record(
            &symbol_id,
            "v2",
            TemporalMetadata {
                git_commit: "c2".to_owned(),
                git_parent_commits: vec!["c1".to_owned()],
                valid_time: "2026-01-02T00:00:00Z".to_owned(),
                author_time: Some("2026-01-02T00:00:00Z".to_owned()),
                observed_at: "2026-01-02T00:00:00Z".to_owned(),
                valid_time_source: Some("git_commit_committer_date".to_owned()),
            },
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&v2).expect("v2 should write");

        let unfiltered = sink
            .read_all_records_including_superseded()
            .expect("history read");
        let retained = sink
            .read_all_records_including_superseded_log_retained()
            .expect("log-retained history read");
        let commits = |records: &[GraphRecord]| {
            records
                .iter()
                .filter(|r| r.id() == symbol_id && r.node_kind_name() == Some("Symbol"))
                .count()
        };
        assert_eq!(
            commits(&retained),
            commits(&unfiltered),
            "non-log temporal versions are untouched by the log-retained post-filter"
        );
    }

    /// Sums the `occurrence_count` across every `ErrorSignature` physical
    /// version of `sig_id` in a record slice — the value the #326/#324
    /// cross-scan coalescers reconstruct on the `--data-dir` retained read.
    fn summed_signature_occurrences(records: &[GraphRecord], sig_id: &str) -> u64 {
        records
            .iter()
            .filter(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
            .filter_map(GraphRecord::log_payload)
            .filter_map(|payload| match payload {
                crate::ir::LogPayload::ErrorSignature(sig) => Some(sig.occurrence_count),
                _ => None,
            })
            .sum()
    }

    #[test]
    fn read_all_records_log_retained_honors_forget_retraction_boundary() {
        // Issue #363 (Codex P2): `forget` can tombstone a log-domain
        // `ErrorSignature` (a log ID is non-codegraph, non-temporal). If a LATER
        // `scan-logs` writes the SAME stable ID with a DISTINCT payload, that
        // write supersedes the tombstone (higher seq), so the current-state read
        // correctly exposes only the post-forget version. The log-retained read
        // must NOT resurrect the pre-forget observation from the append-only
        // physical history: superseded versions written at or before the
        // retraction are suppressed.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("log-retained-forget-boundary-store");
        let sig_id = "log:v3:forget-boundary-boom";
        // v1 (occurrence A=3) → forget/tombstone → v2 (occurrence B=5, distinct).
        let v1 = error_signature_record(sig_id, "2026-01-01T00:00:00Z", "2026-01-01T05:00:00Z", 3);
        // The tombstone mirrors exactly what `eg forget` mints for a log ID: a
        // same-domain `log:v<N>:<hash>` tombstone (issue #231/#363).
        let (tombstone_id, tombstone_version) = crate::forget::retraction_tombstone_id(sig_id);
        let tombstone = GraphRecord::Tombstone {
            id: tombstone_id,
            schema_version: tombstone_version,
            deleted_id: sig_id.to_owned(),
            summary: "retracted: leaked value".to_owned(),
            producer: None,
        };
        let v2 = error_signature_record(sig_id, "2026-01-02T12:00:00Z", "2026-01-02T13:00:00Z", 5);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&tombstone)
            .expect("tombstone should write");
        sink.write_record(&v2)
            .expect("post-forget re-scan should write");

        // Baseline: the current-state read already shows only the post-forget
        // version (the later write superseded the tombstone).
        let current = sink.read_all_records().expect("current read");
        assert_eq!(
            summed_signature_occurrences(&current, sig_id),
            5,
            "current-state read shows only the post-forget observation"
        );

        let retained = sink
            .read_all_records_log_retained()
            .expect("log-retained read");
        assert_eq!(
            summed_signature_occurrences(&retained, sig_id),
            5,
            "the pre-forget observation (occurrence 3) must NOT be resurrected into the sum"
        );

        let history_retained = sink
            .read_all_records_including_superseded_log_retained()
            .expect("log-retained history read");
        assert_eq!(
            summed_signature_occurrences(&history_retained, sig_id),
            5,
            "the history-inclusive log-retained read must also honor the retraction boundary"
        );
    }

    #[test]
    fn read_all_records_log_retained_fully_suppresses_active_tombstone() {
        // Issue #363 (Codex P2): the simple retraction case — a log ID tombstoned
        // with NO later write — stays fully suppressed in both retained reads
        // (regression guard alongside the re-scan-after-forget boundary).
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("log-retained-fully-retracted-store");
        let sig_id = "log:v3:fully-retracted-boom";
        let v1 = error_signature_record(sig_id, "2026-01-01T00:00:00Z", "2026-01-01T05:00:00Z", 3);
        let (tombstone_id, tombstone_version) = crate::forget::retraction_tombstone_id(sig_id);
        let tombstone = GraphRecord::Tombstone {
            id: tombstone_id,
            schema_version: tombstone_version,
            deleted_id: sig_id.to_owned(),
            summary: "retracted: leaked value".to_owned(),
            producer: None,
        };
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&tombstone)
            .expect("tombstone should write");

        let present = |records: &[GraphRecord]| {
            records
                .iter()
                .any(|r| r.id() == sig_id && r.node_kind_name() == Some("ErrorSignature"))
        };

        let retained = sink
            .read_all_records_log_retained()
            .expect("log-retained read");
        assert!(
            !present(&retained),
            "a fully-retracted log signature stays suppressed in the current-state log-retained read"
        );

        let history_retained = sink
            .read_all_records_including_superseded_log_retained()
            .expect("log-retained history read");
        assert!(
            !present(&history_retained),
            "a fully-retracted log signature stays suppressed in the history log-retained read"
        );
    }

    #[test]
    fn edge_resolution_status_round_trips_through_the_embedded_store() {
        // Issue #152: cross-file CALLS edges carry a `resolution` status; the
        // embedded adapter must persist it and read it back unchanged.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("resolution-round-trip-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let edge = GraphRecord::edge(
            EdgeLabel::Calls,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "caller calls stable (cross-file, resolved)".to_owned(),
        )
        .with_resolution(crate::ir::CallResolution::Resolved);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        sink.write_record(&file_record(&file_id, "current file"))
            .expect("file should write");
        sink.write_record(&current_symbol_record(&symbol_id, "current symbol", 20))
            .expect("symbol should write");
        sink.write_record(&edge).expect("edge should write");
        let StoredRecord::Edge(edge_id) = sink.record_handles[edge.id()] else {
            panic!("edge handle should point at an edge");
        };
        let read_back = sink
            .read_edge_record(edge.id(), edge_id)
            .expect("edge should read back");

        assert_eq!(
            read_back.resolution(),
            Some(crate::ir::CallResolution::Resolved),
            "resolution status must survive the embedded round trip"
        );
        assert_eq!(read_back, edge, "edge record must round-trip byte-for-byte");
    }

    #[test]
    fn history_replay_window_payload_round_trips_through_the_embedded_store() {
        // Issue #256: a windowed `scan-history` emits a `HistoryReplayWindow`
        // summary node; the embedded adapter must persist its payload and read
        // it back unchanged, so a windowed store is never mistaken for full
        // history after an ingest round trip.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("history-window-round-trip-store");
        let node_id = stable_id(&["node", "history-replay-window", "count", "3"]);
        let payload = crate::ir::HistoryReplayWindowPayload {
            window: "count".to_owned(),
            selected_commit_count: 3,
            max_commits: Some(3),
            since_instant: None,
            from_rev: None,
            to_rev: None,
            from_sha: None,
            to_sha: None,
            oldest_commit_sha: "aaa".to_owned(),
            newest_commit_sha: "ccc".to_owned(),
            // The walk (issue #651) survives the store round trip too.
            first_parent: true,
        };
        let node = GraphRecord::node(
            node_id,
            NodeKind::HistoryReplayWindow,
            None,
            None,
            None,
            "windowed history replay: newest 3 commits".to_owned(),
        )
        .with_history_replay_window(payload);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&node).expect("window node should write");
        let StoredRecord::Node(stored) = sink.record_handles[node.id()] else {
            panic!("node handle should point at a node");
        };
        let read_back = sink
            .read_node_record(node.id(), stored)
            .expect("window node should read back");

        assert_eq!(
            read_back.history_replay_window(),
            node.history_replay_window(),
            "history-replay window payload must survive the embedded round trip"
        );
        assert_eq!(read_back, node, "window node must round-trip byte-for-byte");
    }

    #[test]
    fn history_replay_tip_payload_round_trips_through_the_embedded_store() {
        // Issue #224: a full `scan-history` emits a `HistoryReplayTip`
        // resume-marker node; the embedded adapter must persist its payload
        // and read it back unchanged, so a resumed store keeps its resume
        // frontier after an ingest round trip.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("history-tip-round-trip-store");
        let repository_id = stable_id(&["repository", "local-root-commit", "abc"]);
        let node_id = stable_id(&["node", "history-replay-tip", &repository_id]);
        let payload = crate::ir::HistoryReplayTipPayload {
            repository_id,
            tip_sha: "abc123".to_owned(),
            covered_commit_count: 11,
            tip_committed_at: "2026-01-11T00:00:00Z".to_owned(),
            // The walk (issue #651) survives the store round trip too.
            first_parent: true,
        };
        let node = GraphRecord::node(
            node_id,
            NodeKind::HistoryReplayTip,
            None,
            None,
            None,
            "history replay tip abc123".to_owned(),
        )
        .with_history_replay_tip(payload);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&node).expect("tip node should write");
        let StoredRecord::Node(stored) = sink.record_handles[node.id()] else {
            panic!("node handle should point at a node");
        };
        let read_back = sink
            .read_node_record(node.id(), stored)
            .expect("tip node should read back");

        assert_eq!(
            read_back.history_replay_tip(),
            node.history_replay_tip(),
            "history-replay tip payload must survive the embedded round trip"
        );
        assert_eq!(read_back, node, "tip node must round-trip byte-for-byte");
    }

    #[test]
    fn span_columns_round_trip_through_the_embedded_store() {
        // Issue #463: Tree-sitter-recorded span columns must persist through
        // the embedded adapter and read back unchanged; a legacy column-less
        // span must read back as UNKNOWN (None), never column 0.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("span-columns-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let column_id = stable_id(&["node", "symbol", "src/lib.rs", "columnar"]);
        let legacy_id = stable_id(&["node", "symbol", "src/lib.rs", "legacy"]);
        let columnar = GraphRecord::symbol(
            column_id.clone(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 4,
                end_byte: 20,
                start_line: 2,
                end_line: 2,
                start_column: Some(4),
                end_column: Some(20),
            },
            "columnar".to_owned(),
            "fn columnar".to_owned(),
        );
        let legacy = GraphRecord::symbol(
            legacy_id.clone(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 20,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "legacy".to_owned(),
            "fn legacy".to_owned(),
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&file_record(&file_id, "current file"))
            .expect("file should write");
        sink.write_record(&columnar).expect("columnar should write");
        sink.write_record(&legacy).expect("legacy should write");

        let read_columnar = sink
            .read_back(column_id.as_str())
            .expect("columnar read should succeed")
            .expect("columnar record should be found");
        let GraphRecord::Node {
            span: Some(span), ..
        } = read_columnar
        else {
            panic!("columnar symbol should read back with a span");
        };
        assert_eq!(span.start_column, Some(4), "start column must survive");
        assert_eq!(span.end_column, Some(20), "end column must survive");

        let read_legacy = sink
            .read_back(legacy_id.as_str())
            .expect("legacy read should succeed")
            .expect("legacy record should be found");
        let GraphRecord::Node {
            span: Some(span), ..
        } = read_legacy
        else {
            panic!("legacy symbol should read back with a span");
        };
        assert_eq!(span.start_column, None, "legacy span stays UNKNOWN");
        assert_eq!(span.end_column, None, "legacy span stays UNKNOWN");
    }

    #[test]
    fn symbol_role_round_trips_through_the_embedded_store() {
        // Issue #238: the test-vs-production role must persist through the
        // embedded adapter and read back unchanged; a legacy role-less record
        // must read back as UNKNOWN (None), never a fabricated production.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("role-round-trip-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let test_id = stable_id(&["node", "symbol", "src/lib.rs", "test_fn"]);
        let prod_id = stable_id(&["node", "symbol", "src/lib.rs", "prod_fn"]);
        let legacy_id = stable_id(&["node", "symbol", "src/lib.rs", "legacy_fn"]);
        let test_sym =
            current_symbol_record(&test_id, "test fn", 20).with_role(crate::ir::SymbolRole::Test);
        let prod_sym = current_symbol_record(&prod_id, "prod fn", 20)
            .with_role(crate::ir::SymbolRole::Production);
        let legacy_sym = current_symbol_record(&legacy_id, "legacy fn", 20);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&file_record(&file_id, "current file"))
            .expect("file should write");
        sink.write_record(&test_sym)
            .expect("test symbol should write");
        sink.write_record(&prod_sym)
            .expect("prod symbol should write");
        sink.write_record(&legacy_sym)
            .expect("legacy symbol should write");

        for (id, expected) in [
            (test_id.as_str(), Some(crate::ir::SymbolRole::Test)),
            (prod_id.as_str(), Some(crate::ir::SymbolRole::Production)),
            (legacy_id.as_str(), None),
        ] {
            let read_back = sink
                .read_back(id)
                .expect("read should succeed")
                .expect("record should be found");
            assert_eq!(
                read_back.role().copied(),
                expected,
                "role must survive the embedded round trip for {id}"
            );
        }
    }

    #[test]
    fn import_scope_round_trips_through_the_embedded_store() {
        // Issue #659: the scope survives the store, and an edge written before
        // the field existed reads back as unknown.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("import-scope-round-trip-store");
        let importer = stable_id(&["node", "file", "src/importer.rs"]);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&file_record(&importer, "importer"))
            .expect("importer should write");
        for scope in [
            Some(crate::ir::ImportScope::Production),
            Some(crate::ir::ImportScope::Test),
            Some(crate::ir::ImportScope::Both),
            None,
        ] {
            let target = stable_id(&["node", "file", &format!("src/{scope:?}.rs")]);
            sink.write_record(&file_record(&target, "target"))
                .expect("target should write");
            let mut edge = GraphRecord::edge(
                EdgeLabel::Imports,
                importer.clone(),
                target,
                Some("1.0".to_owned()),
                "imports".to_owned(),
            );
            if let Some(scope) = scope {
                edge = edge.with_import_scope(scope);
            }
            sink.write_record(&edge).expect("edge should write");
            let read_back = sink
                .read_back(edge.id())
                .expect("read should succeed")
                .expect("edge should be found");
            assert_eq!(read_back.import_scope(), scope);
        }
    }

    #[test]
    fn identical_non_temporal_node_write_is_noop() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("duplicate-exact-node-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let record = file_record(&file_id, "current file");
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        sink.write_record(&record)
            .expect("first write should succeed");
        sink.write_record(&record)
            .expect("identical current write should be a no-op");

        assert_eq!(sink.node_lookup.candidate_count(&file_id), 1);
    }

    #[test]
    fn read_all_records_including_superseded_surfaces_prior_non_temporal_versions() {
        // Issue #66: a re-ingest of the same non-temporal stable ID keeps the
        // prior physical version in the store. Current-state reads collapse to the
        // latest, but the transaction-time read path must surface both so a prior
        // store view can be reconstructed.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("superseded-read-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let v1 = current_symbol_record(&symbol_id, "v1", 20)
            .with_transaction_time("2026-01-01T00:00:00Z");
        let v2 = current_symbol_record(&symbol_id, "v2", 42)
            .with_transaction_time("2026-01-03T00:00:00Z");
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&v2).expect("v2 should write");

        let count_symbol_versions = |records: &[GraphRecord]| {
            records
                .iter()
                .filter(|r| r.id() == symbol_id && r.node_kind_name() == Some("Symbol"))
                .count()
        };

        let current = sink.read_all_records().expect("current read");
        assert_eq!(
            count_symbol_versions(&current),
            1,
            "current-state read collapses to the latest version"
        );

        let history = sink
            .read_all_records_including_superseded()
            .expect("history read");
        assert_eq!(
            count_symbol_versions(&history),
            2,
            "history-inclusive read surfaces the superseded prior version"
        );
        // Both transaction-time stamps are present in the history-inclusive read.
        let tx_stamps: BTreeSet<String> = history
            .iter()
            .filter(|r| r.id() == symbol_id)
            .filter_map(|r| crate::query::record_transaction_time(r).map(ToOwned::to_owned))
            .collect();
        assert!(
            tx_stamps.contains("2026-01-01T00:00:00Z")
                && tx_stamps.contains("2026-01-03T00:00:00Z"),
            "both prior and current transaction times must be present, got {tx_stamps:?}"
        );
    }

    /// Issue #333: the six PR-promoted flat `Task` fields survive an embedded
    /// write/read round-trip verbatim (draft as bool; the rest as strings).
    #[test]
    fn pr_promoted_task_fields_survive_embedded_round_trip() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("pr-fields-store");
        let mut task = GraphRecord::node(
            "project:v1:pr-333-task".to_owned(),
            NodeKind::Task,
            None,
            None,
            Some("Promote PR fields".to_owned()),
            "github_pr #333".to_owned(),
        );
        if let GraphRecord::Node {
            schema_version,
            domain,
            source_kind,
            head_sha,
            head_ref,
            base_ref,
            merge_commit_sha,
            merged_at,
            draft,
            ..
        } = &mut task
        {
            *schema_version = crate::ir::PROJECT_SCHEMA_VERSION;
            *domain = Some("project".into());
            *source_kind = Some("github_pr".into());
            *head_sha = Some("headsha333".into());
            *head_ref = Some("feature-333".into());
            *base_ref = Some("main".into());
            *merge_commit_sha = Some("mergesha333".into());
            *merged_at = Some("2026-07-10T00:00:00Z".into());
            *draft = Some(true);
        }

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&task).expect("task should write");
        sink.persist_indexes().expect("indexes should persist");
        drop(sink);

        let reopened = EmbeddedAletheiaSink::open(&data_dir).expect("store should reopen");
        let records = reopened.read_all_records().expect("read back");
        let GraphRecord::Node {
            head_sha,
            head_ref,
            base_ref,
            merge_commit_sha,
            merged_at,
            draft,
            ..
        } = records
            .iter()
            .find(|r| r.id() == "project:v1:pr-333-task")
            .expect("PR task read back")
        else {
            panic!("read-back record should be a node");
        };
        assert_eq!(head_sha.as_deref(), Some("headsha333"));
        assert_eq!(head_ref.as_deref(), Some("feature-333"));
        assert_eq!(base_ref.as_deref(), Some("main"));
        assert_eq!(merge_commit_sha.as_deref(), Some("mergesha333"));
        assert_eq!(merged_at.as_deref(), Some("2026-07-10T00:00:00Z"));
        assert_eq!(*draft, Some(true));
    }

    #[test]
    fn read_all_records_including_superseded_orders_equal_tx_versions_by_write_order() {
        // Issue #66: two non-temporal versions of one stable ID can share a
        // transaction_time (e.g. a batch ingest reusing a single stamp). A
        // `--tx-as-of` at or after that instant must resolve to the LATEST write,
        // not the superseded row that happens to share the timestamp. The
        // history-inclusive read therefore emits versions in write (`egregore_seq`)
        // order so the resolver's input-order tie-break prefers the latest write.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("equal-tx-order-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let shared_tx = "2026-01-02T00:00:00Z";
        let v1 = current_symbol_record(&symbol_id, "v1", 20).with_transaction_time(shared_tx);
        let v2 = current_symbol_record(&symbol_id, "v2", 42).with_transaction_time(shared_tx);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&v1).expect("v1 should write");
        sink.write_record(&v2).expect("v2 should write");

        let history = sink
            .read_all_records_including_superseded()
            .expect("history read");
        let result =
            crate::query::symbol_as_of_transaction_time(&history, "stable", shared_tx, None, None)
                .expect("tx query ok");
        assert_eq!(result.records.len(), 1, "one current version per stable ID");
        let end_byte = match result.records[0] {
            GraphRecord::Node {
                span: Some(span), ..
            } => span.end_byte,
            _ => panic!("expected a Symbol node carrying a span"),
        };
        assert_eq!(
            end_byte, 42,
            "equal-transaction-time tie must resolve to the latest write (v2), not the superseded v1"
        );
    }

    #[test]
    fn history_inclusive_read_surfaces_tombstoned_non_temporal_node() {
        // Issue #66 (#628): an active tombstone hides a non-temporal node from the
        // current-state read, but a transaction-time view that predates the
        // deletion must still see the pre-delete node (the tx resolver ignores
        // tombstones).
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("tombstoned-history-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let symbol = current_symbol_record(&symbol_id, "live", 20)
            .with_transaction_time("2026-01-01T00:00:00Z");
        let tombstone = GraphRecord::Tombstone {
            id: stable_id(&["tombstone", &symbol_id]),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "deleted".to_owned(),
            producer: None,
        };
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&symbol).expect("symbol should write");
        sink.write_record(&tombstone)
            .expect("tombstone should write");

        let node_present = |records: &[GraphRecord]| {
            records
                .iter()
                .any(|r| matches!(r, GraphRecord::Node { id, .. } if id == &symbol_id))
        };

        let current = sink.read_all_records().expect("current read");
        assert!(
            !node_present(&current),
            "current-state read hides the tombstoned node"
        );

        let history = sink
            .read_all_records_including_superseded()
            .expect("history read");
        assert!(
            node_present(&history),
            "history-inclusive read must surface the pre-delete node for prior tx views"
        );
    }

    #[test]
    fn history_inclusive_read_orders_active_tombstone_after_deleted_node_versions() {
        // Issue #205: consumers of the history-inclusive read (evidence
        // freshness) infer whether a tombstone is active or superseded from
        // slice order, mirroring the append-only JSONL contract where slice
        // order is write order. The read must therefore emit an active
        // tombstone AFTER every re-emitted physical version of its deleted
        // stable ID — emitting the tombstone in the current-state prefix while
        // the deleted node versions sort into the `egregore_seq` suffix makes
        // a genuine deletion look like a restoration.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("tombstone-order-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let tombstone_id = stable_id(&["tombstone", &symbol_id]);

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        // Two writes of the same stable ID, then a delete: write order is
        // v1 → v2 → tombstone.
        sink.write_record(&current_symbol_record(&symbol_id, "v1", 20))
            .expect("v1 should write");
        sink.write_record(&current_symbol_record(&symbol_id, "v2", 42))
            .expect("v2 should write");
        sink.write_record(&GraphRecord::Tombstone {
            id: tombstone_id,
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "deleted".to_owned(),
            producer: None,
        })
        .expect("tombstone should write");

        let history = sink
            .read_all_records_including_superseded()
            .expect("history read");
        let last_node_idx = history
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r, GraphRecord::Node { id, .. } if id == &symbol_id))
            .map(|(idx, _)| idx)
            .max()
            .expect("deleted node versions must still be emitted for tx views");
        let tombstone_idx = history
            .iter()
            .position(
                |r| matches!(r, GraphRecord::Tombstone { deleted_id, .. } if deleted_id == &symbol_id),
            )
            .expect("active tombstone must be emitted");
        assert!(
            tombstone_idx > last_node_idx,
            "active tombstone (idx {tombstone_idx}) must be emitted after every physical \
             version of its deleted ID (last at idx {last_node_idx}) so slice order matches \
             write order"
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn semantic_candidate_fetch_limits_are_bounded_multiples_of_query_limit() {
        assert_eq!(
            semantic_candidate_fetch_limits(0, 1_000),
            Vec::<usize>::new()
        );
        assert_eq!(semantic_candidate_fetch_limits(10, 0), Vec::<usize>::new());
        assert_eq!(
            semantic_candidate_fetch_limits(10, 1_000_000),
            vec![80, 160, 320, 640],
            "large stores should not fetch the full corpus for a small semantic limit"
        );
        assert_eq!(
            semantic_candidate_fetch_limits(10, 100),
            vec![80, 100],
            "small stores may exhaust the corpus only after the bounded initial window"
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn node_rewrite_without_embedding_map_preserves_previous_latest_vector() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("preserve-vector-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "preserve-vector"]);
        let original = current_symbol_record(&symbol_id, "original semantic symbol", 20);
        let updated = current_symbol_record(&symbol_id, "updated semantic symbol", 80);
        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&original).expect("symbol should be embeddable"),
            vec![1.0, 0.0],
        );
        let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
            .expect("semantic store should open");

        sink.write_record(&original)
            .expect("original symbol should write with an embedding");
        sink.embedding_vectors.clear();
        sink.write_record(&updated)
            .expect("updated symbol should write without a fresh embedding");

        let latest_node_id = sink
            .node_lookup
            .latest_node(&symbol_id)
            .expect("latest node should be indexed");
        let latest = sink
            .db
            .get_node(latest_node_id)
            .expect("latest node should be readable");
        assert_eq!(
            latest
                .get_property("embedding")
                .and_then(::aletheiadb::PropertyValue::as_vector),
            Some(&[1.0, 0.0][..]),
            "rewritten latest nodes should inherit prior semantic coverage"
        );
    }

    /// Issue #231: after `eg forget`, the semantic/vector lane must stop
    /// returning the retracted record, exactly like the structural lanes.
    #[cfg(feature = "embeddings")]
    #[test]
    fn semantic_search_excludes_retracted_records() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("retraction-semantic-store");
        let obs_id = crate::ir::agent_memory_stable_id(&["node", "observation", "sess-231", "0"]);
        let mut obs = GraphRecord::node(
            obs_id.clone(),
            NodeKind::Observation,
            None,
            None,
            Some("obs".to_owned()),
            "agent observation".to_owned(),
        );
        if let GraphRecord::Node {
            ref mut schema_version,
            ref mut text,
            ..
        } = obs
        {
            *schema_version = crate::ir::AGENT_MEMORY_SCHEMA_VERSION;
            *text = Some("the parser silently skips empty input".into());
        }
        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&obs).expect("observation should be embeddable"),
            vec![1.0, 0.0],
        );
        let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
            .expect("semantic store should open");
        sink.write_record(&obs).expect("observation should write");

        let hits = sink
            .semantic_search(&[1.0, 0.0], 5)
            .expect("semantic search should run");
        assert!(
            hits.iter().any(|hit| hit.record_id == obs_id),
            "the observation should be a semantic hit before retraction"
        );

        let records = sink.read_all_records().expect("store should read");
        let request = crate::forget::ForgetRequest {
            handle: obs_id.clone(),
            reason: "false claim about parser behavior".to_owned(),
            retracted_by: "op-1".to_owned(),
            transaction_time: Some("2026-07-01T00:00:00Z".to_owned()),
        };
        let crate::forget::ForgetOutcome::Retracted {
            records: generated, ..
        } = crate::forget::retract_from_records(&records, &request)
            .expect("observation should retract")
        else {
            panic!("expected a Retracted outcome");
        };
        for record in &generated {
            sink.write_record(record)
                .expect("retraction records should write");
        }

        let hits = sink
            .semantic_search(&[1.0, 0.0], 5)
            .expect("semantic search should run");
        assert!(
            hits.iter().all(|hit| hit.record_id != obs_id),
            "retracted records must not surface through the vector lane: {hits:?}"
        );
    }

    /// A pin taken between two commits, separated from both by a real gap on
    /// the engine's commit clock (HLC wall-clock microseconds).
    fn pin_between_commits() -> DateTime<Utc> {
        std::thread::sleep(std::time::Duration::from_millis(5));
        let pin = Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        pin
    }

    fn semantic_ids(matches: &[SemanticMatch]) -> Vec<String> {
        matches.iter().map(|m| m.record_id.clone()).collect()
    }

    #[test]
    fn commit_clock_cutoff_includes_every_commit_in_the_pinned_microsecond() {
        let at = DateTime::parse_from_rfc3339("2026-12-01T00:00:00.123456789Z")
            .expect("valid instant")
            .with_timezone(&Utc);
        let cutoff = commit_clock_cutoff(at);
        assert_eq!(cutoff.wallclock(), at.timestamp_micros());
        assert_eq!(
            cutoff.logical(),
            u32::MAX,
            "the cutoff must sort after every commit sharing its microsecond"
        );
        let same_micro_commit =
            ::aletheiadb::Timestamp::new(at.timestamp_micros(), 7).expect("valid commit timestamp");
        assert!(same_micro_commit <= cutoff);
        let next_micro_commit = ::aletheiadb::Timestamp::new(at.timestamp_micros() + 1, 0)
            .expect("valid commit timestamp");
        assert!(next_micro_commit > cutoff);

        let far_future = DateTime::<Utc>::MAX_UTC;
        assert_eq!(
            commit_clock_cutoff(far_future).wallclock(),
            ::aletheiadb::core::temporal::MAX_VALID_TIMESTAMP.min(far_future.timestamp_micros()),
            "an instant past the engine maximum clamps instead of failing"
        );
    }

    /// Dates every index file of a store an hour back, so a later rewrite
    /// shows even within one tick of the filesystem clock.
    fn age_index_files(data_dir: &Path) -> BTreeMap<PathBuf, std::time::SystemTime> {
        let past = std::time::SystemTime::now() - std::time::Duration::from_hours(1);
        for path in index_file_times(data_dir).into_keys() {
            std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("index file should open")
                .set_modified(past)
                .expect("index file time should set");
        }
        let times = index_file_times(data_dir);
        assert!(!times.is_empty(), "the store should hold index files");
        times
    }

    /// The modification time of every index file of a store. Leaves out the
    /// engine's lock file, which every open writes its process ID into.
    fn index_file_times(data_dir: &Path) -> BTreeMap<PathBuf, std::time::SystemTime> {
        let mut times = BTreeMap::new();
        let mut pending = vec![data_dir.join("indexes")];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).expect("index dir should list") {
                let path = entry.expect("index entry should read").path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.file_name().is_some_and(|name| name != "writer.lock") {
                    let modified = path.metadata().and_then(|meta| meta.modified());
                    times.insert(path, modified.expect("index file time should read"));
                }
            }
        }
        times
    }

    /// Issue #645: a read closes its private copy without rewriting the
    /// copy's index files, on the current-state and the as-of path. A leased
    /// open still persists them.
    #[test]
    fn closing_a_private_copy_leaves_its_index_files_alone() {
        let temp = tempfile::tempdir().expect("temp dir should create");
        let data_dir = temp.path().join("private-copy-store");
        let id = stable_id(&["node", "symbol", "src/lib.rs", "private-copy"]);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("store should open");
        sink.write_record(&current_symbol_record(&id, "private copy", 20))
            .expect("symbol should write");
        drop(sink);
        let before = age_index_files(&data_dir);

        let copy = EmbeddedAletheiaSink::open_private_copy(&data_dir).expect("copy should open");
        assert_eq!(copy.read_all_records().expect("copy should read").len(), 1);
        drop(copy);
        assert_eq!(index_file_times(&data_dir), before);

        let view = EmbeddedAletheiaSink::open_unleased_as_of(&data_dir, Utc::now())
            .expect("as-of view should open");
        assert_eq!(view.read_all_records().expect("view should read").len(), 1);
        drop(view);
        assert_eq!(index_file_times(&data_dir), before);

        drop(EmbeddedAletheiaSink::open(&data_dir).expect("store should reopen"));
        assert_ne!(index_file_times(&data_dir), before);
    }

    #[test]
    fn as_of_view_hides_records_committed_after_the_pin() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("as-of-view-store");
        let early_id = stable_id(&["node", "symbol", "src/lib.rs", "as-of-early"]);
        let late_id = stable_id(&["node", "symbol", "src/lib.rs", "as-of-late"]);
        let before_anything = Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let pin = {
            let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("store should open");
            sink.write_record(&current_symbol_record(&early_id, "early symbol", 20))
                .expect("early symbol should write");
            let pin = pin_between_commits();
            sink.write_record(&current_symbol_record(&late_id, "late symbol", 20))
                .expect("late symbol should write");
            pin
        };

        let ids_at = |at: DateTime<Utc>| -> BTreeSet<String> {
            EmbeddedAletheiaSink::open_unleased_as_of(&data_dir, at)
                .expect("as-of view should open")
                .read_all_records()
                .expect("as-of view should read")
                .iter()
                .map(|record| record.id().to_owned())
                .collect()
        };
        let at_pin = ids_at(pin);
        assert!(at_pin.contains(&early_id), "{at_pin:?}");
        assert!(
            !at_pin.contains(&late_id),
            "a record committed after the pin must be invisible: {at_pin:?}"
        );
        assert!(ids_at(before_anything).is_empty());

        let now: BTreeSet<String> = EmbeddedAletheiaSink::open_unleased(&data_dir)
            .expect("store should reopen")
            .read_all_records()
            .expect("store should read")
            .iter()
            .map(|record| record.id().to_owned())
            .collect();
        assert!(now.contains(&early_id) && now.contains(&late_id));
    }

    /// The temporal vector index (`AletheiaDB` 0.3.0) is rebuilt from history on
    /// a REOPENED store, so an as-of search answers for the past of a store
    /// that was written by an earlier process.
    #[cfg(feature = "embeddings")]
    #[test]
    fn as_of_semantic_search_ranks_the_vectors_the_store_held_at_the_pin() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("as-of-semantic-store");
        let early_id = stable_id(&["node", "symbol", "src/lib.rs", "semantic-early"]);
        let late_id = stable_id(&["node", "symbol", "src/lib.rs", "semantic-late"]);
        let early = current_symbol_record(&early_id, "early semantic symbol", 20);
        let late = current_symbol_record(&late_id, "late semantic symbol", 20);
        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&early).expect("symbol should be embeddable"),
            vec![1.0, 0.0],
        );
        vectors.insert(
            EmbeddingVectorKey::from_record(&late).expect("symbol should be embeddable"),
            vec![0.9, 0.1],
        );
        let (before_anything, pin) = {
            let before_anything = Utc::now();
            std::thread::sleep(std::time::Duration::from_millis(5));
            let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
                .expect("semantic store should open");
            sink.write_record(&early)
                .expect("early symbol should write");
            let pin = pin_between_commits();
            sink.write_record(&late).expect("late symbol should write");
            sink.persist_indexes().expect("indexes should persist");
            (before_anything, pin)
        };

        let current = EmbeddedAletheiaSink::open_unleased(&data_dir)
            .expect("store should reopen")
            .semantic_search(&[1.0, 0.0], 10)
            .expect("current-state search should run");
        assert_eq!(semantic_ids(&current), vec![early_id.clone(), late_id]);

        let view = EmbeddedAletheiaSink::open_unleased_as_of(&data_dir, pin)
            .expect("as-of view should open");
        assert!(view.view_has_embedded_nodes());
        let report = view
            .enable_temporal_embedding_index()
            .expect("temporal index should rebuild from history");
        assert!(report.snapshots >= 1, "{report:?}");
        let outcome = view
            .semantic_search_inner(&[1.0, 0.0], 10)
            .expect("as-of search should run");
        assert!(outcome.raw_hits);
        assert_eq!(
            semantic_ids(&outcome.matches),
            vec![early_id],
            "only the vector the store held at the pin may rank"
        );
        // Re-enabling with the same config is a no-op upstream, and the
        // rebuild is deterministic: the same pin answers identically.
        view.enable_temporal_embedding_index()
            .expect("re-enable should be idempotent");
        let again = view
            .semantic_search_inner(&[1.0, 0.0], 10)
            .expect("as-of search should rerun");
        assert_eq!(semantic_ids(&again.matches), semantic_ids(&outcome.matches));
        // The engine allows one live handle per directory.
        drop(view);

        let empty = EmbeddedAletheiaSink::open_unleased_as_of(&data_dir, before_anything)
            .expect("as-of view should open");
        assert!(
            !empty.view_has_embedded_nodes(),
            "nothing was embedded before the first commit"
        );
    }

    /// A record retracted AFTER the pin was live at the pin: the as-of lane
    /// must still rank it, while the current-state lane excludes it.
    #[cfg(feature = "embeddings")]
    #[test]
    fn as_of_semantic_search_sees_records_tombstoned_after_the_pin() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("as-of-retraction-store");
        let obs_id = crate::ir::agent_memory_stable_id(&["node", "observation", "sess-asof", "0"]);
        let mut obs = GraphRecord::node(
            obs_id.clone(),
            NodeKind::Observation,
            None,
            None,
            Some("obs".to_owned()),
            "agent observation".to_owned(),
        );
        if let GraphRecord::Node {
            ref mut schema_version,
            ref mut text,
            ..
        } = obs
        {
            *schema_version = crate::ir::AGENT_MEMORY_SCHEMA_VERSION;
            *text = Some("the parser silently skips empty input".into());
        }
        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&obs).expect("observation should be embeddable"),
            vec![1.0, 0.0],
        );
        let pin = {
            let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
                .expect("semantic store should open");
            sink.write_record(&obs).expect("observation should write");
            let pin = pin_between_commits();
            let records = sink.read_all_records().expect("store should read");
            let request = crate::forget::ForgetRequest {
                handle: obs_id.clone(),
                reason: "false claim about parser behavior".to_owned(),
                retracted_by: "op-1".to_owned(),
                transaction_time: Some("2026-07-01T00:00:00Z".to_owned()),
            };
            let crate::forget::ForgetOutcome::Retracted {
                records: generated, ..
            } = crate::forget::retract_from_records(&records, &request)
                .expect("observation should retract")
            else {
                panic!("expected a Retracted outcome");
            };
            for record in &generated {
                sink.write_record(record)
                    .expect("retraction records should write");
            }
            sink.persist_indexes().expect("indexes should persist");
            pin
        };

        let current = EmbeddedAletheiaSink::open_unleased(&data_dir)
            .expect("store should reopen")
            .semantic_search(&[1.0, 0.0], 5)
            .expect("current-state search should run");
        assert!(!semantic_ids(&current).contains(&obs_id));

        let view = EmbeddedAletheiaSink::open_unleased_as_of(&data_dir, pin)
            .expect("as-of view should open");
        view.enable_temporal_embedding_index()
            .expect("temporal index should rebuild from history");
        let outcome = view
            .semantic_search_inner(&[1.0, 0.0], 5)
            .expect("as-of search should run");
        assert_eq!(
            semantic_ids(&outcome.matches),
            vec![obs_id],
            "the record was live at the pin; its later retraction must not reach back"
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn node_id_for_observation_uses_full_temporal_identity() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("full-temporal-identity-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "same-commit"]);
        let first_temporal =
            temporal_observed("aaaaaaaa", "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z");
        let second_temporal =
            temporal_observed("aaaaaaaa", "2026-01-01T00:00:00Z", "2026-01-01T00:00:02Z");
        let first = symbol_record(
            &symbol_id,
            "first same-commit observation",
            first_temporal.clone(),
        );
        let second = symbol_record(
            &symbol_id,
            "second same-commit observation",
            second_temporal.clone(),
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        sink.write_record(&first)
            .expect("first observation should write");
        sink.write_record(&second)
            .expect("second observation should write");

        let first_node = node_id_for_temporal_properties(
            &sink,
            &symbol_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:01Z",
        );
        let second_node = node_id_for_temporal_properties(
            &sink,
            &symbol_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:02Z",
        );

        assert_ne!(
            first_node, second_node,
            "fixture should create two physical observations for the same commit"
        );
        assert_eq!(
            sink.node_id_for_observation(&symbol_id, Some(&first_temporal)),
            Some(first_node),
            "semantic observation lookup must resolve the first bitemporal identity"
        );
        assert_eq!(
            sink.node_id_for_observation(&symbol_id, Some(&second_temporal)),
            Some(second_node),
            "semantic observation lookup must resolve the second bitemporal identity"
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn embedding_backfill_uses_full_temporal_observation_identity() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("same-commit-observation-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "same-commit"]);
        let same_commit = "aaaaaaaa";
        let first_temporal =
            temporal_observed(same_commit, "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z");
        let second_temporal =
            temporal_observed(same_commit, "2026-01-01T00:00:00Z", "2026-01-01T00:00:02Z");
        let first = symbol_record(&symbol_id, "first same-commit observation", first_temporal);
        let second = symbol_record(
            &symbol_id,
            "second same-commit observation",
            second_temporal,
        );

        {
            let mut structural =
                EmbeddedAletheiaSink::open(&data_dir).expect("structural store should open");
            structural
                .write_record(&first)
                .expect("first observation should write");
            structural
                .write_record(&second)
                .expect("second observation should write");
            structural
                .persist_indexes()
                .expect("structural indexes should persist");
        }

        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&first).expect("symbol should be embeddable"),
            vec![1.0, 0.0],
        );
        let mut semantic = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
            .expect("semantic store should reopen");
        semantic
            .write_record(&first)
            .expect("matched first observation should be backfilled");

        let first_node = node_id_for_temporal_properties(
            &semantic,
            &symbol_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:01Z",
        );
        let second_node = node_id_for_temporal_properties(
            &semantic,
            &symbol_id,
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:02Z",
        );
        let first_embedding = semantic
            .db
            .get_node(first_node)
            .expect("first node should be readable")
            .get_property("embedding")
            .and_then(::aletheiadb::PropertyValue::as_vector)
            .map(<[f32]>::to_vec);
        let second_embedding = semantic
            .db
            .get_node(second_node)
            .expect("second node should be readable")
            .get_property("embedding")
            .and_then(::aletheiadb::PropertyValue::as_vector)
            .map(<[f32]>::to_vec);

        assert_eq!(first_embedding.as_deref(), Some(&[1.0, 0.0][..]));
        assert_eq!(
            second_embedding, None,
            "backfill must not write a vector to a different observation from the same commit"
        );
    }

    /// Codex review on upstream PR 536: a delta-encoded history read back
    /// through `read_all_records` carries an unchanged symbol to later
    /// commits with no physical node there. `query similar` must still find
    /// the vector of the version live at the carried copy's commit.
    #[cfg(feature = "embeddings")]
    #[test]
    fn stored_embedding_vector_resolves_a_carried_delta_copy() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("carried-delta-vector-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "carried"]);
        let (first_sha, second_sha) = ("bbbbbbbb", "aaaaaaaa");
        let first_temporal =
            temporal_observed(first_sha, "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z");
        let second_temporal =
            temporal_observed(second_sha, "2026-01-02T00:00:00Z", "2026-01-02T00:00:01Z");
        let commit = |sha: &str, temporal: &TemporalMetadata, base: Option<&str>| {
            GraphRecord::node(
                stable_id(&["node", "commit", "repo", sha]),
                NodeKind::Commit,
                None,
                None,
                Some(sha.to_owned()),
                format!("Git commit {sha}"),
            )
            .with_temporal(temporal.clone())
            .with_history_delta(crate::ir::HistoryDeltaPayload {
                base_commit: base.map(str::to_owned),
                retired: Vec::new(),
            })
        };
        let symbol = symbol_record(&symbol_id, "unchanged symbol", first_temporal.clone());
        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&symbol).expect("symbol should be embeddable"),
            vec![1.0, 0.0],
        );
        let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
            .expect("semantic store should open");
        sink.write_record(&commit(first_sha, &first_temporal, None))
            .expect("first commit should write");
        sink.write_record(&commit(second_sha, &second_temporal, Some(first_sha)))
            .expect("second commit should write");
        sink.write_record(&symbol).expect("symbol should write");

        let carried = symbol.clone().with_temporal(second_temporal);
        assert_eq!(
            sink.stored_embedding_vector(&symbol).as_deref(),
            Some(&[1.0, 0.0][..]),
            "the physical version keeps its vector"
        );
        assert_eq!(
            sink.stored_embedding_vector(&carried).as_deref(),
            Some(&[1.0, 0.0][..]),
            "a carried copy resolves to the live version's vector"
        );
        let unrelated = symbol.with_temporal(temporal_observed(
            "cccccccc",
            "2026-01-03T00:00:00Z",
            "2026-01-03T00:00:01Z",
        ));
        assert_eq!(
            sink.stored_embedding_vector(&unrelated),
            None,
            "a commit outside every chain still has no vector"
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn temporal_write_without_embedding_map_does_not_inherit_prior_commit_vector() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("temporal-unseen-commit-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "new-commit"]);
        let original = symbol_record(
            &symbol_id,
            "original semantic symbol",
            temporal_observed("aaaaaaaa", "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z"),
        );
        let new_commit = symbol_record(
            &symbol_id,
            "new commit without fresh embedding",
            temporal_observed("bbbbbbbb", "2026-01-02T00:00:00Z", "2026-01-02T00:00:01Z"),
        );
        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&original).expect("symbol should be embeddable"),
            vec![1.0, 0.0],
        );
        let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
            .expect("semantic store should open");

        sink.write_record(&original)
            .expect("original observation should write with an embedding");
        sink.embedding_vectors.clear();
        sink.write_record(&new_commit)
            .expect("new temporal observation should write without a fresh embedding");

        let new_node = node_id_for_temporal_properties(
            &sink,
            &symbol_id,
            "2026-01-02T00:00:00Z",
            "2026-01-02T00:00:01Z",
        );
        let new_embedding = sink
            .db
            .get_node(new_node)
            .expect("new commit node should be readable")
            .get_property("embedding")
            .and_then(::aletheiadb::PropertyValue::as_vector)
            .map(<[f32]>::to_vec);

        assert_eq!(
            new_embedding, None,
            "non-embed temporal writes must not inherit stale vectors from prior commits"
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn semantic_search_finds_non_temporal_version_after_temporal_reemit() {
        // Issue #229: `eg init` ingests the tree with embeddings, then replays
        // history which re-emits the same nodes with temporal metadata. The
        // HNSW index keys vectors by the tree (non-temporal) versions; the
        // temporal re-emit must not orphan them from semantic search.
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("history-reemit-semantic-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "reemit"]);
        let tree_symbol = GraphRecord::symbol(
            symbol_id.clone(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 20,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "stable".to_owned(),
            "reemitted semantic symbol".to_owned(),
        );
        let history_symbol = symbol_record(
            &symbol_id,
            "reemitted semantic symbol",
            temporal_observed("aaaaaaaa", "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z"),
        );
        let mut vectors = EmbeddingVectorMap::new();
        vectors.insert(
            EmbeddingVectorKey::from_record(&tree_symbol).expect("symbol should be embeddable"),
            vec![1.0, 0.0],
        );

        // Tree batch: embedded.
        {
            let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
                .expect("semantic store should open");
            sink.write_record(&tree_symbol)
                .expect("tree symbol should write with an embedding");
        }
        // History batch: structural re-emit with temporal metadata, no vectors.
        {
            let mut sink =
                EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
            sink.write_record(&history_symbol)
                .expect("temporal re-emit should write");
        }
        // Semantic search must still find the symbol via its tree version.
        {
            let sink =
                EmbeddedAletheiaSink::open_unleased(&data_dir).expect("embedded store should open");
            let matches = sink
                .semantic_search(&[1.0, 0.0], 10)
                .expect("semantic search should succeed");
            assert!(
                matches.iter().any(|m| m.record_id == symbol_id),
                "semantic search should find the symbol after temporal re-emit, got {:?}",
                matches.iter().map(|m| &m.record_id).collect::<Vec<_>>()
            );
        }
    }

    /// Issue #199: the canonical semantic total order (score descending, then
    /// record ID ascending) is a true total order — score dominates, ties
    /// break on the record ID, and NaN scores take a deterministic position
    /// via `total_cmp` instead of collapsing to `Equal`.
    #[cfg(feature = "embeddings")]
    #[test]
    fn compare_semantic_matches_is_a_total_order() {
        let make = |record_id: &str, score: f32| SemanticMatch {
            record_id: record_id.to_owned(),
            kind: None,
            name: None,
            repo_relative_path: None,
            score,
            span: None,
        };
        // Score dominates: the higher-scored row sorts first.
        assert_eq!(
            compare_semantic_matches(&make("b", 0.9), &make("a", 0.5)),
            Ordering::Less
        );
        assert_eq!(
            compare_semantic_matches(&make("a", 0.5), &make("b", 0.9)),
            Ordering::Greater
        );
        // Tied scores break by record ID ascending — observable in the output.
        assert_eq!(
            compare_semantic_matches(&make("b", 0.5), &make("a", 0.5)),
            Ordering::Greater
        );
        assert_eq!(
            compare_semantic_matches(&make("a", 0.5), &make("b", 0.5)),
            Ordering::Less
        );
        assert_eq!(
            compare_semantic_matches(&make("a", 0.5), &make("a", 0.5)),
            Ordering::Equal
        );
        // NaN never collapses to Equal: `total_cmp` ranks it deterministically
        // (above every finite score in descending order), then record ID.
        assert_eq!(
            compare_semantic_matches(&make("n", f32::NAN), &make("a", 1.0)),
            Ordering::Less
        );
        assert_eq!(
            compare_semantic_matches(&make("n", f32::NAN), &make("z", f32::NAN)),
            Ordering::Less
        );
    }

    /// Issue #199: HNSW returns equal-score hits in an unstable order, so
    /// `semantic_search` must impose the canonical total order BEFORE the
    /// limit truncation — otherwise tied rows swap positions run to run and
    /// the truncation boundary keeps a varying set.
    ///
    /// All three symbols carry byte-identical vectors, so their cosine scores
    /// tie exactly; insertion order is deliberately NOT record-ID order.
    #[cfg(feature = "embeddings")]
    #[test]
    fn semantic_search_applies_canonical_total_order_at_score_ties() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("tie-order-store");
        let ids = ["tie/zeta", "tie/alpha", "tie/mike"];
        let records: Vec<GraphRecord> = ids
            .iter()
            .map(|id| current_symbol_record(id, "tied symbol", 20))
            .collect();
        let mut vectors = EmbeddingVectorMap::new();
        for record in &records {
            vectors.insert(
                EmbeddingVectorKey::from_record(record).expect("symbol should be embeddable"),
                vec![1.0, 0.0],
            );
        }
        {
            let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
                .expect("semantic store should open");
            for record in &records {
                sink.write_record(record).expect("tied symbol should write");
            }
        }
        let sink =
            EmbeddedAletheiaSink::open_unleased(&data_dir).expect("embedded store should open");
        let matches = sink
            .semantic_search(&[1.0, 0.0], 10)
            .expect("semantic search should succeed");
        let order: Vec<&str> = matches.iter().map(|m| m.record_id.as_str()).collect();
        assert_eq!(
            order,
            vec!["tie/alpha", "tie/mike", "tie/zeta"],
            "tied scores must break by record ID ascending, got {order:?}"
        );
    }

    /// Issue #199: the same semantic query against an unchanged store must
    /// return byte-identical ordered rows (record ID, score bits, span) on
    /// every run — the regression pin for the cross-run stability contract.
    #[cfg(feature = "embeddings")]
    #[test]
    fn semantic_search_is_byte_stable_across_repeated_runs() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("stability-store");
        let ids = ["tie/zeta", "tie/alpha", "tie/mike", "tie/beta"];
        let records: Vec<GraphRecord> = ids
            .iter()
            .map(|id| current_symbol_record(id, "tied symbol", 20))
            .collect();
        let mut vectors = EmbeddingVectorMap::new();
        for record in &records {
            vectors.insert(
                EmbeddingVectorKey::from_record(record).expect("symbol should be embeddable"),
                vec![1.0, 0.0],
            );
        }
        {
            let mut sink = EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, 2)
                .expect("semantic store should open");
            for record in &records {
                sink.write_record(record).expect("tied symbol should write");
            }
        }
        let sink =
            EmbeddedAletheiaSink::open_unleased(&data_dir).expect("embedded store should open");
        let fingerprint = |matches: &[SemanticMatch]| {
            matches
                .iter()
                .map(|m| (m.record_id.clone(), m.score.to_bits(), m.span))
                .collect::<Vec<_>>()
        };
        let reference = fingerprint(
            &sink
                .semantic_search(&[1.0, 0.0], 10)
                .expect("semantic search should succeed"),
        );
        for run in 0..20 {
            let rows = fingerprint(
                &sink
                    .semantic_search(&[1.0, 0.0], 10)
                    .expect("semantic search should succeed"),
            );
            assert_eq!(
                rows, reference,
                "run {run}: semantic results must be byte-identical across runs"
            );
        }
    }

    #[test]
    fn read_back_until_honors_expired_deadline_before_edge_scan() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("deadline-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "current edge".to_owned(),
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&file_record(&file_id, "file"))
            .expect("file should write");
        sink.write_record(&current_symbol_record(&symbol_id, "symbol", 10))
            .expect("symbol should write");
        sink.write_record(&edge).expect("edge should write");

        let error = sink
            .read_back_until("codegraph:v3:missing-edge", Some(Instant::now()))
            .expect_err("expired deadline should stop the edge scan");
        assert!(matches!(error, AdapterError::TimedOut { .. }));
    }

    /// `read_back` resolves an edge from the stable-ID edge index, not a
    /// scan of every stored edge: the new non-temporal nodes and new
    /// tombstones the write path classifies through `read_back` each paid
    /// one read of every edge in the store, so ingesting a scan into a
    /// multi-repository store grew with the size of the store. The answer
    /// must stay the full-scan answer: the temporal version wins over the
    /// tree version of the same ID, also after a reopen rebuilds the index.
    #[test]
    fn read_back_reads_only_the_edges_carrying_the_requested_id() {
        use crate::adapters::ingest_records;

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("read-back-edge-index-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let mut batch = vec![file_record(&file_id, "file")];
        for index in 0..20 {
            let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", &format!("s{index}")]);
            batch.push(current_symbol_record(&symbol_id, "symbol", 10 + index));
            batch.push(GraphRecord::edge(
                EdgeLabel::Defines,
                file_id.clone(),
                symbol_id,
                Some("1.0".to_owned()),
                format!("defines s{index}"),
            ));
        }
        let GraphRecord::Edge { id: edge_id, .. } = batch[2].clone() else {
            unreachable!("batch[2] is an edge");
        };
        let history_edge = batch[2].clone().with_temporal(temporal_observed(
            "deadbeef",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:01Z",
        ));

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        let report = ingest_records(&batch, &mut sink);
        assert_eq!(report.failed, 0, "{:?}", report.failures);
        let report = ingest_records(std::slice::from_ref(&history_edge), &mut sink);
        assert_eq!(report.failed, 0, "{:?}", report.failures);
        drop(sink);

        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
        sink.read_back_edge_reads
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let missing = stable_id(&["node", "symbol", "src/lib.rs", "not-stored"]);
        assert_eq!(sink.read_back(&missing).expect("read back"), None);
        assert_eq!(
            sink.read_back_edge_reads
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "an ID no edge carries must not read any stored edge"
        );

        assert_eq!(
            sink.read_back(&edge_id).expect("read back"),
            Some(history_edge),
            "the temporal version of the edge wins, as in a full scan"
        );
        assert_eq!(
            sink.read_back_edge_reads
                .load(std::sync::atomic::Ordering::Relaxed),
            2,
            "only the two physical versions of the requested edge are read"
        );
    }

    fn file_record(id: &str, summary: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::File,
            Some("src/lib.rs".to_owned()),
            None,
            Some("src/lib.rs".to_owned()),
            summary.to_owned(),
        )
    }

    fn current_symbol_record(id: &str, summary: &str, end_byte: usize) -> GraphRecord {
        GraphRecord::symbol(
            id.to_owned(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "stable".to_owned(),
            summary.to_owned(),
        )
    }

    fn symbol_record(id: &str, summary: &str, temporal: TemporalMetadata) -> GraphRecord {
        GraphRecord::symbol(
            id.to_owned(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 20,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "stable".to_owned(),
            summary.to_owned(),
        )
        .with_temporal(temporal)
    }

    #[test]
    fn read_all_records_includes_historical_observations_of_tombstoned_records() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("tombstone-history-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "gone"]);
        let tombstone_id = stable_id(&["tombstone", &symbol_id]);

        let historical_symbol = symbol_record(
            &symbol_id,
            "symbol that will be deleted",
            temporal_observed("deadbeef", "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z"),
        );
        let tombstone = GraphRecord::Tombstone {
            id: tombstone_id.clone(),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "deleted".to_owned(),
            producer: None,
        };

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&historical_symbol)
            .expect("temporal symbol should write");
        sink.write_record(&tombstone)
            .expect("tombstone should write");

        let records = sink
            .read_all_records()
            .expect("read_all_records should succeed");

        // The historical temporal observation must be present so --at <commit> can resolve it
        let has_historical = records.iter().any(|r| {
            matches!(
                r,
                GraphRecord::Node { id, temporal: Some(t), .. }
                    if id == &symbol_id && t.git_commit == "deadbeef"
            )
        });
        assert!(
            has_historical,
            "historical observation of tombstoned record must appear in read_all_records"
        );

        // The tombstone itself must still appear
        let has_tombstone = records
            .iter()
            .any(|r| matches!(r, GraphRecord::Tombstone { id, .. } if id == &tombstone_id));
        assert!(
            has_tombstone,
            "tombstone record must appear in read_all_records"
        );
    }

    #[test]
    fn read_all_records_includes_restored_node_when_tombstone_is_stale() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("restoration-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "restored"]);
        let tombstone_id = stable_id(&["tombstone", &symbol_id, "v1"]);

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        // 1. Write original node
        sink.write_record(&current_symbol_record(&symbol_id, "original", 10))
            .expect("original symbol should write");
        // 2. Write tombstone marking it deleted
        sink.write_record(&GraphRecord::Tombstone {
            id: tombstone_id,
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "deleted".to_owned(),
            producer: None,
        })
        .expect("tombstone should write");
        // 3. Re-ingest the same record (restoration) — new AletheiaDB node, higher NodeId
        sink.write_record(&current_symbol_record(&symbol_id, "restored", 20))
            .expect("restored symbol should write");

        let records = sink
            .read_all_records()
            .expect("read_all_records should succeed");

        let has_live_node = records
            .iter()
            .any(|r| matches!(r, GraphRecord::Node { id, .. } if id == &symbol_id));
        assert!(
            has_live_node,
            "restored node must appear in read_all_records after stale tombstone"
        );
        // Stale tombstone must NOT be in output (so CLI deleted_id filter doesn't erase the node)
        let stale_tombstone_emitted = records.iter().any(
            |r| matches!(r, GraphRecord::Tombstone { deleted_id, .. } if deleted_id == &symbol_id),
        );
        assert!(
            !stale_tombstone_emitted,
            "stale tombstone must not appear in read_all_records output"
        );
    }

    /// `read_back_current_until` is the direct-lookup analog of
    /// `read_all_records` (issue #231): an actively tombstoned record
    /// resolves to `None`, the tombstone itself stays fetchable, and a
    /// record revived by a later re-ingest (stale tombstone) resolves again.
    #[test]
    fn read_back_current_suppresses_actively_tombstoned_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("current-read-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "retracted"]);
        let tombstone_id = stable_id(&["tombstone", &symbol_id, "current-read"]);

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&current_symbol_record(&symbol_id, "original", 10))
            .expect("symbol should write");
        sink.write_record(&GraphRecord::Tombstone {
            id: tombstone_id.clone(),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "deleted".to_owned(),
            producer: None,
        })
        .expect("tombstone should write");

        // Physical read-back still sees the bytes (write verification lane)…
        assert!(
            sink.read_back(&symbol_id)
                .expect("read_back succeeds")
                .is_some(),
            "physical read_back keeps returning the latest bytes"
        );
        // …but the current-view lookup suppresses the record.
        assert!(
            sink.read_back_current_until(&symbol_id, None)
                .expect("current read succeeds")
                .is_none(),
            "actively tombstoned record must not resolve on the current view"
        );
        // The tombstone itself stays fetchable: it is part of the current view.
        assert!(
            matches!(
                sink.read_back_current_until(&tombstone_id, None)
                    .expect("tombstone read succeeds"),
                Some(GraphRecord::Tombstone { .. })
            ),
            "active tombstone record must stay fetchable"
        );

        // Reviving the record supersedes the tombstone: current view resolves again.
        sink.write_record(&current_symbol_record(&symbol_id, "restored", 20))
            .expect("restored symbol should write");
        assert!(
            sink.read_back_current_until(&symbol_id, None)
                .expect("current read succeeds")
                .is_some(),
            "a record revived past a stale tombstone resolves on the current view"
        );
    }

    /// A re-issued tombstone must keep suppressing its target across store
    /// reopens. Reopen leaves two physical tombstone nodes with the same
    /// record ID; `rebuild_lookup_indexes` must index the latest one
    /// regardless of storage iteration order, or the staleness comparison
    /// resurrects the target nondeterministically. Each scope mirrors one CLI
    /// process (open, write, persist, drop).
    #[test]
    fn reissued_tombstone_still_suppresses_target_after_reopen() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("reopen-re-retraction-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "reopened"]);
        let tombstone = GraphRecord::Tombstone {
            id: stable_id(&["tombstone", &symbol_id, "reopened"]),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "deleted".to_owned(),
            producer: None,
        };
        {
            let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("open 1");
            // A second node keeps the store off the single-node NodeId(0)
            // path so ID generation continues monotonically across reopens.
            let other_id = stable_id(&["node", "symbol", "src/lib.rs", "reopened-other"]);
            sink.write_record(&current_symbol_record(&other_id, "other", 5))
                .expect("write other");
            sink.write_record(&current_symbol_record(&symbol_id, "original", 10))
                .expect("write original");
            sink.persist_indexes().expect("persist 1");
        }
        {
            let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("open 2");
            sink.write_record(&tombstone).expect("write tombstone");
            sink.persist_indexes().expect("persist 2");
        }
        {
            let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("open 3");
            sink.write_record(&current_symbol_record(&symbol_id, "revived", 20))
                .expect("write revived");
            sink.persist_indexes().expect("persist 3");
        }
        {
            let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("open 4");
            sink.write_record(&tombstone)
                .expect("re-issue the byte-identical tombstone");
            sink.persist_indexes().expect("persist 4");
        }
        {
            let sink = EmbeddedAletheiaSink::open(&data_dir).expect("open 5");
            let records = sink.read_all_records().expect("read");
            let node_live = records
                .iter()
                .any(|r| matches!(r, GraphRecord::Node { id, .. } if id == &symbol_id));
            assert!(
                !node_live,
                "the revived record must stay suppressed after reopen"
            );
            let tombstone_active = records.iter().any(
                |r| matches!(r, GraphRecord::Tombstone { deleted_id, .. } if deleted_id == &symbol_id),
            );
            assert!(
                tombstone_active,
                "the re-issued tombstone must be emitted as active after reopen"
            );
        }
    }

    #[test]
    fn write_tombstone_reissues_stale_tombstone_after_reingest() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("re-retraction-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "re_retracted"]);
        let tombstone_id = stable_id(&["tombstone", &symbol_id, "v1"]);
        let tombstone = GraphRecord::Tombstone {
            id: tombstone_id,
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "deleted".to_owned(),
            producer: None,
        };

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        // 1. Write original node, then tombstone it.
        sink.write_record(&current_symbol_record(&symbol_id, "original", 10))
            .expect("original symbol should write");
        sink.write_record(&tombstone)
            .expect("tombstone should write");
        // 2. Re-ingest the record: the newer write supersedes the tombstone,
        //    so the record is live again and the stored tombstone is stale.
        sink.write_record(&current_symbol_record(&symbol_id, "revived", 20))
            .expect("revived symbol should write");
        // 3. Re-issue the byte-identical tombstone (the `eg forget` repair
        //    path). The identical-content Matched no-op must not apply to a
        //    stale tombstone: the write has to land as a fresh, active
        //    deletion marker.
        sink.write_record(&tombstone)
            .expect("re-issued tombstone should write");

        let records = sink
            .read_all_records()
            .expect("read_all_records should succeed");
        let node_live = records
            .iter()
            .any(|r| matches!(r, GraphRecord::Node { id, .. } if id == &symbol_id));
        assert!(
            !node_live,
            "a re-issued tombstone must suppress the revived record again"
        );
        let tombstone_active = records.iter().any(
            |r| matches!(r, GraphRecord::Tombstone { deleted_id, .. } if deleted_id == &symbol_id),
        );
        assert!(
            tombstone_active,
            "the re-issued tombstone must be emitted as active"
        );
    }

    #[test]
    fn read_all_records_includes_reingested_edge_when_tombstone_superseded() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("edge-restoration-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "reingested"]);
        let edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "original edge".to_owned(),
        );
        let edge_id = edge.id().to_owned();
        let tombstone_id = stable_id(&["tombstone", &edge_id]);
        // Re-ingested edge: same source/target/label (same codegraph_id) but different summary
        // → write_edge creates a new AletheiaDB edge (count becomes 2)
        let reingested_edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "reingested edge".to_owned(),
        );

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&file_record(&file_id, "file"))
            .expect("file should write");
        sink.write_record(&current_symbol_record(&symbol_id, "symbol", 10))
            .expect("symbol should write");
        sink.write_record(&edge).expect("edge should write");
        sink.write_record(&GraphRecord::Tombstone {
            id: tombstone_id,
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: edge_id.clone(),
            summary: "edge deleted".to_owned(),
            producer: None,
        })
        .expect("tombstone should write");
        sink.write_record(&reingested_edge)
            .expect("reingested edge should write");

        let records = sink
            .read_all_records()
            .expect("read_all_records should succeed");

        let has_edge = records
            .iter()
            .any(|r| matches!(r, GraphRecord::Edge { id, .. } if id == &edge_id));
        assert!(
            has_edge,
            "re-ingested edge must appear in read_all_records when tombstone is superseded"
        );
    }

    #[test]
    fn read_all_records_revives_edge_on_identical_reemit_after_tombstone() {
        // Revive-after-tombstone through the embedded CURRENT read view (#333,
        // Codex round-7): a merge resolution that cycles resolved-A →
        // unresolved/B → resolved-A re-emits the SAME edge bytes + stable id as
        // the first run. Across a PERSISTENT store reopened each phase, the third
        // (byte-identical) re-emit must revive the tombstoned id — otherwise the
        // matching physical edge is short-circuited, the tombstone stays latest,
        // and `read_all_records` keeps suppressing the re-resolved merge link.
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("edge-revive-identical-store");
        let task_id = stable_id(&["node", "task", "pr:7"]);
        let commit_id = stable_id(&["node", "commit", "sha-a"]);
        // MERGED_AS edge to commit A. Identical bytes are reconstructed below.
        let edge = GraphRecord::edge(
            EdgeLabel::MergedAs,
            task_id.clone(),
            commit_id.clone(),
            Some("1.0".to_owned()),
            "PR #7 merged as commit sha-a".to_owned(),
        );
        let edge_id = edge.id().to_owned();
        let tombstone_id = stable_id(&["tombstone", &edge_id]);

        // Phase 1: resolved-A — endpoints + live edge E_A.
        {
            let mut sink =
                EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
            sink.write_record(&file_record(&task_id, "task"))
                .expect("task node should write");
            sink.write_record(&current_symbol_record(&commit_id, "commit", 10))
                .expect("commit node should write");
            sink.write_record(&edge).expect("edge should write");
        }

        // Phase 2: A → unresolved/B — tombstone E_A. It must now be suppressed.
        {
            let mut sink =
                EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
            sink.write_record(&GraphRecord::Tombstone {
                id: tombstone_id,
                schema_version: crate::ir::SCHEMA_VERSION,
                deleted_id: edge_id.clone(),
                summary: "merge resolution superseded".to_owned(),
                producer: None,
            })
            .expect("tombstone should write");
            let records = sink
                .read_all_records()
                .expect("read_all_records should succeed");
            assert!(
                !records
                    .iter()
                    .any(|r| matches!(r, GraphRecord::Edge { id, .. } if id == &edge_id)),
                "edge must be suppressed while its id is actively tombstoned"
            );
        }

        // Phase 3: unresolved/B → resolved-A — re-emit IDENTICAL E_A bytes.
        {
            let mut sink =
                EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
            let reemitted = GraphRecord::edge(
                EdgeLabel::MergedAs,
                task_id,
                commit_id,
                Some("1.0".to_owned()),
                "PR #7 merged as commit sha-a".to_owned(),
            );
            assert_eq!(
                reemitted.id(),
                edge_id,
                "re-emit must reconstruct the same id"
            );
            sink.write_record(&reemitted)
                .expect("identical edge re-emit should write");
            let records = sink
                .read_all_records()
                .expect("read_all_records should succeed");
            assert!(
                records
                    .iter()
                    .any(|r| matches!(r, GraphRecord::Edge { id, .. } if id == &edge_id)),
                "byte-identical re-emit must revive the tombstoned merge edge in the current view"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn external_identity_node_and_edges_round_trip_through_embedded_store() {
        // Issue #335: an ExternalIdentity node (login in `author`, system in
        // `identity_system`) plus its REVIEWED_BY / REQUESTED_REVIEW_FROM edges
        // survive an embedded write + read-back byte-for-byte.
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("external-identity-store");

        let identity_id = crate::github::records::external_identity_id("github", "octocat");
        let mut identity = GraphRecord::node(
            identity_id.clone(),
            NodeKind::ExternalIdentity,
            None,
            None,
            None,
            "github identity octocat".to_owned(),
        );
        if let GraphRecord::Node {
            schema_version,
            domain,
            author,
            identity_system,
            ..
        } = &mut identity
        {
            *schema_version = crate::ir::PROJECT_SCHEMA_VERSION;
            *domain = Some("project".into());
            *author = Some("octocat".into());
            *identity_system = Some("github".into());
        }

        let review_id = stable_id(&["node", "review", "pr_review:3:100"]);
        let task_id = stable_id(&["node", "task", "pr:3"]);
        let review_node = GraphRecord::node(
            review_id.clone(),
            NodeKind::Review,
            None,
            None,
            None,
            "review".to_owned(),
        );
        let task_node = GraphRecord::node(
            task_id.clone(),
            NodeKind::Task,
            None,
            None,
            None,
            "task".to_owned(),
        );
        let reviewed = GraphRecord::project_edge(
            EdgeLabel::ReviewedBy,
            review_id,
            identity_id.clone(),
            None,
            "review by octocat".to_owned(),
        );
        let requested = GraphRecord::project_edge(
            EdgeLabel::RequestedReviewFrom,
            task_id,
            identity_id.clone(),
            None,
            "requested review from octocat".to_owned(),
        );
        let reviewed_id = reviewed.id().to_owned();
        let requested_id = requested.id().to_owned();

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("store should open");
        sink.write_record(&identity).expect("identity should write");
        sink.write_record(&review_node)
            .expect("review node should write");
        sink.write_record(&task_node)
            .expect("task node should write");
        sink.write_record(&reviewed)
            .expect("REVIEWED_BY should write");
        sink.write_record(&requested)
            .expect("REQUESTED_REVIEW_FROM should write");

        let records = sink.read_all_records().expect("read_all_records");
        let read_identity = records
            .iter()
            .find(|r| r.id() == identity_id)
            .expect("identity read back");
        let GraphRecord::Node {
            kind,
            author,
            identity_system,
            ..
        } = read_identity
        else {
            panic!("expected node");
        };
        assert_eq!(*kind, NodeKind::ExternalIdentity);
        assert_eq!(author.as_deref(), Some("octocat"), "login round-trips");
        assert_eq!(
            identity_system.as_deref(),
            Some("github"),
            "system round-trips"
        );
        assert!(
            records
                .iter()
                .any(|r| matches!(r, GraphRecord::Edge { id, label: EdgeLabel::ReviewedBy, .. } if id == &reviewed_id)),
            "REVIEWED_BY edge round-trips (no unknown-embedded-edge-label error)"
        );
        assert!(
            records
                .iter()
                .any(|r| matches!(r, GraphRecord::Edge { id, label: EdgeLabel::RequestedReviewFrom, .. } if id == &requested_id)),
            "REQUESTED_REVIEW_FROM edge round-trips"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn review_state_transition_node_and_edge_round_trip_through_embedded_store() {
        // Issue #336: a ReviewStateTransition node (transition_kind, actor login
        // in `author`, timeline:<id> in system_native_id, redacted message in
        // body_handle) plus its TRANSITIONS_REVIEW edge survive an embedded write
        // + read-back byte-for-byte, and inspect counts it under
        // (project, ReviewStateTransition, 1).
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("review-state-transition-store");

        let trans_id = crate::github::records::review_state_transition_id("o/r", 7, 5001);
        let review_id = crate::github::records::dismissed_review_record_id("o/r", 7, 301);
        let mut trans = GraphRecord::node(
            trans_id.clone(),
            NodeKind::ReviewStateTransition,
            None,
            None,
            None,
            "review_dismissed on PR #7".to_owned(),
        );
        if let GraphRecord::Node {
            schema_version,
            domain,
            author,
            transition_kind,
            system_native_id,
            ..
        } = &mut trans
        {
            *schema_version = crate::ir::PROJECT_SCHEMA_VERSION;
            *domain = Some("project".into());
            *author = Some("maintainer".into());
            *transition_kind = Some("review_dismissed".into());
            *system_native_id = Some("timeline:5001".into());
        }
        let mut review_node = GraphRecord::node(
            review_id.clone(),
            NodeKind::Review,
            None,
            None,
            None,
            "review".to_owned(),
        );
        if let GraphRecord::Node {
            schema_version,
            domain,
            ..
        } = &mut review_node
        {
            *schema_version = crate::ir::PROJECT_SCHEMA_VERSION;
            *domain = Some("project".into());
        }
        let edge = GraphRecord::project_edge(
            EdgeLabel::TransitionsReview,
            trans_id.clone(),
            review_id,
            None,
            "review 301 dismissed".to_owned(),
        );
        let edge_id = edge.id().to_owned();

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("store should open");
        sink.write_record(&trans).expect("transition should write");
        sink.write_record(&review_node)
            .expect("review node should write");
        sink.write_record(&edge)
            .expect("TRANSITIONS_REVIEW should write");

        let records = sink.read_all_records().expect("read_all_records");
        let read = records
            .iter()
            .find(|r| r.id() == trans_id)
            .expect("transition read back");
        let GraphRecord::Node {
            kind,
            author,
            transition_kind,
            system_native_id,
            ..
        } = read
        else {
            panic!("expected node");
        };
        assert_eq!(*kind, NodeKind::ReviewStateTransition);
        assert_eq!(author.as_deref(), Some("maintainer"), "actor round-trips");
        assert_eq!(
            transition_kind.as_deref(),
            Some("review_dismissed"),
            "transition_kind round-trips"
        );
        assert_eq!(system_native_id.as_deref(), Some("timeline:5001"));
        assert!(
            records
                .iter()
                .any(|r| matches!(r, GraphRecord::Edge { id, label: EdgeLabel::TransitionsReview, .. } if id == &edge_id)),
            "TRANSITIONS_REVIEW edge round-trips"
        );
        // The read-back record classifies as a known (project, ReviewStateTransition,
        // 1) tuple — the exact tuple `eg inspect --data-dir` groups it under (AC6;
        // the CLI-level inspect assertion lives in the import behaviour suite).
        assert!(
            crate::schema_version::validate_record_version(read).is_ok(),
            "the transition is a known project schema-version tuple"
        );
    }

    #[test]
    fn read_all_records_revives_reviews_commit_edge_after_tombstone() {
        // Issue #334 (contract #6): the generic revive-after-tombstone fix
        // (#333, round-7) must also cover the new REVIEWS_COMMIT project edge — a
        // re-resolution that cycles resolved-A → superseded → resolved-A re-emits
        // the SAME edge bytes/id and must revive the tombstoned anchor in the
        // current read view, not stay suppressed.
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("reviews-commit-revive-store");
        let review_id = stable_id(&["node", "review", "pr_review:3:100"]);
        let commit_id = stable_id(&["node", "commit", "sha-a"]);
        // REVIEWS_COMMIT project edge to commit A. `project_edge` mints the
        // `project:v1:` id; identical bytes are reconstructed below.
        let edge = GraphRecord::project_edge(
            EdgeLabel::ReviewsCommit,
            review_id.clone(),
            commit_id.clone(),
            None,
            "review anchored to commit sha-a".to_owned(),
        );
        let edge_id = edge.id().to_owned();
        let tombstone_id = stable_id(&["tombstone", &edge_id]);

        // Phase 1: resolved-A — endpoints + live edge.
        {
            let mut sink =
                EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
            sink.write_record(&file_record(&review_id, "review"))
                .expect("review node should write");
            sink.write_record(&current_symbol_record(&commit_id, "commit", 10))
                .expect("commit node should write");
            sink.write_record(&edge).expect("edge should write");
        }

        // Phase 2: superseded — tombstone the edge; it must now be suppressed.
        {
            let mut sink =
                EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
            sink.write_record(&GraphRecord::Tombstone {
                id: tombstone_id,
                schema_version: crate::ir::PROJECT_SCHEMA_VERSION,
                deleted_id: edge_id.clone(),
                summary: "review anchor superseded".to_owned(),
                producer: None,
            })
            .expect("tombstone should write");
            let records = sink
                .read_all_records()
                .expect("read_all_records should succeed");
            assert!(
                !records
                    .iter()
                    .any(|r| matches!(r, GraphRecord::Edge { id, .. } if id == &edge_id)),
                "edge must be suppressed while its id is actively tombstoned"
            );
        }

        // Phase 3: re-emit IDENTICAL edge bytes — must revive.
        {
            let mut sink =
                EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
            let reemitted = GraphRecord::project_edge(
                EdgeLabel::ReviewsCommit,
                review_id,
                commit_id,
                None,
                "review anchored to commit sha-a".to_owned(),
            );
            assert_eq!(reemitted.id(), edge_id, "re-emit must reconstruct the id");
            sink.write_record(&reemitted)
                .expect("identical edge re-emit should write");
            let records = sink
                .read_all_records()
                .expect("read_all_records should succeed");
            assert!(
                records
                    .iter()
                    .any(|r| matches!(r, GraphRecord::Edge { id, .. } if id == &edge_id)),
                "byte-identical re-emit must revive the tombstoned anchor edge in the current view"
            );
        }
    }

    #[test]
    fn read_all_records_tombstoned_edge_not_in_output() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("tombstoned-edge-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "edge_target"]);
        let edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "file defines symbol".to_owned(),
        );
        let edge_id = edge.id().to_owned();
        let tombstone_id = stable_id(&["tombstone", &edge_id]);

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&file_record(&file_id, "file"))
            .expect("file should write");
        sink.write_record(&current_symbol_record(&symbol_id, "symbol", 10))
            .expect("symbol should write");
        sink.write_record(&edge).expect("edge should write");
        sink.write_record(&GraphRecord::Tombstone {
            id: tombstone_id,
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: edge_id.clone(),
            summary: "edge deleted".to_owned(),
            producer: None,
        })
        .expect("tombstone should write");

        let records = sink
            .read_all_records()
            .expect("read_all_records should succeed");

        let has_edge = records
            .iter()
            .any(|r| matches!(r, GraphRecord::Edge { id, .. } if id == &edge_id));
        assert!(
            !has_edge,
            "tombstoned edge must not appear in read_all_records"
        );
    }

    #[test]
    fn read_all_records_returns_latest_edge_after_resolution_only_reingest() {
        // Issue #152 / PR #290 review: a store created before the `resolution`
        // field existed holds an unlabeled CALLS edge. Re-ingesting the same
        // edge with `resolution` set appends a second physical edge with the
        // same codegraph_id (higher egregore_seq). The read path must return
        // the latest duplicate, not the stale unlabeled one.
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("resolution-upgrade-store");
        let source_symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "caller"]);
        let target_symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "callee"]);
        let unlabeled_edge = GraphRecord::edge(
            EdgeLabel::Calls,
            source_symbol_id.clone(),
            target_symbol_id.clone(),
            Some("1.0".to_owned()),
            "caller calls callee".to_owned(),
        );
        let edge_id = unlabeled_edge.id().to_owned();
        let labeled_edge = unlabeled_edge
            .clone()
            .with_resolution(crate::ir::CallResolution::Resolved);

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&current_symbol_record(
            &source_symbol_id,
            "caller symbol",
            10,
        ))
        .expect("caller should write");
        sink.write_record(&current_symbol_record(
            &target_symbol_id,
            "callee symbol",
            10,
        ))
        .expect("callee should write");
        // Legacy store state: the CALLS edge exists without a resolution property.
        sink.write_record(&unlabeled_edge)
            .expect("unlabeled edge should write");
        // Resolution-only upgrade: expected_record_state reports Mismatched, so a
        // second physical edge is appended for the same codegraph_id.
        sink.write_record(&labeled_edge)
            .expect("labeled edge should write");
        assert_eq!(
            sink.edge_observation_count_for_test(&edge_id),
            2,
            "resolution-only re-ingest must append a second physical edge"
        );

        let assert_latest_edge_wins = |sink: &EmbeddedAletheiaSink| {
            let records = sink
                .read_all_records()
                .expect("read_all_records should succeed");
            let resolution = records
                .iter()
                .find_map(|r| match r {
                    GraphRecord::Edge { id, resolution, .. } if id == &edge_id => Some(*resolution),
                    _ => None,
                })
                .expect("edge must appear in read_all_records");
            assert_eq!(
                resolution,
                Some(crate::ir::CallResolution::Resolved),
                "read_all_records must return the latest edge write (highest egregore_seq), \
                 not the stale unlabeled duplicate"
            );
        };
        assert_latest_edge_wins(&sink);

        // Reopen: latest-duplicate selection must survive an index rebuild from
        // persisted properties.
        drop(sink);
        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
        assert_latest_edge_wins(&sink);
    }

    #[test]
    fn edge_call_site_spans_round_trip_through_embedded_store() {
        // Issue #462: the retained per-call-site spans on a resolved CALLS
        // edge must survive the embedded store's property encoding, so a
        // re-ingest and a read-back both preserve them.
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("call-site-spans-store");
        let source_symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "caller"]);
        let target_symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "callee"]);
        let spans = vec![
            SourceSpan {
                start_byte: 10,
                end_byte: 16,
                start_line: 2,
                end_line: 2,
                start_column: None,
                end_column: None,
            },
            SourceSpan {
                start_byte: 40,
                end_byte: 46,
                start_line: 5,
                end_line: 5,
                start_column: None,
                end_column: None,
            },
        ];
        let edge = GraphRecord::edge(
            EdgeLabel::Calls,
            source_symbol_id.clone(),
            target_symbol_id.clone(),
            Some("1.0".to_owned()),
            "caller calls callee".to_owned(),
        )
        .with_resolution(crate::ir::CallResolution::Resolved)
        .with_call_site_spans(spans.clone());
        let edge_id = edge.id().to_owned();

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&current_symbol_record(
            &source_symbol_id,
            "caller symbol",
            10,
        ))
        .expect("caller should write");
        sink.write_record(&current_symbol_record(
            &target_symbol_id,
            "callee symbol",
            10,
        ))
        .expect("callee should write");
        sink.write_record(&edge).expect("edge should write");

        let assert_spans_round_tripped = |sink: &EmbeddedAletheiaSink| {
            let round_tripped = sink
                .read_all_records()
                .expect("read_all_records should succeed")
                .into_iter()
                .find(|record| record.id() == edge_id)
                .expect("edge must appear in read_all_records");
            assert_eq!(
                round_tripped.call_site_spans(),
                Some(spans.as_slice()),
                "call-site spans must survive the embedded round-trip"
            );
        };
        assert_spans_round_tripped(&sink);

        // Reopen: the spans must survive a rebuild from persisted properties.
        drop(sink);
        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
        assert_spans_round_tripped(&sink);
    }

    fn temporal_observed(
        git_commit: &str,
        valid_time: &str,
        observed_at: &str,
    ) -> TemporalMetadata {
        TemporalMetadata {
            git_commit: git_commit.to_owned(),
            git_parent_commits: Vec::new(),
            valid_time: valid_time.to_owned(),
            author_time: Some(valid_time.to_owned()),
            observed_at: observed_at.to_owned(),
            valid_time_source: None,
        }
    }

    #[cfg(feature = "embeddings")]
    fn node_id_for_temporal_properties(
        sink: &EmbeddedAletheiaSink,
        record_id: &str,
        valid_time: &str,
        observed_at: &str,
    ) -> ::aletheiadb::NodeId {
        for node_id in sink.db.get_all_node_ids() {
            let node = sink.db.get_node(node_id).expect("node should be readable");
            if node
                .get_property("codegraph_id")
                .and_then(::aletheiadb::PropertyValue::as_str)
                == Some(record_id)
                && node
                    .get_property("valid_time")
                    .and_then(::aletheiadb::PropertyValue::as_str)
                    == Some(valid_time)
                && node
                    .get_property("observed_at")
                    .and_then(::aletheiadb::PropertyValue::as_str)
                    == Some(observed_at)
            {
                return node_id;
            }
        }
        panic!(
            "node {record_id} with valid_time {valid_time} observed_at {observed_at} should exist"
        );
    }

    /// Egregore sets no string cap: a store takes as many strings as the
    /// engine's 32-bit ID space has. A store that reached a cap stopped saving
    /// its indexes.
    #[test]
    fn opening_a_store_sets_no_string_cap() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("uncapped-store");
        let _sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        assert_eq!(
            ::aletheiadb::core::interning::GLOBAL_INTERNER.max_capacity(),
            usize::try_from(u32::MAX).expect("the ID space fits in usize"),
        );
    }

    /// A pre-v13 WAL-tail refusal (new in `AletheiaDB` 0.2.0) must be re-framed in
    /// Egregore terms: name the data dir, say nothing was modified, and give the
    /// drain-on-the-old-build remedy — while preserving the upstream detail.
    #[test]
    fn classify_open_error_explains_pre_v13_wal_tail_refusal() {
        let upstream = "pre-v13 (0.1.x) WAL tail cannot be replayed safely: 3 unreplayed entries";
        let message = classify_open_error(Path::new("/srv/.egregore"), upstream);

        assert!(message.contains("/srv/.egregore"), "must name the data dir");
        assert!(
            message.contains("nothing was modified"),
            "must state the failed open changed nothing"
        );
        assert!(
            message.contains("Remedy:"),
            "must carry an actionable remedy"
        );
        assert!(
            message.contains(upstream),
            "must preserve the upstream detail verbatim"
        );
    }

    /// Every other open failure passes through untouched — the classifier must
    /// not editorialise errors it does not understand.
    #[test]
    fn classify_open_error_passes_through_unrelated_failures() {
        let upstream = "I/O error: permission denied";
        assert_eq!(
            classify_open_error(Path::new("/srv/.egregore"), upstream),
            upstream
        );
    }

    /// The #486 inventory is derived from `NodeKind::ALL` on the ASSUMPTION
    /// that the adapter writes one store-side label per kind, named exactly
    /// `kind.as_str()`. `node_label` is a private `const fn` with one combined
    /// arm today, but a future variant given its own arm returning a different
    /// literal would silently desync the inventory from what is actually
    /// written — the report would then misfile a real label as a foreign
    /// writer's, and `--declare` would leave it unconstrained. This pins the
    /// assumption at the write site.
    #[test]
    fn node_label_is_exactly_the_kind_string_for_every_kind() {
        for kind in NodeKind::ALL {
            assert_eq!(
                node_label(kind),
                kind.as_str(),
                "node_label({kind:?}) must equal its kind string, or the #486 \
                 label inventory no longer describes what the adapter writes"
            );
        }
    }

    /// The read side must mirror the write side for EVERY kind: a kind the
    /// adapter can write but `parse_node_kind` cannot read back makes every
    /// ingest of a graph containing one fail read-back verification
    /// ("unknown embedded node kind …"). `LintSuppression` (issue #227)
    /// shipped exactly that gap — written (label + `lint_suppression_json`)
    /// but missing from `parse_node_kind`. This pins the full round-trip so
    /// the next added kind cannot desync the two matches silently.
    #[test]
    fn parse_node_kind_round_trips_every_kind() {
        for kind in NodeKind::ALL {
            assert_eq!(
                parse_node_kind("round-trip-test", kind.as_str()).ok(),
                Some(kind),
                "parse_node_kind must read back the kind string node_label \
                 writes for {kind:?}"
            );
        }
    }

    /// The tombstone label the adapter writes must be the same constant the
    /// inventory publishes, or tombstones fall outside the declared surface.
    #[test]
    fn tombstone_label_matches_the_inventory_constant() {
        assert_eq!(crate::schema_constraints::TOMBSTONE_LABEL, "Tombstone");
        assert!(
            !NodeKind::ALL
                .iter()
                .any(|kind| kind.as_str() == crate::schema_constraints::TOMBSTONE_LABEL)
        );
    }

    /// Egregore's own sample bound must stay at or below upstream's, or
    /// `sample_complete` would claim completeness it cannot establish.
    #[test]
    fn egregore_sample_cap_does_not_exceed_the_engine_bound() {
        const _: () = assert!(
            crate::schema_constraints::MAX_SAMPLE_RECORD_IDS
                <= crate::schema_constraints::ENGINE_SAMPLE_BOUND,
            "egregore's render cap must not exceed the engine's sample bound"
        );
        assert_eq!(
            crate::schema_constraints::ENGINE_SAMPLE_BOUND,
            ::aletheiadb::core::constraint::MAX_CONFORMANCE_SAMPLE_IDS,
            "the mirrored engine sample bound drifted from upstream, which would \
             silently break the sample_complete determinism rule"
        );
    }

    #[test]
    fn inspect_all_records_tolerates_future_node_kind() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("future-kind-store");
        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        // A future KIND must arrive with a future SCHEMA VERSION to be tolerated;
        // an unknown kind at a *known* version is store damage (a hard error, see
        // `inspect_all_records_fails_on_corrupt_record_of_known_version`).
        let future = crate::ir::SCHEMA_VERSION + 1;
        let record_id = format!("codegraph:v{future}:future-kind-repo");
        let properties = ::aletheiadb::PropertyMapBuilder::new()
            .insert("codegraph_id", record_id.as_str())
            .insert("record_type", "node")
            .insert("kind", "NewFutureKind")
            .insert("schema_version", i64::from(future))
            .insert("domain", "codegraph")
            .build();

        sink.db
            .create_node("Repository", properties)
            .expect("should create raw node");

        let report = sink
            .inspect_all_records()
            .expect("inspect_all_records should succeed");
        assert_eq!(report.records.len(), 0);
        assert_eq!(report.unknown_schema_versions.len(), 1);
        let unknown = &report.unknown_schema_versions[0];
        assert_eq!(unknown.version.domain, "codegraph");
        assert_eq!(unknown.version.kind, "NewFutureKind");
        assert_eq!(unknown.version.version, future);
    }

    #[test]
    fn inspect_all_records_fails_on_corrupt_record_of_known_version() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("corrupt-node-store");
        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        let record_id = "codegraph:v4:corrupt-node";
        let properties = ::aletheiadb::PropertyMapBuilder::new()
            .insert("codegraph_id", record_id)
            .insert("record_type", "node")
            // missing "kind", but has known schema_version
            .insert("schema_version", i64::from(crate::ir::SCHEMA_VERSION))
            .insert("domain", "codegraph")
            .build();

        sink.db
            .create_node("Repository", properties)
            .expect("should create raw node");

        let res = sink.inspect_all_records();
        assert!(
            res.is_err(),
            "Expected inspect_all_records to fail on corrupt record of known version, got {res:?}"
        );
    }

    /// Issue #231 (round 6): the current serving view must collapse physical
    /// versions to the latest write per stable ID. A re-ingested record
    /// leaves its superseded prior version in the store; the physical
    /// inventory (`inspect_all_records`) keeps reporting both, but the
    /// current view must serialize exactly one — the latest.
    #[test]
    fn inspect_current_records_collapses_superseded_versions() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("superseded-current-view-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "superseded"]);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&current_symbol_record(&symbol_id, "original version", 10))
            .expect("original symbol should write");
        sink.write_record(&current_symbol_record(&symbol_id, "updated version", 42))
            .expect("updated symbol should write");

        // Physical inventory keeps every version (embedded `eg inspect --data-dir`).
        let all = sink
            .inspect_all_records()
            .expect("inspect_all_records should succeed");
        assert_eq!(
            all.records
                .iter()
                .filter(|record| record.id() == symbol_id)
                .count(),
            2,
            "physical inventory must keep both versions: {all:?}"
        );

        // The current serving view collapses to the latest write.
        let current = sink
            .inspect_current_records()
            .expect("inspect_current_records should succeed");
        let versions: Vec<_> = current
            .records
            .iter()
            .filter(|record| record.id() == symbol_id)
            .collect();
        assert_eq!(
            versions.len(),
            1,
            "current view must serialize exactly one version per stable ID: {current:?}"
        );
        assert!(
            matches!(
                versions[0],
                GraphRecord::Node { span: Some(span), .. } if span.end_byte == 42
            ),
            "current view must serialize the latest version, got {:?}",
            versions[0]
        );
    }

    /// Issue #231 (round 6): after a tombstoned record is revived by a later
    /// re-ingest, the tombstone is stale and no longer suppresses the stable
    /// ID. The current serving view must then emit only the restored version
    /// — never the pre-retraction physical version — and must drop the stale
    /// tombstone (mirroring `read_all_records`, so downstream `deleted_id`
    /// filters cannot re-suppress the revived record).
    #[test]
    fn inspect_current_records_never_serializes_pre_retraction_version_after_revive() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("revive-current-view-store");
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "revived"]);
        let tombstone_id = stable_id(&["tombstone", &symbol_id, "revive-current-view"]);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        sink.write_record(&current_symbol_record(&symbol_id, "retracted version", 10))
            .expect("original symbol should write");
        sink.write_record(&GraphRecord::Tombstone {
            id: tombstone_id.clone(),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: symbol_id.clone(),
            summary: "retracted".to_owned(),
            producer: None,
        })
        .expect("tombstone should write");
        sink.write_record(&current_symbol_record(&symbol_id, "restored version", 42))
            .expect("restored symbol should write");

        let current = sink
            .inspect_current_records()
            .expect("inspect_current_records should succeed");
        let versions: Vec<_> = current
            .records
            .iter()
            .filter(|record| record.id() == symbol_id)
            .collect();
        assert_eq!(
            versions.len(),
            1,
            "revived record must appear exactly once on the current view: {current:?}"
        );
        assert!(
            matches!(
                versions[0],
                GraphRecord::Node { span: Some(span), .. } if span.end_byte == 42
            ),
            "current view must serialize the restored version, never the \
             pre-retraction one, got {:?}",
            versions[0]
        );
        assert!(
            !current
                .records
                .iter()
                .any(|record| record.id() == tombstone_id),
            "stale tombstone must not be re-served on the current view: {current:?}"
        );
    }

    /// The current serving view keeps the physical inventory's tolerance for
    /// unknown `(domain, kind, schema_version)` tuples: they are tallied,
    /// never deserialized and never an error.
    #[test]
    fn inspect_current_records_tolerates_future_node_kind() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("future-kind-current-view-store");
        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");

        let future = crate::ir::SCHEMA_VERSION + 1;
        let record_id = format!("codegraph:v{future}:future-kind-repo");
        let properties = ::aletheiadb::PropertyMapBuilder::new()
            .insert("codegraph_id", record_id.as_str())
            .insert("record_type", "node")
            .insert("kind", "NewFutureKind")
            .insert("schema_version", i64::from(future))
            .insert("domain", "codegraph")
            .build();

        sink.db
            .create_node("Repository", properties)
            .expect("should create raw node");

        let report = sink
            .inspect_current_records()
            .expect("inspect_current_records should succeed");
        assert_eq!(report.records.len(), 0);
        assert_eq!(report.unknown_schema_versions.len(), 1);
        let unknown = &report.unknown_schema_versions[0];
        assert_eq!(unknown.version.domain, "codegraph");
        assert_eq!(unknown.version.kind, "NewFutureKind");
        assert_eq!(unknown.version.version, future);
        // A partial read, which picks every repository, leaves it out too.
        let served = sink
            .reach(Question::Freshness)
            .and_then(|reach| sink.read_reach(&reach))
            .expect("a partial read should succeed");
        assert_eq!(served, Vec::new());
    }

    /// Regression test: re-ingesting the tree batch after a history ingest
    /// must verify cleanly. The history batch re-emits tree edges (DEFINES,
    /// CONTAINS) with temporal metadata under the same stable IDs, so a
    /// store holds two physical versions of one edge ID. On re-ingest the
    /// tree edge's write is correctly skipped as `Matched`, and verification
    /// must re-check that `Matched` condition — not compare the tree record
    /// against `read_back`, which prefers the temporal history version and
    /// used to fail every such re-ingest with "record mismatch" (this broke
    /// `eg init` rebuilds and any `eg ingest` of a changed tree after a
    /// history ingest).
    #[test]
    fn tree_reingest_after_history_ingest_verifies_skipped_edges() {
        use crate::adapters::ingest_records;

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("tree-history-reingest-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);

        let tree_edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "defines edge".to_owned(),
        );
        let history_edge = tree_edge.clone().with_temporal(temporal_observed(
            "deadbeef",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:01Z",
        ));
        assert_eq!(
            tree_edge.id(),
            history_edge.id(),
            "history replay re-emits tree edges under the same stable ID"
        );

        let tree_batch = vec![
            file_record(&file_id, "file"),
            current_symbol_record(&symbol_id, "symbol", 10),
            tree_edge,
        ];
        // The history batch re-emits the same edge with temporal metadata.
        let history_batch = vec![history_edge];

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        let tree_report = ingest_records(&tree_batch, &mut sink);
        assert_eq!(
            tree_report.failed, 0,
            "tree batch should ingest cleanly: {:?}",
            tree_report.failures
        );
        let history_report = ingest_records(&history_batch, &mut sink);
        assert_eq!(
            history_report.failed, 0,
            "history batch should ingest cleanly: {:?}",
            history_report.failures
        );

        // Re-ingest the unchanged tree batch, as `eg init` does on rebuild:
        // the edge write is skipped as Matched and verification must pass.
        // Drop the first sink to release the exclusive write lease.
        drop(sink);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
        let reingest_report = ingest_records(&tree_batch, &mut sink);
        assert_eq!(
            reingest_report.failed, 0,
            "tree re-ingest after history ingest should verify cleanly: {:?}",
            reingest_report.failures
        );
        assert_eq!(reingest_report.succeeded, tree_batch.len());
    }

    /// Regression test: the daemon keeps ONE sink open across batches, so
    /// the handle of a record written by an earlier batch survives into a
    /// later one. A later re-ingest whose write is skipped as Matched
    /// against ANOTHER physical version of the same ID must still verify.
    /// Comparing against the stale handle failed every history re-ingest
    /// through the daemon with "record mismatch" (the `eg serve` code feed
    /// found it).
    #[test]
    fn long_lived_sink_reingest_verifies_against_any_matching_version() {
        use crate::adapters::ingest_records;

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("long-lived-sink-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let tree_edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "defines edge".to_owned(),
        );
        let history_edge = tree_edge.clone().with_temporal(temporal_observed(
            "deadbeef",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:01Z",
        ));
        let tree_batch = vec![
            file_record(&file_id, "file"),
            current_symbol_record(&symbol_id, "symbol", 10),
            tree_edge,
        ];

        // One sink for every batch, as the daemon holds it.
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        for (name, batch) in [
            ("tree", tree_batch.clone()),
            ("history", vec![history_edge]),
            ("tree again", tree_batch),
        ] {
            let report = ingest_records(&batch, &mut sink);
            assert_eq!(report.failed, 0, "{name} batch: {:?}", report.failures);
        }
    }

    /// Issue #550: an inline evidence link with no `as_of_commit` to a
    /// target the store holds at two commits gets its edge, routed to the
    /// current observation, instead of failing after the citer is written.
    #[test]
    fn inline_link_to_multi_commit_target_routes_to_current_observation() {
        use crate::ir::{AGENT_MEMORY_SCHEMA_VERSION, EvidenceLink};

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("store");
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        let symbol = |commit: &str, time: &str| {
            GraphRecord::node(
                "codegraph:v1:sym".to_owned(),
                NodeKind::Symbol,
                Some("lib.rs".to_owned()),
                None,
                Some("sym".to_owned()),
                format!("sym at {commit}"),
            )
            .with_temporal(TemporalMetadata {
                git_commit: commit.to_owned(),
                git_parent_commits: Vec::new(),
                valid_time: time.to_owned(),
                observed_at: time.to_owned(),
                author_time: None,
                valid_time_source: None,
            })
        };
        let history = vec![
            symbol("c1", "2026-01-01T00:00:00Z"),
            symbol("c2", "2026-02-01T00:00:00Z"),
        ];
        let report = crate::adapters::ingest_records(&history, &mut sink);
        assert!(report.is_success(), "{:?}", report.failures);

        let mut obs = GraphRecord::node(
            "agent_memory:v1:obs".to_owned(),
            NodeKind::Observation,
            None,
            None,
            None,
            "observation".to_owned(),
        );
        if let GraphRecord::Node {
            evidence_links,
            schema_version,
            ..
        } = &mut obs
        {
            *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
            *evidence_links = Some(vec![EvidenceLink {
                target_record_id: Some("codegraph:v1:sym".to_owned()),
                target_domain: "codegraph".to_owned(),
                relation: "OBSERVES".to_owned(),
                confidence: "0.9".to_owned(),
                as_of_commit: None,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            }]);
        }
        let report = crate::adapters::ingest_records(std::slice::from_ref(&obs), &mut sink);
        assert!(report.is_success(), "{:?}", report.failures);
        assert_eq!(report.attempted, 2);
        let edge = sink
            .read_all_records()
            .expect("store should read")
            .into_iter()
            .find(|record| {
                matches!(
                    record,
                    GraphRecord::Edge {
                        label: EdgeLabel::Observes,
                        ..
                    }
                )
            })
            .expect("the OBSERVES edge must be stored");
        let GraphRecord::Edge { temporal, .. } = edge else {
            unreachable!("filtered to edges");
        };
        assert_eq!(
            temporal.map(|t| t.git_commit.clone()).as_deref(),
            Some("c2")
        );
    }

    /// An `OBSERVES` link to `codegraph:v1:sym`, optionally pinned.
    fn observes_sym_link(as_of: Option<&str>) -> crate::ir::EvidenceLink {
        crate::ir::EvidenceLink {
            target_record_id: Some("codegraph:v1:sym".to_owned()),
            target_domain: "codegraph".to_owned(),
            relation: "OBSERVES".to_owned(),
            confidence: "0.9".to_owned(),
            as_of_commit: as_of.map(str::to_owned),
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        }
    }

    /// The agent-memory observation `agent_memory:v1:obs` carrying `links`.
    fn observation_with_links(links: Vec<crate::ir::EvidenceLink>) -> GraphRecord {
        let mut obs = GraphRecord::node(
            "agent_memory:v1:obs".to_owned(),
            NodeKind::Observation,
            None,
            None,
            None,
            "observation".to_owned(),
        );
        if let GraphRecord::Node {
            evidence_links,
            schema_version,
            ..
        } = &mut obs
        {
            *schema_version = crate::ir::AGENT_MEMORY_SCHEMA_VERSION;
            *evidence_links = Some(links);
        }
        obs
    }

    /// A store at `dir` that holds `codegraph:v1:sym` at commits c1 and c2.
    fn seeded_store(dir: &Path) -> EmbeddedAletheiaSink {
        let symbol = |commit: &str, time: &str| {
            GraphRecord::node(
                "codegraph:v1:sym".to_owned(),
                NodeKind::Symbol,
                Some("lib.rs".to_owned()),
                None,
                Some("sym".to_owned()),
                format!("sym at {commit}"),
            )
            .with_temporal(temporal_observed(commit, time, time))
        };
        let mut sink = EmbeddedAletheiaSink::open(dir).expect("embedded store should open");
        let history = [
            symbol("c1", "2026-01-01T00:00:00Z"),
            symbol("c2", "2026-02-01T00:00:00Z"),
        ];
        let report = crate::adapters::ingest_records(&history, &mut sink);
        assert!(report.is_success(), "{:?}", report.failures);
        sink
    }

    /// Issue #580: a citer with one unpinned link and one link pinned to the
    /// target's current commit (c2) stores one edge routed to c2, as the
    /// daemon does; pinned to c1 instead, the links disagree and the citer
    /// is refused under `reject-batch`.
    #[test]
    fn unpinned_and_current_pinned_links_agree_on_multi_commit_target() {
        use crate::adapters::{DanglingCitationPolicy, evidence_edges, ingest_records_with_policy};

        let link = observes_sym_link;
        let observation = observation_with_links;
        let observes_commits = |sink: &EmbeddedAletheiaSink| -> Vec<Option<String>> {
            sink.read_all_records()
                .expect("store should read")
                .into_iter()
                .filter_map(|record| match record {
                    GraphRecord::Edge {
                        label: EdgeLabel::Observes,
                        temporal,
                        ..
                    } => Some(temporal.map(|t| t.git_commit.clone())),
                    _ => None,
                })
                .collect()
        };

        let temp = tempfile::tempdir().expect("temp dir should be created");
        // Either link order: unpinned + pinned-to-current agree.
        for (name, links) in [
            ("unpinned first", vec![link(None), link(Some("c2"))]),
            ("pinned first", vec![link(Some("c2")), link(None)]),
        ] {
            let mut sink = seeded_store(&temp.path().join(name));
            let obs = observation(links);
            let report = ingest_records_with_policy(
                std::slice::from_ref(&obs),
                &mut sink,
                DanglingCitationPolicy::RejectBatch,
            );
            assert!(report.is_success(), "{name}: {:?}", report.failures);
            assert_eq!(report.attempted, 2, "{name}");
            assert_eq!(
                observes_commits(&sink),
                vec![Some("c2".to_owned())],
                "{name}: one edge, routed to the current observation"
            );
        }

        // Pinned to the older commit: still a conflict.
        let mut sink = seeded_store(&temp.path().join("historical"));
        let obs = observation(vec![link(None), link(Some("c1"))]);
        let report = ingest_records_with_policy(
            std::slice::from_ref(&obs),
            &mut sink,
            DanglingCitationPolicy::RejectBatch,
        );
        assert_eq!(report.failed, 1, "{:?}", report.failures);
        assert!(
            report.failures[0]
                .message
                .contains(evidence_edges::CONFLICTING_EVIDENCE_LINKS_CODE),
            "{:?}",
            report.failures
        );
        assert!(sink.read_back("agent_memory:v1:obs").unwrap().is_none());
        assert!(observes_commits(&sink).is_empty());
    }

    /// Issue #766: an edge of another domain that names no commit (a backtrace
    /// frame, a review comment, an `eg link-evidence` link) names a code
    /// record, not one of its versions. A store that holds the target at
    /// several commits links it to the newest one and stamps no commit on the
    /// edge. A code edge with no commit claims a version, so it still fails.
    #[test]
    fn an_edge_of_another_domain_without_a_commit_links_to_the_newest_version() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let source = |id: &str, kind: NodeKind, version: u32| {
            let mut node =
                GraphRecord::node(id.to_owned(), kind, None, None, None, "source".to_owned());
            if let GraphRecord::Node { schema_version, .. } = &mut node {
                *schema_version = version;
            }
            node
        };
        let edge = |id: &str, label: EdgeLabel, from: &str, version: u32| {
            let mut edge = GraphRecord::edge(
                label,
                from.to_owned(),
                "codegraph:v1:sym".to_owned(),
                None,
                "names sym".to_owned(),
            );
            if let GraphRecord::Edge {
                id: edge_id,
                schema_version,
                ..
            } = &mut edge
            {
                id.clone_into(edge_id);
                *schema_version = version;
            }
            edge
        };
        for (domain, kind, label, version) in [
            (
                "log:v3",
                NodeKind::ErrorSignature,
                EdgeLabel::FrameResolvesTo,
                crate::ir::LOG_SCHEMA_VERSION,
            ),
            (
                "project:v1",
                NodeKind::Review,
                EdgeLabel::TouchesFile,
                crate::ir::PROJECT_SCHEMA_VERSION,
            ),
            (
                "agent_memory:v1",
                NodeKind::Observation,
                EdgeLabel::Observes,
                crate::ir::AGENT_MEMORY_SCHEMA_VERSION,
            ),
        ] {
            let mut sink = seeded_store(&temp.path().join(domain.replace(':', "-")));
            let from = format!("{domain}:source");
            let batch = [
                source(&from, kind, version),
                edge(&format!("{domain}:edge"), label, &from, version),
            ];
            let report = crate::adapters::ingest_records(&batch, &mut sink);
            assert!(report.is_success(), "{domain}: {:?}", report.failures);

            let stored = sink
                .edge_ids_by_record
                .get(batch[1].id())
                .unwrap_or_default()
                .to_vec();
            assert_eq!(stored.len(), 1, "{domain}");
            assert_eq!(
                sink.db.get_edge_target(stored[0]).ok(),
                sink.node_lookup.node_for_commit("codegraph:v1:sym", "c2"),
                "{domain}: linked to the newest version"
            );
            let read = sink.read_back(batch[1].id()).expect("edge should read");
            assert!(
                matches!(read, Some(GraphRecord::Edge { temporal: None, .. })),
                "{domain}: {read:?}"
            );

            let again = crate::adapters::ingest_records(&batch, &mut sink);
            assert_eq!((again.failed, again.unchanged), (0, 2), "{domain}");
        }

        let mut sink = seeded_store(&temp.path().join("code"));
        let batch = [
            source(
                "codegraph:v1:source",
                NodeKind::File,
                crate::ir::SCHEMA_VERSION,
            ),
            edge(
                "codegraph:v1:edge",
                EdgeLabel::Defines,
                "codegraph:v1:source",
                crate::ir::SCHEMA_VERSION,
            ),
        ];
        let report = crate::adapters::ingest_records(&batch, &mut sink);
        assert_eq!(report.failed, 1, "{:?}", report.failures);
        assert!(
            report.failures[0]
                .message
                .contains("no matching edge commit")
        );
    }

    /// Reference verdict for edge classification: rebuild EVERY stored
    /// version of the ID and accept any equal one. The commit prefilter in
    /// `compare_edge_record` / `classify_edge_with_index` must agree with it
    /// on every probe.
    fn full_reconstruction_verdict(
        sink: &EmbeddedAletheiaSink,
        record: &GraphRecord,
    ) -> ExpectedRecordState {
        let candidates = sink
            .edge_ids_by_record
            .get(record.id())
            .unwrap_or_default()
            .to_vec();
        if candidates.is_empty() {
            return ExpectedRecordState::Missing;
        }
        let expected = record.convergence_form();
        if candidates.into_iter().any(|edge_id| {
            sink.read_edge_record(record.id(), edge_id)
                .expect("stored edge version reads back")
                .convergence_form()
                == expected
        }) {
            ExpectedRecordState::Matched
        } else {
            ExpectedRecordState::Mismatched
        }
    }

    /// An edge observed at several commits (plus its non-temporal tree
    /// version) is stored as one physical version per observation. Every
    /// classification probe (each stored version, a stored commit with
    /// changed content, an unseen commit, the tree form, changed tree
    /// content, an unstored ID) must get the same verdict from the
    /// per-record and the bulk classifier as from rebuilding every version,
    /// in the writing session and after reopen.
    #[test]
    fn edge_classification_over_commit_versions_matches_full_reconstruction() {
        use crate::adapters::ingest_records;

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("edge-commit-versions-store");
        let file_id = stable_id(&["node", "file", "src/lib.rs"]);
        let symbol_id = stable_id(&["node", "symbol", "src/lib.rs", "stable"]);
        let tree_edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "defines edge".to_owned(),
        );
        let observed = |commit: &str, second: u32| {
            tree_edge.clone().with_temporal(temporal_observed(
                commit,
                &format!("2026-01-01T00:00:{second:02}Z"),
                &format!("2026-01-01T00:01:{second:02}Z"),
            ))
        };
        let stored_versions = vec![
            observed("c0ffee01", 1),
            observed("c0ffee02", 2),
            observed("c0ffee03", 3),
        ];

        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        let mut tree_batch = vec![
            file_record(&file_id, "file"),
            current_symbol_record(&symbol_id, "symbol", 10),
            tree_edge.clone(),
        ];
        let report = ingest_records(&tree_batch, &mut sink);
        assert_eq!(report.failed, 0, "tree batch: {:?}", report.failures);
        for version in &stored_versions {
            let report = ingest_records(std::slice::from_ref(version), &mut sink);
            assert_eq!(report.failed, 0, "history version: {:?}", report.failures);
        }
        assert_eq!(
            stored_edge_versions(&sink, tree_edge.id()),
            4,
            "one physical version per observation plus the tree version"
        );

        let unstored = GraphRecord::edge(
            EdgeLabel::Defines,
            symbol_id,
            file_id,
            None,
            "never stored".to_owned(),
        );
        let mut probes = stored_versions.clone();
        probes.extend(vec![
            tree_edge.clone(),
            with_edge_summary_text(observed("c0ffee02", 2), "changed content"),
            with_edge_summary_text(observed("c0ffee02", 9), "defines edge"),
            observed("c0ffee99", 4),
            with_edge_summary_text(tree_edge.clone(), "changed tree content"),
            unstored,
        ]);
        let expected = [
            ExpectedRecordState::Matched,
            ExpectedRecordState::Matched,
            ExpectedRecordState::Matched,
            ExpectedRecordState::Matched,
            ExpectedRecordState::Mismatched,
            ExpectedRecordState::Mismatched,
            ExpectedRecordState::Mismatched,
            ExpectedRecordState::Mismatched,
            ExpectedRecordState::Missing,
        ];

        let check = |sink: &EmbeddedAletheiaSink| {
            let index = sink.build_edge_index().expect("edge index");
            for (probe, want) in probes.iter().zip(expected) {
                let reference = full_reconstruction_verdict(sink, probe);
                assert_eq!(reference, want, "reference verdict for {probe:?}");
                assert_eq!(
                    sink.compare_edge_record(probe.id(), probe)
                        .expect("compare"),
                    reference,
                    "per-record verdict for {probe:?}"
                );
                assert_eq!(
                    sink.classify_edge_with_index(probe, &index)
                        .expect("classify"),
                    reference,
                    "bulk verdict for {probe:?}"
                );
            }
        };
        check(&sink);
        drop(sink);
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
        check(&sink);

        // Re-ingesting every stored observation writes nothing new.
        tree_batch.extend(stored_versions);
        let report = ingest_records(&tree_batch, &mut sink);
        assert_eq!(report.failed, 0, "re-ingest: {:?}", report.failures);
        assert_eq!(
            stored_edge_versions(&sink, tree_edge.id()),
            4,
            "an unchanged re-ingest adds no edge version"
        );
    }

    fn stored_edge_versions(sink: &EmbeddedAletheiaSink, id: &str) -> usize {
        sink.edge_ids_by_record.get(id).map_or(0, <[_]>::len)
    }

    fn with_edge_summary_text(record: GraphRecord, text: &str) -> GraphRecord {
        match record {
            GraphRecord::Edge {
                id,
                schema_version,
                label,
                source,
                target,
                confidence,
                resolution,
                frame_resolution,
                frame_index,
                basis,
                call_site_spans,
                is_exhaustive,
                import_scope,
                temporal,
                producer,
                ..
            } => GraphRecord::Edge {
                id,
                schema_version,
                label,
                source,
                target,
                confidence,
                resolution,
                frame_resolution,
                frame_index,
                basis,
                call_site_spans,
                is_exhaustive,
                import_scope,
                temporal,
                summary: text.to_owned(),
                producer,
            },
            other => other,
        }
    }
}

#[cfg(test)]
mod bulk_tests {
    use super::*;
    use crate::adapters::{DanglingCitationPolicy, ingest_records_with_policy};
    use crate::ir::{EdgeLabel, LintSuppressionFacts, LintSuppressionScope, NodeKind};

    fn b_node(id: &str, summary: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Symbol,
            Some("src/lib.rs".to_owned()),
            None,
            Some(id.to_owned()),
            summary.to_owned(),
        )
    }

    fn b_lint_node(id: &str) -> GraphRecord {
        let mut record = GraphRecord::node(
            id.to_owned(),
            NodeKind::LintSuppression,
            Some("src/lib.rs".to_owned()),
            None,
            Some("item".to_owned()),
            "lint suppression".to_owned(),
        );
        if let GraphRecord::Node {
            lint_suppression, ..
        } = &mut record
        {
            *lint_suppression = Some(LintSuppressionFacts {
                lints: vec!["dead_code".to_owned()],
                scope: LintSuppressionScope::Item,
                has_justification: false,
                is_inner: false,
            });
        }
        record
    }

    fn b_edge(id: &str, source: &str, target: &str) -> GraphRecord {
        GraphRecord::Edge {
            id: id.to_owned(),
            schema_version: 1,
            label: EdgeLabel::Calls,
            source: source.to_owned(),
            target: target.to_owned(),
            confidence: None,
            resolution: None,
            frame_resolution: None,
            frame_index: None,
            basis: None,
            call_site_spans: None,
            is_exhaustive: None,
            import_scope: None,
            temporal: None,
            summary: "edge".to_owned(),
            producer: None,
        }
    }

    fn b_tombstone(id: &str, deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: id.to_owned(),
            schema_version: 1,
            deleted_id: deleted_id.to_owned(),
            summary: "removed".to_owned(),
            producer: None,
        }
    }

    /// Mixed fixture: plain nodes, a `LintSuppression` node (the F2 kind),
    /// edges between batch nodes, and a tombstone for a node written by an
    /// earlier phase (built by `fixture_phase_one`).
    fn fixture_phase_two() -> Vec<GraphRecord> {
        vec![
            b_node("codegraph:v1:bulk-a", "a"),
            b_node("codegraph:v1:bulk-b", "b"),
            b_lint_node("codegraph:v1:bulk-lint"),
            b_edge(
                "codegraph:v1:bulk-e1",
                "codegraph:v1:bulk-a",
                "codegraph:v1:bulk-b",
            ),
            b_edge(
                "codegraph:v1:bulk-e2",
                "codegraph:v1:bulk-b",
                "codegraph:v1:bulk-lint",
            ),
            b_tombstone("codegraph:v1:bulk-t1", "codegraph:v1:bulk-old"),
        ]
    }

    fn sorted_records(sink: &EmbeddedAletheiaSink) -> Vec<GraphRecord> {
        let mut records = sink.read_all_records().expect("read all records");
        records.sort_by(|a, b| a.id().cmp(b.id()));
        records
    }

    fn open_pair(temp: &tempfile::TempDir) -> (EmbeddedAletheiaSink, EmbeddedAletheiaSink) {
        let mut per_record =
            EmbeddedAletheiaSink::open(temp.path().join("per-record")).expect("open per-record");
        per_record.set_bulk_writes(false, 1000);
        let mut bulk = EmbeddedAletheiaSink::open(temp.path().join("bulk")).expect("open bulk");
        bulk.set_bulk_writes(true, 2);
        (per_record, bulk)
    }

    #[test]
    fn bulk_matches_per_record_report_and_store() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        let phase_one = vec![b_node("codegraph:v1:bulk-old", "old")];
        let phase_two = fixture_phase_two();

        for sink in [&mut per_record, &mut bulk] {
            let first =
                ingest_records_with_policy(&phase_one, sink, DanglingCitationPolicy::Quarantine);
            assert!(first.is_success(), "{first:?}");
        }

        let report_a = ingest_records_with_policy(
            &phase_two,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&phase_two, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b, "bulk and per-record reports must agree");
        assert!(report_b.is_success(), "{report_b:?}");
        assert_eq!(report_b.inserted, phase_two.len());
        assert_eq!(
            sorted_records(&per_record),
            sorted_records(&bulk),
            "bulk and per-record stores must hold identical records"
        );
    }

    #[test]
    fn bulk_bad_edge_in_chunk_fails_only_that_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        // One chunk (batch size 2 splits it, but every record shares the run):
        // a good edge and an edge whose target was never written.
        let records = vec![
            b_node("codegraph:v1:bad-a", "a"),
            b_node("codegraph:v1:bad-b", "b"),
            b_edge(
                "codegraph:v1:bad-good",
                "codegraph:v1:bad-a",
                "codegraph:v1:bad-b",
            ),
            b_edge(
                "codegraph:v1:bad-ghost",
                "codegraph:v1:bad-a",
                "codegraph:v1:bad-missing",
            ),
        ];

        let report_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b);
        assert_eq!(report_b.attempted, 4);
        assert_eq!(report_b.inserted, 3);
        assert_eq!(report_b.failed, 1);
        assert_eq!(report_b.failures[0].record_id, "codegraph:v1:bad-ghost");
        assert!(
            report_b.failures[0]
                .message
                .contains("has not been written"),
            "{}",
            report_b.failures[0].message
        );
        assert_eq!(sorted_records(&per_record), sorted_records(&bulk));
    }

    fn b_temporal(commit: &str) -> TemporalMetadata {
        TemporalMetadata {
            git_commit: commit.to_owned(),
            git_parent_commits: Vec::new(),
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: Some("2026-01-01T00:00:00Z".to_owned()),
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        }
    }

    fn b_temporal_node(id: &str, summary: &str, commit: &str) -> GraphRecord {
        let mut record = b_node(id, summary);
        if let GraphRecord::Node { temporal, .. } = &mut record {
            *temporal = Some(b_temporal(commit).into());
        }
        record
    }

    fn b_temporal_edge(id: &str, source: &str, target: &str, commit: &str) -> GraphRecord {
        let mut record = b_edge(id, source, target);
        if let GraphRecord::Edge { temporal, .. } = &mut record {
            *temporal = Some(b_temporal(commit).into());
        }
        record
    }

    /// The agent-memory / history shape: a temporal edge whose endpoints
    /// are temporal nodes written by the SAME ingest. Endpoint resolution
    /// is commit-keyed and order-sensitive, so the edge must resolve
    /// against the post-write lookup exactly as the per-record path does.
    #[test]
    fn bulk_temporal_edge_to_same_ingest_temporal_nodes() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        let records = vec![
            b_temporal_node("codegraph:v1:bulk-ta", "a", "c1"),
            b_temporal_node("codegraph:v1:bulk-tb", "b", "c1"),
            b_temporal_edge(
                "codegraph:v1:bulk-tedge",
                "codegraph:v1:bulk-ta",
                "codegraph:v1:bulk-tb",
                "c1",
            ),
        ];
        let report_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b, "bulk and per-record reports must agree");
        assert!(report_b.is_success(), "{report_b:?}");
        assert_eq!(report_b.inserted, records.len());
        assert_eq!(
            sorted_records(&per_record),
            sorted_records(&bulk),
            "bulk and per-record stores must hold identical records"
        );
    }

    /// Bounded model check of edge liveness (issue #714): over every sequence
    /// of up to four writes of one edge ID (current-state, a commit
    /// observation, its tombstone), before and after a reopen, on both write
    /// paths:
    ///
    /// - the current-state edge is live exactly when a current-state write
    ///   follows the last tombstone;
    /// - the commit observation is readable once written, and is stored once
    ///   however often it is ingested.
    #[test]
    fn only_a_current_state_write_revives_a_tombstoned_edge() {
        const EDGE: &str = "codegraph:v1:e";
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Op {
            Current,
            Commit,
            Tombstone,
        }
        const OPS: [Op; 3] = [Op::Current, Op::Commit, Op::Tombstone];
        let check = |sink: &EmbeddedAletheiaSink, ops: &[Op]| {
            let last = |op| ops.iter().rposition(|&o| o == op);
            let edges: Vec<bool> = sink
                .read_all_records()
                .expect("store reads")
                .iter()
                .filter(|r| r.id() == EDGE)
                .map(is_commit_stamped)
                .collect();
            let live = edges.iter().filter(|&&stamped| !stamped).count();
            assert_eq!(
                live == 1,
                last(Op::Current) > last(Op::Tombstone),
                "{ops:?}"
            );
            let observed = edges.len() - live;
            assert_eq!(observed == 1, ops.contains(&Op::Commit), "{ops:?}");
            let stored = sink.edge_ids_by_record.get(EDGE).map_or(0, <[_]>::len);
            let revivals = ops
                .iter()
                .enumerate()
                .filter(|&(at, &op)| {
                    op == Op::Current
                        && ops[..at]
                            .iter()
                            .rfind(|&&o| o != Op::Commit)
                            .is_none_or(|&o| o == Op::Tombstone)
                })
                .count();
            assert_eq!(stored, revivals + observed, "{ops:?}");
        };
        for bulk in [false, true] {
            for code in 0..OPS.len().pow(4) {
                let ops: Vec<Op> = (0..4).map(|i| OPS[code / OPS.len().pow(i) % 3]).collect();
                let temp = tempfile::tempdir().expect("temp dir");
                let dir = temp.path().join("store");
                {
                    let mut sink = EmbeddedAletheiaSink::open(&dir).expect("opens");
                    sink.set_bulk_writes(bulk, 2);
                    let nodes = [
                        b_node("codegraph:v1:s", "s"),
                        b_node("codegraph:v1:t", "t"),
                        b_temporal_node("codegraph:v1:s", "s", "c1"),
                        b_temporal_node("codegraph:v1:t", "t", "c1"),
                    ];
                    for node in &nodes {
                        sink.write_record(node).expect("node writes");
                    }
                    for (at, op) in ops.iter().enumerate() {
                        let record = match op {
                            Op::Current => b_edge(EDGE, "codegraph:v1:s", "codegraph:v1:t"),
                            Op::Commit => {
                                b_temporal_edge(EDGE, "codegraph:v1:s", "codegraph:v1:t", "c1")
                            }
                            Op::Tombstone => GraphRecord::Tombstone {
                                id: format!("codegraph:v1:tomb-{at}"),
                                schema_version: crate::ir::SCHEMA_VERSION,
                                deleted_id: EDGE.to_owned(),
                                summary: "retired".to_owned(),
                                producer: None,
                            },
                        };
                        // The second record takes the batch down the bulk path.
                        for result in sink.write_and_verify_records(&[&record, &nodes[0]]) {
                            result.expect("record writes");
                        }
                        check(&sink, &ops[..=at]);
                    }
                }
                let reopened = EmbeddedAletheiaSink::open(&dir).expect("reopens");
                check(&reopened, &ops);
            }
        }
    }

    /// A commit-stamped node under a tombstone stays readable, so ingesting
    /// it again must not add a copy each time.
    #[test]
    fn reingesting_a_retired_nodes_commit_observation_adds_nothing() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut sink = EmbeddedAletheiaSink::open(temp.path().join("store")).expect("opens");
        let observed = b_temporal_node("codegraph:v1:n", "n", "c1");
        let write = |sink: &mut EmbeddedAletheiaSink, record: &GraphRecord| {
            sink.write_record(record).expect("record writes")
        };
        write(&mut sink, &b_node("codegraph:v1:n", "n"));
        write(&mut sink, &observed);
        write(
            &mut sink,
            &GraphRecord::Tombstone {
                id: "codegraph:v1:tomb".to_owned(),
                schema_version: crate::ir::SCHEMA_VERSION,
                deleted_id: "codegraph:v1:n".to_owned(),
                summary: "retired".to_owned(),
                producer: None,
            },
        );
        assert_eq!(write(&mut sink, &observed), WriteOutcome::Unchanged);
        assert_eq!(
            write(&mut sink, &b_node("codegraph:v1:n", "n")),
            WriteOutcome::Inserted
        );
    }

    /// An eviction hides commit observations too, so a re-ingest of one still
    /// supersedes its tombstone and is written again.
    #[test]
    fn a_commit_observation_supersedes_an_eviction_tombstone() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut sink = EmbeddedAletheiaSink::open(temp.path().join("store")).expect("opens");
        let edge = b_temporal_edge("codegraph:v1:e", "codegraph:v1:s", "codegraph:v1:t", "c1");
        for record in [
            b_temporal_node("codegraph:v1:s", "s", "c1"),
            b_temporal_node("codegraph:v1:t", "t", "c1"),
            edge.clone(),
            GraphRecord::Tombstone {
                id: crate::repo_evict::eviction_tombstone_id("codegraph:v1:e").0,
                schema_version: crate::ir::SCHEMA_VERSION,
                deleted_id: "codegraph:v1:e".to_owned(),
                summary: "evicted".to_owned(),
                producer: None,
            },
        ] {
            sink.write_record(&record).expect("record writes");
        }
        assert!(sink.is_actively_evicted("codegraph:v1:e"));
        let outcome = sink.write_record(&edge).expect("edge writes");
        assert_eq!(outcome, WriteOutcome::Inserted);
        assert!(!sink.is_actively_evicted("codegraph:v1:e"));
        let outcome = sink.write_record(&edge).expect("edge writes");
        assert_eq!(outcome, WriteOutcome::Unchanged);
    }

    fn edge_source_node(sink: &EmbeddedAletheiaSink, edge_record_id: &str) -> ::aletheiadb::NodeId {
        let Some(StoredRecord::Edge(edge_id)) = sink.record_handles.get(edge_record_id).copied()
        else {
            panic!("edge {edge_record_id} should have a stored handle");
        };
        sink.db
            .get_edge_source(edge_id)
            .expect("stored edge should have a source")
    }

    fn node_handle(sink: &EmbeddedAletheiaSink, record_id: &str) -> ::aletheiadb::NodeId {
        let Some(StoredRecord::Node(node_id)) = sink.record_handles.get(record_id).copied() else {
            panic!("node {record_id} should have a stored handle");
        };
        node_id
    }

    /// An edge to a node REWRITTEN by the same ingest must point at the
    /// new physical version (the sequential path resolves after the
    /// rewrite), not at the pre-chunk version the lookup still showed
    /// during classification.
    #[test]
    fn bulk_edge_to_node_rewritten_in_same_ingest_points_at_new_version() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        let phase_one = vec![
            b_node("codegraph:v1:bulk-ra", "a v1"),
            b_node("codegraph:v1:bulk-rb", "b"),
        ];
        for sink in [&mut per_record, &mut bulk] {
            let first =
                ingest_records_with_policy(&phase_one, sink, DanglingCitationPolicy::Quarantine);
            assert!(first.is_success(), "{first:?}");
        }
        let phase_two = vec![
            b_node("codegraph:v1:bulk-ra", "a v2"),
            b_edge(
                "codegraph:v1:bulk-redge",
                "codegraph:v1:bulk-ra",
                "codegraph:v1:bulk-rb",
            ),
        ];
        let report_a = ingest_records_with_policy(
            &phase_two,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&phase_two, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b, "bulk and per-record reports must agree");
        assert!(report_b.is_success(), "{report_b:?}");
        for (name, sink) in [("per-record", &per_record), ("bulk", &bulk)] {
            assert_eq!(
                edge_source_node(sink, "codegraph:v1:bulk-redge"),
                node_handle(sink, "codegraph:v1:bulk-ra"),
                "{name} sink: edge must point at the rewritten node version"
            );
        }
        assert_eq!(
            sorted_records(&per_record),
            sorted_records(&bulk),
            "bulk and per-record stores must hold identical records"
        );
    }

    /// The parts of a daemon request that repeats a node ID
    /// (`daemon::recovery_key_parts`) bind each edge to the same physical
    /// node as one whole ingest does: the last write of the node. An edge
    /// in an earlier part than that write keeps the superseded node.
    #[test]
    fn daemon_parts_bind_edges_to_the_last_write_of_a_repeated_node() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut whole, mut parted) = open_pair(&temp);
        let records = vec![
            b_node("codegraph:v1:parts-a", "use at line 7"),
            b_node("codegraph:v1:parts-a", "use at line 13"),
            b_node("codegraph:v1:parts-b", "b"),
            b_edge(
                "codegraph:v1:parts-edge",
                "codegraph:v1:parts-a",
                "codegraph:v1:parts-b",
            ),
        ];
        let report =
            ingest_records_with_policy(&records, &mut whole, DanglingCitationPolicy::Quarantine);
        assert!(report.is_success(), "{report:?}");
        let refs: Vec<&GraphRecord> = records.iter().collect();
        let parts = crate::daemon::recovery_key_parts(&refs).expect("the node ID repeats");
        for part in parts {
            let part: Vec<GraphRecord> = part.into_iter().cloned().collect();
            let report =
                ingest_records_with_policy(&part, &mut parted, DanglingCitationPolicy::Quarantine);
            assert!(report.is_success(), "{report:?}");
        }
        for (name, sink) in [("whole", &whole), ("parts", &parted)] {
            assert_eq!(
                edge_source_node(sink, "codegraph:v1:parts-edge"),
                node_handle(sink, "codegraph:v1:parts-a"),
                "{name}: the edge binds to the last write of its source"
            );
        }
        assert_eq!(sorted_records(&whole), sorted_records(&parted));
    }

    #[test]
    fn bulk_reingest_reports_all_unchanged() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        let records = fixture_phase_two();

        for sink in [&mut per_record, &mut bulk] {
            let first = ingest_records_with_policy(
                &[b_node("codegraph:v1:bulk-old", "old")],
                sink,
                DanglingCitationPolicy::Quarantine,
            );
            assert!(first.is_success());
            let report =
                ingest_records_with_policy(&records, sink, DanglingCitationPolicy::Quarantine);
            assert!(report.is_success(), "{report:?}");
        }

        let second_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let second_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(second_a, second_b);
        assert_eq!(second_b.inserted, 0);
        assert_eq!(second_b.unchanged, records.len());
        assert_eq!(second_b.failed, 0);
    }

    #[test]
    fn bulk_duplicate_ids_match_per_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        // Same stable ID twice in one batch (superseding write), plus an edge.
        let records = vec![
            b_node("codegraph:v1:dup-x", "version one"),
            b_node("codegraph:v1:dup-x", "version two"),
            b_node("codegraph:v1:dup-y", "y"),
            b_edge(
                "codegraph:v1:dup-e",
                "codegraph:v1:dup-x",
                "codegraph:v1:dup-y",
            ),
        ];

        let report_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b);
        assert!(report_b.is_success(), "{report_b:?}");
        assert_eq!(sorted_records(&per_record), sorted_records(&bulk));
        // The current view serves the second version.
        let current = bulk
            .read_back("codegraph:v1:dup-x")
            .expect("read back")
            .expect("record present");
        if let GraphRecord::Node { summary, .. } = current {
            assert_eq!(summary, "version two");
        } else {
            panic!("expected node record");
        }
    }

    #[test]
    fn bulk_tombstone_and_revival_across_ingests_match_per_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        let node = b_node("codegraph:v1:rev-x", "x");
        let tombstone = b_tombstone("codegraph:v1:rev-t", "codegraph:v1:rev-x");

        for sink in [&mut per_record, &mut bulk] {
            let write = ingest_records_with_policy(
                std::slice::from_ref(&node),
                sink,
                DanglingCitationPolicy::Quarantine,
            );
            assert!(write.is_success(), "{write:?}");
            let delete = ingest_records_with_policy(
                std::slice::from_ref(&tombstone),
                sink,
                DanglingCitationPolicy::Quarantine,
            );
            assert!(delete.is_success(), "{delete:?}");
            // Revival: the byte-identical node is re-emitted after its
            // tombstone; it must land as a fresh write in both paths.
            let revive = ingest_records_with_policy(
                std::slice::from_ref(&node),
                sink,
                DanglingCitationPolicy::Quarantine,
            );
            assert!(revive.is_success(), "{revive:?}");
            assert_eq!(revive.inserted, 1, "revival is a fresh write: {revive:?}");
        }
        assert_eq!(sorted_records(&per_record), sorted_records(&bulk));
        assert!(
            bulk.read_back("codegraph:v1:rev-x")
                .expect("read back")
                .is_some(),
            "revived node must be readable"
        );
    }

    /// History-shaped batch: every stable ID is observed at several
    /// commits (one temporal observation per commit), the shape
    /// `eg scan-history` emits for ~80% of its records.
    fn history_shaped_batch() -> Vec<GraphRecord> {
        let mut records = Vec::new();
        for commit in ["c1", "c2", "c3"] {
            records.push(b_temporal_node(
                "codegraph:v1:hist-a",
                &format!("a at {commit}"),
                commit,
            ));
            records.push(b_temporal_node("codegraph:v1:hist-b", "b", commit));
            records.push(b_temporal_edge(
                "codegraph:v1:hist-e",
                "codegraph:v1:hist-a",
                "codegraph:v1:hist-b",
                commit,
            ));
        }
        records
    }

    fn physical_records(sink: &EmbeddedAletheiaSink) -> Vec<GraphRecord> {
        let mut records = sink
            .read_all_records_including_superseded()
            .expect("read all physical records");
        records.sort_by(|a, b| {
            serde_json::to_string(a)
                .expect("serialize")
                .cmp(&serde_json::to_string(b).expect("serialize"))
        });
        records
    }

    fn open_wide_pair(temp: &tempfile::TempDir) -> (EmbeddedAletheiaSink, EmbeddedAletheiaSink) {
        let mut per_record =
            EmbeddedAletheiaSink::open(temp.path().join("per-record")).expect("open per-record");
        per_record.set_bulk_writes(false, 1000);
        let mut bulk = EmbeddedAletheiaSink::open(temp.path().join("bulk")).expect("open bulk");
        bulk.set_bulk_writes(true, 1000);
        (per_record, bulk)
    }

    /// Same-ID temporal observations at DISTINCT commits are independent
    /// writes (classification and endpoint resolution are commit-keyed), so
    /// the bulk driver batches them instead of degrading every one to its
    /// own transaction. The store, the report, and every physical version
    /// must still match the sequential path exactly.
    #[test]
    fn bulk_batches_same_id_observations_at_distinct_commits() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_wide_pair(&temp);
        let records = history_shaped_batch();

        let report_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b, "bulk and per-record reports must agree");
        assert!(report_b.is_success(), "{report_b:?}");
        assert_eq!(report_b.inserted, records.len());
        assert_eq!(sorted_records(&per_record), sorted_records(&bulk));
        assert_eq!(physical_records(&per_record), physical_records(&bulk));
        // Only the FIRST edge falls back: its endpoints are pending writes in
        // the same chunk (the existing order-sensitivity split). Every other
        // same-ID observation — two more nodes per ID and two more edges —
        // now commits in a chunk transaction.
        assert_eq!(
            bulk.per_record_fallback_writes, 1,
            "distinct-commit observations must not fall back to per-record transactions"
        );

        // Idempotent re-ingest: all unchanged, still batched.
        let again_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let again_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(again_a, again_b);
        assert_eq!(again_b.unchanged, records.len());
        assert_eq!(
            bulk.per_record_fallback_writes, 1,
            "re-ingest adds no fallback"
        );
        assert_eq!(physical_records(&per_record), physical_records(&bulk));
    }

    /// Re-ingesting distinct-commit observations of an ACTIVELY EVICTED ID
    /// is order-sensitive: the first revival makes the tombstone stale, so
    /// the sequential path reports every later matching observation
    /// `unchanged`. Such IDs keep the per-record path (Codex review on #525).
    /// Under any other tombstone they revive nothing and stay batched (#714).
    #[test]
    fn bulk_keeps_evicted_distinct_commit_observations_per_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_wide_pair(&temp);
        let records = history_shaped_batch();
        let tombstones = vec![b_tombstone(
            &crate::repo_evict::eviction_tombstone_id("codegraph:v1:hist-e").0,
            "codegraph:v1:hist-e",
        )];
        for sink in [&mut per_record, &mut bulk] {
            let first =
                ingest_records_with_policy(&records, sink, DanglingCitationPolicy::Quarantine);
            assert!(first.is_success(), "{first:?}");
            let delete =
                ingest_records_with_policy(&tombstones, sink, DanglingCitationPolicy::Quarantine);
            assert!(delete.is_success(), "{delete:?}");
        }
        // Re-emit the edge observations alone (no in-chunk node writes, so
        // nothing else splits the chunk).
        let observations: Vec<GraphRecord> = records
            .iter()
            .filter(|record| record.id() == "codegraph:v1:hist-e")
            .cloned()
            .collect();
        let fallbacks_before = bulk.per_record_fallback_writes;
        let revive_a = ingest_records_with_policy(
            &observations,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let revive_b = ingest_records_with_policy(
            &observations,
            &mut bulk,
            DanglingCitationPolicy::Quarantine,
        );
        assert_eq!(revive_a, revive_b, "bulk and per-record reports must agree");
        assert!(revive_b.is_success(), "{revive_b:?}");
        assert_eq!(physical_records(&per_record), physical_records(&bulk));
        assert_eq!(
            bulk.per_record_fallback_writes - fallbacks_before,
            3,
            "the three observations of the evicted ID go per-record"
        );
    }

    /// A tombstone EARLIER IN THE SAME CALL makes its target order-sensitive
    /// too: the public sink API does not sort, so tombstone-then-observations
    /// must revive once and report the rest unchanged (Codex review on #525).
    #[test]
    fn bulk_keeps_in_call_tombstone_targets_per_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_wide_pair(&temp);
        let records = history_shaped_batch();
        for sink in [&mut per_record, &mut bulk] {
            let first =
                ingest_records_with_policy(&records, sink, DanglingCitationPolicy::Quarantine);
            assert!(first.is_success(), "{first:?}");
        }
        let mut call = vec![b_tombstone("codegraph:v1:hist-te", "codegraph:v1:hist-e")];
        call.extend(
            records
                .iter()
                .filter(|record| record.id() == "codegraph:v1:hist-e")
                .cloned(),
        );
        let refs: Vec<&GraphRecord> = call.iter().collect();
        let outcome = |results: Vec<AdapterResult<WriteOutcome>>| -> Vec<String> {
            results
                .into_iter()
                .map(|result| format!("{result:?}"))
                .collect()
        };
        let results_a = outcome(per_record.write_and_verify_records(&refs));
        let results_b = outcome(bulk.write_and_verify_records(&refs));
        assert_eq!(
            results_a, results_b,
            "bulk and per-record results must agree"
        );
        assert_eq!(physical_records(&per_record), physical_records(&bulk));
    }

    /// A stable ID observed TWICE AT THE SAME COMMIT is order-sensitive (the
    /// second observation can supersede or match the first), so it keeps the
    /// exact per-record path.
    #[test]
    fn bulk_keeps_same_commit_duplicate_observations_per_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_wide_pair(&temp);
        let records = vec![
            b_temporal_node("codegraph:v1:same-a", "a", "c1"),
            b_temporal_node("codegraph:v1:same-b", "b", "c1"),
            b_temporal_edge(
                "codegraph:v1:same-e",
                "codegraph:v1:same-a",
                "codegraph:v1:same-b",
                "c1",
            ),
            b_temporal_edge(
                "codegraph:v1:same-e",
                "codegraph:v1:same-a",
                "codegraph:v1:same-b",
                "c1",
            ),
        ];
        let report_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b);
        assert_eq!(report_b.inserted, 3);
        assert_eq!(report_b.unchanged, 1);
        assert_eq!(physical_records(&per_record), physical_records(&bulk));
        assert_eq!(bulk.per_record_fallback_writes, 2);
    }

    /// One temporal and one non-temporal occurrence of the same ID interact
    /// through the latest-version lookup, so they also stay per-record.
    #[test]
    fn bulk_keeps_mixed_temporal_and_current_duplicates_per_record() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_wide_pair(&temp);
        let records = vec![
            b_temporal_node("codegraph:v1:mix-a", "a then", "c1"),
            b_node("codegraph:v1:mix-a", "a now"),
            b_node("codegraph:v1:mix-b", "b"),
        ];
        let report_a = ingest_records_with_policy(
            &records,
            &mut per_record,
            DanglingCitationPolicy::Quarantine,
        );
        let report_b =
            ingest_records_with_policy(&records, &mut bulk, DanglingCitationPolicy::Quarantine);
        assert_eq!(report_a, report_b);
        assert!(report_b.is_success(), "{report_b:?}");
        assert_eq!(physical_records(&per_record), physical_records(&bulk));
        assert_eq!(bulk.per_record_fallback_writes, 2);
    }

    /// Normalizes an edge-ID index to per-ID sets so a creation-order index
    /// compares equal to a storage-order full scan of the same edges.
    fn edge_index_sets(
        index: &BTreeMap<String, Vec<::aletheiadb::EdgeId>>,
    ) -> BTreeMap<String, BTreeSet<::aletheiadb::EdgeId>> {
        index
            .iter()
            .map(|(id, edges)| (id.clone(), edges.iter().copied().collect()))
            .collect()
    }

    fn edge_lookup_sets(
        index: &EdgeLookupIndex,
    ) -> BTreeMap<String, BTreeSet<::aletheiadb::EdgeId>> {
        index
            .iter()
            .map(|(id, edges)| (id.to_owned(), edges.iter().copied().collect()))
            .collect()
    }

    fn with_edge_summary(record: GraphRecord, new_summary: &str) -> GraphRecord {
        match record {
            GraphRecord::Edge {
                id,
                schema_version,
                label,
                source,
                target,
                confidence,
                resolution,
                frame_resolution,
                frame_index,
                basis,
                call_site_spans,
                is_exhaustive,
                import_scope,
                temporal,
                producer,
                ..
            } => GraphRecord::Edge {
                id,
                schema_version,
                label,
                source,
                target,
                confidence,
                resolution,
                frame_resolution,
                frame_index,
                basis,
                call_site_spans,
                is_exhaustive,
                import_scope,
                temporal,
                summary: new_summary.to_owned(),
                producer,
            },
            other => other,
        }
    }

    /// The edge-ID index `compare_edge_record` reads must always hold exactly
    /// the physical edges a full store scan finds per stable ID: after
    /// per-record writes, bulk chunk writes, bulk per-record fallbacks
    /// (duplicate IDs), a changed-content rewrite of an existing edge ID, a
    /// tombstone and a revival, and again after the store is reopened.
    #[test]
    fn edge_id_index_matches_full_store_scan() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (mut per_record, mut bulk) = open_pair(&temp);
        let e1 = b_edge(
            "codegraph:v1:idx-e1",
            "codegraph:v1:idx-a",
            "codegraph:v1:idx-b",
        );
        let e2 = b_edge(
            "codegraph:v1:idx-e2",
            "codegraph:v1:idx-b",
            "codegraph:v1:idx-c",
        );
        let phase_one = vec![
            b_node("codegraph:v1:idx-a", "a"),
            b_node("codegraph:v1:idx-b", "b"),
            b_node("codegraph:v1:idx-c", "c"),
            e1.clone(),
            e2.clone(),
        ];
        let phase_two = vec![
            // Same ID twice in one call: both take the per-record fallback.
            with_edge_summary(e1.clone(), "e1 v2"),
            with_edge_summary(e1, "e1 v3"),
            b_tombstone("codegraph:v1:idx-t", "codegraph:v1:idx-e2"),
        ];
        let phase_three = vec![e2.clone(), with_edge_summary(e2, "e2 v2")];

        for sink in [&mut per_record, &mut bulk] {
            for phase in [&phase_one, &phase_two, &phase_three] {
                let report =
                    ingest_records_with_policy(phase, sink, DanglingCitationPolicy::Quarantine);
                assert!(report.is_success(), "{report:?}");
                assert_eq!(
                    edge_lookup_sets(&sink.edge_ids_by_record),
                    edge_index_sets(&sink.build_edge_index().expect("full scan")),
                    "edge-ID index must equal a full store scan"
                );
            }
        }
        assert_eq!(
            bulk.edge_ids_by_record
                .get("codegraph:v1:idx-e1")
                .map_or(0, <[_]>::len),
            3,
            "every physical version of a rewritten edge is indexed"
        );

        let before = edge_lookup_sets(&bulk.edge_ids_by_record);
        drop(bulk);
        let reopened = EmbeddedAletheiaSink::open(temp.path().join("bulk")).expect("reopen bulk");
        assert_eq!(edge_lookup_sets(&reopened.edge_ids_by_record), before);
        assert_eq!(
            edge_lookup_sets(&reopened.edge_ids_by_record),
            edge_index_sets(&reopened.build_edge_index().expect("full scan")),
        );
    }

    /// `compare_edge_record` keeps its three verdicts: `Matched` for any
    /// stored version of the edge (not only the latest), `Mismatched` for a
    /// stored ID with different content, `Missing` for an unstored ID, both
    /// in the writing session and after reopen.
    #[test]
    fn compare_edge_record_verdicts_survive_reopen() {
        let temp = tempfile::tempdir().expect("temp dir");
        let dir = temp.path().join("verdicts");
        let mut sink = EmbeddedAletheiaSink::open(&dir).expect("open");
        let edge = b_edge(
            "codegraph:v1:cmp-e",
            "codegraph:v1:cmp-a",
            "codegraph:v1:cmp-b",
        );
        let rewritten = with_edge_summary(edge.clone(), "rewritten");
        let records = vec![
            b_node("codegraph:v1:cmp-a", "a"),
            b_node("codegraph:v1:cmp-b", "b"),
            edge.clone(),
        ];
        let report =
            ingest_records_with_policy(&records, &mut sink, DanglingCitationPolicy::Quarantine);
        assert!(report.is_success(), "{report:?}");
        let report = ingest_records_with_policy(
            std::slice::from_ref(&rewritten),
            &mut sink,
            DanglingCitationPolicy::Quarantine,
        );
        assert!(report.is_success(), "{report:?}");
        let unstored = b_edge(
            "codegraph:v1:cmp-none",
            "codegraph:v1:cmp-a",
            "codegraph:v1:cmp-b",
        );
        let other = with_edge_summary(edge.clone(), "never written");

        let check = |sink: &EmbeddedAletheiaSink| {
            assert_eq!(
                sink.compare_edge_record(edge.id(), &edge).expect("compare"),
                ExpectedRecordState::Matched
            );
            assert_eq!(
                sink.compare_edge_record(rewritten.id(), &rewritten)
                    .expect("compare"),
                ExpectedRecordState::Matched
            );
            assert_eq!(
                sink.compare_edge_record(other.id(), &other)
                    .expect("compare"),
                ExpectedRecordState::Mismatched
            );
            assert_eq!(
                sink.compare_edge_record(unstored.id(), &unstored)
                    .expect("compare"),
                ExpectedRecordState::Missing
            );
        };
        check(&sink);
        drop(sink);
        check(&EmbeddedAletheiaSink::open(&dir).expect("reopen"));
    }

    #[test]
    fn bulk_chunk_commit_rolls_back_on_tx_error() {
        let temp = tempfile::tempdir().expect("temp dir");
        let sink = EmbeddedAletheiaSink::open(temp.path().join("rollback")).expect("open");
        // A prepared edge whose endpoints are bogus physical IDs must fail
        // inside the transaction and leave the store untouched (the driver
        // then falls back to per-record writes for the chunk).
        let bogus = ::aletheiadb::NodeId::new(999_999).expect("node id");
        let ops = vec![(
            0_usize,
            PreparedWrite::Edge {
                label: "CALLS".to_owned(),
                properties: ::aletheiadb::PropertyMapBuilder::new()
                    .insert("codegraph_id", "codegraph:v1:rollback-e")
                    .build(),
                seq: 1,
                source: EndpointRef::Known(bogus),
                target: EndpointRef::Known(bogus),
            },
        )];
        let result = sink.commit_prepared(ops);
        assert!(result.is_err(), "bogus endpoints must fail the transaction");
        assert_eq!(
            sink.db.get_all_node_ids().len(),
            0,
            "a rolled-back chunk writes nothing"
        );
    }
}
