use serde::{Deserialize, Serialize};

use std::{cell::RefCell, sync::Weak, thread::LocalKey};

use crate::{
    error::Result,
    shared_value::{Repeated, Shared},
    thin_text::ThinText,
};

/// Current schema version for code-graph records.
///
/// 6→7: issue #443 adds the `CONSTRUCTS` struct-literal edge label and the
/// optional `is_exhaustive` marker field on edge records.
/// 7→8: issue #445 adds the `REGISTERS_ROUTE` route-registration edge label and
/// the optional `route` route-annotation field (method + path) on `Symbol`
/// nodes.
/// 8→9: issue #117 adds the optional `crate_attribution` field (owning Cargo
/// package name + the repo-relative path of the owning `Cargo.toml`) on every
/// path-bearing code-graph node. Additive and never an identity input.
/// 11→12: `scan-history` writes per-commit deltas: a commit repeats only the
/// records that changed since the commit replayed before it, and its `Commit`
/// node carries a `history_delta` marker (base commit + retired IDs). A v11
/// reader would read a delta graph as sparse snapshots and answer HEAD-anchored
/// queries without the unchanged records, so the version gate makes it refuse
/// instead.
pub const SCHEMA_VERSION: u32 = 12;

/// The identity epoch every codegraph record ID is minted under: the `N` in
/// `codegraph:vN:` (ADR 0014).
///
/// Frozen at 12, the last `SCHEMA_VERSION` that was coupled to the prefix.
/// `SCHEMA_VERSION` versions the record shape; this versions identity. Bump it
/// only when an ADR-0004 identity preimage changes, never for an additive
/// shape change, because a bump re-keys every record in every store and
/// strands every evidence link into code. A bump must also extend
/// [`codegraph_id_epoch_for`] and re-pin the golden in `record_id_format_tests`.
pub const CODEGRAPH_ID_EPOCH: u32 = 12;

// The epoch is frozen at a past or current shape version, never ahead of it.
const _: () = assert!(CODEGRAPH_ID_EPOCH <= SCHEMA_VERSION);

/// The identity epoch a codegraph record of shape version `schema_version` is
/// minted under (the `N` of its `codegraph:vN:` ID).
///
/// Versions 1..=12 coupled the prefix to the shape version, so a record of
/// those versions carries its own version. Every later shape version shares
/// [`CODEGRAPH_ID_EPOCH`].
#[must_use]
pub const fn codegraph_id_epoch_for(schema_version: u32) -> u32 {
    if schema_version < CODEGRAPH_ID_EPOCH {
        schema_version
    } else {
        CODEGRAPH_ID_EPOCH
    }
}

/// `valid_time_source` of a current-tree node whose `valid_time` is the scan's
/// own wall-clock instant (`docs/schema/temporal-selectors.md`).
pub const VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME: &str = "inferred_from_transaction_time";

/// Schema version for agent-memory records (`Agent`, `AgentSession`, `Observation`, etc.).
/// Documented in `docs/schema/agent-memory.md`.
pub const AGENT_MEMORY_SCHEMA_VERSION: u32 = 1;

/// Schema version for verification-domain records (`CommandRun`, `TestRun`, `Verification`, etc.).
/// Documented in `docs/schema/verification.md`.
pub const VERIFICATION_SCHEMA_VERSION: u32 = 1;

/// Schema version for artifact-domain records (`PatchArtifact`, etc.).
/// Documented in `docs/schema/agent-actions.md`.
pub const ARTIFACT_SCHEMA_VERSION: u32 = 1;

/// Schema version for project-domain records (`Task`, `AcceptanceCriterion`, etc.).
/// Documented in `docs/schema/project-graph.md`.
pub const PROJECT_SCHEMA_VERSION: u32 = 1;

/// Schema version for semantic-domain records (`SemanticDrift`, reserved
/// `EmbeddingModel`, reserved `EmbeddingVector`).
/// Documented in `docs/schema/semantic-drift.md`.
pub const SEMANTIC_SCHEMA_VERSION: u32 = 1;

/// Schema version for authorization-derived user-context records
/// (`PromoteCandidate`, `PromotionDecision`, durable preferences, etc.).
/// Documented in `docs/schema/user-context.md`.
pub const USER_CONTEXT_SCHEMA_VERSION: u32 = 1;

/// Schema version for the log-signature domain (`LogSource`, `ErrorSignature`,
/// `LogEvent`, `LogOccurrenceBucket`). Documented in `docs/schema/log-graph.md`
/// (issues #319 / #320).
///
/// v2 (issue #361): source-aware `LogOccurrenceBucket` identity — the owning
/// `LogSource` is folded into the bucket's stable ID and carried as a citable
/// `source_id` payload field, so two distinct sources observing the same
/// signature/hour mint DISTINCT bucket IDs (summed downstream) while a genuine
/// rescan of identical bytes mints the SAME bucket ID (collapsed). A breaking
/// bump: re-scan to regenerate buckets under the new identity.
///
/// v3 (issues #362 / #364): two additive capabilities fold into one breaking
/// bump. **#362** persists repository attribution as a retrievable
/// `repository_id` field on ALL four log payloads (`LogSource`,
/// `ErrorSignature`, `LogEvent`, `LogOccurrenceBucket`) so `--repo` can filter
/// log signatures in a shared multi-repository store (the value is the same
/// `Repository` record ID already hashed into every log ID). **#364** adds a
/// sorted `occurrence_timestamps` list to `LogOccurrenceBucketPayload` so window
/// counts can be bounded endpoint-exactly at an arbitrary commit instant instead
/// of hour-bucket-granular. Both new fields are `#[serde(default)]`, so a legacy
/// `log:v2:` record lacking them still deserializes and degrades honestly (empty
/// attribution / no per-occurrence data) — a deliberate divergence from #361's
/// required-field stance. The version prefix still flips (`log:v2:` → `log:v3:`)
/// so v3 and v2 IDs never collide; re-scan is the remedy to regenerate every
/// record with attribution + per-occurrence timestamps populated.
pub const LOG_SCHEMA_VERSION: u32 = 3;

/// Minimum replay tolerance for semantic drift scores.
/// Documented in `docs/schema/semantic-drift.md`.
pub const SEMANTIC_DRIFT_REPLAY_SCORE_TOLERANCE: f64 = 1e-5;

/// Schema version for the producer envelope.
///
/// Adding a new `producer_kind` or a well-known `producer_components` key is
/// additive; removing or renaming an existing key is a `/v2/` bump.
/// Documented in `docs/schema/producer-version.md`.
pub const PRODUCER_ENVELOPE_SCHEMA_VERSION: u32 = 1;

// ── Producer identity types (docs/schema/producer-version.md) ─────────────────

/// Optional Git-tree provenance for a producer build.
///
/// Present when the binary was built from a git checkout; absent when built from
/// a clean release tarball. Documented in `docs/schema/producer-version.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct EgregoreGit {
    /// Short or full git commit SHA of the build tree.
    pub commit: String,
    /// `true` when the working tree had uncommitted changes at build time.
    pub dirty: bool,
}

/// Which subsystem wrote a batch of graph records.
///
/// Adding a new variant is **additive** per `docs/schema/schema-versioning.md`.
/// Removing or renaming a variant requires a producer-envelope `/v2/` bump.
/// Documented in `docs/schema/producer-version.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProducerKind {
    /// Tree-sitter-based code graph extractor (`scan` command).
    CodeGraphExtractor,
    /// Git history replay producer (`scan-history` command).
    HistoryReplay,
    /// Incremental cache update producer.
    IncrementalCache,
    /// `.traj` file importer.
    TrajImporter,
    /// Codex-format importer.
    CodexImporter,
    /// Claude Code session importer.
    ClaudeCodeImporter,
    /// Agent-memory observation writer.
    ObservationWriter,
    /// Project / task writer.
    TaskWriter,
    /// Semantic drift engine.
    DriftEngine,
    /// Log-signature importer (`scan-logs` command, issues #319 / #320).
    LogImporter,
    /// Repo-local design-doc importer (`import docs`, issue #149). Deterministic:
    /// emits one artifact-domain node per markdown doc plus edges only for
    /// explicit literal references resolved against a supplied code graph.
    DocImporter,
    /// Any other producer not enumerated above, including future additive variants
    /// from newer binary versions read by an older binary.
    #[serde(other)]
    Other,
}

impl ProducerKind {
    /// Returns the serialized producer kind string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CodeGraphExtractor => "code_graph_extractor",
            Self::HistoryReplay => "history_replay",
            Self::IncrementalCache => "incremental_cache",
            Self::TrajImporter => "traj_importer",
            Self::CodexImporter => "codex_importer",
            Self::ClaudeCodeImporter => "claude_code_importer",
            Self::ObservationWriter => "observation_writer",
            Self::TaskWriter => "task_writer",
            Self::DriftEngine => "drift_engine",
            Self::LogImporter => "log_importer",
            Self::DocImporter => "doc_importer",
            Self::Other => "other",
        }
    }
}

/// Producer identity envelope stamped on every persisted graph record.
///
/// **Non-identity rule:** `producer` MUST NOT contribute to any stable ID
/// composition. Two records produced by different binary versions over identical
/// input MUST have identical stable IDs. See `docs/schema/producer-version.md`.
///
/// **Legacy-record policy:** records persisted before this field was introduced
/// have no `producer` field. Readers MUST treat them as `legacy_pre_v1` rather
/// than synthesizing a producer identity.
///
/// **Placement:** this is a single embedded field on `GraphRecord`, not per
/// node/edge/tombstone duplication. When a producer emits a batch of records,
/// every record in that batch carries the same `Producer` value.
///
/// Documented in `docs/schema/producer-version.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Producer {
    /// Semver string from `CARGO_PKG_VERSION`.
    pub egregore_version: String,
    /// Git build provenance; absent for clean release tarballs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub egregore_git: Option<EgregoreGit>,
    /// Which subsystem produced these records.
    pub producer_kind: ProducerKind,
    /// Named version strings for the producer's components.
    ///
    /// `code_graph_extractor` MUST populate `tree_sitter` and `tree_sitter_rust`.
    /// `history_replay` MUST also populate `tree_sitter` and `tree_sitter_rust`.
    /// `incremental_cache` MUST populate `cache_format_version`.
    /// `drift_engine` MUST populate `embedding_model_id`.
    /// `traj_importer`, `codex_importer`, `claude_code_importer` MUST populate
    /// `importer_schema_version` and `source_format_version`.
    /// `log_importer` MUST populate `importer_schema_version`,
    /// `source_format_version`, and `fingerprint_algorithm` (issues #319 / #320).
    pub producer_components: std::collections::BTreeMap<String, String>,
    /// RFC 3339 wall-clock time the producer process started.
    pub producer_started_at: String,
}

impl Repeated for Producer {
    fn last_decoded() -> &'static LocalKey<RefCell<Weak<Self>>> {
        thread_local!(static LAST: RefCell<Weak<Producer>> = const { RefCell::new(Weak::new()) });
        &LAST
    }
}

/// Complete in-memory graph emitted by a scan.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Graph {
    records: Vec<GraphRecord>,
}

impl Graph {
    /// Creates an empty graph.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            records: Vec::new(),
        }
    }

    /// Creates an empty graph with room for `capacity` records.
    ///
    /// A `GraphRecord` is several kilobytes inline, so growing a large graph
    /// by doubling copies gigabytes; callers that know the rough size (a
    /// history replay sizing one commit's graph by the previous commit's)
    /// reserve it up front.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            records: Vec::with_capacity(capacity),
        }
    }

    /// Creates a graph from a vector of records.
    #[must_use]
    pub const fn from_records(records: Vec<GraphRecord>) -> Self {
        Self { records }
    }

    /// Adds a record to the graph.
    pub fn push(&mut self, record: GraphRecord) {
        self.records.push(record);
    }

    /// Adds many records, with room left for as many again.
    ///
    /// Growing the list copies it, so for a moment both copies are held. One
    /// growth here stands in for several, and the spare room costs address
    /// space but no memory until records fill it.
    pub fn extend(&mut self, records: impl Iterator<Item = GraphRecord>) {
        let (expected, _) = records.size_hint();
        if expected > self.records.capacity() - self.records.len() {
            self.records.reserve_exact(expected.saturating_mul(2));
        }
        self.records.extend(records);
    }

    /// Moves every record of `other` onto the end of this graph.
    pub fn append(&mut self, other: Self) {
        let mut records = other.records;
        self.records.append(&mut records);
    }

    /// Returns all graph records in insertion order.
    #[must_use]
    pub fn records(&self) -> &[GraphRecord] {
        &self.records
    }

    /// Returns mutable access to all graph records in insertion order.
    ///
    /// Used by post-extraction passes that annotate already-pushed records,
    /// e.g. same-file `CALLS` resolution labeling (issue #134).
    #[must_use]
    pub fn records_mut(&mut self) -> &mut [GraphRecord] {
        &mut self.records
    }

    /// Consumes the graph and returns the records vector.
    #[must_use]
    pub fn into_records(self) -> Vec<GraphRecord> {
        self.records
    }

    /// Stamps every record in the graph with the given producer envelope.
    ///
    /// When a single producer emits a batch of records, every record in that
    /// batch carries the same `Producer` value per the non-identity rule in
    /// `docs/schema/producer-version.md`.
    #[must_use]
    pub fn stamp_producer(self, producer: &Producer) -> Self {
        let producer = Shared::from(producer.clone());
        Self {
            records: self
                .records
                .into_iter()
                .map(|r| r.with_producer(producer.clone()))
                .collect(),
        }
    }

    /// Serializes the graph to canonically ordered JSON Lines.
    ///
    /// Ordering is based on the final serialized lines. This keeps output
    /// byte-stable even if internal scan order changes.
    ///
    /// # Errors
    ///
    /// Returns an error if any record cannot be serialized.
    pub fn to_jsonl(&self) -> Result<String> {
        let mut lines = self
            .records
            .iter()
            .map(serde_json::to_string)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        lines.sort_unstable();
        let mut text = lines.join("\n");
        text.push('\n');
        Ok(text)
    }

    /// The lines of [`Self::to_jsonl`], in the same order.
    ///
    /// Each record's own text is freed as its line is made, so a large graph
    /// takes less memory than with [`Self::to_jsonl`]. Write the lines with
    /// [`crate::jsonl_sort::write_lines`].
    ///
    /// # Errors
    ///
    /// Returns an error if any record cannot be serialized.
    pub fn into_jsonl_lines(self) -> Result<Vec<String>> {
        let mut lines = JsonLines::with_capacity(self.records.len());
        lines.write_all(self.records)?;
        Ok(lines.into_sorted())
    }
}

/// The JSON of records, one line each.
///
/// A line takes an allocation of its own length. A string that grows while the
/// record is written ends with up to half of it unused, for as long as the
/// line is kept.
#[derive(Debug)]
pub(crate) struct JsonLines {
    lines: Vec<String>,
    /// The line that is written, kept for its room.
    text: Vec<u8>,
}

impl JsonLines {
    /// No lines, with room for `capacity` of them.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            lines: Vec::with_capacity(capacity),
            text: Vec::new(),
        }
    }

    /// Adds the line of each record. A record is taken when its line is made,
    /// so an iterator that builds records has one of them in memory at a time.
    pub(crate) fn write_all(
        &mut self,
        records: impl IntoIterator<Item = GraphRecord>,
    ) -> Result<()> {
        for record in records {
            self.text.clear();
            serde_json::to_writer(&mut self.text, &record)?;
            self.keep()?;
        }
        Ok(())
    }

    /// Adds the line that each record has with `producer` as its producer.
    /// The records have none yet.
    ///
    /// The JSON of the producer is made once: it is the last field of a
    /// record, and a record without one leaves it out.
    pub(crate) fn write_all_with_producer(
        &mut self,
        records: impl IntoIterator<Item = GraphRecord>,
        producer: &Producer,
    ) -> Result<()> {
        let mut end = b",\"producer\":".to_vec();
        serde_json::to_writer(&mut end, producer)?;
        end.push(b'}');
        for record in records {
            self.text.clear();
            serde_json::to_writer(&mut self.text, &record)?;
            debug_assert_eq!(self.text.last(), Some(&b'}'), "a record is an object");
            self.text.pop();
            self.text.extend_from_slice(&end);
            self.keep()?;
        }
        Ok(())
    }

    fn keep(&mut self) -> Result<()> {
        let line = std::str::from_utf8(&self.text)
            .map_err(<serde_json::Error as serde::ser::Error>::custom)?;
        self.lines.push(line.to_owned());
        Ok(())
    }

    /// The lines in canonical order.
    pub(crate) fn into_sorted(self) -> Vec<String> {
        let mut lines = self.lines;
        lines.sort_unstable();
        lines
    }
}

impl Default for Graph {
    fn default() -> Self {
        Self::new()
    }
}

/// Output or error handle for verification-domain `CommandRun` records.
///
/// Inline content is bounded by a 16 KiB ceiling.  When the output exceeds
/// that ceiling the `inline` field MUST be `None` and the full content is
/// referenced by `hash` only.  Documented in `docs/schema/verification.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputHandle {
    /// Inline content (None when bytes exceeds the 16 KiB ceiling).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline: Option<String>,
    /// BLAKE3 hash of the full output content.
    pub hash: String,
    /// Total byte length of the output.
    pub bytes: u64,
}

/// Handle for raw patch bytes in an artifact-domain `PatchArtifact`.
///
/// The patch may be inlined only under the 16 KiB ceiling; otherwise the path
/// points at protected artifact storage. Documented in
/// `docs/schema/agent-actions.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PatchHandle {
    /// Path to the stored patch bytes.
    pub path: String,
    /// Redacted inline patch bytes when the payload is small enough.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline: Option<String>,
}

/// Agent-memory provenance fields for agent-authored nodes.
///
/// Documented in `docs/schema/agent-memory.md §3`.
/// These fields appear flat in `GraphRecord::Node` JSON.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, Default)]
pub struct NodeProvenance {
    /// Observation body text (Observation nodes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// ID of the record that supersedes this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Stable agent identity (agent-authored nodes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Agent kind enum value (agent-authored nodes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<String>,
    /// Agent session ID (agent-authored nodes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Wall-clock time the agent observed the fact (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// Transaction time when the write path committed the record (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingested_at: Option<String>,
    /// Extraction confidence `[0.0, 1.0]` (Observation, Decision, Lesson).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    /// Artifact path or hash the record was extracted from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_handle: Option<String>,
    /// Redaction policy version when any field passed through redaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redaction_policy_version: Option<String>,
}

/// Derivation label stamped on every [`CostUsagePayload`].
///
/// The values were read verbatim from a trajectory transcript's `info` block,
/// never computed by the importer. Cost figures are transcript-derived claims,
/// not deterministic code facts.
pub const COST_USAGE_DERIVATION_TRANSCRIPT: &str = "transcript_derived";

/// Canonical JSON payload carried on a `CostUsage` node's `text` field by the
/// `.traj` importer (issue #132).
///
/// Documented in `docs/schema/agent-memory.md` §4a ("`CostUsage` record
/// shape"). Every `Option` field serializes as JSON `null` when the source
/// trajectory's `info` block does not carry that field — `null` is the
/// explicit unknown marker: a missing cost or token count is never
/// fabricated, defaulted to zero, or inferred. A present zero (e.g.
/// `cache_read_tokens: 0`) is real data and serializes as `0`.
///
/// The Codex and Claude-Code importers (issue #21) emit `CostUsage` nodes with
/// a different, per-turn `text` shape; those legacy payloads do not parse as
/// this struct and are excluded from the `eg query cost` rollup with a
/// diagnostic rather than being silently dropped or misread.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CostUsagePayload {
    /// Derivation label: always [`COST_USAGE_DERIVATION_TRANSCRIPT`].
    pub derivation: String,
    /// Provider model name from the trajectory `info` block.
    #[serde(default)]
    pub model_name: Option<String>,
    /// Billed cost in USD as reported by the trajectory source.
    #[serde(default)]
    pub actual_cost_usd: Option<f64>,
    /// Total cost in USD as reported by the trajectory source.
    #[serde(default)]
    pub total_cost_usd: Option<f64>,
    /// Reference/baseline cost in USD as reported by the trajectory source.
    #[serde(default)]
    pub baseline_cost_usd: Option<f64>,
    /// Model the baseline cost was computed against.
    #[serde(default)]
    pub baseline_cost_model: Option<String>,
    /// Prompt (input) token count.
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    /// Cache-read token count.
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    /// Completion (output) token count.
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    /// Wall-clock run duration in seconds.
    #[serde(default)]
    pub duration_secs: Option<f64>,
    /// BLAKE3 hex of the raw `info.task` text: the run's task handle. `None`
    /// when the source carries no task text. The raw text is never inlined
    /// into the graph (see `raw_traj_body_is_not_inlined`).
    #[serde(default)]
    pub task_handle: Option<String>,
    /// Run verification outcome from the trajectory `info` block
    /// (`"verified"` / `"failed"` / …), verbatim.
    #[serde(default)]
    pub verification_outcome: Option<String>,
}

impl CostUsagePayload {
    /// Returns `true` when the payload carries at least one cost, token, or
    /// duration measurement (the emission condition for issue #132: a
    /// trajectory with no cost/token/duration data at all produces no
    /// `CostUsage` record).
    #[must_use]
    pub const fn has_any_measurement(&self) -> bool {
        self.actual_cost_usd.is_some()
            || self.total_cost_usd.is_some()
            || self.baseline_cost_usd.is_some()
            || self.baseline_cost_model.is_some()
            || self.prompt_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.completion_tokens.is_some()
            || self.duration_secs.is_some()
    }
}

/// How a `Repository` node's stable ID was determined.
///
/// Documented in `docs/schema/repository-identity.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentitySource {
    /// Derived from the lowest-name-sorted git remote URL (normalized).
    Remote,
    /// Derived from the root commit SHA (no remote available).
    LocalRootCommit,
    /// Derived from the canonical absolute path (no git or no commits).
    /// Not stable across machines; unsafe for shared stores.
    LocalPath,
    /// Supplied directly by the operator via `--repo-id-override`.
    OperatorOverride,
}

impl IdentitySource {
    /// Closed `snake_case` vocabulary for operator-facing output (issue #193).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::LocalRootCommit => "local_root_commit",
            Self::LocalPath => "local_path",
            Self::OperatorOverride => "operator_override",
        }
    }
}

/// Identity payload carried on every `Repository` node.
///
/// Describes how the node's stable ID was derived. Present only on
/// `NodeKind::Repository` nodes; absent on all other node kinds.
///
/// Documented in `docs/schema/repository-identity.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct RepositoryIdentityPayload {
    /// How the stable ID was computed.
    pub identity_source: IdentitySource,
    /// Normalized canonical remote URL (when `identity_source = remote`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    /// Root commit SHA (when `identity_source = local_root_commit`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_commit_sha: Option<String>,
    /// Canonical absolute path (when `identity_source = local_path`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<String>,
    /// Directory basename; for display only, never an identity input.
    pub basename: String,
}

/// HEAD commit state captured in a [`SourceSnapshotPayload`] at scan time.
///
/// Mirrors the repository-identity module's git-root gate: a commit SHA is only
/// recorded when the scanned path is the actual Git repository root. Sub-directories
/// of a repo and non-Git directories serialize as `no_git`; a repository with no
/// commits yet serializes as `unborn_head`. Documented in
/// `docs/schema/source-snapshot.md` (issue #82).
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SnapshotHead {
    /// HEAD resolved to a commit; carries the full commit SHA.
    Commit {
        /// Full commit SHA the working tree was scanned at.
        sha: String,
    },
    /// The scanned path is not a Git repository root (or Git is unavailable).
    NoGit,
    /// The scanned path is a Git repository whose HEAD has no commits yet.
    UnbornHead,
}

/// Store-level source-snapshot identity stamped on the `Repository` node.
///
/// Records *which* working-tree snapshot a store was built from so a reader can
/// detect staleness against the live working tree without re-scanning. The
/// deterministic portion (`head` + `dirty`) is reproducible for an unchanged clean
/// tree at a fixed commit; `scanned_at` flows through the same transaction-time
/// override path as `valid_time`, so it never breaks JSONL determinism.
///
/// Documented in `docs/schema/source-snapshot.md` (issue #82).
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceSnapshotPayload {
    /// HEAD commit state at scan time.
    pub head: SnapshotHead,
    /// `true` when the working tree had uncommitted or untracked changes at scan
    /// time. Always `false` when `head` is `no_git` / `unborn_head` (no committed
    /// baseline to be dirty against).
    pub dirty: bool,
    /// Stable `Repository` record ID this snapshot describes — the repository
    /// identity already used by the graph.
    pub repository_id: String,
    /// RFC 3339 wall-clock scan time, carried through the transaction-time
    /// override path for deterministic JSONL.
    pub scanned_at: String,
}

/// Declared-dependency payload stamped on `DependencyDeclaration` nodes.
///
/// Captures one directly-declared Cargo dependency exactly as written in a
/// `Cargo.toml` manifest, joined with the single resolved version from the
/// nearest `Cargo.lock` when one exists (issue #180). Parse-derived and
/// strictly local: never the output of `cargo metadata`, a network lookup, or
/// a build. All fields are additive per `docs/schema/schema-versioning.md §2`
/// and are never identity inputs beyond those hashed into the record ID.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct DependencyDeclarationPayload {
    /// `[package].name` of the manifest declaring this dependency.
    pub declaring_package: String,
    /// Dependency table the declaration was written in, drawn from the closed
    /// set `normal` (`[dependencies]`), `dev` (`[dev-dependencies]`), or
    /// `build` (`[build-dependencies]`).
    pub dependency_kind: String,
    /// Manifest key the entry was declared under when it differs from the
    /// crate name (Cargo `package = "…"` rename syntax, which legitimately
    /// declares several versions of one crate). Absent for plain
    /// declarations. Additive per `docs/schema/schema-versioning.md §2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_as: Option<String>,
    /// Declared version requirement string exactly as written (`"1.0.228"`).
    /// Absent when the declaration carries no `version` key (e.g. a pure
    /// `path`/`git`/`workspace = true` dependency) — never fabricated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_requirement: Option<String>,
    /// The single resolved version from the nearest `Cargo.lock`. Present only
    /// when `resolution` is `locked`; never a guessed or fabricated version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_version: Option<String>,
    /// Lockfile resolution marker, drawn from the closed set `locked`,
    /// `no_lockfile` (no `Cargo.lock` found for this manifest),
    /// `not_in_lockfile` (lockfile exists but does not list the crate),
    /// `ambiguous_in_lockfile` (several locked versions and the declared
    /// requirement cannot select exactly one), `requirement_unsatisfied_in_lockfile`
    /// (a parseable declared requirement is satisfied by none of the locked
    /// versions; the mismatched version is never presented as resolved), or
    /// `lockfile_unreadable` (the nearest `Cargo.lock` exists but could not
    /// be read or parsed; an ancestor lockfile is never consulted in its
    /// place).
    pub resolution: String,
}

/// Scan-coverage payload stamped on the single `ScanCoverage` node a full
/// `eg scan` emits (issue #135).
///
/// Makes indexing coverage a stated, deterministic, queryable graph fact: how
/// many files the walk visited, how many were indexed, and — for every file
/// that was walked but not indexed — a per-extension skip tally. Excluded
/// directories (`.git`, `target`, nested Git worktrees) are never walked, so
/// they never dilute these counts (AC7). All fields are additive per
/// `docs/schema/schema-versioning.md §2` and carry no paths or PII — only
/// lowercased extensions, counts, and the named language scope — so the node is
/// redaction-exempt deterministic code-graph data.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScanCoveragePayload {
    /// Total files the walk visited (files under excluded directories are never
    /// counted). Equals `files_indexed + sum(skipped_by_extension.values())`
    /// whenever `coverage_complete` is true (AC4).
    pub files_walked: usize,
    /// Files that matched the indexed-source filter and became code-graph nodes.
    pub files_indexed: usize,
    /// Per-extension count of walked-but-not-indexed files, keyed on the
    /// lowercased final path extension (`""` for a file with no extension).
    /// A sorted map for byte-stable output (AC5).
    pub skipped_by_extension: std::collections::BTreeMap<String, usize>,
    /// The human-facing names of the languages `eg scan` indexes, in a stable
    /// order (AC6). Derived from [`crate::languages::Language::ALL`], never a
    /// hard-coded list, so it can never drift from the real extractor scope.
    pub indexed_languages: Vec<String>,
    /// `true` when the walk produced a complete file-level accounting (the
    /// Git-tracked-files path). `false` for the non-Git filesystem-walk
    /// fallback, which enumerates only matching source files and so has no
    /// walked/skipped denominator; there `files_walked == files_indexed` and
    /// `skipped_by_extension` is empty. Never fabricates a denominator.
    pub coverage_complete: bool,
    /// Full-precision (nanoseconds) RFC 3339 UTC instant captured at scan time,
    /// used ONLY as a recency tie-break signal when two `ScanCoverage` versions
    /// of the same repository share a seconds-precision `valid_time` — the
    /// issue #406 same-UTC-second freshness signal. `eg inspect --graph`
    /// collapses equal-ID versions to the one with the newest `valid_time`
    /// instant, then (on a tie) the newest `coverage_generation`; two full
    /// scans within one UTC second get DISTINCT nanosecond values here, so the
    /// newer one wins deterministically regardless of physical line order.
    /// Non-identity: never feeds a record's stable ID and never affects any
    /// other node's `valid_time`. Additive per
    /// `docs/schema/schema-versioning.md §2`; absent on graphs produced before
    /// this field, which fall through to the content tie-break.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_generation: Option<String>,
}

/// History-replay window summary stamped on the single `HistoryReplayWindow`
/// node a *windowed* `eg scan-history` emits (issue #256).
///
/// Makes the replay window a stated, deterministic, queryable graph fact: which
/// window form was requested, how many commits it selected, and the bounding
/// commit SHAs / instant — so a windowed store is never mistaken for full
/// history. All fields are additive per `docs/schema/schema-versioning.md` §2
/// and carry no paths or PII — only the window kind, counts, commit SHAs, the
/// operator-supplied revs, and a UTC instant — so the node is redaction-exempt
/// deterministic code-graph data, like [`ScanCoveragePayload`].
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HistoryReplayWindowPayload {
    /// The window form: `"count"`, `"since"`, or `"range"`.
    pub window: String,
    /// Commits the resolved window selected (always ≥ 1: an empty window is
    /// rejected before any record is emitted).
    pub selected_commit_count: usize,
    /// The requested `--max-commits` bound (count windows only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_commits: Option<usize>,
    /// The requested `--since` instant, normalized to UTC `Z` form (since
    /// windows only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_instant: Option<String>,
    /// The operator-supplied `--from` revision, as given (range windows only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_rev: Option<String>,
    /// The operator-supplied `--to` revision, as given (`"HEAD"` when `--from`
    /// was given alone and `--to` defaulted; range windows only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_rev: Option<String>,
    /// The `--from` revision resolved to a commit SHA (range windows with an
    /// explicit `--from` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_sha: Option<String>,
    /// The `--to` revision resolved to a commit SHA (range windows only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_sha: Option<String>,
    /// Oldest selected commit SHA (oldest-first replay order).
    pub oldest_commit_sha: String,
    /// Newest selected commit SHA.
    pub newest_commit_sha: String,
    /// The window counts commits of the first-parent chain only
    /// (`scan-history --first-parent`, issue #651). Absent (false) for the
    /// default topo-order walk, so a default replay writes the same bytes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first_parent: bool,
}

/// History-replay resume marker stamped on the single `HistoryReplayTip` node
/// (issue #224).
///
/// One node per *full* (unwindowed) `scan-history` replay, keyed by repository
/// identity, records how far the replay reached: the tip commit SHA and the
/// number of commits covered. A later `--resume-from` run reads this node back
/// from the frontier JSONL and replays only `tip_sha..HEAD`, so the temporal
/// graph stays current at the cost of new commits rather than all of history.
/// All fields are additive per `docs/schema/schema-versioning.md §2` and
/// carry no paths or PII — only the repository ID, commit SHAs, a count, and
/// one UTC instant — so the node is redaction-exempt deterministic
/// code-graph data, like [`ScanCoveragePayload`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistoryReplayTipPayload {
    /// Stable repository identity this tip belongs to (the `Repository`
    /// node's ID).
    pub repository_id: String,
    /// Full SHA of the newest commit covered by the replay (inclusive).
    pub tip_sha: String,
    /// Commits covered by the replay — the resume frontier size.
    pub covered_commit_count: usize,
    /// Committer date of the tip commit, UTC `Z` RFC 3339.
    pub tip_committed_at: String,
    /// The replay walked only the first-parent chain (`scan-history
    /// --first-parent`, issue #651), so a resume must walk it too. Absent
    /// (false) for the default topo-order walk, so a default replay writes
    /// the same bytes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first_parent: bool,
}

