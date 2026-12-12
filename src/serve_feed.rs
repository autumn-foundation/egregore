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
//! A run is bounded (issue #533). A repository whose history holds more
//! commits than the window replays only its newest commits, and every `eg`
//! child of a run is watched: one that outgrows the memory cap or runs past
//! the time limit is killed, and the run fails with a stable code in
//! `/feed/status` instead of taking the host down with it.
//!
//! The git credential rides in the request and reaches git through its
//! environment only (`GIT_CONFIG_*`), so it is never on a command line, in a
//! file, or in the status answer.
//!
//! Embeddings are not part of this slice: a daemon ingest writes no vectors,
//! so `search_code` reports `semantic_index_absent` on a fed store.

use std::{
    collections::{BTreeMap, BTreeSet},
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
    /// The time after which an `eg` child is killed.
    pub timeout: Duration,
}

impl Default for FeedLimits {
    fn default() -> Self {
        Self {
            max_commits: None,
            max_rss_bytes: DEFAULT_FEED_MAX_RSS_MIB * 1024 * 1024,
            timeout: Duration::from_secs(DEFAULT_FEED_TIMEOUT_SECS),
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
    let seen: BTreeSet<String> = previous.lines().map(comparable).collect();
    next.lines()
        .filter(|line| !line.is_empty() && !seen.contains(&comparable(line)))
        .collect()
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
    /// The commits the default branch holds.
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
                })
                .map_err(FeedFailure::from)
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

/// A git command with the credential in its environment only.
fn git(request: &CodeFeedRequest) -> Command {
    let mut command = crate::git_command::git();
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
fn run_bounded(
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

/// The resident memory of process `pid` in bytes, where the platform tells.
#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    parse_vm_rss(&status)
}

/// The resident memory of process `pid` in bytes, where the platform tells.
/// Elsewhere only the time limit applies.
#[cfg(not(target_os = "linux"))]
const fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

/// The `VmRSS` line of a `/proc/<pid>/status` text, in bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_vm_rss(status: &str) -> Option<u64> {
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let mut fields = line["VmRSS:".len()..].split_whitespace();
    let value: u64 = fields.next()?.parse().ok()?;
    match fields.next() {
        Some("kB") => value.checked_mul(1024),
        _ => None,
    }
}

/// The commits reachable from `HEAD` in `clone`.
fn commit_count(request: &CodeFeedRequest, clone: &Path) -> Result<u64, String> {
    let count = run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["rev-list", "--count", "HEAD"]),
        "git rev-list",
    )?;
    count
        .trim()
        .parse()
        .map_err(|error| format!("git rev-list: {error}"))
}

