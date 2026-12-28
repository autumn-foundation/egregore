//! MCP server for Egregore tools — issue #53.
//!
//! Implements the Model Context Protocol using the [`rmcp`] crate and exposes
//! ten read-only tools backed by the existing daemon query, symbol-context,
//! task-evidence, failure-history, and semantic-search contracts, plus one
//! write tool:
//!
//! - **`inspect_store`** — store-inspection summary (record counts, domain breakdown).
//! - **`symbol_context`** — evidence-backed symbol context, trust-separated by domain.
//! - **`symbol_at`** — temporal symbol lookup: the symbol's state at a Git
//!   commit or as of a valid-time instant (issue #181).
//! - **`task_evidence`** — evidence-backed task context, trust-separated by domain.
//! - **`store_freshness`** — store-freshness verdict for the whole store (issue #220).
//! - **`failure_history`** — prior failed attempts for a symbol, file, or task
//!   handle, trust-separated into runtime failures, agent failures, and
//!   superseding successes (issue #188).
//! - **`search_code`** — natural-language semantic code search over the embedded
//!   vector index (issue #182). Reuses the daemon's `semantic_search` verb and
//!   the issue #104 embedding-compatibility gate, so per-match fields and the
//!   ranked order are identical to `eg query semantic`.
//! - **`hot_paths`** — the span signatures by p95, error rate or count,
//!   for the Runtime tab of zerg.
//! - **`browse_nodes`** and **`node_neighbors`** — browse the nodes of the
//!   store and the edges of one node, for the index explorer of zerg
//!   (`crate::explore`).
//! - **`record_observation`** — records an evidence-backed agent observation
//!   into the `agent_memory` domain (issue #183). The first write tool on this
//!   transport: it enforces the same provenance contract as
//!   `eg write observation` (session id, body, confidence, at least one
//!   evidence target with its domain), stamps an MCP-origin producer envelope,
//!   and can never write into the deterministic `codegraph` domain.
//!
//! All tool responses carry machine-readable structured output with record IDs and
//! citation handles. Successful *read* responses additionally carry a `freshness`
//! object (issue #220): the store-freshness verdict from the #186 contract
//! (`fresh` / `stale_head` / `stale_dirty` / `unknown`), the stored
//! source-snapshot identity the answer was derived from, and the working-tree
//! state it was compared against — a trust signal, never suppression. The
//! write tool's success response carries the new `record_id` instead.
//!
//! ## Transport
//!
//! [`run_stdio`] starts the rmcp stdio server and blocks until the client
//! disconnects. All JSON-RPC 2.0 framing (initialize, ping, tools/list,
//! tools/call) is handled by rmcp.
//!
//! ## Daemon discovery
//!
//! Each tool call discovers the running daemon from the `data_dir` argument
//! (default `.egregore`) using the existing `DaemonClient::from_data_dir`
//! contract. When the daemon is missing or stale the tool returns a stable
//! machine-readable error rather than falling back to shell commands or
//! embedded direct reads.
//!
//! ## Redaction
//!
//! Tool output never includes raw transcript text, patch hunks, issue bodies,
//! bearer tokens, or other protected artifact payloads. All structured output
//! is produced using the same field-level filtering applied by the CLI query
//! commands.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    handler::server::{tool::ToolCallContext, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResult, Extensions, Implementation, ServerCapabilities,
        ServerInfo,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::{
    GraphRecord, NodeKind,
    adapters::DanglingCitationPolicy,
    cli::semantic,
    current_view::{current_view, range_view, symbol_view},
    daemon::{DaemonClient, DaemonQueryRejection},
    evidence::{
        EvidenceProvenance, ObservationRequest, ProvenanceError,
        build_observation_records_with_producer, mcp_observation_producer, now_rfc3339,
        validate_observation_request,
    },
    history_delta::CommitFilter,
    idle_release::{IdleRecords, KEEP_IDLE, release_when_idle},
    ir::{EdgeLabel, EvidenceLink},
    mcp_contract::MCP_CONTRACT_VERSION,
    query,
    record_shape::RecordShape,
    records_cache::{ReadRecords, RecordsCache},
    schema_version::{UnknownSchemaVersion, record_version, validate_record_version},
    semantic_confidence::{ConfidenceBand, SEMANTIC_CONFIDENT_THRESHOLD, SEMANTIC_SELECTION_BASIS},
    slim_records::SlimRecords,
};

// ── Tool parameter types ──────────────────────────────────────────────────────

/// Parameters for the `inspect_store` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectStoreArgs {
    /// `AletheiaDB` data directory (default: `.egregore`).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory, mirroring
    /// `eg freshness`'s default `.`).
    pub repo_path: Option<String>,
}

/// Parameters for the `symbol_context` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolContextArgs {
    /// Exact symbol name to look up.
    pub symbol_name: String,
    /// Disambiguation selector (issue #192): pass one candidate's `record_id`
    /// or `file:span` handle from an `ambiguous_symbol` response to get
    /// context scoped to exactly that symbol. When present, `symbol_name`
    /// may be empty — the candidate alone identifies the symbol.
    pub candidate: Option<String>,
    /// `AletheiaDB` data directory (default: `.egregore`).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory, mirroring
    /// `eg freshness`'s default `.`).
    pub repo_path: Option<String>,
}

/// Parameters for the `task_evidence` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskEvidenceArgs {
    /// Task record ID, `GitHub` URL, `GitHub` short handle, or local JSONL handle.
    pub id_or_handle: String,
    /// `AletheiaDB` data directory (default: `.egregore`).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory, mirroring
    /// `eg freshness`'s default `.`).
    pub repo_path: Option<String>,
}

/// Parameters for the `store_freshness` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct StoreFreshnessArgs {
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory, mirroring
    /// `eg freshness`'s default `.`).
    pub repo_path: Option<String>,
    /// `AletheiaDB` data directory (default: `.egregore`).
    pub data_dir: Option<String>,
}

/// Parameters for the `failure_history` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FailureHistoryArgs {
    /// Handle resolving to the failure-history target, in `eg query failures`
    /// order: canonical code record ID, task/task-source handle, repo-relative
    /// file path, exact symbol name, or source/provenance handle.
    pub handle: String,
    /// `AletheiaDB` data directory (default: `.egregore`).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory, mirroring
    /// `eg freshness`'s default `.`).
    pub repo_path: Option<String>,
}

/// One evidence target cited by a `record_observation` call.
///
/// Mirrors the CLI's `--evidence-target` / `--evidence-domain` pair
/// (`eg write observation`): only `codegraph` (cited via `OBSERVES`) and
/// `verification` (cited via `VALIDATED_BY`) targets are accepted — the same
/// restriction the CLI enforces, because the daemon rejects any other
/// relation/domain combination.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordObservationEvidenceTarget {
    /// Stable record ID of the cited graph record (must be non-empty).
    pub target_record_id: Option<String>,
    /// Domain of the cited record: `codegraph` or `verification`
    /// (must be non-empty).
    pub target_domain: Option<String>,
    /// Optional Git commit SHA that pins the citation to the target's
    /// observation at that commit (issue #560). When absent, a target that a
    /// `scan-history` store holds at several commits is cited at its current
    /// observation. A commit the target has no observation at is rejected
    /// with `write_rejected`.
    #[serde(default)]
    pub as_of_commit: Option<String>,
}

/// Parameters for the `record_observation` write tool (issue #183).
///
/// Every required provenance field is `Option`-typed so that an *absent* field
/// and an *empty* field are rejected identically with the structured
/// `{"ok": false, "error": ...}` envelope — the tool never writes a partial
/// or unprovenanced record. Fields the CLI defaults (`agent_kind`,
/// `observed_at`) stay optional here too and default the same way.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordObservationArgs {
    /// Stable agent identity; required, must be non-empty.
    pub agent_id: Option<String>,
    /// Agent kind from the published enum (`other`, `claude-code`,
    /// `vantage`, `codex`, `rust-swe-agent`, `human`); defaults to `other`.
    pub agent_kind: Option<String>,
    /// Active session identifier; required, must be non-empty.
    pub session_id: Option<String>,
    /// RFC 3339 observation timestamp; defaults to now when absent.
    pub observed_at: Option<String>,
    /// Citable source artifact path or hash; required, must be non-empty.
    pub source_handle: Option<String>,
    /// Observation body text; required, must be non-empty.
    pub text: Option<String>,
    /// Extraction confidence in `[0.0, 1.0]`; required.
    pub confidence: Option<f64>,
    /// Evidence targets anchoring the claim; at least one is required, each
    /// with a non-empty record ID and a `codegraph`/`verification` domain.
    pub evidence: Option<Vec<RecordObservationEvidenceTarget>>,
    /// `AletheiaDB` data directory (default: `.egregore`).
    pub data_dir: Option<String>,
}

/// Parameters for the `search_code` semantic code search tool (issue #182).
///
/// The natural-language entry point for agents: a query string is embedded
/// with the default local model and ranked against the embedded vector index
/// through the daemon's `semantic_search` verb, so the returned matches carry
/// the same per-match fields and ranked order as `eg query semantic`.
///
/// Every field is `Option`-typed so the rmcp `Parameters` wrapper can carry a
/// partially-filled argument object: an absent or whitespace-only `query` is
/// rejected with the stable `missing_argument` envelope, and an absent
/// `limit` falls back to the documented default.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchCodeArgs {
    /// Natural-language query (symbol name, description, or code snippet);
    /// required, must be non-empty.
    pub query: Option<String>,
    /// `AletheiaDB` data directory (default: the server's configured store).
    pub data_dir: Option<String>,
    /// Maximum number of matches to return; defaults to 10 (the
    /// `eg query semantic` default) and is clamped to 100, the daemon verb's
    /// ceiling.
    pub limit: Option<u64>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory, mirroring
    /// `eg freshness`'s default `.`).
    pub repo_path: Option<String>,
    /// Answer as the store knew it at this RFC 3339 instant on its own commit
    /// clock (transaction time), mirroring `eg query semantic --tx-as-of`.
    /// Optional; blank counts as absent.
    pub tx_as_of: Option<String>,
    /// Keep only the code of this repository: its name, its remote or its
    /// record ID.
    pub repo: Option<String>,
}

/// Arguments for the `symbol_at` tool: temporal symbol lookup (issue #181).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolAtArgs {
    /// Symbol name to look up (exact match against the symbol record's name);
    /// required, must be non-empty.
    pub symbol_name: String,
    /// Git commit: full SHA or unique prefix, mirroring
    /// `eg query symbol --at`. Exactly one of `commit` / `as_of` is required.
    pub commit: Option<String>,
    /// RFC 3339 valid-time instant, mirroring `eg query symbol --as-of`.
    /// Exactly one of `commit` / `as_of` is required.
    pub as_of: Option<String>,
    /// RFC 3339 transaction-time instant, mirroring
    /// `eg query symbol --tx-as-of`: answer as the store knew the symbol at
    /// that instant. Usable alone, or with `as_of` for the bitemporal view
    /// (valid at `as_of`, as known at `tx_as_of`); combining it with
    /// `commit` is an `unsupported_combination` error, as on the CLI.
    pub tx_as_of: Option<String>,
    /// Disambiguates a name shared by several distinct symbols (ADR 0007):
    /// a candidate's `record_id` or `file_span_handle`
    /// (`path:start_line-end_line`) from a previous `ambiguous_symbol`
    /// error. Without it, two or more distinct symbols in view yield
    /// `ambiguous_symbol` — the tool never picks one implicitly.
    pub candidate: Option<String>,
    /// `AletheiaDB` data directory (default: the server's configured store).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory, mirroring
    /// `eg freshness`'s default `.`).
    pub repo_path: Option<String>,
}

/// Arguments for the `blast_radius` tool (ADR 0008).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlastRadiusArgs {
    /// Symbol record ID, exact symbol name, or repo-relative file path.
    /// Exactly one of `handle` / `range` is required.
    pub handle: Option<String>,
    /// Commit range `BASE..HEAD` over a scan-history store. Exactly one of
    /// `handle` / `range` is required.
    pub range: Option<String>,
    /// Code neighborhood hop limit; default 2, clamped to 1..=5.
    pub depth: Option<u64>,
    /// Restrict resolution to one repository.
    pub repo: Option<String>,
    /// `AletheiaDB` data directory (default: the server's configured store).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory).
    pub repo_path: Option<String>,
}

/// Arguments for the `browse_nodes` tool (the index explorer of zerg).
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowseNodesArgs {
    /// Case-insensitive substring of the record id, name, path or title.
    pub text: Option<String>,
    /// Node kind as the store spells it (`Symbol`, `File`, `Observation`, ...).
    pub kind: Option<String>,
    /// Domain (`codegraph`, `agent_memory`, `project`, `log`, ...).
    pub domain: Option<String>,
    /// Restrict to one repository (record ID or display handle).
    pub repo: Option<String>,
    /// Start the page after this record ID (the `next_after` of a page).
    pub after: Option<String>,
    /// Page size; default 50, clamped to 1..=200.
    pub limit: Option<u64>,
    /// `AletheiaDB` data directory (default: the server's configured store).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory).
    pub repo_path: Option<String>,
}

/// Arguments for the `node_neighbors` tool (the index explorer of zerg).
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct NodeNeighborsArgs {
    /// The record ID of the node.
    #[serde(default)]
    pub id: String,
    /// Edges per direction; default 100, clamped to 1..=500.
    pub limit: Option<u64>,
    /// `AletheiaDB` data directory (default: the server's configured store).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory).
    pub repo_path: Option<String>,
}

/// Arguments for the `hot_paths` tool (the Runtime tab of zerg).
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct HotPathsArgs {
    /// Restrict to one repository (record ID or display handle).
    pub repo: Option<String>,
    /// Only spans whose code path starts with this prefix.
    pub under: Option<String>,
    /// The window in hours, ending at the newest bucket hour; default 168,
    /// at most 2160. Ignored with `range`.
    pub hours: Option<u64>,
    /// `p95` (default), `error_rate` or `count`.
    pub sort: Option<String>,
    /// `BASE..HEAD`, two 40-hex revisions: compare two releases.
    pub range: Option<String>,
    /// Row cap; default 20, at most 200.
    pub limit: Option<u64>,
    /// `AletheiaDB` data directory (default: the server's configured store).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory).
    pub repo_path: Option<String>,
}

/// Parameters for the `record_failure` write tool (ADR 0008).
///
/// Wraps `eg write failure`: a reserved failure kind, a redacted
/// description, and at least one of `failed_on` / `references_task`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordFailureArgs {
    /// Stable agent identity. Under `eg serve` the author header replaces it.
    pub agent_id: Option<String>,
    /// Agent kind from the published enum; defaults to `other`.
    pub agent_kind: Option<String>,
    /// Session identifier. Under `eg serve` the author header replaces it.
    pub session_id: Option<String>,
    /// RFC 3339 timestamp; defaults to now.
    pub observed_at: Option<String>,
    /// Citable source artifact path or hash; required.
    pub source_handle: Option<String>,
    /// `command_failure`, `patch_invalid`, `assumption_rejected` or
    /// `workflow_blocked`; required.
    pub failure_kind: Option<String>,
    /// What failed; required. Redacted and bounded before storage.
    pub text: Option<String>,
    /// Exit code, for `command_failure` and `patch_invalid` only.
    pub exit_code: Option<i64>,
    /// Code or artifact record IDs the attempt failed on (`FAILED_ON`).
    pub failed_on: Option<Vec<String>>,
    /// Task record IDs the failure relates to (`REFERENCES_TASK`).
    pub references_task: Option<Vec<String>>,
    /// `AletheiaDB` data directory (ignored under `eg serve`).
    pub data_dir: Option<String>,
}

/// Parameters for the `record_decision` write tool (ADR 0008).
///
/// Wraps `eg write decision`: the decision, its scope and rationale, and at
/// least one evidence target, as `record_observation` takes them.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordDecisionArgs {
    /// Stable agent identity. Under `eg serve` the author header replaces it.
    pub agent_id: Option<String>,
    /// Agent kind from the published enum; defaults to `other`.
    pub agent_kind: Option<String>,
    /// Session identifier. Under `eg serve` the author header replaces it.
    pub session_id: Option<String>,
    /// RFC 3339 timestamp; defaults to now.
    pub observed_at: Option<String>,
    /// Citable source artifact path or hash; required.
    pub source_handle: Option<String>,
    /// The decision, stated directly; required.
    pub decision_text: Option<String>,
    /// Why the decision was made; required.
    pub rationale_summary: Option<String>,
    /// Repository, module or task the decision covers; required.
    pub scope: Option<String>,
    /// Confidence in `[0.0, 1.0]`; required.
    pub confidence: Option<f64>,
    /// Evidence targets; at least one, each `codegraph` or `verification`.
    pub evidence: Option<Vec<RecordObservationEvidenceTarget>>,
    /// `AletheiaDB` data directory (ignored under `eg serve`).
    pub data_dir: Option<String>,
}

// ── MCP server ────────────────────────────────────────────────────────────────

/// MCP server that exposes the Egregore evidence-query and semantic-search
/// tools plus the `record_observation` write tool (issue #183).
///
/// Created by [`run_stdio`] or constructed directly for testing via
/// [`EgregoreMcpServer::new`].
#[derive(Clone)]
pub struct EgregoreMcpServer {
    default_data_dir: PathBuf,
    /// Working tree freshness verdicts read when a stdio call names none
    /// (`eg mcp --repo-path`). `None` keeps the server's current directory.
    default_repo_path: Option<PathBuf>,
    /// Set under `eg serve` (ADR 0008). The store and the working tree are
    /// pinned, and a write needs the trusted author header.
    served: Option<ServedPins>,
    /// The tool calls that may run at once. Every clone shares it, so the
    /// bound holds across the requests of one `eg serve` process.
    tool_slots: Arc<Semaphore>,
    /// The records of the last read, shared by every clone.
    records: Arc<RecordsCache>,
    /// Drops `records` once no call has run for a while.
    idle: Option<Arc<IdleRecords>>,
}

/// How many tool calls run at once in one server.
///
/// A read tool works over the whole store, and a read after a write holds a
/// new copy of it until the calls on the old copy end. The bound keeps the
/// CPU and memory of a burst of calls fixed. A call past the bound waits for
/// a slot.
pub const MAX_CONCURRENT_TOOL_CALLS: usize = 4;

/// Runs the blocking `work` of one tool call on the blocking thread pool,
/// once a slot of `slots` is free.
///
/// Every tool is sync code that waits on the daemon, and a call can take
/// minutes. Run on an async worker thread, it stopped that worker. A few
/// such calls stopped every worker, and `eg serve` then answered nothing,
/// not even `/health`. On the blocking pool a call stops only its own
/// thread.
///
/// The slot is held until `work` ends, even when the caller goes away
/// first, so an abandoned call still counts against the bound. So is the
/// Sprite, once the call runs past a second (`src/sprite_task.rs`).
///
/// # Errors
///
/// Returns an internal error when the slots are closed or `work` panics.
pub async fn run_tool_off_the_workers<T, F>(slots: &Arc<Semaphore>, work: F) -> Result<T, ErrorData>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let slot = Arc::clone(slots)
        .acquire_owned()
        .await
        .map_err(|_| ErrorData::internal_error("the tool slots are closed", None))?;
    tokio::task::spawn_blocking(move || {
        // A call that runs past a second holds the Sprite, also after its
        // caller went away.
        let busy = crate::sprite_task::soon();
        let answer = work();
        drop(busy);
        drop(slot);
        answer
    })
    .await
    .map_err(|_| ErrorData::internal_error("the tool call panicked", None))
}

/// What `eg serve` pins for every call (ADR 0008).
///
/// A caller over HTTP must not choose a store or a working tree on the
/// index host, so the `data_dir` and `repo_path` arguments are ignored.
#[derive(Clone, Debug)]
pub struct ServedPins {
    /// Working tree the freshness verdict is computed against.
    pub repo_path: PathBuf,
}

impl EgregoreMcpServer {
    /// The store a call reads: the argument over stdio, the pinned store
    /// under `eg serve`.
    fn data_dir_for(&self, requested: Option<&str>) -> PathBuf {
        if self.served.is_some() {
            return self.default_data_dir.clone();
        }
        opt_data_dir(requested, &self.default_data_dir)
    }

    /// Every current record of the store at `data_dir`, through its daemon.
    ///
    /// # Errors
    ///
    /// Returns the `daemon_not_running` or `daemon_stale` envelope.
    fn read_records(&self, data_dir: &Path) -> Result<Arc<Vec<GraphRecord>>, Value> {
        let client = DaemonClient::from_data_dir(data_dir)
            .map_err(|error| daemon_error(&error.to_string()))?;
        self.current_records(&client)
            .map_err(|error| daemon_error(&error.to_string()))
    }