/// Per-commit delta marker stamped on every `Commit` node a delta-encoded
/// `eg scan-history` emits (issue #519 follow-up).
///
/// A delta-encoded history graph does not repeat a record at a commit when
/// it is byte-identical (temporal provenance aside) to the record of the
/// same ID at the commit replayed just before. The commit's state is
/// rebuilt by applying the deltas in replay order: start from the state at
/// `base_commit` (empty when `None`), drop every ID in `retired`, then put
/// every record stamped with this commit in place of the records of the
/// same ID. [`crate::history_delta::materialize`] does exactly that.
///
/// The fields carry only commit SHAs and stable record IDs, so the payload
/// is redaction-exempt deterministic code-graph data, like
/// [`HistoryReplayTipPayload`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistoryDeltaPayload {
    /// Full SHA of the commit replayed just before this one, whose state
    /// this commit's delta applies to; `None` on the first replayed commit,
    /// whose delta is its whole state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// Stable IDs present at `base_commit` and absent at this commit,
    /// sorted and unique.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired: Vec<String>,
}

/// Per-kind payload stamped on the four log-signature node kinds (issues
/// #319 / #320).
///
/// Carried in one boxed `log` field on `GraphRecord::Node`, mirroring the
/// `dependency` payload pattern, so log records never widen the flat node
/// schema. Serialized internally-tagged on `log_kind`, so the concrete
/// variant's fields sit alongside the tag. All fields are additive per
/// `docs/schema/schema-versioning.md §2`. Only the fields listed in the
/// identity part-lists of `docs/schema/log-graph.md` feed a record's stable
/// ID; the rest are non-identity metadata.
///
/// No field ever carries raw log text beyond a bounded, post-redaction excerpt
/// (`template_excerpt` / `event_excerpt`).
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "log_kind", rename_all = "snake_case")]
pub enum LogPayload {
    /// A captured log source artifact.
    LogSource(LogSourcePayload),
    /// A deduplicated error fingerprint.
    ErrorSignature(ErrorSignaturePayload),
    /// A bounded exemplar occurrence of a signature.
    LogEvent(LogEventPayload),
    /// An hourly occurrence-count bucket for a signature.
    LogOccurrenceBucket(LogOccurrenceBucketPayload),
    /// A span signature: one instrumented code path of one service at one
    /// revision (ADR `spans-in-the-index`).
    SpanSignature(SpanSignaturePayload),
    /// One hour of one span signature.
    SpanBucket(SpanBucketPayload),
}

impl LogPayload {
    /// Returns the persisted `Repository` record ID this log node is attributed
    /// to (issue #362, schema v3).
    ///
    /// Every log payload variant carries a `repository_id` field equal to the
    /// code-graph `Repository` node ID computed at scan time (already an identity
    /// input for the log record's stable ID). An empty string is a legacy
    /// `log:v2:` record deserialized through `#[serde(default)]`: unattributed,
    /// so consumers treat it as owner-less.
    #[must_use]
    pub fn repository_id(&self) -> &str {
        match self {
            Self::LogSource(p) => &p.repository_id,
            Self::ErrorSignature(p) => &p.repository_id,
            Self::LogEvent(p) => &p.repository_id,
            Self::LogOccurrenceBucket(p) => &p.repository_id,
            Self::SpanSignature(p) => &p.repository_id,
            Self::SpanBucket(p) => &p.repository_id,
        }
    }
}

/// The code location of a span signature: a file and line, or a function
/// name alone.
#[derive(
    schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(untagged)]
pub enum SpanCode {
    /// A repository-relative file and a 1-based line.
    Line {
        /// Repository-relative path, as the span names it.
        path: String,
        /// 1-based line.
        line: u32,
    },
    /// A function name with no file.
    Function {
        /// The function name, as the span names it.
        function: String,
    },
}

/// Payload for a `SpanSignature` node.
///
/// Identity inputs: `repository_id`, `service`, `revision`, `name`, `code`.
/// The rest is non-identity and moves with each bucket.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpanSignaturePayload {
    /// Stable `Repository` record ID that the feed names, or empty for a
    /// service whose repository is not in the store (`repository_absent`).
    #[serde(default)]
    pub repository_id: String,
    /// The `service.name` of the spans.
    pub service: String,
    /// The 40-hex commit of the build, or absent when unpinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The templated span name.
    pub name: String,
    /// The code location, when the spans carry one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<SpanCode>,
}

/// Payload for a `SpanBucket` node: one hour of one span signature.
///
/// Identity inputs: `signature_id`, `hour`. A later line for the same key
/// writes a new version.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpanBucketPayload {
    /// Stable `Repository` record ID, as on the signature.
    #[serde(default)]
    pub repository_id: String,
    /// Stable `span:v1:` handle to the owning `SpanSignature`.
    pub signature_id: String,
    /// RFC 3339 UTC start of the hour.
    pub hour: String,
    /// Spans in the hour.
    pub count: u64,
    /// Failed spans in the hour.
    pub errors: u64,
    /// Sorted error kinds.
    pub error_kinds: Vec<String>,
    /// Exact p50 of the hour, in microseconds.
    pub p50_us: u64,
    /// Exact p95 of the hour, in microseconds.
    pub p95_us: u64,
    /// Exact max of the hour, in microseconds.
    pub max_us: u64,
    /// Sorted `[index, count]` pairs of the log-scale histogram. Index 0
    /// holds `[0, 2)` microseconds and index `i` holds `[2^i, 2^(i+1))`.
    pub histogram: Vec<(u8, u64)>,
    /// Up to three exemplar trace ids.
    pub exemplars: Vec<String>,
    /// Up to sixteen sorted agent names.
    pub agents: Vec<String>,
}

/// Payload for a `LogSource` node: the captured log artifact identity.
///
/// Identity inputs (`docs/schema/log-graph.md`): `repository_id`,
/// `source_relative_path`, `source_artifact_hash`. `line_count`, capture time,
/// and producer are non-identity.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct LogSourcePayload {
    /// Repository-relative path of the captured log file, or
    /// `<PATH>/<file name>` for a log outside the repository (issue #604).
    pub source_relative_path: String,
    /// Detected source format: `plain-v1` or `jsonl-v1`.
    pub source_format_version: String,
    /// BLAKE3 hex of the newline-normalized (`\r\n` / `\r` → `\n`) file bytes.
    /// The idempotency anchor; normalizing line endings before hashing makes a
    /// CRLF and an LF checkout of the same log yield an identical hash.
    pub source_artifact_hash: String,
    /// Count of every logical line in the source, including info/debug noise
    /// that mints no signature. Non-identity.
    pub line_count: u64,
    /// Stable `Repository` record ID this log source is attributed to (issue
    /// #362, schema v3). Already an identity input for every log ID; storing it
    /// makes attribution retrievable so `--repo` can filter log signatures.
    /// `#[serde(default)]`: a legacy `log:v2:` record without it deserializes to
    /// an empty (unattributed) string.
    #[serde(default)]
    pub repository_id: String,
}

/// Payload for an `ErrorSignature` node: a deduplicated error fingerprint.
///
/// Identity inputs: `repository_id`, `fingerprint_algorithm`,
/// `normalized_template`, `severity`. `occurrence_count`, `first_seen`,
/// `last_seen`, capture time, and producer are non-identity.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorSignaturePayload {
    /// Fingerprint algorithm identifier (`template-v1`).
    pub fingerprint_algorithm: String,
    /// Bounded, post-redaction excerpt of the normalized template. Never raw
    /// log text beyond the documented excerpt bound.
    pub template_excerpt: String,
    /// Closed severity class: `fatal`, `error`, or `warn`.
    pub severity: String,
    /// Total raw occurrences that fingerprinted to this signature. Non-identity.
    pub occurrence_count: u64,
    /// Valid time of the earliest occurrence. Non-identity.
    pub first_seen: String,
    /// Valid time of the latest occurrence. Non-identity.
    pub last_seen: String,
    /// Structured, redaction-safe backtrace frames captured at scan time
    /// (issue #322), when the signature carried a parseable backtrace. Frames
    /// are **non-identity**: they are never part of the signature record-ID
    /// hash preimage. Absent (`None`) when no backtrace was parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<Vec<StackFrame>>,
    /// Stable `Repository` record ID this signature is attributed to (issue
    /// #362, schema v3). Already an identity input for the signature ID; storing
    /// it makes attribution retrievable so `--repo` can filter log signatures.
    /// `#[serde(default)]`: a legacy `log:v2:` record without it deserializes to
    /// an empty (unattributed) string.
    #[serde(default)]
    pub repository_id: String,
}

/// Payload for a `LogEvent` node: one bounded exemplar occurrence.
///
/// Identity inputs: `repository_id`, `signature_id`, `event_valid_time`,
/// `event_content_hash`. `source_line`, byte offsets, capture time, and
/// producer are non-identity.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct LogEventPayload {
    /// Bounded, post-redaction excerpt of the exemplar line(s).
    pub event_excerpt: String,
    /// BLAKE3 hex of the newline-normalized exemplar content.
    pub event_content_hash: String,
    /// One-based source line the exemplar began on. Non-identity.
    pub source_line: u64,
    /// Closed severity class: `fatal`, `error`, or `warn`.
    pub severity: String,
    /// Stable `Repository` record ID this exemplar is attributed to (issue #362,
    /// schema v3). Already an identity input for the event ID; storing it gives
    /// every log node uniform, retrievable attribution. `#[serde(default)]`: a
    /// legacy `log:v2:` record without it deserializes to an empty string.
    #[serde(default)]
    pub repository_id: String,
}

/// Payload for a `LogOccurrenceBucket` node: an hourly occurrence count.
///
/// Identity inputs: `repository_id`, `signature_id`, `bucket_start`,
/// `bucket_width`, and `source_id` (issue #361, schema v2). `occurrence_count`
/// and producer are non-identity. Folding the owning `LogSource` into identity
/// makes two distinct sources observing the same signature/hour mint DISTINCT
/// bucket IDs (summed downstream), while a genuine rescan of identical bytes
/// mints the SAME bucket ID (collapsed as a duplicate).
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct LogOccurrenceBucketPayload {
    /// RFC 3339 UTC start of the bucket, floored to the hour.
    pub bucket_start: String,
    /// Bucket width token (`1h`).
    pub bucket_width: String,
    /// Occurrences of the signature within this bucket. Non-identity.
    pub occurrence_count: u64,
    /// Stable `log:v<N>:` handle to the owning `LogSource`. Identity input
    /// (issue #361): distinguishes buckets from distinct sources sharing a
    /// signature/hour from a genuine rescan of the same source.
    pub source_id: String,
    /// Stable `Repository` record ID this bucket is attributed to (issue #362,
    /// schema v3). Already an identity input for the bucket ID; storing it makes
    /// attribution retrievable so `--repo` can filter log signatures.
    /// `#[serde(default)]`: a legacy `log:v2:` record without it deserializes to
    /// an empty (unattributed) string.
    #[serde(default)]
    pub repository_id: String,
    /// Sorted (ascending), Z-normalized RFC 3339 UTC valid times of every
    /// occurrence that fell in this hour (issue #364, schema v3). Non-identity.
    /// Its `len()` equals `occurrence_count`. Lets a consumer bound window counts
    /// endpoint-exactly at an arbitrary commit instant instead of counting the
    /// whole hour-aligned bucket. `#[serde(default)]`: a legacy `log:v2:` bucket
    /// without it deserializes to an empty vector (no per-occurrence data, so
    /// consumers fall back to the hour-bucket-granular predicate for it).
    #[serde(default)]
    pub occurrence_timestamps: Vec<String>,
}

/// A typed citation from an agent-memory node to another graph record.
///
/// Evidence links are stored both on the source node (for fast read) and as
/// graph edges (for traversal). Both representations MUST agree at write time;
/// the write path is the enforcement point.
///
/// The target may be specified either by its stable `target_record_id` or by
/// the `(target_repo_relative_path, target_span, target_git_commit)` triple
/// when the writer cannot compute the stable hash. The write path
/// resolves the triple at write time.
///
/// Documented in docs/schema/agent-memory.md.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct EvidenceLink {
    /// Stable record ID of the cited graph node.
    /// Either this or the triple fields below must be present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_record_id: Option<String>,
    /// Domain of the target record (e.g. `"codegraph"`, `"agent_memory"`).
    pub target_domain: String,
    /// Cross-domain edge label (e.g. `"OBSERVES"`, `"MENTIONS_SYMBOL"`).
    pub relation: String,
    /// Extraction confidence formatted in `[0.0, 1.0]`.
    pub confidence: String,
    /// Git commit SHA anchoring a time-specific citation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of_commit: Option<String>,
    // ── Triple-based target resolution ────────────────────────────────────────
    /// Repository-relative path of the target node (triple fallback).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_repo_relative_path: Option<String>,
    /// Source span of the target node (triple fallback).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_span: Option<SourceSpan>,
    /// Git commit SHA anchoring the target node lookup (triple fallback).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_git_commit: Option<String>,
}

/// User-context scope shared by promotion candidates and durable rules.
///
/// All fields omitted means "global to this operator"; see
/// `docs/schema/user-context.md`.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize, Default)]
pub struct UserContextScope {
    /// Optional repository identity from the repository-identity domain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Optional repository-relative glob.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_glob: Option<String>,
    /// Optional language tag such as `rust`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Optional lifecycle phase.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_phase: Option<String>,
}

/// The populated user-context fields of a node ([`UserContextFields`]).
///
/// The fields are flattened into node JSON so the schema remains a normal
/// record shape instead of a nested metadata blob.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize, Default)]
pub struct UserContextPayload {
    /// Candidate durable rule body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_rule_text: Option<String>,
    /// Durable kind the candidate would materialize.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_rule_kind: Option<String>,
    /// Scope for candidates and durable user-context records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<UserContextScope>,
    /// Evidence supporting a promotion candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supporting_evidence: Option<Vec<EvidenceLink>>,
    /// Evidence contradicting a promotion candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contradicting_evidence: Option<Vec<EvidenceLink>>,
    /// Promotion candidate ID for prompts and decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    /// Surface where a prompt was presented.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_surface: Option<String>,
    /// Exact redacted prompt text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
    /// Prompt timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompted_at: Option<String>,
    /// Operator handle the prompt was shown to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompted_to: Option<String>,
    /// Prompt expiry timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Prompt ID a decision responds to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<String>,
    /// Promotion decision outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Decision timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
    /// Operator handle that made a decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    /// Optional redacted rationale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_rationale: Option<String>,
    /// Durable record ID created or revoked by a decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub materialized_record_id: Option<String>,
    /// Edited rule body for edited approvals.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edited_rule_text: Option<String>,
    /// Durable preference/workflow rule body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_text: Option<String>,
    /// Approval decision that authorized a durable record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_decision_id: Option<String>,
    /// RFC3339 activation timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_from: Option<String>,
    /// RFC3339 deactivation timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_to: Option<String>,
    /// Workflow trigger enums.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triggers: Option<Vec<String>>,
    /// Workflow action summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_summary: Option<String>,
    /// Naming-decision entity kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_kind: Option<String>,
    /// Canonical approved name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_name: Option<String>,
    /// Rejected naming alternatives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternatives_rejected: Option<Vec<String>>,
    /// Constraint body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraint_text: Option<String>,
    /// Constraint enforcement level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enforcement_level: Option<String>,
}

impl UserContextPayload {
    /// Empty user-context field set.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            proposed_rule_text: None,
            proposed_rule_kind: None,
            scope: None,
            supporting_evidence: None,
            contradicting_evidence: None,
            candidate_id: None,
            prompt_surface: None,
            prompt_text: None,
            prompted_at: None,
            prompted_to: None,
            expires_at: None,
            prompt_id: None,
            outcome: None,
            decided_at: None,
            decided_by: None,
            decision_rationale: None,
            materialized_record_id: None,
            edited_rule_text: None,
            rule_text: None,
            approval_decision_id: None,
            active_from: None,
            active_to: None,
            triggers: None,
            action_summary: None,
            entity_kind: None,
            canonical_name: None,
            alternatives_rejected: None,
            constraint_text: None,
            enforcement_level: None,
        }
    }

    /// Returns true when no user-context field is populated.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.proposed_rule_text.is_none()
            && self.proposed_rule_kind.is_none()
            && self.scope.is_none()
            && self.supporting_evidence.is_none()
            && self.contradicting_evidence.is_none()
            && self.candidate_id.is_none()
            && self.prompt_surface.is_none()
            && self.prompt_text.is_none()
            && self.prompted_at.is_none()
            && self.prompted_to.is_none()
            && self.expires_at.is_none()
            && self.prompt_id.is_none()
            && self.outcome.is_none()
            && self.decided_at.is_none()
            && self.decided_by.is_none()
            && self.decision_rationale.is_none()
            && self.materialized_record_id.is_none()
            && self.edited_rule_text.is_none()
            && self.rule_text.is_none()
            && self.approval_decision_id.is_none()
            && self.active_from.is_none()
            && self.active_to.is_none()
            && self.triggers.is_none()
            && self.action_summary.is_none()
            && self.entity_kind.is_none()
            && self.canonical_name.is_none()
            && self.alternatives_rejected.is_none()
            && self.constraint_text.is_none()
            && self.enforcement_level.is_none()
    }
}

/// Flat user-context fields carried by `GraphRecord::Node`.
///
/// The payload is on the heap, and absent when no field is populated. Only
/// user-context records populate it, and held inline it was a fifth of every
/// record in memory, edges included: a reader of a whole store paid 768 bytes
/// a record for it.
///
/// It reads as a [`UserContextPayload`] either way, and the JSON is the same.
#[derive(Debug, Clone, Default)]
pub struct UserContextFields(Option<Box<UserContextPayload>>);

/// What [`UserContextFields`] reads as when no field is populated.
static EMPTY_USER_CONTEXT: UserContextPayload = UserContextPayload::empty();

impl UserContextFields {
    /// Empty user-context field set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(None)
    }
}

impl From<UserContextPayload> for UserContextFields {
    fn from(payload: UserContextPayload) -> Self {
        Self((!payload.is_empty()).then(|| Box::new(payload)))
    }
}

impl std::ops::Deref for UserContextFields {
    type Target = UserContextPayload;

    fn deref(&self) -> &UserContextPayload {
        self.0.as_deref().unwrap_or(&EMPTY_USER_CONTEXT)
    }
}

impl std::ops::DerefMut for UserContextFields {
    fn deref_mut(&mut self) -> &mut UserContextPayload {
        self.0.get_or_insert_with(Box::default)
    }
}

/// Compares the fields: an allocated payload with no field populated equals
/// an absent one.
impl PartialEq for UserContextFields {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for UserContextFields {}

impl Serialize for UserContextFields {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        (**self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for UserContextFields {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        UserContextPayload::deserialize(deserializer).map(Self::from)
    }
}

impl schemars::JsonSchema for UserContextFields {
    fn inline_schema() -> bool {
        UserContextPayload::inline_schema()
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "UserContextFields".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        UserContextPayload::json_schema(generator)
    }
}

/// Resolution status carried by labeled `CALLS` edges (issues #152/#134).
///
/// Emitted by the deterministic repo-wide cross-file resolution pass (issue
/// #152) and by the same-file labeling pass over per-file `CALLS` edges
/// backed by Tree-sitter call sites (issue #134). Both slices label call
/// edges through one field:
///
/// - `resolved` — the call site's name (plus any syntactic path/receiver
///   narrowing) matched exactly one in-repo definition, and the call site
///   pins its callee to in-repo code: a bare or path call, a `self.m()`
///   call, or a receiver whose type is provably a unique local type or a
///   local trait declaring the method (issue #589).
/// - `ambiguous` — the name matched two or more in-repo definitions, or one
///   in-repo method behind a receiver of unproven type (`s.as_bytes()`,
///   which may be a method of a type outside the graph, issue #589); an edge
///   is emitted to every candidate, each labeled `ambiguous`.
/// - `unresolved` — no in-repo definition matched; the edge targets a
///   `Diagnostic` node recording the callee, never an invented symbol.
/// - `unresolved_dispatch` — the call site is a trait-dispatch call (a
///   `dyn Trait` or `T: Trait` receiver, issue #267) whose target set could
///   not be reduced to a concrete in-crate symbol. Like `unresolved`, the
///   edge targets a `Diagnostic` marker — named `unresolved_dispatch:
///   Trait::method` and carrying the call-site span — never an invented
///   symbol. It is a TYPED sibling of `unresolved` (the weakest signal in the
///   ordering) so query lanes can enumerate dispatch boundaries exactly
///   instead of lumping them with ordinary misses.
///
/// Adding this optional field is additive per
/// `docs/schema/schema-versioning.md`; legacy edges simply lack it.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CallResolution {
    /// Exactly one in-repo definition matched a call site that pins its
    /// callee to in-repo code.
    Resolved,
    /// Two or more in-repo definitions matched, or one matched behind a
    /// receiver of unproven type (issue #589); all candidates carry edges.
    Ambiguous,
    /// No in-repo definition matched; the target is a `Diagnostic` marker.
    Unresolved,
    /// A trait-dispatch call site with no reducible in-crate target; the
    /// target is a typed `unresolved_dispatch: Trait::method` marker.
    UnresolvedDispatch,
}

impl CallResolution {
    /// Returns the serialized resolution status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Ambiguous => "ambiguous",
            Self::Unresolved => "unresolved",
            Self::UnresolvedDispatch => "unresolved_dispatch",
        }
    }

    /// Parses a resolution status from its wire string. Returns `None` for
    /// unknown values.
    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "resolved" => Some(Self::Resolved),
            "ambiguous" => Some(Self::Ambiguous),
            "unresolved" => Some(Self::Unresolved),
            "unresolved_dispatch" => Some(Self::UnresolvedDispatch),
            _ => None,
        }
    }
}

/// Resolution class of one backtrace stack frame against the code graph
/// (issue #322). Modeled on [`CallResolution`]: a frame handle is never
/// silently bound to an invented target.
///
/// The value set is **closed and stable**:
///
/// - `resolved` — the frame's `file:line` (or its module-path name) matched
///   exactly one in-repo `Symbol`; the `FRAME_RESOLVES_TO` edge targets it.
/// - `ambiguous` — two or more in-repo `Symbol`s matched; every candidate
///   carries its own edge and no candidate is silently chosen.
/// - `path_only` — the frame's file exists in the graph but no enclosing
///   symbol contains the line (e.g. an optimized-out or macro-generated
///   frame); the edge targets the `File` node.
/// - `unresolved` — the frame names a repo-relative path that is absent from
///   the resolved view (deleted or renamed since the log); the edge targets a
///   `Diagnostic` node carrying the redacted frame text, never an invented
///   symbol.
///
/// Frames into the standard library or a dependency are classified `external`
/// in a per-signature tally and mint **no** edge, so `external` is not a member
/// of this on-edge enum.
///
/// Adding this optional edge field is additive per
/// `docs/schema/schema-versioning.md`; legacy edges simply lack it.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FrameResolution {
    /// Exactly one in-repo `Symbol` matched the frame.
    Resolved,
    /// Two or more in-repo `Symbol`s matched; all candidates carry edges.
    Ambiguous,
    /// The frame's file exists but no enclosing symbol contains the line; the
    /// edge targets the `File` node.
    PathOnly,
    /// The frame names a repo path absent from the resolved view; the edge
    /// targets a `Diagnostic` marker.
    Unresolved,
}

impl FrameResolution {
    /// Returns the serialized resolution status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Ambiguous => "ambiguous",
            Self::PathOnly => "path_only",
            Self::Unresolved => "unresolved",
        }
    }

    /// Parses a frame-resolution status from its wire string. Returns `None`
    /// for unknown values.
    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "resolved" => Some(Self::Resolved),
            "ambiguous" => Some(Self::Ambiguous),
            "path_only" => Some(Self::PathOnly),
            "unresolved" => Some(Self::Unresolved),
            _ => None,
        }
    }
}

/// Correlation basis of an `EMITTED_DURING` evidence-link edge (issue #323).
///
/// An `EMITTED_DURING` edge runs `ErrorSignature` → the agent run / command that
/// produced it. Every such edge MUST carry exactly one basis from this **closed,
/// stable** set — no edge is ever emitted without a documented basis:
///
/// - `content_hash_join` — the `LogSource` the signature was `CAPTURED_FROM`
///   carries a `source_artifact_hash` equal to a `CommandRun`'s captured
///   stdout/stderr `OutputHandle.hash`. This is exact BLAKE3 byte equality: the
///   log artifact *is* that command's output, so the join is deterministic and
///   inherently within one repository. Edges of this basis carry confidence
///   `1.0`.
/// - `temporal_correlation` — the signature's representative valid time falls
///   inside an `AgentRun` / `AgentTurn` execution window (within the configured
///   tolerance) for the **same repository**. This is a *correlation lead, never
///   causation*: overlapping in time is not proof the run produced the error.
///   Edges of this basis carry a lower confidence (`0.5`), and overlapping runs
///   each mint their own edge — no single winner is silently chosen.
///
/// Adding this optional edge field is additive per
/// `docs/schema/schema-versioning.md`; legacy edges simply lack it.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CorrelationBasis {
    /// The signature's `LogSource` artifact hash equals a `CommandRun` output
    /// handle hash (exact BLAKE3 byte equality). Confidence `1.0`.
    ContentHashJoin,
    /// The signature's valid time falls inside a same-repository run window.
    /// A correlation lead, never causation. Confidence `0.5`.
    TemporalCorrelation,
}

impl CorrelationBasis {
    /// Returns the serialized correlation basis.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContentHashJoin => "content_hash_join",
            Self::TemporalCorrelation => "temporal_correlation",
        }
    }

    /// The documented confidence constant carried by an edge of this basis.
    #[must_use]
    pub const fn confidence(self) -> &'static str {
        match self {
            Self::ContentHashJoin => "1.0",
            Self::TemporalCorrelation => "0.5",
        }
    }

    /// Parses a correlation basis from its wire string. Returns `None` for
    /// unknown values.
    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "content_hash_join" => Some(Self::ContentHashJoin),
            "temporal_correlation" => Some(Self::TemporalCorrelation),
            _ => None,
        }
    }
}

/// One structured backtrace stack frame captured from a runtime log
/// (issues #319/#320/#322).
///
/// Redaction-safe by construction: `module_path` and `file_path` pass through
/// the v1 redaction policy at capture time and `file_path` is normalized to a
/// repository-relative form (or a generalized external-toolchain form) so no
/// absolute host path or username enters the graph. Frames are **non-identity**:
/// they never participate in the `ErrorSignature` record-ID hash preimage.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct StackFrame {
    /// Zero-based position of the frame in the captured backtrace.
    pub frame_index: u32,
    /// Redacted `module::path` of the frame, when the backtrace named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_path: Option<String>,
    /// Redacted, repo-relative (or generalized external) file path, when the
    /// backtrace named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    /// One-based source line named by the frame, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// Declares [`GraphRecord`] once and derives from the same field lists one
/// private `Deserialize` struct per variant, so reading a record never buffers
/// it.
///
/// A derived internally tagged enum (`#[serde(tag = "record_type")]`) cannot
/// pick a variant before it has seen the tag, so serde first copies the whole
/// record into its private `Content` tree and then decodes the variant from
/// that copy: every string is allocated twice and every value visited twice.
/// Every writer in this crate serializes the tag first (serde writes an
/// internal tag before the fields), so [`GraphRecord::from_json_str`] reads
/// the first key and, when it is the tag, decodes the rest of the map
/// straight into the variant's field struct. `GraphRecord`'s `Deserialize`
/// itself stays the derived internally tagged decoding (`GraphRecordTagged`,
/// over the same field structs), and is the fallback for every line the
/// tag-first path does not accept.
///
/// The variant's field struct is named after the variant in parentheses
/// (`Node(NodeFields) { .. }`); the enum itself is emitted unchanged.
macro_rules! graph_record_with_field_structs {
    (
        $(#[$enum_meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident($fields:ident) {
                    $(
                        $(#[$field_meta:meta])*
                        $field:ident : $field_ty:ty
                    ),* $(,)?
                }
            ),* $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        $vis enum $name {
            $(
                $(#[$variant_meta])*
                $variant {
                    $(
                        $(#[$field_meta])*
                        $field: $field_ty,
                    )*
                },
            )*
        }

        $(
            /// The fields of one record variant, decoded without buffering.
            #[derive(Deserialize)]
            struct $fields {
                $(
                    $(#[$field_meta])*
                    $field: $field_ty,
                )*
                /// A second `record_type` key: refused, as the derived
                /// internally tagged enum refuses it.
                #[serde(
                    default,
                    rename = "record_type",
                    deserialize_with = "refuse_duplicate_record_type"
                )]
                #[allow(dead_code)]
                duplicate_record_type: (),
            }

            impl From<$fields> for $name {
                fn from(fields: $fields) -> Self {
                    Self::$variant {
                        $($field: fields.$field,)*
                    }
                }
            }
        )*

        /// The derived internally tagged decoding of [`GraphRecord`], for
        /// any record whose first key is not the tag.
        // Same shape as `GraphRecord`, which allows the same lint.
        #[allow(clippy::large_enum_variant)]
        #[derive(Deserialize)]
        #[serde(tag = "record_type", rename_all = "snake_case")]
        enum GraphRecordTagged {
            $($variant($fields),)*
        }

        impl From<GraphRecordTagged> for $name {
            fn from(tagged: GraphRecordTagged) -> Self {
                match tagged {
                    $(GraphRecordTagged::$variant(fields) => fields.into(),)*
                }
            }
        }

        /// The `record_type` tag values, decoded as the derived enum decodes
        /// its tag (a variant identifier: name or index).
        #[derive(Deserialize)]
        #[serde(variant_identifier, rename_all = "snake_case")]
        pub(crate) enum GraphRecordTag {
            $($variant,)*
        }

        impl<'de> Deserialize<'de> for $name {
            /// The derived internally tagged decoding, unchanged: any shape,
            /// any source (`serde_json::from_value` included).
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                GraphRecordTagged::deserialize(deserializer).map(Into::into)
            }
        }

        impl<'de> Deserialize<'de> for TagFirstRecord {
            /// Decodes a record whose first key is `record_type` without
            /// buffering it; refuses any other shape, so the caller can fall
            /// back to the derived decoding ([`GraphRecord::from_json_str`]).
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct TagFirstVisitor;

                impl<'de> serde::de::Visitor<'de> for TagFirstVisitor {
                    type Value = TagFirstRecord;

                    fn expecting(
                        &self,
                        formatter: &mut std::fmt::Formatter<'_>,
                    ) -> std::fmt::Result {
                        formatter.write_str("a graph record whose first key is record_type")
                    }

                    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
                    where
                        A: serde::de::MapAccess<'de>,
                    {
                        if map.next_key::<FirstKeyIsTag>()?.is_none_or(|key| !key.0) {
                            return Err(serde::de::Error::custom("record_type is not the first key"));
                        }
                        let tag: GraphRecordTag = map.next_value()?;
                        let rest = serde::de::value::MapAccessDeserializer::new(map);
                        let record = match tag {
                            $(GraphRecordTag::$variant => $fields::deserialize(rest)?.into(),)*
                        };
                        Ok(TagFirstRecord(record))
                    }
                }

                deserializer.deserialize_map(TagFirstVisitor)
            }
        }
    };
}

