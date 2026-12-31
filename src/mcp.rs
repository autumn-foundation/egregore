//! MCP server for Egregore tools — issue #53.
//!
//! Implements the Model Context Protocol using the [`rmcp`] crate and exposes
//! the tools that `crate::engine::tools` answers, eleven that read and three
//! that write:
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
//!   vector index (issue #182). The vectors are made of the code of now, by the
//!   model that also embeds the question.
//! - **`hot_paths`** — the span signatures by p95, error rate or count,
//!   for the Runtime tab of zerg.
//! - **`browse_nodes`** and **`node_neighbors`** — browse the nodes of the
//!   store and the edges of one node, for the index explorer of zerg
//!   (`crate::explore`).
//! - **`query`** — a question that the agent writes itself, in Cypher or AQL.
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
//! ## The store
//!
//! `eg serve` has its store open. Over stdio the store belongs to other
//! processes too: a read opens a private copy of `data_dir` (default
//! `.egregore`), and a write opens the store for as long as it takes
//! ([`crate::engine::local`]).
//!
//! ## Redaction
//!
//! Tool output never includes raw transcript text, patch hunks, issue bodies,
//! bearer tokens, or other protected artifact payloads. All structured output
//! is produced using the same field-level filtering applied by the CLI query
//! commands.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    handler::server::{tool::ToolCallContext, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResult, Extensions, Implementation, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerInfo,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::engine::local::{Local, is_taken};
use crate::engine::service::{Engine, EngineError, Loader, said as said_by_the_store};
use crate::engine::store::{Store, StoreError};
use crate::engine::tools::{self, Asked, AtQuestion, Evidence, RadiusQuestion, RangeQuestion};
pub use crate::evidence_answers::HotPathsArgs;
use crate::{adapters::STORE_CONTENDED_CODE, mcp_contract::MCP_CONTRACT_VERSION};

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
/// restriction the CLI enforces.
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
/// (`crate::engine::tools`).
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
    /// `eg query semantic` default) and is clamped to 100.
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

/// Parameters for the `query` tool, which the new store answers.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct QueryArgs {
    /// The query. Without it and `cursor`, the answer lists the labels, their
    /// properties, the links and an example.
    pub text: Option<String>,
    /// `cypher` (default) or `aql`.
    pub language: Option<String>,
    /// Values for the `$name` parameters of a Cypher query: texts, whole
    /// numbers, and yes or no.
    pub parameters: Option<serde_json::Map<String, Value>>,
    /// The `cursor` of the page before.
    pub cursor: Option<String>,
    /// Rows of a page: 100, at most 1,000.
    pub limit: Option<u64>,
    /// Path to the store, over stdio (default: the server's own).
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
    stores: Stores,
}

/// Where a server finds its store.
#[derive(Clone)]
enum Stores {
    /// Under `eg serve`: this process has the store open.
    Open(Arc<Engine>),
    /// Over stdio: other processes use the store too.
    Local(Arc<Local>),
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
/// Every tool is sync code, and a call can take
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

    /// The store that a tool reads.
    ///
    /// # Errors
    ///
    /// The answer of the tool, when there is no store or it does not open.
    fn reads(&self, data_dir: Option<&str>) -> Result<Arc<Engine>, String> {
        let local = match &self.stores {
            Stores::Open(engine) => return Ok(Arc::clone(engine)),
            Stores::Local(local) => local,
        };
        let dir = self.data_dir_for(data_dir);
        check_store(&dir)?;
        local.read(&dir).map_err(|error| match &error {
            EngineError::Store(store) => store_failed(store),
            _ => store_error("store_failed", &error.to_string()),
        })
    }

