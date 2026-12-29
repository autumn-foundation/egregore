//! The code feed of `eg serve` (ADR 0008).
//!
//! zerg feeds the index of an owner. It sends data, never records: for the
//! code feed it names a repository and a git remote, and `eg serve` does
//! the rest on its own host.
//!
//! - `POST /feed/code` starts one run and answers 202 at once. A second
//!   run while one is busy answers 409 `feed_busy`.
//! - `GET /feed/status` answers the last run of each repository.
//!
//! A run clones the repository once, then fetches it. It replays its
//! history with `eg scan-history`, resuming from the last output, and sends
//! only the lines that are new since the last run to the daemon with
//! `eg ingest --adapter daemon`. Lines are sorted and deterministic, so the
//! set difference of two outputs is exactly the new records.
//!
//! A run moves in steps, so a slow link or a long history makes progress
//! across runs. The first clone takes the newest `step_commits` commits,
//! then deepens by the same count until the history is whole. A failed
//! step is tried again, and a shallow clone that a run leaves behind
//! deepens on in the next run. The replay builds its frontier in steps of
//! about `step_commits` commits along the first-parent chain. Each step
//! sends its new lines and keeps its frontier, so a run that stops at its
//! time budget loses nothing. The status names how far it got.
//!
//! A run is bounded (issue #533). A repository whose history holds more
//! commits than the window replays only its newest commits, and later runs add
//! the new commits to that window. A step whose records the host cannot hold is
//! refused before the daemon takes them. Every `eg`
//! child of a run is watched: one that outgrows the memory cap or runs past
//! the time limit is killed, and the run fails with a stable code in
//! `/feed/status` instead of taking the host down with it.
//!
//! With `eg serve --engine` a run writes each commit to the store of this
//! process instead ([`feed_engine`]). It has no steps, no output files and no
//! child but Git.
//!
//! The git credential rides in the request and reaches git through its
//! environment only (`GIT_CONFIG_*`), so it is never on a command line, in a
//! file, or in the status answer.
//!
//! Embeddings are not part of this slice: a daemon ingest writes no vectors,
//! so `search_code` reports `semantic_index_absent` on a fed store.

use std::{
    collections::{BTreeMap, HashSet},
    io::Read as _,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::engine::service::{Engine, versions};
use crate::github::import::ImportOptions;
use crate::github::state::State;
use crate::records_cache::RecordsCache;
use crate::serve_copy::{copy_old_store, link_copied};
use crate::sprite_task::{self, Keeper};

/// The path that starts a code feed run.
pub const FEED_CODE_PATH: &str = "/feed/code";

/// The path that starts a GitHub feed run.
pub const FEED_GITHUB_PATH: &str = "/feed/github";

/// The path that reports feed runs.
pub const FEED_STATUS_PATH: &str = "/feed/status";

/// The agent id the feed writes under. A feed is not an agent claim.
pub const FEED_AGENT: &str = "zerg-feed";

/// The longest error text a status answer carries.
const ERROR_MAX_CHARS: usize = 400;

/// The resident memory an `eg` child of a feed may reach, in MiB, when the
/// operator names no cap (issue #533).
pub const DEFAULT_FEED_MAX_RSS_MIB: u64 = 4096;

/// How long an `eg` child of a feed may run, in seconds, when the operator
/// names no limit (issue #533).
pub const DEFAULT_FEED_TIMEOUT_SECS: u64 = 1800;

/// The commits one clone step fetches and one replay step adds, when the
/// operator names no size.
pub const DEFAULT_FEED_STEP_COMMITS: u32 = 100;

/// The tries of one clone or fetch step. A long transfer through a proxy
/// can drop mid-way, and a second try of a small step usually passes.
const GIT_TRIES: u32 = 3;

/// The pause before the next try of a failed git step.
const GIT_RETRY_PAUSE: Duration = Duration::from_secs(2);

/// The memory a feed leaves to the rest of the host, in bytes. The daemon,
/// `eg serve` and a feed share one Sprite. Past its memory the whole
/// container dies, so a feed must fail first.
const HOST_MEMORY_RESERVE_BYTES: u64 = 512 * 1024 * 1024;

/// The memory that the daemon takes at the peak of an ingest for each byte of
/// its records. Three steps of littleguy, 331 to 566 MB each, took 4.9 to 6.6
/// (2026-12-28).
const INGEST_BYTES_PER_DELTA_BYTE: u64 = 6;

/// How often a watched child is checked.
const WATCH_INTERVAL: Duration = Duration::from_millis(100);

/// What one feed run may spend (issue #533).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedLimits {
    /// The most commits a code feed replays. `None` (the default, as for
    /// `eg init`) replays the full history. A request may ask for fewer,
    /// never more.
    pub max_commits: Option<u32>,
    /// The resident memory, in bytes, at which an `eg` child is killed.
    pub max_rss_bytes: u64,
    /// The time after which an `eg` child is killed. A run also takes no
    /// new replay step after it has run this long.
    pub timeout: Duration,
    /// The commits one clone step fetches and one replay step adds.
    pub step_commits: u32,
    /// The most replay steps one run takes. `None`: no count, only the
    /// time budget. For tests.
    pub max_steps: Option<u32>,
}

impl Default for FeedLimits {
    fn default() -> Self {
        Self {
            max_commits: None,
            max_rss_bytes: DEFAULT_FEED_MAX_RSS_MIB * 1024 * 1024,
            timeout: Duration::from_secs(DEFAULT_FEED_TIMEOUT_SECS),
            step_commits: DEFAULT_FEED_STEP_COMMITS,
            max_steps: None,
        }
    }
}

/// One request to feed code.
#[derive(Debug, Clone, Deserialize)]
pub struct CodeFeedRequest {
    /// `owner/name`. It names the repository in the store and on disk.
    pub repo: String,
    /// The git remote to clone and fetch.
    pub remote: String,
    /// A value for the `Authorization` header of git requests, such as
    /// `Bearer <token>`. It is never stored or echoed.
    #[serde(default)]
    pub git_authorization: Option<String>,
    /// The most commits to replay, from 1 up to the server's own window.
    /// Absent: the server's window.
    #[serde(default)]
    pub max_commits: Option<u32>,
}

/// One request to feed the issues, pull requests and reviews of a GitHub
/// repository, through `eg import github`.
#[derive(Debug, Clone, Deserialize)]
pub struct GithubFeedRequest {
    /// `owner/name` on GitHub.
    pub repo: String,
    /// The REST API base. zerg names its own proxy, so the GitHub token of
    /// the owner stays in zerg.
    pub api_base: String,
    /// The token for the API base. It reaches `eg import github` through
    /// `GH_TOKEN` only, and is never stored or echoed.
    pub token: String,
}

/// Why a feed request is refused before it runs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FeedRequestError {
    /// The repository is not `owner/name` of safe characters.
    #[error("repo must be owner/name of letters, digits, '-', '_' and '.'")]
    BadRepo,
    /// The remote is not an allowed URL.
    #[error("remote must be an https URL")]
    BadRemote,
    /// The credential holds a line break.
    #[error("git_authorization must be one line")]
    BadAuthorization,
    /// The API base is not an allowed URL.
    #[error("api_base must be an https URL")]
    BadApiBase,
    /// The window is zero or wider than the server allows.
    #[error("max_commits must be from 1 to {0}")]
    BadMaxCommits(u32),
}

impl FeedRequestError {
    /// The stable code of the refusal.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadRepo => "invalid_repo",
            Self::BadRemote => "invalid_remote",
            Self::BadAuthorization => "invalid_git_authorization",
            Self::BadApiBase => "invalid_api_base",
            Self::BadMaxCommits(_) => "invalid_max_commits",
        }
    }
}

/// Checks a repository name and returns the slug used on disk.
///
/// # Errors
///
/// Returns [`FeedRequestError::BadRepo`] for anything but `owner/name` of
/// letters, digits, `-`, `_` and `.`, where no part is `.` or `..`.
pub fn repo_slug(repo: &str) -> Result<String, FeedRequestError> {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(FeedRequestError::BadRepo);
    };
    let ok = |part: &str| {
        !part.is_empty()
            && part.len() <= 100
            && part != "."
            && part != ".."
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if ok(owner) && ok(name) {
        // `+` never occurs in a part, so two names never share a slug.
        Ok(format!("{owner}+{name}"))
    } else {
        Err(FeedRequestError::BadRepo)
    }
}