graph_record_with_field_structs! {
/// One JSONL graph record.
// Node carries 12 optional provenance strings for agent-memory nodes.
// These are None for all code-graph nodes, so the memory cost is only
// paid by agent-memory records that actually populate them.
#[allow(clippy::large_enum_variant)]
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize)]
#[serde(tag = "record_type", rename_all = "snake_case")]
pub enum GraphRecord {
    /// A graph node.
    Node(NodeFields) {
        /// Stable record ID.
        id: String,
        /// Node kind.
        kind: NodeKind,
        /// Schema version that produced the record.
        schema_version: u32,
        /// Repository-relative path for file-backed records.
        #[serde(skip_serializing_if = "Option::is_none")]
        repo_relative_path: Option<String>,
        /// Source span for syntax-backed records.
        #[serde(skip_serializing_if = "Option::is_none")]
        span: Option<SourceSpan>,
        /// Human-readable node name.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Language for syntax-backed records.
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        /// Language-specific symbol category.
        #[serde(skip_serializing_if = "Option::is_none")]
        symbol_kind: Option<String>,
        /// Source-order ordinal scoped to `(repo_relative_path, symbol_kind, name)`.
        ///
        /// Present on `Symbol` nodes. This is an identity component for symbols,
        /// but `span` is not; see `docs/adr/0004-symbol-identity.md`.
        ///
        /// Also present on a `Module` or `Import` node that repeats an earlier
        /// one in its file, where it is at least 1; see
        /// `docs/adr/0019-repeated-import-and-module-identity.md`.
        #[serde(skip_serializing_if = "Option::is_none")]
        disambiguator: Option<u64>,
        // ── Declaration-surface fields (issues #124 / #213 / #257) ────────────
        /// Declaration visibility class for `Symbol` nodes (and Rust `Module`
        /// nodes, issue #213), drawn from the closed set `public` / `crate` /
        /// `restricted` / `private`. Additive per
        /// `docs/schema/schema-versioning.md §2`; never an identity input.
        #[serde(skip_serializing_if = "Option::is_none")]
        visibility: Option<String>,
        /// Normalized declaration header for `Symbol` nodes: item keyword
        /// through the end of the parameter list / return type / where-clause
        /// for callables (or the item header for type-defining items), with the
        /// body excluded and interior whitespace collapsed deterministically.
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// Doc-comment text (`///`, `/** */`, or `#[doc = "..."]`) after
        /// passing through redaction policy v1. Present on `Symbol` nodes
        /// (issue #124) and on Rust `Import` nodes when a doc comment sits at
        /// a `pub use` re-export site (issue #257) — consumers and validators
        /// MUST preserve the field on both kinds. Omitted entirely when the
        /// item has no doc comment — never an empty string.
        #[serde(skip_serializing_if = "Option::is_none")]
        doc: Option<String>,
        // ── Panic-risk call-site fields (issue #223) ──────────────────────────
        /// Production-vs-test context class for `PanicRiskSite` nodes, drawn
        /// from the closed set `production` / `test`. Absent on all other node
        /// kinds. Additive per `docs/schema/schema-versioning.md §2`; never an
        /// identity input.
        #[serde(skip_serializing_if = "Option::is_none")]
        call_context: Option<String>,
        // ── Debt-comment marker fields (issue #218) ───────────────────────────
        /// Trimmed single-line note text following the marker token on
        /// `DebtMarker` nodes, after passing through redaction policy v1.
        /// Absent on all other node kinds. Additive per
        /// `docs/schema/schema-versioning.md §2`; never an identity input.
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<ThinText>,
        // ── Body content signature (issue #206) ───────────────────────────────
        /// Compact BLAKE3 handle over the normalized source body of nodes whose
        /// display `summary` is name-only, so a body change with an unchanged
        /// name/path is still content-detectable by evidence-freshness drift
        /// (issue #206). Present on Rust `Module` and `Import` nodes; absent on
        /// every other kind, whose `summary` already embeds the body. Additive
        /// per `docs/schema/schema-versioning.md §2`; never an identity input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_signature: Option<String>,
        // ── Route-annotation facts (issue #445) ───────────────────────────────
        /// Routing attributes (`#[get("/path")]`, `#[post("/path")]`, …)
        /// captured on a handler `Symbol` node: each entry pairs the HTTP method
        /// (the uppercased attribute name) with the first string-literal path in
        /// the attribute. A handler may carry several method attributes, so this
        /// is a vector. Absent on nodes with no routing attribute. Additive per
        /// `docs/schema/schema-versioning.md §2`; never an identity input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<Vec<RouteAnnotation>>,
        // ── Deprecation facts (issue #249) ──────────────────────────────────
        /// `#[deprecated]` attribute facts on a `Symbol` node (issue #249):
        /// presence means the item carried the attribute; `since` and `note`
        /// carry its verbatim bounded payloads (absent when the attribute did
        /// not carry them — never synthesized). Additive per
        /// `docs/schema/schema-versioning.md §2`; never an identity input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deprecated: Option<DeprecationMark>,
        // ── Lint-suppression facts (issue #227) ───────────────────────────
        /// `#[allow(...)]` / `#![allow(...)]` suppression facts on a
        /// `LintSuppression` node (issue #227): presence means an allow
        /// attribute was detected over the Tree-sitter attribute AST; the
        /// payload carries the sorted lint names, the closed attribute
        /// scope, and the adjacent justification-comment signal. Additive
        /// per `docs/schema/schema-versioning.md §2`; never an identity
        /// input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lint_suppression: Option<LintSuppressionFacts>,
        // ── Conditional-compilation gate facts (issue #190) ───────────────
        /// Normalized `#[cfg(...)]` / `#[cfg_attr(...)]` predicates lexically
        /// gating a `Symbol`, `Module`, or `File` node (issue #190). Each
        /// entry is the predicate text exactly as written in source (interior
        /// whitespace collapsed) — never evaluated, satisfied, or expanded.
        /// Entries run outermost gate first: the file's `#![cfg(...)]` inner
        /// attributes, then enclosing gated items/modules, then the item's
        /// own attributes. The item's effective compilation gate is the
        /// conjunction of the `#[cfg(...)]` entries; a `#[cfg_attr(pred, …)]`
        /// entry records the predicate gating that attribute's application
        /// (not the item's compilation) so conditional-compilation facts are
        /// never silently dropped — see `docs/cli/query.md` for the full
        /// composition rule. Absent when the item carries no gate — never a
        /// fabricated `true`, never an empty vector. A
        /// `TrustClass::SourceDerived` code-graph fact drawn from the AST —
        /// no agent-authored confidence. Additive per
        /// `docs/schema/schema-versioning.md` §2; never an identity input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cfg: Option<Vec<String>>,
        // ── Entry-point facts (issue #240) ────────────────────────────────
        /// Non-call entry-point facts on a `Symbol` node (issue #240):
        /// presence means the item is a recognized non-call entry point — a
        /// `#[test]` / `#[bench]` harness entry, an FFI export
        /// (`#[no_mangle]` / `#[export_name]`), or a binary-crate `fn main`.
        /// The mark's *presence* is the fact; the closed `kind` vocabulary
        /// names which one. Additive per `docs/schema/schema-versioning.md`
        /// §2 and never an identity input: stamping entry-point facts never
        /// moves a record ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_point: Option<EntryPointMark>,
        // ── Test-vs-production role facts (issue #238) ───────────────────────
        /// Deterministic test-vs-production classification of a `Symbol` or
        /// `File` node (issue #238): `Test` when the item carries a
        /// test-family attribute (`#[test]`, `#[tokio::test]`, `#[bench]`,
        /// …), sits inside a `#[cfg(test)]`-gated module, or lives under a
        /// top-level `tests/` or `benches/` root; `Production` otherwise. A
        /// `TrustClass::SourceDerived` code-graph fact drawn from the AST and
        /// the file path — no agent-authored confidence. Additive per
        /// `docs/schema/schema-versioning.md` §2; never an identity input.
        /// Absent on records produced before issue #238 (unknown, never
        /// fabricated) and on node kinds outside the code-graph domain.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<SymbolRole>,
        // ── Structural complexity facts (issue #162) ─────────────────────
        /// Deterministic structural complexity score for Rust callable
        /// `Symbol` nodes (`function` / `method` / `test` symbol kinds,
        /// issue #162): 1 plus one per decision point in the item's own
        /// body (`if` / `else if`, `for`, `while`, `loop`, each `match`
        /// arm, each `?`, each `&&`, each `||`). Closure bodies count
        /// toward the enclosing callable; nested `fn` items get their own
        /// symbol and are not counted. Signature-only items (no body) score
        /// the minimum 1. A `TrustClass::SourceDerived` code fact — no
        /// agent-authored confidence. Additive per
        /// `docs/schema/schema-versioning.md` §2; never an identity input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        complexity: Option<u32>,
        // ── Owning-Cargo-package attribution (issue #117) ─────────────────────
        /// The Cargo package that owns this code fact, resolved from the
        /// NEAREST ENCLOSING `Cargo.toml`, together with that manifest's
        /// repo-relative path. Present on every path-bearing code-graph node
        /// (`carries_crate_attribution` in `src/crate_attribution.rs` is the
        /// exhaustive classifier); absent on repository-scoped and non-code-graph
        /// kinds, and on any record produced before issue #117.
        ///
        /// ABSENT means attribution is UNKNOWN (a pre-#117 producer); a present
        /// value with `status: unattributed` means it was computed and there is
        /// provably no owning package. The two are never conflated.
        ///
        /// Additive per `docs/schema/schema-versioning.md §2`; never an identity
        /// input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crate_attribution: Option<CrateAttribution>,
        /// Git and bitemporal provenance for history-backed records.
        #[serde(skip_serializing_if = "Option::is_none")]
        temporal: Option<Shared<TemporalMetadata>>,
        /// Semantic drift details for drift marker nodes.
        #[serde(skip_serializing_if = "Option::is_none")]
        semantic_drift: Option<Box<SemanticDriftMetadata>>,
        /// Evidence citations for agent-memory nodes.
        #[serde(skip_serializing_if = "Option::is_none")]
        evidence_links: Option<Vec<EvidenceLink>>,
        /// Identity payload for `Repository` nodes; absent on all other kinds.
        #[serde(skip_serializing_if = "Option::is_none")]
        repository_identity: Option<Box<RepositoryIdentityPayload>>,
        /// Source-snapshot identity for `Repository` nodes (issue #82); absent on
        /// all other kinds and on stores produced before snapshot stamping.
        #[serde(skip_serializing_if = "Option::is_none")]
        source_snapshot: Option<Box<SourceSnapshotPayload>>,
        /// Declared-dependency payload for `DependencyDeclaration` nodes
        /// (issue #180); absent on all other kinds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dependency: Option<Box<DependencyDeclarationPayload>>,
        /// Log-signature payload for the four log-domain node kinds
        /// (`LogSource`, `ErrorSignature`, `LogEvent`, `LogOccurrenceBucket`);
        /// absent on all other kinds (issues #319 / #320).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        log: Option<Box<LogPayload>>,
        /// Scan-coverage payload for the single `ScanCoverage` node (issue
        /// #135); absent on all other kinds and on graphs produced before
        /// coverage stamping.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scan_coverage: Option<Box<ScanCoveragePayload>>,
        /// History-replay window payload for the single `HistoryReplayWindow`
        /// node (issue #256); absent on all other kinds and on unwindowed
        /// (full-history) replays.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_replay_window: Option<Box<HistoryReplayWindowPayload>>,
        /// History-replay resume marker for the single `HistoryReplayTip`
        /// node (issue #224); absent on all other kinds and on windowed
        /// replays, which never represent full history and are not valid
        /// resume bases.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_replay_tip: Option<Box<HistoryReplayTipPayload>>,
        /// Per-commit delta marker on the `Commit` nodes of a delta-encoded
        /// `scan-history` graph; absent on all other kinds and on graphs
        /// that repeat the whole tree at every commit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_delta: Option<Box<HistoryDeltaPayload>>,
        /// Embedding-model identity for the semantic `EmbeddingModel` node that
        /// records which model produced a store's queryable vector index (issue
        /// #104); absent on all other kinds and on stores embedded before
        /// identity stamping. Reuses the [`EmbeddingModel`] vocabulary the
        /// semantic-drift schema already defines — no new identity type.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        embedding_model: Option<Box<EmbeddingModel>>,
        // ── Agent-memory provenance fields (absent for code-graph nodes) ─────
        /// Observation body text (Observation nodes).
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<ThinText>,
        /// The decision statement (Decision nodes; issue #191). Additive:
        /// absent on records produced before the IR read it (unknown, never
        /// fabricated).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision_text: Option<ThinText>,
        /// Why the agent made the decision (Decision nodes; issue #191).
        /// Additive: absent on records produced before the IR read it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale_summary: Option<ThinText>,
        /// ID of the record that supersedes this one.
        #[serde(skip_serializing_if = "Option::is_none")]
        superseded_by: Option<ThinText>,
        /// Stable agent identity (agent-authored nodes).
        #[serde(skip_serializing_if = "Option::is_none")]
        agent_id: Option<ThinText>,
        /// Agent kind enum value (agent-authored nodes).
        #[serde(skip_serializing_if = "Option::is_none")]
        agent_kind: Option<ThinText>,
        /// Agent session ID (agent-authored nodes).
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<ThinText>,
        /// Wall-clock time the agent observed the fact (RFC 3339).
        #[serde(skip_serializing_if = "Option::is_none")]
        observed_at: Option<ThinText>,
        /// Transaction time when the write path committed the record (RFC 3339).
        #[serde(skip_serializing_if = "Option::is_none")]
        ingested_at: Option<ThinText>,
        /// Extraction confidence `[0.0, 1.0]` (Observation, Decision, Lesson).
        #[serde(skip_serializing_if = "Option::is_none")]
        confidence: Option<ThinText>,
        /// Artifact path or hash the record was extracted from.
        #[serde(skip_serializing_if = "Option::is_none")]
        source_handle: Option<ThinText>,
        /// Redaction policy version when any field passed through redaction.
        #[serde(skip_serializing_if = "Option::is_none")]
        redaction_policy_version: Option<String>,
        /// Display name of the Git author (present on Commit nodes).
        #[serde(skip_serializing_if = "Option::is_none")]
        author_name: Option<ThinText>,
        /// Email address of the Git author (present on Commit nodes).
        #[serde(skip_serializing_if = "Option::is_none")]
        author_email: Option<ThinText>,
        /// RFC 3339 valid time for current-tree (non-history) scan records.
        /// For history-backed records use `temporal.valid_time` instead.
        #[serde(skip_serializing_if = "Option::is_none")]
        valid_time: Option<String>,
        /// Source of the `valid_time` field for current-tree records.
        /// For history-backed records see `temporal.valid_time_source`.
        #[serde(skip_serializing_if = "Option::is_none")]
        valid_time_source: Option<String>,
        // ── Project-domain fields (docs/schema/project-graph.md) ─────────────
        /// Stable entity ID within the project domain across mutations.
        #[serde(skip_serializing_if = "Option::is_none")]
        entity_id: Option<ThinText>,
        /// Task title.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<ThinText>,
        /// Redacted body handle for task body text.
        #[serde(skip_serializing_if = "Option::is_none")]
        body_handle: Option<Box<OutputHandle>>,
        /// Project task source kind.
        #[serde(skip_serializing_if = "Option::is_none")]
        source_kind: Option<ThinText>,
        /// Record ID of the `ExternalLink` carrying the source-system handle.
        #[serde(skip_serializing_if = "Option::is_none")]
        source_external_link_id: Option<ThinText>,
        /// Opaque assignee identifiers.
        #[serde(skip_serializing_if = "Option::is_none")]
        assignees: Option<Vec<String>>,
        /// Project labels.
        #[serde(skip_serializing_if = "Option::is_none")]
        labels: Option<Vec<String>>,
        /// Project priority enum value.
        #[serde(skip_serializing_if = "Option::is_none")]
        priority: Option<ThinText>,
        /// Owning `Task` record ID for an `AcceptanceCriterion`.
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_task_id: Option<ThinText>,
        /// Position within the parent task's AC list.
        #[serde(skip_serializing_if = "Option::is_none")]
        ordinal: Option<u32>,
        /// Optional verification-domain record that closed an AC.
        #[serde(skip_serializing_if = "Option::is_none")]
        verification_link_id: Option<ThinText>,
        // ── GitHub PR-promoted fields (issue #333; consumed by #334/#338) ────
        // Optional first-class flat fields promoted from the redacted body blob
        // so queries/joins/citations can reach them. Set only on PR-derived
        // Tasks (`source_kind = github_pr`); absent on issue Tasks. Plaintext
        // query substrate per `docs/schema/import-github.md` §8; never redacted.
        /// Head (source-branch) commit SHA of a pull request.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        head_sha: Option<ThinText>,
        /// Head (source-branch) ref name of a pull request.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        head_ref: Option<ThinText>,
        /// Base (target-branch) ref name of a pull request.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        base_ref: Option<ThinText>,
        /// Merge commit SHA of a pull request; `Some` only when merged.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        merge_commit_sha: Option<ThinText>,
        /// Merge timestamp (recorded string form); `Some` means merged.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        merged_at: Option<ThinText>,
        /// Draft flag of a pull request.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        draft: Option<bool>,
        /// External system enum value for `ExternalLink`.
        #[serde(skip_serializing_if = "Option::is_none")]
        system: Option<ThinText>,
        /// Canonical URL or `file://` path for `ExternalLink`.
        #[serde(skip_serializing_if = "Option::is_none")]
        url: Option<ThinText>,
        /// Source-system-native ID for `ExternalLink`.
        #[serde(skip_serializing_if = "Option::is_none")]
        system_native_id: Option<ThinText>,
        /// VCS remote when applicable.
        #[serde(skip_serializing_if = "Option::is_none")]
        repository_remote: Option<ThinText>,
        /// RFC3339 timestamp when an importer first saw this external handle.
        #[serde(skip_serializing_if = "Option::is_none")]
        discovered_at: Option<ThinText>,
        /// RFC3339 store transaction time for project-domain mutations.
        #[serde(skip_serializing_if = "Option::is_none")]
        transaction_time: Option<ThinText>,
        /// Agent-facing summary.
        summary: String,
        // ── Importer provenance fields (absent for non-imported records) ─────
        /// Domain identifier (`"agent_memory"`, `"codegraph"`).
        #[serde(skip_serializing_if = "Option::is_none")]
        domain: Option<ThinText>,
        /// Importer identity for trajectory-imported records (e.g. `"traj-importer"`).
        #[serde(skip_serializing_if = "Option::is_none")]
        importer_id: Option<ThinText>,
        /// Importer version string (e.g. `"0.1.0"`).
        #[serde(skip_serializing_if = "Option::is_none")]
        importer_version: Option<ThinText>,
        /// Repo-relative or fixture-relative path to the raw source artifact.
        #[serde(skip_serializing_if = "Option::is_none")]
        source_artifact_path: Option<ThinText>,
        /// BLAKE3 hex hash of the raw source artifact bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        source_artifact_hash: Option<ThinText>,
        // ── Record-type-specific fields (M2 trajectory import) ───────────────
        /// Patch validation status for `PatchArtifact` records.
        #[serde(skip_serializing_if = "Option::is_none")]
        patch_status: Option<ThinText>,
        /// Git SHA the patch was authored against, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        base_commit: Option<ThinText>,
        /// Reason `base_commit` is absent.
        #[serde(skip_serializing_if = "Option::is_none")]
        unknown_base_reason: Option<ThinText>,
        /// Repo-relative files touched by the patch.
        #[serde(skip_serializing_if = "Option::is_none")]
        target_files: Option<Vec<String>>,
        /// BLAKE3 hash of the raw patch bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        patch_bytes_hash: Option<ThinText>,
        /// Raw patch byte length.
        #[serde(skip_serializing_if = "Option::is_none")]
        patch_bytes_size: Option<u64>,
        /// Storage handle for raw patch bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        patch_handle: Option<Box<PatchHandle>>,
        /// Human-readable validation reason, redacted by policy.
        #[serde(skip_serializing_if = "Option::is_none")]
        validation_summary: Option<ThinText>,
        /// `AgentSession` record ID that produced this patch.
        #[serde(skip_serializing_if = "Option::is_none")]
        producer_session_id: Option<ThinText>,
        /// File edit operation kind.
        #[serde(skip_serializing_if = "Option::is_none")]
        edit_kind: Option<ThinText>,
        /// BLAKE3 hash before a file edit.
        #[serde(skip_serializing_if = "Option::is_none")]
        before_hash: Option<ThinText>,
        /// BLAKE3 hash after a file edit.
        #[serde(skip_serializing_if = "Option::is_none")]
        after_hash: Option<ThinText>,
        /// Rename target path for rename edits.
        #[serde(skip_serializing_if = "Option::is_none")]
        rename_to: Option<ThinText>,
        /// Number of hunks in the edit.
        #[serde(skip_serializing_if = "Option::is_none")]
        hunk_count: Option<u32>,
        /// `PatchArtifact` record ID containing this edit's bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        linked_patch_id: Option<ThinText>,
        /// `AgentTurn` record ID associated with this action.
        #[serde(skip_serializing_if = "Option::is_none")]
        linked_turn_id: Option<ThinText>,
        /// Invoked tool name.
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_name: Option<ThinText>,
        /// Producer-classified tool behavior kind.
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_kind: Option<ThinText>,
        /// Redacted one-line argument summary.
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments_summary: Option<ThinText>,
        /// Raw arguments handle.
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments_handle: Option<Box<OutputHandle>>,
        /// Tool output handle for non-verification output.
        #[serde(skip_serializing_if = "Option::is_none")]
        result_handle: Option<Box<OutputHandle>>,
        /// Verification record produced by this tool call.
        #[serde(skip_serializing_if = "Option::is_none")]
        produced_evidence_id: Option<ThinText>,
        /// RFC 3339 tool start time.
        #[serde(skip_serializing_if = "Option::is_none")]
        started_at: Option<ThinText>,
        /// RFC 3339 tool finish time; absent when interrupted.
        #[serde(skip_serializing_if = "Option::is_none")]
        finished_at: Option<ThinText>,
        /// Failure classification for `Failure` records: `"command_failure"`, `"patch_invalid"`, etc.
        #[serde(skip_serializing_if = "Option::is_none")]
        failure_kind: Option<ThinText>,
        /// Shell exit code for `CommandRun` records.
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
        /// Zero-based turn index within an `AgentRun` for `AgentTurn` records.
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_index: Option<u64>,
        // ── Verification-domain fields (docs/schema/verification.md) ─────────
        /// Standard output handle for verification-domain `CommandRun` records.
        #[serde(skip_serializing_if = "Option::is_none")]
        stdout_handle: Option<Box<OutputHandle>>,
        /// Standard error handle for verification-domain `CommandRun` records.
        #[serde(skip_serializing_if = "Option::is_none")]
        stderr_handle: Option<Box<OutputHandle>>,
        /// Evidence quality enum for verification-domain records:
        /// `verbatim`, `summarized`, or `referenced_only`.
        #[serde(skip_serializing_if = "Option::is_none")]
        evidence_quality: Option<ThinText>,
        /// RFC 3339 timestamp when the evidence was produced (verification domain).
        #[serde(skip_serializing_if = "Option::is_none")]
        executed_at: Option<ThinText>,
        /// Verification kind for `Verification` umbrella records:
        /// `test_run`, `command_run`, `ci_status`, etc.
        #[serde(skip_serializing_if = "Option::is_none")]
        verification_kind: Option<ThinText>,
        /// Pass/fail status for verification-domain records:
        /// `passed`, `failed`, `errored`, `skipped`, or `inconclusive`.
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<ThinText>,
        // ── GitHub project.Review fields (docs/schema/import-github.md §6) ────
        /// Review kind for `project.Review` records imported from GitHub:
        /// `issue_comment`, `pr_review`, or `pr_review_comment`.
        #[serde(skip_serializing_if = "Option::is_none")]
        review_kind: Option<ThinText>,
        /// PR review summary state for `pr_review` records:
        /// `approved`, `changes_requested`, `commented`, `dismissed`, or `pending`.
        #[serde(skip_serializing_if = "Option::is_none")]
        review_state: Option<ThinText>,
        /// Parent review-comment record ID for threaded `pr_review_comment`
        /// records (`in_reply_to_id` chain); absent on thread roots.
        #[serde(skip_serializing_if = "Option::is_none")]
        in_reply_to_id: Option<ThinText>,
        /// Author login for GitHub-sourced records. Plaintext query substrate
        /// per `docs/schema/import-github.md` §8; never redacted.
        #[serde(skip_serializing_if = "Option::is_none")]
        author: Option<ThinText>,
        /// Redacted diff-hunk handle for `pr_review_comment` records.
        #[serde(skip_serializing_if = "Option::is_none")]
        diff_hunk_handle: Option<Box<OutputHandle>>,
        /// Diff side for `pr_review_comment` records: `LEFT` (old file) or
        /// `RIGHT` (new file). Disambiguates the source location a path/line
        /// pair refers to. Plaintext query substrate; never redacted.
        #[serde(skip_serializing_if = "Option::is_none")]
        review_side: Option<ThinText>,
        /// Commit SHA the review was anchored to for `pr_review` and
        /// `pr_review_comment` records — the GitHub payload's `commit_id`, the
        /// exact commit the reviewer looked at (issue #334). Populated whenever
        /// the payload carries `commit_id`, with no `merged_at`-style gate: a
        /// review commit is a real observed commit, not a throwaway test-merge.
        /// Absent on `issue_comment` reviews (general PR-conversation comments
        /// are not anchored to a commit). Plaintext query substrate per
        /// `docs/schema/import-github.md` §8 (the plaintext-SHA carve-out);
        /// never redacted. Legacy records lacking the field deserialize to
        /// `None`.
        #[serde(skip_serializing_if = "Option::is_none")]
        review_commit_sha: Option<ThinText>,
        /// Source system for an `ExternalIdentity` node (issue #335). Always
        /// `"github"` for importer-minted identities; the identity's `author`
        /// field carries the login. Together `(identity_system, author)` are the
        /// node's stable-identity parts. No email, display name, avatar, or
        /// profile URL is ever stored. Plaintext query substrate per
        /// `docs/schema/import-github.md` §8 (the author-login carve-out); never
        /// redacted. Legacy records lacking the field deserialize to `None`.
        #[serde(skip_serializing_if = "Option::is_none")]
        identity_system: Option<ThinText>,
        /// Transition kind for a `ReviewStateTransition` node (issue #336). One
        /// of the closed set `review_dismissed` / `review_requested` /
        /// `review_request_removed`, sourced from a GitHub PR-timeline event.
        /// A `ReviewStateTransition` is an append-only history record: the
        /// current `review_state` on a `Review` is a last-write-wins summary,
        /// while each state TRANSITION is preserved here so a dismissal never
        /// erases that an approval once existed. Plaintext query substrate (the
        /// event kind is a closed vocabulary, never free text); never redacted.
        /// The actor login rides in `author`; the timeline event id in
        /// `system_native_id`; the dismissal message (when present) is redacted
        /// into `body_handle`. Legacy/other-kind records deserialize to `None`.
        #[serde(skip_serializing_if = "Option::is_none")]
        transition_kind: Option<ThinText>,
        /// User-context domain fields, flattened into node JSON.
        #[serde(flatten)]
        user_context: UserContextFields,
        /// Producer identity envelope. `None` for legacy records written before
        /// this field was introduced; see `docs/schema/producer-version.md`.
        #[serde(skip_serializing_if = "Option::is_none")]
        producer: Option<Shared<Producer>>,
    },
    /// A graph edge.
    Edge(EdgeFields) {
        /// Stable record ID.
        id: String,
        /// Schema version that produced the record.
        schema_version: u32,
        /// Edge label.
        label: EdgeLabel,
        /// Source node ID.
        source: String,
        /// Target node ID.
        target: String,
        /// Optional extraction confidence.
        #[serde(skip_serializing_if = "Option::is_none")]
        confidence: Option<String>,
        /// Call resolution status (issues #152/#134); present on `CALLS`
        /// edges emitted by the repo-wide resolution pass and on same-file
        /// `CALLS` edges backed by a Tree-sitter call site, absent elsewhere
        /// (absence means "outside the resolution contract", not "resolved").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolution: Option<CallResolution>,
        /// Backtrace-frame resolution status (issue #322); present only on
        /// `FRAME_RESOLVES_TO` edges minted by `eg resolve-frames`, absent
        /// elsewhere (absence means "outside the frame-resolution contract").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_resolution: Option<FrameResolution>,
        /// Zero-based index of the resolved backtrace frame (issue #322);
        /// present alongside `frame_resolution` on `FRAME_RESOLVES_TO` edges,
        /// absent elsewhere.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_index: Option<u32>,
        /// Correlation basis (issue #323); present only on `EMITTED_DURING`
        /// edges minted by `eg link-logs`, drawn from the closed
        /// [`CorrelationBasis`] set, absent elsewhere. Every `EMITTED_DURING`
        /// edge carries exactly one basis — none is emitted without one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        basis: Option<CorrelationBasis>,
        /// Per-call-site source spans retained from the deduplicated call sites
        /// that produced this edge (issue #462); present only on `CALLS`
        /// edges whose `resolution` is `Resolved`. Each span is interpreted in
        /// the caller (edge `source`) symbol's file. `None` on every other
        /// edge: ambiguous/unresolved `CALLS` edges carry no spans (the #233
        /// fabrication-guard discipline — only provably single-target call
        /// sites may become reference occurrences), and non-`CALLS` edges and
        /// legacy records never carry it. Additive per
        /// `docs/schema/schema-versioning.md`: `#[serde(default,
        /// skip_serializing_if)]`, and never an identity input — the stable
        /// edge ID stays `(label, source, target)` regardless of spans.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_site_spans: Option<Vec<SourceSpan>>,
        /// Struct-literal exhaustiveness marker (issue #443); present only on
        /// `CONSTRUCTS` edges. `Some(true)` when at least one collapsed
        /// construction site is the E0063-breakable exhaustive form (no
        /// `..base` functional-record-update), `Some(false)` when every
        /// collapsed site used `..base`. Absent on every non-`CONSTRUCTS` edge.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_exhaustive: Option<bool>,
        /// Which kind of code declares the `use` lines behind a file-level
        /// `IMPORTS` edge (issue #659); present only on the Rust
        /// `File -> Module|File` import-target edges. Absent on every other
        /// edge, on records written before the field existed, and where a
        /// module-relative production import leaves it undecided: unknown,
        /// never a fabricated `production`. Never an identity input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        import_scope: Option<ImportScope>,
        /// Git and bitemporal provenance for history-backed records.
        #[serde(skip_serializing_if = "Option::is_none")]
        temporal: Option<Shared<TemporalMetadata>>,
        /// Agent-facing summary.
        summary: String,
        /// Producer identity envelope. `None` for legacy records written before
        /// this field was introduced; see `docs/schema/producer-version.md`.
        #[serde(skip_serializing_if = "Option::is_none")]
        producer: Option<Shared<Producer>>,
    },
    /// A deleted graph entity marker emitted by incremental scans.
    Tombstone(TombstoneFields) {
        /// Stable record ID for the tombstone.
        id: String,
        /// Schema version that produced the record.
        schema_version: u32,
        /// ID of the graph entity that no longer exists.
        deleted_id: String,
        /// Agent-facing summary.
        summary: String,
        /// Producer identity envelope. `None` for legacy records written before
        /// this field was introduced; see `docs/schema/producer-version.md`.
        #[serde(skip_serializing_if = "Option::is_none")]
        producer: Option<Shared<Producer>>,
    },
}
}

/// A [`GraphRecord`] decoded by the tag-first path (see
/// [`GraphRecord::from_json_str`]).
struct TagFirstRecord(GraphRecord);

/// Whether a map key is `record_type`, read without allocating.
pub(crate) struct FirstKeyIsTag(pub(crate) bool);

impl<'de> Deserialize<'de> for FirstKeyIsTag {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyVisitor;

        impl serde::de::Visitor<'_> for KeyVisitor {
            type Value = FirstKeyIsTag;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a record field name")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                key: &str,
            ) -> std::result::Result<FirstKeyIsTag, E> {
                Ok(FirstKeyIsTag(key == "record_type"))
            }
        }

        deserializer.deserialize_str(KeyVisitor)
    }
}