    /// Every current record of the store that `client` serves: over a
    /// history store, the state at `HEAD` ([`current_view`]). Reuses the
    /// records of the last read while the store takes no write
    /// ([`RecordsCache`]).
    ///
    /// # Errors
    ///
    /// Returns the error of the daemon read.
    fn current_records(&self, client: &DaemonClient) -> anyhow::Result<Arc<Vec<GraphRecord>>> {
        // A daemon that does not answer its status gets a fresh read, which
        // reports the real failure.
        let generation = client.store_generation().ok().flatten();
        self.records.get_or_read(generation, || {
            client
                .get_all_records()
                .map(|(stored, _unknown, _ts)| current_view(stored))
        })
    }

    /// The payload of a tool, with its freshness stamp.
    ///
    /// The daemon answers `verb` from the part of the store that the question
    /// reaches, so nothing is copied here (ADR 0024). A daemon from before the
    /// verb still sends the records, and `over_records` answers from those.
    fn answer(
        &self,
        data_dir: &Path,
        repo_path: &Path,
        verb: &str,
        params: &Value,
        over_records: impl FnOnce(&[GraphRecord]) -> Value,
    ) -> String {
        Self::answer_or(data_dir, repo_path, verb, params, || {
            match self.read_records(data_dir) {
                Ok(records) => {
                    let mut payload = over_records(&records);
                    stamp_freshness_on_payload(&mut payload, &records, repo_path, Some(data_dir));
                    payload
                }
                Err(error) => error,
            }
        })
    }

    /// [`Self::answer`], with the whole answer of an older daemon from
    /// `without_verb`, its freshness stamp included.
    fn answer_or(
        data_dir: &Path,
        repo_path: &Path,
        verb: &str,
        params: &Value,
        without_verb: impl FnOnce() -> Value,
    ) -> String {
        let answered = DaemonClient::from_data_dir(data_dir)
            .and_then(|client| client.tool_answer(verb, params));
        let payload = match answered {
            Ok(answer) => {
                let mut payload = answer.payload;
                stamp_freshness_of_files(
                    &mut payload,
                    &answer.repositories,
                    &answer.cited_files,
                    repo_path,
                    data_dir,
                );
                payload
            }
            Err(error) if lacks_verb(&error) => without_verb(),
            Err(error) => daemon_query_error(&error),
        };
        serde_json::to_string(&payload).unwrap_or_default()
    }

    /// `payload` with the freshness stamp of the store.
    fn stamped(&self, data_dir: &Path, repo_path: &Path, mut payload: Value) -> String {
        let basis = DaemonClient::from_data_dir(data_dir)
            .and_then(|client| client.tool_answer("freshness_basis", &json!({})));
        match basis {
            Ok(basis) => stamp_freshness_of_files(
                &mut payload,
                &basis.repositories,
                &basis.cited_files,
                repo_path,
                data_dir,
            ),
            Err(error) if lacks_verb(&error) => match self.read_records(data_dir) {
                Ok(records) => {
                    stamp_freshness_on_payload(&mut payload, &records, repo_path, Some(data_dir));
                }
                Err(error) => payload = error,
            },
            Err(error) => payload = daemon_query_error(&error),
        }
        serde_json::to_string(&payload).unwrap_or_default()
    }

    /// Answers a call of the explorer from `verb`, as [`Self::answer`] does.
    ///
    /// The explorer reads a few fields of each record. So over a daemon from
    /// before the verb, it takes the full records when a call since the last
    /// write read them, else a slim copy ([`SlimRecords`]), which takes a
    /// small part of the memory.
    fn explore(
        &self,
        data_dir: &Path,
        repo_path: &Path,
        verb: &str,
        params: &Value,
        over_records: impl FnOnce(&[GraphRecord]) -> Value,
        over_slim: impl FnOnce(&SlimRecords) -> Value,
    ) -> String {
        Self::answer_or(data_dir, repo_path, verb, params, || {
            match self.slim_records(data_dir) {
                Ok(ReadRecords::Full(records)) => {
                    let mut payload = over_records(&records);
                    stamp_freshness_on_payload(&mut payload, &records, repo_path, Some(data_dir));
                    payload
                }
                Ok(ReadRecords::Slim(slim)) => {
                    let mut payload = over_slim(&slim);
                    stamp_freshness_on_payload(
                        &mut payload,
                        slim.records(),
                        repo_path,
                        Some(data_dir),
                    );
                    payload
                }
                Err(error) => error,
            }
        })
    }

    /// The records for the explorer, in the form that is kept.
    ///
    /// # Errors
    ///
    /// Returns the `daemon_not_running` or `daemon_stale` envelope.
    fn slim_records(&self, data_dir: &Path) -> Result<ReadRecords, Value> {
        let failed = |error: anyhow::Error| daemon_error(&error.to_string());
        let client = DaemonClient::from_data_dir(data_dir).map_err(failed)?;
        // As in `current_records`: a fresh read reports the real failure.
        let generation = client.store_generation().ok().flatten();
        self.records
            .get_or_read_slim(generation, || client.get_slim_records())
            .map_err(failed)
    }

    /// Keeps the records of the last read in `records`, which the feeds of
    /// `eg serve` share, so that a feed can free them.
    #[must_use]
    pub(crate) fn with_records_cache(mut self, records: Arc<RecordsCache>) -> Self {
        self.records = records;
        self
    }

    /// Drops the kept records once no tool call has run for [`KEEP_IDLE`].
    /// Call it last: it watches the records that the server holds now.
    #[must_use]
    pub(crate) fn release_records_when_idle(mut self) -> Self {
        let idle = Arc::new(IdleRecords::new(Arc::clone(&self.records)));
        release_when_idle(&idle, KEEP_IDLE);
        self.idle = Some(idle);
        self
    }

    /// Sets the working tree freshness verdicts read when a call names no
    /// `repo_path` (`eg mcp --repo-path`).
    ///
    /// Agent hosts spawn MCP servers from their own working directory, which
    /// is rarely the scanned repository, so a server registered without this
    /// compares the store against the wrong tree. A call's own `repo_path`
    /// still wins; under `eg serve` the pinned tree wins over both.
    #[must_use]
    pub fn with_repo_path(mut self, repo_path: PathBuf) -> Self {
        self.default_repo_path = Some(repo_path);
        self
    }

    /// The working tree a freshness verdict reads: under `eg serve` the
    /// pinned tree; over stdio the call's argument, then the server's
    /// `--repo-path`, then its current directory.
    fn repo_path_for(&self, requested: Option<&str>) -> PathBuf {
        if let Some(pins) = &self.served {
            return pins.repo_path.clone();
        }
        match (requested, &self.default_repo_path) {
            (None, Some(default)) => default.clone(),
            (requested, _) => opt_repo_path(requested),
        }
    }

    /// The author of a write under `eg serve`, read from the trusted
    /// `Egregore-Author` header. Over stdio there is no header and the
    /// caller's arguments stand, so this returns `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns the `author_required` or `author_malformed` envelope when the
    /// server is served and the header is absent or malformed.
    fn served_author(&self, extensions: &Extensions) -> Result<Option<Author>, Value> {
        if self.served.is_none() {
            return Ok(None);
        }
        let header = extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.headers.get(AUTHOR_HEADER))
            .map(|value| value.to_str().unwrap_or_default().to_owned());
        let Some(header) = header else {
            return Err(json!({
                "ok": false,
                "error": {
                    "code": "author_required",
                    "message": "a write under eg serve needs the Egregore-Author header",
                },
            }));
        };
        parse_author(&header).map(Some).map_err(|message| {
            json!({
                "ok": false,
                "error": { "code": "author_malformed", "message": message },
            })
        })
    }
}

impl EgregoreMcpServer {
    /// Sends a built agent-memory batch to the daemon and renders the
    /// stable write envelope. Shared by every write tool.
    fn ingest_outcome(
        &self,
        data_dir: Option<&str>,
        outcome: &crate::evidence::EvidenceWriteOutcome,
        agent_id: &str,
        session_id: &str,
    ) -> String {
        let data_dir = self.data_dir_for(data_dir);
        let client = match DaemonClient::from_data_dir(&data_dir) {
            Ok(c) => c,
            Err(e) => {
                return serde_json::to_string(&daemon_error(&e.to_string())).unwrap_or_default();
            }
        };
        match client.ingest_agent_memory_records(
            &outcome.records,
            agent_id,
            session_id,
            &outcome.record_id,
            DanglingCitationPolicy::RejectBatch,
        ) {
            Ok(response) if response.failed == 0 => serde_json::to_string(&json!({
                "ok": true,
                "record_id": outcome.record_id,
                "records_written": response.succeeded,
            }))
            .unwrap_or_default(),
            Ok(response) => {
                let detail = response
                    .failures
                    .first()
                    .map(|failure| failure.message.clone())
                    .unwrap_or_default();
                serde_json::to_string(&write_rejected_error(&detail)).unwrap_or_default()
            }
            Err(error) => serde_json::to_string(&ingest_error_payload(&error)).unwrap_or_default(),
        }
    }
}

/// Stamps the MCP producer envelope on every record of a batch, so a write
/// over MCP is told apart from the same write from the CLI. The envelope is
/// never an identity input, so the record IDs do not move.
fn stamp_mcp_producer(outcome: &mut crate::evidence::EvidenceWriteOutcome, observed_at: &str) {
    let producer = mcp_observation_producer(observed_at);
    for record in &mut outcome.records {
        match record {
            GraphRecord::Node { producer: p, .. }
            | GraphRecord::Edge { producer: p, .. }
            | GraphRecord::Tombstone { producer: p, .. } => *p = Some(producer.clone().into()),
        }
    }
}

fn required_arg(field: &str, value: Option<&str>) -> Result<String, ProvenanceError> {
    match value {
        Some(text) if !text.trim().is_empty() => Ok(text.to_owned()),
        _ => Err(ProvenanceError::missing(field)),
    }
}

/// Builds the `record_failure` batch from tool arguments.
///
/// # Errors
///
/// Returns a [`ProvenanceError`] naming the first missing or invalid field.
pub fn record_failure_outcome_from_args(
    args: &RecordFailureArgs,
) -> Result<crate::evidence::EvidenceWriteOutcome, ProvenanceError> {
    let observed_at = args.observed_at.clone().unwrap_or_else(now_rfc3339);
    let req = crate::evidence::FailureRequest {
        provenance: EvidenceProvenance {
            agent_id: required_arg("agent_id", args.agent_id.as_deref())?,
            agent_kind: args
                .agent_kind
                .clone()
                .filter(|k| !k.is_empty())
                .unwrap_or_else(|| "other".to_owned()),
            session_id: required_arg("session_id", args.session_id.as_deref())?,
            observed_at: observed_at.clone(),
            source_handle: Some(required_arg(
                "source_handle",
                args.source_handle.as_deref(),
            )?),
        },
        failure_kind: required_arg("failure_kind", args.failure_kind.as_deref())?,
        text: required_arg("text", args.text.as_deref())?,
        exit_code: args.exit_code,
        failed_on: args.failed_on.clone().unwrap_or_default(),
        references_task: args.references_task.clone().unwrap_or_default(),
    };
    let mut outcome = crate::evidence::build_failure_records(&req)?;
    stamp_mcp_producer(&mut outcome, &observed_at);
    Ok(outcome)
}

/// Builds the `record_decision` batch from tool arguments.
///
/// # Errors
///
/// Returns a [`ProvenanceError`] naming the first missing or invalid field.
pub fn record_decision_outcome_from_args(
    args: &RecordDecisionArgs,
) -> Result<crate::evidence::EvidenceWriteOutcome, ProvenanceError> {
    let confidence = args
        .confidence
        .ok_or_else(|| ProvenanceError::missing("confidence"))?;
    let targets = args.evidence.as_deref().unwrap_or_default();
    if targets.is_empty() {
        return Err(ProvenanceError::missing("evidence"));
    }
    let evidence_links = targets
        .iter()
        .map(|target| record_observation_evidence_link(target, confidence))
        .collect::<Result<Vec<_>, _>>()?;
    let observed_at = args.observed_at.clone().unwrap_or_else(now_rfc3339);
    let req = crate::evidence::DecisionRequest {
        provenance: EvidenceProvenance {
            agent_id: required_arg("agent_id", args.agent_id.as_deref())?,
            agent_kind: args.agent_kind.clone().unwrap_or_default(),
            session_id: required_arg("session_id", args.session_id.as_deref())?,
            observed_at: observed_at.clone(),
            source_handle: Some(required_arg(
                "source_handle",
                args.source_handle.as_deref(),
            )?),
        },
        decision_text: required_arg("decision_text", args.decision_text.as_deref())?,
        rationale_summary: required_arg("rationale_summary", args.rationale_summary.as_deref())?,
        scope: required_arg("scope", args.scope.as_deref())?,
        confidence,
        evidence_links,
    };
    crate::evidence::build_decision_records_with_producer(
        &req,
        &mcp_observation_producer(&observed_at),
    )
}

/// The header that names the author of a write under `eg serve`.
pub const AUTHOR_HEADER: &str = "egregore-author";

/// The longest agent name or session id the author header may carry.
pub const AUTHOR_FIELD_MAX_CHARS: usize = 128;

/// The author of a write, from the `Egregore-Author` header (ADR 0008).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Author {
    /// Agent name.
    pub agent: String,
    /// Session id.
    pub session: String,
}

/// Parses `agent=<name>; session=<id>`.
///
/// Both keys are required, each once. A value is 1 to
/// [`AUTHOR_FIELD_MAX_CHARS`] characters of ASCII letters, digits, `-`,
/// `_`, `.`, `:` and `/`. The header is trusted only because the caller
/// holds the serve token, so the parser stays strict.
///
/// # Errors
///
/// Returns a one-line reason when the header does not have that shape.
pub fn parse_author(header: &str) -> Result<Author, String> {
    let mut agent = None;
    let mut session = None;
    for part in header.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, value)) = part.split_once('=') else {
            return Err(format!(
                "expected key=value, got `{}`",
                sanitize_header(part)
            ));
        };
        let value = value.trim();
        let valid = !value.is_empty()
            && value.chars().count() <= AUTHOR_FIELD_MAX_CHARS
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'));
        if !valid {
            return Err(format!(
                "invalid value for `{}`",
                sanitize_header(key.trim())
            ));
        }
        let slot = match key.trim() {
            "agent" => &mut agent,
            "session" => &mut session,
            other => return Err(format!("unknown key `{}`", sanitize_header(other))),
        };
        if slot.replace(value.to_owned()).is_some() {
            return Err(format!("duplicate key `{}`", key.trim()));
        }
    }
    match (agent, session) {
        (Some(agent), Some(session)) => Ok(Author { agent, session }),
        (None, _) => Err("missing agent".to_owned()),
        (_, None) => Err("missing session".to_owned()),
    }
}

/// Keeps an echoed header fragment printable and short.
fn sanitize_header(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(AUTHOR_FIELD_MAX_CHARS)
        .collect()
}