/// Checks a remote. `https` is always allowed; a `file` remote only when
/// the server allows local remotes (tests).
///
/// # Errors
///
/// Returns [`FeedRequestError::BadRemote`] otherwise.
pub fn check_remote(remote: &str, allow_local: bool) -> Result<(), FeedRequestError> {
    let printable = !remote.is_empty() && !remote.chars().any(char::is_control);
    let https = remote.starts_with("https://") && !remote.contains('@');
    let local = allow_local && remote.starts_with("file://");
    if printable && (https || local) {
        Ok(())
    } else {
        Err(FeedRequestError::BadRemote)
    }
}

/// Checks an API base. `https` is always allowed; plain `http` to a
/// loopback address only when the server allows local remotes (tests).
///
/// # Errors
///
/// Returns [`FeedRequestError::BadApiBase`] otherwise.
pub fn check_api_base(api_base: &str, allow_local: bool) -> Result<(), FeedRequestError> {
    let printable = !api_base.is_empty() && !api_base.chars().any(char::is_control);
    let https = api_base.starts_with("https://") && !api_base.contains('@');
    let local = allow_local && api_base.starts_with("http://127.0.0.1:");
    if printable && (https || local) {
        Ok(())
    } else {
        Err(FeedRequestError::BadApiBase)
    }
}

/// The lines of `next` that `previous` does not hold, in order. The
/// producer start time takes no part in the comparison.
#[must_use]
pub fn new_lines<'a>(previous: &str, next: &'a str) -> Vec<&'a str> {
    let seen: HashSet<[u8; 32]> = previous.lines().map(line_digest).collect();
    next.lines()
        .filter(|line| !line.is_empty() && !seen.contains(&line_digest(line)))
        .collect()
}

/// The digest of a line without its producer start time. A set of digests
/// costs 32 bytes a line, so the feed never holds a whole output.
fn line_digest(line: &str) -> [u8; 32] {
    *blake3::hash(comparable(line).as_bytes()).as_bytes()
}

/// Writes the lines of the file `next` that the file `previous` does not
/// hold to `delta`, in order, as [`new_lines`] picks them. A missing
/// `previous` holds nothing. Answers the lines written and a digest of
/// them.
///
/// Both files stream from disk. The memory is one digest per line of
/// `previous`, not the text of either file.
pub(crate) fn write_new_lines(
    previous: &Path,
    next: &Path,
    delta: &Path,
) -> Result<(usize, String), String> {
    use std::io::{BufRead as _, Write as _};
    let open = |path: &Path| {
        std::fs::File::open(path)
            .map(std::io::BufReader::new)
            .map_err(|error| format!("read {}: {error}", path.display()))
    };
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    if previous.is_file() {
        for line in open(previous)?.lines() {
            let line = line.map_err(|error| format!("read: {error}"))?;
            seen.insert(line_digest(&line));
        }
    }
    let file = std::fs::File::create(delta).map_err(|error| format!("write: {error}"))?;
    let mut out = std::io::BufWriter::new(file);
    let mut hasher = blake3::Hasher::new();
    let mut count = 0;
    for line in open(next)?.lines() {
        let line = line.map_err(|error| format!("read: {error}"))?;
        if line.is_empty() || seen.contains(&line_digest(&line)) {
            continue;
        }
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
        out.write_all(line.as_bytes())
            .and_then(|()| out.write_all(b"\n"))
            .map_err(|error| format!("write: {error}"))?;
        count += 1;
    }
    out.flush().map_err(|error| format!("write: {error}"))?;
    Ok((count, hasher.finalize().to_hex().to_string()))
}

/// A line without its producer start time.
///
/// A resumed replay stamps every record with the time of the new head
/// commit. A record that differs only in that time is not new, so the
/// feed does not send the whole history again on each update.
fn comparable(line: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
        return line.to_owned();
    };
    if let Some(producer) = value
        .get_mut("producer")
        .and_then(serde_json::Value::as_object_mut)
    {
        producer.remove("producer_started_at");
    }
    value.to_string()
}

/// Checks the window a request asks for against the server's own, and
/// answers the window the run uses.
///
/// # Errors
///
/// Returns [`FeedRequestError::BadMaxCommits`] for zero or a window wider
/// than `ceiling`. A caller narrows the server's bound, never widens it.
/// With no ceiling and no request the run replays the full history (`None`).
pub const fn effective_max_commits(
    requested: Option<u32>,
    ceiling: Option<u32>,
) -> Result<Option<u32>, FeedRequestError> {
    let limit = match ceiling {
        Some(limit) => limit,
        None => u32::MAX,
    };
    match requested {
        None => Ok(ceiling),
        Some(value) if value >= 1 && value <= limit => Ok(Some(value)),
        Some(_) => Err(FeedRequestError::BadMaxCommits(limit)),
    }
}

/// How a code feed run cut the history it replayed.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct HistoryWindowStatus {
    /// The newest commits the run replayed.
    pub max_commits: u32,
    /// The commits of the first-parent chain of the default branch: the
    /// commits that a feed replays (issue #651).
    pub total_commits: u64,
}

/// How far a run that stopped at its budget replayed the history. The next
/// run goes on from there.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct HistoryProgress {
    /// The commits that the store holds now.
    pub replayed_commits: u64,
    /// The commits of the first-parent chain of the default branch: the
    /// commits that a feed replays (issue #651).
    pub total_commits: u64,
}

/// Why a feed run failed: a stable code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedFailure {
    /// `feed_memory_exceeded`, `feed_timed_out` or `feed_failed`.
    pub code: &'static str,
    /// What happened. Bounded before it reaches a status answer.
    pub message: String,
}

impl FeedFailure {
    /// Whether the run stopped because it hit a limit of [`FeedLimits`].
    #[must_use]
    pub fn is_limit(&self) -> bool {
        self.code == FEED_MEMORY_EXCEEDED || self.code == FEED_TIMED_OUT
    }
}

impl From<String> for FeedFailure {
    fn from(message: String) -> Self {
        Self {
            code: FEED_FAILED,
            message,
        }
    }
}

/// A child of a run outgrew the memory cap and was killed.
pub const FEED_MEMORY_EXCEEDED: &str = "feed_memory_exceeded";
/// A child of a run ran past the time limit and was killed.
pub const FEED_TIMED_OUT: &str = "feed_timed_out";
/// Any other failure.
pub const FEED_FAILED: &str = "feed_failed";

/// What a run that ended well answers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FeedOutcome {
    head: String,
    sent: usize,
    window: Option<HistoryWindowStatus>,
    progress: Option<HistoryProgress>,
}

/// The last run of one repository.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FeedRun {
    /// `running`, `done` or `failed`.
    pub state: &'static str,
    /// When the run started, RFC 3339.
    pub started_at: String,
    /// When it ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// The commit the run replayed up to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Records sent to the daemon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records_sent: Option<usize>,
    /// Present when the run replayed only the newest commits of a longer
    /// history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_window: Option<HistoryWindowStatus>,
    /// Present when the run stopped at its budget before the head. The
    /// next run goes on from here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_progress: Option<HistoryProgress>,
    /// The stable code of a failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<&'static str>,
    /// Why it failed, bounded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Where a feed works and what it may do.
#[derive(Debug, Clone)]
pub struct FeedConfig {
    /// The store the daemon owns.
    pub data_dir: PathBuf,
    /// Clones and replay outputs live here, never in the store.
    pub feeds_dir: PathBuf,
    /// Allow `file://` remotes. For tests only.
    pub allow_local_remotes: bool,
    /// The `eg` binary that runs `scan-history` and `ingest`.
    pub eg: PathBuf,
    /// What one code feed run may spend.
    pub limits: FeedLimits,
    /// The records the read tools keep between calls. A feed frees them:
    /// they are gigabytes on a large store, and its write replaces them.
    pub records: Arc<RecordsCache>,
    /// The store, when this process has it open. The feeds then write to it
    /// and neither start an `eg` child nor call a daemon.
    pub engine: Option<Arc<Engine>>,
}

/// The feed runs of one `eg serve`.
#[derive(Debug)]
pub struct Feeds {
    config: FeedConfig,
    busy: AtomicBool,
    runs: Mutex<BTreeMap<String, FeedRun>>,
    /// Holds the Sprite while a run lives. A run answers its start request
    /// at once, so no inbound request keeps the Sprite up after that.
    keeper: Keeper,
}

/// The answer to a start request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Started {
    /// The run started.
    Running,
    /// Another run is busy.
    Busy,
    /// The request is refused.
    Refused(FeedRequestError),
}

impl Feeds {
    /// Feeds with `config`, held by the Sprite keeper of the process.
    #[must_use]
    pub fn new(config: FeedConfig) -> Self {
        Self::with_keeper(config, sprite_task::process())
    }

