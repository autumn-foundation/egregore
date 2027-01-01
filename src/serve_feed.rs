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
//! A run clones the repository once, then fetches it, and writes each new
//! commit to the store of this process ([`feed_engine`]). Git is its only
//! child.
//!
//! A slow link makes progress across runs. The first clone takes the newest
//! `step_commits` commits, then deepens by the same count until the history is
//! whole. A failed step is tried again, and a shallow clone that a run leaves
//! behind deepens on in the next run. A run that stops at its time budget loses
//! nothing: the next one goes on after the last commit, and the status names
//! how far it got.
//!
//! A run is bounded (issue #533). A repository whose history holds more
//! commits than the window reads only its newest commits. A run that takes
//! more memory than its limit, or more than the host has, stops after a commit
//! and fails with a stable code in `/feed/status`.
//!
//! The git credential rides in the request and reaches git through its
//! environment only (`GIT_CONFIG_*`), so it is never on a command line, in a
//! file, or in the status answer.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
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
use crate::sprite_task::{self, Keeper};

/// The path that starts a code feed run.
pub const FEED_CODE_PATH: &str = "/feed/code";

/// The path that starts a GitHub feed run.
pub const FEED_GITHUB_PATH: &str = "/feed/github";

/// The path that reports feed runs.
pub const FEED_STATUS_PATH: &str = "/feed/status";

/// The longest error text a status answer carries.
const ERROR_MAX_CHARS: usize = 400;

/// The resident memory `eg serve` may reach in a feed, in MiB, when the
/// operator names no cap (issue #533).
pub const DEFAULT_FEED_MAX_RSS_MIB: u64 = 4096;

/// How long a feed may read commits, in seconds, when the operator
/// names no limit (issue #533).
pub const DEFAULT_FEED_TIMEOUT_SECS: u64 = 1800;

/// The commits one clone step fetches, when the operator names no size.
pub const DEFAULT_FEED_STEP_COMMITS: u32 = 100;

/// The tries of one clone or fetch step. A long transfer through a proxy
/// can drop mid-way, and a second try of a small step usually passes.
const GIT_TRIES: u32 = 3;

/// The pause before the next try of a failed git step.
const GIT_RETRY_PAUSE: Duration = Duration::from_secs(2);

/// The memory a feed leaves to the rest of the host, in bytes. `eg serve` and
/// a feed share one Sprite. Past its memory the whole container dies, so a feed must fail first.
const HOST_MEMORY_RESERVE_BYTES: u64 = 512 * 1024 * 1024;

/// How often a run that is over its limit looks again.
const RELEASE_POLL: Duration = Duration::from_millis(250);
/// The allocator gives freed memory back over about 10 s (ADR 0022). A run
/// waits this long for it, and less when nothing comes back.
const RELEASE_MOST: Duration = Duration::from_secs(15);
const RELEASE_QUIET: Duration = Duration::from_secs(3);

/// What one feed run may spend (issue #533).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedLimits {
    /// The most commits a code feed replays. `None` (the default, as for
    /// `eg init`) replays the full history. A request may ask for fewer,
    /// never more.
    pub max_commits: Option<u32>,
    /// The resident memory of `eg serve`, in bytes, at which a run stops.
    pub max_rss_bytes: u64,
    /// The time after which a run reads no further commit.
    pub timeout: Duration,
    /// The commits one clone step fetches.
    pub step_commits: u32,
    /// The most commits one run reads, in units of `step_commits`. `None`: no
    /// count, only the time budget. For tests.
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
/// repository.
#[derive(Debug, Clone, Deserialize)]
pub struct GithubFeedRequest {
    /// `owner/name` on GitHub.
    pub repo: String,
    /// The REST API base. zerg names its own proxy, so the GitHub token of
    /// the owner stays in zerg.
    pub api_base: String,
    /// The token for the API base. It is never stored or echoed.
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
    /// `feed_memory_exceeded` or `feed_failed`.
    pub code: &'static str,
    /// What happened. Bounded before it reaches a status answer.
    pub message: String,
}

impl From<String> for FeedFailure {
    fn from(message: String) -> Self {
        Self {
            code: FEED_FAILED,
            message,
        }
    }
}

/// A run stopped because it would take more memory than there is for it.
pub const FEED_MEMORY_EXCEEDED: &str = "feed_memory_exceeded";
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
    /// The new versions that the run wrote.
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
    /// The clones live here, never in the store.
    pub feeds_dir: PathBuf,
    /// Allow `file://` remotes. For tests only.
    pub allow_local_remotes: bool,
    /// What one code feed run may spend.
    pub limits: FeedLimits,
    /// The store of this process, which the feeds write to.
    pub engine: Arc<Engine>,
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