#[tool_router]
impl EgregoreMcpServer {
    /// Create a server with the given default data directory.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn new(default_data_dir: PathBuf) -> Self {
        Self {
            default_data_dir,
            default_repo_path: None,
            served: None,
            tool_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS)),
            records: Arc::new(RecordsCache::new()),
            idle: None,
        }
    }

    /// Create the server that `eg serve` runs (ADR 0008): the store and
    /// working tree are pinned, and writes need the author header.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn served(data_dir: PathBuf, pins: ServedPins) -> Self {
        Self {
            default_data_dir: data_dir,
            default_repo_path: None,
            served: Some(pins),
            tool_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS)),
            records: Arc::new(RecordsCache::new()),
            idle: None,
        }
    }

    /// Returns a structured summary of the Egregore store: record counts by
    /// domain, schema versions, and repository identities.
    /// Requires a running local daemon.
    #[tool(description = "Returns a structured summary of the Egregore store: \
            record counts by domain, schema versions, and repository identities. \
            Successful responses carry a `freshness` object (verdict, stored \
            source-snapshot identity, working-tree state) so agents can gate \
            trust in the cited handles. Requires a running local daemon.")]
    #[must_use]
    pub fn inspect_store(&self, Parameters(args): Parameters<InspectStoreArgs>) -> String {
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        Self::answer_or(&data_dir, &repo_path, "inspect_store", &json!({}), || {
            run_inspect_store(&data_dir, &repo_path)
        })
    }

    /// Returns evidence-backed context for a named code symbol, trust-separated
    /// by domain into `source_facts`, `observations`, `decisions`,
    /// `project_state`, `artifacts`, `verification_evidence`, and
    /// `drift_history`. The `decisions` section carries agent-authored
    /// decisions with rationale (issue #191) — evidence-backed judgments,
    /// never deterministic source truth.
    ///
    /// When the name resolves to more than one distinct symbol, the tool does
    /// NOT merge them: it returns `{"ok":false,"error":{"code":
    /// "ambiguous_symbol","candidates":[...]}}` — one candidate per identity,
    /// each with its stable `record_id` and repo-relative `file:span` handle.
    /// Pass one candidate's `record_id` or `file:span` handle back as
    /// `candidate` to get context scoped to exactly that symbol.
    #[tool(
        description = "Returns evidence-backed context for a named code symbol, \
            trust-separated into sections: source_facts (deterministic \
            code-graph), observations (agent-authored, never treat as source \
            truth), decisions (agent-authored decisions with rationale, \
            evidence-backed but never deterministic source truth), \
            project_state (tasks/ACs), artifacts, \
            verification_evidence, and drift_history (semantic-drift \
            measurements). Every item carries a record_id and at \
            least one citation handle. A name shared by several distinct \
            symbols is never merged: the tool returns an `ambiguous_symbol` \
            error enumerating one candidate per identity (stable record_id \
            plus repo-relative file:span handle); pass one candidate's \
            record_id or file:span handle back as `candidate` for context \
            scoped to exactly that symbol. Successful responses carry a \
            `freshness` object (verdict, stored source-snapshot identity, \
            working-tree state) so agents can gate trust in the cited handles."
    )]
    #[must_use]
    pub fn symbol_context(&self, Parameters(args): Parameters<SymbolContextArgs>) -> String {
        if args.symbol_name.is_empty() && args.candidate.is_none() {
            let err = missing_argument_error("symbol_name");
            return serde_json::to_string(&err).unwrap_or_default();
        }
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let (name, candidate) = (args.symbol_name.as_str(), args.candidate.as_deref());
        let params = json!({ "name": name, "candidate": candidate });
        self.answer(
            &data_dir,
            &repo_path,
            "symbol_context",
            &params,
            |records| tool_symbol_context_from_records_with_candidate(records, name, candidate),
        )
    }

    /// Returns evidence-backed context for a task, accepting a canonical
    /// record ID, `GitHub` URL, `GitHub` short handle, or local JSONL handle.
    #[tool(description = "Returns evidence-backed context for a task identified \
            by its canonical record ID, GitHub URL, GitHub short handle, or \
            local JSONL handle. Sections: tasks, acceptance_criteria, \
            source_facts, observations, decisions (agent-authored decisions \
            with rationale, evidence-backed but never deterministic source \
            truth), artifacts, verification_evidence, \
            reviews, external_links, unresolved. Successful responses carry a \
            `freshness` object (verdict, stored source-snapshot identity, \
            working-tree state) so agents can gate trust in the cited handles.")]
    #[must_use]
    pub fn task_evidence(&self, Parameters(args): Parameters<TaskEvidenceArgs>) -> String {
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let params = json!({ "handle": args.id_or_handle });
        self.answer(&data_dir, &repo_path, "task_evidence", &params, |records| {
            tool_task_evidence_from_records(records, &args.id_or_handle)
        })
    }

    /// Returns the store-freshness verdict for the whole store — the same
    /// verdict the per-tool `freshness` objects carry — without requiring a
    /// symbol or task argument. Requires a running local daemon.
    #[tool(description = "Returns the store-freshness verdict for the whole \
            store: verdict (fresh / stale_head / stale_dirty / unknown), the \
            stored source-snapshot identity, and the working-tree state it was \
            compared against. Same verdict the inspect_store / symbol_context / \
            task_evidence `freshness` objects carry. Requires a running local \
            daemon.")]
    #[must_use]
    pub fn store_freshness(&self, Parameters(args): Parameters<StoreFreshnessArgs>) -> String {
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        self.answer(
            &data_dir,
            &repo_path,
            "freshness_basis",
            &json!({}),
            |_| json!({ "ok": true }),
        )
    }

    /// Returns prior failed attempts for a symbol, file, or task handle —
    /// trust-separated into `runtime_failures` (trust `verification_evidence`),
    /// `agent_failures` (trust `agent_authored`), and `superseding_successes`
    /// (later passing verifications, which never hide the older failures).
    /// Every failure carries a stable `record_id`/evidence handle and a
    /// read-time `resolution_status` (`still_failing` | `since_resolved`);
    /// sections are canonically ordered oldest-first. Handles resolve in the
    /// same order as `eg query failures`: canonical code record ID,
    /// task/task-source handle, repo-relative file path, exact symbol name,
    /// source/provenance handle. Unresolvable handles surface structured
    /// `no_match` / `stale_handle` / `ambiguous_handle` / `unsupported_handle`
    /// errors — never a silent empty success. A resolved target with no
    /// recorded failures returns a successful explicitly-empty answer with a
    /// `safety_note`: absence of recorded failure is not evidence of safety,
    /// and no failure cause is ever inferred. Successful responses carry a
    /// `freshness` object (verdict, stored source-snapshot identity,
    /// working-tree state) so agents can gate trust in the cited handles.
    #[tool(description = "Returns prior failed attempts for a symbol, file, \
            or task handle, trust-separated into runtime_failures (trust \
            verification_evidence), agent_failures (trust agent_authored), \
            and superseding_successes (later passing verifications, which \
            never hide the older failures). Every failure carries a stable \
            record_id/evidence handle and a read-time resolution_status \
            (still_failing | since_resolved); sections are canonically \
            ordered oldest-first. Handles resolve in the same order as `eg \
            query failures`: canonical code record ID, task/task-source \
            handle, repo-relative file path, exact symbol name, \
            source/provenance handle. Unresolvable handles surface structured \
            no_match / stale_handle / ambiguous_handle / unsupported_handle \
            errors. A resolved target with no recorded failures returns a \
            successful explicitly-empty answer with a safety_note: absence \
            of recorded failure is not evidence of safety. Successful \
            responses carry a `freshness` object (verdict, stored \
            source-snapshot identity, working-tree state) so agents can gate \
            trust in the cited handles.")]
    #[must_use]
    pub fn failure_history(&self, Parameters(args): Parameters<FailureHistoryArgs>) -> String {
        if args.handle.is_empty() {
            let err = missing_argument_error("handle");
            return serde_json::to_string(&err).unwrap_or_default();
        }
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let params = json!({ "handle": args.handle });
        self.answer(
            &data_dir,
            &repo_path,
            "failure_history",
            &params,
            |records| tool_failure_history_from_records(records, &args.handle),
        )
    }

    /// Records an evidence-backed agent observation into the `agent_memory`
    /// domain of the store named by `data_dir` (issue #183).
    ///
    /// This is the first write tool on the MCP transport, closing the agent
    /// learning loop (query → learn → persist with provenance) without leaving
    /// the transport. It enforces the same provenance contract as
    /// `eg write observation`: `agent_id`, `session_id`, `text`, `confidence`
    /// in `[0.0, 1.0]`, `source_handle`, and at least one evidence target with
    /// a `codegraph`/`verification` domain. Any missing or invalid field — or
    /// zero evidence targets — is rejected with the structured
    /// `{"ok": false, "error": ...}` envelope and nothing is written.
    ///
    /// The persisted records carry an MCP-origin producer envelope
    /// (`producer_kind: observation_writer`, `producer_components.transport:
    /// "mcp"`), distinct from CLI-originated writes. The write is ingested
    /// under the `agent_memory` domain only — the tool has no domain parameter
    /// and the daemon validates record IDs against the ingest domain, so
    /// agent-authored observations can never land in the deterministic
    /// `codegraph` domain. A dangling evidence target rejects the whole batch
    /// atomically (`RejectBatch`): no partial record is ever persisted.
    /// Requires a running local daemon.
    #[tool(description = "Records an evidence-backed agent observation into \
            the agent_memory domain of the Egregore store. Required: \
            agent_id, session_id, text (observation body), confidence in \
            [0.0, 1.0], source_handle (citable source artifact path or hash), \
            and at least one evidence target, each with a target_record_id \
            and a target_domain of codegraph (cited via OBSERVES) or \
            verification (cited via VALIDATED_BY). Optional: agent_kind \
            (defaults to other), observed_at in RFC 3339 (defaults to now). \
            A call missing any required field or citing zero evidence targets \
            is rejected with a structured ok:false error and writes nothing. \
            The write can never target the deterministic codegraph domain, \
            and a dangling evidence target rejects the whole batch \
            atomically. On success the response carries the new record_id — \
            the citable handle for the observation. Requires a running local \
            daemon.")]
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the rmcp tool router hands each extractor over by value"
    )]
    pub fn record_observation(
        &self,
        Parameters(mut args): Parameters<RecordObservationArgs>,
        extensions: Extensions,
    ) -> String {
        // Under `eg serve` the trusted header names the author, and the
        // caller's own agent and session arguments are ignored (ADR 0008).
        match self.served_author(&extensions) {
            Ok(Some(author)) => {
                args.agent_id = Some(author.agent);
                args.session_id = Some(author.session);
            }
            Ok(None) => {}
            Err(payload) => return serde_json::to_string(&payload).unwrap_or_default(),
        }
        let req = match record_observation_request_from_args(&args) {
            Ok(req) => req,
            Err(error) => {
                return serde_json::to_string(&provenance_error_payload(&error))
                    .unwrap_or_default();
            }
        };
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let client = match DaemonClient::from_data_dir(&data_dir) {
            Ok(c) => c,
            Err(e) => {
                return serde_json::to_string(&daemon_error(&e.to_string())).unwrap_or_default();
            }
        };
        // The builder re-validates every provenance field: the CLI and the
        // MCP tool share one enforcement point, so the contract cannot drift.
        let outcome = match build_observation_records_with_producer(
            &req,
            &mcp_observation_producer(&req.provenance.observed_at),
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                return serde_json::to_string(&provenance_error_payload(&error))
                    .unwrap_or_default();
            }
        };
        // The observation's content-addressed record ID is the idempotency
        // key: an identical retry replays the daemon's cached response
        // instead of duplicating records.
        let idempotency_key = outcome.record_id.clone();
        // The ingest domain is hardcoded to `agent_memory` inside
        // `ingest_agent_memory_records` — the tool has no domain parameter,
        // so observations can never land in the deterministic `codegraph`
        // domain.
        match client.ingest_agent_memory_records(
            &outcome.records,
            &req.provenance.agent_id,
            &req.provenance.session_id,
            &idempotency_key,
            DanglingCitationPolicy::RejectBatch,
        ) {
            Ok(response) if response.failed == 0 => {
                let payload = json!({
                    "ok": true,
                    "record_id": outcome.record_id,
                    "records_written": response.succeeded,
                });
                serde_json::to_string(&payload).unwrap_or_default()
            }
            Ok(response) => {
                let detail = response
                    .failures
                    .first()
                    .map(|failure| failure.message.clone())
                    .unwrap_or_default();
                serde_json::to_string(&write_rejected_error(&detail)).unwrap_or_default()
            }
            Err(error) => serde_json::to_string(&ingest_error_payload(&error)).unwrap_or_default(),
        }
    }

    /// Semantic code search over the embedded vector index (issue #182).
    #[tool(description = "Semantic code search: embeds a natural-language \
            query with the default local model and ranks it against the \
            embedded vector index, returning the same ranked matches as \
            `eg query semantic` (record_id, score, name, repo_relative_path, \
            span, plus the embedding-provenance envelope and the confidence \
            verdict). The daemon applies the same embedding-model \
            compatibility gate as the CLI: a store indexed by a different \
            model is refused with the CLI's refusal code, never ranked. \
            Arguments: query (required, non-empty), data_dir (optional store \
            path), limit (optional, default 10, max 100), tx_as_of (optional \
            RFC 3339 instant: answer as the store knew it then, mirroring \
            `eg query semantic --tx-as-of`), repo (optional: one repository \
            by name, remote or record ID). Requires a running daemon started \
            with --embed, which embeds the query itself and answers for \
            functions and types (no tests or constants), or a store ingested \
            with --embed. Read-only and deterministic.")]
    #[must_use]
    pub fn search_code(&self, Parameters(args): Parameters<SearchCodeArgs>) -> String {
        let trimmed = args.query.as_deref().map(str::trim).unwrap_or_default();
        if trimmed.is_empty() {
            let err = missing_argument_error("query");
            return serde_json::to_string(&err).unwrap_or_default();
        }
        // A malformed instant fails before any daemon or model I/O.
        let tx_as_of = match search_code_tx_as_of(args.tx_as_of.as_deref()) {
            Ok(tx_as_of) => tx_as_of,
            Err(err) => return serde_json::to_string(&err).unwrap_or_default(),
        };
        #[cfg(feature = "embeddings")]
        {
            let data_dir = self.data_dir_for(args.data_dir.as_deref());
            let repo_path = self.repo_path_for(args.repo_path.as_deref());
            let limit = search_code_effective_limit(args.limit);
            // Discover the daemon BEFORE loading the embedding model, so a
            // missing or stale daemon surfaces `daemon_not_running` /
            // `daemon_stale` exactly like the other read tools (issue #182).
            // The helper below re-discovers for the verb call; this probe
            // only orders the failure modes.
            let client = match DaemonClient::from_data_dir(&data_dir) {
                Ok(client) => client,
                Err(error) => {
                    let err = daemon_error(&error.to_string());
                    return serde_json::to_string(&err).unwrap_or_default();
                }
            };
            // A store with no vector index refuses every query vector. Answer
            // that refusal before the model loads: a load costs seconds, and
            // on a host with an empty model cache it downloads the model. A
            // store that `eg serve` feeds has no vectors. With `tx_as_of` the
            // daemon checks other things first (an encrypted store), so the
            // verb decides.
            // Such a daemon can keep vectors of its own (`--embed`), and then
            // it embeds the query too.
            let target = SearchCodeTarget {
                data_dir: &data_dir,
                repo_path: &repo_path,
                tx_as_of: tx_as_of.as_deref(),
                repo: args.repo.as_deref().filter(|repo| !repo.trim().is_empty()),
            };
            let probe = if tx_as_of.is_none() {
                client.semantic_index_probe()
            } else {
                Ok(crate::daemon::SemanticIndexProbe::Unknown)
            };
            match probe {
                Ok(crate::daemon::SemanticIndexProbe::Absent(rejection)) => {
                    let payload = tool_code_search(&client, &target, trimmed, limit, &rejection);
                    return serde_json::to_string(&payload).unwrap_or_default();
                }
                Ok(crate::daemon::SemanticIndexProbe::Unknown) => {}
                Err(error) => {
                    let err = daemon_error(&error.to_string());
                    return serde_json::to_string(&err).unwrap_or_default();
                }
            }
            let query_vector = match semantic::embed_query_text(trimmed) {
                Ok(vector) => vector,
                Err(error) => {
                    return serde_json::to_string(&json!({
                        "ok": false,
                        "error": {
                            "code": "embeddings_unavailable",
                            "message": format!("failed to embed query: {error:#}"),
                        }
                    }))
                    .unwrap_or_default();
                }
            };
            // The identity of the embedder that produced the vector (the
            // built-in model, at the measured width): the daemon gates on it.
            let query_identity =
                crate::embeddings::default_embedding_model_identity(query_vector.len());
            let payload = tool_search_code_with_vector_at(
                &target,
                trimmed,
                limit,
                &query_vector,
                &query_identity,
            );
            serde_json::to_string(&payload).unwrap_or_default()
        }
        #[cfg(not(feature = "embeddings"))]
        {
            let _ = tx_as_of;
            serde_json::to_string(&json!({
                "ok": false,
                "error": {
                    "code": "embeddings_unavailable",
                    "message": "semantic search requires the `embeddings` build feature",
                }
            }))
            .unwrap_or_default()
        }
    }

    /// Looks up a symbol's state at a Git commit or as of a valid-time
    /// instant (issue #181): the temporal counterpart to `symbol_context`.
    ///
    /// Accepts exactly one temporal selector — `commit` (a full SHA or unique
    /// prefix, mirroring `eg query symbol --at`) or `as_of` (an RFC 3339
    /// instant, mirroring `eg query symbol --as-of`) — and returns the
    /// citable row for that version: `record_id`, `name`, `kind`,
    /// `repo_relative_path`, `span`, `git_commit`, `valid_time`. Supplying
    /// both selectors is a parameter error. `tx_as_of` (an RFC 3339 instant,
    /// mirroring `eg query symbol --tx-as-of`) answers as the store knew the
    /// symbol at that transaction time, alone or together with `as_of`;
    /// `commit` + `tx_as_of` is `unsupported_combination`. An ambiguous
    /// commit prefix yields `ambiguous_commit_prefix`; a name shared by two or
    /// more distinct symbols in view yields `ambiguous_symbol` with the
    /// candidates (re-query with `candidate`); a miss yields `no_match`. Like every read tool, a successful response carries the
    /// `freshness` stamp.
    #[tool(
        description = "Looks up a symbol's state at a Git commit (full SHA or \
            unique prefix) or as of an RFC 3339 valid-time instant — the temporal \
            counterpart to `symbol_context`, mirroring `eg query symbol --at` / \
            `--as-of`. Exactly one of `commit` or `as_of` is required (both is a \
            parameter error), unless `tx_as_of` is given. `tx_as_of` (RFC 3339 \
            instant) answers as the store knew the symbol at that transaction \
            time, mirroring `eg query symbol --tx-as-of`; it works alone or with \
            `as_of` (valid at `as_of`, as known at `tx_as_of`), and is an \
            `unsupported_combination` error with `commit`. Returns the citable \
            row for that version: `record_id`, `name`, `kind`, \
            `repo_relative_path`, `span`, `git_commit`, `valid_time` (plus \
            `transaction_time` and resolver `diagnostics` for `tx_as_of`). An \
            ambiguous commit prefix yields `ambiguous_commit_prefix`. A name \
            shared by two or more distinct symbols yields `ambiguous_symbol` \
            listing `candidates` (`record_id`, `repo_relative_path`, `span`, \
            `valid_time`, `file_span_handle`); re-run with `candidate` set to \
            one candidate's `record_id` or `file_span_handle`. A miss yields \
            `no_match`. Successful responses carry a `freshness` object."
    )]
    #[must_use]
    pub fn symbol_at(&self, Parameters(args): Parameters<SymbolAtArgs>) -> String {
        if args.symbol_name.is_empty() {
            return serde_json::to_string(&missing_argument_error("symbol_name"))
                .unwrap_or_default();
        }
        let selector = match resolve_symbol_at_selector(
            args.commit.as_deref(),
            args.as_of.as_deref(),
            args.tx_as_of.as_deref(),
        ) {
            Ok(selector) => selector,
            Err(payload) => return serde_json::to_string(&payload).unwrap_or_default(),
        };
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let name = args.symbol_name.as_str();
        let candidate = args.candidate.as_deref();
        // The daemon gets the selector as resolved: a blank one is absent.
        let (tx_as_of, valid_time) = match selector {
            SymbolAtSelector::TxAsOf {
                tx_as_of,
                valid_time,
            } => (tx_as_of, valid_time),
            SymbolAtSelector::Commit(at) | SymbolAtSelector::AsOf(at) => {
                let mut params = json!({ "name": name, "candidate": candidate });
                let key = match selector {
                    SymbolAtSelector::Commit(_) => "commit",
                    _ => "instant",
                };
                params[key] = json!(at);
                return Self::answer_or(&data_dir, &repo_path, "symbol_at", &params, || {
                    match DaemonClient::from_data_dir(&data_dir)
                        .and_then(|client| client.get_all_records())
                    {
                        Ok((stored, _unknown, _ts)) => {
                            let (mut payload, records) =
                                tool_symbol_at_from_stored(stored, name, selector, candidate);
                            stamp_freshness_on_payload(
                                &mut payload,
                                &records,
                                &repo_path,
                                Some(&data_dir),
                            );
                            payload
                        }
                        Err(error) => daemon_error(&error.to_string()),
                    }
                });
            }
        };
        // The transaction-time view needs superseded versions the daemon's
        // `get_records` collapses away, so it runs on the daemon's own
        // `symbol_by_name` + `as_of.transaction_time` verb (the lane behind
        // `eg query symbol --tx-as-of --daemon`).
        let payload = match DaemonClient::from_data_dir(&data_dir) {
            Ok(client) => symbol_at_tx_via_daemon(&client, name, tx_as_of, valid_time, candidate),
            Err(error) => daemon_error(&error.to_string()),
        };
        if payload.get("ok") != Some(&Value::Bool(true)) {
            return serde_json::to_string(&payload).unwrap_or_default();
        }
        self.stamped(&data_dir, &repo_path, payload)
    }

    /// Returns the blast radius of a change to a code handle or commit range
    /// (ADR 0008): code leads, covering tests, untested symbols, in-flight
    /// tasks whose footprint meets the radius, prior failures and resolved
    /// runtime errors. Every row is a lead, never proof of breakage.
    /// Requires a running local daemon.
    #[tool(description = "Blast radius of a change: give `handle` (symbol \
            record ID, exact symbol name, or repo-relative file path) or \
            `range` (BASE..HEAD over a scan-history store). Returns code \
            leads (callers, callees, referencing files, implementations, \
            containing context, construction sites) to `depth` hops, the \
            tests that reach the radius and the symbols no test reaches, \
            in-flight tasks whose footprint meets the radius, prior runtime \
            and agent failures, and runtime error signatures whose frames \
            resolve into the radius. Rows are leads, never proof of \
            breakage; absence is not proof of safety. Errors use the stable \
            envelope (no_match, stale_handle, ambiguous_handle, \
            unsupported_handle, missing_argument, malformed_range).")]
    #[must_use]
    pub fn blast_radius(&self, Parameters(args): Parameters<BlastRadiusArgs>) -> String {
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let handle = args.handle.as_deref().filter(|handle| !handle.is_empty());
        let range = args.range.as_deref().filter(|range| !range.is_empty());
        if let (Some(handle), None) = (handle, range) {
            let params = json!({ "handle": handle, "depth": args.depth, "repo": args.repo });
            return self.answer(&data_dir, &repo_path, "blast_radius", &params, |records| {
                tool_blast_radius_from_records(
                    records,
                    Some(handle),
                    None,
                    args.depth,
                    args.repo.as_deref(),
                )
            });
        }
        let over = |records: &[GraphRecord]| {
            let repo = args.repo.as_deref();
            tool_blast_radius_from_records(records, handle, range, args.depth, repo)
        };
        // A call with both arguments or neither, or a malformed range,
        // is answered without a read.
        let Some((base, head)) = range
            .filter(|_| handle.is_none())
            .and_then(crate::cli::blast_radius::parse_range)
        else {
            return serde_json::to_string(&over(&[])).unwrap_or_default();
        };
        let params = json!({ "range": range, "depth": args.depth, "repo": args.repo });
        Self::answer_or(&data_dir, &repo_path, "blast_radius", &params, || {
            let records = DaemonClient::from_data_dir(&data_dir)
                .and_then(|client| client.get_all_records())
                .map_err(|error| daemon_error(&error.to_string()))
                .and_then(|(stored, _unknown, _ts)| range_records(stored, base, head));
            match records {
                Ok(records) => {
                    let mut payload = over(&records);
                    stamp_freshness_on_payload(&mut payload, &records, &repo_path, Some(&data_dir));
                    payload
                }
                Err(error) => error,
            }
        })
    }

    /// Lists the live nodes of the store that match a text, a kind, a
    /// domain and a repository, a page at a time, with the counts of each
    /// kind and domain. The read side of the zerg index explorer.
    #[tool(description = "Browse the nodes of the store: give any of `text` \
            (case-insensitive substring of the id, name, path or title), \
            `kind`, `domain` and `repo`. Returns one page of node rows \
            sorted by record ID (`limit`, default 50, at most 200), \
            `next_after` to pass as `after` for the next page, the `total` \
            match count, the counts of each kind and domain among the nodes \
            that match the text and repo, and every repository of the \
            store. The latest write of each id wins and a tombstoned id is \
            gone. `outcome` is `no_match` when nothing matches. Rows are \
            leads; the domain says how far to trust each one.")]
    #[must_use]
    pub fn browse_nodes(&self, Parameters(args): Parameters<BrowseNodesArgs>) -> String {
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let query = crate::explore::BrowseQuery {
            text: args.text.as_deref(),
            kind: args.kind.as_deref(),
            domain: args.domain.as_deref(),
            repo: args.repo.as_deref(),
            after: args.after.as_deref(),
            limit: args.limit,
        };
        self.explore(
            &data_dir,
            &repo_path,
            "browse_nodes",
            &json!({
                "text": args.text,
                "kind": args.kind,
                "domain": args.domain,
                "repo": args.repo,
                "after": args.after,
                "limit": args.limit,
            }),
            |records| crate::explore::browse_nodes(records, &query),
            |slim| crate::explore::browse_nodes(slim.records(), &query),
        )
    }

    /// Returns one node, its fields, and the edges in and out of it with a
    /// row for the node at the other end. The read side of the zerg index
    /// explorer.
    #[tool(description = "One node of the store by record `id`: its row, \
            its fields (strings control-sanitized, free text capped), and \
            the edges in and out of it, each with its label and a row for \
            the node at the other end (`missing: true` when that node is \
            gone). At most `limit` edges per direction (default 100, at \
            most 500); `counts` and `labels` cover every edge. Errors use \
            the stable envelope (no_match, missing_argument).")]
    #[must_use]
    pub fn node_neighbors(&self, Parameters(args): Parameters<NodeNeighborsArgs>) -> String {
        if args.id.trim().is_empty() {
            return serde_json::to_string(&missing_argument_error("id")).unwrap_or_default();
        }
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        self.explore(
            &data_dir,
            &repo_path,
            "node_neighbors",
            &json!({ "id": args.id, "limit": args.limit }),
            |records| crate::explore::node_neighbors(records, &args.id, args.limit),
            |slim| slim.node_neighbors(&args.id, args.limit),
        )
    }

    /// The span signatures of the store by p95, error rate or count, over a
    /// window or between two releases. The read side of the zerg Runtime
    /// tab, and the same answer as `eg query hot-paths`.
    #[tool(description = "Hot paths: the span signatures of the store \
            (hourly rollups of the fleet's spans) ranked by `sort` \
            (`p95` default, `error_rate`, `count`) over the last `hours` \
            (default 168) before the newest bucket hour, or between two \
            releases with `range` = BASE..HEAD (40-hex revisions; rows \
            carry the BASE numbers and the change). Each row names its \
            service, span name, code location and the symbol it resolves \
            to (`target`). Filter with `repo` and `under` (a path prefix). \
            `limit` caps rows (default 20, at most 200). A p95 is the upper \
            edge of its log-scale bucket (`p95_us_at_most`). Errors use the \
            stable envelope (no_spans, unknown_revision, invalid_limit, \
            invalid_hours, malformed_range, invalid_sort). Runtime \
            observations are leads, never verification.")]
    #[must_use]
    pub fn hot_paths(&self, Parameters(args): Parameters<HotPathsArgs>) -> String {
        let data_dir = self.data_dir_for(args.data_dir.as_deref());
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        self.answer(
            &data_dir,
            &repo_path,
            "hot_paths",
            &hot_paths_params(&args),
            |records| tool_hot_paths_from_records(records, &args),
        )
    }

    /// Records a live-authored failure into the `agent_memory` domain
    /// (ADR 0008), with the same rules as `eg write failure`.
    #[tool(description = "Records a failed attempt into the agent_memory \
            domain, as `eg write failure` does: failure_kind (command_failure, \
            patch_invalid, assumption_rejected, workflow_blocked), text \
            (redacted, bounded), source_handle, optional exit_code, and at \
            least one of failed_on (code or artifact record IDs) or \
            references_task (task record IDs). Under `eg serve` the author \
            comes from the Egregore-Author header. Returns the new record_id. \
            Requires a running local daemon.")]
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the rmcp tool router hands each extractor over by value"
    )]
    pub fn record_failure(
        &self,
        Parameters(mut args): Parameters<RecordFailureArgs>,
        extensions: Extensions,
    ) -> String {
        match self.served_author(&extensions) {
            Ok(Some(author)) => {
                args.agent_id = Some(author.agent);
                args.session_id = Some(author.session);
            }
            Ok(None) => {}
            Err(payload) => return serde_json::to_string(&payload).unwrap_or_default(),
        }
        let outcome = match record_failure_outcome_from_args(&args) {
            Ok(outcome) => outcome,
            Err(error) => {
                return serde_json::to_string(&provenance_error_payload(&error))
                    .unwrap_or_default();
            }
        };
        self.ingest_outcome(
            args.data_dir.as_deref(),
            &outcome,
            args.agent_id.as_deref().unwrap_or_default(),
            args.session_id.as_deref().unwrap_or_default(),
        )
    }

    /// Records a live-authored decision into the `agent_memory` domain
    /// (ADR 0008), with the same rules as `eg write decision`.
    #[tool(description = "Records a decision into the agent_memory domain, \
            as `eg write decision` does: decision_text, rationale_summary, \
            scope, confidence in [0,1], source_handle, and at least one \
            evidence target (codegraph or verification). A decision is an \
            agent claim, never evidence for itself. Under `eg serve` the \
            author comes from the Egregore-Author header. Returns the new \
            record_id. Requires a running local daemon.")]
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the rmcp tool router hands each extractor over by value"
    )]
    pub fn record_decision(
        &self,
        Parameters(mut args): Parameters<RecordDecisionArgs>,
        extensions: Extensions,
    ) -> String {
        match self.served_author(&extensions) {
            Ok(Some(author)) => {
                args.agent_id = Some(author.agent);
                args.session_id = Some(author.session);
            }
            Ok(None) => {}
            Err(payload) => return serde_json::to_string(&payload).unwrap_or_default(),
        }
        let outcome = match record_decision_outcome_from_args(&args) {
            Ok(outcome) => outcome,
            Err(error) => {
                return serde_json::to_string(&provenance_error_payload(&error))
                    .unwrap_or_default();
            }
        };
        self.ingest_outcome(
            args.data_dir.as_deref(),
            &outcome,
            args.agent_id.as_deref().unwrap_or_default(),
            args.session_id.as_deref().unwrap_or_default(),
        )
    }
}