    /// Feeds with `config`, held by `keeper`.
    #[must_use]
    pub const fn with_keeper(config: FeedConfig, keeper: Keeper) -> Self {
        Self {
            config,
            busy: AtomicBool::new(false),
            runs: Mutex::new(BTreeMap::new()),
            keeper,
        }
    }

    /// The last run of each repository.
    #[must_use]
    pub fn status(&self) -> BTreeMap<String, FeedRun> {
        self.runs
            .lock()
            .map(|runs| runs.clone())
            .unwrap_or_default()
    }

    fn record(&self, repo: &str, run: FeedRun) {
        if let Ok(mut runs) = self.runs.lock() {
            runs.insert(repo.to_owned(), run);
        }
    }

    /// Starts a code feed run on a blocking thread.
    pub fn start(self: &Arc<Self>, request: CodeFeedRequest) -> Started {
        let checked = repo_slug(&request.repo).and_then(|slug| {
            check_remote(&request.remote, self.config.allow_local_remotes)?;
            if request
                .git_authorization
                .as_deref()
                .is_some_and(|value| value.contains(['\r', '\n']))
            {
                return Err(FeedRequestError::BadAuthorization);
            }
            let window =
                effective_max_commits(request.max_commits, self.config.limits.max_commits)?;
            Ok((slug, window))
        });
        let (slug, window) = match checked {
            Ok(checked) => checked,
            Err(error) => return Started::Refused(error),
        };
        let key = request.repo.clone();
        self.spawn(key, move |config| {
            run_code_feed(config, &request, &slug, window)
        })
    }

    /// Starts a GitHub feed run on a blocking thread. Its status is under
    /// `github:<owner>/<name>`.
    pub fn start_github(self: &Arc<Self>, request: GithubFeedRequest) -> Started {
        let checked = repo_slug(&request.repo).and_then(|slug| {
            check_api_base(&request.api_base, self.config.allow_local_remotes)?;
            if request.token.is_empty() || request.token.chars().any(char::is_control) {
                return Err(FeedRequestError::BadAuthorization);
            }
            Ok(slug)
        });
        let slug = match checked {
            Ok(slug) => slug,
            Err(error) => return Started::Refused(error),
        };
        let key = format!("github:{}", request.repo);
        self.spawn(key, move |config| {
            run_github_feed(config, &request, &slug)
                .map(|(head, sent)| FeedOutcome {
                    head,
                    sent,
                    window: None,
                    progress: None,
                })
                .map_err(FeedFailure::from)
        })
    }

    /// Starts the copy of the reports of an old store. Its status is under
    /// `old-store`. No feed runs meanwhile, so none writes a newer state of
    /// something that the copy then writes too.
    pub fn start_copy(self: &Arc<Self>, old: PathBuf) -> Started {
        self.spawn("old-store".to_owned(), move |config| {
            let sent = match &config.engine {
                Some(engine) => copy_old_store(config, engine, &old)?,
                None => 0,
            };
            Ok(FeedOutcome {
                head: String::new(),
                sent,
                window: None,
                progress: None,
            })
        })
    }

    /// Runs `job` on its own thread when no other feed runs, and keeps its
    /// outcome under `key`.
    fn spawn<F>(self: &Arc<Self>, key: String, job: F) -> Started
    where
        F: FnOnce(&FeedConfig) -> Result<FeedOutcome, FeedFailure> + Send + 'static,
    {
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Started::Busy;
        }
        let started_at = now();
        self.record(
            &key,
            FeedRun {
                state: "running",
                started_at: started_at.clone(),
                finished_at: None,
                head: None,
                records_sent: None,
                history_window: None,
                history_progress: None,
                error_code: None,
                error: None,
            },
        );
        let feeds = Arc::clone(self);
        // The guard is taken before the thread starts, so no gap lets the
        // Sprite pause between the answer and the run.
        let hold = self.keeper.busy();
        std::thread::spawn(move || {
            let _hold = hold;
            let run = match job(&feeds.config) {
                Ok(outcome) => FeedRun {
                    state: "done",
                    started_at,
                    finished_at: Some(now()),
                    head: Some(outcome.head).filter(|head| !head.is_empty()),
                    records_sent: Some(outcome.sent),
                    history_window: outcome.window,
                    history_progress: outcome.progress,
                    error_code: None,
                    error: None,
                },
                Err(failure) => FeedRun {
                    state: "failed",
                    started_at,
                    finished_at: Some(now()),
                    head: None,
                    records_sent: None,
                    history_window: None,
                    history_progress: None,
                    error_code: Some(failure.code),
                    error: Some(bounded(&failure.message)),
                },
            };
            feeds.record(&key, run);
            feeds.busy.store(false, Ordering::Release);
        });
        Started::Running
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn bounded(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    clean.trim().chars().take(ERROR_MAX_CHARS).collect()
}

/// A git command that may fetch the remote the request names, with the
/// credential in its environment only.
fn git(request: &CodeFeedRequest) -> Command {
    let mut command = crate::git_command::network_git();
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    if let Some(value) = &request.git_authorization {
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: {value}"));
    }
    command
}

fn run(command: &mut Command, what: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("{what}: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// Runs `command` like [`run`], and kills it when it outgrows
/// `limits.max_rss_bytes` or runs past `limits.timeout` (issue #533).
///
/// Its output is drained on threads, so a full pipe never stalls it.
pub(crate) fn run_bounded(
    command: &mut Command,
    what: &str,
    limits: &FeedLimits,
) -> Result<String, FeedFailure> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| FeedFailure::from(format!("{what}: {error}")))?;
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
    );
    let verdict = watch(&mut child, what, limits);
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    let status = verdict?;
    if status.success() {
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    } else {
        Err(FeedFailure::from(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&stderr)
        )))
    }
}

/// Waits for `child`, and kills it at the first check that finds it over a
/// limit.
fn watch(
    child: &mut std::process::Child,
    what: &str,
    limits: &FeedLimits,
) -> Result<ExitStatus, FeedFailure> {
    let started = Instant::now();
    let mut peak = 0_u64;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => return Err(FeedFailure::from(format!("{what}: {error}"))),
        }
        let rss = resident_bytes(child.id()).unwrap_or(0);
        peak = peak.max(rss);
        let over = if rss > limits.max_rss_bytes {
            Some(FeedFailure {
                code: FEED_MEMORY_EXCEEDED,
                message: format!(
                    "{what} was stopped at {} MiB resident, over the {} MiB cap; \
                     narrow the history with max_commits or raise --feed-max-rss-mib",
                    rss / (1024 * 1024),
                    limits.max_rss_bytes / (1024 * 1024),
                ),
            })
        } else if let Some(available) = starved_host(rss, available_bytes()) {
            Some(FeedFailure {
                code: FEED_MEMORY_EXCEEDED,
                message: format!(
                    "{what} was stopped at {} MiB resident, because the host had only {} MiB \
                     left; narrow the history with max_commits or give the host more memory",
                    rss / (1024 * 1024),
                    available / (1024 * 1024),
                ),
            })
        } else if started.elapsed() > limits.timeout {
            Some(FeedFailure {
                code: FEED_TIMED_OUT,
                message: format!(
                    "{what} was stopped after {} s, over the time limit (peak {} MiB \
                     resident); narrow the history with max_commits or raise \
                     --feed-timeout-secs",
                    limits.timeout.as_secs(),
                    peak / (1024 * 1024),
                ),
            })
        } else {
            None
        };
        if let Some(failure) = over {
            let _ = child.kill();
            let _ = child.wait();
            return Err(failure);
        }
        std::thread::sleep(WATCH_INTERVAL);
    }
}

/// The memory left on the host when it is below
/// [`HOST_MEMORY_RESERVE_BYTES`] and a child of `rss` bytes holds more than
/// that. Stopping a smaller child would free too little to help.
const fn starved_host(rss: u64, available: Option<u64>) -> Option<u64> {
    match available {
        Some(available) if available < HOST_MEMORY_RESERVE_BYTES && rss > available => {
            Some(available)
        }
        Some(_) | None => None,
    }
}