/// Brings the clone of `slug` to the newest commit of the default branch,
/// and answers that commit.
fn sync_clone(request: &CodeFeedRequest, clone: &Path) -> Result<String, String> {
    if clone.join(".git").is_dir() {
        // The caller names the remote on each run. A repository that moved
        // must fetch from its new home, and its credential must never go to
        // the old one, so the clone follows the request first.
        run(
            git(request)
                .arg("-C")
                .arg(clone)
                .args(["remote", "set-url", "origin"])
                .arg(&request.remote),
            "git remote set-url",
        )?;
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
        )?;
        run(
            git(request)
                .arg("-C")
                .arg(clone)
                .args(["reset", "--quiet", "--hard", "FETCH_HEAD"]),
            "git reset",
        )?;
    } else {
        run(
            git(request)
                .args(["clone", "--quiet", "--no-tags", "--single-branch"])
                .arg(&request.remote)
                .arg(clone),
            "git clone",
        )?;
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

/// Where a replay starts.
#[derive(Debug, Clone, Copy)]
enum Replay<'a> {
    /// The whole history.
    Full,
    /// The commits after the tip of a full-history frontier.
    Resume(&'a Path),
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
        .arg("--no-index");
    match replay {
        Replay::Full => {}
        Replay::Resume(frontier) => {
            command.arg("--resume-from").arg(frontier);
        }
        Replay::Newest(max_commits) => {
            command.arg("--max-commits").arg(max_commits.to_string());
        }
    }
    run_bounded(&mut command, "eg scan-history", &config.limits).map(|_| ())
}

/// One code feed run. Answers the head commit, the records sent and the
/// window it replayed.
fn run_code_feed(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    slug: &str,
    max_commits: Option<u32>,
) -> Result<FeedOutcome, FeedFailure> {
    let dir = &config.feeds_dir;
    // One feed runs at a time, so the start time in nanoseconds names it.
    let run_id = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    std::fs::create_dir_all(dir).map_err(|error| format!("feeds dir: {error}"))?;
    let clone = dir.join(slug);
    let frontier = dir.join(format!("{slug}.history.jsonl"));
    let next = dir.join(format!("{slug}.history.next.jsonl"));
    let delta = dir.join(format!("{slug}.delta.jsonl"));

    let head = sync_clone(request, &clone)?;
    let total_commits = commit_count(request, &clone)?;
    // A stale output from a run that died must never pass for a new one.
    let _ = std::fs::remove_file(&next);
    let window = max_commits
        .filter(|&max_commits| total_commits > u64::from(max_commits))
        .map(|max_commits| HistoryWindowStatus {
            max_commits,
            total_commits,
        });
    let mut resumed = false;
    if let Some(bounded) = window {
        // A history longer than the window replays its newest commits only
        // (issue #533). A windowed output is no frontier, so it never
        // resumes; the set difference below still sends only new lines.
        scan_history(
            config,
            request,
            &clone,
            &next,
            Replay::Newest(bounded.max_commits),
        )?;
    } else {
        if frontier.is_file() {
            match scan_history(config, request, &clone, &next, Replay::Resume(&frontier)) {
                Ok(()) => resumed = true,
                // A resume that hit a limit must not try the full replay,
                // which costs more.
                Err(failure) if failure.is_limit() => return Err(failure),
                Err(_) => {}
            }
        }
        if !resumed {
            // A rewritten history cannot resume. A full replay is always
            // right, and the history fits the window.
            scan_history(config, request, &clone, &next, Replay::Full)?;
        }
    }
    if resumed && !next.is_file() {
        // A resume with no new commit writes nothing: the store is current.
        return Ok(FeedOutcome {
            head,
            sent: 0,
            window,
        });
    }
    let previous = std::fs::read_to_string(&frontier).unwrap_or_default();
    let fresh = std::fs::read_to_string(&next).map_err(|error| format!("read: {error}"))?;
    let lines = new_lines(&previous, &fresh);
    if !lines.is_empty() {
        let mut body = lines.join("\n");
        body.push('\n');
        std::fs::write(&delta, &body).map_err(|error| format!("write: {error}"))?;
        // A key names this run, not only its delta. A history that goes
        // back and returns makes the same delta again, and a key the
        // daemon has seen answers from its cache without a write.
        let key = format!(
            "code-feed:{slug}:{run_id}:{}",
            blake3::hash(body.as_bytes()).to_hex()
        );
        run_bounded(
            Command::new(&config.eg)
                .arg("ingest")
                .arg(&delta)
                .args(["--adapter", "daemon", "--no-index"])
                .arg("--data-dir")
                .arg(&config.data_dir)
                .args(["--agent-id", FEED_AGENT, "--session-id", "code-feed"])
                .arg("--idempotency-key")
                .arg(&key),
            "eg ingest",
            &config.limits,
        )?;
        let _ = std::fs::remove_file(&delta);
    }
    std::fs::rename(&next, &frontier).map_err(|error| format!("rename: {error}"))?;
    Ok(FeedOutcome {
        head,
        sent: lines.len(),
        window,
    })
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
    let result = import_and_send(config, request, (&out, &staged), slug, run_id);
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
        };
        let feeds = Arc::new(Feeds::with_keeper(config, keeper.clone()));
        let (finish, wait) = std::sync::mpsc::channel::<()>();
        let started = feeds.spawn("acme/widget".to_owned(), move |_| {
            let _ = wait.recv();
            Ok(FeedOutcome {
                head: String::new(),
                sent: 0,
                window: None,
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
    fn the_default_limits_bound_a_run() {
        let limits = FeedLimits::default();
        assert_eq!(limits.max_commits, None, "full history by default");
        assert_eq!(limits.max_rss_bytes, 4096 * 1024 * 1024);
        assert_eq!(limits.timeout, Duration::from_mins(30));
    }

    #[test]
    fn vm_rss_parses_kilobytes_only() {
        let status = "Name:\teg\nVmPeak:\t  999 kB\nVmRSS:\t    2048 kB\nThreads:\t3\n";
        assert_eq!(parse_vm_rss(status), Some(2048 * 1024));
        assert_eq!(parse_vm_rss("Name:\teg\n"), None);
        assert_eq!(parse_vm_rss("VmRSS:\t12 MB\n"), None);
        assert_eq!(parse_vm_rss("VmRSS:\tlots kB\n"), None);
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