#[tool_handler]
impl ServerHandler for EgregoreMcpServer {
    /// Runs the tool off the async worker threads
    /// ([`run_tool_off_the_workers`]), so a slow call never stops the
    /// server from answering other requests.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let server = self.clone();
        let runtime = tokio::runtime::Handle::current();
        run_tool_off_the_workers(&self.tool_slots, move || {
            let _running = server.idle.as_ref().map(|idle| idle.call());
            let call = ToolCallContext::new(&server, request, context);
            runtime.block_on(Self::tool_router().call(call))
        })
        .await?
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("egregore", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "Egregore knowledge graph tools: ten read-only evidence-query, browse, \
                temporal-lookup, blast-radius, and semantic-search tools plus three \
                write tools, `record_observation`, `record_failure` and \
                `record_decision`, which record evidence-backed agent claims \
                into the `agent_memory` domain (they enforce the same \
                provenance contract as `eg write observation|failure|decision` \
                and can never write into the deterministic codegraph domain). \
                Connect to a running local daemon (`eg daemon`) to query the \
                code-graph, agent observations, and task evidence. \
                `search_code` answers natural-language code questions against \
                the embedded vector index and returns the same ranked \
                matches as `eg query semantic`, including the \
                embedding-provenance envelope and the confidence verdict. \
                `symbol_at` resolves a symbol's state at a Git commit \
                (`eg query symbol --at`), as of a valid-time instant \
                (`eg query symbol --as-of`), or as the store knew it at a \
                transaction-time instant (`eg query symbol --tx-as-of`). \
                All tools return structured JSON with `ok`, `error`, and \
                trust-separated data sections. \
                mcp_contract_version={MCP_CONTRACT_VERSION} (frozen tool I/O \
                contract, issue #194; see docs/schema/mcp.md)."
            ))
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// The records that a `blast_radius` call over `base..head` reads: also the
/// files and symbols of its commits, so it is a full read of its own.
///
/// # Errors
///
/// Returns the `daemon_not_running`, `daemon_stale` or
/// `history_read_over_budget` envelope.
pub(crate) fn range_records(
    stored: Vec<GraphRecord>,
    base: &str,
    head: &str,
) -> Result<Vec<GraphRecord>, Value> {
    let budget = crate::cli::history_window::DEFAULT_HISTORY_BUDGET;
    range_view(stored, base, head, budget).map_err(|emitted| {
        json!({
            "ok": false,
            "error": {
                "code": "history_read_over_budget",
                "emitted": emitted,
                "budget": budget,
                "message": "the range rebuilds more records than one read may hold; \
                            give a shorter range",
            },
        })
    })
}

/// Builds the `blast_radius` tool payload from an in-memory record set.
///
/// The same renderer serves `eg query blast-radius`, so the CLI and MCP
/// answers agree byte for byte. Exactly one of `handle` / `range` must be
/// given; otherwise the answer is a `missing_argument` or
/// `unsupported_combination` error envelope.
#[must_use]
pub fn tool_blast_radius_from_records(
    records: &[GraphRecord],
    handle: Option<&str>,
    range: Option<&str>,
    depth: Option<u64>,
    repo: Option<&str>,
) -> Value {
    use crate::cli::blast_radius::{
        BlastOptions, BlastSelector, blast_radius_payload, parse_range,
    };
    let handle = handle.filter(|h| !h.is_empty());
    let range = range.filter(|r| !r.is_empty());
    let selector = match (handle, range) {
        (Some(handle), None) => BlastSelector::Handle(handle),
        (None, Some(range)) => match parse_range(range) {
            Some((base, head)) => BlastSelector::Range { base, head },
            None => {
                return json!({
                    "ok": false,
                    "error": { "code": "malformed_range", "message": "range takes BASE..HEAD" },
                });
            }
        },
        (None, None) => return missing_argument_error("handle"),
        (Some(_), Some(_)) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "unsupported_combination",
                    "message": "give exactly one of handle or range",
                },
            });
        }
    };
    let index = query::RepositoryIndex::build(records);
    let scope = match repo {
        None => None,
        Some(selector) => match index.resolve_selector(selector) {
            Ok(id) => Some(id.to_owned()),
            Err(err) => {
                return json!({
                    "ok": false,
                    "error": { "code": err.code(), "selector": selector },
                });
            }
        },
    };
    let depth = depth.map_or(query::BLAST_RADIUS_DEFAULT_DEPTH, |d| {
        usize::try_from(d).unwrap_or(query::BLAST_RADIUS_MAX_DEPTH)
    });
    let (payload, _code) = blast_radius_payload(
        records,
        &index,
        selector,
        BlastOptions {
            depth,
            repo_scope: scope.as_deref(),
            at_head: false,
            all_history: false,
        },
    );
    payload
}

/// Starts the MCP stdio server using the rmcp transport layer.
///
/// Blocks until the client disconnects. All MCP JSON-RPC 2.0 framing,
/// initialize, ping, tools/list, and tools/call routing is handled by rmcp.
///
/// # Errors
///
/// Returns an error if the tokio runtime cannot be created or if the
/// transport encounters an unrecoverable IO error.
pub fn run_stdio(default_data_dir: &Path) -> anyhow::Result<()> {
    run_stdio_with_repo_path(default_data_dir, None)
}

/// Starts the MCP stdio server with freshness verdicts read against
/// `default_repo_path` when a call names no `repo_path` (`eg mcp
/// --repo-path`). With `None` this is [`run_stdio`].
///
/// # Errors
///
/// Returns an error if the tokio runtime cannot be created or if the
/// transport encounters an unrecoverable IO error.
pub fn run_stdio_with_repo_path(
    default_data_dir: &Path,
    default_repo_path: Option<&Path>,
) -> anyhow::Result<()> {
    let server = EgregoreMcpServer::new(default_data_dir.to_path_buf()).release_records_when_idle();
    let server = match default_repo_path {
        Some(repo_path) => server.with_repo_path(repo_path.to_path_buf()),
        None => server,
    };
    let rt = tokio::runtime::Runtime::new().context("failed to create tokio runtime")?;
    rt.block_on(async move {
        server
            .serve(rmcp::transport::stdio())
            .await
            .context("MCP transport error")?
            .waiting()
            .await
            .map(|_| ())
            .context("MCP server error")
    })
}

/// Builds a structured store-inspection summary from a record slice.
///
/// Used by the `inspect_store` tool after fetching records from the daemon, and
/// directly by tests that supply a fixture slice.
///
/// The `snapshot_timestamp` field is forwarded verbatim; pass an RFC 3339 string.
///
/// The returned payload does NOT include the `freshness` object — the tool
/// method stamps it via [`stamp_freshness_on_payload`] once the working-tree
/// comparison path (`repo_path`) is known.
#[must_use]
pub fn tool_inspect_store_from_records(
    records: &[GraphRecord],
    unknown_versions: &[UnknownSchemaVersion],
    snapshot_timestamp: &str,
) -> Value {
    let mut summary = StoreSummary::default();
    for record in records {
        summary.add(record);
    }
    summary.finish(unknown_versions, snapshot_timestamp)
}

/// The counts of [`tool_inspect_store_from_records`], taken one record at a
/// time, so the reader of a large store holds none of them.
#[derive(Debug, Default)]
pub(crate) struct StoreSummary {
    total: usize,
    nodes: usize,
    edges: usize,
    tombstones: usize,
    diagnostics: usize,
    schema_versions: BTreeMap<String, usize>,
    unknown_schema_versions: BTreeMap<String, usize>,
    domain_counts: BTreeMap<&'static str, BTreeMap<String, usize>>,
    repositories: Vec<Value>,
}

impl StoreSummary {
    fn add_unknown(&mut self, unknown: &UnknownSchemaVersion) {
        self.total += 1;
        let version = &unknown.version;
        let key = format!("{}:{}:{}", version.domain, version.kind, version.version);
        *self.unknown_schema_versions.entry(key).or_default() += 1;
    }

    pub(crate) fn add(&mut self, record: &GraphRecord) {
        if let Err(unknown) = validate_record_version(record) {
            self.add_unknown(&unknown);
            return;
        }
        self.total += 1;

        let rv = record_version(record);
        let sv_key = format!("{}:{}:{}", rv.domain, rv.kind, rv.version);
        *self.schema_versions.entry(sv_key).or_default() += 1;

        let category = domain_category(&rv.domain);
        let kind_key = format!("{} v{}", rv.kind, rv.version);
        *self
            .domain_counts
            .entry(category)
            .or_default()
            .entry(kind_key)
            .or_default() += 1;

        match record {
            GraphRecord::Node {
                kind,
                id,
                repository_identity,
                ..
            } => {
                self.nodes += 1;
                if *kind == NodeKind::Diagnostic {
                    self.diagnostics += 1;
                }
                if *kind == NodeKind::Repository {
                    let identity_summary = repository_identity.as_deref().map_or_else(
                        || "unknown".to_owned(),
                        |p| {
                            use crate::ir::IdentitySource;
                            let source_str = match p.identity_source {
                                IdentitySource::Remote => "remote",
                                IdentitySource::LocalRootCommit => "local_root_commit",
                                IdentitySource::LocalPath => "local_path",
                                IdentitySource::OperatorOverride => "operator_override",
                            };
                            let canonical = p
                                .remote_url
                                .as_deref()
                                .or(p.root_commit_sha.as_deref())
                                .or(p.canonical_path.as_deref())
                                .unwrap_or(p.basename.as_str());
                            format!("{source_str}: {canonical}")
                        },
                    );
                    self.repositories
                        .push(json!({ "id": id, "identity_summary": identity_summary }));
                }
            }
            GraphRecord::Edge { .. } => self.edges += 1,
            GraphRecord::Tombstone { .. } => self.tombstones += 1,
        }
    }

    /// The payload, with the records of `unknown_versions` counted too.
    pub(crate) fn finish(
        mut self,
        unknown_versions: &[UnknownSchemaVersion],
        snapshot_timestamp: &str,
    ) -> Value {
        for unknown in unknown_versions {
            self.add_unknown(unknown);
        }
        // The store gives its nodes in no fixed order.
        self.repositories
            .sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        json!({
            "ok": true,
            "snapshot_timestamp": snapshot_timestamp,
            "records": self.total,
            "nodes": self.nodes,
            "edges": self.edges,
            "tombstones": self.tombstones,
            "diagnostics": self.diagnostics,
            "domain_counts": self.domain_counts,
            "schema_versions": self.schema_versions,
            "unknown_schema_versions": self.unknown_schema_versions,
            "repositories": self.repositories,
        })
    }
}

/// Builds an evidence-backed symbol context for a record slice.
///
/// Returns domain-separated sections: `source_facts` (deterministic code-graph),
/// `observations` (agent-authored — never treat as source truth), `decisions`
/// (agent-authored decisions with rationale — evidence-backed judgments, never
/// deterministic source truth), `project_state`
/// (tasks/ACs), `artifacts`, `verification_evidence`, and `drift_history`
/// (issue #108's `SemanticDrift` rows, resolved to the same citable
/// `repo_relative_path`/`span` handle the CLI and daemon render).
///
/// The section a record lands in is its DOMAIN, which is not the same thing as
/// how far it should be trusted — an `observations` row may be an unverified
/// guess, one backed by a passing verification record, or one since
/// contradicted. Every returned record therefore also carries a derived `trust`
/// class (issue #114) from the same closed vocabulary the CLI and daemon use;
/// see `crate::query::TrustClass` and `docs/cli/query.md`.
///
/// Returns `{"ok":false,"error":{"code":"no_match"}}` when the symbol is absent,
/// and `{"ok":false,"error":{"code":"ambiguous_symbol","candidates":[...]}}`
/// when the name resolves to more than one distinct symbol identity (issue
/// #192) — the identities are enumerated, never merged. Output ordering is
/// deterministic (sorted by record ID within each section).
#[must_use]
pub fn tool_symbol_context_from_records(records: &[GraphRecord], symbol_name: &str) -> Value {
    tool_symbol_context_from_records_with_candidate(records, symbol_name, None)
}

/// Builds an evidence-backed symbol context for a record slice, with an
/// optional disambiguation selector (issue #192).
///
/// When `candidate` is `Some`, it selects exactly one symbol — either a
/// stable `record_id` or a `file:span` handle (`path:start_line-end_line`)
/// from a previous `ambiguous_symbol` response — and the context is anchored
/// on that symbol alone via [`query::record_context`]. An unresolvable
/// selector is a `no_match`, never a guess.
///
/// When `candidate` is `None`, the name is resolved with
/// [`query::symbol_context`]: a name shared by distinct identities returns
/// the `ambiguous_symbol` disambiguation error instead of a blended answer.
///
/// The answer is about the code at `HEAD`, as `eg query context` gives it:
/// `records` may hold deleted code and old versions, and those are absent
/// here ([`query::current_state_view`], issue #756).
#[must_use]
pub fn tool_symbol_context_from_records_with_candidate(
    records: &[GraphRecord],
    symbol_name: &str,
    candidate: Option<&str>,
) -> Value {
    // Which domains the store holds is a fact about all of it.
    let coverage = query::StoreCoverage::from_records(records);
    let view = query::current_state_view(records, &query::RepositoryIndex::build(records));
    let stored = records;
    let records: &[GraphRecord] = &view;

    // Disambiguated re-query: anchor on exactly one symbol identity.
    if let Some(selector) = candidate {
        let anchor = records
            .iter()
            .find(|r| {
                r.id() == selector
                    && matches!(
                        r,
                        GraphRecord::Node {
                            kind: NodeKind::Symbol,
                            ..
                        }
                    )
            })
            .or_else(|| query::resolve_symbol_file_span_handle(records, selector));
        let Some(anchor) = anchor else {
            return symbol_miss(stored, "candidate", selector);
        };
        let ctx = query::record_context(records, anchor.id());
        if ctx.is_no_match() {
            return symbol_miss(stored, "candidate", selector);
        }
        let name = match anchor {
            GraphRecord::Node { name: Some(n), .. } => n.as_str(),
            _ => selector,
        };
        return symbol_context_payload(records, &ctx, name, coverage);
    }

    let ctx = query::symbol_context(records, symbol_name);

    // Issue #192: a name shared by distinct symbols is reported, never merged.
    // The error code is the symbol-domain analogue of `task_evidence`'s
    // `ambiguous_handle`.
    if ctx.is_ambiguous() {
        let candidates: Vec<Value> = ctx
            .candidates
            .iter()
            .map(|c| {
                json!({
                    "record_id": c.record_id,
                    "symbol_name": c.symbol_name,
                    "repo_relative_path": c.repo_relative_path,
                    "span": c.span,
                    "file_span_handle": c.file_span_handle(),
                })
            })
            .collect();
        return json!({
            "ok": false,
            "error": {
                "code": "ambiguous_symbol",
                "symbol_name": symbol_name,
                "message": "the name matches more than one distinct symbol; pass one candidate's record_id or file:span handle as `candidate`",
                "candidates": candidates,
            }
        });
    }

    if ctx.is_no_match() {
        return symbol_miss(stored, "symbol_name", symbol_name);
    }

    symbol_context_payload(records, &ctx, symbol_name, coverage)
}

/// The `no_match` of `symbol_context` for the `handle` in the field `key`.
fn symbol_miss(stored: &[GraphRecord], key: &str, handle: &str) -> Value {
    let mut payload = json!({ "ok": false, "error": { "code": "no_match", key: handle } });
    tell_deleted_code(
        &mut payload,
        stored,
        &[],
        handle,
        query::HandleScope::Symbols,
    );
    payload
}