/// The failure of a step whose `delta` bytes of records need more memory in
/// the daemon than the host has left.
///
/// No watch can stop the daemon as it stops a child: a host out of memory
/// takes the daemon and this server down together, and the next run does
/// the same again. So the step is refused before it is sent.
fn too_large_for_host(delta: u64, available: Option<u64>) -> Option<FeedFailure> {
    const MIB: u64 = 1024 * 1024;
    let needs = delta.saturating_mul(INGEST_BYTES_PER_DELTA_BYTE);
    let available = available.filter(|&available| available < needs)?;
    Some(FeedFailure {
        code: FEED_MEMORY_EXCEEDED,
        message: format!(
            "the next {} MiB of records need about {} MiB in the daemon, and the host has {} MiB \
             left; start an empty store with fewer commits of history (max_commits), or give the \
             host more memory",
            delta / MIB,
            needs / MIB,
            available / MIB,
        ),
    })
}

/// The memory the host can still give, in bytes, where the platform tells.
#[cfg(target_os = "linux")]
fn available_bytes() -> Option<u64> {
    parse_kib_line(
        &std::fs::read_to_string("/proc/meminfo").ok()?,
        "MemAvailable:",
    )
}

/// The memory the host can still give, in bytes, where the platform tells.
#[cfg(not(target_os = "linux"))]
const fn available_bytes() -> Option<u64> {
    None
}

/// The resident memory of process `pid` in bytes, where the platform tells.
#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    parse_kib_line(&status, "VmRSS:")
}

/// The resident memory of process `pid` in bytes, where the platform tells.
/// Elsewhere only the time limit applies.
#[cfg(not(target_os = "linux"))]
const fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

/// The value of the line of a `/proc` text that starts with `name`, in bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_kib_line(text: &str, name: &str) -> Option<u64> {
    let mut fields = text
        .lines()
        .find_map(|line| line.strip_prefix(name))?
        .split_whitespace();
    let value: u64 = fields.next()?.parse().ok()?;
    match fields.next() {
        Some("kB") => value.checked_mul(1024),
        _ => None,
    }
}

/// The commits reachable from `rev` in `clone`.
fn commit_count_at(request: &CodeFeedRequest, clone: &Path, rev: &str) -> Result<u64, String> {
    let count = run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["rev-list", "--count", rev]),
        "git rev-list",
    )?;
    count
        .trim()
        .parse()
        .map_err(|error| format!("git rev-list: {error}"))
}

/// The commits reachable from `HEAD` in `clone`.
fn commit_count(request: &CodeFeedRequest, clone: &Path) -> Result<u64, String> {
    commit_count_at(request, clone, "HEAD")
}

/// The commits of the first-parent chain of `rev` in `clone`: the commits
/// that a feed replay of `rev` replays (issue #651).
fn trunk_count_at(request: &CodeFeedRequest, clone: &Path, rev: &str) -> Result<u64, String> {
    let count = run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["rev-list", "--first-parent", "--count", rev]),
        "git rev-list",
    )?;
    count
        .trim()
        .parse()
        .map_err(|error| format!("git rev-list: {error}"))
}

/// Runs `step` up to `tries` times, with `pause` between tries, and
/// answers its first success or its last error.
fn retried<T>(
    tries: u32,
    pause: Duration,
    mut step: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut last = String::new();
    for attempt in 0..tries.max(1) {
        if attempt > 0 {
            std::thread::sleep(pause);
        }
        match step() {
            Ok(value) => return Ok(value),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Whether `clone` holds only part of its history.
fn is_shallow(request: &CodeFeedRequest, clone: &Path) -> Result<bool, String> {
    let answer = run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["rev-parse", "--is-shallow-repository"]),
        "git rev-parse",
    )?;
    Ok(answer.trim() == "true")
}

/// How a deepen ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deepened {
    /// The clone holds its whole history.
    Whole,
    /// The fetches passed, yet the clone stays shallow with no new commit.
    /// Its shallow boundary does not belong to this remote, such as after a
    /// move to an unrelated repository.
    Stuck,
}

/// Fetches the older history of a shallow `clone`, `step` commits at a
/// time, until the history is whole.
///
/// Each fetch is small, so a link that drops a long transfer still makes
/// progress. A step that fails after its tries ends the run, and the next
/// run deepens on from the commits that the clone holds.
fn deepen(request: &CodeFeedRequest, clone: &Path, step: u32) -> Result<Deepened, String> {
    let deepen_arg = format!("--deepen={}", step.max(1));
    while is_shallow(request, clone)? {
        let before = commit_count(request, clone)?;
        let fetch = |args: &[&str]| {
            retried(GIT_TRIES, GIT_RETRY_PAUSE, || {
                run(git(request).arg("-C").arg(clone).args(args), "git fetch")
            })
            .map_err(|error| {
                format!(
                    "{error} (the clone holds {before} commits; the next run fetches on from there)"
                )
            })
        };
        let stalled = || -> Result<bool, String> {
            Ok(is_shallow(request, clone)? && commit_count(request, clone)? == before)
        };
        fetch(&[
            "fetch",
            "--quiet",
            "--no-tags",
            &deepen_arg,
            "origin",
            "HEAD",
        ])?;
        // A deepen that reaches the root can end the shallow state with no
        // new commit, and `--unshallow` refuses a whole clone. So the
        // fallback runs only while the clone stays shallow with nothing new.
        if stalled()? {
            fetch(&[
                "fetch",
                "--quiet",
                "--no-tags",
                "--unshallow",
                "origin",
                "HEAD",
            ])?;
            if stalled()? {
                return Ok(Deepened::Stuck);
            }
        }
    }
    Ok(Deepened::Whole)
}

/// Brings the clone of `slug` to the newest commit of the default branch,
/// and answers that commit.
///
/// A new clone starts shallow and deepens in steps of `step` commits. An
/// old clone that cannot become whole from the remote gives way to a new
/// one.
fn sync_clone(request: &CodeFeedRequest, clone: &Path, step: u32) -> Result<String, String> {
    if clone.join(".git").is_dir() && !resync_clone(request, clone, step)? {
        let _ = std::fs::remove_dir_all(clone);
    }
    if !clone.join(".git").is_dir() {
        fresh_clone(request, clone, step)?;
    }
    let head = run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["rev-parse", "HEAD"]),
        "git rev-parse",
    )?;
    Ok(head.trim().to_owned())
}

/// Brings an existing clone to the newest commit of the remote. Answers
/// `false` when the clone is shallow and cannot become whole from it.
fn resync_clone(request: &CodeFeedRequest, clone: &Path, step: u32) -> Result<bool, String> {
    // The caller names the remote on each run. A repository that moved
    // must fetch from its new home, and its credential must never go to the
    // old one, so the clone follows the request first.
    run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["remote", "set-url", "origin"])
            .arg(&request.remote),
        "git remote set-url",
    )?;
    // A clone that an earlier run left shallow deepens first.
    if deepen(request, clone, step)? == Deepened::Stuck {
        return Ok(false);
    }
    retried(GIT_TRIES, GIT_RETRY_PAUSE, || {
        run(
            // `HEAD` names the default branch of the remote now. The
            // refspec that the clone kept names the branch it had then,
            // which a rename or a move leaves behind.
            git(request).arg("-C").arg(clone).args([
                "fetch",
                "--quiet",
                "--no-tags",
                "origin",
                "HEAD",
            ]),
            "git fetch",
        )
    })?;
    run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["reset", "--quiet", "--hard", "FETCH_HEAD"]),
        "git reset",
    )?;
    Ok(true)
}

/// Clones the remote into `clone`, shallow first, then deepens it.
fn fresh_clone(request: &CodeFeedRequest, clone: &Path, step: u32) -> Result<(), String> {
    let depth = format!("--depth={}", step.max(1));
    retried(GIT_TRIES, GIT_RETRY_PAUSE, || {
        // A failed clone can leave a partial folder behind.
        let _ = std::fs::remove_dir_all(clone);
        run(
            git(request)
                .args(["clone", "--quiet", "--no-tags", "--single-branch", &depth])
                .arg(&request.remote)
                .arg(clone),
            "git clone",
        )
    })?;
    match deepen(request, clone, step)? {
        Deepened::Whole => Ok(()),
        Deepened::Stuck => Err("git fetch: a new clone stays shallow with no older commit".into()),
    }
}