/// The commits of the first-parent chain of `clone`: the commits that a feed
/// reads (issue #651).
fn trunk_count(request: &CodeFeedRequest, clone: &Path) -> Result<u64, String> {
    let count = run(
        git(request)
            .arg("-C")
            .arg(clone)
            .args(["rev-list", "--first-parent", "--count", "HEAD"]),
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
    let clone = dir.join(slug);
    let head = sync_clone(request, &clone, config.limits.step_commits)?;
    let total_commits = trunk_count(request, &clone)?;
    let window = max_commits
        .filter(|&max_commits| total_commits > u64::from(max_commits))
        .map(|max_commits| HistoryWindowStatus {
            max_commits,
            total_commits,
        });
    let history = History {
        head,
        total_commits,
        window,
        started,
    };
    feed_engine(config, request, &clone, history)
}

/// The history that a run gives to the store.
struct History {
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
    config: &FeedConfig,
    request: &CodeFeedRequest,
    clone: &Path,
    history: History,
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
    let replayed = config
        .engine
        .code(clone, &request.repo, newest, |_| {
            written += 1;
            starved = too_much_memory(limits);
            starved.is_none()
                && history.started.elapsed() < limits.timeout
                && most_commits.is_none_or(|most| written < most)
        })
        .map_err(|error| FeedFailure::from(error.to_string()))?;
    let new = versions(&replayed.receipt);
    // The replay asks before each further commit, so not after the last one. A
    // run that wrote nothing has no commit to blame, and does not fail.
    if starved.is_none() && new > 0 {
        starved = too_much_memory(limits);
    }
    if let Some(failure) = starved {
        return Err(failure);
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

/// The failure of a run that has too little memory to go on. Freed memory that
/// the allocator still has is no reason to stop, so this waits for it to go.
fn too_much_memory(limits: &FeedLimits) -> Option<FeedFailure> {
    let polls = |time: Duration| time.as_millis() / RELEASE_POLL.as_millis();
    after_release(
        || engine_memory(limits),
        || std::thread::sleep(RELEASE_POLL),
        polls(RELEASE_QUIET),
        polls(RELEASE_MOST),
    )
}

/// Asks `look` again while the memory in use falls. `look` answers the bytes
/// in use and the failure, or `None` when there is enough memory. Gives up
/// after `quiet` looks that find no less memory in use, or after `most` looks.
fn after_release<F>(
    mut look: impl FnMut() -> Option<(u64, F)>,
    mut pause: impl FnMut(),
    quiet: u128,
    most: u128,
) -> Option<F> {
    let (mut least, mut failure) = look()?;
    let mut same = 0;
    for _ in 0..most {
        if same >= quiet {
            break;
        }
        pause();
        let used;
        (used, failure) = look()?;
        if used < least {
            least = used;
            same = 0;
        } else {
            same += 1;
        }
    }
    Some(failure)
}

/// The bytes that this process holds, and the failure, when that is too much.
fn engine_memory(limits: &FeedLimits) -> Option<(u64, FeedFailure)> {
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
    let failure = FeedFailure {
        code: FEED_MEMORY_EXCEEDED,
        message: format!("{message}; the next run goes on after the last commit"),
    };
    Some((used, failure))
}

/// One GitHub feed run. Answers an empty head and the records sent.
fn run_github_feed(
    config: &FeedConfig,
    request: &GithubFeedRequest,
    slug: &str,
) -> Result<(String, usize), String> {
    let dir = config.feeds_dir.join("github");
    std::fs::create_dir_all(&dir).map_err(|error| format!("feeds dir: {error}"))?;
    let state = dir.join(format!("{slug}.state.json"));
    // The import moves its checkpoint forward in its state file. A copy
    // takes that step, and the copy becomes the state only after the
    // store took the records. So a failed send imports the same records
    // again on the next run.
    let staged = dir.join(format!("{slug}.state.next.json"));
    let _ = std::fs::remove_file(&staged);
    if state.exists() {
        std::fs::copy(&state, &staged).map_err(|error| format!("state copy: {error}"))?;
    }
    let result = import_to_engine(&config.engine, request, &staged);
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
            feeds_dir: dir.path().join("feeds"),
            allow_local_remotes: true,
            limits: FeedLimits::default(),
            engine: Engine::open(&dir.path().join("store"), None).expect("a new store"),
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

    /// What a run sees when it looks at the memory again and again, with a
    /// limit of 100. The answer is the last look, and how many there were.
    fn looks(used: &[u64]) -> (Option<u64>, usize) {
        let mut seen = 0;
        let look = || {
            let used = used[seen.min(used.len() - 1)];
            seen += 1;
            (used > 100).then_some((used, used))
        };
        let failure = after_release(look, || {}, 3, 10);
        (failure, seen)
    }

    /// A run that ended has dropped the code that it read. The allocator still
    /// has that memory for some seconds, and the run must not fail for it.
    #[test]
    fn freed_memory_is_no_reason_to_fail() {
        assert_eq!(looks(&[90]), (None, 1), "no wait below the limit");
        assert_eq!(looks(&[150, 150, 140, 120, 99]), (None, 5));
        assert_eq!(looks(&[150]), (Some(150), 4), "nothing comes back");
        assert_eq!(looks(&[150, 140, 145]), (Some(145), 5));
        let slow: Vec<u64> = (0..50).map(|n| 1_000 - n).collect();
        assert_eq!(looks(&slow), (Some(990), 11), "it waits only so long");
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
    fn errors_are_bounded_and_one_line() {
        let long = "x\n".repeat(1_000);
        let text = bounded(&long);
        assert!(text.chars().count() <= ERROR_MAX_CHARS);
        assert!(!text.contains('\n'));
    }
}