/// Names the deleted code behind a refusal in `error.deleted`, so that a
/// handle to code that is gone does not read as one that never was.
///
/// `stored` is what the answer was read from, before the cut to `HEAD`.
/// `retired` holds the retired code nodes that a store read leaves out.
pub(crate) fn tell_deleted_code(
    payload: &mut Value,
    stored: &[GraphRecord],
    retired: &[GraphRecord],
    handle: &str,
    scope: query::HandleScope,
) {
    let index = query::RepositoryIndex::build(stored);
    let deleted = query::deleted_code_of_handle(stored, retired, handle, scope, &index);
    query::add_deleted_code(payload, &deleted);
}

/// Whether `payload` refuses a handle and names no deleted code.
pub(crate) fn is_bare_miss(payload: &Value) -> bool {
    let error = &payload["error"];
    matches!(error["code"].as_str(), Some("no_match" | "stale_handle"))
        && error["deleted"].is_null()
}

/// Renders the `ok:true` symbol-context payload from a resolved
/// [`query::SymbolContext`], shared by the name-recall and the disambiguated
/// re-query paths so both lanes emit the identical envelope shape.
fn symbol_context_payload(
    records: &[GraphRecord],
    ctx: &query::SymbolContext<'_>,
    symbol_name: &str,
    coverage: query::StoreCoverage,
) -> Value {
    let trust = query::TrustIndex::build(records);

    let source_facts: Vec<Value> = ctx
        .source_facts
        .iter()
        .filter_map(|r| record_to_source_fact(r, &trust))
        .collect();
    let observations: Vec<Value> = ctx
        .observations
        .iter()
        .filter_map(|r| record_to_observation(r, &trust))
        .collect();
    // Section contract (issue #191): decisions surface in their own
    // section and never in `observations`.
    let decisions: Vec<Value> = ctx
        .decisions
        .iter()
        .filter_map(|r| record_to_decision(r, records, &trust))
        .collect();
    let project_state: Vec<Value> = ctx
        .project_state
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let artifacts: Vec<Value> = ctx
        .artifacts
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let verification_evidence: Vec<Value> = ctx
        .verification_evidence
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let topology_edges: Vec<Value> = ctx
        .topology_edges
        .iter()
        .filter_map(|r| record_to_topology_edge(r, &trust))
        .collect();
    let resolved_drift_targets = query::resolve_drift_targets(records, &ctx.drift_history);
    let drift_history: Vec<Value> = ctx
        .drift_history
        .iter()
        .zip(resolved_drift_targets)
        .filter_map(|(r, resolved)| record_to_drift(r, resolved, &trust))
        .collect();
    let unresolved: Vec<Value> = ctx.unresolved.iter().map(unresolved_to_json).collect();
    // Issue #169: fold active approved policy into the twin MCP surface, same
    // contract as the CLI — always present (possibly empty), authorization
    // cited via the approval-decision handle.
    let policy: Vec<Value> = ctx
        .policy
        .iter()
        .map(|p| {
            json!({
                "record_id": p.record_id(),
                "kind": p.kind.as_str(),
                "body": p.body,
                "approval_decision_id": p.approval_decision_id,
                "active_from": p.active_from,
                "status": p.status.as_str(),
                "trust": trust.classify(p.record).as_str(),
                "scope": {
                    "repo": p.scope.repo,
                    "path_glob": p.scope.path_glob,
                    "language": p.scope.language,
                    "lifecycle_phase": p.scope.lifecycle_phase,
                },
            })
        })
        .collect();

    json!({
        "ok": true,
        "symbol_name": symbol_name,
        "source_facts": source_facts,
        "topology_edges": topology_edges,
        "observations": observations,
        "decisions": decisions,
        "project_state": project_state,
        "artifacts": artifacts,
        "verification_evidence": verification_evidence,
        "drift_history": drift_history,
        "unresolved": unresolved,
        "policy": policy,
        // Issue #196: store-level domain presence, read from the records
        // before the cut to `HEAD`.
        "store_coverage": coverage,
    })
}

/// Builds an evidence-backed task context for a record slice.
///
/// Accepts a canonical task ID, GitHub URL, GitHub short handle, or local JSONL handle.
/// Returns trust-separated sections.
///
/// Error codes:
/// - `no_match` — no task with the given handle exists
/// - `ambiguous_handle` — the handle matched more than one task
/// - `unsupported_handle` — the handle format is unrecognized
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn tool_task_evidence_from_records(records: &[GraphRecord], id_or_handle: &str) -> Value {
    let resolved_ids = match query::resolve_task_ids(records, id_or_handle) {
        Ok(ids) => ids,
        Err(query::TaskResolveError::Ambiguous { handle, candidates }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "ambiguous_handle",
                    "handle": handle,
                    "candidates": candidates,
                }
            });
        }
        Err(query::TaskResolveError::Unsupported { handle, message }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "unsupported_handle",
                    "handle": handle,
                    "message": message,
                }
            });
        }
    };

    let Some(task_id) = resolved_ids.iter().next() else {
        return json!({
            "ok": false,
            "error": { "code": "no_match", "id_or_handle": id_or_handle }
        });
    };
    let ctx = query::task_evidence_context(records, task_id);

    if ctx.is_no_match() {
        return json!({
            "ok": false,
            "error": { "code": "no_match", "id_or_handle": id_or_handle }
        });
    }

    let trust = query::TrustIndex::build(records);

    let tasks: Vec<Value> = ctx
        .tasks
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let acceptance_criteria: Vec<Value> = ctx
        .acceptance_criteria
        .iter()
        .filter_map(|r| {
            let mut item = record_to_linked_item(r, &trust)?;
            if item["status"].as_str() == Some("verified") {
                let GraphRecord::Node {
                    verification_link_id,
                    ..
                } = r
                else {
                    return Some(item);
                };
                let ver_id = verification_link_id.as_deref().or_else(|| {
                    records.iter().find_map(|edge| {
                        if let GraphRecord::Edge {
                            label: EdgeLabel::ClosesAcceptanceCriterion,
                            source,
                            target,
                            ..
                        } = edge
                        {
                            if source == r.id() {
                                Some(target.as_str())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                });
                if let Some(ver) = ver_id
                    .and_then(|vid| records.iter().find(|c| c.id() == vid))
                    .and_then(|r| record_to_linked_item(r, &trust))
                {
                    item["verification_record"] = ver;
                }
            }
            Some(item)
        })
        .collect();

    let (corpus_mode, ..) = query::disclose_corpus(records, query::CorpusMode::HeadAnchored);
    // Reuses the index built above: each build scans the whole graph and
    // allocates the node/edge/tombstone maps plus a temporal resolver, so a
    // second one would double that cost per request for no benefit.
    let source_facts: Vec<Value> = query::task_code_facts(
        records,
        &[],
        &ctx.cited_code,
        &query::RepositoryIndex::build(records),
        corpus_mode,
    )
    .iter()
    .filter_map(|fact| {
        let mut row = record_to_source_fact(fact.record, &trust)?;
        fact.mark(&mut row);
        Some(row)
    })
    .collect();
    let observations: Vec<Value> = ctx
        .observations
        .iter()
        .filter_map(|r| record_to_observation(r, &trust))
        .collect();
    // Section contract (issue #191): decisions surface in their own
    // section and never in `observations`.
    let decisions: Vec<Value> = ctx
        .decisions
        .iter()
        .filter_map(|r| record_to_decision(r, records, &trust))
        .collect();
    let artifacts: Vec<Value> = ctx
        .artifacts
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let verification_evidence: Vec<Value> = ctx
        .verification_evidence
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let reviews: Vec<Value> = ctx
        .reviews
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let external_links: Vec<Value> = ctx
        .external_links
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let unresolved: Vec<Value> = ctx.unresolved.iter().map(unresolved_to_json).collect();

    json!({
        "ok": true,
        "task_id": task_id,
        "corpus_mode": corpus_mode.as_str(),
        "tasks": tasks,
        "acceptance_criteria": acceptance_criteria,
        "source_facts": source_facts,
        "observations": observations,
        "decisions": decisions,
        "artifacts": artifacts,
        "verification_evidence": verification_evidence,
        "reviews": reviews,
        "external_links": external_links,
        "unresolved": unresolved,
        // Issue #196: store-level domain presence; see the symbol twin.
        "store_coverage": crate::query::StoreCoverage::from_records(records),
    })
}

/// Builds a prior-failed-attempt history for a record slice (issue #188).
///
/// Resolves `handle` through the same documented order as `eg query failures`
/// (canonical code record ID → task/task-source handle → repo-relative file
/// path → exact symbol name → source/provenance handle) and returns the same
/// trust-separated sections: `runtime_failures` (trust
/// `verification_evidence`), `agent_failures` (trust `agent_authored`), and
/// `superseding_successes` (later passing verifications, which never hide the
/// older failures), plus the reached `patch_artifacts` and stable
/// `diagnostics`.
///
/// Every failure row carries a stable `record_id`/evidence handle and a
/// read-time `resolution_status` (`still_failing` | `since_resolved`).
/// Sections are canonically ordered oldest-first, so identical stores yield
/// byte-identical output.
///
/// Error codes (the same distinctions as the CLI exit codes, never a silent
/// empty success):
/// - `unsupported_handle` — malformed handle, same inputs the CLI rejects at exit 1
/// - `ambiguous_handle` — cross-repository collision, with a `candidates` list
/// - `no_match` — handle resolved to nothing live, same inputs the CLI rejects at exit 2
/// - `stale_handle` — handle named only tombstoned records
///
/// A resolved target with no recorded failures is NOT an error: it returns
/// `ok: true` with empty sections and a `safety_note`, because absence of
/// recorded failure is not evidence of safety and no failure cause is ever
/// inferred from the answer.
///
/// Rows reuse the CLI's redaction-safe serializers — no raw transcript text,
/// command stdout/stderr, or patch hunks appear anywhere; only hashes,
/// handles, bounded summaries, and redaction markers.
///
/// A handle names the code at `HEAD`, as in `eg query failures`: `records` may
/// hold deleted code and old versions, and those are absent here
/// ([`query::current_state_view`], issue #756).
#[must_use]
pub fn tool_failure_history_from_records(records: &[GraphRecord], handle: &str) -> Value {
    let repo_index = query::RepositoryIndex::build(records);
    let view = query::current_state_view(records, &repo_index);
    let stored = records;
    let records: &[GraphRecord] = &view;
    let target = match query::resolve_failure_handle(records, handle, &repo_index, None) {
        Ok(target) => target,
        Err(query::FailureHandleError::Ambiguous { handle, candidates }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "ambiguous_handle",
                    "handle": handle,
                    "candidates": candidates,
                }
            });
        }
        Err(query::FailureHandleError::Unsupported { handle, message }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "unsupported_handle",
                    "handle": handle,
                    "message": message,
                }
            });
        }
    };

    // A handle that resolved to nothing live in the store is a structured
    // no-match (or a stale handle when it named a tombstoned record). This is
    // distinct from a resolved target that simply has no recorded failures,
    // which is a genuine ok:true empty answer below (AC4).
    if target.is_empty() {
        let code = if target.stale {
            "stale_handle"
        } else {
            "no_match"
        };
        let mut payload = json!({
            "ok": false,
            "error": { "code": code, "handle": handle },
        });
        tell_deleted_code(
            &mut payload,
            stored,
            &[],
            handle,
            query::HandleScope::AnyCode,
        );
        return payload;
    }

    let ctx = query::failure_history_context(records, &target);

    // The CLI's redaction-safe serializers (issue #188, AC6): every row
    // carries only record IDs, hashes, handles, spans, and redaction
    // markers — never raw payloads.
    let runtime_failures: Vec<Value> = ctx
        .runtime_failures
        .iter()
        .map(|attempt| {
            serde_json::to_value(crate::cli::failure_attempt_json(attempt)).unwrap_or(Value::Null)
        })
        .collect();
    let agent_failures: Vec<Value> = ctx
        .agent_failures
        .iter()
        .map(|attempt| {
            serde_json::to_value(crate::cli::failure_attempt_json(attempt)).unwrap_or(Value::Null)
        })
        .collect();
    let superseding_successes: Vec<Value> = ctx
        .superseding_successes
        .iter()
        .map(|item| serde_json::to_value(crate::cli::audit_item(item)).unwrap_or(Value::Null))
        .collect();
    let patch_artifacts: Vec<Value> = ctx
        .patch_artifacts
        .iter()
        .map(|item| serde_json::to_value(crate::cli::audit_item(item)).unwrap_or(Value::Null))
        .collect();
    let diagnostics: Vec<Value> = ctx
        .diagnostics
        .iter()
        .map(|diag| {
            let mut obj = serde_json::Map::new();
            obj.insert("code".to_owned(), json!(diag.code));
            obj.insert("source_record_id".to_owned(), json!(diag.source_record_id));
            obj.insert("target_handle".to_owned(), json!(diag.target_handle));
            if !diag.relation.is_empty() {
                obj.insert("relation".to_owned(), json!(diag.relation));
            }
            if !diag.target_domain.is_empty() {
                obj.insert("target_domain".to_owned(), json!(diag.target_domain));
            }
            Value::Object(obj)
        })
        .collect();

    json!({
        "ok": true,
        "handle": handle,
        "target_type": ctx.target_kind,
        "target_ids": ctx.target_ids,
        "runtime_failures": runtime_failures,
        "agent_failures": agent_failures,
        "superseding_successes": superseding_successes,
        "patch_artifacts": patch_artifacts,
        "diagnostics": diagnostics,
        // AC4: absence of recorded failure is not evidence of safety, and no
        // failure cause is ever inferred — the answer states the limit.
        "safety_note": "No failure cause is inferred from this answer. A target with no recorded failures may still be unsafe: absence of recorded failure is not evidence of safety.",
    })
}

// ── Temporal symbol lookup (issue #181) ──────────────────────────────────────

/// The validated temporal selector for [`tool_symbol_at_from_records`].
///
/// Built by [`resolve_symbol_at_selector`], which enforces the
/// exactly-one-selector rule before any daemon contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolAtSelector<'a> {
    /// A Git commit: full SHA or unique prefix, as supplied by the caller.
    Commit(&'a str),
    /// An RFC 3339 valid-time instant, as supplied by the caller.
    AsOf(&'a str),
    /// An RFC 3339 transaction-time instant (`tx_as_of`), optionally paired
    /// with an RFC 3339 valid-time instant (`as_of`) for the bitemporal view,
    /// both as supplied by the caller (trimmed).
    TxAsOf {
        /// The transaction-time instant: what the store knew then.
        tx_as_of: &'a str,
        /// The optional valid-time instant: what was true then.
        valid_time: Option<&'a str>,
    },
}

/// Validates the temporal selector triple for `symbol_at`.
///
/// Without `tx_as_of`, exactly one of `commit` / `as_of` must be present
/// (blank strings count as absent); supplying both — or neither — is a
/// `bad_request` parameter error.
///
/// With `tx_as_of`, the rules mirror `eg query symbol --tx-as-of`: `commit`
/// is refused as `unsupported_combination` (a commit keys the valid-time axis
/// to Git, which the transaction-time view does not take), `as_of` is the
/// optional valid-time axis of the bitemporal view, and neither selector is
/// needed. A malformed instant is rejected with `invalid_timestamp`, naming
/// the offending `field`, using the same message text as the CLI diagnostic.
///
/// Pure: performs no I/O, so the tool method validates arguments before
/// discovering the daemon.
///
/// # Errors
///
/// Returns the `unsupported_combination` envelope for `commit` +
/// `tx_as_of`, the `bad_request` envelope when both or neither of `commit` /
/// `as_of` is supplied without `tx_as_of`, and the `invalid_timestamp`
/// envelope when `tx_as_of` or `as_of` is not valid RFC 3339.
pub fn resolve_symbol_at_selector<'a>(
    commit: Option<&'a str>,
    as_of: Option<&'a str>,
    tx_as_of: Option<&'a str>,
) -> Result<SymbolAtSelector<'a>, Value> {
    let commit = commit.map(str::trim).filter(|s| !s.is_empty());
    let as_of = as_of.map(str::trim).filter(|s| !s.is_empty());
    if let Some(tx) = tx_as_of.map(str::trim).filter(|s| !s.is_empty()) {
        if commit.is_some() {
            return Err(symbol_at_error(
                "unsupported_combination",
                "`commit` cannot be combined with `tx_as_of`; use `as_of` for the valid-time \
                 axis alongside `tx_as_of`",
            ));
        }
        if let Err(e) = chrono::DateTime::parse_from_rfc3339(tx) {
            return Err(symbol_at_timestamp_error(
                "tx_as_of",
                &format!(
                    "invalid --tx-as-of timestamp '{}': {e}",
                    crate::embeddings::bounded_identity_field(tx)
                ),
            ));
        }
        if let Some(vt) = as_of
            && let Err(e) = chrono::DateTime::parse_from_rfc3339(vt)
        {
            return Err(symbol_at_timestamp_error(
                "as_of",
                &format!(
                    "invalid --as-of timestamp '{}': {e}",
                    crate::embeddings::bounded_identity_field(vt)
                ),
            ));
        }
        return Ok(SymbolAtSelector::TxAsOf {
            tx_as_of: tx,
            valid_time: as_of,
        });
    }
    match (commit, as_of) {
        (Some(prefix), None) => Ok(SymbolAtSelector::Commit(prefix)),
        (None, Some(instant)) => match chrono::DateTime::parse_from_rfc3339(instant) {
            Ok(_) => Ok(SymbolAtSelector::AsOf(instant)),
            Err(e) => Err(symbol_at_error(
                "invalid_timestamp",
                &format!("invalid --as-of timestamp '{instant}': {e}"),
            )),
        },
        (Some(_), Some(_)) => Err(symbol_at_error(
            "bad_request",
            "exactly one temporal selector is required: pass `commit` or `as_of`, not both",
        )),
        (None, None) => Err(symbol_at_error(
            "bad_request",
            "exactly one temporal selector is required: pass `commit` (full SHA or unique \
             prefix), `as_of` (RFC 3339 instant), or `tx_as_of` (RFC 3339 instant)",
        )),
    }
}

/// The `invalid_timestamp` envelope for a transaction-time call, naming the
/// offending argument in `field`.
#[must_use]
fn symbol_at_timestamp_error(field: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "error": { "code": "invalid_timestamp", "field": field, "message": message }
    })
}

/// Builds a `symbol_at` error envelope sharing the frozen error shape.
#[must_use]
fn symbol_at_error(code: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "error": { "code": code, "message": message }
    })
}

/// Runs the `symbol_at` temporal lookup over a record slice.
///
/// Mirrors the `eg query symbol --at/--as-of` lanes: the commit path reuses
/// the CLI's distinct-prefix ambiguity scan
/// ([`crate::cli::temporal_commit_if_prefix`]) plus
/// [`query::symbols_at_commit`]; the as-of path reuses
/// [`query::symbols_as_of_valid_time_per_symbol`]; the transaction-time path
/// reuses [`query::symbol_as_of_transaction_time`] (pass the
/// history-inclusive record set, superseded versions kept, as
/// `eg query symbol --tx-as-of` reads it). A same-name collision across
/// repositories yields `ambiguous_repository` instead of an implicit pick
/// (issue #67); an ambiguous commit prefix yields `ambiguous_commit_prefix`;
/// a miss yields `no_match`.
///
/// Within one repository, a name shared by two or more distinct symbol
/// identities in view is `ambiguous_symbol` listing the candidates (ADR 0007,
/// via [`query::select_single_identity`]) — never the first one. `candidate`
/// (a record ID or `path:start_line-end_line` handle) selects one identity;
/// a selector naming none is `no_match`.
///
/// The success payload carries the citable row — `record_id`, `name`,
/// `kind`, `repo_relative_path`, `span`, `git_commit`, `valid_time` — whose
/// CLI-emitted fields are byte-equal to `eg query symbol --at/--as-of` for
/// the same store and inputs. Only bounded citation handles are returned;
/// no raw source text (redaction-safe).
///
/// Pure: performs no I/O.
#[must_use]
pub fn tool_symbol_at_from_records(
    records: &[GraphRecord],
    symbol_name: &str,
    selector: SymbolAtSelector<'_>,
    candidate: Option<&str>,
) -> Value {
    let index = query::RepositoryIndex::build(records);
    let candidate = candidate.map(str::trim).filter(|s| !s.is_empty());
    let versions = match selector {
        SymbolAtSelector::Commit(prefix) => {
            match commit_versions_at(records, &index, symbol_name, prefix) {
                Ok(versions) => versions,
                Err(payload) => return payload,
            }
        }
        SymbolAtSelector::AsOf(instant) => {
            match as_of_versions_at(records, &index, symbol_name, instant) {
                Ok(versions) => versions,
                Err(payload) => return payload,
            }
        }
        SymbolAtSelector::TxAsOf {
            tx_as_of,
            valid_time,
        } => {
            return symbol_at_tx_from_records(
                records,
                &index,
                symbol_name,
                tx_as_of,
                valid_time,
                candidate,
            );
        }
    };
    let record = match query::select_single_identity(versions, candidate) {
        query::SingleIdentity::One(record) => record,
        query::SingleIdentity::Ambiguous(rows) => {
            return ambiguous_symbol_error(symbol_name, &rows);
        }
        query::SingleIdentity::NoCandidate => {
            return candidate_no_match(symbol_name, candidate);
        }
    };
    let Some(row) = symbol_at_row(record) else {
        return symbol_at_no_match(
            symbol_name,
            &format!("no match found for symbol `{symbol_name}`"),
        );
    };
    let (kind, value) = match selector {
        SymbolAtSelector::Commit(prefix) => ("commit", prefix),
        SymbolAtSelector::AsOf(instant) => ("as_of", instant),
        SymbolAtSelector::TxAsOf { tx_as_of, .. } => ("tx_as_of", tx_as_of),
    };
    json!({
        "ok": true,
        "symbol_name": symbol_name,
        "selector": { "kind": kind, "value": value },
        "symbol": row,
    })
}

