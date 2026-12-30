//! Local daemon for shared Egregore store access.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt::Write as _,
    fs::{self, File, OpenOptions, TryLockError as FileTryLockError},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, TryLockError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use chrono::DateTime;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;

mod receipts;

use receipts::{IdempotencyEntry, IdempotencyFile, IdempotencyStore, ReceiptSweep, oldest_kept};

use crate::{
    adapters::{
        AdapterError, DanglingCitationPolicy, EmbeddedAletheiaSink, ExpectedRecordState,
        IngestReport, ingest_records_with_policy,
    },
    cli::covering_tests::covering_tests_response_value,
    cli::locate::locate_response_value,
    identity::{is_local_remote_url, repository_id_matches_payload},
    idle_release::{KEEP_IDLE, release_when_idle},
    ir::{
        AGENT_MEMORY_SCHEMA_VERSION, ARTIFACT_SCHEMA_VERSION, EdgeLabel, EvidenceLink, GraphRecord,
        IdentitySource, NodeKind, OutputHandle, PROJECT_SCHEMA_VERSION,
        SEMANTIC_DRIFT_REPLAY_SCORE_TOLERANCE, SEMANTIC_SCHEMA_VERSION,
        USER_CONTEXT_SCHEMA_VERSION, UserContextFields, UserContextScope,
        VERIFICATION_SCHEMA_VERSION, agent_memory_stable_id, user_context_stable_id,
    },
    query as graph_query,
    run_log::{DAEMON_RUN_FILE, RunRecord, StopReason, on_stop_signal},
    schema_version::{
        RecordVersion, UNKNOWN_SCHEMA_VERSION_CODE, UnknownSchemaVersion, accepted_record_tuples,
        validate_record_version,
    },
};

#[cfg(feature = "embeddings")]
mod code_search;
mod tool_answers;
pub use tool_answers::ToolAnswer;
mod packed_records;
mod snapshots;
mod start;

use packed_records::PackedRecords;
use snapshots::{CurrentState, StoreSnapshots, StoredRecords};
pub use start::{DaemonStartError, run_background_child, start_background};

const RUNTIME_DIR_SUFFIX: &str = ".egregore-runtime";
const LOCK_FILE: &str = "egregored.lock";
const METADATA_FILE: &str = "egregored.json";
const IDEMPOTENCY_FILE: &str = "idempotency.json";
/// Schema version for the daemon runtime directory metadata contract.
///
/// Documented in `docs/schema/daemon-runtime.md`.
pub const DAEMON_RUNTIME_SCHEMA_VERSION: u32 = 1;
/// Environment variable that names a daemon data directory for discovery.
pub const EGREGORE_DATA_DIR_ENV: &str = "EGREGORE_DATA_DIR";
const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 37_383;
const START_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
/// The client wait for `POST /v1/admin/checkpoint` and for one batch of a
/// batched ingest. Both take longer as the store grows: a checkpoint
/// rewrites every index, and a batch holds up to 20,000 records. The caller
/// bounds the whole ingest, as `eg serve` does with `--feed-timeout-secs`.
const CLIENT_LONG_OPERATION_TIMEOUT: Duration = Duration::from_mins(10);
/// How much sooner than its client the daemon stops waiting for an admitted
/// write, so its answer arrives before the client gives up on the socket.
const WRITE_WAIT_MARGIN: Duration = Duration::from_secs(5);
/// How long a write request waits for its write when it names no `wait_ms`.
const DEFAULT_WRITE_WAIT: Duration = CLIENT_OPERATION_TIMEOUT.saturating_sub(WRITE_WAIT_MARGIN);
/// The longest `wait_ms` a write request may name.
const MAX_WRITE_WAIT: Duration = CLIENT_LONG_OPERATION_TIMEOUT.saturating_sub(WRITE_WAIT_MARGIN);
/// Connections the daemon serves at once beyond the writes its queue holds.
/// A waiting write keeps its connection, so without this headroom a full
/// queue would leave no connection for `GET /v1/health`.
const CONNECTION_HEADROOM: usize = 64;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_LIMIT: usize = 1024 * 1024 * 32;
const INLINE_PAYLOAD_CEILING: u64 = 16 * 1024;

/// Configuration for launching the daemon.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// `AletheiaDB` data directory.
    pub data_dir: PathBuf,
    /// Loopback host to bind.
    pub host: String,
    /// TCP port. `0` asks the OS to choose.
    pub port: u16,
    /// Bounded write queue capacity.
    pub write_queue_capacity: usize,
    /// Access-token lifetime in milliseconds (issue #70). `Some(ttl)` enables
    /// token rotation: the daemon issues a fresh bearer token every `ttl`
    /// milliseconds, publishes it in `egregored.json`
    /// (`token_expires_at_unix_ms`), and keeps the superseded token valid for
    /// a cutover window of `ttl / 2`. `None` disables rotation (v1 behavior:
    /// one token for the daemon lifetime, `token_expires_at_unix_ms` is null).
    pub token_ttl_ms: Option<u64>,
    /// Keep a vector for each symbol of the store, so that `code_search` finds
    /// code by meaning (ADR `vectors-beside-the-store`). Off by default: the
    /// first start with it downloads an 18 MB model.
    pub embed: bool,
}

impl DaemonConfig {
    /// Creates a daemon config for a data directory.
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            write_queue_capacity: 64,
            token_ttl_ms: None,
            embed: false,
        }
    }
}

/// Runtime state written to `egregored.json`.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    /// The daemon held the lease when it last wrote metadata.
    #[default]
    Running,
    /// The daemon stopped gracefully and released the lease.
    Stopped,
    /// A startup or client-side stale-file check found lingering metadata with no held lease.
    Crashed,
}

/// Reserved transport kinds for future daemon transports.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonTransportKind {
    /// Loopback HTTP transport used by v1.
    Http,
    /// Reserved Unix-domain socket transport.
    Unix,
    /// Reserved Windows named-pipe transport.
    Pipe,
}

/// Reserved transport descriptor for future multi-transport metadata.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct DaemonTransport {
    /// Transport kind.
    pub kind: DaemonTransportKind,
    /// Address, socket path, or pipe name.
    pub address: String,
}

/// Metadata written by a daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonMetadata {
    /// Runtime metadata schema version.
    #[serde(default = "daemon_runtime_schema_version")]
    pub schema_version: u32,
    /// Daemon process ID.
    pub pid: u32,
    /// Bound TCP address.
    pub address: String,
    /// Local bearer token.
    pub token: String,
    /// Store data directory.
    pub data_dir: PathBuf,
    /// Daemon version.
    pub version: String,
    /// Unix milliseconds when the daemon started.
    pub started_at_unix_ms: u128,
    /// Last-known daemon lifecycle state.
    #[serde(default)]
    pub state: DaemonState,
    /// Reserved wire API version field. Null in v1 runtime metadata.
    #[serde(default)]
    pub api_version: Option<String>,
    /// Reserved future transport descriptors. Null in v1 runtime metadata.
    #[serde(default)]
    pub transports: Option<Vec<DaemonTransport>>,
    /// Reserved future token-rotation expiry. Null in v1 runtime metadata.
    #[serde(default)]
    pub token_expires_at_unix_ms: Option<u128>,
    /// Reserved future multi-daemon index pointer. Null in v1 runtime metadata.
    #[serde(default)]
    pub daemons_index_url: Option<String>,
    /// Storage mode of the store the daemon serves (issue #54): `plaintext`
    /// (default) or `encrypted`. Defaults to plaintext for metadata written
    /// before the field existed.
    #[serde(default = "default_storage_mode")]
    pub storage_mode: String,
    /// Non-secret key-source type token for an encrypted store (issue #54):
    /// `file` or `passphrase_file`. `None` for plaintext stores. Never key
    /// material.
    #[serde(default)]
    pub key_source: Option<String>,
}

const fn daemon_runtime_schema_version() -> u32 {
    DAEMON_RUNTIME_SCHEMA_VERSION
}

/// Default storage mode for daemon metadata written before issue #54.
fn default_storage_mode() -> String {
    "plaintext".to_owned()
}

/// Response returned by daemon-backed ingestion.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct DaemonIngestResponse {
    /// Number of records attempted.
    pub attempted: usize,
    /// Number of records written and read back.
    pub succeeded: usize,
    /// Number of failed records.
    pub failed: usize,
    /// Per-record failures.
    pub failures: Vec<DaemonIngestFailure>,
    /// Record IDs included in the request.
    pub record_ids: Vec<String>,
    /// True when returned from the idempotency cache.
    pub idempotent: bool,
    /// Records newly written (or superseding a prior version) by this ingest
    /// (issue #130). `#[serde(default)]` keeps idempotency-cache entries
    /// persisted by older binaries deserializable.
    #[serde(default)]
    pub inserted: usize,
    /// Records skipped because the store already held byte-identical state
    /// (issue #130). `#[serde(default)]` keeps idempotency-cache entries
    /// persisted by older binaries deserializable.
    #[serde(default)]
    pub unchanged: usize,
}

/// One daemon ingest failure.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct DaemonIngestFailure {
    /// Stable record ID.
    pub record_id: String,
    /// Failure message.
    pub message: String,
}

impl DaemonIngestResponse {
    fn from_report(report: IngestReport, record_ids: Vec<String>, idempotent: bool) -> Self {
        Self {
            attempted: report.attempted,
            succeeded: report.succeeded,
            failed: report.failed,
            failures: report
                .failures
                .into_iter()
                .map(|failure| DaemonIngestFailure {
                    record_id: failure.record_id,
                    message: failure.message,
                })
                .collect(),
            record_ids,
            idempotent,
            inserted: report.inserted,
            unchanged: report.unchanged,
        }
    }
}

/// Exclusive embedded-store lease for one data directory.
///
/// Holding this value means the current process is the only process that should
/// open the embedded `AletheiaDB` store for mutation.
pub struct StoreLease {
    file: File,
    path: PathBuf,
}

impl std::fmt::Debug for StoreLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreLease")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl StoreLease {
    /// Acquires the embedded-store lease for a data directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the runtime directory or lock file cannot be opened,
    /// or another process already holds the lease.
    pub fn acquire(data_dir: &Path) -> Result<Self> {
        Self::try_acquire(data_dir)?.ok_or_else(|| {
            anyhow!(
                "embedded store is already leased for {}",
                data_dir.display()
            )
        })
    }

    /// Attempts to acquire the embedded-store lease without treating a held
    /// lease as an error.
    ///
    /// Returns `Ok(None)` when another live process holds the lease (lock
    /// contention) and `Err` only for real I/O or permission failures. The
    /// embedded adapter uses this distinction to raise the structured
    /// `store_contended` error (issue #200).
    pub(crate) fn try_acquire(data_dir: &Path) -> Result<Option<Self>> {
        let path = lock_path(data_dir)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        reject_runtime_symlink(&path, "runtime file")?;
        // On Windows: a pre-existing lock file with a broad ACL may already be
        // held open by another process. Rewriting the ACL after we open the file
        // does not revoke that earlier handle, so we reject startup rather than
        // silently repairing a file that another principal can already read.
        #[cfg(windows)]
        if path.exists() {
            check_runtime_file_acl_safe_for_read(&path)?;
        }
        let file = options
            .open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        enforce_runtime_file_permissions(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file, path })),
            Err(error) if lock_error_is_contention(&error) => Ok(None),
            Err(error) => Err(io::Error::from(error))
                .with_context(|| format!("failed to lock {}", path.display())),
        }
    }

    fn write_metadata(&mut self, metadata: &DaemonMetadata) -> Result<()> {
        let contents = serde_json::to_vec_pretty(metadata)?;
        self.file
            .set_len(0)
            .with_context(|| format!("failed to truncate {}", self.path.display()))?;
        self.file
            .seek(SeekFrom::Start(0))
            .with_context(|| format!("failed to seek {}", self.path.display()))?;
        self.file
            .write_all(&contents)
            .with_context(|| format!("failed to write {}", self.path.display()))?;
        self.file
            .sync_all()
            .with_context(|| format!("failed to sync {}", self.path.display()))
    }
}

impl Drop for StoreLease {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn lock_path(data_dir: &Path) -> Result<PathBuf> {
    let runtime_dir = ensure_runtime_dir(data_dir)?;
    Ok(runtime_dir.join(LOCK_FILE))
}

fn remove_metadata_if_store_unleased(data_dir: &Path) -> Result<bool> {
    let Some(_lease) = StoreLease::try_acquire(data_dir)? else {
        return Ok(false);
    };
    let path = metadata_path(data_dir);
    if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("failed to remove stale {}", path.display()))?;
    }
    Ok(true)
}

fn mark_metadata_crashed_if_store_unleased(data_dir: &Path) -> Result<bool> {
    let Some(_lease) = StoreLease::try_acquire(data_dir)? else {
        return Ok(false);
    };
    let Ok(metadata) = read_metadata(data_dir) else {
        return Ok(true);
    };
    if metadata.state == DaemonState::Stopped {
        return Ok(true);
    }
    let crashed = DaemonMetadata {
        state: DaemonState::Crashed,
        ..metadata
    };
    write_metadata(data_dir, &crashed)?;
    Ok(true)
}

fn store_is_unleased(data_dir: &Path) -> Result<bool> {
    Ok(StoreLease::try_acquire(data_dir)?.is_some())
}

fn already_running_error(data_dir: &Path, metadata: &DaemonMetadata) -> anyhow::Error {
    anyhow!(
        "daemon already running for {} at {} (pid {}, runtime dir {})",
        data_dir.display(),
        metadata.address,
        metadata.pid,
        runtime_dir(data_dir).display()
    )
}

/// Names the address that could not be bound. A held port adds the remedy,
/// because the default port sits inside Linux's ephemeral range and any
/// unrelated connection can hold it (issue #668).
fn bind_error(config: &DaemonConfig, error: io::Error) -> anyhow::Error {
    let held = error.kind() == io::ErrorKind::AddrInUse;
    let context = format!("failed to bind {}:{}", config.host, config.port);
    if held {
        anyhow!(
            "{context}: {error}; another process holds the port, so pass `--port 0` to let the OS choose a free one"
        )
    } else {
        anyhow::Error::new(error).context(context)
    }
}

#[derive(Clone)]
struct ServerState {
    tokens: Arc<TokenRotationState>,
    store_identity: String,
    sink: Arc<RwLock<EmbeddedAletheiaSink>>,
    write_tx: mpsc::SyncSender<WriteCommand>,
    jobs: Arc<Mutex<BTreeMap<String, JobStatus>>>,
    agents: Arc<Mutex<BTreeMap<AgentSessionKey, AgentStatus>>>,
    idempotency: Arc<Mutex<IdempotencyStore>>,
    shutdown: Arc<AtomicBool>,
    pressure: Arc<PressureTracker>,
    /// Monotonic per-class error counters surfaced in `GET /v1/status` (#61).
    error_counters: Arc<ErrorCounters>,
    /// The write count (`store_generation` in `GET /v1/status`) and the
    /// full reads of the store kept under it ([`StoreSnapshots`]).
    snapshots: Arc<StoreSnapshots>,
    /// Storage mode of the served store (issue #54): `plaintext`/`encrypted`.
    storage_mode: String,
    /// Non-secret key-source type token (`file`/`passphrase_file`), if encrypted.
    key_source: Option<String>,
    /// The code vectors, when [`DaemonConfig::embed`] asks for them.
    #[cfg(feature = "embeddings")]
    code_search: Option<Arc<code_search::CodeSearch>>,
}

/// Verdict of bearer-token validation against the daemon's rotation state
/// (issue #70).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthVerdict {
    /// The presented bearer is the current token, or a superseded token still
    /// inside the documented cutover window.
    Authorized,
    /// The presented bearer is a token the daemon issued but superseded past
    /// the cutover window. The request is rejected with `token_rotated` so the
    /// client can re-read `egregored.json` and retry once.
    Superseded,
    /// No bearer was presented, or the bearer is not a token this daemon
    /// issued (or issued so long ago it left the bounded history). The
    /// request is rejected with `unauthorized`.
    Denied,
}

/// Constant-time byte equality for bearer-token validation (issue #70).
///
/// Differences accumulate with bitwise OR and no data-dependent branches, so
/// validation time does not leak token content. Length mismatch short-circuits:
/// daemon tokens are fixed-length, so length is not a secret.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// One issued token generation: the raw bearer value plus its lifecycle
/// timestamps. Raw values live only in daemon memory, never in logs,
/// diagnostics, or wire output (issue #70 redaction policy).
struct TokenGeneration {
    token: String,
    issued_at_unix_ms: u128,
    /// `None` while this generation is current; `Some(t)` once superseded at `t`.
    superseded_at_unix_ms: Option<u128>,
}

/// Live access-token rotation state for one daemon process (issue #70).
///
/// The daemon accepts the current token plus superseded tokens inside the
/// cutover window (`ttl / 2`). Superseded tokens past the window but inside
/// the bounded history (`ttl` beyond the window) report [`AuthVerdict::Superseded`];
/// anything older or unknown reports [`AuthVerdict::Denied`], so history stays
/// bounded and stale tokens fail closed.
struct TokenRotationState {
    generations: RwLock<Vec<TokenGeneration>>,
    /// Token lifetime in milliseconds; `None` disables rotation.
    ttl_ms: Option<u64>,
    /// Total rotations performed; surfaced in `GET /v1/status`.
    rotations: AtomicU64,
}

impl TokenRotationState {
    fn new(token: String, ttl_ms: Option<u64>) -> Self {
        let now = unix_ms();
        Self {
            generations: RwLock::new(vec![TokenGeneration {
                token,
                issued_at_unix_ms: now,
                superseded_at_unix_ms: None,
            }]),
            ttl_ms,
            rotations: AtomicU64::new(0),
        }
    }

    const fn rotation_enabled(&self) -> bool {
        self.ttl_ms.is_some()
    }

    /// Cutover window in milliseconds: half the token lifetime.
    fn cutover_grace_ms(&self) -> u128 {
        self.ttl_ms.map_or(0, |ttl| u128::from(ttl) / 2)
    }

    /// How long past the cutover window a superseded token stays
    /// distinguishable from an unknown one: one full token lifetime.
    fn history_retention_ms(&self) -> u128 {
        self.ttl_ms.map_or(0, u128::from)
    }

    /// Validates a presented bearer with the wall clock.
    fn authorize(&self, presented: &str) -> AuthVerdict {
        self.authorize_at(presented, unix_ms())
    }

    /// Validates a presented bearer at an explicit instant (deterministic
    /// under test; the daemon always passes the wall clock).
    fn authorize_at(&self, presented: &str, now_unix_ms: u128) -> AuthVerdict {
        let presented = presented.as_bytes();
        let generations = self
            .generations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let grace_ms = self.cutover_grace_ms();
        let retention_ms = self.history_retention_ms();
        for generation in generations.iter().rev() {
            if constant_time_eq(generation.token.as_bytes(), presented) {
                return match generation.superseded_at_unix_ms {
                    None => AuthVerdict::Authorized,
                    Some(superseded_at) if now_unix_ms < superseded_at + grace_ms => {
                        AuthVerdict::Authorized
                    }
                    Some(superseded_at)
                        if now_unix_ms < superseded_at + grace_ms + retention_ms =>
                    {
                        AuthVerdict::Superseded
                    }
                    _ => AuthVerdict::Denied,
                };
            }
        }
        AuthVerdict::Denied
    }

    /// Validates the `authorization` header against the rotation state.
    fn authorize_presented(&self, headers: &HashMap<String, String>) -> AuthVerdict {
        let presented = headers
            .get("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or("");
        self.authorize(presented)
    }

    /// Commits a rotation at an explicit instant: the current generation is
    /// superseded and `token` becomes current. Prunes generations that aged
    /// out of the bounded history so memory stays proportional to the token
    /// lifetime, not daemon uptime.
    fn commit_rotation_at(&self, token: String, now_unix_ms: u128) {
        let grace_ms = self.cutover_grace_ms();
        let retention_ms = self.history_retention_ms();
        {
            let mut generations = self
                .generations
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            generations.retain(|generation| {
                generation
                    .superseded_at_unix_ms
                    .is_none_or(|superseded_at| {
                        now_unix_ms < superseded_at + grace_ms + retention_ms
                    })
            });
            if let Some(current) = generations.last_mut() {
                current.superseded_at_unix_ms = Some(now_unix_ms);
            }
            generations.push(TokenGeneration {
                token,
                issued_at_unix_ms: now_unix_ms,
                superseded_at_unix_ms: None,
            });
        }
        self.rotations.fetch_add(1, Ordering::SeqCst);
    }

    /// Unix milliseconds when the current token rotates, or `None` when
    /// rotation is disabled. Published in `egregored.json` and `GET /v1/status`.
    fn current_expiry_unix_ms(&self) -> Option<u128> {
        let ttl_ms = self.ttl_ms?;
        let generations = self
            .generations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        generations
            .last()
            .map(|current| current.issued_at_unix_ms + u128::from(ttl_ms))
    }

    fn rotation_count(&self) -> u64 {
        self.rotations.load(Ordering::SeqCst)
    }

    /// Rotation block for `GET /v1/status`: expiry state and rotation status
    /// only — never token material (issue #70 redaction policy).
    fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.rotation_enabled(),
            "token_expires_at_unix_ms": self.current_expiry_unix_ms(),
            "cutover_grace_ms": self.ttl_ms.map(|ttl| ttl / 2),
            "rotations": self.rotation_count(),
        })
    }
}

struct WriteCommand {
    idempotency_key: String,
    payload_hash: String,
    records: Vec<GraphRecord>,
    /// Dangling-citation policy for this write (issue #241).
    dangling_citation_policy: DanglingCitationPolicy,
    /// Whether the write persists the store indexes after it commits. A
    /// batched ingest clears it on every batch but the last: a persist
    /// rewrites every index of the store, so a persist per batch makes a long
    /// ingest quadratic. The WAL keeps each batch durable either way.
    persist_indexes: bool,
    /// Shared with the request that waits for this write.
    ticket: Arc<WriteTicket>,
    response_tx: mpsc::Sender<WriteResult>,
}

/// Settles, once, whether a queued write runs or its request gave up on it.
///
/// The write worker calls [`Self::start`] and the waiting request calls
/// [`Self::expire`]. Exactly one of the two succeeds, so a request that
/// expired its write can say that nothing was written, and the worker never
/// runs a write that nobody waits for.
#[derive(Debug)]
struct WriteTicket {
    state: AtomicU8,
    queued_at: Instant,
}

impl WriteTicket {
    const QUEUED: u8 = 0;
    const STARTED: u8 = 1;
    const EXPIRED: u8 = 2;

    fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::QUEUED),
            queued_at: Instant::now(),
        }
    }

    /// Claims the write for the worker. `false`: the request gave up first.
    fn start(&self) -> bool {
        self.leave_queue(Self::STARTED)
    }

    /// Gives the write up. `false`: the worker already started it.
    fn expire(&self) -> bool {
        self.leave_queue(Self::EXPIRED)
    }

    fn leave_queue(&self, to: u8) -> bool {
        self.state
            .compare_exchange(Self::QUEUED, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

/// One stage of a write, timed for `write_stages` in `GET /v1/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteStage {
    /// From admission until the worker takes the write.
    QueueWait,
    /// The checks before the write, and the edges made from evidence links.
    Validate,
    /// Writing the idempotency receipts, before and after the write.
    Receipt,
    /// Writing the records, with the wait for the store lock.
    Ingest,
    /// Persisting the store indexes, which runs after the writer's answer.
    IndexPersist,
}

impl WriteStage {
    const ALL: [Self; 5] = [
        Self::QueueWait,
        Self::Validate,
        Self::Receipt,
        Self::Ingest,
        Self::IndexPersist,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::QueueWait => "queue_wait",
            Self::Validate => "validate",
            Self::Receipt => "receipt",
            Self::Ingest => "ingest",
            Self::IndexPersist => "index_persist",
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct StageTiming {
    count: u64,
    last: Duration,
    max: Duration,
    total: Duration,
}

/// The time the write path spent in each [`WriteStage`] since the daemon
/// started.
#[derive(Debug, Default)]
struct WriteTimings {
    stages: Mutex<[StageTiming; WriteStage::ALL.len()]>,
}

impl WriteTimings {
    fn record(&self, stage: WriteStage, took: Duration) {
        let mut stages = self
            .stages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = stages[stage as usize];
        stages[stage as usize] = StageTiming {
            count: before.count + 1,
            last: took,
            max: before.max.max(took),
            total: before.total + took,
        };
        drop(stages);
    }

    /// Times `stage` until the clock drops, so a stage that fails counts too.
    fn time(&self, stage: WriteStage) -> StageClock<'_> {
        StageClock {
            timings: self,
            stage,
            started: Instant::now(),
        }
    }

    fn snapshot_json(&self) -> serde_json::Value {
        let stages = *self
            .stages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ms = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        WriteStage::ALL
            .iter()
            .zip(stages)
            .map(|(stage, timing)| {
                (
                    stage.as_str().to_owned(),
                    json!({
                        "count": timing.count,
                        "last_ms": ms(timing.last),
                        "max_ms": ms(timing.max),
                        "total_ms": ms(timing.total),
                    }),
                )
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }
}

struct StageClock<'a> {
    timings: &'a WriteTimings,
    stage: WriteStage,
    started: Instant,
}

impl Drop for StageClock<'_> {
    fn drop(&mut self) {
        self.timings.record(self.stage, self.started.elapsed());
    }
}

/// The connections the daemon serves at once.
///
/// At the cap the accept loop takes no new connection, so the next one waits
/// in the listen backlog and holds no thread and no request body.
struct ConnectionSlots {
    open: Arc<AtomicUsize>,
    capacity: usize,
}

impl ConnectionSlots {
    fn new(capacity: usize) -> Self {
        Self {
            open: Arc::new(AtomicUsize::new(0)),
            capacity,
        }
    }

    /// A slot, held until the guard drops, or `None` at the cap.
    ///
    /// Only the accept loop takes slots, so the check and the take need not
    /// be one step.
    fn take(&self) -> Option<ConnectionSlot> {
        if self.open.load(Ordering::SeqCst) >= self.capacity {
            return None;
        }
        self.open.fetch_add(1, Ordering::SeqCst);
        Some(ConnectionSlot(Arc::clone(&self.open)))
    }
}

struct ConnectionSlot(Arc<AtomicUsize>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Retry-after hint (milliseconds) returned with every `queue_full` rejection.
///
/// Frozen as part of the daemon pressure contract documented in
/// `docs/schema/daemon-api.md`. Agents must wait at least this long before
/// retrying an overloaded write with the same idempotency key.
const QUEUE_FULL_RETRY_AFTER_MS: u64 = 500;

/// Retry-after hint (milliseconds) returned with every `shutdown_in_progress`
/// rejection.
const SHUTDOWN_RETRY_AFTER_MS: u64 = 2_000;

/// Retry-after hint (milliseconds) returned with every `write_pending` answer.
const WRITE_PENDING_RETRY_AFTER_MS: u64 = 2_000;

/// Maximum number of recent pressure-transition events retained for operator
/// inspection. The buffer is bounded so diagnostics never grow without limit.
const PRESSURE_EVENT_CAPACITY: usize = 32;
/// Maximum byte length of a `request_id` retained in a pressure diagnostic
/// event or structured log. `request_id` is caller-controlled and bounded only
/// by the request body limit, so the diagnostic copy is truncated to keep
/// `recent_events` and logs bounded. The full id is still echoed to the caller
/// in the `queue_full` error envelope.
const PRESSURE_REQUEST_HANDLE_MAX_BYTES: usize = 64;

/// Truncates a caller-supplied request handle to a bounded length on a UTF-8
/// char boundary, appending an ellipsis when truncation occurred.
fn truncate_request_handle(request_id: &str) -> String {
    if request_id.len() <= PRESSURE_REQUEST_HANDLE_MAX_BYTES {
        return request_id.to_owned();
    }
    let mut end = PRESSURE_REQUEST_HANDLE_MAX_BYTES;
    while end > 0 && !request_id.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &request_id[..end])
}

/// Machine-readable write-admission pressure classification surfaced by
/// `GET /v1/status`.
///
/// `idle` and `busy` both mean the daemon is accepting writes; `saturated`
/// means the bounded write queue rejected at least one write and is shedding
/// load via `queue_full`. The daemon is alive in every state — `saturated` is
/// backpressure, not failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PressureState {
    /// No writes are queued or in flight.
    Idle,
    /// Writes are queued or in flight but the queue is admitting them.
    Busy,
    /// The bounded write queue is shedding load with `queue_full`.
    Saturated,
}

impl PressureState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Busy => "busy",
            Self::Saturated => "saturated",
        }
    }
}

/// One structured diagnostic event recorded when the daemon enters or leaves
/// saturation. Carries only bounded metadata — never submitted payload bodies,
/// graph records, command output, or secrets.
#[derive(Debug, Clone, Serialize)]
struct PressureEvent {
    /// Unix milliseconds when the transition occurred.
    at_unix_ms: u128,
    /// `entered_saturation` or `exited_saturation`.
    transition: &'static str,
    /// Route or operation class that triggered the transition.
    operation: &'static str,
    /// Stable error code associated with the transition.
    code: &'static str,
    /// Caller request handle (`request_id`), or a worker sentinel on recovery.
    request_id: String,
}

/// Tracks bounded write-admission pressure for the daemon.
///
/// The bounded `mpsc::sync_channel` write queue does not expose its depth, so
/// the tracker maintains an in-flight counter incremented on every accepted
/// write and decremented when the worker finishes one. Saturation is sticky:
/// it is raised on the first `queue_full` rejection and cleared once the
/// backlog drains to the recovery watermark, so a momentarily full queue is
/// still reported as `saturated` until it actually recovers.
struct PressureTracker {
    capacity: usize,
    inflight: AtomicUsize,
    /// When each in-flight write was admitted (Unix milliseconds), oldest
    /// first. The one worker finishes writes in the order they came.
    admitted_at: Mutex<VecDeque<u64>>,
    /// Held while a request counts its write and sends it to the queue, so
    /// `admitted_at` keeps the order of the queue and a rollback takes back
    /// its own entry.
    admission: Mutex<()>,
    timings: WriteTimings,
    saturated: AtomicBool,
    total_rejections: AtomicU64,
    saturation_transitions: AtomicU64,
    last_saturated_at_unix_ms: AtomicU64,
    last_recovered_at_unix_ms: AtomicU64,
    events: Mutex<VecDeque<PressureEvent>>,
}

impl PressureTracker {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inflight: AtomicUsize::new(0),
            admitted_at: Mutex::new(VecDeque::new()),
            admission: Mutex::new(()),
            timings: WriteTimings::default(),
            saturated: AtomicBool::new(false),
            total_rejections: AtomicU64::new(0),
            saturation_transitions: AtomicU64::new(0),
            last_saturated_at_unix_ms: AtomicU64::new(0),
            last_recovered_at_unix_ms: AtomicU64::new(0),
            events: Mutex::new(VecDeque::new()),
        }
    }

    fn admitted_at(&self) -> std::sync::MutexGuard<'_, VecDeque<u64>> {
        self.admitted_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records that a write was admitted to the bounded queue.
    fn on_enqueue(&self) {
        self.admitted_at().push_back(unix_ms_u64());
        self.inflight.fetch_add(1, Ordering::SeqCst);
    }

    /// Undoes an `on_enqueue` for a write that was never admitted to the queue.
    fn rollback_enqueue(&self) {
        self.admitted_at().pop_back();
        self.inflight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Counts a write and sends it with `send`, as one step among requests.
    /// A write that `send` refuses is not counted.
    fn admit<E>(
        &self,
        send: impl FnOnce() -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let _one_at_a_time = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Counted before the worker can see the write, so its `on_complete`
        // never underflows the depth.
        self.on_enqueue();
        send().inspect_err(|_| self.rollback_enqueue())
    }

    /// Records that the worker finished a write, draining one queue slot.
    fn on_complete(&self) {
        self.admitted_at().pop_front();
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        self.maybe_recover();
    }

    /// Records a `queue_full` rejection and raises saturation on the first one.
    fn on_reject(&self, operation: &'static str, request_id: &str) {
        self.total_rejections.fetch_add(1, Ordering::SeqCst);
        self.last_saturated_at_unix_ms
            .store(unix_ms_u64(), Ordering::SeqCst);
        if !self.saturated.swap(true, Ordering::SeqCst) {
            self.saturation_transitions.fetch_add(1, Ordering::SeqCst);
            self.record_transition("entered_saturation", operation, "queue_full", request_id);
        }
        // Guard against the drain-before-rejection race: if the queue already
        // emptied to the recovery watermark while this rejection was being
        // recorded, recover immediately so status does not report `saturated`
        // with nothing in flight until some future write happens to complete.
        self.maybe_recover();
    }

    /// Clears saturation and emits one recovery event once the backlog has
    /// drained to the recovery watermark. Safe to call from any path: the
    /// atomic swap guarantees exactly one recovery per saturation episode.
    fn maybe_recover(&self) {
        if self.inflight.load(Ordering::SeqCst) <= self.recovery_watermark()
            && self.saturated.swap(false, Ordering::SeqCst)
        {
            self.last_recovered_at_unix_ms
                .store(unix_ms_u64(), Ordering::SeqCst);
            self.record_transition("exited_saturation", "write_worker", "queue_full", "drain");
        }
    }

    const fn recovery_watermark(&self) -> usize {
        self.capacity / 2
    }

    fn state(&self) -> PressureState {
        if self.saturated.load(Ordering::SeqCst) {
            PressureState::Saturated
        } else if self.inflight.load(Ordering::SeqCst) > 0 {
            PressureState::Busy
        } else {
            PressureState::Idle
        }
    }

    fn record_transition(
        &self,
        transition: &'static str,
        operation: &'static str,
        code: &'static str,
        request_id: &str,
    ) {
        let event = PressureEvent {
            at_unix_ms: unix_ms(),
            transition,
            operation,
            code,
            request_id: truncate_request_handle(request_id),
        };
        // Structured operator log. Carries only bounded metadata so that no
        // submitted payload body, graph record, or secret can leak via logs.
        eprintln!(
            "{}",
            json!({
                "egregore_event": "daemon_pressure",
                "transition": event.transition,
                "operation": event.operation,
                "code": event.code,
                "request_id": event.request_id,
                "at_unix_ms": event.at_unix_ms,
            })
        );
        if let Ok(mut events) = self.events.lock() {
            if events.len() >= PRESSURE_EVENT_CAPACITY {
                events.pop_front();
            }
            events.push_back(event);
        }
    }

    /// Builds the machine-readable pressure block embedded in `GET /v1/status`.
    fn snapshot_json(&self) -> serde_json::Value {
        let state = self.state();
        let recent_events: Vec<serde_json::Value> = self
            .events
            .lock()
            .map(|events| events.iter().map(pressure_event_json).collect())
            .unwrap_or_default();
        let oldest_pending = self.admitted_at().front().copied();
        let mut block = json!({
            "state": state.as_str(),
            "alive": true,
            "queue_capacity": self.capacity,
            "queue_depth": self.inflight.load(Ordering::SeqCst),
            "oldest_pending": oldest_pending.map(|start| json!({
                "start_time_unix_ms": start,
                "age_ms": unix_ms_u64().saturating_sub(start),
            })),
            "total_rejections": self.total_rejections.load(Ordering::SeqCst),
            "saturation_transitions": self.saturation_transitions.load(Ordering::SeqCst),
            "last_saturated_at_unix_ms": optional_unix_ms(&self.last_saturated_at_unix_ms),
            "last_recovered_at_unix_ms": optional_unix_ms(&self.last_recovered_at_unix_ms),
            "recent_events": recent_events,
        });
        if state == PressureState::Saturated {
            block["retry_after_ms"] = json!(QUEUE_FULL_RETRY_AFTER_MS);
        }
        block
    }

    #[cfg(test)]
    fn events_snapshot(&self) -> Vec<PressureEvent> {
        self.events
            .lock()
            .map(|events| events.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn pressure_event_json(event: &PressureEvent) -> serde_json::Value {
    json!({
        "at_unix_ms": event.at_unix_ms,
        "transition": event.transition,
        "operation": event.operation,
        "code": event.code,
        "request_id": event.request_id,
    })
}

fn optional_unix_ms(value: &AtomicU64) -> serde_json::Value {
    match value.load(Ordering::SeqCst) {
        0 => serde_json::Value::Null,
        ms => json!(ms),
    }
}

fn unix_ms_u64() -> u64 {
    u64::try_from(unix_ms()).unwrap_or(u64::MAX)
}

/// The closed set of job lifecycle states surfaced in `GET /v1/status` (issue
/// #61). A `JobStatus.status` free-string is canonicalized into exactly one of
/// these buckets for the status counts.
///
/// `running` / `completed` / `failed` map to themselves. Every other value —
/// the initial `queued`, and any unknown or legacy string — maps to `queued`,
/// the most conservative "not yet running, not yet terminal" bucket, so an
/// unrecognized value can never be silently dropped from the totals.
fn canonical_job_state(status: &str) -> &'static str {
    match status {
        "running" => "running",
        "completed" => "completed",
        "failed" => "failed",
        _ => "queued",
    }
}

/// Whether a canonical job state counts as active (queued or running) for the
/// oldest-active-job age reported in `GET /v1/status`.
fn job_state_is_active(canonical: &str) -> bool {
    matches!(canonical, "queued" | "running")
}

/// Monotonic per-class error counters surfaced in `GET /v1/status` (issue #61).
///
/// Only the four operator-relevant error classes are aggregated; every other
/// [`ErrorCode`] is deliberately not tracked. Counters are increment-only for
/// the life of the process and are never reset by a status read — the status
/// handler only ever *reads* them.
#[derive(Debug, Default)]
struct ErrorCounters {
    /// `queue_full` retryable-overload rejections (issue #45 backpressure).
    retryable_overload: AtomicU64,
    /// `query_timeout` responses.
    timeout: AtomicU64,
    /// `unauthorized` responses.
    auth: AtomicU64,
    /// `unknown_schema_version` schema-validation rejections.
    schema_validation: AtomicU64,
}

impl ErrorCounters {
    fn new() -> Self {
        Self::default()
    }

    /// Records one retryable-overload (`queue_full`) rejection. Called at the
    /// single write-admission reject site so foreground ingest and background
    /// job-path rejections — which never flow back through `handle_request` —
    /// are each counted exactly once.
    fn record_overload(&self) {
        self.retryable_overload.fetch_add(1, Ordering::SeqCst);
    }

    /// Records a request-path error response by its stable wire code. Counts
    /// only the three synchronous request-path classes; `queue_full` is owned
    /// by [`ErrorCounters::record_overload`] and is intentionally ignored here
    /// so a foreground overload is never double-counted.
    fn observe_response_code(&self, code: &str) {
        if code == QUERY_TIMEOUT_CODE {
            self.timeout.fetch_add(1, Ordering::SeqCst);
        } else if code == UNAUTHORIZED_CODE {
            self.auth.fetch_add(1, Ordering::SeqCst);
        } else if code == UNKNOWN_SCHEMA_VERSION_CODE {
            self.schema_validation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Machine-readable counter block embedded in `GET /v1/status`.
    fn snapshot_json(&self) -> serde_json::Value {
        json!({
            "retryable_overload": self.retryable_overload.load(Ordering::SeqCst),
            "timeout": self.timeout.load(Ordering::SeqCst),
            "auth": self.auth.load(Ordering::SeqCst),
            "schema_validation": self.schema_validation.load(Ordering::SeqCst),
        })
    }
}

/// Stable wire code strings for the error classes aggregated by
/// [`ErrorCounters`]. These mirror [`ErrorCode::as_str`] and are the contract
/// the status wrapper matches on; a change here must track `as_str`.
const QUERY_TIMEOUT_CODE: &str = "query_timeout";
const UNAUTHORIZED_CODE: &str = "unauthorized";

type WriteResult<T = DaemonIngestResponse> = std::result::Result<T, ApiError>;

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct AgentSessionKey {
    agent_id: String,
    session_id: String,
}

impl AgentSessionKey {
    fn new(agent_id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            session_id: session_id.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AgentStatus {
    agent_id: String,
    session_id: String,
    agent_kind: String,
    project_scope: String,
    last_seen_unix_ms: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobStatus {
    job_id: String,
    status: String,
    report: Option<DaemonIngestResponse>,
    events: Vec<String>,
    /// Wall-clock creation instant in epoch milliseconds (issue #61). Enables a
    /// deterministic `start_time_unix_ms` and the oldest-active-job age in
    /// `GET /v1/status`. `#[serde(default)]` so a job without the field (legacy
    /// or a rehydrate path that omits it) deserializes as `0`, which the status
    /// handler treats as "no known start" and excludes from the oldest-age
    /// computation rather than fabricating an age.
    #[serde(default)]
    created_at_unix_ms: u64,
    /// When the job completed or failed. A finished job expires with its
    /// write receipt (ADR 0023); a job without this time never does.
    #[serde(skip)]
    finished_at_unix_ms: Option<u64>,
    #[serde(skip)]
    payload_hash: String,
}

/// Schema version for the daemon-query payload contract.
/// Documented in `docs/schema/daemon-query.md`.
pub const DAEMON_QUERY_SCHEMA_VERSION: u32 = 1;

/// Stable, versioned error-code taxonomy for the v1 daemon wire contract.
///
/// Adding a new code is additive. Renaming, removing, or changing semantics
/// requires a `/v2/` API prefix change per `docs/schema/daemon-api.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum ErrorCode {
    Unauthorized,
    BadRequest,
    MissingField,
    InvalidDomain,
    IdempotencyConflict,
    NotFound,
    PayloadTooLarge,
    QueueFull,
    /// Added by #639: the write worker started the write, and it still runs
    /// when the request's wait ends. The write may yet commit.
    WritePending,
    QueryTimeout,
    InternalError,
    NotImplemented,
    ShutdownInProgress,
    RedactionRequired,
    UnresolvedEvidenceTarget,
    LocalPathIdentityUnsupported,
    /// Reserved on #5's error-code enum; returned when a commit prefix matches
    /// more than one distinct commit SHA in the store.
    AmbiguousCommitPrefix,
    /// Added by #11 (verification schema): a verification-domain record is
    /// missing a required evidence handle (`source_artifact_hash`,
    /// `source_artifact_path`, or `stdout_handle.hash`).
    MissingEvidenceHandle,
    /// Added by #13 (agent-actions schema): a `PatchArtifact.patch_status`
    /// mutation attempted to rewrite a pinned validity result.
    PatchStatusPinned,
    /// Added by #13 and reused for #11 handles: inline payload exceeded the
    /// 16 KiB ceiling and must be demoted to handle-only storage.
    InlinePayloadExceedsCeiling,
    /// Reserved by #18: daemon startup refused to create or keep runtime files
    /// with unsafe permissions.
    RuntimePermissionsUnsafe,
    /// Added by #70: the presented bearer token was superseded by a rotation
    /// past the documented cutover window. Clients must re-read
    /// `egregored.json` and retry once with the fresh token.
    TokenRotated,
    /// Added by #14 (project graph schema): a verified `AcceptanceCriterion` is
    /// missing the verification record that closed it.
    AcceptanceCriterionMissingVerification,
    /// Added by #15 (semantic drift schema): `prior_record_id` and the
    /// `DRIFTS_PRIOR` edge target disagree or do not target code graph.
    DriftPriorTargetMismatch,
    /// Added by #15 (semantic drift schema): an existing drift ID was
    /// resubmitted with a different score.
    DriftRecordImmutable,
    /// Reserved by the record schema-version policy: a record's
    /// `(domain, kind, schema_version)` tuple is unknown to this reader.
    UnknownSchemaVersion,
    /// Added by #19 (user-context schema): a promotion candidate does not meet
    /// the configured evidence threshold.
    InsufficientPromotionEvidence,
    /// Added by #19 (user-context schema): a durable user-context record lacks
    /// a referenced approval decision.
    UnapprovedDurableUserContext,
    /// Added by #59 (daemon semantic search): the store has no embedding vector
    /// index, so `semantic_search` cannot run. Re-ingest with `--embed`.
    MissingSemanticIndex,
    /// Added by #489: the store's embedding vector index EXISTS on disk but
    /// the engine skipped it at load as corrupted or unreadable. Distinct from
    /// [`Self::MissingSemanticIndex`] — "never embedded" and "embedded, and the
    /// index is damaged" are different operator problems, and reporting the
    /// second as the first answers a data-loss condition with a configuration
    /// one.
    UnreadableSemanticIndex,
    /// Added by #59 (daemon semantic search): the query vector dimensionality
    /// disagrees with the store's embedding index dimensionality.
    IncompatibleEmbeddingDimension,
    /// Added by #59/#53 (daemon identity gate, issue #104): the store's vector
    /// index exists but records no embedding-model identity, so the query
    /// embedder's compatibility is unverifiable. Same code as the embedded
    /// lane's exit-7 refusal.
    EmbeddingIdentityUnrecorded,
    /// Added by #59/#53: the index records more than one producing model.
    /// Same code as the embedded lane's exit-8 refusal.
    EmbeddingIdentityAmbiguous,
    /// Added by #59/#53: same dimension, different model — the silent-failure
    /// case the #104 gate exists for. Same code as the embedded lane's exit-10
    /// refusal.
    EmbeddingModelMismatch,
    /// Added by #59/#53 (`semantic_search` + `as_of.transaction_time`): the
    /// store held no embedded nodes at the instant. Distinct from
    /// [`Self::MissingSemanticIndex`], which describes the store as it is now.
    SemanticIndexAbsentAsOf,
    /// Added by #59/#53: the store held embedded nodes at the instant, but the
    /// temporal vector index rebuilt from history cannot reach it. Never
    /// reported as "nothing matched".
    TemporalIndexCoverageExceeded,
    /// The daemon still makes the first code vectors of the store, so
    /// `code_search` has nothing to rank yet. Ask again soon.
    SemanticIndexBuilding,
    /// The daemon cannot load or run the model of `code_search`.
    EmbeddingModelUnavailable,
    /// Added by #67 (repository-scoped queries): `params.repo` matches no
    /// repository identity in the store.
    UnknownRepositorySelector,
    /// Added by #67 (repository-scoped queries): `params.repo` matches more
    /// than one repository identity; ambiguity is never resolved implicitly.
    AmbiguousRepositorySelector,
    /// Added by #112 (`agent_sessions_for_repo`): a well-formed integer
    /// `params.limit` fell outside the accepted range. Distinct from
    /// [`Self::BadRequest`] so a caller can tell "not a number" from
    /// "out of range", matching the CLI's `invalid_limit` diagnostic code.
    InvalidLimit,
    /// Added by #160 (`resolve_record` verb): no record matches the cited
    /// handle in the requested view. The CLI maps this to its `dangling_handle`
    /// envelope and exit 2.
    DanglingHandle,
    /// Added by #160 (`resolve_record` verb): `params.record_id` is not a
    /// `codegraph:vN:<suffix>` handle at all. The CLI maps this to its
    /// `malformed_handle` envelope and exit 1.
    MalformedHandle,
    /// Added by #160 (`resolve_record` verb): `params.record_id` is a
    /// well-formed handle from another id domain. The CLI maps this to its
    /// `unsupported_handle_domain` envelope and exit 1.
    UnsupportedHandleDomain,
}

impl ErrorCode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::BadRequest => "bad_request",
            Self::MissingField => "missing_field",
            Self::InvalidDomain => "invalid_domain",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::NotFound => "not_found",
            Self::PayloadTooLarge => "payload_too_large",
            Self::QueueFull => "queue_full",
            Self::WritePending => "write_pending",
            Self::QueryTimeout => "query_timeout",
            Self::InternalError => "internal_error",
            Self::NotImplemented => "not_implemented",
            Self::ShutdownInProgress => "shutdown_in_progress",
            Self::RedactionRequired => "redaction_required",
            Self::UnresolvedEvidenceTarget => "unresolved_evidence_target",
            Self::LocalPathIdentityUnsupported => "local_path_identity_unsupported",
            Self::AmbiguousCommitPrefix => "ambiguous_commit_prefix",
            Self::MissingEvidenceHandle => "missing_evidence_handle",
            Self::PatchStatusPinned => "patch_status_pinned",
            Self::InlinePayloadExceedsCeiling => "inline_payload_exceeds_ceiling",
            Self::RuntimePermissionsUnsafe => "runtime_permissions_unsafe",
            Self::TokenRotated => "token_rotated",
            Self::AcceptanceCriterionMissingVerification => {
                "acceptance_criterion_missing_verification"
            }
            Self::DriftPriorTargetMismatch => "drift_prior_target_mismatch",
            Self::DriftRecordImmutable => "drift_record_immutable",
            Self::UnknownSchemaVersion => UNKNOWN_SCHEMA_VERSION_CODE,
            Self::InsufficientPromotionEvidence => "insufficient_promotion_evidence",
            Self::UnapprovedDurableUserContext => "unapproved_durable_user_context",
            Self::MissingSemanticIndex => "missing_semantic_index",
            Self::UnreadableSemanticIndex => "semantic_index_unreadable",
            Self::IncompatibleEmbeddingDimension => "incompatible_embedding_dimension",
            Self::EmbeddingIdentityUnrecorded => "embedding_identity_unrecorded",
            Self::EmbeddingIdentityAmbiguous => "embedding_identity_ambiguous",
            Self::EmbeddingModelMismatch => "embedding_model_mismatch",
            Self::SemanticIndexAbsentAsOf => "semantic_index_absent_as_of",
            Self::TemporalIndexCoverageExceeded => "temporal_index_coverage_exceeded",
            Self::SemanticIndexBuilding => "semantic_index_building",
            Self::EmbeddingModelUnavailable => "embedding_model_unavailable",
            Self::UnknownRepositorySelector => "unknown_repository_selector",
            Self::AmbiguousRepositorySelector => "ambiguous_repository_selector",
            Self::InvalidLimit => "invalid_limit",
            Self::DanglingHandle => "dangling_handle",
            Self::MalformedHandle => "malformed_handle",
            Self::UnsupportedHandleDomain => "unsupported_handle_domain",
        }
    }

    const fn http_status(self) -> u16 {
        match self {
            Self::Unauthorized | Self::TokenRotated => 401,
            Self::BadRequest
            | Self::MissingField
            | Self::InvalidDomain
            | Self::InlinePayloadExceedsCeiling
            | Self::AmbiguousCommitPrefix
            | Self::UnknownRepositorySelector
            | Self::AmbiguousRepositorySelector
            | Self::MalformedHandle
            | Self::UnsupportedHandleDomain
            | Self::InvalidLimit => 400,
            Self::IdempotencyConflict => 409,
            Self::NotFound | Self::DanglingHandle => 404,
            Self::PayloadTooLarge => 413,
            Self::QueueFull => 429,
            Self::QueryTimeout => 408,
            Self::InternalError | Self::RuntimePermissionsUnsafe => 500,
            Self::NotImplemented => 501,
            Self::ShutdownInProgress
            | Self::SemanticIndexBuilding
            | Self::EmbeddingModelUnavailable => 503,
            Self::WritePending => 504,
            Self::RedactionRequired
            | Self::UnresolvedEvidenceTarget
            | Self::LocalPathIdentityUnsupported
            | Self::MissingEvidenceHandle
            | Self::PatchStatusPinned
            | Self::AcceptanceCriterionMissingVerification
            | Self::DriftPriorTargetMismatch
            | Self::DriftRecordImmutable
            | Self::UnknownSchemaVersion
            | Self::InsufficientPromotionEvidence
            | Self::UnapprovedDurableUserContext
            | Self::MissingSemanticIndex
            | Self::UnreadableSemanticIndex
            | Self::IncompatibleEmbeddingDimension
            | Self::EmbeddingIdentityUnrecorded
            | Self::EmbeddingIdentityAmbiguous
            | Self::EmbeddingModelMismatch
            | Self::SemanticIndexAbsentAsOf
            | Self::TemporalIndexCoverageExceeded => 422,
        }
    }
}

#[derive(Debug)]
struct ApiError {
    status: u16,
    code: ErrorCode,
    message: String,
    field: Option<String>,
    retry_after_ms: Option<u64>,
    partial_result: Option<bool>,
    /// Candidate handles for ambiguous-selector rejections (issue #67):
    /// the repository record IDs a script can retry with.
    candidates: Option<Vec<String>>,
    /// Allow-listed, structured refusal details (issue #104 gate over the
    /// daemon, #59/#53): the embedding-identity fields a client needs to
    /// render the exact refusal envelope the embedded lane prints. Never
    /// vectors, model bytes, indexed text, or the query string.
    /// Boxed: the map would push every `Result<_, ApiError>` past clippy's
    /// large-error threshold, and refusals are the rare path.
    details: Option<Box<serde_json::Map<String, serde_json::Value>>>,
}

impl ApiError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status: code.http_status(),
            code,
            message: message.into(),
            field: None,
            retry_after_ms: None,
            partial_result: None,
            candidates: None,
            details: None,
        }
    }

    fn missing_field(field_path: impl Into<String>) -> Self {
        let field = field_path.into();
        Self {
            status: 400,
            code: ErrorCode::MissingField,
            message: format!("required field is missing: {field}"),
            field: Some(field),
            retry_after_ms: None,
            partial_result: None,
            candidates: None,
            details: None,
        }
    }

    fn unauthorized() -> Self {
        Self::new(ErrorCode::Unauthorized, "missing or invalid bearer token")
    }

    /// The presented bearer is a daemon token superseded past the cutover
    /// window (issue #70). The message names the recovery step and never
    /// carries token material.
    fn token_rotated() -> Self {
        Self::new(
            ErrorCode::TokenRotated,
            "daemon access token was rotated; re-read egregored.json and retry with the fresh token",
        )
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadRequest, message)
    }

    fn bad_request_field(message: impl Into<String>, field: impl Into<String>) -> Self {
        Self {
            status: 400,
            code: ErrorCode::BadRequest,
            message: message.into(),
            field: Some(field.into()),
            retry_after_ms: None,
            partial_result: None,
            candidates: None,
            details: None,
        }
    }

    fn invalid_domain() -> Self {
        Self::new(
            ErrorCode::InvalidDomain,
            r#"domain must be "codegraph", "agent_memory", "verification", "artifact", "project", "semantic", or "user_context""#,
        )
    }

    fn unknown_schema_version(unknown: &UnknownSchemaVersion) -> Self {
        Self::unknown_record_schema_version(&unknown.version)
    }

    fn unknown_record_schema_version(version: &RecordVersion) -> Self {
        Self {
            status: ErrorCode::UnknownSchemaVersion.http_status(),
            code: ErrorCode::UnknownSchemaVersion,
            message: format!("unsupported record schema version: {version}"),
            field: Some("schema_version".to_owned()),
            retry_after_ms: None,
            partial_result: None,
            candidates: None,
            details: None,
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::IdempotencyConflict, message)
    }

    fn payload_too_large() -> Self {
        Self::new(
            ErrorCode::PayloadTooLarge,
            "request body exceeds maximum size",
        )
    }

    fn overloaded() -> Self {
        Self {
            status: 429,
            code: ErrorCode::QueueFull,
            message: "write queue is full".into(),
            field: None,
            retry_after_ms: Some(QUEUE_FULL_RETRY_AFTER_MS),
            partial_result: None,
            candidates: None,
            details: None,
        }
    }

    /// A write that left the queue unstarted because its request's wait
    /// ended. It is the same backpressure as a full queue: nothing was
    /// written, and the same request may come again.
    fn expired_in_queue() -> Self {
        Self {
            message: "write waited too long in the queue; nothing was written".into(),
            ..Self::overloaded()
        }
    }

    fn write_pending() -> Self {
        Self {
            retry_after_ms: Some(WRITE_PENDING_RETRY_AFTER_MS),
            ..Self::new(
                ErrorCode::WritePending,
                "the write is accepted and still running; send it again with the same idempotency key for its result",
            )
        }
    }

    fn shutdown_in_progress() -> Self {
        Self {
            status: 503,
            code: ErrorCode::ShutdownInProgress,
            message: "daemon is shutting down".into(),
            field: None,
            retry_after_ms: Some(SHUTDOWN_RETRY_AFTER_MS),
            partial_result: None,
            candidates: None,
            details: None,
        }
    }

    fn query_timeout() -> Self {
        Self {
            status: 408,
            code: ErrorCode::QueryTimeout,
            message: "query budget expired".into(),
            field: None,
            retry_after_ms: None,
            partial_result: Some(false),
            candidates: None,
            details: None,
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InternalError, message)
    }

    /// The store has no embedding vector index; semantic search is impossible
    /// until the store is re-ingested with `--embed` (issue #59 / AC5).
    #[cfg(feature = "embeddings")]
    fn missing_semantic_index() -> Self {
        Self::new(
            ErrorCode::MissingSemanticIndex,
            "store has no semantic embedding index; re-ingest with --embed to enable semantic search",
        )
    }

    /// The store's embedding vector index exists on disk but was skipped at
    /// load as corrupted or unreadable (issue #489).
    ///
    /// Reported instead of [`Self::missing_semantic_index`] so the client is
    /// never told "this store was never embedded" about a store that was. The
    /// remedy names a fresh `--data-dir` and warns against re-embedding in
    /// place, because enabling an index over the skipped files would overwrite
    /// them.
    #[cfg(feature = "embeddings")]
    fn unreadable_semantic_index(artifacts: &[&'static str]) -> Self {
        Self::new(
            ErrorCode::UnreadableSemanticIndex,
            format!(
                "the store's semantic embedding index exists on disk ({}) but was skipped at load \
                 as corrupted or unreadable — it is present-but-unreadable, NOT absent; {}",
                if artifacts.is_empty() {
                    "its index directory is present but holds none of the expected files".to_owned()
                } else {
                    artifacts.join(", ")
                },
                crate::embeddings::SEMANTIC_INDEX_UNREADABLE_REMEDY
            ),
        )
    }

    /// The query vector dimensionality disagrees with the store's embedding
    /// index dimensionality (issue #59 / AC5).
    #[cfg(feature = "embeddings")]
    fn incompatible_embedding_dimension(expected: usize, got: usize) -> Self {
        Self {
            status: 422,
            code: ErrorCode::IncompatibleEmbeddingDimension,
            message: format!(
                "query embedding has {got} dimensions but the store's semantic index expects {expected}"
            ),
            field: Some("params.query_vector".to_owned()),
            retry_after_ms: None,
            partial_result: None,
            candidates: None,
            details: None,
        }
    }

    fn inline_payload_exceeds_ceiling(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InlinePayloadExceedsCeiling, message)
    }

    fn patch_status_pinned(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PatchStatusPinned, message)
    }
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    body: serde_json::Value,
    /// The records of a `GET /v1/records` answer, written in place of
    /// `body`, which is then null.
    records: Option<RecordsAnswer>,
}

/// The records of the store and when they were asked for.
#[derive(Debug)]
struct RecordsAnswer {
    packed: Arc<PackedRecords>,
    snapshot_timestamp: String,
}

impl HttpResponse {
    /// Raw response: body is emitted as-is. Use for observability endpoints
    /// (health, status) that return flat JSON rather than the standard envelope.
    const fn json(status: u16, body: serde_json::Value) -> Self {
        Self {
            status,
            body,
            records: None,
        }
    }

    /// The success envelope of `GET /v1/records`, which is too large to
    /// build in memory.
    const fn records(answer: RecordsAnswer) -> Self {
        Self {
            status: 200,
            body: serde_json::Value::Null,
            records: Some(answer),
        }
    }

    /// Standard success envelope: `{ ok: true, request_id, result }`.
    /// Pass `None` for endpoints that do not echo a parsed request ID.
    #[allow(clippy::needless_pass_by_value)]
    fn success(request_id: Option<&str>, status: u16, result: serde_json::Value) -> Self {
        Self {
            status,
            body: json!({
                "ok": true,
                "request_id": request_id,
                "result": result,
            }),
            records: None,
        }
    }

    /// Standard error envelope with no `request_id` (connection-level errors).
    fn error(error: ApiError) -> Self {
        let status = error.status;
        Self {
            status,
            body: build_error_envelope(None, error),
            records: None,
        }
    }

    /// Standard error envelope with the echoed `request_id` from the parsed envelope.
    fn error_with_id(request_id: &str, error: ApiError) -> Self {
        let status = error.status;
        Self {
            status,
            body: build_error_envelope(Some(request_id), error),
            records: None,
        }
    }
}

fn build_error_envelope(request_id: Option<&str>, error: ApiError) -> serde_json::Value {
    let ApiError {
        code,
        message,
        field,
        retry_after_ms,
        partial_result,
        candidates,
        details,
        ..
    } = error;
    let mut error_obj = json!({
        "code": code.as_str(),
        "message": message,
    });
    if let Some(f) = field {
        error_obj["field"] = serde_json::Value::String(f);
    }
    if let Some(ms) = retry_after_ms {
        error_obj["retry_after_ms"] = serde_json::Value::Number(ms.into());
    }
    if let Some(pr) = partial_result {
        error_obj["partial_result"] = serde_json::Value::Bool(pr);
    }
    if let Some(candidates) = candidates {
        error_obj["candidates"] = json!(candidates);
    }
    if let Some(details) = details {
        error_obj["details"] = serde_json::Value::Object(*details);
    }
    json!({
        "ok": false,
        "request_id": request_id,
        "error": error_obj,
    })
}

#[derive(Debug, Deserialize)]
struct RequestEnvelope {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    payload: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct IngestPayload {
    records: Vec<GraphRecord>,
    /// Optional dangling-citation policy (issue #241): `"quarantine"` (default)
    /// or `"reject-batch"`. Unknown values are a 400.
    #[serde(default)]
    dangling_citation_policy: Option<String>,
    /// Optional: `false` defers the index persist of this write to a later
    /// write or checkpoint. A batched ingest sends `false` on every batch but
    /// its last. Default `true`.
    #[serde(default)]
    persist_indexes: Option<bool>,
    /// Optional: how long the caller waits for the answer, in milliseconds.
    /// See [`DEFAULT_WRITE_WAIT`] and [`MAX_WRITE_WAIT`].
    #[serde(default)]
    wait_ms: Option<u64>,
}

impl IngestPayload {
    fn wait(&self) -> Duration {
        self.wait_ms
            .map_or(DEFAULT_WRITE_WAIT, Duration::from_millis)
            .min(MAX_WRITE_WAIT)
    }
}

#[derive(Debug, Deserialize)]
struct AgentRegisterRequest {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    agent_kind: Option<String>,
    #[serde(default)]
    project_scope: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(clippy::struct_field_names)]
struct AgentHeartbeatRequest {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

/// Per `docs/schema/daemon-query.md §2`.
#[derive(Debug, Deserialize)]
struct QueryBudget {
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

/// Bi-temporal selector per `docs/schema/daemon-query.md §5`.
/// `transaction_time` and `since` are reserved; any verb that receives them
/// returns `not_implemented`.
#[derive(Debug, Deserialize, Default)]
struct QueryAsOf {
    /// Valid-time axis — honored by `symbol_by_name`, `file_defines`, `drift_top_n`.
    #[serde(default)]
    valid_time: Option<String>,
    /// Transaction-time axis — honored by `symbol_by_name` and `semantic_search`;
    /// any other verb returns `not_implemented`.
    #[serde(default)]
    transaction_time: Option<String>,
    /// Range query — reserved; always returns `not_implemented`.
    #[serde(default)]
    since: Option<String>,
}

/// Tagged-verb request envelope for `POST /v1/query`.
/// Per `docs/schema/daemon-query.md §2` (`schema_version` 1).
#[derive(Debug, Deserialize)]
struct QueryVerbRequest {
    /// Client-chosen correlation ID; echoed in every response. Required.
    #[serde(default)]
    request_id: Option<String>,
    /// Calling agent identity; optional for code-graph reads.
    #[serde(default)]
    #[allow(dead_code)]
    agent_id: Option<String>,
    /// Verb from the documented enum; required.
    #[serde(default)]
    verb: Option<String>,
    /// Verb-specific parameters object.
    #[serde(default)]
    params: Option<serde_json::Value>,
    /// Bi-temporal selector; optional.
    #[serde(default)]
    as_of: Option<QueryAsOf>,
    /// Read budget; optional. Defaults: `max_results`=5000, `timeout_ms`=5000.
    #[serde(default)]
    budget: Option<QueryBudget>,
    /// Domain filter; optional. Defaults to "codegraph".
    #[serde(default)]
    domain: Option<String>,
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.trim().is_empty())
}

struct AgentRegisterFull {
    agent_id: String,
    session_id: String,
    agent_kind: String,
    project_scope: String,
    registered_at: String,
}

/// Shared connection state for the foreground daemon plus the handles the
/// accept loop keeps after the write worker is spawned.
struct ForegroundShared {
    state: Arc<ServerState>,
    idempotency: Arc<Mutex<IdempotencyStore>>,
    shutdown: Arc<AtomicBool>,
    pressure: Arc<PressureTracker>,
    snapshots: Arc<StoreSnapshots>,
}

/// Builds the shared [`ServerState`] handed to each accepted connection.
///
/// # Errors
///
/// Returns an error if the idempotency store cannot be loaded from the
/// runtime directory.
fn build_server_state(
    config: &DaemonConfig,
    tokens: &Arc<TokenRotationState>,
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
    write_tx: mpsc::SyncSender<WriteCommand>,
    storage_mode: String,
    key_source: Option<String>,
) -> Result<ForegroundShared> {
    let idempotency_path = runtime_dir(&config.data_dir).join(IDEMPOTENCY_FILE);
    let idempotency = Arc::new(Mutex::new(IdempotencyStore::load(idempotency_path)?));
    let shutdown = Arc::new(AtomicBool::new(false));
    let pressure = Arc::new(PressureTracker::new(config.write_queue_capacity));
    let snapshots = Arc::new(StoreSnapshots::default());
    release_when_idle(&snapshots, KEEP_IDLE);
    let state = Arc::new(ServerState {
        tokens: Arc::clone(tokens),
        store_identity: store_identity_text(&config.data_dir),
        sink: Arc::clone(sink),
        write_tx,
        jobs: Arc::new(Mutex::new(BTreeMap::new())),
        agents: Arc::new(Mutex::new(BTreeMap::new())),
        idempotency: Arc::clone(&idempotency),
        shutdown: Arc::clone(&shutdown),
        pressure: Arc::clone(&pressure),
        error_counters: Arc::new(ErrorCounters::new()),
        snapshots: Arc::clone(&snapshots),
        storage_mode,
        key_source,
        #[cfg(feature = "embeddings")]
        code_search: config.embed.then(code_search_of_config),
    });
    Ok(ForegroundShared {
        state,
        idempotency,
        shutdown,
        pressure,
        snapshots,
    })
}

/// The code vectors over the real model.
#[cfg(feature = "embeddings")]
fn code_search_of_config() -> Arc<code_search::CodeSearch> {
    let search = Arc::new(code_search::CodeSearch::new(Box::new(|| {
        Ok(Arc::new(crate::code_search::CodeModel::load()?))
    })));
    release_when_idle(&search, KEEP_IDLE);
    search
}

/// Drops the expired write receipts, finished jobs and silent agent sessions,
/// if a sweep is due.
fn sweep_expired(sweep: &mut ReceiptSweep, state: &ServerState) {
    let now = unix_ms_u64();
    if sweep.run_if_due(&state.idempotency, Instant::now(), now) {
        drop_finished_jobs(state, oldest_kept(now));
        drop_silent_agents(state, oldest_kept(now));
    }
}

/// Drops the jobs that finished before `oldest`. A job answers for its
/// idempotency key as a receipt does, so one that stayed would keep an
/// expired key from being used again.
fn drop_finished_jobs(state: &ServerState, oldest: u64) {
    if let Ok(mut jobs) = state.jobs.lock() {
        jobs.retain(|_, job| job.finished_at_unix_ms.is_none_or(|at| at >= oldest));
    }
}

/// Drops the agent sessions that last registered or sent a heartbeat before
/// `oldest`. The table only counts sessions for `GET /v1/status`; what a
/// session registered stays in the store.
fn drop_silent_agents(state: &ServerState, oldest: u64) {
    if let Ok(mut agents) = state.agents.lock() {
        agents.retain(|_, agent| agent.last_seen_unix_ms >= u128::from(oldest));
    }
}

/// Runs one scheduled token rotation when its instant has passed (issue #70).
///
/// Commits the new token to the in-memory rotation state FIRST (the old token
/// stays valid through the cutover window), then publishes the new metadata.
/// If the metadata write fails, the schedule does not advance: the next
/// accept-loop pass retries publishing the SAME token.
fn maybe_rotate_token(
    config: &DaemonConfig,
    tokens: &TokenRotationState,
    metadata: &mut DaemonMetadata,
    lease: &mut StoreLease,
    next_rotation_at_unix_ms: &mut Option<u128>,
    unpublished_rotation: &mut bool,
) {
    let Some(rotation_at) = *next_rotation_at_unix_ms else {
        return;
    };
    let now = unix_ms();
    if now < rotation_at {
        return;
    }
    // A token already committed to the rotation state but not yet published
    // (an earlier metadata write failed) is retried as-is: minting another
    // would rotate on every pass, invalidate the last token clients could
    // read, and grow the retained token history.
    if !*unpublished_rotation {
        let new_token = random_token();
        tokens.commit_rotation_at(new_token.clone(), now);
        metadata.token = new_token;
        metadata.token_expires_at_unix_ms = tokens.current_expiry_unix_ms();
        *unpublished_rotation = true;
    }
    match write_metadata(&config.data_dir, metadata).and_then(|()| lease.write_metadata(metadata)) {
        Ok(()) => {
            *unpublished_rotation = false;
            *next_rotation_at_unix_ms = config.token_ttl_ms.map(|ttl_ms| now + u128::from(ttl_ms));
        }
        Err(error) => {
            eprintln!("egregored: token rotation metadata write failed: {error:#}");
        }
    }
}

/// Non-secret storage-mode descriptors for daemon metadata (issue #54).
///
/// Reads the Egregore storage-mode marker; returns `("plaintext", None)`
/// when there is no marker or it cannot be read. Key material is never
/// read here.
fn daemon_storage_mode(data_dir: &Path) -> (String, Option<String>) {
    match crate::encrypted_store::read_marker(data_dir) {
        Ok(Some(marker)) => (
            marker.storage_mode.as_str().to_owned(),
            Some(marker.key_source.kind_str().to_owned()),
        ),
        Ok(None) | Err(_) => ("plaintext".to_owned(), None),
    }
}

/// Runs the daemon in the current process.
///
/// # Errors
///
/// Returns an error if the store cannot be opened, the data-dir lease cannot be
/// acquired, or the HTTP listener fails.
pub fn run_foreground(config: &DaemonConfig) -> Result<()> {
    let mut record = None;
    let result = serve_until_stopped(config, &mut record);
    if let (Err(_), Some(record)) = (&result, &record) {
        record.stop(StopReason::Failed);
    }
    result
}

/// Runs the daemon until a stop request or a stop signal. It fills `record`
/// once it holds the store lease, so a start that another live daemon refuses
/// never touches the record of that daemon.
#[allow(clippy::too_many_lines)] // Startup sequence; was already at the lint threshold on trunk.
fn serve_until_stopped(config: &DaemonConfig, record: &mut Option<RunRecord>) -> Result<()> {
    if config.token_ttl_ms.is_some_and(|ttl_ms| ttl_ms == 0) {
        anyhow::bail!("--token-ttl-ms must be positive when token rotation is enabled");
    }
    fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("failed to create {}", config.data_dir.display()))?;
    if let Some(metadata) = active_metadata(&config.data_dir)? {
        return Err(already_running_error(&config.data_dir, &metadata));
    }
    let Some(mut lease) = StoreLease::try_acquire(&config.data_dir).with_context(|| {
        format!(
            "failed to acquire embedded store lease for {}",
            config.data_dir.display()
        )
    })?
    else {
        return Err(read_metadata(&config.data_dir).map_or_else(
            |_| {
                anyhow!(
                    "embedded store lease is still held for {}",
                    config.data_dir.display()
                )
            },
            |metadata| already_running_error(&config.data_dir, &metadata),
        ));
    };
    let record = record.insert(RunRecord::start(
        "egd",
        &runtime_dir(&config.data_dir).join(DAEMON_RUN_FILE),
    ));
    let sink = EmbeddedAletheiaSink::open_unleased(&config.data_dir).with_context(|| {
        format!(
            "failed to open embedded store {}",
            config.data_dir.display()
        )
    })?;
    // Issue #54: the sink open resolved the storage mode (marker vs engine
    // authority, fail-closed). Surface the non-secret mode + key-source type
    // in the daemon metadata so `eg daemon status` and GET /v1/status report
    // it. Key material is never read here.
    let (storage_mode, key_source) = daemon_storage_mode(&config.data_dir);
    let listener = TcpListener::bind((config.host.as_str(), config.port))
        .map_err(|error| bind_error(config, error))?;
    listener
        .set_nonblocking(true)
        .context("failed to configure daemon listener")?;
    let address = listener
        .local_addr()
        .context("failed to read daemon listener address")?
        .to_string();
    let token = random_token();
    let tokens = Arc::new(TokenRotationState::new(token.clone(), config.token_ttl_ms));
    let started_at_unix_ms = unix_ms();
    let mut metadata = DaemonMetadata {
        schema_version: DAEMON_RUNTIME_SCHEMA_VERSION,
        pid: std::process::id(),
        address,
        token,
        data_dir: store_identity_dir(&config.data_dir),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        started_at_unix_ms,
        state: DaemonState::Running,
        api_version: None,
        transports: None,
        token_expires_at_unix_ms: tokens.current_expiry_unix_ms(),
        daemons_index_url: None,
        storage_mode: storage_mode.clone(),
        key_source: key_source.clone(),
    };

    let sink = Arc::new(RwLock::new(sink));
    let (write_tx, write_rx) = mpsc::sync_channel(config.write_queue_capacity);
    let shared = build_server_state(config, &tokens, &sink, write_tx, storage_mode, key_source)?;
    // Swept once before the first request, so no request meets a receipt
    // that expired while the daemon was down.
    let mut receipt_sweep = ReceiptSweep::due_at(Instant::now());
    sweep_expired(&mut receipt_sweep, &shared.state);
    // Not before the store is open: a signal during the restore must end the
    // process at once, since nothing checks the flag until the accept loop.
    let signalled = Arc::new(OnceLock::new());
    // It lives to the end of the drain, where a second signal still counts.
    let _waiter = on_stop_signal({
        let shutdown = Arc::clone(&shared.shutdown);
        let signalled = Arc::clone(&signalled);
        move |reason| {
            let _ = signalled.set(reason);
            shutdown.store(true, Ordering::SeqCst);
        }
    });
    // Published only once the receipts are loaded: a client that reads
    // `running` must not find a daemon that then fails to start. The run
    // record goes first: a daemon killed once it reads `running` was serving.
    record.serving();
    write_metadata(&config.data_dir, &metadata)?;
    lease.write_metadata(&metadata)?;
    let state = shared.state;
    let shutdown = shared.shutdown;
    #[cfg(feature = "embeddings")]
    let code_search = state.code_search.clone();
    #[cfg(feature = "embeddings")]
    let embedding = code_search
        .as_ref()
        .map(|search| code_search::Running::start(search, &sink))
        .transpose()
        .context("failed to start the code search")?;
    let worker = spawn_write_worker(
        write_rx,
        sink,
        Arc::clone(&shared.idempotency),
        shared.pressure,
        shared.snapshots,
        #[cfg(feature = "embeddings")]
        move |records| {
            if let Some(search) = &code_search {
                search.wrote(records);
            }
        },
        #[cfg(not(feature = "embeddings"))]
        |_| {},
    );

    // Token-rotation schedule (issue #70): when rotation is enabled, the next
    // rotation instant is tracked here and checked every accept-loop pass
    // (see `maybe_rotate_token`).
    let mut next_rotation_at_unix_ms = config
        .token_ttl_ms
        .map(|ttl_ms| started_at_unix_ms + u128::from(ttl_ms));
    let mut unpublished_rotation = false;

    let slots = ConnectionSlots::new(
        config
            .write_queue_capacity
            .saturating_add(CONNECTION_HEADROOM),
    );
    while !shutdown.load(Ordering::SeqCst) {
        maybe_rotate_token(
            config,
            &tokens,
            &mut metadata,
            &mut lease,
            &mut next_rotation_at_unix_ms,
            &mut unpublished_rotation,
        );
        sweep_expired(&mut receipt_sweep, &state);
        let Some(slot) = slots.take() else {
            thread::sleep(Duration::from_millis(20));
            continue;
        };
        match listener.accept() {
            Ok((stream, _)) => {
                let state = Arc::clone(&state);
                thread::spawn(move || {
                    let _slot = slot;
                    // A call that runs past a second holds the Sprite.
                    let _busy = crate::sprite_task::soon();
                    handle_connection(stream, state);
                });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error).context("daemon listener failed"),
        }
    }

    let reason = signalled
        .get()
        .copied()
        .unwrap_or(StopReason::ShutdownRequest);
    record.stopping(reason);
    #[cfg(feature = "embeddings")]
    if let Some(embedding) = embedding {
        embedding.stop();
    }
    drop(state);
    let _ = worker.join();
    // A daemon that stops leaves every committed receipt in one file.
    let folded = shared
        .idempotency
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .fold_journal();
    if let Err(error) = folded {
        eprintln!("egregored: write receipt fold failed: {error:#}");
    }
    let stopped_metadata = DaemonMetadata {
        state: DaemonState::Stopped,
        ..metadata
    };
    let _ = write_metadata(&config.data_dir, &stopped_metadata);
    let _ = lease.write_metadata(&stopped_metadata);
    record.stop(reason);
    Ok(())
}

/// Names the live lease holder for embedded-contention diagnostics when the
/// runtime metadata identifies a running daemon (issue #200).
///
/// Callers invoke this only after a lease acquisition failed, so non-stopped
/// `running` metadata plus a held lock identifies the daemon as the holder.
/// Returns `None` when no metadata exists, the metadata is unreadable, or the
/// recorded state is not `running` — the holder is then an unidentified
/// embedded peer.
pub(crate) fn live_daemon_holder_hint(data_dir: &Path) -> Option<String> {
    let metadata = try_read_raw_metadata(data_dir).ok().flatten()?;
    if metadata.state != DaemonState::Running {
        return None;
    }
    Some(format!(
        "a live egregored daemon (pid {}, address {})",
        metadata.pid, metadata.address
    ))
}

/// Returns active daemon metadata for a data directory if the daemon responds.
///
/// # Errors
///
/// Returns an error if runtime metadata or lock inspection fails.
pub fn active_metadata(data_dir: &Path) -> Result<Option<DaemonMetadata>> {
    if runtime_metadata_is_stale(data_dir)? {
        return Ok(None);
    }
    if !metadata_path(data_dir).exists() {
        return Ok(None);
    }
    let metadata = read_metadata(data_dir)?;
    let client = DaemonClient::for_data_dir(metadata.clone(), data_dir);
    if client.health().is_err() {
        return Ok(None);
    }
    Ok(Some(metadata))
}

/// Stops the running daemon for a data directory.
///
/// # Errors
///
/// Returns an error if metadata is missing or the shutdown request fails.
pub fn stop(data_dir: &Path) -> Result<()> {
    if runtime_metadata_is_stale(data_dir)? {
        if remove_metadata_if_store_unleased(data_dir)? {
            return Ok(());
        }
        return Err(anyhow!(
            "daemon metadata is stale but store lease is still held for {}",
            data_dir.display()
        ));
    }
    let metadata = read_metadata(data_dir)
        .with_context(|| format!("no daemon metadata found for {}", data_dir.display()))?;
    let client = DaemonClient::for_data_dir(metadata, data_dir);
    if let Err(error) = client.shutdown() {
        if active_metadata(data_dir)?.is_none() {
            if remove_metadata_if_store_unleased(data_dir)? {
                return Ok(());
            }
            return Err(anyhow!(
                "daemon is unresponsive but store lease is still held for {}; refusing to remove metadata: {error}",
                data_dir.display()
            ));
        }
        return Err(error);
    }
    wait_until_stopped(data_dir)
}

/// A structured daemon-side query rejection surfaced by [`DaemonClient`].
///
/// Preserves the stable machine-readable `code` from the daemon error
/// envelope so CLI callers can keep the documented diagnostic contract
/// (e.g. `unknown_repository_selector`) instead of flattening the rejection
/// into an opaque message string. Recover it with
/// `anyhow::Error::downcast_ref::<DaemonQueryRejection>()`.
#[derive(Debug, Clone)]
pub struct DaemonQueryRejection {
    /// Stable machine-readable error code from the daemon envelope.
    pub code: String,
    /// Human-readable message from the daemon envelope.
    pub message: String,
    /// Candidate handles from the envelope (set for
    /// `ambiguous_repository_selector` so callers can retry with an exact
    /// repository record ID).
    pub candidates: Option<Vec<String>>,
    /// Structured, allow-listed refusal details from the envelope (set for
    /// the `semantic_search` embedding-identity refusals, issue #104 over the
    /// daemon) so the CLI and MCP can render the exact refusal envelope the
    /// embedded lane prints.
    pub details: Option<serde_json::Value>,
}

/// How the `bad_request` message for a verb that the daemon lacks starts.
const UNKNOWN_VERB_PREFIX: &str = "unknown verb '";

impl DaemonQueryRejection {
    /// Whether the daemon does not have the verb: it is an older build than
    /// the client.
    #[must_use]
    pub fn is_unknown_verb(&self) -> bool {
        self.code == ErrorCode::BadRequest.as_str() && self.message.starts_with(UNKNOWN_VERB_PREFIX)
    }

    /// Reads the rejection out of the body of a daemon error answer. A body
    /// that is not JSON is the `parse_error` rejection, with the body as its
    /// message.
    #[must_use]
    pub fn from_body(body: &str) -> Self {
        let envelope: serde_json::Value = serde_json::from_str(body)
            .unwrap_or_else(|_| json!({ "error": { "code": "parse_error", "message": body } }));
        let code = envelope["error"]["code"].as_str().unwrap_or("unknown");
        let message = envelope["error"]["message"]
            .as_str()
            .unwrap_or("unknown error");
        let candidates = envelope["error"]["candidates"].as_array().map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        });
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            candidates,
            details: envelope["error"].get("details").cloned(),
        }
    }
}

/// Which writes a store has taken ([`DaemonClient::store_generation`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreGeneration {
    /// The store the daemon serves.
    pub store: String,
    /// The process of the daemon.
    pub daemon_pid: u32,
    /// When the daemon started, in Unix milliseconds.
    pub daemon_started_at_unix_ms: u128,
    /// The writes the daemon has finished since it started.
    pub writes: u64,
}

/// The body of a `GET /v1/records` answer.
#[derive(Deserialize)]
struct AllRecordsEnvelope {
    result: AllRecordsResult,
}

#[derive(Deserialize)]
struct AllRecordsResult {
    records: Vec<GraphRecord>,
    #[serde(default)]
    unknown_schema_versions: Vec<UnknownSchemaVersion>,
    #[serde(default)]
    snapshot_timestamp: Option<serde_json::Value>,
}

/// What the store holds: its records, the tally of records of an unknown schema version, and the snapshot
/// time.
type AllRecords = (Vec<GraphRecord>, Vec<UnknownSchemaVersion>, String);

/// How the daemon answered `GET /v1/records`.
enum RecordsRead {
    Records(AllRecords),
    Refused { status: u16, body: String },
}

/// The bytes of a `GET /v1/records` answer read from the socket at a time.
const RECORDS_READ_BUFFER_BYTES: usize = 256 * 1024;

/// Reads the records, the unknown schema versions and the snapshot time out
/// of a `GET /v1/records` body.
///
/// It parses the body straight into records, as it arrives. A parse into a
/// JSON tree, then a clone of the records out of it, held three copies of
/// the whole store at once: over a store of 140,000 records, more than a
/// gigabyte. Even the text alone is over half a gigabyte at 760,000.
fn parse_all_records_response(body: impl Read) -> Result<AllRecords> {
    let envelope: AllRecordsEnvelope =
        serde_json::from_reader(body).context("failed to parse daemon records response")?;
    let result = envelope.result;
    let snapshot_timestamp = result
        .snapshot_timestamp
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok((
        result.records,
        result.unknown_schema_versions,
        snapshot_timestamp,
    ))
}

/// What the daemon says about the semantic vector index of its store
/// ([`DaemonClient::semantic_index_probe`]).
#[derive(Debug, Clone)]
pub enum SemanticIndexProbe {
    /// The store has no index. Carries the refusal that `semantic_search`
    /// gives such a store.
    Absent(DaemonQueryRejection),
    /// The store has an index, or the daemon cannot say. The
    /// `semantic_search` verb decides.
    Unknown,
}

impl std::fmt::Display for DaemonQueryRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "daemon query error ({}): {}", self.code, self.message)
    }
}

impl std::error::Error for DaemonQueryRejection {}

/// The ingest domain of a feed batch, named by the ID prefix of its records
/// (ADR 0008). A feed never writes the user-context domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FeedDomain {
    /// `codegraph:` records.
    Codegraph,
    /// `agent_memory:v1:` records.
    AgentMemory,
    /// `verification:v1:` records.
    Verification,
    /// `artifact:v1:` records.
    Artifact,
    /// `project:v1:` records.
    Project,
    /// `semantic:v1:` records.
    Semantic,
    /// `log:v<N>:` records.
    Log,
}

impl FeedDomain {
    /// The domain whose ID prefix `id` carries, if a feed may write it.
    #[must_use]
    pub fn of_id(id: &str) -> Option<Self> {
        [
            Self::Codegraph,
            Self::AgentMemory,
            Self::Verification,
            Self::Artifact,
            Self::Project,
            Self::Semantic,
            Self::Log,
        ]
        .into_iter()
        .find(|domain| record_id_matches_domain(id, domain.as_str()))
    }

    /// The domain name the daemon takes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codegraph => "codegraph",
            Self::AgentMemory => "agent_memory",
            Self::Verification => "verification",
            Self::Artifact => "artifact",
            Self::Project => "project",
            Self::Semantic => "semantic",
            Self::Log => "log",
        }
    }
}

/// An ingest the daemon refused on its merits (HTTP 400, 409 or 422).
///
/// For example a bad evidence link, a conflicting idempotency key, or an
/// invalid record. Nothing was persisted. Callers that tell a store refusal apart
/// from a transport failure (the MCP write tools' `write_rejected` versus
/// `write_failed`, issue #560) downcast an ingest error to this type.
#[derive(Debug, thiserror::Error)]
#[error("daemon ingest failed with HTTP {status}: {body}")]
pub struct DaemonIngestRefused {
    /// The HTTP status the daemon answered with.
    pub status: u16,
    /// The daemon's response body (its structured error envelope).
    pub body: String,
}

impl DaemonIngestRefused {
    /// Whether `status` means the daemon refused the request itself, as
    /// opposed to an authentication, availability or server failure.
    #[must_use]
    pub const fn is_refusal_status(status: u16) -> bool {
        matches!(status, 400 | 409 | 422)
    }

    /// The daemon's own error message from its `{"error": {"message": ...}}`
    /// envelope, or the raw body when the body is not that envelope. The
    /// daemon's messages name stable record handles, never payload text.
    #[must_use]
    pub fn detail(&self) -> String {
        serde_json::from_str::<serde_json::Value>(&self.body)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| self.body.clone())
    }
}

/// Why a busy daemon did not admit a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyCode {
    /// The bounded write queue is full (HTTP 429 `queue_full`).
    QueueFull,
    /// The daemon is shutting down (HTTP 503 `shutdown_in_progress`).
    ShutdownInProgress,
}

impl BusyCode {
    /// The stable error code the daemon answers with.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::ShutdownInProgress => "shutdown_in_progress",
        }
    }

    /// The HTTP status the daemon answers with.
    #[must_use]
    pub const fn http_status(self) -> u16 {
        match self {
            Self::QueueFull => 429,
            Self::ShutdownInProgress => 503,
        }
    }

    /// The wait the daemon names when its answer names none.
    const fn default_retry_after_ms(self) -> u64 {
        match self {
            Self::QueueFull => QUEUE_FULL_RETRY_AFTER_MS,
            Self::ShutdownInProgress => SHUTDOWN_RETRY_AFTER_MS,
        }
    }
}

/// A request the daemon did not admit because it is busy (HTTP 429
/// `queue_full` or HTTP 503 `shutdown_in_progress`).
///
/// The daemon writes nothing of a request it does not admit. The caller may
/// send the same request again after `retry_after_ms`. A caller that tells
/// backpressure apart from a failure (the `eg serve` data feeds, issue #639)
/// downcasts an ingest error to this type, so the signal is never lost in a
/// generic failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the daemon is busy ({}); send again after {retry_after_ms} ms", .code.as_str())]
pub struct DaemonBusy {
    /// Why the daemon did not admit the request.
    pub code: BusyCode,
    /// How long the caller waits before it sends the request again.
    pub retry_after_ms: u64,
}

impl DaemonBusy {
    /// The busy answer in a daemon response, if the response is one.
    ///
    /// Both the status and the stable code of the error envelope must match.
    /// A bare 429 or 503 without the envelope comes from something other
    /// than the daemon, and is not a busy answer.
    #[must_use]
    pub fn from_response(status: u16, body: &str) -> Option<Self> {
        let envelope = serde_json::from_str::<serde_json::Value>(body).ok()?;
        let error = envelope.get("error")?;
        let code = match error.get("code")?.as_str()? {
            "queue_full" => BusyCode::QueueFull,
            "shutdown_in_progress" => BusyCode::ShutdownInProgress,
            _ => return None,
        };
        if code.http_status() != status {
            return None;
        }
        let retry_after_ms = error
            .get("retry_after_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| code.default_retry_after_ms());
        Some(Self {
            code,
            retry_after_ms,
        })
    }
}

/// A write the daemon accepted and was still running when it had to answer
/// (HTTP 504 `write_pending`).
///
/// The write may yet commit. The same request, with the same idempotency
/// key, gets its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the daemon accepted the write and is still running it; it may still commit")]
pub struct DaemonWritePending;

impl DaemonWritePending {
    /// Whether a daemon response is the `write_pending` answer. A bare 504
    /// without the daemon's error envelope is not.
    fn is_answer(status: u16, body: &str) -> bool {
        status == ErrorCode::WritePending.http_status()
            && serde_json::from_str::<serde_json::Value>(body)
                .is_ok_and(|body| body["error"]["code"] == ErrorCode::WritePending.as_str())
    }
}

/// The ingest request group of a record that `eg ingest --adapter daemon`
/// sends, named by the prefix of its record ID (issue #559).
///
/// The daemon checks every record of an ingest request against the one
/// domain the request names, so the CLI sends each domain of a graph in its
/// own request. The variants are declared in send order, which the derived
/// `Ord` follows: the code graph first; then the agents and sessions of
/// agent memory, which a `PatchArtifact` names as its producer; then the
/// domains that agent memory cites (verification, artifact, project,
/// semantic, log); then the rest of agent memory; then user context. A
/// record that cites a record of an earlier group in the same graph then
/// finds its target already written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IngestDomain {
    /// `codegraph:` records.
    Codegraph,
    /// The `Agent` and `AgentSession` nodes of agent memory
    /// (`agent_memory:v1:`), sent under domain `agent_memory` ahead of the
    /// domains that name a producer session. Their edges go with the rest
    /// of agent memory.
    AgentSessions,
    /// `verification:v1:` records.
    Verification,
    /// `artifact:v1:` records.
    Artifact,
    /// `project:v1:` records.
    Project,
    /// `semantic:v1:` records.
    Semantic,
    /// `log:v<N>:` records.
    Log,
    /// The other `agent_memory:v1:` records.
    AgentMemory,
    /// `user_context:v1:` records.
    UserContext,
}

impl IngestDomain {
    /// Every group, in send order.
    pub const ALL: [Self; 9] = [
        Self::Codegraph,
        Self::AgentSessions,
        Self::Verification,
        Self::Artifact,
        Self::Project,
        Self::Semantic,
        Self::Log,
        Self::AgentMemory,
        Self::UserContext,
    ];

    /// The domain whose ID prefix `id` carries, if the daemon ingests it.
    /// An `agent_memory:v1:` ID answers [`Self::AgentMemory`]; only
    /// [`Self::of_record`] tells the agents and sessions apart.
    #[must_use]
    pub fn of_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .filter(|domain| *domain != Self::AgentSessions)
            .find(|domain| record_id_matches_domain(id, domain.as_str()))
    }

    /// The request group `record` goes in, if the daemon ingests its domain.
    #[must_use]
    pub fn of_record(record: &GraphRecord) -> Option<Self> {
        let domain = Self::of_id(record.id())?;
        // Only the nodes go early: an edge can start at a node of the late
        // group (an importer's `AgentRun -SESSION_OF-> AgentSession`), and
        // the daemon refuses an edge whose endpoint is not yet written.
        let is_session_record = matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::Agent | NodeKind::AgentSession,
                ..
            }
        );
        Some(if domain == Self::AgentMemory && is_session_record {
            Self::AgentSessions
        } else {
            domain
        })
    }

    /// The domain name the daemon takes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codegraph => "codegraph",
            Self::Verification => "verification",
            Self::Artifact => "artifact",
            Self::Project => "project",
            Self::Semantic => "semantic",
            Self::Log => "log",
            // The agent sessions are agent memory, sent in an early request.
            Self::AgentSessions | Self::AgentMemory => "agent_memory",
            Self::UserContext => "user_context",
        }
    }

    /// The name of the group in its idempotency key and in diagnostics:
    /// the domain name, except `agent_sessions` for [`Self::AgentSessions`].
    #[must_use]
    pub const fn group_name(self) -> &'static str {
        match self {
            Self::AgentSessions => "agent_sessions",
            other => other.as_str(),
        }
    }
}

/// The records of one graph split by [`IngestDomain`], in send order.
#[derive(Debug, Default)]
pub struct DomainGroups<'a> {
    /// Each domain with its records, in send order and in file order within
    /// a domain. Never holds an empty group.
    pub groups: Vec<(IngestDomain, Vec<&'a GraphRecord>)>,
}

/// A record whose ID names no domain the daemon ingests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownIngestDomain {
    /// The record ID, control-sanitized and length-capped.
    pub record_id: String,
}

impl std::fmt::Display for UnknownIngestDomain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "record '{}' has an ID that names no domain the daemon ingests",
            self.record_id
        )
    }
}

impl std::error::Error for UnknownIngestDomain {}

/// Splits `records` by the domain each record ID names (issue #559).
///
/// Every record is kept: an edge the daemon would make itself is still
/// sent, and the daemon refuses it loudly, rather than the client dropping
/// a record whose node fields might not regenerate it.
///
/// # Errors
///
/// Returns [`UnknownIngestDomain`] for the first record whose ID names no
/// domain the daemon ingests, before anything is sent.
pub fn group_records_by_domain(
    records: &[GraphRecord],
) -> Result<DomainGroups<'_>, UnknownIngestDomain> {
    let mut groups: BTreeMap<IngestDomain, Vec<&GraphRecord>> = BTreeMap::new();
    for record in records {
        let domain = IngestDomain::of_record(record).ok_or_else(|| UnknownIngestDomain {
            record_id: sanitize_record_id_for_message(record.id()),
        })?;
        groups.entry(domain).or_default().push(record);
    }
    Ok(DomainGroups {
        groups: groups.into_iter().collect(),
    })
}

/// A record ID from an operator file, safe to echo in one diagnostic line.
fn sanitize_record_id_for_message(id: &str) -> String {
    const MAX_CHARS: usize = 200;
    let mut out: String = id
        .chars()
        .take(MAX_CHARS)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect();
    if id.chars().count() > MAX_CHARS {
        out.push_str("...");
    }
    out
}

/// The idempotency key of the `domain` request of one ingest keyed `key`.
///
/// A graph of one domain keeps the key unchanged, so a daemon receipt
/// of an ingest from before issue #559 still answers its retry; a graph of
/// several domains gives each request `<key>:<domain>`.
#[must_use]
pub fn domain_idempotency_key(key: &str, domain: IngestDomain, domains: usize) -> String {
    if domains > 1 {
        format!("{key}:{}", domain.group_name())
    } else {
        key.to_owned()
    }
}

/// The outcome of [`DaemonClient::ingest_records_by_domain`].
#[derive(Debug)]
pub struct DomainIngestOutcome {
    /// The counts of every request sent, added up.
    pub response: DaemonIngestResponse,
    /// The domains sent, in order.
    pub sent: Vec<IngestDomain>,
    /// The domains not sent, with their record counts, because an earlier
    /// domain had a refused record.
    pub unsent: Vec<(IngestDomain, usize)>,
}

impl DaemonIngestResponse {
    /// An empty response, to add request responses into.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            attempted: 0,
            succeeded: 0,
            failed: 0,
            failures: Vec::new(),
            record_ids: Vec::new(),
            idempotent: true,
            inserted: 0,
            unchanged: 0,
        }
    }

    /// Adds the counts and failures of `other` into `self`. `idempotent`
    /// stays true only while every added response was a replay. The record
    /// IDs of `other` are dropped: a streamed ingest adds up one response
    /// per batch, and keeping every ID would grow with the whole graph.
    pub fn absorb(&mut self, other: Self) {
        self.attempted += other.attempted;
        self.succeeded += other.succeeded;
        self.failed += other.failed;
        self.inserted += other.inserted;
        self.unchanged += other.unchanged;
        self.idempotent &= other.idempotent;
        self.failures.extend(other.failures);
    }
}

/// Client for the local Egregore daemon.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    metadata: DaemonMetadata,
    expected_store_identity: String,
    /// How long an ingest waits in all on a full write queue before it
    /// gives the busy answer back ([`QUEUE_FULL_RETRY_BUDGET`]).
    queue_full_budget: Duration,
}

/// How long an ingest request keeps sending itself again while the daemon
/// answers `queue_full`.
///
/// A full queue is a short state: the write worker drains it in order. A
/// feed batch that met one went back to zerg as a 429, and zerg held off the
/// whole index for a while. The client now waits `retry_after_ms` and sends
/// the same request again, with the same idempotency key, backing off, for
/// up to this long. The daemon wrote nothing of a request it did not admit,
/// so the request sent again is the first that it takes.
pub const QUEUE_FULL_RETRY_BUDGET: Duration = Duration::from_secs(30);

/// The longest single wait between two sends of one request.
const QUEUE_FULL_MAX_WAIT: Duration = Duration::from_secs(5);

/// How long to wait before sending a request again that `busy` refused, the
/// `attempt`-th time (from 0), with `waited` spent already of `budget`.
///
/// `None` sends the busy answer back: the daemon is stopping, or the budget
/// is spent. A wait starts at the daemon's `retry_after_ms`, doubles on each
/// attempt up to [`QUEUE_FULL_MAX_WAIT`], and never passes the budget.
#[must_use]
pub fn queue_full_wait(
    busy: DaemonBusy,
    attempt: u32,
    waited: Duration,
    budget: Duration,
) -> Option<Duration> {
    if busy.code != BusyCode::QueueFull || waited >= budget {
        return None;
    }
    let first = Duration::from_millis(busy.retry_after_ms.max(1));
    let grown = first.saturating_mul(1_u32 << attempt.min(16));
    Some(
        grown
            .min(QUEUE_FULL_MAX_WAIT)
            .min(budget.saturating_sub(waited)),
    )
}

impl DaemonClient {
    /// Creates a client from daemon metadata.
    #[must_use]
    pub fn new(metadata: DaemonMetadata) -> Self {
        let expected_store_identity = store_identity_text(&metadata.data_dir);
        Self {
            metadata,
            expected_store_identity,
            queue_full_budget: QUEUE_FULL_RETRY_BUDGET,
        }
    }

    /// Sets how long an ingest waits in all on a full write queue before it
    /// gives the busy answer back. Zero gives it back at once.
    #[must_use]
    pub const fn with_queue_full_budget(mut self, budget: Duration) -> Self {
        self.queue_full_budget = budget;
        self
    }

    fn for_data_dir(metadata: DaemonMetadata, data_dir: &Path) -> Self {
        Self {
            metadata,
            expected_store_identity: store_identity_text(data_dir),
            queue_full_budget: QUEUE_FULL_RETRY_BUDGET,
        }
    }

    /// Loads metadata from a data directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon metadata cannot be read.
    pub fn from_data_dir(data_dir: &Path) -> Result<Self> {
        let metadata = read_metadata(data_dir)?;
        if runtime_metadata_is_stale(data_dir)? {
            return Err(stale_metadata_error(data_dir));
        }
        Ok(Self::for_data_dir(metadata, data_dir))
    }

    /// Re-reads `egregored.json` through the documented runtime discovery flow
    /// and returns a client bound to the fresh metadata (issue #70).
    ///
    /// This runs the same staleness (runtime-lock) and liveness checks as the
    /// initial connect, so rotation never weakens stale-file detection or
    /// daemon ownership guarantees: a stopped, crashed, copied, or tampered
    /// metadata file fails closed here instead of yielding a trusted token.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata is missing, stale, or unreadable.
    fn refreshed(&self) -> Result<Self> {
        Self::from_data_dir(&self.metadata.data_dir)
    }

    /// Sends a request, retrying exactly once after a `token_rotated`
    /// rejection (issue #70).
    ///
    /// On the first `token_rotated` response the client re-reads runtime
    /// metadata (with the lock + liveness checks from [`Self::refreshed`])
    /// and retries the identical request — same body, same `request_id`,
    /// same idempotency key — with the fresh token. The retry result is
    /// returned as-is: a second `token_rotated` (or any other failure)
    /// surfaces to the caller, never a third attempt.
    fn request_with_rotation_retry(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
        include_auth: bool,
    ) -> Result<(u16, String)> {
        let (status, response_body) =
            self.request(method, path, body.clone(), timeout, include_auth)?;
        if !response_is_token_rotated(status, &response_body) {
            return Ok((status, response_body));
        }
        let fresh = self
            .refreshed()
            .context("daemon rotated its access token but runtime metadata could not be re-read")?;
        fresh.request(method, path, body, timeout, include_auth)
    }

    /// Sends graph records to the daemon.
    ///
    /// The records are ingested under the `codegraph` domain.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request or cannot be reached.
    pub fn ingest_records(
        &self,
        records: &[GraphRecord],
        agent_id: &str,
        session_id: &str,
        idempotency_key: &str,
        dangling_citation_policy: DanglingCitationPolicy,
    ) -> Result<DaemonIngestResponse> {
        self.ingest_records_in_domain(
            records,
            agent_id,
            session_id,
            idempotency_key,
            dangling_citation_policy,
            ("codegraph", true),
        )
    }

    /// Asks the daemon to persist its store indexes now
    /// (`POST /v1/admin/checkpoint`). A batched ingest calls it once, after
    /// its last batch.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon refuses the checkpoint or cannot be
    /// reached.
    pub fn checkpoint(&self) -> Result<()> {
        let (status, body) = self.request_with_rotation_retry(
            "POST",
            "/v1/admin/checkpoint",
            None,
            CLIENT_LONG_OPERATION_TIMEOUT,
            true,
        )?;
        if status == 200 {
            Ok(())
        } else {
            Err(anyhow!(
                "daemon checkpoint failed with HTTP {status}: {body}"
            ))
        }
    }

    /// Sends graph records of any mix of domains to the daemon, one request
    /// per [`IngestDomain`] in send order (issue #559).
    ///
    /// This is the client of `eg ingest --adapter daemon`, whose input can
    /// be the output of any producer: `eg scan`, `eg write …`, `eg
    /// scan-logs`, an importer, or an `eg export` dump. Each request carries
    /// the key [`domain_idempotency_key`] gives. A domain with a refused
    /// record ends the ingest; the domains after it are reported in
    /// `unsent` and not sent, and the domains before it stay written. An
    /// empty `records` sends one empty `codegraph` request, as before.
    ///
    /// `persist_indexes` is passed to every request: `false` on every batch
    /// of a batched ingest but the last checkpoint.
    ///
    /// # Errors
    ///
    /// Returns an error before sending anything if a record ID names no
    /// domain the daemon ingests, and an error naming the domain and the
    /// domains already written if the daemon cannot be reached or refuses a
    /// request.
    pub fn ingest_records_by_domain(
        &self,
        records: &[GraphRecord],
        (agent_id, session_id): (&str, &str),
        idempotency_key: &str,
        dangling_citation_policy: DanglingCitationPolicy,
        persist_indexes: bool,
    ) -> Result<DomainIngestOutcome> {
        let DomainGroups { mut groups } = group_records_by_domain(records)?;
        if groups.is_empty() {
            groups.push((IngestDomain::Codegraph, Vec::new()));
        }
        let domains = groups.len();
        let mut outcome = DomainIngestOutcome {
            response: DaemonIngestResponse::empty(),
            sent: Vec::new(),
            unsent: Vec::new(),
        };
        let mut groups = groups.into_iter();
        for (domain, group) in groups.by_ref() {
            let key = domain_idempotency_key(idempotency_key, domain, domains);
            // A code graph can repeat an ID, which the daemon refuses in one
            // request. Other domains keep that refusal: there two records
            // of one ID are a conflict, not two writes of one fact.
            let parts = if domain == IngestDomain::Codegraph {
                recovery_key_parts(&group)
            } else {
                None
            };
            let requests: Vec<(String, &[&GraphRecord])> = parts.as_ref().map_or_else(
                || vec![(key.clone(), group.as_slice())],
                |parts| {
                    parts
                        .iter()
                        .enumerate()
                        .map(|(index, part)| (part_idempotency_key(&key, index), part.as_slice()))
                        .collect()
                },
            );
            let mut refused = false;
            for (request_key, records) in requests {
                let response = self
                    .ingest_records_in_domain(
                        records,
                        agent_id,
                        session_id,
                        &request_key,
                        dangling_citation_policy,
                        (domain.as_str(), persist_indexes),
                    )
                    .with_context(|| {
                        let written: Vec<&str> =
                            outcome.sent.iter().map(|sent| sent.group_name()).collect();
                        if written.is_empty() {
                            format!("daemon ingest of {} records failed", domain.group_name())
                        } else {
                            format!(
                                "daemon ingest of {} records failed; already written: {}",
                                domain.group_name(),
                                written.join(", ")
                            )
                        }
                    })?;
                refused = response.failed > 0;
                outcome.response.absorb(response);
                if refused {
                    break;
                }
            }
            outcome.sent.push(domain);
            if refused {
                break;
            }
        }
        outcome.unsent = groups
            .map(|(domain, group)| (domain, group.len()))
            .collect();
        Ok(outcome)
    }

    /// Sends agent-memory records to the daemon.
    ///
    /// The domain is hardcoded to `agent_memory`: the MCP `record_observation`
    /// tool (issue #183) has no domain parameter of its own, so
    /// agent-authored observations cannot land in the deterministic
    /// `codegraph` domain. The daemon validates every record ID against the
    /// domain (`ensure_record_ids_match_domain`) as a second line of defense.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request or cannot be reached.
    pub fn ingest_agent_memory_records(
        &self,
        records: &[GraphRecord],
        agent_id: &str,
        session_id: &str,
        idempotency_key: &str,
        dangling_citation_policy: DanglingCitationPolicy,
    ) -> Result<DaemonIngestResponse> {
        self.ingest_records_in_domain(
            records,
            agent_id,
            session_id,
            idempotency_key,
            dangling_citation_policy,
            ("agent_memory", true),
        )
    }

    /// Sends the records of one feed batch of `eg serve` (ADR 0008) to the
    /// daemon, under the domain that their record IDs name.
    ///
    /// Every record of `records` must carry the ID prefix of `domain`; the
    /// daemon refuses the batch otherwise. A feed sends each domain of its
    /// batch in its own call, or in several when the domain does not fit one
    /// request (issue #515).
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request or cannot be reached.
    pub fn ingest_feed_records(
        &self,
        records: &[GraphRecord],
        domain: FeedDomain,
        session_id: &str,
        idempotency_key: &str,
    ) -> Result<DaemonIngestResponse> {
        self.ingest_records_in_domain(
            records,
            "zerg-feed",
            session_id,
            idempotency_key,
            DanglingCitationPolicy::RejectBatch,
            (domain.as_str(), true),
        )
    }

    /// Sends graph records to the daemon under an explicit ingest domain.
    ///
    /// Private: domain selection is a per-caller-type decision, so each
    /// caller type gets its own wrapper (`ingest_records` for `codegraph`,
    /// `ingest_agent_memory_records` for `agent_memory`,
    /// `ingest_feed_records` for a domain that a feed record ID names,
    /// `ingest_records_by_domain` for the domain each record ID names).
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request or cannot be reached.
    fn ingest_records_in_domain<R: Serialize>(
        &self,
        records: &[R],
        agent_id: &str,
        session_id: &str,
        idempotency_key: &str,
        dangling_citation_policy: DanglingCitationPolicy,
        (domain, persist_indexes): (&str, bool),
    ) -> Result<DaemonIngestResponse> {
        // A batch that defers its persist is one batch of a long ingest.
        let timeout = if persist_indexes {
            CLIENT_OPERATION_TIMEOUT
        } else {
            CLIENT_LONG_OPERATION_TIMEOUT
        };
        self.health()
            .context("daemon health validation failed before ingest")?;
        let body = json!({
            "request_id": request_id("ingest", idempotency_key),
            "agent_id": agent_id,
            "session_id": session_id,
            "idempotency_key": idempotency_key,
            "domain": domain,
            "created_at": chrono::Utc::now().to_rfc3339(),
            "payload": {
                "records": records,
                "dangling_citation_policy": dangling_citation_policy.as_str(),
                "persist_indexes": persist_indexes,
                "wait_ms": u64::try_from(timeout.saturating_sub(WRITE_WAIT_MARGIN).as_millis())
                    .unwrap_or(u64::MAX),
            },
        });
        let request = body;
        let started = Instant::now();
        let mut attempt = 0;
        let (status, body) = loop {
            let (status, body) = self.request_with_rotation_retry(
                "POST",
                "/v1/records/ingest",
                Some(request.clone()),
                timeout,
                true,
            )?;
            if let Some(busy) = DaemonBusy::from_response(status, &body)
                && let Some(wait) =
                    queue_full_wait(busy, attempt, started.elapsed(), self.queue_full_budget)
            {
                // The daemon wrote nothing of this request: send it again.
                thread::sleep(wait);
                attempt += 1;
                continue;
            }
            break (status, body);
        };
        if status != 200 {
            if DaemonIngestRefused::is_refusal_status(status) {
                return Err(DaemonIngestRefused { status, body }.into());
            }
            if let Some(busy) = DaemonBusy::from_response(status, &body) {
                return Err(busy.into());
            }
            if DaemonWritePending::is_answer(status, &body) {
                return Err(DaemonWritePending.into());
            }
            return Err(anyhow!("daemon ingest failed with HTTP {status}: {body}"));
        }
        let envelope: serde_json::Value =
            serde_json::from_str(&body).context("failed to parse daemon ingest response")?;
        serde_json::from_value(envelope["result"].clone())
            .context("failed to parse daemon ingest result from envelope")
    }

    /// Checks daemon health.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon does not respond successfully.
    pub fn health(&self) -> Result<()> {
        let (status, body) = self.request("GET", "/v1/health", None, CLIENT_TIMEOUT, false)?;
        if status == 200 {
            let body = serde_json::from_str::<serde_json::Value>(&body)
                .context("failed to parse daemon health response")?;
            if body.get("status").and_then(serde_json::Value::as_str) == Some("ok")
                && body.get("version").and_then(serde_json::Value::as_str)
                    == Some(env!("CARGO_PKG_VERSION"))
                && body.get("data_dir").and_then(serde_json::Value::as_str)
                    == Some(self.expected_store_identity.as_str())
            {
                Ok(())
            } else {
                Err(anyhow!("daemon health response did not match egregore"))
            }
        } else {
            Err(anyhow!("daemon health failed with HTTP {status}: {body}"))
        }
    }

    /// Fetches the daemon's machine-readable status, including the
    /// write-admission pressure block.
    ///
    /// The returned JSON is the stable `GET /v1/status` contract documented in
    /// `docs/schema/daemon-api.md`.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon does not respond successfully or the
    /// response cannot be parsed.
    pub fn status(&self) -> Result<serde_json::Value> {
        let (status, body) = self.request("GET", "/v1/status", None, CLIENT_TIMEOUT, true)?;
        if status != 200 {
            return Err(anyhow!("daemon status failed with HTTP {status}: {body}"));
        }
        serde_json::from_str(&body).context("failed to parse daemon status response")
    }

    /// Which writes the store has taken: the daemon that serves it and the
    /// `store_generation` of its status. Answers `None` for a daemon that
    /// predates `store_generation`.
    ///
    /// Two equal answers mean no write landed between them, so a caller may
    /// reuse records it read after the first. A restarted daemon counts from
    /// zero again, so the answer names the daemon too.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon does not answer its status.
    pub fn store_generation(&self) -> Result<Option<StoreGeneration>> {
        let status = self.status()?;
        Ok(status["store_generation"]
            .as_u64()
            .map(|writes| StoreGeneration {
                store: self.expected_store_identity.clone(),
                daemon_pid: self.metadata.pid,
                daemon_started_at_unix_ms: self.metadata.started_at_unix_ms,
                writes,
            }))
    }

    /// Fetches the daemon's capability manifest: the live query verbs with
    /// `implemented`/`reserved` statuses, the query schema version, and the
    /// accepted record `(domain, kind, schema_version)` tuples — the
    /// discovery surface integration bridges (MCP/SDK) negotiate against at
    /// startup instead of hard-coding the verb list.
    ///
    /// The returned JSON is the stable `GET /v1/capabilities` contract
    /// documented in `docs/schema/daemon-query.md`.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon does not respond successfully or the
    /// response cannot be parsed.
    pub fn capabilities(&self) -> Result<serde_json::Value> {
        let (status, body) = self.request("GET", "/v1/capabilities", None, CLIENT_TIMEOUT, true)?;
        if status != 200 {
            return Err(anyhow!(
                "daemon capabilities failed with HTTP {status}: {body}"
            ));
        }
        serde_json::from_str(&body).context("failed to parse daemon capabilities response")
    }

    /// Fetches all records from the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon does not respond successfully or the
    /// response cannot be parsed.
    pub fn get_all_records(&self) -> Result<(Vec<GraphRecord>, Vec<UnknownSchemaVersion>, String)> {
        let answer = self.request_records()?;
        let refused = match answer {
            RecordsRead::Records(records) => return Ok(records),
            RecordsRead::Refused { status, body } => (status, body),
        };
        let (status, body) = if response_is_token_rotated(refused.0, &refused.1) {
            let fresh = self.refreshed().context(
                "daemon rotated its access token but runtime metadata could not be re-read",
            )?;
            match fresh.request_records()? {
                RecordsRead::Records(records) => return Ok(records),
                RecordsRead::Refused { status, body } => (status, body),
            }
        } else {
            refused
        };
        Err(anyhow!(
            "daemon get_all_records failed with HTTP {status}: {body}"
        ))
    }

    /// Asks for every record once, and decodes them as they arrive: the text
    /// of the answer is never in memory as a whole.
    fn request_records(&self) -> Result<RecordsRead> {
        let stream = self.send("GET", "/v1/records", None, CLIENT_OPERATION_TIMEOUT, true)?;
        let mut answer = BufReader::with_capacity(RECORDS_READ_BUFFER_BYTES, stream);
        let status = read_response_head(&mut answer)?;
        if status == 200 {
            return parse_all_records_response(answer).map(RecordsRead::Records);
        }
        let mut body = String::new();
        answer
            .read_to_string(&mut body)
            .context("failed to read daemon response")?;
        Ok(RecordsRead::Refused { status, body })
    }

    /// Sends a verb query to the daemon and returns the `result.records` array.
    ///
    /// `verb` must be one of the documented verbs in `docs/schema/daemon-query.md`.
    /// `params` is the verb-specific parameter object.
    /// `as_of_valid_time` is an optional RFC3339 valid-time selector.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request or cannot be reached.
    /// Daemon-side rejections carry a [`DaemonQueryRejection`] so callers can
    /// recover the stable machine-readable error code via `downcast_ref`.
    pub fn query_verb(
        &self,
        verb: &str,
        params: &serde_json::Value,
        as_of_valid_time: Option<&str>,
    ) -> Result<Vec<serde_json::Value>> {
        let as_of = as_of_valid_time.map(|v| json!({ "valid_time": v }));
        let body = json!({
            "request_id": request_id("query", verb),
            "agent_id": "egregore-cli",
            "verb": verb,
            "params": params,
            "as_of": as_of,
        });
        let (status, body_str) = self.request_with_rotation_retry(
            "POST",
            "/v1/query",
            Some(body),
            CLIENT_OPERATION_TIMEOUT,
            true,
        )?;
        if status != 200 {
            return Err(anyhow::Error::new(DaemonQueryRejection::from_body(
                &body_str,
            )));
        }
        let envelope: serde_json::Value =
            serde_json::from_str(&body_str).context("failed to parse daemon query response")?;
        Ok(envelope["result"]["records"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    /// Sends a verb query to the daemon and returns the raw `result` object.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request or cannot be reached.
    pub fn query_verb_raw(
        &self,
        verb: &str,
        params: &serde_json::Value,
        as_of_valid_time: Option<&str>,
    ) -> Result<serde_json::Value> {
        let as_of = as_of_valid_time.map(|v| json!({ "valid_time": v }));
        let body = json!({
            "request_id": request_id("query", verb),
            "agent_id": "egregore-cli",
            "verb": verb,
            "params": params,
            "as_of": as_of,
        });
        let (status, body_str) = self.request_with_rotation_retry(
            "POST",
            "/v1/query",
            Some(body),
            CLIENT_OPERATION_TIMEOUT,
            true,
        )?;
        if status != 200 {
            return Err(anyhow::Error::new(DaemonQueryRejection::from_body(
                &body_str,
            )));
        }
        let envelope: serde_json::Value =
            serde_json::from_str(&body_str).context("failed to parse daemon query response")?;
        Ok(envelope["result"].clone())
    }

    /// Asks the daemon whether its store has a semantic vector index, before
    /// a caller loads an embedding model (`GET /v1/semantic-index`).
    ///
    /// Answers [`SemanticIndexProbe::Absent`] with the exact refusal that the
    /// `semantic_search` verb gives a store with no index. Answers
    /// [`SemanticIndexProbe::Unknown`] when the store has an index, or when
    /// the daemon predates the route: the caller then goes on to the verb,
    /// which decides.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached.
    pub fn semantic_index_probe(&self) -> Result<SemanticIndexProbe> {
        let (status, body) = self.request_with_rotation_retry(
            "GET",
            SEMANTIC_INDEX_PATH,
            None,
            CLIENT_OPERATION_TIMEOUT,
            true,
        )?;
        if status == 200 {
            return Ok(SemanticIndexProbe::Unknown);
        }
        let rejection = DaemonQueryRejection::from_body(&body);
        if rejection.code == ErrorCode::MissingSemanticIndex.as_str() {
            return Ok(SemanticIndexProbe::Absent(rejection));
        }
        Ok(SemanticIndexProbe::Unknown)
    }

    /// Sends a verb query with a full `as_of` selector object and returns the
    /// raw `result` object.
    ///
    /// Unlike [`Self::query_verb_raw`], the caller supplies the entire `as_of`
    /// object (e.g. `{ "transaction_time": "...", "valid_time": "..." }`), so
    /// the transaction-time axis can be exercised.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request or cannot be reached.
    pub fn query_verb_raw_with_as_of(
        &self,
        verb: &str,
        params: &serde_json::Value,
        as_of: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.query_verb_raw_with_budget(verb, params, as_of, None)
    }

    /// [`Self::query_verb_raw_with_as_of`] with an explicit read budget
    /// `timeout_ms` (`None` keeps the daemon's server-side default).
    ///
    /// Transaction-time semantic search copies the store and rebuilds the
    /// temporal vector index per query, which can outlast the default 5 s
    /// budget on a large store; its callers raise the budget here, still below
    /// the client's own operation timeout.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request (a
    /// [`DaemonQueryRejection`]) or cannot be reached.
    pub fn query_verb_raw_with_budget(
        &self,
        verb: &str,
        params: &serde_json::Value,
        as_of: Option<&serde_json::Value>,
        timeout_ms: Option<u64>,
    ) -> Result<serde_json::Value> {
        self.query_verb_waiting(verb, params, as_of, timeout_ms, CLIENT_OPERATION_TIMEOUT)
    }

    /// [`Self::query_verb_raw_with_budget`], waiting up to `wait` for the
    /// answer.
    fn query_verb_waiting(
        &self,
        verb: &str,
        params: &serde_json::Value,
        as_of: Option<&serde_json::Value>,
        timeout_ms: Option<u64>,
        wait: Duration,
    ) -> Result<serde_json::Value> {
        let mut body = json!({
            "request_id": request_id("query", verb),
            "agent_id": "egregore-cli",
            "verb": verb,
            "params": params,
            "as_of": as_of,
        });
        if let Some(timeout_ms) = timeout_ms {
            body["budget"] = json!({ "timeout_ms": timeout_ms });
        }
        let (status, body_str) =
            self.request_with_rotation_retry("POST", "/v1/query", Some(body), wait, true)?;
        if status != 200 {
            return Err(anyhow::Error::new(DaemonQueryRejection::from_body(
                &body_str,
            )));
        }
        let envelope: serde_json::Value =
            serde_json::from_str(&body_str).context("failed to parse daemon query response")?;
        Ok(envelope["result"].clone())
    }

    /// The code whose meaning comes closest to `query`, from the vectors that
    /// the daemon keeps (`eg daemon run --embed`).
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request (a
    /// [`DaemonQueryRejection`]) or cannot be reached.
    pub fn code_search(
        &self,
        query: &str,
        limit: usize,
        repo: Option<&str>,
    ) -> Result<serde_json::Value> {
        self.query_verb_waiting(
            "code_search",
            &json!({ "query": query, "limit": limit, "repo": repo }),
            None,
            Some(TOOL_ANSWER_BUDGET_MS),
            TOOL_ANSWER_CLIENT_TIMEOUT,
        )
    }

    /// The answer of a tool, worked out by the daemon from the part of the
    /// store that the question reaches (ADR 0024). `verb` is `blast_radius`,
    /// `symbol_context`, `task_evidence`, `failure_history`, `symbol_at`,
    /// `hot_paths`, `inspect_store`, `browse_nodes`, `node_neighbors` or
    /// `freshness_basis`.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the request (a
    /// [`DaemonQueryRejection`]) or cannot be reached.
    pub fn tool_answer(&self, verb: &str, params: &serde_json::Value) -> Result<ToolAnswer> {
        let result = self.query_verb_waiting(
            verb,
            params,
            None,
            Some(TOOL_ANSWER_BUDGET_MS),
            TOOL_ANSWER_CLIENT_TIMEOUT,
        )?;
        serde_json::from_value(result).with_context(|| format!("failed to parse the {verb} answer"))
    }

    /// Requests daemon shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon does not accept shutdown.
    pub fn shutdown(&self) -> Result<()> {
        self.health()
            .context("daemon health validation failed before shutdown")?;
        let (status, body) =
            self.request("POST", "/v1/admin/shutdown", None, CLIENT_TIMEOUT, true)?;
        if status == 200 {
            Ok(())
        } else {
            Err(anyhow!("daemon shutdown failed with HTTP {status}: {body}"))
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
        include_auth: bool,
    ) -> Result<(u16, String)> {
        let mut stream = self.send(method, path, body, timeout, include_auth)?;
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .context("failed to read daemon response")?;
        parse_http_response(&response)
    }

    /// Sends one request, and returns the stream its answer comes on.
    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
        include_auth: bool,
    ) -> Result<TcpStream> {
        let body = body
            .map(|value| serde_json::to_string(&value))
            .transpose()?;
        let body_text = body.as_deref().unwrap_or("");
        let authorization = if include_auth {
            format!("Authorization: Bearer {}\r\n", self.metadata.token)
        } else {
            String::new()
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: egregore\r\n{authorization}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_text}",
            body_text.len()
        );
        let address = self
            .metadata
            .address
            .parse::<SocketAddr>()
            .with_context(|| format!("invalid daemon address {}", self.metadata.address))?;
        let mut stream = TcpStream::connect_timeout(&address, timeout)
            .with_context(|| format!("failed to connect to {}", self.metadata.address))?;
        stream
            .set_read_timeout(Some(timeout))
            .context("failed to set daemon read timeout")?;
        stream
            .set_write_timeout(Some(timeout))
            .context("failed to set daemon write timeout")?;
        stream
            .write_all(request.as_bytes())
            .context("failed to write daemon request")?;
        stream
            .shutdown(Shutdown::Write)
            .context("failed to finish daemon request")?;
        Ok(stream)
    }
}

/// True when a daemon response is the `token_rotated` auth diagnostic
/// (issue #70): HTTP 401 with the stable `token_rotated` error code in the
/// envelope. Anything else — including a bare 401 `unauthorized` — is not a
/// rotation signal and must not trigger a metadata re-read.
fn response_is_token_rotated(status: u16, body: &str) -> bool {
    if status != 401 {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|envelope| {
            envelope
                .get("error")?
                .get("code")?
                .as_str()
                .map(str::to_owned)
        })
        .is_some_and(|code| code == ErrorCode::TokenRotated.as_str())
}

/// Starts the one thread that writes to the store. It calls `wrote` with the
/// records of each write once they are visible.
fn spawn_write_worker(
    write_rx: mpsc::Receiver<WriteCommand>,
    sink: Arc<RwLock<EmbeddedAletheiaSink>>,
    idempotency: Arc<Mutex<IdempotencyStore>>,
    pressure: Arc<PressureTracker>,
    snapshots: Arc<StoreSnapshots>,
    wrote: impl Fn(&[GraphRecord]) + Send + 'static,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut persist = DeferredPersist::default();
        loop {
            let received = persist.quiet_wait().map_or_else(
                || {
                    write_rx
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                },
                |wait| write_rx.recv_timeout(wait),
            );
            let mut command = match received {
                Ok(command) => command,
                // The queue went quiet with a persist due: run it now.
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    persist.run(&sink, &pressure.timings);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if !command.ticket.start() {
                // Its request gave up and said that nothing was written.
                pressure.on_complete();
                if persist.overdue(Instant::now()) {
                    persist.run(&sink, &pressure.timings);
                }
                continue;
            }
            pressure
                .timings
                .record(WriteStage::QueueWait, command.ticket.queued_at.elapsed());
            // The worker persists the indexes itself, after it replies.
            let wants_persist = std::mem::replace(&mut command.persist_indexes, false);
            // A write that runs past a second holds the Sprite.
            let busy = crate::sprite_task::soon();
            let result = apply_write(&command, &sink, &idempotency, &snapshots, &pressure.timings);
            // The write is visible before the generation moves, and the
            // generation moves before the writer hears back, so a client
            // never reads a snapshot older than its own write. A failed
            // write moves it too: that costs one fresh read, never a stale
            // answer.
            snapshots.wrote();
            wrote(&command.records);
            drop(busy);
            if wants_persist
                && result.as_ref().is_ok_and(|response| response.succeeded > 0)
                && sink_read(&sink).is_ok_and(|sink| sink.owes_an_index_persist())
            {
                persist.mark(Instant::now());
            }
            // Drain one queue slot before replying so pressure recovery is
            // observable as soon as the worker finishes the write.
            pressure.on_complete();
            let _ = command.response_tx.send(result);
            if persist.overdue(Instant::now()) {
                persist.run(&sink, &pressure.timings);
            }
        }
        // A daemon that stops leaves its indexes persisted.
        if persist.is_due() {
            persist.run(&sink, &pressure.timings);
        }
    })
}

/// How long the write queue stays quiet before a due index persist runs.
const INDEX_PERSIST_QUIET: Duration = Duration::from_secs(2);

/// The longest a due index persist waits while writes keep coming.
const INDEX_PERSIST_MAX_DEFER: Duration = Duration::from_secs(30);

/// The index persist that the write worker owes the store.
///
/// A persist rewrites every index of the store: two seconds and more over
/// 140,000 records. The worker ran one inside every write that asked for
/// it, under the store write lock, so every feed batch cost a full persist
/// and readers and the next write waited for it. The WAL keeps each write
/// durable without it (`docs/schema/daemon-api.md`), and a persist only
/// spares the next start a longer WAL replay. So the worker now persists
/// once the queue has been quiet for [`INDEX_PERSIST_QUIET`], at least every
/// [`INDEX_PERSIST_MAX_DEFER`] while writes keep coming, and when the daemon
/// stops, each time under the read lock, after the writer heard back.
///
/// None of that is due after each write. A persist took 23 seconds over
/// 960,000 records, and the next write waited for it, so a feed of six log
/// lines took as long. [`EmbeddedAletheiaSink::owes_an_index_persist`] says
/// when enough is unsaved.
#[derive(Debug, Default)]
struct DeferredPersist {
    /// When the oldest write that the last persist does not cover landed.
    due_since: Option<Instant>,
}

impl DeferredPersist {
    /// Notes a write that asked for a persist.
    fn mark(&mut self, now: Instant) {
        self.due_since.get_or_insert(now);
    }

    /// Whether a persist is due.
    const fn is_due(&self) -> bool {
        self.due_since.is_some()
    }

    /// How long the worker waits for the next write before it persists:
    /// `None` when nothing is due, so it waits for good.
    fn quiet_wait(&self) -> Option<Duration> {
        self.due_since.map(|_| INDEX_PERSIST_QUIET)
    }

    /// Whether a due persist has waited too long to wait for quiet.
    fn overdue(&self, now: Instant) -> bool {
        self.due_since
            .is_some_and(|since| now.saturating_duration_since(since) >= INDEX_PERSIST_MAX_DEFER)
    }

    /// Persists the indexes under the read lock. A failure is logged and
    /// tried again at the next due point: every write it covers is already
    /// durable in the WAL.
    fn run(&mut self, sink: &RwLock<EmbeddedAletheiaSink>, timings: &WriteTimings) {
        let busy = crate::sprite_task::soon();
        let clock = timings.time(WriteStage::IndexPersist);
        let outcome = sink_read(sink).and_then(|sink| {
            sink.persist_indexes()
                .map_err(|error| ApiError::internal(error.to_string()))
        });
        drop(clock);
        drop(busy);
        match outcome {
            Ok(()) => self.due_since = None,
            Err(error) => {
                // Bounded, operator-facing: a code and the adapter message,
                // never a record.
                eprintln!(
                    "{}",
                    json!({
                        "egregore_event": "index_persist_failed",
                        "code": error.code.as_str(),
                        "message": error.message.chars().take(400).collect::<String>(),
                        "at_unix_ms": unix_ms_u64(),
                    })
                );
                self.due_since = Some(Instant::now());
            }
        }
    }
}

// Attempts recovery of a pending write using the record_ids stored in the idempotency entry,
// BEFORE re-running evidence-link validation.  Checks both original records (content match)
// and synthesized edge IDs from the pending entry (presence check) so recovery is not
// declared complete when only source nodes committed but the synthesized edges did not.
// Returns Some(response) on successful recovery, None if the write is not yet committed.
fn recover_pending_write_pre_validation(
    command: &WriteCommand,
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
    idempotency: &Arc<Mutex<IdempotencyStore>>,
) -> WriteResult<Option<DaemonIngestResponse>> {
    let pending_record_ids: Vec<String> = {
        let store = idempotency
            .lock()
            .map_err(|_| ApiError::internal("idempotency store lock poisoned"))?;
        match store.get(&command.idempotency_key) {
            Some(IdempotencyEntry::Pending { record_ids, .. }) => record_ids.clone(),
            _ => return Ok(None),
        }
    };
    // Build the set of original record IDs for efficient lookup.
    let original_ids: BTreeSet<&str> = command.records.iter().map(GraphRecord::id).collect();
    let all_matched = {
        let sink_guard = sink
            .read()
            .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
        // Content-match all original records (catches payload mismatches).
        let originals_ok = command.records.iter().all(|r| {
            sink_guard
                .expected_record_state(r)
                .is_ok_and(|s| matches!(s, ExpectedRecordState::Matched))
        });
        // Presence-check synthesized edge IDs (those in the pending entry but not in the
        // original batch) to avoid falsely completing recovery when edges are missing.
        let synthesized_ok = pending_record_ids
            .iter()
            .filter(|id| !original_ids.contains(id.as_str()))
            .all(|id| sink_guard.read_back(id).is_ok_and(|r| r.is_some()));
        originals_ok && synthesized_ok
    };
    if !all_matched {
        return Ok(None);
    }
    let response = DaemonIngestResponse {
        attempted: pending_record_ids.len(),
        succeeded: pending_record_ids.len(),
        failed: 0,
        failures: Vec::new(),
        record_ids: pending_record_ids.clone(),
        idempotent: true,
        // Recovery verified every record already matches the store: nothing
        // new was written by this call (issue #130).
        inserted: 0,
        unchanged: pending_record_ids.len(),
    };
    complete_idempotency_entry(
        &command.idempotency_key,
        &command.payload_hash,
        &response,
        idempotency,
    )?;
    Ok(Some(response))
}

#[allow(clippy::too_many_lines)]
fn apply_write(
    command: &WriteCommand,
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
    idempotency: &Arc<Mutex<IdempotencyStore>>,
    snapshots: &StoreSnapshots,
    timings: &WriteTimings,
) -> WriteResult {
    let validating = timings.time(WriteStage::Validate);
    validate_unique_recovery_keys(&command.records)?;

    // Consult the idempotency cache BEFORE running schema/evidence-link validation so that
    // a committed replay returns the cached response immediately without re-executing
    // validation against the current store state (which can differ from the original
    // write, e.g. the target has since grown additional temporal observations).
    let is_pending = {
        let store = idempotency
            .lock()
            .map_err(|_| ApiError::internal("idempotency store lock poisoned"))?;
        if let Some(entry) = store.get(&command.idempotency_key) {
            if entry.payload_hash() != command.payload_hash {
                return Err(ApiError::conflict(
                    "idempotency key reused with different payload",
                ));
            }
            match entry {
                IdempotencyEntry::Committed { response, .. } => {
                    let mut response = response.clone();
                    response.idempotent = true;
                    return Ok(response);
                }
                IdempotencyEntry::Pending { .. } => true,
            }
        } else {
            false
        }
    };

    // For pending retries: attempt recovery BEFORE re-running evidence-link validation.
    // Re-running validation can fail spuriously when the original write's target nodes are
    // now in the store (e.g. an ambiguous temporal target that appears in both the store
    // and the retry batch).
    if is_pending
        && let Some(response) = recover_pending_write_pre_validation(command, sink, idempotency)?
    {
        return Ok(response);
    }

    validate_record_schema_versions(&command.records)?;
    validate_no_local_path_identity_in_shared_store(&command.records, sink)?;
    validate_verification_domain_records(&command.records)?;
    validate_artifact_domain_records(&command.records, sink)?;
    let project_edges = validate_project_domain_records(&command.records, sink)?;
    let user_context_edges = validate_user_context_domain_records(&command.records, sink)?;
    validate_semantic_domain_records(&command.records, sink, snapshots)?;

    let (synthesized_edges, canonical_nodes) =
        validate_and_synthesize_evidence_edges(&command.records, sink, snapshots)?;
    let synthesized_edges = project_edges
        .into_iter()
        .chain(user_context_edges)
        .chain(synthesized_edges)
        .collect::<Vec<_>>();

    // A submitted record whose ID matches a synthesized edge ID is either the
    // same edge restated (an importer's output or an `eg export` dump carries
    // the edges a store already holds, issue #578) or a conflict. For a
    // restatement the submitted edge is written and the daemon's copy is
    // dropped: the pending receipt keeps the submitted records, so restart
    // recovery and offline receipt repair compare the store against exactly
    // what was written. A conflict refuses the whole request, so the
    // submitted record is never written first and the synthesized edge then
    // refused as a mismatch.
    let restated = restated_synthesized_edge_ids(&command.records, &synthesized_edges)?;
    let synthesized_edges = synthesized_edges
        .into_iter()
        .filter(|edge| !restated.contains(edge.id()))
        .collect::<Vec<_>>();

    // Replace triple-resolved source nodes with their canonical versions (evidence_links
    // filled with the resolved target_record_id) so both representations agree.
    let canonical_node_map: BTreeMap<&str, &GraphRecord> =
        canonical_nodes.iter().map(|r| (r.id(), r)).collect();
    let all_records: Vec<GraphRecord> = command
        .records
        .iter()
        .map(|r| {
            canonical_node_map
                .get(r.id())
                .copied()
                .cloned()
                .unwrap_or_else(|| r.clone())
        })
        .chain(synthesized_edges)
        .collect();
    let record_ids = all_records
        .iter()
        .map(|record| record.id().to_owned())
        .collect::<Vec<_>>();

    drop(validating);

    if !is_pending {
        let _receipt = timings.time(WriteStage::Receipt);
        let mut store = idempotency
            .lock()
            .map_err(|_| ApiError::internal("idempotency store lock poisoned"))?;
        store
            .set_entry_durably(
                command.idempotency_key.clone(),
                IdempotencyEntry::Pending {
                    payload_hash: command.payload_hash.clone(),
                    record_ids: record_ids.clone(),
                    // Store original records so restart recovery re-enqueues the
                    // same payload and recomputes the same hash.  Synthesized edges
                    // are re-derived from the original records on recovery.
                    records: command.records.clone(),
                },
            )
            .map_err(|error| ApiError::internal(error.to_string()))?;
    }

    if is_pending
        && let Some(response) = recover_pending_write(
            &command.idempotency_key,
            &command.payload_hash,
            &all_records,
            sink,
            idempotency,
        )?
    {
        return Ok(response);
    }

    let report = {
        let _ingest = timings.time(WriteStage::Ingest);
        let mut sink = sink
            .write()
            .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
        let report =
            ingest_records_with_policy(&all_records, &mut *sink, command.dangling_citation_policy);
        if report.succeeded > 0 && command.persist_indexes {
            sink.persist_indexes()
                .map_err(|error| ApiError::internal(error.to_string()))?;
        }
        report
    };
    let response = DaemonIngestResponse::from_report(report, record_ids, false);
    let _receipt = timings.time(WriteStage::Receipt);
    complete_idempotency_entry(
        &command.idempotency_key,
        &command.payload_hash,
        &response,
        idempotency,
    )?;
    Ok(response)
}

/// The IDs of submitted records that restate an edge the daemon synthesizes
/// in the same request, or a conflict naming the first submitted record that
/// reuses a synthesized edge ID for anything else (issue #578).
///
/// A submitted edge restates a synthesized one when the two agree on every
/// field but the descriptive `summary` and the `producer` envelope: same ID,
/// schema version, label, endpoints, confidence and temporal metadata. The
/// importers and the embedded adapter word their summaries their own way,
/// and an export carries whatever the store holds, so neither text is part
/// of the fact. The daemon writes the restatement in place of its own edge,
/// so one request never writes two versions of one edge.
fn restated_synthesized_edge_ids<'a>(
    submitted: &'a [GraphRecord],
    synthesized: &[GraphRecord],
) -> WriteResult<BTreeSet<&'a str>> {
    let by_id: BTreeMap<&str, &GraphRecord> =
        synthesized.iter().map(|edge| (edge.id(), edge)).collect();
    let mut restated = BTreeSet::new();
    // Every submitted record is compared, not one per ID: a request may hold
    // several edge records under one ID (temporal versions), and each must
    // be the same edge for the ID to be dropped as restated.
    for record in submitted {
        let id = record.id();
        let Some(&edge) = by_id.get(id) else {
            continue;
        };
        if edge_fact(record) != edge_fact(edge) {
            return Err(ApiError::conflict(format!(
                "synthesized edge ID '{id}' conflicts with a submitted record that is not the same edge"
            )));
        }
        restated.insert(id);
    }
    Ok(restated)
}

/// An edge with its descriptive fields (`summary`, `producer`) cleared, for
/// comparing two statements of one edge. Any other record is returned as is,
/// so it never equals an edge.
fn edge_fact(record: &GraphRecord) -> GraphRecord {
    let mut fact = record.clone();
    if let GraphRecord::Edge {
        summary, producer, ..
    } = &mut fact
    {
        summary.clear();
        *producer = None;
    }
    fact
}

fn recover_pending_write(
    idempotency_key: &str,
    payload_hash: &str,
    records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
    idempotency: &Arc<Mutex<IdempotencyStore>>,
) -> WriteResult<Option<DaemonIngestResponse>> {
    if has_duplicate_recovery_keys(records) || has_ambiguous_recovery_keys(records) {
        return Err(ApiError::conflict(
            "idempotency key has duplicate record IDs in pending recovery; manual repair is required",
        ));
    }
    let matched = {
        let sink = sink
            .read()
            .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
        let mut matched = 0;
        let mut mismatched = 0;
        for record in records {
            match sink.expected_record_state(record) {
                Ok(ExpectedRecordState::Matched) => matched += 1,
                Ok(ExpectedRecordState::Mismatched) => mismatched += 1,
                Ok(ExpectedRecordState::Missing) => {}
                Err(error) => return Err(ApiError::internal(error.to_string())),
            }
        }
        (matched, mismatched)
    };
    let (matched, mismatched) = matched;
    if mismatched > 0 {
        return Err(ApiError::conflict(
            "idempotency key has conflicting committed records; manual repair is required",
        ));
    }
    if matched == 0 {
        return Ok(None);
    }
    if matched != records.len() {
        return Err(ApiError::conflict(
            "idempotency key has a partial committed write; manual repair is required",
        ));
    }

    let response = DaemonIngestResponse {
        attempted: records.len(),
        succeeded: records.len(),
        failed: 0,
        failures: Vec::new(),
        record_ids: records
            .iter()
            .map(|record| record.id().to_owned())
            .collect::<Vec<_>>(),
        idempotent: false,
        // Every record verified Matched against the committed store: this
        // recovery wrote nothing new (issue #130).
        inserted: 0,
        unchanged: records.len(),
    };
    complete_idempotency_entry(idempotency_key, payload_hash, &response, idempotency)?;
    let mut response = response;
    response.idempotent = true;
    Ok(Some(response))
}

#[allow(clippy::too_many_lines)]
fn validate_no_local_path_identity_in_shared_store(
    records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
) -> WriteResult<()> {
    // A Repository node is considered "local-path unsafe" if it has no identity payload
    // (machine-local write path; can't verify the source) or if the payload explicitly
    // declares LocalPath identity.
    let incoming_local_path_ids: Vec<&str> = records
        .iter()
        .filter_map(|record| {
            if let GraphRecord::Node {
                id,
                kind: NodeKind::Repository,
                repository_identity,
                ..
            } = record
            {
                let is_unsafe = repository_identity.as_deref().is_none_or(|payload| {
                    incoming_identity_is_local(payload)
                        || !repository_id_matches_payload(id, payload)
                });
                if is_unsafe {
                    return Some(id.as_str());
                }
            }
            None
        })
        .collect();

    let incoming_repo_ids: BTreeSet<&str> = records
        .iter()
        .filter_map(|record| {
            if let GraphRecord::Node {
                id,
                kind: NodeKind::Repository,
                ..
            } = record
            {
                return Some(id.as_str());
            }
            None
        })
        .collect();

    let incoming_has_non_codegraph = records
        .iter()
        .any(|record| !record.id().starts_with("codegraph:"));

    let incoming_tombstoned_ids: BTreeSet<&str> = records
        .iter()
        .filter_map(|record| {
            if let GraphRecord::Tombstone { deleted_id, .. } = record {
                Some(deleted_id.as_str())
            } else {
                None
            }
        })
        .collect();

    // One pass over the Repository nodes and the active tombstones. Every
    // write comes through here.
    let facts = sink_read(sink)?
        .shared_store_facts()
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let (existing_repository_ids, stored_local_path_ids, store_is_multi_domain) = (
        facts.repository_ids,
        facts.local_path_repository_ids,
        facts.has_non_codegraph_records,
    );

    // Inverse check: if the store already has local_path repos, block writes that would
    // make the store shared (different repo ID or non-codegraph records).
    // Exception: a batch that tombstones the stored local-path repo is a migration write;
    // allow it so callers can retire a LocalPath identity and adopt a Remote one atomically.
    for stored_local_path_id in &stored_local_path_ids {
        if incoming_tombstoned_ids.contains(stored_local_path_id.as_str()) {
            continue;
        }
        let incoming_adds_different_repo = incoming_repo_ids
            .iter()
            .any(|id| *id != stored_local_path_id.as_str());
        if incoming_adds_different_repo || incoming_has_non_codegraph {
            return Err(ApiError::new(
                ErrorCode::LocalPathIdentityUnsupported,
                "store already contains a Repository with identity_source 'local_path'; \
                 adding a different repository or non-codegraph records would make it shared. \
                 Use a remote-backed clone or --repo-id-override.",
            ));
        }
    }

    if incoming_local_path_ids.is_empty() {
        return Ok(());
    }

    // Reject if the incoming batch itself contains 2+ distinct local_path Repository IDs.
    let distinct_incoming: BTreeSet<&str> = incoming_local_path_ids.iter().copied().collect();
    if distinct_incoming.len() > 1 {
        return Err(ApiError::new(
            ErrorCode::LocalPathIdentityUnsupported,
            "ingest batch contains multiple distinct Repository nodes with \
             identity_source 'local_path'; only one local-path repository may be \
             ingested into a store",
        ));
    }

    for incoming_id in incoming_local_path_ids {
        let has_other_repo = existing_repository_ids
            .iter()
            .any(|existing| existing != incoming_id)
            || incoming_repo_ids.iter().any(|id| *id != incoming_id);
        if has_other_repo || store_is_multi_domain || incoming_has_non_codegraph {
            return Err(ApiError::new(
                ErrorCode::LocalPathIdentityUnsupported,
                "Repository node with identity_source 'local_path' cannot be ingested into a \
                 shared store. Use a remote-backed clone or --repo-id-override to assign a \
                 stable identity before ingesting into a shared daemon store.",
            ));
        }
    }

    Ok(())
}

/// Returns `true` if an incoming Repository identity payload indicates machine-local identity.
///
/// A `Remote` payload is safe only when `remote_url` is present and non-local.
/// A `LocalRootCommit` payload is safe only when `root_commit_sha` is present and non-empty.
fn incoming_identity_is_local(payload: &crate::ir::RepositoryIdentityPayload) -> bool {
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

/// Verification-domain node kinds permitted under `verification:v1:` IDs.
/// The node kinds permitted under the verification domain.
///
/// Re-exported from `crate::query::trust` so the write path here and the
/// read-side gate in `crate::criteria_coverage` (issue #115) share ONE list — a
/// kind added to the domain must not become persistable without also becoming
/// readable as verification evidence, or vice versa.
const VERIFICATION_NODE_KINDS: &[NodeKind] = crate::query::VERIFICATION_DOMAIN_KINDS;

/// Validates verification-domain records against the rules in
/// `docs/schema/verification.md`:
/// - Every record MUST carry an evidence handle (`source_artifact_hash`,
///   `source_artifact_path`, or `stdout_handle.hash`).
/// - `stdout_handle.inline` MUST be `None` when `stdout_handle.bytes` exceeds
///   the 16 KiB inline ceiling.
/// - `kind` must be one of the verification node kinds.
/// - `executed_at`, when present, must be a valid RFC 3339 timestamp.
/// - `schema_version` must equal `VERIFICATION_SCHEMA_VERSION`.
///
/// A record is treated as verification-domain when its ID starts with
/// `verification:v1:` (per `record_id_matches_domain`) or when it carries
/// `domain = "verification"` explicitly.
fn validate_verification_domain_records(records: &[GraphRecord]) -> WriteResult<()> {
    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            domain,
            schema_version,
            stdout_handle,
            stderr_handle,
            executed_at,
            ..
        } = record
        else {
            continue;
        };
        let is_verification =
            id.starts_with("verification:v1:") || domain.as_deref() == Some("verification");
        if !is_verification {
            continue;
        }

        if *schema_version != VERIFICATION_SCHEMA_VERSION {
            return Err(ApiError::bad_request(format!(
                "verification node '{id}' has schema_version {schema_version} but only \
                 version {VERIFICATION_SCHEMA_VERSION} is accepted"
            )));
        }

        if !VERIFICATION_NODE_KINDS.contains(kind) {
            return Err(ApiError::bad_request(format!(
                "node kind '{}' is not permitted under the verification domain; \
                 allowed kinds: CommandRun, Verification, TestRun, CIStatus, BenchmarkRun, \
                 CoverageReport, ProofResult",
                kind.as_str()
            )));
        }

        if let Some(ts) = executed_at.as_deref()
            && DateTime::parse_from_rfc3339(ts).is_err()
        {
            return Err(ApiError::bad_request(format!(
                "verification node '{id}' has invalid executed_at timestamp '{ts}'; \
                 must be RFC 3339"
            )));
        }

        // The predicate itself is shared with the read-side gate in
        // `crate::criteria_coverage` (issue #115), so "what may be persisted as
        // evidence" and "what a reader may treat as evidence" cannot fork.
        if !crate::query::has_evidence_handle(record) {
            return Err(ApiError::new(
                ErrorCode::MissingEvidenceHandle,
                "verification-domain records must carry an evidence handle \
                 (source_artifact_hash, source_artifact_path, stdout_handle.hash, \
                 or stderr_handle.hash)",
            ));
        }

        if let Some(h) = stdout_handle.as_deref() {
            validate_verification_output_handle("stdout_handle", h)?;
        }
        if let Some(h) = stderr_handle.as_deref() {
            validate_verification_output_handle("stderr_handle", h)?;
        }
    }
    Ok(())
}

/// Artifact-domain node kinds permitted under `artifact:v1:` IDs.
const ARTIFACT_NODE_KINDS: &[NodeKind] = &[NodeKind::PatchArtifact];

/// `PatchArtifact.patch_status` values defined by `docs/schema/agent-actions.md`.
const PATCH_STATUS_VALUES: &[&str] = &[
    "applied_clean",
    "applied_with_conflicts",
    "invalid_syntax",
    "invalid_no_base",
    "rejected_validation",
    "unverified",
    "superseded",
];

/// Validates artifact-domain records against `docs/schema/agent-actions.md`.
#[allow(clippy::too_many_lines)]
fn validate_artifact_domain_records(
    records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
) -> WriteResult<()> {
    let sink_guard = sink
        .read()
        .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            domain,
            schema_version,
            patch_status,
            base_commit,
            unknown_base_reason,
            target_files,
            patch_bytes_hash,
            patch_bytes_size,
            patch_handle,
            validation_summary,
            source_artifact_path,
            source_artifact_hash,
            producer_session_id,
            valid_time,
            valid_time_source,
            ingested_at,
            ..
        } = record
        else {
            continue;
        };
        let is_artifact = id.starts_with("artifact:v1:") || domain.as_deref() == Some("artifact");
        if !is_artifact {
            continue;
        }
        if !id.starts_with("artifact:v1:") {
            return Err(ApiError::bad_request(format!(
                "artifact-domain record '{id}' must use artifact:v1: ID prefix"
            )));
        }

        if *schema_version != ARTIFACT_SCHEMA_VERSION {
            return Err(ApiError::bad_request(format!(
                "artifact node '{id}' has schema_version {schema_version} but only version \
                 {ARTIFACT_SCHEMA_VERSION} is accepted"
            )));
        }
        if !ARTIFACT_NODE_KINDS.contains(kind) {
            return Err(ApiError::bad_request(format!(
                "node kind '{}' is not permitted under the artifact domain; allowed kind: \
                 PatchArtifact",
                kind.as_str()
            )));
        }
        if domain.as_deref() != Some("artifact") {
            return Err(ApiError::missing_field(
                "domain (PatchArtifact requires domain artifact)",
            ));
        }

        let status = required_str(patch_status.as_deref(), "patch_status")?;
        if !PATCH_STATUS_VALUES.contains(&status) {
            return Err(ApiError::bad_request(format!(
                "PatchArtifact.patch_status '{status}' is not recognized; expected one of: {}",
                PATCH_STATUS_VALUES.join(", ")
            )));
        }
        let has_base_commit = base_commit
            .as_deref()
            .is_some_and(|commit| !commit.is_empty());
        if status == "invalid_no_base" && has_base_commit {
            return Err(ApiError::bad_request(
                "PatchArtifact.base_commit must be null when patch_status is invalid_no_base",
            ));
        }
        if has_base_commit
            && unknown_base_reason
                .as_deref()
                .is_some_and(|reason| !reason.is_empty())
        {
            return Err(ApiError::bad_request(
                "PatchArtifact.unknown_base_reason must be null when base_commit is set",
            ));
        }
        if !has_base_commit && unknown_base_reason.as_deref() != Some("unknown_base") {
            return Err(ApiError::missing_field(
                "unknown_base_reason (required when base_commit is null)",
            ));
        }
        let target_files = target_files
            .as_ref()
            .ok_or_else(|| ApiError::missing_field("target_files"))?;
        if status == "invalid_syntax" && !target_files.is_empty() {
            return Err(ApiError::bad_request(
                "PatchArtifact.target_files must be empty when patch_status is invalid_syntax",
            ));
        }
        required_str(patch_bytes_hash.as_deref(), "patch_bytes_hash")?;
        let patch_bytes_size =
            patch_bytes_size.ok_or_else(|| ApiError::missing_field("patch_bytes_size"))?;
        let handle = patch_handle
            .as_deref()
            .ok_or_else(|| ApiError::missing_field("patch_handle"))?;
        if handle.path.is_empty() {
            return Err(ApiError::missing_field("patch_handle.path"));
        }
        if let Some(inline) = handle.inline.as_deref() {
            let inline_len = inline.len() as u64;
            if inline_len > patch_bytes_size {
                return Err(ApiError::bad_request(
                    "PatchArtifact.patch_bytes_size must be >= patch_handle.inline length",
                ));
            }
            if inline_len > INLINE_PAYLOAD_CEILING || patch_bytes_size > INLINE_PAYLOAD_CEILING {
                return Err(ApiError::inline_payload_exceeds_ceiling(
                    "PatchArtifact.patch_handle.inline must be None when patch bytes exceed the \
                     16 KiB ceiling; demote to handle-only before writing",
                ));
            }
        }
        required_str(validation_summary.as_deref(), "validation_summary")?;
        required_str(source_artifact_path.as_deref(), "source_artifact_path")?;
        required_str(source_artifact_hash.as_deref(), "source_artifact_hash")?;
        let producer_session_id =
            required_str(producer_session_id.as_deref(), "producer_session_id")?;
        validate_agent_session_ref(
            "PatchArtifact.producer_session_id",
            producer_session_id,
            records,
            &*sink_guard,
        )?;
        let valid_time = required_str(valid_time.as_deref(), "valid_time")?;
        if DateTime::parse_from_rfc3339(valid_time).is_err() {
            return Err(ApiError::bad_request(format!(
                "PatchArtifact.valid_time '{valid_time}' is not a valid RFC 3339 timestamp"
            )));
        }
        if valid_time_source.as_deref() != Some("produced_at") {
            return Err(ApiError::bad_request(
                "PatchArtifact.valid_time_source must equal produced_at",
            ));
        }
        let ingested_at = required_str(ingested_at.as_deref(), "ingested_at")?;
        if DateTime::parse_from_rfc3339(ingested_at).is_err() {
            return Err(ApiError::bad_request(format!(
                "PatchArtifact.ingested_at '{ingested_at}' is not a valid RFC 3339 timestamp"
            )));
        }
    }

    for record in records {
        let GraphRecord::Node {
            id,
            kind: NodeKind::PatchArtifact,
            patch_status: Some(new_status),
            ..
        } = record
        else {
            continue;
        };
        match sink_guard.read_back(id) {
            Ok(Some(GraphRecord::Node {
                kind: NodeKind::PatchArtifact,
                patch_status: Some(existing_status),
                ..
            })) if existing_status != *new_status => {
                return Err(ApiError::patch_status_pinned(format!(
                    "PatchArtifact.patch_status is append-only for '{id}'; existing status \
                     '{existing_status}' cannot be rewritten to '{new_status}'"
                )));
            }
            Ok(_) => {}
            Err(error) => return Err(ApiError::internal(error.to_string())),
        }
    }
    Ok(())
}

/// Project-domain node kinds permitted under `project:v1:` IDs.
const PROJECT_NODE_KINDS: &[NodeKind] = &[
    NodeKind::Task,
    NodeKind::AcceptanceCriterion,
    NodeKind::ExternalLink,
    NodeKind::Product,
    NodeKind::Project,
    NodeKind::Plan,
    NodeKind::GitHubIssue,
    NodeKind::PR,
    NodeKind::Review,
    // Source-system participant identity (issue #335); carries only a login +
    // system and is keyed on `(system, login)`.
    NodeKind::ExternalIdentity,
    // Append-only review-state transition history (issue #336).
    NodeKind::ReviewStateTransition,
    NodeKind::LocalTask,
    // Importer diagnostics are valid project records; they carry entity_id == id
    // and valid_time == transaction_time so partial imports remain ingestible.
    NodeKind::Diagnostic,
];

const PROJECT_FULL_NODE_KINDS: &[NodeKind] = &[
    NodeKind::Task,
    NodeKind::AcceptanceCriterion,
    NodeKind::ExternalLink,
    // Source-system participant identity (issue #335): a login-less or
    // system-less identity node is not a citable identity, so it must clear a
    // required-field check before a REVIEWED_BY/REQUESTED_REVIEW_FROM edge can
    // bind to it.
    NodeKind::ExternalIdentity,
    // Review-state transition (issue #336): a transition with no kind or no
    // actor login is not a citable history record, so it must clear a
    // required-field check before a TRANSITIONS_REVIEW edge can bind to it.
    NodeKind::ReviewStateTransition,
];

const PROJECT_EDGE_LABELS: &[EdgeLabel] = &[
    EdgeLabel::ClosesAcceptanceCriterion,
    EdgeLabel::OwnedByTask,
    EdgeLabel::ExternalHandle,
    EdgeLabel::DependsOn,
    EdgeLabel::TouchesFile,
    EdgeLabel::MergedAs,
    EdgeLabel::ReviewsCommit,
    EdgeLabel::ReviewedBy,
    EdgeLabel::RequestedReviewFrom,
    EdgeLabel::TransitionsReview,
    EdgeLabel::MentionsSymbol,
    EdgeLabel::ReferencesTask,
];

#[allow(clippy::too_many_lines)]
fn validate_project_domain_records(
    records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
) -> WriteResult<Vec<GraphRecord>> {
    let sink_guard = sink
        .read()
        .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
    let mut synthesized_edges = Vec::new();
    for record in records {
        match record {
            GraphRecord::Node {
                id,
                kind,
                schema_version,
                domain,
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
                text,
                status,
                verification_link_id,
                system,
                url,
                system_native_id,
                discovered_at,
                author,
                identity_system,
                transition_kind,
                valid_time,
                valid_time_source,
                transaction_time,
                ..
            } => {
                let is_project = id.starts_with("project:v1:")
                    || domain.as_deref() == Some("project")
                    || matches!(
                        kind,
                        NodeKind::AcceptanceCriterion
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
                    );
                if !is_project {
                    continue;
                }
                validate_project_node_base(
                    id,
                    *kind,
                    *schema_version,
                    domain.as_deref(),
                    entity_id.as_deref(),
                    valid_time.as_deref(),
                    valid_time_source.as_deref(),
                    transaction_time.as_deref(),
                )?;
                if !PROJECT_FULL_NODE_KINDS.contains(kind) {
                    continue;
                }
                match kind {
                    NodeKind::Task => {
                        validate_project_task(
                            id,
                            title.as_deref(),
                            body_handle.as_deref(),
                            status.as_deref(),
                            source_kind.as_deref(),
                            source_external_link_id.as_deref(),
                            assignees.as_deref(),
                            labels.as_deref(),
                            priority.as_deref(),
                            records,
                            &*sink_guard,
                        )?;
                        let link_id = required_str(
                            source_external_link_id.as_deref(),
                            "Task.source_external_link_id",
                        )?;
                        synthesized_edges.push(project_edge(
                            EdgeLabel::ExternalHandle,
                            id,
                            link_id,
                            "Project Task external source handle",
                        ));
                    }
                    NodeKind::AcceptanceCriterion => {
                        validate_project_acceptance_criterion(
                            id,
                            parent_task_id.as_deref(),
                            *ordinal,
                            text.as_deref(),
                            status.as_deref(),
                            verification_link_id.as_deref(),
                            records,
                            &*sink_guard,
                        )?;
                        let parent_id = required_str(
                            parent_task_id.as_deref(),
                            "AcceptanceCriterion.parent_task_id",
                        )?;
                        synthesized_edges.push(project_edge(
                            EdgeLabel::OwnedByTask,
                            id,
                            parent_id,
                            "AcceptanceCriterion belongs to Task",
                        ));
                        if let Some(verification_id) = verification_link_id.as_deref() {
                            synthesized_edges.push(project_edge(
                                EdgeLabel::ClosesAcceptanceCriterion,
                                id,
                                verification_id,
                                "AcceptanceCriterion closed by verification evidence",
                            ));
                        }
                    }
                    NodeKind::ExternalLink => validate_project_external_link(
                        id,
                        system.as_deref(),
                        url.as_deref(),
                        system_native_id.as_deref(),
                        discovered_at.as_deref(),
                    )?,
                    NodeKind::ExternalIdentity => validate_project_external_identity(
                        author.as_deref(),
                        identity_system.as_deref(),
                    )?,
                    NodeKind::ReviewStateTransition => validate_project_review_state_transition(
                        transition_kind.as_deref(),
                        author.as_deref(),
                    )?,
                    _ => {}
                }
            }
            GraphRecord::Edge {
                id,
                schema_version,
                label,
                source,
                target,
                confidence,
                ..
            } if id.starts_with("project:v1:") => {
                validate_project_edge(
                    id,
                    *schema_version,
                    *label,
                    source,
                    target,
                    confidence.as_deref(),
                    records,
                    &*sink_guard,
                )?;
            }
            _ => {}
        }
    }
    drop(sink_guard);
    Ok(synthesized_edges)
}

fn adapter_read_error_to_api(error: AdapterError) -> ApiError {
    match error {
        AdapterError::TimedOut { .. } => ApiError::query_timeout(),
        AdapterError::UnknownSchemaVersion { version, .. } => {
            ApiError::unknown_record_schema_version(&version)
        }
        other => ApiError::internal(other.to_string()),
    }
}

fn validate_record_schema_versions(records: &[GraphRecord]) -> WriteResult<()> {
    for record in records {
        validate_record_version(record)
            .map_err(|unknown| ApiError::unknown_schema_version(&unknown))?;
    }
    Ok(())
}

fn validate_semantic_domain_records(
    records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
    snapshots: &StoreSnapshots,
) -> WriteResult<()> {
    // Only a semantic drift node reads the store. Every write came through
    // here, and it read the whole store first: a feed batch with no
    // semantic record paid a full read in the write worker, and the queue
    // filled behind it.
    let is_semantic_node = |record: &GraphRecord| {
        matches!(record, GraphRecord::Node { id, domain, .. }
            if id.starts_with("semantic:v1:") || domain.as_deref() == Some("semantic"))
    };
    let store_records = if records.iter().any(is_semantic_node) {
        let (_, stored) = snapshots.stored(
            Deadline::none(),
            || sink_read(sink),
            read_stored_records_for_write,
        )?;
        Some(stored)
    } else {
        None
    };
    // A drift edge is stored once, never copied per commit, so the stored
    // records answer whether one exists.
    let store_records = store_records
        .as_deref()
        .map_or(&[][..], StoredRecords::records);

    for record in records {
        match record {
            GraphRecord::Node { id, domain, .. }
                if id.starts_with("semantic:v1:") || domain.as_deref() == Some("semantic") =>
            {
                validate_semantic_drift_node(record, records, store_records, sink)?;
            }
            GraphRecord::Edge {
                id,
                schema_version,
                label,
                source,
                target,
                ..
            } if id.starts_with("semantic:v1:") => {
                if *schema_version != SEMANTIC_SCHEMA_VERSION {
                    return Err(ApiError::bad_request(format!(
                        "semantic edge '{id}' has schema_version {schema_version} but only version {SEMANTIC_SCHEMA_VERSION} is accepted"
                    )));
                }
                let sink_guard = sink
                    .read()
                    .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
                validate_semantic_edge(id, *label, source, target, records, &*sink_guard)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_semantic_drift_node(
    record: &GraphRecord,
    records: &[GraphRecord],
    store_records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
) -> WriteResult<()> {
    let GraphRecord::Node {
        id,
        kind,
        schema_version,
        semantic_drift,
        embedding_model,
        valid_time,
        valid_time_source,
        ingested_at,
        domain,
        ..
    } = record
    else {
        return Ok(());
    };

    if !id.starts_with("semantic:v1:") {
        return Err(ApiError::bad_request(format!(
            "semantic-domain record '{id}' must use semantic:v1: ID prefix"
        )));
    }
    if *schema_version != SEMANTIC_SCHEMA_VERSION {
        return Err(ApiError::bad_request(format!(
            "semantic node '{id}' has schema_version {schema_version} but only version {SEMANTIC_SCHEMA_VERSION} is accepted"
        )));
    }
    if domain.as_deref() != Some("semantic") {
        return Err(ApiError::bad_request(format!(
            "semantic node '{id}' must carry domain 'semantic'"
        )));
    }
    // Vector-index identity nodes (issue #104) are semantic-domain records that
    // are NOT drift measurements: they carry an `embedding_model` payload instead
    // of a `semantic_drift` one and are deliberately non-temporal (they describe a
    // store's live index, not a commit-anchored observation). Without this arm the
    // documented `eg export --data-dir <embed store>` →
    // `eg ingest --adapter daemon` round trip would 400 the whole batch.
    if *kind == NodeKind::EmbeddingModel {
        if embedding_model.is_none() {
            return Err(ApiError::missing_field("embedding_model"));
        }
        if semantic_drift.is_some() {
            return Err(ApiError::bad_request(format!(
                "EmbeddingModel node '{id}' must not carry a semantic_drift payload"
            )));
        }
        return Ok(());
    }
    if *kind != NodeKind::SemanticDrift {
        return Err(ApiError::bad_request(format!(
            "node kind '{}' is not permitted for semantic drift records",
            kind.as_str()
        )));
    }

    required_str(valid_time.as_deref(), "valid_time")?;
    required_str(valid_time_source.as_deref(), "valid_time_source")?;
    required_str(ingested_at.as_deref(), "ingested_at")?;

    let drift = semantic_drift
        .as_deref()
        .ok_or_else(|| ApiError::missing_field("semantic_drift"))?;
    validate_semantic_drift_payload(id, drift)?;
    let sink_guard = sink
        .read()
        .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
    validate_semantic_drift_endpoint(
        "SemanticDrift.target_record_id",
        &drift.target_record_id,
        records,
        &*sink_guard,
    )?;
    validate_semantic_drift_endpoint(
        "SemanticDrift.prior_record_id",
        &drift.prior_record_id,
        records,
        &*sink_guard,
    )?;
    validate_semantic_drift_edges(id, drift, records, store_records)?;
    validate_semantic_drift_immutable(id, drift, &*sink_guard)
}

fn validate_semantic_drift_edges(
    id: &str,
    drift: &crate::ir::SemanticDriftMetadata,
    records: &[GraphRecord],
    store_records: &[GraphRecord],
) -> WriteResult<()> {
    if !semantic_edge_present(
        id,
        EdgeLabel::DriftsFrom,
        &drift.target_record_id,
        records,
        store_records,
    ) {
        return Err(ApiError::new(
            ErrorCode::DriftPriorTargetMismatch,
            format!("SemanticDrift '{id}' is missing DRIFTS_FROM edge to target_record_id"),
        ));
    }
    if !semantic_edge_present(
        id,
        EdgeLabel::DriftsPrior,
        &drift.prior_record_id,
        records,
        store_records,
    ) {
        return Err(ApiError::new(
            ErrorCode::DriftPriorTargetMismatch,
            format!("SemanticDrift '{id}' is missing DRIFTS_PRIOR edge to prior_record_id"),
        ));
    }
    Ok(())
}

fn validate_semantic_drift_immutable(
    id: &str,
    drift: &crate::ir::SemanticDriftMetadata,
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    match sink.read_back(id) {
        Ok(Some(GraphRecord::Node {
            semantic_drift: Some(existing),
            ..
        })) if (existing.score - drift.score).abs() > SEMANTIC_DRIFT_REPLAY_SCORE_TOLERANCE => {
            Err(ApiError::new(
                ErrorCode::DriftRecordImmutable,
                format!(
                    "SemanticDrift '{id}' is immutable; existing score {} cannot be rewritten to {}",
                    existing.score, drift.score
                ),
            ))
        }
        Ok(_) => Ok(()),
        Err(error) => Err(ApiError::internal(error.to_string())),
    }
}

fn validate_semantic_drift_payload(
    record_id: &str,
    drift: &crate::ir::SemanticDriftMetadata,
) -> WriteResult<()> {
    required_str(
        Some(drift.embedding_model.provider.as_str()),
        "embedding_model.provider",
    )?;
    required_str(
        Some(drift.embedding_model.name.as_str()),
        "embedding_model.name",
    )?;
    required_str(
        Some(drift.embedding_model.version.as_str()),
        "embedding_model.version",
    )?;
    if drift.embedding_model.dim == 0 {
        return Err(ApiError::bad_request(format!(
            "SemanticDrift '{record_id}' embedding_model.dim must be greater than zero"
        )));
    }
    required_str(
        Some(drift.embedding_model.content_hash.as_str()),
        "embedding_model.content_hash",
    )?;
    required_str(Some(drift.metric_kind.as_str()), "metric_kind")?;
    if !drift.score.is_finite() {
        return Err(ApiError::bad_request(format!(
            "SemanticDrift '{record_id}' score must be a finite JSON number"
        )));
    }
    if !drift.selection_threshold.is_finite() {
        return Err(ApiError::bad_request(format!(
            "SemanticDrift '{record_id}' selection_threshold must be finite"
        )));
    }
    required_str(Some(drift.selection_basis.as_str()), "selection_basis")?;
    Ok(())
}

fn validate_semantic_drift_endpoint(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    if !value.starts_with("codegraph:") {
        return Err(ApiError::new(
            ErrorCode::DriftPriorTargetMismatch,
            format!("{field} must reference a codegraph File or Symbol; got '{value}'"),
        ));
    }
    match lookup_node_kind(value, records, sink)? {
        Some(NodeKind::File | NodeKind::Symbol) => Ok(()),
        Some(kind) => Err(ApiError::new(
            ErrorCode::DriftPriorTargetMismatch,
            format!(
                "{field} must reference a codegraph File or Symbol; target '{value}' has kind {}",
                kind.as_str()
            ),
        )),
        None => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("{field} target '{value}' not found in store or batch"),
        )),
    }
}

fn semantic_edge_present(
    source: &str,
    label: EdgeLabel,
    target: &str,
    batch: &[GraphRecord],
    store_records: &[GraphRecord],
) -> bool {
    batch.iter().chain(store_records.iter()).any(|record| {
        matches!(
            record,
            GraphRecord::Edge {
                label: edge_label,
                source: edge_source,
                target: edge_target,
                ..
            } if *edge_label == label && edge_source == source && edge_target == target
        )
    })
}

fn validate_semantic_edge(
    edge_id: &str,
    label: EdgeLabel,
    source: &str,
    target: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    if !matches!(
        label,
        EdgeLabel::DriftsFrom | EdgeLabel::DriftsPrior | EdgeLabel::MeasuredBy
    ) {
        return Err(ApiError::bad_request(format!(
            "semantic edge '{edge_id}' uses unsupported label '{}'",
            label.as_str()
        )));
    }
    if !source.starts_with("semantic:v1:") {
        return Err(ApiError::bad_request(format!(
            "semantic edge '{edge_id}' requires a semantic:v1: source; got '{source}'"
        )));
    }
    let source_kind = lookup_node_kind(source, records, sink)?;
    if !matches!(source_kind, Some(NodeKind::SemanticDrift)) {
        return Err(ApiError::bad_request(format!(
            "semantic edge '{edge_id}' requires a SemanticDrift source"
        )));
    }
    match label {
        EdgeLabel::DriftsFrom | EdgeLabel::DriftsPrior => {
            validate_semantic_drift_endpoint("semantic edge target", target, records, sink)
        }
        EdgeLabel::MeasuredBy => {
            if !target.starts_with("semantic:v1:") {
                return Err(ApiError::new(
                    ErrorCode::DriftPriorTargetMismatch,
                    format!(
                        "semantic MEASURED_BY edge '{edge_id}' requires a semantic:v1: EmbeddingModel target; got '{target}'"
                    ),
                ));
            }
            match lookup_node_kind(target, records, sink)? {
                Some(NodeKind::EmbeddingModel) => Ok(()),
                Some(kind) => Err(ApiError::new(
                    ErrorCode::DriftPriorTargetMismatch,
                    format!(
                        "semantic MEASURED_BY edge '{edge_id}' target has kind {}; expected EmbeddingModel",
                        kind.as_str()
                    ),
                )),
                None => Err(ApiError::new(
                    ErrorCode::UnresolvedEvidenceTarget,
                    format!("semantic MEASURED_BY target '{target}' not found in store or batch"),
                )),
            }
        }
        _ => unreachable!("semantic edge labels were checked above"),
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_project_node_base(
    id: &str,
    kind: NodeKind,
    schema_version: u32,
    domain: Option<&str>,
    entity_id: Option<&str>,
    valid_time: Option<&str>,
    valid_time_source: Option<&str>,
    transaction_time: Option<&str>,
) -> WriteResult<()> {
    if !id.starts_with("project:v1:") {
        return Err(ApiError::bad_request(format!(
            "project-domain record '{id}' must use project:v1: ID prefix"
        )));
    }
    if schema_version != PROJECT_SCHEMA_VERSION {
        return Err(ApiError::bad_request(format!(
            "project node '{id}' has schema_version {schema_version} but only version {PROJECT_SCHEMA_VERSION} is accepted"
        )));
    }
    if domain != Some("project") {
        return Err(ApiError::bad_request(format!(
            "project node '{id}' must carry domain 'project'"
        )));
    }
    if !PROJECT_NODE_KINDS.contains(&kind) {
        return Err(ApiError::bad_request(format!(
            "node kind '{}' is not permitted under the project domain",
            kind.as_str()
        )));
    }
    let entity_id = required_str(entity_id, "entity_id")?;
    if entity_id != id {
        return Err(ApiError::bad_request(format!(
            "project node '{id}' entity_id must equal its stable record id in v1"
        )));
    }
    validate_rfc3339_field("valid_time", required_str(valid_time, "valid_time")?)?;
    required_str(valid_time_source, "valid_time_source")?;
    validate_rfc3339_field(
        "transaction_time",
        required_str(transaction_time, "transaction_time")?,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_project_task(
    id: &str,
    title: Option<&str>,
    body_handle: Option<&OutputHandle>,
    status: Option<&str>,
    source_kind: Option<&str>,
    source_external_link_id: Option<&str>,
    assignees: Option<&[String]>,
    labels: Option<&[String]>,
    priority: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    required_str(title, "Task.title")?;
    let handle = body_handle.ok_or_else(|| ApiError::missing_field("Task.body_handle"))?;
    validate_project_output_handle("Task.body_handle", handle)?;
    required_str(status, "Task.status")?;
    required_str(source_kind, "Task.source_kind")?;
    let link_id = required_str(source_external_link_id, "Task.source_external_link_id")?;
    validate_project_ref(
        "Task.source_external_link_id",
        link_id,
        "project:v1:",
        "ExternalLink",
        &[NodeKind::ExternalLink],
        records,
        sink,
    )?;
    assignees.ok_or_else(|| ApiError::missing_field("Task.assignees"))?;
    labels.ok_or_else(|| ApiError::missing_field("Task.labels"))?;
    required_str(priority, "Task.priority")?;
    if id != link_id && !id.starts_with("project:v1:") {
        return Err(ApiError::bad_request("Task.id must use project:v1: prefix"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_project_acceptance_criterion(
    _id: &str,
    parent_task_id: Option<&str>,
    ordinal: Option<u32>,
    text: Option<&str>,
    status: Option<&str>,
    verification_link_id: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let parent_id = required_str(parent_task_id, "AcceptanceCriterion.parent_task_id")?;
    validate_project_ref(
        "AcceptanceCriterion.parent_task_id",
        parent_id,
        "project:v1:",
        "Task",
        &[NodeKind::Task],
        records,
        sink,
    )?;
    ordinal.ok_or_else(|| ApiError::missing_field("AcceptanceCriterion.ordinal"))?;
    required_str(text, "AcceptanceCriterion.text")?;
    let status = required_str(status, "AcceptanceCriterion.status")?;
    if status == "verified" && verification_link_id.is_none() {
        return Err(ApiError::new(
            ErrorCode::AcceptanceCriterionMissingVerification,
            "AcceptanceCriterion.status verified requires verification_link_id",
        ));
    }
    if let Some(verification_id) = verification_link_id {
        validate_project_verification_ref(
            "AcceptanceCriterion.verification_link_id",
            verification_id,
            records,
            sink,
        )?;
    }
    Ok(())
}

fn validate_project_external_link(
    _id: &str,
    system: Option<&str>,
    url: Option<&str>,
    system_native_id: Option<&str>,
    discovered_at: Option<&str>,
) -> WriteResult<()> {
    required_str(system, "ExternalLink.system")?;
    required_str(url, "ExternalLink.url")?;
    required_str(system_native_id, "ExternalLink.system_native_id")?;
    validate_rfc3339_field(
        "ExternalLink.discovered_at",
        required_str(discovered_at, "ExternalLink.discovered_at")?,
    )
}

/// Required-field check for a `project.ExternalIdentity` node (issue #335).
///
/// A source-system participant identity is keyed on `(identity_system, author)`,
/// where `author` carries the plaintext login. A login-less or system-less node
/// is not a citable identity — accepting one would let a later
/// `REVIEWED_BY`/`REQUESTED_REVIEW_FROM` edge bind to an anonymous target and
/// break the reviewer-identity joins. Require both before persistence.
fn validate_project_external_identity(
    author: Option<&str>,
    identity_system: Option<&str>,
) -> WriteResult<()> {
    required_str(author, "ExternalIdentity.author")?;
    required_str(identity_system, "ExternalIdentity.identity_system")?;
    Ok(())
}

/// Required-field check for a `project.ReviewStateTransition` node (issue #336).
///
/// A review-state transition is an append-only history event keyed on a timeline
/// event id. A transition with no `transition_kind` (the closed event vocabulary)
/// or no `author` (the actor login) is not a citable history record — accepting
/// one would let a later `TRANSITIONS_REVIEW` edge bind to an anonymous event and
/// break the review-state-history joins. Require both before persistence.
fn validate_project_review_state_transition(
    transition_kind: Option<&str>,
    author: Option<&str>,
) -> WriteResult<()> {
    required_str(transition_kind, "ReviewStateTransition.transition_kind")?;
    required_str(author, "ReviewStateTransition.author")?;
    Ok(())
}

fn validate_project_ref(
    field: &'static str,
    value: &str,
    expected_prefix: &'static str,
    expected_kind: &'static str,
    allowed_kinds: &[NodeKind],
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    if !value.starts_with(expected_prefix) {
        return Err(ApiError::bad_request(format!(
            "{field} must reference a {expected_prefix} {expected_kind}; got '{value}'"
        )));
    }
    match lookup_node_kind(value, records, sink)? {
        Some(kind) if allowed_kinds.contains(&kind) => Ok(()),
        Some(kind) => Err(ApiError::bad_request(format!(
            "{field} must reference a {expected_prefix} {expected_kind}; target '{value}' has kind {}",
            kind.as_str()
        ))),
        None => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("{field} target '{value}' not found in store or batch"),
        )),
    }
}

fn validate_project_verification_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    validate_project_ref(
        field,
        value,
        "verification:v1:",
        "Verification, CommandRun, or TestRun",
        &[
            NodeKind::Verification,
            NodeKind::CommandRun,
            NodeKind::TestRun,
        ],
        records,
        sink,
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn validate_project_edge(
    edge_id: &str,
    schema_version: u32,
    label: EdgeLabel,
    source: &str,
    target: &str,
    confidence: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    if schema_version != PROJECT_SCHEMA_VERSION {
        return Err(ApiError::bad_request(format!(
            "project edge '{edge_id}' has schema_version {schema_version} but only version {PROJECT_SCHEMA_VERSION} is accepted"
        )));
    }
    if !PROJECT_EDGE_LABELS.contains(&label) {
        return Err(ApiError::bad_request(format!(
            "project edge '{edge_id}' uses unsupported label '{}'",
            label.as_str()
        )));
    }
    let source_kind = lookup_node_kind(source, records, sink)?;
    let target_kind = lookup_node_kind(target, records, sink)?;
    match label {
        EdgeLabel::OwnedByTask => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::AcceptanceCriterion],
                target_kind,
                &[NodeKind::Task],
            )?;
        }
        EdgeLabel::ExternalHandle => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::Task, NodeKind::AcceptanceCriterion],
                target_kind,
                &[NodeKind::ExternalLink],
            )?;
        }
        // Task dependency edge (issue #161): Task -> Task only. Self-loops are
        // structural input; the query surfaces them as cycle diagnostics.
        EdgeLabel::DependsOn => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::Task],
                target_kind,
                &[NodeKind::Task],
            )?;
        }
        EdgeLabel::ClosesAcceptanceCriterion => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::AcceptanceCriterion],
                target_kind,
                crate::query::CLOSURE_TARGET_KINDS,
            )?;
        }
        // docs/schema/project-graph.md: a Task or a GitHub Review touches a
        // File (#514).
        EdgeLabel::TouchesFile => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::Task, NodeKind::Review],
                target_kind,
                &[NodeKind::File],
            )?;
        }
        // A GitHub Review references the Task of its issue or PR (#514).
        EdgeLabel::ReferencesTask => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::Review],
                target_kind,
                &[NodeKind::Task],
            )?;
        }
        // Importer-only Commit-anchor edges: MERGED_AS (Task, #333) and its
        // review-side mirror REVIEWS_COMMIT (Review, #334). Both require the FROM
        // node to carry the exact importer source_kind so a forged/mistyped node
        // is never persisted as merge/review evidence.
        EdgeLabel::MergedAs | EdgeLabel::ReviewsCommit => {
            let (from_kind, from_source_kind) = if label == EdgeLabel::MergedAs {
                (NodeKind::Task, "github_pr")
            } else {
                (NodeKind::Review, "github_review")
            };
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[from_kind],
                target_kind,
                &[NodeKind::Commit],
            )?;
            require_project_edge_source_kind(
                edge_id,
                label,
                source,
                from_source_kind,
                records,
                sink,
            )?;
        }
        // Reviewer-identity edges (issue #335). REVIEWED_BY originates from a
        // `github_review` Review; REQUESTED_REVIEW_FROM from a `github_pr` Task.
        // Both target an ExternalIdentity, and both require the FROM node's
        // importer source_kind so a forged/mistyped node can never mint a
        // reviewer-identity binding.
        EdgeLabel::ReviewedBy | EdgeLabel::RequestedReviewFrom => {
            let (from_kind, from_source_kind) = if label == EdgeLabel::ReviewedBy {
                (NodeKind::Review, "github_review")
            } else {
                (NodeKind::Task, "github_pr")
            };
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[from_kind],
                target_kind,
                &[NodeKind::ExternalIdentity],
            )?;
            require_project_edge_source_kind(
                edge_id,
                label,
                source,
                from_source_kind,
                records,
                sink,
            )?;
        }
        // Review-state transition edge (issue #336). TRANSITIONS_REVIEW
        // originates from a `ReviewStateTransition` and targets the `Review` it
        // acted on. The kind check frames the edge directionally so a wrong-kind
        // source or target can never mint a review-state-history binding.
        EdgeLabel::TransitionsReview => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::ReviewStateTransition],
                target_kind,
                &[NodeKind::Review],
            )?;
        }
        EdgeLabel::MentionsSymbol => {
            validate_project_edge_kinds(
                edge_id,
                label,
                source_kind,
                &[NodeKind::Task],
                target_kind,
                &[NodeKind::Symbol],
            )?;
            validate_confidence(edge_id, label, confidence)?;
        }
        _ => {}
    }
    Ok(())
}

/// Requires a directly-submitted project edge's FROM node to carry an exact
/// `source_kind`, so importer-only relations (`MERGED_AS` → `github_pr`,
/// `REVIEWS_COMMIT` → `github_review`) can never originate from a forged or
/// mistyped source node (issues #333/#334).
fn require_project_edge_source_kind(
    edge_id: &str,
    label: EdgeLabel,
    source: &str,
    expected: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    match lookup_node_source_kind(source, records, sink)?.as_deref() {
        Some(kind) if kind == expected => Ok(()),
        Some(other) => Err(ApiError::bad_request(format!(
            "project edge '{edge_id}' label '{}' requires a {expected} source node, not source_kind '{other}'",
            label.as_str()
        ))),
        None => Err(ApiError::bad_request(format!(
            "project edge '{edge_id}' label '{}' requires a {expected} source node, but the source node has no source_kind",
            label.as_str()
        ))),
    }
}

fn validate_project_edge_kinds(
    edge_id: &str,
    label: EdgeLabel,
    source_kind: Option<NodeKind>,
    allowed_sources: &[NodeKind],
    target_kind: Option<NodeKind>,
    allowed_targets: &[NodeKind],
) -> WriteResult<()> {
    match source_kind {
        Some(kind) if allowed_sources.contains(&kind) => {}
        Some(kind) => {
            return Err(ApiError::bad_request(format!(
                "project edge '{edge_id}' label '{}' has invalid source kind {}",
                label.as_str(),
                kind.as_str()
            )));
        }
        None => {
            return Err(ApiError::new(
                ErrorCode::UnresolvedEvidenceTarget,
                format!("project edge '{edge_id}' source not found"),
            ));
        }
    }
    match target_kind {
        Some(kind) if allowed_targets.contains(&kind) => Ok(()),
        Some(kind) => Err(ApiError::bad_request(format!(
            "project edge '{edge_id}' label '{}' has invalid target kind {}",
            label.as_str(),
            kind.as_str()
        ))),
        None => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("project edge '{edge_id}' target not found"),
        )),
    }
}

fn validate_project_output_handle(field: &'static str, handle: &OutputHandle) -> WriteResult<()> {
    if handle.hash.is_empty() {
        return Err(ApiError::bad_request(format!(
            "{field}.hash must not be empty"
        )));
    }
    let inline_len = handle.inline.as_deref().map_or(0, |s| s.len() as u64);
    if inline_len > handle.bytes {
        return Err(ApiError::bad_request(format!(
            "{field}.bytes must be >= inline payload length"
        )));
    }
    if inline_len > INLINE_PAYLOAD_CEILING
        || (handle.inline.is_some() && handle.bytes > INLINE_PAYLOAD_CEILING)
    {
        return Err(ApiError::inline_payload_exceeds_ceiling(format!(
            "{field}.inline must be None when bytes exceeds the 16 KiB ceiling; demote to handle-only before writing"
        )));
    }
    Ok(())
}

fn validate_rfc3339_field(field: &'static str, value: &str) -> WriteResult<()> {
    if DateTime::parse_from_rfc3339(value).is_err() {
        return Err(ApiError::bad_request(format!(
            "{field} '{value}' is not a valid RFC 3339 timestamp"
        )));
    }
    Ok(())
}

fn parse_rfc3339_field(
    field: &'static str,
    value: &str,
) -> WriteResult<DateTime<chrono::FixedOffset>> {
    DateTime::parse_from_rfc3339(value).map_err(|_| {
        ApiError::bad_request(format!(
            "{field} '{value}' is not a valid RFC 3339 timestamp"
        ))
    })
}

fn validate_confidence(
    edge_id: &str,
    label: EdgeLabel,
    confidence: Option<&str>,
) -> WriteResult<()> {
    let valid = confidence
        .and_then(|s| s.parse::<f64>().ok())
        .is_some_and(|v| (0.0..=1.0).contains(&v));
    if !valid {
        return Err(ApiError::bad_request(format!(
            "project edge '{edge_id}' label '{}' requires a numeric confidence in [0.0, 1.0]",
            label.as_str()
        )));
    }
    Ok(())
}

fn project_edge(label: EdgeLabel, source: &str, target: &str, summary: &str) -> GraphRecord {
    let id = project_edge_id(label, source, target);
    GraphRecord::Edge {
        id,
        schema_version: PROJECT_SCHEMA_VERSION,
        label,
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
        summary: summary.to_owned(),
        producer: None,
    }
}

fn project_edge_id(label: EdgeLabel, source: &str, target: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in ["project", "edge", label.as_str(), source, target] {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!(
        "project:v{PROJECT_SCHEMA_VERSION}:{}",
        hasher.finalize().to_hex()
    )
}

const USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_N: usize = 3;
const USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_K: usize = 2;

const USER_CONTEXT_NODE_KINDS: &[NodeKind] = &[
    NodeKind::PromoteCandidate,
    NodeKind::PromotionPrompt,
    NodeKind::PromotionDecision,
    NodeKind::Preference,
    NodeKind::WorkflowRule,
    NodeKind::NamingDecision,
    NodeKind::Constraint,
];

const USER_CONTEXT_DURABLE_NODE_KINDS: &[NodeKind] = &[
    NodeKind::Preference,
    NodeKind::WorkflowRule,
    NodeKind::NamingDecision,
    NodeKind::Constraint,
];

const USER_CONTEXT_PROPOSED_BY_TARGET_KINDS: &[NodeKind] = &[
    NodeKind::Observation,
    NodeKind::AgentTurn,
    NodeKind::Decision,
];

const USER_CONTEXT_CONTRADICTS_TARGET_KINDS: &[NodeKind] = &[
    NodeKind::Preference,
    NodeKind::WorkflowRule,
    NodeKind::NamingDecision,
    NodeKind::Constraint,
];

const USER_CONTEXT_NAMING_ENTITY_KINDS: &[&str] = &[
    "crate", "module", "type", "function", "field", "feature", "other",
];

const USER_CONTEXT_WORKFLOW_TRIGGERS: &[&str] = &[
    "pre_commit",
    "pre_pr",
    "pre_merge",
    "pre_command",
    "post_command",
];

const USER_CONTEXT_LIFECYCLE_PHASES: &[&str] =
    &["pre_commit", "pre_pr", "pre_merge", "runtime", "any"];

const USER_CONTEXT_EDGE_LABELS: &[EdgeLabel] = &[
    EdgeLabel::ProposedBy,
    EdgeLabel::PromptedFor,
    EdgeLabel::DecidedOn,
    EdgeLabel::MaterializedAs,
    EdgeLabel::RevokedBy,
    EdgeLabel::Contradicts,
    EdgeLabel::ScopedToRepo,
];

const USER_CONTEXT_ONLY_EDGE_LABELS: &[EdgeLabel] = &[
    EdgeLabel::ProposedBy,
    EdgeLabel::PromptedFor,
    EdgeLabel::DecidedOn,
    EdgeLabel::MaterializedAs,
    EdgeLabel::RevokedBy,
    EdgeLabel::ScopedToRepo,
];

#[allow(clippy::too_many_lines)]
fn validate_user_context_domain_records(
    records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
) -> WriteResult<Vec<GraphRecord>> {
    let sink_guard = sink
        .read()
        .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
    let mut synthesized_edges = Vec::new();
    for record in records {
        match record {
            GraphRecord::Node {
                id,
                kind,
                schema_version,
                domain,
                confidence,
                superseded_by,
                evidence_quality,
                valid_time,
                valid_time_source,
                user_context,
                ..
            } => {
                let is_user_context = id.starts_with("user_context:v1:")
                    || domain.as_deref() == Some("user_context")
                    || USER_CONTEXT_NODE_KINDS.contains(kind);
                if !is_user_context {
                    if !user_context.is_empty() {
                        return Err(ApiError::bad_request(format!(
                            "non-user-context node '{id}' must not carry user-context fields"
                        )));
                    }
                    continue;
                }
                validate_user_context_node_base(
                    id,
                    *kind,
                    *schema_version,
                    domain.as_deref(),
                    valid_time.as_deref(),
                    valid_time_source.as_deref(),
                )?;
                match kind {
                    NodeKind::PromoteCandidate => {
                        synthesized_edges.extend(validate_promote_candidate(
                            id,
                            confidence.as_deref(),
                            superseded_by.as_deref(),
                            evidence_quality.as_deref(),
                            user_context,
                            records,
                            &*sink_guard,
                        )?);
                    }
                    NodeKind::PromotionPrompt => {
                        validate_promotion_prompt(id, user_context, records, &*sink_guard)?;
                        synthesized_edges.push(user_context_edge(
                            EdgeLabel::PromptedFor,
                            id,
                            required_str(
                                user_context.candidate_id.as_deref(),
                                "PromotionPrompt.candidate_id",
                            )?,
                            None,
                            "PromotionPrompt prompted for PromoteCandidate",
                        ));
                    }
                    NodeKind::PromotionDecision => {
                        validate_promotion_decision(id, user_context, records, &*sink_guard)?;
                        let candidate_id = required_str(
                            user_context.candidate_id.as_deref(),
                            "PromotionDecision.candidate_id",
                        )?;
                        synthesized_edges.push(user_context_edge(
                            EdgeLabel::DecidedOn,
                            id,
                            candidate_id,
                            None,
                            "PromotionDecision decided on PromoteCandidate",
                        ));
                        if matches!(
                            user_context.outcome.as_deref(),
                            Some("approved" | "edited_then_approved")
                        ) {
                            let materialized_id = required_str(
                                user_context.materialized_record_id.as_deref(),
                                "PromotionDecision.materialized_record_id",
                            )?;
                            if promotion_decision_uses_revocation_candidate(
                                user_context,
                                records,
                                &*sink_guard,
                            )? {
                                synthesized_edges.push(user_context_edge(
                                    EdgeLabel::RevokedBy,
                                    materialized_id,
                                    id,
                                    None,
                                    "PromotionDecision revoked durable user-context record",
                                ));
                            } else {
                                synthesized_edges.push(user_context_edge(
                                    EdgeLabel::MaterializedAs,
                                    id,
                                    materialized_id,
                                    None,
                                    "PromotionDecision materialized durable user-context record",
                                ));
                            }
                        }
                    }
                    NodeKind::Preference
                    | NodeKind::WorkflowRule
                    | NodeKind::NamingDecision
                    | NodeKind::Constraint => {
                        validate_durable_user_context(
                            id,
                            *kind,
                            user_context,
                            records,
                            &*sink_guard,
                        )?;
                    }
                    _ => {}
                }
            }
            GraphRecord::Edge {
                id,
                schema_version,
                label,
                source,
                target,
                confidence,
                ..
            } if id.starts_with("user_context:v1:") => {
                validate_user_context_edge(
                    id,
                    *schema_version,
                    *label,
                    source,
                    target,
                    confidence.as_deref(),
                    records,
                    &*sink_guard,
                )?;
            }
            _ => {}
        }
    }
    drop(sink_guard);
    Ok(synthesized_edges)
}

fn validate_user_context_node_base(
    id: &str,
    kind: NodeKind,
    schema_version: u32,
    domain: Option<&str>,
    valid_time: Option<&str>,
    valid_time_source: Option<&str>,
) -> WriteResult<()> {
    if !id.starts_with("user_context:v1:") {
        return Err(ApiError::bad_request(format!(
            "user-context node '{id}' must use a user_context:v1: ID"
        )));
    }
    match domain {
        Some("user_context") => {}
        Some(domain) => {
            return Err(ApiError::bad_request(format!(
                "user-context node '{id}' must carry domain 'user_context', got '{domain}'"
            )));
        }
        None => return Err(ApiError::missing_field("domain")),
    }
    if schema_version != USER_CONTEXT_SCHEMA_VERSION {
        return Err(ApiError::bad_request(format!(
            "user-context node '{id}' has schema_version {schema_version} but only version {USER_CONTEXT_SCHEMA_VERSION} is accepted"
        )));
    }
    if !USER_CONTEXT_NODE_KINDS.contains(&kind) {
        return Err(ApiError::bad_request(format!(
            "node kind '{}' is not permitted under the user_context domain",
            kind.as_str()
        )));
    }
    validate_rfc3339_field("valid_time", required_str(valid_time, "valid_time")?)?;
    required_str(valid_time_source, "valid_time_source")?;
    Ok(())
}

fn validate_promote_candidate(
    id: &str,
    confidence: Option<&str>,
    superseded_by: Option<&str>,
    evidence_quality: Option<&str>,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<Vec<GraphRecord>> {
    required_str(
        user_context.proposed_rule_text.as_deref(),
        "PromoteCandidate.proposed_rule_text",
    )?;
    validate_enum(
        "PromoteCandidate.proposed_rule_kind",
        required_str(
            user_context.proposed_rule_kind.as_deref(),
            "PromoteCandidate.proposed_rule_kind",
        )?,
        &[
            "preference",
            "workflow_rule",
            "naming_decision",
            "constraint",
            "revocation",
        ],
    )?;
    validate_numeric_confidence("PromoteCandidate.confidence", confidence)?;
    validate_enum(
        "PromoteCandidate.evidence_quality",
        required_str(evidence_quality, "PromoteCandidate.evidence_quality")?,
        &["verbatim", "summarized", "referenced_only"],
    )?;
    require_scope(user_context.scope.as_ref(), "PromoteCandidate.scope")?;
    let supporting = user_context
        .supporting_evidence
        .as_deref()
        .ok_or_else(|| ApiError::missing_field("PromoteCandidate.supporting_evidence"))?;
    let mut sessions = BTreeSet::new();
    let mut unique_supporting_targets = BTreeSet::new();
    let mut edges = Vec::new();
    for link in supporting {
        validate_supporting_evidence_link(id, link, records, sink, &mut sessions)?;
        let target = link
            .target_record_id
            .as_deref()
            .expect("validated support link should have target");
        if unique_supporting_targets.insert(target) {
            edges.push(user_context_edge(
                EdgeLabel::ProposedBy,
                id,
                target,
                Some(link.confidence.clone()),
                "PromoteCandidate proposed by Observation",
            ));
        }
    }
    if unique_supporting_targets.len() < USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_N {
        return Err(ApiError::new(
            ErrorCode::InsufficientPromotionEvidence,
            format!(
                "PromoteCandidate '{id}' has {} unique supporting observations; at least {} are required",
                unique_supporting_targets.len(),
                USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_N
            ),
        ));
    }
    if sessions.len() < USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_K {
        return Err(ApiError::new(
            ErrorCode::InsufficientPromotionEvidence,
            format!(
                "PromoteCandidate '{id}' has evidence from {} distinct sessions; at least {} are required",
                sessions.len(),
                USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_K
            ),
        ));
    }
    let contradicting = user_context
        .contradicting_evidence
        .as_deref()
        .ok_or_else(|| ApiError::missing_field("PromoteCandidate.contradicting_evidence"))?;
    for link in contradicting {
        let target_id = validate_contradicting_evidence_link(id, link, records, sink)?;
        edges.push(user_context_edge(
            EdgeLabel::Contradicts,
            id,
            &target_id,
            Some(link.confidence.clone()),
            "PromoteCandidate contradicts durable user-context record",
        ));
    }
    if let Some(rejected_id) = superseded_by {
        validate_superseded_rejection(id, rejected_id, records, sink)?;
        eprintln!(
            "{{\"level\":\"WARN\",\"code\":\"promotion_rejection_debounce\",\"candidate_id\":\"{id}\",\"superseded_by\":\"{rejected_id}\"}}"
        );
    }
    Ok(edges)
}

pub(crate) fn validate_promote_candidate_for_cli(
    candidate: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Result<Vec<GraphRecord>> {
    let GraphRecord::Node {
        id,
        kind,
        schema_version,
        domain,
        confidence,
        superseded_by,
        evidence_quality,
        valid_time,
        valid_time_source,
        user_context,
        ..
    } = candidate
    else {
        return Err(anyhow!("Candidate is not a node record"));
    };
    validate_user_context_node_base(
        id,
        *kind,
        *schema_version,
        domain.as_deref(),
        valid_time.as_deref(),
        valid_time_source.as_deref(),
    )
    .map_err(|e| anyhow!("validation failed: {}", e.message))?;

    let edges = validate_promote_candidate(
        id,
        confidence.as_deref(),
        superseded_by.as_deref(),
        evidence_quality.as_deref(),
        user_context,
        records,
        sink,
    )
    .map_err(|e| anyhow!("validation failed: {}", e.message))?;

    Ok(edges)
}

/// Validates a user-context record copied during CLI decision workflow
/// against daemon-level user-context node/edge validation rules.
///
/// # Errors
///
/// Returns an error if validation fails.
pub fn validate_user_context_record_for_cli(
    record: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Result<Vec<GraphRecord>> {
    let mut synthesized_edges = Vec::new();
    match record {
        GraphRecord::Node {
            id,
            kind,
            schema_version,
            domain,
            confidence,
            superseded_by,
            evidence_quality,
            valid_time,
            valid_time_source,
            user_context,
            ..
        } => {
            let is_user_context = id.starts_with("user_context:v1:")
                || domain.as_deref() == Some("user_context")
                || USER_CONTEXT_NODE_KINDS.contains(kind);
            if !is_user_context {
                if !user_context.is_empty() {
                    anyhow::bail!(
                        "non-user-context node '{id}' must not carry user-context fields"
                    );
                }
                return Ok(Vec::new());
            }
            validate_user_context_node_base(
                id,
                *kind,
                *schema_version,
                domain.as_deref(),
                valid_time.as_deref(),
                valid_time_source.as_deref(),
            )
            .map_err(|e| anyhow!("validation failed: {}", e.message))?;

            match kind {
                NodeKind::PromoteCandidate => {
                    let edges = validate_promote_candidate(
                        id,
                        confidence.as_deref(),
                        superseded_by.as_deref(),
                        evidence_quality.as_deref(),
                        user_context,
                        records,
                        sink,
                    )
                    .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                    synthesized_edges.extend(edges);
                }
                NodeKind::PromotionPrompt => {
                    validate_promotion_prompt(id, user_context, records, sink)
                        .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                }
                NodeKind::PromotionDecision => {
                    validate_promotion_decision(id, user_context, records, sink)
                        .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                }
                NodeKind::Preference
                | NodeKind::WorkflowRule
                | NodeKind::NamingDecision
                | NodeKind::Constraint => {
                    validate_durable_user_context(id, *kind, user_context, records, sink)
                        .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                }
                _ => {}
            }
        }
        GraphRecord::Edge {
            id,
            schema_version,
            label,
            source,
            target,
            confidence,
            ..
        } if id.starts_with("user_context:v1:") => {
            validate_user_context_edge(
                id,
                *schema_version,
                *label,
                source,
                target,
                confidence.as_deref(),
                records,
                sink,
            )
            .map_err(|e| anyhow!("validation failed: {}", e.message))?;
        }
        _ => {}
    }
    Ok(synthesized_edges)
}

/// Validates an agent-memory record copied during CLI decision workflow
/// against daemon-level agent memory node/edge validation rules.
///
/// # Errors
///
/// Returns an error if validation fails.
#[allow(clippy::too_many_lines)]
pub fn validate_agent_memory_record_for_cli(
    record: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Result<()> {
    let GraphRecord::Node {
        id,
        kind,
        schema_version,
        evidence_links,
        name,
        confidence,
        text,
        agent_id,
        agent_kind,
        session_id,
        observed_at,
        ingested_at,
        ..
    } = record
    else {
        return Ok(());
    };

    if id.starts_with("agent_memory:v1:") {
        if !AGENT_MEMORY_NODE_KINDS.contains(kind) {
            anyhow::bail!(
                "node kind '{}' is not permitted under the agent_memory:v1: namespace; use codegraph: IDs for code-graph nodes",
                kind.as_str()
            );
        }
        if *schema_version != AGENT_MEMORY_SCHEMA_VERSION {
            anyhow::bail!(
                "agent-memory node '{id}' has schema_version {schema_version} but only version {AGENT_MEMORY_SCHEMA_VERSION} is accepted"
            );
        }
        // A Retraction carries its own required-field set and is exempt from the
        // generic provenance block below (issue #331); validate it against the
        // shared contract — identical to the daemon HTTP write path — and skip
        // the generic checks (it never carries evidence links).
        if *kind == NodeKind::Retraction {
            // Tombstones are stored once: no history rebuild needed.
            let persisted = sink
                .read_all_records_physical()
                .map_err(|error| anyhow!(error.to_string()))?;
            validate_retraction_node(record, records, &persisted)
                .map_err(|message| anyhow!(message))?;
            return Ok(());
        }
        let links = evidence_links.as_deref().unwrap_or(&[]);
        if *kind == NodeKind::Observation && links.is_empty() {
            anyhow::bail!("evidence_links (Observation requires at least one evidence link)");
        }
        // One store read for every link of the record, not one per link.
        let store = StoreRecordsOnce::new(sink, None).citing(std::slice::from_ref(record));
        for link in links {
            if link.confidence.is_empty() {
                anyhow::bail!("evidence_links[].confidence (required)");
            }
            let conf_val: f64 = link.confidence.parse().map_err(|_| {
                anyhow::anyhow!(
                    "evidence_links[].confidence '{}' must be a numeric float string",
                    link.confidence
                )
            })?;
            if !(0.0..=1.0).contains(&conf_val) {
                anyhow::bail!(
                    "evidence_links[].confidence '{}' must be in the range [0.0, 1.0]",
                    link.confidence
                );
            }
            let edge_label = EdgeLabel::from_relation(&link.relation).ok_or_else(|| {
                anyhow::anyhow!("unknown evidence link relation '{}'", link.relation)
            })?;
            if !edge_label.is_evidence_link_label() {
                anyhow::bail!(
                    "evidence link relation '{}' is a codegraph-internal label and may not be used in evidence links",
                    link.relation
                );
            }
            match edge_label {
                EdgeLabel::Observes
                | EdgeLabel::MentionsSymbol
                | EdgeLabel::TouchedFile
                | EdgeLabel::ExplainsChange
                    if link.target_domain != "codegraph" =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'codegraph'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::FailedOn
                    if !matches!(link.target_domain.as_str(), "codegraph" | "agent_memory") =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'codegraph' or legacy 'agent_memory'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ValidatedBy | EdgeLabel::HasEvidence
                    if !matches!(link.target_domain.as_str(), "agent_memory" | "verification") =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'agent_memory' or 'verification'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::Supersedes if link.target_domain != "agent_memory" => {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'agent_memory'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ReferencesTask if link.target_domain != "project" => {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'project'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ClosesAcceptanceCriterion
                | EdgeLabel::OwnedByTask
                | EdgeLabel::ExternalHandle
                | EdgeLabel::TouchesFile
                | EdgeLabel::MergedAs
                | EdgeLabel::ReviewsCommit
                | EdgeLabel::ReviewedBy
                | EdgeLabel::RequestedReviewFrom
                | EdgeLabel::TransitionsReview => {
                    anyhow::bail!(
                        "evidence link relation '{}' is project-only and must be written as a project edge",
                        edge_label.as_str()
                    );
                }
                EdgeLabel::ProducedPatch if link.target_domain != "artifact" => {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'artifact'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ProducedEvidence
                    if !PRODUCED_EVIDENCE_TARGET_DOMAINS.contains(&link.target_domain.as_str()) =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'verification' or 'agent_memory'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                _ => {}
            }
            let (target_id, _) =
                resolve_evidence_target(link, sink, records, &store).map_err(|e| {
                    anyhow::anyhow!("evidence link target resolution failed: {}", e.message)
                })?;
            let target_kind = lookup_node_kind(&target_id, records, sink).map_err(|e| {
                anyhow::anyhow!("evidence link target lookup failed: {}", e.message)
            })?;
            validate_evidence_endpoint_constraints(
                Some(*kind),
                edge_label,
                target_kind,
                &target_id,
            )
            .map_err(|e| {
                anyhow::anyhow!("evidence link endpoint constraints failed: {}", e.message)
            })?;
        }
        let session_fields_required = *kind != NodeKind::Agent;
        let required: &[(&str, bool)] = &[
            ("agent_id", agent_id.as_ref().is_some_and(|s| !s.is_empty())),
            (
                "agent_kind",
                agent_kind.as_ref().is_some_and(|s| !s.is_empty()),
            ),
            (
                "session_id",
                !session_fields_required || session_id.as_ref().is_some_and(|s| !s.is_empty()),
            ),
            (
                "observed_at",
                !session_fields_required || observed_at.as_ref().is_some_and(|s| !s.is_empty()),
            ),
            (
                "ingested_at",
                !session_fields_required || ingested_at.as_ref().is_some_and(|s| !s.is_empty()),
            ),
        ];
        for (field, present) in required {
            if !*present {
                anyhow::bail!(
                    "{} (required for agent-memory {} nodes)",
                    field,
                    kind.as_str()
                );
            }
        }
        if let Some(ak) = agent_kind.as_deref().filter(|s| !s.is_empty())
            && !VALID_AGENT_KINDS.contains(&ak)
        {
            anyhow::bail!(
                "agent_kind '{ak}' is not a recognized value; expected one of: {}",
                VALID_AGENT_KINDS.join(", ")
            );
        }
        for (ts_field, ts_val) in [
            ("observed_at", observed_at.as_deref()),
            ("ingested_at", ingested_at.as_deref()),
        ] {
            if let Some(ts) = ts_val.filter(|s| !s.is_empty())
                && DateTime::parse_from_rfc3339(ts).is_err()
            {
                anyhow::bail!("{ts_field} '{ts}' is not a valid RFC 3339 timestamp");
            }
        }
        if *kind == NodeKind::Observation && confidence.as_deref().is_none_or(str::is_empty) {
            anyhow::bail!("confidence (required for Observation nodes)");
        }
        if matches!(kind, NodeKind::ToolCall | NodeKind::FileEdit)
            && confidence.as_ref().is_some_and(|s| !s.is_empty())
        {
            anyhow::bail!("{} nodes must not carry confidence", kind.as_str());
        }
        if let Some(conf_str) = confidence.as_deref().filter(|s| !s.is_empty()) {
            let conf_val: f64 = conf_str.parse().map_err(|_| {
                anyhow::anyhow!("confidence '{conf_str}' must be a numeric float string")
            })?;
            if !(0.0..=1.0).contains(&conf_val) {
                anyhow::bail!("confidence '{conf_str}' must be in the range [0.0, 1.0]");
            }
        }
        if *kind == NodeKind::Observation && text.as_deref().is_none_or(str::is_empty) {
            anyhow::bail!("text (required for Observation nodes)");
        }
        if matches!(kind, NodeKind::Agent | NodeKind::AgentSession)
            && name.as_ref().is_none_or(String::is_empty)
        {
            anyhow::bail!("name (required for {} nodes)", kind.as_str());
        }
        validate_agent_action_record(record, records, sink)
            .map_err(|e| anyhow!("validation failed: {}", e.message))?;
    }
    Ok(())
}

fn require_scope(scope: Option<&UserContextScope>, field: &'static str) -> WriteResult<()> {
    let scope = scope.ok_or_else(|| ApiError::missing_field(field))?;
    if let Some(lifecycle_phase) = scope.lifecycle_phase.as_deref() {
        validate_enum(
            "scope.lifecycle_phase",
            lifecycle_phase,
            USER_CONTEXT_LIFECYCLE_PHASES,
        )?;
    }
    Ok(())
}

fn validate_supporting_evidence_link(
    candidate_id: &str,
    link: &EvidenceLink,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
    sessions: &mut BTreeSet<String>,
) -> WriteResult<()> {
    if link.target_domain != "agent_memory" || link.relation != EdgeLabel::ProposedBy.as_str() {
        return Err(ApiError::bad_request(format!(
            "PromoteCandidate '{candidate_id}' supporting_evidence must use target_domain 'agent_memory' and relation PROPOSED_BY"
        )));
    }
    validate_numeric_confidence(
        "PromoteCandidate.supporting_evidence[].confidence",
        Some(&link.confidence),
    )?;
    let target_id = link.target_record_id.as_deref().ok_or_else(|| {
        ApiError::missing_field("PromoteCandidate.supporting_evidence[].target_record_id")
    })?;
    let record = lookup_record(target_id, records, sink)?.ok_or_else(|| {
        ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("supporting evidence target '{target_id}' not found"),
        )
    })?;
    let GraphRecord::Node {
        kind: NodeKind::Observation | NodeKind::AgentTurn | NodeKind::Decision,
        session_id,
        ..
    } = record
    else {
        return Err(ApiError::bad_request(format!(
            "supporting evidence target '{target_id}' must be an Observation, AgentTurn, or Decision"
        )));
    };
    sessions
        .insert(required_str(session_id.as_deref(), "supporting_evidence.session_id")?.to_owned());
    Ok(())
}

fn validate_contradicting_evidence_link(
    candidate_id: &str,
    link: &EvidenceLink,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<String> {
    if link.target_domain != "user_context" || link.relation != EdgeLabel::Contradicts.as_str() {
        return Err(ApiError::bad_request(format!(
            "PromoteCandidate.contradicting_evidence for '{candidate_id}' must use \
             target_domain 'user_context' and relation CONTRADICTS"
        )));
    }
    validate_numeric_confidence(
        "PromoteCandidate.contradicting_evidence[].confidence",
        Some(&link.confidence),
    )?;
    let target_id = link.target_record_id.as_deref().ok_or_else(|| {
        ApiError::missing_field("PromoteCandidate.contradicting_evidence[].target_record_id")
    })?;
    match lookup_node_kind(target_id, records, sink)? {
        Some(kind) if USER_CONTEXT_CONTRADICTS_TARGET_KINDS.contains(&kind) => {
            Ok(target_id.to_owned())
        }
        Some(kind) => Err(ApiError::bad_request(format!(
            "PromoteCandidate.contradicting_evidence target '{target_id}' must be a Preference, \
             WorkflowRule, NamingDecision, or Constraint, got {}",
            kind.as_str()
        ))),
        None => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("evidence target '{target_id}' not found"),
        )),
    }
}

fn validate_promotion_prompt(
    id: &str,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let candidate_id = required_str(
        user_context.candidate_id.as_deref(),
        "PromotionPrompt.candidate_id",
    )?;
    require_kind(candidate_id, NodeKind::PromoteCandidate, records, sink)?;
    validate_enum(
        "PromotionPrompt.prompt_surface",
        required_str(
            user_context.prompt_surface.as_deref(),
            "PromotionPrompt.prompt_surface",
        )?,
        &["cli", "mcp", "web", "other"],
    )?;
    required_str(
        user_context.prompt_text.as_deref(),
        "PromotionPrompt.prompt_text",
    )?;
    validate_rfc3339_field(
        "PromotionPrompt.prompted_at",
        required_str(
            user_context.prompted_at.as_deref(),
            "PromotionPrompt.prompted_at",
        )?,
    )?;
    required_str(
        user_context.prompted_to.as_deref(),
        "PromotionPrompt.prompted_to",
    )?;
    if let Some(expires_at) = user_context.expires_at.as_deref() {
        validate_rfc3339_field("PromotionPrompt.expires_at", expires_at)?;
    }
    if id == candidate_id {
        return Err(ApiError::bad_request(
            "PromotionPrompt.candidate_id must not point to itself",
        ));
    }
    Ok(())
}

fn validate_promotion_decision(
    id: &str,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let candidate_id = required_str(
        user_context.candidate_id.as_deref(),
        "PromotionDecision.candidate_id",
    )?;
    require_kind(candidate_id, NodeKind::PromoteCandidate, records, sink)?;
    let prompt_id = required_str(
        user_context.prompt_id.as_deref(),
        "PromotionDecision.prompt_id",
    )?;
    require_prompt_for_candidate(prompt_id, candidate_id, records, sink)?;
    let outcome = required_str(user_context.outcome.as_deref(), "PromotionDecision.outcome")?;
    validate_enum(
        "PromotionDecision.outcome",
        outcome,
        &[
            "approved",
            "rejected",
            "deferred",
            "expired",
            "edited_then_approved",
        ],
    )?;
    if outcome == "edited_then_approved"
        && promotion_decision_uses_revocation_candidate(user_context, records, sink)?
    {
        return Err(ApiError::bad_request(
            "PromotionDecision.outcome edited_then_approved is not valid for revocation \
             candidates; use approved",
        ));
    }
    validate_rfc3339_field(
        "PromotionDecision.decided_at",
        required_str(
            user_context.decided_at.as_deref(),
            "PromotionDecision.decided_at",
        )?,
    )?;
    required_str(
        user_context.decided_by.as_deref(),
        "PromotionDecision.decided_by",
    )?;
    let materialized_record_id = match outcome {
        "approved" => Some(required_str(
            user_context.materialized_record_id.as_deref(),
            "PromotionDecision.materialized_record_id",
        )?),
        "edited_then_approved" => {
            let materialized_record_id = required_str(
                user_context.materialized_record_id.as_deref(),
                "PromotionDecision.materialized_record_id",
            )?;
            required_str(
                user_context.edited_rule_text.as_deref(),
                "PromotionDecision.edited_rule_text",
            )?;
            Some(materialized_record_id)
        }
        _ if user_context.materialized_record_id.is_some() => {
            return Err(ApiError::bad_request(format!(
                "PromotionDecision.materialized_record_id must be null when outcome is {outcome}"
            )));
        }
        _ => None,
    };
    if let Some(materialized_record_id) = materialized_record_id {
        require_kind_in(
            "PromotionDecision.materialized_record_id",
            materialized_record_id,
            USER_CONTEXT_DURABLE_NODE_KINDS,
            records,
            sink,
        )?;
    }
    if id == candidate_id || id == prompt_id {
        return Err(ApiError::bad_request(
            "PromotionDecision references must not point to itself",
        ));
    }
    Ok(())
}

fn require_prompt_for_candidate(
    prompt_id: &str,
    candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let prompt = lookup_record(prompt_id, records, sink)?.ok_or_else(|| {
        ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("record '{prompt_id}' not found"),
        )
    })?;
    match prompt {
        GraphRecord::Node {
            kind: NodeKind::PromotionPrompt,
            user_context,
            ..
        } => {
            let prompt_candidate_id = required_str(
                user_context.candidate_id.as_deref(),
                "PromotionPrompt.candidate_id",
            )?;
            if prompt_candidate_id != candidate_id {
                return Err(ApiError::bad_request(format!(
                    "PromotionDecision.prompt_id '{prompt_id}' was issued for candidate \
                     '{prompt_candidate_id}', not decided candidate '{candidate_id}'"
                )));
            }
            Ok(())
        }
        GraphRecord::Node { kind, .. } => Err(ApiError::bad_request(format!(
            "record '{prompt_id}' must be {}, got {}",
            NodeKind::PromotionPrompt.as_str(),
            kind.as_str()
        ))),
        _ => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("record '{prompt_id}' not found"),
        )),
    }
}

fn validate_durable_user_context(
    id: &str,
    kind: NodeKind,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let approval_id = user_context
        .approval_decision_id
        .as_deref()
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::UnapprovedDurableUserContext,
                format!("{kind:?} '{id}' lacks approval_decision_id"),
            )
        })?;
    let decision = lookup_record(approval_id, records, sink)?.ok_or_else(|| {
        ApiError::new(
            ErrorCode::UnapprovedDurableUserContext,
            format!(
                "approval decision '{approval_id}' not found for durable user-context record '{id}'"
            ),
        )
    })?;
    let GraphRecord::Node {
        kind: NodeKind::PromotionDecision,
        user_context: decision_fields,
        ..
    } = decision
    else {
        return Err(ApiError::new(
            ErrorCode::UnapprovedDurableUserContext,
            format!("approval_decision_id '{approval_id}' does not reference a PromotionDecision"),
        ));
    };
    if !matches!(
        decision_fields.outcome.as_deref(),
        Some("approved" | "edited_then_approved")
    ) || decision_fields.materialized_record_id.as_deref() != Some(id)
    {
        return Err(ApiError::new(
            ErrorCode::UnapprovedDurableUserContext,
            format!("PromotionDecision '{approval_id}' does not approve durable record '{id}'"),
        ));
    }
    require_scope(user_context.scope.as_ref(), "durable.scope")?;
    match kind {
        NodeKind::Preference | NodeKind::WorkflowRule => {
            require_durable_rule_kind(kind, user_context)?;
            required_str(user_context.rule_text.as_deref(), "durable.rule_text")?;
            if kind == NodeKind::WorkflowRule {
                require_workflow_rule_fields(user_context)?;
            }
        }
        NodeKind::NamingDecision => {
            validate_enum(
                "NamingDecision.entity_kind",
                required_str(
                    user_context.entity_kind.as_deref(),
                    "NamingDecision.entity_kind",
                )?,
                USER_CONTEXT_NAMING_ENTITY_KINDS,
            )?;
            required_str(
                user_context.canonical_name.as_deref(),
                "NamingDecision.canonical_name",
            )?;
            user_context
                .alternatives_rejected
                .as_ref()
                .ok_or_else(|| ApiError::missing_field("NamingDecision.alternatives_rejected"))?;
        }
        NodeKind::Constraint => {
            required_str(
                user_context.constraint_text.as_deref(),
                "Constraint.constraint_text",
            )?;
            validate_enum(
                "Constraint.enforcement_level",
                required_str(
                    user_context.enforcement_level.as_deref(),
                    "Constraint.enforcement_level",
                )?,
                &["advisory", "blocking"],
            )?;
        }
        _ => {}
    }
    validate_durable_approval_body(
        id,
        kind,
        user_context,
        approval_id,
        &decision_fields,
        records,
        sink,
    )?;
    validate_durable_active_from(user_context, approval_id, &decision_fields)?;
    if let Some(active_to) = user_context.active_to.as_deref() {
        validate_rfc3339_field("durable.active_to", active_to)?;
    }
    Ok(())
}

fn validate_durable_approval_body(
    id: &str,
    kind: NodeKind,
    user_context: &UserContextFields,
    approval_id: &str,
    decision_fields: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let outcome = decision_fields.outcome.as_deref();
    let approval_candidate = if matches!(outcome, Some("approved" | "edited_then_approved")) {
        let candidate_id = required_str(
            decision_fields.candidate_id.as_deref(),
            "PromotionDecision.candidate_id",
        )?;
        let candidate = lookup_record(candidate_id, records, sink)?.ok_or_else(|| {
            ApiError::new(
                ErrorCode::UnresolvedEvidenceTarget,
                format!("approval candidate '{candidate_id}' not found"),
            )
        })?;
        let GraphRecord::Node {
            kind: NodeKind::PromoteCandidate,
            user_context: candidate_fields,
            ..
        } = &candidate
        else {
            return Err(ApiError::bad_request(format!(
                "PromotionDecision.candidate_id '{candidate_id}' does not reference a \
                 PromoteCandidate"
            )));
        };
        if candidate_fields.proposed_rule_kind.as_deref() == Some("revocation") {
            let active_to = required_str(user_context.active_to.as_deref(), "durable.active_to")?;
            validate_rfc3339_field("durable.active_to", active_to)?;
            return Ok(());
        }
        require_candidate_rule_kind_matches_durable(kind, candidate_fields)?;
        Some(candidate)
    } else {
        None
    };

    let (expected_field, expected_body) = match outcome {
        Some("approved") => {
            let GraphRecord::Node {
                kind: NodeKind::PromoteCandidate,
                user_context: candidate_fields,
                ..
            } = approval_candidate
                .as_ref()
                .expect("approved outcome should load candidate above")
            else {
                unreachable!("approved outcome candidate kind was checked above");
            };
            (
                "PromoteCandidate.proposed_rule_text",
                required_str(
                    candidate_fields.proposed_rule_text.as_deref(),
                    "PromoteCandidate.proposed_rule_text",
                )?
                .to_owned(),
            )
        }
        Some("edited_then_approved") => (
            "PromotionDecision.edited_rule_text",
            required_str(
                decision_fields.edited_rule_text.as_deref(),
                "PromotionDecision.edited_rule_text",
            )?
            .to_owned(),
        ),
        _ => return Ok(()),
    };
    let (field, durable_body) = match kind {
        NodeKind::Preference | NodeKind::WorkflowRule => (
            "durable.rule_text",
            required_str(user_context.rule_text.as_deref(), "durable.rule_text")?,
        ),
        NodeKind::NamingDecision => (
            "NamingDecision.canonical_name",
            required_str(
                user_context.canonical_name.as_deref(),
                "NamingDecision.canonical_name",
            )?,
        ),
        NodeKind::Constraint => (
            "Constraint.constraint_text",
            required_str(
                user_context.constraint_text.as_deref(),
                "Constraint.constraint_text",
            )?,
        ),
        _ => return Ok(()),
    };

    if durable_body != expected_body.as_str() {
        return Err(ApiError::bad_request(format!(
            "{field} for durable record '{id}' must match {expected_field} from approval \
             decision '{approval_id}'"
        )));
    }

    Ok(())
}

fn validate_durable_active_from(
    user_context: &UserContextFields,
    approval_id: &str,
    decision_fields: &UserContextFields,
) -> WriteResult<()> {
    let active_from = required_str(user_context.active_from.as_deref(), "durable.active_from")?;
    let active_from = parse_rfc3339_field("durable.active_from", active_from)?;
    let decided_at = required_str(
        decision_fields.decided_at.as_deref(),
        "PromotionDecision.decided_at",
    )?;
    let decided_at = parse_rfc3339_field("PromotionDecision.decided_at", decided_at)?;
    if active_from != decided_at {
        return Err(ApiError::bad_request(format!(
            "durable.active_from must equal PromotionDecision.decided_at from approval decision \
             '{approval_id}'"
        )));
    }
    Ok(())
}

fn require_workflow_rule_fields(user_context: &UserContextFields) -> WriteResult<()> {
    let triggers = user_context
        .triggers
        .as_ref()
        .filter(|triggers| !triggers.is_empty())
        .ok_or_else(|| ApiError::missing_field("WorkflowRule.triggers"))?;
    if triggers.iter().any(String::is_empty) {
        return Err(ApiError::bad_request(
            "WorkflowRule.triggers entries must not be empty",
        ));
    }
    for trigger in triggers {
        validate_enum(
            "WorkflowRule.triggers",
            trigger,
            USER_CONTEXT_WORKFLOW_TRIGGERS,
        )?;
    }
    required_str(
        user_context.action_summary.as_deref(),
        "WorkflowRule.action_summary",
    )?;
    Ok(())
}

fn require_durable_rule_kind(kind: NodeKind, user_context: &UserContextFields) -> WriteResult<()> {
    let Some(expected) = proposed_rule_kind_for_durable(kind) else {
        return Ok(());
    };
    let actual = required_str(
        user_context.proposed_rule_kind.as_deref(),
        "durable.proposed_rule_kind",
    )?;
    if actual != expected {
        return Err(ApiError::bad_request(format!(
            "durable.proposed_rule_kind must be '{expected}' for {}, got '{actual}'",
            kind.as_str()
        )));
    }
    Ok(())
}

fn require_candidate_rule_kind_matches_durable(
    durable_kind: NodeKind,
    candidate_fields: &UserContextFields,
) -> WriteResult<()> {
    let Some(expected) = proposed_rule_kind_for_durable(durable_kind) else {
        return Ok(());
    };
    let actual = required_str(
        candidate_fields.proposed_rule_kind.as_deref(),
        "PromoteCandidate.proposed_rule_kind",
    )?;
    if actual != expected {
        return Err(ApiError::bad_request(format!(
            "PromoteCandidate.proposed_rule_kind must be '{expected}' when materializing {}, got '{actual}'",
            durable_kind.as_str()
        )));
    }
    Ok(())
}

const fn proposed_rule_kind_for_durable(kind: NodeKind) -> Option<&'static str> {
    match kind {
        NodeKind::Preference => Some("preference"),
        NodeKind::WorkflowRule => Some("workflow_rule"),
        NodeKind::NamingDecision => Some("naming_decision"),
        NodeKind::Constraint => Some("constraint"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_user_context_edge(
    edge_id: &str,
    schema_version: u32,
    label: EdgeLabel,
    source: &str,
    target: &str,
    confidence: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    if schema_version != USER_CONTEXT_SCHEMA_VERSION {
        return Err(ApiError::bad_request(format!(
            "user-context edge '{edge_id}' has schema_version {schema_version} but only version {USER_CONTEXT_SCHEMA_VERSION} is accepted"
        )));
    }
    if !USER_CONTEXT_EDGE_LABELS.contains(&label) {
        return Err(ApiError::bad_request(format!(
            "user-context edge '{edge_id}' uses unsupported label '{}'",
            label.as_str()
        )));
    }
    if matches!(label, EdgeLabel::ProposedBy | EdgeLabel::Contradicts) {
        validate_numeric_confidence("user-context edge confidence", confidence)?;
    }
    let source_kind = lookup_node_kind(source, records, sink)?;
    let target_kind = lookup_node_kind(target, records, sink)?;
    match label {
        EdgeLabel::ProposedBy => require_edge_kinds(
            edge_id,
            label,
            source_kind,
            target_kind,
            &[NodeKind::PromoteCandidate],
            USER_CONTEXT_PROPOSED_BY_TARGET_KINDS,
        ),
        EdgeLabel::PromptedFor => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                &[NodeKind::PromotionPrompt],
                &[NodeKind::PromoteCandidate],
            )?;
            validate_prompted_for_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::DecidedOn => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                &[NodeKind::PromotionDecision],
                &[NodeKind::PromoteCandidate],
            )?;
            validate_decided_on_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::MaterializedAs => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                &[NodeKind::PromotionDecision],
                USER_CONTEXT_DURABLE_NODE_KINDS,
            )?;
            validate_materialized_as_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::RevokedBy => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                USER_CONTEXT_DURABLE_NODE_KINDS,
                &[NodeKind::PromotionDecision],
            )?;
            validate_revoked_by_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::Contradicts => require_edge_kinds(
            edge_id,
            label,
            source_kind,
            target_kind,
            &[NodeKind::PromoteCandidate],
            USER_CONTEXT_CONTRADICTS_TARGET_KINDS,
        ),
        EdgeLabel::ScopedToRepo => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                USER_CONTEXT_DURABLE_NODE_KINDS,
                &[NodeKind::Repository],
            )?;
            validate_scoped_to_repo_edge_payload(edge_id, source, target, records, sink)
        }
        _ => Ok(()),
    }
}

fn validate_prompted_for_edge_payload(
    edge_id: &str,
    source_prompt_id: &str,
    target_candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let prompt_fields = lookup_user_context_fields_for_kind(
        source_prompt_id,
        NodeKind::PromotionPrompt,
        records,
        sink,
        "PROMPTED_FOR source",
    )?;
    let candidate_id = required_str(
        prompt_fields.candidate_id.as_deref(),
        "PromotionPrompt.candidate_id",
    )?;
    if candidate_id != target_candidate_id {
        return Err(ApiError::bad_request(format!(
            "PROMPTED_FOR edge '{edge_id}' target '{target_candidate_id}' must equal \
             PromotionPrompt.candidate_id '{candidate_id}'"
        )));
    }
    Ok(())
}

fn validate_decided_on_edge_payload(
    edge_id: &str,
    source_decision_id: &str,
    target_candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let decision_fields = lookup_user_context_fields_for_kind(
        source_decision_id,
        NodeKind::PromotionDecision,
        records,
        sink,
        "DECIDED_ON source",
    )?;
    let candidate_id = required_str(
        decision_fields.candidate_id.as_deref(),
        "PromotionDecision.candidate_id",
    )?;
    if candidate_id != target_candidate_id {
        return Err(ApiError::bad_request(format!(
            "DECIDED_ON edge '{edge_id}' target '{target_candidate_id}' must equal \
             PromotionDecision.candidate_id '{candidate_id}'"
        )));
    }
    Ok(())
}

fn validate_materialized_as_edge_payload(
    edge_id: &str,
    source_decision_id: &str,
    target_durable_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let decision_fields = lookup_user_context_fields_for_kind(
        source_decision_id,
        NodeKind::PromotionDecision,
        records,
        sink,
        "MATERIALIZED_AS source",
    )?;
    require_approved_decision_outcome(edge_id, EdgeLabel::MaterializedAs, &decision_fields)?;
    require_decision_materialized_target(
        edge_id,
        EdgeLabel::MaterializedAs,
        &decision_fields,
        target_durable_id,
    )?;
    if promotion_decision_uses_revocation_candidate(&decision_fields, records, sink)? {
        return Err(ApiError::bad_request(format!(
            "MATERIALIZED_AS edge '{edge_id}' cannot represent a revocation decision; use \
             REVOKED_BY from the durable record to the decision"
        )));
    }
    Ok(())
}

fn validate_revoked_by_edge_payload(
    edge_id: &str,
    source_durable_id: &str,
    target_decision_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let decision_fields = lookup_user_context_fields_for_kind(
        target_decision_id,
        NodeKind::PromotionDecision,
        records,
        sink,
        "REVOKED_BY target",
    )?;
    require_approved_decision_outcome(edge_id, EdgeLabel::RevokedBy, &decision_fields)?;
    require_decision_materialized_target(
        edge_id,
        EdgeLabel::RevokedBy,
        &decision_fields,
        source_durable_id,
    )?;
    if !promotion_decision_uses_revocation_candidate(&decision_fields, records, sink)? {
        return Err(ApiError::bad_request(format!(
            "REVOKED_BY edge '{edge_id}' requires PromotionDecision.candidate_id to reference a \
             revocation PromoteCandidate"
        )));
    }

    let (_, durable_fields) =
        lookup_user_context_node_fields(source_durable_id, records, sink, "REVOKED_BY source")?;
    let active_to = required_str(durable_fields.active_to.as_deref(), "durable.active_to")?;
    validate_rfc3339_field("durable.active_to", active_to)
}

fn validate_scoped_to_repo_edge_payload(
    edge_id: &str,
    source_durable_id: &str,
    target_repo_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let (_, durable_fields) =
        lookup_user_context_node_fields(source_durable_id, records, sink, "SCOPED_TO_REPO source")?;
    let scope = durable_fields
        .scope
        .as_ref()
        .ok_or_else(|| ApiError::missing_field("durable.scope"))?;
    let scoped_repo = required_str(scope.repo.as_deref(), "durable.scope.repo")?;
    if scoped_repo != target_repo_id {
        return Err(ApiError::bad_request(format!(
            "SCOPED_TO_REPO edge '{edge_id}' target '{target_repo_id}' must equal \
             durable scope.repo '{scoped_repo}'"
        )));
    }
    Ok(())
}

fn require_approved_decision_outcome(
    edge_id: &str,
    label: EdgeLabel,
    decision_fields: &UserContextFields,
) -> WriteResult<()> {
    if matches!(
        decision_fields.outcome.as_deref(),
        Some("approved" | "edited_then_approved")
    ) {
        return Ok(());
    }
    Err(ApiError::bad_request(format!(
        "{} edge '{edge_id}' requires PromotionDecision.outcome to be approved or \
         edited_then_approved",
        label.as_str()
    )))
}

fn require_decision_materialized_target(
    edge_id: &str,
    label: EdgeLabel,
    decision_fields: &UserContextFields,
    expected_target_id: &str,
) -> WriteResult<()> {
    let materialized_id = required_str(
        decision_fields.materialized_record_id.as_deref(),
        "PromotionDecision.materialized_record_id",
    )?;
    if materialized_id != expected_target_id {
        return Err(ApiError::bad_request(format!(
            "{} edge '{edge_id}' endpoint '{expected_target_id}' must equal \
             PromotionDecision.materialized_record_id '{materialized_id}'",
            label.as_str()
        )));
    }
    Ok(())
}

fn promotion_decision_uses_revocation_candidate(
    decision_fields: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<bool> {
    let candidate_fields = promotion_decision_candidate_fields(decision_fields, records, sink)?;
    let proposed_rule_kind = required_str(
        candidate_fields.proposed_rule_kind.as_deref(),
        "PromoteCandidate.proposed_rule_kind",
    )?;
    Ok(proposed_rule_kind == "revocation")
}

fn promotion_decision_candidate_fields(
    decision_fields: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<UserContextFields> {
    let candidate_id = required_str(
        decision_fields.candidate_id.as_deref(),
        "PromotionDecision.candidate_id",
    )?;
    lookup_user_context_fields_for_kind(
        candidate_id,
        NodeKind::PromoteCandidate,
        records,
        sink,
        "PromotionDecision.candidate_id",
    )
}

fn lookup_user_context_fields_for_kind(
    id: &str,
    expected_kind: NodeKind,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
    context: &str,
) -> WriteResult<UserContextFields> {
    let (actual_kind, fields) = lookup_user_context_node_fields(id, records, sink, context)?;
    if actual_kind != expected_kind {
        return Err(ApiError::bad_request(format!(
            "{context} '{id}' must reference a {}, got {}",
            expected_kind.as_str(),
            actual_kind.as_str()
        )));
    }
    Ok(fields)
}

fn lookup_user_context_node_fields(
    id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
    context: &str,
) -> WriteResult<(NodeKind, UserContextFields)> {
    let record = lookup_record(id, records, sink)?.ok_or_else(|| {
        ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("{context} '{id}' does not resolve to a graph record"),
        )
    })?;
    let GraphRecord::Node {
        kind, user_context, ..
    } = record
    else {
        return Err(ApiError::bad_request(format!(
            "{context} '{id}' must reference a node record"
        )));
    };
    Ok((kind, user_context))
}

fn require_edge_kinds(
    edge_id: &str,
    label: EdgeLabel,
    source_kind: Option<NodeKind>,
    target_kind: Option<NodeKind>,
    allowed_sources: &[NodeKind],
    allowed_targets: &[NodeKind],
) -> WriteResult<()> {
    validate_project_edge_kinds(
        edge_id,
        label,
        source_kind,
        allowed_sources,
        target_kind,
        allowed_targets,
    )
}

fn validate_numeric_confidence(field: &'static str, confidence: Option<&str>) -> WriteResult<()> {
    if confidence
        .and_then(|s| s.parse::<f64>().ok())
        .is_some_and(|value| (0.0..=1.0).contains(&value))
    {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "{field} must be a numeric value in [0.0, 1.0]"
        )))
    }
}

fn validate_enum(field: &'static str, value: &str, allowed: &[&str]) -> WriteResult<()> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "{field} has unsupported value '{value}'"
        )))
    }
}

fn lookup_record(
    id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<Option<GraphRecord>> {
    if let Some(record) = records.iter().rfind(|record| record.id() == id) {
        return Ok(Some(record.clone()));
    }
    sink.read_back(id)
        .map_err(|error| ApiError::internal(error.to_string()))
}

fn require_kind(
    id: &str,
    expected: NodeKind,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    match lookup_node_kind(id, records, sink)? {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(ApiError::bad_request(format!(
            "record '{id}' must be {}, got {}",
            expected.as_str(),
            actual.as_str()
        ))),
        None => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("record '{id}' not found"),
        )),
    }
}

fn require_kind_in(
    field: &'static str,
    id: &str,
    expected: &[NodeKind],
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    match lookup_node_kind(id, records, sink)? {
        Some(actual) if expected.contains(&actual) => Ok(()),
        Some(actual) => {
            let expected_kinds = expected
                .iter()
                .map(|kind| kind.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(ApiError::bad_request(format!(
                "{field} '{id}' must reference one of [{expected_kinds}], got {}",
                actual.as_str()
            )))
        }
        None => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("{field} target '{id}' not found"),
        )),
    }
}

fn validate_superseded_rejection(
    candidate_id: &str,
    rejected_candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    require_kind(
        rejected_candidate_id,
        NodeKind::PromoteCandidate,
        records,
        sink,
    )?;
    let has_rejection = records.iter().any(|record| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::PromotionDecision,
                user_context,
                ..
            } if user_context.candidate_id.as_deref() == Some(rejected_candidate_id)
                && user_context.outcome.as_deref() == Some("rejected")
        )
    }) || sink
        // A promotion decision is stored once: no history rebuild needed.
        .read_all_records_physical()
        .map_err(|error| ApiError::internal(error.to_string()))?
        .iter()
        .any(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::PromotionDecision,
                    user_context,
                    ..
                } if user_context.candidate_id.as_deref() == Some(rejected_candidate_id)
                    && user_context.outcome.as_deref() == Some("rejected")
            )
        });
    if has_rejection {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "PromoteCandidate '{candidate_id}' superseded_by '{rejected_candidate_id}' must reference a rejected candidate"
        )))
    }
}

fn user_context_edge(
    label: EdgeLabel,
    source: &str,
    target: &str,
    confidence: Option<String>,
    summary: &str,
) -> GraphRecord {
    GraphRecord::Edge {
        id: user_context_stable_id(&["edge", label.as_str(), source, target]),
        schema_version: USER_CONTEXT_SCHEMA_VERSION,
        label,
        source: source.to_owned(),
        target: target.to_owned(),
        confidence,
        resolution: None,
        frame_resolution: None,
        frame_index: None,
        basis: None,
        call_site_spans: None,
        is_exhaustive: None,
        import_scope: None,
        temporal: None,
        summary: summary.to_owned(),
        producer: None,
    }
}

fn validate_verification_output_handle(
    field: &'static str,
    handle: &OutputHandle,
) -> WriteResult<()> {
    if handle.hash.is_empty() {
        return Err(ApiError::bad_request(format!(
            "verification-domain {field}.hash must not be empty"
        )));
    }
    let inline_len = handle.inline.as_deref().map_or(0, |s| s.len() as u64);
    if inline_len > handle.bytes {
        return Err(ApiError::bad_request(format!(
            "verification-domain {field}.bytes must be >= inline payload length"
        )));
    }
    if inline_len > INLINE_PAYLOAD_CEILING
        || (handle.inline.is_some() && handle.bytes > INLINE_PAYLOAD_CEILING)
    {
        return Err(ApiError::inline_payload_exceeds_ceiling(format!(
            "verification-domain {field}.inline must be None when bytes exceeds the 16 KiB \
             ceiling; demote to handle-only before writing"
        )));
    }
    Ok(())
}

fn required_str<'a>(value: Option<&'a str>, field: &'static str) -> WriteResult<&'a str> {
    value
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::missing_field(field))
}

const TOOL_KIND_VALUES: &[&str] = &[
    "bash",
    "file_edit",
    "file_read",
    "search",
    "network_request",
    "code_execution",
    "other",
];
const TOOL_STATUS_VALUES: &[&str] = &["succeeded", "failed", "interrupted", "unknown"];
const FILE_EDIT_KIND_VALUES: &[&str] = &["create", "modify", "delete", "rename"];

fn validate_agent_action_record(
    record: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    let GraphRecord::Node {
        id,
        kind,
        domain,
        repo_relative_path,
        edit_kind,
        before_hash,
        after_hash,
        rename_to,
        hunk_count,
        source_artifact_path,
        source_artifact_hash,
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
        status,
        ..
    } = record
    else {
        return Ok(());
    };

    match kind {
        NodeKind::ToolCall => validate_tool_call_record(
            id,
            domain.as_deref(),
            source_artifact_path.as_deref(),
            source_artifact_hash.as_deref(),
            linked_turn_id.as_deref(),
            tool_name.as_deref(),
            tool_kind.as_deref(),
            arguments_summary.as_deref(),
            arguments_handle.as_deref(),
            result_handle.as_deref(),
            produced_evidence_id.as_deref(),
            started_at.as_deref(),
            finished_at.as_deref(),
            status.as_deref(),
            records,
            sink,
        ),
        NodeKind::FileEdit => validate_file_edit_record(
            id,
            domain.as_deref(),
            source_artifact_path.as_deref(),
            source_artifact_hash.as_deref(),
            repo_relative_path.as_deref(),
            edit_kind.as_deref(),
            before_hash.as_deref(),
            after_hash.as_deref(),
            rename_to.as_deref(),
            *hunk_count,
            linked_patch_id.as_deref(),
            linked_turn_id.as_deref(),
            records,
            sink,
        ),
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_tool_call_record(
    id: &str,
    domain: Option<&str>,
    source_artifact_path: Option<&str>,
    source_artifact_hash: Option<&str>,
    linked_turn_id: Option<&str>,
    tool_name: Option<&str>,
    tool_kind: Option<&str>,
    arguments_summary: Option<&str>,
    arguments_handle: Option<&OutputHandle>,
    result_handle: Option<&OutputHandle>,
    produced_evidence_id: Option<&str>,
    started_at: Option<&str>,
    finished_at: Option<&str>,
    status: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    validate_agent_action_domain("ToolCall", domain)?;
    validate_agent_action_source_artifact("ToolCall", source_artifact_path, source_artifact_hash)?;
    required_str(tool_name, "tool_name (required for ToolCall nodes)")?;
    let tool_kind = required_str(tool_kind, "tool_kind (required for ToolCall nodes)")?;
    if !TOOL_KIND_VALUES.contains(&tool_kind) {
        return Err(ApiError::bad_request(format!(
            "ToolCall.tool_kind '{tool_kind}' is not recognized; expected one of: {}",
            TOOL_KIND_VALUES.join(", ")
        )));
    }
    required_str(
        arguments_summary,
        "arguments_summary (required for ToolCall nodes)",
    )?;
    let arguments_handle = arguments_handle
        .ok_or_else(|| ApiError::missing_field("arguments_handle (required for ToolCall nodes)"))?;
    validate_agent_action_output_handle("ToolCall.arguments_handle", arguments_handle)?;
    if let Some(result_handle) = result_handle {
        validate_agent_action_output_handle("ToolCall.result_handle", result_handle)?;
    }
    if let Some(produced_evidence_id) = produced_evidence_id {
        let produced_evidence_id =
            required_str(Some(produced_evidence_id), "produced_evidence_id")?;
        if produced_evidence_target_is_agent_memory(produced_evidence_id) {
            validate_record_kind_ref(
                "ToolCall.produced_evidence_id",
                produced_evidence_id,
                "agent_memory:v1:",
                "CommandRun",
                &[NodeKind::CommandRun],
                records,
                sink,
            )?;
        } else {
            validate_verification_evidence_ref(
                "ToolCall.produced_evidence_id",
                produced_evidence_id,
                records,
                sink,
            )?;
        }
    }
    let linked_turn_id = required_str(
        linked_turn_id,
        "linked_turn_id (required for ToolCall nodes)",
    )?;
    validate_agent_turn_ref("ToolCall.linked_turn_id", linked_turn_id, records, sink)?;
    let started_at = required_str(started_at, "started_at (required for ToolCall nodes)")?;
    if DateTime::parse_from_rfc3339(started_at).is_err() {
        return Err(ApiError::bad_request(format!(
            "ToolCall.started_at '{started_at}' is not a valid RFC 3339 timestamp"
        )));
    }
    let status = required_str(status, "status (required for ToolCall nodes)")?;
    if !TOOL_STATUS_VALUES.contains(&status) {
        return Err(ApiError::bad_request(format!(
            "ToolCall.status '{status}' is not recognized; expected one of: {}",
            TOOL_STATUS_VALUES.join(", ")
        )));
    }
    validate_tool_call_finished_at(status, finished_at)?;
    if id.is_empty() {
        return Err(ApiError::missing_field("id"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_file_edit_record(
    id: &str,
    domain: Option<&str>,
    source_artifact_path: Option<&str>,
    source_artifact_hash: Option<&str>,
    repo_relative_path: Option<&str>,
    edit_kind: Option<&str>,
    before_hash: Option<&str>,
    after_hash: Option<&str>,
    rename_to: Option<&str>,
    hunk_count: Option<u32>,
    linked_patch_id: Option<&str>,
    linked_turn_id: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    validate_agent_action_domain("FileEdit", domain)?;
    validate_agent_action_source_artifact("FileEdit", source_artifact_path, source_artifact_hash)?;
    required_str(
        repo_relative_path,
        "repo_relative_path (required for FileEdit nodes)",
    )?;
    let edit_kind = required_str(edit_kind, "edit_kind (required for FileEdit nodes)")?;
    if !FILE_EDIT_KIND_VALUES.contains(&edit_kind) {
        return Err(ApiError::bad_request(format!(
            "FileEdit.edit_kind '{edit_kind}' is not recognized; expected one of: {}",
            FILE_EDIT_KIND_VALUES.join(", ")
        )));
    }
    if edit_kind != "rename" && rename_to.is_some() {
        return Err(ApiError::bad_request(
            "FileEdit.rename_to is only permitted when edit_kind is rename",
        ));
    }
    match edit_kind {
        "create" => {
            if before_hash.is_some() {
                return Err(ApiError::bad_request(
                    "FileEdit.before_hash must be null or omitted when edit_kind is create",
                ));
            }
            required_str(
                after_hash,
                "after_hash (required for FileEdit create nodes)",
            )?;
        }
        "delete" => {
            required_str(
                before_hash,
                "before_hash (required for FileEdit delete nodes)",
            )?;
            if after_hash.is_some() {
                return Err(ApiError::bad_request(
                    "FileEdit.after_hash must be null or omitted when edit_kind is delete",
                ));
            }
        }
        "modify" => {
            required_str(
                before_hash,
                "before_hash (required for FileEdit modify nodes)",
            )?;
            required_str(
                after_hash,
                "after_hash (required for FileEdit modify nodes)",
            )?;
        }
        "rename" => {
            required_str(
                before_hash,
                "before_hash (required for FileEdit rename nodes)",
            )?;
            required_str(
                after_hash,
                "after_hash (required for FileEdit rename nodes)",
            )?;
            required_str(rename_to, "rename_to (required for FileEdit rename nodes)")?;
        }
        _ => {}
    }
    hunk_count
        .ok_or_else(|| ApiError::missing_field("hunk_count (required for FileEdit nodes)"))?;
    if let Some(linked_patch_id) = linked_patch_id {
        let linked_patch_id = required_str(Some(linked_patch_id), "linked_patch_id")?;
        validate_patch_artifact_ref("FileEdit.linked_patch_id", linked_patch_id, records, sink)?;
    }
    let linked_turn_id = required_str(
        linked_turn_id,
        "linked_turn_id (required for FileEdit nodes)",
    )?;
    validate_agent_turn_ref("FileEdit.linked_turn_id", linked_turn_id, records, sink)?;
    if id.is_empty() {
        return Err(ApiError::missing_field("id"));
    }
    Ok(())
}

fn validate_agent_action_domain(kind: &'static str, domain: Option<&str>) -> WriteResult<()> {
    match domain {
        Some("agent_memory") => Ok(()),
        Some(other) => Err(ApiError::bad_request(format!(
            "{kind}.domain must be 'agent_memory'; got '{other}'"
        ))),
        None => Err(ApiError::missing_field(format!(
            "domain (required for {kind} nodes)"
        ))),
    }
}

fn validate_agent_action_source_artifact(
    _kind: &'static str,
    source_artifact_path: Option<&str>,
    source_artifact_hash: Option<&str>,
) -> WriteResult<()> {
    required_str(
        source_artifact_path,
        "source_artifact_path (required for agent-action nodes)",
    )?;
    required_str(
        source_artifact_hash,
        "source_artifact_hash (required for agent-action nodes)",
    )?;
    Ok(())
}

fn validate_tool_call_finished_at(status: &str, finished_at: Option<&str>) -> WriteResult<()> {
    match status {
        "succeeded" | "failed" => {
            let finished_at = required_str(
                finished_at,
                "finished_at (required for completed ToolCall nodes)",
            )?;
            if DateTime::parse_from_rfc3339(finished_at).is_err() {
                return Err(ApiError::bad_request(format!(
                    "ToolCall.finished_at '{finished_at}' is not a valid RFC 3339 timestamp"
                )));
            }
        }
        "interrupted" => {
            if finished_at.is_some() {
                return Err(ApiError::bad_request(
                    "ToolCall.finished_at must be null or omitted when status is interrupted",
                ));
            }
        }
        _ => {
            if let Some(finished_at) = finished_at {
                let finished_at = required_str(Some(finished_at), "finished_at")?;
                if DateTime::parse_from_rfc3339(finished_at).is_err() {
                    return Err(ApiError::bad_request(format!(
                        "ToolCall.finished_at '{finished_at}' is not a valid RFC 3339 timestamp"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_agent_turn_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    validate_record_kind_ref(
        field,
        value,
        "agent_memory:v1:",
        "AgentTurn",
        &[NodeKind::AgentTurn],
        records,
        sink,
    )
}

fn validate_agent_session_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    validate_record_kind_ref(
        field,
        value,
        "agent_memory:v1:",
        "AgentSession",
        &[NodeKind::AgentSession],
        records,
        sink,
    )
}

/// Target domains a `PRODUCED_EVIDENCE` link may name: `verification` for
/// captured runs, and `agent_memory` for a transcript importer's `CommandRun`
/// (issue #591), which records what an agent's own command did and is never
/// verification evidence.
const PRODUCED_EVIDENCE_TARGET_DOMAINS: &[&str] = &["verification", "agent_memory"];

/// Returns `true` when a `PRODUCED_EVIDENCE` target is an `agent_memory:v1:`
/// record, which must then be a `CommandRun` (issue #591).
fn produced_evidence_target_is_agent_memory(target_id: &str) -> bool {
    target_id.starts_with("agent_memory:v1:")
}

fn validate_verification_evidence_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    validate_record_kind_ref(
        field,
        value,
        "verification:v1:",
        "CommandRun or TestRun",
        &[NodeKind::CommandRun, NodeKind::TestRun],
        records,
        sink,
    )
}

fn validate_patch_artifact_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    validate_record_kind_ref(
        field,
        value,
        "artifact:v1:",
        "PatchArtifact",
        &[NodeKind::PatchArtifact],
        records,
        sink,
    )
}

fn validate_record_kind_ref(
    field: &'static str,
    value: &str,
    expected_prefix: &'static str,
    expected_kind: &'static str,
    allowed_kinds: &[NodeKind],
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<()> {
    if !value.starts_with(expected_prefix) {
        return Err(ApiError::bad_request(format!(
            "{field} must reference a {expected_prefix} {expected_kind}; got '{value}'"
        )));
    }
    match lookup_node_kind(value, records, sink)? {
        Some(kind) if allowed_kinds.contains(&kind) => Ok(()),
        Some(kind) => Err(ApiError::bad_request(format!(
            "{field} must reference a {expected_prefix} {expected_kind}; target '{value}' has kind {}",
            kind.as_str()
        ))),
        None => Err(ApiError::bad_request(format!(
            "{field} must reference an existing {expected_prefix} {expected_kind}; target '{value}' was not found"
        ))),
    }
}

fn validate_agent_action_output_handle(
    field: &'static str,
    handle: &OutputHandle,
) -> WriteResult<()> {
    if handle.hash.is_empty() {
        return Err(ApiError::bad_request(format!(
            "{field}.hash must not be empty"
        )));
    }
    let inline_len = handle.inline.as_deref().map_or(0, |s| s.len() as u64);
    if inline_len > handle.bytes {
        return Err(ApiError::bad_request(format!(
            "{field}.bytes must be >= inline payload length"
        )));
    }
    if inline_len > INLINE_PAYLOAD_CEILING
        || (handle.inline.is_some() && handle.bytes > INLINE_PAYLOAD_CEILING)
    {
        return Err(ApiError::inline_payload_exceeds_ceiling(format!(
            "{field}.inline must be None when bytes exceeds the 16 KiB ceiling; demote to handle-only before writing"
        )));
    }
    Ok(())
}

fn validate_unique_recovery_keys(records: &[GraphRecord]) -> WriteResult<()> {
    if has_duplicate_recovery_keys(records) || has_ambiguous_recovery_keys(records) {
        return Err(ApiError::conflict(
            "ingest payload has duplicate record IDs that are not idempotently recoverable",
        ));
    }
    Ok(())
}

// Returns true when `id` has the expected record-ID prefix for `domain`.
fn record_id_matches_domain(id: &str, domain: &str) -> bool {
    match domain {
        "codegraph" => id.starts_with("codegraph:"),
        "agent_memory" => id.starts_with("agent_memory:v1:"),
        "verification" => id.starts_with("verification:v1:"),
        "artifact" => id.starts_with("artifact:v1:"),
        "project" => id.starts_with("project:v1:"),
        "semantic" => id.starts_with("semantic:v1:"),
        "user_context" => id.starts_with("user_context:v1:"),
        "log" => id.starts_with("log:v"),
        _ => true,
    }
}

// Validates that a resolved target ID is consistent with the declared target_domain.
// For domains with stable prefixes, enforces the expected ID prefix.
// "project" and any other domain have no universal prefix requirement; the
// relation-specific checks in validate_evidence_endpoint_constraints enforce per-label rules.
fn validate_evidence_target_domain(id: &str, target_domain: &str) -> WriteResult<()> {
    match target_domain {
        "codegraph" if !id.starts_with("codegraph:") => {
            return Err(ApiError::bad_request(format!(
                "evidence link declares target_domain 'codegraph' but target '{id}' does not have the expected 'codegraph:' prefix",
            )));
        }
        "agent_memory" if !id.starts_with("agent_memory:v1:") => {
            return Err(ApiError::bad_request(format!(
                "evidence link declares target_domain 'agent_memory' but target '{id}' does not have the expected 'agent_memory:v1:' prefix",
            )));
        }
        "verification" if !id.starts_with("verification:v1:") => {
            return Err(ApiError::bad_request(format!(
                "evidence link declares target_domain 'verification' but target '{id}' does not have the expected 'verification:v1:' prefix",
            )));
        }
        "artifact" if !id.starts_with("artifact:v1:") => {
            return Err(ApiError::bad_request(format!(
                "evidence link declares target_domain 'artifact' but target '{id}' does not have the expected 'artifact:v1:' prefix",
            )));
        }
        "project" if !id.starts_with("project:v1:") => {
            return Err(ApiError::bad_request(format!(
                "evidence link declares target_domain 'project' but target '{id}' does not have the expected 'project:v1:' prefix",
            )));
        }
        "semantic" if !id.starts_with("semantic:v1:") => {
            return Err(ApiError::bad_request(format!(
                "evidence link declares target_domain 'semantic' but target '{id}' does not have the expected 'semantic:v1:' prefix",
            )));
        }
        // Other declared domains: no universal prefix requirement.
        _ => {}
    }
    Ok(())
}

// Resolves an evidence link's target ID.  Returns (canonical_record_id, routing_commit) or an error.
// Accepts either a direct `target_record_id` or a (path, span, commit) triple.
// `batch` is the current ingest payload; targets that have not yet been written but
// appear in the same batch are accepted so one request can atomically create a target
// node and an observation that cites it.
// For triple resolution, routing_commit is link.target_git_commit.
// For direct ID with as_of_commit, validates the commit exists as a temporal observation;
// without it, a multi-observation target routes to its current observation (issue #560).
#[allow(clippy::too_many_lines)]
fn resolve_evidence_target(
    link: &EvidenceLink,
    sink: &dyn StoredLookup,
    batch: &[GraphRecord],
    store: &StoreRecordsOnce<'_>,
) -> WriteResult<(String, Option<String>)> {
    if let Some(id) = &link.target_record_id {
        let sink_record = match sink.read_back(id) {
            Ok(found) => found,
            Err(e) => return Err(ApiError::internal(e.to_string())),
        };
        // Only node records are valid evidence targets — reject edges and tombstones.
        if let Some(ref rec) = sink_record
            && !matches!(rec, GraphRecord::Node { .. })
        {
            return Err(ApiError::bad_request(format!(
                "evidence link target '{id}' is not a node record; only node records may be evidence targets"
            )));
        }
        let in_sink = sink_record.is_some();
        // Also reject batch edges or tombstones that share the ID.
        let in_batch_as_node = batch
            .iter()
            .any(|r| r.id() == id.as_str() && matches!(r, GraphRecord::Node { .. }));
        let in_batch_as_non_node = batch
            .iter()
            .any(|r| r.id() == id.as_str() && !matches!(r, GraphRecord::Node { .. }));
        if in_batch_as_non_node && !in_batch_as_node {
            return Err(ApiError::bad_request(format!(
                "evidence link target '{id}' in the current batch is not a node record"
            )));
        }
        let in_batch = in_batch_as_node;
        if !in_sink && !in_batch {
            return Err(ApiError::new(
                ErrorCode::UnresolvedEvidenceTarget,
                format!("evidence link target '{id}' not found in store or batch"),
            ));
        }
        validate_evidence_target_domain(id, &link.target_domain)?;
        // Every observation of the target, one per commit it is live at. A
        // target that the store never saw at a commit has none, and the
        // store is not read for it.
        let store_records = if sink.has_commit_observation(id) {
            store.at_every_commit(id)?
        } else {
            Vec::new()
        };
        if let Some(commit) = &link.as_of_commit {
            let commit_found = store_records.iter().chain(batch.iter()).any(|record| {
                if let GraphRecord::Node {
                    id: record_id,
                    temporal: Some(t),
                    ..
                } = record
                {
                    record_id == id && &t.git_commit == commit
                } else {
                    false
                }
            });
            if !commit_found {
                // `field` marks this as a pinned-commit miss rather than a
                // dangling target ID: the ingest dangling-citation policy only
                // sees target IDs, so the write applier must refuse this link
                // itself instead of skipping it (issue #560).
                let mut error = ApiError::new(
                    ErrorCode::UnresolvedEvidenceTarget,
                    format!(
                        "evidence link target '{id}' has no temporal observation at commit '{commit}'"
                    ),
                );
                error.field = Some(PINNED_COMMIT_FIELD.to_owned());
                return Err(error);
            }
            return Ok((id.clone(), Some(commit.clone())));
        }
        // No as_of_commit (issue #560): a stable-ID citation of a target with
        // several temporal observations (every symbol that a scan-history store
        // saw in more than one commit) routes to the target's CURRENT
        // observation, the same one `read_back` and `eg query resolve` treat as
        // the current view. A target with zero or one temporal observation
        // needs no routing commit.
        let routing_commit = current_temporal_commit(id, store_records.iter().chain(batch.iter()));
        return Ok((id.clone(), routing_commit));
    }
    // Triple-based resolution: scan store + batch for matching (path, span, commit).
    // target_span is required to avoid ambiguity for files with multiple path-backed nodes.
    let path = link.target_repo_relative_path.as_deref().ok_or_else(|| {
        ApiError::missing_field(
            "evidence_links[].target_record_id or (target_repo_relative_path, target_git_commit, target_span)",
        )
    })?;
    let commit = link
        .target_git_commit
        .as_deref()
        .ok_or_else(|| ApiError::missing_field("evidence_links[].target_git_commit"))?;
    if link.target_span.is_none() {
        return Err(ApiError::missing_field(
            "evidence_links[].target_span (required for triple evidence target lookup to avoid ambiguity)",
        ));
    }
    let store_records = store.get()?.at_every_commit(|record| {
        matches!(record, GraphRecord::Node { repo_relative_path: Some(rp), span, .. }
            if rp == path && *span == link.target_span)
    });
    let found_id = store_records.iter().chain(batch.iter()).find_map(|record| {
        if let GraphRecord::Node {
            id,
            repo_relative_path: Some(rp),
            temporal: Some(t),
            span,
            ..
        } = record
            && rp == path
            && t.git_commit == commit
            && link
                .target_span
                .as_ref()
                .is_none_or(|ts| span.as_ref() == Some(ts))
        {
            Some(id.clone())
        } else {
            None
        }
    });
    match found_id {
        Some(id) => {
            validate_evidence_target_domain(&id, &link.target_domain)?;
            // Reject if an explicit as_of_commit was supplied but differs from the triple commit —
            // the two would route the edge to different temporal observations.
            if let Some(aoc) = &link.as_of_commit
                && Some(aoc.as_str()) != link.target_git_commit.as_deref()
            {
                return Err(ApiError::bad_request(format!(
                    "evidence link triple resolved to commit '{}' but as_of_commit '{aoc}' conflicts; omit as_of_commit or set it to the same value as target_git_commit",
                    link.target_git_commit.as_deref().unwrap_or("")
                )));
            }
            // For triple resolution, route by the target commit so multi-observation
            // temporal targets resolve to the correct historical endpoint.
            Ok((id, link.target_git_commit.clone()))
        }
        None => Err(ApiError::new(
            ErrorCode::UnresolvedEvidenceTarget,
            format!("evidence link target not found by triple (path={path}, commit={commit})"),
        )),
    }
}

/// `ApiError::field` of the refusal for an `as_of_commit` that the cited
/// target has no temporal observation at.
const PINNED_COMMIT_FIELD: &str = "evidence_links[].as_of_commit";

/// The commit of the current temporal observation of `id` among `records`, or
/// `None` when `id` has fewer than two distinct temporal observations (one
/// observation, or a non-temporal node, needs no routing commit).
///
/// "Current" is the observation with the greatest
/// `(valid_time, observed_at, git_commit)` key: the same order the embedded
/// store's read-back index uses to pick a record's latest version, so an
/// evidence link without `as_of_commit` lands on the observation that
/// `read_back` and `eg query resolve` show as the current view. Timestamps are
/// compared as parsed RFC 3339 instants; an unparseable timestamp sorts before
/// every parseable one, and the commit SHA breaks any remaining tie, so the
/// choice is deterministic and independent of record order. A symbol that the
/// newest commit no longer has resolves to its last live observation: deleted
/// code stays citable.
fn current_temporal_commit<'a>(
    id: &str,
    records: impl Iterator<Item = &'a GraphRecord>,
) -> Option<String> {
    let observations: Vec<&crate::ir::TemporalMetadata> = records
        .filter_map(|record| match record {
            GraphRecord::Node {
                id: node_id,
                temporal: Some(t),
                ..
            } if node_id == id => Some(&**t),
            _ => None,
        })
        .collect();
    let commits: BTreeSet<&str> = observations.iter().map(|t| t.git_commit.as_str()).collect();
    if commits.len() < 2 {
        return None;
    }
    crate::adapters::evidence_edges::newest_observation_commit(observations.into_iter())
        .map(str::to_owned)
}

// Validates evidence link invariants and synthesizes the required graph Edge records.
struct ResolvedLink {
    node_id: String,
    // Index of this link within the parent node's evidence_links array.
    // Used to canonicalize triple-resolved links back into the source node.
    link_index: usize,
    target_id: String,
    // Validated edge label stored directly to avoid re-parsing in Phase 2.
    edge_label: EdgeLabel,
    confidence: Option<String>,
    // Commit used to route the synthesized edge to the correct temporal observation.
    // For direct-ID links this is the validated as_of_commit; for triple links it is
    // the target_git_commit from the triple.
    routing_commit: Option<String>,
    // True when the link was resolved from the (path, span, commit) triple rather
    // than a direct target_record_id — so the stored node needs canonicalization.
    was_triple_resolved: bool,
}

// Looks up a node's kind from the current batch, or falls back to the store.
fn lookup_node_kind(
    id: &str,
    batch: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<Option<NodeKind>> {
    // In-batch resolution is delegated to the shared last-write-wins helper so
    // this daemon path and the offline `eg validate` kind gates (issue #391) can
    // never drift; the store `read_back` fallback below is unchanged.
    if let Some(in_batch) = GraphRecord::resolve_node_kind_in_batch(id, batch) {
        return Ok(in_batch);
    }
    match sink.read_back(id) {
        Ok(Some(GraphRecord::Node { kind, .. })) => Ok(Some(kind)),
        Ok(_) => Ok(None),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

// Resolves the `source_kind` field of a node record (e.g. a project Task's
// origin: `github_pr`, `github_issue`, `local_jsonl`). Returns `None` when the
// node cannot be resolved or is not a node record. The current batch shadows the
// persisted store, mirroring `lookup_node_kind`.
fn lookup_node_source_kind(
    id: &str,
    batch: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> WriteResult<Option<String>> {
    // In-batch resolution is delegated to the shared last-write-wins helper so
    // this daemon path and the offline `eg validate` reviewer-identity parity
    // check (issue #369) can never drift; the store `read_back` fallback below
    // is unchanged.
    if let Some(in_batch) = GraphRecord::resolve_source_kind_in_batch(id, batch) {
        return Ok(in_batch.map(str::to_owned));
    }
    match sink.read_back(id) {
        Ok(Some(GraphRecord::Node { source_kind, .. })) => Ok(source_kind.map(Into::into)),
        Ok(_) => Ok(None),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

// The bad-request message for an inline evidence link whose source node kind
// the relation does not allow, or `None` when the kind is allowed. The allowed
// kinds come from `EdgeLabel::evidence_link_source_kinds` (issue #549).
fn evidence_link_source_kind_violation(label: EdgeLabel, source_kind: NodeKind) -> Option<String> {
    let allowed = label.evidence_link_source_kinds()?;
    if allowed.contains(&source_kind) {
        return None;
    }
    let names: Vec<&str> = allowed.iter().map(|kind| kind.as_str()).collect();
    let list = match names.as_slice() {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first, second] => format!("{first} or {second}"),
        [head @ .., last] => format!("{}, or {last}", head.join(", ")),
    };
    let article = if list.starts_with(['A', 'E', 'I', 'O', 'U']) {
        "an"
    } else {
        "a"
    };
    Some(format!(
        "evidence link relation '{}' requires {article} {list} source node, not {}",
        label.as_str(),
        source_kind.as_str()
    ))
}

// Validates source-kind and target-kind constraints per evidence-link relation.
// `source_kind` is None when the source node cannot be resolved (e.g. a directly
// submitted edge whose source is not in the current batch or store); source-side
// constraints are skipped when the kind is unknown.
#[allow(clippy::too_many_lines)]
fn validate_evidence_endpoint_constraints(
    source_kind: Option<NodeKind>,
    label: EdgeLabel,
    target_kind: Option<NodeKind>,
    target_id: &str,
) -> WriteResult<()> {
    // Source-side constraints, read from the one table `eg validate` also
    // reads (issue #549), so the offline gate and this one cannot drift.
    if let Some(sk) = source_kind
        && let Some(message) = evidence_link_source_kind_violation(label, sk)
    {
        return Err(ApiError::bad_request(message));
    }
    // Target-side constraints.
    let target_kind_str =
        || target_kind.map_or_else(|| "unknown".to_owned(), |k| k.as_str().to_owned());
    match label {
        EdgeLabel::MentionsSymbol if !matches!(target_kind, Some(NodeKind::Symbol)) => {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a Symbol target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::TouchedFile if !matches!(target_kind, Some(NodeKind::File)) => {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a File target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ReferencesTask if !matches!(target_kind, Some(NodeKind::Task)) => {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a Task target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::HasEvidence
            if !matches!(
                target_kind,
                Some(
                    NodeKind::Verification
                        | NodeKind::CommandEvidence
                        | NodeKind::TestRun
                        | NodeKind::CIStatus
                        | NodeKind::BenchmarkRun
                        | NodeKind::CoverageReport
                        | NodeKind::ProofResult
                )
            ) =>
        {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a verification-evidence or CommandEvidence target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ValidatedBy
            if !matches!(
                target_kind,
                Some(
                    NodeKind::Verification
                        | NodeKind::TestRun
                        | NodeKind::CIStatus
                        | NodeKind::BenchmarkRun
                        | NodeKind::CoverageReport
                        | NodeKind::ProofResult
                )
            ) =>
        {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a verification-evidence target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ExplainsChange
            if !matches!(target_kind, Some(NodeKind::Commit | NodeKind::Change)) =>
        {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a Commit or Change target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::FailedOn
            if !matches!(
                target_kind,
                Some(NodeKind::Symbol | NodeKind::File | NodeKind::PatchArtifact)
            ) =>
        {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a Symbol, File, or legacy PatchArtifact target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ProducedPatch if !matches!(target_kind, Some(NodeKind::PatchArtifact)) => {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a PatchArtifact target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        // An agent_memory:v1: target is a transcript importer's CommandRun;
        // nothing else in that domain is evidence a tool call produced.
        EdgeLabel::ProducedEvidence
            if produced_evidence_target_is_agent_memory(target_id)
                && !matches!(target_kind, Some(NodeKind::CommandRun)) =>
        {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' to an agent_memory:v1: target requires a CommandRun; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ProducedEvidence
            if !matches!(target_kind, Some(NodeKind::CommandRun | NodeKind::TestRun)) =>
        {
            return Err(ApiError::bad_request(format!(
                "evidence link relation '{}' requires a CommandRun or TestRun target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        _ => {}
    }
    Ok(())
}

/// Agent kinds defined in docs/schema/agent-memory.md.
const VALID_AGENT_KINDS: &[&str] = &[
    "codex",
    "claude-code",
    "vantage",
    "rust-swe-agent",
    "littleguy",
    "human",
    "other",
];

/// Node kinds that belong to the agent-memory domain.
const AGENT_MEMORY_NODE_KINDS: &[NodeKind] = &[
    NodeKind::Agent,
    NodeKind::AgentSession,
    NodeKind::Observation,
    NodeKind::Task,
    NodeKind::Artifact,
    NodeKind::CommandEvidence,
    // Legacy trajectory importer diagnostics kept ingestible during the same
    // migration window as legacy action/evidence records.
    NodeKind::Diagnostic,
    NodeKind::AgentRun,
    NodeKind::AgentTurn,
    NodeKind::ToolCall,
    // Legacy trajectory importer outputs kept ingestible until the emitter
    // migrates these records into verification/artifact domains.
    NodeKind::CommandRun,
    NodeKind::Verification,
    NodeKind::FileEdit,
    NodeKind::PatchArtifact,
    NodeKind::Failure,
    NodeKind::Decision,
    NodeKind::CostUsage,
    // Operator retraction event written by `eg forget` (issue #231). Validated
    // against its own required-field set and the ingest-time pairing invariant
    // by `validate_retraction_node` (issue #331).
    NodeKind::Retraction,
];

/// Validates a `Retraction` node against the daemon-specific agent-memory
/// contract (docs/schema/agent-memory.md §4a). This is the single shared
/// enforcement point called by BOTH the daemon HTTP write path and the CLI
/// ingest validator, so the two agree by construction (issue #331).
///
/// A `Retraction` carries its OWN required-field set — the redacted reason
/// (`text`), the `summary`, the operator `agent_id`, `transaction_time`,
/// `source_handle`, `valid_time`, and the literal
/// `valid_time_source == "inferred_from_transaction_time"` — and is exempt from
/// the generic Agent/Observation provenance fields, so callers must branch to
/// this validator BEFORE their generic required-field block.
///
/// Beyond the field set this enforces two ingest-time invariants:
/// * the deterministic-ID contract — the node `id` must equal
///   `forget::retraction_event_id(source_handle)`; and
/// * the pairing invariant — a tombstone deleting the retracted handle must be
///   present in the same batch or already persisted. The daemon NEVER
///   synthesizes the tombstone; a lone retraction is rejected.
///
/// Returns a stable, machine-readable diagnostic string on any violation;
/// callers map it to their transport's error type. Non-Node records (a
/// caller can pass any record) validate vacuously.
fn validate_retraction_node(
    record: &GraphRecord,
    batch: &[GraphRecord],
    persisted: &[GraphRecord],
) -> std::result::Result<(), String> {
    let GraphRecord::Node {
        id,
        text,
        summary,
        agent_id,
        transaction_time,
        source_handle,
        valid_time,
        valid_time_source,
        redaction_policy_version,
        ..
    } = record
    else {
        return Ok(());
    };

    if text.as_deref().is_none_or(str::is_empty) {
        return Err("text (required for Retraction nodes)".to_owned());
    }
    if summary.is_empty() {
        return Err("summary (required for Retraction nodes)".to_owned());
    }
    if agent_id.as_deref().is_none_or(str::is_empty) {
        return Err("agent_id (required for Retraction nodes)".to_owned());
    }

    let transaction_time = transaction_time
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "transaction_time (required for Retraction nodes)".to_owned())?;
    if DateTime::parse_from_rfc3339(transaction_time).is_err() {
        return Err(format!(
            "transaction_time '{transaction_time}' is not a valid RFC 3339 timestamp"
        ));
    }

    let valid_time = valid_time
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "valid_time (required for Retraction nodes)".to_owned())?;
    if DateTime::parse_from_rfc3339(valid_time).is_err() {
        return Err(format!(
            "valid_time '{valid_time}' is not a valid RFC 3339 timestamp"
        ));
    }

    if valid_time_source.as_deref() != Some("inferred_from_transaction_time") {
        return Err("valid_time_source (required for Retraction nodes, must be \
             'inferred_from_transaction_time')"
            .to_owned());
    }

    let handle = source_handle
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "source_handle (required for Retraction nodes)".to_owned())?;

    let expected_id = crate::forget::retraction_event_id(handle);
    if *id != expected_id {
        return Err(format!(
            "Retraction node '{id}' does not match the deterministic ID for its \
             source_handle '{handle}' (expected '{expected_id}')"
        ));
    }

    // `redaction_policy_version` is required only when the recorded reason or
    // actor carries a redaction marker (docs/schema/agent-memory.md §3).
    let reason_or_actor_redacted = text.as_deref().is_some_and(crate::redaction::is_redacted)
        || agent_id
            .as_deref()
            .is_some_and(crate::redaction::is_redacted);
    if reason_or_actor_redacted
        && redaction_policy_version
            .as_ref()
            .is_none_or(String::is_empty)
    {
        return Err(
            "redaction_policy_version (required for Retraction nodes when the reason or actor \
             is redacted)"
                .to_owned(),
        );
    }

    // Pairing invariant: the tombstone must already exist in this batch or the
    // store. The daemon prevents a lone retraction at ingest; the operator
    // command repairs a missing tombstone — validation never synthesizes it.
    let tombstone_present = batch.iter().chain(persisted.iter()).any(|candidate| {
        matches!(candidate, GraphRecord::Tombstone { deleted_id, .. } if deleted_id == handle)
    });
    if !tombstone_present {
        let (expected_tombstone, _) = crate::forget::retraction_tombstone_id(handle);
        return Err(format!(
            "Retraction node '{id}' has no paired tombstone deleting its source_handle \
             '{handle}'; a tombstone '{expected_tombstone}' must be present in the same batch \
             or already persisted"
        ));
    }

    Ok(())
}

// Validates that the source and target IDs of a directly submitted agent-memory edge
// are in the domains required by the cross-domain registry (docs/schema/agent-memory.md §6).
#[allow(clippy::too_many_lines)]
fn validate_agent_memory_edge_endpoints(
    edge_id: &str,
    label: EdgeLabel,
    source: &str,
    target: &str,
) -> WriteResult<()> {
    if matches!(
        label,
        EdgeLabel::ClosesAcceptanceCriterion
            | EdgeLabel::OwnedByTask
            | EdgeLabel::ExternalHandle
            | EdgeLabel::TouchesFile
            | EdgeLabel::MergedAs
            | EdgeLabel::ReviewsCommit
            | EdgeLabel::ReviewedBy
            | EdgeLabel::RequestedReviewFrom
            | EdgeLabel::TransitionsReview
    ) {
        return Err(ApiError::bad_request(format!(
            "agent-memory edge '{edge_id}' label '{}' is project-only; use a project:v1: edge",
            label.as_str()
        )));
    }
    // Source-domain constraints per schema registry.
    match label {
        // Labels that require an agent_memory:v1: source exclusively.
        EdgeLabel::SessionOf
        | EdgeLabel::Observes
        | EdgeLabel::ProducedPatch
        | EdgeLabel::ProducedEvidence
        | EdgeLabel::ValidatedBy
        | EdgeLabel::ExplainsChange
        | EdgeLabel::ReferencesTask
        | EdgeLabel::Supersedes
            if !source.starts_with("agent_memory:v1:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires an agent_memory:v1: source; got source '{source}'",
                label.as_str()
            )));
        }
        // Labels that allow agent_memory:v1: OR verification:v1: sources.
        EdgeLabel::MentionsSymbol
        | EdgeLabel::TouchedFile
        | EdgeLabel::FailedOn
        | EdgeLabel::Contradicts
            if !source.starts_with("agent_memory:v1:")
                && !source.starts_with("verification:v1:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires an agent_memory:v1: or verification:v1: source; got source '{source}'",
                label.as_str()
            )));
        }
        // AUTHORED_BY, HAS_EVIDENCE, RELATES_TO: any source domain is permitted.
        _ => {}
    }
    // Target-domain constraints per schema registry.
    match label {
        // Must target agent_memory exclusively.
        EdgeLabel::SessionOf | EdgeLabel::AuthoredBy | EdgeLabel::Supersedes
            if !target.starts_with("agent_memory:v1:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires an agent_memory:v1: target; got target '{target}'",
                label.as_str()
            )));
        }
        EdgeLabel::ReferencesTask if !target.starts_with("project:v1:") => {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires a project:v1: target; got target '{target}'",
                label.as_str()
            )));
        }
        // ValidatedBy and HAS_EVIDENCE can target agent_memory OR verification.
        EdgeLabel::ValidatedBy | EdgeLabel::HasEvidence
            if !target.starts_with("agent_memory:v1:")
                && !target.starts_with("verification:v1:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires an agent_memory:v1: or verification:v1: target; got target '{target}'",
                label.as_str()
            )));
        }
        EdgeLabel::Observes
        | EdgeLabel::MentionsSymbol
        | EdgeLabel::TouchedFile
        | EdgeLabel::ExplainsChange
            if !target.starts_with("codegraph:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires a codegraph: target; got target '{target}'",
                label.as_str()
            )));
        }
        EdgeLabel::FailedOn
            if !target.starts_with("codegraph:") && !target.starts_with("agent_memory:v1:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires a codegraph: target or legacy agent_memory:v1: PatchArtifact target; got target '{target}'",
                label.as_str()
            )));
        }
        EdgeLabel::ProducedPatch
            if !target.starts_with("artifact:v1:") && !target.starts_with("agent_memory:v1:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires an artifact:v1: target or legacy agent_memory:v1: PatchArtifact target; got target '{target}'",
                label.as_str()
            )));
        }
        // An agent_memory:v1: target is a transcript importer's CommandRun
        // (issue #591); validate_evidence_endpoint_constraints pins that kind.
        EdgeLabel::ProducedEvidence
            if !target.starts_with("verification:v1:")
                && !target.starts_with("agent_memory:v1:") =>
        {
            return Err(ApiError::bad_request(format!(
                "agent-memory edge '{edge_id}' label '{}' requires a verification:v1: or agent_memory:v1: target; got target '{target}'",
                label.as_str()
            )));
        }
        // RELATES_TO: any target domain is permitted.
        _ => {}
    }
    Ok(())
}

// Returns (synthesized_edges, canonical_source_nodes).
// Canonical source nodes are copies of source records that had triple-resolved evidence links,
// with target_record_id filled in from the resolved canonical ID so both the denormalized
// JSON and the traversal edge agree on the target.
#[allow(clippy::too_many_lines)]
fn validate_and_synthesize_evidence_edges(
    records: &[GraphRecord],
    sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
    snapshots: &StoreSnapshots,
) -> WriteResult<(Vec<GraphRecord>, Vec<GraphRecord>)> {
    // The store records that evidence links and retractions check against,
    // read once for the whole batch, before the read lock below: a snapshot
    // takes its own lock first (see `StoreSnapshots`).
    let reads_all = {
        let sink = sink_read(sink)?;
        needs_every_store_record(records, &sink)?
    };
    let prefetched = if reads_all {
        let (_, stored) = snapshots.stored(
            Deadline::none(),
            || sink_read(sink),
            read_stored_records_for_write,
        )?;
        Some(stored)
    } else {
        // A copy that a reader left costs less than a read of the targets.
        snapshots.stored_if_kept()
    };
    // Phase 1: validate and resolve all targets while holding the read lock.
    let resolved: Vec<ResolvedLink> = {
        let sink_guard = sink
            .read()
            .map_err(|_| ApiError::internal("embedded sink lock poisoned"))?;
        let store = StoreRecordsOnce::new(&*sink_guard, prefetched).citing(records);
        let mut resolved = Vec::new();
        for record in records {
            if let GraphRecord::Edge { id, label, .. } = record
                && !id.starts_with("user_context:v1:")
                && USER_CONTEXT_ONLY_EDGE_LABELS.contains(label)
            {
                return Err(ApiError::bad_request(format!(
                    "edge '{id}' uses user-context-only label '{}'; use a user_context:v1: edge",
                    label.as_str()
                )));
            }
            // Reject evidence-link labels on codegraph edges — they must go through the
            // agent-memory envelope and its cross-domain checks, not the codegraph path.
            if let GraphRecord::Edge { id, label, .. } = record
                && !id.starts_with("agent_memory:v1:")
                && !(id.starts_with("artifact:v1:") && *label == EdgeLabel::Supersedes)
                && !(id.starts_with("project:v1:") && PROJECT_EDGE_LABELS.contains(label))
                && !(id.starts_with("user_context:v1:") && USER_CONTEXT_EDGE_LABELS.contains(label))
                && label.is_evidence_link_label()
            {
                return Err(ApiError::bad_request(format!(
                    "edge '{id}' uses evidence-link label '{}' but is not an agent_memory:v1:, project:v1:, or user_context:v1: edge; evidence relations are only permitted on agent-memory, project, or user-context edges",
                    label.as_str()
                )));
            }
            if let GraphRecord::Edge { id, label, .. } = record
                && id.starts_with("artifact:v1:")
                && *label != EdgeLabel::Supersedes
            {
                return Err(ApiError::bad_request(format!(
                    "artifact edge '{id}' uses unsupported label '{}'; artifact-domain edges only permit SUPERSEDES",
                    label.as_str()
                )));
            }
            if let GraphRecord::Edge {
                id,
                label: EdgeLabel::Supersedes,
                source,
                target,
                schema_version,
                ..
            } = record
                && id.starts_with("artifact:v1:")
            {
                if *schema_version != ARTIFACT_SCHEMA_VERSION {
                    return Err(ApiError::bad_request(format!(
                        "artifact edge '{id}' has schema_version {schema_version} but only version {ARTIFACT_SCHEMA_VERSION} is accepted"
                    )));
                }
                if !source.starts_with("artifact:v1:") || !target.starts_with("artifact:v1:") {
                    return Err(ApiError::bad_request(format!(
                        "artifact SUPERSEDES edge '{id}' requires artifact:v1: source and target; got source '{source}' target '{target}'"
                    )));
                }
                let source_kind = lookup_node_kind(source, records, &*sink_guard)?;
                let target_kind = lookup_node_kind(target, records, &*sink_guard)?;
                if !matches!(
                    (source_kind, target_kind),
                    (Some(NodeKind::PatchArtifact), Some(NodeKind::PatchArtifact))
                ) {
                    return Err(ApiError::bad_request(format!(
                        "artifact SUPERSEDES edge '{id}' requires PatchArtifact source and target"
                    )));
                }
            }
            // Validate directly submitted agent-memory edge records.
            if let GraphRecord::Edge {
                id,
                label,
                source,
                target,
                schema_version,
                confidence,
                ..
            } = record
                && id.starts_with("agent_memory:v1:")
            {
                if label.is_codegraph_topology_label() {
                    return Err(ApiError::bad_request(format!(
                        "agent-memory edge '{id}' uses codegraph-topology label '{}'; only evidence-link and agent-memory structural labels are permitted for agent-memory edges",
                        label.as_str()
                    )));
                }
                if *schema_version != AGENT_MEMORY_SCHEMA_VERSION {
                    return Err(ApiError::bad_request(format!(
                        "agent-memory edge '{id}' has schema_version {schema_version} but only version {AGENT_MEMORY_SCHEMA_VERSION} is accepted"
                    )));
                }
                if matches!(
                    label,
                    EdgeLabel::Observes
                        | EdgeLabel::MentionsSymbol
                        | EdgeLabel::ExplainsChange
                        | EdgeLabel::Contradicts
                ) {
                    let valid = confidence
                        .as_deref()
                        .and_then(|s| s.parse::<f64>().ok())
                        .is_some_and(|v| (0.0..=1.0).contains(&v));
                    if !valid {
                        return Err(ApiError::bad_request(format!(
                            "agent-memory edge '{id}' label '{}' requires a numeric confidence in [0.0, 1.0]",
                            label.as_str()
                        )));
                    }
                }
                validate_agent_memory_edge_endpoints(id, *label, source, target)?;
                // Validate node-kind constraints for structural labels where the registry
                // requires specific endpoint kinds beyond domain-prefix checks.
                match label {
                    EdgeLabel::SessionOf => {
                        let source_kind = lookup_node_kind(source, records, &*sink_guard)?;
                        let target_kind = lookup_node_kind(target, records, &*sink_guard)?;
                        let valid_documented = matches!(source_kind, Some(NodeKind::AgentSession))
                            && matches!(target_kind, Some(NodeKind::Agent));
                        let valid_legacy_traj = matches!(source_kind, Some(NodeKind::AgentRun))
                            && matches!(target_kind, Some(NodeKind::AgentSession));
                        if valid_documented || valid_legacy_traj {
                            continue;
                        }
                        if !matches!(
                            source_kind,
                            Some(NodeKind::AgentSession | NodeKind::AgentRun)
                        ) {
                            return Err(ApiError::bad_request(format!(
                                "agent-memory edge '{id}' SESSION_OF requires an AgentSession source or legacy AgentRun source; got {}",
                                source_kind.map_or_else(
                                    || "unknown".to_owned(),
                                    |k| k.as_str().to_owned()
                                )
                            )));
                        }
                        return Err(ApiError::bad_request(format!(
                            "agent-memory edge '{id}' SESSION_OF requires an Agent target or legacy AgentSession target; got {}",
                            target_kind
                                .map_or_else(|| "unknown".to_owned(), |k| k.as_str().to_owned())
                        )));
                    }
                    EdgeLabel::AuthoredBy => {
                        let target_kind = lookup_node_kind(target, records, &*sink_guard)?;
                        if !matches!(
                            target_kind,
                            Some(NodeKind::AgentSession | NodeKind::AgentRun | NodeKind::AgentTurn)
                        ) {
                            return Err(ApiError::bad_request(format!(
                                "agent-memory edge '{id}' AUTHORED_BY requires an AgentSession target or legacy AgentRun/AgentTurn target; got {}",
                                target_kind.map_or_else(
                                    || "unknown".to_owned(),
                                    |k| k.as_str().to_owned()
                                )
                            )));
                        }
                    }
                    // Evidence-link labels: apply the same source/target kind constraints
                    // used by the evidence_links validator so direct-edge submissions cannot
                    // bypass schema endpoint checks.
                    other if other.is_evidence_link_label() => {
                        let source_kind = lookup_node_kind(source, records, &*sink_guard)?;
                        let target_kind = lookup_node_kind(target, records, &*sink_guard)?;
                        validate_evidence_endpoint_constraints(
                            source_kind,
                            *label,
                            target_kind,
                            target,
                        )?;
                    }
                    _ => {}
                }
            }
            if let GraphRecord::Node {
                id,
                kind,
                schema_version,
                evidence_links,
                name,
                confidence,
                text,
                agent_id,
                agent_kind,
                session_id,
                observed_at,
                ingested_at,
                ..
            } = record
            {
                let links = evidence_links.as_deref().unwrap_or(&[]);
                // Reject evidence links on codegraph nodes — they would produce
                // edges from a non-agent-memory/verification source, bypassing
                // the envelope domain check.
                if !links.is_empty()
                    && !id.starts_with("agent_memory:v1:")
                    && !id.starts_with("verification:v1:")
                {
                    return Err(ApiError::bad_request(format!(
                        "node '{id}' has evidence_links but is not an agent-memory or verification record; evidence links are only supported for agent_memory:v1: and verification:v1: nodes"
                    )));
                }
                // Validate and enforce schema constraints for all agent-memory node kinds.
                if id.starts_with("agent_memory:v1:") {
                    // Reject codegraph node kinds stored under an agent-memory ID.
                    if !AGENT_MEMORY_NODE_KINDS.contains(kind) {
                        return Err(ApiError::bad_request(format!(
                            "node kind '{}' is not permitted under the agent_memory:v1: namespace; use codegraph: IDs for code-graph nodes",
                            kind.as_str()
                        )));
                    }
                    // Schema version must match the published agent-memory v1 contract.
                    if *schema_version != AGENT_MEMORY_SCHEMA_VERSION {
                        return Err(ApiError::bad_request(format!(
                            "agent-memory node '{id}' has schema_version {schema_version} but only version {AGENT_MEMORY_SCHEMA_VERSION} is accepted"
                        )));
                    }
                    // A Retraction carries its own required-field set and is
                    // exempt from the generic provenance block below (issue
                    // #331); validate it against the shared contract and skip
                    // the generic checks (it never carries evidence links).
                    if *kind == NodeKind::Retraction {
                        validate_retraction_node(record, records, store.get()?.records())
                            .map_err(ApiError::bad_request)?;
                        continue;
                    }
                    if *kind == NodeKind::Observation && links.is_empty() {
                        return Err(ApiError::missing_field(
                            "evidence_links (Observation requires at least one evidence link)",
                        ));
                    }
                    // Required provenance fields. Agent nodes represent a stable identity
                    // and omit session-specific timestamp fields so their payload is
                    // invariant across multiple session registrations for the same agent_id.
                    let session_fields_required = *kind != NodeKind::Agent;
                    let required: &[(&str, bool)] = &[
                        ("agent_id", agent_id.as_ref().is_some_and(|s| !s.is_empty())),
                        (
                            "agent_kind",
                            agent_kind.as_ref().is_some_and(|s| !s.is_empty()),
                        ),
                        (
                            "session_id",
                            !session_fields_required
                                || session_id.as_ref().is_some_and(|s| !s.is_empty()),
                        ),
                        (
                            "observed_at",
                            !session_fields_required
                                || observed_at.as_ref().is_some_and(|s| !s.is_empty()),
                        ),
                        (
                            "ingested_at",
                            !session_fields_required
                                || ingested_at.as_ref().is_some_and(|s| !s.is_empty()),
                        ),
                    ];
                    for (field, present) in required {
                        if !present {
                            return Err(ApiError::missing_field(format!(
                                "{field} (required for agent-memory {} nodes)",
                                kind.as_str()
                            )));
                        }
                    }
                    // Validate agent_kind against the published enum.
                    if let Some(ak) = agent_kind.as_deref().filter(|s| !s.is_empty())
                        && !VALID_AGENT_KINDS.contains(&ak)
                    {
                        return Err(ApiError::bad_request(format!(
                            "agent_kind '{ak}' is not a recognized value; expected one of: {}",
                            VALID_AGENT_KINDS.join(", ")
                        )));
                    }
                    // Validate timestamp format for required timestamp fields.
                    for (ts_field, ts_val) in [
                        ("observed_at", observed_at.as_deref()),
                        ("ingested_at", ingested_at.as_deref()),
                    ] {
                        if let Some(ts) = ts_val.filter(|s| !s.is_empty())
                            && DateTime::parse_from_rfc3339(ts).is_err()
                        {
                            return Err(ApiError::bad_request(format!(
                                "{ts_field} '{ts}' is not a valid RFC 3339 timestamp"
                            )));
                        }
                    }
                    // confidence is required only for Observation nodes; optional for others.
                    if *kind == NodeKind::Observation
                        && confidence.as_deref().is_none_or(str::is_empty)
                    {
                        return Err(ApiError::missing_field(
                            "confidence (required for Observation nodes)",
                        ));
                    }
                    if matches!(kind, NodeKind::ToolCall | NodeKind::FileEdit)
                        && confidence.as_ref().is_some_and(|s| !s.is_empty())
                    {
                        return Err(ApiError::bad_request(format!(
                            "{} nodes must not carry confidence",
                            kind.as_str()
                        )));
                    }
                    // Validate confidence format when present (applies to all kinds).
                    if let Some(conf_str) = confidence.as_deref().filter(|s| !s.is_empty()) {
                        let conf_val: f64 = conf_str.parse().map_err(|_| {
                            ApiError::bad_request(format!(
                                "confidence '{conf_str}' must be a numeric float string"
                            ))
                        })?;
                        if !(0.0..=1.0).contains(&conf_val) {
                            return Err(ApiError::bad_request(format!(
                                "confidence '{conf_str}' must be in the range [0.0, 1.0]"
                            )));
                        }
                    }
                    // text is additionally required for Observation nodes.
                    if *kind == NodeKind::Observation && text.as_deref().is_none_or(str::is_empty) {
                        return Err(ApiError::missing_field(
                            "text (required for Observation nodes)",
                        ));
                    }
                    // name is required for Agent and AgentSession nodes per schema v1.
                    if matches!(kind, NodeKind::Agent | NodeKind::AgentSession)
                        && name.as_ref().is_none_or(String::is_empty)
                    {
                        return Err(ApiError::missing_field(format!(
                            "name (required for {} nodes)",
                            kind.as_str()
                        )));
                    }
                    validate_agent_action_record(record, records, &*sink_guard)?;
                }
                for (link_index, link) in links.iter().enumerate() {
                    let was_triple_resolved = link.target_record_id.is_none();
                    // Issue #241: an unresolved evidence target is not a hard
                    // 422 here; the dangling-citation policy
                    // (quarantine/reject-batch) in ingest_records_with_policy
                    // handles it. Other validation errors (bad domain,
                    // non-node target, etc.) still fail fast.
                    let (target_id, routing_commit) =
                        match resolve_evidence_target(link, &*sink_guard, records, &store) {
                            Ok(resolved) => resolved,
                            // A pinned `as_of_commit` the target has no
                            // observation at is invisible to that policy
                            // (the target ID itself is live), so skipping it
                            // would persist the observation with the citation
                            // silently unlinked (issue #560): refuse it.
                            Err(e)
                                if e.code == ErrorCode::UnresolvedEvidenceTarget
                                    && e.field.as_deref() != Some(PINNED_COMMIT_FIELD) =>
                            {
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                    if link.confidence.is_empty() {
                        return Err(ApiError::missing_field("evidence_links[].confidence"));
                    }
                    let conf_val: f64 = link.confidence.parse().map_err(|_| {
                        ApiError::bad_request(format!(
                            "evidence_links[].confidence '{}' must be a numeric float string",
                            link.confidence
                        ))
                    })?;
                    if !(0.0..=1.0).contains(&conf_val) {
                        return Err(ApiError::bad_request(format!(
                            "evidence_links[].confidence '{}' must be in the range [0.0, 1.0]",
                            link.confidence
                        )));
                    }
                    // Validate edge label and source/target endpoint constraints.
                    let edge_label = EdgeLabel::from_relation(&link.relation).ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "unknown evidence link relation '{}'",
                            link.relation
                        ))
                    })?;
                    if !edge_label.is_evidence_link_label() {
                        return Err(ApiError::bad_request(format!(
                            "evidence link relation '{}' is a codegraph-internal label and may not be used in evidence links",
                            link.relation
                        )));
                    }
                    // Validate that target_domain matches the registry's TO domain for this relation.
                    match edge_label {
                        EdgeLabel::Observes
                        | EdgeLabel::MentionsSymbol
                        | EdgeLabel::TouchedFile
                        | EdgeLabel::ExplainsChange
                            if link.target_domain != "codegraph" =>
                        {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' requires target_domain 'codegraph'; got '{}'",
                                edge_label.as_str(),
                                link.target_domain
                            )));
                        }
                        EdgeLabel::FailedOn
                            if !matches!(
                                link.target_domain.as_str(),
                                "codegraph" | "agent_memory"
                            ) =>
                        {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' requires target_domain 'codegraph' or legacy 'agent_memory'; got '{}'",
                                edge_label.as_str(),
                                link.target_domain
                            )));
                        }
                        // ValidatedBy and HasEvidence can target agent_memory OR verification.
                        EdgeLabel::ValidatedBy | EdgeLabel::HasEvidence
                            if !matches!(
                                link.target_domain.as_str(),
                                "agent_memory" | "verification"
                            ) =>
                        {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' requires target_domain 'agent_memory' or 'verification'; got '{}'",
                                edge_label.as_str(),
                                link.target_domain
                            )));
                        }
                        // Supersedes: agent_memory only.
                        EdgeLabel::Supersedes if link.target_domain != "agent_memory" => {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' requires target_domain 'agent_memory'; got '{}'",
                                edge_label.as_str(),
                                link.target_domain
                            )));
                        }
                        // CONTRADICTS: TO any — no target_domain restriction.
                        EdgeLabel::ReferencesTask if link.target_domain != "project" => {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' requires target_domain 'project'; got '{}'",
                                edge_label.as_str(),
                                link.target_domain
                            )));
                        }
                        EdgeLabel::ClosesAcceptanceCriterion
                        | EdgeLabel::OwnedByTask
                        | EdgeLabel::ExternalHandle
                        | EdgeLabel::TouchesFile
                        | EdgeLabel::MergedAs
                        | EdgeLabel::ReviewsCommit
                        | EdgeLabel::ReviewedBy
                        | EdgeLabel::RequestedReviewFrom
                        | EdgeLabel::TransitionsReview => {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' is project-only and must be written as a project edge",
                                edge_label.as_str()
                            )));
                        }
                        EdgeLabel::ProducedPatch if link.target_domain != "artifact" => {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' requires target_domain 'artifact'; got '{}'",
                                edge_label.as_str(),
                                link.target_domain
                            )));
                        }
                        EdgeLabel::ProducedEvidence
                            if !PRODUCED_EVIDENCE_TARGET_DOMAINS
                                .contains(&link.target_domain.as_str()) =>
                        {
                            return Err(ApiError::bad_request(format!(
                                "evidence link relation '{}' requires target_domain 'verification' or 'agent_memory'; got '{}'",
                                edge_label.as_str(),
                                link.target_domain
                            )));
                        }
                        // RELATES_TO: any target domain is permitted.
                        _ => {}
                    }
                    let target_kind = lookup_node_kind(&target_id, records, &*sink_guard)?;
                    validate_evidence_endpoint_constraints(
                        Some(*kind),
                        edge_label,
                        target_kind,
                        &target_id,
                    )?;
                    resolved.push(ResolvedLink {
                        node_id: id.clone(),
                        link_index,
                        target_id,
                        edge_label,
                        confidence: Some(link.confidence.clone()),
                        routing_commit,
                        was_triple_resolved,
                    });
                }
            }
        }
        drop(sink_guard); // release read lock before Phase 2
        resolved
    };

    // Collect triple-resolution data before Phase 2 moves `resolved`.
    // Maps node_id → (link_index → resolved canonical target_id) for any link that was
    // submitted without a target_record_id and resolved from the (path, span, commit) triple.
    let mut node_resolutions: BTreeMap<String, BTreeMap<usize, String>> = BTreeMap::new();
    for rl in &resolved {
        if rl.was_triple_resolved {
            node_resolutions
                .entry(rl.node_id.clone())
                .or_default()
                .insert(rl.link_index, rl.target_id.clone());
        }
    }

    // Phase 2: synthesize edge records (no lock needed).
    // Dedup key: (edge_id, routing_commit, confidence).  Same all three → skip silently.
    // Same edge_id + same commit but different confidence → conflict error.
    // Same edge_id + different commit → conflict error (ambiguous temporal target).
    let mut seen_edges: BTreeMap<String, (Option<String>, String)> = BTreeMap::new();
    let mut edges = Vec::with_capacity(resolved.len());
    for rl in resolved {
        // edge_label and is_evidence_link_label were already validated in Phase 1.
        // The edge is built by the same helper every ingest uses for inline
        // links (issue #550), so the daemon and `eg ingest` store one graph.
        // A citation that anchors a specific commit routes the edge to that
        // temporal observation of the target.
        let conf = rl.confidence.clone().unwrap_or_default();
        let edge = crate::adapters::evidence_edges::evidence_link_edge(
            rl.edge_label,
            rl.node_id,
            rl.target_id,
            rl.confidence,
            rl.routing_commit.clone(),
        );
        let edge_id = edge.id().to_owned();
        match seen_edges.get(&edge_id) {
            Some((existing_commit, existing_conf)) if *existing_commit == rl.routing_commit => {
                if existing_conf.as_str() != conf.as_str() {
                    return Err(ApiError::bad_request(format!(
                        "evidence links for edge '{edge_id}' have conflicting confidence values"
                    )));
                }
                // exact duplicate, skip silently
            }
            Some(_) => {
                return Err(ApiError::bad_request(format!(
                    "evidence links for edge '{edge_id}' have conflicting as_of_commit values"
                )));
            }
            None => {
                seen_edges.insert(edge_id, (rl.routing_commit, conf));
                edges.push(edge);
            }
        }
    }

    // Build canonical source nodes: for any node that had triple-resolved links (submitted
    // without target_record_id), fill in the resolved canonical ID so that the stored
    // evidence_links JSON and the synthesized traversal edge both point to the same target.
    let canonical_nodes: Vec<GraphRecord> = records
        .iter()
        .filter_map(|record| {
            let resolutions = node_resolutions.get(record.id())?;
            if let GraphRecord::Node {
                evidence_links: Some(links),
                ..
            } = record
            {
                let canonical_links: Vec<EvidenceLink> = links
                    .iter()
                    .enumerate()
                    .map(|(i, link)| {
                        resolutions.get(&i).map_or_else(
                            || link.clone(),
                            |resolved_id| EvidenceLink {
                                target_record_id: Some(resolved_id.clone()),
                                ..link.clone()
                            },
                        )
                    })
                    .collect();
                let mut canonical = record.clone();
                if let GraphRecord::Node { evidence_links, .. } = &mut canonical {
                    *evidence_links = Some(canonical_links);
                }
                Some(canonical)
            } else {
                None
            }
        })
        .collect();

    Ok((edges, canonical_nodes))
}

fn has_duplicate_recovery_keys(records: &[GraphRecord]) -> bool {
    let mut seen = BTreeSet::new();
    for record in records {
        if !seen.insert(recovery_key(record)) {
            return true;
        }
    }
    false
}

fn has_ambiguous_recovery_keys(records: &[GraphRecord]) -> bool {
    let mut seen = BTreeMap::<String, &GraphRecord>::new();
    for record in records {
        let key = recovery_key(record);
        if let Some(previous) = seen.insert(key, record)
            && previous != record
        {
            return true;
        }
    }
    false
}

/// The key under which the daemon refuses two records of one request
/// (`validate_unique_recovery_keys`). A feed that splits a batch into
/// requests keeps every key once per request.
pub(crate) fn recovery_key(record: &GraphRecord) -> String {
    match record {
        GraphRecord::Node {
            id,
            temporal: Some(temporal),
            ..
        } => format!("node\0{}\0{}", id, temporal.git_commit),
        GraphRecord::Node { id, .. } | GraphRecord::Tombstone { id, .. } => id.clone(),
        GraphRecord::Edge { id, temporal, .. } => {
            let commit = temporal
                .as_ref()
                .map_or("", |temporal| temporal.git_commit.as_str());
            let payload = serde_json::to_vec(record).unwrap_or_default();
            format!(
                "edge\0{}\0{}\0{}",
                id,
                commit,
                blake3::hash(&payload).to_hex()
            )
        }
    }
}

/// Splits the records of one code-graph request into parts in which each
/// recovery key appears once, or answers `None` when no key repeats.
///
/// The daemon refuses a request that holds a key twice
/// (`validate_unique_recovery_keys`), but a scan can repeat an ID: the same
/// `use` in two functions of one file, or one module under two `cfg`
/// gates. The embedded ingest writes such records in turn, and the last one
/// stands. The parts reproduce that:
///
/// - the records go in the whole-batch write order (nodes, then edges, then
///   tombstones, each class by ID with the given order kept for one ID);
/// - the records of one ID keep that order across the parts: a record
///   whose key already is in the current part of its ID starts the next
///   part;
/// - each class starts in the last part of the class before it. A write of
///   a node makes a new physical node, and an edge binds to the endpoints
///   that exist when it is written. So every edge comes after the last
///   write of every node, as in one whole request, and every tombstone
///   comes after the last write, so no later part writes back a record
///   that a tombstone deletes.
///
/// The daemon writes the nodes of a part before its edges, and its edges
/// before its tombstones, so two classes may share their meeting part.
pub(crate) fn recovery_key_parts<'a>(
    records: &[&'a GraphRecord],
) -> Option<Vec<Vec<&'a GraphRecord>>> {
    const fn write_class(record: &GraphRecord) -> usize {
        match record {
            GraphRecord::Node { .. } => 0,
            GraphRecord::Edge { .. } => 1,
            GraphRecord::Tombstone { .. } => 2,
        }
    }
    let mut ordered = records.to_vec();
    ordered.sort_by_key(|record| (write_class(record), record.id()));
    let mut placed: Vec<(usize, &'a GraphRecord)> = Vec::with_capacity(ordered.len());
    let mut current: Option<(usize, &str)> = None;
    let mut part = 0_usize;
    let mut keys = BTreeSet::new();
    // The parts that each class needs on its own.
    let mut class_parts = [0_usize; 3];
    let mut repeated = false;
    for record in ordered {
        let class = write_class(record);
        let group = (class, record.id());
        if current != Some(group) {
            current = Some(group);
            part = 0;
            keys.clear();
        }
        let key = recovery_key(record);
        if keys.contains(&key) {
            repeated = true;
            part += 1;
            keys.clear();
        }
        keys.insert(key);
        class_parts[class] = class_parts[class].max(part + 1);
        placed.push((part, record));
    }
    if !repeated {
        return None;
    }
    // Each class starts in the last part that the classes before it use.
    let mut offsets = [0_usize; 3];
    let mut end = 0_usize;
    for class in 0..3 {
        offsets[class] = end.saturating_sub(1);
        if class_parts[class] > 0 {
            end = end.max(offsets[class] + class_parts[class]);
        }
    }
    let mut parts: Vec<Vec<&'a GraphRecord>> = Vec::new();
    for (part, record) in placed {
        let index = offsets[write_class(record)] + part;
        if parts.len() <= index {
            parts.resize_with(index + 1, Vec::new);
        }
        parts[index].push(record);
    }
    Some(parts)
}

/// The idempotency key of part `index` of a request that
/// [`recovery_key_parts`] split. A request that needs no split keeps the
/// key of the caller.
#[must_use]
pub fn part_idempotency_key(key: &str, index: usize) -> String {
    format!("{key}:part:{index}")
}

fn complete_idempotency_entry(
    idempotency_key: &str,
    payload_hash: &str,
    response: &DaemonIngestResponse,
    idempotency: &Arc<Mutex<IdempotencyStore>>,
) -> WriteResult<()> {
    {
        let mut store = idempotency
            .lock()
            .map_err(|_| ApiError::internal("idempotency store lock poisoned"))?;
        store
            .set_entry_durably(
                idempotency_key.to_owned(),
                IdempotencyEntry::Committed {
                    payload_hash: payload_hash.to_owned(),
                    response: response.clone(),
                    committed_at_unix_ms: Some(unix_ms_u64()),
                },
            )
            .map_err(|error| ApiError::internal(error.to_string()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Offline write-receipt / idempotency-store repair (issue #460)
// ---------------------------------------------------------------------------
//
// Redaction-safe, lease-aware repair for a crashed daemon's dangling idempotency
// receipts. Every public shape below carries only idempotency keys, record IDs,
// payload HASHES, closed-vocabulary labels, counts, and the `*_present` flags —
// never the private `records`/`response`/payload bytes.

/// Closed set of write-receipt anomaly classes an offline repair can detect.
///
/// These mirror the three "manual repair is required" states the daemon's own
/// `recover_pending_write` mints on a pending-retry.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteReceiptAnomalyClass {
    /// Two records in a pending receipt collapse to one recovery key.
    DuplicateRecordIds,
    /// A pending receipt's record is committed in the store with different content.
    ConflictingCommitted,
    /// A pending receipt whose records are (some or all) committed but the receipt
    /// was never finalized to `committed`.
    PartialCommitted,
}

impl WriteReceiptAnomalyClass {
    const fn sort_rank(self) -> u8 {
        match self {
            Self::DuplicateRecordIds => 0,
            Self::ConflictingCommitted => 1,
            Self::PartialCommitted => 2,
        }
    }
}

/// One detected write-receipt anomaly. Redaction-safe.
#[derive(Debug, Clone, Serialize)]
pub struct WriteReceiptAnomaly {
    /// The anomaly class.
    pub class: WriteReceiptAnomalyClass,
    /// The idempotency key (the receipt map key).
    pub idempotency_key: String,
    /// The receipt's on-disk state: `pending` or `committed`.
    pub receipt_state: &'static str,
    /// The receipt's record IDs, sorted (safe handles only).
    pub record_ids: Vec<String>,
    /// The receipt's stored request-payload hash.
    pub payload_hash: String,
    /// True when a provably-safe structural repair exists for this anomaly.
    pub structurally_repairable: bool,
    /// The recommended action: `dropped_redundant_duplicate`, `finalized_partial`,
    /// or `reported_manual`.
    pub recommended_action: &'static str,
}

/// Read-only scan of a store's write-receipt (idempotency) file. Redaction-safe.
#[derive(Debug, Clone, Serialize)]
pub struct WriteReceiptScan {
    /// True when the data directory exists.
    pub data_dir_present: bool,
    /// True when the runtime idempotency file exists.
    pub idempotency_file_present: bool,
    /// Total number of receipts (entries) in the file.
    pub total_receipts: usize,
    /// Detected anomalies, sorted by `(class, idempotency_key)`.
    pub anomalies: Vec<WriteReceiptAnomaly>,
}

/// Operator-selected options for [`repair_write_receipts`].
#[derive(Debug, Clone, Default)]
pub struct WriteReceiptRepairOptions {
    /// When false (the default), the call is a dry-run and mutates nothing.
    pub confirm: bool,
}

/// One per-anomaly repair outcome. Redaction-safe.
#[derive(Debug, Clone, Serialize)]
pub struct WriteReceiptRepairOutcome {
    /// The idempotency key acted on.
    pub idempotency_key: String,
    /// The anomaly class.
    pub class: WriteReceiptAnomalyClass,
    /// The action taken (or that would be taken): `dropped_redundant_duplicate`,
    /// `finalized_partial`, or `reported_manual`.
    pub action: &'static str,
    /// True when the receipt file was actually mutated for this outcome.
    pub applied: bool,
    /// BLAKE3 hex of the receipt entry before the action.
    pub before_hash: String,
    /// BLAKE3 hex of the receipt entry after the action (projected in dry-run;
    /// `None` for a reported-manual outcome that proposes no mutation).
    pub after_hash: Option<String>,
    /// Stable reason when nothing was applied (`dry_run`, or why it is manual).
    pub skipped_reason: Option<&'static str>,
}

/// Full report of a write-receipt repair session. Redaction-safe.
#[derive(Debug, Clone, Serialize)]
pub struct WriteReceiptRepairReport {
    /// The before-state scan the repair was planned from.
    pub scan: WriteReceiptScan,
    /// Per-anomaly outcomes.
    pub outcomes: Vec<WriteReceiptRepairOutcome>,
    /// True when the receipt file was mutated.
    pub mutated: bool,
    /// After-state re-verification scan; `Some` only when `mutated`.
    pub post_scan: Option<WriteReceiptScan>,
}

/// Errors from the offline write-receipt repair surface.
#[derive(Debug)]
pub enum WriteReceiptRepairError {
    /// The data directory does not exist.
    DataDirMissing,
    /// The idempotency file exists but could not be read or parsed.
    IdempotencyFileUnreadable(String),
    /// An active owner (live daemon, embedded peer, or crashed/stale holder)
    /// holds the store; the repair refused before any mutation.
    StoreContended {
        /// A human-readable description of the holder / remedy.
        holder: String,
    },
    /// The embedded store could not be opened for read inspection.
    StoreUnreadable(String),
    /// Persisting the repaired receipt file failed.
    Persist(String),
}

impl std::fmt::Display for WriteReceiptRepairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DataDirMissing => write!(f, "data directory does not exist"),
            Self::IdempotencyFileUnreadable(msg) => {
                write!(f, "idempotency file unreadable: {msg}")
            }
            Self::StoreContended { holder } => {
                write!(f, "store_contended: {holder}")
            }
            Self::StoreUnreadable(msg) => write!(f, "embedded store unreadable: {msg}"),
            Self::Persist(msg) => write!(f, "failed to persist repaired receipts: {msg}"),
        }
    }
}

impl std::error::Error for WriteReceiptRepairError {}

const ACTION_DROP_DUPLICATE: &str = "dropped_redundant_duplicate";
const ACTION_FINALIZE_PARTIAL: &str = "finalized_partial";
const ACTION_REPORTED_MANUAL: &str = "reported_manual";

/// Where the runtime idempotency (write-receipt) file lives for a data dir.
///
/// Non-creating: resolves the path without touching the filesystem.
#[must_use]
pub fn idempotency_file_path(data_dir: &Path) -> PathBuf {
    runtime_dir(data_dir).join(IDEMPOTENCY_FILE)
}

/// Reads the write receipts directly (never creating a file).
///
/// Returns `Ok(None)` when there are none.
fn read_idempotency_file_direct(
    path: &Path,
) -> std::result::Result<Option<IdempotencyFile>, WriteReceiptRepairError> {
    receipts::read(path)
        .map_err(|error| WriteReceiptRepairError::IdempotencyFileUnreadable(format!("{error:#}")))
}

/// BLAKE3 hex of a receipt entry's canonical serialized bytes (internal only).
fn receipt_entry_hash(entry: &IdempotencyEntry) -> String {
    let bytes = serde_json::to_vec(entry).unwrap_or_default();
    blake3::hash(&bytes).to_hex().to_string()
}

/// Classifies a single pending receipt against the store. `None` when the entry
/// is not anomalous (a dangling pending with nothing committed is recoverable by
/// normal daemon retry and is not flagged).
fn classify_pending_receipt(
    key: &str,
    payload_hash: &str,
    record_ids: &[String],
    records: &[GraphRecord],
    sink: &EmbeddedAletheiaSink,
) -> std::result::Result<Option<WriteReceiptAnomaly>, WriteReceiptRepairError> {
    let mut sorted_ids = record_ids.to_vec();
    sorted_ids.sort();

    // 1. Duplicate/ambiguous recovery keys — detectable from the receipt alone.
    if has_duplicate_recovery_keys(records) {
        let repairable = !has_ambiguous_recovery_keys(records);
        return Ok(Some(WriteReceiptAnomaly {
            class: WriteReceiptAnomalyClass::DuplicateRecordIds,
            idempotency_key: key.to_owned(),
            receipt_state: "pending",
            record_ids: sorted_ids,
            payload_hash: payload_hash.to_owned(),
            structurally_repairable: repairable,
            recommended_action: if repairable {
                ACTION_DROP_DUPLICATE
            } else {
                ACTION_REPORTED_MANUAL
            },
        }));
    }

    // 2. Store-state tally over the receipt's original records.
    let mut matched = 0usize;
    let mut mismatched = 0usize;
    for record in records {
        match sink
            .expected_record_state(record)
            .map_err(|error| WriteReceiptRepairError::StoreUnreadable(error.to_string()))?
        {
            ExpectedRecordState::Matched => matched += 1,
            ExpectedRecordState::Mismatched => mismatched += 1,
            ExpectedRecordState::Missing => {}
        }
    }

    if mismatched > 0 {
        return Ok(Some(WriteReceiptAnomaly {
            class: WriteReceiptAnomalyClass::ConflictingCommitted,
            idempotency_key: key.to_owned(),
            receipt_state: "pending",
            record_ids: sorted_ids,
            payload_hash: payload_hash.to_owned(),
            structurally_repairable: false,
            recommended_action: ACTION_REPORTED_MANUAL,
        }));
    }

    if matched == 0 {
        // Nothing committed yet: the daemon would just redo the write on retry.
        return Ok(None);
    }

    // Some records committed. Fully durable iff every original matched AND every
    // synthesized edge id is present (mirrors recover_pending_write_pre_validation).
    let original_ids: BTreeSet<&str> = records.iter().map(GraphRecord::id).collect();
    let mut synthesized_present = true;
    for id in record_ids {
        if original_ids.contains(id.as_str()) {
            continue;
        }
        let present = sink
            .read_back(id)
            .map_err(|error| WriteReceiptRepairError::StoreUnreadable(error.to_string()))?
            .is_some();
        if !present {
            synthesized_present = false;
            break;
        }
    }
    let fully_durable = matched == records.len() && synthesized_present;

    Ok(Some(WriteReceiptAnomaly {
        class: WriteReceiptAnomalyClass::PartialCommitted,
        idempotency_key: key.to_owned(),
        receipt_state: "pending",
        record_ids: sorted_ids,
        payload_hash: payload_hash.to_owned(),
        structurally_repairable: fully_durable,
        recommended_action: if fully_durable {
            ACTION_FINALIZE_PARTIAL
        } else {
            ACTION_REPORTED_MANUAL
        },
    }))
}

/// Classifies every entry in a receipt file against an open store sink.
fn classify_all_receipts(
    file: &IdempotencyFile,
    sink: &EmbeddedAletheiaSink,
) -> std::result::Result<Vec<WriteReceiptAnomaly>, WriteReceiptRepairError> {
    let mut anomalies = Vec::new();
    for (key, entry) in &file.entries {
        if let IdempotencyEntry::Pending {
            payload_hash,
            record_ids,
            records,
        } = entry
            && let Some(anomaly) =
                classify_pending_receipt(key, payload_hash, record_ids, records, sink)?
        {
            anomalies.push(anomaly);
        }
    }
    anomalies.sort_by(|a, b| {
        a.class
            .sort_rank()
            .cmp(&b.class.sort_rank())
            .then_with(|| a.idempotency_key.cmp(&b.idempotency_key))
    });
    Ok(anomalies)
}

/// True when a receipt file needs store inspection (has any pending entry).
fn file_has_pending(file: &IdempotencyFile) -> bool {
    file.entries
        .values()
        .any(|entry| matches!(entry, IdempotencyEntry::Pending { .. }))
}

/// Builds a [`WriteReceiptScan`] from an already-read file plus a store view.
///
/// `open_sink` is invoked only when the file has at least one pending entry.
fn build_receipt_scan(
    data_dir_present: bool,
    idempotency_file_present: bool,
    file: Option<&IdempotencyFile>,
    open_sink: impl FnOnce() -> std::result::Result<EmbeddedAletheiaSink, WriteReceiptRepairError>,
) -> std::result::Result<WriteReceiptScan, WriteReceiptRepairError> {
    let (total_receipts, anomalies) = match file {
        Some(file) => {
            let total = file.entries.len();
            let anomalies = if file_has_pending(file) {
                let sink = open_sink()?;
                classify_all_receipts(file, &sink)?
            } else {
                Vec::new()
            };
            (total, anomalies)
        }
        None => (0, Vec::new()),
    };
    Ok(WriteReceiptScan {
        data_dir_present,
        idempotency_file_present,
        total_receipts,
        anomalies,
    })
}

/// Scans a store's write-receipt (idempotency) file for anomalies. READ-ONLY.
///
/// Never takes the store lease. A missing data directory or a missing idempotency
/// file is a successful typed result (see the `*_present` flags), not an error.
/// When any pending receipt is present, the store is inspected through a throwaway
/// read-only copy so the original store bytes are never touched.
///
/// # Errors
///
/// Returns [`WriteReceiptRepairError::IdempotencyFileUnreadable`] when the file
/// exists but cannot be read or parsed, or [`WriteReceiptRepairError::StoreUnreadable`]
/// when the store copy cannot be opened or inspected.
pub fn scan_write_receipts(
    data_dir: &Path,
) -> std::result::Result<WriteReceiptScan, WriteReceiptRepairError> {
    let data_dir_present = data_dir.exists();
    if !data_dir_present {
        return Ok(WriteReceiptScan {
            data_dir_present: false,
            idempotency_file_present: false,
            total_receipts: 0,
            anomalies: Vec::new(),
        });
    }
    let path = idempotency_file_path(data_dir);
    let file = read_idempotency_file_direct(&path)?;
    let idempotency_file_present = file.is_some();

    let (total_receipts, anomalies) = match file.as_ref() {
        Some(file) => {
            let total = file.entries.len();
            let anomalies = if file_has_pending(file) {
                // Inspect the store through a throwaway read-only copy so the
                // original store bytes are never touched. The tempdir guard is
                // held across classification, then dropped (no leak).
                let temp = crate::adapters::read_copy::ReadCopyDir::claim(data_dir)
                    .map_err(|error| WriteReceiptRepairError::StoreUnreadable(error.to_string()))?;
                let copy_root = temp.path().join("store");
                crate::adapters::read_copy::copy_store_tree(data_dir, &copy_root)
                    .map_err(|error| WriteReceiptRepairError::StoreUnreadable(error.to_string()))?;
                let sink = EmbeddedAletheiaSink::open_private_copy(&copy_root)
                    .map_err(|error| WriteReceiptRepairError::StoreUnreadable(error.to_string()))?;
                classify_all_receipts(file, &sink)?
            } else {
                Vec::new()
            };
            (total, anomalies)
        }
        None => (0, Vec::new()),
    };

    Ok(WriteReceiptScan {
        data_dir_present: true,
        idempotency_file_present,
        total_receipts,
        anomalies,
    })
}

/// Builds the finalized `Committed` entry for a fully-durable pending receipt,
/// mirroring `recover_pending_write`'s success tail.
fn finalized_entry(payload_hash: &str, record_ids: &[String]) -> IdempotencyEntry {
    IdempotencyEntry::Committed {
        payload_hash: payload_hash.to_owned(),
        response: DaemonIngestResponse {
            attempted: record_ids.len(),
            succeeded: record_ids.len(),
            failed: 0,
            failures: Vec::new(),
            record_ids: record_ids.to_vec(),
            idempotent: false,
            // A finalized receipt describes an already-durable write: nothing
            // new is written when it is served (issue #130).
            inserted: 0,
            unchanged: record_ids.len(),
        },
        // The daemon dates it at its next start. A time here would make the
        // `after_hash` of a repair differ between two runs.
        committed_at_unix_ms: None,
    }
}

/// Builds the de-duplicated `Pending` entry for a byte-identical-duplicate receipt.
fn deduplicated_entry(
    payload_hash: &str,
    record_ids: &[String],
    records: &[GraphRecord],
) -> IdempotencyEntry {
    let mut seen = BTreeSet::new();
    let mut new_records = Vec::new();
    let mut dropped_ids = Vec::new();
    for record in records {
        if seen.insert(recovery_key(record)) {
            new_records.push(record.clone());
        } else {
            dropped_ids.push(record.id().to_owned());
        }
    }
    let mut new_record_ids = record_ids.to_vec();
    for id in dropped_ids {
        if let Some(pos) = new_record_ids.iter().position(|existing| existing == &id) {
            new_record_ids.remove(pos);
        }
    }
    IdempotencyEntry::Pending {
        payload_hash: payload_hash.to_owned(),
        record_ids: new_record_ids,
        records: new_records,
    }
}

/// Refuses when an active owner (live, or crashed/stale) holds the store.
fn refuse_if_store_owned(data_dir: &Path) -> std::result::Result<(), WriteReceiptRepairError> {
    if let Some(msg) = crate::repair::embedded_open_repair_gate(data_dir) {
        return Err(WriteReceiptRepairError::StoreContended { holder: msg });
    }
    Ok(())
}

/// The stable skipped-reason for a non-repairable anomaly class.
const fn manual_skip_reason(class: WriteReceiptAnomalyClass) -> &'static str {
    match class {
        WriteReceiptAnomalyClass::ConflictingCommitted => "conflicting_committed_manual_repair",
        WriteReceiptAnomalyClass::DuplicateRecordIds => "ambiguous_duplicate_content",
        WriteReceiptAnomalyClass::PartialCommitted => "partial_records_not_all_committed",
    }
}

/// Applies the provably-safe repair for each detected anomaly (or projects the
/// dry-run outcome when `confirm` is false). The caller must already hold the
/// exclusive store lease. Returns the outcomes and whether the file was mutated.
fn apply_receipt_repairs(
    data_dir: &Path,
    anomalies: &[WriteReceiptAnomaly],
    confirm: bool,
) -> std::result::Result<(Vec<WriteReceiptRepairOutcome>, bool), WriteReceiptRepairError> {
    let mut outcomes = Vec::new();
    let mut mutated = false;
    if anomalies.is_empty() {
        return Ok((outcomes, mutated));
    }

    // Reload the receipt file to mutate it through the durable write path.
    let path = idempotency_file_path(data_dir);
    let file = read_idempotency_file_direct(&path)?.unwrap_or_default();
    let mut store = IdempotencyStore::load(path)
        .map_err(|error| WriteReceiptRepairError::Persist(error.to_string()))?;

    for anomaly in anomalies {
        let Some(entry) = file.entries.get(&anomaly.idempotency_key) else {
            continue;
        };
        let before_hash = receipt_entry_hash(entry);
        let IdempotencyEntry::Pending {
            payload_hash,
            record_ids,
            records,
        } = entry
        else {
            continue;
        };

        if !anomaly.structurally_repairable {
            outcomes.push(WriteReceiptRepairOutcome {
                idempotency_key: anomaly.idempotency_key.clone(),
                class: anomaly.class,
                action: ACTION_REPORTED_MANUAL,
                applied: false,
                before_hash,
                after_hash: None,
                skipped_reason: Some(manual_skip_reason(anomaly.class)),
            });
            continue;
        }

        let (action, new_entry) = match anomaly.class {
            WriteReceiptAnomalyClass::DuplicateRecordIds => (
                ACTION_DROP_DUPLICATE,
                deduplicated_entry(payload_hash, record_ids, records),
            ),
            WriteReceiptAnomalyClass::PartialCommitted => (
                ACTION_FINALIZE_PARTIAL,
                finalized_entry(payload_hash, record_ids),
            ),
            // Conflicting is never structurally_repairable, handled above.
            WriteReceiptAnomalyClass::ConflictingCommitted => continue,
        };
        let after_hash = receipt_entry_hash(&new_entry);

        let (applied, skipped_reason) = if confirm {
            store
                .set_entry_durably(anomaly.idempotency_key.clone(), new_entry)
                .map_err(|error| WriteReceiptRepairError::Persist(error.to_string()))?;
            mutated = true;
            (true, None)
        } else {
            (false, Some("dry_run"))
        };
        outcomes.push(WriteReceiptRepairOutcome {
            idempotency_key: anomaly.idempotency_key.clone(),
            class: anomaly.class,
            action,
            applied,
            before_hash,
            after_hash: Some(after_hash),
            skipped_reason,
        });
    }

    Ok((outcomes, mutated))
}

/// Repairs write-receipt anomalies. LEASE-AWARE.
///
/// Refuses (returns [`WriteReceiptRepairError::StoreContended`]) before any
/// mutation when a live daemon/embedded peer holds the lease, or when stale
/// non-stopped daemon metadata indicates a crashed holder. Holds the exclusive
/// store lease for the whole mutate window (released on return). With
/// `confirm=false` this is a dry-run that mutates nothing; with `confirm=true`
/// it applies only the provably-safe structural subset and re-scans into
/// `post_scan`.
///
/// The repair is idempotent-convergent: exactly one provably-safe action is
/// applied per anomaly detected in the before-scan. De-duplicating a byte-identical
/// duplicate can leave a now-finalizable partial receipt, which a subsequent pass
/// finalizes; repeated passes converge to a clean store.
///
/// # Errors
///
/// Returns [`WriteReceiptRepairError`] on contention, an unreadable receipt file,
/// an unreadable store, or a persistence failure.
pub fn repair_write_receipts(
    data_dir: &Path,
    opts: &WriteReceiptRepairOptions,
) -> std::result::Result<WriteReceiptRepairReport, WriteReceiptRepairError> {
    if !data_dir.exists() {
        return Err(WriteReceiptRepairError::DataDirMissing);
    }

    // Gate 1: crashed/stale holder. Gate 2: live holder (the lease itself).
    refuse_if_store_owned(data_dir)?;
    let Some(_lease) = StoreLease::try_acquire(data_dir)
        .map_err(|error| WriteReceiptRepairError::StoreUnreadable(error.to_string()))?
    else {
        let holder = live_daemon_holder_hint(data_dir)
            .unwrap_or_else(|| "an active embedded store lease holder".to_owned());
        return Err(WriteReceiptRepairError::StoreContended { holder });
    };
    // `_lease` holds the exclusive lease for the whole window.

    // Before-scan against the LIVE store (safe: we hold the exclusive lease).
    let before = scan_under_held_lease(data_dir)?;

    let (outcomes, mutated) = apply_receipt_repairs(data_dir, &before.anomalies, opts.confirm)?;

    let post_scan = if mutated {
        Some(scan_under_held_lease(data_dir)?)
    } else {
        None
    };

    Ok(WriteReceiptRepairReport {
        scan: before,
        outcomes,
        mutated,
        post_scan,
    })
}

/// Scans receipts while the caller already holds the exclusive store lease.
///
/// Inspects the LIVE store via `open_unleased` (no second lease acquisition),
/// which is safe precisely because the caller holds the exclusive lease.
fn scan_under_held_lease(
    data_dir: &Path,
) -> std::result::Result<WriteReceiptScan, WriteReceiptRepairError> {
    let path = idempotency_file_path(data_dir);
    let file = read_idempotency_file_direct(&path)?;
    let idempotency_file_present = file.is_some();
    build_receipt_scan(true, idempotency_file_present, file.as_ref(), || {
        EmbeddedAletheiaSink::open_unleased(data_dir)
            .map_err(|error| WriteReceiptRepairError::StoreUnreadable(error.to_string()))
    })
}

fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    let response = match read_http_request(&mut stream, &state.tokens) {
        Ok(request) => handle_request(&request, &state),
        Err(error) if error.to_string() == "request body too large" => {
            HttpResponse::error(ApiError::payload_too_large())
        }
        Err(error) => HttpResponse::error(ApiError::bad_request(error.to_string())),
    };
    let _ = write_http_response(&mut stream, &response);
    drop(state);
}

/// Top-level request entry point. Dispatches the request and then folds any
/// error response into the operational error-code counters surfaced by
/// `GET /v1/status` (issue #61). Counting happens here — after the response is
/// rendered — so every synchronous request-path error of the tracked classes
/// (`query_timeout`, `unauthorized`, `unknown_schema_version`) is observed
/// exactly once regardless of which construction site produced it. `queue_full`
/// is intentionally NOT counted here; it is owned by `enqueue_write` (which also
/// sees background job-path rejections that never return through this path).
fn handle_request(request: &HttpRequest, state: &ServerState) -> HttpResponse {
    let response = dispatch_request(request, state);
    if let Some(code) = response.body["error"]["code"].as_str() {
        state.error_counters.observe_response_code(code);
    }
    response
}

fn dispatch_request(request: &HttpRequest, state: &ServerState) -> HttpResponse {
    if request.method == "GET" && request.path == "/v1/health" {
        return HttpResponse::json(
            200,
            json!({
                "api_version": "v1",
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "data_dir": state.store_identity.as_str(),
            }),
        );
    }
    // Authentication is verdict-based (issue #70): a superseded token past the
    // cutover window is rejected with `token_rotated` so the client can
    // re-read `egregored.json` and retry once, instead of the opaque
    // `unauthorized` a never-issued bearer gets.
    match authorize_request(request, &state.tokens) {
        AuthVerdict::Authorized => {}
        AuthVerdict::Superseded => return HttpResponse::error(ApiError::token_rotated()),
        AuthVerdict::Denied => return HttpResponse::error(ApiError::unauthorized()),
    }
    // Shutdown is handled before the gate so concurrent/retried stop calls
    // succeed even after the flag is set (idempotent drain behavior).
    if request.method == "POST" && request.path == "/v1/admin/shutdown" {
        state.shutdown.store(true, Ordering::SeqCst);
        return HttpResponse::success(None, 200, json!({ "status": "stopping" }));
    }
    if state.shutdown.load(Ordering::SeqCst) {
        return HttpResponse::error(ApiError::shutdown_in_progress());
    }

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/v1/status") => handle_status(state),
        ("GET", "/v1/capabilities") => handle_capabilities(),
        ("POST", "/v1/records/ingest") => handle_ingest(request, state),
        ("POST", "/v1/query") => handle_query(request, state),
        ("POST", "/v1/agents/register") => handle_agent_register(request, state),
        ("POST", "/v1/agents/heartbeat") => handle_agent_heartbeat(request, state),
        ("POST", "/v1/jobs/ingest") => handle_job_ingest(request, state),
        ("POST", "/v1/admin/checkpoint") => handle_checkpoint(state),
        ("GET", "/v1/records") => handle_get_all_records(state),
        #[cfg(feature = "embeddings")]
        ("GET", SEMANTIC_INDEX_PATH) => handle_semantic_index(state),
        _ if request.method == "GET" && request.path.starts_with("/v1/records/") => {
            let record_id = request.path.trim_start_matches("/v1/records/");
            handle_get_record(record_id, state)
        }
        _ if request.method == "GET" && request.path.starts_with("/v1/jobs/") => {
            handle_get_job(&request.path, state)
        }
        _ => HttpResponse::error(ApiError::not_found("unknown daemon endpoint")),
    }
}

fn handle_status(state: &ServerState) -> HttpResponse {
    // Snapshot the job map once (read-only) so the scalar count, the
    // per-state counts, and the oldest-active-job age are all consistent with
    // one another (issue #61). The status handler never mutates daemon state.
    let (jobs, jobs_by_state, oldest_active_job) = match state.jobs.lock() {
        Ok(jobs) => {
            let mut queued: u64 = 0;
            let mut running: u64 = 0;
            let mut completed: u64 = 0;
            let mut failed: u64 = 0;
            let mut oldest_active_start: Option<u64> = None;
            for job in jobs.values() {
                let canonical = canonical_job_state(&job.status);
                match canonical {
                    "running" => running += 1,
                    "completed" => completed += 1,
                    "failed" => failed += 1,
                    _ => queued += 1,
                }
                // Oldest active = smallest known creation stamp over queued or
                // running jobs. A `0` stamp means "no known start" and is
                // excluded rather than reported as an unbounded age.
                if job_state_is_active(canonical) && job.created_at_unix_ms > 0 {
                    oldest_active_start = Some(
                        oldest_active_start.map_or(job.created_at_unix_ms, |current| {
                            current.min(job.created_at_unix_ms)
                        }),
                    );
                }
            }
            let jobs_by_state = json!({
                "queued": queued,
                "running": running,
                "completed": completed,
                "failed": failed,
            });
            let oldest_active_job = oldest_active_start.map_or(serde_json::Value::Null, |start| {
                let age_ms = unix_ms_u64().saturating_sub(start);
                json!({ "start_time_unix_ms": start, "age_ms": age_ms })
            });
            (jobs.len(), jobs_by_state, oldest_active_job)
        }
        Err(_) => return HttpResponse::error(ApiError::internal("jobs lock poisoned")),
    };
    let agents = match state.agents.lock() {
        Ok(agents) => agents.len(),
        Err(_) => return HttpResponse::error(ApiError::internal("agents lock poisoned")),
    };
    let idempotency_store_size = match state.idempotency.lock() {
        Ok(store) => store.len(),
        Err(_) => return HttpResponse::error(ApiError::internal("idempotency lock poisoned")),
    };
    // Null unless the daemon runs with `--embed`.
    #[cfg(feature = "embeddings")]
    let code_search = json!(state.code_search.as_ref().map(|search| search.progress()));
    #[cfg(not(feature = "embeddings"))]
    let code_search = serde_json::Value::Null;
    HttpResponse::json(
        200,
        json!({
            "api_version": "v1",
            "status": "running",
            "data_dir": state.store_identity.as_str(),
            "jobs": jobs,
            "agents": agents,
            "idempotency_store_size": idempotency_store_size,
            "jobs_by_state": jobs_by_state,
            "oldest_active_job": oldest_active_job,
            "error_counts": state.error_counters.snapshot_json(),
            "pressure": state.pressure.snapshot_json(),
            "write_stages": state.pressure.timings.snapshot_json(),
            "store_generation": state.snapshots.generation(),
            "token_rotation": state.tokens.status_json(),
            "storage_mode": state.storage_mode.as_str(),
            "key_source": state.key_source.as_deref(),
            "code_search": code_search,
        }),
    )
}

/// When a caller of a snapshot stops waiting: the start of its query and
/// its budget, as `query_sink_read` takes them.
///
/// A snapshot slot is held through a full read of the store, so a caller
/// that finds it held may wait seconds. A query with a budget answers
/// `query_timeout` once the budget is spent, as it does while it waits for
/// the store lock, never after the other read ends.
#[derive(Debug, Clone, Copy)]
struct Deadline {
    started: Instant,
    budget: Option<Duration>,
}

impl Deadline {
    /// A caller with no budget, such as the write path: it waits for good.
    fn none() -> Self {
        Self {
            started: Instant::now(),
            budget: None,
        }
    }

    /// A query that started at `started` with `budget`.
    const fn of_query(started: Instant, budget: Option<Duration>) -> Self {
        Self { started, budget }
    }

    /// Takes `slot`, checking the budget while it waits.
    fn lock<T>(self, slot: &Mutex<T>) -> std::result::Result<MutexGuard<'_, T>, ApiError> {
        if self.budget.is_none() {
            return Ok(slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner));
        }
        loop {
            check_query_budget(self.started, self.budget)?;
            match slot.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(1)),
            }
        }
    }
}

/// The store read lock of the write path.
fn sink_read(
    sink: &RwLock<EmbeddedAletheiaSink>,
) -> std::result::Result<RwLockReadGuard<'_, EmbeddedAletheiaSink>, ApiError> {
    sink.read()
        .map_err(|_| ApiError::internal("embedded sink lock poisoned"))
}

/// What the checks of a new record ask of the store that takes it.
pub trait StoredLookup {
    /// The live record with this ID.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    fn read_back(&self, id: &str) -> crate::adapters::AdapterResult<Option<GraphRecord>>;
    /// Whether the store has seen the record at a commit.
    fn has_commit_observation(&self, id: &str) -> bool;
    /// Whether two repositories have one commit.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    fn repositories_share_a_commit(&self) -> crate::adapters::AdapterResult<bool>;
    /// Each version of these nodes, and the commits.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    fn read_with_commits(
        &self,
        ids: &BTreeSet<String>,
    ) -> crate::adapters::AdapterResult<Vec<GraphRecord>>;
    /// Every record as it was written.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    fn read_all_records_physical(&self) -> crate::adapters::AdapterResult<Vec<GraphRecord>>;
}

impl StoredLookup for EmbeddedAletheiaSink {
    fn read_back(&self, id: &str) -> crate::adapters::AdapterResult<Option<GraphRecord>> {
        Self::read_back(self, id)
    }

    fn has_commit_observation(&self, id: &str) -> bool {
        Self::has_commit_observation(self, id)
    }

    fn repositories_share_a_commit(&self) -> crate::adapters::AdapterResult<bool> {
        Self::repositories_share_a_commit(self)
    }

    fn read_with_commits(
        &self,
        ids: &BTreeSet<String>,
    ) -> crate::adapters::AdapterResult<Vec<GraphRecord>> {
        Self::read_with_commits(self, ids)
    }

    fn read_all_records_physical(&self) -> crate::adapters::AdapterResult<Vec<GraphRecord>> {
        Self::read_all_records_physical(self)
    }
}

/// The stored records for the write path, with a read error as the write
/// path reports it.
fn read_stored_records_for_write(
    sink: &EmbeddedAletheiaSink,
) -> std::result::Result<StoredRecords, ApiError> {
    StoredRecords::read(sink).map_err(|error| ApiError::internal(error.to_string()))
}

/// The stored records for a query verb.
fn read_stored_records_for_query(
    sink: &EmbeddedAletheiaSink,
) -> std::result::Result<StoredRecords, ApiError> {
    StoredRecords::read(sink).map_err(adapter_read_error_to_api)
}

/// Whether validating `record` reads the store records: a retraction, or a
/// node that cites evidence at a commit.
///
/// The records are a full read of the store, so a citation that needs none
/// must not ask for one. The posts and runs that a fleet feeds every few
/// minutes cite artifacts, which have no commit, and each batch read the
/// whole store for them.
fn needs_store_records(record: &GraphRecord, sink: &EmbeddedAletheiaSink) -> bool {
    match record {
        GraphRecord::Node {
            kind: NodeKind::Retraction,
            ..
        } => true,
        GraphRecord::Node {
            evidence_links: Some(links),
            ..
        } => links.iter().any(|link| {
            link.target_record_id
                .as_deref()
                .is_none_or(|id| sink.has_commit_observation(id))
        }),
        GraphRecord::Node { .. } | GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => {
            false
        }
    }
}

/// Whether validating `records` needs every record of the store.
///
/// A target named by its ID needs only its own versions and the commits,
/// which [`StoreRecordsOnce::at_every_commit`] reads. An agent posts a claim
/// about a symbol for each thing it learns, and each one read the whole store.
fn needs_every_store_record(
    records: &[GraphRecord],
    sink: &EmbeddedAletheiaSink,
) -> WriteResult<bool> {
    let names_no_target = |record: &GraphRecord| match record {
        GraphRecord::Node {
            kind: NodeKind::Retraction,
            ..
        } => true,
        GraphRecord::Node {
            evidence_links: Some(links),
            ..
        } => links.iter().any(|link| link.target_record_id.is_none()),
        GraphRecord::Node { .. } | GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => {
            false
        }
    };
    if records.iter().any(names_no_target) {
        return Ok(true);
    }
    Ok(records
        .iter()
        .any(|record| needs_store_records(record, sink))
        && sink
            .repositories_share_a_commit()
            .map_err(|error| ApiError::internal(error.to_string()))?)
}

/// The store records one validation pass checks against, read at most once.
///
/// The write path checked each evidence link against a full read of its
/// own, so a batch of 50 linked posts read the whole store 50 times in the
/// write worker. A pass now shares one read: the snapshot fetched before
/// the pass when it has one, else one read on first use.
struct StoreRecordsOnce<'a> {
    sink: &'a dyn StoredLookup,
    prefetched: Option<Arc<StoredRecords>>,
    read: std::cell::OnceCell<StoredRecords>,
    /// The record IDs that the pass cites and the store saw at a commit.
    cited: BTreeSet<String>,
    /// The versions of `cited`, with the commits.
    cited_read: std::cell::OnceCell<StoredRecords>,
}

impl<'a> StoreRecordsOnce<'a> {
    const fn new(sink: &'a dyn StoredLookup, prefetched: Option<Arc<StoredRecords>>) -> Self {
        Self {
            sink,
            prefetched,
            read: std::cell::OnceCell::new(),
            cited: BTreeSet::new(),
            cited_read: std::cell::OnceCell::new(),
        }
    }

    /// Reads the targets that `records` cite together, not one by one.
    fn citing(mut self, records: &[GraphRecord]) -> Self {
        let links = records.iter().filter_map(|record| match record {
            GraphRecord::Node { evidence_links, .. } => evidence_links.as_deref(),
            GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => None,
        });
        self.cited = links
            .flatten()
            .filter_map(|link| link.target_record_id.as_ref())
            .filter(|id| self.sink.has_commit_observation(id))
            .cloned()
            .collect();
        self
    }

    /// The record `id` at every commit it is live at.
    fn at_every_commit(&self, id: &str) -> WriteResult<Vec<GraphRecord>> {
        let failed = |error: crate::adapters::AdapterError| ApiError::internal(error.to_string());
        let of = |stored: &StoredRecords| stored.at_every_commit(|record| record.id() == id);
        if let Some(all) = self.prefetched.as_deref().or_else(|| self.read.get()) {
            return Ok(of(all));
        }
        let is_cited = self.cited.contains(id);
        if is_cited && let Some(cited) = self.cited_read.get() {
            return Ok(of(cited));
        }
        if self.sink.repositories_share_a_commit().map_err(failed)? {
            return self.get().map(of);
        }
        let read = |ids: &BTreeSet<String>| {
            self.sink
                .read_with_commits(ids)
                .map(StoredRecords::part)
                .map_err(failed)
        };
        if is_cited {
            let cited = read(&self.cited)?;
            Ok(of(self.cited_read.get_or_init(|| cited)))
        } else {
            read(&BTreeSet::from([id.to_owned()])).map(|alone| of(&alone))
        }
    }

    /// The records, read on first use when none were fetched.
    fn get(&self) -> WriteResult<&StoredRecords> {
        if let Some(records) = &self.prefetched {
            return Ok(records);
        }
        if let Some(records) = self.read.get() {
            return Ok(records);
        }
        let read = self.sink.read_all_records_physical();
        let records = read.map_err(|error| ApiError::internal(error.to_string()))?;
        let records = StoredRecords::part(records);
        Ok(self.read.get_or_init(|| records))
    }
}

/// The route that answers whether the store has a semantic vector index.
pub const SEMANTIC_INDEX_PATH: &str = "/v1/semantic-index";

/// `GET /v1/semantic-index`: whether the store has a semantic vector index,
/// without reading a record.
///
/// A client asks before it loads an embedding model. Loading the model costs
/// seconds, and on a host with an empty model cache it downloads the model.
/// A store fed through the daemon never has vectors, so every
/// `semantic_search` on it ends in `missing_semantic_index` anyway.
///
/// - No index: the same `missing_semantic_index` error that
///   `semantic_search` answers, so a client renders one refusal for both.
/// - An index: `200` with `state: "loaded"` and its `dimensions`.
/// - An index on disk that did not load: `200` with `state: "unreadable"`.
///   Its refusal names the identity of the query model, so only the
///   `semantic_search` verb answers it.
#[cfg(feature = "embeddings")]
fn handle_semantic_index(state: &ServerState) -> HttpResponse {
    use crate::embeddings::VectorIndexState;

    let Ok(sink) = state.sink.read() else {
        return HttpResponse::error(ApiError::internal("embedded sink lock poisoned"));
    };
    let index = sink.embedding_index_state();
    drop(sink);
    match index {
        VectorIndexState::Absent => HttpResponse::error(ApiError::missing_semantic_index()),
        VectorIndexState::Loaded { dimensions } => HttpResponse::success(
            None,
            200,
            json!({ "state": "loaded", "dimensions": dimensions }),
        ),
        VectorIndexState::Unreadable { .. } => {
            HttpResponse::success(None, 200, json!({ "state": "unreadable" }))
        }
    }
}

fn handle_get_all_records(state: &ServerState) -> HttpResponse {
    let snapshot_timestamp = chrono::Utc::now().to_rfc3339();
    // Current-view read (issue #231): actively retracted records must not be
    // serialized to any caller of this bulk endpoint (DaemonClient, `eg
    // inspect --daemon`, MCP tools). Their tombstones and retraction events
    // stay in the response, so the retraction itself remains auditable.
    // The snapshot of the last read when no write landed since, so the
    // store lock is held for this read at most once per write.
    match state.snapshots.current_records(
        Deadline::none(),
        || sink_read(&state.sink),
        |sink| PackedRecords::read(sink).map_err(adapter_read_error_to_api),
    ) {
        Ok(packed) => HttpResponse::records(RecordsAnswer {
            packed,
            snapshot_timestamp,
        }),
        Err(error) => HttpResponse::error(error),
    }
}

/// Parses the optional `dangling_citation_policy` ingest payload field
/// (issue #241): `"quarantine"` (default) or `"reject-batch"`.
/// Unknown values are a 400.
fn parse_dangling_citation_policy(
    raw: Option<&str>,
    request_id: &str,
) -> Result<DanglingCitationPolicy, HttpResponse> {
    match raw {
        None => Ok(DanglingCitationPolicy::default()),
        Some("quarantine") => Ok(DanglingCitationPolicy::Quarantine),
        Some("reject-batch") => Ok(DanglingCitationPolicy::RejectBatch),
        Some(other) => Err(HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request(format!(
                "dangling_citation_policy must be 'quarantine' or 'reject-batch'; got '{other}'"
            )),
        )),
    }
}

/// Rejects the batch when any record ID is inconsistent with the ingest
/// domain.
fn ensure_record_ids_match_domain(
    records: &[GraphRecord],
    domain: &str,
    request_id: &str,
) -> Result<(), HttpResponse> {
    if let Some(bad) = records
        .iter()
        .find(|r| !record_id_matches_domain(r.id(), domain))
    {
        return Err(HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request(format!(
                "record '{}' has ID inconsistent with domain '{domain}'",
                bad.id()
            )),
        ));
    }
    Ok(())
}

fn handle_ingest(request: &HttpRequest, state: &ServerState) -> HttpResponse {
    let envelope = match parse_json::<RequestEnvelope>(&request.body) {
        Ok(envelope) => envelope,
        Err(error) => return HttpResponse::error(error),
    };
    let request_id = match non_empty(envelope.request_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => return HttpResponse::error(ApiError::missing_field("request_id")),
    };
    let agent_id = match non_empty(envelope.agent_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("agent_id"));
        }
    };
    if non_empty(envelope.session_id.as_deref()).is_none() {
        return HttpResponse::error_with_id(&request_id, ApiError::missing_field("session_id"));
    }
    let idempotency_key = match non_empty(envelope.idempotency_key.as_deref()) {
        Some(key) => key.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::missing_field("idempotency_key"),
            );
        }
    };
    let domain = match non_empty(envelope.domain.as_deref()) {
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("domain"));
        }
        Some(d)
            if !matches!(
                d,
                "codegraph"
                    | "agent_memory"
                    | "verification"
                    | "artifact"
                    | "project"
                    | "semantic"
                    | "user_context"
                    | "log"
            ) =>
        {
            return HttpResponse::error_with_id(&request_id, ApiError::invalid_domain());
        }
        Some(d) => d.to_owned(),
    };
    match envelope
        .created_at
        .as_deref()
        .and_then(|s| non_empty(Some(s)))
    {
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("created_at"));
        }
        Some(ts) if DateTime::parse_from_rfc3339(ts).is_err() => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::bad_request("created_at must be RFC 3339"),
            );
        }
        _ => {}
    }
    if envelope.payload.is_null() {
        return HttpResponse::error_with_id(&request_id, ApiError::missing_field("payload"));
    }
    let payload = match serde_json::from_value::<IngestPayload>(envelope.payload) {
        Ok(payload) => payload,
        Err(error) => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::bad_request(error.to_string()),
            );
        }
    };
    if let Err(response) = ensure_record_ids_match_domain(&payload.records, &domain, &request_id) {
        return response;
    }
    let scoped_key = scoped_idempotency_key(&agent_id, "records/ingest", &idempotency_key);
    let citation_policy = match parse_dangling_citation_policy(
        payload.dangling_citation_policy.as_deref(),
        &request_id,
    ) {
        Ok(policy) => policy,
        Err(response) => return response,
    };
    let wait = payload.wait();
    match enqueue_write_with_persist(
        state,
        scoped_key,
        payload.records,
        &request_id,
        citation_policy,
        payload.persist_indexes.unwrap_or(true),
        Some(wait),
    ) {
        Ok(response) => HttpResponse::success(Some(&request_id), 200, json!(response)),
        Err(error) => HttpResponse::error_with_id(&request_id, error),
    }
}

fn handle_get_record(record_id: &str, state: &ServerState) -> HttpResponse {
    let Ok(sink) = state.sink.read() else {
        return HttpResponse::error(ApiError::internal("embedded sink lock poisoned"));
    };
    // Current-view lookup (issue #231): records suppressed by an active
    // tombstone — e.g. retracted by `eg forget` — must not be fetchable by
    // handle through the direct-lookup endpoint.
    match sink.read_back_current_until(record_id, None) {
        Ok(record) => HttpResponse::success(None, 200, json!({ "record": record })),
        Err(error) => HttpResponse::error(adapter_read_error_to_api(error)),
    }
}

const DEFAULT_QUERY_MAX_RESULTS: usize = 5_000;
const DEFAULT_QUERY_TIMEOUT_MS: u64 = 5_000;
const DRIFT_TOP_N_DEFAULT: usize = 10;
const DRIFT_TOP_N_MAX: usize = 100;
/// Default and ceiling result counts for the `semantic_search` verb (issue #59).
#[cfg(feature = "embeddings")]
const SEMANTIC_SEARCH_DEFAULT: usize = 10;
#[cfg(feature = "embeddings")]
const SEMANTIC_SEARCH_MAX: usize = 100;

/// Returns the current instant as an RFC3339 timestamp for `result.snapshot`.
fn rfc3339_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Builds the standard verb success result: `{ verb, snapshot, records, page }`.
fn verb_success_result(
    verb: &str,
    snapshot: &str,
    records: &[serde_json::Value],
) -> serde_json::Value {
    let returned = records.len() as u64;
    json!({
        "verb": verb,
        "snapshot": snapshot,
        "records": records,
        "page": {
            "cursor": serde_json::Value::Null,
            "has_more": false,
            "returned": returned
        }
    })
}

/// Reports the pre-truncate pool in a verb result's `page` envelope
/// (issue #121): `total_matches` is the candidate count before the cap
/// narrowed the rows, `applied_limit` the effective cap. Additive — existing
/// `page` consumers are unaffected. The CLI rebuilds each row's completeness
/// stamp from these two fields.
fn verb_result_with_completeness(
    mut result: serde_json::Value,
    total_matches: usize,
    applied_limit: usize,
) -> serde_json::Value {
    if let Some(page) = result.get_mut("page").and_then(|p| p.as_object_mut()) {
        page.insert(
            "total_matches".to_owned(),
            serde_json::Value::from(total_matches as u64),
        );
        page.insert(
            "applied_limit".to_owned(),
            serde_json::Value::from(applied_limit as u64),
        );
    }
    result
}

type StoreTxBounds = Option<(DateTime<chrono::FixedOffset>, DateTime<chrono::FixedOffset>)>;

/// Loads every version of every record for a transaction-time query (issue
/// #66), so a prior store view can be reconstructed.
///
/// Returns the records of `domain`, the RFC 3339 snapshot instant, the
/// store-wide transaction bounds, and the repository index. The bounds and
/// the index come from the *unfiltered* records: transaction-time diagnostics
/// (`before_first_transaction`) stay store-wide and match the CLI `--graph`
/// path even on a mixed-domain store.
fn load_superseded_records_for_verb(
    state: &ServerState,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
) -> std::result::Result<
    (
        Vec<GraphRecord>,
        String,
        StoreTxBounds,
        graph_query::RepositoryIndex,
    ),
    ApiError,
> {
    let snapshot = rfc3339_now();
    let sink = query_sink_read(state, started, budget)?;
    let mut records = sink
        .read_all_records_including_superseded()
        .map_err(adapter_read_error_to_api)?;
    drop(sink);
    // Post-read check: the read itself may have overrun the deadline.
    check_query_budget(started, budget)?;
    let store_tx_bounds = graph_query::store_transaction_bounds(&records);
    let repo_index = graph_query::RepositoryIndex::build(&records);
    records.retain(|record| record_id_matches_domain(record.id(), domain));
    Ok((records, snapshot, store_tx_bounds, repo_index))
}

/// The store at HEAD for a current-state verb, and the RFC 3339 instant of
/// the snapshot.
fn load_current_state(
    state: &ServerState,
    started: Instant,
    budget: Option<Duration>,
) -> std::result::Result<(Arc<CurrentState>, String), ApiError> {
    let snapshot = rfc3339_now();
    let current = state.snapshots.head(
        Deadline::of_query(started, budget),
        || query_sink_read(state, started, budget),
        read_stored_records_for_query,
    )?;
    // Post-read check: the read itself may have overrun the deadline.
    check_query_budget(started, budget)?;
    Ok((current, snapshot))
}

/// The stored records for a verb about past commits, and the RFC 3339
/// instant of the snapshot. The verb rebuilds the commits and records it
/// needs from them.
fn load_stored_records(
    state: &ServerState,
    started: Instant,
    budget: Option<Duration>,
) -> std::result::Result<(Arc<StoredRecords>, String), ApiError> {
    let snapshot = rfc3339_now();
    let (_, stored) = state.snapshots.stored(
        Deadline::of_query(started, budget),
        || query_sink_read(state, started, budget),
        read_stored_records_for_query,
    )?;
    check_query_budget(started, budget)?;
    Ok((stored, snapshot))
}

/// The commits an `at` / `as_of` pin needs rebuilt. A malformed instant
/// needs none: the verb reports it.
fn pinned_commits(
    at: Option<&str>,
    as_of: Option<&str>,
) -> Option<crate::history_delta::CommitFilter> {
    use crate::history_delta::{CommitFilter, unix_seconds};
    match (at, as_of) {
        // Every commit starts with an empty prefix.
        (Some(""), _) => Some(CommitFilter::All),
        (Some(prefix), _) => Some(CommitFilter::Pinned(vec![prefix.to_owned()])),
        (None, Some(instant)) => Some(CommitFilter::AsOf(
            unix_seconds(instant).unwrap_or(i64::MIN),
        )),
        (None, None) => None,
    }
}

/// The kept read a verb with an optional pin answers from: the store at HEAD,
/// or the pinned commits rebuilt from the stored records.
enum VerbCorpus {
    Current(Arc<CurrentState>),
    Pinned(Arc<StoredRecords>, crate::history_delta::CommitFilter),
}

impl VerbCorpus {
    /// The corpus for `pin` (every commit it needs; the store at HEAD when
    /// `None`), and the RFC 3339 instant of the snapshot.
    fn load(
        state: &ServerState,
        started: Instant,
        budget: Option<Duration>,
        pin: Option<crate::history_delta::CommitFilter>,
    ) -> std::result::Result<(Self, String), ApiError> {
        if let Some(commits) = pin {
            let (stored, snapshot) = load_stored_records(state, started, budget)?;
            return Ok((Self::Pinned(stored, commits), snapshot));
        }
        let (current, snapshot) = load_current_state(state, started, budget)?;
        Ok((Self::Current(current), snapshot))
    }

    fn index(&self) -> &graph_query::RepositoryIndex {
        self.stored().index()
    }

    fn stored(&self) -> &StoredRecords {
        match self {
            Self::Current(current) => current.stored(),
            Self::Pinned(stored, _) => stored,
        }
    }

    /// The state at HEAD plus the last version of deleted code, or the pinned
    /// commits.
    fn records(&self) -> Cow<'_, [GraphRecord]> {
        match self {
            Self::Current(current) => Cow::Borrowed(current.records()),
            Self::Pinned(stored, commits) => stored.under(commits.clone()),
        }
    }

    /// One HEAD version per live record, or the pinned commits.
    fn anchored(&self) -> Cow<'_, [GraphRecord]> {
        match self {
            Self::Current(current) => current.anchored().1,
            Self::Pinned(..) => self.records(),
        }
    }
}

/// The records of `domain`, borrowed when that is all of them.
fn in_domain<'a>(records: Cow<'a, [GraphRecord]>, domain: &str) -> Cow<'a, [GraphRecord]> {
    let keep = |record: &GraphRecord| record_id_matches_domain(record.id(), domain);
    if records.iter().all(keep) {
        return records;
    }
    match records {
        Cow::Borrowed(records) => Cow::Owned(records.iter().filter(|r| keep(r)).cloned().collect()),
        Cow::Owned(mut records) => {
            records.retain(keep);
            Cow::Owned(records)
        }
    }
}

// ── Repository scope for query verbs (issue #67) ─────────────────────────────

/// Resolves the optional `params.repo` selector for a query verb.
///
/// Returns the selected repository record ID, or `None` when the request is
/// unscoped. Unknown and ambiguous selectors map to the stable
/// `unknown_repository_selector` / `ambiguous_repository_selector` error codes;
/// ambiguity is never resolved by picking a repository implicitly.
fn resolve_verb_repo_selector(
    params: &serde_json::Value,
    index: &graph_query::RepositoryIndex,
) -> std::result::Result<Option<String>, ApiError> {
    let selector = match params.get("repo") {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(serde_json::Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(ApiError::bad_request_field(
                "params.repo must be a string",
                "params.repo",
            ));
        }
    };
    match index.resolve_selector(selector) {
        Ok(id) => Ok(Some(id.to_owned())),
        Err(graph_query::RepositorySelectorError::Unknown { selector }) => Err(ApiError::new(
            ErrorCode::UnknownRepositorySelector,
            format!("no repository in the store matches selector '{selector}'"),
        )),
        Err(graph_query::RepositorySelectorError::Ambiguous {
            selector,
            candidates,
        }) => {
            let mut error = ApiError::new(
                ErrorCode::AmbiguousRepositorySelector,
                format!(
                    "repository selector '{selector}' matches multiple repositories: {}",
                    candidates.join(", ")
                ),
            );
            // Structured candidates so scripts can retry with an exact
            // repository record ID (issue #67).
            error.candidates = Some(candidates);
            Err(error)
        }
    }
}

/// Adds the `repository_id` / `repository` identity handles to query rows
/// whose `record_id` the index can attribute to a repository (issue #67).
fn attach_repository_fields(rows: &mut [serde_json::Value], index: &graph_query::RepositoryIndex) {
    for row in rows {
        let Some(repo_id) = row
            .get("record_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|id| index.owner_of(id))
            .map(str::to_owned)
        else {
            continue;
        };
        let display = index.display_of(&repo_id).map(str::to_owned);
        if let Some(map) = row.as_object_mut() {
            map.insert("repository_id".to_owned(), json!(repo_id));
            if let Some(display) = display {
                map.insert("repository".to_owned(), json!(display));
            }
        }
    }
}

/// Collects the IDs of tombstoned records in the slice.
fn tombstoned_ids_in(records: &[GraphRecord]) -> BTreeSet<&str> {
    records
        .iter()
        .filter_map(|r| {
            if let GraphRecord::Tombstone { deleted_id, .. } = r {
                Some(deleted_id.as_str())
            } else {
                None
            }
        })
        .collect()
}

/// Builds the `symbol_by_name` response for a transaction-time query (issue #66).
///
/// Reuses [`graph_query::symbol_as_of_transaction_time`] so the daemon row set
/// is byte-equal (after canonical ordering) to `eg query symbol --tx-as-of`.
/// Each row carries the redaction-safe handles required by AC5: record ID,
/// schema version, trust/domain class, valid-time fields, the transaction-time
/// handle, and a citable source handle (`repo_relative_path` + `span`).
#[allow(clippy::too_many_arguments)]
fn symbol_by_name_tx_response(
    request_id: &str,
    name: &str,
    kind_filter: Option<&str>,
    tx_as_of: &str,
    as_of_valid_time: Option<&str>,
    limit: usize,
    records: &[GraphRecord],
    store_tx_bounds: StoreTxBounds,
    snapshot: &str,
    view_handle: &str,
    started: Instant,
    budget: Option<Duration>,
    repo_index: &graph_query::RepositoryIndex,
    selected_repo: Option<&str>,
) -> HttpResponse {
    // Validate the temporal selectors first — before the kind-filter short
    // circuit — so a malformed instant always yields 400 bad_request (attributed
    // to the correct field) rather than a silent 200 no-match for a non-Symbol
    // kind. The field attribution matches the non-tx valid-time handler.
    if let Err(e) = DateTime::parse_from_rfc3339(tx_as_of) {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request_field(
                format!("invalid as_of.transaction_time '{tx_as_of}': {e}"),
                "as_of.transaction_time",
            ),
        );
    }
    if let Some(vt) = as_of_valid_time
        && let Err(e) = DateTime::parse_from_rfc3339(vt)
    {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request_field(
                format!("invalid as_of.valid_time '{vt}': {e}"),
                "as_of.valid_time",
            ),
        );
    }

    // kind_filter only recognises "Symbol" in v1; anything else → empty result.
    if kind_filter.is_some_and(|kf| kf != "Symbol") {
        return HttpResponse::success(
            Some(request_id),
            200,
            json!({
                "verb": "symbol_by_name",
                "snapshot": snapshot,
                "tx_as_of": tx_as_of,
                "records": [],
                "diagnostics": [],
                "page": { "cursor": serde_json::Value::Null, "has_more": false, "returned": 0 },
            }),
        );
    }

    // Repository scope applies to the record set BEFORE temporal resolution,
    // not to the row list afterwards: a forked repository's descendant commits
    // must not drive this repository's removal or supersession logic
    // (issue #67). Store-wide transaction bounds stay global.
    let scoped_records: Vec<GraphRecord> = selected_repo
        .map(|repo| {
            records
                .iter()
                .filter(|r| {
                    matches!(r, GraphRecord::Node { .. })
                        && repo_index.owner_of(r.id()) == Some(repo)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let (effective_records, store_bounds) = if selected_repo.is_some() {
        (
            scoped_records.as_slice(),
            store_tx_bounds.or_else(|| graph_query::store_transaction_bounds(records)),
        )
    } else {
        (records, store_tx_bounds)
    };

    // Timestamps are pre-validated above, so the resolver only errors on
    // genuinely unexpected input; surface it as the transaction-time field.
    let result = match graph_query::symbol_as_of_transaction_time(
        effective_records,
        name,
        tx_as_of,
        as_of_valid_time,
        store_bounds,
    ) {
        Ok(r) => r,
        Err(err) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request_field(err.message, "as_of.transaction_time"),
            );
        }
    };

    let mut rows: Vec<serde_json::Value> = result
        .records
        .iter()
        .filter_map(|r| symbol_node_to_tx_query_json(r))
        .take(limit)
        .collect();
    attach_repository_fields(&mut rows, repo_index);
    // Enforce the timeout after the tx filter/sort/convert phase, mirroring the
    // non-tx symbol path so a slow tx query on a large history store does not
    // return 200 past the caller's budget.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }
    let diagnostics: Vec<serde_json::Value> = result
        .diagnostics
        .iter()
        .map(|d| json!({ "code": d.code, "message": d.message }))
        .collect();
    let returned = rows.len() as u64;

    HttpResponse::success(
        Some(request_id),
        200,
        json!({
            "verb": "symbol_by_name",
            "snapshot": snapshot,
            "tx_as_of": view_handle,
            "records": rows,
            "diagnostics": diagnostics,
            "page": { "cursor": serde_json::Value::Null, "has_more": false, "returned": returned },
        }),
    )
}

/// Like [`symbol_node_to_query_json`] but adds the transaction-time query
/// handles (issue #66 AC5): `domain`, `trust_class`, `valid_time`,
/// `valid_time_source`, and `transaction_time`.
fn symbol_node_to_tx_query_json(record: &GraphRecord) -> Option<serde_json::Value> {
    let mut obj = symbol_node_to_query_json(record)?;
    let GraphRecord::Node {
        kind: NodeKind::Symbol,
        temporal,
        valid_time,
        valid_time_source,
        domain,
        ..
    } = record
    else {
        return None;
    };
    let map = obj.as_object_mut()?;
    let domain_str = domain
        .as_deref()
        .unwrap_or_else(|| crate::schema_version::domain_for_node_kind("Symbol"));
    map.insert("domain".to_owned(), json!(domain_str));
    map.insert("trust_class".to_owned(), json!("source_fact"));
    if let Some(vt) = temporal
        .as_ref()
        .map(|t| t.valid_time.as_str())
        .or(valid_time.as_deref())
    {
        map.insert("valid_time".to_owned(), json!(vt));
    }
    if let Some(vts) = temporal
        .as_ref()
        .and_then(|t| t.valid_time_source.as_deref())
        .or(valid_time_source.as_deref())
    {
        map.insert("valid_time_source".to_owned(), json!(vts));
    }
    if let Some(tt) = graph_query::record_transaction_time(record) {
        map.insert("transaction_time".to_owned(), json!(tt));
    }
    Some(obj)
}

/// Converts a `Symbol` node to the query JSON shape that matches CLI `eg query symbol`.
/// Returns `None` when the record is not a Symbol or has no name.
fn symbol_node_to_query_json(record: &GraphRecord) -> Option<serde_json::Value> {
    let GraphRecord::Node {
        id,
        kind: NodeKind::Symbol,
        schema_version,
        name,
        repo_relative_path,
        span,
        temporal,
        role,
        cfg,
        ..
    } = record
    else {
        return None;
    };
    // Use empty string for unnamed symbols to match non-daemon `eg query file` parity.
    let name_str = name.as_deref().unwrap_or("");
    let mut obj = serde_json::Map::new();
    obj.insert("record_id".to_owned(), json!(id.as_str()));
    obj.insert("schema_version".to_owned(), json!(*schema_version));
    obj.insert("name".to_owned(), json!(name_str));
    obj.insert("kind".to_owned(), json!("Symbol"));
    obj.insert(
        "repo_relative_path".to_owned(),
        json!(repo_relative_path.as_deref()),
    );
    obj.insert("span".to_owned(), json!(span));
    if let Some(t) = temporal {
        obj.insert("git_commit".to_owned(), json!(&t.git_commit));
    }
    // Omitted when the record has none: an unknown role is not `production`.
    // `eg query --daemon --role` filters on this field (issue #711).
    if let Some(role) = role {
        obj.insert("role".to_owned(), json!(role));
    }
    if let Some(cfg) = cfg {
        obj.insert("cfg".to_owned(), json!(cfg));
    }
    Some(serde_json::Value::Object(obj))
}

/// [`symbol_node_to_query_json`] plus the version's `valid_time` handle, for
/// the temporal verbs (`symbol_at_commit`, `symbol_by_name` +
/// `as_of.valid_time`) — the field the CLI `--at` / `--as-of` rows carry
/// (issue #181), and the one a single-answer client needs to tell which
/// identities are in view (ADR 0007 amendment).
fn symbol_version_to_query_json(record: &GraphRecord) -> Option<serde_json::Value> {
    let mut row = symbol_node_to_query_json(record)?;
    if let GraphRecord::Node {
        temporal,
        valid_time,
        ..
    } = record
        && let Some(vt) = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref())
    {
        row["valid_time"] = json!(vt);
    }
    Some(row)
}

/// Converts a `SemanticDrift` node to the query JSON shape that matches CLI `eg query drift`.
/// Resolves target path/name first from a `DriftsFrom` edge, then from
/// `semantic_drift.target_record_id`, and finally from inline node fields.
fn drift_node_to_query_json(
    record: &GraphRecord,
    all_records: &[GraphRecord],
) -> Option<serde_json::Value> {
    let GraphRecord::Node {
        id,
        kind: NodeKind::SemanticDrift,
        schema_version,
        semantic_drift: Some(drift),
        repo_relative_path: drift_path,
        name: drift_name,
        ..
    } = record
    else {
        return None;
    };

    let (resolved_path, resolved_name, resolved_span) = graph_query::resolve_drift_target(
        all_records,
        id,
        drift,
        drift_path.as_deref(),
        drift_name.as_deref(),
    );

    let mut obj = serde_json::Map::new();
    obj.insert("record_id".to_owned(), json!(id.as_str()));
    obj.insert("schema_version".to_owned(), json!(*schema_version));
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
    obj.insert("prior_record_id".to_owned(), json!(&drift.prior_record_id));
    obj.insert(
        "target_record_id".to_owned(),
        json!(&drift.target_record_id),
    );
    obj.insert("score".to_owned(), json!(drift.score));
    obj.insert(
        "selection_threshold".to_owned(),
        json!(drift.selection_threshold),
    );
    obj.insert(
        "selection_basis".to_owned(),
        json!(drift.selection_basis.as_str()),
    );
    obj.insert("metric_kind".to_owned(), json!(drift.metric_kind.as_str()));
    obj.insert(
        "embedding_model_provider".to_owned(),
        json!(&drift.embedding_model.provider),
    );
    obj.insert(
        "embedding_model_name".to_owned(),
        json!(&drift.embedding_model.name),
    );
    obj.insert(
        "embedding_model_version".to_owned(),
        json!(&drift.embedding_model.version),
    );
    obj.insert(
        "embedding_model_dim".to_owned(),
        json!(drift.embedding_model.dim),
    );
    obj.insert(
        "embedding_model_content_hash".to_owned(),
        json!(&drift.embedding_model.content_hash),
    );
    if let Some(p) = resolved_path {
        obj.insert("repo_relative_path".to_owned(), json!(p));
    }
    if let Some(n) = resolved_name {
        obj.insert("name".to_owned(), json!(n));
    }
    obj.insert("span".to_owned(), json!(resolved_span));
    obj.insert("status".to_owned(), json!("drift is a lead, not proof"));
    Some(serde_json::Value::Object(obj))
}

// ── Verb handler: get_records ─────────────────────────────────────────────────

fn handle_verb_get_records(
    request_id: &str,
    params: &serde_json::Value,
    domain: &str,
    limit: usize,
    started: Instant,
    budget: Option<Duration>,
    state: &ServerState,
) -> HttpResponse {
    let record_ids: Vec<String> = match params.get("record_ids") {
        Some(serde_json::Value::Array(arr)) => {
            let mut ids = Vec::with_capacity(arr.len());
            for v in arr {
                match v.as_str() {
                    Some(s) => ids.push(s.to_owned()),
                    None => {
                        return HttpResponse::error_with_id(
                            request_id,
                            ApiError::bad_request("params.record_ids must be an array of strings"),
                        );
                    }
                }
            }
            ids
        }
        Some(_) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request("params.record_ids must be an array"),
            );
        }
        None => vec![],
    };

    let deadline = budget.and_then(|b| started.checked_add(b));
    let mut records: Vec<serde_json::Value> = Vec::new();
    let domain_filtered: Vec<&String> = record_ids
        .iter()
        .filter(|id| record_id_matches_domain(id, domain))
        .collect();

    // Capture snapshot under a brief read lock so it is bound to the store
    // state at the start of the read sequence rather than before any lock.
    let snapshot = {
        let _snap_guard = match query_sink_read(state, started, budget) {
            Ok(g) => g,
            Err(e) => return HttpResponse::error_with_id(request_id, e),
        };
        rfc3339_now()
    };

    for record_id in domain_filtered.iter().take(limit) {
        if let Err(error) = check_query_budget(started, budget) {
            return HttpResponse::error_with_id(request_id, error);
        }
        let result = {
            let sink = match query_sink_read(state, started, budget) {
                Ok(sink) => sink,
                Err(error) => return HttpResponse::error_with_id(request_id, error),
            };
            // Current-view lookup (issue #231): actively tombstoned
            // (retracted) records are suppressed, matching read_all_records.
            sink.read_back_current_until(record_id, deadline)
        };
        match result {
            Ok(Some(record)) => {
                if let Ok(v) = serde_json::to_value(&record) {
                    records.push(v);
                }
            }
            Ok(None) => {}
            Err(AdapterError::TimedOut { .. }) => {
                return HttpResponse::error_with_id(request_id, ApiError::query_timeout());
            }
            Err(error) => {
                return HttpResponse::error_with_id(request_id, adapter_read_error_to_api(error));
            }
        }
        if let Err(error) = check_query_budget(started, budget) {
            return HttpResponse::error_with_id(request_id, error);
        }
    }
    HttpResponse::success(
        Some(request_id),
        200,
        verb_success_result("get_records", &snapshot, &records),
    )
}

// ── Verb handler: symbol_by_name ──────────────────────────────────────────────

/// Reads `params.all_history`: every commit's version instead of the state at
/// HEAD. `pinned` says the request carries an `as_of`, which it contradicts.
fn all_history_param(
    params: &serde_json::Value,
    pinned: bool,
) -> std::result::Result<bool, ApiError> {
    let all_history = match params.get("all_history") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(ApiError::bad_request_field(
                "params.all_history must be a boolean",
                "params.all_history",
            ));
        }
    };
    if all_history && pinned {
        return Err(ApiError::bad_request_field(
            "params.all_history cannot be combined with as_of: as_of answers for one instant",
            "params.all_history",
        ));
    }
    Ok(all_history)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn handle_verb_symbol_by_name(
    request_id: &str,
    params: &serde_json::Value,
    as_of_valid_time: Option<&str>,
    as_of_transaction_time: Option<&str>,
    limit: usize,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
    state: &ServerState,
) -> HttpResponse {
    let name = match params.get("name").and_then(serde_json::Value::as_str) {
        Some(n) => n.to_owned(),
        None => {
            return HttpResponse::error_with_id(request_id, ApiError::missing_field("params.name"));
        }
    };
    let kind_filter = params
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);

    // Transaction-time axis (issue #66): validate the temporal selectors BEFORE
    // reading the store, so a malformed instant returns 400 bad_request without
    // paying for (or timing out on) a full store read. Field attribution matches
    // the non-tx valid-time handler.
    if let Some(tx_as_of) = as_of_transaction_time {
        if let Err(e) = DateTime::parse_from_rfc3339(tx_as_of) {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request_field(
                    format!("invalid as_of.transaction_time '{tx_as_of}': {e}"),
                    "as_of.transaction_time",
                ),
            );
        }
        if let Some(vt) = as_of_valid_time
            && let Err(e) = DateTime::parse_from_rfc3339(vt)
        {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request_field(
                    format!("invalid as_of.valid_time '{vt}': {e}"),
                    "as_of.valid_time",
                ),
            );
        }
    }

    let pinned = as_of_valid_time.is_some() || as_of_transaction_time.is_some();
    let all_history = match all_history_param(params, pinned) {
        Ok(flag) => flag,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };

    // Transaction-time axis (issue #66): when present, dispatch to the shared
    // transaction-time query so the daemon and the CLI fixture produce the same
    // prior-view row set. Honours an optional valid-time axis simultaneously.
    if let Some(tx_as_of) = as_of_transaction_time {
        let (records, snapshot, store_tx_bounds, repo_index) =
            match load_superseded_records_for_verb(state, started, budget, domain) {
                Ok(r) => r,
                Err(e) => return HttpResponse::error_with_id(request_id, e),
            };
        let selected_repo = match resolve_verb_repo_selector(params, &repo_index) {
            Ok(s) => s,
            Err(e) => return HttpResponse::error_with_id(request_id, e),
        };
        return symbol_by_name_tx_response(
            request_id,
            &name,
            kind_filter.as_deref(),
            tx_as_of,
            as_of_valid_time,
            limit,
            &records,
            store_tx_bounds,
            &snapshot,
            tx_as_of,
            started,
            budget,
            &repo_index,
            selected_repo.as_deref(),
        );
    }

    let query = SymbolByName {
        name: &name,
        // kind_filter only recognises "Symbol" in v1; anything else → empty.
        kind_matches: kind_filter.as_deref().is_none_or(|kf| kf == "Symbol"),
        domain,
        limit,
    };
    let answer = if as_of_valid_time.is_some() || all_history {
        load_stored_records(state, started, budget).and_then(|(stored, snapshot)| {
            let repo = resolve_verb_repo_selector(params, stored.index())?;
            let rows = match as_of_valid_time {
                Some(as_of) => query.as_of(&stored, repo.as_deref(), as_of)?,
                None => query.at_every_commit(&stored, repo.as_deref()),
            };
            let mode = if as_of_valid_time.is_some() {
                graph_query::CorpusMode::CommitPinned
            } else {
                graph_query::CorpusMode::Union
            };
            Ok((rows, mode, snapshot))
        })
    } else {
        load_current_state(state, started, budget).and_then(|(current, snapshot)| {
            let repo = resolve_verb_repo_selector(params, current.index())?;
            let (rows, mode) = query.current(&current, repo.as_deref());
            Ok((rows, mode, snapshot))
        })
    };
    let ((rows, total_matches), corpus_mode, snapshot) = match answer {
        Ok(answer) => answer,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    // Enforce timeout after the in-memory filter/sort phase.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    let mut result = verb_result_with_completeness(
        verb_success_result("symbol_by_name", &snapshot, &rows),
        total_matches,
        limit,
    );
    result["corpus_mode"] = json!(corpus_mode.as_str());
    HttpResponse::success(Some(request_id), 200, result)
}

/// The rows of a verb answer after the row limit, and how many there were
/// before it.
type LimitedRows = (Vec<serde_json::Value>, usize);

/// One `symbol_by_name` lookup, over whichever corpus the request asks for.
struct SymbolByName<'a> {
    name: &'a str,
    kind_matches: bool,
    domain: &'a str,
    limit: usize,
}

impl SymbolByName<'_> {
    fn wants(&self, record: &GraphRecord) -> bool {
        self.kind_matches
            && record_id_matches_domain(record.id(), self.domain)
            && matches!(
                record,
                GraphRecord::Node { kind: NodeKind::Symbol, name: Some(name), .. }
                    if name == self.name
            )
    }

    /// The newest version of every same-named identity at or before the
    /// instant, each row carrying its repository identity: neither two
    /// repositories (issue #67) nor two distinct symbols in one repository
    /// (ADR 0007) are ever reduced to an implicit pick. A single-answer client
    /// applies `query::select_single_identity`.
    fn as_of(
        &self,
        stored: &StoredRecords,
        repo: Option<&str>,
        as_of: &str,
    ) -> std::result::Result<LimitedRows, ApiError> {
        let index = stored.index();
        let records = stored.at_every_commit(|record| self.wants(record));
        let mut rows: Vec<serde_json::Value> =
            graph_query::symbols_as_of_valid_time_per_symbol(&records, self.name, as_of)
                .map_err(ApiError::bad_request)?
                .into_iter()
                .filter(|record| repo.is_none_or(|repo| index.owner_of(record.id()) == Some(repo)))
                .filter_map(symbol_version_to_query_json)
                .collect();
        let total = rows.len();
        rows.truncate(self.limit);
        attach_repository_fields(&mut rows, index);
        Ok((rows, total))
    }

    /// One row per commit the symbol is live at (`params.all_history`).
    fn at_every_commit(&self, stored: &StoredRecords, repo: Option<&str>) -> LimitedRows {
        let index = stored.index();
        let evicted = crate::repo_evict::active_eviction_tombstoned_ids(stored.records());
        let records = stored.at_every_commit(|record| self.wants(record));
        let mut rows = self.live_rows(
            &records,
            &tombstoned_ids_in(stored.records()),
            &evicted,
            index,
            repo,
        );
        let total = rows.len();
        sort_and_truncate_symbol_results(&mut rows, self.limit);
        let mut rows = rows.into_iter().map(|(row, _)| row).collect::<Vec<_>>();
        attach_repository_fields(&mut rows, index);
        (rows, total)
    }

    /// The symbols of that name at HEAD, then those the current code no
    /// longer has, each marked `status: "deleted"`: the rows of a plain
    /// `eg query symbol`.
    fn current(
        &self,
        current: &CurrentState,
        repo: Option<&str>,
    ) -> (LimitedRows, graph_query::CorpusMode) {
        let index = current.index();
        let (mode, anchored) = current.anchored();
        let evicted = crate::repo_evict::active_eviction_tombstoned_ids(current.records());
        let mut live = self.live_rows(
            &anchored,
            &tombstoned_ids_in(current.records()),
            &evicted,
            index,
            repo,
        );
        let live_total = live.len();
        // Sort first so that the limit truncates the tail, not an arbitrary
        // prefix, and drops deleted rows before live ones.
        sort_and_truncate_symbol_results(&mut live, self.limit);
        let mut rows = live.into_iter().map(|(row, _)| row).collect::<Vec<_>>();
        attach_repository_fields(&mut rows, index);
        let deleted = self.deleted_rows(current, &anchored, repo, mode);
        let total = live_total + deleted.len();
        rows.extend(deleted.into_iter().take(self.limit - rows.len()));
        ((rows, total), mode)
    }

    fn live_rows(
        &self,
        records: &[GraphRecord],
        deleted: &BTreeSet<&str>,
        evicted: &std::collections::HashSet<String>,
        index: &graph_query::RepositoryIndex,
        repo: Option<&str>,
    ) -> Vec<(serde_json::Value, Option<usize>)> {
        records
            .iter()
            .filter(|record| self.wants(record))
            .filter(|record| match record {
                // A `forget` or refresh tombstone retires the current-state
                // record only; an evicted repository's snapshots go too
                // (issue #472).
                GraphRecord::Node {
                    id, temporal: None, ..
                } => !deleted.contains(id.as_str()),
                _ => !evicted.contains(record.id()),
            })
            .filter(|record| repo.is_none_or(|repo| index.owner_of(record.id()) == Some(repo)))
            .filter_map(|record| {
                let GraphRecord::Node { span, .. } = record else {
                    return None;
                };
                Some((
                    symbol_node_to_query_json(record)?,
                    span.map(|s| s.start_line),
                ))
            })
            .collect()
    }

    fn deleted_rows(
        &self,
        current: &CurrentState,
        anchored: &[GraphRecord],
        repo: Option<&str>,
        mode: graph_query::CorpusMode,
    ) -> Vec<serde_json::Value> {
        let index = current.index();
        let live: BTreeSet<&str> = anchored
            .iter()
            .filter(|record| self.wants(record))
            .map(GraphRecord::id)
            .collect();
        let deleted = graph_query::deleted_symbols_named(
            current.records(),
            current.stored().retired_nodes(),
            self.name,
            index,
            matches!(mode, graph_query::CorpusMode::HeadAnchored),
        );
        let mut rows: Vec<(serde_json::Value, Option<usize>)> = deleted
            .into_iter()
            .filter(|symbol| self.wants(symbol.record) && !live.contains(symbol.record.id()))
            .filter_map(|symbol| {
                let id = symbol.record.id();
                let mut row = symbol_node_to_query_json(symbol.record)?;
                // A refresh retires the containment edges with the symbol, so
                // its owner is found through its recorded parents (issue #585).
                let owner = owner_through_retired_parents(current.stored(), id);
                if repo.is_some() && owner != repo {
                    return None;
                }
                if let Some(owner) = owner {
                    row["repository_id"] = json!(owner);
                    if let Some(display) = index.display_of(owner) {
                        row["repository"] = json!(display);
                    }
                }
                row["status"] = json!("deleted");
                row["deletion"] = json!(symbol.deletion);
                let start_line = match symbol.record {
                    GraphRecord::Node { span, .. } => span.map(|s| s.start_line),
                    _ => None,
                };
                Some((row, start_line))
            })
            .collect();
        // Not cut to the limit here: the caller counts every match first.
        sort_and_truncate_symbol_results(&mut rows, usize::MAX);
        rows.into_iter().map(|(row, _)| row).collect()
    }
}

/// The repository that owns `record_id`, chasing the parents recorded for
/// tombstoned records while the live topology has no owner.
fn owner_through_retired_parents<'a>(
    stored: &'a StoredRecords,
    record_id: &str,
) -> Option<&'a str> {
    // Containment chains are short; the bound only guards a malformed cycle.
    const MAX_PARENT_HOPS: usize = 64;
    let mut anchor = record_id;
    for _ in 0..=MAX_PARENT_HOPS {
        if let Some(owner) = stored.index().owner_of(anchor) {
            return Some(owner);
        }
        anchor = stored.retired_parents().get(anchor)?;
    }
    None
}

// ── Verb handler: symbol_at_commit ────────────────────────────────────────────

/// Whether `repo` owns the node, or an endpoint of the edge.
fn record_touches_repository(
    record: &GraphRecord,
    repo: &str,
    index: &graph_query::RepositoryIndex,
) -> bool {
    match record {
        GraphRecord::Node { id, .. } => index.owner_of(id) == Some(repo),
        GraphRecord::Edge { source, target, .. } => {
            index.owner_of(source) == Some(repo) || index.owner_of(target) == Some(repo)
        }
        GraphRecord::Tombstone { .. } => false,
    }
}

fn handle_verb_symbol_at_commit(
    request_id: &str,
    params: &serde_json::Value,
    limit: usize,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
    state: &ServerState,
) -> HttpResponse {
    let name = match params.get("name").and_then(serde_json::Value::as_str) {
        Some(n) => n.to_owned(),
        None => {
            return HttpResponse::error_with_id(request_id, ApiError::missing_field("params.name"));
        }
    };
    let commit = match params.get("commit").and_then(serde_json::Value::as_str) {
        Some(c) => c.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::missing_field("params.commit"),
            );
        }
    };

    let (stored, snapshot) = match load_stored_records(state, started, budget) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let repo_index = stored.index();
    let selected_repo = match resolve_verb_repo_selector(params, repo_index) {
        Ok(s) => s,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };

    // Check for ambiguous commit prefix. The scan is repository-scoped: a
    // prefix that collides only across the repository boundary is unambiguous
    // within the selected repository (issue #67). Every commit has a stored
    // record of its own (its `Commit` node), so the stored records name them all.
    let matching_commits: BTreeSet<&str> = stored
        .records()
        .iter()
        .filter(|r| record_id_matches_domain(r.id(), domain))
        .filter(|r| {
            selected_repo
                .as_deref()
                .is_none_or(|repo| record_touches_repository(r, repo, repo_index))
        })
        .filter_map(|r| match r {
            GraphRecord::Node {
                temporal: Some(t), ..
            }
            | GraphRecord::Edge {
                temporal: Some(t), ..
            } => {
                if t.git_commit.starts_with(commit.as_str()) {
                    Some(t.git_commit.as_str())
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();

    if matching_commits.len() > 1 {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::new(
                ErrorCode::AmbiguousCommitPrefix,
                format!(
                    "ambiguous commit prefix '{}' matches {} distinct commits",
                    commit,
                    matching_commits.len()
                ),
            ),
        );
    }

    // Enforce timeout after the full-scan ambiguity check.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    // Apply the budget limit: limit=0 means no results are wanted. Every
    // distinct symbol identity at the commit is returned (one row per record
    // ID, repository identity attached): neither two repositories sharing a
    // commit (issue #67) nor two same-named symbols in one repository
    // (ADR 0007) are reduced to an implicit pick.
    let records = stored.at_every_commit(|record| {
        record_id_matches_domain(record.id(), domain)
            && matches!(
                record,
                GraphRecord::Node { kind: NodeKind::Symbol, name: Some(n), .. } if *n == name
            )
    });
    let mut seen_ids: BTreeSet<&str> = BTreeSet::new();
    let mut result_records = graph_query::symbols_at_commit(&records, &name, &commit)
        .into_iter()
        .filter(|r| {
            if let Some(repo) = selected_repo.as_deref()
                && repo_index.owner_of(r.id()) != Some(repo)
            {
                return false;
            }
            seen_ids.insert(r.id())
        })
        .filter_map(symbol_version_to_query_json)
        .take(limit)
        .collect::<Vec<_>>();
    attach_repository_fields(&mut result_records, repo_index);

    // The rebuild above can cross the deadline on a large history.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    HttpResponse::success(
        Some(request_id),
        200,
        verb_success_result("symbol_at_commit", &snapshot, &result_records),
    )
}

// ── Verb handler: resolve_record ────────────────────────────────────────────

/// Serializes one dereferenced record to the citation fields the
/// `resolve_record` verb returns for it.
fn resolve_record_to_query_json(record_id: &str, record: &GraphRecord) -> serde_json::Value {
    let fields = crate::query::resolve::resolved_record_fields(record);
    serde_json::json!({
        "record_id": record_id,
        "kind": fields.kind,
        "name": fields.name,
        "repo_relative_path": fields.repo_relative_path,
        "span": fields.span,
        "git_commit": fields.git_commit,
        "valid_time": fields.valid_time,
    })
}

/// Resolves a cited `codegraph:vN:<suffix>` record-id handle to its live
/// source record with a drift verdict (issue #160), server-side.
///
/// Params: `record_id` (required), `at` (optional commit SHA prefix),
/// `as_of` (optional RFC 3339 valid-time instant). `at` and `as_of` are
/// mutually exclusive. The response `records` array holds exactly one object
/// with the citation fields plus `verdict` (`valid` | `drifted` | `dangling`
/// semantics) and, for `drifted`, `detail`, `current_repo_relative_path`,
/// and `current_span`. A dangling handle answers `dangling_handle` (HTTP
/// 404); a malformed handle `malformed_handle` and a foreign id domain
/// `unsupported_handle_domain` (both HTTP 400); an ambiguous `at` prefix
/// `ambiguous_commit_prefix` (HTTP 400).
#[allow(clippy::too_many_lines)]
fn handle_verb_resolve_record(
    request_id: &str,
    params: &serde_json::Value,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
    state: &ServerState,
) -> HttpResponse {
    use crate::query::resolve as resolve_core;

    let Some(record_id) = params.get("record_id").and_then(serde_json::Value::as_str) else {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::missing_field("params.record_id"),
        );
    };
    let at = params.get("at").and_then(serde_json::Value::as_str);
    let as_of = params.get("as_of").and_then(serde_json::Value::as_str);
    if at.is_some() && as_of.is_some() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::new(
                ErrorCode::BadRequest,
                "params.at and params.as_of are mutually exclusive",
            ),
        );
    }
    match resolve_core::validate_resolve_handle(record_id) {
        Ok(()) => {}
        Err(resolve_core::ResolveHandleError::Malformed) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::new(
                    ErrorCode::MalformedHandle,
                    format!(
                        "malformed record-id handle '{record_id}': expected codegraph:vN:<suffix>"
                    ),
                ),
            );
        }
        Err(resolve_core::ResolveHandleError::UnsupportedDomain) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::new(
                    ErrorCode::UnsupportedHandleDomain,
                    format!(
                        "unsupported handle domain for '{record_id}': this verb resolves codegraph handles only"
                    ),
                ),
            );
        }
    }

    let (at_head, snapshot) = match load_current_state(state, started, budget) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let stored = at_head.stored();
    let current_view = at_head.anchored().1;
    // Every version of the cited record, and the tombstones.
    let records = stored.at_every_commit(|record| {
        record_id_matches_domain(record.id(), domain)
            && (record.id() == record_id || matches!(record, GraphRecord::Tombstone { .. }))
    });
    // An `at` prefix is ambiguous across the store's commits, not only those
    // the cited record is live at. Every commit has a stored record of its own.
    if let Some(commit_prefix) = at {
        let commits = stored
            .records()
            .iter()
            .filter(|record| record_id_matches_domain(record.id(), domain));
        if let Err(message) = resolve_core::unambiguous_commit_prefix(commits, commit_prefix) {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::new(ErrorCode::AmbiguousCommitPrefix, message),
            );
        }
    }
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    // Tombstone sets: ordinary `forget` tombstones keep the issue #231
    // temporal exemption; repository-eviction tombstones suppress everywhere
    // (issue #472). `read_all_records` already drops stale tombstone records,
    // so every tombstone present here is active.
    let deleted = resolve_core::forget_tombstoned_ids(&records);
    let evicted: std::collections::HashSet<String> = records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Tombstone { deleted_id, .. }
                if crate::repo_evict::is_eviction_tombstone(record) =>
            {
                Some(deleted_id.clone())
            }
            _ => None,
        })
        .collect();

    // The pinned record: current view, or the `--at`/`--as-of` snapshot.
    let pinned = if let Some(commit_prefix) = at {
        match resolve_core::find_record_at_commit(&records, record_id, commit_prefix, &evicted) {
            Ok(found) => found,
            Err(message) => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::new(ErrorCode::AmbiguousCommitPrefix, message),
                );
            }
        }
    } else if let Some(as_of_instant) = as_of {
        match resolve_core::find_record_as_of(&records, record_id, as_of_instant, &evicted) {
            Ok(found) => found,
            Err(message) => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::new(ErrorCode::BadRequest, message),
                );
            }
        }
    } else {
        resolve_core::find_current_record(&current_view, record_id, &deleted, &evicted)
    };
    let Some(pinned) = pinned else {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::new(
                ErrorCode::DanglingHandle,
                format!("no record matches handle '{record_id}' in the requested view"),
            ),
        );
    };

    // The verdict: temporal pins compare against the HEAD-anchored current
    // view, exactly like the CLI transport.
    let (verdict, detail, current) = if at.is_some() || as_of.is_some() {
        let current =
            resolve_core::find_current_record(&current_view, record_id, &deleted, &evicted);
        let (verdict, detail) = resolve_core::drift_verdict_for(pinned, current);
        (verdict, detail, current)
    } else {
        (resolve_core::ResolveVerdict::Valid, None, None)
    };

    let mut answer = resolve_record_to_query_json(record_id, pinned);
    answer["verdict"] = serde_json::json!(verdict.as_str());
    if let Some(detail) = detail {
        answer["detail"] = serde_json::json!(detail);
    }
    if verdict == resolve_core::ResolveVerdict::Drifted
        && let Some(current) = current
    {
        let current_fields = resolve_core::resolved_record_fields(current);
        answer["current_repo_relative_path"] = serde_json::json!(current_fields.repo_relative_path);
        answer["current_span"] = serde_json::json!(current_fields.span);
    }

    HttpResponse::success(
        Some(request_id),
        200,
        verb_success_result("resolve_record", &snapshot, &[answer]),
    )
}

// ── Verb handler: file_defines ────────────────────────────────────────────────

/// Collects the symbols defined in `path` as of `as_of_dt`.
/// Returns empty when no `File` node for `path` with `valid_time <= as_of_dt` exists.
/// Deduplicates by `name` for spanned records (history records with the same name
/// are the same logical symbol, even when it moves lines across commits) and by
/// `record_id` for span-absent records to avoid coalescing distinct same-name symbols
/// that have no positional information.
fn file_defines_as_of(
    records: &[GraphRecord],
    path: &str,
    as_of_dt: chrono::DateTime<chrono::FixedOffset>,
    limit: usize,
    repo_index: &graph_query::RepositoryIndex,
    selected_repo: Option<&str>,
) -> LimitedRows {
    if !file_node_exists_as_of(records, path, as_of_dt, repo_index, selected_repo) {
        return (vec![], 0);
    }
    // Key: (repository, name, span_key) where span_key is "" for spanned
    // records (dedup by name so the same logical symbol is collapsed across
    // line-moving commits) or "id:<record_id>" for span-absent records. The
    // repository component keeps same-name/same-path records from different
    // repositories from being merged across the boundary (issue #67).
    #[allow(clippy::type_complexity)]
    let mut best: std::collections::BTreeMap<
        (String, String, String),
        (
            serde_json::Value,
            Option<usize>,
            chrono::DateTime<chrono::FixedOffset>,
        ),
    > = std::collections::BTreeMap::new();
    for r in records {
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            name: node_name,
            repo_relative_path,
            span,
            temporal,
            valid_time,
            ..
        } = r
        else {
            continue;
        };
        if repo_relative_path.as_deref() != Some(path) {
            continue;
        }
        let owner = repo_index.owner_of(id.as_str());
        if let Some(repo) = selected_repo
            && owner != Some(repo)
        {
            continue;
        }
        let vt_str = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref());
        let Some(vt_str) = vt_str else { continue };
        let Ok(vt) = chrono::DateTime::parse_from_rfc3339(vt_str) else {
            continue;
        };
        if vt > as_of_dt {
            continue;
        }
        let Some(name_str) = node_name.as_deref() else {
            continue;
        };
        let Some(json) = symbol_node_to_query_json(r) else {
            continue;
        };
        let line = span.map(|s| s.start_line);
        // For spanned records, dedup by name only: the same logical symbol is
        // coalesced to its most-recent version even when it moves lines across
        // commits (history records with the same name are always the same symbol).
        // For span-absent records, fall back to record_id so distinct same-name
        // symbols without positional info are not incorrectly merged.
        let span_key = line.map_or_else(|| format!("id:{}", id.as_str()), |_| String::new());
        let key = (
            owner.unwrap_or_default().to_owned(),
            name_str.to_owned(),
            span_key,
        );
        let is_better = best.get(&key).is_none_or(|(pv, _, pvt)| {
            vt > *pvt || (vt == *pvt && json["record_id"].as_str() < pv["record_id"].as_str())
        });
        if is_better {
            best.insert(key, (json, line, vt));
        }
    }
    let mut results: Vec<(serde_json::Value, Option<usize>)> =
        best.into_values().map(|(v, l, _)| (v, l)).collect();
    let total = results.len();
    sort_and_truncate_symbol_results(&mut results, limit);
    (results.into_iter().map(|(v, _)| v).collect(), total)
}

/// Returns true when a non-tombstoned `File` node for `path` exists in `records`
/// (within the selected repository when a scope is supplied).
///
/// At HEAD a file is stamped with the HEAD commit, and over every commit any
/// stamped file counts (`stamped_is_live`); in a store that does not know its
/// HEAD a stamped file is a past snapshot, not a live one.
fn live_file_node_exists(
    records: &[GraphRecord],
    path: &str,
    stamped_is_live: bool,
    repo_index: &graph_query::RepositoryIndex,
    selected_repo: Option<&str>,
) -> bool {
    let deleted = tombstoned_ids_in(records);
    records.iter().any(|r| {
        matches!(
            r,
            GraphRecord::Node {
                id,
                kind: NodeKind::File,
                repo_relative_path: Some(p),
                temporal,
                ..
            } if p == path
                && (stamped_is_live || temporal.is_none())
                && !deleted.contains(id.as_str())
                && selected_repo.is_none_or(|repo| repo_index.owner_of(id) == Some(repo))
        )
    })
}

/// Returns true when a `File` node for `path` with `valid_time <= as_of_dt` exists
/// in `records` (within the selected repository when a scope is supplied).
fn file_node_exists_as_of(
    records: &[GraphRecord],
    path: &str,
    as_of_dt: chrono::DateTime<chrono::FixedOffset>,
    repo_index: &graph_query::RepositoryIndex,
    selected_repo: Option<&str>,
) -> bool {
    records.iter().any(|r| {
        let GraphRecord::Node {
            id,
            kind: NodeKind::File,
            repo_relative_path,
            temporal,
            valid_time,
            ..
        } = r
        else {
            return false;
        };
        if repo_relative_path.as_deref() != Some(path) {
            return false;
        }
        if let Some(repo) = selected_repo
            && repo_index.owner_of(id) != Some(repo)
        {
            return false;
        }
        let vt_str = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref());
        vt_str
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|vt| vt <= as_of_dt)
    })
}

/// Collects the symbols defined in `path` (tombstones excluded): one row each at
/// HEAD, or one per commit when `records` holds every commit.
/// Returns empty when no live `File` node exists for `path`, matching non-daemon behaviour.
fn file_defines_listed(
    records: &[GraphRecord],
    path: &str,
    stamped_is_live: bool,
    limit: usize,
    repo_index: &graph_query::RepositoryIndex,
    selected_repo: Option<&str>,
) -> LimitedRows {
    if !live_file_node_exists(records, path, stamped_is_live, repo_index, selected_repo) {
        return (vec![], 0);
    }
    let deleted = tombstoned_ids_in(records);
    let mut results: Vec<(serde_json::Value, Option<usize>)> = records
        .iter()
        .filter_map(|r| {
            let GraphRecord::Node {
                id,
                kind: NodeKind::Symbol,
                repo_relative_path,
                span,
                temporal,
                ..
            } = r
            else {
                return None;
            };
            if repo_relative_path.as_deref() != Some(path) {
                return None;
            }
            if temporal.is_none() && deleted.contains(id.as_str()) {
                return None;
            }
            if let Some(repo) = selected_repo
                && repo_index.owner_of(id) != Some(repo)
            {
                return None;
            }
            let json = symbol_node_to_query_json(r)?;
            let line = span.map(|s| s.start_line);
            Some((json, line))
        })
        .collect();
    // Sort first so that limit truncates the tail, not an arbitrary prefix.
    let total = results.len();
    sort_and_truncate_symbol_results(&mut results, limit);
    (results.into_iter().map(|(v, _)| v).collect(), total)
}

/// Sorts a `(json, start_line)` results list and truncates to `limit`.
fn sort_and_truncate_symbol_results(
    results: &mut Vec<(serde_json::Value, Option<usize>)>,
    limit: usize,
) {
    results.sort_by(|(av, al), (bv, bl)| {
        al.cmp(bl)
            .then_with(|| av["record_id"].as_str().cmp(&bv["record_id"].as_str()))
    });
    results.truncate(limit);
}

/// The kept read a `file_defines` answer borrows from.
enum FileDefinesSource {
    /// Every commit: for an instant (`CommitPinned`) or for all of them
    /// (`Union`).
    Stored(Arc<StoredRecords>, graph_query::CorpusMode),
    Current(Arc<CurrentState>),
}

impl FileDefinesSource {
    /// Reads the store for an instant (`pinned`), for every commit
    /// (`all_history`), or at HEAD, with the snapshot label of the read.
    fn load(
        state: &ServerState,
        started: Instant,
        budget: Option<Duration>,
        pinned: bool,
        all_history: bool,
    ) -> std::result::Result<(Self, String), ApiError> {
        let mode = if all_history {
            graph_query::CorpusMode::Union
        } else if pinned {
            graph_query::CorpusMode::CommitPinned
        } else {
            return load_current_state(state, started, budget)
                .map(|(current, snapshot)| (Self::Current(current), snapshot));
        };
        load_stored_records(state, started, budget)
            .map(|(stored, snapshot)| (Self::Stored(stored, mode), snapshot))
    }

    /// The corpus and the records to list `path` from. A point in time or
    /// `all_history` needs the path's files and symbols at every commit; the
    /// current listing reads the store at HEAD.
    fn corpus(&self, path: &str) -> (graph_query::CorpusMode, Cow<'_, [GraphRecord]>) {
        match self {
            Self::Stored(stored, mode) => {
                let mut records = stored.at_every_commit(|record| {
                    matches!(
                        record,
                        GraphRecord::Node {
                            kind: NodeKind::File | NodeKind::Symbol,
                            repo_relative_path: Some(p),
                            ..
                        } if p == path
                    )
                });
                if matches!(mode, graph_query::CorpusMode::Union) {
                    // As `eg query file --all-history` reads the store: no
                    // tombstoned current record, and nothing at all of an
                    // evicted repository (issue #561).
                    let deleted = tombstoned_ids_in(stored.records());
                    let evicted =
                        crate::repo_evict::active_eviction_tombstoned_ids(stored.records());
                    records.retain(|record| {
                        let current = matches!(record, GraphRecord::Node { temporal: None, .. });
                        let retired = current && deleted.contains(record.id());
                        !retired && !evicted.contains(record.id())
                    });
                }
                (*mode, Cow::Owned(records))
            }
            Self::Current(current) => current.anchored(),
        }
    }

    fn index(&self) -> &graph_query::RepositoryIndex {
        match self {
            Self::Stored(stored, _) => stored.index(),
            Self::Current(current) => current.index(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_verb_file_defines(
    request_id: &str,
    params: &serde_json::Value,
    as_of_valid_time: Option<&str>,
    limit: usize,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
    state: &ServerState,
) -> HttpResponse {
    let path = match params
        .get("repo_relative_path")
        .and_then(serde_json::Value::as_str)
    {
        Some(p) => p.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::missing_field("params.repo_relative_path"),
            );
        }
    };

    // When as_of_valid_time is set, keep the most-recent-per-symbol-name at or
    // before the given instant. Records without valid_time are excluded (they are
    // untimed current-state records, not part of any historical point-in-time view).
    let as_of_dt = match as_of_valid_time {
        Some(as_of) => match chrono::DateTime::parse_from_rfc3339(as_of) {
            Ok(dt) => Some(dt),
            Err(e) => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request(format!("invalid as_of.valid_time: {e}")),
                );
            }
        },
        None => None,
    };
    let all_history = match all_history_param(params, as_of_dt.is_some()) {
        Ok(flag) => flag,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let source = FileDefinesSource::load(state, started, budget, as_of_dt.is_some(), all_history);
    let (source, snapshot) = match source {
        Ok(source) => source,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let repo_index = source.index();
    let (corpus_mode, records) = source.corpus(&path);
    let records = in_domain(records, domain);
    let stamped_is_live = matches!(
        corpus_mode,
        graph_query::CorpusMode::HeadAnchored | graph_query::CorpusMode::Union
    );
    let selected_repo = match resolve_verb_repo_selector(params, repo_index) {
        Ok(s) => s,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let rows_for = |repo: Option<&str>, row_limit: usize| -> LimitedRows {
        as_of_dt.map_or_else(
            || {
                file_defines_listed(
                    &records,
                    &path,
                    stamped_is_live,
                    row_limit,
                    repo_index,
                    repo,
                )
            },
            |dt| file_defines_as_of(&records, &path, dt, row_limit, repo_index, repo),
        )
    };
    let (mut result_records, total_matches) = rows_for(selected_repo.as_deref(), limit);
    attach_repository_fields(&mut result_records, repo_index);

    // A same-path match in another repository is excluded by the scope and
    // reported only through a diagnostic — never mixed into the rows and never
    // silently dropped (issue #67).
    let mut diagnostics: Vec<serde_json::Value> = Vec::new();
    if let Some(repo) = selected_repo.as_deref() {
        let mut excluded_rows = 0_usize;
        let mut excluded_repos: BTreeSet<String> = BTreeSet::new();
        for row in rows_for(None, usize::MAX).0 {
            let owner = row
                .get("record_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| repo_index.owner_of(id));
            if owner != Some(repo) {
                excluded_rows += 1;
                if let Some(other) = owner {
                    excluded_repos.insert(other.to_owned());
                }
            }
        }
        if excluded_rows > 0 {
            diagnostics.push(json!({
                "code": "excluded_other_repositories",
                "repo_relative_path": path,
                "excluded_repository_count": excluded_repos.len(),
                "excluded_row_count": excluded_rows,
            }));
        }
    }

    // Enforce timeout after the in-memory filter/sort phase.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    let mut result = verb_result_with_completeness(
        verb_success_result("file_defines", &snapshot, &result_records),
        total_matches,
        limit,
    );
    result["corpus_mode"] = json!(corpus_mode.as_str());
    if !diagnostics.is_empty() {
        result["diagnostics"] = json!(diagnostics);
    }
    HttpResponse::success(Some(request_id), 200, result)
}

// ── Verb handler: locate ────────────────────────────────────────────────────

/// Positional query: resolve the symbol and evidence at a `file:line`
/// (issue #212).
///
/// Params: `repo_relative_path` (required string), `line` (required positive
/// integer, 1-based), `repo` (optional repository selector, resolved exactly
/// like every other verb), `at` (optional commit prefix), `as_of` (optional
/// RFC3339 instant), `supersession` (optional `"exclude"` /
/// `"include-but-flag"`, default `"exclude"`).
///
/// `at` and `as_of` are mutually exclusive and reuse the same
/// `file_symbols_at_point` machinery as the CLI `--at`/`--as-of` flags, so the
/// temporal + repository-collision contract is identical. The request-level
/// `as_of` selector is not applied: temporal pins are verb params here.
///
/// The result carries the full `query locate` JSON envelope under
/// `result.locate` — the located symbol, its outermost-to-innermost enclosing
/// chain, and the same trust-separated cross-domain bundle as `query context`.
/// The row `limit` is inapplicable (the answer is a single envelope) and is
/// ignored.
///
/// Typed positional failures are returned as `ok:false` bodies carrying the
/// same `error.code` values the CLI prints (`no_match`,
/// `no_enclosing_symbol`, `line_out_of_range`, `ambiguous_repository`, and
/// the temporal codes), plus a human-readable `message`, so CLI clients can
/// re-emit the cold path's machine-readable envelope.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn handle_verb_locate(
    request_id: &str,
    params: &serde_json::Value,
    _limit: usize,
    started: Instant,
    budget: Option<Duration>,
    _domain: &str,
    state: &ServerState,
) -> HttpResponse {
    let path = match params
        .get("repo_relative_path")
        .and_then(serde_json::Value::as_str)
    {
        Some(p) => p.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::missing_field("params.repo_relative_path"),
            );
        }
    };
    let line = match params.get("line").and_then(serde_json::Value::as_u64) {
        Some(n) if n >= 1 => n,
        _ => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request("params.line must be a positive integer (1-based)"),
            );
        }
    };
    let line = usize::try_from(line).unwrap_or(usize::MAX);

    // Optional string params: reject non-string values rather than silently
    // ignoring them.
    let optional_param = |name: &str| -> Result<Option<String>, HttpResponse> {
        match params.get(name) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request(format!("params.{name} must be a string")),
            )),
        }
    };
    let at = match optional_param("at") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let as_of = match optional_param("as_of") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if at.is_some() && as_of.is_some() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request("params.at and params.as_of are mutually exclusive"),
        );
    }
    let supersession = match params.get("supersession") {
        None | Some(serde_json::Value::Null) => crate::temporal_status::SupersessionMode::Exclude,
        Some(v) => {
            match serde_json::from_value::<crate::temporal_status::SupersessionMode>(v.clone()) {
                Ok(mode) => mode,
                Err(_) => {
                    return HttpResponse::error_with_id(
                        request_id,
                        ApiError::bad_request(
                            "params.supersession must be \"exclude\" or \"include-but-flag\"",
                        ),
                    );
                }
            }
        }
    };

    // The locate envelope carries the same cross-domain trust-separated bundle
    // as `eg query context`, so records must be loaded from the whole store —
    // not the domain-filtered slice the single-domain verbs use. Otherwise
    // agent observations and other pathless evidence would silently vanish
    // (the `Selector::ByPath` sidecar bug, issue #212, all over again). The
    // repository index is built over the whole graph, exactly like the CLI.
    let pin = pinned_commits(at.as_deref(), as_of.as_deref());
    let (corpus, snapshot) = match VerbCorpus::load(state, started, budget, pin) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let records = corpus.anchored();
    let index = corpus.index();
    let selected_repo = match resolve_verb_repo_selector(params, index) {
        Ok(s) => s,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };

    // Enforce timeout after the in-memory load phase.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    let envelope = match locate_response_value(
        &records,
        &path,
        line,
        at.as_deref(),
        as_of.as_deref(),
        index,
        selected_repo.as_deref(),
        supersession,
    ) {
        Ok(envelope) => envelope,
        Err((mut error, _exit_code)) => {
            // Translate the CLI's exit-code families to HTTP statuses; the
            // typed `error.code` is preserved verbatim for machine clients.
            let code = error["code"].as_str().unwrap_or("unknown");
            let status = match code {
                "no_match"
                | "no_enclosing_symbol"
                | "line_out_of_range"
                | "missing_commit"
                | "no_commit_at_or_before" => 404,
                _ => 400,
            };
            if error.get("message").is_none() {
                error["message"] = json!(default_locate_error_message(code, &path, line, &error));
            }
            return HttpResponse::json(
                status,
                json!({
                    "ok": false,
                    "request_id": request_id,
                    "error": error,
                }),
            );
        }
    };

    let result = json!({
        "verb": "locate",
        "snapshot": snapshot,
        "locate": envelope,
    });
    HttpResponse::success(Some(request_id), 200, result)
}

/// Human-readable fallback message for a typed locate error that carries no
/// `message` field of its own.
fn default_locate_error_message(
    code: &str,
    path: &str,
    line: usize,
    error: &serde_json::Value,
) -> String {
    match code {
        "no_match" => format!("no symbol found at {path}:{line}"),
        "no_enclosing_symbol" => format!("line {line} of {path} is not inside any symbol"),
        "line_out_of_range" => {
            let max = error["max_known_line"]
                .as_u64()
                .map_or_else(|| "unknown".to_owned(), |m| m.to_string());
            format!("line {line} out of range for {path} (max known line {max})")
        }
        "ambiguous_repository" => format!("multiple repositories contain {path}"),
        _ => format!("locate failed ({code}) at {path}:{line}"),
    }
}

// ── Verb handler: tests_for_symbol (issue #126) ───────────────────────────────

/// The daemon face of `eg query tests <handle>`: walks inbound `CALLS` edges
/// and returns the test symbols that can reach the target.
fn verb_tests_for_symbol(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_tests_for_symbol(
        args.request_id,
        args.params,
        args.limit,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

#[allow(clippy::too_many_lines)] // the verb's error taxonomy, one branch per failure mode
fn handle_verb_tests_for_symbol(
    request_id: &str,
    params: &serde_json::Value,
    limit: usize,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
    state: &ServerState,
) -> HttpResponse {
    let handle = match params.get("handle").and_then(serde_json::Value::as_str) {
        Some(h) => h.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::missing_field("params.handle"),
            );
        }
    };
    let max_depth = match params.get("max_depth") {
        None | Some(serde_json::Value::Null) => 5,
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 => usize::try_from(n).unwrap_or(usize::MAX),
            _ => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request("params.max_depth must be a positive integer"),
                );
            }
        },
    };
    // Optional string params: reject non-string values rather than silently
    // ignoring them (same discipline as `handle_verb_locate`).
    let optional_param = |name: &str| -> Result<Option<String>, HttpResponse> {
        match params.get(name) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request(format!("params.{name} must be a string")),
            )),
        }
    };
    let at = match optional_param("at") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let as_of = match optional_param("as_of") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if at.is_some() && as_of.is_some() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request("params.at and params.as_of are mutually exclusive"),
        );
    }

    let pin = pinned_commits(at.as_deref(), as_of.as_deref());
    let (corpus, snapshot) = match VerbCorpus::load(state, started, budget, pin) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let records = in_domain(corpus.records(), domain);
    let repo_index = corpus.index();
    let selected_repo = match resolve_verb_repo_selector(params, repo_index) {
        Ok(s) => s,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };

    // Enforce timeout after the in-memory load phase.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    match covering_tests_response_value(
        &records,
        &handle,
        repo_index,
        selected_repo.as_deref(),
        max_depth,
        at.as_deref(),
        as_of.as_deref(),
    ) {
        Ok((header, rows)) => {
            let rows: Vec<serde_json::Value> = rows.into_iter().take(limit).collect();
            let mut result = verb_success_result("tests_for_symbol", &snapshot, &rows);
            result["tests"] = header;
            HttpResponse::success(Some(request_id), 200, result)
        }
        Err(failure) => {
            // The shared failure payloads carry the typed code either at top
            // level (`code`) or nested under `error.code`; promote the nested
            // form to the top level so the client's `DaemonQueryRejection`
            // extraction (`error.code`) sees the CLI's typed code verbatim.
            let mut error = failure.payload.clone();
            if error.get("code").is_none()
                && let Some(code) = failure.payload.pointer("/error/code").cloned()
                && let Some(obj) = error.as_object_mut()
            {
                obj.insert("code".to_owned(), code);
            }
            let code = error
                .get("code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let status = match code {
                "no_match"
                | "stale_handle"
                | "empty_history"
                | "missing_commit"
                | "no_commit_at_or_before" => 404,
                _ => 400,
            };
            HttpResponse::json(
                status,
                json!({
                    "ok": false,
                    "request_id": request_id,
                    "error": error,
                }),
            )
        }
    }
}

// ── Verb handler: drift_top_n ─────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn handle_verb_drift_top_n(
    request_id: &str,
    params: &serde_json::Value,
    as_of_valid_time: Option<&str>,
    budget_limit: usize,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
    state: &ServerState,
) -> HttpResponse {
    // Effective limit: min(params.limit capped at DRIFT_TOP_N_MAX, budget_limit).
    // Reject non-integer limit values rather than silently coercing to the default.
    let params_limit = match params.get("limit") {
        None => DRIFT_TOP_N_DEFAULT,
        Some(v) => match v.as_u64() {
            Some(n) => usize::try_from(n).unwrap_or(DRIFT_TOP_N_MAX),
            None => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request("params.limit must be a non-negative integer"),
                );
            }
        },
    }
    .min(DRIFT_TOP_N_MAX);
    let effective_limit = params_limit.min(budget_limit);

    let drift_domain = if domain == "codegraph" {
        "semantic"
    } else {
        domain
    };
    // A drift marker is stored once, never copied per commit.
    let (stored, snapshot) = match load_stored_records(state, started, budget) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let repo_index = stored.index();
    let selected_repo = match resolve_verb_repo_selector(params, repo_index) {
        Ok(s) => s,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let mut records = in_domain(Cow::Borrowed(stored.records()), drift_domain).into_owned();

    // When as_of_valid_time is set, exclude drift records whose valid_time
    // exceeds the given instant. Records without valid_time are current-state
    // records with no temporal stamp; they are excluded from point-in-time queries.
    if let Some(as_of) = as_of_valid_time {
        let as_of_dt = match chrono::DateTime::parse_from_rfc3339(as_of) {
            Ok(dt) => dt,
            Err(e) => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request(format!("invalid as_of.valid_time: {e}")),
                );
            }
        };
        records.retain(|r| match r {
            GraphRecord::Node {
                temporal,
                valid_time,
                ..
            } => {
                let vt_str = temporal
                    .as_ref()
                    .map(|t| t.valid_time.as_str())
                    .or(valid_time.as_deref());
                vt_str
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|vt| vt <= as_of_dt)
            }
            // In an as-of query, keep only edges that have an explicit valid_time
            // at or before as_of_dt.  Untimed current-state edges (temporal: None)
            // are from outside the point-in-time snapshot and must be excluded so
            // drift targets are not resolved using out-of-snapshot metadata.
            GraphRecord::Edge { temporal, .. } => {
                let vt_str = temporal.as_ref().map(|t| t.valid_time.as_str());
                vt_str.is_some_and(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .is_some_and(|vt| vt <= as_of_dt)
                })
            }
            GraphRecord::Tombstone { .. } => true,
        });
    }

    // Rank first, then apply the repository scope, then truncate: the limit
    // must bound the scoped result set, not pre-empt it (issue #67).
    let mut drifts = graph_query::largest_semantic_drifts(&records, usize::MAX);
    if let Some(repo) = selected_repo.as_deref() {
        drifts.retain(|r| repo_index.owner_of(r.id()) == Some(repo));
    }
    // Issue #121: bind the pre-truncate pool size before the cap narrows it —
    // the CLI stamps every row's completeness signal from the page envelope.
    let total_matches = drifts.len();
    drifts.truncate(effective_limit);
    let mut result_records = drifts
        .into_iter()
        .filter_map(|r| drift_node_to_query_json(r, &records))
        .collect::<Vec<_>>();
    attach_repository_fields(&mut result_records, repo_index);

    // Enforce timeout after ranking/materialization CPU phase.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    HttpResponse::success(
        Some(request_id),
        200,
        verb_result_with_completeness(
            verb_success_result("drift_top_n", &snapshot, &result_records),
            total_matches,
            effective_limit,
        ),
    )
}

// ── Verb handler: clone_classes (issue #216) ─────────────────────────────────

/// Groups exact-duplicate Rust symbol bodies into citable clone classes: the
/// daemon face of `eg query clones`. The classes are computed by the shared
/// [`graph_query::clone_classes`] query layer over the store's current-state
/// codegraph records; each class is emitted as one record, and the full
/// report (counts, truncation signal, empty reason) rides along under
/// `result.report` so the CLI daemon transport prints the same envelope as
/// the local `--graph` / `--data-dir` path.
#[allow(clippy::too_many_arguments)]
fn handle_verb_clone_classes(
    request_id: &str,
    params: &serde_json::Value,
    as_of_valid_time: Option<&str>,
    budget_limit: usize,
    started: Instant,
    budget: Option<Duration>,
    domain: &str,
    state: &ServerState,
) -> HttpResponse {
    // Effective limit: min(params.limit capped at CLONES_MAX_LIMIT, budget_limit).
    // Reject non-integer limit values rather than silently coercing to the default.
    let params_limit = match params.get("limit") {
        None => graph_query::CLONES_DEFAULT_LIMIT,
        Some(v) => match v.as_u64() {
            Some(n) => usize::try_from(n).unwrap_or(graph_query::CLONES_MAX_LIMIT),
            None => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request("params.limit must be a non-negative integer"),
                );
            }
        },
    }
    .min(graph_query::CLONES_MAX_LIMIT);
    let effective_limit = params_limit.min(budget_limit);

    // Effective min_size: default 2; reject non-integers and values below 2
    // rather than silently widening or narrowing the class definition.
    let params_min_size = match params.get("min_size") {
        None => graph_query::CLONES_DEFAULT_MIN_SIZE,
        Some(v) => match v.as_u64() {
            Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
            None => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request("params.min_size must be a non-negative integer"),
                );
            }
        },
    };
    if params_min_size < graph_query::CLONES_DEFAULT_MIN_SIZE {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request("params.min_size must be at least 2"),
        );
    }

    let pin = pinned_commits(None, as_of_valid_time);
    let (corpus, snapshot) = match VerbCorpus::load(state, started, budget, pin) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let selected_repo = match resolve_verb_repo_selector(params, corpus.index()) {
        Ok(s) => s,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let mut records = in_domain(corpus.anchored(), domain);

    // Valid-time point-in-time filter, same rule as `drift_top_n`: when the
    // caller pins `as_of.valid_time`, records newer than the instant are
    // excluded from the class computation.
    if let Some(as_of) = as_of_valid_time {
        let as_of_dt = match chrono::DateTime::parse_from_rfc3339(as_of) {
            Ok(dt) => dt,
            Err(e) => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request(format!("invalid as_of.valid_time: {e}")),
                );
            }
        };
        records.to_mut().retain(|r| match r {
            GraphRecord::Node {
                temporal,
                valid_time,
                ..
            } => {
                let vt_str = temporal
                    .as_ref()
                    .map(|t| t.valid_time.as_str())
                    .or(valid_time.as_deref());
                vt_str
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|vt| vt <= as_of_dt)
            }
            GraphRecord::Edge { temporal, .. } => {
                let vt_str = temporal.as_ref().map(|t| t.valid_time.as_str());
                vt_str.is_some_and(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .is_some_and(|vt| vt <= as_of_dt)
                })
            }
            GraphRecord::Tombstone { .. } => true,
        });
    }

    let report = graph_query::clone_classes(
        &records,
        selected_repo.as_deref(),
        params_min_size,
        effective_limit,
    );
    let result_records: Vec<serde_json::Value> = match serde_json::to_value(&report.classes) {
        Ok(serde_json::Value::Array(classes)) => classes,
        Ok(_) | Err(_) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request("clone class serialization failed"),
            );
        }
    };

    // Enforce timeout after the grouping CPU phase.
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    let mut result = verb_success_result("clone_classes", &snapshot, &result_records);
    // The full report (counts, truncation signal, empty reason) rides along so
    // the CLI daemon transport prints the same envelope as the local path.
    result["report"] = serde_json::to_value(&report).unwrap_or(serde_json::Value::Null);
    HttpResponse::success(Some(request_id), 200, result)
}

// ── Verb handler: semantic_search (issue #59) ────────────────────────────────

/// Shapes one embedded semantic match into the daemon query-row JSON.
///
/// Field parity with the embedded `eg query semantic` output contract
/// (`SemanticResult`): `record_id` and `score` are always present; `name`,
/// `repo_relative_path`, and `span` are omitted when absent (the documented
/// absent-span rule). No raw content, summary text, or evidence/verification
/// classification is ever emitted — semantic rows are bounded retrieval leads
/// only (AC2/AC6/AC7).
#[cfg(feature = "embeddings")]
fn semantic_match_to_query_json(m: &crate::adapters::SemanticMatch) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("record_id".to_owned(), json!(m.record_id));
    if let Some(name) = &m.name {
        obj.insert("name".to_owned(), json!(name));
    }
    if let Some(path) = &m.repo_relative_path {
        obj.insert("repo_relative_path".to_owned(), json!(path));
    }
    obj.insert("score".to_owned(), json!(m.score));
    if let Some(span) = &m.span {
        obj.insert("span".to_owned(), json!(span));
    }
    serde_json::Value::Object(obj)
}

/// Parses and validates `params.query_vector` for `semantic_search`.
#[cfg(feature = "embeddings")]
fn parse_semantic_query_vector(
    params: &serde_json::Value,
) -> std::result::Result<Vec<f32>, ApiError> {
    let Some(vector_value) = params.get("query_vector") else {
        return Err(ApiError::missing_field("params.query_vector"));
    };
    let Some(raw) = vector_value.as_array() else {
        return Err(ApiError::bad_request_field(
            "params.query_vector must be an array of numbers",
            "params.query_vector",
        ));
    };
    if raw.is_empty() {
        return Err(ApiError::bad_request_field(
            "params.query_vector must be a non-empty array",
            "params.query_vector",
        ));
    }
    let mut query_vector = Vec::with_capacity(raw.len());
    for entry in raw {
        match entry.as_f64() {
            Some(value) if value.is_finite() => {
                #[allow(clippy::cast_possible_truncation)]
                query_vector.push(value as f32);
            }
            _ => {
                return Err(ApiError::bad_request_field(
                    "params.query_vector must contain only finite numbers",
                    "params.query_vector",
                ));
            }
        }
    }
    Ok(query_vector)
}

/// Where a `semantic_search` request's query-side embedding identity came from.
#[cfg(feature = "embeddings")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryIdentityBasis {
    /// The client declared it in `params.query_identity`.
    Declared,
    /// The client sent none; the daemon assumed the built-in default model at
    /// the query vector's width (the pre-gate behavior, now disclosed).
    AssumedDefault,
}

#[cfg(feature = "embeddings")]
impl QueryIdentityBasis {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::AssumedDefault => "assumed_default",
        }
    }
}

/// Parses the optional `params.query_identity` for `semantic_search`.
///
/// The #104 vector-space gate compares the query embedder's COMPLETE identity
/// (provider, name, version, dim, content hash) with the identity the store
/// recorded at `--embed` time; a dimension check alone lets two different
/// models that share a width produce a confident ranking across incompatible
/// spaces. The daemon loads no model, so the client declares the identity of
/// the embedder that produced `query_vector`. Absent (or `null`), the daemon
/// assumes the built-in default model at the vector's width — what every
/// pre-gate client meant — and discloses that via `query_identity_basis`.
///
/// A declared `dim` that disagrees with the vector's width is a malformed
/// request, never silently trusted either way.
#[cfg(feature = "embeddings")]
fn parse_semantic_query_identity(
    params: &serde_json::Value,
    vector_len: usize,
) -> std::result::Result<(crate::ir::EmbeddingModel, QueryIdentityBasis), ApiError> {
    const FIELD: &str = "params.query_identity";
    let raw = match params.get("query_identity") {
        None | Some(serde_json::Value::Null) => {
            return Ok((
                crate::embeddings::default_embedding_model_identity(vector_len),
                QueryIdentityBasis::AssumedDefault,
            ));
        }
        Some(raw) => raw,
    };
    let identity: crate::ir::EmbeddingModel =
        serde_json::from_value(raw.clone()).map_err(|_| {
            ApiError::bad_request_field(
                "params.query_identity must be an object with string `provider`, `name`, \
                 `version`, `content_hash` and integer `dim`",
                FIELD,
            )
        })?;
    if usize::try_from(identity.dim).ok() != Some(vector_len) {
        return Err(ApiError::bad_request_field(
            format!(
                "params.query_identity.dim ({}) must equal the query_vector length ({vector_len})",
                identity.dim
            ),
            FIELD,
        ));
    }
    Ok((identity, QueryIdentityBasis::Declared))
}

/// Maps a #104 compatibility verdict to the daemon refusal, or `None` when the
/// query may proceed.
///
/// Every refusal carries the embedded lane's own refusal object verbatim in
/// `error.details` (code, message, remedy, and the allow-listed identity
/// fields), so the CLI `--daemon` path and the MCP tool render exactly what
/// `eg query semantic` prints for the same store. The daemon's wire codes keep
/// their meaning: an absent index stays `missing_semantic_index`, and every
/// dimension disagreement stays `incompatible_embedding_dimension` (its
/// details carry the #104 code `embedding_dimension_mismatch`).
#[cfg(feature = "embeddings")]
fn semantic_gate_refusal(verdict: &crate::embeddings::IndexCompatibility) -> Option<ApiError> {
    use crate::embeddings::IndexCompatibility;

    let details = verdict
        .to_error_envelope()
        .and_then(|envelope| envelope.get("error").and_then(|e| e.as_object()).cloned());
    let mut error = match verdict {
        IndexCompatibility::Compatible => return None,
        IndexCompatibility::IndexAbsent => return Some(ApiError::missing_semantic_index()),
        IndexCompatibility::IndexUnreadable { artifacts, .. } => {
            ApiError::unreadable_semantic_index(artifacts)
        }
        IndexCompatibility::DimensionMismatch {
            index_dimensions,
            query_dimensions,
            ..
        } => {
            let mut error =
                ApiError::incompatible_embedding_dimension(*index_dimensions, *query_dimensions);
            // Equal widths reach a dimension refusal only when the recorded
            // identity contradicts the physical index; say so rather than
            // print "N dimensions but expects N".
            if index_dimensions == query_dimensions {
                error.message = verdict.message();
            }
            error
        }
        IndexCompatibility::IdentityUnrecorded { .. } => {
            ApiError::new(ErrorCode::EmbeddingIdentityUnrecorded, verdict.message())
        }
        IndexCompatibility::IdentityAmbiguous { .. } => {
            ApiError::new(ErrorCode::EmbeddingIdentityAmbiguous, verdict.message())
        }
        IndexCompatibility::ModelMismatch { .. } => {
            ApiError::new(ErrorCode::EmbeddingModelMismatch, verdict.message())
        }
    };
    error.details = details.map(Box::new);
    Some(error)
}

/// Parses `params.limit` for `semantic_search` and bounds it by the verb
/// ceiling and the request budget.
#[cfg(feature = "embeddings")]
fn semantic_search_limit(
    params: &serde_json::Value,
    budget_limit: usize,
) -> std::result::Result<usize, ApiError> {
    let params_limit = match params.get("limit") {
        None => SEMANTIC_SEARCH_DEFAULT,
        Some(v) => match v.as_u64() {
            Some(n) => usize::try_from(n).unwrap_or(SEMANTIC_SEARCH_MAX),
            None => {
                return Err(ApiError::bad_request(
                    "params.limit must be a non-negative integer",
                ));
            }
        },
    }
    .min(SEMANTIC_SEARCH_MAX);
    Ok(params_limit.min(budget_limit))
}

/// The validated, store-independent half of a `semantic_search` request.
#[cfg(feature = "embeddings")]
struct SemanticSearchRequest<'a> {
    params: &'a serde_json::Value,
    query_vector: Vec<f32>,
    query_identity: crate::ir::EmbeddingModel,
    identity_basis: QueryIdentityBasis,
    effective_limit: usize,
    started: Instant,
    budget: Option<Duration>,
}

/// Runs a daemon-backed semantic code search over the shared embedded store.
///
/// The caller supplies a query embedding vector (`params.query_vector`) and,
/// optionally, the identity of the embedder that produced it
/// (`params.query_identity`); the daemon performs the same vector similarity
/// search the embedded `eg query semantic` path uses, behind the same #104
/// vector-space gate. No model is loaded daemon-side, no remote embedding
/// service is contacted, and there is no background indexing (issue #59).
/// `as_of.transaction_time` answers as the store knew it at a past instant
/// (see [`semantic_search_as_of`]).
///
/// Stable diagnostics: `missing_semantic_index` (no embedding index),
/// `semantic_index_unreadable` (#489), `incompatible_embedding_dimension`,
/// `embedding_identity_unrecorded`, `embedding_identity_ambiguous`,
/// `embedding_model_mismatch` (#104, each with the embedded lane's refusal
/// object in `error.details`), `semantic_index_absent_as_of` and
/// `temporal_index_coverage_exceeded` (transaction time),
/// `missing_field`/`bad_request` for malformed params, `not_implemented` for
/// `as_of.valid_time`, and `query_timeout` when the budget elapses. A no-match
/// is a successful empty result, never a fallback to direct embedded reads.
#[cfg(feature = "embeddings")]
#[allow(clippy::too_many_arguments)]
fn handle_verb_semantic_search(
    request_id: &str,
    params: &serde_json::Value,
    budget_limit: usize,
    as_of_valid_time: Option<&str>,
    as_of_transaction_time: Option<&str>,
    started: Instant,
    budget: Option<Duration>,
    state: &ServerState,
) -> HttpResponse {
    // Semantic search has no valid-time axis: answering a current-state
    // ranking for a request that named a valid-time instant would be a silent
    // wrong answer, so refuse it outright.
    if as_of_valid_time.is_some() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::new(
                ErrorCode::NotImplemented,
                "as_of.valid_time is not supported for the 'semantic_search' verb; use \
                 as_of.transaction_time to answer as the store knew it at an instant",
            ),
        );
    }
    let query_vector = match parse_semantic_query_vector(params) {
        Ok(v) => v,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let (query_identity, identity_basis) =
        match parse_semantic_query_identity(params, query_vector.len()) {
            Ok(parsed) => parsed,
            Err(e) => return HttpResponse::error_with_id(request_id, e),
        };
    let effective_limit = match semantic_search_limit(params, budget_limit) {
        Ok(limit) => limit,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };
    let request = SemanticSearchRequest {
        params,
        query_vector,
        query_identity,
        identity_basis,
        effective_limit,
        started,
        budget,
    };
    let outcome = as_of_transaction_time.map_or_else(
        || semantic_search_current(&request, state),
        |raw| semantic_search_as_of(&request, raw, state),
    );
    match outcome {
        Ok(result) => HttpResponse::success(Some(request_id), 200, result),
        Err(e) => HttpResponse::error_with_id(request_id, e),
    }
}

/// `semantic_search` over the store as it is now.
#[cfg(feature = "embeddings")]
fn semantic_search_current(
    request: &SemanticSearchRequest<'_>,
    state: &ServerState,
) -> std::result::Result<serde_json::Value, ApiError> {
    let sink = query_sink_read(state, request.started, request.budget)?;
    let snapshot = rfc3339_now();

    // Repository attribution requires the store topology, not just the vector
    // index (issue #67): build the index from the full record set so each
    // retrieval lead carries its repository identity handle and `params.repo`
    // can scope the result set. Selector validation precedes the
    // semantic-index checks so an unknown/ambiguous selector returns its
    // stable diagnostic even on a store ingested without `--embed`.
    // The stored records name every ID, edge and embedding identity; the copies
    // a history rebuild adds change none of them.
    let all_records = sink
        .read_all_records_physical()
        .map_err(adapter_read_error_to_api)?;
    let repo_index = graph_query::RepositoryIndex::build(&all_records);
    let selected_repo = resolve_verb_repo_selector(request.params, &repo_index)?;

    // The #104 vector-space gate, the same verdict the embedded lane computes
    // (absent / unreadable — issue #489 — / dimension / unrecorded /
    // ambiguous / model mismatch), BEFORE any ranking.
    let verdict = crate::embeddings::classify_index_compatibility(
        &sink.embedding_index_state(),
        &crate::embeddings::indexed_identities(&all_records),
        &request.query_identity,
    );
    if let Some(refusal) = semantic_gate_refusal(&verdict) {
        return Err(refusal);
    }

    // Over-fetch the whole index, not just `effective_limit` raw hits: the
    // shared vector index now also embeds agent-memory nodes (issue #91), so a
    // query whose top raw matches are memory would otherwise drop them all and
    // never see the code hits ranked just behind them. Fetching the full pool
    // lets the code-kind filter below recover those code hits; the response
    // limit then bounds the filtered rows. Scoping needs the full pool too.
    let fetch = all_records.len().max(request.effective_limit);
    let matches = sink
        .semantic_search(&request.query_vector, fetch)
        .map_err(adapter_read_error_to_api)?;
    drop(sink);
    semantic_search_answer(
        request,
        &snapshot,
        matches,
        &all_records,
        &repo_index,
        selected_repo.as_deref(),
    )
}

/// Read budget (ms) that a client asks for the answer of a tool. One that
/// reaches most of a large store takes longer than the 5 s default, and it can
/// wait for another one first.
pub const TOOL_ANSWER_BUDGET_MS: u64 = 60_000;

/// The client wait for such an answer. The budget is checked between
/// the steps of the work, so an answer can come some time after it.
const TOOL_ANSWER_CLIENT_TIMEOUT: Duration = Duration::from_secs(90);

/// Read budget (ms) a transaction-time `semantic_search` client asks for.
///
/// The lane copies the store and rebuilds the temporal vector index per
/// query, which can outlast the 5 s default on a large store. Kept below the
/// client's own 30 s operation timeout.
pub const SEMANTIC_AS_OF_BUDGET_MS: u64 = 25_000;

/// `semantic_search` with `as_of.transaction_time`: the store as it knew
/// itself at a past instant on its own commit clock.
///
/// Mirrors `eg query semantic --tx-as-of` step for step. Enabling the
/// temporal vector index persists a sidecar that every later open would
/// rebuild, so it never happens on the served store: under the daemon's read
/// lock (no write in flight) the indexes are persisted and the store is copied
/// into a private, self-reclaiming directory, the lock is released, and the
/// as-of view is opened over the copy. Ranking comes from the temporal
/// index's snapshot at the instant; rows, tombstones, repository attribution,
/// and the recorded #104 identity are all read as of the instant too.
#[cfg(feature = "embeddings")]
#[allow(clippy::too_many_lines)] // One linear refusal ladder, mirroring the CLI's.
fn semantic_search_as_of(
    request: &SemanticSearchRequest<'_>,
    raw_tx_as_of: &str,
    state: &ServerState,
) -> std::result::Result<serde_json::Value, ApiError> {
    use crate::embeddings::IndexCompatibility;

    let Some(as_of) = crate::embeddings::parse_tx_as_of_instant(raw_tx_as_of) else {
        return Err(ApiError::bad_request_field(
            format!(
                "invalid as_of.transaction_time '{}': must be an RFC 3339 instant, e.g. \
                 2026-12-01T00:00:00Z",
                crate::embeddings::bounded_identity_field(raw_tx_as_of)
            ),
            "as_of.transaction_time",
        ));
    };
    // The copy is opened without the store's key material; an encrypted store
    // cannot be read that way, so refuse honestly instead of failing opaquely.
    if state.storage_mode != "plaintext" {
        return Err(ApiError::new(
            ErrorCode::NotImplemented,
            "as_of.transaction_time on 'semantic_search' is not supported for an encrypted \
             store: the transaction-time view is opened over a private copy without key material",
        ));
    }
    let tx_as_of = crate::embeddings::format_tx_as_of(as_of);

    let copy = {
        let sink = query_sink_read(state, request.started, request.budget)?;
        // Persist under the read lock so the copy carries every committed
        // write's index state; no write can start until the lock is released.
        sink.persist_indexes()
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let copy =
            crate::adapters::read_copy::ReadCopyDir::claim(sink.data_dir()).map_err(|error| {
                ApiError::internal(format!("failed to create a temporary store copy: {error}"))
            })?;
        crate::adapters::read_copy::copy_store_tree(sink.data_dir(), &copy.path().join("store"))
            .map_err(|error| {
                ApiError::internal(format!(
                    "failed to copy the store for a transaction-time read: {error}"
                ))
            })?;
        copy
    };
    check_query_budget(request.started, request.budget)?;
    // Declared after `copy` so it is dropped BEFORE the copy is removed.
    let sink = EmbeddedAletheiaSink::open_unleased_as_of(copy.path().join("store"), as_of)
        .map_err(|error| {
            ApiError::internal(format!(
                "failed to open the transaction-time view of the store: {error}"
            ))
        })?;

    // The whole record set AS OF the instant: repository attribution and the
    // recorded embedding-model identity are what the store held then.
    // The stored records name every ID, edge and embedding identity; the copies
    // a history rebuild adds change none of them.
    let all_records = sink
        .read_all_records_physical()
        .map_err(adapter_read_error_to_api)?;
    let repo_index = graph_query::RepositoryIndex::build(&all_records);
    let selected_repo = resolve_verb_repo_selector(request.params, &repo_index)?;

    // The store as it is NOW must carry a loadable vector index: the temporal
    // index is rebuilt on top of it. Absent/unreadable keep their
    // current-state outcomes, since that is what is true of the store.
    let verdict = crate::embeddings::classify_index_compatibility(
        &sink.embedding_index_state(),
        &crate::embeddings::indexed_identities(&all_records),
        &request.query_identity,
    );
    if matches!(
        verdict,
        IndexCompatibility::IndexAbsent | IndexCompatibility::IndexUnreadable { .. }
    ) && let Some(refusal) = semantic_gate_refusal(&verdict)
    {
        return Err(refusal);
    }
    // Nothing was embedded yet at the instant: an honest empty answer, coded
    // distinctly from "this store was never embedded".
    if !sink.view_has_embedded_nodes() {
        return Err(ApiError::new(
            ErrorCode::SemanticIndexAbsentAsOf,
            format!("no results — the store held no embedded nodes as of {tx_as_of}"),
        ));
    }
    // Vector-space gate (#104) against the identity recorded AS OF the
    // instant: a store re-embedded since then answers its past only for the
    // model that built that past.
    if let Some(refusal) = semantic_gate_refusal(&verdict) {
        return Err(refusal);
    }

    let report = sink
        .enable_temporal_embedding_index()
        .map_err(|error| ApiError::internal(error.to_string()))?;
    check_query_budget(request.started, request.budget)?;

    let fetch = all_records.len().max(request.effective_limit);
    let outcome = sink
        .semantic_search_inner(&request.query_vector, fetch)
        .map_err(adapter_read_error_to_api)?;
    // The store held embedded nodes at the instant (checked above), so a
    // temporal index with no vectors there could not reach that far back —
    // never report that as "nothing matched".
    if !outcome.raw_hits {
        let details =
            crate::embeddings::temporal_coverage_exceeded_error(&tx_as_of, report.snapshots);
        let mut error = ApiError::new(
            ErrorCode::TemporalIndexCoverageExceeded,
            format!("the temporal vector index does not reach {tx_as_of}"),
        );
        error.details = details.as_object().cloned().map(Box::new);
        return Err(error);
    }
    drop(sink);
    drop(copy);

    let mut result = semantic_search_answer(
        request,
        &tx_as_of,
        outcome.matches,
        &all_records,
        &repo_index,
        selected_repo.as_deref(),
    )?;
    let disclosure = crate::embeddings::TxAsOfDisclosure::new(as_of, report.snapshots);
    let disclosure = serde_json::to_value(&disclosure).map_err(|error| {
        ApiError::internal(format!("failed to serialize the as-of disclosure: {error}"))
    })?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("tx_as_of".to_owned(), disclosure);
    }
    Ok(result)
}

/// Shapes a ranked match pool into the `semantic_search` verb result: the
/// code-kind and repository filters, the response limit, the rows, and the
/// provenance (#243), confidence (#221), and completeness (#121) envelopes.
#[cfg(feature = "embeddings")]
fn semantic_search_answer(
    request: &SemanticSearchRequest<'_>,
    snapshot: &str,
    mut matches: Vec<crate::adapters::SemanticMatch>,
    all_records: &[GraphRecord],
    repo_index: &graph_query::RepositoryIndex,
    selected_repo: Option<&str>,
) -> std::result::Result<serde_json::Value, ApiError> {
    // Code search must never blend agent-authored memory hits into deterministic
    // code results (issue #91): the shared vector index now also embeds
    // observation-class memory nodes, retrievable only via `semantic_memory`.
    matches.retain(|m| {
        m.kind
            .as_deref()
            .is_some_and(|k| k == "File" || k == "Symbol")
    });
    if let Some(repo) = selected_repo {
        matches.retain(|m| repo_index.owner_of(&m.record_id) == Some(repo));
    }
    // The verdict below covers the pre-truncation pool: bind the count before
    // the response limit narrows the rows.
    let total_candidates = matches.len();
    matches.truncate(request.effective_limit);

    // Enforce timeout after the search CPU phase.
    check_query_budget(request.started, request.budget)?;

    let mut result_records = matches
        .iter()
        .map(semantic_match_to_query_json)
        .collect::<Vec<_>>();
    attach_repository_fields(&mut result_records, repo_index);

    let mut result = verb_success_result("semantic_search", snapshot, &result_records);
    // Issue #121: report the pre-truncate pool and the effective cap in the
    // page envelope so the CLI can stamp each row's completeness signal.
    result = verb_result_with_completeness(result, total_candidates, request.effective_limit);
    // Issue #243: stamp the embedding-provenance envelope on the verb result
    // so CLI (`--daemon`) and MCP consumers get the same answer contract as
    // the embedded lane. The query identity is the one the gate checked —
    // declared by the client, or the disclosed default assumption — and the
    // index identity is read from the same store view that produced the
    // ranking above.
    let provenance = crate::embeddings::embedding_provenance(
        &request.query_identity,
        &crate::embeddings::indexed_identities(all_records),
    );
    // `EmbeddingProvenance` is a plain struct of strings/bools/vecs, so this
    // serialization is infallible in practice; the error arm stays honest
    // rather than silently degrading the answer contract.
    let provenance_value = serde_json::to_value(&provenance).map_err(|error| {
        ApiError::internal(format!("failed to serialize embedding provenance: {error}"))
    })?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("embedding_provenance".to_owned(), provenance_value);
        obj.insert(
            "query_identity_basis".to_owned(),
            json!(request.identity_basis.as_str()),
        );
    }

    // Issue #221: stamp the answer-level confidence verdict on the verb result
    // so non-CLI consumers inherit the same contract as the CLI.
    stamp_semantic_confidence_verdict(&mut result, &matches, total_candidates)?;
    Ok(result)
}

// Issue #221: stamp the answer-level confidence verdict on a semantic_search
// verb result so non-CLI consumers inherit the same contract as the CLI. The
// verdict is a pure function of the ranked score distribution — the matches
// are canonically ordered (score descending), so the first row holds the best
// score of the full filtered pool. An empty pool carries no verdict: the
// empty answer is the CLI's exit-2 no-match path, not an abstention.
fn stamp_semantic_confidence_verdict(
    result: &mut serde_json::Value,
    matches: &[crate::adapters::SemanticMatch],
    total_candidates: usize,
) -> Result<(), ApiError> {
    let Some(best) = matches.first() else {
        return Ok(());
    };
    let verdict = crate::semantic_confidence::SemanticConfidenceVerdict::new(
        crate::semantic_confidence::SemanticConfidence::of_best(best.score),
        best.score,
        total_candidates,
    );
    let verdict_value = serde_json::to_value(&verdict).map_err(|error| {
        ApiError::internal(format!("failed to serialize confidence verdict: {error}"))
    })?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("confidence".to_owned(), verdict_value);
    }
    Ok(())
}

// ── Verb handler: observations_for_symbol (issue #38) ────────────────────────

/// Renders one `source_facts` row, carrying the derived `trust` class so the
/// daemon and `eg query context` label rows identically (issue #114).
fn context_source_fact_to_json(
    record: &GraphRecord,
    trust: &graph_query::TrustIndex<'_>,
) -> serde_json::Value {
    let trust_class = trust.classify(record);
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
        return json!({ "record_id": record.id(), "trust": trust_class.as_str() });
    };
    json!({
        "record_id": id,
        "kind": kind.as_str(),
        "trust": trust_class.as_str(),
        "name": name,
        "repo_relative_path": repo_relative_path,
        "span": span,
        "git_commit": temporal.as_ref().map(|t| t.git_commit.as_str()),
        "valid_time": valid_time.as_deref()
            .or_else(|| temporal.as_ref().map(|t| t.valid_time.as_str())),
        "language": language,
        "symbol_kind": symbol_kind,
    })
}

fn context_observation_to_json(
    record: &GraphRecord,
    trust: &graph_query::TrustIndex<'_>,
) -> serde_json::Value {
    graph_query::context_observation(record, trust)
        .and_then(|obs| serde_json::to_value(&obs).ok())
        .unwrap_or_else(
            || json!({ "record_id": record.id(), "trust": trust.classify(record).as_str() }),
        )
}

/// Renders one agent-authored `Decision` record (issue #191) to JSON,
/// reusing the shared [`graph_query::context_decision`] builder so the
/// daemon lane emits the same row shape as the CLI and MCP lanes.
fn context_decision_to_json(
    record: &GraphRecord,
    records: &[GraphRecord],
    trust: &graph_query::TrustIndex<'_>,
) -> Option<serde_json::Value> {
    graph_query::context_decision(record, records, trust)
        .and_then(|decision| serde_json::to_value(&decision).ok())
}

fn context_linked_item_to_json(
    record: &GraphRecord,
    trust: &graph_query::TrustIndex<'_>,
) -> serde_json::Value {
    graph_query::context_linked_item(record, trust)
        .and_then(|item| serde_json::to_value(&item).ok())
        .unwrap_or_else(
            || json!({ "record_id": record.id(), "trust": trust.classify(record).as_str() }),
        )
}

/// Builds one `drift_history` row from a `SemanticDrift` record (issue #108),
/// matching the field set `eg query context`'s `ContextDrift` emits, given its
/// already-resolved target `(repo_relative_path, name, span)` — the same
/// shape `graph_query::resolve_drift_target`/`resolve_drift_targets` return —
/// so the citation audit's classification of this row matches what actually
/// gets rendered. Callers resolve targets for the whole `drift_history` slice
/// in one batched pass via `graph_query::resolve_drift_targets` (issue #497
/// Codex review: resolving one row at a time made serialization O(D×N),
/// enough to exceed the daemon's query budget on a large drift history)
/// rather than calling `resolve_drift_target` here per row. Returns `None`
/// for a non-drift record, mirroring the CLI's `context_drift` `filter_map` —
/// `ctx.drift_history` only ever contains `SemanticDrift` nodes by
/// construction, but a stub row would otherwise silently diverge from the
/// CLI's shape if that invariant were ever broken.
fn context_drift_to_json(
    record: &GraphRecord,
    resolved: (Option<&str>, Option<&str>, Option<crate::ir::SourceSpan>),
    trust: &graph_query::TrustIndex<'_>,
) -> Option<serde_json::Value> {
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
    Some(serde_json::Value::Object(obj))
}

struct ContextSections {
    source_facts: Vec<serde_json::Value>,
    topology_edges: Vec<serde_json::Value>,
    observations: Vec<serde_json::Value>,
    decisions: Vec<serde_json::Value>,
    project_state: Vec<serde_json::Value>,
    artifacts: Vec<serde_json::Value>,
    verification_evidence: Vec<serde_json::Value>,
    drift_history: Vec<serde_json::Value>,
    unresolved: Vec<serde_json::Value>,
}

fn build_context_sections(
    records: &[GraphRecord],
    ctx: &graph_query::SymbolContext<'_>,
    limit: usize,
    trust: &graph_query::TrustIndex<'_>,
) -> ContextSections {
    let mut rem = limit;

    let source_facts = take_section(&mut rem, ctx.source_facts.iter(), |r| {
        Some(context_source_fact_to_json(r, trust))
    });

    let topology_edges = take_section(
        &mut rem,
        ctx.topology_edges.iter().filter_map(|r| {
            if let GraphRecord::Edge {
                id,
                label,
                source,
                target,
                summary,
                temporal,
                ..
            } = r
            {
                Some(json!({
                    "record_id": id,
                    "trust": trust.classify(r).as_str(),
                    "label": label.as_str(),
                    "source_id": source, "target_id": target, "summary": summary,
                    "git_commit": temporal.as_ref().map(|t| t.git_commit.as_str()),
                    "valid_time": temporal.as_ref().map(|t| t.valid_time.as_str()),
                }))
            } else {
                None
            }
        }),
        Some,
    );

    let observations = take_section(&mut rem, ctx.observations.iter(), |r| {
        Some(context_observation_to_json(r, trust))
    });

    // Section contract (issue #191): decisions surface in their own
    // section and never in `observations`.
    let decisions = take_section(&mut rem, ctx.decisions.iter(), |r| {
        context_decision_to_json(r, records, trust)
    });

    let project_state = take_section(&mut rem, ctx.project_state.iter(), |r| {
        Some(context_linked_item_to_json(r, trust))
    });

    let artifacts = take_section(&mut rem, ctx.artifacts.iter(), |r| {
        Some(context_linked_item_to_json(r, trust))
    });

    let verification_evidence = take_section(&mut rem, ctx.verification_evidence.iter(), |r| {
        Some(context_linked_item_to_json(r, trust))
    });

    let drift_history_records: Vec<&GraphRecord> =
        ctx.drift_history.iter().take(rem).copied().collect();
    let resolved_drift_targets =
        graph_query::resolve_drift_targets(records, &drift_history_records);
    let drift_history = take_section(
        &mut rem,
        drift_history_records.iter().zip(resolved_drift_targets),
        |(r, resolved)| context_drift_to_json(r, resolved, trust),
    );

    let unresolved = take_section(&mut rem, ctx.unresolved.iter(), |u| {
        Some(json!({
            "source_record_id": u.source_record_id,
            "target_handle": u.target_handle,
            "relation": u.relation,
            "target_domain": u.target_domain,
            "verification_status": "unresolved",
        }))
    });

    ContextSections {
        source_facts,
        topology_edges,
        observations,
        decisions,
        project_state,
        artifacts,
        verification_evidence,
        drift_history,
        unresolved,
    }
}

/// Takes up to `*rem` items, maps each to a JSON row, and deducts the
/// produced count from the section budget.
fn take_section<T>(
    rem: &mut usize,
    items: impl Iterator<Item = T>,
    f: impl FnMut(T) -> Option<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let out: Vec<_> = items.take(*rem).filter_map(f).collect();
    *rem = rem.saturating_sub(out.len());
    out
}

fn apply_supersession_json(
    observations: Vec<serde_json::Value>,
    resolver: &crate::temporal_status::TemporalResolver<'_>,
    mode: crate::temporal_status::SupersessionMode,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut filtered = Vec::new();
    let mut excluded = Vec::new();

    for mut obs in observations {
        if let Some(record_id) = obs.get("record_id").and_then(|v| v.as_str()) {
            let (status, superseded_by, contradicted_by) = resolver.resolve_status(record_id);

            let is_superseded = status == "superseded" || status == "cycle";
            let is_contradicted = status == "contradicted";

            if is_superseded || is_contradicted {
                let reason = if is_superseded {
                    "superseded"
                } else {
                    "contradicted"
                };
                match mode {
                    crate::temporal_status::SupersessionMode::Exclude => {
                        // A displaced agent claim is `agent_contradicted` by the
                        // same derivation that produced this branch, so the
                        // diagnostic carries the class as a typed constant --
                        // never recovered from the JSON it was rendered into,
                        // which could silently yield `null` (issue #114).
                        let mut diag = serde_json::json!({
                            "record_id": record_id,
                            "trust": graph_query::TrustClass::AgentContradicted.as_str(),
                            "reason": reason,
                        });
                        if !superseded_by.is_empty() {
                            diag["superseded_by"] =
                                serde_json::to_value(&superseded_by).unwrap_or_default();
                        }
                        if !contradicted_by.is_empty() {
                            diag["contradicted_by"] =
                                serde_json::to_value(&contradicted_by).unwrap_or_default();
                        }
                        excluded.push(diag);
                    }
                    crate::temporal_status::SupersessionMode::IncludeButFlag => {
                        obs["temporal_status"] = serde_json::Value::String(status.to_string());
                        if !superseded_by.is_empty() {
                            obs["superseded_by"] =
                                serde_json::to_value(&superseded_by).unwrap_or_default();
                        }
                        if !contradicted_by.is_empty() {
                            obs["contradicted_by"] =
                                serde_json::to_value(&contradicted_by).unwrap_or_default();
                        }
                        filtered.push(obs);
                    }
                }
            } else {
                match mode {
                    crate::temporal_status::SupersessionMode::IncludeButFlag => {
                        obs["temporal_status"] = serde_json::Value::String(status.to_string());
                        filtered.push(obs);
                    }
                    crate::temporal_status::SupersessionMode::Exclude => {
                        filtered.push(obs);
                    }
                }
            }
        } else {
            filtered.push(obs);
        }
    }

    (filtered, excluded)
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::option_if_let_else)]
fn handle_verb_observations_for_symbol(
    request_id: &str,
    params: &serde_json::Value,
    as_of_valid_time: Option<&str>,
    limit: usize,
    started: Instant,
    budget: Option<Duration>,
    state: &ServerState,
) -> HttpResponse {
    let name = match params.get("name").and_then(serde_json::Value::as_str) {
        Some(n) => n.to_owned(),
        None => {
            return HttpResponse::error_with_id(request_id, ApiError::missing_field("params.name"));
        }
    };

    let supersession = match params.get("supersession").and_then(|v| v.as_str()) {
        Some("include-but-flag") => crate::temporal_status::SupersessionMode::IncludeButFlag,
        Some("exclude") | None => crate::temporal_status::SupersessionMode::Exclude,
        Some(other) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request(format!(
                    "invalid supersession parameter: '{other}'. Expected 'exclude' or 'include-but-flag'"
                )),
            );
        }
    };

    let pin = pinned_commits(None, as_of_valid_time);
    let (corpus, snapshot) = match VerbCorpus::load(state, started, budget, pin) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };

    // Issue #196: store-level trust-domain presence, computed over the whole
    // store BEFORE the as_of.valid_time filter below narrows the view — the
    // signal answers "does this store contain the domain", not "does the
    // point-in-time slice".
    let store_coverage = graph_query::StoreCoverage::from_records(corpus.stored().records());
    let mut records = corpus.anchored();

    // Apply as_of.valid_time: exclude records whose valid_time is after the cutoff.
    // Records with no valid_time are excluded from point-in-time queries (consistent
    // with other temporal verbs).
    if let Some(as_of) = as_of_valid_time {
        let as_of_dt = match chrono::DateTime::parse_from_rfc3339(as_of) {
            Ok(dt) => dt,
            Err(e) => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request(format!("invalid as_of.valid_time: {e}")),
                );
            }
        };
        // First pass: collect IDs of nodes that fall within the as-of window.
        // Used to decide whether to keep untimed current-state edges.
        let retained_node_ids: BTreeSet<String> = records
            .iter()
            .filter_map(|r| match r {
                GraphRecord::Node {
                    id,
                    temporal,
                    valid_time,
                    ..
                } => {
                    let vt_str = temporal
                        .as_ref()
                        .map(|t| t.valid_time.as_str())
                        .or(valid_time.as_deref());
                    vt_str
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .is_some_and(|vt| vt <= as_of_dt)
                        .then(|| id.clone())
                }
                _ => None,
            })
            .collect();
        // Second pass: apply the actual filter.
        // - Nodes: keep if their valid_time is <= as_of_dt.
        // - Timed edges: keep if their valid_time is <= as_of_dt.
        // - Untimed edges: keep only if both endpoints are in the retained slice
        //   (current-state project MENTIONS_SYMBOL / DEFINES edges are still valid).
        // - Tombstones: drop — they have no valid_time so we cannot determine whether
        //   the deletion occurred before or after as_of_dt; retaining them would
        //   erroneously hide records that existed at the requested instant.
        records.to_mut().retain(|r| match r {
            GraphRecord::Node {
                temporal,
                valid_time,
                ..
            } => {
                let vt_str = temporal
                    .as_ref()
                    .map(|t| t.valid_time.as_str())
                    .or(valid_time.as_deref());
                vt_str
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|vt| vt <= as_of_dt)
            }
            GraphRecord::Edge {
                source,
                target,
                temporal,
                ..
            } => temporal
                .as_ref()
                .map(|t| t.valid_time.as_str())
                .map_or_else(
                    || {
                        retained_node_ids.contains(source.as_str())
                            && retained_node_ids.contains(target.as_str())
                    },
                    |vt_str| {
                        chrono::DateTime::parse_from_rfc3339(vt_str)
                            .ok()
                            .is_some_and(|vt| vt <= as_of_dt)
                    },
                ),
            GraphRecord::Tombstone { .. } => false,
        });
    }

    let ctx = graph_query::symbol_context(&records, &name);

    // Recheck budget after BFS traversal (potentially expensive for large stores).
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    if ctx.is_no_match() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::not_found(format!("no records found for symbol '{name}'")),
        );
    }

    // One index per answer, built over the same slice the context was: it owns
    // the supersession resolver `apply_supersession_json` needs, so `trust` and
    // `temporal_status` can never be computed from different corpora.
    let trust = graph_query::TrustIndex::build(&records);
    let s = build_context_sections(&records, &ctx, limit, &trust);

    let (observations, mut excluded) =
        apply_supersession_json(s.observations, trust.resolver(), supersession);
    // Decisions get their own supersession pass (issue #191): same
    // temporal-status semantics, surfaced in the decisions section.
    let (decisions, decision_excluded) =
        apply_supersession_json(s.decisions, trust.resolver(), supersession);
    excluded.extend(decision_excluded);

    HttpResponse::success(
        Some(request_id),
        200,
        json!({
            "verb": "observations_for_symbol",
            "snapshot": snapshot,
            "symbol_name": name,
            "source_facts": s.source_facts,
            "topology_edges": s.topology_edges,
            "observations": observations,
            "decisions": decisions,
            "project_state": s.project_state,
            "artifacts": s.artifacts,
            "verification_evidence": s.verification_evidence,
            "drift_history": s.drift_history,
            "unresolved": s.unresolved,
            "excluded": excluded,
            // Issue #196: store-level trust-domain presence (computed pre-filter above).
            "store_coverage": store_coverage,
        }),
    )
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::option_if_let_else)]
fn handle_verb_criteria_for_task(
    request_id: &str,
    params: &serde_json::Value,
    as_of_valid_time: Option<&str>,
    limit: usize,
    started: Instant,
    budget: Option<Duration>,
    state: &ServerState,
) -> HttpResponse {
    let task_id_or_handle = match params.get("task_id").and_then(serde_json::Value::as_str) {
        Some(t) => t.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::missing_field("params.task_id"),
            );
        }
    };

    let all_history = match all_history_param(params, as_of_valid_time.is_some()) {
        Ok(all_history) => all_history,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };

    let pin = pinned_commits(None, as_of_valid_time);
    let (corpus, snapshot) = match VerbCorpus::load(state, started, budget, pin) {
        Ok(r) => r,
        Err(e) => return HttpResponse::error_with_id(request_id, e),
    };

    // Issue #196: store-level trust-domain presence, computed over the whole
    // store BEFORE the as_of.valid_time filter below narrows the view.
    let store_coverage = graph_query::StoreCoverage::from_records(corpus.stored().records());
    let mut records = corpus.records();

    if let Some(as_of) = as_of_valid_time {
        let as_of_dt = match chrono::DateTime::parse_from_rfc3339(as_of) {
            Ok(dt) => dt,
            Err(e) => {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request(format!("invalid as_of.valid_time: {e}")),
                );
            }
        };
        let retained_node_ids: BTreeSet<String> = records
            .iter()
            .filter_map(|r| match r {
                GraphRecord::Node {
                    id,
                    temporal,
                    valid_time,
                    ..
                } => {
                    let vt_str = temporal
                        .as_ref()
                        .map(|t| t.valid_time.as_str())
                        .or(valid_time.as_deref());
                    vt_str
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .is_some_and(|vt| vt <= as_of_dt)
                        .then(|| id.clone())
                }
                _ => None,
            })
            .collect();
        records.to_mut().retain(|r| match r {
            GraphRecord::Node {
                temporal,
                valid_time,
                ..
            } => {
                let vt_str = temporal
                    .as_ref()
                    .map(|t| t.valid_time.as_str())
                    .or(valid_time.as_deref());
                vt_str
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|vt| vt <= as_of_dt)
            }
            GraphRecord::Edge {
                source,
                target,
                temporal,
                ..
            } => temporal
                .as_ref()
                .map(|t| t.valid_time.as_str())
                .map_or_else(
                    || {
                        retained_node_ids.contains(source.as_str())
                            && retained_node_ids.contains(target.as_str())
                    },
                    |vt_str| {
                        chrono::DateTime::parse_from_rfc3339(vt_str)
                            .ok()
                            .is_some_and(|vt| vt <= as_of_dt)
                    },
                ),
            GraphRecord::Tombstone { .. } => false,
        });
    }

    let resolved_task_ids = match graph_query::resolve_task_ids(&records, &task_id_or_handle) {
        Ok(ids) => ids,
        Err(graph_query::TaskResolveError::Unsupported { handle, message }) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request(format!("unsupported handle '{handle}': {message}")),
            );
        }
        Err(graph_query::TaskResolveError::Ambiguous { handle, candidates }) => {
            return HttpResponse::error_with_id(
                request_id,
                ApiError::bad_request(format!(
                    "ambiguous handle '{handle}'; matched candidates: {candidates:?}"
                )),
            );
        }
    };

    if resolved_task_ids.is_empty() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::not_found(format!(
                "no records found for task handle '{task_id_or_handle}'"
            )),
        );
    }

    let task_id = resolved_task_ids.iter().next().unwrap();
    // The union and a pinned read list what they hold, and mark no deletion.
    let at_head = !all_history && as_of_valid_time.is_none();
    let retired_nodes = if at_head {
        corpus.stored().retired_nodes()
    } else {
        &[]
    };
    let ctx = graph_query::task_evidence_context_with_retired(&records, retired_nodes, task_id);

    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }

    if ctx.is_no_match() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::not_found(format!("no records found for task ID '{task_id}'")),
        );
    }

    let mut rem = limit;
    let trust = graph_query::TrustIndex::build(&records);

    let tasks: Vec<_> = ctx
        .tasks
        .iter()
        .take(rem)
        .map(|r| context_linked_item_to_json(r, &trust))
        .collect();
    rem = rem.saturating_sub(tasks.len());

    let acceptance_criteria: Vec<_> = ctx
        .acceptance_criteria
        .iter()
        .take(rem)
        .map(|r| {
            let mut ac_json = context_linked_item_to_json(r, &trust);
            if ac_json.get("status").and_then(serde_json::Value::as_str) == Some("verified") {
                let GraphRecord::Node {
                    verification_link_id,
                    ..
                } = r
                else {
                    return ac_json;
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

                if let Some(ver_record) =
                    ver_id.and_then(|vid| records.iter().find(|cand| cand.id() == vid))
                {
                    ac_json["verification_record"] =
                        context_linked_item_to_json(ver_record, &trust);
                }
            }
            ac_json
        })
        .collect();
    rem = rem.saturating_sub(acceptance_criteria.len());

    // The head view holds one version of the cited code; the union rebuilds
    // that code, and nothing else, at every commit.
    let every_commit = all_history.then(|| {
        corpus.stored().at_every_commit(|record| {
            matches!(record, GraphRecord::Tombstone { .. }) || ctx.cited_code.contains(record.id())
        })
    });
    let corpus_mode = if at_head {
        graph_query::disclose_corpus(&records, graph_query::CorpusMode::HeadAnchored).0
    } else {
        graph_query::CorpusMode::Union
    };
    if let Err(e) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, e);
    }
    let source_facts: Vec<_> = graph_query::task_code_facts(
        every_commit.as_deref().unwrap_or(&records),
        retired_nodes,
        &ctx.cited_code,
        corpus.index(),
        corpus_mode,
    )
    .iter()
    .take(rem)
    .map(|fact| {
        let mut row = context_source_fact_to_json(fact.record, &trust);
        fact.mark(&mut row);
        row
    })
    .collect();
    rem = rem.saturating_sub(source_facts.len());

    let observations: Vec<_> = ctx
        .observations
        .iter()
        .take(rem)
        .map(|r| context_observation_to_json(r, &trust))
        .collect();
    rem = rem.saturating_sub(observations.len());

    // Section contract (issue #191): decisions surface in their own
    // section and never in `observations`.
    let decisions: Vec<_> = ctx
        .decisions
        .iter()
        .take(rem)
        .filter_map(|r| context_decision_to_json(r, &records, &trust))
        .collect();
    rem = rem.saturating_sub(decisions.len());

    let artifacts: Vec<_> = ctx
        .artifacts
        .iter()
        .take(rem)
        .map(|r| context_linked_item_to_json(r, &trust))
        .collect();
    rem = rem.saturating_sub(artifacts.len());

    let verification_evidence: Vec<_> = ctx
        .verification_evidence
        .iter()
        .take(rem)
        .map(|r| context_linked_item_to_json(r, &trust))
        .collect();
    rem = rem.saturating_sub(verification_evidence.len());

    let reviews: Vec<_> = ctx
        .reviews
        .iter()
        .take(rem)
        .map(|r| context_linked_item_to_json(r, &trust))
        .collect();
    rem = rem.saturating_sub(reviews.len());

    let external_links: Vec<_> = ctx
        .external_links
        .iter()
        .take(rem)
        .map(|r| context_linked_item_to_json(r, &trust))
        .collect();
    rem = rem.saturating_sub(external_links.len());

    let unresolved: Vec<_> = ctx
        .unresolved
        .iter()
        .take(rem)
        .map(|u| {
            json!({
                "source_record_id": u.source_record_id,
                "target_handle": u.target_handle,
                "relation": u.relation,
                "target_domain": u.target_domain,
                "verification_status": "unresolved",
            })
        })
        .collect();

    let mut answer = json!({
        "verb": "criteria_for_task",
        "snapshot": snapshot,
        "task_id": task_id,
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
        // Issue #196: store-level trust-domain presence (computed pre-filter above).
        "store_coverage": store_coverage,
    });
    // An answer at an instant holds each version up to it: neither corpus.
    if as_of_valid_time.is_none() {
        answer["corpus_mode"] = json!(corpus_mode.as_str());
    }
    HttpResponse::success(Some(request_id), 200, answer)
}

// ── agent_sessions_for_repo (issue #112) ─────────────────────────────────────

/// Daemon face of `eg query sessions <REPO>`.
///
/// Resolves the repository selector (`params.repo`, with `params.repository_id`
/// accepted as an alias — `repo` wins when both are present), then returns the
/// SAME digest the CLI prints: `sessions` and `diagnostics` are serialized from
/// the identical `graph_query::SessionsDigest` value, so the two transports
/// cannot drift. Zero sessions is an explicit 200 carrying a `no_sessions`
/// diagnostic, never a 404 — an empty digest is an answer, not a miss.
///
/// `budget_max_results` is the server-enforced result budget the main query
/// handler derives from `budget.max_results`; the effective row cap is the
/// MINIMUM of it and the verb's own `params.limit`, so a caller can constrain
/// this verb through the common budget contract like every other verb.
///
/// `as_of_valid_time` is rejected outright, never silently dropped: this lane
/// (like the CLI's `eg query sessions`) has no temporal selectors in this
/// slice, so honoring — or quietly ignoring — a caller's `as_of.valid_time`
/// would answer a different, unrequested question (or a malformed one) with a
/// misleading `200`.
#[allow(clippy::too_many_lines)]
fn handle_verb_agent_sessions_for_repo(
    request_id: &str,
    params: &serde_json::Value,
    as_of_valid_time: Option<&str>,
    budget_max_results: usize,
    started: Instant,
    budget: Option<Duration>,
    state: &ServerState,
) -> HttpResponse {
    if as_of_valid_time.is_some() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::new(
                ErrorCode::NotImplemented,
                "as_of.valid_time is not supported for the 'agent_sessions_for_repo' verb; this lane has no temporal selectors",
            ),
        );
    }

    // `params.repo` is canonical; `params.repository_id` is the accepted alias.
    // A present-but-null value counts as absent so a caller can send either key
    // explicitly nulled without tripping the type check.
    let (selector_key, selector) = match (params.get("repo"), params.get("repository_id")) {
        (Some(serde_json::Value::Null) | None, Some(serde_json::Value::Null) | None) => {
            return HttpResponse::error_with_id(request_id, ApiError::missing_field("params.repo"));
        }
        (Some(value), _) if !value.is_null() => ("params.repo", value.clone()),
        (_, Some(alias)) => ("params.repository_id", alias.clone()),
        _ => {
            return HttpResponse::error_with_id(request_id, ApiError::missing_field("params.repo"));
        }
    };
    // Type-check HERE, before the value is rewrapped under the canonical `repo`
    // key: `resolve_verb_repo_selector` can only ever name `params.repo`, so a
    // non-string sent as `params.repository_id` would be reported against a key
    // the caller never used.
    if !selector.is_string() {
        return HttpResponse::error_with_id(
            request_id,
            ApiError::bad_request_field(format!("{selector_key} must be a string"), selector_key),
        );
    }

    let limit = match params.get("limit") {
        None | Some(serde_json::Value::Null) => graph_query::SESSIONS_DEFAULT_LIMIT,
        Some(value) => {
            // A well-formed JSON integer can be negative, which is why this
            // goes through `i128` rather than `as_u64()` alone (`as_u64()`
            // returns `None` for `-1`, which would misreport it as "not an
            // integer" instead of the true diagnosis, `invalid_limit`).
            //
            // KNOWN GAP, deliberately not solved here: an integer literal so
            // large it overflows both `i64` and `u64` (e.g.
            // `18446744073709551616`) is, once parsed, byte-for-byte
            // indistinguishable from an ordinary fractional-shaped float that
            // happens to hold a whole value (e.g. `1.0`, `2e0`) — both fall
            // back to `serde_json::Number`'s internal `f64` storage with
            // `is_i64()`/`is_u64()` false, and this crate does not enable
            // `arbitrary_precision`, the only thing that preserves the
            // original lexical distinction. An earlier version of this
            // parser treated any whole-valued fallback float as an
            // out-of-range integer to catch the former case, which silently
            // misclassified the latter, far more common case (`1.0` is not
            // `invalid_limit`; it is simply not the integer shape `limit`
            // requires). Both now land in `bad_request` — an honest gap
            // rather than a guess.
            let requested: Option<i128> = value
                .as_i64()
                .map(i128::from)
                .or_else(|| value.as_u64().map(i128::from));
            let Some(requested) = requested else {
                return HttpResponse::error_with_id(
                    request_id,
                    ApiError::bad_request_field("params.limit must be an integer", "params.limit"),
                );
            };
            let max = graph_query::SESSIONS_MAX_LIMIT as i128;
            let default = graph_query::SESSIONS_DEFAULT_LIMIT as u64;
            if (1..=max).contains(&requested) {
                usize::try_from(requested).expect("bounded by SESSIONS_MAX_LIMIT above")
            } else {
                let mut error = ApiError::new(
                    ErrorCode::InvalidLimit,
                    format!(
                        "params.limit must be between 1 and {max} (default {default})",
                        max = graph_query::SESSIONS_MAX_LIMIT
                    ),
                );
                error.field = Some("params.limit".to_owned());
                return HttpResponse::error_with_id(request_id, error);
            }
        }
    };

    let (current, _snapshot) = match load_current_state(state, started, budget) {
        Ok(loaded) => loaded,
        Err(error) => return HttpResponse::error_with_id(request_id, error),
    };
    let records = current.records();
    let index = current.index();
    // Reuse the shared selector mapping so unknown/ambiguous selectors carry the
    // same stable codes (and candidate list) every other repo-scoped verb emits.
    let repository_id = match resolve_verb_repo_selector(&json!({ "repo": selector }), index) {
        Ok(Some(id)) => id,
        Ok(None) => {
            return HttpResponse::error_with_id(request_id, ApiError::missing_field("params.repo"));
        }
        Err(error) => return HttpResponse::error_with_id(request_id, error),
    };

    if let Err(error) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, error);
    }

    // Test-only instrumentation, compiled into debug builds only (never a
    // release binary): when this env var is set to a valid millisecond
    // count, sleep for that long right here, immediately after the
    // pre-digest budget check above and before computing the digest below.
    // This lets an integration test PROVE that a deadline crossed strictly
    // between the two `check_query_budget` calls is still caught by the
    // post-digest check further down, rather than relying on wall-clock
    // calibration against a large fixture (whose timing can vary by
    // machine and can't rule out the pre-digest check catching it first).
    // Inert unless the env var is set, so it changes no production
    // behavior; see `agent_sessions_for_repo_timeout_fires_only_after_pre_digest_check_passes`.
    #[cfg(debug_assertions)]
    if let Ok(delay_ms) = std::env::var("EGREGORE_TEST_SESSIONS_PRE_DIGEST_DELAY_MS")
        && let Ok(ms) = delay_ms.parse::<u64>()
    {
        thread::sleep(Duration::from_millis(ms));
    }

    // The effective row cap honors the common budget contract: the smaller of
    // the verb's own limit and the server-enforced `budget.max_results`. The
    // core's `results_truncated` diagnostic then reports the cap that actually
    // applied.
    let effective_limit = limit.min(budget_max_results);
    let digest = graph_query::sessions_for_repo(records, index, &repository_id, effective_limit);

    // The digest traversal itself can cross the deadline on a large store, so
    // re-check AFTER computing it: a caller with a tight `budget.timeout_ms`
    // gets the documented `query_timeout`, never a late 200.
    if let Err(error) = check_query_budget(started, budget) {
        return HttpResponse::error_with_id(request_id, error);
    }
    let repository = index.display_of(&repository_id);

    HttpResponse::success(
        Some(request_id),
        200,
        json!({
            "verb": "agent_sessions_for_repo",
            "repository_id": repository_id,
            "repository": repository,
            "disclaimer": graph_query::SESSIONS_DISCLAIMER,
            "unsupported_count_kinds": graph_query::SESSIONS_UNSUPPORTED_COUNT_KINDS,
            "sessions": digest.sessions,
            "diagnostics": digest.diagnostics,
        }),
    )
}

// ── Query-verb dispatch registry (issue #166) ───────────────────────────────
///
// This table is the single source of truth for the query surface: both
// `handle_query` dispatch and the `GET /v1/capabilities` manifest derive
// from it, so the manifest cannot drift from reality. Adding a verb means
// adding a row here — there is no other dispatch list to keep in sync.
///
/// Lifecycle status of a query verb in the capability manifest.
///
/// The closed two-value set keeps the contract stable: a verb is either
/// callable or it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryVerbStatus {
    Implemented,
    Reserved,
}

impl QueryVerbStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Reserved => "reserved",
        }
    }
}

/// The argument bundle threaded to every table-dispatched verb handler.
struct QueryVerbArgs<'a> {
    pub request_id: &'a str,
    pub params: &'a serde_json::Value,
    pub domain: &'a str,
    pub limit: usize,
    pub started: Instant,
    pub budget: Option<Duration>,
    pub as_of_valid_time: Option<&'a str>,
    pub as_of_transaction_time: Option<&'a str>,
}

/// Unified handler signature for verbs invoked through [`QUERY_VERB_TABLE`].
type QueryVerbHandler = for<'a> fn(&QueryVerbArgs<'a>, &ServerState) -> HttpResponse;

/// One entry of the query-verb dispatch registry.
///
/// `handler` is `Some` exactly when `status` is
/// [`QueryVerbStatus::Implemented`]; reserved verbs answer HTTP 501
/// `not_implemented` with [`QueryVerbSpec::reserved_reason`] (or the default
/// reserved message when it is `None`) without ever reaching a handler.
struct QueryVerbSpec {
    pub name: &'static str,
    pub status: QueryVerbStatus,
    pub reserved_reason: Option<&'static str>,
    pub handler: Option<QueryVerbHandler>,
}

fn verb_get_records(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_get_records(
        args.request_id,
        args.params,
        args.domain,
        args.limit,
        args.started,
        args.budget,
        state,
    )
}

fn verb_symbol_by_name(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_symbol_by_name(
        args.request_id,
        args.params,
        args.as_of_valid_time,
        args.as_of_transaction_time,
        args.limit,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

fn verb_symbol_at_commit(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_symbol_at_commit(
        args.request_id,
        args.params,
        args.limit,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

fn verb_resolve_record(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_resolve_record(
        args.request_id,
        args.params,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

fn verb_file_defines(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_file_defines(
        args.request_id,
        args.params,
        args.as_of_valid_time,
        args.limit,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

fn verb_locate(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_locate(
        args.request_id,
        args.params,
        args.limit,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

fn verb_drift_top_n(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_drift_top_n(
        args.request_id,
        args.params,
        args.as_of_valid_time,
        args.limit,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

fn verb_clone_classes(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_clone_classes(
        args.request_id,
        args.params,
        args.as_of_valid_time,
        args.limit,
        args.started,
        args.budget,
        args.domain,
        state,
    )
}

#[cfg(feature = "embeddings")]
fn verb_semantic_search(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_semantic_search(
        args.request_id,
        args.params,
        args.limit,
        args.as_of_valid_time,
        args.as_of_transaction_time,
        args.started,
        args.budget,
        state,
    )
}

fn verb_observations_for_symbol(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_observations_for_symbol(
        args.request_id,
        args.params,
        args.as_of_valid_time,
        args.limit,
        args.started,
        args.budget,
        state,
    )
}

fn verb_criteria_for_task(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_criteria_for_task(
        args.request_id,
        args.params,
        args.as_of_valid_time,
        args.limit,
        args.started,
        args.budget,
        state,
    )
}

fn verb_agent_sessions_for_repo(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    handle_verb_agent_sessions_for_repo(
        args.request_id,
        args.params,
        args.as_of_valid_time,
        args.limit,
        args.started,
        args.budget,
        state,
    )
}

/// Every query verb the daemon knows, in alphabetical order.
///
/// `semantic_search` is `implemented` only when the daemon is built with the
/// `embeddings` feature; otherwise it is `reserved` (HTTP 501
/// `not_implemented`), keeping the manifest byte-equal to live dispatch in
/// every feature configuration.
const QUERY_VERB_TABLE: &[QueryVerbSpec] = &[
    QueryVerbSpec {
        // The daemon face of `eg query sessions <REPO>` (issue #112).
        name: "agent_sessions_for_repo",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_agent_sessions_for_repo),
    },
    QueryVerbSpec {
        // The daemon face of `eg query blast-radius <handle>`.
        name: "blast_radius",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::blast_radius),
    },
    QueryVerbSpec {
        // The answer of the `browse_nodes` tool, for the index explorer.
        name: "browse_nodes",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::browse_nodes),
    },
    QueryVerbSpec {
        name: "clone_classes",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_clone_classes),
    },
    QueryVerbSpec {
        // Search by meaning over the vectors of `eg daemon run --embed`.
        name: "code_search",
        #[cfg(feature = "embeddings")]
        status: QueryVerbStatus::Implemented,
        #[cfg(not(feature = "embeddings"))]
        status: QueryVerbStatus::Reserved,
        reserved_reason: Some(
            "verb 'code_search' requires the daemon to be built with the 'embeddings' feature",
        ),
        #[cfg(feature = "embeddings")]
        handler: Some(code_search::verb),
        #[cfg(not(feature = "embeddings"))]
        handler: None,
    },
    QueryVerbSpec {
        name: "criteria_for_task",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_criteria_for_task),
    },
    QueryVerbSpec {
        name: "drift",
        status: QueryVerbStatus::Reserved,
        reserved_reason: None,
        handler: None,
    },
    QueryVerbSpec {
        name: "drift_top_n",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_drift_top_n),
    },
    QueryVerbSpec {
        // The `failure_history` tool (ADR 0024).
        name: "failure_history",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::failure_history),
    },
    QueryVerbSpec {
        name: "file_defines",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_file_defines),
    },
    QueryVerbSpec {
        // What the freshness stamp of a tool reads (ADR 0024).
        name: "freshness_basis",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::freshness_basis),
    },
    QueryVerbSpec {
        name: "get_records",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_get_records),
    },
    QueryVerbSpec {
        // The `hot_paths` tool (ADR 0024).
        name: "hot_paths",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::hot_paths),
    },
    QueryVerbSpec {
        // The `inspect_store` tool (ADR 0024).
        name: "inspect_store",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::inspect_store),
    },
    QueryVerbSpec {
        name: "locate",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_locate),
    },
    QueryVerbSpec {
        // The answer of the `node_neighbors` tool, for the index explorer.
        name: "node_neighbors",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::node_neighbors),
    },
    QueryVerbSpec {
        name: "observations_for_symbol",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_observations_for_symbol),
    },
    QueryVerbSpec {
        name: "semantic_search",
        #[cfg(feature = "embeddings")]
        status: QueryVerbStatus::Implemented,
        #[cfg(not(feature = "embeddings"))]
        status: QueryVerbStatus::Reserved,
        reserved_reason: Some(
            "verb 'semantic_search' requires the daemon to be built with the 'embeddings' feature",
        ),
        #[cfg(feature = "embeddings")]
        handler: Some(verb_semantic_search),
        #[cfg(not(feature = "embeddings"))]
        handler: None,
    },
    QueryVerbSpec {
        // The `symbol_at` tool at a commit or an instant (ADR 0024).
        name: "symbol_at",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::symbol_at),
    },
    QueryVerbSpec {
        name: "symbol_at_commit",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_symbol_at_commit),
    },
    QueryVerbSpec {
        name: "resolve_record",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_resolve_record),
    },
    QueryVerbSpec {
        name: "symbol_by_name",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_symbol_by_name),
    },
    QueryVerbSpec {
        // The `symbol_context` tool (ADR 0024).
        name: "symbol_context",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::symbol_context),
    },
    QueryVerbSpec {
        // The `task_evidence` tool (ADR 0024).
        name: "task_evidence",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(tool_answers::task_evidence),
    },
    QueryVerbSpec {
        // The daemon face of `eg query tests <handle>` (issue #126).
        name: "tests_for_symbol",
        status: QueryVerbStatus::Implemented,
        reserved_reason: None,
        handler: Some(verb_tests_for_symbol),
    },
];

/// Looks up a verb in the dispatch registry.
fn query_verb_spec(verb: &str) -> Option<&'static QueryVerbSpec> {
    QUERY_VERB_TABLE.iter().find(|spec| spec.name == verb)
}

/// Builds the `GET /v1/capabilities` discovery document (issue #166).
///
/// Stable contract documented in `docs/schema/daemon-query.md`:
/// - `api_version`: the daemon API version (`"v1"`).
/// - `daemon_query_schema_version`: the value of
///   [`DAEMON_QUERY_SCHEMA_VERSION`].
/// - `verbs`: every verb in [`QUERY_VERB_TABLE`], sorted by name, each with
///   an explicit `implemented`/`reserved` status.
/// - `accepted_record_tuples`: every `(domain, kind, schema_version)` tuple
///   the daemon accepts on ingest/read, from [`accepted_record_tuples`]
///   (kind is always the `*` wildcard — the gate checks `domain` +
///   `schema_version` only).
fn capability_manifest_json() -> serde_json::Value {
    let mut verbs: Vec<serde_json::Value> = QUERY_VERB_TABLE
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "status": spec.status.as_str(),
            })
        })
        .collect();
    verbs.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["name"].as_str().unwrap_or_default())
    });
    let record_tuples: Vec<serde_json::Value> = accepted_record_tuples()
        .iter()
        .map(|tuple| {
            json!({
                "domain": tuple.domain,
                "kind": tuple.kind,
                "schema_version": tuple.version,
            })
        })
        .collect();
    json!({
        "api_version": "v1",
        "daemon_query_schema_version": DAEMON_QUERY_SCHEMA_VERSION,
        "verbs": verbs,
        "accepted_record_tuples": record_tuples,
    })
}

/// Serves `GET /v1/capabilities` — auth required, like `GET /v1/status`.
/// Flat JSON (no `ok`/`result` envelope), matching the observability
/// endpoints' shape.
fn handle_capabilities() -> HttpResponse {
    HttpResponse::json(200, capability_manifest_json())
}

// ── Main query handler ────────────────────────────────────────────────────────

#[allow(clippy::too_many_lines)]
fn handle_query(request: &HttpRequest, state: &ServerState) -> HttpResponse {
    let started = Instant::now();
    let query = match parse_json::<QueryVerbRequest>(&request.body) {
        Ok(query) => query,
        Err(error) => return HttpResponse::error(error),
    };

    let request_id = match non_empty(query.request_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => return HttpResponse::error(ApiError::missing_field("request_id")),
    };

    // Check temporal reservations before any verb dispatch. The transaction-time
    // axis is implemented for `symbol_by_name` (issue #66) and `semantic_search`
    // (#59/#53, the store commit clock); `since` (range queries) is still
    // reserved.
    if let Some(as_of) = &query.as_of {
        if as_of.transaction_time.is_some()
            && !matches!(
                non_empty(query.verb.as_deref()),
                Some("symbol_by_name" | "semantic_search")
            )
        {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::new(
                    ErrorCode::NotImplemented,
                    "as_of.transaction_time is supported only for the 'symbol_by_name' and \
                     'semantic_search' verbs",
                ),
            );
        }
        if as_of.since.is_some() {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::new(
                    ErrorCode::NotImplemented,
                    "as_of.since is reserved; range queries are not yet implemented",
                ),
            );
        }
    }

    if non_empty(query.domain.as_deref()).is_some_and(|d| {
        !matches!(
            d,
            "codegraph" | "agent_memory" | "verification" | "artifact" | "project" | "semantic"
        )
    }) {
        return HttpResponse::error_with_id(&request_id, ApiError::invalid_domain());
    }

    let domain = non_empty(query.domain.as_deref())
        .unwrap_or("codegraph")
        .to_owned();
    let as_of_valid_time = query
        .as_of
        .as_ref()
        .and_then(|a| a.valid_time.as_deref())
        .map(str::to_owned);
    let as_of_transaction_time = query
        .as_of
        .as_ref()
        .and_then(|a| a.transaction_time.as_deref())
        .map(str::to_owned);

    let (limit, timeout_ms) =
        query
            .budget
            .as_ref()
            .map_or((DEFAULT_QUERY_MAX_RESULTS, None), |b| {
                (
                    b.max_results.unwrap_or(DEFAULT_QUERY_MAX_RESULTS),
                    b.timeout_ms,
                )
            });
    let limit = limit.min(DEFAULT_QUERY_MAX_RESULTS);
    let budget = timeout_ms
        .or(Some(DEFAULT_QUERY_TIMEOUT_MS))
        .map(Duration::from_millis);

    if budget == Some(Duration::ZERO) {
        return HttpResponse::error_with_id(&request_id, ApiError::query_timeout());
    }

    let verb = match non_empty(query.verb.as_deref()) {
        Some(v) => v.to_owned(),
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("verb"));
        }
    };

    let params = query
        .params
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));

    if !params.is_object() {
        return HttpResponse::error_with_id(
            &request_id,
            ApiError::bad_request("params must be a JSON object"),
        );
    }

    // Dispatch through the registry (issue #166): the table is the single
    // source of truth, so a verb cannot be added to dispatch without also
    // appearing in the capability manifest.
    let Some(spec) = query_verb_spec(verb.as_str()) else {
        return HttpResponse::error_with_id(
            &request_id,
            ApiError::bad_request_field(format!("{UNKNOWN_VERB_PREFIX}{verb}'"), "verb"),
        );
    };
    if spec.status == QueryVerbStatus::Reserved {
        let reason = spec.reserved_reason.map_or_else(
            || format!("verb '{verb}' is reserved and not yet implemented"),
            str::to_owned,
        );
        return HttpResponse::error_with_id(
            &request_id,
            ApiError::new(ErrorCode::NotImplemented, reason),
        );
    }
    let args = QueryVerbArgs {
        request_id: &request_id,
        params: &params,
        domain: &domain,
        limit,
        started,
        budget,
        as_of_valid_time: as_of_valid_time.as_deref(),
        as_of_transaction_time: as_of_transaction_time.as_deref(),
    };
    spec.handler.map_or_else(
        || {
            HttpResponse::error_with_id(
                &request_id,
                ApiError::internal(format!(
                    "verb '{verb}' is marked implemented but has no handler wired"
                )),
            )
        },
        |handler| handler(&args, state),
    )
}

fn check_query_budget(
    started: Instant,
    budget: Option<Duration>,
) -> std::result::Result<(), ApiError> {
    if budget.is_some_and(|budget| started.elapsed() >= budget) {
        return Err(ApiError::query_timeout());
    }
    Ok(())
}

fn query_sink_read(
    state: &ServerState,
    started: Instant,
    budget: Option<Duration>,
) -> std::result::Result<RwLockReadGuard<'_, EmbeddedAletheiaSink>, ApiError> {
    if budget.is_none() {
        return state
            .sink
            .read()
            .map_err(|_| ApiError::internal("embedded sink lock poisoned"));
    }

    loop {
        check_query_budget(started, budget)?;
        match state.sink.try_read() {
            Ok(sink) => return Ok(sink),
            Err(TryLockError::Poisoned(_)) => {
                return Err(ApiError::internal("embedded sink lock poisoned"));
            }
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// Records the agent's heartbeat in the session table.
fn insert_agent_status(
    state: &ServerState,
    request_id: &str,
    agent_id: &str,
    session_id: &str,
    agent_kind: &str,
    project_scope: &str,
) -> Result<(), HttpResponse> {
    let agent_status = AgentStatus {
        agent_id: agent_id.to_owned(),
        session_id: session_id.to_owned(),
        agent_kind: agent_kind.to_owned(),
        project_scope: project_scope.to_owned(),
        last_seen_unix_ms: unix_ms(),
    };
    let Ok(mut agents) = state.agents.lock() else {
        return Err(HttpResponse::error_with_id(
            request_id,
            ApiError::internal("agents lock poisoned"),
        ));
    };
    agents.insert(
        AgentSessionKey::new(agent_id.to_owned(), session_id.to_owned()),
        agent_status,
    );
    Ok(())
}

fn handle_agent_register(request: &HttpRequest, state: &ServerState) -> HttpResponse {
    let registration = match parse_json::<AgentRegisterRequest>(&request.body) {
        Ok(registration) => registration,
        Err(error) => return HttpResponse::error(error),
    };
    let request_id = match non_empty(registration.request_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => return HttpResponse::error(ApiError::missing_field("request_id")),
    };
    let agent_id = match non_empty(registration.agent_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("agent_id"));
        }
    };
    let session_id = match non_empty(registration.session_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("session_id"));
        }
    };
    let agent_kind = match non_empty(registration.agent_kind.as_deref()) {
        Some(kind) if VALID_AGENT_KINDS.contains(&kind) => kind.to_owned(),
        Some(kind) => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::bad_request(format!(
                    "agent_kind '{kind}' is not a recognized value; expected one of: {}",
                    VALID_AGENT_KINDS.join(", ")
                )),
            );
        }
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("agent_kind"));
        }
    };
    let project_scope = match non_empty(registration.project_scope.as_deref()) {
        Some(scope) => scope.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::missing_field("project_scope"),
            );
        }
    };
    let registered_at = match non_empty(registration.created_at.as_deref()) {
        Some(ts) if DateTime::parse_from_rfc3339(ts).is_err() => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::bad_request("created_at must be RFC 3339"),
            );
        }
        Some(ts) => ts.to_owned(),
        // created_at is required so that registration retries for the same
        // (agent_id, session_id) pair produce hash-stable records and correctly
        // hit the idempotency cache.
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("created_at"));
        }
    };

    if let Err(response) = insert_agent_status(
        state,
        &request_id,
        &agent_id,
        &session_id,
        &agent_kind,
        &project_scope,
    ) {
        return response;
    }

    let reg = AgentRegisterFull {
        agent_id,
        session_id,
        agent_kind,
        project_scope,
        registered_at,
    };
    let records = agent_registration_records(&reg);
    let idempotency_key = stable_pair_key("agent-register", &reg.agent_id, &reg.session_id);
    match enqueue_write(
        state,
        idempotency_key,
        records,
        &request_id,
        DanglingCitationPolicy::default(),
        Some(DEFAULT_WRITE_WAIT),
    ) {
        Ok(response) => HttpResponse::success(
            Some(&request_id),
            200,
            json!({
                "status": "registered",
                "record_ids": response.record_ids,
                "node_kinds": ["Agent", "AgentSession"],
            }),
        ),
        Err(error) => HttpResponse::error_with_id(&request_id, error),
    }
}

fn handle_agent_heartbeat(request: &HttpRequest, state: &ServerState) -> HttpResponse {
    let heartbeat = match parse_json::<AgentHeartbeatRequest>(&request.body) {
        Ok(heartbeat) => heartbeat,
        Err(error) => return HttpResponse::error(error),
    };
    let request_id = match non_empty(heartbeat.request_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => return HttpResponse::error(ApiError::missing_field("request_id")),
    };
    let agent_id = match non_empty(heartbeat.agent_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("agent_id"));
        }
    };
    let session_id = match non_empty(heartbeat.session_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("session_id"));
        }
    };
    let key = AgentSessionKey::new(agent_id, session_id);
    let Ok(mut agents) = state.agents.lock() else {
        return HttpResponse::error_with_id(
            &request_id,
            ApiError::internal("agents lock poisoned"),
        );
    };
    if let Some(agent) = agents.get_mut(&key) {
        agent.last_seen_unix_ms = unix_ms();
    }
    drop(agents);
    HttpResponse::success(Some(&request_id), 200, json!({ "status": "ok" }))
}

#[allow(clippy::too_many_lines)]
fn handle_job_ingest(request: &HttpRequest, state: &ServerState) -> HttpResponse {
    let envelope = match parse_json::<RequestEnvelope>(&request.body) {
        Ok(envelope) => envelope,
        Err(error) => return HttpResponse::error(error),
    };
    let request_id = match non_empty(envelope.request_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => return HttpResponse::error(ApiError::missing_field("request_id")),
    };
    let agent_id = match non_empty(envelope.agent_id.as_deref()) {
        Some(id) => id.to_owned(),
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("agent_id"));
        }
    };
    if non_empty(envelope.session_id.as_deref()).is_none() {
        return HttpResponse::error_with_id(&request_id, ApiError::missing_field("session_id"));
    }
    let idempotency_key = match non_empty(envelope.idempotency_key.as_deref()) {
        Some(key) => key.to_owned(),
        None => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::missing_field("idempotency_key"),
            );
        }
    };
    let domain = match non_empty(envelope.domain.as_deref()) {
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("domain"));
        }
        Some(d)
            if !matches!(
                d,
                "codegraph"
                    | "agent_memory"
                    | "verification"
                    | "artifact"
                    | "project"
                    | "semantic"
                    | "user_context"
                    | "log"
            ) =>
        {
            return HttpResponse::error_with_id(&request_id, ApiError::invalid_domain());
        }
        Some(d) => d.to_owned(),
    };
    match envelope
        .created_at
        .as_deref()
        .and_then(|s| non_empty(Some(s)))
    {
        None => {
            return HttpResponse::error_with_id(&request_id, ApiError::missing_field("created_at"));
        }
        Some(ts) if DateTime::parse_from_rfc3339(ts).is_err() => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::bad_request("created_at must be RFC 3339"),
            );
        }
        _ => {}
    }
    if envelope.payload.is_null() {
        return HttpResponse::error_with_id(&request_id, ApiError::missing_field("payload"));
    }
    let payload = match serde_json::from_value::<IngestPayload>(envelope.payload) {
        Ok(payload) => payload,
        Err(error) => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::bad_request(error.to_string()),
            );
        }
    };
    if let Some(bad) = payload
        .records
        .iter()
        .find(|r| !record_id_matches_domain(r.id(), &domain))
    {
        return HttpResponse::error_with_id(
            &request_id,
            ApiError::bad_request(format!(
                "record '{}' has ID inconsistent with domain '{domain}'",
                bad.id()
            )),
        );
    }
    let scoped_key = scoped_idempotency_key(&agent_id, "jobs/ingest", &idempotency_key);
    let payload_hash = match records_hash(&payload.records) {
        Ok(hash) => hash,
        Err(error) => {
            return HttpResponse::error_with_id(&request_id, ApiError::internal(error.to_string()));
        }
    };

    let job_id = stable_job_id(&scoped_key);
    let job = JobStatus {
        job_id: job_id.clone(),
        status: "queued".to_owned(),
        report: None,
        events: vec!["queued".to_owned()],
        created_at_unix_ms: unix_ms_u64(),
        finished_at_unix_ms: None,
        payload_hash: payload_hash.clone(),
    };

    // Check persisted idempotency first to handle post-restart replays.
    let persisted = match state.idempotency.lock() {
        Ok(store) => store.get(&scoped_key).cloned(),
        Err(_) => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::internal("idempotency lock poisoned"),
            );
        }
    };
    if let Some(entry) = persisted {
        if entry.payload_hash() != payload_hash {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::conflict("idempotency key reused with different payload"),
            );
        }
        // Rehydrate job into state.jobs so GET /v1/jobs/{id} works after restart.
        match &entry {
            IdempotencyEntry::Committed {
                response,
                committed_at_unix_ms,
                ..
            } => {
                if let Ok(mut jobs) = state.jobs.lock() {
                    jobs.entry(job_id.clone()).or_insert_with(|| JobStatus {
                        job_id: job_id.clone(),
                        status: "completed".to_owned(),
                        report: Some(response.clone()),
                        events: vec![
                            "queued".to_owned(),
                            "started".to_owned(),
                            "completed".to_owned(),
                        ],
                        created_at_unix_ms: unix_ms_u64(),
                        finished_at_unix_ms: committed_at_unix_ms.or_else(|| Some(unix_ms_u64())),
                        payload_hash: payload_hash.clone(),
                    });
                }
            }
            IdempotencyEntry::Pending { records, .. } => {
                if let Ok(mut jobs) = state.jobs.lock() {
                    jobs.entry(job_id.clone()).or_insert_with(|| JobStatus {
                        job_id: job_id.clone(),
                        status: "queued".to_owned(),
                        report: None,
                        events: vec!["queued".to_owned()],
                        created_at_unix_ms: unix_ms_u64(),
                        finished_at_unix_ms: None,
                        payload_hash: payload_hash.clone(),
                    });
                }
                // Recover the uncommitted write in the background.
                let state_clone = state.clone();
                let records_clone = records.clone();
                let job_id_thread = job_id.clone();
                let scoped_key_thread = scoped_key;
                let request_id_thread = request_id.clone();
                // The job outlives its request, so it holds the Sprite.
                let hold = crate::sprite_task::busy();
                thread::spawn(move || {
                    let _hold = hold;
                    update_job(&state_clone, &job_id_thread, "running", "started", None);
                    let response = enqueue_write(
                        &state_clone,
                        scoped_key_thread,
                        records_clone,
                        &request_id_thread,
                        DanglingCitationPolicy::default(),
                        None,
                    );
                    match response {
                        Ok(report) => update_job(
                            &state_clone,
                            &job_id_thread,
                            "completed",
                            "completed",
                            Some(report),
                        ),
                        Err(error) => {
                            let report = DaemonIngestResponse {
                                attempted: 0,
                                succeeded: 0,
                                failed: 1,
                                failures: vec![DaemonIngestFailure {
                                    record_id: job_id_thread.clone(),
                                    message: error.message,
                                }],
                                record_ids: Vec::new(),
                                idempotent: false,
                                inserted: 0,
                                unchanged: 0,
                            };
                            update_job(
                                &state_clone,
                                &job_id_thread,
                                "failed",
                                "failed",
                                Some(report),
                            );
                        }
                    }
                });
            }
        }
        return HttpResponse::success(
            Some(&request_id),
            200,
            json!({ "job_id": job_id, "status": "queued" }),
        );
    }

    match state.jobs.lock() {
        Ok(mut jobs) => {
            if let Some(existing) = jobs.get(&job_id) {
                if existing.payload_hash != payload_hash {
                    return HttpResponse::error_with_id(
                        &request_id,
                        ApiError::conflict("idempotency key reused with different payload"),
                    );
                }
                // Return the original accepted status, not the current mutable status.
                return HttpResponse::success(
                    Some(&request_id),
                    200,
                    json!({ "job_id": existing.job_id, "status": "queued" }),
                );
            }
            jobs.insert(job_id.clone(), job);
        }
        Err(_) => {
            return HttpResponse::error_with_id(
                &request_id,
                ApiError::internal("jobs lock poisoned"),
            );
        }
    }

    let state = state.clone();
    let job_id_for_thread = job_id.clone();
    let request_id_for_thread = request_id.clone();
    // The job outlives its request, so it holds the Sprite.
    let hold = crate::sprite_task::busy();
    thread::spawn(move || {
        let _hold = hold;
        update_job(&state, &job_id_for_thread, "running", "started", None);
        let response = enqueue_write(
            &state,
            scoped_key,
            payload.records,
            &request_id_for_thread,
            DanglingCitationPolicy::default(),
            None,
        );
        match response {
            Ok(report) => update_job(
                &state,
                &job_id_for_thread,
                "completed",
                "completed",
                Some(report),
            ),
            Err(error) => {
                let report = DaemonIngestResponse {
                    attempted: 0,
                    succeeded: 0,
                    failed: 1,
                    failures: vec![DaemonIngestFailure {
                        record_id: job_id_for_thread.clone(),
                        message: error.message,
                    }],
                    record_ids: Vec::new(),
                    idempotent: false,
                    inserted: 0,
                    unchanged: 0,
                };
                update_job(&state, &job_id_for_thread, "failed", "failed", Some(report));
            }
        }
    });

    HttpResponse::success(
        Some(&request_id),
        202,
        json!({ "job_id": job_id, "status": "queued" }),
    )
}

fn handle_get_job(path: &str, state: &ServerState) -> HttpResponse {
    let suffix = path.trim_start_matches("/v1/jobs/");
    let (job_id, events_only) = suffix
        .strip_suffix("/events")
        .map_or((suffix, false), |job_id| (job_id, true));
    let Ok(jobs) = state.jobs.lock() else {
        return HttpResponse::error(ApiError::internal("jobs lock poisoned"));
    };
    let Some(job) = jobs.get(job_id) else {
        return HttpResponse::error(ApiError::not_found("job not found"));
    };
    let result = if events_only {
        json!({ "job_id": job.job_id, "events": job.events })
    } else {
        json!(job)
    };
    drop(jobs);
    HttpResponse::success(None, 200, result)
}

fn handle_checkpoint(state: &ServerState) -> HttpResponse {
    let Ok(sink) = state.sink.read() else {
        return HttpResponse::error(ApiError::internal("embedded sink lock poisoned"));
    };
    let persisted = {
        let _persist = state.pressure.timings.time(WriteStage::IndexPersist);
        sink.persist_indexes()
    };
    match persisted {
        Ok(()) => HttpResponse::success(None, 200, json!({ "status": "checkpointed" })),
        Err(error) => HttpResponse::error(ApiError::internal(error.to_string())),
    }
}

fn enqueue_write(
    state: &ServerState,
    idempotency_key: String,
    records: Vec<GraphRecord>,
    request_id: &str,
    dangling_citation_policy: DanglingCitationPolicy,
    wait: Option<Duration>,
) -> WriteResult {
    enqueue_write_with_persist(
        state,
        idempotency_key,
        records,
        request_id,
        dangling_citation_policy,
        true,
        wait,
    )
}

/// Enqueues a write like [`enqueue_write`], and says whether the write
/// persists the store indexes after it commits.
///
/// `wait` bounds the time from admission to the answer. When it ends, a
/// write that the worker has not started is given up (`queue_full`, nothing
/// written), and a write that runs is left to finish (`write_pending`).
/// `None` waits for the result: for a background job, which no client
/// waits on.
fn enqueue_write_with_persist(
    state: &ServerState,
    idempotency_key: String,
    records: Vec<GraphRecord>,
    request_id: &str,
    dangling_citation_policy: DanglingCitationPolicy,
    persist_indexes: bool,
    wait: Option<Duration>,
) -> WriteResult {
    let payload_hash =
        records_hash(&records).map_err(|error| ApiError::internal(error.to_string()))?;
    let (response_tx, response_rx) = mpsc::channel();
    let ticket = Arc::new(WriteTicket::new());
    let command = WriteCommand {
        idempotency_key,
        payload_hash,
        records,
        dangling_citation_policy,
        persist_indexes,
        ticket: Arc::clone(&ticket),
        response_tx,
    };
    let sent = state.pressure.admit(|| state.write_tx.try_send(command));
    match sent {
        Ok(()) => {
            let answer = wait.map_or_else(
                || {
                    response_rx
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                },
                |wait| response_rx.recv_timeout(wait),
            );
            match answer {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) if ticket.expire() => {
                    // The command keeps its queue slot until the worker
                    // drops it, so the depth is not rolled back here.
                    state.pressure.on_reject("records/ingest", request_id);
                    state.error_counters.record_overload();
                    Err(ApiError::expired_in_queue())
                }
                // The write may have finished as the wait ended.
                Err(mpsc::RecvTimeoutError::Timeout) => response_rx
                    .try_recv()
                    .unwrap_or_else(|_| Err(ApiError::write_pending())),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(ApiError::internal(format!(
                    "write worker dropped request {request_id}"
                ))),
            }
        }
        Err(mpsc::TrySendError::Full(_)) => {
            state.pressure.on_reject("records/ingest", request_id);
            // Count the retryable-overload rejection here (issue #61), the single
            // admission reject site, so both foreground ingest and background
            // job-path rejections are tallied exactly once. The `handle_request`
            // status wrapper deliberately ignores `queue_full` to avoid
            // double-counting a foreground rejection that also flows through it.
            state.error_counters.record_overload();
            Err(ApiError::overloaded())
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            Err(ApiError::internal("write worker disconnected"))
        }
    }
}

fn update_job(
    state: &ServerState,
    job_id: &str,
    status: &str,
    event: &str,
    report: Option<DaemonIngestResponse>,
) {
    if let Ok(mut jobs) = state.jobs.lock()
        && let Some(job) = jobs.get_mut(job_id)
    {
        status.clone_into(&mut job.status);
        job.events.push(event.to_owned());
        if let Some(report) = report {
            job.report = Some(report);
            job.finished_at_unix_ms = Some(unix_ms_u64());
        }
    }
}

fn agent_registration_records(registration: &AgentRegisterFull) -> Vec<GraphRecord> {
    // Agent node ID is derived from (agent_id, agent_kind, project_scope) so the payload
    // is identical on every registration for the same combination.  Different agent_kind or
    // project_scope values produce different Agent node identities.
    let agent_node_id = agent_memory_stable_id(&[
        "node",
        "agent",
        &registration.agent_id,
        &registration.agent_kind,
        &registration.project_scope,
    ]);
    let session_node_id = agent_memory_stable_id(&[
        "node",
        "agent_session",
        &registration.agent_id,
        &registration.session_id,
    ]);
    let now = registration.registered_at.clone();
    let mut agent_node = GraphRecord::node(
        agent_node_id.clone(),
        NodeKind::Agent,
        None,
        None,
        Some(registration.agent_id.clone()),
        format!(
            "Agent {} ({}) scoped to {}",
            registration.agent_id, registration.agent_kind, registration.project_scope,
        ),
    );
    if let GraphRecord::Node {
        schema_version,
        agent_id,
        agent_kind,
        confidence,
        ..
    } = &mut agent_node
    {
        *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
        *agent_id = Some(registration.agent_id.clone().into());
        *agent_kind = Some(registration.agent_kind.clone().into());
        // The Agent node represents a stable identity, so no session-specific or
        // time-varying fields are stored here; the payload must be identical on
        // every registration that shares the same agent_id.
        *confidence = Some("1.0".into());
    }
    let mut session_node = GraphRecord::node(
        session_node_id.clone(),
        NodeKind::AgentSession,
        None,
        None,
        Some(registration.session_id.clone()),
        format!(
            "Session {} for agent {}",
            registration.session_id, registration.agent_id
        ),
    );
    if let GraphRecord::Node {
        schema_version,
        agent_id,
        agent_kind,
        session_id,
        confidence,
        observed_at,
        ingested_at,
        ..
    } = &mut session_node
    {
        *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
        *agent_id = Some(registration.agent_id.clone().into());
        *agent_kind = Some(registration.agent_kind.clone().into());
        *session_id = Some(registration.session_id.clone().into());
        *confidence = Some("1.0".into());
        *observed_at = Some(now.clone().into());
        *ingested_at = Some(now.into());
    }
    vec![
        agent_node,
        session_node,
        GraphRecord::agent_memory_edge(
            EdgeLabel::SessionOf,
            session_node_id,
            agent_node_id,
            Some("explicit".to_owned()),
            "Agent session belongs to agent".to_owned(),
        ),
    ]
}

fn parse_json<T: for<'de> Deserialize<'de>>(body: &[u8]) -> std::result::Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|error| ApiError::bad_request(error.to_string()))
}

fn authorize_request(request: &HttpRequest, tokens: &TokenRotationState) -> AuthVerdict {
    tokens.authorize_presented(&request.headers)
}

fn read_http_request(
    stream: &mut TcpStream,
    tokens: &TokenRotationState,
) -> io::Result<HttpRequest> {
    let started = Instant::now();
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        set_request_read_timeout(stream, started)?;
        let read = read_within_deadline(stream, &mut chunk)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before headers",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > REQUEST_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        if let Some(index) = find_header_end(&buffer) {
            break index;
        }
    };

    let header_text = String::from_utf8(buffer[..header_end].to_vec())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing method"))?
        .to_owned();
    let path = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing path"))?
        .to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect::<HashMap<_, _>>();
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_default();
    if !matches!(
        tokens.authorize_presented(&headers),
        AuthVerdict::Authorized
    ) {
        return Ok(HttpRequest {
            method,
            path,
            headers,
            body: Vec::new(),
        });
    }
    if content_length > REQUEST_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request body too large",
        ));
    }
    let body_start = header_end + 4;
    let mut body = buffer[body_start..].to_vec();
    while body.len() < content_length {
        set_request_read_timeout(stream, started)?;
        let read = read_within_deadline(stream, &mut chunk)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before body",
            ));
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

/// Reads into `chunk`, reporting an expired read deadline as one stable error
/// kind whatever the platform calls it.
///
/// A socket read that hits `SO_RCVTIMEO` surfaces as `WouldBlock` on Unix and
/// `TimedOut` on Windows. Propagating the raw kind made the error a caller sees
/// depend on WHERE the deadline landed: expiring between reads returns
/// `TimedOut` (from [`set_request_read_timeout`]) while expiring *during* a read
/// returned `WouldBlock` — the same condition reported two different ways,
/// decided by a race. Both are normalized to [`request_read_timed_out`].
fn read_within_deadline(stream: &mut TcpStream, chunk: &mut [u8]) -> io::Result<usize> {
    match stream.read(chunk) {
        Ok(read) => Ok(read),
        Err(error) if is_read_deadline_expiry(&error) => Err(request_read_timed_out()),
        Err(error) => Err(error),
    }
}

/// Returns `true` when an I/O error is a read-deadline expiry under either
/// platform's spelling.
fn is_read_deadline_expiry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn set_request_read_timeout(stream: &TcpStream, started: Instant) -> io::Result<()> {
    let remaining = REQUEST_READ_TIMEOUT
        .checked_sub(started.elapsed())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(request_read_timed_out)?;
    stream.set_read_timeout(Some(remaining))
}

fn request_read_timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "request read timed out")
}

fn write_http_response(stream: &mut TcpStream, response: &HttpResponse) -> io::Result<()> {
    if let Some(answer) = &response.records {
        let envelope = answer.packed.envelope(&answer.snapshot_timestamp)?;
        stream.write_all(response_head(response.status, envelope.len()).as_bytes())?;
        envelope.write_to(stream)?;
    } else {
        let body = serde_json::to_string(&response.body)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let length = u64::try_from(body.len()).unwrap_or(u64::MAX);
        let mut response_text = response_head(response.status, length);
        response_text.push_str(&body);
        stream.write_all(response_text.as_bytes())?;
    }
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

/// The status line and headers of a response, up to its body.
fn response_head(status: u16, body_len: u64) -> String {
    let status_text = status_text(status);
    format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
    )
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

const fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// Reads the status line and headers of a response, and returns its status.
/// The body is next on `response`.
fn read_response_head(response: &mut impl BufRead) -> Result<u16> {
    let mut status_line = String::new();
    response
        .read_line(&mut status_line)
        .context("failed to read daemon response")?;
    let status = response_status(&status_line)?;
    let mut header = String::new();
    loop {
        header.clear();
        let read = response
            .read_line(&mut header)
            .context("failed to read daemon response")?;
        match (read, header.trim_end_matches(['\r', '\n'])) {
            (0, _) => return Err(anyhow!("invalid HTTP response")),
            (_, "") => return Ok(status),
            _ => {}
        }
    }
}

/// The status code in the status line of a response.
fn response_status(status_line: &str) -> Result<u16> {
    status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("missing HTTP status"))?
        .parse()
        .context("invalid HTTP status")
}

fn parse_http_response(response: &str) -> Result<(u16, String)> {
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("invalid HTTP response"))?;
    let status = response_status(head.lines().next().unwrap_or_default())?;
    Ok((status, body.to_owned()))
}

fn wait_until_stopped(data_dir: &Path) -> Result<()> {
    let start = Instant::now();
    loop {
        if active_metadata(data_dir)?.is_none() && store_is_unleased(data_dir)? {
            return Ok(());
        }
        if start.elapsed() > START_TIMEOUT {
            return Err(anyhow!("daemon did not stop for {}", data_dir.display()));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn read_metadata(data_dir: &Path) -> Result<DaemonMetadata> {
    let path = metadata_path(data_dir);
    reject_runtime_symlink_components(&path, "runtime file")?;
    // On Windows, verify the ACL is owner-only before reading the bearer token.
    // Failing here prevents the token from reaching a tampered daemon address.
    #[cfg(windows)]
    check_runtime_file_acl_safe_for_read(&path)?;
    let contents =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let metadata = serde_json::from_str(&contents)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    validate_daemon_runtime_schema(&metadata, &path)?;
    Ok(metadata)
}

fn validate_daemon_runtime_schema(metadata: &DaemonMetadata, path: &Path) -> Result<()> {
    if metadata.schema_version != DAEMON_RUNTIME_SCHEMA_VERSION {
        return Err(anyhow!(
            "unsupported daemon runtime schema_version {} in {}; only {} is supported",
            metadata.schema_version,
            path.display(),
            DAEMON_RUNTIME_SCHEMA_VERSION
        ));
    }
    Ok(())
}

fn write_metadata(data_dir: &Path, metadata: &DaemonMetadata) -> Result<()> {
    let path = metadata_path(data_dir);
    let json = serde_json::to_vec_pretty(metadata)?;
    atomic_write(&path, &json)
}

fn metadata_path(data_dir: &Path) -> PathBuf {
    runtime_dir(data_dir).join(METADATA_FILE)
}

/// Reads daemon metadata without staleness validation.
///
/// Returns `None` if the metadata file does not exist.
/// Unlike `read_metadata`, this does not reject stale or crashed metadata.
/// It is intended for diagnostic and repair use only.
///
/// # Errors
///
/// Returns an error if the metadata file exists but cannot be read or parsed.
pub fn try_read_raw_metadata(data_dir: &Path) -> Result<Option<DaemonMetadata>> {
    let path = metadata_path(data_dir);
    reject_runtime_symlink_components(&path, "runtime file")?;
    match fs::read_to_string(&path) {
        Ok(contents) => {
            let metadata = serde_json::from_str(&contents)
                .with_context(|| format!("failed to parse {}", path.display()))?;
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Returns the v1 runtime sidecar directory for a daemon data directory.
#[must_use]
pub fn runtime_dir_for_data_dir(data_dir: &Path) -> PathBuf {
    runtime_dir(data_dir)
}

/// Returns true when metadata exists but the daemon lock is not held.
///
/// Clients use this as the cheap stale-file check before trusting
/// `egregored.json` connection fields.
///
/// # Errors
///
/// Returns an error if the runtime lock file cannot be opened or inspected.
pub fn runtime_metadata_is_stale(data_dir: &Path) -> Result<bool> {
    let metadata_path = metadata_path(data_dir);
    reject_runtime_symlink_components(&metadata_path, "runtime file")?;
    if !metadata_path.exists() {
        return Ok(false);
    }
    let path = lock_path(data_dir)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    reject_runtime_symlink(&path, "runtime file")?;
    let file = options
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    enforce_runtime_file_permissions(&path)?;
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(true)
        }
        Err(error) if lock_error_is_contention(&error) => Ok(false),
        Err(error) => Err(io::Error::from(error))
            .with_context(|| format!("failed to inspect runtime lock {}", path.display())),
    }
}

/// Returns true when metadata exists but the daemon lock is not held, WITHOUT
/// creating the runtime directory or lock file.
///
/// Unlike [`runtime_metadata_is_stale`], this never opens the lock file with
/// `create(true)`, so it is safe for the zero-mutation repair preflight/dry-run
/// path. A missing lock file is treated as "not held" (unleased), since no
/// process can hold a lock on a file that does not exist.
///
/// # Errors
///
/// Returns an error if the lock file exists but cannot be opened or inspected.
pub fn runtime_metadata_is_stale_noncreating(data_dir: &Path) -> Result<bool> {
    let metadata_path = metadata_path(data_dir);
    reject_runtime_symlink_components(&metadata_path, "runtime file")?;
    if !metadata_path.exists() {
        return Ok(false);
    }
    let path = runtime_dir(data_dir).join(LOCK_FILE);
    if !path.exists() {
        // Metadata exists but no lock file: no process can hold the lease.
        return Ok(true);
    }
    reject_runtime_symlink(&path, "runtime file")?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).truncate(false);
    let file = options
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(true)
        }
        Err(error) if lock_error_is_contention(&error) => Ok(false),
        Err(error) => Err(io::Error::from(error))
            .with_context(|| format!("failed to inspect runtime lock {}", path.display())),
    }
}

const fn lock_error_is_contention(error: &FileTryLockError) -> bool {
    matches!(error, FileTryLockError::WouldBlock)
}

/// Discovers the runtime dir for a client that starts with a working directory.
///
/// `data_dir_env` represents the already-read `EGREGORE_DATA_DIR` override.
/// Passing `None` runs the walk-up discovery algorithm.
///
/// # Errors
///
/// Returns an error when no runtime directory is found. The error includes the
/// candidate paths that were tried.
pub fn discover_runtime_dir_for_working_dir(
    working_dir: &Path,
    data_dir_env: Option<&Path>,
) -> Result<PathBuf> {
    let mut tried = Vec::new();
    if let Some(data_dir) = data_dir_env {
        let runtime = runtime_dir(data_dir);
        tried.push(runtime.clone());
        if runtime_dir_is_plain_dir(&runtime) {
            return Ok(runtime);
        }
        return Err(no_runtime_dir_error(working_dir, &tried));
    }

    let mut cursor = if working_dir.is_dir() {
        working_dir.to_path_buf()
    } else {
        working_dir
            .parent()
            .map_or_else(|| working_dir.to_path_buf(), Path::to_path_buf)
    };

    loop {
        let direct_runtime = runtime_dir(&cursor);
        tried.push(direct_runtime.clone());
        if runtime_dir_is_plain_dir(&direct_runtime) {
            return Ok(direct_runtime);
        }

        let default_data_dir = cursor.join(".egregore");
        let default_runtime = runtime_dir(&default_data_dir);
        tried.push(default_runtime.clone());
        if runtime_dir_is_plain_dir(&default_runtime) {
            return Ok(default_runtime);
        }

        let Some(parent) = cursor.parent() else {
            break;
        };
        if !same_mount(&cursor, parent)? {
            break;
        }
        cursor = parent.to_path_buf();
    }

    Err(no_runtime_dir_error(working_dir, &tried))
}

/// Discovers the runtime dir using `EGREGORE_DATA_DIR` and then walk-up rules.
///
/// # Errors
///
/// Returns an error when no daemon runtime dir is discoverable.
pub fn discover_runtime_dir(working_dir: &Path) -> Result<PathBuf> {
    let env_data_dir = std::env::var_os(EGREGORE_DATA_DIR_ENV).map(PathBuf::from);
    discover_runtime_dir_for_working_dir(working_dir, env_data_dir.as_deref())
}

fn no_runtime_dir_error(working_dir: &Path, tried: &[PathBuf]) -> anyhow::Error {
    let tried = tried
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    anyhow!(
        "no daemon for this directory {}; tried runtime dirs: {}",
        working_dir.display(),
        tried
    )
}

fn stale_metadata_error(data_dir: &Path) -> anyhow::Error {
    anyhow!(
        "daemon metadata is stale for {}; runtime lock is not held",
        data_dir.display()
    )
}

fn runtime_dir(data_dir: &Path) -> PathBuf {
    let data_dir = store_identity_dir(data_dir);
    data_dir.file_name().map_or_else(
        || data_dir.join(RUNTIME_DIR_SUFFIX),
        |file_name| {
            let mut runtime_name = file_name.to_os_string();
            runtime_name.push(RUNTIME_DIR_SUFFIX);
            data_dir.with_file_name(runtime_name)
        },
    )
}

fn store_identity_dir(data_dir: &Path) -> PathBuf {
    if let Ok(canonical) = data_dir.canonicalize() {
        return canonical;
    }
    if let (Some(parent), Some(file_name)) = (data_dir.parent(), data_dir.file_name())
        && let Ok(canonical_parent) = parent.canonicalize()
    {
        return canonical_parent.join(file_name);
    }
    data_dir.to_path_buf()
}

pub(crate) fn store_identity_text(data_dir: &Path) -> String {
    store_identity_dir(data_dir).to_string_lossy().into_owned()
}

fn runtime_dir_is_plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn reject_runtime_symlink_components(path: &Path, kind: &str) -> Result<()> {
    let mut ancestors = path.ancestors().collect::<Vec<_>>();
    ancestors.reverse();
    for ancestor in ancestors {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(anyhow!(
                        "runtime_permissions_unsafe: {kind} {} contains symlink component {}",
                        path.display(),
                        ancestor.display()
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect {}", ancestor.display()));
            }
        }
    }
    Ok(())
}

fn reject_runtime_symlink(path: &Path, kind: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(anyhow!(
            "runtime_permissions_unsafe: {kind} {} is a symlink",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

fn ensure_runtime_dir(data_dir: &Path) -> Result<PathBuf> {
    let runtime_dir = runtime_dir(data_dir);
    reject_runtime_symlink_components(&runtime_dir, "runtime dir")?;
    #[cfg(windows)]
    if runtime_dir.exists() && windows_acl_has_broad_access(&runtime_dir)? {
        return Err(anyhow!(
            "runtime_permissions_unsafe: {} has Allow access for a principal other than the current user or SYSTEM",
            runtime_dir.display()
        ));
    }
    fs::create_dir_all(&runtime_dir)
        .with_context(|| format!("failed to create {}", runtime_dir.display()))?;
    enforce_runtime_dir_permissions(&runtime_dir)?;
    Ok(runtime_dir)
}

#[cfg(unix)]
fn enforce_runtime_dir_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    reject_runtime_symlink(path, "runtime dir")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "runtime_permissions_unsafe: failed to restrict runtime dir {}",
            path.display()
        )
    })?;
    let mode = fs::metadata(path)
        .with_context(|| format!("failed to inspect {}", path.display()))?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o700 {
        return Err(anyhow!(
            "runtime_permissions_unsafe: {} has mode {:o}, expected 700",
            path.display(),
            mode
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn enforce_runtime_dir_permissions(path: &Path) -> Result<()> {
    reject_runtime_symlink(path, "runtime dir")?;
    windows_set_private_acl(path, "runtime dir")
}

#[cfg(not(any(unix, windows)))]
#[allow(clippy::missing_const_for_fn, clippy::unnecessary_wraps)]
fn enforce_runtime_dir_permissions(path: &Path) -> Result<()> {
    reject_runtime_symlink(path, "runtime dir")?;
    Ok(())
}

#[cfg(unix)]
fn enforce_runtime_file_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    reject_runtime_symlink(path, "runtime file")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).with_context(|| {
        format!(
            "runtime_permissions_unsafe: failed to restrict runtime file {}",
            path.display()
        )
    })?;
    let mode = fs::metadata(path)
        .with_context(|| format!("failed to inspect {}", path.display()))?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o600 {
        return Err(anyhow!(
            "runtime_permissions_unsafe: {} has mode {:o}, expected 600",
            path.display(),
            mode
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn enforce_runtime_file_permissions(path: &Path) -> Result<()> {
    reject_runtime_symlink(path, "runtime file")?;
    windows_set_private_acl(path, "runtime file")
}

#[cfg(not(any(unix, windows)))]
#[allow(clippy::missing_const_for_fn, clippy::unnecessary_wraps)]
fn enforce_runtime_file_permissions(path: &Path) -> Result<()> {
    reject_runtime_symlink(path, "runtime file")?;
    Ok(())
}

/// Sets a private Windows ACL on a runtime path, granting full control only to
/// the current user and SYSTEM, with no inherited permissions and no broad
/// local-group access.
///
/// Uses PowerShell's .NET security classes with SID-based identity so that the
/// result is locale-independent.  Returns `runtime_permissions_unsafe` if the
/// ACL cannot be applied (e.g. the path is owned by a different account).
#[cfg(windows)]
fn windows_set_private_acl(path: &Path, kind: &str) -> Result<()> {
    use std::process::Command;

    let script = r#"
$ErrorActionPreference = 'Stop'
try {
    $target = $env:EGREGORE_ACL_PATH
    if (-not [System.IO.Directory]::Exists($target) -and -not [System.IO.File]::Exists($target)) {
        exit 0
    }
    $isDir = [System.IO.Directory]::Exists($target)
    if ($isDir) {
        $acl = New-Object System.Security.AccessControl.DirectorySecurity
        $inherit = [System.Security.AccessControl.InheritanceFlags]'ContainerInherit,ObjectInherit'
    } else {
        $acl = New-Object System.Security.AccessControl.FileSecurity
        $inherit = [System.Security.AccessControl.InheritanceFlags]::None
    }
    $prop = [System.Security.AccessControl.PropagationFlags]::None
    $acl.SetAccessRuleProtection($true, $false)
    $curSid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(
        $curSid, 'FullControl', $inherit, $prop, 'Allow')))
    $sysSid = New-Object System.Security.Principal.SecurityIdentifier(
        [System.Security.Principal.WellKnownSidType]::LocalSystemSid, $null)
    $acl.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(
        $sysSid, 'FullControl', $inherit, $prop, 'Allow')))
    $retries = 10
    while ($true) {
        try {
            if ($isDir) { [System.IO.Directory]::SetAccessControl($target, $acl) }
            else { [System.IO.File]::SetAccessControl($target, $acl) }
            break
        } catch {
            if ($retries -eq 0) { throw $_ }
            $retries--
            Start-Sleep -Milliseconds 100
        }
    }
    exit 0
} catch {
    [Console]::Error.WriteLine("EGREGORE_ACL_PATH env: $env:EGREGORE_ACL_PATH")
    [Console]::Error.WriteLine("target: $target")
    if ($_.Exception) {
        [Console]::Error.WriteLine($_.Exception.ToString())
    } else {
        [Console]::Error.WriteLine($_)
    }
    exit 1
}
"#;

    // Pass the path through verbatim (including any `\\?\` extended-length
    // prefix from canonicalization). Stripping the prefix could leave the .NET
    // ACL APIs operating on a path that exceeds normal Windows limits, so
    // `Exists` returns false and the script exits 0 without applying the private
    // ACL — silently leaving runtime credentials with inherited permissions.
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("EGREGORE_ACL_PATH", path)
        .output()
        .context("failed to execute PowerShell for Windows ACL enforcement")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "runtime_permissions_unsafe: failed to set private ACL for {kind} {}: {}",
            path.display(),
            stderr.trim()
        ));
    }
    Ok(())
}

/// Returns `true` if the ACL on `path` has any Allow ACE whose SID is neither
/// the current user nor SYSTEM (`S-1-5-18`).  Returns `false` when the path
/// does not exist (no ACL to check).  Untranslatable SIDs fail closed (unsafe).
///
/// Uses PowerShell SID translation for locale-independent detection.
#[cfg(windows)]
fn windows_acl_has_broad_access(path: &Path) -> Result<bool> {
    use std::process::Command;

    // Avoid calling PowerShell for a missing file; a non-existent path has no ACL.
    if !path.exists() {
        return Ok(false);
    }

    // Reject any Allow ACE whose SID is not the current operator or SYSTEM.
    // This catches both well-known broad groups and any other unexpected principal.
    // Unknown or untranslatable SIDs are treated as unsafe (fail closed).
    let script = r"
$ErrorActionPreference = 'Stop'
try {
    $target = $env:EGREGORE_ACL_PATH
    if (-not [System.IO.Directory]::Exists($target) -and -not [System.IO.File]::Exists($target)) {
        exit 0
    }
    $retries = 10
    while ($true) {
        try {
            $acl = Get-Acl -LiteralPath $target
            break
        } catch {
            if ($retries -eq 0) { throw $_ }
            $retries--
            Start-Sleep -Milliseconds 100
        }
    }
    foreach ($ace in $acl.Access) {
        [Console]::WriteLine('ACE: {0} | Type: {1} | SID: {2}' -f ($ace.IdentityReference, $ace.AccessControlType, $ace.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value))
    }
    $curSid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $sysSid = (New-Object System.Security.Principal.SecurityIdentifier(
        [System.Security.Principal.WellKnownSidType]::LocalSystemSid, $null)).Value
    foreach ($ace in $acl.Access) {
        if ($ace.AccessControlType -eq 'Allow') {
            try {
                $sid = $ace.IdentityReference.Translate(
                    [System.Security.Principal.SecurityIdentifier]).Value
                if ($sid -ne $curSid -and $sid -ne $sysSid) { exit 1 }
            } catch { exit 1 }
        }
    }
    exit 0
} catch {
    [Console]::Error.WriteLine($_)
    exit 1
}
";

    // Pass the path through verbatim so extended-length / UNC paths resolve
    // correctly; see the note in `windows_set_private_acl`.
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("EGREGORE_ACL_PATH", path)
        .output()
        .context("failed to execute PowerShell for Windows ACL inspection")?;

    Ok(output.status.code() == Some(1))
}

/// Checks the Windows ACL on a runtime file before reading credential-bearing
/// content. Fails with `runtime_permissions_unsafe` if any Allow ACE is for a
/// principal other than the current user or SYSTEM. No-ops for missing files.
#[cfg(windows)]
fn check_runtime_file_acl_safe_for_read(path: &Path) -> Result<()> {
    if windows_acl_has_broad_access(path)? {
        return Err(anyhow!(
            "runtime_permissions_unsafe: {} has Allow access for a principal \
             other than the current user or SYSTEM; diagnose with \
             `icacls \"{}\"` and repair by deleting the runtime directory and \
             running `eg daemon start`",
            path.display(),
            path.display(),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn same_mount(child: &Path, parent: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let child_dev = fs::metadata(child)
        .with_context(|| format!("failed to inspect {}", child.display()))?
        .dev();
    let parent_dev = fs::metadata(parent)
        .with_context(|| format!("failed to inspect {}", parent.display()))?
        .dev();
    Ok(child_dev == parent_dev)
}

#[cfg(windows)]
fn same_mount(child: &Path, parent: &Path) -> Result<bool> {
    let child_canonical = child
        .canonicalize()
        .with_context(|| format!("failed to inspect {}", child.display()))?;
    let parent_canonical = parent
        .canonicalize()
        .with_context(|| format!("failed to inspect {}", parent.display()))?;
    Ok(same_mount_canonical_paths(
        &child_canonical,
        &parent_canonical,
    ))
}

#[cfg(windows)]
fn same_mount_canonical_paths(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
}

#[cfg(not(any(unix, windows)))]
#[allow(clippy::missing_const_for_fn, clippy::unnecessary_wraps)]
fn same_mount(_child: &Path, _parent: &Path) -> Result<bool> {
    Ok(true)
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        reject_runtime_symlink_components(parent, "runtime dir")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        enforce_runtime_dir_permissions(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    reject_runtime_symlink(path, "runtime file")?;
    reject_runtime_symlink(&tmp, "runtime file")?;
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        file.write_all(data)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync {}", tmp.display()))?;
    }
    enforce_runtime_file_permissions(&tmp)?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to rename {} to {}", tmp.display(), path.display()))?;
    enforce_runtime_file_permissions(path)
}

fn random_token() -> String {
    let mut bytes = [0_u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    token
}

fn records_hash(records: &[GraphRecord]) -> Result<String> {
    let bytes = serde_json::to_vec(records)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn request_id(prefix: &str, value: &str) -> String {
    let input = format!("{prefix}:{value}:{}", unix_ms());
    format!("{prefix}-{}", blake3::hash(input.as_bytes()).to_hex())
}

fn stable_job_id(scoped_idempotency_key: &str) -> String {
    format!(
        "job-{}",
        blake3::hash(scoped_idempotency_key.as_bytes()).to_hex()
    )
}

fn scoped_idempotency_key(agent_id: &str, route: &str, idempotency_key: &str) -> String {
    stable_triple_key("idempotency", agent_id, route, idempotency_key)
}

fn stable_triple_key(prefix: &str, first: &str, second: &str, third: &str) -> String {
    let mut key =
        String::with_capacity(prefix.len() + first.len() + second.len() + third.len() + 48);
    let _ = write!(
        &mut key,
        "{prefix}:{}:{}:{}:",
        first.len(),
        second.len(),
        third.len()
    );
    key.push_str(first);
    key.push_str(second);
    key.push_str(third);
    key
}

fn stable_pair_key(prefix: &str, left: &str, right: &str) -> String {
    let mut key = String::with_capacity(prefix.len() + left.len() + right.len() + 32);
    let _ = write!(&mut key, "{prefix}:{}:{}:", left.len(), right.len());
    key.push_str(left);
    key.push_str(right);
    key
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

#[cfg(test)]
mod records_response_tests {
    use super::{parse_all_records_response, read_response_head};
    use crate::GraphRecord;

    const EDGE: &str = r#"{"record_type":"edge","id":"codegraph:v12:0000d6ee5a12100cace615dacb8729b21c272a4593d0d6ee286e74b00889feee","schema_version":12,"label":"CALLS","source":"codegraph:v12:46eda1c7a9b0c107584e7e60332d861ced409ef5ce0dbd804a19e74f6ee7a561","target":"codegraph:v12:57d1d78b6da3b83b67692866a859a1dd0062b3e8afadcff6713bf91738f567b1","resolution":"ambiguous","summary":"a calls b"}"#;

    /// The typed parse reads the same records as a parse through a JSON tree.
    #[test]
    fn the_records_read_the_same_as_through_a_json_tree() {
        let body = format!(
            r#"{{"ok":true,"result":{{"records":[{EDGE}],"unknown_schema_versions":[],"snapshot_timestamp":"2026-12-18T17:00:00Z"}}}}"#
        );
        let (records, unknown, at) =
            parse_all_records_response(body.as_bytes()).expect("the body parses");
        let tree: serde_json::Value = serde_json::from_str(&body).expect("JSON");
        let through_tree: Vec<GraphRecord> =
            serde_json::from_value(tree["result"]["records"].clone()).expect("records");
        assert_eq!(
            serde_json::to_value(&records).expect("serializes"),
            serde_json::to_value(&through_tree).expect("serializes"),
        );
        assert_eq!(records.len(), 1);
        assert!(unknown.is_empty());
        assert_eq!(at, "2026-12-18T17:00:00Z");
    }

    /// The optional fields keep their old defaults: no unknown versions, and
    /// an empty snapshot time when it is absent or not a string.
    #[test]
    fn the_optional_fields_default_as_before() {
        for result in [
            r#"{"records":[]}"#,
            r#"{"records":[],"snapshot_timestamp":null}"#,
            r#"{"records":[],"snapshot_timestamp":7}"#,
        ] {
            let body = format!(r#"{{"ok":true,"result":{result}}}"#);
            let (records, unknown, at) =
                parse_all_records_response(body.as_bytes()).expect("parses");
            assert!(records.is_empty(), "{result}");
            assert!(unknown.is_empty(), "{result}");
            assert_eq!(at, "", "{result}");
        }
    }

    /// An answer cut off in the middle is an error, never a smaller store.
    #[test]
    fn a_body_cut_off_is_an_error() {
        let body = format!(r#"{{"ok":true,"result":{{"records":[{EDGE},{EDGE}]}}}}"#);
        for end in [body.len() - 1, body.len() - 3, body.len() / 2] {
            assert!(
                parse_all_records_response(&body.as_bytes()[..end]).is_err(),
                "cut at {end}"
            );
        }
    }

    /// The head is read up to the blank line, and no further.
    #[test]
    fn the_response_head_ends_at_the_blank_line() {
        let mut answer: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 4\r\n\r\nbody";
        assert_eq!(read_response_head(&mut answer).expect("reads"), 401);
        assert_eq!(answer, b"body");
        for cut in ["", "HTTP/1.1 200 OK\r\nContent-", "nonsense\r\n\r\n"] {
            assert!(read_response_head(&mut cut.as_bytes()).is_err(), "{cut:?}");
        }
    }

    /// A body with no records is an error, never an empty store.
    #[test]
    fn a_body_without_records_is_an_error() {
        for body in ["{}", r#"{"ok":true,"result":{}}"#, "not json"] {
            assert!(
                parse_all_records_response(body.as_bytes()).is_err(),
                "{body}"
            );
        }
    }
}

#[cfg(test)]
mod busy_tests {
    use std::time::Duration;

    use super::{
        ApiError, BusyCode, DaemonBusy, DaemonWritePending, HttpResponse, QUEUE_FULL_MAX_WAIT,
        QUEUE_FULL_RETRY_BUDGET, queue_full_wait,
    };

    const FULL: DaemonBusy = DaemonBusy {
        code: BusyCode::QueueFull,
        retry_after_ms: 500,
    };

    /// A full queue is waited out: the daemon's wait first, then double,
    /// up to the longest single wait.
    #[test]
    fn only_the_daemon_envelope_reads_as_a_pending_write() {
        let sent = HttpResponse::error(ApiError::write_pending());
        let body = sent.body.to_string();
        assert!(DaemonWritePending::is_answer(sent.status, &body), "{body}");
        assert!(!DaemonWritePending::is_answer(504, "gateway timeout"));
        assert!(!DaemonWritePending::is_answer(500, &body));
    }

    #[test]
    fn a_full_queue_waits_longer_each_time() {
        let wait =
            |attempt| queue_full_wait(FULL, attempt, Duration::ZERO, QUEUE_FULL_RETRY_BUDGET);
        assert_eq!(wait(0), Some(Duration::from_millis(500)));
        assert_eq!(wait(1), Some(Duration::from_secs(1)));
        assert_eq!(wait(2), Some(Duration::from_secs(2)));
        assert_eq!(wait(10), Some(QUEUE_FULL_MAX_WAIT));
        assert_eq!(wait(u32::MAX), Some(QUEUE_FULL_MAX_WAIT));
    }

    /// The waits stop at the budget: the last one is cut to what is left,
    /// and a spent budget gives the busy answer back.
    #[test]
    fn a_full_queue_waits_no_longer_than_the_budget() {
        let budget = Duration::from_secs(10);
        assert_eq!(
            queue_full_wait(FULL, 5, Duration::from_millis(9_200), budget),
            Some(Duration::from_millis(800))
        );
        assert_eq!(queue_full_wait(FULL, 5, budget, budget), None);
        assert_eq!(
            queue_full_wait(FULL, 0, Duration::ZERO, Duration::ZERO),
            None
        );
    }

    /// A daemon that stops is never waited out.
    #[test]
    fn a_stopping_daemon_is_not_waited_out() {
        let stopping = DaemonBusy {
            code: BusyCode::ShutdownInProgress,
            retry_after_ms: 2_000,
        };
        assert_eq!(
            queue_full_wait(stopping, 0, Duration::ZERO, QUEUE_FULL_RETRY_BUDGET),
            None
        );
    }

    /// The status and body the daemon itself sends for `error`.
    fn sent(error: ApiError) -> (u16, String) {
        let response = HttpResponse::error(error);
        (response.status, response.body.to_string())
    }

    #[test]
    fn the_daemon_rejections_read_back_as_busy_answers() {
        let (status, body) = sent(ApiError::overloaded());
        assert_eq!(
            DaemonBusy::from_response(status, &body),
            Some(DaemonBusy {
                code: BusyCode::QueueFull,
                retry_after_ms: super::QUEUE_FULL_RETRY_AFTER_MS,
            })
        );
        let (status, body) = sent(ApiError::shutdown_in_progress());
        assert_eq!(
            DaemonBusy::from_response(status, &body),
            Some(DaemonBusy {
                code: BusyCode::ShutdownInProgress,
                retry_after_ms: super::SHUTDOWN_RETRY_AFTER_MS,
            })
        );
    }

    #[test]
    fn a_full_queue_is_a_busy_answer_with_its_wait() {
        let body = r#"{"error":{"code":"queue_full","message":"write queue is full","retry_after_ms":500}}"#;
        assert_eq!(
            DaemonBusy::from_response(429, body),
            Some(DaemonBusy {
                code: BusyCode::QueueFull,
                retry_after_ms: 500,
            })
        );
    }

    #[test]
    fn a_shutdown_is_a_busy_answer_with_its_wait() {
        let body = r#"{"error":{"code":"shutdown_in_progress","retry_after_ms":2000}}"#;
        assert_eq!(
            DaemonBusy::from_response(503, body),
            Some(DaemonBusy {
                code: BusyCode::ShutdownInProgress,
                retry_after_ms: 2_000,
            })
        );
    }

    #[test]
    fn a_busy_answer_without_a_wait_takes_the_daemon_default() {
        let body = r#"{"error":{"code":"queue_full"}}"#;
        assert_eq!(
            DaemonBusy::from_response(429, body).map(|busy| busy.retry_after_ms),
            Some(500)
        );
    }

    #[test]
    fn only_the_daemon_envelope_with_its_own_status_is_a_busy_answer() {
        // A bare 429 or 503 comes from a proxy, not the daemon.
        assert_eq!(DaemonBusy::from_response(429, "Too Many Requests"), None);
        assert_eq!(DaemonBusy::from_response(503, ""), None);
        // A code under another status is no busy answer.
        let full = r#"{"error":{"code":"queue_full","retry_after_ms":500}}"#;
        assert_eq!(DaemonBusy::from_response(500, full), None);
        assert_eq!(DaemonBusy::from_response(503, full), None);
        // Another code under 429 is no busy answer.
        let other = r#"{"error":{"code":"internal","retry_after_ms":500}}"#;
        assert_eq!(DaemonBusy::from_response(429, other), None);
    }

    #[test]
    fn each_busy_code_keeps_the_daemon_status_and_code() {
        for code in [BusyCode::QueueFull, BusyCode::ShutdownInProgress] {
            let body = serde_json::json!({ "error": { "code": code.as_str() } }).to_string();
            assert_eq!(
                DaemonBusy::from_response(code.http_status(), &body).map(|busy| busy.code),
                Some(code)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::ingest_records;
    use crate::ir::SCHEMA_VERSION;

    // ── Inline evidence-link source kinds (issue #549) ──────────────────────

    #[test]
    fn decision_may_carry_observes_and_explains_change() {
        for label in [EdgeLabel::Observes, EdgeLabel::ExplainsChange] {
            assert_eq!(
                evidence_link_source_kind_violation(label, NodeKind::Decision),
                None,
                "{} must accept a Decision source",
                label.as_str()
            );
            let target = if label == EdgeLabel::Observes {
                Some(NodeKind::Symbol)
            } else {
                Some(NodeKind::Commit)
            };
            assert!(
                validate_evidence_endpoint_constraints(
                    Some(NodeKind::Decision),
                    label,
                    target,
                    "t"
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn observes_from_a_wrong_source_names_every_allowed_kind() {
        assert_eq!(
            evidence_link_source_kind_violation(EdgeLabel::Observes, NodeKind::AgentTurn)
                .as_deref(),
            Some(
                "evidence link relation 'OBSERVES' requires an Observation or Decision \
                 source node, not AgentTurn"
            )
        );
        assert_eq!(
            evidence_link_source_kind_violation(EdgeLabel::ProducedEvidence, NodeKind::Decision)
                .as_deref(),
            Some(
                "evidence link relation 'PRODUCED_EVIDENCE' requires a ToolCall source node, \
                 not Decision"
            )
        );
        assert!(
            validate_evidence_endpoint_constraints(
                Some(NodeKind::AgentTurn),
                EdgeLabel::Observes,
                Some(NodeKind::Symbol),
                "t"
            )
            .is_err()
        );
    }

    /// Issue #591: a transcript importer's `CommandRun` is `agent_memory:v1:`,
    /// so `PRODUCED_EVIDENCE` accepts that domain, but only for a `CommandRun`.
    #[test]
    fn produced_evidence_accepts_only_an_agent_memory_command_run() {
        let am = "agent_memory:v1:node:command_run";
        let ok = |kind| {
            validate_evidence_endpoint_constraints(
                Some(NodeKind::ToolCall),
                EdgeLabel::ProducedEvidence,
                Some(kind),
                am,
            )
        };
        assert!(ok(NodeKind::CommandRun).is_ok());
        for kind in [
            NodeKind::TestRun,
            NodeKind::Observation,
            NodeKind::Verification,
        ] {
            assert!(
                ok(kind).is_err(),
                "{kind:?} must be refused under agent_memory"
            );
        }
        assert!(
            validate_evidence_endpoint_constraints(
                Some(NodeKind::ToolCall),
                EdgeLabel::ProducedEvidence,
                Some(NodeKind::TestRun),
                "verification:v1:node:test_run",
            )
            .is_ok()
        );
        assert!(
            validate_agent_memory_edge_endpoints(
                "e",
                EdgeLabel::ProducedEvidence,
                "agent_memory:v1:tool_call",
                am,
            )
            .is_ok()
        );
        assert!(
            validate_agent_memory_edge_endpoints(
                "e",
                EdgeLabel::ProducedEvidence,
                "agent_memory:v1:tool_call",
                "artifact:v1:patch",
            )
            .is_err()
        );
    }

    /// Builds a same-id (`n:task`) Task record batch from a forward sequence of
    /// per-record importer attributions: `Some(kind)` mints a Task carrying that
    /// `source_kind`, `None` mints a same-id Task with none (issue #369).
    fn source_kind_batch(sequence: &[Option<&str>]) -> Vec<GraphRecord> {
        sequence
            .iter()
            .map(|attribution| {
                let mut record = GraphRecord::node(
                    "n:task".to_owned(),
                    NodeKind::Task,
                    None,
                    None,
                    Some("task".to_owned()),
                    "task node".to_owned(),
                );
                if let GraphRecord::Node {
                    ref mut source_kind,
                    ..
                } = record
                {
                    *source_kind = attribution.map(str::to_owned).map(Into::into);
                }
                record
            })
            .collect()
    }

    /// One same-node-ID batch shape for the daemon `source_kind` resolution
    /// parity test (issue #369): a name, the forward sequence of per-record
    /// attributions for `n:task`, and the value the daemon must resolve.
    type DaemonSourceKindPermutation = (
        &'static str,
        Vec<Option<&'static str>>,
        Option<&'static str>,
    );

    #[test]
    fn lookup_node_source_kind_matches_shared_batch_helper() -> Result<()> {
        // Issue #369 differential parity: the daemon's real in-batch resolution
        // (`lookup_node_source_kind`, driven over a real EmbeddedAletheiaSink)
        // must resolve a node ID to the SAME value as the shared
        // `GraphRecord::resolve_source_kind_in_batch` helper — the same helper
        // the offline `eg validate` reviewer-identity parity check consults. The
        // empty store makes the `read_back` fallback irrelevant (every batch
        // carries the id), so this pins the in-batch scan exactly. A trailing
        // record with no attribution must SHADOW an earlier one to `None`.
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;

        let permutations: &[DaemonSourceKindPermutation] = &[
            ("single_present", vec![Some("github_pr")], Some("github_pr")),
            ("single_absent", vec![None], None),
            ("present_then_absent", vec![Some("github_pr"), None], None),
            (
                "absent_then_present",
                vec![None, Some("github_pr")],
                Some("github_pr"),
            ),
            (
                "conflicting_values",
                vec![Some("github_pr"), Some("github_issue")],
                Some("github_issue"),
            ),
            (
                "same_value_repeats",
                vec![Some("github_pr"), Some("github_pr")],
                Some("github_pr"),
            ),
        ];

        for (name, sequence, expected) in permutations {
            let records = source_kind_batch(sequence);

            let daemon_resolved = lookup_node_source_kind("n:task", &records, &sink)
                .expect("in-batch source_kind resolution never errors");
            let helper_resolved =
                GraphRecord::resolve_source_kind_in_batch("n:task", &records).flatten();

            assert_eq!(
                daemon_resolved.as_deref(),
                helper_resolved,
                "daemon lookup and shared helper must agree on permutation `{name}`"
            );
            assert_eq!(
                daemon_resolved.as_deref(),
                *expected,
                "daemon lookup must resolve permutation `{name}` to the documented value"
            );
        }
        Ok(())
    }

    /// One per-record shape for the daemon node-kind resolution parity test
    /// (issue #391): a node of a given kind, or a non-node record (edge /
    /// tombstone) sharing record id `n:x` that shadows an earlier node kind.
    #[derive(Clone, Copy)]
    enum NodeKindShape {
        NodeOf(NodeKind),
        EdgeShadow,
        TombstoneShadow,
    }

    /// Builds a same-id (`n:x`) record batch from a forward sequence of per-record
    /// shapes, mirroring the offline validator's `batch_from_node_kinds` helper
    /// (issue #391). A non-node record carries record id `n:x` (its own id, not a
    /// deleted-id) so it shadows an earlier node kind under last-write-wins.
    fn node_kind_batch(sequence: &[NodeKindShape]) -> Vec<GraphRecord> {
        sequence
            .iter()
            .map(|shape| match shape {
                NodeKindShape::NodeOf(kind) => GraphRecord::node(
                    "n:x".to_owned(),
                    *kind,
                    None,
                    None,
                    Some("x".to_owned()),
                    "x node".to_owned(),
                ),
                NodeKindShape::EdgeShadow => GraphRecord::Edge {
                    id: "n:x".to_owned(),
                    schema_version: crate::ir::SCHEMA_VERSION,
                    label: EdgeLabel::Defines,
                    source: "n:a".to_owned(),
                    target: "n:b".to_owned(),
                    confidence: None,
                    resolution: None,
                    frame_resolution: None,
                    frame_index: None,
                    basis: None,
                    call_site_spans: None,
                    is_exhaustive: None,
                    import_scope: None,
                    temporal: None,
                    summary: "x edge".to_owned(),
                    producer: None,
                },
                NodeKindShape::TombstoneShadow => GraphRecord::Tombstone {
                    id: "n:x".to_owned(),
                    schema_version: crate::ir::SCHEMA_VERSION,
                    deleted_id: "n:deleted".to_owned(),
                    summary: "x tombstone".to_owned(),
                    producer: None,
                },
            })
            .collect()
    }

    #[test]
    fn lookup_node_kind_matches_shared_batch_helper() -> Result<()> {
        // Issue #391 differential parity: the daemon's real in-batch resolution
        // (`lookup_node_kind`, driven over a real EmbeddedAletheiaSink) must
        // resolve a record id to the SAME value as the shared
        // `GraphRecord::resolve_node_kind_in_batch` helper — the same helper the
        // offline `eg validate` kind gates consult. The empty store makes the
        // `read_back` fallback resolve `None` for the absent case; every other
        // batch carries the id, pinning the in-batch scan exactly. A trailing
        // non-node record must SHADOW an earlier node kind to `None`.
        use NodeKindShape::{EdgeShadow, NodeOf, TombstoneShadow};
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;

        let permutations: &[(&str, Vec<NodeKindShape>, Option<NodeKind>)] = &[
            (
                "single_node",
                vec![NodeOf(NodeKind::Symbol)],
                Some(NodeKind::Symbol),
            ),
            (
                "node_then_node_different_kind",
                vec![NodeOf(NodeKind::Task), NodeOf(NodeKind::Symbol)],
                Some(NodeKind::Symbol),
            ),
            (
                "node_then_edge_shadow",
                vec![NodeOf(NodeKind::Symbol), EdgeShadow],
                None,
            ),
            (
                "node_then_tombstone_shadow",
                vec![NodeOf(NodeKind::Symbol), TombstoneShadow],
                None,
            ),
            ("absent", vec![], None),
            (
                "same_kind_repeats",
                vec![NodeOf(NodeKind::Task), NodeOf(NodeKind::Task)],
                Some(NodeKind::Task),
            ),
        ];

        for (name, sequence, expected) in permutations {
            let records = node_kind_batch(sequence);

            let daemon_resolved = lookup_node_kind("n:x", &records, &sink)
                .expect("in-batch node-kind resolution never errors");
            let helper_resolved =
                GraphRecord::resolve_node_kind_in_batch("n:x", &records).flatten();

            assert_eq!(
                daemon_resolved, helper_resolved,
                "daemon lookup and shared helper must agree on permutation `{name}`"
            );
            assert_eq!(
                daemon_resolved, *expected,
                "daemon lookup must resolve permutation `{name}` to the documented value"
            );
        }
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn repeated_id_last_write_kind_gates_agree_with_validate() -> Result<()> {
        // Issue #391 differential parity: for the adversarial repeated-ID batch (a
        // valid kind first, then a wrong last-write kind), the daemon's
        // `validate_project_edge` (`lookup_node_kind` + `validate_project_edge_kinds`)
        // and the offline `eg validate` must AGREE on reject, across every
        // kind-gated project edge; and the normal same-kind history re-emit must
        // agree on ACCEPT. The daemon reverse-scans to the last-write kind, so an
        // earlier valid kind never masks a trailing wrong one — the exact bug the
        // offline validator's former set-any-match diverged on.

        // A node carrying an importer source_kind, mirroring the batch shapes the
        // offline validator's behavioral tests use.
        fn kinded(id: &str, kind: NodeKind, source_kind: Option<&str>) -> GraphRecord {
            let mut record = GraphRecord::node(
                id.to_owned(),
                kind,
                None,
                None,
                Some("n".to_owned()),
                "node".to_owned(),
            );
            if let GraphRecord::Node {
                source_kind: sk, ..
            } = &mut record
            {
                *sk = source_kind.map(str::to_owned).map(Into::into);
            }
            record
        }

        // (name, edge label, source id, target id, batch, expect_reject)
        struct Case {
            name: &'static str,
            label: EdgeLabel,
            source: &'static str,
            target: &'static str,
            batch: Vec<GraphRecord>,
            expect_reject: bool,
        }

        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;

        let cases = vec![
            Case {
                name: "merged_as_source_shadowed_to_symbol",
                label: EdgeLabel::MergedAs,
                source: "n:pr",
                target: "n:commit",
                batch: vec![
                    kinded("n:pr", NodeKind::Task, Some("github_pr")),
                    kinded("n:pr", NodeKind::Symbol, Some("github_pr")),
                    kinded("n:commit", NodeKind::Commit, None),
                ],
                expect_reject: true,
            },
            Case {
                name: "merged_as_target_shadowed_to_symbol",
                label: EdgeLabel::MergedAs,
                source: "n:pr",
                target: "n:commit",
                batch: vec![
                    kinded("n:pr", NodeKind::Task, Some("github_pr")),
                    kinded("n:commit", NodeKind::Commit, None),
                    kinded("n:commit", NodeKind::Symbol, None),
                ],
                expect_reject: true,
            },
            Case {
                name: "reviewed_by_source_shadowed_to_symbol",
                label: EdgeLabel::ReviewedBy,
                source: "n:review",
                target: "n:id",
                batch: vec![
                    kinded("n:review", NodeKind::Review, Some("github_review")),
                    kinded("n:review", NodeKind::Symbol, Some("github_review")),
                    kinded("n:id", NodeKind::ExternalIdentity, None),
                ],
                expect_reject: true,
            },
            Case {
                name: "requested_review_from_source_shadowed_to_symbol",
                label: EdgeLabel::RequestedReviewFrom,
                source: "n:task",
                target: "n:id",
                batch: vec![
                    kinded("n:task", NodeKind::Task, Some("github_pr")),
                    kinded("n:task", NodeKind::Symbol, Some("github_pr")),
                    kinded("n:id", NodeKind::ExternalIdentity, None),
                ],
                expect_reject: true,
            },
            Case {
                name: "same_kind_re_emit_stays_clean",
                label: EdgeLabel::MergedAs,
                source: "n:pr",
                target: "n:commit",
                batch: vec![
                    kinded("n:pr", NodeKind::Task, Some("github_pr")),
                    kinded("n:pr", NodeKind::Task, Some("github_pr")),
                    kinded("n:commit", NodeKind::Commit, None),
                ],
                expect_reject: false,
            },
            Case {
                // Issue #391 last-write shadow: the target `n:commit` is a present
                // Commit, then re-emitted as a non-node record (an edge whose own
                // id is `n:commit`) that shadows the kind to `None` under
                // last-write. The daemon's `lookup_node_kind` returns `None` and
                // rejects; offline `validate` fires the target-kind gate on the
                // same resolved `None`. Both reject — and neither double-reports
                // (the node is present, so no dangling).
                name: "merged_as_target_node_then_edge_shadow",
                label: EdgeLabel::MergedAs,
                source: "n:pr",
                target: "n:commit",
                batch: vec![
                    kinded("n:pr", NodeKind::Task, Some("github_pr")),
                    kinded("n:commit", NodeKind::Commit, None),
                    GraphRecord::Edge {
                        id: "n:commit".to_owned(),
                        schema_version: crate::ir::SCHEMA_VERSION,
                        label: EdgeLabel::References,
                        source: "n:pr".to_owned(),
                        target: "n:pr".to_owned(),
                        confidence: None,
                        resolution: None,
                        frame_resolution: None,
                        frame_index: None,
                        basis: None,
                        call_site_spans: None,
                        is_exhaustive: None,
                        import_scope: None,
                        temporal: None,
                        summary: "shadow".to_owned(),
                        producer: None,
                    },
                ],
                expect_reject: true,
            },
        ];

        for case in &cases {
            // Daemon path: lookup_node_kind + validate_project_edge_kinds.
            let daemon = validate_project_edge(
                "e:test",
                PROJECT_SCHEMA_VERSION,
                case.label,
                case.source,
                case.target,
                None,
                &case.batch,
                &sink,
            );
            assert_eq!(
                daemon.is_err(),
                case.expect_reject,
                "daemon validate_project_edge must {} case `{}`",
                if case.expect_reject {
                    "reject"
                } else {
                    "accept"
                },
                case.name
            );

            // Offline path: the same batch plus the edge record.
            let mut offline_batch = case.batch.clone();
            offline_batch.push(GraphRecord::edge(
                case.label,
                case.source.to_owned(),
                case.target.to_owned(),
                None,
                "edge".to_owned(),
            ));
            let report = crate::validate::validate_records(&offline_batch);
            let kind_gated = report.diagnostics.iter().any(|d| {
                matches!(
                    d.code,
                    crate::validate::EDGE_SOURCE_KIND_VIOLATION
                        | crate::validate::EDGE_TARGET_KIND_VIOLATION
                )
            });
            assert_eq!(
                kind_gated,
                case.expect_reject,
                "offline validate must {} case `{}` at a kind gate",
                if case.expect_reject {
                    "reject"
                } else {
                    "accept"
                },
                case.name
            );
        }
        Ok(())
    }

    /// A read-deadline expiry must report ONE stable error kind, whatever the
    /// platform calls it.
    ///
    /// `SO_RCVTIMEO` expiry surfaces as `WouldBlock` on Unix and `TimedOut` on
    /// Windows. Propagating the raw kind made the error a caller sees depend on
    /// WHERE the deadline landed — between reads (`TimedOut`, from
    /// `set_request_read_timeout`) or during one (`WouldBlock`) — so the same
    /// condition was reported two different ways, decided by a race. That is
    /// what made `request_read_uses_total_deadline_for_slow_headers` flaky.
    #[test]
    fn read_deadline_expiry_is_normalized_to_timed_out() -> Result<()> {
        // Both platform spellings are recognized; unrelated errors are not.
        assert!(is_read_deadline_expiry(&io::Error::from(
            io::ErrorKind::WouldBlock
        )));
        assert!(is_read_deadline_expiry(&io::Error::from(
            io::ErrorKind::TimedOut
        )));
        assert!(!is_read_deadline_expiry(&io::Error::from(
            io::ErrorKind::UnexpectedEof
        )));

        // ...and a real expiry through the socket path reports `TimedOut`
        // whichever kind this OS produced. Deterministic: the client connects
        // and never sends, so the deadline always expires mid-read.
        let listener = TcpListener::bind("127.0.0.1:0").context("listener should bind")?;
        let address = listener.local_addr().context("listener should have addr")?;
        let _client = TcpStream::connect(address).context("client should connect")?;
        let (mut server, _) = listener.accept().context("server should accept")?;
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .context("read timeout should be settable")?;
        let mut chunk = [0_u8; 16];
        let error = read_within_deadline(&mut server, &mut chunk)
            .expect_err("a silent client must trip the read deadline");
        assert_eq!(
            error.kind(),
            io::ErrorKind::TimedOut,
            "a read-deadline expiry must always surface as TimedOut"
        );
        Ok(())
    }

    #[test]
    fn request_read_uses_total_deadline_for_slow_headers() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").context("test listener should bind")?;
        let address = listener
            .local_addr()
            .context("test listener should have a local address")?;
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("client should connect");
            let started = Instant::now();
            let result = read_http_request(
                &mut stream,
                &TokenRotationState::new("test-token".to_owned(), None),
            );
            (started.elapsed(), result.map_err(|error| error.kind()))
        });
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(address).expect("client should connect");
            for byte in b"POST /v1/" {
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(400));
            }
        });

        let (elapsed, result) = server
            .join()
            .expect("server request reader should finish cleanly");
        client
            .join()
            .expect("slow client writer should finish cleanly");

        assert!(
            matches!(result, Err(io::ErrorKind::TimedOut)),
            "slow request should time out, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "slow request headers should be bounded by a total read deadline"
        );
        Ok(())
    }

    #[test]
    fn query_timeout_includes_waiting_for_sink_read_lock() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink = Arc::new(RwLock::new(
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?,
        ));
        let write_guard = sink
            .write()
            .map_err(|_| anyhow!("embedded sink lock poisoned"))?;
        let (write_tx, _write_rx) = mpsc::sync_channel(1);
        let idempotency_path = temp.path().join("idempotency.json");
        let idempotency = Arc::new(Mutex::new(
            IdempotencyStore::load(idempotency_path).context("idempotency store")?,
        ));
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("test-token".to_owned(), None)),
            store_identity: store_identity_text(temp.path()),
            sink: Arc::clone(&sink),
            write_tx,
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(1)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };
        let request = HttpRequest {
            method: "POST".to_owned(),
            path: "/v1/query".to_owned(),
            headers: HashMap::new(),
            body: serde_json::to_vec(&json!({
                "request_id": "locked-query",
                "agent_id": "test-agent",
                "verb": "get_records",
                "params": { "record_ids": ["codegraph:v3:missing"] },
                "budget": { "timeout_ms": 1_u64 }
            }))?,
        };

        let started = Instant::now();
        let response = handle_query(&request, &state);
        assert_eq!(response.status, 408);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "query timeout should include waiting for the read lock"
        );
        drop(write_guard);
        Ok(())
    }

    #[test]
    fn committed_idempotency_replay_precedes_schema_version_validation() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink = Arc::new(RwLock::new(
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?,
        ));
        let record = GraphRecord::node(
            "codegraph:v3:committed-schema-replay".to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "committed replay from a future schema".to_owned(),
        )
        .with_domain("codegraph", crate::ir::SCHEMA_VERSION + 1);
        let payload_hash = records_hash(std::slice::from_ref(&record))?;
        let cached_response = DaemonIngestResponse {
            attempted: 1,
            succeeded: 1,
            failed: 0,
            failures: Vec::new(),
            record_ids: vec![record.id().to_owned()],
            idempotent: false,
            // The cached entry describes the original committed write
            // (issue #130).
            inserted: 1,
            unchanged: 0,
        };
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::from([(
                "committed-key".to_owned(),
                IdempotencyEntry::Committed {
                    payload_hash: payload_hash.clone(),
                    response: cached_response,
                    committed_at_unix_ms: None,
                },
            )]),
        )));
        let (response_tx, response_rx) = mpsc::channel();
        let command = WriteCommand {
            idempotency_key: "committed-key".to_owned(),
            payload_hash,
            records: vec![record],
            dangling_citation_policy: DanglingCitationPolicy::default(),
            persist_indexes: true,
            ticket: Arc::new(WriteTicket::new()),
            response_tx,
        };

        let response = apply_write(
            &command,
            &sink,
            &idempotency,
            &StoreSnapshots::default(),
            &WriteTimings::default(),
        )
        .map_err(|error| anyhow!(error.message))?;

        assert_eq!(response.succeeded, 1);
        assert!(response.idempotent);
        drop(response_rx);
        Ok(())
    }

    #[test]
    fn read_routes_preserve_unknown_schema_version_errors() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let record_id = "codegraph:v3:future-read-node".to_owned();
        let record = GraphRecord::node(
            record_id.clone(),
            NodeKind::Symbol,
            Some("src/lib.rs".to_owned()),
            None,
            Some("future_read_node".to_owned()),
            "read path future schema fixture".to_owned(),
        );
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let report = ingest_records(std::slice::from_ref(&record), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");
        raw_sink
            .force_latest_node_schema_version_for_test(&record_id, crate::ir::SCHEMA_VERSION + 1)
            .map_err(|error| anyhow!(error.to_string()))?;
        let sink = Arc::new(RwLock::new(raw_sink));
        let (write_tx, _write_rx) = mpsc::sync_channel(1);
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("test-token".to_owned(), None)),
            store_identity: store_identity_text(temp.path()),
            sink,
            write_tx,
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(1)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };

        let read_response = handle_get_record(&record_id, &state);
        assert_eq!(read_response.status, 422);
        assert_eq!(
            read_response.body["error"]["code"],
            UNKNOWN_SCHEMA_VERSION_CODE
        );

        let query_request = HttpRequest {
            method: "POST".to_owned(),
            path: "/v1/query".to_owned(),
            headers: HashMap::new(),
            body: serde_json::to_vec(&json!({
                "request_id": "future-read-query",
                "agent_id": "test-agent",
                "verb": "get_records",
                "params": { "record_ids": [record_id] }
            }))?,
        };
        let query_response = handle_query(&query_request, &state);
        assert_eq!(query_response.status, 422);
        assert_eq!(
            query_response.body["error"]["code"],
            UNKNOWN_SCHEMA_VERSION_CODE
        );
        Ok(())
    }

    /// Issue #231: after `eg forget` writes a retraction event plus an active
    /// tombstone, the daemon's direct-lookup read surfaces (`GET
    /// /v1/records/{id}` and the `get_records` query verb) must suppress the
    /// retracted record instead of serving its content to anyone who knows
    /// the handle. The retraction event and the tombstone themselves stay
    /// fetchable — they are part of the current view and the audit trail.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn direct_record_reads_suppress_actively_retracted_records() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let obs_id = agent_memory_stable_id(&["node", "observation", "sess-forget", "0"]);
        let mut record = GraphRecord::node(
            obs_id.clone(),
            NodeKind::Observation,
            None,
            None,
            Some("observation".to_owned()),
            "agent observation".to_owned(),
        );
        if let GraphRecord::Node {
            ref mut schema_version,
            ref mut text,
            ref mut agent_id,
            ref mut session_id,
            ref mut observed_at,
            ..
        } = record
        {
            *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
            *text = Some("the parser silently skips empty input".into());
            *agent_id = Some("agent-1".into());
            *session_id = Some("sess-forget".into());
            *observed_at = Some("2026-06-01T00:00:00Z".into());
        }
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let report = ingest_records(std::slice::from_ref(&record), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");

        // Retract the observation exactly as `eg forget` does: resolve over
        // the current view, then persist the event node and the tombstone.
        let current = raw_sink
            .read_all_records()
            .map_err(|error| anyhow!(error.to_string()))?;
        let request = crate::forget::ForgetRequest {
            handle: obs_id.clone(),
            reason: "leaked customer detail".to_owned(),
            retracted_by: "op-1".to_owned(),
            transaction_time: Some("2026-07-01T00:00:00Z".to_owned()),
        };
        let crate::forget::ForgetOutcome::Retracted {
            event,
            records: generated,
        } = crate::forget::retract_from_records(&current, &request)
            .map_err(|error| anyhow!(format!("{error:?}")))?
        else {
            anyhow::bail!("expected Retracted outcome");
        };
        let report = ingest_records(&generated, &mut raw_sink);
        assert!(report.is_success(), "{report:?}");

        let sink = Arc::new(RwLock::new(raw_sink));
        let (write_tx, _write_rx) = mpsc::sync_channel(1);
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("test-token".to_owned(), None)),
            store_identity: store_identity_text(temp.path()),
            sink,
            write_tx,
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(1)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };

        // Direct lookup must not serve the retracted record's content.
        let response = handle_get_record(&obs_id, &state);
        assert_eq!(response.status, 200);
        assert_eq!(
            response.body["result"]["record"],
            serde_json::Value::Null,
            "retracted record must not be fetchable by handle: {}",
            response.body
        );

        // The audit trail stays fetchable: the retraction event and the
        // tombstone are part of the transaction-time-current view.
        let response = handle_get_record(&event.retraction_id, &state);
        assert_eq!(response.status, 200);
        assert_eq!(response.body["result"]["record"]["id"], event.retraction_id);
        let response = handle_get_record(&event.tombstone_id, &state);
        assert_eq!(response.status, 200);
        assert_eq!(response.body["result"]["record"]["id"], event.tombstone_id);

        // The `get_records` query verb reads the same suppression.
        let query_request = HttpRequest {
            method: "POST".to_owned(),
            path: "/v1/query".to_owned(),
            headers: HashMap::new(),
            body: serde_json::to_vec(&json!({
                "request_id": "retracted-get-records",
                "agent_id": "test-agent",
                "domain": "agent_memory",
                "verb": "get_records",
                "params": { "record_ids": [obs_id] }
            }))?,
        };
        let response = handle_query(&query_request, &state);
        assert_eq!(response.status, 200);
        let rows = response.body["result"]["records"]
            .as_array()
            .context("records array")?;
        assert!(
            rows.is_empty(),
            "retracted record must not leak through get_records: {}",
            response.body
        );
        Ok(())
    }

    /// Issue #231: `GET /v1/records` is the daemon's bulk read surface (it
    /// backs `DaemonClient::get_all_records`, `eg inspect --daemon`, and the
    /// MCP tools). After `eg forget`, the retracted record's content must not
    /// be serialized to callers — only the tombstone and the retraction event
    /// remain visible, so the fact of the retraction stays auditable while
    /// the retracted text is gone from every transaction-time-current lane.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn get_all_records_suppresses_actively_retracted_record_content() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let obs_id = agent_memory_stable_id(&["node", "observation", "sess-forget-all", "0"]);
        let mut record = GraphRecord::node(
            obs_id.clone(),
            NodeKind::Observation,
            None,
            None,
            Some("observation".to_owned()),
            "agent observation".to_owned(),
        );
        if let GraphRecord::Node {
            ref mut schema_version,
            ref mut text,
            ref mut agent_id,
            ref mut session_id,
            ref mut observed_at,
            ..
        } = record
        {
            *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
            *text = Some("leaked-customer-name-acme-corp".into());
            *agent_id = Some("agent-1".into());
            *session_id = Some("sess-forget-all".into());
            *observed_at = Some("2026-06-01T00:00:00Z".into());
        }
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let report = ingest_records(std::slice::from_ref(&record), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");

        // Retract the observation exactly as `eg forget` does: resolve over
        // the current view, then persist the event node and the tombstone.
        let current = raw_sink
            .read_all_records()
            .map_err(|error| anyhow!(error.to_string()))?;
        let request = crate::forget::ForgetRequest {
            handle: obs_id.clone(),
            reason: "leaked customer detail".to_owned(),
            retracted_by: "op-1".to_owned(),
            transaction_time: Some("2026-07-01T00:00:00Z".to_owned()),
        };
        let crate::forget::ForgetOutcome::Retracted {
            event,
            records: generated,
        } = crate::forget::retract_from_records(&current, &request)
            .map_err(|error| anyhow!(format!("{error:?}")))?
        else {
            anyhow::bail!("expected Retracted outcome");
        };
        let report = ingest_records(&generated, &mut raw_sink);
        assert!(report.is_success(), "{report:?}");

        let sink = Arc::new(RwLock::new(raw_sink));
        let (write_tx, _write_rx) = mpsc::sync_channel(1);
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("test-token".to_owned(), None)),
            store_identity: store_identity_text(temp.path()),
            sink,
            write_tx,
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(1)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };

        let response = handle_get_all_records(&state);
        assert_eq!(response.status, 200);
        let body = records_body(&response)?;
        let records = body["result"]["records"]
            .as_array()
            .context("records array")?;
        let returned_ids: Vec<&str> = records
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert!(
            !returned_ids.contains(&obs_id.as_str()),
            "retracted record must not appear in GET /v1/records: {body}"
        );
        let serialized = body.to_string();
        assert!(
            !serialized.contains("leaked-customer-name-acme-corp"),
            "retracted record text must not be serialized to /v1/records callers: {serialized}"
        );

        // The audit trail stays served: the retraction event node and the
        // tombstone are part of the transaction-time-current view.
        assert!(
            returned_ids.contains(&event.retraction_id.as_str()),
            "retraction event must stay visible in GET /v1/records: {body}"
        );
        assert!(
            returned_ids.contains(&event.tombstone_id.as_str()),
            "retraction tombstone must stay visible in GET /v1/records: {body}"
        );
        Ok(())
    }

    /// Issue #231 (round 6): when a forgotten record is later revived by a
    /// re-ingest of the same stable ID, its retraction tombstone goes stale
    /// and no longer suppresses that ID. The bulk `GET /v1/records` surface
    /// must then serialize only the current (restored) version — never the
    /// pre-retraction physical version that still sits in the store — and
    /// must not re-serve the stale tombstone (order-based consumers would
    /// use it to re-suppress the revived record). The retraction event node
    /// stays visible, so the retraction remains auditable.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn get_all_records_after_revive_never_serializes_pre_retraction_content() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let obs_id = agent_memory_stable_id(&["node", "observation", "sess-forget-revive", "0"]);
        let make_observation = |text: &str, observed_at: &str| {
            let mut record = GraphRecord::node(
                obs_id.clone(),
                NodeKind::Observation,
                None,
                None,
                Some("observation".to_owned()),
                "agent observation".to_owned(),
            );
            if let GraphRecord::Node {
                ref mut schema_version,
                text: ref mut record_text,
                ref mut agent_id,
                ref mut session_id,
                observed_at: ref mut record_observed_at,
                ..
            } = record
            {
                *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
                *record_text = Some(text.to_owned().into());
                *agent_id = Some("agent-1".into());
                *session_id = Some("sess-forget-revive".into());
                *record_observed_at = Some(observed_at.to_owned().into());
            }
            record
        };
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let original = make_observation("pre-retraction-secret-zeta", "2026-06-01T00:00:00Z");
        let report = ingest_records(std::slice::from_ref(&original), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");

        // Retract the observation exactly as `eg forget` does: resolve over
        // the current view, then persist the event node and the tombstone.
        let current = raw_sink
            .read_all_records()
            .map_err(|error| anyhow!(error.to_string()))?;
        let request = crate::forget::ForgetRequest {
            handle: obs_id.clone(),
            reason: "leaked customer detail".to_owned(),
            retracted_by: "op-1".to_owned(),
            transaction_time: Some("2026-07-01T00:00:00Z".to_owned()),
        };
        let crate::forget::ForgetOutcome::Retracted {
            event,
            records: generated,
        } = crate::forget::retract_from_records(&current, &request)
            .map_err(|error| anyhow!(format!("{error:?}")))?
        else {
            anyhow::bail!("expected Retracted outcome");
        };
        let report = ingest_records(&generated, &mut raw_sink);
        assert!(report.is_success(), "{report:?}");

        // Revive the stable ID with an updated version: the retraction
        // tombstone is now stale and no longer suppresses the handle.
        let restored = make_observation("post-revive-replacement-text", "2026-07-02T00:00:00Z");
        let report = ingest_records(std::slice::from_ref(&restored), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");

        let sink = Arc::new(RwLock::new(raw_sink));
        let (write_tx, _write_rx) = mpsc::sync_channel(1);
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("test-token".to_owned(), None)),
            store_identity: store_identity_text(temp.path()),
            sink,
            write_tx,
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(1)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };

        let response = handle_get_all_records(&state);
        assert_eq!(response.status, 200);
        let body = records_body(&response)?;
        let records = body["result"]["records"]
            .as_array()
            .context("records array")?;
        let returned_ids: Vec<&str> = records
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert_eq!(
            returned_ids
                .iter()
                .filter(|id| **id == obs_id.as_str())
                .count(),
            1,
            "revived record must appear exactly once in GET /v1/records: {body}"
        );
        let serialized = body.to_string();
        assert!(
            !serialized.contains("pre-retraction-secret-zeta"),
            "pre-retraction content must never be serialized after a revive: {serialized}"
        );
        assert!(
            serialized.contains("post-revive-replacement-text"),
            "restored record content must be served: {serialized}"
        );
        assert!(
            returned_ids.contains(&event.retraction_id.as_str()),
            "retraction event must stay visible in GET /v1/records: {body}"
        );
        assert!(
            !returned_ids.contains(&event.tombstone_id.as_str()),
            "stale retraction tombstone must not be re-served (consumers would \
             re-suppress the revived record): {body}"
        );
        Ok(())
    }

    #[test]
    fn lock_contention_classifier_does_not_hide_other_io_errors() {
        assert!(lock_error_is_contention(&FileTryLockError::WouldBlock));
        assert!(!lock_error_is_contention(&FileTryLockError::Error(
            io::Error::from(io::ErrorKind::PermissionDenied)
        )));
        assert!(!lock_error_is_contention(&FileTryLockError::Error(
            io::Error::from(io::ErrorKind::Unsupported)
        )));
    }

    #[test]
    fn stopped_metadata_is_not_rewritten_as_crashed_during_start_preflight() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        let metadata = DaemonMetadata {
            schema_version: DAEMON_RUNTIME_SCHEMA_VERSION,
            pid: 999_990,
            address: "127.0.0.1:9".to_owned(),
            token: "stopped-token".to_owned(),
            data_dir: store_identity_dir(&data_dir),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            started_at_unix_ms: 0,
            state: DaemonState::Stopped,
            api_version: None,
            transports: None,
            token_expires_at_unix_ms: None,
            daemons_index_url: None,
            storage_mode: "plaintext".to_owned(),
            key_source: None,
        };
        write_metadata(&data_dir, &metadata)?;

        assert!(mark_metadata_crashed_if_store_unleased(&data_dir)?);

        let metadata = read_metadata(&data_dir)?;
        assert_eq!(
            metadata.state,
            DaemonState::Stopped,
            "gracefully stopped metadata must remain stopped during preflight"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn foreground_daemon_preserves_non_contention_lease_errors() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        let metadata = DaemonMetadata {
            schema_version: DAEMON_RUNTIME_SCHEMA_VERSION,
            pid: 999_989,
            address: "127.0.0.1:9".to_owned(),
            token: "unsafe-lock-token".to_owned(),
            data_dir: store_identity_dir(&data_dir),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            started_at_unix_ms: 0,
            state: DaemonState::Running,
            api_version: None,
            transports: None,
            token_expires_at_unix_ms: None,
            daemons_index_url: None,
            storage_mode: "plaintext".to_owned(),
            key_source: None,
        };
        write_metadata(&data_dir, &metadata)?;
        let runtime_dir = runtime_dir(&data_dir);
        let target = temp.path().join("target-lock");
        fs::write(&target, "target").context("lock target should write")?;
        std::os::unix::fs::symlink(&target, runtime_dir.join(LOCK_FILE))
            .context("lock symlink should be created")?;

        let error = run_foreground(&DaemonConfig::new(data_dir))
            .expect_err("unsafe runtime lock error should abort foreground startup");
        assert!(
            error.to_string().contains("runtime_permissions_unsafe"),
            "foreground startup should preserve the lock acquisition error, got {error:#}"
        );
        assert!(
            !error.to_string().contains("daemon already running for"),
            "non-contention lock errors must not be rewritten as already-running: {error:#}"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_mount_identity_detects_canonical_parent_boundary() {
        assert!(same_mount_canonical_paths(
            Path::new(r"C:\repo\mounted\work"),
            Path::new(r"C:\repo\mounted")
        ));
        assert!(!same_mount_canonical_paths(
            Path::new(r"D:\mounted-target\work"),
            Path::new(r"C:\repo")
        ));
    }

    #[test]
    fn cross_key_exact_current_node_replay_does_not_duplicate_observation() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink = Arc::new(RwLock::new(
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?,
        ));
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let record = GraphRecord::node(
            "codegraph:v3:cross-key-current-node".to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "same current node".to_owned(),
        );

        for idempotency_key in ["first-key", "second-key"] {
            let (response_tx, response_rx) = mpsc::channel();
            let command = WriteCommand {
                idempotency_key: idempotency_key.to_owned(),
                payload_hash: records_hash(std::slice::from_ref(&record))?,
                records: vec![record.clone()],
                dangling_citation_policy: DanglingCitationPolicy::default(),
                persist_indexes: true,
                ticket: Arc::new(WriteTicket::new()),
                response_tx,
            };
            let response = apply_write(
                &command,
                &sink,
                &idempotency,
                &StoreSnapshots::default(),
                &WriteTimings::default(),
            )
            .map_err(|error| anyhow!(error.message))?;
            assert_eq!(response.succeeded, 1);
            drop(response_rx);
        }

        {
            let sink = sink
                .read()
                .map_err(|_| anyhow!("embedded sink lock poisoned"))?;
            assert_eq!(
                sink.node_observation_count_for_test("codegraph:v3:cross-key-current-node"),
                1
            );
            drop(sink);
        }
        Ok(())
    }

    #[test]
    fn cross_key_exact_edge_replay_does_not_duplicate_observation() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink = Arc::new(RwLock::new(
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?,
        ));
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let file_id = "codegraph:v3:cross-key-edge-file".to_owned();
        let symbol_id = "codegraph:v3:cross-key-edge-symbol".to_owned();
        let edge = GraphRecord::edge(
            EdgeLabel::Defines,
            file_id.clone(),
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "same current edge".to_owned(),
        );
        let records = vec![
            GraphRecord::node(
                file_id,
                NodeKind::File,
                Some("src/lib.rs".to_owned()),
                None,
                Some("src/lib.rs".to_owned()),
                "file endpoint".to_owned(),
            ),
            GraphRecord::node(
                symbol_id,
                NodeKind::Symbol,
                Some("src/lib.rs".to_owned()),
                None,
                Some("stable".to_owned()),
                "symbol endpoint".to_owned(),
            ),
            edge.clone(),
        ];

        for idempotency_key in ["first-key", "second-key"] {
            let (response_tx, response_rx) = mpsc::channel();
            let command = WriteCommand {
                idempotency_key: idempotency_key.to_owned(),
                payload_hash: records_hash(&records)?,
                records: records.clone(),
                dangling_citation_policy: DanglingCitationPolicy::default(),
                persist_indexes: true,
                ticket: Arc::new(WriteTicket::new()),
                response_tx,
            };
            let response = apply_write(
                &command,
                &sink,
                &idempotency,
                &StoreSnapshots::default(),
                &WriteTimings::default(),
            )
            .map_err(|error| anyhow!(error.message))?;
            assert_eq!(response.succeeded, 3);
            drop(response_rx);
        }

        {
            let sink = sink
                .read()
                .map_err(|_| anyhow!("embedded sink lock poisoned"))?;
            assert_eq!(sink.edge_observation_count_for_test(edge.id()), 1);
            drop(sink);
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn build_pressure_test_state(
        temp: &Path,
        capacity: usize,
    ) -> Result<(
        ServerState,
        mpsc::SyncSender<WriteCommand>,
        mpsc::Receiver<WriteCommand>,
    )> {
        let sink = Arc::new(RwLock::new(
            EmbeddedAletheiaSink::open(temp).map_err(|error| anyhow!(error.to_string()))?,
        ));
        let (write_tx, write_rx) = mpsc::sync_channel(capacity);
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.join("idempotency.json"),
            BTreeMap::new(),
        )));
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("test-token".to_owned(), None)),
            store_identity: store_identity_text(temp),
            sink,
            write_tx: write_tx.clone(),
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(capacity)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };
        // The caller keeps `write_rx` alive so the bounded channel reports
        // `Full` (not `Disconnected`) once its buffer fills.
        Ok((state, write_tx, write_rx))
    }

    #[test]
    fn an_ingest_payload_persists_its_indexes_unless_it_defers() {
        let plain: IngestPayload = serde_json::from_value(json!({"records": []})).unwrap();
        assert_eq!(plain.persist_indexes, None);
        let deferred: IngestPayload =
            serde_json::from_value(json!({"records": [], "persist_indexes": false})).unwrap();
        assert_eq!(deferred.persist_indexes, Some(false));
        assert!(
            serde_json::from_value::<IngestPayload>(
                json!({"records": [], "persist_indexes": "no"})
            )
            .is_err()
        );
    }

    fn dummy_write_command() -> WriteCommand {
        let (response_tx, _response_rx) = mpsc::channel();
        WriteCommand {
            idempotency_key: "queue-filler".to_owned(),
            payload_hash: "queue-filler-hash".to_owned(),
            records: Vec::new(),
            dangling_citation_policy: DanglingCitationPolicy::default(),
            persist_indexes: true,
            ticket: Arc::new(WriteTicket::new()),
            response_tx,
        }
    }

    #[test]
    fn pressure_tracker_reports_idle_busy_saturated_and_recovers() {
        let tracker = PressureTracker::new(2); // recovery watermark = 1
        assert_eq!(tracker.state(), PressureState::Idle);

        // Fill the queue to capacity so a rejection reflects a genuinely full
        // queue (in flight above the recovery watermark).
        tracker.on_enqueue();
        tracker.on_enqueue();
        assert_eq!(tracker.state(), PressureState::Busy);

        // First rejection raises saturation and emits exactly one entry event.
        tracker.on_reject("records/ingest", "req-1");
        assert_eq!(tracker.state(), PressureState::Saturated);
        // A second rejection while already saturated bumps the counter but does
        // not emit a duplicate transition event.
        tracker.on_reject("records/ingest", "req-2");
        assert_eq!(tracker.total_rejections.load(Ordering::SeqCst), 2);
        assert_eq!(tracker.saturation_transitions.load(Ordering::SeqCst), 1);

        let entry_events: Vec<_> = tracker
            .events_snapshot()
            .into_iter()
            .filter(|event| event.transition == "entered_saturation")
            .collect();
        assert_eq!(
            entry_events.len(),
            1,
            "exactly one entry event per saturation"
        );
        assert_eq!(entry_events[0].code, "queue_full");
        assert_eq!(entry_events[0].operation, "records/ingest");
        assert_eq!(entry_events[0].request_id, "req-1");

        // Drain below the recovery watermark: saturation clears and one exit
        // event is emitted.
        tracker.on_complete();
        assert_ne!(tracker.state(), PressureState::Saturated);
        let exit_events = tracker
            .events_snapshot()
            .into_iter()
            .filter(|event| event.transition == "exited_saturation")
            .count();
        assert_eq!(exit_events, 1, "exactly one exit event per recovery");
        assert!(tracker.last_recovered_at_unix_ms.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn rejection_after_queue_drains_does_not_stick_saturated() {
        // Models the race where the worker finishes the last admitted writes in
        // the gap between a failed `try_send` and recording the rejection: the
        // drain's `on_complete` sees `saturated == false`, then the late
        // rejection sets `saturated` with nothing in flight. Status must not
        // stay `saturated` with a drained queue.
        let tracker = PressureTracker::new(2);
        tracker.on_enqueue(); // admitted write A
        tracker.on_enqueue(); // admitted write B (queue full)
        tracker.on_enqueue(); // rejected write C's speculative count
        // Worker drains A and B before C's rejection is recorded.
        tracker.on_complete();
        tracker.on_complete();
        // C's rejection is now recorded (rolling back its speculative count).
        tracker.rollback_enqueue();
        tracker.on_reject("records/ingest", "req-late");

        assert_eq!(
            tracker.state(),
            PressureState::Idle,
            "a drained queue must not remain saturated after a late rejection"
        );
        assert_eq!(
            tracker.total_rejections.load(Ordering::SeqCst),
            1,
            "the rejection is still counted even though pressure recovered"
        );
    }

    #[test]
    fn pressure_event_request_handle_is_length_bounded() {
        let tracker = PressureTracker::new(2);
        // Fill to capacity so the rejection keeps the daemon saturated and the
        // entry event is retained.
        tracker.on_enqueue();
        tracker.on_enqueue();
        let huge = "x".repeat(10_000);
        tracker.on_reject("records/ingest", &huge);

        let events = tracker.events_snapshot();
        let entry = events
            .iter()
            .find(|event| event.transition == "entered_saturation")
            .expect("rejection must record an entry event");
        assert!(
            entry.request_id.len() < huge.len(),
            "oversized request handle must be truncated"
        );
        assert!(
            entry.request_id.len() <= PRESSURE_REQUEST_HANDLE_MAX_BYTES + "…".len(),
            "retained request handle must stay bounded, got {} bytes",
            entry.request_id.len()
        );
    }

    #[test]
    fn pressure_event_buffer_is_bounded() {
        let tracker = PressureTracker::new(2);
        for index in 0..(PRESSURE_EVENT_CAPACITY * 2) {
            // Force a full enter/exit cycle each iteration.
            tracker.on_enqueue();
            tracker.on_reject("records/ingest", &format!("req-{index}"));
            tracker.on_complete();
        }
        assert!(
            tracker.events_snapshot().len() <= PRESSURE_EVENT_CAPACITY,
            "pressure event buffer must stay bounded"
        );
    }

    #[test]
    fn pressure_contract_observed_in_one_local_run() -> Result<()> {
        // Single local run, no network: idle status, induced saturation, an
        // overloaded-write rejection, a structured diagnostic event with no
        // payload, and recovery back to a non-saturated state.
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let capacity = 2;
        let (state, write_tx, _write_rx) = build_pressure_test_state(temp.path(), capacity)?;

        // (1) Idle status surfaces api_version, store identity, and pressure.
        let idle = handle_status(&state);
        assert_eq!(idle.status, 200);
        assert_eq!(idle.body["api_version"], "v1");
        assert_eq!(idle.body["data_dir"], store_identity_text(temp.path()));
        assert_eq!(idle.body["pressure"]["state"], "idle");
        assert_eq!(idle.body["pressure"]["alive"], true);
        assert_eq!(idle.body["pressure"]["queue_capacity"], capacity);

        // Fill the bounded queue so the next admission is rejected.
        for _ in 0..capacity {
            state.pressure.on_enqueue();
            write_tx
                .try_send(dummy_write_command())
                .map_err(|_| anyhow!("queue filler should buffer"))?;
        }
        assert_eq!(handle_status(&state).body["pressure"]["state"], "busy");

        // (3) An overloaded write is rejected with queue_full + retry_after_ms.
        let payload_summary = "SECRET-PAYLOAD-BODY-must-not-leak";
        let record = GraphRecord::node(
            "codegraph:v3:pressure-overflow-node".to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            payload_summary.to_owned(),
        );
        let rejection = enqueue_write(
            &state,
            "pressure-overflow-key".to_owned(),
            vec![record],
            "req-overload",
            DanglingCitationPolicy::default(),
            None,
        )
        .expect_err("overloaded write must be rejected");
        assert_eq!(rejection.code, ErrorCode::QueueFull);
        assert_eq!(rejection.status, 429);
        assert!(
            rejection.retry_after_ms.is_some_and(|ms| ms > 0),
            "queue_full must carry a positive retry_after_ms"
        );

        // (2) Saturated status is observable within 500 ms of the rejection.
        let measured = Instant::now();
        let saturated = handle_status(&state);
        assert!(
            measured.elapsed() < Duration::from_millis(500),
            "saturated status must classify within 500 ms"
        );
        assert_eq!(saturated.body["pressure"]["state"], "saturated");
        assert_eq!(saturated.body["pressure"]["alive"], true);
        assert!(
            saturated.body["pressure"]["retry_after_ms"]
                .as_u64()
                .is_some_and(|ms| ms > 0),
            "saturated status must advertise retry guidance"
        );
        assert_eq!(saturated.body["pressure"]["total_rejections"], 1);

        // (5) A structured diagnostic event marks the saturation transition and
        // carries no submitted payload body.
        let events = state.pressure.events_snapshot();
        let entry = events
            .iter()
            .find(|event| event.transition == "entered_saturation")
            .expect("entry into saturation must emit a diagnostic event");
        assert_eq!(entry.code, "queue_full");
        assert_eq!(entry.operation, "records/ingest");
        assert_eq!(entry.request_id, "req-overload");
        let serialized = serde_json::to_string(&saturated.body)?;
        assert!(
            !serialized.contains(payload_summary),
            "no diagnostic output may echo submitted payload bodies"
        );

        // (7) Recovery: draining the backlog returns to a non-saturated state.
        for _ in 0..capacity {
            state.pressure.on_complete();
        }
        let recovered = handle_status(&state);
        assert_eq!(recovered.body["pressure"]["state"], "idle");
        assert!(
            state
                .pressure
                .events_snapshot()
                .iter()
                .any(|event| event.transition == "exited_saturation"),
            "recovery must emit an exit diagnostic event"
        );
        Ok(())
    }

    // ---- Issue #61: operational status (jobs-by-state, oldest-job age, error counters) ----

    /// Inserts a synthetic job into `state.jobs` for status-shape tests.
    fn insert_status_job(state: &ServerState, job_id: &str, status: &str, created_at_unix_ms: u64) {
        let mut jobs = state.jobs.lock().expect("jobs lock");
        jobs.insert(
            job_id.to_owned(),
            JobStatus {
                job_id: job_id.to_owned(),
                status: status.to_owned(),
                report: None,
                events: vec![status.to_owned()],
                created_at_unix_ms,
                finished_at_unix_ms: None,
                payload_hash: String::new(),
            },
        );
    }

    /// A finished job must not hold its idempotency key, or its memory,
    /// longer than its receipt. An unfinished one stays, however old.
    #[test]
    fn a_finished_job_expires_with_its_receipt() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let (state, _tx, _rx) = build_pressure_test_state(temp.path(), 2)?;
        for (job_id, status) in [
            ("done", "queued"),
            ("failed", "queued"),
            ("open", "running"),
        ] {
            insert_status_job(&state, job_id, status, 1);
        }
        let report = DaemonIngestResponse {
            attempted: 0,
            succeeded: 0,
            failed: 0,
            failures: Vec::new(),
            record_ids: Vec::new(),
            idempotent: false,
            inserted: 0,
            unchanged: 0,
        };
        let before = unix_ms_u64();
        update_job(
            &state,
            "done",
            "completed",
            "completed",
            Some(report.clone()),
        );
        update_job(&state, "failed", "failed", "failed", Some(report));
        update_job(&state, "open", "running", "started", None);

        let left = || state.jobs.lock().expect("jobs lock").len();
        drop_finished_jobs(&state, before);
        assert_eq!(left(), 3, "not expired yet");
        drop_finished_jobs(&state, u64::MAX);
        let jobs = state.jobs.lock().expect("jobs lock");
        assert_eq!(jobs.keys().collect::<Vec<_>>(), ["open"]);
        drop(jobs);
        Ok(())
    }

    /// A session that went silent leaves the table, and a heartbeat keeps one.
    #[test]
    fn a_silent_agent_session_leaves_the_table() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let (state, _tx, _rx) = build_pressure_test_state(temp.path(), 2)?;
        for session in ["silent", "alive"] {
            assert!(insert_agent_status(&state, "r", "agent", session, "kind", "scope").is_ok());
        }
        for agent in state.agents.lock().expect("agents lock").values_mut() {
            agent.last_seen_unix_ms = 1;
        }
        let before = unix_ms_u64();
        let heartbeat = capability_request(
            "POST",
            "/v1/agents/heartbeat",
            &json!({ "request_id": "r", "agent_id": "agent", "session_id": "alive" }),
        );
        assert_eq!(handle_agent_heartbeat(&heartbeat, &state).status, 200);

        drop_silent_agents(&state, 1);
        assert_eq!(state.agents.lock().expect("agents lock").len(), 2);
        drop_silent_agents(&state, before);
        let agents = state.agents.lock().expect("agents lock");
        let left = agents.values().map(|agent| agent.session_id.as_str());
        assert_eq!(left.collect::<Vec<_>>(), ["alive"]);
        drop(agents);
        Ok(())
    }

    /// AC1/AC2 (a): the status payload counts jobs into the closed
    /// {queued, running, completed, failed} bucket set, and an unknown status
    /// string canonicalizes into `queued` rather than being dropped.
    #[test]
    fn status_reports_jobs_by_state_counts() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let (state, _tx, _rx) = build_pressure_test_state(temp.path(), 2)?;
        insert_status_job(&state, "job-q", "queued", 1_000);
        insert_status_job(&state, "job-r", "running", 1_100);
        insert_status_job(&state, "job-c", "completed", 1_200);
        insert_status_job(&state, "job-f", "failed", 1_300);
        // An unrecognized status must fall into the conservative `queued` bucket.
        insert_status_job(&state, "job-x", "some-unknown-state", 1_400);

        let body = handle_status(&state).body;
        assert_eq!(body["jobs_by_state"]["queued"], 2);
        assert_eq!(body["jobs_by_state"]["running"], 1);
        assert_eq!(body["jobs_by_state"]["completed"], 1);
        assert_eq!(body["jobs_by_state"]["failed"], 1);
        // Scalar `jobs` (pre-#61) stays intact and consistent with the buckets.
        assert_eq!(body["jobs"], 5);
        Ok(())
    }

    /// AC1 (b): the oldest active job (queued or running) reports a positive
    /// start time and age; a store with only terminal jobs reports null.
    #[test]
    fn status_oldest_active_job_reported_only_when_active() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let (state, _tx, _rx) = build_pressure_test_state(temp.path(), 2)?;

        // No jobs at all: null.
        assert!(handle_status(&state).body["oldest_active_job"].is_null());

        // Two active jobs: the smaller creation stamp wins.
        insert_status_job(&state, "job-r", "running", 5_000);
        insert_status_job(&state, "job-q", "queued", 2_000);
        // A newer terminal job must not become the oldest-active anchor.
        insert_status_job(&state, "job-c", "completed", 1);
        let body = handle_status(&state).body;
        assert_eq!(body["oldest_active_job"]["start_time_unix_ms"], 2_000);
        assert!(
            body["oldest_active_job"]["age_ms"].as_u64().is_some(),
            "an active job must report an age_ms"
        );

        // Only terminal jobs remain active-free: null again (fresh store to
        // avoid contending for the first store's exclusive write lease).
        let temp2 = tempfile::tempdir().context("temp dir should be created")?;
        let (state2, _tx2, _rx2) = build_pressure_test_state(temp2.path(), 2)?;
        insert_status_job(&state2, "job-c", "completed", 2_000);
        insert_status_job(&state2, "job-f", "failed", 3_000);
        assert!(handle_status(&state2).body["oldest_active_job"].is_null());
        Ok(())
    }

    /// AC3 (c): every one of the four error counters increments when its error
    /// is produced and surfaces under `error_counts` in status. Auth and
    /// overload are driven through their REAL production paths (`handle_request`
    /// gate and `enqueue_write` admission control); timeout and schema are
    /// driven through a REAL rendered error envelope so the `handle_request`
    /// wrapper mapping is exercised over the true wire `code`.
    #[test]
    fn error_counters_increment_and_surface_in_status() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let capacity = 1;
        let (state, write_tx, _write_rx) = build_pressure_test_state(temp.path(), capacity)?;

        // (auth) A request with no bearer token flows through the real dispatcher.
        let unauth = HttpRequest {
            method: "GET".to_owned(),
            path: "/v1/status".to_owned(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let resp = handle_request(&unauth, &state);
        assert_eq!(resp.status, 401);
        assert_eq!(resp.body["error"]["code"], "unauthorized");

        // (overload) Fill the bounded queue, then a real write is rejected.
        for _ in 0..capacity {
            state.pressure.on_enqueue();
            write_tx
                .try_send(dummy_write_command())
                .map_err(|_| anyhow!("queue filler should buffer"))?;
        }
        let rejection = enqueue_write(
            &state,
            "overflow-key".to_owned(),
            Vec::new(),
            "req-oflow",
            DanglingCitationPolicy::default(),
            None,
        )
        .expect_err("overloaded write must be rejected");
        assert_eq!(rejection.code, ErrorCode::QueueFull);

        // (timeout) Real rendered envelope from the timeout constructor.
        let timeout_resp = HttpResponse::error(ApiError::query_timeout());
        state
            .error_counters
            .observe_response_code(timeout_resp.body["error"]["code"].as_str().unwrap());
        assert_eq!(timeout_resp.body["error"]["code"], "query_timeout");

        // (schema) Real rendered envelope carrying the schema-validation code.
        let schema_resp = HttpResponse::error(ApiError::new(
            ErrorCode::UnknownSchemaVersion,
            "unsupported record schema version",
        ));
        state
            .error_counters
            .observe_response_code(schema_resp.body["error"]["code"].as_str().unwrap());
        assert_eq!(
            schema_resp.body["error"]["code"],
            ErrorCode::UnknownSchemaVersion.as_str()
        );

        // The wrapper mapping matches the real wire strings from `as_str`.
        assert_eq!(ErrorCode::QueryTimeout.as_str(), QUERY_TIMEOUT_CODE);
        assert_eq!(ErrorCode::Unauthorized.as_str(), UNAUTHORIZED_CODE);

        let counts = &handle_status(&state).body["error_counts"];
        assert_eq!(counts["auth"], 1);
        assert_eq!(counts["retryable_overload"], 1);
        assert_eq!(counts["timeout"], 1);
        assert_eq!(counts["schema_validation"], 1);
        Ok(())
    }

    /// AC3 (d): repeated status reads are monotonic and non-mutating — five
    /// reads over a fixed fixture keep the count/error blocks stable, and a
    /// status call never alters the jobs map or the error counters.
    #[test]
    fn status_read_is_monotonic_and_nonmutating() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let (state, _tx, _rx) = build_pressure_test_state(temp.path(), 2)?;
        insert_status_job(&state, "job-q", "queued", 1_000);
        insert_status_job(&state, "job-c", "completed", 1_200);
        // Seed one of each tracked error class deterministically.
        state.error_counters.record_overload();
        state.error_counters.observe_response_code("query_timeout");
        state.error_counters.observe_response_code("unauthorized");
        state
            .error_counters
            .observe_response_code(UNKNOWN_SCHEMA_VERSION_CODE);

        let jobs_before = state.jobs.lock().expect("jobs lock").clone();
        let counters_before = state.error_counters.snapshot_json();

        let first = handle_status(&state).body;
        for _ in 0..5 {
            let again = handle_status(&state).body;
            // The count/error blocks are deterministic across reads.
            assert_eq!(again["jobs_by_state"], first["jobs_by_state"]);
            assert_eq!(again["error_counts"], first["error_counts"]);
        }

        // A status read mutates nothing: jobs map and counters are unchanged.
        let jobs_after = state.jobs.lock().expect("jobs lock").clone();
        assert_eq!(jobs_before.len(), jobs_after.len());
        for (id, before) in &jobs_before {
            let after = jobs_after.get(id).expect("job preserved");
            assert_eq!(before.status, after.status);
            assert_eq!(before.created_at_unix_ms, after.created_at_unix_ms);
        }
        assert_eq!(counters_before, state.error_counters.snapshot_json());
        assert_eq!(first["error_counts"], counters_before);
        Ok(())
    }

    /// AC4 (e): every field the #61 status surface adds is a count, age,
    /// timestamp, or code — never a payload, body, transcript, or secret. The
    /// serialized status body's top-level keys are the exact allow-list, and the
    /// new blocks carry integer-only values.
    #[test]
    fn status_fields_are_redaction_safe() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let (state, _tx, _rx) = build_pressure_test_state(temp.path(), 2)?;
        // A job whose payload/text would be sensitive — none of it may surface.
        insert_status_job(&state, "job-q", "queued", 4_242);

        let body = handle_status(&state).body;
        let obj = body.as_object().expect("status body is an object");
        let mut keys: Vec<&String> = obj.keys().collect();
        keys.sort();
        let expected = [
            "agents",
            "api_version",
            "code_search",
            "data_dir",
            "error_counts",
            "idempotency_store_size",
            "jobs",
            "jobs_by_state",
            "key_source",
            "oldest_active_job",
            "pressure",
            "status",
            "storage_mode",
            "store_generation",
            "token_rotation",
            "write_stages",
        ];
        let actual: Vec<String> = keys.iter().map(|k| (*k).clone()).collect();
        assert!(body["store_generation"].is_u64(), "a count");
        assert_eq!(
            actual, expected,
            "status top-level keys must be the allow-list"
        );

        // error_counts and jobs_by_state carry integer values only.
        for block in ["error_counts", "jobs_by_state"] {
            for (field, value) in body[block].as_object().expect("object block") {
                assert!(
                    value.is_u64() || value.is_i64(),
                    "{block}.{field} must be an integer, got {value}"
                );
            }
        }
        // oldest_active_job is an object of integer fields (job is active here).
        for (field, value) in body["oldest_active_job"]
            .as_object()
            .expect("oldest_active_job object")
        {
            assert!(
                value.is_u64() || value.is_i64(),
                "oldest_active_job.{field} must be an integer, got {value}"
            );
        }
        // token_rotation carries rotation metadata only — never token material.
        for (field, value) in body["token_rotation"]
            .as_object()
            .expect("token_rotation object")
        {
            assert!(
                value.is_boolean() || value.is_u64() || value.is_i64() || value.is_null(),
                "token_rotation.{field} must be a bool/integer/null, got {value}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_write_ticket_settles_once() {
        let worker_first = WriteTicket::new();
        assert!(worker_first.start());
        assert!(!worker_first.expire(), "a started write cannot be given up");
        assert!(!worker_first.start());

        let request_first = WriteTicket::new();
        assert!(request_first.expire());
        assert!(!request_first.start(), "a write given up never runs");
        assert!(!request_first.expire());
    }

    #[test]
    fn a_write_wait_ends_before_the_client_gives_up() {
        let wait = |wait_ms: serde_json::Value| {
            serde_json::from_value::<IngestPayload>(json!({"records": [], "wait_ms": wait_ms}))
                .expect("payload")
                .wait()
        };
        assert_eq!(wait(serde_json::Value::Null), DEFAULT_WRITE_WAIT);
        assert_eq!(wait(json!(1_500)), Duration::from_millis(1_500));
        assert_eq!(wait(json!(u64::MAX)), MAX_WRITE_WAIT);
        assert!(DEFAULT_WRITE_WAIT < CLIENT_OPERATION_TIMEOUT);
        assert!(MAX_WRITE_WAIT < CLIENT_LONG_OPERATION_TIMEOUT);
    }

    /// Issue #639: a write that waits past its deadline before the worker
    /// takes it answers `queue_full`, and the worker never writes it.
    #[test]
    fn a_write_that_expires_in_the_queue_is_never_written() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (state, write_tx, write_rx) = build_pressure_test_state(temp.path(), 4)?;
        // No worker runs yet, so the write cannot start.
        let refused = enqueue_write(
            &state,
            "expired".to_owned(),
            vec![rotation_probe_record("codegraph:v3:expired")],
            "req-expired",
            DanglingCitationPolicy::default(),
            Some(Duration::ZERO),
        )
        .expect_err("the wait ends");
        assert_eq!(refused.code, ErrorCode::QueueFull);
        assert_eq!(refused.status, 429);
        assert!(refused.retry_after_ms.is_some());
        assert_eq!(
            state.error_counters.snapshot_json()["retryable_overload"],
            1
        );
        let pressure = state.pressure.snapshot_json();
        assert_eq!(pressure["total_rejections"], 1);
        assert_eq!(pressure["queue_depth"], 1, "the slot is held until drained");

        let worker = spawn_write_worker(
            write_rx,
            Arc::clone(&state.sink),
            Arc::clone(&state.idempotency),
            Arc::clone(&state.pressure),
            Arc::clone(&state.snapshots),
            |_| {},
        );
        // The same request sent again is the first that is written.
        let written = enqueue_write(
            &state,
            "expired".to_owned(),
            vec![rotation_probe_record("codegraph:v3:expired")],
            "req-again",
            DanglingCitationPolicy::default(),
            None,
        )
        .map_err(|error| anyhow!(error.message))?;
        assert!(!written.idempotent, "the expired write wrote nothing");
        assert_eq!(written.inserted, 1);
        assert_eq!(state.snapshots.generation(), 1, "one write ran, not two");
        assert_eq!(state.pressure.snapshot_json()["queue_depth"], 0);

        drop(write_tx);
        drop(state);
        worker.join().expect("the worker stops");
        Ok(())
    }

    /// Issue #639: a write that already runs when its wait ends answers
    /// `write_pending`, commits, and gives its result to the same request
    /// sent again.
    #[test]
    fn a_write_that_outlives_its_wait_answers_pending_and_commits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (state, write_tx, write_rx) = build_pressure_test_state(temp.path(), 4)?;
        let worker = spawn_write_worker(
            write_rx,
            Arc::clone(&state.sink),
            Arc::clone(&state.idempotency),
            Arc::clone(&state.pressure),
            Arc::clone(&state.snapshots),
            |_| {},
        );
        let records = vec![rotation_probe_record("codegraph:v3:pending")];
        let enqueue = |request_id: &str, wait| {
            enqueue_write(
                &state,
                "pending".to_owned(),
                records.clone(),
                request_id,
                DanglingCitationPolicy::default(),
                wait,
            )
        };
        let pending = thread::scope(|scope| {
            // A held store lock keeps the write running. The request ends
            // its wait only after the worker has taken the write.
            let reader = state.sink.read().expect("the store lock");
            let request = scope.spawn(|| enqueue("req-1", Some(Duration::from_secs(2))));
            let answer = request.join().expect("the request ends");
            drop(reader);
            answer
        })
        .expect_err("the write still runs");
        assert_eq!(pending.code, ErrorCode::WritePending);
        assert_eq!(pending.status, 504);
        assert!(pending.retry_after_ms.is_some());

        let again = enqueue("req-2", None).map_err(|error| anyhow!(error.message))?;
        assert!(again.idempotent, "the pending write committed: {again:?}");
        assert_eq!(
            state.error_counters.snapshot_json()["retryable_overload"],
            0
        );

        // Each stage of the write that ran is timed.
        let stages = state.pressure.timings.snapshot_json();
        for stage in ["queue_wait", "validate", "receipt", "ingest"] {
            assert!(
                stages[stage]["count"].as_u64() > Some(0),
                "{stage}: {stages}"
            );
        }
        assert!(
            stages["ingest"]["max_ms"].as_u64() > Some(1_000),
            "the wait for the store lock counts as ingest: {stages}"
        );
        drop(write_tx);
        drop(state);
        worker.join().expect("the worker stops");
        Ok(())
    }

    #[test]
    fn pressure_names_the_oldest_pending_write() {
        let tracker = PressureTracker::new(4);
        assert!(tracker.snapshot_json()["oldest_pending"].is_null());
        tracker.on_enqueue();
        tracker.on_enqueue();
        *tracker.admitted_at() = VecDeque::from([1_000, 2_000]);
        let oldest = |tracker: &PressureTracker| {
            tracker.snapshot_json()["oldest_pending"]["start_time_unix_ms"].clone()
        };
        assert_eq!(oldest(&tracker), 1_000);
        // A write that was not admitted leaves the oldest one in place.
        tracker.on_enqueue();
        tracker.rollback_enqueue();
        tracker.on_reject("records/ingest", "req");
        assert_eq!(oldest(&tracker), 1_000);
        tracker.on_complete();
        assert_eq!(oldest(&tracker), 2_000);
        assert!(tracker.snapshot_json()["oldest_pending"]["age_ms"].is_u64());
        tracker.on_complete();
        assert!(tracker.snapshot_json()["oldest_pending"].is_null());
    }

    #[test]
    fn pending_writes_keep_the_queue_order_under_contention() {
        let tracker = PressureTracker::new(8);
        let (tx, rx) = mpsc::sync_channel(8);
        let next = AtomicU64::new(0);
        let refused = AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    let sent = tracker.admit(|| {
                        // Names the write and its entry with one number.
                        let number = next.fetch_add(1, Ordering::SeqCst);
                        *tracker.admitted_at().back_mut().expect("its entry") = number;
                        tx.try_send(number)
                    });
                    if sent.is_err() {
                        refused.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(refused.load(Ordering::SeqCst), 8);
        let queued: Vec<u64> = rx.try_iter().collect();
        assert_eq!(Vec::from(tracker.admitted_at().clone()), queued);
    }

    #[test]
    fn connection_slots_stop_at_the_cap_and_come_back() {
        let slots = ConnectionSlots::new(2);
        let first = slots.take().expect("a free slot");
        let _second = slots.take().expect("a free slot");
        assert!(slots.take().is_none(), "the cap holds");
        drop(first);
        assert!(slots.take().is_some(), "a closed connection frees its slot");
    }

    /// AC1 composition: the new job/error fields coexist with the #45 pressure
    /// block. After a real overload rejection the status body simultaneously
    /// exposes non-zero pressure rejections, retry guidance, the incremented
    /// retryable-overload counter, and the jobs-by-state block.
    #[test]
    fn status_composes_pressure_jobs_and_error_counters() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let capacity = 1;
        let (state, write_tx, _write_rx) = build_pressure_test_state(temp.path(), capacity)?;
        insert_status_job(&state, "job-r", "running", 7_000);

        for _ in 0..capacity {
            state.pressure.on_enqueue();
            write_tx
                .try_send(dummy_write_command())
                .map_err(|_| anyhow!("queue filler should buffer"))?;
        }
        enqueue_write(
            &state,
            "compose-key".to_owned(),
            Vec::new(),
            "req-compose",
            DanglingCitationPolicy::default(),
            None,
        )
        .expect_err("overloaded write must be rejected");

        let body = handle_status(&state).body;
        assert_eq!(body["pressure"]["state"], "saturated");
        assert_eq!(body["pressure"]["total_rejections"], 1);
        assert!(
            body["pressure"]["retry_after_ms"]
                .as_u64()
                .is_some_and(|ms| ms > 0),
            "saturated status must advertise retry guidance"
        );
        assert_eq!(body["error_counts"]["retryable_overload"], 1);
        assert_eq!(body["jobs_by_state"]["running"], 1);
        Ok(())
    }

    // ---- Issue #331: daemon-side Retraction ingest validation ----

    /// Builds the exact `[observation, retraction event, tombstone]` records
    /// `eg forget` produces for a freshly-ingested observation, driving the real
    /// producer (`crate::forget`) so the fixtures match the embedded write path
    /// byte-for-byte. Returns the observation, the retraction event node, the
    /// paired tombstone, the retracted observation ID, and the retraction ID.
    fn forget_retraction_fixture(
        reason: &str,
        tx: &str,
    ) -> Result<(GraphRecord, GraphRecord, GraphRecord, String, String)> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let obs_id = agent_memory_stable_id(&["node", "observation", "sess-331", "0"]);
        let mut observation = GraphRecord::node(
            obs_id.clone(),
            NodeKind::Observation,
            None,
            None,
            Some("observation".to_owned()),
            "agent observation".to_owned(),
        );
        if let GraphRecord::Node {
            ref mut schema_version,
            ref mut text,
            ref mut agent_id,
            ref mut session_id,
            ref mut observed_at,
            ..
        } = observation
        {
            *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
            *text = Some("the parser silently skips empty input".into());
            *agent_id = Some("agent-1".into());
            *session_id = Some("sess-331".into());
            *observed_at = Some("2026-06-01T00:00:00Z".into());
        }
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let report = ingest_records(std::slice::from_ref(&observation), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");
        let current = raw_sink
            .read_all_records()
            .map_err(|error| anyhow!(error.to_string()))?;
        let request = crate::forget::ForgetRequest {
            handle: obs_id.clone(),
            reason: reason.to_owned(),
            retracted_by: "op-1".to_owned(),
            transaction_time: Some(tx.to_owned()),
        };
        let crate::forget::ForgetOutcome::Retracted {
            event,
            records: generated,
        } = crate::forget::retract_from_records(&current, &request)
            .map_err(|error| anyhow!(format!("{error:?}")))?
        else {
            anyhow::bail!("expected Retracted outcome");
        };
        let event_node = generated
            .iter()
            .find(|record| {
                matches!(
                    record,
                    GraphRecord::Node {
                        kind: NodeKind::Retraction,
                        ..
                    }
                )
            })
            .context("generated retraction event node")?
            .clone();
        let tombstone = generated
            .iter()
            .find(|record| matches!(record, GraphRecord::Tombstone { .. }))
            .context("generated retraction tombstone")?
            .clone();
        Ok((
            observation,
            event_node,
            tombstone,
            obs_id,
            event.retraction_id,
        ))
    }

    /// The body that a `GET /v1/records` answer puts on the wire.
    fn records_body(response: &HttpResponse) -> Result<serde_json::Value> {
        let answer = response.records.as_ref().context("a records answer")?;
        let envelope = answer.packed.envelope(&answer.snapshot_timestamp)?;
        let mut body = Vec::new();
        envelope.write_to(&mut body)?;
        assert_eq!(envelope.len(), u64::try_from(body.len())?);
        Ok(serde_json::from_slice(&body)?)
    }

    fn empty_daemon_sink() -> Result<(tempfile::TempDir, Arc<RwLock<EmbeddedAletheiaSink>>)> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink = Arc::new(RwLock::new(
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?,
        ));
        Ok((temp, sink))
    }

    fn retraction_write_command(key: &str, records: &[GraphRecord]) -> Result<WriteCommand> {
        let payload_hash = records_hash(records)?;
        let (response_tx, _response_rx) = mpsc::channel();
        Ok(WriteCommand {
            idempotency_key: key.to_owned(),
            payload_hash,
            records: records.to_vec(),
            dangling_citation_policy: DanglingCitationPolicy::default(),
            persist_indexes: true,
            ticket: Arc::new(WriteTicket::new()),
            response_tx,
        })
    }

    fn mutate_event(event: &GraphRecord, apply: impl FnOnce(&mut GraphRecord)) -> GraphRecord {
        let mut cloned = event.clone();
        apply(&mut cloned);
        cloned
    }

    /// AC4/AC7a: a Retraction paired with its tombstone in the same batch
    /// validates cleanly through the daemon write path.
    #[test]
    fn daemon_accepts_retraction_paired_with_tombstone_in_batch() -> Result<()> {
        let (_obs, event, tombstone, _obs_id, _rid) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let (_temp, sink) = empty_daemon_sink()?;
        let batch = vec![event, tombstone];
        validate_and_synthesize_evidence_edges(&batch, &sink, &StoreSnapshots::default())
            .map_err(|error| anyhow!(error.message))?;
        Ok(())
    }

    /// Nothing due: the worker waits for the next write for good.
    #[test]
    fn a_persist_waits_for_a_write_that_asks_for_it() {
        let persist = DeferredPersist::default();
        assert!(!persist.is_due());
        assert_eq!(persist.quiet_wait(), None);
        assert!(!persist.overdue(Instant::now()));
    }

    /// A write that asks for a persist makes one due: it runs once the queue
    /// is quiet, or once it has waited the longest it may.
    #[test]
    fn a_due_persist_runs_on_quiet_or_when_overdue() {
        let start = Instant::now();
        let mut persist = DeferredPersist::default();
        persist.mark(start);
        assert!(persist.is_due());
        assert_eq!(persist.quiet_wait(), Some(INDEX_PERSIST_QUIET));
        assert!(!persist.overdue(start + INDEX_PERSIST_MAX_DEFER / 2));
        // A later write keeps the oldest due time: a stream of writes cannot
        // put the persist off for good.
        persist.mark(start + INDEX_PERSIST_MAX_DEFER / 2);
        assert!(persist.overdue(start + INDEX_PERSIST_MAX_DEFER));
    }

    /// A persist that ran leaves nothing due, and a failed one stays due.
    #[test]
    fn a_persist_that_runs_clears_what_is_due() -> Result<()> {
        let (_temp, sink) = empty_daemon_sink()?;
        let mut persist = DeferredPersist::default();
        persist.mark(Instant::now());
        persist.run(&sink, &WriteTimings::default());
        assert!(!persist.is_due());
        Ok(())
    }

    /// A full read is kept until the next write: a second reader at the same
    /// generation shares it, and a reader after a write reads again.
    #[test]
    fn a_store_snapshot_is_read_once_per_write() -> Result<()> {
        let (_temp, sink) = empty_daemon_sink()?;
        let snapshots = StoreSnapshots::default();
        let reads = std::cell::Cell::new(0);
        let read = |sink: &EmbeddedAletheiaSink| {
            reads.set(reads.get() + 1);
            read_stored_records_for_write(sink)
        };
        let first = snapshots
            .stored(Deadline::none(), || sink_read(&sink), read)
            .map_err(|error| anyhow!(error.message))?;
        let second = snapshots
            .stored(Deadline::none(), || sink_read(&sink), read)
            .map_err(|error| anyhow!(error.message))?;
        assert_eq!(reads.get(), 1, "no write in between: one read");
        assert!(Arc::ptr_eq(&first.1, &second.1), "one shared snapshot");
        snapshots.wrote();
        snapshots
            .stored(Deadline::none(), || sink_read(&sink), read)
            .map_err(|error| anyhow!(error.message))?;
        assert_eq!(reads.get(), 2, "a write in between: a fresh read");
        assert_eq!(snapshots.kept_stored_at(), Some(1));
        Ok(())
    }

    /// A write frees what was kept: it is out of date, and it can be
    /// gigabytes.
    #[test]
    fn a_write_frees_the_kept_snapshots() -> Result<()> {
        let (_temp, sink) = empty_daemon_sink()?;
        let snapshots = StoreSnapshots::default();
        let head = snapshots
            .head(
                Deadline::none(),
                || sink_read(&sink),
                read_stored_records_for_query,
            )
            .map_err(|error| anyhow!(error.message))?;
        let records = snapshots
            .current_records(
                Deadline::none(),
                || sink_read(&sink),
                |sink| PackedRecords::read(sink).map_err(adapter_read_error_to_api),
            )
            .map_err(|error| anyhow!(error.message))?;
        assert!(snapshots.keeps_head());
        snapshots.wrote();
        assert!(!snapshots.keeps_head());
        assert_eq!(snapshots.kept_stored_at(), None);
        assert_eq!(Arc::strong_count(&head), 1, "only this reader holds it");
        assert_eq!(Arc::strong_count(&records), 1, "only this reader holds it");
        Ok(())
    }

    /// Without a write the snapshots go once no reader has used them for a
    /// while, and stay while one has or still does.
    #[test]
    fn idle_snapshots_are_freed() -> Result<()> {
        use crate::idle_release::ReleaseIdle;

        let (_temp, sink) = empty_daemon_sink()?;
        let snapshots = StoreSnapshots::default();
        let read = || {
            snapshots
                .head(
                    Deadline::none(),
                    || sink_read(&sink),
                    read_stored_records_for_query,
                )
                .map_err(|error| anyhow!(error.message))
        };
        drop(read()?);
        let after_first = Instant::now();
        let head = read()?;
        snapshots.release_idle(after_first);
        assert!(snapshots.keeps_head(), "a reader came since");
        snapshots.release_idle(Instant::now());
        assert!(snapshots.keeps_head(), "a reader still holds it");
        drop(head);
        snapshots.release_idle(Instant::now());
        assert!(!snapshots.keeps_head());
        assert_eq!(snapshots.kept_stored_at(), None);
        drop(read()?);
        assert!(snapshots.keeps_head(), "the next reader reads again");
        Ok(())
    }

    /// The write worker does not wait for a reader that holds a slot.
    #[test]
    fn a_write_leaves_a_held_snapshot_slot_alone() {
        let snapshots = StoreSnapshots::default();
        let held = snapshots.hold_stored();
        snapshots.wrote();
        drop(held);
        assert_eq!(snapshots.generation(), 1);
    }

    /// The head view is built with the store lock free, so the write worker
    /// does not wait for it.
    #[test]
    fn the_head_view_is_built_after_releasing_the_store_lock() -> Result<()> {
        let (_temp, sink) = empty_daemon_sink()?;
        let snapshots = StoreSnapshots::default();
        let mut writer_admitted = None;
        snapshots
            .head_built_by(
                Deadline::none(),
                || sink_read(&sink),
                read_stored_records_for_write,
                |stored| {
                    writer_admitted = Some(sink.try_write().is_ok());
                    CurrentState::of(stored)
                },
            )
            .map_err(|error| anyhow!(error.message))?;
        assert_eq!(
            writer_admitted,
            Some(true),
            "the build must run after the store read guard is released"
        );
        Ok(())
    }

    /// Commits `files` into the test repository at `repo`.
    fn commit_files(repo: &Path, files: &[(&str, &str)], day: u32) -> Result<()> {
        for (path, contents) in files {
            std::fs::write(repo.join(path), contents)?;
        }
        let date = format!("2026-01-{day:02}T00:00:00Z");
        for args in [vec!["add", "-A"], vec!["commit", "-q", "-m", "change"]] {
            let status = crate::git_command::git()
                .arg("-C")
                .arg(repo)
                .args(&args)
                .env("GIT_AUTHOR_DATE", &date)
                .env("GIT_COMMITTER_DATE", &date)
                .status()?;
            anyhow::ensure!(status.success(), "git {args:?} failed");
        }
        Ok(())
    }

    /// An embedded store holding a delta-encoded 3-commit `scan-history`
    /// ingest, and what `read_all_records` answers over it.
    fn history_ingest_sink() -> Result<(tempfile::TempDir, EmbeddedAletheiaSink, Vec<GraphRecord>)>
    {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "ledger@example.invalid"],
            vec!["config", "user.name", "Ledger Test"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            let status = crate::git_command::git()
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .status()?;
            anyhow::ensure!(status.success(), "git {args:?} failed");
        }
        let unchanged = "pub fn keep() -> u32 { 1 }\n";
        commit_files(
            &repo,
            &[("keep.rs", unchanged), ("lib.rs", "pub fn a() {}\n")],
            1,
        )?;
        commit_files(
            &repo,
            &[("lib.rs", "pub fn a() { b() }\npub fn b() {}\n")],
            2,
        )?;
        commit_files(&repo, &[("lib.rs", "pub fn b() {}\n")], 3)?;
        let graph = temp.path().join("history.jsonl");
        crate::history::write_repository_history_jsonl(
            &repo,
            Some("ledger-test"),
            &crate::history::HistoryWindow::Full,
            crate::history::HistoryWalk::Topo,
            false,
            &graph,
            1 << 20,
        )?;
        let stored: Vec<GraphRecord> = std::fs::read_to_string(&graph)?
            .lines()
            .map(GraphRecord::from_json_str)
            .collect::<std::result::Result<_, _>>()?;
        let mut raw_sink = EmbeddedAletheiaSink::open(temp.path().join("store"))
            .map_err(|error| anyhow!(error.to_string()))?;
        let report = ingest_records(&stored, &mut raw_sink);
        assert_eq!(report.failed, 0, "{report:?}");
        let physical = raw_sink
            .read_all_records_physical()
            .map_err(|error| anyhow!(error.to_string()))?;
        let expected = raw_sink
            .read_all_records()
            .map_err(|error| anyhow!(error.to_string()))?;
        assert!(
            expected.len() > physical.len(),
            "the fixture must store delta-encoded history that the read rebuilds"
        );
        Ok((temp, raw_sink, expected))
    }

    /// The stored records of [`history_ingest_sink`], as the daemon keeps them.
    fn history_ingest_records() -> Result<(tempfile::TempDir, StoredRecords, Vec<GraphRecord>)> {
        let (temp, sink, expected) = history_ingest_sink()?;
        let stored =
            read_stored_records_for_write(&sink).map_err(|error| anyhow!(error.message))?;
        Ok((temp, stored, expected))
    }

    /// Rebuilding some records from the stored deltas gives exactly those
    /// records of `read_all_records`, in the same order.
    #[test]
    fn a_partial_rebuild_is_the_matching_part_of_a_full_read() -> Result<()> {
        let (_temp, stored, expected) = history_ingest_records()?;
        let ids: BTreeSet<&str> = expected.iter().map(GraphRecord::id).collect();
        for wanted_id in ids {
            let got = stored.at_every_commit(|record| record.id() == wanted_id);
            let want: Vec<GraphRecord> = expected
                .iter()
                .filter(|record| record.id() == wanted_id)
                .cloned()
                .collect();
            assert_eq!(got, want, "{wanted_id}");
        }
        assert_eq!(stored.at_every_commit(|_| true), expected);
        Ok(())
    }

    /// The repository index of the stored records is the index of the fully
    /// rebuilt history.
    #[test]
    fn the_stored_records_give_the_same_repository_index() -> Result<()> {
        let (_temp, stored, expected) = history_ingest_records()?;
        let full = graph_query::RepositoryIndex::build(&expected);
        assert_eq!(format!("{:?}", stored.index()), format!("{full:?}"));
        Ok(())
    }

    /// The state kept for current-state verbs holds each live record once,
    /// not once per commit, and still has the deleted symbol.
    #[test]
    fn the_kept_head_state_does_not_grow_with_commits() -> Result<()> {
        let (_temp, stored, expected) = history_ingest_records()?;
        let current = CurrentState::of(Arc::new(stored));
        let versions = |records: &[GraphRecord], wanted: &str| {
            records
                .iter()
                .filter(|record| {
                    matches!(record, GraphRecord::Node { kind: NodeKind::Symbol, name: Some(name), .. }
                        if name == wanted)
                })
                .count()
        };
        assert_eq!(versions(&expected, "keep"), 3, "one copy per commit");
        assert_eq!(versions(current.records(), "keep"), 1);
        assert_eq!(versions(current.records(), "a"), 1, "deleted, still there");
        assert_eq!(versions(&current.anchored().1, "a"), 0, "not live at HEAD");
        Ok(())
    }

    /// Evidence may cite an unchanged symbol at a commit that did not store
    /// it again; without a pin it routes to the newest commit the symbol is
    /// live at.
    #[test]
    fn evidence_resolves_at_a_commit_that_inherited_the_symbol() -> Result<()> {
        let (_temp, sink, expected) = history_ingest_sink()?;
        let observed: Vec<(&str, &crate::ir::TemporalMetadata)> = expected
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    id,
                    kind: NodeKind::Symbol,
                    name: Some(name),
                    temporal: Some(temporal),
                    ..
                } if name == "keep" => Some((id.as_str(), &**temporal)),
                _ => None,
            })
            .collect();
        assert_eq!(observed.len(), 3);
        let newest = observed
            .iter()
            .max_by_key(|(_, t)| t.valid_time.as_str())
            .map(|(_, t)| t.git_commit.clone());
        let store = StoreRecordsOnce::new(&sink, None);
        let link = |commit: Option<&str>| -> Result<EvidenceLink> {
            Ok(serde_json::from_value(json!({
                "target_record_id": observed[0].0,
                "target_domain": "codegraph",
                "relation": "supports",
                "confidence": "0.5",
                "as_of_commit": commit,
            }))?)
        };
        for (_, temporal) in &observed {
            let commit = temporal.git_commit.as_str();
            let (_, routed) = resolve_evidence_target(&link(Some(commit))?, &sink, &[], &store)
                .map_err(|error| anyhow!(error.message))?;
            assert_eq!(routed.as_deref(), Some(commit));
        }
        let (_, routed) = resolve_evidence_target(&link(None)?, &sink, &[], &store)
            .map_err(|error| anyhow!(error.message))?;
        assert_eq!(routed, newest);
        assert!(resolve_evidence_target(&link(Some("feedface"))?, &sink, &[], &store).is_err());
        Ok(())
    }

    /// A citation by ID reads the versions of its target and the commits, not
    /// the store. Before, each claim about a symbol read every record.
    #[test]
    fn a_citation_by_id_reads_its_target_and_the_commits_only() -> Result<()> {
        let (_temp, sink, expected) = history_ingest_sink()?;
        let cited = symbol_ids(&expected);
        let batch = [claim_about(cited.iter().map(String::as_str))?];
        assert!(!needs_every_store_record(&batch, &sink).map_err(|error| anyhow!(error.message))?);
        let store = StoreRecordsOnce::new(&sink, None).citing(&batch);
        for id in &cited {
            store
                .at_every_commit(id)
                .map_err(|error| anyhow!(error.message))?;
        }
        assert!(store.read.get().is_none(), "no full read");
        let read = store.cited_read.get().context("one read of the targets")?;
        let commits: BTreeSet<&str> = read
            .records()
            .iter()
            .filter(|record| {
                matches!(
                    record,
                    GraphRecord::Node {
                        kind: NodeKind::Commit,
                        ..
                    }
                )
            })
            .map(GraphRecord::id)
            .collect();
        for record in read.records() {
            let is_needed = match record {
                GraphRecord::Node { id, kind, .. } => {
                    *kind == NodeKind::Repository
                        || commits.contains(id.as_str())
                        || cited.contains(id)
                }
                GraphRecord::Edge { target, .. } => commits.contains(target.as_str()),
                GraphRecord::Tombstone { .. } => false,
            };
            assert!(is_needed, "{} is not needed", record.id());
        }
        let all = sink
            .read_all_records_physical()
            .map_err(|error| anyhow!(error.to_string()))?;
        assert!(read.records().len() < all.len());
        Ok(())
    }

    /// A write checks its citations against the copy of the store that a
    /// reader left, until a write makes it out of date.
    #[test]
    fn a_kept_copy_serves_until_the_next_write() -> Result<()> {
        let (_temp, sink, _) = history_ingest_sink()?;
        let sink = Arc::new(RwLock::new(sink));
        let snapshots = StoreSnapshots::default();
        assert!(snapshots.stored_if_kept().is_none(), "nothing was read");
        snapshots
            .stored(
                Deadline::none(),
                || sink_read(&sink),
                read_stored_records_for_write,
            )
            .map_err(|error| anyhow!(error.message))?;
        assert!(snapshots.stored_if_kept().is_some());
        snapshots.wrote();
        assert!(snapshots.stored_if_kept().is_none(), "out of date");
        Ok(())
    }

    /// What the smaller read says of a record at every commit is what the
    /// full read says, for every record of the store: alone, and in a batch.
    #[test]
    fn a_target_at_every_commit_is_the_same_from_either_read() -> Result<()> {
        let (_temp, mut sink, expected) = history_ingest_sink()?;
        // A record that a commit retired, and one with no history.
        let gone = symbol_ids(&expected)[0].clone();
        let tombstone = GraphRecord::Tombstone {
            id: format!("{gone}:gone"),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: gone,
            summary: "deleted".to_owned(),
            producer: None,
        };
        assert_eq!(ingest_records(&[tombstone], &mut sink).failed, 0);
        let all =
            Arc::new(read_stored_records_for_write(&sink).map_err(|error| anyhow!(error.message))?);
        let ids: BTreeSet<&str> = expected
            .iter()
            .filter(|record| matches!(record, GraphRecord::Node { .. }))
            .map(GraphRecord::id)
            .collect();
        let batch = [claim_about(ids.iter().copied())?];
        let whole = StoreRecordsOnce::new(&sink, Some(all));
        let alone = StoreRecordsOnce::new(&sink, None);
        let together = StoreRecordsOnce::new(&sink, None).citing(&batch);
        let mut versions = 0;
        for id in ids {
            let answers = [&whole, &alone, &together].map(|store| store.at_every_commit(id));
            let [Ok(whole), Ok(alone), Ok(together)] = answers else {
                anyhow::bail!("{id} was not read");
            };
            assert_eq!(alone, whole, "{id} alone");
            assert_eq!(together, whole, "{id} in a batch");
            versions += whole.len();
        }
        assert!(versions > all_commits(&expected).len());
        assert!(alone.read.get().is_none() && together.read.get().is_none());
        Ok(())
    }

    /// Two repositories with one commit: only the edges of the whole store
    /// tell whose a record is, so the whole store is read.
    #[test]
    fn repositories_that_share_a_commit_are_read_whole() -> Result<()> {
        let (_temp, mut sink, expected) = history_ingest_sink()?;
        let mut twin = expected
            .iter()
            .find(|record| {
                matches!(
                    record,
                    GraphRecord::Node {
                        kind: NodeKind::Commit,
                        ..
                    }
                )
            })
            .context("a commit")?
            .clone();
        if let GraphRecord::Node { id, .. } = &mut twin {
            id.push_str("twin");
        }
        assert_eq!(ingest_records(&[twin], &mut sink).failed, 0);
        let cited = symbol_ids(&expected);
        let batch = [claim_about(cited.iter().map(String::as_str))?];
        assert!(needs_every_store_record(&batch, &sink).map_err(|error| anyhow!(error.message))?);
        let store = StoreRecordsOnce::new(&sink, None).citing(&batch);
        store
            .at_every_commit(&cited[0])
            .map_err(|error| anyhow!(error.message))?;
        assert!(store.read.get().is_some(), "a full read");
        Ok(())
    }

    fn symbol_ids(records: &[GraphRecord]) -> Vec<String> {
        let ids: BTreeSet<&str> = records
            .iter()
            .filter(|record| {
                matches!(
                    record,
                    GraphRecord::Node {
                        kind: NodeKind::Symbol,
                        ..
                    }
                )
            })
            .map(GraphRecord::id)
            .collect();
        ids.into_iter().map(str::to_owned).collect()
    }

    fn all_commits(records: &[GraphRecord]) -> BTreeSet<&str> {
        records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    temporal: Some(temporal),
                    ..
                } => Some(temporal.git_commit.as_str()),
                _ => None,
            })
            .collect()
    }

    /// An observation that cites each of `targets` by its record ID.
    fn claim_about<'a>(targets: impl Iterator<Item = &'a str>) -> Result<GraphRecord> {
        let links: Vec<EvidenceLink> = targets
            .map(|id| {
                serde_json::from_value(json!({
                    "target_record_id": id,
                    "target_domain": "codegraph",
                    "relation": "OBSERVES",
                    "confidence": "0.5",
                }))
            })
            .collect::<std::result::Result<_, _>>()?;
        let (claim, ..) = forget_retraction_fixture("a claim", "2026-07-01T00:00:00Z")?;
        Ok(mutate_event(&claim, |record| {
            if let GraphRecord::Node { evidence_links, .. } = record {
                *evidence_links = Some(links.clone());
            }
        }))
    }

    /// A query with a budget that finds the snapshot slot held by another
    /// read answers `query_timeout` once its budget is spent, not when the
    /// other read ends. A caller with no budget waits for the slot.
    #[test]
    fn a_budgeted_query_stops_waiting_for_a_held_snapshot_slot() -> Result<()> {
        let (_temp, sink) = empty_daemon_sink()?;
        let snapshots = Arc::new(StoreSnapshots::default());
        // Another read holds the slot for three seconds.
        let (taken, slot_taken) = mpsc::channel();
        let holder_snapshots = Arc::clone(&snapshots);
        let holder = thread::spawn(move || {
            let held = holder_snapshots.hold_stored();
            let _ = taken.send(());
            thread::sleep(Duration::from_secs(3));
            drop(held);
        });
        slot_taken
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow!("the holder took the slot"))?;
        let asked = Instant::now();
        let answer = snapshots.stored(
            Deadline::of_query(asked, Some(Duration::from_millis(50))),
            || sink_read(&sink),
            read_stored_records_for_write,
        );
        let waited = asked.elapsed();
        let _ = holder.join();
        assert!(
            waited < Duration::from_secs(2),
            "stopped at its budget, not when the slot came free: {waited:?}"
        );
        let error = answer.expect_err("the budget ran out while the slot was held");
        assert_eq!(error.code, ErrorCode::QueryTimeout);
        Ok(())
    }

    /// A write with no semantic record never reads the store for semantic
    /// validation. Before, every write read the whole store there first.
    #[test]
    fn a_write_without_semantic_records_reads_no_store() -> Result<()> {
        let (obs, event, tombstone, _obs_id, _rid) =
            forget_retraction_fixture("a plain observation", "2026-07-01T00:00:00Z")?;
        let (_temp, sink) = empty_daemon_sink()?;
        let snapshots = Arc::new(StoreSnapshots::default());
        // Hold the store lock as a write would: a validation that reads the
        // store waits for it, one that does not finishes.
        let held = sink
            .write()
            .map_err(|_| anyhow!("the sink lock is poisoned"))?;
        let (done, finished) = mpsc::channel();
        let check_sink = Arc::clone(&sink);
        let check_snapshots = Arc::clone(&snapshots);
        let check = thread::spawn(move || {
            let outcome = validate_semantic_domain_records(
                &[obs, event, tombstone],
                &check_sink,
                &check_snapshots,
            );
            let _ = done.send(outcome.map_err(|error| error.message));
        });
        let outcome = finished.recv_timeout(Duration::from_secs(5));
        drop(held);
        let _ = check.join();
        assert_eq!(outcome, Ok(Ok(())), "validated without the store lock");
        assert_eq!(snapshots.kept_stored_at(), None, "no store read");
        Ok(())
    }

    /// Every evidence link of a batch checks against one shared read of the
    /// store, kept for the readers that follow at the same generation.
    /// Before, each link made a full read of its own.
    #[test]
    fn evidence_links_of_a_batch_share_one_store_read() -> Result<()> {
        let (obs, _event, _tombstone, _obs_id, _rid) =
            forget_retraction_fixture("a linked observation", "2026-07-01T00:00:00Z")?;
        // A target named by place and commit is looked up in the records.
        let link: EvidenceLink = serde_json::from_value(json!({
            "target_repo_relative_path": "src/lib.rs",
            "target_git_commit": "feedface",
            "target_span": {
                "start_byte": 0, "end_byte": 1,
                "start_line": 1, "start_column": 0,
                "end_line": 1, "end_column": 1,
            },
            "target_domain": "codegraph",
            "relation": "supports",
            "confidence": "medium",
        }))?;
        let linked = mutate_event(&obs, |record| {
            if let GraphRecord::Node { evidence_links, .. } = record {
                *evidence_links = Some(vec![link.clone(), link.clone(), link]);
            }
        });
        let (_temp, sink) = empty_daemon_sink()?;
        let snapshots = StoreSnapshots::default();
        // The targets are not in this empty store; the outcome of the
        // validation does not matter here, only how it read the store.
        let _ = validate_and_synthesize_evidence_edges(&[linked], &sink, &snapshots);
        assert_eq!(snapshots.kept_stored_at(), Some(0), "one shared read");
        let reused = snapshots.stored(
            Deadline::none(),
            || sink_read(&sink),
            |_| Err(ApiError::internal("a second read")),
        );
        assert!(reused.is_ok(), "a reader at the same generation reuses it");
        assert!(!snapshots.keeps_head(), "a write builds no head view");
        Ok(())
    }

    /// A citation of a record that the store never saw at a commit reads no
    /// store: such a target has no observation to route to. Every batch of
    /// posts and runs is made of these, and each one read the whole store.
    #[test]
    fn a_citation_of_a_record_without_a_commit_reads_no_store() -> Result<()> {
        let (target, _event, _tombstone, target_id, _rid) =
            forget_retraction_fixture("the cited observation", "2026-07-01T00:00:00Z")?;
        let link: EvidenceLink = serde_json::from_value(json!({
            "target_record_id": target_id,
            "target_domain": "agent-memory",
            "relation": "RELATES_TO",
            "confidence": "0.5",
        }))?;
        let citing = mutate_event(&target, |record| {
            if let GraphRecord::Node { evidence_links, .. } = record {
                *evidence_links = Some(vec![link.clone()]);
            }
        });
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let mut sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        assert!(ingest_records(&[target], &mut sink).is_success());
        assert!(!needs_store_records(&citing, &sink));
        let store = StoreRecordsOnce::new(&sink, None);
        let (cited, commit) = resolve_evidence_target(&link, &sink, &[], &store)
            .map_err(|error| anyhow!(error.message))?;
        assert_eq!((cited, commit), (target_id, None));
        assert!(store.read.get().is_none(), "no store read");
        Ok(())
    }

    /// AC4: a lone Retraction whose tombstone is already persisted validates.
    #[test]
    fn daemon_accepts_retraction_with_persisted_tombstone() -> Result<()> {
        let (_obs, event, tombstone, _obs_id, _rid) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let report = ingest_records(std::slice::from_ref(&tombstone), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");
        let sink = Arc::new(RwLock::new(raw_sink));
        validate_and_synthesize_evidence_edges(
            std::slice::from_ref(&event),
            &sink,
            &StoreSnapshots::default(),
        )
        .map_err(|error| anyhow!(error.message))?;
        Ok(())
    }

    /// AC4/AC7b: a lone Retraction with no tombstone (batch or store) is rejected
    /// with a byte-stable diagnostic naming the missing tombstone handle. The
    /// daemon never synthesizes the tombstone.
    #[test]
    fn daemon_rejects_lone_retraction_without_tombstone() -> Result<()> {
        let (_obs, event, _tombstone, obs_id, _rid) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let (_temp, sink) = empty_daemon_sink()?;
        let error = validate_and_synthesize_evidence_edges(
            std::slice::from_ref(&event),
            &sink,
            &StoreSnapshots::default(),
        )
        .expect_err("lone retraction must be rejected");
        let (expected_tombstone, _) = crate::forget::retraction_tombstone_id(&obs_id);
        assert!(
            error.message.contains("no paired tombstone"),
            "diagnostic must name the missing tombstone: {}",
            error.message
        );
        assert!(
            error.message.contains(&obs_id),
            "diagnostic must name the retracted handle: {}",
            error.message
        );
        assert!(
            error.message.contains(&expected_tombstone),
            "diagnostic must name the expected tombstone id: {}",
            error.message
        );
        Ok(())
    }

    /// `AC7a`: a full `eg forget` export (observation, retraction event,
    /// tombstone)
    /// replays through the daemon write pipeline with zero validation errors, and
    /// the retracted record is excluded from transaction-time-current reads while
    /// the audit trail stays served.
    #[test]
    fn daemon_ingest_replays_forget_export_and_excludes_retracted_record() -> Result<()> {
        let (observation, event, tombstone, obs_id, retraction_id) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        // The retracted observation already lives in the embedded store (the
        // `eg forget` source store); daemon ingest replays only the export pair.
        let report = ingest_records(std::slice::from_ref(&observation), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");
        let sink = Arc::new(RwLock::new(raw_sink));
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));

        let forget_command = retraction_write_command("forget-331", &[event, tombstone])?;
        let response = apply_write(
            &forget_command,
            &sink,
            &idempotency,
            &StoreSnapshots::default(),
            &WriteTimings::default(),
        )
        .map_err(|error| anyhow!(error.message))?;
        assert_eq!(
            response.failed, 0,
            "forget export must replay with zero validation errors"
        );

        let (write_tx, _write_rx) = mpsc::sync_channel(1);
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("test-token".to_owned(), None)),
            store_identity: store_identity_text(temp.path()),
            sink,
            write_tx,
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(1)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };

        let response = handle_get_record(&obs_id, &state);
        assert_eq!(
            response.body["result"]["record"],
            serde_json::Value::Null,
            "retracted record must be excluded from reads: {}",
            response.body
        );
        let response = handle_get_record(&retraction_id, &state);
        assert_eq!(
            response.body["result"]["record"]["id"], retraction_id,
            "retraction event must stay served: {}",
            response.body
        );
        Ok(())
    }

    /// AC3: a Retraction carrying none of the generic Agent/Observation
    /// provenance fields (`agent_kind`, `session_id`, `observed_at`,
    /// `ingested_at`, `confidence`, `evidence_links`) is accepted — the generic
    /// required-field block must not apply to it.
    #[test]
    fn daemon_accepts_retraction_without_generic_provenance_fields() -> Result<()> {
        let (_obs, event, tombstone, _obs_id, _rid) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let GraphRecord::Node {
            agent_kind,
            session_id,
            observed_at,
            ingested_at,
            confidence,
            evidence_links,
            ..
        } = &event
        else {
            anyhow::bail!("retraction event must be a node");
        };
        assert!(
            agent_kind.is_none()
                && session_id.is_none()
                && observed_at.is_none()
                && ingested_at.is_none()
                && confidence.is_none()
                && evidence_links.is_none(),
            "fixture must omit every generic provenance field"
        );
        let (_temp, sink) = empty_daemon_sink()?;
        validate_and_synthesize_evidence_edges(
            &[event, tombstone],
            &sink,
            &StoreSnapshots::default(),
        )
        .map_err(|error| anyhow!(error.message))?;
        Ok(())
    }

    /// AC6: a re-ingest of the same forget export dedups by deterministic ID —
    /// exactly one retraction event survives, never a duplicate.
    #[test]
    fn daemon_reingest_of_forget_export_is_idempotent() -> Result<()> {
        let (observation, event, tombstone, _obs_id, retraction_id) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let mut raw_sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let report = ingest_records(std::slice::from_ref(&observation), &mut raw_sink);
        assert!(report.is_success(), "{report:?}");
        let sink = Arc::new(RwLock::new(raw_sink));
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let pair = [event, tombstone];
        apply_write(
            &retraction_write_command("forget-331-a", &pair)?,
            &sink,
            &idempotency,
            &StoreSnapshots::default(),
            &WriteTimings::default(),
        )
        .map_err(|error| anyhow!(error.message))?;
        // A distinct idempotency key forces re-validation and re-ingest of the
        // same records; storage dedups by stable ID.
        apply_write(
            &retraction_write_command("forget-331-b", &pair)?,
            &sink,
            &idempotency,
            &StoreSnapshots::default(),
            &WriteTimings::default(),
        )
        .map_err(|error| anyhow!(error.message))?;
        let records = {
            let guard = sink.read().map_err(|_| anyhow!("sink lock poisoned"))?;
            guard
                .read_all_records()
                .map_err(|error| anyhow!(error.to_string()))?
        };
        let event_count = records
            .iter()
            .filter(|record| record.id() == retraction_id)
            .count();
        assert_eq!(
            event_count, 1,
            "re-ingest must not duplicate the retraction event"
        );
        Ok(())
    }

    /// AC6: a Retraction whose ID does not equal
    /// `forget::retraction_event_id(source_handle)` is rejected.
    #[test]
    fn daemon_rejects_retraction_with_forged_id() -> Result<()> {
        let (_obs, event, tombstone, _obs_id, _rid) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let forged = mutate_event(&event, |node| {
            if let GraphRecord::Node { id, .. } = node {
                *id = "agent_memory:v1:0000000000000000000000000000000000000000000000000000000000000000".to_owned();
            }
        });
        let (_temp, sink) = empty_daemon_sink()?;
        let error = validate_and_synthesize_evidence_edges(
            &[forged, tombstone],
            &sink,
            &StoreSnapshots::default(),
        )
        .expect_err("forged retraction id must be rejected");
        assert!(
            error.message.contains("deterministic ID"),
            "diagnostic must flag the deterministic-ID mismatch: {}",
            error.message
        );
        Ok(())
    }

    /// `AC7d`: a Retraction submitted with a non-v1 agent-memory schema version
    /// is rejected.
    #[test]
    fn daemon_rejects_retraction_with_wrong_schema_version() -> Result<()> {
        let (_obs, event, tombstone, _obs_id, _rid) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;
        let bumped = mutate_event(&event, |node| {
            if let GraphRecord::Node { schema_version, .. } = node {
                *schema_version = AGENT_MEMORY_SCHEMA_VERSION + 1;
            }
        });
        let (_temp, sink) = empty_daemon_sink()?;
        let error = validate_and_synthesize_evidence_edges(
            &[bumped, tombstone],
            &sink,
            &StoreSnapshots::default(),
        )
        .expect_err("wrong schema version must be rejected");
        assert!(
            error.message.contains("schema_version"),
            "diagnostic must flag the schema version: {}",
            error.message
        );
        Ok(())
    }

    /// `AC7d`: the allowlist stays precise — a non-Retraction code-graph kind
    /// under the `agent_memory:v1:` namespace is still rejected.
    #[test]
    fn daemon_rejects_non_retraction_kind_under_agent_memory_namespace() -> Result<()> {
        let node = GraphRecord::node(
            "agent_memory:v1:deadbeef".to_owned(),
            NodeKind::Symbol,
            None,
            None,
            Some("sym".to_owned()),
            "symbol under agent-memory namespace".to_owned(),
        );
        let (_temp, sink) = empty_daemon_sink()?;
        let error = validate_and_synthesize_evidence_edges(
            std::slice::from_ref(&node),
            &sink,
            &StoreSnapshots::default(),
        )
        .expect_err("code-graph kind under agent-memory namespace must be rejected");
        assert!(
            error
                .message
                .contains("not permitted under the agent_memory:v1: namespace"),
            "diagnostic must flag the namespace violation: {}",
            error.message
        );
        Ok(())
    }

    /// AC7c/AC1: every malformed/missing required Retraction field is rejected by
    /// BOTH the daemon write path and the CLI validator with an IDENTICAL,
    /// field-naming diagnostic; the well-formed pair is accepted by both.
    #[test]
    #[allow(clippy::too_many_lines, clippy::type_complexity)]
    fn daemon_and_cli_retraction_validators_agree() -> Result<()> {
        let (_obs, event, tombstone, _obs_id, _rid) =
            forget_retraction_fixture("leaked customer detail", "2026-07-01T00:00:00Z")?;

        // Runs a batch through both validators; asserts either both accept or
        // both reject with the same message containing `needle`.
        let expect_reject = |batch: &[GraphRecord], needle: &str| -> Result<()> {
            let (_wt, write_sink) = empty_daemon_sink()?;
            let write_error = validate_and_synthesize_evidence_edges(
                batch,
                &write_sink,
                &StoreSnapshots::default(),
            )
            .err()
            .with_context(|| format!("write path must reject case '{needle}'"))?;
            assert!(
                write_error.message.contains(needle),
                "write path message '{}' must contain '{needle}'",
                write_error.message
            );

            let cli_temp = tempfile::tempdir().context("temp dir should be created")?;
            let cli_sink = EmbeddedAletheiaSink::open(cli_temp.path())
                .map_err(|error| anyhow!(error.to_string()))?;
            let cli_error = validate_agent_memory_record_for_cli(&batch[0], batch, &cli_sink)
                .err()
                .with_context(|| format!("cli path must reject case '{needle}'"))?;
            let cli_message = format!("{cli_error}");
            assert!(
                cli_message.contains(needle),
                "cli path message '{cli_message}' must contain '{needle}'"
            );
            assert_eq!(
                write_error.message, cli_message,
                "AC1: write and cli diagnostics must be identical for case '{needle}'"
            );
            Ok(())
        };

        // Well-formed pair accepted by both.
        {
            let batch = [event.clone(), tombstone.clone()];
            let (_wt, write_sink) = empty_daemon_sink()?;
            validate_and_synthesize_evidence_edges(&batch, &write_sink, &StoreSnapshots::default())
                .map_err(|error| anyhow!(error.message))?;
            let cli_temp = tempfile::tempdir().context("temp dir should be created")?;
            let cli_sink = EmbeddedAletheiaSink::open(cli_temp.path())
                .map_err(|error| anyhow!(error.to_string()))?;
            validate_agent_memory_record_for_cli(&batch[0], &batch, &cli_sink)
                .context("cli path must accept the well-formed pair")?;
        }

        let cases: &[(&str, fn(&mut GraphRecord))] = &[
            ("text", |node| {
                if let GraphRecord::Node { text, .. } = node {
                    *text = None;
                }
            }),
            ("summary", |node| {
                if let GraphRecord::Node { summary, .. } = node {
                    *summary = String::new();
                }
            }),
            ("agent_id", |node| {
                if let GraphRecord::Node { agent_id, .. } = node {
                    *agent_id = Some(String::new().into());
                }
            }),
            ("transaction_time", |node| {
                if let GraphRecord::Node {
                    transaction_time, ..
                } = node
                {
                    *transaction_time = None;
                }
            }),
            ("transaction_time", |node| {
                if let GraphRecord::Node {
                    transaction_time, ..
                } = node
                {
                    *transaction_time = Some("not-a-timestamp".into());
                }
            }),
            ("valid_time", |node| {
                if let GraphRecord::Node { valid_time, .. } = node {
                    *valid_time = None;
                }
            }),
            ("valid_time", |node| {
                if let GraphRecord::Node { valid_time, .. } = node {
                    *valid_time = Some("not-a-timestamp".to_owned());
                }
            }),
            ("valid_time_source", |node| {
                if let GraphRecord::Node {
                    valid_time_source, ..
                } = node
                {
                    *valid_time_source = Some("guessed".to_owned());
                }
            }),
            ("source_handle", |node| {
                if let GraphRecord::Node { source_handle, .. } = node {
                    *source_handle = None;
                }
            }),
        ];

        for &(needle, apply) in cases {
            let malformed = mutate_event(&event, apply);
            let batch = vec![malformed, tombstone.clone()];
            expect_reject(&batch, needle)?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Write-receipt / idempotency-store repair (issue #460)
    // -----------------------------------------------------------------------

    /// A simple content-addressable code node fixture.
    fn receipt_node(id: &str, summary: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Symbol,
            Some("src/lib.rs".to_owned()),
            None,
            Some("sym".to_owned()),
            summary.to_owned(),
        )
    }

    /// Ingests records into a fresh embedded store at `data_dir`, then releases
    /// the lease so the receipt-repair surface can inspect/mutate it.
    fn build_receipt_store(data_dir: &Path, records: &[GraphRecord]) {
        let mut sink =
            EmbeddedAletheiaSink::open(data_dir).expect("fixture store should open with lease");
        let report = ingest_records(records, &mut sink);
        assert_eq!(
            report.failed, 0,
            "fixture ingest must succeed: {:?}",
            report.failures
        );
        sink.persist_indexes().expect("fixture persist");
        drop(sink);
    }

    /// Writes a hand-crafted idempotency file into the store's runtime dir.
    fn write_receipt_file(data_dir: &Path, entries: BTreeMap<String, IdempotencyEntry>) {
        let path = idempotency_file_path(data_dir);
        fs::create_dir_all(path.parent().expect("runtime dir parent")).expect("create runtime dir");
        let file = IdempotencyFile { entries };
        fs::write(
            &path,
            serde_json::to_vec_pretty(&file).expect("serialize receipts"),
        )
        .expect("write receipts");
    }

    fn pending_entry(records: Vec<GraphRecord>) -> IdempotencyEntry {
        let record_ids = records.iter().map(|r| r.id().to_owned()).collect();
        IdempotencyEntry::Pending {
            payload_hash: "hash-under-test".to_owned(),
            record_ids,
            records,
        }
    }

    fn only_anomaly(scan: &WriteReceiptScan) -> &WriteReceiptAnomaly {
        assert_eq!(
            scan.anomalies.len(),
            1,
            "expected exactly one anomaly, got {:?}",
            scan.anomalies
        );
        &scan.anomalies[0]
    }

    /// (a) A byte-identical duplicate pending receipt is detected repairable and
    /// finalized by dropping the redundant copy on confirm.
    #[test]
    fn byte_identical_duplicate_is_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let node = receipt_node("codegraph:v1:dup", "same-body");
        build_receipt_store(&data_dir, std::slice::from_ref(&node));

        let mut entries = BTreeMap::new();
        // Two byte-identical records => same recovery key, NOT ambiguous.
        entries.insert(
            "key-dup".to_owned(),
            pending_entry(vec![node.clone(), node]),
        );
        write_receipt_file(&data_dir, entries);

        let scan = scan_write_receipts(&data_dir).expect("scan");
        let anomaly = only_anomaly(&scan);
        assert_eq!(anomaly.class, WriteReceiptAnomalyClass::DuplicateRecordIds);
        assert!(anomaly.structurally_repairable);
        assert_eq!(anomaly.recommended_action, "dropped_redundant_duplicate");

        let report = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect("repair");
        assert!(report.mutated);
        assert_eq!(report.outcomes.len(), 1);
        assert!(report.outcomes[0].applied);
        assert_eq!(report.outcomes[0].action, "dropped_redundant_duplicate");
        // Re-verification shows the DUPLICATE anomaly resolved. What remains is a
        // now-finalizable partial (the de-duped record is durably committed): the
        // repair is idempotent-convergent, one provably-safe action per anomaly.
        let post = report.post_scan.expect("post scan present when mutated");
        assert!(
            !post
                .anomalies
                .iter()
                .any(|a| a.class == WriteReceiptAnomalyClass::DuplicateRecordIds),
            "duplicate class should be resolved, got {:?}",
            post.anomalies
        );
        // A second repair pass converges the residual to a clean store.
        let second = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect("second repair pass");
        let final_scan = scan_write_receipts(&data_dir).expect("final scan");
        assert!(
            final_scan.anomalies.is_empty(),
            "repair converges to a clean store, got {:?} after second pass {:?}",
            final_scan.anomalies,
            second.outcomes
        );
    }

    /// (b) A differing-content duplicate (same recovery key, different bytes) is
    /// reported, never merged.
    #[test]
    fn differing_content_duplicate_is_reported_not_merged() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let a = receipt_node("codegraph:v1:ambig", "body-a");
        let b = receipt_node("codegraph:v1:ambig", "body-b");
        build_receipt_store(&data_dir, std::slice::from_ref(&a));

        let mut entries = BTreeMap::new();
        entries.insert("key-ambig".to_owned(), pending_entry(vec![a, b]));
        write_receipt_file(&data_dir, entries);

        let scan = scan_write_receipts(&data_dir).expect("scan");
        let anomaly = only_anomaly(&scan);
        assert_eq!(anomaly.class, WriteReceiptAnomalyClass::DuplicateRecordIds);
        assert!(!anomaly.structurally_repairable);
        assert_eq!(anomaly.recommended_action, "reported_manual");

        let report = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect("repair");
        assert!(!report.mutated, "ambiguous duplicate must not be merged");
        assert_eq!(report.outcomes[0].action, "reported_manual");
        assert!(!report.outcomes[0].applied);
        assert_eq!(
            report.outcomes[0].skipped_reason,
            Some("ambiguous_duplicate_content")
        );
    }

    /// (c) A conflicting-committed receipt (a record committed with different
    /// content than the receipt) is reported, never overwritten.
    #[test]
    fn conflicting_committed_is_reported_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        // Store holds version A; the receipt expects version B under the same id.
        let committed = receipt_node("codegraph:v1:conflict", "committed-body");
        let receipt_view = receipt_node("codegraph:v1:conflict", "receipt-body");
        build_receipt_store(&data_dir, std::slice::from_ref(&committed));

        let mut entries = BTreeMap::new();
        entries.insert("key-conflict".to_owned(), pending_entry(vec![receipt_view]));
        write_receipt_file(&data_dir, entries);

        let scan = scan_write_receipts(&data_dir).expect("scan");
        let anomaly = only_anomaly(&scan);
        assert_eq!(
            anomaly.class,
            WriteReceiptAnomalyClass::ConflictingCommitted
        );
        assert!(!anomaly.structurally_repairable);

        let report = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect("repair");
        assert!(!report.mutated, "conflicting receipt must never be mutated");
        assert_eq!(report.outcomes[0].action, "reported_manual");
        assert_eq!(
            report.outcomes[0].skipped_reason,
            Some("conflicting_committed_manual_repair")
        );
    }

    /// (d) A partial receipt whose records are ALL already durably committed is
    /// finalized (a pure receipt flip pending -> committed).
    #[test]
    fn fully_durable_partial_is_finalized() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let r1 = receipt_node("codegraph:v1:p1", "b1");
        let r2 = receipt_node("codegraph:v1:p2", "b2");
        build_receipt_store(&data_dir, &[r1.clone(), r2.clone()]);

        let mut entries = BTreeMap::new();
        entries.insert("key-partial-ok".to_owned(), pending_entry(vec![r1, r2]));
        write_receipt_file(&data_dir, entries);

        let scan = scan_write_receipts(&data_dir).expect("scan");
        let anomaly = only_anomaly(&scan);
        assert_eq!(anomaly.class, WriteReceiptAnomalyClass::PartialCommitted);
        assert!(anomaly.structurally_repairable);
        assert_eq!(anomaly.recommended_action, "finalized_partial");

        let report = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect("repair");
        assert!(report.mutated);
        assert_eq!(report.outcomes[0].action, "finalized_partial");
        assert!(report.outcomes[0].applied);
        let post = report.post_scan.expect("post scan");
        assert!(
            post.anomalies.is_empty(),
            "finalized receipt is no longer anomalous"
        );
    }

    /// (e) A genuinely partial receipt (a record still missing from the store) is
    /// reported manual — never a fabricated commit.
    #[test]
    fn truly_partial_missing_record_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let present = receipt_node("codegraph:v1:present", "b1");
        let missing = receipt_node("codegraph:v1:missing", "b2");
        // Only `present` is committed.
        build_receipt_store(&data_dir, std::slice::from_ref(&present));

        let mut entries = BTreeMap::new();
        entries.insert(
            "key-partial-bad".to_owned(),
            pending_entry(vec![present, missing]),
        );
        write_receipt_file(&data_dir, entries);

        let scan = scan_write_receipts(&data_dir).expect("scan");
        let anomaly = only_anomaly(&scan);
        assert_eq!(anomaly.class, WriteReceiptAnomalyClass::PartialCommitted);
        assert!(!anomaly.structurally_repairable);
        assert_eq!(anomaly.recommended_action, "reported_manual");

        let report = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect("repair");
        assert!(
            !report.mutated,
            "a truly-partial write must not be fabricated"
        );
        assert_eq!(
            report.outcomes[0].skipped_reason,
            Some("partial_records_not_all_committed")
        );
    }

    /// (f) A clean store (only committed receipts) has no anomalies and no
    /// mutation.
    #[test]
    fn clean_store_has_no_anomalies() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let node = receipt_node("codegraph:v1:clean", "b");
        build_receipt_store(&data_dir, std::slice::from_ref(&node));

        let mut entries = BTreeMap::new();
        entries.insert(
            "key-committed".to_owned(),
            IdempotencyEntry::Committed {
                payload_hash: "h".to_owned(),
                response: DaemonIngestResponse {
                    attempted: 1,
                    succeeded: 1,
                    failed: 0,
                    failures: Vec::new(),
                    record_ids: vec!["codegraph:v1:clean".to_owned()],
                    idempotent: false,
                    // The receipt describes the original committed write
                    // (issue #130).
                    inserted: 1,
                    unchanged: 0,
                },
                committed_at_unix_ms: None,
            },
        );
        write_receipt_file(&data_dir, entries);

        let scan = scan_write_receipts(&data_dir).expect("scan");
        assert!(scan.data_dir_present);
        assert!(scan.idempotency_file_present);
        assert_eq!(scan.total_receipts, 1);
        assert!(scan.anomalies.is_empty());

        let report = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect("repair");
        assert!(!report.mutated);
        assert!(report.outcomes.is_empty());
        assert!(report.post_scan.is_none());
    }

    /// (g) When an active owner holds the store lease, repair refuses with
    /// `StoreContended` and mutates zero bytes.
    #[test]
    fn repair_refuses_while_store_leased() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let node = receipt_node("codegraph:v1:leased", "b");
        build_receipt_store(&data_dir, std::slice::from_ref(&node));

        let mut entries = BTreeMap::new();
        entries.insert("key-partial-ok".to_owned(), pending_entry(vec![node]));
        write_receipt_file(&data_dir, entries);

        let path = idempotency_file_path(&data_dir);
        let before_bytes = fs::read(&path).expect("read before");

        // Hold the exclusive lease as an "active owner".
        let owner = StoreLease::acquire(&data_dir).expect("acquire lease");
        let err = repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
            .expect_err("repair must refuse while leased");
        assert!(
            matches!(err, WriteReceiptRepairError::StoreContended { .. }),
            "expected StoreContended, got {err:?}"
        );
        drop(owner);

        let after_bytes = fs::read(&path).expect("read after");
        assert_eq!(before_bytes, after_bytes, "receipt file must be untouched");
    }

    /// (h) A dry-run mutates nothing — file bytes identical before and after.
    #[test]
    fn dry_run_mutates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let node = receipt_node("codegraph:v1:dry", "b");
        build_receipt_store(&data_dir, std::slice::from_ref(&node));

        let mut entries = BTreeMap::new();
        entries.insert("key-partial-ok".to_owned(), pending_entry(vec![node]));
        write_receipt_file(&data_dir, entries);

        let path = idempotency_file_path(&data_dir);
        let before_bytes = fs::read(&path).expect("read before");

        let report =
            repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: false })
                .expect("dry-run repair");
        assert!(!report.mutated);
        assert_eq!(report.outcomes.len(), 1);
        assert!(!report.outcomes[0].applied);
        assert_eq!(report.outcomes[0].skipped_reason, Some("dry_run"));
        // Dry-run still projects the intended after-hash.
        assert!(report.outcomes[0].after_hash.is_some());

        let after_bytes = fs::read(&path).expect("read after");
        assert_eq!(before_bytes, after_bytes, "dry-run must not touch bytes");
    }

    /// (i) Scan output is byte-identical across two runs on an unchanged store.
    #[test]
    fn scan_is_byte_identical_across_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let r1 = receipt_node("codegraph:v1:d1", "b1");
        let r2 = receipt_node("codegraph:v1:d2", "b2");
        build_receipt_store(&data_dir, &[r1.clone(), r2.clone()]);

        let mut entries = BTreeMap::new();
        entries.insert("key-a".to_owned(), pending_entry(vec![r1.clone(), r1]));
        entries.insert("key-b".to_owned(), pending_entry(vec![r2]));
        write_receipt_file(&data_dir, entries);

        let first = serde_json::to_vec(&scan_write_receipts(&data_dir).expect("scan 1")).unwrap();
        let second = serde_json::to_vec(&scan_write_receipts(&data_dir).expect("scan 2")).unwrap();
        assert_eq!(first, second, "scan output must be deterministic");
    }

    /// (j) No raw payload bytes appear in any serialized output.
    #[test]
    fn output_is_redaction_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        // A distinctive marker only present in the record body / summary.
        let marker = "SENSITIVE_PAYLOAD_MARKER_XYZ";
        let node = receipt_node("codegraph:v1:redact", marker);
        build_receipt_store(&data_dir, std::slice::from_ref(&node));

        let mut entries = BTreeMap::new();
        entries.insert(
            "key-redact".to_owned(),
            pending_entry(vec![node.clone(), node]),
        );
        write_receipt_file(&data_dir, entries);

        let scan_json =
            serde_json::to_string(&scan_write_receipts(&data_dir).expect("scan")).unwrap();
        assert!(
            !scan_json.contains(marker),
            "scan output must not carry payload bytes"
        );

        let report_json = serde_json::to_string(
            &repair_write_receipts(&data_dir, &WriteReceiptRepairOptions { confirm: true })
                .expect("repair"),
        )
        .unwrap();
        assert!(
            !report_json.contains(marker),
            "repair report must not carry payload bytes"
        );
    }

    /// A missing data dir is a typed empty success, not an error.
    #[test]
    fn scan_missing_data_dir_is_empty_success() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("does-not-exist");
        let scan = scan_write_receipts(&data_dir).expect("scan");
        assert!(!scan.data_dir_present);
        assert!(!scan.idempotency_file_present);
        assert_eq!(scan.total_receipts, 0);
        assert!(scan.anomalies.is_empty());
    }

    /// `context_drift_to_json` (issue #108's daemon-side `drift_history` row
    /// builder) must omit `repo_relative_path`/`span` rather than serialize
    /// them as JSON `null` when the drift's target cannot be resolved to a
    /// path/span — matching the CLI's `ContextDrift`
    /// (`#[serde(skip_serializing_if = "Option::is_none")]`) so the two
    /// transports agree byte-for-byte, including on absence.
    #[test]
    fn context_drift_to_json_omits_unresolved_path_and_span() {
        let drift = crate::ir::SemanticDriftMetadata {
            embedding_model: crate::ir::EmbeddingModel {
                provider: "test".to_owned(),
                name: "test-model".to_owned(),
                version: "v1".to_owned(),
                dim: 8,
                content_hash: "unknown".to_owned(),
            },
            target_record_id: "codegraph:v5:does-not-exist".to_owned(),
            prior_record_id: "codegraph:v5:does-not-exist".to_owned(),
            before_git_commit: "aaaaaaa".to_owned(),
            after_git_commit: "bbbbbbb".to_owned(),
            before_valid_time: "2026-01-01T00:00:00Z".to_owned(),
            after_valid_time: "2026-01-02T00:00:00Z".to_owned(),
            metric_kind: crate::ir::MetricKind::CosineDistance,
            score: 0.5,
            selection_threshold: 0.2,
            selection_basis: crate::ir::SelectionBasis::ThresholdOnly,
        };
        let drift_record = GraphRecord::node(
            "semantic:v1:unresolved".to_owned(),
            NodeKind::SemanticDrift,
            None,
            None,
            None,
            "drift".to_owned(),
        )
        .with_semantic_drift(drift);
        let records = vec![drift_record.clone()];
        let resolved = graph_query::resolve_drift_targets(&records, &[&drift_record])
            .into_iter()
            .next()
            .expect("one resolved entry");

        let trust = graph_query::TrustIndex::build(&records);
        let value = context_drift_to_json(&drift_record, resolved, &trust).expect("drift row");
        let obj = value.as_object().expect("object");
        assert!(
            !obj.contains_key("repo_relative_path"),
            "unresolved path must be omitted, not null: {value}"
        );
        assert!(
            !obj.contains_key("span"),
            "unresolved span must be omitted, not null: {value}"
        );
        assert_eq!(obj["record_id"], "semantic:v1:unresolved");
        assert_eq!(obj["score"], 0.5);
    }

    // ── Issue #166: daemon capability manifest ─────────────────────────────
    // RED: these tests fail until the capability manifest (GET
    // /v1/capabilities, the QUERY_VERB_TABLE registry, and
    // schema_version::accepted_record_tuples) exists.

    /// Builds an empty-store daemon state for capability tests.
    fn capability_test_state() -> Result<(ServerState, tempfile::TempDir)> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink = Arc::new(RwLock::new(
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?,
        ));
        let (write_tx, _write_rx) = mpsc::sync_channel(1);
        let idempotency = Arc::new(Mutex::new(
            IdempotencyStore::load(temp.path().join("idempotency.json"))
                .context("idempotency store")?,
        ));
        let state = ServerState {
            tokens: Arc::new(TokenRotationState::new("cap-test-token".to_owned(), None)),
            store_identity: store_identity_text(temp.path()),
            sink,
            write_tx,
            jobs: Arc::new(Mutex::new(BTreeMap::new())),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            idempotency,
            shutdown: Arc::new(AtomicBool::new(false)),
            pressure: Arc::new(PressureTracker::new(1)),
            error_counters: Arc::new(ErrorCounters::new()),
            snapshots: Arc::new(StoreSnapshots::default()),
            storage_mode: "plaintext".to_owned(),
            key_source: None,
            #[cfg(feature = "embeddings")]
            code_search: None,
        };
        Ok((state, temp))
    }

    /// Builds a Bearer <redacted> request for capability tests.
    pub(super) fn capability_request(
        method: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> HttpRequest {
        let mut headers = HashMap::new();
        headers.insert(
            "authorization".to_owned(),
            "Bearer cap-test-token".to_owned(),
        );
        HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            headers,
            body: serde_json::to_vec(&body).expect("test body serializes"),
        }
    }

    /// Minimal per-verb params that must NOT trip `not_implemented` for an
    /// implemented verb against an empty store. The `panic!` is deliberate: a
    /// verb added to the dispatch table without probe params fails loudly
    /// here instead of silently skipping the cross-check.
    fn capability_probe_params(verb: &str) -> serde_json::Value {
        match verb {
            "get_records" => json!({ "record_ids": [] }),
            "symbol_by_name" | "symbol_context" | "observations_for_symbol" => {
                json!({ "name": "capability-probe-missing-symbol" })
            }
            "symbol_at" | "symbol_at_commit" => json!({
                "name": "capability-probe-missing-symbol",
                "commit": "deadbee",
            }),
            "file_defines" => json!({ "repo_relative_path": "capability-probe-missing.rs" }),
            "locate" => json!({
                "repo_relative_path": "capability-probe-missing.rs",
                "line": 1,
            }),
            "code_search" => json!({ "query": "capability probe" }),
            "browse_nodes" | "drift_top_n" | "clone_classes" | "semantic_search" | "drift"
            | "freshness_basis" | "hot_paths" | "inspect_store" => json!({}),
            "criteria_for_task" => json!({ "task_id": "capability-probe-missing-task" }),
            "agent_sessions_for_repo" => json!({ "repo": "capability-probe-missing-repo" }),
            "blast_radius" | "failure_history" | "task_evidence" | "tests_for_symbol" => {
                json!({ "handle": "capability-probe-missing-symbol" })
            }
            "resolve_record" => json!({ "record_id": "capability-probe-missing-record" }),
            "node_neighbors" => json!({ "id": "capability-probe-missing-record" }),
            other => panic!(
                "capability probe has no canned params for verb '{other}'; \
                 add them to capability_probe_params"
            ),
        }
    }

    /// Fetches the live capability manifest through the real route.
    fn get_capabilities(state: &ServerState) -> HttpResponse {
        dispatch_request(
            &capability_request("GET", "/v1/capabilities", &json!({})),
            state,
        )
    }

    /// AC1 + AC2: discovery needs no verb knowledge (plain GET route) and
    /// reports the API version plus `DAEMON_QUERY_SCHEMA_VERSION`.
    #[test]
    fn capabilities_reports_api_and_query_schema_versions() -> Result<()> {
        let (state, _temp) = capability_test_state()?;
        let response = get_capabilities(&state);
        assert_eq!(
            response.status, 200,
            "GET /v1/capabilities must succeed: {}",
            response.body
        );
        assert_eq!(
            response.body["api_version"].as_str(),
            Some("v1"),
            "manifest must report api_version \"v1\""
        );
        assert_eq!(
            response.body["daemon_query_schema_version"],
            serde_json::Value::from(DAEMON_QUERY_SCHEMA_VERSION),
            "manifest must report the DAEMON_QUERY_SCHEMA_VERSION value"
        );
        Ok(())
    }

    /// AC3 + AC7: the manifest lists every verb in the dispatch registry with
    /// an explicit `implemented`/`reserved` status, byte-equal after sorting;
    /// every advertised verb is genuinely dispatchable (never "unknown verb").
    #[test]
    fn capabilities_manifest_matches_dispatch_table_without_drift() -> Result<()> {
        let (state, _temp) = capability_test_state()?;
        let response = get_capabilities(&state);
        assert_eq!(response.status, 200, "{}", response.body);
        let verbs = response.body["verbs"]
            .as_array()
            .expect("manifest must carry a verbs array");
        let mut manifest: Vec<(String, String)> = verbs
            .iter()
            .map(|v| {
                (
                    v["name"].as_str().expect("verb name").to_owned(),
                    v["status"].as_str().expect("verb status").to_owned(),
                )
            })
            .collect();
        manifest.sort();
        let mut expected: Vec<(String, String)> = QUERY_VERB_TABLE
            .iter()
            .map(|spec| (spec.name.to_owned(), spec.status.as_str().to_owned()))
            .collect();
        expected.sort();
        assert_eq!(
            manifest, expected,
            "capability manifest must list every dispatch-table verb with its \
             status (no silent drift either way)"
        );
        for (name, status) in &manifest {
            assert!(
                status == "implemented" || status == "reserved",
                "verb '{name}' has unexpected status '{status}'"
            );
            // AC7, reverse direction: everything the manifest advertises must
            // be dispatchable — an "unknown verb" here means the manifest and
            // the dispatcher disagree.
            let body = json!({
                "request_id": format!("cap-drift-{name}"),
                "verb": name,
                "params": capability_probe_params(name),
            });
            let dispatched = handle_query(&capability_request("POST", "/v1/query", &body), &state);
            let message = dispatched.body["error"]["message"].as_str().unwrap_or("");
            assert!(
                !message.contains("unknown verb"),
                "manifest advertises verb '{name}' but dispatch rejects it: {message}"
            );
        }
        Ok(())
    }

    /// AC4: the set of verbs reported `implemented` is byte-equal (after
    /// sorting) to the set of verbs that do NOT return `not_implemented` when
    /// actually invoked against the same daemon.
    #[test]
    fn capabilities_implemented_set_matches_live_dispatch() -> Result<()> {
        let (state, _temp) = capability_test_state()?;
        let mut live_implemented: Vec<&str> = Vec::new();
        for spec in QUERY_VERB_TABLE {
            let body = json!({
                "request_id": format!("cap-probe-{}", spec.name),
                "verb": spec.name,
                "params": capability_probe_params(spec.name),
            });
            let response = handle_query(&capability_request("POST", "/v1/query", &body), &state);
            let code = response.body["error"]["code"].as_str();
            match spec.status {
                QueryVerbStatus::Implemented => {
                    assert_ne!(
                        code,
                        Some("not_implemented"),
                        "verb '{}' is manifest-implemented but live dispatch \
                         returned not_implemented: {}",
                        spec.name,
                        response.body
                    );
                    live_implemented.push(spec.name);
                }
                QueryVerbStatus::Reserved => {
                    assert_eq!(
                        response.status, 501,
                        "reserved verb '{}' must answer HTTP 501: {}",
                        spec.name, response.body
                    );
                    assert_eq!(
                        code,
                        Some("not_implemented"),
                        "reserved verb '{}' must return not_implemented: {}",
                        spec.name,
                        response.body
                    );
                }
            }
        }
        live_implemented.sort_unstable();
        let mut manifest_implemented: Vec<&str> = QUERY_VERB_TABLE
            .iter()
            .filter(|spec| spec.status == QueryVerbStatus::Implemented)
            .map(|spec| spec.name)
            .collect();
        manifest_implemented.sort_unstable();
        assert_eq!(
            live_implemented, manifest_implemented,
            "verbs not returning not_implemented under live dispatch must be \
             byte-equal (after sorting) to the manifest's implemented set"
        );
        Ok(())
    }

    /// AC5: the manifest lists the record `(domain, kind, schema_version)`
    /// tuples the daemon accepts, with zero drift from the real
    /// `is_known_record_version` gate — a client can detect an
    /// `unknown_schema_version` mismatch before sending records.
    #[test]
    fn capabilities_record_tuples_match_schema_gate_without_drift() -> Result<()> {
        // Function-scoped: the lib build must not carry an import used only
        // by this test.
        use crate::schema_version::is_known_record_version;
        let (state, _temp) = capability_test_state()?;
        let response = get_capabilities(&state);
        assert_eq!(response.status, 200, "{}", response.body);
        let tuples = response.body["accepted_record_tuples"]
            .as_array()
            .expect("manifest must carry an accepted_record_tuples array");
        assert!(
            !tuples.is_empty(),
            "manifest must list at least one accepted record tuple"
        );
        // Every manifest tuple is accepted by the real gate (kind is not
        // gated by the daemon, so probe with a concrete kind).
        for tuple in tuples {
            let domain = tuple["domain"].as_str().expect("tuple domain");
            let kind = tuple["kind"].as_str().expect("tuple kind");
            let version = u32::try_from(
                tuple["schema_version"]
                    .as_u64()
                    .expect("tuple schema_version"),
            )
            .expect("schema_version fits in u32");
            assert_eq!(
                kind, "*",
                "tuple kind must be the documented wildcard: {tuple}"
            );
            assert!(
                is_known_record_version(&RecordVersion::new(domain, "ProbeKind", version)),
                "manifest tuple ({domain}, v{version}) is rejected by \
                 is_known_record_version"
            );
        }
        // No drift either way: sweep the gate's input space and require the
        // manifest to agree exactly.
        let manifest_set: std::collections::BTreeSet<(String, u32)> = tuples
            .iter()
            .map(|tuple| {
                (
                    tuple["domain"].as_str().expect("tuple domain").to_owned(),
                    u32::try_from(
                        tuple["schema_version"]
                            .as_u64()
                            .expect("tuple schema_version"),
                    )
                    .expect("schema_version fits in u32"),
                )
            })
            .collect();
        // Sanity: the builder and the manifest agree (the response is built
        // from `accepted_record_tuples`).
        let built_set: std::collections::BTreeSet<(String, u32)> = accepted_record_tuples()
            .iter()
            .map(|tuple| (tuple.domain.clone(), tuple.version))
            .collect();
        assert_eq!(
            manifest_set, built_set,
            "GET /v1/capabilities must be built from accepted_record_tuples"
        );
        let max_probe = crate::ir::SCHEMA_VERSION + 2;
        for domain in [
            "codegraph",
            "agent_memory",
            "verification",
            "artifact",
            "project",
            "semantic",
            "user_context",
            "log",
            "control_catalog",
            "bogus_domain",
        ] {
            for version in 0..=max_probe {
                let known =
                    is_known_record_version(&RecordVersion::new(domain, "ProbeKind", version));
                let listed = manifest_set.contains(&(domain.to_owned(), version));
                assert_eq!(
                    known, listed,
                    "manifest disagrees with is_known_record_version for \
                     ({domain}, v{version})"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn depends_on_edge_validation_requires_task_endpoints() -> Result<()> {
        // Issue #161: the daemon admits DEPENDS_ON only as Task -> Task.
        // Self-loops pass validation as structural input; the query lane
        // reports them as cycle diagnostics.
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let sink =
            EmbeddedAletheiaSink::open(temp.path()).map_err(|error| anyhow!(error.to_string()))?;
        let records = vec![
            GraphRecord::node(
                "t:1".to_owned(),
                NodeKind::Task,
                None,
                None,
                None,
                "task one".to_owned(),
            ),
            GraphRecord::node(
                "t:2".to_owned(),
                NodeKind::Task,
                None,
                None,
                None,
                "task two".to_owned(),
            ),
            GraphRecord::node(
                "ac:1".to_owned(),
                NodeKind::AcceptanceCriterion,
                None,
                None,
                None,
                "criterion".to_owned(),
            ),
        ];
        let validate = |source: &str, target: &str| {
            validate_project_edge(
                "edge:probe",
                PROJECT_SCHEMA_VERSION,
                EdgeLabel::DependsOn,
                source,
                target,
                None,
                &records,
                &sink,
            )
        };

        assert!(
            validate("t:1", "t:2").is_ok(),
            "Task -> Task DEPENDS_ON must be accepted"
        );
        assert!(
            validate("t:1", "t:1").is_ok(),
            "self-loop DEPENDS_ON must pass validation as structural input"
        );

        let err = validate("t:1", "ac:1")
            .expect_err("Task -> AcceptanceCriterion DEPENDS_ON must be rejected");
        assert!(
            err.message.contains("invalid target kind"),
            "unexpected rejection message: {}",
            err.message
        );

        let err = validate("ac:1", "t:1")
            .expect_err("AcceptanceCriterion -> Task DEPENDS_ON must be rejected");
        assert!(
            err.message.contains("invalid source kind"),
            "unexpected rejection message: {}",
            err.message
        );

        let err = validate("t:1", "missing").expect_err("dangling target must be rejected");
        assert!(
            err.message.contains("target not found"),
            "unexpected rejection message: {}",
            err.message
        );
        Ok(())
    }

    // ---- Issue #70: daemon access-token rotation ----
    //
    // RED tests: these reference the rotation API (`TokenRotationState`,
    // `AuthVerdict`, `constant_time_eq`, `ApiError::token_rotated`,
    // `DaemonConfig::token_ttl_ms`, `DaemonClient::refreshed`) before it
    // exists. They must fail to compile until the implementation lands.

    #[test]
    fn token_constant_time_eq_matches_only_identical_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[test]
    fn token_rotation_authorize_verdicts() {
        // ttl 60_000 ms -> cutover grace = 30_000 ms, history retention = 60_000 ms.
        let state = TokenRotationState::new("current-token".to_owned(), Some(60_000));
        assert!(state.rotation_enabled());
        assert_eq!(state.rotation_count(), 0);
        assert_eq!(
            state.authorize_at("current-token", 1_000),
            AuthVerdict::Authorized
        );
        assert_eq!(
            state.authorize_at("never-issued", 1_000),
            AuthVerdict::Denied
        );
        assert_eq!(state.authorize_at("", 1_000), AuthVerdict::Denied);

        // Rotate at t=2_000: the old token enters the cutover window.
        state.commit_rotation_at("next-token".to_owned(), 2_000);
        assert_eq!(state.rotation_count(), 1);
        assert_eq!(
            state.authorize_at("next-token", 2_001),
            AuthVerdict::Authorized
        );
        assert_eq!(
            state.authorize_at("current-token", 2_001),
            AuthVerdict::Authorized,
            "superseded token must stay valid inside the cutover window"
        );
        // Past the cutover window (t + grace): the old token is superseded.
        assert_eq!(
            state.authorize_at("current-token", 2_000 + 30_000),
            AuthVerdict::Superseded
        );
        assert_eq!(
            state.authorize_at("current-token", 2_000 + 30_000 + 59_999),
            AuthVerdict::Superseded
        );
        // Unknown tokens are never reported as rotated.
        assert_eq!(
            state.authorize_at("never-issued", 40_000),
            AuthVerdict::Denied
        );
        // Past history retention (t + grace + ttl): the old token is
        // indistinguishable from an unknown one and fails closed.
        assert_eq!(
            state.authorize_at("current-token", 2_000 + 30_000 + 60_000),
            AuthVerdict::Denied
        );
    }

    #[test]
    fn token_rotation_tracks_expiry() {
        let before = unix_ms();
        let state = TokenRotationState::new("t0".to_owned(), Some(10_000));
        let expiry = state
            .current_expiry_unix_ms()
            .expect("rotation enabled: expiry must be bounded");
        assert!(
            expiry >= before + 10_000,
            "expiry must be issued-at + ttl, got {expiry}"
        );
        state.commit_rotation_at("t1".to_owned(), before + 10_000);
        assert_eq!(
            state.current_expiry_unix_ms(),
            Some(before + 20_000),
            "expiry must advance one full ttl per rotation"
        );

        let disabled = TokenRotationState::new("t0".to_owned(), None);
        assert!(!disabled.rotation_enabled());
        assert_eq!(disabled.current_expiry_unix_ms(), None);
        assert_eq!(
            disabled.authorize_at("t0", before + 1_000_000),
            AuthVerdict::Authorized,
            "without rotation the single token never expires"
        );
    }

    #[test]
    fn token_rotated_error_is_stable_and_redacted() {
        let response = HttpResponse::error(ApiError::token_rotated());
        assert_eq!(response.status, 401);
        assert_eq!(response.body["error"]["code"], "token_rotated");
        let message = response.body["error"]["message"]
            .as_str()
            .expect("token_rotated carries a message");
        assert!(
            message.contains("re-read"),
            "diagnostic must name the recovery step, got: {message}"
        );
        let wire = serde_json::to_string(&response.body).expect("envelope serializes");
        assert!(
            !wire.contains("Bearer"),
            "error envelope must never carry token material: {wire}"
        );
    }

    #[test]
    fn token_rotated_response_detection() {
        let rotated =
            json!({"ok": false, "error": {"code": "token_rotated", "message": "rotated"}})
                .to_string();
        assert!(response_is_token_rotated(401, &rotated));
        let unauthorized =
            json!({"ok": false, "error": {"code": "unauthorized", "message": "nope"}}).to_string();
        assert!(!response_is_token_rotated(401, &unauthorized));
        assert!(!response_is_token_rotated(200, &rotated));
        assert!(!response_is_token_rotated(401, "not json"));
        assert!(!response_is_token_rotated(401, "{}"));
    }

    #[test]
    fn daemon_client_errors_never_carry_token_material() -> Result<()> {
        let sentinel = "SENTINEL-TOKEN-MUST-NOT-LEAK-12345";
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let metadata = DaemonMetadata {
            schema_version: DAEMON_RUNTIME_SCHEMA_VERSION,
            pid: 1,
            address: "127.0.0.1:1".to_owned(),
            token: sentinel.to_owned(),
            data_dir: temp.path().to_path_buf(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            started_at_unix_ms: 0,
            state: DaemonState::Running,
            api_version: None,
            transports: None,
            token_expires_at_unix_ms: None,
            daemons_index_url: None,
            storage_mode: "plaintext".to_owned(),
            key_source: None,
        };
        let client = DaemonClient::new(metadata);
        let error = client
            .status()
            .expect_err("dead port must fail the status request");
        let rendered = format!("{error:?}");
        assert!(
            !rendered.contains(sentinel),
            "client error leaked token material: {rendered}"
        );
        Ok(())
    }

    /// Spawns a real daemon via `run_foreground` in a background thread and
    /// waits until it is healthy. The caller must shut it down with
    /// [`stop_foreground_daemon`].
    fn spawn_foreground_daemon(
        data_dir: &Path,
        token_ttl_ms: Option<u64>,
    ) -> Result<(thread::JoinHandle<Result<()>>, DaemonMetadata)> {
        let mut config = DaemonConfig::new(data_dir.to_path_buf());
        config.host = "127.0.0.1".to_owned();
        config.port = 0;
        config.token_ttl_ms = token_ttl_ms;
        let handle = thread::spawn(move || run_foreground(&config));
        let started = Instant::now();
        let metadata = loop {
            if let Some(metadata) = active_metadata(data_dir)? {
                break metadata;
            }
            anyhow::ensure!(
                started.elapsed() <= START_TIMEOUT,
                "daemon failed to start for {}",
                data_dir.display()
            );
            thread::sleep(Duration::from_millis(50));
        };
        Ok((handle, metadata))
    }

    fn stop_foreground_daemon(
        handle: thread::JoinHandle<Result<()>>,
        data_dir: &Path,
    ) -> Result<()> {
        let metadata = read_metadata(data_dir)?;
        DaemonClient::new(metadata).shutdown()?;
        wait_until_stopped(data_dir)?;
        handle
            .join()
            .map_err(|_| anyhow!("daemon thread panicked"))?
    }

    /// Polls `egregored.json` until the daemon publishes a different token.
    fn wait_for_token_change(data_dir: &Path, old_token: &str) -> Result<String> {
        let start = Instant::now();
        loop {
            let current = read_metadata(data_dir)?.token;
            if current != old_token {
                return Ok(current);
            }
            if start.elapsed() > Duration::from_secs(15) {
                anyhow::bail!("daemon did not rotate its token within 15s");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn rotation_probe_record(id: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "rotation probe".to_owned(),
        )
    }

    #[test]
    fn rotation_preserves_client_continuity_across_five_cycles() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        // ttl 1500 ms -> cutover grace 750 ms. Attempt each cycle after the
        // old token is firmly superseded so the re-read + retry path is
        // exercised deterministically.
        let ttl_ms = 1_500u64;
        let (handle, _metadata) = spawn_foreground_daemon(&data_dir, Some(ttl_ms))?;
        let mut max_reconnect = Duration::ZERO;
        for cycle in 0..5 {
            // Build the client from the pre-rotation metadata so it is exactly
            // one generation stale: the daemon reports token_rotated and the
            // client recovers via metadata re-read. A client that never
            // re-reads would age past the distinguishability window (one ttl
            // past supersession) and fail closed with unauthorized by design,
            // so the client must be refreshed to the pre-rotation token each
            // cycle rather than reused across all five.
            let stale_client = DaemonClient::from_data_dir(&data_dir)?;
            let old_token = read_metadata(&data_dir)?.token;
            wait_for_token_change(&data_dir, &old_token)?;
            thread::sleep(Duration::from_millis(ttl_ms / 2 + 200));
            let started = Instant::now();
            let (records, _, _) = stale_client.get_all_records().with_context(|| {
                format!("cycle {cycle}: stale client must recover via metadata re-read")
            })?;
            let elapsed = started.elapsed();
            max_reconnect = max_reconnect.max(elapsed);
            let _ = records;
        }
        assert!(
            max_reconnect < Duration::from_secs(1),
            "post-rotation reconnect must stay under 1s, took {max_reconnect:?}"
        );
        stop_foreground_daemon(handle, &data_dir)?;
        Ok(())
    }

    #[test]
    fn superseded_token_accepted_inside_cutover_window() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        // The window (grace = ttl / 2) must outlast the poll that sees the
        // rotation plus one request on a loaded runner. A 1.5 s TTL left
        // 750 ms, which CI's 4-thread test run exceeded (401 instead of 200).
        let (handle, metadata) = spawn_foreground_daemon(&data_dir, Some(6_000))?;
        let old_token = metadata.token;
        wait_for_token_change(&data_dir, &old_token)?;
        // Immediately after rotation the old token is inside the cutover
        // window and must still authenticate.
        let stale = DaemonClient::new(DaemonMetadata {
            token: old_token,
            ..read_metadata(&data_dir)?
        });
        let (status, _) = stale.request("GET", "/v1/status", None, CLIENT_TIMEOUT, true)?;
        assert_eq!(
            status, 200,
            "superseded token must authenticate inside the cutover window"
        );
        stop_foreground_daemon(handle, &data_dir)?;
        Ok(())
    }

    #[test]
    fn superseded_token_rejected_after_cutover_window() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        let ttl_ms = 1_500u64;
        let (handle, metadata) = spawn_foreground_daemon(&data_dir, Some(ttl_ms))?;
        let old_token = metadata.token;
        wait_for_token_change(&data_dir, &old_token)?;
        thread::sleep(Duration::from_millis(ttl_ms / 2 + 200));
        let stale = DaemonClient::new(DaemonMetadata {
            token: old_token.clone(),
            ..read_metadata(&data_dir)?
        });
        for attempt in 0..10 {
            let body_value = json!({
                "request_id": format!("rotation-reject-{attempt}"),
                "agent_id": "agent-1",
                "session_id": "sess-1",
                "idempotency_key": format!("rotation-reject-key-{attempt}"),
                "domain": "codegraph",
                "created_at": chrono::Utc::now().to_rfc3339(),
                "payload": {
                    "records": [rotation_probe_record(
                        &format!("codegraph:v3:rotation-rejected-{attempt}")
                    )],
                    "dangling_citation_policy": "quarantine",
                },
            });
            let (status, body) = stale.request(
                "POST",
                "/v1/records/ingest",
                Some(body_value),
                CLIENT_OPERATION_TIMEOUT,
                true,
            )?;
            assert_eq!(
                status, 401,
                "attempt {attempt}: superseded token must be rejected"
            );
            let envelope: serde_json::Value =
                serde_json::from_str(&body).context("rejection must be a JSON envelope")?;
            assert_eq!(
                envelope["error"]["code"], "token_rotated",
                "attempt {attempt}: rejection must carry the stable diagnostic"
            );
            assert!(
                !body.contains(&old_token),
                "attempt {attempt}: rejection must not echo token material"
            );
        }
        // None of the rejected writes may have executed.
        let fresh = DaemonClient::from_data_dir(&data_dir)?;
        let (records, _, _) = fresh.get_all_records()?;
        assert!(
            records.is_empty(),
            "rejected writes must never execute; store holds {} records",
            records.len()
        );
        stop_foreground_daemon(handle, &data_dir)?;
        Ok(())
    }

    #[test]
    fn restart_invalidates_old_tokens_without_duplicating_writes() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        let (handle, metadata) = spawn_foreground_daemon(&data_dir, None)?;
        let old_token = metadata.token.clone();
        let client = DaemonClient::new(metadata);
        let record = rotation_probe_record("codegraph:v3:restart-once");
        let response = client.ingest_records(
            std::slice::from_ref(&record),
            "agent-1",
            "sess-1",
            "restart-key-1",
            DanglingCitationPolicy::default(),
        )?;
        assert_eq!(response.succeeded, 1);
        stop_foreground_daemon(handle, &data_dir)?;

        let (handle2, metadata2) = spawn_foreground_daemon(&data_dir, None)?;
        assert_ne!(
            metadata2.token, old_token,
            "restart must issue a fresh token"
        );
        // The pre-restart token is unknown to the new daemon: fail closed.
        let stale = DaemonClient::new(DaemonMetadata {
            token: old_token,
            ..metadata2.clone()
        });
        let (status, body) = stale.request("GET", "/v1/status", None, CLIENT_TIMEOUT, true)?;
        assert_eq!(status, 401);
        assert!(
            body.contains("unauthorized"),
            "restarted daemon must not report a rotated token it never issued: {body}"
        );
        // Replaying the same idempotency key against the new daemon must be
        // idempotent, not a duplicate commit.
        let fresh = DaemonClient::new(metadata2);
        let replay = fresh.ingest_records(
            std::slice::from_ref(&record),
            "agent-1",
            "sess-1",
            "restart-key-1",
            DanglingCitationPolicy::default(),
        )?;
        assert!(
            replay.idempotent,
            "same idempotency key after restart must replay, got: {replay:?}"
        );
        let (records, _, _) = fresh.get_all_records()?;
        assert_eq!(
            records.len(),
            1,
            "committed write must not be duplicated during retry"
        );
        stop_foreground_daemon(handle2, &data_dir)?;
        Ok(())
    }

    #[test]
    fn rotation_retry_rereads_through_staleness_checks() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        let (handle, metadata) = spawn_foreground_daemon(&data_dir, None)?;
        let client = DaemonClient::new(metadata);
        // While the daemon is live, re-reading passes the lock + liveness checks.
        let _fresh = client.refreshed()?;
        stop_foreground_daemon(handle, &data_dir)?;
        // After stop the metadata is stale: re-reading must fail closed and
        // never trust the leftover token.
        let error = client
            .refreshed()
            .expect_err("re-read after stop must fail closed");
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains("stale"),
            "expected a stale-metadata refusal, got: {rendered}"
        );
        Ok(())
    }

    #[test]
    fn failed_rotation_publish_retries_the_same_token() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let data_dir = temp.path().join("store");
        fs::create_dir_all(&data_dir)?;
        let mut config = DaemonConfig::new(data_dir.clone());
        config.token_ttl_ms = Some(60_000);
        let tokens = TokenRotationState::new("initial-token".to_owned(), config.token_ttl_ms);
        let mut lease = StoreLease::acquire(&data_dir)?;
        let mut metadata = DaemonMetadata {
            schema_version: DAEMON_RUNTIME_SCHEMA_VERSION,
            pid: std::process::id(),
            address: "127.0.0.1:0".to_owned(),
            token: "initial-token".to_owned(),
            data_dir: store_identity_dir(&data_dir),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            started_at_unix_ms: 0,
            state: DaemonState::Running,
            api_version: None,
            transports: None,
            token_expires_at_unix_ms: tokens.current_expiry_unix_ms(),
            daemons_index_url: None,
            storage_mode: "plaintext".to_owned(),
            key_source: None,
        };
        // A non-empty directory squatting on the metadata path makes every
        // publish fail until it is removed.
        let blocker = metadata_path(&data_dir);
        fs::create_dir_all(blocker.join("squatter"))?;

        let mut next_rotation_at = Some(0_u128);
        let mut unpublished = false;
        for _ in 0..3 {
            maybe_rotate_token(
                &config,
                &tokens,
                &mut metadata,
                &mut lease,
                &mut next_rotation_at,
                &mut unpublished,
            );
        }
        assert_eq!(
            tokens.rotation_count(),
            1,
            "a failing publish must keep ONE pending token, not rotate every pass"
        );
        assert!(unpublished, "the rotation is still unpublished");
        assert_eq!(next_rotation_at, Some(0), "the schedule must not advance");
        let pending = metadata.token.clone();
        assert_ne!(pending, "initial-token");

        fs::remove_dir_all(&blocker)?;
        maybe_rotate_token(
            &config,
            &tokens,
            &mut metadata,
            &mut lease,
            &mut next_rotation_at,
            &mut unpublished,
        );
        assert_eq!(metadata.token, pending, "the SAME token is published");
        assert_eq!(tokens.rotation_count(), 1);
        assert!(!unpublished);
        assert!(next_rotation_at.is_some_and(|at| at > 0));
        assert_eq!(read_metadata(&data_dir)?.token, pending);
        Ok(())
    }

    #[test]
    fn daemon_rejects_zero_token_ttl() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let mut config = DaemonConfig::new(temp.path().join("store"));
        config.token_ttl_ms = Some(0);
        let error = run_foreground(&config).expect_err("zero ttl must be refused");
        assert!(
            format!("{error:?}").contains("token-ttl"),
            "refusal must name the flag, got: {error:?}"
        );
        Ok(())
    }

    // ── #59/#53: identity gate + transaction time on `semantic_search` ──────

    #[cfg(feature = "embeddings")]
    fn identity(name: &str, dim: u32) -> crate::ir::EmbeddingModel {
        crate::ir::EmbeddingModel {
            provider: "huggingface".to_owned(),
            name: name.to_owned(),
            version: "1".to_owned(),
            dim,
            content_hash: "abc".to_owned(),
        }
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn absent_query_identity_assumes_the_default_model_at_the_vector_width() {
        let (identity, basis) = parse_semantic_query_identity(&json!({ "query_vector": [1.0] }), 4)
            .expect("absent identity is allowed");
        assert_eq!(basis, QueryIdentityBasis::AssumedDefault);
        assert_eq!(
            identity,
            crate::embeddings::default_embedding_model_identity(4)
        );
        let (_, basis) = parse_semantic_query_identity(&json!({ "query_identity": null }), 4)
            .expect("null identity is absent");
        assert_eq!(basis.as_str(), "assumed_default");
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn declared_query_identity_is_used_verbatim() {
        let declared = identity("m", 4);
        let (parsed, basis) =
            parse_semantic_query_identity(&json!({ "query_identity": declared }), 4)
                .expect("well-formed identity");
        assert_eq!(parsed, declared);
        assert_eq!(basis.as_str(), "declared");
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn malformed_or_width_disagreeing_identity_is_bad_request() {
        for bad in [
            json!({ "query_identity": "m" }),
            json!({ "query_identity": { "name": "m" } }),
            json!({ "query_identity": identity("m", 8) }),
        ] {
            let error = parse_semantic_query_identity(&bad, 4).expect_err("must refuse");
            assert_eq!(error.code, ErrorCode::BadRequest, "{bad}");
            assert_eq!(error.field.as_deref(), Some("params.query_identity"));
        }
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn gate_refusals_keep_wire_codes_and_carry_the_cli_refusal_object() {
        use crate::embeddings::{
            IndexCompatibility, VectorIndexState, classify_index_compatibility,
        };

        let loaded = VectorIndexState::Loaded { dimensions: 4 };
        let query = identity("q", 4);
        let cases: [(IndexCompatibility, Option<ErrorCode>, Option<&str>); 6] = [
            (
                classify_index_compatibility(&loaded, std::slice::from_ref(&query), &query),
                None,
                None,
            ),
            (
                classify_index_compatibility(&VectorIndexState::Absent, &[], &query),
                Some(ErrorCode::MissingSemanticIndex),
                None,
            ),
            (
                classify_index_compatibility(&loaded, &[], &query),
                Some(ErrorCode::EmbeddingIdentityUnrecorded),
                Some("embedding_identity_unrecorded"),
            ),
            (
                classify_index_compatibility(
                    &loaded,
                    &[identity("a", 4), identity("b", 4)],
                    &query,
                ),
                Some(ErrorCode::EmbeddingIdentityAmbiguous),
                Some("embedding_identity_ambiguous"),
            ),
            (
                classify_index_compatibility(&loaded, &[identity("other", 4)], &query),
                Some(ErrorCode::EmbeddingModelMismatch),
                Some("embedding_model_mismatch"),
            ),
            (
                classify_index_compatibility(
                    &VectorIndexState::Loaded { dimensions: 8 },
                    &[identity("q", 8)],
                    &query,
                ),
                Some(ErrorCode::IncompatibleEmbeddingDimension),
                Some("embedding_dimension_mismatch"),
            ),
        ];
        for (verdict, wire, refusal) in cases {
            let error = semantic_gate_refusal(&verdict);
            assert_eq!(error.as_ref().map(|e| e.code), wire, "{verdict:?}");
            let details_code = error
                .as_ref()
                .and_then(|e| e.details.as_ref())
                .and_then(|d| d.get("code"))
                .and_then(serde_json::Value::as_str);
            assert_eq!(details_code, refusal, "{verdict:?}");
            if let Some(error) = error
                && let Some(details) = error.details
            {
                // The details ARE the embedded lane's refusal object.
                let expected = verdict.to_error_envelope().expect("refusal envelope");
                assert_eq!(serde_json::Value::Object(*details), expected["error"]);
                assert_eq!(error.status, 422);
            }
        }
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn gate_refusal_details_reach_the_error_envelope() {
        use crate::embeddings::{VectorIndexState, classify_index_compatibility};

        let verdict = classify_index_compatibility(
            &VectorIndexState::Loaded { dimensions: 4 },
            &[identity("other", 4)],
            &identity("q", 4),
        );
        let error = semantic_gate_refusal(&verdict).expect("refuses");
        let envelope = build_error_envelope(Some("r1"), error);
        assert_eq!(envelope["error"]["code"], "embedding_model_mismatch");
        assert_eq!(
            envelope["error"]["details"]["code"],
            "embedding_model_mismatch"
        );
        assert_eq!(
            envelope["error"]["details"]["differing_fields"],
            json!(["name"])
        );
    }

    // ── current_temporal_commit (issue #560) ─────────────────────────────────

    const MULTI_COMMIT_ID: &str =
        "codegraph:v1:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn temporal_symbol(id: &str, commit: &str, valid_time: &str) -> GraphRecord {
        serde_json::from_value(json!({
            "record_type": "node",
            "id": id,
            "kind": "Symbol",
            "schema_version": 1,
            "summary": "issue 560 fixture",
            "user_context": {},
            "name": "alpha",
            "temporal": {
                "git_commit": commit,
                "git_parent_commits": [],
                "valid_time": valid_time,
                "observed_at": valid_time
            },
        }))
        .expect("fixture must deserialize")
    }

    #[test]
    fn current_temporal_commit_picks_the_newest_observation_in_any_order() {
        let c1 = temporal_symbol(MULTI_COMMIT_ID, "c1", "2026-01-01T00:00:00Z");
        let c2 = temporal_symbol(MULTI_COMMIT_ID, "c2", "2026-01-02T00:00:00Z");
        let other = temporal_symbol(
            "codegraph:v1:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "c9",
            "2027-01-01T00:00:00Z",
        );
        let forward = [c1.clone(), c2.clone(), other.clone()];
        let backward = [other, c2, c1];
        assert_eq!(
            current_temporal_commit(MULTI_COMMIT_ID, forward.iter()),
            Some("c2".to_owned())
        );
        assert_eq!(
            current_temporal_commit(MULTI_COMMIT_ID, backward.iter()),
            Some("c2".to_owned()),
            "the choice must not depend on record order"
        );
    }

    #[test]
    fn current_temporal_commit_compares_instants_not_strings() {
        // 01:00+02:00 is 23:00Z the day before: earlier than c1 despite the
        // lexically larger string.
        let c1 = temporal_symbol(MULTI_COMMIT_ID, "c1", "2026-01-01T00:00:00Z");
        let c2 = temporal_symbol(MULTI_COMMIT_ID, "c2", "2026-01-01T01:00:00+02:00");
        assert_eq!(
            current_temporal_commit(MULTI_COMMIT_ID, [c1, c2].iter()),
            Some("c1".to_owned())
        );
    }

    #[test]
    fn current_temporal_commit_breaks_time_ties_by_commit() {
        let a = temporal_symbol(MULTI_COMMIT_ID, "aaa", "2026-01-01T00:00:00Z");
        let b = temporal_symbol(MULTI_COMMIT_ID, "bbb", "2026-01-01T00:00:00Z");
        assert_eq!(
            current_temporal_commit(MULTI_COMMIT_ID, [b.clone(), a.clone()].iter()),
            Some("bbb".to_owned())
        );
        assert_eq!(
            current_temporal_commit(MULTI_COMMIT_ID, [a, b].iter()),
            Some("bbb".to_owned())
        );
    }

    #[test]
    fn current_temporal_commit_needs_no_routing_for_one_observation() {
        let c1 = temporal_symbol(MULTI_COMMIT_ID, "c1", "2026-01-01T00:00:00Z");
        // The same observation twice (store + retry batch) is still one.
        assert_eq!(
            current_temporal_commit(MULTI_COMMIT_ID, [c1.clone(), c1].iter()),
            None
        );
        assert_eq!(current_temporal_commit(MULTI_COMMIT_ID, [].iter()), None);
    }

    // Issue #559: `eg ingest --adapter daemon` splits a graph by the domain
    // each record ID names, so the daemon's per-request domain check passes.
    fn domain_probe_node(id: &str) -> GraphRecord {
        receipt_node(id, "domain probe")
    }

    #[test]
    fn ingest_domain_of_id_names_every_daemon_domain() {
        let cases = [
            ("codegraph:v12:aa", IngestDomain::Codegraph),
            ("verification:v1:aa", IngestDomain::Verification),
            ("artifact:v1:aa", IngestDomain::Artifact),
            ("project:v1:aa", IngestDomain::Project),
            ("semantic:v1:aa", IngestDomain::Semantic),
            ("log:v1:aa", IngestDomain::Log),
            ("agent_memory:v1:aa", IngestDomain::AgentMemory),
            ("user_context:v1:aa", IngestDomain::UserContext),
        ];
        for (id, domain) in cases {
            assert_eq!(IngestDomain::of_id(id), Some(domain), "{id}");
            // The name is one the daemon's ingest handler accepts, and the
            // daemon's own prefix check agrees with the split.
            assert!(record_id_matches_domain(id, domain.as_str()), "{id}");
        }
        assert_eq!(IngestDomain::of_id("mystery:v1:aa"), None);
        assert_eq!(IngestDomain::of_id(""), None);
        // Every domain once, plus the agent-session group of agent memory.
        assert_eq!(IngestDomain::ALL.len(), cases.len() + 1);
    }

    #[test]
    fn agent_sessions_go_before_the_artifacts_that_name_them() {
        // A `PatchArtifact` names its producer `AgentSession`, which the
        // daemon looks up in the request or the store, so `eg write
        // artifact` output (session + artifact in one file) needs the
        // sessions sent first; the rest of agent memory still goes late.
        let mut session = domain_probe_node("agent_memory:v1:session");
        if let GraphRecord::Node { kind, .. } = &mut session {
            *kind = NodeKind::AgentSession;
        }
        let mut agent = domain_probe_node("agent_memory:v1:agent");
        if let GraphRecord::Node { kind, .. } = &mut agent {
            *kind = NodeKind::Agent;
        }
        let mut session_of = GraphRecord::edge(
            EdgeLabel::SessionOf,
            "agent_memory:v1:session".to_owned(),
            "agent_memory:v1:agent".to_owned(),
            None,
            "session of".to_owned(),
        );
        if let GraphRecord::Edge { id, .. } = &mut session_of {
            *id = "agent_memory:v1:session-of".to_owned();
        }
        let mut run = domain_probe_node("agent_memory:v1:run");
        if let GraphRecord::Node { kind, .. } = &mut run {
            *kind = NodeKind::AgentRun;
        }
        let records = vec![
            domain_probe_node("artifact:v1:patch"),
            domain_probe_node("agent_memory:v1:obs"),
            session_of,
            agent,
            session,
            run,
        ];
        let groups = group_records_by_domain(&records).expect("every ID names a domain");
        let order: Vec<(IngestDomain, usize)> = groups
            .groups
            .iter()
            .map(|(domain, group)| (*domain, group.len()))
            .collect();
        assert_eq!(
            order,
            vec![
                // Agent and session nodes early; every edge (a
                // `SESSION_OF` can start at a late `AgentRun`) and the run
                // go with the rest of agent memory.
                (IngestDomain::AgentSessions, 2),
                (IngestDomain::Artifact, 1),
                (IngestDomain::AgentMemory, 3),
            ]
        );
        assert_eq!(IngestDomain::AgentSessions.as_str(), "agent_memory");
        assert_eq!(IngestDomain::AgentSessions.group_name(), "agent_sessions");
        assert_eq!(
            domain_idempotency_key("k", IngestDomain::AgentSessions, 2),
            "k:agent_sessions"
        );
        assert_eq!(
            IngestDomain::of_id("agent_memory:v1:session"),
            Some(IngestDomain::AgentMemory)
        );
    }

    // ── recovery_key_parts (code feed HTTP 409 on littleguy) ─────────────────

    fn part_edge(source: &str, target: &str) -> GraphRecord {
        GraphRecord::edge(
            EdgeLabel::Imports,
            source.to_owned(),
            target.to_owned(),
            None,
            "imports".to_owned(),
        )
    }

    fn part_tombstone(id: &str, deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: id.to_owned(),
            schema_version: SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: "gone".to_owned(),
            producer: None,
        }
    }

    fn summaries(parts: &[Vec<&GraphRecord>]) -> Vec<Vec<String>> {
        parts
            .iter()
            .map(|part| part.iter().map(|record| record_summary(record)).collect())
            .collect()
    }

    fn record_summary(record: &GraphRecord) -> String {
        match record {
            GraphRecord::Node { summary, .. }
            | GraphRecord::Edge { summary, .. }
            | GraphRecord::Tombstone { summary, .. } => summary.clone(),
        }
    }

    #[test]
    fn recovery_key_parts_leaves_a_request_without_a_repeat_whole() {
        let a = receipt_node("codegraph:v12:a", "a");
        let b = receipt_node("codegraph:v12:b", "b");
        // One ID at two commits is two keys, not a repeat.
        let c1 = temporal_symbol("codegraph:v12:c", "c1", "2026-01-01T00:00:00Z");
        let c2 = temporal_symbol("codegraph:v12:c", "c2", "2026-01-02T00:00:00Z");
        let edge = part_edge("codegraph:v12:a", "codegraph:v12:b");
        assert!(recovery_key_parts(&[&a, &b, &c1, &c2, &edge]).is_none());
        assert!(recovery_key_parts(&[]).is_none());
    }

    #[test]
    fn recovery_key_parts_sends_a_repeated_key_in_a_later_part() {
        // The scan of littleguy: one Import ID twice in one file, and its
        // IMPORTS edge twice, byte for byte.
        let first = receipt_node("codegraph:v12:import", "use at line 7");
        let second = receipt_node("codegraph:v12:import", "use at line 13");
        let other = receipt_node("codegraph:v12:other", "other");
        let edge = part_edge("codegraph:v12:file", "codegraph:v12:import");
        let records = [&edge, &first, &other, &edge, &second];
        let parts = recovery_key_parts(&records).expect("two keys repeat");
        assert_eq!(
            summaries(&parts),
            vec![
                vec!["use at line 7", "other"],
                // Edges start in the last part of the nodes, so each edge
                // binds to the last write of its endpoints.
                vec!["use at line 13", "imports"],
                vec!["imports"],
            ]
        );
        for part in &parts {
            let owned: Vec<GraphRecord> = part.iter().map(|record| (*record).clone()).collect();
            assert!(validate_unique_recovery_keys(&owned).is_ok());
        }
    }

    #[test]
    fn recovery_key_parts_keeps_the_order_of_one_id_and_puts_tombstones_last() {
        let c1a = temporal_symbol("codegraph:v12:c", "c1", "2026-01-01T00:00:00Z");
        let mut c1b = c1a.clone();
        if let GraphRecord::Node { summary, .. } = &mut c1b {
            "c1 again".clone_into(summary);
        }
        let c2 = temporal_symbol("codegraph:v12:c", "c2", "2026-01-02T00:00:00Z");
        let x1 = receipt_node("codegraph:v12:x", "x once");
        let x2 = receipt_node("codegraph:v12:x", "x twice");
        let x3 = receipt_node("codegraph:v12:x", "x thrice");
        let gone = part_tombstone("codegraph:v12:t", "codegraph:v12:x");
        let parts =
            recovery_key_parts(&[&gone, &c1a, &x1, &c1b, &x2, &c2, &x3]).expect("keys repeat");
        assert_eq!(
            summaries(&parts),
            vec![
                vec!["issue 560 fixture", "x once"],
                // c2 follows the second c1 write, as in the given order.
                vec!["c1 again", "issue 560 fixture", "x twice"],
                // The tombstone comes after every write of the ID it deletes.
                vec!["x thrice", "gone"],
            ]
        );
    }

    #[test]
    fn recovery_key_parts_holds_its_contract_on_random_requests() {
        // A seeded generator: small ID and commit alphabets make repeats
        // common. Each request checks the contract of `recovery_key_parts`.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        for _ in 0..500 {
            let len = usize::try_from(next(12)).expect("small") + 1;
            let records: Vec<GraphRecord> = (0..len)
                .map(|serial| {
                    let id = format!("codegraph:v12:{}", next(3));
                    match next(4) {
                        0 => temporal_symbol(&id, &format!("c{}", next(2)), "2026-01-01T00:00:00Z"),
                        1 => part_edge(&format!("codegraph:v12:{}", next(2)), "codegraph:v12:0"),
                        2 => part_tombstone(&format!("codegraph:v12:t{}", next(2)), &id),
                        _ => receipt_node(&id, &format!("n{serial}")),
                    }
                })
                .collect();
            let refs: Vec<&GraphRecord> = records.iter().collect();
            let Some(parts) = recovery_key_parts(&refs) else {
                let owned: Vec<GraphRecord> = records.clone();
                assert!(validate_unique_recovery_keys(&owned).is_ok(), "{records:?}");
                continue;
            };
            assert!(parts.len() > 1, "a split has more than one part");
            assert_eq!(parts.iter().map(Vec::len).sum::<usize>(), records.len());
            // The first and last part of each class: node, edge, tombstone.
            let mut first = [usize::MAX; 3];
            let mut last = [0_usize; 3];
            for (index, part) in parts.iter().enumerate() {
                assert!(!part.is_empty(), "no part is empty: {parts:?}");
                let owned: Vec<GraphRecord> = part.iter().map(|record| (*record).clone()).collect();
                assert!(validate_unique_recovery_keys(&owned).is_ok(), "{parts:?}");
                for record in part {
                    let class = match record {
                        GraphRecord::Node { .. } => 0,
                        GraphRecord::Edge { .. } => 1,
                        GraphRecord::Tombstone { .. } => 2,
                    };
                    first[class] = first[class].min(index);
                    last[class] = last[class].max(index);
                }
            }
            let present = |class: usize| first[class] != usize::MAX;
            if present(0) && present(1) {
                assert!(
                    first[1] >= last[0],
                    "edges follow every node write: {parts:?}"
                );
            }
            for class in [0, 1] {
                if present(class) && present(2) {
                    assert!(
                        first[2] >= last[class],
                        "tombstones follow every write: {parts:?}"
                    );
                }
            }
            // The records of each ID keep the given order across the parts.
            for id in records.iter().map(GraphRecord::id) {
                let given: Vec<&GraphRecord> =
                    records.iter().filter(|record| record.id() == id).collect();
                let sent: Vec<&GraphRecord> = parts
                    .iter()
                    .flatten()
                    .copied()
                    .filter(|record| record.id() == id)
                    .collect();
                assert_eq!(given, sent, "the order of {id}");
            }
        }
    }

    #[test]
    fn group_records_by_domain_sends_code_first_and_agent_memory_late() {
        let records = vec![
            domain_probe_node("agent_memory:v1:obs"),
            domain_probe_node("log:v1:line"),
            domain_probe_node("codegraph:v12:b"),
            domain_probe_node("verification:v1:run"),
            domain_probe_node("codegraph:v12:a"),
        ];
        let groups = group_records_by_domain(&records).expect("every ID names a domain");
        let order: Vec<(IngestDomain, Vec<&str>)> = groups
            .groups
            .iter()
            .map(|(domain, group)| (*domain, group.iter().map(|r| r.id()).collect()))
            .collect();
        assert_eq!(
            order,
            vec![
                // File order is kept within a domain.
                (
                    IngestDomain::Codegraph,
                    vec!["codegraph:v12:b", "codegraph:v12:a"]
                ),
                (IngestDomain::Verification, vec!["verification:v1:run"]),
                (IngestDomain::Log, vec!["log:v1:line"]),
                (IngestDomain::AgentMemory, vec!["agent_memory:v1:obs"]),
            ]
        );
    }

    #[test]
    fn group_records_by_domain_keeps_edges_the_daemon_could_make_itself() {
        // Review of #559: dropping such an edge client-side lost the
        // criterion `EXTERNAL_HANDLE` edges that no node field regenerates,
        // so every record is sent and the daemon decides, loudly.
        let mut handle = GraphRecord::edge(
            EdgeLabel::ExternalHandle,
            "project:v1:criterion".to_owned(),
            "project:v1:link".to_owned(),
            None,
            "external handle".to_owned(),
        );
        if let GraphRecord::Edge { id, .. } = &mut handle {
            *id = "project:v1:handle".to_owned();
        }
        let records = vec![domain_probe_node("project:v1:criterion"), handle];
        let groups = group_records_by_domain(&records).expect("every ID names a domain");
        assert_eq!(groups.groups.len(), 1);
        assert_eq!(groups.groups[0].0, IngestDomain::Project);
        assert_eq!(groups.groups[0].1.len(), 2);
    }

    #[test]
    fn group_records_by_domain_refuses_an_unknown_prefix_with_a_safe_id() {
        let records = vec![
            domain_probe_node("codegraph:v12:a"),
            domain_probe_node("mystery:v1:\u{1b}[31mred"),
        ];
        let error = group_records_by_domain(&records).expect_err("unknown prefix");
        assert_eq!(error.record_id, "mystery:v1:?[31mred");
        assert!(
            error
                .to_string()
                .contains("names no domain the daemon ingests")
        );

        let long = format!("mystery:{}", "x".repeat(500));
        let error = group_records_by_domain(&[domain_probe_node(&long)]).expect_err("unknown");
        assert!(error.record_id.ends_with("..."));
        assert_eq!(error.record_id.chars().count(), 203);
    }

    #[test]
    fn group_records_by_domain_of_nothing_is_empty() {
        let groups = group_records_by_domain(&[]).expect("empty graph");
        assert!(groups.groups.is_empty());
    }

    #[test]
    fn domain_idempotency_key_keeps_a_single_domain_key_unchanged() {
        assert_eq!(
            domain_idempotency_key("k1", IngestDomain::AgentMemory, 1),
            "k1"
        );
        assert_eq!(
            domain_idempotency_key("k1", IngestDomain::AgentMemory, 2),
            "k1:agent_memory"
        );
        assert_eq!(
            domain_idempotency_key("k1:batch:3", IngestDomain::Log, 3),
            "k1:batch:3:log"
        );
    }

    #[test]
    fn daemon_ingest_response_absorb_adds_counts_and_ands_idempotent() {
        let mut total = DaemonIngestResponse::empty();
        assert!(total.idempotent);
        total.absorb(DaemonIngestResponse {
            attempted: 2,
            succeeded: 2,
            failed: 0,
            failures: Vec::new(),
            record_ids: vec!["a".to_owned(), "b".to_owned()],
            idempotent: true,
            inserted: 1,
            unchanged: 1,
        });
        total.absorb(DaemonIngestResponse {
            attempted: 1,
            succeeded: 0,
            failed: 1,
            failures: vec![DaemonIngestFailure {
                record_id: "c".to_owned(),
                message: "refused".to_owned(),
            }],
            record_ids: vec!["c".to_owned()],
            idempotent: false,
            inserted: 0,
            unchanged: 0,
        });
        assert_eq!(
            (
                total.attempted,
                total.succeeded,
                total.failed,
                total.inserted,
                total.unchanged
            ),
            (3, 2, 1, 1, 1)
        );
        assert!(!total.idempotent);
        // Bounded memory on the streamed path: no ID is kept.
        assert!(total.record_ids.is_empty());
        assert_eq!(total.failures.len(), 1);
    }

    /// The project graph of a local task file with a criterion that has an
    /// external link of its own: a link no node field makes (issue #578).
    fn criterion_link_project_records(dir: &Path) -> Result<Vec<GraphRecord>> {
        let tasks = dir.join("p578.jsonl");
        std::fs::write(
            &tasks,
            concat!(
                "{\"kind\":\"header\",\"schema_version\":1,\"project_slug\":\"p578\",\"created_at\":\"2026-05-18T00:00:00Z\"}\n",
                "{\"kind\":\"task\",\"local_id\":\"t1\",\"title\":\"Keep criterion links\",\"status\":\"open\",\"priority\":\"normal\",\"assignees\":[],\"labels\":[],\"created_at\":\"2026-05-18T00:00:00Z\",\"updated_at\":\"2026-05-18T00:00:00Z\"}\n",
                "{\"kind\":\"acceptance_criterion\",\"local_id\":\"t1-ac-1\",\"parent_task_local_id\":\"t1\",\"ordinal\":1,\"text\":\"The link survives.\",\"status\":\"unverified\",\"updated_at\":\"2026-05-18T00:00:00Z\"}\n",
                "{\"kind\":\"external_link\",\"local_id\":\"t1-ac-1-gh\",\"parent_local_id\":\"t1-ac-1\",\"system\":\"github\",\"url\":\"https://github.com/acme/widget/issues/7\",\"system_native_id\":\"acme/widget#7\",\"discovered_at\":\"2026-05-18T00:00:00Z\",\"updated_at\":\"2026-05-18T00:00:00Z\"}\n",
                "{\"kind\":\"external_link\",\"local_id\":\"t1-gh\",\"parent_local_id\":\"t1\",\"system\":\"github\",\"url\":\"https://github.com/acme/widget/issues/8\",\"system_native_id\":\"acme/widget#8\",\"discovered_at\":\"2026-05-18T00:00:00Z\",\"updated_at\":\"2026-05-18T00:00:00Z\"}\n",
            ),
        )
        .context("task file should be written")?;
        let opts = crate::local_project::ImportOptions {
            transaction_time: Some("2026-05-18T00:00:00Z".to_owned()),
            ..crate::local_project::ImportOptions::default()
        };
        let imported = crate::local_project::import_local_tasks(&tasks, dir, &opts)?;
        assert_eq!(
            imported.diagnostic_count,
            0,
            "{:?}",
            imported
                .graph
                .records()
                .iter()
                .filter_map(|record| match record {
                    GraphRecord::Node {
                        kind: NodeKind::Diagnostic,
                        summary,
                        ..
                    } => Some(summary.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        );
        Ok(imported.graph.records().to_vec())
    }

    fn fresh_write_command(key: &str, records: &[GraphRecord]) -> Result<WriteCommand> {
        let (response_tx, _response_rx) = mpsc::channel();
        Ok(WriteCommand {
            idempotency_key: key.to_owned(),
            payload_hash: records_hash(records)?,
            records: records.to_vec(),
            dangling_citation_policy: DanglingCitationPolicy::default(),
            persist_indexes: true,
            ticket: Arc::new(WriteTicket::new()),
            response_tx,
        })
    }

    #[test]
    fn importer_project_edges_go_through_the_daemon_and_keep_criterion_links() -> Result<()> {
        // Issue #578: the importer writes the EXTERNAL_HANDLE and
        // OWNED_BY_TASK edges the daemon also makes from node fields. The
        // daemon refused the whole request; dropping the edges client-side
        // lost the criterion's link. The daemon now takes a restated edge.
        let (temp, sink) = empty_daemon_sink()?;
        let idempotency = Arc::new(Mutex::new(IdempotencyStore::with_entries(
            temp.path().join("idempotency.json"),
            BTreeMap::new(),
        )));
        let records = criterion_link_project_records(temp.path())?;
        let handles: Vec<(String, String)> = records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Edge {
                    label: EdgeLabel::ExternalHandle,
                    source,
                    target,
                    ..
                } => Some((source.clone(), target.clone())),
                _ => None,
            })
            .collect();
        // The task's source link, its explicit link, and the criterion's link.
        assert_eq!(handles.len(), 3, "{handles:?}");
        assert!(records.iter().any(|record| matches!(
            record,
            GraphRecord::Edge {
                label: EdgeLabel::OwnedByTask,
                ..
            }
        )));

        let first = apply_write(
            &fresh_write_command("k1", &records)?,
            &sink,
            &idempotency,
            &StoreSnapshots::default(),
            &WriteTimings::default(),
        )
        .map_err(|error| anyhow!(error.message))?;
        assert_eq!(first.failed, 0, "{:?}", first.failures);
        // Each restated edge is written once, as submitted.
        assert_eq!(first.attempted, records.len());
        let unique: BTreeSet<&str> = first.record_ids.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), first.record_ids.len());

        let stored = sink
            .read()
            .map_err(|_| anyhow!("embedded sink lock poisoned"))?
            .read_all_records()
            .map_err(|error| anyhow!(error.to_string()))?;
        for (source, target) in &handles {
            assert!(
                stored.iter().any(|record| matches!(
                    record,
                    GraphRecord::Edge { label: EdgeLabel::ExternalHandle, source: s, target: t, .. }
                        if s == source && t == target
                )),
                "EXTERNAL_HANDLE {source} -> {target} must be stored"
            );
        }

        // The same file again under a new key changes nothing.
        let again = apply_write(
            &fresh_write_command("k2", &records)?,
            &sink,
            &idempotency,
            &StoreSnapshots::default(),
            &WriteTimings::default(),
        )
        .map_err(|error| anyhow!(error.message))?;
        assert_eq!((again.failed, again.inserted), (0, 0), "{again:?}");

        // A crash before the receipt commits leaves a pending receipt with
        // the submitted records: offline repair finds them durable, not in
        // conflict (Codex review of #597).
        let guard = sink
            .read()
            .map_err(|_| anyhow!("embedded sink lock poisoned"))?;
        let anomaly = classify_pending_receipt(
            "k1",
            &records_hash(&records)?,
            &first.record_ids,
            &records,
            &guard,
        )
        .map_err(|error| anyhow!(error.to_string()))?
        .context("a committed pending receipt is an anomaly to finalize")?;
        assert!(
            matches!(anomaly.class, WriteReceiptAnomalyClass::PartialCommitted),
            "{:?}",
            anomaly.class
        );
        assert!(anomaly.structurally_repairable);
        drop(guard);
        Ok(())
    }

    #[test]
    fn a_restated_synthesized_edge_may_differ_only_in_summary_and_producer() -> Result<()> {
        let temp = tempfile::tempdir().context("temp dir should be created")?;
        let records = criterion_link_project_records(temp.path())?;
        let synthesized = project_edge(
            EdgeLabel::OwnedByTask,
            "project:v1:criterion",
            "project:v1:task",
            "AcceptanceCriterion belongs to Task",
        );
        let mut restated = synthesized.clone();
        if let GraphRecord::Edge {
            summary, producer, ..
        } = &mut restated
        {
            *summary = "importer wording".to_owned();
            *producer = records.iter().find_map(|record| match record {
                GraphRecord::Node { producer, .. } => producer.clone(),
                _ => None,
            });
        }
        let ids = restated_synthesized_edge_ids(
            std::slice::from_ref(&restated),
            std::slice::from_ref(&synthesized),
        )
        .map_err(|error| anyhow!(error.message))?;
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec![synthesized.id()]);

        // Another fact under the ID: a confidence the daemon would not write.
        let mut other = synthesized.clone();
        if let GraphRecord::Edge { confidence, .. } = &mut other {
            *confidence = Some("0.5".to_owned());
        }
        // A node that takes the ID of the edge.
        let node = GraphRecord::node(
            synthesized.id().to_owned(),
            NodeKind::Task,
            None,
            None,
            None,
            "not an edge".to_owned(),
        );
        for submitted in [other, node] {
            let error = restated_synthesized_edge_ids(
                std::slice::from_ref(&submitted),
                std::slice::from_ref(&synthesized),
            )
            .expect_err("another record under a synthesized ID is a conflict");
            assert!(
                error
                    .message
                    .contains("conflicts with a submitted record that is not the same edge"),
                "{}",
                error.message
            );
        }

        // A conflicting edge next to a matching restatement under one ID is
        // still a conflict, in either order (Codex review of #597).
        let mut conflicting = synthesized.clone();
        if let GraphRecord::Edge { confidence, .. } = &mut conflicting {
            *confidence = Some("0.5".to_owned());
        }
        for pair in [
            [conflicting.clone(), restated.clone()],
            [restated.clone(), conflicting],
        ] {
            let error = restated_synthesized_edge_ids(&pair, std::slice::from_ref(&synthesized))
                .expect_err("a conflict beside a restatement is still a conflict");
            assert!(
                error.message.contains("not the same edge"),
                "{}",
                error.message
            );
        }

        // An unrelated submitted record is not touched.
        let ids = restated_synthesized_edge_ids(&records, std::slice::from_ref(&synthesized))
            .map_err(|error| anyhow!(error.message))?;
        assert!(ids.is_empty());
        Ok(())
    }
}