    /// Writes what an agent says.
    fn records(
        &self,
        data_dir: Option<&str>,
        write: impl FnOnce(&Store) -> Result<Value, tools::ToolError>,
    ) -> String {
        if let Stores::Open(engine) = &self.stores {
            return engine.record(write);
        }
        let dir = self.data_dir_for(data_dir);
        if let Err(answer) = check_store(&dir) {
            return answer;
        }
        match Local::write(&dir, write) {
            Ok(answer) => said_by_the_store(answer),
            Err(error) if is_taken(&error) => store_error(
                STORE_CONTENDED_CODE,
                &format!("{error}. Try again, or write through the `eg serve` that has it"),
            ),
            Err(error) => store_failed(&error),
        }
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

/// Refuses a directory that has no store of this eg.
///
/// # Errors
///
/// The answer of the tool.
fn check_store(dir: &Path) -> Result<(), String> {
    if Store::is_in(dir) {
        return Ok(());
    }
    let (code, message) = crate::cli::no_store(dir);
    Err(store_error(code, &message))
}

/// The error of a store, as the text of an answer.
fn store_error(code: &str, message: &str) -> String {
    json!({ "ok": false, "error": { "code": code, "message": message } }).to_string()
}

/// The answer when a store does not open.
fn store_failed(error: &StoreError) -> String {
    let code = match error {
        StoreError::Encryption(why) => why.code(),
        _ => "store_failed",
    };
    store_error(code, &error.to_string())
}

/// The model of `search_code` over stdio.
#[allow(clippy::unnecessary_wraps)]
fn code_model() -> Option<Loader> {
    #[cfg(feature = "embeddings")]
    return Some(Box::new(|| {
        Ok(Arc::new(crate::code_search::CodeModel::load()?))
    }));
    #[cfg(not(feature = "embeddings"))]
    None
}

/// The store that a tool reads. It ends the tool when that does not open.
macro_rules! store_to_read {
    ($server:ident, $args:ident) => {
        match $server.reads($args.data_dir.as_deref()) {
            Ok(engine) => engine,
            Err(answer) => return answer,
        }
    };
}

/// An argument, or nothing. The tool then says which one is missing.
fn said(text: Option<&String>) -> &str {
    text.map(String::as_str).unwrap_or_default()
}

/// The author of a claim, from the arguments that the three writers share.
macro_rules! engine_author {
    ($args:expr) => {
        tools::Author {
            agent: said($args.agent_id.as_ref()),
            kind: said($args.agent_kind.as_ref()),
            session: said($args.session_id.as_ref()),
            observed_at: said($args.observed_at.as_ref()),
            source: said($args.source_handle.as_ref()),
        }
    };
}

fn engine_evidence(targets: Option<&[RecordObservationEvidenceTarget]>) -> Vec<Evidence<'_>> {
    let targets = targets.unwrap_or_default().iter();
    targets
        .map(|target| Evidence {
            id: said(target.target_record_id.as_ref()),
            domain: said(target.target_domain.as_ref()),
            commit: target.as_of_commit.as_deref(),
        })
        .collect()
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
            stores: Stores::Local(Local::new(code_model)),
        }
    }

    /// Create the server that `eg serve` runs (ADR 0008): the store and
    /// working tree are pinned, and writes need the author header.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn served(data_dir: PathBuf, engine: Arc<Engine>, pins: ServedPins) -> Self {
        Self {
            default_data_dir: data_dir,
            default_repo_path: None,
            served: Some(pins),
            tool_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS)),
            stores: Stores::Open(engine),
        }
    }

    /// Returns a structured summary of the Egregore store: record counts by
    /// domain, schema versions, and repository identities.
    ///
    #[tool(description = "Returns a structured summary of the Egregore store: \
            record counts by domain, schema versions, and repository identities. \
            Successful responses carry a `freshness` object (verdict, stored \
            source-snapshot identity, working-tree state) so agents can gate \
            trust in the cited handles.")]
    #[must_use]
    pub fn inspect_store(&self, Parameters(args): Parameters<InspectStoreArgs>) -> String {
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        engine.answer(&repo_path, tools::inspect_store)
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
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        engine.answer(&repo_path, |store| {
            tools::symbol_context(store, &args.symbol_name, args.candidate.as_deref())
        })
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
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        engine.answer(&repo_path, |store| {
            tools::task_evidence(store, &args.id_or_handle)
        })
    }

    /// Returns the store-freshness verdict for the whole store — the same
    /// verdict the per-tool `freshness` objects carry — without requiring a
    /// symbol or task argument.
    #[tool(description = "Returns the store-freshness verdict for the whole \
            store: verdict (fresh / stale_head / stale_dirty / unknown), the \
            stored source-snapshot identity, and the working-tree state it was \
            compared against. Same verdict the inspect_store / symbol_context / \
            task_evidence `freshness` objects carry.")]
    #[must_use]
    pub fn store_freshness(&self, Parameters(args): Parameters<StoreFreshnessArgs>) -> String {
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        // The verdict that every answer carries is the whole answer.
        engine.answer(&repo_path, |_| Ok(json!({ "ok": true })))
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
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        engine.answer(&repo_path, |store| {
            tools::failure_history(store, &args.handle)
        })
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
    /// under the `agent_memory` domain only — the tool has no domain parameter, so
    /// agent-authored observations can never land in the deterministic
    /// `codegraph` domain. A dangling evidence target rejects the whole batch
    /// atomically: no partial record is ever persisted.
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
            the citable handle for the observation.")]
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
        let evidence = engine_evidence(args.evidence.as_deref());
        self.records(args.data_dir.as_deref(), |store| {
            let claim = tools::Observation {
                author: engine_author!(args),
                text: said(args.text.as_ref()),
                confidence: args.confidence,
                evidence: &evidence,
            };
            tools::record_observation(store, &claim)
        })
    }

    /// Semantic code search over the embedded vector index (issue #182).
    #[tool(description = "Semantic code search: embeds a natural-language \
            query with the default local model and ranks it against the \
            embedded vector index, returning the same ranked matches as \
            `eg query semantic` (record_id, score, name, repo_relative_path, \
            span, plus the embedding-provenance envelope and the confidence \
            verdict). It answers for functions and types (no tests or constants) \
            of the code of now; ask `symbol_at` with tx_as_of about the past. \
            Arguments: query (required, non-empty), data_dir (optional store \
            path), limit (optional, default 10, max 100), repo (optional: one \
            repository by name, remote or record ID). Under `eg serve` it \
            needs `--embed`. Read-only and deterministic.")]
    #[must_use]
    pub fn search_code(&self, Parameters(args): Parameters<SearchCodeArgs>) -> String {
        let trimmed = args.query.as_deref().map(str::trim).unwrap_or_default();
        if trimmed.is_empty() {
            let err = missing_argument_error("query");
            return serde_json::to_string(&err).unwrap_or_default();
        }
        let engine = store_to_read!(self, args);
        let given = |text: Option<&String>| text.is_some_and(|text| !text.trim().is_empty());
        if given(args.tx_as_of.as_ref()) {
            // The vectors are those of the code of now.
            return json!({
                "ok": false,
                "error": {
                    "code": "unsupported_combination",
                    "message": "search_code answers about the code of now; \
                                ask symbol_at with tx_as_of for one symbol",
                },
            })
            .to_string();
        }
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let repo = args.repo.as_deref().filter(|repo| !repo.trim().is_empty());
        engine.search_code(&repo_path, trimmed, args.limit, repo)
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
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        engine.answer(&repo_path, |store| {
            let question = AtQuestion {
                name: &args.symbol_name,
                commit: args.commit.as_deref(),
                as_of: args.as_of.as_deref(),
                tx_as_of: args.tx_as_of.as_deref(),
                candidate: args.candidate.as_deref(),
            };
            tools::symbol_at(store, &question)
        })
    }

    /// Returns the blast radius of a change to a code handle or commit range
    /// (ADR 0008): code leads, covering tests, untested symbols, in-flight
    /// tasks whose footprint meets the radius, prior failures and resolved
    /// runtime errors. Every row is a lead, never proof of breakage.
    ///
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
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let handle = args.handle.as_deref().filter(|handle| !handle.is_empty());
        let range = args.range.as_deref().filter(|range| !range.is_empty());
        if handle.is_some() && range.is_some() {
            return store_error(
                "unsupported_combination",
                "give exactly one of handle or range",
            );
        }
        if handle.is_none() && range.is_none() {
            return missing_argument_error("handle").to_string();
        }
        let depth = args
            .depth
            .map(|depth| usize::try_from(depth).unwrap_or(usize::MAX));
        let repo = args.repo.as_deref();
        let engine = store_to_read!(self, args);
        engine.answer(&repo_path, |store| match (handle, range) {
            (_, Some(range)) => tools::range_radius(store, &RangeQuestion { range, depth, repo }),
            (handle, None) => {
                let handle = handle.unwrap_or_default();
                let question = RadiusQuestion {
                    handle,
                    depth,
                    repo,
                };
                tools::blast_radius(store, &question)
            }
        })
    }

    /// Lists the nodes of the store that match a text, a kind, a
    /// domain and a repository, a page at a time, with the counts of each
    /// kind and domain. The read side of the zerg index explorer.
    #[tool(description = "Browse the nodes of the store: give any of `text` \
            (case-insensitive substring of the id, name, path or title), \
            `kind`, `domain` and `repo`. Returns one page of node rows \
            sorted by record ID (`limit`, default 50, at most 200), \
            `next_after` to pass as `after` for the next page, the `total` \
            match count, the counts of each kind and domain among the nodes \
            that match the text and repo, and every repository of the \
            store. A row shows the version at HEAD. Code that HEAD no longer \
            has keeps its row, with its last version and `status` `deleted` \
            instead of `live`; `total` and the counts include it. `outcome` \
            is `no_match` when nothing matches. Rows are \
            leads; the domain says how far to trust each one.")]
    #[must_use]
    pub fn browse_nodes(&self, Parameters(args): Parameters<BrowseNodesArgs>) -> String {
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        let query = crate::explore::BrowseQuery {
            text: args.text.as_deref(),
            kind: args.kind.as_deref(),
            domain: args.domain.as_deref(),
            repo: args.repo.as_deref(),
            after: args.after.as_deref(),
            limit: args.limit,
        };
        let engine = store_to_read!(self, args);
        engine.answer(&repo_path, |store| tools::browse_nodes(store, &query))
    }

    /// Returns one node, its fields, and the edges in and out of it with a
    /// row for the node at the other end. The read side of the zerg index
    /// explorer.
    #[tool(description = "One node of the store by record `id`: its row, \
            its fields (strings control-sanitized, free text capped), and \
            the edges in and out of it, each with its label and a row for \
            the node at the other end (`missing: true` when the store does \
            not hold it). The row and each edge have a `status`: `live`, or \
            `deleted` when HEAD no longer has it. Live edges come first. At \
            most `limit` edges per direction (default 100, at most 500); \
            `counts` and `labels` cover every edge, and `deleted_counts` \
            the deleted ones. Errors use \
            the stable envelope (no_match, missing_argument).")]
    #[must_use]
    pub fn node_neighbors(&self, Parameters(args): Parameters<NodeNeighborsArgs>) -> String {
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        engine.answer(&repo_path, |store| {
            tools::node_neighbors(store, &args.id, args.limit)
        })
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
        let engine = store_to_read!(self, args);
        let repo_path = self.repo_path_for(args.repo_path.as_deref());
        engine.answer(&repo_path, |store| tools::hot_paths(store, &args))
    }

    /// Answers a question that an agent writes itself (`docs/schema/tools.md`).
    /// Only a server with an open store lists it.
    #[tool(description = "Ask your own read-only question about the store, in \
            Cypher or AQL. Call it without arguments first: it lists the \
            labels, their properties, the links and an example. Use it when \
            no other tool answers the question. `parameters` fills `$name` in \
            a Cypher query. A long answer comes in pages: pass the `cursor` \
            of one page to get the next. Rows hold deleted nodes too, so ask \
            for `live = true` to leave them out. Rows are leads, never proof.")]
    #[must_use]
    pub fn query(&self, Parameters(args): Parameters<QueryArgs>) -> String {
        // A page belongs to the copy in which its query is open.
        let open = match (&self.stores, &args.cursor) {
            (Stores::Local(local), Some(_)) => {
                local.last(&self.data_dir_for(args.data_dir.as_deref()))
            }
            _ => None,
        };
        let engine = match open {
            Some(engine) => engine,
            None => store_to_read!(self, args),
        };
        let parameters = args.parameters.map(Value::Object);
        engine.query(&Asked {
            text: args.text.as_deref(),
            language: args.language.as_deref(),
            parameters: parameters.as_ref(),
            cursor: args.cursor.as_deref(),
            limit: args.limit,
        })
    }

    /// Records a live-authored failure into the `agent_memory` domain
    /// (ADR 0008), with the same rules as `eg write failure`.
    #[tool(description = "Records a failed attempt into the agent_memory \
            domain, as `eg write failure` does: failure_kind (command_failure, \
            patch_invalid, assumption_rejected, workflow_blocked), text \
            (redacted, bounded), source_handle, optional exit_code, and at \
            least one of failed_on (code or artifact record IDs) or \
            references_task (task record IDs). Under `eg serve` the author \
            comes from the Egregore-Author header. Returns the new record_id.")]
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
        self.records(args.data_dir.as_deref(), |store| {
            let ids = |ids: &Option<Vec<String>>| ids.clone().unwrap_or_default();
            let (failed_on, tasks) = (ids(&args.failed_on), ids(&args.references_task));
            let claim = tools::Failure {
                author: engine_author!(args),
                kind: said(args.failure_kind.as_ref()),
                text: said(args.text.as_ref()),
                exit_code: args.exit_code,
                failed_on: &failed_on.iter().map(String::as_str).collect::<Vec<_>>(),
                tasks: &tasks.iter().map(String::as_str).collect::<Vec<_>>(),
            };
            tools::record_failure(store, &claim)
        })
    }

    /// Records a live-authored decision into the `agent_memory` domain
    /// (ADR 0008), with the same rules as `eg write decision`.
    #[tool(description = "Records a decision into the agent_memory domain, \
            as `eg write decision` does: decision_text, rationale_summary, \
            scope, confidence in [0,1], source_handle, and at least one \
            evidence target (codegraph or verification). A decision is an \
            agent claim, never evidence for itself. Under `eg serve` the \
            author comes from the Egregore-Author header. Returns the new \
            record_id.")]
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
        let evidence = engine_evidence(args.evidence.as_deref());
        self.records(args.data_dir.as_deref(), |store| {
            let claim = tools::Decision {
                author: engine_author!(args),
                text: said(args.decision_text.as_ref()),
                rationale: said(args.rationale_summary.as_ref()),
                scope: said(args.scope.as_ref()),
                confidence: args.confidence,
                evidence: &evidence,
            };
            tools::record_decision(store, &claim)
        })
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
            let call = ToolCallContext::new(&server, request, context);
            runtime.block_on(Self::tool_router().call(call))
        })
        .await?
    }

    /// The tools that this server can answer.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(
            Self::tool_router().list_all(),
        ))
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
                When no other tool answers a question, `query` takes one that \
                you write in Cypher or AQL; call it without arguments first. \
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
    let server = EgregoreMcpServer::new(default_data_dir.to_path_buf());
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

#[cfg(test)]
mod tests {
    use super::*;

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

        let dir = tempfile::tempdir().expect("tempdir");
        let served = EgregoreMcpServer::served(
            PathBuf::from(".egregore"),
            Engine::open(dir.path(), None).expect("a new store"),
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