/// [`tool_symbol_at_from_records`] over a store as it is stored, for a commit
/// or an instant: the versions of the symbol at those commits are rebuilt
/// first. Also returns the records of the view.
pub(crate) fn tool_symbol_at_from_stored(
    stored: Vec<GraphRecord>,
    symbol_name: &str,
    selector: SymbolAtSelector<'_>,
    candidate: Option<&str>,
) -> (Value, Vec<GraphRecord>) {
    let commits = match selector {
        SymbolAtSelector::Commit(prefix) => {
            Some(CommitFilter::Pinned(vec![prefix.to_ascii_lowercase()]))
        }
        // The tool itself reports an instant that does not parse.
        SymbolAtSelector::AsOf(instant) => {
            crate::history_delta::unix_seconds(instant).map(CommitFilter::AsOf)
        }
        SymbolAtSelector::TxAsOf { .. } => None,
    };
    let records = match commits {
        Some(commits) => symbol_view(stored, symbol_name, commits),
        None => current_view(stored),
    };
    let payload = tool_symbol_at_from_records(&records, symbol_name, selector, candidate);
    (payload, records)
}

/// The `symbol_at` transaction-time view over a record slice: the store as
/// it knew `symbol_name` at `tx_as_of`, optionally narrowed to the version
/// valid at `valid_time` (the bitemporal view).
///
/// `records` must be the history-inclusive set (superseded versions kept),
/// as `eg query symbol --tx-as-of` reads it. Reuses
/// [`query::symbol_as_of_transaction_time`], so the selected versions and
/// diagnostics are the CLI's. Tombstones are ignored on this axis: a symbol
/// deleted after `tx_as_of` is still answered, because the store knew it
/// then.
///
/// Pure: performs no I/O.
fn symbol_at_tx_from_records(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    symbol_name: &str,
    tx_as_of: &str,
    valid_time: Option<&str>,
    candidate: Option<&str>,
) -> Value {
    let result = match query::symbol_as_of_transaction_time(
        records,
        symbol_name,
        tx_as_of,
        valid_time,
        None,
    ) {
        Ok(result) => result,
        Err(err) => {
            return symbol_at_timestamp_error("tx_as_of", &err.message);
        }
    };
    let rows: Vec<Value> = result
        .records
        .iter()
        .filter_map(|record| {
            let mut row = symbol_at_row(record)?;
            row["transaction_time"] = json!(query::record_transaction_time(record));
            if let Some(repo) = index.owner_of(record.id()) {
                row["repository_id"] = json!(repo);
            }
            Some(row)
        })
        .collect();
    let diagnostics: Vec<Value> = result
        .diagnostics
        .iter()
        .map(|d| json!({ "code": d.code, "message": d.message }))
        .collect();
    shape_symbol_at_tx(
        symbol_name,
        tx_as_of,
        valid_time,
        candidate,
        rows,
        diagnostics,
    )
}

/// Runs the `symbol_at` transaction-time view through the daemon's
/// `symbol_by_name` verb with `as_of.transaction_time` (and
/// `as_of.valid_time` for the bitemporal view): the same lane as
/// `eg query symbol --tx-as-of --daemon`, which reads the history-inclusive
/// store under the daemon's read lock.
///
/// A daemon rejection keeps its stable code; any other failure is the
/// `daemon_not_running` / `daemon_stale` envelope. Performs daemon I/O.
fn symbol_at_tx_via_daemon(
    client: &DaemonClient,
    symbol_name: &str,
    tx_as_of: &str,
    valid_time: Option<&str>,
    candidate: Option<&str>,
) -> Value {
    let mut as_of = json!({ "transaction_time": tx_as_of });
    if let Some(vt) = valid_time {
        as_of["valid_time"] = json!(vt);
    }
    let result = match client.query_verb_raw_with_as_of(
        "symbol_by_name",
        &json!({ "name": symbol_name }),
        Some(&as_of),
    ) {
        Ok(result) => result,
        Err(e) => {
            if let Some(rejection) = e.downcast_ref::<DaemonQueryRejection>() {
                return symbol_at_error(&rejection.code, &rejection.message);
            }
            return daemon_error(&e.to_string());
        }
    };
    tool_symbol_at_from_tx_verb_result(symbol_name, tx_as_of, valid_time, candidate, &result)
}

/// Shapes a daemon `symbol_by_name` transaction-time verb result into the
/// `symbol_at` payload.
///
/// Each daemon row is projected to the same citable fields
/// [`tool_symbol_at_from_records`] emits for the transaction-time selector,
/// and the resolver diagnostics are forwarded.
///
/// Pure: performs no I/O.
#[must_use]
pub fn tool_symbol_at_from_tx_verb_result(
    symbol_name: &str,
    tx_as_of: &str,
    valid_time: Option<&str>,
    candidate: Option<&str>,
    result: &Value,
) -> Value {
    const ROW_FIELDS: [&str; 8] = [
        "record_id",
        "name",
        "kind",
        "repo_relative_path",
        "span",
        "git_commit",
        "valid_time",
        "transaction_time",
    ];
    let rows: Vec<Value> = result
        .get("records")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|daemon_row| {
                    let mut row = serde_json::Map::new();
                    for field in ROW_FIELDS {
                        row.insert(
                            field.to_owned(),
                            daemon_row.get(field).cloned().unwrap_or(Value::Null),
                        );
                    }
                    if let Some(repo) = daemon_row.get("repository_id").filter(|v| v.is_string()) {
                        row.insert("repository_id".to_owned(), repo.clone());
                    }
                    Value::Object(row)
                })
                .collect()
        })
        .unwrap_or_default();
    let diagnostics: Vec<Value> = result
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(|diags| {
            diags
                .iter()
                .map(|d| {
                    json!({
                        "code": d.get("code").and_then(Value::as_str).unwrap_or(""),
                        "message": d.get("message").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    shape_symbol_at_tx(
        symbol_name,
        tx_as_of,
        valid_time,
        candidate,
        rows,
        diagnostics,
    )
}

/// The shared tail of both transaction-time paths: fails closed on a
/// cross-repository collision (issue #67), answers `no_match` (carrying the
/// resolver diagnostics, so "before the first transaction" stays distinct
/// from "not yet known") on an empty view, and otherwise applies the same
/// single-identity rule the `commit` / `as_of` selectors apply
/// ([`query::select_single_identity`]): one identity answers, two or more
/// are `ambiguous_symbol`, and `candidate` selects one.
fn shape_symbol_at_tx(
    symbol_name: &str,
    tx_as_of: &str,
    valid_time: Option<&str>,
    candidate: Option<&str>,
    rows: Vec<Value>,
    diagnostics: Vec<Value>,
) -> Value {
    let candidate = candidate.map(str::trim).filter(|s| !s.is_empty());
    let groups: std::collections::BTreeSet<Option<&str>> = rows
        .iter()
        .map(|row| row.get("repository_id").and_then(Value::as_str))
        .collect();
    if groups.len() > 1 {
        let repositories: Vec<&str> = groups.iter().filter_map(|group| *group).collect();
        let mut error = json!({
            "ok": false,
            "error": {
                "code": "ambiguous_repository",
                "message": "multiple repositories match; the tool cannot pick one implicitly — \
                            query a single-repository store",
                "repositories": repositories,
            }
        });
        if groups.contains(&None) {
            error["error"]["includes_unattributed_rows"] = Value::Bool(true);
        }
        return error;
    }
    if rows.is_empty() {
        let mut error = symbol_at_no_match(
            symbol_name,
            &format!(
                "no version of symbol `{symbol_name}` was known at or before transaction time \
                 `{tx_as_of}`"
            ),
        );
        error["error"]["diagnostics"] = Value::Array(diagnostics);
        return error;
    }
    let row = match query::select_single_identity(rows, candidate) {
        query::SingleIdentity::One(row) => row,
        query::SingleIdentity::Ambiguous(rows) => {
            return ambiguous_symbol_error(symbol_name, &rows);
        }
        query::SingleIdentity::NoCandidate => {
            return candidate_no_match(symbol_name, candidate);
        }
    };
    json!({
        "ok": true,
        "symbol_name": symbol_name,
        "selector": { "kind": "tx_as_of", "value": tx_as_of, "valid_time": valid_time },
        "symbol": row,
        "diagnostics": diagnostics,
    })
}

/// Resolves the candidate symbol versions the CLI `--at` lane chooses from.
///
/// Scans the distinct commits matching the prefix exactly like
/// `query_symbol_at` does: zero → `no_match`, two or more →
/// `ambiguous_commit_prefix`, exactly one → every same-named version at that
/// commit, with a cross-repository collision reported as
/// `ambiguous_repository` (never an implicit pick). The caller applies the
/// single-identity rule.
fn commit_versions_at<'records>(
    records: &'records [GraphRecord],
    index: &query::RepositoryIndex,
    symbol_name: &str,
    prefix: &str,
) -> Result<Vec<&'records GraphRecord>, Value> {
    let matching_commits: std::collections::BTreeSet<&str> = records
        .iter()
        .filter_map(|record| crate::cli::temporal_commit_if_prefix(record, prefix))
        .collect();
    if matching_commits.len() > 1 {
        return Err(json!({
            "ok": false,
            "error": {
                "code": "ambiguous_commit_prefix",
                "commit_prefix": prefix,
                "matching_commits": matching_commits.len(),
                "message": format!(
                    "ambiguous commit prefix `{prefix}` matches {} commits",
                    matching_commits.len()
                ),
            }
        }));
    }
    let matches = query::symbols_at_commit(records, symbol_name, prefix);
    check_repository_collision(index, &matches)?;
    if matches.is_empty() {
        return Err(symbol_at_no_match(
            symbol_name,
            &format!("no match found for symbol `{symbol_name}` at commit `{prefix}`"),
        ));
    }
    Ok(matches)
}

/// Resolves the candidate symbol versions the CLI `--as-of` lane chooses
/// from: the newest version of every same-named identity at or before the
/// instant, failing closed on a cross-repository collision (issue #67). The
/// caller applies the single-identity rule.
fn as_of_versions_at<'records>(
    records: &'records [GraphRecord],
    index: &query::RepositoryIndex,
    symbol_name: &str,
    instant: &str,
) -> Result<Vec<&'records GraphRecord>, Value> {
    let results = match query::symbols_as_of_valid_time_per_symbol(records, symbol_name, instant) {
        Ok(results) => results,
        Err(message) => return Err(symbol_at_error("invalid_timestamp", &message)),
    };
    check_repository_collision(index, &results)?;
    if results.is_empty() {
        return Err(symbol_at_no_match(
            symbol_name,
            &format!("no match found for symbol `{symbol_name}` at or before `{instant}`"),
        ));
    }
    Ok(results)
}

/// Fails closed when candidate records span more than one repository group
/// (issue #67): `Ok` when every candidate is owned by one group (or there
/// are none), and the `ambiguous_repository` envelope on a collision.
/// Mirrors the CLI's `exit_ambiguous_repository` diagnostic, including the
/// unattributed legacy-rows flag.
fn check_repository_collision(
    index: &query::RepositoryIndex,
    matches: &[&GraphRecord],
) -> Result<(), Value> {
    let groups: std::collections::BTreeSet<Option<&str>> = matches
        .iter()
        .map(|record| index.owner_of(record.id()))
        .collect();
    if groups.len() > 1 {
        let repositories: Vec<&str> = groups.iter().filter_map(|group| *group).collect();
        let mut error = json!({
            "ok": false,
            "error": {
                "code": "ambiguous_repository",
                "message": "multiple repositories match; the tool cannot pick one implicitly — \
                            query a single-repository store",
                "repositories": repositories,
            }
        });
        if groups.contains(&None) {
            error["error"]["includes_unattributed_rows"] = Value::Bool(true);
        }
        return Err(error);
    }
    Ok(())
}

/// The `ambiguous_symbol` envelope (ADR 0007): the name matches two or more
/// distinct symbol identities in view, so the tool refuses to pick one and
/// lists every candidate with the handles a `candidate` re-query takes.
#[must_use]
fn ambiguous_symbol_error(symbol_name: &str, rows: &[impl query::IdentityRow]) -> Value {
    let candidates: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut entry = query::ambiguous_candidate_json(row);
            entry["symbol_name"] = json!(symbol_name);
            entry
        })
        .collect();
    json!({
        "ok": false,
        "error": {
            "code": "ambiguous_symbol",
            "symbol_name": symbol_name,
            "message": "the name matches more than one distinct symbol; re-run with \
                        `candidate` set to a candidate's `record_id` or `file_span_handle`",
            "candidates": candidates,
        }
    })
}

/// The `no_match` envelope for a `candidate` selector that names no symbol
/// identity in view (never a guess).
#[must_use]
fn candidate_no_match(symbol_name: &str, candidate: Option<&str>) -> Value {
    let mut error = symbol_at_no_match(
        symbol_name,
        &format!(
            "no symbol `{symbol_name}` in view matches candidate `{}`",
            crate::embeddings::bounded_identity_field(candidate.unwrap_or(""))
        ),
    );
    error["error"]["candidate"] = json!(candidate.map(crate::embeddings::bounded_identity_field));
    error
}

/// The `no_match` envelope for `symbol_at`, sharing the frozen error shape.
#[must_use]
fn symbol_at_no_match(symbol_name: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "error": {
            "code": "no_match",
            "symbol_name": symbol_name,
            "message": message,
        }
    })
}

/// Projects a temporal symbol version to the citable row.
///
/// The CLI-emitted fields (`record_id`, `name`, `kind`,
/// `repo_relative_path`, `span`, `git_commit`) are byte-equal to
/// `eg query symbol --at/--as-of` for the same record; `valid_time` is the
/// temporal field the CLI temporal row carries (issue #181). Only bounded
/// handles — never raw source text.
#[must_use]
fn symbol_at_row(record: &GraphRecord) -> Option<Value> {
    let GraphRecord::Node {
        id,
        name,
        repo_relative_path,
        span,
        temporal,
        valid_time,
        ..
    } = record
    else {
        return None;
    };
    Some(json!({
        "record_id": id,
        "name": name.as_deref().unwrap_or(""),
        "kind": "Symbol",
        "repo_relative_path": repo_relative_path,
        "span": span,
        "git_commit": temporal.as_ref().map(|temporal| temporal.git_commit.as_str()),
        "valid_time": temporal.as_ref().map(|temporal| temporal.valid_time.as_str())
            .or(valid_time.as_deref()),
    }))
}

// ── Tool runners (daemon I/O) ─────────────────────────────────────────────────

/// Builds the machine-readable `freshness` object stamped onto MCP tool
/// responses (issue #220).
///
/// Reuses the store-freshness contract from #186 — no new vocabulary:
/// - `verdict` / `fresh`: the stable code from
///   [`freshness::Freshness::code`](crate::freshness::Freshness) (`fresh` /
///   `stale_head` / `stale_dirty` / `unknown`), computed by the exact code path
///   `eg freshness` uses, so the verdict always agrees with the CLI for the
///   same store and working-tree state.
/// - `stored_snapshot`: the source-snapshot identity the answer was derived
///   from, reusing the on-disk [`SourceSnapshotPayload`](crate::ir::SourceSnapshotPayload)
///   serialization (`head.state`: `commit` + `sha`, `no_git`, or `unborn_head`);
///   a store that predates snapshot stamping carries the explicit
///   `{"state": "pre_stamping"}` marker instead of a silent absence — never a
///   false `fresh`.
/// - `current_head` / `current_dirty`: the working-tree state the stored
///   snapshot was compared against, probed read-only at `repo_path`.
/// - `repository_id` / `repo_path` / `message`: which repository the verdict
///   was computed for, which tree it was compared against, and the
///   human-readable explanation from the #186 contract.
///
/// The probe is strictly read-only and offline: `git rev-parse` / `git status`
/// with `GIT_OPTIONAL_LOCKS=0` (the index is never refreshed), no network, and
/// no store writes. For a fixed store + working-tree state the object is
/// byte-identical across calls (the stored `scanned_at` is record data, fixed
/// for a fixed store).
#[must_use]
pub fn tool_freshness_stamp<R: RecordShape>(
    records: &[R],
    repo_path: &Path,
    data_dir: Option<&Path>,
) -> Value {
    freshness_stamp(
        &crate::cli::assess_freshness(repo_path, records, None, data_dir, None),
        repo_path,
    )
}

fn freshness_stamp(report: &crate::cli::FreshnessReport, repo_path: &Path) -> Value {
    // Explicit marker — a pre-stamping store must never read as a silent
    // absence, and must never classify `fresh`.
    let stored_snapshot = report.stored_snapshot.as_ref().map_or_else(
        || json!({"state": "pre_stamping"}),
        |snapshot| serde_json::to_value(snapshot).unwrap_or(Value::Null),
    );
    json!({
        "verdict": report.freshness,
        "fresh": report.fresh,
        "repository_id": report.repository_id,
        "repo_path": repo_path.display().to_string(),
        "stored_snapshot": stored_snapshot,
        "current_head": report.current_head,
        "current_dirty": report.current_dirty,
        "message": report.message,
    })
}

/// Stamps the [`tool_freshness_stamp`] object onto a successful tool payload
/// (issue #220).
///
/// Freshness is a trust signal, never suppression: the stamp is purely additive
/// and the full answer payload is preserved. Error payloads (`ok: false`) are
/// left untouched — freshness annotates answers, not failures.
pub fn stamp_freshness_on_payload<R: RecordShape>(
    payload: &mut Value,
    records: &[R],
    repo_path: &Path,
    data_dir: Option<&Path>,
) {
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }
    payload["freshness"] = tool_freshness_stamp(records, repo_path, data_dir);
}

/// [`stamp_freshness_on_payload`] for a caller that has the `Repository` nodes
/// and the cited files, and not the other records.
fn stamp_freshness_of_files(
    payload: &mut Value,
    repositories: &[GraphRecord],
    files: &crate::cli::CitedFiles,
    repo_path: &Path,
    data_dir: &Path,
) {
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let report =
        crate::cli::assess_freshness_of_files(repo_path, repositories, files, Some(data_dir));
    payload["freshness"] = freshness_stamp(&report, repo_path);
}

fn run_inspect_store(data_dir: &Path, repo_path: &Path) -> Value {
    let client = match DaemonClient::from_data_dir(data_dir) {
        Ok(c) => c,
        Err(e) => return daemon_error(&e.to_string()),
    };
    let (records, unknown_versions, snapshot_timestamp) = match client.get_all_records() {
        Ok(r) => r,
        Err(e) => return daemon_error(&e.to_string()),
    };
    let mut payload =
        tool_inspect_store_from_records(&records, &unknown_versions, &snapshot_timestamp);
    stamp_freshness_on_payload(&mut payload, &records, repo_path, Some(data_dir));
    payload
}

