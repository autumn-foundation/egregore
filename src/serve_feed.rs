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
//! The git credential rides in the request and reaches git through its
//! environment only (`GIT_CONFIG_*`), so it is never on a command line, in a
//! file, or in the status answer.
//!
//! Embeddings are not part of this slice: a daemon ingest writes no vectors,
//! so `search_code` reports `semantic_index_absent` on a fed store.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};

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
}

/// The feed runs of one `eg serve`.
#[derive(Debug)]
pub struct Feeds {
    config: FeedConfig,
    busy: AtomicBool,
    runs: Mutex<BTreeMap<String, FeedRun>>,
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
    /// Feeds with `config`.
    #[must_use]
    pub const fn new(config: FeedConfig) -> Self {
        Self {
            config,
            busy: AtomicBool::new(false),
            runs: Mutex::new(BTreeMap::new()),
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
            Ok(slug)
        });
        let slug = match checked {
            Ok(slug) => slug,
            Err(error) => return Started::Refused(error),
        };
        let key = request.repo.clone();
        self.spawn(key, move |config| run_code_feed(config, &request, &slug))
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
        self.spawn(key, move |config| run_github_feed(config, &request, &slug))
    }

    /// Runs `job` on its own thread when no other feed runs, and keeps its
    /// outcome under `key`.
    fn spawn<F>(self: &Arc<Self>, key: String, job: F) -> Started
    where
        F: FnOnce(&FeedConfig) -> Result<(String, usize), String> + Send + 'static,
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
                error: None,
            },
        );
        let feeds = Arc::clone(self);
        std::thread::spawn(move || {
            let run = match job(&feeds.config) {
                Ok((head, sent)) => FeedRun {
                    state: "done",
                    started_at,
                    finished_at: Some(now()),
                    head: Some(head).filter(|head| !head.is_empty()),
                    records_sent: Some(sent),
                    error: None,
                },
                Err(error) => FeedRun {
                    state: "failed",
                    started_at,
                    finished_at: Some(now()),
                    head: None,
                    records_sent: None,
                    error: Some(bounded(&error)),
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
    let mut command = Command::new("git");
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

fn scan_history(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    clone: &Path,
    out: &Path,
    resume: Option<&Path>,
) -> Result<(), String> {
    let mut command = Command::new(&config.eg);
    command
        .arg("scan-history")
        .arg(clone)
        .arg("--out")
        .arg(out)
        .arg("--repo-id-override")
        .arg(&request.repo)
        .arg("--no-index");
    if let Some(frontier) = resume {
        command.arg("--resume-from").arg(frontier);
    }
    run(&mut command, "eg scan-history").map(|_| ())
}

/// One code feed run. Answers the head commit and the records sent.
fn run_code_feed(
    config: &FeedConfig,
    request: &CodeFeedRequest,
    slug: &str,
) -> Result<(String, usize), String> {
    let dir = &config.feeds_dir;
    // One feed runs at a time, so the start time in nanoseconds names it.
    let run_id = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    std::fs::create_dir_all(dir).map_err(|error| format!("feeds dir: {error}"))?;
    let clone = dir.join(slug);
    let frontier = dir.join(format!("{slug}.history.jsonl"));
    let next = dir.join(format!("{slug}.history.next.jsonl"));
    let delta = dir.join(format!("{slug}.delta.jsonl"));

    let head = sync_clone(request, &clone)?;
    // A stale output from a run that died must never pass for a new one.
    let _ = std::fs::remove_file(&next);
    let resumed =
        frontier.is_file() && scan_history(config, request, &clone, &next, Some(&frontier)).is_ok();
    if !resumed {
        // A rewritten history cannot resume. A full replay is always right.
        scan_history(config, request, &clone, &next, None)?;
    }
    if resumed && !next.is_file() {
        // A resume with no new commit writes nothing: the store is current.
        return Ok((head, 0));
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
        run(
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
        )?;
        let _ = std::fs::remove_file(&delta);
    }
    std::fs::rename(&next, &frontier).map_err(|error| format!("rename: {error}"))?;
    Ok((head, lines.len()))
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
    fn errors_are_bounded_and_one_line() {
        let long = "x\n".repeat(1_000);
        let text = bounded(&long);
        assert!(text.chars().count() <= ERROR_MAX_CHARS);
        assert!(!text.contains('\n'));
    }
}