impl GraphRecord {
    /// Decodes one JSONL record line, exactly as `serde_json::from_str` would,
    /// without buffering it in the common case.
    ///
    /// Every writer serializes the `record_type` tag first, so this first
    /// tries the tag-first decoding, which goes straight into the variant's
    /// fields. Any line that path does not accept (tag elsewhere, malformed)
    /// is decoded again by the derived internally tagged decoding, so what is
    /// accepted, what is refused and every error message are unchanged.
    ///
    /// # Errors
    ///
    /// The derived decoding's error when the line is not a valid record.
    pub fn from_json_str(line: &str) -> serde_json::Result<Self> {
        match serde_json::from_str::<TagFirstRecord>(line) {
            Ok(TagFirstRecord(record)) => Ok(record),
            Err(_) => serde_json::from_str::<Self>(line),
        }
    }
}

/// Refuses a second `record_type` key in a record whose first key was the
/// tag, with the error the derived internally tagged enum gives.
pub(crate) fn refuse_duplicate_record_type<'de, D>(
    _deserializer: D,
) -> std::result::Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    Err(serde::de::Error::duplicate_field("record_type"))
}

impl GraphRecord {
    /// Returns the stable record ID.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Node { id, .. } | Self::Edge { id, .. } | Self::Tombstone { id, .. } => id,
        }
    }

    /// Returns the node kind name when this record is a node.
    #[must_use]
    pub const fn node_kind_name(&self) -> Option<&'static str> {
        match self {
            Self::Node { kind, .. } => Some(kind.as_str()),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Returns this record's importer `source_kind` attribution: a node's
    /// `source_kind` (e.g. `github_pr`, `github_issue`), or `None` for a node
    /// with no attribution and for every non-node record.
    ///
    /// This is the single classification arm shared by the write path's in-batch
    /// `source_kind` resolution and the offline `eg validate` reviewer-identity
    /// parity check (issue #369), so the two can never drift on how one record's
    /// attribution is read.
    #[must_use]
    pub fn source_kind_ref(&self) -> Option<&str> {
        match self {
            Self::Node { source_kind, .. } => source_kind.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Resolves a record ID's importer `source_kind` within one record batch by
    /// last-write-wins over forward order — equivalently, the first match in
    /// reverse order — the EXACT semantics of the write path's in-batch
    /// `lookup_node_source_kind` reverse scan (`src/memory_rules.rs`).
    ///
    /// The outer `Option` distinguishes "a record with this id exists in the
    /// batch" (`Some`) from "no record with this id" (`None`, which the write path
    /// resolves through its store `read_back` fallback). The inner `Option` is
    /// the matched record's [`source_kind_ref`](Self::source_kind_ref): a
    /// trailing record whose attribution is absent (a node with no `source_kind`,
    /// or any non-node record sharing the id) resolves to `Some(None)` and thus
    /// SHADOWS an earlier attribution — matching the write path exactly (issue #369).
    #[must_use]
    pub fn resolve_source_kind_in_batch<'a>(
        id: &str,
        records: &'a [Self],
    ) -> Option<Option<&'a str>> {
        records
            .iter()
            .rev()
            .find(|record| record.id() == id)
            .map(Self::source_kind_ref)
    }

    /// Returns this record's resolved node kind: a node's [`NodeKind`], or `None`
    /// for every non-node record (an `Edge` or `Tombstone`).
    ///
    /// This is the single classification arm shared by the write path's in-batch
    /// node-kind resolution (`lookup_node_kind`, `src/memory_rules.rs`) and the offline
    /// `eg validate` kind gates (issue #391), so the two can never drift on how
    /// one record's kind is read: a non-node record sharing an id resolves to
    /// `None` and thus shadows an earlier node.
    #[must_use]
    pub const fn node_kind_ref(&self) -> Option<NodeKind> {
        match self {
            Self::Node { kind, .. } => Some(*kind),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Resolves a record ID's node kind within one record batch by last-write-wins
    /// over forward order — equivalently, the first match in reverse order — the
    /// EXACT semantics of the write path's in-batch `lookup_node_kind` reverse scan
    /// (`src/memory_rules.rs`).
    ///
    /// The outer `Option` distinguishes "a record with this id exists in the
    /// batch" (`Some`) from "no record with this id" (`None`, which the write path
    /// resolves through its store `read_back` fallback). The inner `Option` is the
    /// matched record's [`node_kind_ref`](Self::node_kind_ref): a trailing non-node
    /// record sharing the id resolves to `Some(None)` and thus SHADOWS an earlier
    /// node kind — matching the write path exactly (issue #391).
    #[must_use]
    pub fn resolve_node_kind_in_batch(id: &str, records: &[Self]) -> Option<Option<NodeKind>> {
        records
            .iter()
            .rev()
            .find(|record| record.id() == id)
            .map(Self::node_kind_ref)
    }

    /// Creates a graph node record.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub const fn node(
        id: String,
        kind: NodeKind,
        repo_relative_path: Option<String>,
        span: Option<SourceSpan>,
        name: Option<String>,
        summary: String,
    ) -> Self {
        Self::Node {
            id,
            kind,
            schema_version: SCHEMA_VERSION,
            repo_relative_path,
            span,
            name,
            language: None,
            symbol_kind: None,
            disambiguator: None,
            visibility: None,
            signature: None,
            doc: None,
            call_context: None,
            note: None,
            content_signature: None,
            route: None,
            deprecated: None,
            lint_suppression: None,
            cfg: None,
            entry_point: None,
            role: None,
            complexity: None,
            crate_attribution: None,
            temporal: None,
            semantic_drift: None,
            evidence_links: None,
            repository_identity: None,
            source_snapshot: None,
            text: None,
            decision_text: None,
            rationale_summary: None,
            superseded_by: None,
            agent_id: None,
            agent_kind: None,
            session_id: None,
            observed_at: None,
            ingested_at: None,
            confidence: None,
            source_handle: None,
            redaction_policy_version: None,
            author_name: None,
            author_email: None,
            valid_time: None,
            valid_time_source: None,
            entity_id: None,
            title: None,
            body_handle: None,
            source_kind: None,
            source_external_link_id: None,
            assignees: None,
            labels: None,
            priority: None,
            parent_task_id: None,
            ordinal: None,
            verification_link_id: None,
            head_sha: None,
            head_ref: None,
            base_ref: None,
            merge_commit_sha: None,
            merged_at: None,
            draft: None,
            system: None,
            url: None,
            system_native_id: None,
            repository_remote: None,
            discovered_at: None,
            transaction_time: None,
            summary,
            domain: None,
            importer_id: None,
            importer_version: None,
            source_artifact_path: None,
            source_artifact_hash: None,
            patch_status: None,
            base_commit: None,
            unknown_base_reason: None,
            target_files: None,
            patch_bytes_hash: None,
            patch_bytes_size: None,
            patch_handle: None,
            validation_summary: None,
            producer_session_id: None,
            edit_kind: None,
            before_hash: None,
            after_hash: None,
            rename_to: None,
            hunk_count: None,
            linked_patch_id: None,
            linked_turn_id: None,
            tool_name: None,
            tool_kind: None,
            arguments_summary: None,
            arguments_handle: None,
            result_handle: None,
            produced_evidence_id: None,
            started_at: None,
            finished_at: None,
            failure_kind: None,
            exit_code: None,
            turn_index: None,
            stdout_handle: None,
            stderr_handle: None,
            evidence_quality: None,
            executed_at: None,
            verification_kind: None,
            status: None,
            review_kind: None,
            review_state: None,
            in_reply_to_id: None,
            author: None,
            diff_hunk_handle: None,
            review_side: None,
            review_commit_sha: None,
            identity_system: None,
            transition_kind: None,
            dependency: None,
            log: None,
            scan_coverage: None,
            history_replay_window: None,
            history_replay_tip: None,
            history_delta: None,
            embedding_model: None,
            user_context: UserContextFields::empty(),
            producer: None,
        }
    }

    /// Creates a syntax-backed node record with language metadata.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn syntax_node(
        id: String,
        kind: NodeKind,
        repo_relative_path: String,
        span: SourceSpan,
        name: String,
        language: &str,
        summary: String,
    ) -> Self {
        Self::Node {
            id,
            kind,
            schema_version: SCHEMA_VERSION,
            repo_relative_path: Some(repo_relative_path),
            span: Some(span),
            name: Some(name),
            language: Some(language.to_owned()),
            symbol_kind: None,
            disambiguator: None,
            visibility: None,
            signature: None,
            doc: None,
            call_context: None,
            note: None,
            content_signature: None,
            route: None,
            deprecated: None,
            lint_suppression: None,
            cfg: None,
            entry_point: None,
            role: None,
            complexity: None,
            crate_attribution: None,
            temporal: None,
            semantic_drift: None,
            evidence_links: None,
            repository_identity: None,
            source_snapshot: None,
            text: None,
            decision_text: None,
            rationale_summary: None,
            superseded_by: None,
            agent_id: None,
            agent_kind: None,
            session_id: None,
            observed_at: None,
            ingested_at: None,
            confidence: None,
            source_handle: None,
            redaction_policy_version: None,
            author_name: None,
            author_email: None,
            valid_time: None,
            valid_time_source: None,
            entity_id: None,
            title: None,
            body_handle: None,
            source_kind: None,
            source_external_link_id: None,
            assignees: None,
            labels: None,
            priority: None,
            parent_task_id: None,
            ordinal: None,
            verification_link_id: None,
            head_sha: None,
            head_ref: None,
            base_ref: None,
            merge_commit_sha: None,
            merged_at: None,
            draft: None,
            system: None,
            url: None,
            system_native_id: None,
            repository_remote: None,
            discovered_at: None,
            transaction_time: None,
            summary,
            domain: None,
            importer_id: None,
            importer_version: None,
            source_artifact_path: None,
            source_artifact_hash: None,
            patch_status: None,
            base_commit: None,
            unknown_base_reason: None,
            target_files: None,
            patch_bytes_hash: None,
            patch_bytes_size: None,
            patch_handle: None,
            validation_summary: None,
            producer_session_id: None,
            edit_kind: None,
            before_hash: None,
            after_hash: None,
            rename_to: None,
            hunk_count: None,
            linked_patch_id: None,
            linked_turn_id: None,
            tool_name: None,
            tool_kind: None,
            arguments_summary: None,
            arguments_handle: None,
            result_handle: None,
            produced_evidence_id: None,
            started_at: None,
            finished_at: None,
            failure_kind: None,
            exit_code: None,
            turn_index: None,
            stdout_handle: None,
            stderr_handle: None,
            evidence_quality: None,
            executed_at: None,
            verification_kind: None,
            status: None,
            review_kind: None,
            review_state: None,
            in_reply_to_id: None,
            author: None,
            diff_hunk_handle: None,
            review_side: None,
            review_commit_sha: None,
            identity_system: None,
            transition_kind: None,
            dependency: None,
            log: None,
            scan_coverage: None,
            history_replay_window: None,
            history_replay_tip: None,
            history_delta: None,
            embedding_model: None,
            user_context: UserContextFields::empty(),
            producer: None,
        }
    }

    /// Creates a syntax-backed symbol record.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn symbol(
        id: String,
        symbol_kind: &str,
        repo_relative_path: String,
        span: SourceSpan,
        name: String,
        summary: String,
    ) -> Self {
        Self::Node {
            id,
            kind: NodeKind::Symbol,
            schema_version: SCHEMA_VERSION,
            repo_relative_path: Some(repo_relative_path),
            span: Some(span),
            name: Some(name),
            language: Some("rust".to_owned()),
            symbol_kind: Some(symbol_kind.to_owned()),
            disambiguator: Some(0),
            visibility: None,
            signature: None,
            doc: None,
            call_context: None,
            note: None,
            content_signature: None,
            route: None,
            deprecated: None,
            lint_suppression: None,
            cfg: None,
            entry_point: None,
            role: None,
            complexity: None,
            crate_attribution: None,
            temporal: None,
            semantic_drift: None,
            evidence_links: None,
            repository_identity: None,
            source_snapshot: None,
            text: None,
            decision_text: None,
            rationale_summary: None,
            superseded_by: None,
            agent_id: None,
            agent_kind: None,
            session_id: None,
            observed_at: None,
            ingested_at: None,
            confidence: None,
            source_handle: None,
            redaction_policy_version: None,
            author_name: None,
            author_email: None,
            valid_time: None,
            valid_time_source: None,
            entity_id: None,
            title: None,
            body_handle: None,
            source_kind: None,
            source_external_link_id: None,
            assignees: None,
            labels: None,
            priority: None,
            parent_task_id: None,
            ordinal: None,
            verification_link_id: None,
            head_sha: None,
            head_ref: None,
            base_ref: None,
            merge_commit_sha: None,
            merged_at: None,
            draft: None,
            system: None,
            url: None,
            system_native_id: None,
            repository_remote: None,
            discovered_at: None,
            transaction_time: None,
            summary,
            domain: None,
            importer_id: None,
            importer_version: None,
            source_artifact_path: None,
            source_artifact_hash: None,
            patch_status: None,
            base_commit: None,
            unknown_base_reason: None,
            target_files: None,
            patch_bytes_hash: None,
            patch_bytes_size: None,
            patch_handle: None,
            validation_summary: None,
            producer_session_id: None,
            edit_kind: None,
            before_hash: None,
            after_hash: None,
            rename_to: None,
            hunk_count: None,
            linked_patch_id: None,
            linked_turn_id: None,
            tool_name: None,
            tool_kind: None,
            arguments_summary: None,
            arguments_handle: None,
            result_handle: None,
            produced_evidence_id: None,
            started_at: None,
            finished_at: None,
            failure_kind: None,
            exit_code: None,
            turn_index: None,
            stdout_handle: None,
            stderr_handle: None,
            evidence_quality: None,
            executed_at: None,
            verification_kind: None,
            status: None,
            review_kind: None,
            review_state: None,
            in_reply_to_id: None,
            author: None,
            diff_hunk_handle: None,
            review_side: None,
            review_commit_sha: None,
            identity_system: None,
            transition_kind: None,
            dependency: None,
            log: None,
            scan_coverage: None,
            history_replay_window: None,
            history_replay_tip: None,
            history_delta: None,
            embedding_model: None,
            user_context: UserContextFields::empty(),
            producer: None,
        }
    }

    /// Creates a syntax-backed symbol record for any language.
    ///
    /// Prefer this over [`Self::symbol`] when the language and source-order
    /// disambiguator are known at construction time.
    #[must_use]
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn syntax_symbol(
        id: String,
        symbol_kind: &str,
        repo_relative_path: String,
        span: SourceSpan,
        name: String,
        language: &str,
        disambiguator: u64,
        summary: String,
    ) -> Self {
        Self::Node {
            id,
            kind: NodeKind::Symbol,
            schema_version: SCHEMA_VERSION,
            repo_relative_path: Some(repo_relative_path),
            span: Some(span),
            name: Some(name),
            language: Some(language.to_owned()),
            symbol_kind: Some(symbol_kind.to_owned()),
            disambiguator: Some(disambiguator),
            visibility: None,
            signature: None,
            doc: None,
            call_context: None,
            note: None,
            content_signature: None,
            route: None,
            deprecated: None,
            lint_suppression: None,
            cfg: None,
            entry_point: None,
            role: None,
            complexity: None,
            crate_attribution: None,
            temporal: None,
            semantic_drift: None,
            evidence_links: None,
            repository_identity: None,
            source_snapshot: None,
            text: None,
            decision_text: None,
            rationale_summary: None,
            superseded_by: None,
            agent_id: None,
            agent_kind: None,
            session_id: None,
            observed_at: None,
            ingested_at: None,
            confidence: None,
            source_handle: None,
            redaction_policy_version: None,
            author_name: None,
            author_email: None,
            valid_time: None,
            valid_time_source: None,
            entity_id: None,
            title: None,
            body_handle: None,
            source_kind: None,
            source_external_link_id: None,
            assignees: None,
            labels: None,
            priority: None,
            parent_task_id: None,
            ordinal: None,
            verification_link_id: None,
            head_sha: None,
            head_ref: None,
            base_ref: None,
            merge_commit_sha: None,
            merged_at: None,
            draft: None,
            system: None,
            url: None,
            system_native_id: None,
            repository_remote: None,
            discovered_at: None,
            transaction_time: None,
            summary,
            domain: None,
            importer_id: None,
            importer_version: None,
            source_artifact_path: None,
            source_artifact_hash: None,
            patch_status: None,
            base_commit: None,
            unknown_base_reason: None,
            target_files: None,
            patch_bytes_hash: None,
            patch_bytes_size: None,
            patch_handle: None,
            validation_summary: None,
            producer_session_id: None,
            edit_kind: None,
            before_hash: None,
            after_hash: None,
            rename_to: None,
            hunk_count: None,
            linked_patch_id: None,
            linked_turn_id: None,
            tool_name: None,
            tool_kind: None,
            arguments_summary: None,
            arguments_handle: None,
            result_handle: None,
            produced_evidence_id: None,
            started_at: None,
            finished_at: None,
            failure_kind: None,
            exit_code: None,
            turn_index: None,
            stdout_handle: None,
            stderr_handle: None,
            evidence_quality: None,
            executed_at: None,
            verification_kind: None,
            status: None,
            review_kind: None,
            review_state: None,
            in_reply_to_id: None,
            author: None,
            diff_hunk_handle: None,
            review_side: None,
            review_commit_sha: None,
            identity_system: None,
            transition_kind: None,
            dependency: None,
            log: None,
            scan_coverage: None,
            history_replay_window: None,
            history_replay_tip: None,
            history_delta: None,
            embedding_model: None,
            user_context: UserContextFields::empty(),
            producer: None,
        }
    }

    /// Creates an agent-memory graph edge with the `agent_memory:v1:` ID prefix.
    #[must_use]
    pub fn agent_memory_edge(
        label: EdgeLabel,
        source: String,
        target: String,
        confidence: Option<String>,
        summary: String,
    ) -> Self {
        let id = agent_memory_stable_id(&["edge", label.as_str(), &source, &target]);
        Self::Edge {
            id,
            schema_version: AGENT_MEMORY_SCHEMA_VERSION,
            label,
            source,
            target,
            confidence,
            resolution: None,
            frame_resolution: None,
            frame_index: None,
            basis: None,
            call_site_spans: None,
            is_exhaustive: None,
            import_scope: None,
            temporal: None,
            summary,
            producer: None,
        }
    }

    /// Creates a graph edge record.
    #[must_use]
    pub fn edge(
        label: EdgeLabel,
        source: String,
        target: String,
        confidence: Option<String>,
        summary: String,
    ) -> Self {
        let label_text = label.as_str();
        let id = stable_id(&["edge", label_text, &source, &target]);
        Self::Edge {
            id,
            schema_version: SCHEMA_VERSION,
            label,
            source,
            target,
            confidence,
            resolution: None,
            frame_resolution: None,
            frame_index: None,
            basis: None,
            call_site_spans: None,
            is_exhaustive: None,
            import_scope: None,
            temporal: None,
            summary,
            producer: None,
        }
    }

    /// Creates a project-domain graph edge record.
    ///
    /// Unlike [`GraphRecord::edge`], which stamps a `codegraph:v{CODEGRAPH_ID_EPOCH}`
    /// ID and the code-graph schema version, this mints a `project:v1:` ID and
    /// [`PROJECT_SCHEMA_VERSION`] so the edge serializes under the project domain.
    /// Project-graph consumers (which filter on the `project:v1:` prefix) and the
    /// project-edge check only see edges that carry this identity. The
    /// ID is derived solely from `(label, source, target)`, matching the write path's
    /// synthesized project-edge ID scheme, so it stays byte-identical across runs.
    #[must_use]
    pub fn project_edge(
        label: EdgeLabel,
        source: String,
        target: String,
        confidence: Option<String>,
        summary: String,
    ) -> Self {
        let id = project_stable_id(&["project", "edge", label.as_str(), &source, &target]);
        Self::Edge {
            id,
            schema_version: PROJECT_SCHEMA_VERSION,
            label,
            source,
            target,
            confidence,
            resolution: None,
            frame_resolution: None,
            frame_index: None,
            basis: None,
            call_site_spans: None,
            is_exhaustive: None,
            import_scope: None,
            temporal: None,
            summary,
            producer: None,
        }
    }

    /// Builds an artifact-domain edge record between artifact-stable IDs
    /// (issue #149). Mirrors [`GraphRecord::project_edge`]: the edge id uses
    /// the artifact stable-id namespace and schema version, and the record
    /// carries no producer envelope (the caller stamps one when needed).
    #[must_use]
    pub fn artifact_edge(
        label: EdgeLabel,
        source: String,
        target: String,
        confidence: Option<String>,
        summary: String,
    ) -> Self {
        let id = artifact_stable_id(&["artifact", "edge", label.as_str(), &source, &target]);
        Self::Edge {
            id,
            schema_version: ARTIFACT_SCHEMA_VERSION,
            label,
            source,
            target,
            confidence,
            resolution: None,
            frame_resolution: None,
            frame_index: None,
            basis: None,
            call_site_spans: None,
            is_exhaustive: None,
            import_scope: None,
            temporal: None,
            summary,
            producer: None,
        }
    }

    /// Attaches a cross-file call resolution status to an edge record (issue #152).
    ///
    /// No-op on node and tombstone records.
    #[must_use]
    pub const fn with_resolution(mut self, call_resolution: CallResolution) -> Self {
        if let Self::Edge { resolution, .. } = &mut self {
            *resolution = Some(call_resolution);
        }
        self
    }

    /// Returns the cross-file call resolution status when this record is an
    /// edge carrying one; `None` otherwise (issue #152).
    #[must_use]
    pub const fn resolution(&self) -> Option<CallResolution> {
        match self {
            Self::Edge { resolution, .. } => *resolution,
            Self::Node { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches a backtrace-frame resolution status to an edge record
    /// (issue #322). No-op on node and tombstone records.
    #[must_use]
    pub const fn with_frame_resolution(mut self, resolution: FrameResolution) -> Self {
        if let Self::Edge {
            frame_resolution, ..
        } = &mut self
        {
            *frame_resolution = Some(resolution);
        }
        self
    }

    /// Attaches the zero-based backtrace frame index to an edge record
    /// (issue #322). No-op on node and tombstone records.
    #[must_use]
    pub const fn with_frame_index(mut self, frame_index: u32) -> Self {
        if let Self::Edge {
            frame_index: fi, ..
        } = &mut self
        {
            *fi = Some(frame_index);
        }
        self
    }

    /// Attaches a correlation basis to an edge record (issue #323). No-op on
    /// node and tombstone records.
    #[must_use]
    pub const fn with_basis(mut self, correlation_basis: CorrelationBasis) -> Self {
        if let Self::Edge { basis, .. } = &mut self {
            *basis = Some(correlation_basis);
        }
        self
    }

    /// Returns the correlation basis when this record is an edge carrying one;
    /// `None` otherwise (issue #323).
    #[must_use]
    pub const fn basis(&self) -> Option<CorrelationBasis> {
        match self {
            Self::Edge { basis, .. } => *basis,
            Self::Node { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches a struct-literal exhaustiveness marker to a `CONSTRUCTS` edge
    /// record (issue #443). No-op on node and tombstone records.
    #[must_use]
    pub const fn with_construct_exhaustive(mut self, exhaustive: bool) -> Self {
        if let Self::Edge { is_exhaustive, .. } = &mut self {
            *is_exhaustive = Some(exhaustive);
        }
        self
    }

    /// Returns the struct-literal exhaustiveness marker when this record is a
    /// `CONSTRUCTS` edge carrying one; `None` otherwise (issue #443).
    #[must_use]
    pub const fn construct_is_exhaustive(&self) -> Option<bool> {
        match self {
            Self::Edge { is_exhaustive, .. } => *is_exhaustive,
            Self::Node { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches the declaring scope to a file-level `IMPORTS` edge record
    /// (issue #659). No-op on node and tombstone records.
    #[must_use]
    pub const fn with_import_scope(mut self, scope: ImportScope) -> Self {
        if let Self::Edge { import_scope, .. } = &mut self {
            *import_scope = Some(scope);
        }
        self
    }

    /// Returns the declaring scope of a file-level `IMPORTS` edge; `None` on
    /// every other record and on edges written before issue #659.
    #[must_use]
    pub const fn import_scope(&self) -> Option<ImportScope> {
        match self {
            Self::Edge { import_scope, .. } => *import_scope,
            Self::Node { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches per-call-site spans to a resolved `CALLS` edge record
    /// (issue #462). Callers must only pass spans from `Resolved` call sites
    /// and only call this on edges whose `resolution` is `Resolved`; the
    /// fabrication-guard discipline is enforced by the resolution passes, not
    /// here. No-op on node and tombstone records.
    #[must_use]
    pub fn with_call_site_spans(mut self, spans: Vec<SourceSpan>) -> Self {
        if let Self::Edge {
            call_site_spans, ..
        } = &mut self
        {
            *call_site_spans = Some(spans);
        }
        self
    }

    /// Returns the retained per-call-site spans when this record is an edge
    /// carrying them; `None` otherwise (issue #462).
    #[must_use]
    pub fn call_site_spans(&self) -> Option<&[SourceSpan]> {
        match self {
            Self::Edge {
                call_site_spans, ..
            } => call_site_spans.as_deref(),
            Self::Node { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Returns the backtrace-frame resolution status when this record is an
    /// edge carrying one; `None` otherwise (issue #322).
    #[must_use]
    pub const fn frame_resolution(&self) -> Option<FrameResolution> {
        match self {
            Self::Edge {
                frame_resolution, ..
            } => *frame_resolution,
            Self::Node { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Returns the zero-based backtrace frame index when this record is an edge
    /// carrying one; `None` otherwise (issue #322).
    #[must_use]
    pub const fn frame_index(&self) -> Option<u32> {
        match self {
            Self::Edge { frame_index, .. } => *frame_index,
            Self::Node { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches Git and bitemporal provenance to a node or edge record.
    #[must_use]
    pub fn with_temporal(mut self, temporal_metadata: impl Into<Shared<TemporalMetadata>>) -> Self {
        self.set_temporal(temporal_metadata);
        self
    }

    /// In-place form of [`Self::with_temporal`], for hot loops where moving
    /// the (large, inline) record through a builder would copy it.
    pub fn set_temporal(&mut self, temporal_metadata: impl Into<Shared<TemporalMetadata>>) {
        match self {
            Self::Node { temporal, .. } | Self::Edge { temporal, .. } => {
                *temporal = Some(temporal_metadata.into());
            }
            Self::Tombstone { .. } => {}
        }
    }

    /// Attaches author name and email to a node record.
    #[must_use]
    pub fn with_author(mut self, name: Option<String>, email: Option<String>) -> Self {
        if let Self::Node {
            author_name,
            author_email,
            ..
        } = &mut self
        {
            *author_name = name.map(Into::into);
            *author_email = email.map(Into::into);
        }
        self
    }

    /// Attaches declaration-surface metadata to a node record (issue #124):
    /// visibility class, normalized signature header, and redacted
    /// doc-comment text. Used by `Symbol` nodes for the full surface, and by
    /// Rust `Import` nodes to carry the doc comment written at a `pub use`
    /// re-export site (issue #257; doc only — visibility and signature stay
    /// absent there).
    ///
    /// The fields are additive per `docs/schema/schema-versioning.md §2` and
    /// MUST NOT contribute to stable ID composition. No-op on non-node records.
    #[must_use]
    pub fn with_declaration_surface(
        mut self,
        symbol_visibility: Option<String>,
        symbol_signature: Option<String>,
        symbol_doc: Option<String>,
    ) -> Self {
        if let Self::Node {
            visibility,
            signature,
            doc,
            ..
        } = &mut self
        {
            *visibility = symbol_visibility;
            *signature = symbol_signature;
            *doc = symbol_doc;
        }
        self
    }

    /// Stamps the trimmed single-line note text on a `DebtMarker` node record
    /// (issue #218). The value is additive metadata per
    /// `docs/schema/schema-versioning.md §2` and MUST NOT contribute to
    /// stable ID composition. No-op on non-node records.
    #[must_use]
    pub fn with_note(mut self, marker_note: &str) -> Self {
        if let Self::Node { note, .. } = &mut self {
            *note = Some(marker_note.to_owned().into());
        }
        self
    }

    /// Stamps the decision statement on a `Decision` node (issue #191).
    #[must_use]
    pub fn with_decision_text(mut self, decision_text: &str) -> Self {
        if let Self::Node {
            decision_text: field,
            ..
        } = &mut self
        {
            *field = Some(decision_text.to_owned().into());
        }
        self
    }

    /// Stamps the decision rationale on a `Decision` node (issue #191).
    #[must_use]
    pub fn with_rationale_summary(mut self, rationale_summary: &str) -> Self {
        if let Self::Node {
            rationale_summary: field,
            ..
        } = &mut self
        {
            *field = Some(rationale_summary.to_owned().into());
        }
        self
    }

    /// Returns the decision statement when present (issue #191).
    #[must_use]
    pub fn decision_text(&self) -> Option<&str> {
        match self {
            Self::Node { decision_text, .. } => decision_text.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Returns the decision rationale when present (issue #191).
    #[must_use]
    pub fn rationale_summary(&self) -> Option<&str> {
        match self {
            Self::Node {
                rationale_summary, ..
            } => rationale_summary.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Returns the debt-marker note text when present.
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        match self {
            Self::Node { note, .. } => note.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps the compact body content signature on a node record (issue #206).
    /// Used for `Module` nodes whose display `summary` is name-only and whose
    /// stable ID is keyed on the qualified name only, so an unchanged-name body
    /// edit keeps the ID and is still content-detectable by evidence-freshness
    /// drift. (`Import` nodes do NOT use this — their stable ID already encodes
    /// the full `use ...;` declaration, so a body change mints a new ID and
    /// surfaces as a handle-identity change, never a content drift.) The value
    /// is additive metadata per `docs/schema/schema-versioning.md §2` and MUST
    /// NOT contribute to stable ID composition. No-op on non-node records.
    #[must_use]
    pub fn with_content_signature(mut self, signature: impl Into<String>) -> Self {
        if let Self::Node {
            content_signature, ..
        } = &mut self
        {
            *content_signature = Some(signature.into());
        }
        self
    }

    /// Returns the body content signature when present (issue #206).
    #[must_use]
    pub fn content_signature(&self) -> Option<&str> {
        match self {
            Self::Node {
                content_signature, ..
            } => content_signature.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps the structural complexity score on a callable `Symbol` node
    /// (issue #162). The value is additive metadata per
    /// `docs/schema/schema-versioning.md` §2 and MUST NOT contribute to
    /// stable ID composition. No-op on non-node records.
    #[must_use]
    pub const fn with_complexity(mut self, score: u32) -> Self {
        if let Self::Node { complexity, .. } = &mut self {
            *complexity = Some(score);
        }
        self
    }

    /// Returns the structural complexity score when present (issue #162).
    #[must_use]
    pub const fn complexity(&self) -> Option<u32> {
        match self {
            Self::Node { complexity, .. } => *complexity,
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches route-annotation facts (`#[get("/path")]`, …) to a handler
    /// `Symbol` node (issue #445). The value is additive metadata per
    /// `docs/schema/schema-versioning.md §2` and MUST NOT contribute to stable
    /// ID composition. No-op on non-node records or an empty annotation list.
    #[must_use]
    pub fn with_route(mut self, annotations: Vec<RouteAnnotation>) -> Self {
        if let Self::Node { route, .. } = &mut self
            && !annotations.is_empty()
        {
            *route = Some(annotations);
        }
        self
    }

    /// Returns the route-annotation facts when present (issue #445).
    #[must_use]
    pub fn route(&self) -> Option<&[RouteAnnotation]> {
        match self {
            Self::Node { route, .. } => route.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches deprecation-attribute facts (`#[deprecated]`, …) to a
    /// `Symbol` node (issue #249). The value is additive metadata per
    /// `docs/schema/schema-versioning.md` §2 and MUST NOT contribute to
    /// stable ID composition. No-op on non-node records.
    #[must_use]
    pub fn with_deprecated(mut self, mark: DeprecationMark) -> Self {
        if let Self::Node { deprecated, .. } = &mut self {
            *deprecated = Some(mark);
        }
        self
    }

    /// Returns the deprecation-attribute facts when present (issue #249).
    #[must_use]
    pub const fn deprecated(&self) -> Option<&DeprecationMark> {
        match self {
            Self::Node { deprecated, .. } => deprecated.as_ref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches lint-suppression facts (`#[allow(...)]` / `#![allow(...)]`)
    /// to a `LintSuppression` node (issue #227). The value is additive
    /// metadata per `docs/schema/schema-versioning.md` §2 and MUST NOT
    /// contribute to stable ID composition. No-op on non-node records.
    #[must_use]
    pub fn with_lint_suppression(mut self, facts: LintSuppressionFacts) -> Self {
        if let Self::Node {
            lint_suppression, ..
        } = &mut self
        {
            *lint_suppression = Some(facts);
        }
        self
    }

    /// Returns the lint-suppression facts when present (issue #227).
    #[must_use]
    pub const fn lint_suppression(&self) -> Option<&LintSuppressionFacts> {
        match self {
            Self::Node {
                lint_suppression, ..
            } => lint_suppression.as_ref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps the source-order ordinal of a `Module` or `Import` node that
    /// repeats an earlier one in its file. `None` leaves the record unchanged.
    #[must_use]
    pub(crate) const fn with_repeat_ordinal(mut self, ordinal: Option<u64>) -> Self {
        if let (Self::Node { disambiguator, .. }, Some(ordinal)) = (&mut self, ordinal) {
            *disambiguator = Some(ordinal);
        }
        self
    }

    /// Attaches the conditional-compilation gate chain to a `Symbol`,
    /// `Module`, or `File` node record (issue #190): the normalized
    /// `#[cfg(...)]` / `#[cfg_attr(...)]` predicates, outermost gate first
    /// (file inner attributes, then enclosing gated items/modules, then the
    /// item's own). The value is additive metadata per
    /// `docs/schema/schema-versioning.md` §2 and MUST NOT contribute to
    /// stable ID composition. No-op on non-node records. Callers pass a
    /// non-empty chain — absent means ungated, never an empty vector.
    #[must_use]
    pub fn with_cfg(mut self, gates: Vec<String>) -> Self {
        debug_assert!(
            !gates.is_empty(),
            "with_cfg must not stamp an empty gate chain: absent means ungated"
        );
        if let Self::Node { cfg, .. } = &mut self {
            *cfg = Some(gates);
        }
        self
    }

    /// Returns the conditional-compilation gate chain when stamped
    /// (issue #190), outermost gate first. `None` means the record predates
    /// issue #190 or the item is ungated — unknown-or-absent, never a
    /// fabricated gate.
    #[must_use]
    pub const fn cfg(&self) -> Option<&Vec<String>> {
        match self {
            Self::Node { cfg, .. } => cfg.as_ref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches non-call entry-point facts to a `Symbol` node (issue #240).
    /// The value is additive metadata per `docs/schema/schema-versioning.md`
    /// §2 and MUST NOT contribute to stable ID composition. No-op on
    /// non-node records.
    #[must_use]
    pub const fn with_entry_point(mut self, mark: EntryPointMark) -> Self {
        if let Self::Node { entry_point, .. } = &mut self {
            *entry_point = Some(mark);
        }
        self
    }

    /// Returns the non-call entry-point facts when present (issue #240).
    #[must_use]
    pub const fn entry_point(&self) -> Option<&EntryPointMark> {
        match self {
            Self::Node { entry_point, .. } => entry_point.as_ref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches a test-vs-production role to a `Symbol`, `File`, `Module` or Rust `Import` node
    /// (issue #238). The value is additive metadata per
    /// `docs/schema/schema-versioning.md` §2 and MUST NOT contribute to
    /// stable ID composition. No-op on non-node records.
    #[must_use]
    pub const fn with_role(mut self, role: SymbolRole) -> Self {
        if let Self::Node { role: slot, .. } = &mut self {
            *slot = Some(role);
        }
        self
    }

    /// Returns the test-vs-production role when stamped (issue #238).
    /// `None` means the record predates issue #238 or its producer does not
    /// classify roles — unknown, never a fabricated `Production`.
    #[must_use]
    pub const fn role(&self) -> Option<&SymbolRole> {
        match self {
            Self::Node { role, .. } => role.as_ref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Attaches owning-Cargo-package attribution to a node record (issue #117).
    ///
    /// Additive metadata per `docs/schema/schema-versioning.md §2`; it MUST NOT
    /// contribute to stable ID composition. No-op on non-node records.
    #[must_use]
    pub fn with_crate_attribution(mut self, attribution: CrateAttribution) -> Self {
        if let Self::Node {
            crate_attribution, ..
        } = &mut self
        {
            *crate_attribution = Some(attribution);
        }
        self
    }

    /// Returns the owning-package attribution when present (issue #117).
    ///
    /// `None` means attribution is UNKNOWN: the node kind carries no path, the
    /// record predates issue #117, or it was minted by a producer outside the
    /// three code-graph extraction paths that stamp it. It never means "no
    /// package owns this" — that is a present value with
    /// [`CrateAttributionStatus::Unattributed`].
    #[must_use]
    pub const fn crate_attribution(&self) -> Option<&CrateAttribution> {
        match self {
            Self::Node {
                crate_attribution, ..
            } => crate_attribution.as_ref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// The attribution this record can PRESENT, paired with its own path.
    ///
    /// The record-level boundary for issue #117, and the only place the KIND is
    /// checked. Every other gate in this feature asks whether a value is one the
    /// resolver could have PRODUCED — the status/name/manifest shape, the
    /// manifest ENCLOSING the record, the record's own path being one a scanner
    /// emits — and the node kind is that same question asked of the record
    /// itself: [`crate::crate_attribution::carries_crate_attribution`] states
    /// EXHAUSTIVELY which kinds the three stamping paths reach, so a
    /// `ScanCoverage`, `Commit`, `Repository`, or `Observation` bearing the field
    /// is exactly as un-producible as a manifest that encloses nothing.
    ///
    /// Ineligible kinds are not inert. They resolve through
    /// [`crate::query::RepositoryIndex::owner_of`] like any other record, so one
    /// forged in repository B added B as an owner of a package only repository A
    /// holds, and the ambiguity verdict — silent-merge protection — then refused
    /// an answerable query. The same read sets the capability flag, so it could
    /// equally mask a pre-#117 corpus, whose remedy is a re-scan, as a mere
    /// spelling miss.
    ///
    /// Both arms go through here so the kind check cannot be added to one and
    /// forgotten on the other.
    #[must_use]
    pub fn presentable_crate_attribution(&self) -> Option<(&CrateAttribution, &str)> {
        let Self::Node {
            kind,
            crate_attribution: Some(attribution),
            repo_relative_path: Some(path),
            ..
        } = self
        else {
            return None;
        };
        if !crate::crate_attribution::carries_crate_attribution(*kind) {
            return None;
        }
        attribution
            .is_presentable_for(path)
            .then_some((attribution, path.as_str()))
    }

    /// The owning package this record can PROVE, or `None`.
    ///
    /// [`Self::presentable_crate_attribution`] narrowed to the POSITIVE claim.
    /// Every consumer that acts on ownership goes through here.
    #[must_use]
    pub fn owning_package(&self) -> Option<(&str, &str)> {
        let (attribution, path) = self.presentable_crate_attribution()?;
        attribution.owning_package_for(path)
    }

    /// Attaches semantic drift metadata to a node record.
    #[must_use]
    pub fn with_semantic_drift(mut self, drift: SemanticDriftMetadata) -> Self {
        if let Self::Node { semantic_drift, .. } = &mut self {
            *semantic_drift = Some(Box::new(drift));
        }
        self
    }

    /// Stamps the production-vs-test context class on a `PanicRiskSite` node
    /// record (issue #223). The value is drawn from the closed set
    /// `production` / `test`; it is additive metadata and MUST NOT contribute
    /// to stable ID composition. No-op on non-node records.
    #[must_use]
    pub fn with_call_context(mut self, context: &str) -> Self {
        if let Self::Node { call_context, .. } = &mut self {
            *call_context = Some(context.to_owned());
        }
        self
    }

    /// Returns the panic-risk call-site context class when present.
    #[must_use]
    pub fn call_context(&self) -> Option<&str> {
        match self {
            Self::Node { call_context, .. } => call_context.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Sets an explicit domain and schema version on a node record.
    #[must_use]
    pub fn with_domain(mut self, domain_name: &str, schema: u32) -> Self {
        if let Self::Node {
            domain,
            schema_version,
            ..
        } = &mut self
        {
            *domain = Some(domain_name.to_owned().into());
            *schema_version = schema;
        }
        self
    }

    /// Attaches repository identity payload to a `Repository` node.
    #[must_use]
    pub fn with_repository_identity(mut self, payload: RepositoryIdentityPayload) -> Self {
        if let Self::Node {
            repository_identity,
            ..
        } = &mut self
        {
            *repository_identity = Some(Box::new(payload));
        }
        self
    }

    /// Stamps a store-level [`SourceSnapshotPayload`] on a `Repository` node (issue #82).
    ///
    /// No-op on non-node records. The snapshot records the HEAD commit, dirty
    /// flag, repository identity, and scan time so readers can classify store
    /// freshness against the live working tree.
    #[must_use]
    pub fn with_source_snapshot(mut self, snapshot: SourceSnapshotPayload) -> Self {
        if let Self::Node {
            source_snapshot, ..
        } = &mut self
        {
            *source_snapshot = Some(Box::new(snapshot));
        }
        self
    }

    /// Stamps a [`DependencyDeclarationPayload`] on a `DependencyDeclaration`
    /// node (issue #180). No-op on non-node records.
    #[must_use]
    pub fn with_dependency(mut self, payload: DependencyDeclarationPayload) -> Self {
        if let Self::Node { dependency, .. } = &mut self {
            *dependency = Some(Box::new(payload));
        }
        self
    }

    /// Returns the declared-dependency payload when this record is a
    /// `DependencyDeclaration` node carrying one; `None` otherwise (issue #180).
    #[must_use]
    pub fn dependency(&self) -> Option<&DependencyDeclarationPayload> {
        match self {
            Self::Node { dependency, .. } => dependency.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps a [`LogPayload`] on a log-domain node (issues #319 / #320).
    /// No-op on non-node records.
    #[must_use]
    pub fn with_log(mut self, payload: LogPayload) -> Self {
        if let Self::Node { log, .. } = &mut self {
            *log = Some(Box::new(payload));
        }
        self
    }

    /// Stamps a [`ScanCoveragePayload`] on the `ScanCoverage` node (issue #135).
    /// No-op on non-node records.
    #[must_use]
    pub fn with_scan_coverage(mut self, payload: ScanCoveragePayload) -> Self {
        if let Self::Node { scan_coverage, .. } = &mut self {
            *scan_coverage = Some(Box::new(payload));
        }
        self
    }

    /// Returns the scan-coverage payload when this record is a `ScanCoverage`
    /// node carrying one; `None` otherwise (issue #135).
    #[must_use]
    pub fn scan_coverage(&self) -> Option<&ScanCoveragePayload> {
        match self {
            Self::Node { scan_coverage, .. } => scan_coverage.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps a [`HistoryReplayWindowPayload`] on the `HistoryReplayWindow`
    /// node (issue #256). No-op on non-node records.
    #[must_use]
    pub fn with_history_replay_window(mut self, payload: HistoryReplayWindowPayload) -> Self {
        if let Self::Node {
            history_replay_window,
            ..
        } = &mut self
        {
            *history_replay_window = Some(Box::new(payload));
        }
        self
    }

    /// Returns the history-replay window payload when this record is a
    /// `HistoryReplayWindow` node carrying one; `None` otherwise (issue #256).
    #[must_use]
    pub fn history_replay_window(&self) -> Option<&HistoryReplayWindowPayload> {
        match self {
            Self::Node {
                history_replay_window,
                ..
            } => history_replay_window.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps a [`HistoryReplayTipPayload`] on the `HistoryReplayTip` node
    /// (issue #224). No-op on non-node records.
    #[must_use]
    pub fn with_history_replay_tip(mut self, payload: HistoryReplayTipPayload) -> Self {
        if let Self::Node {
            history_replay_tip, ..
        } = &mut self
        {
            *history_replay_tip = Some(Box::new(payload));
        }
        self
    }

    /// Returns the history-replay tip payload when this record is a
    /// `HistoryReplayTip` node carrying one; `None` otherwise (issue #224).
    #[must_use]
    pub fn history_replay_tip(&self) -> Option<&HistoryReplayTipPayload> {
        match self {
            Self::Node {
                history_replay_tip, ..
            } => history_replay_tip.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps a [`HistoryDeltaPayload`] on a `Commit` node. No-op on
    /// non-node records.
    #[must_use]
    pub fn with_history_delta(mut self, payload: HistoryDeltaPayload) -> Self {
        if let Self::Node { history_delta, .. } = &mut self {
            *history_delta = Some(Box::new(payload));
        }
        self
    }

    /// Returns the per-commit delta marker when this record is a `Commit`
    /// node of a delta-encoded history graph; `None` otherwise.
    #[must_use]
    pub fn history_delta(&self) -> Option<&HistoryDeltaPayload> {
        match self {
            Self::Node { history_delta, .. } => history_delta.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps the queryable vector index's [`EmbeddingModel`] identity on an
    /// `EmbeddingModel` node (issue #104). No-op on non-node records.
    #[must_use]
    pub fn with_embedding_model(mut self, model: EmbeddingModel) -> Self {
        if let Self::Node {
            embedding_model, ..
        } = &mut self
        {
            *embedding_model = Some(Box::new(model));
        }
        self
    }

    /// Returns the embedding-model identity when this record is an
    /// `EmbeddingModel` node carrying one; `None` otherwise (issue #104).
    #[must_use]
    pub fn embedding_model(&self) -> Option<&EmbeddingModel> {
        match self {
            Self::Node {
                embedding_model, ..
            } => embedding_model.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Sets the evidence-link citation list on a node record. No-op on non-node
    /// records. An empty list clears the field back to `None`.
    #[must_use]
    pub fn with_evidence_links(mut self, links: Vec<EvidenceLink>) -> Self {
        if let Self::Node { evidence_links, .. } = &mut self {
            *evidence_links = if links.is_empty() { None } else { Some(links) };
        }
        self
    }

    /// Returns the evidence-link citation list when this record is a node
    /// carrying one; `None` otherwise.
    #[must_use]
    pub fn evidence_links(&self) -> Option<&[EvidenceLink]> {
        match self {
            Self::Node { evidence_links, .. } => evidence_links.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Returns the log-signature payload when this record is a log-domain node
    /// carrying one; `None` otherwise (issues #319 / #320).
    #[must_use]
    pub fn log_payload(&self) -> Option<&LogPayload> {
        match self {
            Self::Node { log, .. } => log.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Returns the source-snapshot payload when this record is a `Repository` node
    /// carrying one; `None` otherwise (issue #82).
    #[must_use]
    pub fn source_snapshot(&self) -> Option<&SourceSnapshotPayload> {
        match self {
            Self::Node {
                source_snapshot, ..
            } => source_snapshot.as_deref(),
            Self::Edge { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Stamps an explicit `valid_time` and `valid_time_source` on a node record
    /// without touching `ingested_at`. No-op on non-node records.
    ///
    /// Used by the log-signature extractor (issues #319 / #320) to record a
    /// parsed event timestamp (`valid_time_source = "log_event_timestamp"`) or
    /// the transaction-time fallback for a timestamp-less line.
    #[must_use]
    pub fn with_valid_time(
        mut self,
        node_valid_time: impl Into<String>,
        node_valid_time_source: impl Into<String>,
    ) -> Self {
        if let Self::Node {
            valid_time,
            valid_time_source,
            ..
        } = &mut self
        {
            *valid_time = Some(node_valid_time.into());
            *valid_time_source = Some(node_valid_time_source.into());
        }
        self
    }

    /// Stamps inferred `valid_time` and `valid_time_source` on current-tree scan records.
    ///
    /// Used by `scan_repository_at` to satisfy the rule from
    /// `docs/schema/temporal-selectors.md`: when no commit anchors the record,
    /// set `valid_time` = `transaction_time` and `valid_time_source` =
    /// `"inferred_from_transaction_time"`.
    #[must_use]
    pub fn with_valid_time_inferred(mut self, transaction_time: &str) -> Self {
        if let Self::Node {
            valid_time,
            valid_time_source,
            ..
        } = &mut self
        {
            *valid_time = Some(transaction_time.to_owned());
            *valid_time_source = Some(VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME.to_owned());
        }
        self
    }

    /// Stamps explicit base time fields on a node record.
    #[must_use]
    pub fn with_node_time(
        mut self,
        node_valid_time: impl Into<String>,
        node_valid_time_source: impl Into<String>,
        node_ingested_at: impl Into<String>,
    ) -> Self {
        if let Self::Node {
            valid_time,
            valid_time_source,
            ingested_at,
            ..
        } = &mut self
        {
            *valid_time = Some(node_valid_time.into());
            *valid_time_source = Some(node_valid_time_source.into());
            *ingested_at = Some(node_ingested_at.into().into());
        }
        self
    }

    /// Stamps an explicit store `transaction_time` (RFC 3339) on a node record.
    ///
    /// The transaction-time axis records *when the store first committed* the
    /// fact, independent of `valid_time` (when the fact was true). Used by
    /// transaction-time queries (`--tx-as-of` / `as_of.transaction_time`) per
    /// `docs/schema/temporal-selectors.md`.
    #[must_use]
    pub fn with_transaction_time(mut self, tx_time: impl Into<String>) -> Self {
        if let Self::Node {
            transaction_time, ..
        } = &mut self
        {
            *transaction_time = Some(tx_time.into().into());
        }
        self
    }

    /// Marks a node record as superseded by another record (sets `superseded_by`).
    #[must_use]
    pub fn with_superseded_by(mut self, target_id: impl Into<String>) -> Self {
        if let Self::Node { superseded_by, .. } = &mut self {
            *superseded_by = Some(target_id.into().into());
        }
        self
    }

    /// Stamps the redaction policy version on a node record.
    ///
    /// Called by importers after applying the v1 redaction policy; see
    /// `docs/schema/redaction.md` and `crate::redaction::REDACTION_POLICY_VERSION`.
    #[must_use]
    pub fn with_redaction_policy_version(mut self, policy_version: impl Into<String>) -> Self {
        if let Self::Node {
            redaction_policy_version,
            ..
        } = &mut self
        {
            *redaction_policy_version = Some(policy_version.into());
        }
        self
    }

    /// Sets the display title on a node record (issue #149). No-op on edges
    /// and tombstones.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        if let Self::Node { title: t, .. } = &mut self {
            *t = Some(title.into().into());
        }
        self
    }

    /// Sets the BLAKE3 content hash of the raw source bytes on a node record
    /// (issue #149). No-op on edges and tombstones.
    #[must_use]
    pub fn with_source_artifact_hash(mut self, hash: impl Into<String>) -> Self {
        if let Self::Node {
            source_artifact_hash: h,
            ..
        } = &mut self
        {
            *h = Some(hash.into().into());
        }
        self
    }

    /// Stamps the producer identity envelope on this record.
    ///
    /// The `producer` field is a non-identity envelope: it MUST NOT contribute
    /// to any stable ID composition. See `docs/schema/producer-version.md`.
    #[must_use]
    pub fn with_producer(mut self, producer: impl Into<Shared<Producer>>) -> Self {
        match &mut self {
            Self::Node { producer: p, .. }
            | Self::Edge { producer: p, .. }
            | Self::Tombstone { producer: p, .. } => {
                *p = Some(producer.into());
            }
        }
        self
    }

    /// Returns the form of this record the embedded store compares to decide
    /// whether an incoming record is already stored (issues #130, #553).
    ///
    /// The per-run wall-clock stamps are cleared, so re-observing an unchanged
    /// fact never mints a new version:
    ///
    /// - `producer.producer_started_at` (see
    ///   [`Self::with_cleared_producer_started_at`]);
    /// - a node's `valid_time` when its `valid_time_source` is
    ///   `inferred_from_transaction_time`, the scan's own wall-clock instant
    ///   (`docs/schema/temporal-selectors.md`). The source field is kept, so
    ///   an inferred stamp only ever matches another inferred stamp; a
    ///   committer-date `valid_time` (`scan-history`) or an agent-set one is
    ///   always compared exactly;
    /// - a project node's `transaction_time`, the instant of the import that
    ///   sent it. Importing an unchanged project file again adds no row
    ///   (`docs/schema/local-project-jsonl.md`, issue #639).
    ///
    /// The stored version, with its first-observed `valid_time`, stays the
    /// current one: an unchanged node reads as recorded since it was first
    /// seen, the same way an unchanged edge already does.
    #[must_use]
    pub fn convergence_form(&self) -> Self {
        let mut cloned = self.with_cleared_producer_started_at();
        if let Self::Node {
            valid_time,
            valid_time_source,
            ..
        } = &mut cloned
            && valid_time_source.as_deref()
                == Some(VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME)
        {
            *valid_time = None;
        }
        if let Self::Node {
            domain,
            transaction_time,
            ..
        } = &mut cloned
            && domain.as_deref() == Some("project")
        {
            *transaction_time = None;
        }
        cloned
    }

    /// Whether this record, just rebuilt from the store, equals `incoming` in
    /// [`Self::convergence_form`], decided without cloning either one.
    ///
    /// The store asks this once per record of every re-ingest and refresh.
    /// Each stamp the form clears on both sides is copied from `incoming` into
    /// this owned record, so `==` still compares every other field. A stamp
    /// cleared on one side only leaves the field that decides it (`producer`,
    /// `valid_time_source` or `domain`) different, so the records stay unequal.
    #[must_use]
    pub fn converges_with(mut self, incoming: &Self) -> bool {
        if let (
            Self::Node { producer: own, .. }
            | Self::Edge { producer: own, .. }
            | Self::Tombstone { producer: own, .. },
            Self::Node { producer: new, .. }
            | Self::Edge { producer: new, .. }
            | Self::Tombstone { producer: new, .. },
        ) = (&mut self, incoming)
            && let (Some(own), Some(new)) = (own, new)
        {
            own.producer_started_at.clone_from(&new.producer_started_at);
        }
        if let (
            Self::Node {
                valid_time,
                valid_time_source,
                domain,
                transaction_time,
                ..
            },
            Self::Node {
                valid_time: new_valid_time,
                valid_time_source: new_valid_time_source,
                domain: new_domain,
                transaction_time: new_transaction_time,
                ..
            },
        ) = (&mut self, incoming)
        {
            let inferred = Some(VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME);
            if valid_time_source.as_deref() == inferred
                && new_valid_time_source.as_deref() == inferred
            {
                valid_time.clone_from(new_valid_time);
            }
            if domain.as_deref() == Some("project") && new_domain.as_deref() == Some("project") {
                transaction_time.clone_from(new_transaction_time);
            }
        }
        self == *incoming
    }

    /// Returns a clone with `producer.producer_started_at` set to an empty string.
    ///
    /// Use for store idempotency comparisons: version fields (`egregore_version`,
    /// `producer_components`) are still compared so an extractor upgrade triggers
    /// a rewrite of `producer_json`, while the per-run wall-clock timestamp is
    /// excluded to avoid rewriting unchanged facts on every invocation.
    #[must_use]
    pub fn with_cleared_producer_started_at(&self) -> Self {
        let mut cloned = self.clone();
        match &mut cloned {
            Self::Node { producer: p, .. }
            | Self::Edge { producer: p, .. }
            | Self::Tombstone { producer: p, .. } => {
                if let Some(prod) = p {
                    prod.producer_started_at = String::new();
                }
            }
        }
        cloned
    }

    /// The commit provenance of a node or an edge, if it carries one.
    #[must_use]
    pub fn temporal(&self) -> Option<&TemporalMetadata> {
        match self {
            Self::Node { temporal, .. } | Self::Edge { temporal, .. } => temporal.as_deref(),
            Self::Tombstone { .. } => None,
        }
    }

    /// Returns the producer identity envelope if present.
    ///
    /// `None` indicates a legacy record written before the producer envelope was
    /// introduced; see `docs/schema/producer-version.md §Legacy-Record Policy`.
    #[must_use]
    pub fn producer(&self) -> Option<&Producer> {
        match self {
            Self::Node { producer, .. }
            | Self::Edge { producer, .. }
            | Self::Tombstone { producer, .. } => producer.as_deref(),
        }
    }
}

/// Git and bitemporal provenance attached to history-backed records.
#[derive(
    schemars::JsonSchema, Debug, Clone, Eq, PartialEq, PartialOrd, Ord, Serialize, Deserialize, Hash,
)]
pub struct TemporalMetadata {
    /// Git commit SHA that supplied the valid-time source tree.
    pub git_commit: String,
    /// Parent commit SHAs observed for this commit.
    pub git_parent_commits: Vec<String>,
    /// Valid time for this record, derived from Git committer time.
    pub valid_time: String,
    /// Git author timestamp when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_time: Option<String>,
    /// Observation timestamp for the replay artifact.
    pub observed_at: String,
    /// Source of the `valid_time` field. See `docs/schema/temporal-selectors.md`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_time_source: Option<String>,
}

impl Repeated for TemporalMetadata {
    fn last_decoded() -> &'static LocalKey<RefCell<Weak<Self>>> {
        thread_local!(static LAST: RefCell<Weak<TemporalMetadata>> = const { RefCell::new(Weak::new()) });
        &LAST
    }
}

/// Reserved graph domains.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Domain {
    /// Source-derived code facts.
    CodeGraph,
    /// Agent-authored observations and session state.
    AgentMemory,
    /// Runtime, test, CI, benchmark, and proof evidence.
    Verification,
    /// Durable generated or external artifacts.
    Artifact,
    /// Product, project, task, and acceptance-criterion state.
    Project,
    /// Semantic measurements that require source bytes plus model bytes.
    Semantic,
    /// Authorization-derived operator preference and workflow-policy records.
    UserContext,
    /// Runtime log-signature observations (issues #319 / #320).
    Log,
}

impl Domain {
    /// Returns the serialized domain name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CodeGraph => "codegraph",
            Self::AgentMemory => "agent_memory",
            Self::Verification => "verification",
            Self::Artifact => "artifact",
            Self::Project => "project",
            Self::Semantic => "semantic",
            Self::UserContext => "user_context",
            Self::Log => "log",
        }
    }
}

/// Structured identity for an embedding model.
#[derive(schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingModel {
    /// Provider boundary that supplied the model.
    pub provider: String,
    /// Model name from the provider registry.
    pub name: String,
    /// Provider or crate version pin.
    pub version: String,
    /// Dense vector dimensionality.
    pub dim: u32,
    /// BLAKE3 hash of model weights, or `unknown` when unavailable.
    pub content_hash: String,
}

/// Semantic distance metric used by a drift measurement.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    /// One minus cosine similarity.
    CosineDistance,
    /// Reserved Euclidean distance metric.
    L2Distance,
    /// Reserved learned semantic delta scorer.
    LearnedDeltaV1,
}

impl MetricKind {
    /// Returns the serialized metric kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CosineDistance => "cosine_distance",
            Self::L2Distance => "l2_distance",
            Self::LearnedDeltaV1 => "learned_delta_v1",
        }
    }
}

/// Selection policy that caused a drift record to be emitted.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionBasis {
    /// Emit every drift whose score is greater than or equal to the threshold.
    ThresholdOnly,
    /// Reserved policy: top K drifts per compared pair.
    TopKPerPair,
    /// Reserved policy: top K drifts per symbol.
    TopKPerSymbol,
}

impl SelectionBasis {
    /// Returns the serialized selection basis.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ThresholdOnly => "threshold_only",
            Self::TopKPerPair => "top_k_per_pair",
            Self::TopKPerSymbol => "top_k_per_symbol",
        }
    }
}

/// Structured metadata for a semantic drift measurement.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticDriftMetadata {
    /// Structured embedding model identity.
    pub embedding_model: EmbeddingModel,
    /// Stable graph record ID for the later drift target.
    pub target_record_id: String,
    /// Stable graph record ID for the prior drift target.
    pub prior_record_id: String,
    /// Commit SHA for the earlier embedding.
    pub before_git_commit: String,
    /// Commit SHA for the later embedding.
    pub after_git_commit: String,
    /// Valid time for the earlier embedding.
    pub before_valid_time: String,
    /// Valid time for the later embedding.
    pub after_valid_time: String,
    /// Semantic distance metric.
    pub metric_kind: MetricKind,
    /// Drift score as a JSON number.
    pub score: f64,
    /// Producer threshold that selected this record.
    pub selection_threshold: f64,
    /// Producer selection policy.
    pub selection_basis: SelectionBasis,
}

impl Eq for SemanticDriftMetadata {}

/// Initial graph node kinds.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "PascalCase")]
pub enum NodeKind {
    /// Indexed repository root.
    Repository,
    /// Source file.
    File,
    /// Language module namespace.
    Module,
    /// Language symbol.
    Symbol,
    /// Import or use declaration.
    Import,
    /// Extractor warning or unsupported construct.
    Diagnostic,
    /// Deterministic `.unwrap()` / `.expect()` panic-risk method-call site
    /// (issue #223). The `name` field carries the closed category (`unwrap`
    /// or `expect`) and `call_context` carries the production-vs-test class.
    PanicRiskSite,
    /// Deterministic human-authored debt-comment marker (issue #218): a
    /// `TODO` / `FIXME` / `HACK` / `XXX` token inside a Tree-sitter comment
    /// node. The `name` field carries the closed lowercase category and
    /// `note` carries the trimmed single-line note text.
    DebtMarker,
    /// Deterministic `unsafe`-surface site (issue #222): an `unsafe { .. }`
    /// block expression, an `unsafe fn` declaration, or an `unsafe impl`
    /// block. The `name` field carries the closed site kind
    /// (`block` / `fn` / `impl`).
    UnsafeSite,
    /// Deterministic `#[allow(...)]` / `#![allow(...)]` lint-suppression site
    /// (issue #227): one node per allow attribute, detected over the
    /// Tree-sitter attribute AST. The `name` field carries the closed scope
    /// (`item` / `module` / `crate`) and the additive [`LintSuppressionFacts`]
    /// payload carries the sorted lint names plus the adjacent
    /// justification-comment signal.
    LintSuppression,
    /// Directly-declared Cargo manifest dependency (issue #180).
    DependencyDeclaration,
    /// File-level scan-coverage summary (issue #135): one node per full
    /// `eg scan`, carrying a [`ScanCoveragePayload`] (files walked/indexed and a
    /// per-extension skip tally). Attached to its `Repository` by a `CONTAINS`
    /// edge so coverage is citable and never an orphan.
    ScanCoverage,
    /// History-replay window summary (issue #256): one node per *windowed*
    /// `eg scan-history`, carrying a [`HistoryReplayWindowPayload`] (the
    /// resolved window: kind, selected commit count, and bounding SHAs /
    /// instant) so a windowed store is never mistaken for full history.
    /// Attached to its `Repository` by a `CONTAINS` edge so the summary is
    /// citable and never an orphan. Never emitted for unwindowed (full)
    /// replays, which stay byte-identical to pre-#256 output.
    HistoryReplayWindow,
    /// History-replay resume marker (issue #224): one node per *full*
    /// `eg scan-history`, carrying a [`HistoryReplayTipPayload`] (the
    /// repository identity, the tip commit SHA reached, and the covered
    /// commit count) so a later `--resume-from` run can replay only the
    /// commits after the tip. Keyed per repository identity, attached to its
    /// `Repository` by a `CONTAINS` edge, and upserted by stable ID on every
    /// full replay. Never emitted for windowed replays, which do not
    /// represent full history and are not valid resume bases.
    HistoryReplayTip,
    /// Git commit observed during history replay.
    Commit,
    /// File-level change observed in a commit.
    Change,
    /// Semantic movement for a file or symbol over time.
    SemanticDrift,
    /// Reserved per-model registry record in the semantic domain.
    EmbeddingModel,
    /// Reserved persisted embedding vector record in the semantic domain.
    EmbeddingVector,
    /// Agent process or human actor writing observations.
    Agent,
    /// One agent run or conversation session.
    AgentSession,
    /// Agent-authored memory or discovery.
    Observation,
    /// Project-domain work item.
    Task,
    /// Falsifiable requirement attached to a task.
    AcceptanceCriterion,
    /// Source-system handle for project-domain records.
    ExternalLink,
    /// Long-lived product/repository initiative (project domain, reserved).
    Product,
    /// Bounded area of work under a product (project domain, reserved).
    Project,
    /// Strategy, milestone, or implementation plan (project domain, reserved).
    Plan,
    /// GitHub-specific issue metadata (project domain, reserved).
    GitHubIssue,
    /// GitHub pull-request metadata (project domain, reserved).
    PR,
    /// Review comment, finding, approval, or requested change (project domain, reserved).
    Review,
    /// A source-system participant identity — a GitHub login (issue #335).
    /// Project domain, trust class `project_state`. One node per distinct
    /// `(system, login)` pair, keyed on those two parts alone (deliberately
    /// NOT repo-scoped: identities are global across repositories). Carries
    /// ONLY the login (in `author`) and `identity_system` — never email,
    /// display name, avatar, or profile URL. Consumed by #338/#339;
    /// beneficiaries #245/#262.
    ExternalIdentity,
    /// One append-only review-state TRANSITION event (issue #336). Project
    /// domain, trust class `project_state`. Minted from a GitHub PR-timeline
    /// event (`review_dismissed` / `review_requested` / `review_request_removed`)
    /// and keyed on that event's server-native id, so it never participates in
    /// the parent `Review`'s identity. The `Review.review_state` field is a
    /// last-write-wins current-state SUMMARY; these transitions are the HISTORY,
    /// so a dismissal recorded here never erases that an approval once existed.
    /// A `review_dismissed` transition carries a `TRANSITIONS_REVIEW` edge to the
    /// dismissed `Review`; `review_requested` / `review_request_removed`
    /// transitions stand alone. Consumers needing "state as of T" join
    /// transitions rather than reading the summary field.
    ReviewStateTransition,
    /// Local project/task JSONL work item (project domain, reserved).
    LocalTask,
    /// File, patch, report, or generated output linked to work.
    Artifact,
    /// Evidence for a claim, test, or check.
    Verification,
    /// Command output or terminal evidence.
    CommandEvidence,
    // ── M2 trajectory-importer node kinds (docs/schema/agent-memory.md §4) ───
    /// A bounded attempt to complete a task (M2 trajectory import).
    AgentRun,
    /// One turn within an agent run: assistant action + observation (M2).
    AgentTurn,
    /// Structured tool invocation and result handle (M2).
    ToolCall,
    /// Shell command with exit status and output handle (M2).
    CommandRun,
    /// File path, diff handle, and edit provenance (M2).
    FileEdit,
    /// Patch content, validation status, and source trajectory (M2).
    PatchArtifact,
    // ── Design-doc node kinds (docs/schema/doc-ingest.md, issue #149) ────────
    /// Architecture decision document artifact (artifact domain). Materializes
    /// the reserved `ADR` shape from `docs/schema/agent-actions.md` §10.
    #[serde(rename = "ADR")]
    Adr,
    /// Product requirements document artifact (artifact domain). Materializes
    /// the reserved `PRD` shape from `docs/schema/agent-actions.md` §10.
    #[serde(rename = "PRD")]
    Prd,
    /// Implementation or project plan document artifact (artifact domain).
    /// Materializes the reserved `Plan` shape from
    /// `docs/schema/agent-actions.md` §10; named `PlanDoc` because `Plan` is
    /// already the project-domain task-plan kind.
    #[serde(rename = "PlanDoc")]
    PlanDoc,
    /// Failed command, invalid patch, or blocked workflow (M2).
    Failure,
    /// Durable decision inferred from explicit context (reserved, agent-memory §4a).
    Decision,
    // ── Verification-domain node kinds (docs/schema/verification.md) ─────────
    /// One test command invocation that ran one or more tests (verification domain).
    TestRun,
    /// CI/CD run status — reserved for M9-adjacent project-graph integration.
    CIStatus,
    /// Criterion/cargo-bench/perf benchmark result — reserved.
    BenchmarkRun,
    /// Coverage tool output with per-file/per-line coverage data — reserved.
    CoverageReport,
    /// Verus/Kani/CBMC/Lean/Coq proof outcome — reserved.
    ProofResult,
    // ── User-context node kinds (docs/schema/user-context.md) ────────────────
    /// Proposal to promote repeated evidence into a durable user-context rule.
    PromoteCandidate,
    /// Append-only prompt shown to an operator for a promotion candidate.
    PromotionPrompt,
    /// Append-only operator decision on a promotion prompt.
    PromotionDecision,
    /// Approved durable preference.
    Preference,
    /// Approved durable workflow rule.
    WorkflowRule,
    /// Approved durable naming convention.
    NamingDecision,
    /// Approved durable constraint.
    Constraint,
    // ── M3 Codex importer node kinds (docs/schema/agent-memory.md) ────────────
    /// Token and cost accounting record for an agent turn (M3 Codex import).
    CostUsage,
    // ── Retraction node kind (issue #231) ─────────────────────────────────────
    /// Auditable operator retraction event for a persisted record. Records who
    /// retracted the target, when (transaction time), the reason, and the prior
    /// record handle, so logical retraction never leaves a silent hole.
    Retraction,
    // ── Retirement receipt node kinds (issue #156) ───────────────────────────
    /// Auditable retirement receipt for an agent-memory observation-class
    /// record. Records who retired the target (`agent_id`), when on the
    /// transaction-time axis (`transaction_time`), the typed reason from the
    /// closed set (`text`: `superseded` / `drifted` / `contradicted` /
    /// `operator-decision`), and the cited evidence handle(s)
    /// (`evidence_links`). The receipt never mutates the target's provenance
    /// in place: retirement is logical, and recall excludes the target while
    /// the latest receipt for it is a retirement.
    RetirementReceipt,
    /// Auditable reinstatement receipt returning a retired record to active
    /// recall (issue #156). Records who reinstated the target (`agent_id`),
    /// when (`transaction_time`), and why (`text`, free text). The latest
    /// receipt for a target decides its recall state, so the retire/reinstate
    /// trail stays complete and queryable.
    ReinstatementReceipt,
    // ── Log-signature node kinds (docs/schema/log-graph.md, issues #319/#320) ─
    /// A captured log source artifact (one scanned log file). Carries the
    /// artifact hash, format, and line count in its `log` payload.
    LogSource,
    /// A deduplicated error fingerprint. One `ErrorSignature` per distinct
    /// `template-v1` normalization; carries the redacted template excerpt,
    /// severity, and total occurrence count.
    ErrorSignature,
    /// A bounded exemplar occurrence of a signature (capped per signature/source).
    LogEvent,
    /// An hourly occurrence-count bucket aggregating a signature over time.
    LogOccurrenceBucket,
    // ── Span node kinds (docs/schema/span-rollup.md, ADR spans-in-the-index) ─
    /// One instrumented code path of one service at one revision.
    SpanSignature,
    /// One hour of one span signature: counts, errors and latency.
    SpanBucket,
}

impl NodeKind {
    /// Whether a working-tree `eg scan` / `eg refresh` emits nodes of this
    /// kind: the tree-shaped code facts a history replay ALSO stamps at each
    /// commit. History-only kinds (`Commit`, `Change`, the replay tip and
    /// window) and every non-code domain answer `false`.
    ///
    /// A refresh retires a HEAD-stamped record of a `true` kind that the
    /// working tree no longer produces (`incremental::head_stale_tombstones`);
    /// it never retires a history-only record. Exhaustive (#247): a new kind
    /// fails to compile until classified.
    #[must_use]
    pub const fn is_working_tree_scan_kind(self) -> bool {
        match self {
            Self::Repository
            | Self::File
            | Self::Module
            | Self::Symbol
            | Self::Import
            | Self::Diagnostic
            | Self::PanicRiskSite
            | Self::DebtMarker
            | Self::UnsafeSite
            | Self::LintSuppression
            | Self::DependencyDeclaration
            | Self::ScanCoverage => true,
            Self::HistoryReplayWindow
            | Self::HistoryReplayTip
            | Self::Commit
            | Self::Change
            | Self::SemanticDrift
            | Self::EmbeddingModel
            | Self::EmbeddingVector
            | Self::Agent
            | Self::AgentSession
            | Self::Observation
            | Self::Task
            | Self::AcceptanceCriterion
            | Self::ExternalLink
            | Self::Product
            | Self::Project
            | Self::Plan
            | Self::GitHubIssue
            | Self::PR
            | Self::Review
            | Self::ExternalIdentity
            | Self::ReviewStateTransition
            | Self::LocalTask
            | Self::Artifact
            | Self::Verification
            | Self::CommandEvidence
            | Self::AgentRun
            | Self::AgentTurn
            | Self::ToolCall
            | Self::CommandRun
            | Self::FileEdit
            | Self::PatchArtifact
            | Self::Adr
            | Self::Prd
            | Self::PlanDoc
            | Self::Failure
            | Self::Decision
            | Self::TestRun
            | Self::CIStatus
            | Self::BenchmarkRun
            | Self::CoverageReport
            | Self::ProofResult
            | Self::PromoteCandidate
            | Self::PromotionPrompt
            | Self::PromotionDecision
            | Self::Preference
            | Self::WorkflowRule
            | Self::NamingDecision
            | Self::Constraint
            | Self::CostUsage
            | Self::Retraction
            | Self::RetirementReceipt
            | Self::ReinstatementReceipt
            | Self::LogSource
            | Self::ErrorSignature
            | Self::LogEvent
            | Self::LogOccurrenceBucket
            | Self::SpanSignature
            | Self::SpanBucket => false,
        }
    }

    /// Every node kind, in declaration order.
    ///
    /// The embedded adapter writes one store-side node label per kind
    /// (`node_label(kind) == kind.as_str()`), so this doubles as the inventory
    /// of node labels Egregore can ever write (issue #486).
    ///
    /// `node_kind_all_matches_the_enum_definition` pins it exhaustive against an
    /// INDEPENDENT oracle: `serde`'s unknown-variant error, which the derive
    /// macro regenerates from the enum definition itself. Adding a variant
    /// without listing it here fails that test. (A guard that merely iterated
    /// this array would be circular and could not fail.)
    pub const ALL: [Self; 70] = [
        Self::Repository,
        Self::File,
        Self::Module,
        Self::Symbol,
        Self::Import,
        Self::Diagnostic,
        Self::PanicRiskSite,
        Self::DebtMarker,
        Self::UnsafeSite,
        Self::LintSuppression,
        Self::DependencyDeclaration,
        Self::ScanCoverage,
        Self::HistoryReplayWindow,
        Self::HistoryReplayTip,
        Self::Commit,
        Self::Change,
        Self::SemanticDrift,
        Self::EmbeddingModel,
        Self::EmbeddingVector,
        Self::Agent,
        Self::AgentSession,
        Self::Observation,
        Self::Task,
        Self::AcceptanceCriterion,
        Self::ExternalLink,
        Self::Product,
        Self::Project,
        Self::Plan,
        Self::GitHubIssue,
        Self::PR,
        Self::Review,
        Self::ExternalIdentity,
        Self::ReviewStateTransition,
        Self::LocalTask,
        Self::Artifact,
        Self::Verification,
        Self::CommandEvidence,
        Self::AgentRun,
        Self::AgentTurn,
        Self::ToolCall,
        Self::CommandRun,
        Self::FileEdit,
        Self::PatchArtifact,
        Self::Adr,
        Self::Prd,
        Self::PlanDoc,
        Self::Failure,
        Self::Decision,
        Self::TestRun,
        Self::CIStatus,
        Self::BenchmarkRun,
        Self::CoverageReport,
        Self::ProofResult,
        Self::PromoteCandidate,
        Self::PromotionPrompt,
        Self::PromotionDecision,
        Self::Preference,
        Self::WorkflowRule,
        Self::NamingDecision,
        Self::Constraint,
        Self::CostUsage,
        Self::Retraction,
        Self::RetirementReceipt,
        Self::ReinstatementReceipt,
        Self::LogSource,
        Self::ErrorSignature,
        Self::LogEvent,
        Self::LogOccurrenceBucket,
        Self::SpanSignature,
        Self::SpanBucket,
    ];

    /// Returns the serialized node kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Repository => "Repository",
            Self::File => "File",
            Self::Module => "Module",
            Self::Symbol => "Symbol",
            Self::Import => "Import",
            Self::Diagnostic => "Diagnostic",
            Self::PanicRiskSite => "PanicRiskSite",
            Self::DebtMarker => "DebtMarker",
            Self::UnsafeSite => "UnsafeSite",
            Self::LintSuppression => "LintSuppression",
            Self::DependencyDeclaration => "DependencyDeclaration",
            Self::ScanCoverage => "ScanCoverage",
            Self::HistoryReplayWindow => "HistoryReplayWindow",
            Self::HistoryReplayTip => "HistoryReplayTip",
            Self::Commit => "Commit",
            Self::Change => "Change",
            Self::SemanticDrift => "SemanticDrift",
            Self::EmbeddingModel => "EmbeddingModel",
            Self::EmbeddingVector => "EmbeddingVector",
            Self::Agent => "Agent",
            Self::AgentSession => "AgentSession",
            Self::Observation => "Observation",
            Self::Task => "Task",
            Self::AcceptanceCriterion => "AcceptanceCriterion",
            Self::ExternalLink => "ExternalLink",
            Self::Product => "Product",
            Self::Project => "Project",
            Self::Plan => "Plan",
            Self::GitHubIssue => "GitHubIssue",
            Self::PR => "PR",
            Self::Review => "Review",
            Self::ExternalIdentity => "ExternalIdentity",
            Self::ReviewStateTransition => "ReviewStateTransition",
            Self::LocalTask => "LocalTask",
            Self::Artifact => "Artifact",
            Self::Verification => "Verification",
            Self::CommandEvidence => "CommandEvidence",
            Self::AgentRun => "AgentRun",
            Self::AgentTurn => "AgentTurn",
            Self::ToolCall => "ToolCall",
            Self::CommandRun => "CommandRun",
            Self::FileEdit => "FileEdit",
            Self::PatchArtifact => "PatchArtifact",
            Self::Adr => "ADR",
            Self::Prd => "PRD",
            Self::PlanDoc => "PlanDoc",
            Self::Failure => "Failure",
            Self::Decision => "Decision",
            Self::TestRun => "TestRun",
            Self::CIStatus => "CIStatus",
            Self::BenchmarkRun => "BenchmarkRun",
            Self::CoverageReport => "CoverageReport",
            Self::ProofResult => "ProofResult",
            Self::PromoteCandidate => "PromoteCandidate",
            Self::PromotionPrompt => "PromotionPrompt",
            Self::PromotionDecision => "PromotionDecision",
            Self::Preference => "Preference",
            Self::WorkflowRule => "WorkflowRule",
            Self::NamingDecision => "NamingDecision",
            Self::Constraint => "Constraint",
            Self::CostUsage => "CostUsage",
            Self::Retraction => "Retraction",
            Self::RetirementReceipt => "RetirementReceipt",
            Self::ReinstatementReceipt => "ReinstatementReceipt",
            Self::LogSource => "LogSource",
            Self::ErrorSignature => "ErrorSignature",
            Self::LogEvent => "LogEvent",
            Self::LogOccurrenceBucket => "LogOccurrenceBucket",
            Self::SpanSignature => "SpanSignature",
            Self::SpanBucket => "SpanBucket",
        }
    }
}

/// Initial graph edge labels.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EdgeLabel {
    /// Hierarchical ownership.
    Contains,
    /// Definition ownership.
    Defines,
    /// Import declaration ownership.
    Imports,
    /// Best-effort syntactic reference.
    References,
    /// Best-effort call relationship.
    Calls,
    /// Syntactically resolvable implementation relationship.
    Implements,
    /// Weaker unresolved mention relationship.
    Mentions,
    /// Entity changed in a Git commit.
    ChangedIn,
    /// Git commit ancestry.
    ParentOf,
    /// Semantic drift measurement target.
    DriftsFrom,
    /// Semantic drift prior-version target.
    DriftsPrior,
    /// Semantic drift measurement model edge.
    MeasuredBy,
    /// Agent session belongs to an agent.
    SessionOf,
    /// Entity was authored by an agent session.
    AuthoredBy,
    /// Entity has supporting evidence.
    HasEvidence,
    // ── Cross-domain edge registry (docs/schema/agent-memory.md) ─────────────
    /// Agent-memory node observes a code-graph entity.
    Observes,
    /// Agent-memory node mentions a specific symbol.
    MentionsSymbol,
    /// Agent-memory node cites a file that was touched.
    TouchedFile,
    /// Agent-memory node produced a patch artifact.
    ProducedPatch,
    /// Agent-memory tool call produced verification evidence.
    ProducedEvidence,
    /// Agent-memory node is validated by an evidence record.
    ValidatedBy,
    /// Project acceptance criterion is closed by verification evidence.
    ClosesAcceptanceCriterion,
    /// Project acceptance criterion belongs to a task.
    OwnedByTask,
    /// Project record points to its external source handle.
    ExternalHandle,
    /// Project task depends on another project task (issue #161). FROM
    /// `project.Task` TO `project.Task`; emitted only from the latest revision
    /// of the declaring task's local JSONL row. Edges never name unresolved
    /// targets: unknown `depends_on` entries become `[unresolved_dependency]`
    /// diagnostics instead. Self-dependencies are emitted as edges and surface
    /// as query-time cycle diagnostics.
    DependsOn,
    /// Project task intends to touch a code-graph file.
    TouchesFile,
    /// Project PR `Task` was merged as a specific code-graph `Commit`
    /// (issue #333; consumed by #334/#338). FROM `project.Task` TO
    /// `codegraph.Commit`; emitted only when a seeded code graph resolves the
    /// PR's `merge_commit_sha` to exactly one `Commit`.
    MergedAs,
    /// Project `Review` was anchored to a specific code-graph `Commit`
    /// (issue #334; the review-side mirror of [`Self::MergedAs`]). FROM
    /// `project.Review` TO `codegraph.Commit`; emitted only when a seeded code
    /// graph resolves the review's `review_commit_sha` (the GitHub payload's
    /// `commit_id`, the exact commit the reviewer looked at) to exactly one
    /// `Commit`. "Anchored at this SHA" is never "approved all changes in a
    /// range": it names the tree the review observed, not a verdict on it.
    ReviewsCommit,
    /// Project `Review` was authored by a source-system `ExternalIdentity`
    /// (issue #335). FROM `project.Review` TO `project.ExternalIdentity`;
    /// emitted for every `Review` whose payload carries an author login. A
    /// binding names who wrote the review, never a verdict on its content.
    ReviewedBy,
    /// Project PR `Task` requested review from a source-system
    /// `ExternalIdentity` (issue #335). FROM `project.Task` TO
    /// `project.ExternalIdentity`; one edge per requested-reviewer login on the
    /// PR. A request is an invitation to review, never proof a review happened.
    RequestedReviewFrom,
    /// A `ReviewStateTransition` transitions a `Review` (issue #336). FROM
    /// `project.ReviewStateTransition` TO `project.Review`; emitted only for a
    /// `review_dismissed` timeline event (which names the dismissed review). The
    /// edge names WHICH review a transition acted on — it never re-writes the
    /// review's current `review_state` summary and never asserts the transition
    /// was correct. `review_requested` / `review_request_removed` transitions
    /// name no review and mint no edge.
    TransitionsReview,
    /// Agent-memory node describes a failure on a code entity.
    FailedOn,
    /// Agent-memory node explains a code change.
    ExplainsChange,
    /// Agent-memory node references a task record.
    ReferencesTask,
    /// Agent-memory node contradicts another record.
    Contradicts,
    /// Agent-memory node supersedes another record.
    Supersedes,
    /// User-context candidate was proposed by an agent-memory observation.
    ProposedBy,
    /// Prompt was issued for a promotion candidate.
    PromptedFor,
    /// Decision was made on a promotion candidate.
    DecidedOn,
    /// Approval materialized a durable user-context record.
    MaterializedAs,
    /// Durable user-context record was revoked by a decision.
    RevokedBy,
    /// Durable user-context record is scoped to a repository.
    ScopedToRepo,
    /// Generic weak relationship between any two records.
    RelatesTo,
    // ── Log-signature edge labels (docs/schema/log-graph.md, issues #319/#320) ─
    /// A `LogEvent` exemplar is fingerprinted as an `ErrorSignature` (structural).
    FingerprintedAs,
    /// A `LogEvent` / `ErrorSignature` was captured from a `LogSource` (structural).
    CapturedFrom,
    /// A `LogOccurrenceBucket` aggregates an `ErrorSignature` (structural).
    Aggregates,
    /// A log backtrace frame resolves to a code-graph `Symbol` (evidence link,
    /// reserved for #322/#323; declared here as schema groundwork, not emitted
    /// by `scan-logs`).
    FrameResolvesTo,
    /// An `ErrorSignature` was emitted during a verification/agent run (evidence
    /// link, reserved for #322/#323; declared here, not emitted by `scan-logs`).
    EmittedDuring,
    /// A struct-literal construction site `Type { … }`: constructing Symbol →
    /// constructed type's definition Symbol (issue #443). Code-graph topology,
    /// not an evidence link.
    Constructs,
    /// A route-registration macro invocation (`routes![handler_a, handler_b]`):
    /// the Symbol owning the registration site → each registered handler Symbol
    /// (issue #445). Code-graph topology, not an evidence link.
    RegistersRoute,
}

impl EdgeLabel {
    /// Every edge label, in declaration order.
    ///
    /// The embedded adapter writes one store-side edge type per label
    /// (`create_edge(.., label.as_str(), ..)`), so this doubles as the inventory
    /// of edge types Egregore can ever write (issue #486).
    /// `edge_label_all_matches_the_enum_definition` pins it exhaustive against
    /// the same independent `serde` oracle [`NodeKind::ALL`] uses.
    pub const ALL: [Self; 50] = [
        Self::Contains,
        Self::Defines,
        Self::Imports,
        Self::References,
        Self::Calls,
        Self::Implements,
        Self::Mentions,
        Self::ChangedIn,
        Self::ParentOf,
        Self::DriftsFrom,
        Self::DriftsPrior,
        Self::MeasuredBy,
        Self::SessionOf,
        Self::AuthoredBy,
        Self::HasEvidence,
        Self::Observes,
        Self::MentionsSymbol,
        Self::TouchedFile,
        Self::ProducedPatch,
        Self::ProducedEvidence,
        Self::ValidatedBy,
        Self::ClosesAcceptanceCriterion,
        Self::OwnedByTask,
        Self::ExternalHandle,
        Self::DependsOn,
        Self::TouchesFile,
        Self::MergedAs,
        Self::ReviewsCommit,
        Self::ReviewedBy,
        Self::RequestedReviewFrom,
        Self::TransitionsReview,
        Self::FailedOn,
        Self::ExplainsChange,
        Self::ReferencesTask,
        Self::Contradicts,
        Self::Supersedes,
        Self::ProposedBy,
        Self::PromptedFor,
        Self::DecidedOn,
        Self::MaterializedAs,
        Self::RevokedBy,
        Self::ScopedToRepo,
        Self::RelatesTo,
        Self::FingerprintedAs,
        Self::CapturedFrom,
        Self::Aggregates,
        Self::FrameResolvesTo,
        Self::EmittedDuring,
        Self::Constructs,
        Self::RegistersRoute,
    ];

    /// Parses an edge label from its wire string.  Returns `None` for unknown labels.
    #[must_use]
    pub fn from_relation(s: &str) -> Option<Self> {
        match s {
            "CONTAINS" => Some(Self::Contains),
            "DEFINES" => Some(Self::Defines),
            "IMPORTS" => Some(Self::Imports),
            "REFERENCES" => Some(Self::References),
            "CALLS" => Some(Self::Calls),
            "IMPLEMENTS" => Some(Self::Implements),
            "MENTIONS" => Some(Self::Mentions),
            "CHANGED_IN" => Some(Self::ChangedIn),
            "PARENT_OF" => Some(Self::ParentOf),
            "DRIFTS_FROM" => Some(Self::DriftsFrom),
            "DRIFTS_PRIOR" => Some(Self::DriftsPrior),
            "MEASURED_BY" => Some(Self::MeasuredBy),
            "SESSION_OF" => Some(Self::SessionOf),
            "AUTHORED_BY" => Some(Self::AuthoredBy),
            "HAS_EVIDENCE" => Some(Self::HasEvidence),
            "OBSERVES" => Some(Self::Observes),
            "MENTIONS_SYMBOL" => Some(Self::MentionsSymbol),
            "TOUCHED_FILE" => Some(Self::TouchedFile),
            "PRODUCED_PATCH" => Some(Self::ProducedPatch),
            "PRODUCED_EVIDENCE" => Some(Self::ProducedEvidence),
            "VALIDATED_BY" => Some(Self::ValidatedBy),
            "CLOSES_ACCEPTANCE_CRITERION" => Some(Self::ClosesAcceptanceCriterion),
            "OWNED_BY_TASK" => Some(Self::OwnedByTask),
            "EXTERNAL_HANDLE" => Some(Self::ExternalHandle),
            "DEPENDS_ON" => Some(Self::DependsOn),
            "TOUCHES_FILE" => Some(Self::TouchesFile),
            "MERGED_AS" => Some(Self::MergedAs),
            "REVIEWS_COMMIT" => Some(Self::ReviewsCommit),
            "REVIEWED_BY" => Some(Self::ReviewedBy),
            "REQUESTED_REVIEW_FROM" => Some(Self::RequestedReviewFrom),
            "TRANSITIONS_REVIEW" => Some(Self::TransitionsReview),
            "FAILED_ON" => Some(Self::FailedOn),
            "EXPLAINS_CHANGE" => Some(Self::ExplainsChange),
            "REFERENCES_TASK" => Some(Self::ReferencesTask),
            "CONTRADICTS" => Some(Self::Contradicts),
            "SUPERSEDES" => Some(Self::Supersedes),
            "PROPOSED_BY" => Some(Self::ProposedBy),
            "PROMPTED_FOR" => Some(Self::PromptedFor),
            "DECIDED_ON" => Some(Self::DecidedOn),
            "MATERIALIZED_AS" => Some(Self::MaterializedAs),
            "REVOKED_BY" => Some(Self::RevokedBy),
            "SCOPED_TO_REPO" => Some(Self::ScopedToRepo),
            "RELATES_TO" => Some(Self::RelatesTo),
            "FINGERPRINTED_AS" => Some(Self::FingerprintedAs),
            "CAPTURED_FROM" => Some(Self::CapturedFrom),
            "AGGREGATES" => Some(Self::Aggregates),
            "FRAME_RESOLVES_TO" => Some(Self::FrameResolvesTo),
            "EMITTED_DURING" => Some(Self::EmittedDuring),
            "CONSTRUCTS" => Some(Self::Constructs),
            "REGISTERS_ROUTE" => Some(Self::RegistersRoute),
            _ => None,
        }
    }

    /// Returns `true` when this label is permitted in an evidence link citation.
    ///
    /// Code-graph-internal labels (`CONTAINS`, `DEFINES`, `CALLS`, etc.) are
    /// reserved for the extractor and must not appear in evidence links.
    #[must_use]
    pub const fn is_evidence_link_label(self) -> bool {
        matches!(
            self,
            Self::HasEvidence
                | Self::Observes
                | Self::MentionsSymbol
                | Self::TouchedFile
                | Self::ProducedPatch
                | Self::ProducedEvidence
                | Self::ValidatedBy
                | Self::ClosesAcceptanceCriterion
                | Self::OwnedByTask
                | Self::ExternalHandle
                | Self::DependsOn
                | Self::TouchesFile
                | Self::MergedAs
                | Self::ReviewsCommit
                | Self::ReviewedBy
                | Self::RequestedReviewFrom
                | Self::TransitionsReview
                | Self::FailedOn
                | Self::ExplainsChange
                | Self::ReferencesTask
                | Self::Contradicts
                | Self::Supersedes
                | Self::RelatesTo
                | Self::FrameResolvesTo
                | Self::EmittedDuring
        )
    }

    /// Returns `true` when this label belongs to the codegraph topology set and
    /// must not appear on agent-memory (`agent_memory:v1:`) edge records.
    ///
    /// Agent-memory structural labels (`SESSION_OF`, `AUTHORED_BY`) and the full
    /// evidence-link registry are permitted; only extractor-specific topology labels
    /// such as `CONTAINS`, `CALLS`, `DEFINES`, etc. are rejected.
    #[must_use]
    pub const fn is_codegraph_topology_label(self) -> bool {
        matches!(
            self,
            Self::Contains
                | Self::Defines
                | Self::Imports
                | Self::References
                | Self::Calls
                | Self::Implements
                | Self::Mentions
                | Self::ChangedIn
                | Self::ParentOf
                | Self::DriftsFrom
                | Self::DriftsPrior
                | Self::MeasuredBy
                | Self::Constructs
                | Self::RegistersRoute
        )
    }

    /// Returns the serialized edge label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Contains => "CONTAINS",
            Self::Defines => "DEFINES",
            Self::Imports => "IMPORTS",
            Self::References => "REFERENCES",
            Self::Calls => "CALLS",
            Self::Implements => "IMPLEMENTS",
            Self::Mentions => "MENTIONS",
            Self::ChangedIn => "CHANGED_IN",
            Self::ParentOf => "PARENT_OF",
            Self::DriftsFrom => "DRIFTS_FROM",
            Self::DriftsPrior => "DRIFTS_PRIOR",
            Self::MeasuredBy => "MEASURED_BY",
            Self::SessionOf => "SESSION_OF",
            Self::AuthoredBy => "AUTHORED_BY",
            Self::HasEvidence => "HAS_EVIDENCE",
            Self::Observes => "OBSERVES",
            Self::MentionsSymbol => "MENTIONS_SYMBOL",
            Self::TouchedFile => "TOUCHED_FILE",
            Self::ProducedPatch => "PRODUCED_PATCH",
            Self::ProducedEvidence => "PRODUCED_EVIDENCE",
            Self::ValidatedBy => "VALIDATED_BY",
            Self::ClosesAcceptanceCriterion => "CLOSES_ACCEPTANCE_CRITERION",
            Self::OwnedByTask => "OWNED_BY_TASK",
            Self::ExternalHandle => "EXTERNAL_HANDLE",
            Self::DependsOn => "DEPENDS_ON",
            Self::TouchesFile => "TOUCHES_FILE",
            Self::MergedAs => "MERGED_AS",
            Self::ReviewsCommit => "REVIEWS_COMMIT",
            Self::ReviewedBy => "REVIEWED_BY",
            Self::RequestedReviewFrom => "REQUESTED_REVIEW_FROM",
            Self::TransitionsReview => "TRANSITIONS_REVIEW",
            Self::FailedOn => "FAILED_ON",
            Self::ExplainsChange => "EXPLAINS_CHANGE",
            Self::ReferencesTask => "REFERENCES_TASK",
            Self::Contradicts => "CONTRADICTS",
            Self::Supersedes => "SUPERSEDES",
            Self::ProposedBy => "PROPOSED_BY",
            Self::PromptedFor => "PROMPTED_FOR",
            Self::DecidedOn => "DECIDED_ON",
            Self::MaterializedAs => "MATERIALIZED_AS",
            Self::RevokedBy => "REVOKED_BY",
            Self::ScopedToRepo => "SCOPED_TO_REPO",
            Self::RelatesTo => "RELATES_TO",
            Self::FingerprintedAs => "FINGERPRINTED_AS",
            Self::CapturedFrom => "CAPTURED_FROM",
            Self::Aggregates => "AGGREGATES",
            Self::FrameResolvesTo => "FRAME_RESOLVES_TO",
            Self::EmittedDuring => "EMITTED_DURING",
            Self::Constructs => "CONSTRUCTS",
            Self::RegistersRoute => "REGISTERS_ROUTE",
        }
    }

    /// The node kinds that may carry this relation as an inline
    /// `evidence_links` entry, or `None` when the relation puts no limit on
    /// its source kind (issue #549).
    ///
    /// This is the one table both the write path
    /// (`validate_evidence_endpoint_constraints`) and the offline `eg validate`
    /// evidence-link gate read, so the two can never disagree about which
    /// source kinds a relation allows. It follows the FROM-kind column of
    /// `docs/schema/agent-memory.md` §6a; `ValidatedBy`, `ProducedPatch` and
    /// `TouchedFile` also admit the legacy and verification kinds the write path
    /// has always accepted. The match has no wildcard arm, so a new label
    /// fails to compile until it is classified (#247).
    #[must_use]
    pub const fn evidence_link_source_kinds(self) -> Option<&'static [NodeKind]> {
        match self {
            // A Decision cites the code it is about with OBSERVES and the
            // commit it explains with EXPLAINS_CHANGE, exactly as an
            // Observation does (issue #549).
            Self::Observes | Self::ExplainsChange => {
                Some(&[NodeKind::Observation, NodeKind::Decision])
            }
            Self::ValidatedBy => Some(&[
                NodeKind::Observation,
                NodeKind::Decision,
                NodeKind::AgentRun,
            ]),
            Self::ProducedPatch => {
                Some(&[NodeKind::FileEdit, NodeKind::AgentTurn, NodeKind::AgentRun])
            }
            Self::ProducedEvidence => Some(&[NodeKind::ToolCall]),
            Self::TouchedFile => Some(&[
                NodeKind::FileEdit,
                NodeKind::ToolCall,
                NodeKind::CommandRun,
                NodeKind::TestRun,
                NodeKind::CIStatus,
                NodeKind::PatchArtifact,
            ]),
            Self::FailedOn => Some(&[NodeKind::TestRun, NodeKind::CIStatus, NodeKind::Failure]),
            Self::Contains
            | Self::Defines
            | Self::Imports
            | Self::References
            | Self::Calls
            | Self::Implements
            | Self::Mentions
            | Self::ChangedIn
            | Self::ParentOf
            | Self::DriftsFrom
            | Self::DriftsPrior
            | Self::MeasuredBy
            | Self::SessionOf
            | Self::AuthoredBy
            | Self::HasEvidence
            | Self::MentionsSymbol
            | Self::ClosesAcceptanceCriterion
            | Self::OwnedByTask
            | Self::ExternalHandle
            | Self::DependsOn
            | Self::TouchesFile
            | Self::MergedAs
            | Self::ReviewsCommit
            | Self::ReviewedBy
            | Self::RequestedReviewFrom
            | Self::TransitionsReview
            | Self::ReferencesTask
            | Self::Contradicts
            | Self::Supersedes
            | Self::ProposedBy
            | Self::PromptedFor
            | Self::DecidedOn
            | Self::MaterializedAs
            | Self::RevokedBy
            | Self::ScopedToRepo
            | Self::RelatesTo
            | Self::FingerprintedAs
            | Self::CapturedFrom
            | Self::Aggregates
            | Self::FrameResolvesTo
            | Self::EmittedDuring
            | Self::Constructs
            | Self::RegistersRoute => None,
        }
    }
}

/// One routing-attribute fact captured on a handler `Symbol` node (issue #445).
///
/// `method` is the uppercased attribute identifier (`GET`, `POST`, `PUT`,
/// `DELETE`, `PATCH`, `HEAD`, `OPTIONS`); `path` is the first string-literal
/// argument inside the attribute (`/api/v1/contacts`). Additive metadata; never
/// an identity input.
#[derive(
    schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct RouteAnnotation {
    /// HTTP method, uppercased from the attribute identifier.
    pub method: String,
    /// Route path, the first string literal in the attribute.
    pub path: String,
}

/// Maximum number of characters captured from one `#[deprecated]` attribute
/// payload (`since` or `note`) (issue #249).
///
/// The bound keeps graph records small and deterministic: a longer attribute
/// literal is stored as its verbatim first-`MAX_DEPRECATION_STRING_LEN`
/// characters, with no truncation marker synthesized (a marker would not be
/// the attribute's text).
pub const MAX_DEPRECATION_STRING_LEN: usize = 256;

/// Deprecation-annotation facts captured from a Rust `#[deprecated]`
/// attribute on a `Symbol` node (issue #249).
///
/// The mark's *presence* is the deprecation fact: a bare `#[deprecated]`
/// yields a mark with both payloads `None`. Absent `since` / `note` are
/// never synthesized from elsewhere — absent is the documented absent
/// value.
///
/// Additive per `docs/schema/schema-versioning.md` §2, and **never an identity
/// input**: the stable ID preimage is unchanged, so stamping deprecation
/// facts never moves a record ID.
#[derive(
    schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct DeprecationMark {
    /// The `since` value from `#[deprecated(since = "...")]`, passed through
    /// redaction policy v1 like issue #124 doc facts and then bounded to
    /// [`MAX_DEPRECATION_STRING_LEN`] chars (redact first, so the bound can
    /// never cut a secret into an undetectable prefix). Absent when the
    /// attribute did not carry `since`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// The `note` value from `#[deprecated(note = "...")]` or the
    /// `#[deprecated = "..."]` shorthand, bounded and redacted the same way.
    /// Absent when the attribute did not carry a note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Closed vocabulary of attribute-application scopes for a lint suppression
/// (issue #227).
#[derive(
    Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LintSuppressionScope {
    /// An outer `#[allow(...)]` on an item, or a `#![allow(...)]` inside a
    /// non-module body (e.g. a function body): the suppression applies to the
    /// annotated item.
    Item,
    /// A `#![allow(...)]` at the start of a module body: the suppression
    /// applies to the whole module.
    Module,
    /// A `#![allow(...)]` at the crate root (`source_file`): the suppression
    /// applies to the whole crate.
    Crate,
}

impl LintSuppressionScope {
    /// Returns the serialized scope string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Item => "item",
            Self::Module => "module",
            Self::Crate => "crate",
        }
    }
}

/// Deterministic `#[allow(...)]` / `#![allow(...)]` suppression facts carried
/// by a `LintSuppression` node (issue #227).
///
/// Additive per `docs/schema/schema-versioning.md` §2, and **never an identity
/// input**: the stable ID preimage is unchanged, so stamping suppression facts
/// never moves a record ID.
#[derive(
    Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct LintSuppressionFacts {
    /// Lint names silenced by the attribute, sorted and deduplicated
    /// (`dead_code`, `clippy::too_many_arguments`, …). Multi-lint forms
    /// contribute one entry per lint-path token; non-path tokens in the
    /// attribute's token tree contribute nothing.
    pub lints: Vec<String>,
    /// The closed attribute-application scope.
    pub scope: LintSuppressionScope,
    /// Whether an adjacent comment (a line or block comment — doc comments
    /// included — ending on the line directly above the attribute, or on the
    /// same line after it) was detected at extraction time. A justification
    /// *signal*, never a verdict on whether the suppression is warranted.
    pub has_justification: bool,
    /// Whether the attribute is an inner `#![allow(...)]` (`true`) or an
    /// outer `#[allow(...)]` (`false`). The query lane keys its
    /// enclosing-symbol rule on this: an outer attribute annotates the
    /// *following* item (nearest following symbol), while an inner attribute
    /// applies to the *enclosing* item (innermost containing symbol).
    pub is_inner: bool,
}

/// Non-call entry-point classification for one `Symbol` node (issue #240).
///
/// The mark's *presence* is the entry-point fact: the item is a recognized
/// non-call entry point, so the dead-code triage lane excludes it from the
/// candidate set. The closed [`EntryPointKind`] vocabulary names which one.
///
/// Additive per `docs/schema/schema-versioning.md` §2, and **never an identity
/// input**: the stable ID preimage is unchanged, so stamping entry-point
/// facts never moves a record ID.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct EntryPointMark {
    /// Which closed entry-point class the item belongs to.
    pub kind: EntryPointKind,
}

/// Closed vocabulary of recognized non-call entry points (issue #240).
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum EntryPointKind {
    /// `#[test]` / `#[bench]`, or a path attribute ending in `::test` /
    /// `::bench` (e.g. `#[tokio::test]`): a test-harness entry point.
    Test,
    /// `#[no_mangle]` / `#[export_name = "..."]`: an FFI export reachable
    /// from outside the crate without a recorded call edge.
    FfiExport,
    /// A free `fn main` in a binary crate root (`src/main.rs`,
    /// `src/bin/**`): the binary's entry point.
    BinaryEntry,
}

/// Deterministic test-vs-production classification of one `Symbol` or `File`
/// node (issue #238).
///
/// The full decision procedure lives in
/// `docs/cli/test-production-roles.md`; in short, `Test` iff the item
/// carries a test-family attribute (`#[test]`, `#[tokio::test]`, `#[bench]`,
/// or another `*::test` / `*::bench` path), sits lexically inside a
/// `#[cfg(test)]`-gated module (directly or through an enclosing gated
/// `mod`), or lives under a top-level `tests/` or `benches/` root —
/// `Production` otherwise. A `TrustClass::SourceDerived` fact: drawn from the
/// AST and the file path, carrying no agent-authored confidence.
///
/// Additive per `docs/schema/schema-versioning.md` §2, and **never an identity
/// input**: the stable ID preimage is unchanged, so stamping a role never
/// moves a record ID.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SymbolRole {
    /// Test code: a test-harness entry, a `#[cfg(test)]`-gated module member,
    /// or an integration-test / bench-root file.
    Test,
    /// Production (shipping) code: matched none of the test signals.
    Production,
}

impl SymbolRole {
    /// The stable wire string: `"test"` or `"production"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Production => "production",
        }
    }
}

/// Which kind of code declares the `use` lines that one file-level `IMPORTS`
/// edge stands for (issue #659).
///
/// Every `use` in a file that resolves to one module collapses into a single
/// `File -> Module|File` edge, so the edge has to say whether production code,
/// test code or both wrote them. Test scope follows [`SymbolRole`]'s rules,
/// plus a `#[cfg(test)]` on the `use` line itself.
///
/// Additive per `docs/schema/schema-versioning.md` §2, and **never an identity
/// input**.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportScope {
    /// Only production code imports the target.
    Production,
    /// Only test code imports the target.
    Test,
    /// Production code and test code both import the target.
    Both,
}

impl ImportScope {
    /// The stable wire string: `"production"`, `"test"` or `"both"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Test => "test",
            Self::Both => "both",
        }
    }

    /// Parses [`Self::as_str`]'s wire string.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "production" => Some(Self::Production),
            "test" => Some(Self::Test),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    /// The scope of an edge that stands for both operands' `use` lines.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Production, Self::Production) => Self::Production,
            (Self::Test, Self::Test) => Self::Test,
            _ => Self::Both,
        }
    }
}

/// Owning-Cargo-package attribution for one code-graph node (issue #117).
///
/// Additive per `docs/schema/schema-versioning.md` §2, and **never an identity
/// input**: `stable_id`'s preimage is unchanged, so stamping attribution never
/// moves a record ID. `docs/adr/0004-symbol-identity.md` sanctions exactly this
/// — a Cargo descriptor may refine the repository namespace later without
/// reintroducing source coordinates into symbol identity.
///
/// # Absent vs. unattributed
///
/// The field being **absent** on a node means attribution is UNKNOWN — either
/// the record predates issue #117, or it was minted by a producer other than
/// the three code-graph extraction paths (`eg scan`, `eg refresh`,
/// `eg scan-history`), which are the only ones that stamp it. A **present**
/// value carrying `status: unattributed` means attribution WAS computed and
/// there is provably no owning package. Collapsing the two would turn an
/// unknown into a fabricated "proven ownerless" claim, so no producer, reader,
/// or renderer may conflate them.
///
/// # Epistemic limit
///
/// Attribution is nearest-enclosing-manifest directory containment, never proof
/// the file is compiled into that package.
#[derive(
    schemars::JsonSchema, Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct CrateAttribution {
    /// Whether an owning package was resolved.
    pub status: CrateAttributionStatus,
    /// The owning package's declared name, exactly as written in its manifest.
    /// Present iff `status` is `attributed`; never guessed, never derived from
    /// a directory name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    /// Repo-relative path of the owning `Cargo.toml`. Present iff `status` is
    /// `attributed`, so every attribution cites the manifest it rests on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_repo_relative_path: Option<String>,
    /// Why no package owns this node. Present iff `status` is `unattributed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattributed_reason: Option<CrateAttributionReason>,
    /// The path of the file in each crate that can have it, such as
    /// `rg::store`, sorted (issue #872). Absent when the package declares no
    /// target that changes it: the crate then has the name of the package, or
    /// of the file in `src/bin`, `tests`, `examples` or `benches`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub crate_paths: Vec<String>,
}

impl CrateAttribution {
    /// The owning package name and manifest path, but ONLY when this value is
    /// one the resolver could actually have PRODUCED.
    ///
    /// Every consumer that renders or scopes on the attribution must go through
    /// here rather than reading `package_name` directly. The write path upholds
    /// these invariants, but a value read back from a store or a graph is
    /// operator-controlled (the #104 doctrine) and re-checking it is the
    /// difference between reporting what a record CLAIMS and asserting an
    /// ownership fact the resolver never produced. Fail-closed: a value failing
    /// any check owns nothing, which reads downstream exactly like an absent
    /// attribution — never like a proven-ownerless one.
    ///
    /// Four checks, each closing a distinct way a crafted record could assert
    /// ownership the ancestor walk is structurally unable to reach:
    ///
    /// 1. **Internal consistency** — `status: attributed`, both strings
    ///    present, and no `unattributed_reason`. A value carrying both an
    ///    attribution and a reason is not a stricter claim; it is a shape no
    ///    producer writes.
    /// 2. **Package name** — the name is only ever READ from `[package].name`,
    ///    gated by [`crate::manifest_deps::package_name_is_valid`] (the same
    ///    rule, shared rather than re-derived). That charset admits no
    ///    whitespace and no control characters, which is also what makes the
    ///    name safe to interpolate into the one-line `--format text` render and
    ///    to echo into a `known_packages` diagnostic.
    /// 3. **Manifest citation** — the path is only ever one the walk reached,
    ///    so it must have that shape:
    ///    [`crate::crate_attribution::manifest_path_is_repo_relative`].
    ///
    /// 4. **Crate paths**: each is one that
    ///    [`crate::cargo_targets::crate_paths`] can make.
    ///
    /// The last three matter most on the raw-text path, where the value is
    /// interpolated verbatim: without them a newline in either field forges an
    /// entire additional output line.
    #[must_use]
    pub fn owning_package(&self) -> Option<(&str, &str)> {
        if self.status != CrateAttributionStatus::Attributed || self.unattributed_reason.is_some() {
            return None;
        }
        let name = self.package_name.as_deref()?;
        let manifest = self.manifest_repo_relative_path.as_deref()?;
        if !crate::manifest_deps::package_name_is_valid(name)
            || !crate::crate_attribution::manifest_path_is_repo_relative(manifest)
            || !self
                .crate_paths
                .iter()
                .all(|path| crate::cargo_targets::is_crate_path(path))
        {
            return None;
        }
        Some((name, manifest))
    }

    /// [`Self::owning_package`], additionally requiring the cited manifest to
    /// ENCLOSE the record it rides on.
    ///
    /// Shape alone is not enough. Attribution comes from the nearest ENCLOSING
    /// manifest, so a record at `crates/beta/src/lib.rs` citing
    /// `crates/alpha/Cargo.toml` carries a pairing no walk could produce —
    /// syntactically fine, and a forged ownership claim whose citation points
    /// somewhere else entirely. Every consumer that ASSERTS ownership (the
    /// package catalog, `--package` filtering, the text render) uses this one;
    /// [`Self::owning_package`] remains for the rare caller with no record path
    /// in hand.
    ///
    /// Containment is segment-aware and reuses the walk's own ancestor
    /// enumeration, so it cannot drift from the rule it verifies.
    #[must_use]
    pub fn owning_package_for(&self, record_repo_relative_path: &str) -> Option<(&str, &str)> {
        let (name, manifest) = self.owning_package()?;
        if !crate::crate_attribution::manifest_encloses(manifest, record_repo_relative_path) {
            return None;
        }
        Some((name, manifest))
    }

    /// [`Self::proven_unattributed_reason`], additionally requiring the record's
    /// own path to be one a producer could emit.
    ///
    /// The negative mirror of [`Self::owning_package_for`], and it needs the
    /// same gate for the same reason: the resolver never ran over a path no
    /// scanner emits, so it proved nothing about it — positively OR negatively.
    /// "Provably no owning package" is a FACT, and a fact about a path that
    /// cannot exist is not one.
    #[must_use]
    pub fn proven_unattributed_reason_for(
        &self,
        record_repo_relative_path: &str,
    ) -> Option<CrateAttributionReason> {
        if !crate::crate_attribution::is_repo_relative_path(record_repo_relative_path) {
            return None;
        }
        self.proven_unattributed_reason()
    }

    /// `true` when this value makes a claim the resolver could have PRODUCED
    /// for a record at `record_repo_relative_path` — positively OR negatively.
    ///
    /// The gate for PRESENTING the value at all. Every surface that hands the
    /// attribution to a caller uses it: the JSON projection, the text render,
    /// the package catalog, and `--package` filtering. Without it the formats
    /// disagreed — text refused a forged claim while JSON echoed it verbatim,
    /// and JSON is the machine contract, so it is where a fabricated ownership
    /// claim does the most damage.
    ///
    /// A value failing this reads downstream exactly like an ABSENT
    /// attribution: UNKNOWN, which is what it is. The stored bytes remain
    /// inspectable through `eg export` and the raw JSONL, neither of which is a
    /// derived answer.
    #[must_use]
    pub fn is_presentable_for(&self, record_repo_relative_path: &str) -> bool {
        self.owning_package_for(record_repo_relative_path).is_some()
            || self
                .proven_unattributed_reason_for(record_repo_relative_path)
                .is_some()
    }

    /// The reason no package owns this node, but ONLY when this value is one
    /// the resolver could actually have PRODUCED.
    ///
    /// The negative mirror of [`Self::owning_package`], and it needs the same
    /// re-derivation for the same reason. "Provably no owning package" is a
    /// FACT, not a fallback: [`CrateAttribution`]'s absent-vs-unattributed
    /// contract says an absent field means UNKNOWN, so rendering a reason
    /// carried by a self-contradictory value would fabricate a proven-ownerless
    /// claim out of a shape no producer writes — the same fabrication
    /// [`Self::owning_package`] refuses in the positive direction.
    ///
    /// Consistency here means the full unattributed shape: `status:
    /// unattributed`, a reason present, and NEITHER a package name nor a
    /// manifest path. A value failing any of those owns nothing AND proves
    /// nothing; it reads downstream exactly like an absent attribution.
    ///
    /// Deliberately NOT named after the field it guards: `x.unattributed_reason`
    /// and `x.unattributed_reason()` would differ by two characters, so a
    /// future edit dropping the parens would silently restore the fail-open
    /// read this exists to close.
    #[must_use]
    pub fn proven_unattributed_reason(&self) -> Option<CrateAttributionReason> {
        if self.status != CrateAttributionStatus::Unattributed
            || self.package_name.is_some()
            || self.manifest_repo_relative_path.is_some()
            || !self.crate_paths.is_empty()
        {
            return None;
        }
        self.unattributed_reason
    }

    /// Builds an attributed value citing the owning package and its manifest.
    #[must_use]
    pub fn attributed(
        package_name: impl Into<String>,
        manifest_repo_relative_path: impl Into<String>,
    ) -> Self {
        Self {
            status: CrateAttributionStatus::Attributed,
            package_name: Some(package_name.into()),
            manifest_repo_relative_path: Some(manifest_repo_relative_path.into()),
            unattributed_reason: None,
            crate_paths: Vec::new(),
        }
    }

    /// Adds the paths of the file in its crates.
    #[must_use]
    pub fn with_crate_paths(mut self, crate_paths: Vec<String>) -> Self {
        self.crate_paths = crate_paths;
        self
    }

    /// Builds an unattributed value carrying the closed-set reason.
    #[must_use]
    pub const fn unattributed(reason: CrateAttributionReason) -> Self {
        Self {
            status: CrateAttributionStatus::Unattributed,
            package_name: None,
            manifest_repo_relative_path: None,
            unattributed_reason: Some(reason),
            crate_paths: Vec::new(),
        }
    }
}

/// Whether a node resolved to an owning Cargo package (issue #117).
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CrateAttributionStatus {
    /// An owning package was resolved; `package_name` and
    /// `manifest_repo_relative_path` are both present.
    Attributed,
    /// No package owns this node; `unattributed_reason` names why.
    Unattributed,
}

impl CrateAttributionStatus {
    /// The serialized status string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attributed => "attributed",
            Self::Unattributed => "unattributed",
        }
    }
}

/// Why a code-graph node has no owning Cargo package (issue #117).
///
/// A CLOSED vocabulary. Each variant is a named, operator-checkable fact about
/// the manifest tree — never a guess, and never a carrier for raw error text.
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CrateAttributionReason {
    /// No `Cargo.toml` sits in any ancestor directory: a stray source file
    /// outside every crate.
    NoEnclosingManifest,
    /// Every enclosing manifest is a virtual workspace root (`[workspace]` with
    /// no `[package]`), which declares no package and so cannot own a file.
    VirtualManifestOnly,
    /// The nearest enclosing manifest declares a `[package]` whose `name` is
    /// absent or Cargo-invalid. A package exists; Egregore cannot name it, and
    /// inheriting an ancestor's name would fabricate one.
    UnnamedPackage,
    /// The nearest enclosing manifest is not valid TOML.
    UnparseableManifest,
    /// The nearest enclosing manifest parses but carries neither `[package]`
    /// nor `[workspace]` — a form Cargo refuses to load. The boundary is real
    /// but unusable, and walking past it would attribute the subtree to an
    /// outer package across a manifest Cargo rejects.
    UnusableManifest,
    /// The nearest enclosing manifest could not be read, or is not UTF-8.
    ManifestUnreadable,
}

impl CrateAttributionReason {
    /// The serialized reason string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoEnclosingManifest => "no_enclosing_manifest",
            Self::VirtualManifestOnly => "virtual_manifest_only",
            Self::UnnamedPackage => "unnamed_package",
            Self::UnparseableManifest => "unparseable_manifest",
            Self::UnusableManifest => "unusable_manifest",
            Self::ManifestUnreadable => "manifest_unreadable",
        }
    }
}

/// Source byte, line, and column span for syntax-backed records.
///
/// Columns are zero-based byte offsets from the start of the line (Tree-sitter
/// `Point.column` semantics), matching the SCIP
/// `UTF8CodeUnitOffsetFromLineStart` position encoding the exporter declares.
/// `None` means the producer did not record columns (legacy records and
/// non-tree-sitter sources such as GitHub line anchors); an absent field is
/// UNKNOWN, never "column 0". Columns are coordinates, not identity inputs
/// (ADR-0004).
#[derive(
    schemars::JsonSchema, Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct SourceSpan {
    /// Start byte, inclusive.
    pub start_byte: usize,
    /// End byte, exclusive.
    pub end_byte: usize,
    /// One-based start line.
    pub start_line: usize,
    /// One-based end line.
    pub end_line: usize,
    /// Zero-based start column (UTF-8 byte offset from line start), if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_column: Option<usize>,
    /// Zero-based end column, exclusive, same units as `start_column`, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_column: Option<usize>,
}

/// Builds a stable code-graph ID from semantic, repo-relative inputs.
///
/// The prefix is [`CODEGRAPH_ID_EPOCH`], not [`SCHEMA_VERSION`]: an additive
/// shape bump leaves every ID unchanged (ADR 0014).
#[must_use]
pub fn stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "codegraph:v{CODEGRAPH_ID_EPOCH}:{}",
        hasher.finalize().to_hex()
    )
}

/// Builds a code-graph ID using an explicit schema version rather than the current one.
///
/// Used when tombstoning records that were produced by an older version of the extractor;
/// the deleted ID must match the prefix that was in use when the record was first written.
#[must_use]
pub(crate) fn versioned_stable_id(version: u32, parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!("codegraph:v{version}:{}", hasher.finalize().to_hex())
}

/// Parses the schema version and hash suffix from a versioned codegraph ID.
///
/// Expected format: `codegraph:v<version>:<suffix>`.
#[must_use]
pub fn parse_codegraph_id(id: &str) -> Option<(u32, &str)> {
    if !id.starts_with("codegraph:v") {
        return None;
    }
    let rest = &id["codegraph:v".len()..];
    let colon_idx = rest.find(':')?;
    let version_str = &rest[..colon_idx];
    let version = version_str.parse::<u32>().ok()?;
    let suffix = &rest[colon_idx + 1..];
    Some((version, suffix))
}

/// Builds a stable verification-domain record ID.
///
/// Uses the `verification:v1:` prefix so verification IDs cannot collide with
/// code-graph or agent-memory IDs. Documented in `docs/schema/verification.md`.
#[must_use]
pub fn verification_stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.to_ascii_lowercase().as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "verification:v{VERIFICATION_SCHEMA_VERSION}:{}",
        hasher.finalize().to_hex()
    )
}

/// Builds a stable artifact-domain record ID.
///
/// Uses the `artifact:v1:` prefix so artifact IDs cannot collide with
/// code-graph, agent-memory, or verification IDs. Documented in
/// `docs/schema/agent-actions.md`.
#[must_use]
pub fn artifact_stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "artifact:v{ARTIFACT_SCHEMA_VERSION}:{}",
        hasher.finalize().to_hex()
    )
}

/// Builds a stable project-domain record ID.
///
/// Uses the `project:v1:` prefix so project IDs cannot collide with code-graph,
/// agent-memory, artifact, or verification IDs. Documented in
/// `docs/schema/project-graph.md`.
#[must_use]
pub fn project_stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "project:v{PROJECT_SCHEMA_VERSION}:{}",
        hasher.finalize().to_hex()
    )
}

/// Builds a stable semantic-domain record ID.
///
/// Uses the `semantic:v1:` prefix so semantic records cannot collide with
/// source-derived code-graph IDs. Documented in `docs/schema/semantic-drift.md`.
#[must_use]
pub fn semantic_stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "semantic:v{SEMANTIC_SCHEMA_VERSION}:{}",
        hasher.finalize().to_hex()
    )
}

/// Builds a stable user-context record ID.
///
/// Uses the `user_context:v1:` prefix so authorization-derived records cannot
/// collide with code, memory, verification, artifact, project, or semantic IDs.
/// Documented in `docs/schema/user-context.md`.
#[must_use]
pub fn user_context_stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "user_context:v{USER_CONTEXT_SCHEMA_VERSION}:{}",
        hasher.finalize().to_hex()
    )
}

/// Builds a stable log-signature record ID (issues #319 / #320).
///
/// Uses the `log:v<N>:` prefix (the schema version is [`LOG_SCHEMA_VERSION`]) so
/// runtime log-signature records cannot collide with code, memory, verification,
/// artifact, project, semantic, or user-context IDs. Parts are hashed verbatim (no lowercasing) so log content
/// identity is preserved exactly; the producer envelope and its version fields
/// are never identity inputs, so two binary versions over identical input mint
/// identical IDs. Documented in `docs/schema/log-graph.md`.
#[must_use]
pub fn log_stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!("log:v{LOG_SCHEMA_VERSION}:{}", hasher.finalize().to_hex())
}

/// Strips a version-agnostic `log:v<N>:` stable-ID prefix (see [`log_stable_id`]),
/// returning the hex tail (which may be a partial prefix for prefix-matching).
///
/// Accepts ANY positive integer schema version so both superseded `log:v1:`
/// handles and current `log:v2:` handles (issue #361 bumped the log schema) both
/// resolve. Returns `None` for a non-`log` domain or a malformed version segment;
/// the hex tail is returned verbatim without hex-digit validation, so callers that
/// need it (e.g. citation auditing) apply their own tail checks.
#[must_use]
pub fn strip_log_id_prefix(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("log:v")?;
    let (version, hex) = rest.split_once(':')?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(hex)
}

/// Builds a stable agent-memory record ID.
///
/// Uses the `agent_memory:v1:` prefix so agent-memory IDs cannot collide with
/// code-graph `codegraph:v2:` IDs even when the content hashes are identical.
/// Documented in docs/schema/agent-memory.md.
#[must_use]
pub fn agent_memory_stable_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "agent_memory:v{AGENT_MEMORY_SCHEMA_VERSION}:{}",
        hasher.finalize().to_hex()
    )
}

#[cfg(test)]
mod strip_prefix_tests {
    use super::strip_log_id_prefix;

    #[test]
    fn strip_log_id_prefix_is_version_agnostic() {
        // Superseded v1/v2 and current v3 (issues #362/#364) prefixes all
        // resolve, returning the hex tail unchanged so exact-ID and prefix
        // resolution work across schema bumps.
        assert_eq!(strip_log_id_prefix("log:v1:deadbeef"), Some("deadbeef"));
        assert_eq!(strip_log_id_prefix("log:v2:deadbeef"), Some("deadbeef"));
        assert_eq!(strip_log_id_prefix("log:v3:deadbeef"), Some("deadbeef"));
        // Multi-digit versions are accepted (future-proof).
        assert_eq!(strip_log_id_prefix("log:v10:abc"), Some("abc"));
        // A partial hex tail (prefix-resolution needle) round-trips.
        assert_eq!(strip_log_id_prefix("log:v3:dead"), Some("dead"));
    }

    #[test]
    fn strip_log_id_prefix_rejects_non_log_and_malformed() {
        assert_eq!(strip_log_id_prefix("codegraph:v5:abc"), None);
        assert_eq!(strip_log_id_prefix("log:abc"), None);
        assert_eq!(strip_log_id_prefix("log:v:abc"), None);
        assert_eq!(strip_log_id_prefix("log:vx:abc"), None);
        assert_eq!(strip_log_id_prefix("some_symbol"), None);
    }
}

#[cfg(test)]
mod label_inventory_tests {
    use super::{EdgeLabel, NodeKind};

    /// Recovers the enum's TRUE variant list from `serde`'s unknown-variant
    /// error, which the derive macro regenerates from the enum definition
    /// itself.
    ///
    /// This is the INDEPENDENT ORACLE the inventory guards need. An earlier
    /// version of these tests iterated `ALL` and asserted each element was in
    /// `ALL` — circular, and it could not fail: adding a variant and extending
    /// only the wildcard-free `match` (which the compiler does force) left
    /// `ALL` silently short, so the "exhaustive" inventory would omit a real
    /// store label and `--declare` would leave it unconstrained. Deriving the
    /// expectation from `serde` instead means nothing a developer hand-writes
    /// is on both sides of the assertion.
    fn serde_variants<T>() -> Vec<String>
    where
        T: serde::de::DeserializeOwned,
    {
        let error = serde_json::from_str::<T>("\"__no_such_variant__\"")
            .err()
            .expect("a bogus variant must fail to deserialize");
        let message = error.to_string();
        let (_, listed) = message
            .split_once("expected one of ")
            .expect("serde should enumerate the expected variants");
        listed
            .split(" at line ")
            .next()
            .unwrap_or(listed)
            .split(", ")
            .map(|token| token.trim().trim_matches('`').to_owned())
            .filter(|token| !token.is_empty())
            .collect()
    }

    /// [`NodeKind::ALL`] must list every variant the enum defines, because the
    /// embedded adapter writes one store-side node label per kind and issue
    /// #486's inventory (and `--declare`) is derived from it.
    #[test]
    fn node_kind_all_matches_the_enum_definition() {
        let expected = serde_variants::<NodeKind>();
        let actual: Vec<String> = NodeKind::ALL
            .iter()
            .map(|kind| (*kind).as_str().to_owned())
            .collect();
        assert_eq!(
            actual, expected,
            "NodeKind::ALL must list every variant, in declaration order - \
             a missing kind silently drops a store label from the #486 inventory"
        );
    }

    /// The same independent check for [`EdgeLabel::ALL`].
    #[test]
    fn edge_label_all_matches_the_enum_definition() {
        let expected = serde_variants::<EdgeLabel>();
        let actual: Vec<String> = EdgeLabel::ALL
            .iter()
            .map(|label| (*label).as_str().to_owned())
            .collect();
        assert_eq!(
            actual, expected,
            "EdgeLabel::ALL must list every variant, in declaration order"
        );
    }

    /// The oracle itself must be able to fail. If `serde_variants` ever returns
    /// an empty or degenerate list (a serde message-format change), the two
    /// tests above would silently pass against nothing.
    #[test]
    fn serde_variant_oracle_is_not_degenerate() {
        let kinds = serde_variants::<NodeKind>();
        assert!(
            kinds.len() > 50,
            "oracle returned {} variants - serde's error format likely changed, \
             which would silently disarm the inventory guards",
            kinds.len()
        );
        assert!(kinds.contains(&"Repository".to_owned()));
        assert!(kinds.iter().all(|k| !k.contains('`')));
        assert!(kinds.iter().all(|k| !k.contains("line ")));
    }

    /// Both listings must be duplicate-free, so `ALL.len()` is the real
    /// distinct-label count the report publishes.
    #[test]
    fn listings_are_duplicate_free() {
        let mut node: Vec<&str> = NodeKind::ALL.iter().map(|k| k.as_str()).collect();
        node.sort_unstable();
        let node_total = node.len();
        node.dedup();
        assert_eq!(node.len(), node_total, "NodeKind::ALL holds a duplicate");

        let mut edge: Vec<&str> = EdgeLabel::ALL.iter().map(|l| l.as_str()).collect();
        edge.sort_unstable();
        let edge_total = edge.len();
        edge.dedup();
        assert_eq!(edge.len(), edge_total, "EdgeLabel::ALL holds a duplicate");
    }

    /// Every listed label round-trips through the wire parser, so the inventory
    /// names the same strings the read path accepts.
    #[test]
    fn edge_label_all_round_trips_through_from_relation() {
        for label in EdgeLabel::ALL {
            assert_eq!(
                EdgeLabel::from_relation(label.as_str()),
                Some(label),
                "{} should parse back",
                label.as_str()
            );
        }
    }
}

#[cfg(test)]
mod source_span_tests {
    use super::SourceSpan;

    fn columnar() -> SourceSpan {
        SourceSpan {
            start_byte: 4,
            end_byte: 20,
            start_line: 2,
            end_line: 2,
            start_column: Some(4),
            end_column: Some(20),
        }
    }

    #[test]
    fn columns_round_trip_through_json() {
        let span = columnar();
        let json = serde_json::to_string(&span).expect("serialize");
        assert!(
            json.contains("\"start_column\":4"),
            "columns serialize: {json}"
        );
        assert!(
            json.contains("\"end_column\":20"),
            "columns serialize: {json}"
        );
        let back: SourceSpan = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, span);
    }

    #[test]
    fn absent_columns_serialize_without_the_keys() {
        // Absent must mean UNKNOWN — never a null a reader could mistake for
        // a computed "column 0" (issue #463, same contract as #117).
        let span = SourceSpan {
            start_column: None,
            end_column: None,
            ..columnar()
        };
        let json = serde_json::to_string(&span).expect("serialize");
        assert!(
            !json.contains("start_column") && !json.contains("end_column"),
            "column-less spans must omit the keys entirely: {json}"
        );
    }

    #[test]
    fn legacy_span_json_without_columns_deserializes_to_unknown() {
        // A pre-#463 v9 span line carries no column keys; it must still parse
        // and read back as UNKNOWN, not column 0 (issue #463).
        let legacy = r#"{"start_byte":4,"end_byte":20,"start_line":2,"end_line":2}"#;
        let span: SourceSpan = serde_json::from_str(legacy).expect("legacy parses");
        assert_eq!(span.start_column, None);
        assert_eq!(span.end_column, None);
        assert_eq!(span.start_line, 2);
    }
}

#[cfg(test)]
mod call_resolution_tests {
    use super::CallResolution;

    #[test]
    fn unresolved_dispatch_has_a_stable_wire_form() {
        // Issue #267: trait-dispatch call sites that cannot be reduced to a
        // concrete in-crate symbol carry a TYPED resolution — not the generic
        // `unresolved` — so query lanes can enumerate the boundary exactly.
        assert_eq!(
            CallResolution::UnresolvedDispatch.as_str(),
            "unresolved_dispatch"
        );
        assert_eq!(
            CallResolution::from_wire("unresolved_dispatch"),
            Some(CallResolution::UnresolvedDispatch)
        );
        // The existing wire forms keep working.
        assert_eq!(
            CallResolution::from_wire("resolved"),
            Some(CallResolution::Resolved)
        );
        assert_eq!(
            CallResolution::from_wire("ambiguous"),
            Some(CallResolution::Ambiguous)
        );
        assert_eq!(
            CallResolution::from_wire("unresolved"),
            Some(CallResolution::Unresolved)
        );
        assert_eq!(CallResolution::from_wire("unresolved_dispatch_typo"), None);
    }

    #[test]
    fn unresolved_dispatch_is_the_weakest_signal() {
        // Weakest-link path semantics (`.max()`): a dispatch boundary never
        // upgrades a path past an honest unresolved signal.
        assert!(CallResolution::UnresolvedDispatch > CallResolution::Unresolved);
        assert!(CallResolution::UnresolvedDispatch > CallResolution::Ambiguous);
        assert!(CallResolution::UnresolvedDispatch > CallResolution::Resolved);
    }

    #[test]
    fn unresolved_dispatch_serializes_through_serde() {
        let json = serde_json::to_string(&CallResolution::UnresolvedDispatch)
            .expect("resolution serializes");
        assert_eq!(json, "\"unresolved_dispatch\"");
        let back: CallResolution = serde_json::from_str(&json).expect("resolution deserializes");
        assert_eq!(back, CallResolution::UnresolvedDispatch);
    }
}

#[cfg(test)]
mod symbol_role_tests {
    use super::{GraphRecord, SourceSpan, SymbolRole};

    fn test_symbol() -> GraphRecord {
        GraphRecord::symbol(
            "node:symbol:repo:src/lib.rs:check".to_owned(),
            "Function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "check".to_owned(),
            "fn check()".to_owned(),
        )
    }

    #[test]
    fn role_does_not_change_stable_id() {
        // Issue #238: role is additive metadata, never an identity input.
        let base = test_symbol();
        let base_id = base.id().to_owned();
        for role in [SymbolRole::Test, SymbolRole::Production] {
            let stamped = base.clone().with_role(role);
            assert_eq!(
                stamped.id(),
                base_id,
                "stamping {role:?} must not change the stable ID"
            );
            assert_eq!(stamped.role(), Some(&role));
        }
        assert_eq!(base.role(), None, "unstamped record has unknown role");
    }

    #[test]
    fn role_serde_wire_values_are_snake_case() {
        assert_eq!(
            serde_json::to_string(&SymbolRole::Test).expect("serializes"),
            "\"test\""
        );
        assert_eq!(
            serde_json::to_string(&SymbolRole::Production).expect("serializes"),
            "\"production\""
        );
        let back: SymbolRole = serde_json::from_str("\"test\"").expect("deserializes");
        assert_eq!(back, SymbolRole::Test);
        let back: SymbolRole = serde_json::from_str("\"production\"").expect("deserializes");
        assert_eq!(back, SymbolRole::Production);
    }

    #[test]
    fn role_round_trips_through_record_json() {
        let record = test_symbol().with_role(SymbolRole::Test);
        let json = serde_json::to_string(&record).expect("record serializes");
        assert!(
            json.contains("\"role\":\"test\""),
            "role is serialized on the record, got: {json}"
        );
        let back: GraphRecord = serde_json::from_str(&json).expect("record deserializes");
        assert_eq!(back.role(), Some(&SymbolRole::Test));
        assert_eq!(back.id(), record.id(), "ID survives the round trip");
    }

    #[test]
    fn missing_role_deserializes_as_unknown() {
        // Pre-#238 records carry no `role` field: they deserialize to
        // unknown (`None`), never a fabricated `Production`.
        let json = serde_json::to_string(&test_symbol()).expect("serializes");
        assert!(!json.contains("\"role\""), "unstamped record omits role");
        let back: GraphRecord = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.role(), None);
    }
}

#[cfg(test)]
mod decision_fields_tests {
    //! Issue #191: the `Decision` record schema
    //! (`docs/schema/agent-memory.md`, "Decision record shape") requires
    //! `decision_text` and `rationale_summary`, but the IR drops them on read
    //! — so the recall layer can never surface rationale. These fields are
    //! additive reads over data that already exists, not a schema change.
    use super::*;

    /// A Decision JSONL line in the traj-importer shape (schema-required
    /// `decision_text` / `rationale_summary` present).
    fn decision_jsonl() -> &'static str {
        r#"{"record_type":"node","id":"agent_memory:v1:dec-191","kind":"Decision","schema_version":1,"summary":"decision summary","domain":"agent_memory","decision_text":"Use BTreeMap for deterministic ordering","rationale_summary":"HashMap iteration order made the ordering tests flaky","confidence":"0.9","agent_id":"agent-1","session_id":"sess-1","source_handle":"traj-abc123"}"#
    }

    #[test]
    fn decision_text_and_rationale_survive_ir_round_trip() {
        // RED: the IR has no fields for these, so they are silently dropped.
        let record: GraphRecord =
            serde_json::from_str(decision_jsonl()).expect("Decision JSONL deserializes");
        let json = serde_json::to_string(&record).expect("serializes");
        assert!(
            json.contains("Use BTreeMap for deterministic ordering"),
            "decision_text must survive the IR round trip, not be dropped: {json}"
        );
        assert!(
            json.contains("HashMap iteration order made the ordering tests flaky"),
            "rationale_summary must survive the IR round trip, not be dropped: {json}"
        );
    }

    #[test]
    fn legacy_records_without_decision_fields_still_deserialize() {
        // Additive per docs/schema/schema-versioning.md §2: records produced
        // before the IR read these fields deserialize fine; the unstamped
        // record omits the fields, never fabricates them.
        let json = decision_jsonl()
            .replace(
                ",\"decision_text\":\"Use BTreeMap for deterministic ordering\"",
                "",
            )
            .replace(
                ",\"rationale_summary\":\"HashMap iteration order made the ordering tests flaky\"",
                "",
            );
        let record: GraphRecord = serde_json::from_str(&json).expect("deserializes");
        let json = serde_json::to_string(&record).expect("serializes");
        assert!(
            !json.contains("decision_text"),
            "unstamped record omits decision_text: {json}"
        );
        assert!(
            !json.contains("rationale_summary"),
            "unstamped record omits rationale_summary: {json}"
        );
    }
}

#[cfg(test)]
mod convergence_form_tests {
    //! Issue #553: the store's unchanged check ignores per-run wall-clock
    //! stamps, and only those.
    use super::{
        EdgeLabel, GraphRecord, Producer, ProducerKind, SCHEMA_VERSION, SourceSpan,
        VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME,
    };

    fn symbol() -> GraphRecord {
        GraphRecord::symbol(
            "codegraph:v11:sym".to_owned(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 1,
                start_column: Some(0),
                end_column: Some(10),
            },
            "answer".to_owned(),
            "fn answer".to_owned(),
        )
    }

    #[test]
    fn inferred_valid_time_from_two_scans_converges() {
        let first = symbol().with_valid_time_inferred("2026-12-12T17:21:09Z");
        let second = symbol().with_valid_time_inferred("2026-12-12T17:21:11Z");
        assert_ne!(first, second, "the raw records differ in valid_time");
        assert_eq!(first.convergence_form(), second.convergence_form());
    }

    #[test]
    fn committer_date_valid_time_is_compared_exactly() {
        let first = symbol().with_valid_time("2026-01-01T00:00:00Z", "git_commit_committer_date");
        let second = symbol().with_valid_time("2026-01-02T00:00:00Z", "git_commit_committer_date");
        assert_ne!(first.convergence_form(), second.convergence_form());
    }

    #[test]
    fn only_a_project_node_ignores_its_import_time() {
        let at = |domain: &str, time: &str| {
            let mut record = symbol().with_transaction_time(time);
            if let GraphRecord::Node { domain: d, .. } = &mut record {
                *d = Some(domain.to_owned().into());
            }
            record.convergence_form()
        };
        let (first, second) = ("2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z");
        assert_eq!(at("project", first), at("project", second));
        assert_ne!(at("agent_memory", first), at("agent_memory", second));
    }

    #[test]
    fn inferred_stamp_never_matches_another_source() {
        let inferred = symbol().with_valid_time_inferred("2026-01-01T00:00:00Z");
        let dated = symbol().with_valid_time("2026-01-01T00:00:00Z", "git_commit_committer_date");
        assert_ne!(inferred.convergence_form(), dated.convergence_form());
        let absent = symbol();
        assert_ne!(inferred.convergence_form(), absent.convergence_form());
    }

    #[test]
    fn content_changes_still_differ_under_inferred_stamps() {
        let first = symbol().with_valid_time_inferred("2026-01-01T00:00:00Z");
        let mut second = symbol().with_valid_time_inferred("2026-01-01T00:00:05Z");
        if let GraphRecord::Node { summary, .. } = &mut second {
            *summary = "fn answer() -> u32".to_owned();
        }
        assert_ne!(first.convergence_form(), second.convergence_form());
    }

    fn producer(started: &str, version: &str) -> Producer {
        Producer {
            egregore_version: version.to_owned(),
            egregore_git: None,
            producer_kind: ProducerKind::CodeGraphExtractor,
            producer_components: std::collections::BTreeMap::new(),
            producer_started_at: started.to_owned(),
        }
    }

    /// `symbol()` with one value in each field the convergence form reads.
    fn stamped_node(
        by: Option<&Producer>,
        [transaction, valid, source, domain_name]: [Option<&str>; 4],
    ) -> GraphRecord {
        let mut record = symbol();
        let GraphRecord::Node {
            producer,
            transaction_time,
            valid_time,
            valid_time_source,
            domain,
            ..
        } = &mut record
        else {
            panic!("symbol is a node");
        };
        *producer = by.cloned().map(Into::into);
        *transaction_time = transaction.map(Into::into);
        *valid_time = valid.map(str::to_owned);
        *valid_time_source = source.map(str::to_owned);
        *domain = domain_name.map(Into::into);
        record
    }

    /// `converges_with` must agree with the convergence form it stands in for
    /// on every pair: each stamp absent, present or moved, under each field
    /// that decides whether it is cleared, across all three record kinds.
    #[test]
    fn converges_with_agrees_with_the_convergence_form_on_every_pair() {
        let producers = [
            None,
            Some(producer("t1", "1.0.0")),
            Some(producer("t2", "1.0.0")),
            Some(producer("t1", "2.0.0")),
        ];
        let times = [None, Some("t1"), Some("t2")];
        let sources = [
            None,
            Some(VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME),
            Some("git_commit_committer_date"),
        ];
        let domains = [None, Some("project"), Some("agent_memory")];

        let mut records = Vec::new();
        for by in &producers {
            for transaction in times {
                for valid in times {
                    for source in sources {
                        for domain in domains {
                            records.push(stamped_node(
                                by.as_ref(),
                                [transaction, valid, source, domain],
                            ));
                        }
                    }
                }
            }
            for summary in ["one", "two"] {
                let mut edge = GraphRecord::edge(
                    EdgeLabel::Calls,
                    "a".to_owned(),
                    "b".to_owned(),
                    None,
                    summary.to_owned(),
                );
                if let GraphRecord::Edge { producer, .. } = &mut edge {
                    *producer = by.clone().map(Into::into);
                }
                records.push(edge);
                records.push(GraphRecord::Tombstone {
                    id: "tombstone".to_owned(),
                    schema_version: SCHEMA_VERSION,
                    deleted_id: "a".to_owned(),
                    summary: summary.to_owned(),
                    producer: by.clone().map(Into::into),
                });
            }
        }

        let forms: Vec<_> = records.iter().map(GraphRecord::convergence_form).collect();
        let mut converged = 0;
        for (stored, stored_form) in records.iter().zip(&forms) {
            for (incoming, incoming_form) in records.iter().zip(&forms) {
                let expected = stored_form == incoming_form;
                converged += usize::from(expected && stored != incoming);
                assert_eq!(
                    stored.clone().converges_with(incoming),
                    expected,
                    "stored {stored:?}\nincoming {incoming:?}"
                );
            }
        }
        assert!(converged > 0, "the grid holds pairs only a stamp separates");
    }

    #[test]
    fn convergence_form_keeps_the_source_and_is_idempotent() {
        let record = symbol().with_valid_time_inferred("2026-01-01T00:00:00Z");
        let form = record.convergence_form();
        assert_eq!(form.convergence_form(), form);
        let GraphRecord::Node {
            valid_time,
            valid_time_source,
            ..
        } = &form
        else {
            panic!("symbol is a node");
        };
        assert_eq!(*valid_time, None);
        assert_eq!(
            valid_time_source.as_deref(),
            Some(VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME)
        );
    }
}

#[cfg(test)]
mod record_id_format_tests {
    //! ADR 0014 fitness functions: a codegraph record ID carries the identity
    //! epoch, never the record-shape `SCHEMA_VERSION`.
    use super::{
        CODEGRAPH_ID_EPOCH, SCHEMA_VERSION, codegraph_id_epoch_for, parse_codegraph_id, stable_id,
        versioned_stable_id,
    };

    /// `stable_id` mints from the epoch, and the epoch never runs ahead of the
    /// record shape it was frozen at.
    #[test]
    fn stable_id_is_minted_from_the_identity_epoch() {
        let parts = ["node", "symbol", "adr-0014"];
        assert_eq!(
            stable_id(&parts),
            versioned_stable_id(CODEGRAPH_ID_EPOCH, &parts)
        );
        assert_eq!(
            parse_codegraph_id(&stable_id(&parts)).map(|(v, _)| v),
            Some(CODEGRAPH_ID_EPOCH)
        );
        assert_eq!(codegraph_id_epoch_for(SCHEMA_VERSION), CODEGRAPH_ID_EPOCH);
    }

    /// Records written before the epoch froze carry their own schema version
    /// as the prefix (v1..=v12 were coupled); every later shape version shares
    /// the frozen epoch.
    #[test]
    fn epoch_for_a_schema_version_is_coupled_before_the_freeze_and_frozen_after() {
        for v in 1..=12 {
            assert_eq!(codegraph_id_epoch_for(v), v, "v{v} predates the freeze");
        }
        for v in 13..=20 {
            assert_eq!(codegraph_id_epoch_for(v), 12, "v{v} shares epoch 12");
        }
    }

    fn suffix(id: &str) -> &str {
        parse_codegraph_id(id).map_or(id, |(_, suffix)| suffix)
    }

    /// The ID of a fixed preimage is pinned, so a change to the prefix or the
    /// hash shows up in review as an edited golden, never as a silent re-key
    /// of every record in every store.
    #[test]
    fn codegraph_record_id_format_is_pinned() {
        assert_eq!(
            stable_id(&["node", "symbol", "adr-0011-fixture"]),
            "codegraph:v12:15c78718de04a48f815c3fc329330474d649d54bc6171aa8e81bf225444e03ab",
            "every codegraph record ID changed. The prefix is the identity \
             epoch (`CODEGRAPH_ID_EPOCH`); changing it or the hash re-keys every \
             record and strands agent-memory evidence links to the old IDs \
             (docs/adr/0014-codegraph-id-prefix-epoch.md, \
             docs/cli/store-upgrade.md). Update this golden only as a deliberate re-key."
        );
    }

    /// A prefix change re-keys more than the prefix: a record whose preimage
    /// holds another record's ID (an edge's endpoints, a symbol's repository)
    /// gets a different hash suffix too. Matching IDs across versions by
    /// suffix, as `query::repo` does, works for root records only.
    #[test]
    fn a_prefix_change_rekeys_the_suffix_of_every_dependent_id() {
        let root_old = versioned_stable_id(11, &["node", "repository", "r"]);
        let root_new = versioned_stable_id(12, &["node", "repository", "r"]);
        assert_ne!(root_old, root_new);
        assert_eq!(
            suffix(&root_old),
            suffix(&root_new),
            "a root keeps its suffix"
        );

        let child_old = versioned_stable_id(11, &["node", "symbol", &root_old, "f"]);
        let child_new = versioned_stable_id(12, &["node", "symbol", &root_new, "f"]);
        assert_ne!(
            suffix(&child_old),
            suffix(&child_new),
            "a dependent record's suffix changes with its parent's prefix"
        );
    }
}

#[cfg(test)]
mod domain_id_prefix_tests {
    //! ADR 0017 fitness function: the seven non-codegraph domains still put
    //! their schema version in every record ID, so a bump re-keys the whole
    //! domain. This pin makes that bump PR fail here and read ADR 0017 first.
    use super::{
        AGENT_MEMORY_SCHEMA_VERSION, ARTIFACT_SCHEMA_VERSION, LOG_SCHEMA_VERSION,
        PROJECT_SCHEMA_VERSION, SEMANTIC_SCHEMA_VERSION, USER_CONTEXT_SCHEMA_VERSION,
        VERIFICATION_SCHEMA_VERSION, agent_memory_stable_id, artifact_stable_id, log_stable_id,
        project_stable_id, semantic_stable_id, user_context_stable_id, verification_stable_id,
    };

    const REMEDY: &str = "a non-codegraph schema version changed, which re-keys every \
         record of that domain (the prefix is the version). Read \
         docs/adr/0017-domain-id-prefixes-stay-coupled.md: if the identity preimage is \
         unchanged, freeze this domain's identity epoch in this PR (ADR 0014), then \
         update this pin";

    /// Each domain's minted prefix, beside the version recorded in ADR 0017.
    fn domains() -> [(&'static str, String, u32, u32); 7] {
        let parts = ["adr-0017-fixture"];
        [
            ("log", log_stable_id(&parts), LOG_SCHEMA_VERSION, 3),
            (
                "agent_memory",
                agent_memory_stable_id(&parts),
                AGENT_MEMORY_SCHEMA_VERSION,
                1,
            ),
            (
                "verification",
                verification_stable_id(&parts),
                VERIFICATION_SCHEMA_VERSION,
                1,
            ),
            (
                "artifact",
                artifact_stable_id(&parts),
                ARTIFACT_SCHEMA_VERSION,
                1,
            ),
            (
                "project",
                project_stable_id(&parts),
                PROJECT_SCHEMA_VERSION,
                1,
            ),
            (
                "semantic",
                semantic_stable_id(&parts),
                SEMANTIC_SCHEMA_VERSION,
                1,
            ),
            (
                "user_context",
                user_context_stable_id(&parts),
                USER_CONTEXT_SCHEMA_VERSION,
                1,
            ),
        ]
    }

    #[test]
    fn non_codegraph_schema_versions_are_pinned() {
        for (domain, _, version, recorded) in domains() {
            assert_eq!(version, recorded, "{domain}: {REMEDY}");
        }
    }

    /// The prefix is still the schema version (coupled), and the hash tail
    /// does not depend on it: a flip changes the prefix only, which is why a
    /// re-scan into the same store reports each record twice (ADR 0017 spike).
    #[test]
    fn non_codegraph_ids_carry_their_schema_version_as_the_prefix() {
        for (domain, id, version, _) in domains() {
            let prefix = format!("{domain}:v{version}:");
            assert!(id.starts_with(&prefix), "{domain}: {id} lacks {prefix}");
            let tail = &id[prefix.len()..];
            assert_eq!(tail.len(), 64, "{domain}: blake3 hex tail");
            assert!(tail.bytes().all(|b| b.is_ascii_hexdigit()), "{domain}");
        }
    }
}

#[cfg(test)]
mod record_size_tests {
    use super::*;

    /// A reader of a whole store holds one of these per record, and an edge
    /// takes as much as the widest node. Put a new field that few records
    /// populate in a box.
    #[test]
    fn a_record_stays_within_its_memory_budget() {
        let bytes = std::mem::size_of::<GraphRecord>();
        assert!(bytes <= 1_536, "GraphRecord takes {bytes} bytes");
    }

    #[test]
    fn an_absent_user_context_reads_and_compares_as_an_empty_one() {
        let absent = UserContextFields::empty();
        let mut written = UserContextFields::empty();
        assert!(absent.is_empty());
        written.rule_text = None;
        assert_eq!(absent, written);
        assert_eq!(
            serde_json::to_string(&absent).expect("serializes"),
            serde_json::to_string(&written).expect("serializes"),
        );
        written.rule_text = Some("use tabs".to_owned());
        assert_ne!(absent, written);
        assert_eq!(written.rule_text.as_deref(), Some("use tabs"));
    }
}

#[cfg(test)]
mod graph_record_deserialize_tests {
    //! The hand-written [`GraphRecord`] `Deserialize` (tag-first, unbuffered)
    //! must accept and refuse exactly what the derived internally tagged
    //! enum does. `GraphRecordTagged` *is* that derived enum, over the same
    //! field lists, so it is the oracle.

    use super::{GraphRecord, GraphRecordTagged, TagFirstRecord};

    /// Decodes `line` through the derived internally tagged oracle.
    fn oracle(line: &str) -> Result<GraphRecord, String> {
        serde_json::from_str::<GraphRecordTagged>(line)
            .map(Into::into)
            .map_err(|error| error.to_string())
    }

    fn fast(line: &str) -> Result<GraphRecord, String> {
        GraphRecord::from_json_str(line).map_err(|error| error.to_string())
    }

    /// The tag-first path alone, without the derived fallback.
    fn tag_first_only(line: &str) -> Option<GraphRecord> {
        serde_json::from_str::<TagFirstRecord>(line)
            .ok()
            .map(|TagFirstRecord(record)| record)
    }

    /// Every record the scanners emit for the language fixtures, the
    /// multi-domain store fixtures and the evidence-pack seed.
    fn corpus_lines() -> Vec<String> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut lines = Vec::new();
        for repo in ["rust_basic", "python_basic", "go_basic", "typescript_basic"] {
            let graph = crate::scan_repository(root.join(repo)).expect("fixture scans");
            for record in graph.records() {
                lines.push(serde_json::to_string(record).expect("record serializes"));
            }
        }
        for file in [
            "evidence_pack/seed.graph.jsonl",
            "query_store_coverage/project.jsonl",
            "query_store_coverage/artifact.jsonl",
            "query_store_coverage/verification.jsonl",
            "query_store_coverage/code.jsonl",
            "query_store_coverage/memory.jsonl",
        ] {
            let text = std::fs::read_to_string(root.join(file)).expect("fixture reads");
            lines.extend(
                text.lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(str::to_owned),
            );
        }
        let tombstone = GraphRecord::Tombstone {
            id: "codegraph:v12:tombstone".to_owned(),
            schema_version: 12,
            deleted_id: "codegraph:v12:gone".to_owned(),
            summary: "deleted".to_owned(),
            producer: None,
        };
        lines.push(serde_json::to_string(&tombstone).expect("tombstone serializes"));
        lines
    }

    /// Moves the `record_type` key from first to last, so the record takes
    /// the buffered fallback.
    fn tag_last(line: &str) -> String {
        let rest = line.strip_prefix("{\"record_type\":\"").expect("tag first");
        let (tag, fields) = rest.split_once("\",").expect("string tag, then fields");
        let fields = fields.strip_suffix('}').expect("one object");
        format!("{{{fields},\"record_type\":\"{tag}\"}}")
    }

    #[test]
    fn every_fixture_record_decodes_as_the_derived_enum_does() {
        let lines = corpus_lines();
        assert!(
            lines.iter().any(|l| l.contains("\"temporal\"")),
            "a history record"
        );
        let mut tag_first = 0;
        for line in &lines {
            let expected = oracle(line).expect("fixture record decodes");
            assert_eq!(fast(line).as_ref(), Ok(&expected), "as written: {line}");
            // Hand-written fixtures may put the tag anywhere; the writers
            // always put it first, and those lines also try the tag last.
            if !line.starts_with("{\"record_type\":\"") {
                continue;
            }
            tag_first += 1;
            assert_eq!(
                tag_first_only(line).as_ref(),
                Some(&expected),
                "unbuffered: {line}"
            );
            let reordered = tag_last(line);
            assert_eq!(
                oracle(&reordered).as_ref(),
                Ok(&expected),
                "oracle, tag last"
            );
            assert_eq!(
                fast(&reordered).as_ref(),
                Ok(&expected),
                "fallback, tag last"
            );
        }
        assert!(tag_first > 250, "tag-first corpus too small: {tag_first}");
    }

    #[test]
    fn serialize_then_deserialize_round_trips() {
        for line in corpus_lines() {
            let record = fast(&line).expect("decodes");
            let again = serde_json::to_string(&record).expect("serializes");
            assert_eq!(fast(&again).expect("decodes again"), record);
        }
    }

    #[test]
    fn malformed_records_are_refused_like_the_derived_enum() {
        let edge = r#"{"record_type":"edge","id":"e","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#;
        assert!(fast(edge).is_ok());
        let cases = [
            // Duplicate tag, first position and later.
            r#"{"record_type":"edge","record_type":"edge","id":"e","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            r#"{"record_type":"edge","id":"e","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s","record_type":"node"}"#,
            r#"{"id":"e","record_type":"edge","record_type":"edge","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            // Duplicate ordinary field, both paths.
            r#"{"record_type":"edge","id":"e","id":"f","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            r#"{"id":"e","id":"f","record_type":"edge","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            // Missing tag, unknown tag, non-string tag, missing field.
            r#"{"id":"e","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            r#"{"record_type":"vertex","id":"e"}"#,
            r#"{"record_type":true,"id":"e"}"#,
            r#"{"record_type":"edge","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            r#"{"schema_version":12,"record_type":"edge","label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            // Wrong field type, unknown enum value, empty object, not an object.
            r#"{"record_type":"edge","id":7,"schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s"}"#,
            r#"{"record_type":"edge","id":"e","schema_version":12,"label":"NOPE","source":"a","target":"b","summary":"s"}"#,
            r"{}",
            r#""edge""#,
            r"[]",
            r"42",
        ];
        for case in cases {
            let refused = oracle(case).expect_err("oracle refuses");
            assert_eq!(fast(case), Err(refused), "same refusal for {case}");
        }
        let duplicate_tag = fast(cases[1]).expect_err("refused");
        assert!(
            duplicate_tag.starts_with("duplicate field `record_type`"),
            "{duplicate_tag}"
        );
        let missing_tag = fast(cases[5]).expect_err("refused");
        assert!(
            missing_tag.starts_with("missing field `record_type`"),
            "{missing_tag}"
        );
        let unknown_tag = fast(cases[6]).expect_err("refused");
        assert!(
            unknown_tag.starts_with("unknown variant `vertex`"),
            "{unknown_tag}"
        );
        let missing_id = fast(cases[8]).expect_err("refused");
        assert!(missing_id.starts_with("missing field `id`"), "{missing_id}");
    }

    #[test]
    fn nested_duplicate_fields_are_refused_whatever_the_key_order() {
        let nested = r#""temporal":{"git_commit":"a","git_commit":"b"}"#;
        let tag_first = format!(
            r#"{{"record_type":"edge","id":"e","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s",{nested}}}"#
        );
        let tag_last = format!(
            r#"{{"id":"e","schema_version":12,"label":"CALLS","source":"a","target":"b","summary":"s",{nested},"record_type":"edge"}}"#
        );
        for line in [tag_first, tag_last] {
            let refused = oracle(&line).expect_err("oracle refuses a nested duplicate");
            assert_eq!(fast(&line), Err(refused), "{line}");
            assert!(
                serde_json::from_str::<GraphRecord>(&line).is_err(),
                "{line}"
            );
        }
    }

    #[test]
    fn unknown_fields_are_ignored_on_both_paths() {
        let first = r#"{"record_type":"tombstone","id":"t","schema_version":12,"deleted_id":"x","summary":"s","future_field":{"a":[1,2]}}"#;
        let last = r#"{"id":"t","schema_version":12,"deleted_id":"x","summary":"s","future_field":{"a":[1,2]},"record_type":"tombstone"}"#;
        let expected = oracle(first).expect("oracle decodes");
        assert_eq!(fast(first), Ok(expected.clone()));
        assert_eq!(fast(last), Ok(expected));
    }

    #[test]
    fn decodes_from_a_json_value_too() {
        for line in corpus_lines().into_iter().take(200) {
            let value: serde_json::Value = serde_json::from_str(&line).expect("json");
            let from_value: GraphRecord = serde_json::from_value(value).expect("decodes");
            assert_eq!(Ok(from_value), oracle(&line));
        }
    }
}