/// Runs the `search_code` semantic query against a live daemon with a
/// caller-supplied query vector (issue #182).
///
/// The test seam behind the rmcp method: production callers embed the
/// natural-language query first (the rmcp method does this via
/// [`semantic::embed_query_text`]); tests inject deterministic synthetic
/// vectors so no embedding model is needed. `limit` is the already-resolved
/// effective limit (see [`search_code_effective_limit`]).
///
/// Flow:
/// 1. Connect to the daemon for `data_dir` — a missing or stale daemon
///    surfaces the existing `daemon_not_running` / `daemon_stale` envelope
///    before any model loads.
/// 2. Ask the daemon's `semantic_search` verb for `limit` matches with the
///    given vector.
/// 3. A [`DaemonQueryRejection`] maps through [`search_code_rejection_error`]
///    (missing index, unreadable index, dimension mismatch); any other daemon
///    failure keeps the existing `daemon_not_running` envelope.
/// 4. A verb result shapes through [`tool_search_code_from_verb_result`] and,
///    like every read tool, is stamped with the store-freshness verdict.
///
/// Performs daemon I/O.
#[must_use]
pub fn tool_search_code_with_vector(
    data_dir: &Path,
    repo_path: &Path,
    query: &str,
    limit: usize,
    query_vector: &[f32],
) -> Value {
    tool_search_code_with_vector_at(
        &SearchCodeTarget {
            data_dir,
            repo_path,
            tx_as_of: None,
            repo: None,
        },
        query,
        limit,
        query_vector,
        &crate::embeddings::default_embedding_model_identity(query_vector.len()),
    )
}

/// Where a `search_code` query runs.
///
/// The store, the working tree the freshness verdict is computed against, and
/// an optional transaction-time pin (already validated and normalized by
/// [`search_code_tx_as_of`]).
#[derive(Debug, Clone, Copy)]
pub struct SearchCodeTarget<'a> {
    /// The store the daemon serves.
    pub data_dir: &'a Path,
    /// Working tree for the freshness verdict.
    pub repo_path: &'a Path,
    /// RFC 3339 transaction-time pin, or `None` for the current store.
    pub tx_as_of: Option<&'a str>,
    /// The repository to keep, or `None` for all of them.
    pub repo: Option<&'a str>,
}

/// The answer of a daemon that keeps the vectors itself (`--embed`).
///
/// `absent` is what the daemon said about a vector index in the store. It is
/// the answer when the daemon is an older build without the verb.
#[cfg(feature = "embeddings")]
fn tool_code_search(
    client: &DaemonClient,
    target: &SearchCodeTarget<'_>,
    query: &str,
    limit: usize,
    absent: &DaemonQueryRejection,
) -> Value {
    match client.code_search(query, limit, target.repo) {
        Ok(result) => {
            let payload = tool_search_code_from_verb_result(query, limit, &result);
            with_search_freshness(client, target, payload)
        }
        Err(error) if lacks_verb(&error) => search_code_rejection_error(absent),
        Err(error) => error.downcast_ref::<DaemonQueryRejection>().map_or_else(
            || daemon_error(&error.to_string()),
            search_code_rejection_error,
        ),
    }
}

/// `payload` with the freshness stamp of the store, or the error of the read
/// that the stamp needs.
fn with_search_freshness(
    client: &DaemonClient,
    target: &SearchCodeTarget<'_>,
    mut payload: Value,
) -> Value {
    match client.tool_answer("freshness_basis", &json!({})) {
        Ok(basis) => stamp_freshness_of_files(
            &mut payload,
            &basis.repositories,
            &basis.cited_files,
            target.repo_path,
            target.data_dir,
        ),
        Err(error) if lacks_verb(&error) => match client.get_all_records() {
            Ok((stored, _unknown, _ts)) => stamp_freshness_on_payload(
                &mut payload,
                &current_view(stored),
                target.repo_path,
                Some(target.data_dir),
            ),
            Err(error) => return daemon_error(&error.to_string()),
        },
        Err(error) => return daemon_query_error(&error),
    }
    payload
}

/// [`tool_search_code_with_vector`] with an explicit query-embedder identity
/// and an optional transaction-time pin (#59/#53).
///
/// The identity is sent as `params.query_identity`, so the daemon applies the
/// full #104 vector-space gate (not just a dimension check); a refusal comes
/// back as the CLI's own refusal object (see [`search_code_rejection_error`]).
/// With a pin, the daemon answers as the store knew it at that instant and
/// the payload carries the `tx_as_of` disclosure.
///
/// Performs daemon I/O.
#[must_use]
pub fn tool_search_code_with_vector_at(
    target: &SearchCodeTarget<'_>,
    query: &str,
    limit: usize,
    query_vector: &[f32],
    query_identity: &crate::ir::EmbeddingModel,
) -> Value {
    let client = match DaemonClient::from_data_dir(target.data_dir) {
        Ok(c) => c,
        Err(e) => return daemon_error(&e.to_string()),
    };
    let params = json!({
        "query_vector": query_vector,
        "limit": limit,
        "query_identity": query_identity,
        "repo": target.repo,
    });
    let as_of = target
        .tx_as_of
        .map(|instant| json!({ "transaction_time": instant }));
    let result = match client.query_verb_raw_with_budget(
        "semantic_search",
        &params,
        as_of.as_ref(),
        target
            .tx_as_of
            .map(|_| crate::daemon::SEMANTIC_AS_OF_BUDGET_MS),
    ) {
        Ok(result) => result,
        Err(e) => {
            if let Some(rejection) = e.downcast_ref::<DaemonQueryRejection>() {
                return search_code_rejection_error(rejection);
            }
            return daemon_error(&e.to_string());
        }
    };
    let payload = tool_search_code_from_verb_result(query, limit, &result);
    with_search_freshness(&client, target, payload)
}

/// Validates `search_code`'s optional `tx_as_of` (#59/#53).
///
/// Blank or absent → `Ok(None)` (the current store). A valid RFC 3339 instant
/// → `Ok(Some(..))`, normalized to UTC with microsecond precision exactly as
/// `eg query semantic --tx-as-of` echoes it. Anything else → the stable
/// `invalid_timestamp` envelope, with the offending value control-sanitized
/// and length-capped.
///
/// Pure: performs no I/O, so the tool validates before any daemon contact or
/// model load.
///
/// # Errors
///
/// Returns the `invalid_timestamp` envelope for a malformed instant.
pub fn search_code_tx_as_of(tx_as_of: Option<&str>) -> Result<Option<String>, Value> {
    let Some(raw) = tx_as_of.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    crate::embeddings::parse_tx_as_of_instant(raw)
        .map(|instant| Some(crate::embeddings::format_tx_as_of(instant)))
        .ok_or_else(|| {
            json!({
                "ok": false,
                "error": {
                    "code": "invalid_timestamp",
                    "field": "tx_as_of",
                    "message": format!(
                        "tx_as_of must be an RFC 3339 instant, e.g. 2026-12-01T00:00:00Z (got `{}`)",
                        crate::embeddings::bounded_identity_field(raw)
                    ),
                }
            })
        })
}

// ── Record → JSON helpers ─────────────────────────────────────────────────────

fn record_to_source_fact(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Node {
        id,
        kind,
        name,
        repo_relative_path,
        span,
        temporal,
        valid_time,
        language,
        symbol_kind,
        ..
    } = record
    else {
        return None;
    };
    Some(json!({
        "record_id": id,
        "kind": kind.as_str(),
        "trust": trust.classify(record).as_str(),
        "name": name,
        "repo_relative_path": repo_relative_path,
        "span": span,
        "git_commit": temporal.as_ref().map(|t| t.git_commit.as_str()),
        "valid_time": valid_time.as_deref()
            .or_else(|| temporal.as_ref().map(|t| t.valid_time.as_str())),
        "language": language,
        "symbol_kind": symbol_kind,
    }))
}

fn record_to_observation(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Node {
        id,
        kind,
        summary,
        text,
        agent_id,
        session_id,
        observed_at,
        confidence,
        failure_kind,
        exit_code,
        evidence_links,
        ..
    } = record
    else {
        return None;
    };
    let provenance_handle = match (agent_id.as_deref(), session_id.as_deref()) {
        (Some(a), Some(s)) => Some(format!("{a}:{s}")),
        (Some(a), None) => Some(a.to_owned()),
        _ => None,
    };
    let links: Vec<Value> = evidence_links
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|l| {
            json!({
                "target_record_id": l.target_record_id,
                "target_domain": l.target_domain,
                "relation": l.relation,
                "confidence": l.confidence,
            })
        })
        .collect();
    Some(json!({
        "record_id": id,
        "kind": kind.as_str(),
        "trust": trust.classify(record).as_str(),
        "summary": summary,
        "text": text,
        "provenance_handle": provenance_handle,
        "agent_id": agent_id,
        "session_id": session_id,
        "observed_at": observed_at,
        "confidence": confidence,
        "failure_kind": failure_kind,
        "exit_code": exit_code,
        "evidence_links": links,
    }))
}

/// Returns only citation metadata from an `OutputHandle`, stripping any inlined payload.
fn output_handle_citation(h: &crate::ir::OutputHandle) -> Value {
    json!({ "hash": h.hash, "bytes": h.bytes })
}

/// Builds the MCP JSON row for one agent-authored `Decision` record
/// (issue #191): `decision_text` plus the non-empty `rationale_summary`,
/// provenance, confidence, and resolved evidence handles. Reuses the
/// shared [`query::context_decision`] builder so the MCP lane emits the
/// same row shape as the CLI.
fn record_to_decision(
    record: &GraphRecord,
    records: &[GraphRecord],
    trust: &query::TrustIndex<'_>,
) -> Option<Value> {
    query::context_decision(record, records, trust).and_then(|row| serde_json::to_value(row).ok())
}

/// Returns only citation metadata from a `PatchHandle`, stripping any inlined bytes.
fn patch_handle_citation(h: &crate::ir::PatchHandle) -> Value {
    json!({ "path": h.path })
}

fn record_to_linked_item(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Node {
        id,
        kind,
        name,
        title,
        text,
        summary,
        status,
        verification_kind,
        exit_code,
        executed_at,
        evidence_quality,
        source_artifact_path,
        source_artifact_hash,
        repo_relative_path,
        edit_kind,
        patch_status,
        patch_bytes_hash,
        patch_bytes_size,
        patch_handle,
        target_files,
        validation_summary,
        base_commit,
        producer_session_id,
        author,
        evidence_links,
        url,
        system_native_id,
        body_handle,
        stdout_handle,
        stderr_handle,
        ..
    } = record
    else {
        return None;
    };
    let redacted_validation = validation_summary
        .as_deref()
        .map(|s| if s.is_empty() { s } else { "<summarized>" });
    let links: Vec<Value> = evidence_links
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|l| {
            json!({
                "target_record_id": l.target_record_id,
                "target_domain": l.target_domain,
                "relation": l.relation,
                "confidence": l.confidence,
            })
        })
        .collect();
    Some(json!({
        "record_id": id,
        "kind": kind.as_str(),
        "trust": trust.classify(record).as_str(),
        "summary": summary,
        "title": title,
        "name": name,
        "text": text,
        "status": status,
        "verification_kind": verification_kind,
        "exit_code": exit_code,
        "executed_at": executed_at,
        "evidence_quality": evidence_quality,
        "source_artifact_path": source_artifact_path,
        "source_artifact_hash": source_artifact_hash,
        "stdout_handle": stdout_handle.as_deref().map(output_handle_citation),
        "stderr_handle": stderr_handle.as_deref().map(output_handle_citation),
        "repo_relative_path": repo_relative_path,
        "edit_kind": edit_kind,
        "patch_status": patch_status,
        "patch_handle": patch_handle.as_deref().map(patch_handle_citation),
        "patch_bytes_hash": patch_bytes_hash,
        "patch_bytes_size": patch_bytes_size,
        "target_files": target_files,
        "validation_summary": redacted_validation,
        "base_commit": base_commit,
        "producer_session_id": producer_session_id,
        "body_handle": body_handle.as_deref().map(output_handle_citation),
        "author": author,
        "url": url,
        "system_native_id": system_native_id,
        "evidence_links": links,
    }))
}

fn record_to_topology_edge(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Edge {
        id,
        label,
        source,
        target,
        summary,
        temporal,
        ..
    } = record
    else {
        return None;
    };
    Some(json!({
        "record_id": id,
        "trust": trust.classify(record).as_str(),
        "label": label.as_str(),
        "source_id": source,
        "target_id": target,
        "summary": summary,
        "git_commit": temporal.as_ref().map(|t| t.git_commit.as_str()),
        "valid_time": temporal.as_ref().map(|t| t.valid_time.as_str()),
    }))
}

/// Builds one `drift_history` row from a `SemanticDrift` record (issue #108),
/// matching the field set the CLI's `ContextDrift` and the daemon's
/// `context_drift_to_json` both emit, given its already-resolved target
/// `(repo_relative_path, name, span)` — the same shape
/// `query::resolve_drift_target`/`resolve_drift_targets` return — so a row
/// carries the same citable handle across every transport. Callers resolve
/// targets for the whole `drift_history` slice in one batched pass via
/// `query::resolve_drift_targets` (issue #497 Codex review: resolving one row
/// at a time made serialization O(D×N) for D drift rows). Returns `None` for
/// a non-drift record — `ctx.drift_history` only ever contains `SemanticDrift`
/// nodes by construction, but a stub row would otherwise silently diverge from
/// the CLI/daemon shape if that invariant were ever broken.
fn record_to_drift(
    record: &GraphRecord,
    resolved: (Option<&str>, Option<&str>, Option<crate::ir::SourceSpan>),
    trust: &query::TrustIndex<'_>,
) -> Option<Value> {
    let GraphRecord::Node {
        id,
        semantic_drift: Some(drift),
        ..
    } = record
    else {
        return None;
    };
    let (resolved_path, _resolved_name, resolved_span) = resolved;
    let mut obj = serde_json::Map::new();
    obj.insert("record_id".to_owned(), json!(id.as_str()));
    obj.insert("trust".to_owned(), json!(trust.classify(record).as_str()));
    obj.insert("score".to_owned(), json!(drift.score));
    obj.insert("before_commit".to_owned(), json!(&drift.before_git_commit));
    obj.insert("after_commit".to_owned(), json!(&drift.after_git_commit));
    obj.insert(
        "before_valid_time".to_owned(),
        json!(&drift.before_valid_time),
    );
    obj.insert(
        "after_valid_time".to_owned(),
        json!(&drift.after_valid_time),
    );
    obj.insert("embedding_model".to_owned(), json!(&drift.embedding_model));
    if let Some(p) = resolved_path {
        obj.insert("repo_relative_path".to_owned(), json!(p));
    }
    if let Some(s) = resolved_span {
        obj.insert("span".to_owned(), json!(s));
    }
    Some(Value::Object(obj))
}

fn unresolved_to_json(u: &query::UnresolvedRef) -> Value {
    json!({
        "source_record_id": u.source_record_id,
        "target_handle": u.target_handle,
        "relation": u.relation,
        "target_domain": u.target_domain,
        "verification_status": "unresolved",
    })
}

/// The `hot_paths` answer over `records`: the `eg query hot-paths` answer
/// with `ok: true`, or a stable error envelope. Pure: performs no I/O.
#[must_use]
pub fn tool_hot_paths_from_records(records: &[GraphRecord], args: &HotPathsArgs) -> Value {
    let sort = match args.sort.as_deref().filter(|sort| !sort.is_empty()) {
        None | Some("p95") => query::HotPathsSort::P95,
        Some("error_rate") => query::HotPathsSort::ErrorRate,
        Some("count") => query::HotPathsSort::Count,
        Some(other) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "invalid_sort",
                    "message": format!("sort takes p95, error_rate or count, not {other}"),
                },
            });
        }
    };
    let range = match args.range.as_deref().filter(|range| !range.is_empty()) {
        None => None,
        Some(text) => match text.split_once("..") {
            Some(pair) => Some(pair),
            None => return hot_paths_error(&query::HotPathsError::MalformedRange),
        },
    };
    // A pinned span resolves among the records of its own revision. A
    // delta-encoded `scan-history` store holds only what changed at each
    // commit, so rebuild every commit's full state first, as the CLI
    // history loader does.
    let records: std::borrow::Cow<'_, [GraphRecord]> = if records
        .iter()
        .any(|record| record.history_delta().is_some())
    {
        std::borrow::Cow::Owned(crate::history_delta::materialize_in_store_order(
            records.to_vec(),
        ))
    } else {
        std::borrow::Cow::Borrowed(records)
    };
    let records = records.as_ref();
    let index = query::RepositoryIndex::build(records);
    let scope = match args.repo.as_deref().filter(|repo| !repo.is_empty()) {
        None => None,
        Some(selector) => match index.resolve_selector(selector) {
            Ok(id) => Some(id.to_owned()),
            Err(err) => {
                return json!({
                    "ok": false,
                    "error": { "code": err.code(), "selector": selector },
                });
            }
        },
    };
    // Out-of-range numbers stay out of range, so the lane refuses them.
    let hours = args.hours.map_or(query::SPAN_WINDOW_HOURS, |hours| {
        u32::try_from(hours).unwrap_or(u32::MAX)
    });
    let limit = args.limit.map_or(query::HOT_PATHS_DEFAULT_LIMIT, |limit| {
        usize::try_from(limit).unwrap_or(usize::MAX)
    });
    let options = query::HotPathsOptions {
        repo_scope: scope.as_deref(),
        under: args.under.as_deref().filter(|under| !under.is_empty()),
        hours,
        sort,
        limit,
        range,
    };
    match query::hot_paths(records, &options) {
        Ok(answer) => {
            let mut payload = serde_json::to_value(&answer).unwrap_or_else(|_| json!({}));
            if let Value::Object(map) = &mut payload {
                map.insert(String::from("ok"), Value::Bool(true));
            }
            payload
        }
        Err(error) => hot_paths_error(&error),
    }
}

/// The parameters of the `hot_paths` verb of the daemon.
fn hot_paths_params(args: &HotPathsArgs) -> Value {
    json!({
        "repo": args.repo,
        "under": args.under,
        "hours": args.hours,
        "sort": args.sort,
        "range": args.range,
        "limit": args.limit,
    })
}

fn hot_paths_error(error: &query::HotPathsError) -> Value {
    let mut detail = serde_json::to_value(error).unwrap_or_else(|_| json!({}));
    if let Value::Object(map) = &mut detail {
        map.insert(String::from("message"), Value::String(error.to_string()));
    }
    json!({ "ok": false, "error": detail })
}

// ── Error helpers ─────────────────────────────────────────────────────────────

/// Builds the stable `missing_argument` error payload for an empty required
/// tool argument (issue #194: the shape is part of the frozen contract).
#[must_use]
pub fn missing_argument_error(field: &str) -> Value {
    json!({
        "ok": false,
        "error": {
            "code": "missing_argument",
            "field": field,
            "message": format!("{field} is required and must be non-empty")
        }
    })
}

fn daemon_error(msg: &str) -> Value {
    let code = if msg.to_lowercase().contains("stale") || msg.to_lowercase().contains("metadata") {
        "daemon_stale"
    } else {
        "daemon_not_running"
    };
    json!({
        "ok": false,
        "error": { "code": code, "message": msg }
    })
}

/// Whether a daemon refused a query because it is an older build, without the
/// verb or with fewer parameters.
///
/// A tool sends each parameter that its verb needs. So a daemon that misses
/// one does not know what it got: the first build with the `blast_radius` verb
/// took no `range`, and asks for the `handle`.
fn lacks_verb(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<DaemonQueryRejection>()
        .is_some_and(|refusal| refusal.is_unknown_verb() || refusal.code == "missing_field")
}

/// The error envelope of a daemon query that failed: the daemon's own code
/// when it answered with a refusal, else [`daemon_error`].
fn daemon_query_error(error: &anyhow::Error) -> Value {
    error.downcast_ref::<DaemonQueryRejection>().map_or_else(
        || daemon_error(&error.to_string()),
        |refusal| {
            json!({
                "ok": false,
                "error": { "code": refusal.code, "message": refusal.message }
            })
        },
    )
}

/// The documented safe default for `search_code`'s `limit`: the same default
/// `eg query semantic` uses.
pub const SEARCH_CODE_DEFAULT_LIMIT: usize = 10;

/// The ceiling for `search_code`'s `limit`: the daemon `semantic_search`
/// verb's maximum.
pub const SEARCH_CODE_MAX_LIMIT: usize = 100;

/// Resolves the effective match limit for `search_code`.
///
/// Absent → the documented default (10); an over-ceiling value → clamped to
/// 100. The clamp is computed in `u64` and narrowed with a checked
/// conversion, so extreme `u64` inputs can never truncate or panic.
///
/// Pure: performs no I/O.
#[must_use]
pub fn search_code_effective_limit(limit: Option<u64>) -> usize {
    limit.map_or(SEARCH_CODE_DEFAULT_LIMIT, |l| {
        usize::try_from(l.min(SEARCH_CODE_MAX_LIMIT as u64)).unwrap_or(SEARCH_CODE_MAX_LIMIT)
    })
}