/// Where a replay starts.
#[derive(Debug, Clone, Copy)]
enum Replay<'a> {
    /// The whole history.
    Full,
    /// The commits after the tip of a full-history frontier.
    Resume(&'a Path),
    /// The commits after the end of a frontier that can be a window.
    ExtendWindow(&'a Path),
    /// The newest commits only.
    Newest(u32),
}

fn scan_history(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    clone: &Path,
    out: &Path,
    replay: Replay<'_>,
) -> Result<(), FeedFailure> {
    let mut command = Command::new(&config.eg);
    command
        .arg("scan-history")
        .arg(clone)
        .arg("--out")
        .arg(out)
        .arg("--repo-id-override")
        .arg(&request.repo)
        .arg("--no-index")
        // The trunk only: on a history of late merges from branches of an
        // old trunk, a topo replay re-emits most of the tree at each merge
        // and passes the memory cap (issue #651).
        .arg("--first-parent");
    match replay {
        Replay::Full => {}
        Replay::Resume(frontier) => {
            command.arg("--resume-from").arg(frontier);
        }
        Replay::ExtendWindow(frontier) => {
            command
                .arg("--extend-window")
                .arg("--resume-from")
                .arg(frontier);
        }
        Replay::Newest(max_commits) => {
            command.arg("--max-commits").arg(max_commits.to_string());
        }
    }
    config.records.forget();
    run_bounded(&mut command, "eg scan-history", &config.limits).map(|_| ())
}

/// One code feed run. Answers the head commit, the records sent and the
/// window it replayed, or how far it got before its budget ran out.
fn run_code_feed(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    slug: &str,
    max_commits: Option<u32>,
) -> Result<FeedOutcome, FeedFailure> {
    let started = Instant::now();
    let dir = &config.feeds_dir;
    std::fs::create_dir_all(dir).map_err(|error| format!("feeds dir: {error}"))?;
    let paths = FeedPaths::new(dir, slug);

    let head = sync_clone(request, &paths.clone, config.limits.step_commits)?;
    let total_commits = trunk_count_at(request, &paths.clone, "HEAD")?;
    // A stale output from a run that died must never pass for a new one.
    let _ = std::fs::remove_file(&paths.next);
    let window = max_commits
        .filter(|&max_commits| total_commits > u64::from(max_commits))
        .map(|max_commits| HistoryWindowStatus {
            max_commits,
            total_commits,
        });
    if let Some(engine) = &config.engine {
        let history = EngineHistory {
            head,
            total_commits,
            window,
            started,
        };
        return feed_engine(engine, config, request, &paths.clone, history);
    }
    if let Some(bounded) = window {
        let sent = feed_window(config, request, slug, &paths, &head, bounded.max_commits)?;
        return Ok(FeedOutcome {
            head,
            sent,
            window,
            progress: None,
        });
    }
    let result = replay_in_steps(
        config,
        request,
        slug,
        &paths,
        (&head, total_commits),
        started,
    );
    // A step moves the clone to an older commit. The clone ends at the head
    // whatever the steps did, so the next fetch starts from there.
    let _ = run(
        git(request)
            .arg("-C")
            .arg(&paths.clone)
            .args(["reset", "--quiet", "--hard", &head]),
        "git reset",
    );
    let (sent, progress) = result?;
    // A run that stopped part way names the commit that it replayed up to.
    let head = match progress {
        Some(_) => std::fs::read_to_string(&paths.tip)
            .map(|tip| tip.trim().to_owned())
            .unwrap_or(head),
        None => head,
    };
    Ok(FeedOutcome {
        head,
        sent,
        window: None,
        progress,
    })
}

/// The history that a run gives to a store of this process.
struct EngineHistory {
    head: String,
    total_commits: u64,
    window: Option<HistoryWindowStatus>,
    started: Instant,
}

/// Writes the new commits of `clone` to the store of this process.
///
/// It stops after a commit when the budget of the run ends, and the next run
/// goes on from there. A run that stops for memory fails, so that somebody
/// hears of it, and keeps its commits too.
fn feed_engine(
    engine: &Engine,
    config: &FeedConfig,
    request: &CodeFeedRequest,
    clone: &Path,
    history: EngineHistory,
) -> Result<FeedOutcome, FeedFailure> {
    let limits = &config.limits;
    let most_commits = limits
        .max_steps
        .map(|steps| u64::from(steps) * u64::from(limits.step_commits.max(1)));
    let newest = history
        .window
        .map(|window| usize::try_from(window.max_commits).unwrap_or(usize::MAX));
    let mut written = 0;
    let mut starved = None;
    let replayed = engine
        .code(clone, &request.repo, newest, |_| {
            written += 1;
            starved = engine_memory(limits);
            starved.is_none()
                && history.started.elapsed() < limits.timeout
                && most_commits.is_none_or(|most| written < most)
        })
        .map_err(|error| FeedFailure::from(error.to_string()))?;
    let new = versions(&replayed.receipt);
    // The replay asks before each further commit, so not after the last one. A
    // run that wrote nothing has no commit to blame, and does not fail.
    if starved.is_none() && new > 0 {
        starved = engine_memory(limits);
    }
    if let Some(failure) = starved {
        return Err(failure);
    }
    // The code is there, whatever comes of the links. A run with no new code
    // tries them too, since the run that brought the code can have failed here.
    if let Err(failure) = link_copied(config, engine) {
        eprintln!("eg serve: {}", failure.message);
    }
    let left = u64::try_from(replayed.left).unwrap_or(u64::MAX);
    // The commits of a run are those of the first-parent chain, so the last
    // one that it wrote is that many parents back.
    let head = if left == 0 {
        history.head
    } else {
        let last = format!("HEAD~{left}");
        let sha = run(
            git(request)
                .arg("-C")
                .arg(clone)
                .args(["rev-parse", "--verify", &last]),
            "git rev-parse",
        )?;
        sha.trim().to_owned()
    };
    Ok(FeedOutcome {
        head,
        sent: new,
        window: history.window,
        progress: (left > 0).then(|| HistoryProgress {
            replayed_commits: history.total_commits.saturating_sub(left),
            total_commits: history.total_commits,
        }),
    })
}

/// The failure of a run in this process that has too little memory to go on.
fn engine_memory(limits: &FeedLimits) -> Option<FeedFailure> {
    const MIB: u64 = 1024 * 1024;
    let used = resident_bytes(std::process::id())?;
    let message = if used > limits.max_rss_bytes {
        format!(
            "eg serve holds {} MiB, over its limit of {} MiB",
            used / MIB,
            limits.max_rss_bytes / MIB
        )
    } else {
        let left = starved_host(used, available_bytes())?;
        format!("the host has {} MiB of memory left", left / MIB)
    };
    Some(FeedFailure {
        code: FEED_MEMORY_EXCEEDED,
        message: format!("{message}; the next run goes on after the last commit"),
    })
}

/// Feeds the newest commits of a history that is longer than `max_commits`
/// (issue #533). Answers the records sent.
///
/// The run goes on from the last one when it can. The window then keeps its
/// oldest commit and grows by the new commits. A window that slides would
/// start at another commit in each run, and its first commit is a full copy
/// of the tree: the store would take one more copy per push.
fn feed_window(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    slug: &str,
    paths: &FeedPaths,
    head: &str,
    max_commits: u32,
) -> Result<usize, FeedFailure> {
    if let Some(end) = window_end(request, paths, max_commits)? {
        if end.sha == head {
            return Ok(0);
        }
        // A frontier that cannot go on gives way to a new window.
        if scan_history(
            config,
            request,
            &paths.clone,
            &paths.next,
            Replay::ExtendWindow(&paths.frontier),
        )
        .is_ok()
        {
            let sent = send_step(config, slug, paths, &paths.frontier)?;
            match end.window {
                Some(max_commits) => write_window(paths, head, max_commits)?,
                None => write_tip(paths, head)?,
            }
            return Ok(sent);
        }
        let _ = std::fs::remove_file(&paths.next);
    }
    scan_history(
        config,
        request,
        &paths.clone,
        &paths.next,
        Replay::Newest(max_commits),
    )?;
    // The files say where the old frontier ends, and it goes now.
    let _ = std::fs::remove_file(&paths.tip);
    let _ = std::fs::remove_file(&paths.window);
    let sent = send_step(config, slug, paths, &paths.frontier)?;
    write_window(paths, head, max_commits)?;
    Ok(sent)
}

/// Where the last frontier ends.
struct FrontierEnd {
    /// Its newest commit.
    sha: String,
    /// The bound that its window was made with. `None` for a full history.
    window: Option<u32>,
}

/// The end of the last frontier, when a feed of the newest `max_commits`
/// commits can go on from it.
///
/// It cannot when the history was rewritten, when the window was made with
/// a smaller bound, or when more than `max_commits` commits came since.
fn window_end(
    request: &CodeFeedRequest,
    paths: &FeedPaths,
    max_commits: u32,
) -> Result<Option<FrontierEnd>, FeedFailure> {
    if !paths.frontier.is_file() {
        return Ok(None);
    }
    let end = if let Ok(window) = std::fs::read_to_string(&paths.window) {
        let mut fields = window.split_whitespace();
        let (Some(sha), Some(Ok(bound))) = (fields.next(), fields.next().map(str::parse::<u32>))
        else {
            return Ok(None);
        };
        FrontierEnd {
            sha: sha.to_owned(),
            window: Some(bound),
        }
    } else if let Ok(tip) = std::fs::read_to_string(&paths.tip) {
        FrontierEnd {
            sha: tip.trim().to_owned(),
            window: None,
        }
    } else {
        return Ok(None);
    };
    if end.sha.is_empty()
        || end.window.is_some_and(|bound| bound < max_commits)
        || !is_ancestor_of_head(request, &paths.clone, &end.sha)?
    {
        return Ok(None);
    }
    let new = trunk_count_at(request, &paths.clone, &format!("{}..HEAD", end.sha))?;
    Ok((new <= u64::from(max_commits)).then_some(end))
}

/// The files of the code feed of one repository.
struct FeedPaths {
    /// The clone.
    clone: PathBuf,
    /// The last full replay: the frontier that a resume starts from.
    frontier: PathBuf,
    /// The commit that the frontier ends at, when it is a full history.
    tip: PathBuf,
    /// The commit that the frontier ends at and the bound it was made with,
    /// when it is a window. A full feed reads only `tip`, so it never takes
    /// a window for a full history.
    window: PathBuf,
    /// The output of the replay in progress.
    next: PathBuf,
    /// The lines that a step sends.
    delta: PathBuf,
    /// The frontier of a rewritten history, kept for the first step only.
    old: PathBuf,
}

impl FeedPaths {
    fn new(dir: &Path, slug: &str) -> Self {
        Self {
            clone: dir.join(slug),
            frontier: dir.join(format!("{slug}.history.jsonl")),
            tip: dir.join(format!("{slug}.history.tip")),
            window: dir.join(format!("{slug}.history.window")),
            next: dir.join(format!("{slug}.history.next.jsonl")),
            delta: dir.join(format!("{slug}.delta.jsonl")),
            old: dir.join(format!("{slug}.history.old.jsonl")),
        }
    }
}

/// Whether `ancestor` is an ancestor of `HEAD` in `clone`.
fn is_ancestor_of_head(
    request: &CodeFeedRequest,
    clone: &Path,
    ancestor: &str,
) -> Result<bool, String> {
    let status = git(request)
        .arg("-C")
        .arg(clone)
        .args(["merge-base", "--is-ancestor", ancestor, "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| format!("git merge-base: {error}"))?;
    match status.code() {
        Some(0) => Ok(true),
        // 1: not an ancestor. 128: an unknown commit, such as one that a
        // force push dropped.
        Some(1 | 128) => Ok(false),
        _ => Err(format!("git merge-base exited with {status}")),
    }
}

/// The index of the first commit of `chain` from `from` on whose history
/// holds at least `goal` commits, or the last index when none does.
///
/// The counts grow along a first-parent chain, so a binary search finds it
/// with few calls of git.
fn next_target(
    request: &CodeFeedRequest,
    clone: &Path,
    chain: &[String],
    from: usize,
    goal: u64,
) -> Result<usize, String> {
    let (mut low, mut high) = (from, chain.len() - 1);
    while low < high {
        let middle = low + (high - low) / 2;
        if trunk_count_at(request, clone, &chain[middle])? >= goal {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(low)
}

/// Replays the history up to `head` in steps, from the tip of the last
/// frontier. Answers the records sent, and how far the replay got when it
/// stopped at its budget before `head`.
///
/// Each step replays the history at one commit of the first-parent chain,
/// about `step_commits` commits past the step before. A full replay at a
/// commit is a valid frontier, so each step resumes from the one before
/// it. Each step sends its new lines and keeps its frontier and tip at
/// once, so a later failure or a stop loses nothing.
fn replay_in_steps(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    slug: &str,
    paths: &FeedPaths,
    (head, total_commits): (&str, u64),
    started: Instant,
) -> Result<(usize, Option<HistoryProgress>), FeedFailure> {
    let clone = &paths.clone;
    // The lines that the store holds, as the last frontier wrote them.
    let mut previous = paths.frontier.clone();
    let mut tip = std::fs::read_to_string(&paths.tip)
        .ok()
        .map(|tip| tip.trim().to_owned())
        .filter(|tip| !tip.is_empty() && paths.frontier.is_file());
    if paths.frontier.is_file() && tip.is_none() {
        // A frontier from before the steps names no tip. It resumes to the
        // head in one replay, as it did then.
        let sent = resume_or_replay(config, request, slug, paths, &previous)?;
        write_tip(paths, head)?;
        return Ok((sent, None));
    }
    if let Some(known) = &tip
        && !is_ancestor_of_head(request, clone, known)?
    {
        // A rewritten history cannot resume. The steps start again from
        // the root, and the first one still sends only lines that the old
        // frontier lacks.
        let _ = std::fs::remove_file(&paths.old);
        std::fs::rename(&paths.frontier, &paths.old).map_err(|error| format!("rename: {error}"))?;
        let _ = std::fs::remove_file(&paths.tip);
        previous.clone_from(&paths.old);
        tip = None;
    }
    let range = tip
        .as_ref()
        .map_or_else(|| head.to_owned(), |tip| format!("{tip}..{head}"));
    let chain: Vec<String> = run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["rev-list", "--first-parent", "--reverse", &range]),
        "git rev-list",
    )?
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .map(str::to_owned)
    .collect();
    if chain.is_empty() {
        // The frontier ends at the head: the store is current.
        return Ok((0, None));
    }
    let step = u64::from(config.limits.step_commits.max(1));
    let mut covered = match &tip {
        Some(tip) => trunk_count_at(request, clone, tip)?,
        None => 0,
    };
    let mut sent = 0;
    let mut steps = 0_u32;
    let mut from = 0;
    loop {
        let index = next_target(request, clone, &chain, from, covered + step)?;
        let target = &chain[index];
        run(
            git(request)
                .arg("-C")
                .arg(clone)
                .args(["reset", "--quiet", "--hard", target]),
            "git reset",
        )?;
        sent += resume_or_replay(config, request, slug, paths, &previous)?;
        write_tip(paths, target)?;
        // The old frontier of a rewritten history served its one step.
        let _ = std::fs::remove_file(&paths.old);
        covered = trunk_count_at(request, clone, target)?;
        steps += 1;
        if index + 1 == chain.len() {
            return Ok((sent, None));
        }
        let out_of_time = started.elapsed() >= config.limits.timeout;
        let out_of_steps = config.limits.max_steps.is_some_and(|max| steps >= max);
        if out_of_time || out_of_steps {
            return Ok((
                sent,
                Some(HistoryProgress {
                    replayed_commits: covered,
                    total_commits,
                }),
            ));
        }
        previous.clone_from(&paths.frontier);
        from = index + 1;
    }
}

/// Keeps `commit` as the end of a frontier that is a window of
/// `max_commits`.
fn write_window(paths: &FeedPaths, commit: &str, max_commits: u32) -> Result<(), FeedFailure> {
    std::fs::write(&paths.window, format!("{commit} {max_commits}\n"))
        .map_err(|error| FeedFailure::from(format!("write window: {error}")))
}

/// Keeps `commit` as the tip of a frontier that is a full history.
fn write_tip(paths: &FeedPaths, commit: &str) -> Result<(), FeedFailure> {
    let _ = std::fs::remove_file(&paths.window);
    std::fs::write(&paths.tip, format!("{commit}\n"))
        .map_err(|error| FeedFailure::from(format!("write tip: {error}")))
}

/// Replays the history at the `HEAD` of the clone: a resume from the
/// frontier when it has one, else a full replay. Sends the lines that
/// `previous` lacks, and keeps the output as the frontier. Answers the
/// records sent.
///
/// A resume streams its frontier, and a first-parent full replay holds one
/// tree at a time, so neither grows with the history (issue #651). A
/// failed resume, a limit included, falls back to the full replay.
fn resume_or_replay(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    slug: &str,
    paths: &FeedPaths,
    previous: &Path,
) -> Result<usize, FeedFailure> {
    let clone = &paths.clone;
    let _ = std::fs::remove_file(&paths.next);
    // A rewritten history, a frontier of an older topo replay, or a limit
    // fails the resume. A full replay is always right.
    let resumed = paths.frontier.is_file()
        && scan_history(
            config,
            request,
            clone,
            &paths.next,
            Replay::Resume(&paths.frontier),
        )
        .is_ok();
    if !resumed {
        let _ = std::fs::remove_file(&paths.next);
        scan_history(config, request, clone, &paths.next, Replay::Full)?;
    }
    if resumed && !paths.next.is_file() {
        // A resume with no new commit writes nothing: the store is current.
        return Ok(0);
    }
    send_step(config, slug, paths, previous)
}

/// Sends the lines of the new output that `previous` lacks to the daemon,
/// then keeps the output as the frontier. Answers the records sent.
fn send_step(
    config: &FeedConfig,
    slug: &str,
    paths: &FeedPaths,
    previous: &Path,
) -> Result<usize, FeedFailure> {
    // One feed runs at a time, so the time in nanoseconds names the step.
    let run_id = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let (sent, digest) = write_new_lines(previous, &paths.next, &paths.delta)?;
    if sent > 0 {
        let bytes = std::fs::metadata(&paths.delta).map_or(0, |delta| delta.len());
        if let Some(failure) = too_large_for_host(bytes, available_bytes()) {
            let _ = std::fs::remove_file(&paths.delta);
            return Err(failure);
        }
        // A key names this step, not only its delta. A history that goes
        // back and returns makes the same delta again, and a key the
        // daemon has seen answers from its cache without a write.
        let key = format!("code-feed:{slug}:{run_id}:{digest}");
        config.records.forget();
        run_bounded(
            Command::new(&config.eg)
                .arg("ingest")
                .arg(&paths.delta)
                .args(["--adapter", "daemon", "--no-index"])
                .arg("--data-dir")
                .arg(&config.data_dir)
                .args(["--agent-id", FEED_AGENT, "--session-id", "code-feed"])
                .arg("--idempotency-key")
                .arg(&key),
            "eg ingest",
            &config.limits,
        )?;
    }
    let _ = std::fs::remove_file(&paths.delta);
    std::fs::rename(&paths.next, &paths.frontier).map_err(|error| format!("rename: {error}"))?;
    Ok(sent)
}

/// One GitHub feed run. Answers an empty head and the records sent.
fn run_github_feed(
    config: &FeedConfig,
    request: &GithubFeedRequest,
    slug: &str,
) -> Result<(String, usize), String> {
    let dir = config.feeds_dir.join("github");
    std::fs::create_dir_all(&dir).map_err(|error| format!("feeds dir: {error}"))?;
    let run_id = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let out = dir.join(format!("{slug}.jsonl"));
    let state = dir.join(format!("{slug}.state.json"));
    // The import moves its checkpoint forward in its state file. A copy
    // takes that step, and the copy becomes the state only after the
    // daemon took the records. So a failed send imports the same records
    // again on the next run.
    let staged = dir.join(format!("{slug}.state.next.json"));
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&staged);
    if state.exists() {
        std::fs::copy(&state, &staged).map_err(|error| format!("state copy: {error}"))?;
    }
    let result = config.engine.as_ref().map_or_else(
        || import_and_send(config, request, (&out, &staged), slug, run_id),
        |engine| import_to_engine(engine, request, &staged),
    );
    let _ = std::fs::remove_file(&out);
    match result {
        Ok(sent) => {
            if staged.exists() {
                std::fs::rename(&staged, &state).map_err(|error| format!("state: {error}"))?;
            }
            Ok((String::new(), sent))
        }
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            Err(error)
        }
    }
}

/// Imports one repository into the store of this process, with the state file
/// `state`. Answers how many versions are new.
fn import_to_engine(
    engine: &Engine,
    request: &GithubFeedRequest,
    state: &Path,
) -> Result<usize, String> {
    let before = State::load_or_fresh(state, &request.repo, &request.api_base);
    let options = ImportOptions {
        source_repo: &request.repo,
        api_base: request.api_base.clone(),
        // The token stays in this process. The environment of a process can
        // be read by others of the same user.
        token: Some(&request.token),
        token_file: None,
        code_graph: None,
        transaction_time: None,
        no_backoff: false,
    };
    let (done, after) = engine
        .github(&options, before)
        .map_err(|error| error.to_string())?;
    after
        .save(state)
        .map_err(|error| format!("state: {error}"))?;
    Ok(versions(&done.receipt))
}

/// Imports one repository into `out` with the state file `state`, and
/// sends its records to the daemon. Answers the records sent.
fn import_and_send(
    config: &FeedConfig,
    request: &GithubFeedRequest,
    (out, state): (&Path, &Path),
    slug: &str,
    run_id: i64,
) -> Result<usize, String> {
    run(
        Command::new(&config.eg)
            .args(["import", "github"])
            .arg(&request.repo)
            .arg("--out")
            .arg(out)
            .arg("--state-file")
            .arg(state)
            .arg("--api-base")
            .arg(&request.api_base)
            // Only the token of the request. A token of the host never
            // goes to the API base that a caller names.
            .env_remove("GITHUB_TOKEN")
            .env("GH_TOKEN", &request.token),
        "eg import github",
    )?;
    let body = std::fs::read_to_string(out).unwrap_or_default();
    let lines = body.lines().filter(|line| !line.trim().is_empty()).count();
    if lines == 0 {
        return Ok(0);
    }
    let key = format!(
        "github-feed:{slug}:{run_id}:{}",
        blake3::hash(body.as_bytes()).to_hex()
    );
    crate::serve_data::send_jsonl(&config.data_dir, &body, "github-feed", &key)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_feed_run_holds_the_sprite_until_it_ends() {
        use crate::sprite_task::{
            Pace,
            tests::{fake_api, settle},
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("api.sock");
        let seen = fake_api(&socket, 0);
        let pace = Pace {
            every: Duration::from_hours(1),
            retry: Duration::from_millis(20),
        };
        let keeper = Keeper::start_at(&socket, "eg-serve", pace);
        let config = FeedConfig {
            data_dir: dir.path().join("store"),
            feeds_dir: dir.path().join("feeds"),
            allow_local_remotes: true,
            eg: PathBuf::from("eg"),
            limits: FeedLimits::default(),
            records: Arc::new(RecordsCache::new()),
            engine: None,
        };
        let feeds = Arc::new(Feeds::with_keeper(config, keeper.clone()));
        let (finish, wait) = std::sync::mpsc::channel::<()>();
        let started = feeds.spawn("acme/widget".to_owned(), move |_| {
            let _ = wait.recv();
            Ok(FeedOutcome {
                head: String::new(),
                sent: 0,
                window: None,
                progress: None,
            })
        });
        assert_eq!(started, Started::Running);
        assert_eq!(
            settle(&seen, 1),
            vec!["PUT /v1/tasks/eg-serve HTTP/1.1 {\"expire\":300}"],
            "a run holds the Sprite after its start request answers"
        );
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(seen.lock().expect("log").len(), 1, "the run still holds");
        finish.send(()).expect("finish the run");
        assert_eq!(
            settle(&seen, 2).last().map(String::as_str),
            Some("DELETE /v1/tasks/eg-serve HTTP/1.1"),
            "the end of the run lets the Sprite pause"
        );
        keeper.stop();
    }

    #[test]
    fn repo_names_are_owner_slash_name() {
        assert_eq!(repo_slug("acme/widget").as_deref(), Ok("acme+widget"));
        assert_eq!(repo_slug("a-b/c_d.e").as_deref(), Ok("a-b+c_d.e"));
        // Two names that a doubled underscore would join to one slug.
        assert_ne!(
            repo_slug("acme/team__widget"),
            repo_slug("acme__team/widget")
        );
        for bad in [
            "", "acme", "acme/", "/widget", "a/b/c", "../x", "a/..", "a b/c", "a/c;rm",
        ] {
            assert_eq!(repo_slug(bad), Err(FeedRequestError::BadRepo), "{bad}");
        }
    }

    #[test]
    fn remotes_are_https_unless_local_is_allowed() {
        assert!(check_remote("https://zerg.example/git/acme/widget.git", false).is_ok());
        assert!(check_remote("file:///tmp/x", false).is_err());
        assert!(check_remote("file:///tmp/x", true).is_ok());
        assert!(check_remote("http://x/y", true).is_err());
        assert!(check_remote("https://user:pw@x/y", false).is_err());
        assert!(check_remote("ssh://x/y", true).is_err());
        assert!(check_remote("https://x/y\nz", false).is_err());
    }

    #[test]
    fn api_bases_are_https_unless_local_is_allowed() {
        assert!(check_api_base("https://zerg.example/sm/github", false).is_ok());
        assert!(check_api_base("http://127.0.0.1:9/x", false).is_err());
        assert!(check_api_base("http://127.0.0.1:9/x", true).is_ok());
        assert!(check_api_base("http://example.com/x", true).is_err());
        assert!(check_api_base("https://u:p@x/y", false).is_err());
        assert!(check_api_base("", false).is_err());
    }

    #[test]
    fn only_new_lines_are_sent() {
        assert_eq!(new_lines("a\nb\n", "a\nb\nc\n"), vec!["c"]);
        assert_eq!(new_lines("", "a\nb\n"), vec!["a", "b"]);
        assert!(new_lines("a\nb\n", "a\nb\n").is_empty());
        assert_eq!(new_lines("a\nb\n", "b\nd\n"), vec!["d"]);
    }

    #[test]
    fn the_file_delta_matches_new_lines_and_streams_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let previous = dir.path().join("previous.jsonl");
        let next = dir.path().join("next.jsonl");
        let delta = dir.path().join("delta.jsonl");
        std::fs::write(&previous, "a\nb\n").expect("write");
        std::fs::write(&next, "a\nb\nc\n\nd\n").expect("write");
        let (count, digest) = write_new_lines(&previous, &next, &delta).expect("delta");
        assert_eq!(count, 2);
        assert_eq!(std::fs::read_to_string(&delta).expect("read"), "c\nd\n");
        assert_eq!(digest, blake3::hash(b"c\nd\n").to_hex().to_string());
        // A missing previous holds nothing.
        let (count, _) = write_new_lines(&dir.path().join("none"), &next, &delta).expect("delta");
        assert_eq!(count, 4);
        assert_eq!(
            std::fs::read_to_string(&delta).expect("read"),
            new_lines("", "a\nb\nc\n\nd\n").join("\n") + "\n"
        );
    }

    #[test]
    fn a_new_replay_time_alone_sends_nothing() {
        let old = r#"{"id":"x","producer":{"producer_kind":"history_replay","producer_started_at":"2026-01-01T00:00:00Z"}}"#;
        let new = r#"{"id":"x","producer":{"producer_kind":"history_replay","producer_started_at":"2026-02-01T00:00:00Z"}}"#;
        assert!(new_lines(old, new).is_empty());
        // A real change still goes, with the time it has now.
        let changed = r#"{"id":"x","summary":"new","producer":{"producer_kind":"history_replay","producer_started_at":"2026-02-01T00:00:00Z"}}"#;
        assert_eq!(new_lines(old, changed), vec![changed]);
    }

    #[test]
    fn a_request_narrows_the_window_and_never_widens_it() {
        // No server window and no request: the full history, as `eg init`.
        assert_eq!(effective_max_commits(None, None), Ok(None));
        assert_eq!(effective_max_commits(Some(5), None), Ok(Some(5)));
        assert_eq!(
            effective_max_commits(Some(0), None),
            Err(FeedRequestError::BadMaxCommits(u32::MAX))
        );
        assert_eq!(effective_max_commits(None, Some(200)), Ok(Some(200)));
        assert_eq!(effective_max_commits(Some(1), Some(200)), Ok(Some(1)));
        assert_eq!(effective_max_commits(Some(200), Some(200)), Ok(Some(200)));
        assert_eq!(
            effective_max_commits(Some(0), Some(200)),
            Err(FeedRequestError::BadMaxCommits(200))
        );
        assert_eq!(
            effective_max_commits(Some(201), Some(200)),
            Err(FeedRequestError::BadMaxCommits(200))
        );
        assert_eq!(
            FeedRequestError::BadMaxCommits(200).code(),
            "invalid_max_commits"
        );
    }

    #[test]
    fn a_git_step_is_tried_again_and_answers_its_last_error() {
        let mut calls = 0;
        let answer = retried(3, Duration::ZERO, || {
            calls += 1;
            if calls < 3 {
                Err(format!("reset {calls}"))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(answer, Ok(3));
        let mut calls = 0;
        let answer: Result<(), String> = retried(3, Duration::ZERO, || {
            calls += 1;
            Err(format!("reset {calls}"))
        });
        assert_eq!(answer, Err("reset 3".to_owned()));
        assert_eq!(calls, 3);
        let mut calls = 0;
        let _ = retried(0, Duration::ZERO, || -> Result<(), String> {
            calls += 1;
            Err(String::new())
        });
        assert_eq!(calls, 1, "a zero count still tries once");
    }

    #[test]
    fn the_default_limits_bound_a_run() {
        let limits = FeedLimits::default();
        assert_eq!(limits.max_commits, None, "full history by default");
        assert_eq!(limits.max_rss_bytes, 4096 * 1024 * 1024);
        assert_eq!(limits.timeout, Duration::from_mins(30));
        assert_eq!(limits.step_commits, 100);
        assert_eq!(limits.max_steps, None);
    }

    /// A feed fails before the memory of the host runs out, and only a child
    /// that holds more than what is left is stopped for it.
    #[test]
    fn a_large_child_on_a_starved_host_is_over_the_limit() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(starved_host(900 * MIB, Some(300 * MIB)), Some(300 * MIB));
        assert_eq!(starved_host(200 * MIB, Some(300 * MIB)), None);
        assert_eq!(starved_host(3000 * MIB, Some(600 * MIB)), None);
        assert_eq!(starved_host(3000 * MIB, None), None);
    }

    #[test]
    fn a_step_that_the_host_cannot_hold_is_refused() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(too_large_for_host(500 * MIB, Some(3000 * MIB)), None);
        assert_eq!(too_large_for_host(0, Some(0)), None);
        // A platform that does not tell keeps the time limit only.
        assert_eq!(too_large_for_host(500 * MIB, None), None);
        let refused = too_large_for_host(500 * MIB, Some(2999 * MIB)).expect("refused");
        assert!(refused.is_limit());
        assert!(refused.message.contains("max_commits"), "{refused:?}");
        assert!(refused.message.contains("3000 MiB"), "{refused:?}");
    }

    #[test]
    fn vm_rss_parses_kilobytes_only() {
        let status = "Name:\teg\nVmPeak:\t  999 kB\nVmRSS:\t    2048 kB\nThreads:\t3\n";
        assert_eq!(parse_kib_line(status, "VmRSS:"), Some(2048 * 1024));
        assert_eq!(parse_kib_line("Name:\teg\n", "VmRSS:"), None);
        assert_eq!(parse_kib_line("VmRSS:\t12 MB\n", "VmRSS:"), None);
        assert_eq!(parse_kib_line("VmRSS:\tlots kB\n", "VmRSS:"), None);
    }

    #[test]
    fn only_limit_failures_skip_the_full_replay() {
        for (code, limit) in [
            (FEED_MEMORY_EXCEEDED, true),
            (FEED_TIMED_OUT, true),
            (FEED_FAILED, false),
        ] {
            let failure = FeedFailure {
                code,
                message: String::new(),
            };
            assert_eq!(failure.is_limit(), limit, "{code}");
        }
        assert_eq!(FeedFailure::from("x".to_owned()).code, FEED_FAILED);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_past_the_time_limit_is_killed() {
        let limits = FeedLimits {
            timeout: Duration::from_millis(300),
            ..FeedLimits::default()
        };
        let started = Instant::now();
        let failure =
            run_bounded(Command::new("sleep").arg("30"), "sleep", &limits).expect_err("killed");
        assert_eq!(failure.code, FEED_TIMED_OUT, "{}", failure.message);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_over_the_memory_cap_is_killed() {
        let limits = FeedLimits {
            max_rss_bytes: 1,
            ..FeedLimits::default()
        };
        let started = Instant::now();
        let failure =
            run_bounded(Command::new("sleep").arg("30"), "sleep", &limits).expect_err("killed");
        assert_eq!(failure.code, FEED_MEMORY_EXCEEDED, "{}", failure.message);
        assert!(
            failure.message.contains("over the 0 MiB cap"),
            "{}",
            failure.message
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn a_child_within_its_limits_answers_its_output() {
        let out = run_bounded(
            Command::new("sh").args(["-c", "echo hello; echo noise >&2"]),
            "sh",
            &FeedLimits::default(),
        )
        .expect("runs");
        assert_eq!(out, "hello\n");
        let failure = run_bounded(
            Command::new("sh").args(["-c", "echo why >&2; exit 3"]),
            "sh",
            &FeedLimits::default(),
        )
        .expect_err("fails");
        assert_eq!(failure.code, FEED_FAILED);
        assert!(failure.message.contains("why"), "{}", failure.message);
    }

    #[test]
    fn errors_are_bounded_and_one_line() {
        let long = "x\n".repeat(1_000);
        let text = bounded(&long);
        assert!(text.chars().count() <= ERROR_MAX_CHARS);
        assert!(!text.contains('\n'));
    }
}