/// Maps a daemon `semantic_search` rejection to the tool's stable error
/// envelope (issue #182).
///
/// - A rejection whose `details` carry a recognized semantic refusal code
///   (#59/#53: the daemon's #104 gate — `embedding_identity_unrecorded`,
///   `embedding_identity_ambiguous`, `embedding_dimension_mismatch`,
///   `embedding_model_mismatch`, `semantic_index_unreadable` — or
///   `temporal_index_coverage_exceeded`) forwards that object verbatim: it is
///   the exact refusal `eg query semantic` prints for the same store.
/// - `missing_semantic_index` (structural-only store, never `--embed`ed) and
///   `semantic_index_unreadable` (damaged index, issue #489) keep the
///   daemon's stable codes; the former carries the re-ingest remedy.
/// - `incompatible_embedding_dimension` (a vector width the index cannot
///   share) is refused under the issue #104 refusal-contract code
///   `embedding_dimension_mismatch` — the same stable code the embedded CLI
///   path emits — so agents see one vocabulary for one condition.
/// - Any other rejection keeps the daemon's code and message verbatim; the
///   tool invents no new vocabulary for conditions it does not classify.
///
/// Pure: performs no I/O.
#[must_use]
pub fn search_code_rejection_error(rejection: &DaemonQueryRejection) -> Value {
    // The daemon's #104 gate (and the transaction-time coverage refusal)
    // carries the CLI's own refusal object in `error.details`: forward it
    // verbatim so the tool and `eg query semantic` speak one vocabulary with
    // one set of fields. Only a recognized refusal code is forwarded.
    if let Some(details) = rejection.details.as_ref()
        && details
            .get("code")
            .and_then(Value::as_str)
            .and_then(crate::embeddings::semantic_refusal_exit_code)
            .is_some()
    {
        return json!({ "ok": false, "error": details });
    }
    match rejection.code.as_str() {
        "missing_semantic_index" => json!({
            "ok": false,
            "error": {
                "code": "missing_semantic_index",
                "message": "the store has no semantic vector index; re-ingest with --embed to enable semantic search",
            }
        }),
        "semantic_index_unreadable" => json!({
            "ok": false,
            "error": {
                "code": "semantic_index_unreadable",
                "message": "the semantic vector index is present but unreadable; it must be rebuilt before semantic search can run",
            }
        }),
        "incompatible_embedding_dimension" => json!({
            "ok": false,
            "error": {
                "code": "embedding_dimension_mismatch",
                "message": "the query embedding's dimension does not match the index; re-ingest with the current embedding model",
            }
        }),
        code => json!({
            "ok": false,
            "error": { "code": code, "message": rejection.message }
        }),
    }
}

/// Shapes a daemon `semantic_search` verb result into the `search_code`
/// success payload (issue #182).
///
/// The verb's `records` array is forwarded row-for-row in the daemon's ranked
/// order — the rows already carry the stable per-match fields
/// (`record_id`, `score`, `name`, `repo_relative_path`, `span`, plus the
/// optional repository handles), so no score is recomputed and the ranking
/// is byte-identical to `eg query semantic`. Each row is enriched with the
/// per-row confidence rendering the CLI's `--daemon` path emits
/// (`confidence_band`, `selection_threshold`, `selection_basis`). The issue
/// #243 `embedding_provenance` envelope and the issue #221 `confidence`
/// verdict ride along verbatim, so agents can audit model/index identity and
/// the relevance-floor decision.
///
/// An empty `records` array is a successful, explicitly-empty answer with the
/// stable `no_semantic_matches` marker — never a fabricated or back-filled
/// record, never an error.
///
/// Pure: performs no I/O and contacts no daemon.
#[must_use]
pub fn tool_search_code_from_verb_result(query: &str, limit: usize, result: &Value) -> Value {
    let empty = result
        .get("records")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let records: &[Value] = result
        .get("records")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    // The bar depends on the model, so the verdict names it. A result without
    // a verdict is of the default model.
    #[allow(clippy::cast_possible_truncation)]
    let threshold = result
        .pointer("/confidence/confident_threshold")
        .and_then(Value::as_f64)
        .map_or(SEMANTIC_CONFIDENT_THRESHOLD, |bar| bar as f32);
    let matches: Vec<Value> = records
        .iter()
        .map(|row| {
            let mut enriched = row.clone();
            if let Some(obj) = enriched.as_object_mut() {
                // The CLI's `--daemon` row rendering (src/cli/semantic.rs);
                // the precision loss is negligible for a threshold comparison.
                #[allow(clippy::cast_possible_truncation)]
                let score = row.get("score").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let band = if score >= threshold {
                    ConfidenceBand::Strong
                } else {
                    ConfidenceBand::Weak
                };
                obj.insert("confidence_band".to_owned(), Value::from(band.as_str()));
                obj.insert("selection_threshold".to_owned(), json!(threshold));
                obj.insert(
                    "selection_basis".to_owned(),
                    Value::from(SEMANTIC_SELECTION_BASIS),
                );
            }
            enriched
        })
        .collect();
    let mut payload = json!({
        "ok": true,
        "query": query,
        "limit": limit,
        "matches": matches,
        "embedding_provenance": result.get("embedding_provenance").unwrap_or(&Value::Null),
        "confidence": result.get("confidence").unwrap_or(&Value::Null),
        "compatibility_note": "the daemon applied the issue #104 vector-space compatibility gate (complete model identity + dimension) to this answer, exactly as `eg query semantic` does; an incompatible store is refused, never ranked",
    });
    // A transaction-time answer leads with its disclosure (#59/#53) so it can
    // never be mistaken for a current-state one.
    if let Some(disclosure) = result.get("tx_as_of") {
        payload["tx_as_of"] = disclosure.clone();
    }
    // The daemon that keeps the vectors says how many symbols have one.
    if let Some(coverage) = result.get("coverage") {
        payload["coverage"] = coverage.clone();
        payload["compatibility_note"] = Value::from(
            "the daemon embedded the query with the model that made its vectors, so the two always match",
        );
    }
    if empty {
        payload["message"] = Value::from(
            "no_semantic_matches: no records in the semantic index cleared the relevance floor",
        );
    }
    payload
}

/// Builds the [`ObservationRequest`] for the `record_observation` tool.
///
/// Pure: performs no I/O and contacts no daemon. An absent or empty required
/// field is a [`ProvenanceError::missing`]; a target domain outside
/// `codegraph`/`verification` is [`ProvenanceError::invalid`] (mirroring the
/// CLI's `--evidence-domain` pre-check in `eg write observation`). The built
/// request then validates through [`validate_observation_request`] — the same
/// function the record builder uses — so malformed timestamps, unknown agent
/// kinds, out-of-range confidence, and inconsistent evidence links are
/// rejected here, before any daemon contact. The CLI and the MCP tool share
/// one provenance contract, enforced by one function, so the two transports
/// cannot drift apart.
///
/// The evidence relation is derived from the target domain exactly as the CLI
/// derives it: `codegraph` → `OBSERVES`, `verification` → `VALIDATED_BY`.
/// Each link carries the observation's confidence, also matching the CLI.
///
/// # Errors
///
/// Returns a [`ProvenanceError`] naming the first missing or invalid field:
/// an absent or empty required field is `missing`, a target domain outside
/// `codegraph`/`verification` is `invalid`, and anything the shared
/// [`validate_observation_request`] contract rejects (malformed
/// `observed_at`, unknown `agent_kind`, out-of-range confidence, inconsistent
/// evidence links) is returned unchanged.
pub fn record_observation_request_from_args(
    args: &RecordObservationArgs,
) -> Result<ObservationRequest, ProvenanceError> {
    fn required(field: &str, value: Option<&str>) -> Result<String, ProvenanceError> {
        match value {
            Some(text) if !text.is_empty() => Ok(text.to_owned()),
            _ => Err(ProvenanceError::missing(field)),
        }
    }
    let confidence = args
        .confidence
        .ok_or_else(|| ProvenanceError::missing("confidence"))?;
    let targets = args.evidence.as_deref().unwrap_or_default();
    if targets.is_empty() {
        return Err(ProvenanceError::missing("evidence"));
    }
    let evidence_links = targets
        .iter()
        .map(|target| record_observation_evidence_link(target, confidence))
        .collect::<Result<Vec<_>, _>>()?;
    let req = ObservationRequest {
        provenance: EvidenceProvenance {
            agent_id: required("agent_id", args.agent_id.as_deref())?,
            agent_kind: args.agent_kind.clone().unwrap_or_default(),
            session_id: required("session_id", args.session_id.as_deref())?,
            observed_at: args.observed_at.clone().unwrap_or_else(now_rfc3339),
            source_handle: Some(required("source_handle", args.source_handle.as_deref())?),
        },
        text: required("text", args.text.as_deref())?,
        confidence,
        evidence_links,
        supersession: None,
    };
    // One shared provenance contract: the CLI's record builder validates
    // through this same function.
    validate_observation_request(&req)?;
    Ok(req)
}

/// Builds one [`EvidenceLink`] for a `record_observation` evidence target.
///
/// Only `codegraph` and `verification` domains are accepted — the CLI rejects
/// anything else before building, because the daemon rejects `OBSERVES` on
/// non-codegraph targets and `VALIDATED_BY` on non-verification targets.
fn record_observation_evidence_link(
    target: &RecordObservationEvidenceTarget,
    confidence: f64,
) -> Result<EvidenceLink, ProvenanceError> {
    let target_record_id = match target.target_record_id.as_deref() {
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => return Err(ProvenanceError::missing("evidence.target_record_id")),
    };
    let target_domain = match target.target_domain.as_deref() {
        Some(domain) if !domain.is_empty() => domain,
        _ => return Err(ProvenanceError::missing("evidence.target_domain")),
    };
    let relation = match target_domain {
        "codegraph" => EdgeLabel::Observes.as_str(),
        "verification" => EdgeLabel::ValidatedBy.as_str(),
        _ => {
            return Err(ProvenanceError::invalid(
                "evidence.target_domain",
                crate::evidence::one_of(crate::evidence::EVIDENCE_DOMAINS),
            ));
        }
    };
    Ok(EvidenceLink {
        target_record_id: Some(target_record_id),
        target_domain: target_domain.to_owned(),
        relation: relation.to_owned(),
        confidence: confidence.to_string(),
        as_of_commit: match target.as_of_commit.as_deref() {
            None => None,
            Some(commit) if !commit.is_empty() => Some(commit.to_owned()),
            Some(_) => {
                return Err(ProvenanceError::invalid(
                    "evidence.as_of_commit",
                    "a non-empty commit SHA, or omit the field",
                ));
            }
        },
        target_repo_relative_path: None,
        target_span: None,
        target_git_commit: None,
    })
}

/// Maps a [`ProvenanceError`] to the frozen structured error envelope.
///
/// The envelope names the offending field but never echoes payload text: the
/// message carries only the stable code, the field path and, for
/// `invalid_field`, the static `expected` shape (also its own field).
#[must_use]
pub fn provenance_error_payload(error: &ProvenanceError) -> Value {
    error.expected.as_ref().map_or_else(
        || {
            json!({
                "ok": false,
                "error": {
                    "code": error.code,
                    "field": error.field,
                    "message": format!("{} is required", error.field),
                }
            })
        },
        |expected| {
            json!({
                "ok": false,
                "error": {
                    "code": error.code,
                    "field": error.field,
                    "message": format!("{} is invalid: expected {expected}", error.field),
                    "expected": expected,
                }
            })
        },
    )
}

/// Structured error for a write the daemon refused after accepting the
/// request (e.g. a dangling evidence target under `RejectBatch`).
///
/// The batch is atomic: when this error fires, nothing was persisted. `detail`
/// carries the daemon's first per-record diagnostic (stable handles only —
/// never payload text).
fn write_rejected_error(detail: &str) -> Value {
    json!({
        "ok": false,
        "error": {
            "code": "write_rejected",
            "message": "the store rejected the write; nothing was persisted",
            "detail": detail,
        }
    })
}

/// Maps an ingest error to the write envelope: a batch the daemon refused on
/// its merits is `write_rejected` (issue #560; nothing was persisted and a
/// retry gets the same answer), anything else is a `write_failed` transport
/// failure.
fn ingest_error_payload(error: &anyhow::Error) -> Value {
    error
        .downcast_ref::<crate::daemon::DaemonIngestRefused>()
        .map_or_else(
            || write_failed_error(&error.to_string()),
            |refused| write_rejected_error(&refused.detail()),
        )
}

/// Structured error for a write that failed in transport (daemon unreachable
/// mid-call, ingest HTTP failure, unparseable response).
///
/// `message` is the daemon client's own error text, which never contains
/// payload values.
fn write_failed_error(message: &str) -> Value {
    json!({
        "ok": false,
        "error": { "code": "write_failed", "message": message }
    })
}

// ── Argument helpers ──────────────────────────────────────────────────────────

fn opt_data_dir(data_dir: Option<&str>, default: &Path) -> PathBuf {
    data_dir.map_or_else(|| default.to_path_buf(), PathBuf::from)
}

/// Resolves the working-tree path a freshness verdict is computed against.
///
/// Defaults to the MCP server process's current directory, mirroring
/// `eg freshness`'s default `repo_path` of `.`. A missing/unresolvable default
/// degrades to an empty path, whose working-tree probe yields `no_git` and
/// therefore an `unknown` verdict — never a false `fresh`.
fn opt_repo_path(repo_path: Option<&str>) -> PathBuf {
    repo_path.map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        PathBuf::from,
    )
}

// ── Domain category mapping (matches the existing CLI inspect output) ─────────

#[allow(clippy::missing_const_for_fn)]
fn domain_category(domain: &str) -> &'static str {
    match domain {
        "codegraph" => "Deterministic Source Facts",
        "semantic" => "Derived Measurements",
        "agent_memory" => "Agent-Authored Claims",
        "project" => "Project/Work State",
        "artifact" => "Artifacts",
        "verification" => "Verification Evidence",
        "user_context" => "User Context",
        "log" => "Runtime Observations",
        _ => "Unknown Domain",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_daemon_is_told_from_one_that_refuses() {
        let lacks = |code: &str, message: &str| {
            let body = json!({ "error": { "code": code, "message": message } });
            lacks_verb(&DaemonQueryRejection::from_body(&body.to_string()).into())
        };
        assert!(lacks("bad_request", "unknown verb 'symbol_at'"));
        // A build that takes no `range` misses the `handle`.
        assert!(lacks("missing_field", "missing field params.handle"));
        assert!(!lacks("bad_request", "params.range must be BASE..HEAD"));
        assert!(!lacks("query_timeout", "over the budget"));
    }

    #[test]
    fn a_refusal_of_the_daemon_is_not_a_daemon_that_is_down() {
        let refused = |code: &str, message: &str| {
            let body = json!({"ok": false, "error": {"code": code, "message": message}});
            anyhow::Error::new(DaemonQueryRejection::from_body(&body.to_string()))
        };
        let slow = refused("query_timeout", "the query ran out of time");
        assert_eq!(daemon_query_error(&slow)["error"]["code"], "query_timeout");
        assert!(!lacks_verb(&slow));
        assert!(lacks_verb(&refused(
            "bad_request",
            "unknown verb 'blast_radius'"
        )));
        assert!(!lacks_verb(&refused("bad_request", "params.depth")));

        let down = anyhow::anyhow!("connection refused");
        assert_eq!(
            daemon_query_error(&down)["error"]["code"],
            "daemon_not_running"
        );
        assert!(!lacks_verb(&down));
    }

    #[test]
    fn repo_path_for_prefers_call_argument_then_server_flag_then_cwd() {
        let cwd = std::env::current_dir().unwrap_or_default();
        let plain = EgregoreMcpServer::new(PathBuf::from(".egregore"));
        assert_eq!(
            plain.repo_path_for(None),
            cwd,
            "no flag keeps the cwd default"
        );
        assert_eq!(plain.repo_path_for(Some("/call")), PathBuf::from("/call"));

        let pinned = plain.with_repo_path(PathBuf::from("/flag"));
        assert_eq!(pinned.repo_path_for(None), PathBuf::from("/flag"));
        assert_eq!(
            pinned.repo_path_for(Some("/call")),
            PathBuf::from("/call"),
            "a call's own repo_path still wins over --repo-path"
        );

        let served = EgregoreMcpServer::served(
            PathBuf::from(".egregore"),
            ServedPins {
                repo_path: PathBuf::from("/served"),
            },
        )
        .with_repo_path(PathBuf::from("/flag"));
        assert_eq!(
            served.repo_path_for(Some("/call")),
            PathBuf::from("/served"),
            "eg serve's pinned tree wins over both"
        );
    }

    #[test]
    fn daemon_refusal_maps_to_write_rejected_with_the_daemon_message() {
        let refused = crate::daemon::DaemonIngestRefused {
            status: 400,
            body: r#"{"error":{"code":"bad_request","message":"evidence link target 'codegraph:v1:x' is not a node record"}}"#.to_owned(),
        };
        let payload = ingest_error_payload(&anyhow::Error::new(refused));
        assert_eq!(payload["error"]["code"], "write_rejected");
        assert_eq!(
            payload["error"]["detail"],
            "evidence link target 'codegraph:v1:x' is not a node record"
        );
    }

    #[test]
    fn daemon_refusal_survives_added_context() {
        let refused = crate::daemon::DaemonIngestRefused {
            status: 409,
            body: "not json".to_owned(),
        };
        let error = anyhow::Error::new(refused).context("while recording");
        let payload = ingest_error_payload(&error);
        assert_eq!(payload["error"]["code"], "write_rejected");
        assert_eq!(payload["error"]["detail"], "not json");
    }

    #[test]
    fn transport_failure_stays_write_failed() {
        let payload = ingest_error_payload(&anyhow::anyhow!("daemon ingest failed with HTTP 503"));
        assert_eq!(payload["error"]["code"], "write_failed");
    }

    #[test]
    fn refusal_statuses_exclude_auth_and_server_failures() {
        use crate::daemon::DaemonIngestRefused;
        for status in [400, 409, 422] {
            assert!(DaemonIngestRefused::is_refusal_status(status), "{status}");
        }
        for status in [401, 403, 404, 408, 429, 500, 503] {
            assert!(!DaemonIngestRefused::is_refusal_status(status), "{status}");
        }
    }

    /// A slow tool leaves the async worker free. One worker thread runs both
    /// a tool that blocks and a task that only needs the worker; the task
    /// finishes while the tool still blocks (the `/health` starvation).
    #[test]
    fn a_blocking_tool_leaves_the_async_worker_free() {
        use std::sync::mpsc;
        use std::time::Duration;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime builds");
        let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
        let (release, wait) = mpsc::channel::<()>();
        let (started, tool_started) = mpsc::channel::<()>();
        let tool_slots = Arc::clone(&slots);
        let tool = runtime.spawn(async move {
            run_tool_off_the_workers(&tool_slots, move || {
                let _ = started.send(());
                // Blocks until the probe has run, or fails the test.
                wait.recv_timeout(Duration::from_secs(10)).is_ok()
            })
            .await
        });
        tool_started
            .recv_timeout(Duration::from_secs(10))
            .expect("the tool starts");
        let (answered, probe) = mpsc::channel::<&str>();
        runtime.spawn(async move {
            let _ = answered.send("answered");
        });
        assert_eq!(
            probe.recv_timeout(Duration::from_secs(5)),
            Ok("answered"),
            "the worker answered while the tool blocked"
        );
        release.send(()).expect("the tool waits");
        let finished = runtime.block_on(tool).expect("the tool task joins");
        assert_eq!(finished, Ok(true), "the tool ran to its end");
    }

    /// At most [`MAX_CONCURRENT_TOOL_CALLS`] tool calls run at once; the
    /// rest wait for a slot and then run.
    #[test]
    fn tool_calls_past_the_bound_wait_for_a_slot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime builds");
        let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let calls = MAX_CONCURRENT_TOOL_CALLS * 3;
        let answers = runtime.block_on(async {
            let mut handles = Vec::new();
            for _ in 0..calls {
                let slots = Arc::clone(&slots);
                let running = Arc::clone(&running);
                let peak = Arc::clone(&peak);
                handles.push(tokio::spawn(async move {
                    run_tool_off_the_workers(&slots, move || {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        running.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
                }));
            }
            let mut answers = 0;
            for handle in handles {
                if matches!(handle.await, Ok(Ok(()))) {
                    answers += 1;
                }
            }
            answers
        });
        assert_eq!(answers, calls, "every call ran");
        let peak = peak.load(Ordering::SeqCst);
        assert!(peak <= MAX_CONCURRENT_TOOL_CALLS, "peak {peak}");
        assert!(peak > 1, "calls ran side by side, peak {peak}");
    }

    /// A panic in a tool answers an internal error, and frees its slot.
    #[test]
    fn a_panicking_tool_answers_an_error_and_frees_its_slot() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime builds");
        let slots = Arc::new(Semaphore::new(1));
        let answer = runtime.block_on(run_tool_off_the_workers(&slots, || -> u8 {
            panic!("a tool bug")
        }));
        assert!(answer.is_err());
        assert_eq!(slots.available_permits(), 1, "the slot is free again");
    }
}
