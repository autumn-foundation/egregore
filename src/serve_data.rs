//! The data feeds of `eg serve` (ADR 0008).
//!
//! zerg sends data, never records. Each feed takes one batch in the body
//! of a `POST`, turns it into records with an Egregore reader, and sends
//! them to the daemon before it answers. A batch that breaks a rule of its
//! format writes nothing.
//!
//! | Path | Body | Reader |
//! |---|---|---|
//! | `/feed/runs` | `littleguy-run/1` JSONL | [`crate::feed_formats::import_littleguy_runs`] |
//! | `/feed/board` | `board-post/1` JSONL | [`crate::feed_formats::import_board_posts`] |
//! | `/feed/project` | One local project JSONL file | `eg import-local-tasks` |
//! | `/feed/logs?agent=<name>` | Log text of one agent | `eg scan-logs` |
//! | `/feed/spans[?repo=<owner/name>]` | `span-rollup/1` JSONL | [`crate::feed_formats::import_span_rollups`] |
//!
//! A span batch names the pick of its service with `repo`, so its spans
//! share the repository of the code feed. A batch with no `repo` is a
//! service whose code is not in the index.
//!
//! The logs of an agent go under the repository `littleguy/<agent>`, so
//! `forget-repo` can drop them as one unit. Each batch is its own log
//! source, named by the hash of its text, so two batches of one hour sum.
//!
//! One batch runs at a time. A second batch while one runs answers 409
//! `feed_busy`, and the caller sends it again later.
//!
//! A busy daemon is no failure (issue #639). When the daemon does not admit
//! a request, the feed answers its code (`429 queue_full` or
//! `503 shutdown_in_progress`) and its `retry_after_ms`. When the daemon
//! does not answer in time, the feed answers `504 daemon_timeout`. Only
//! another failure answers `502 feed_failed`.

use std::{collections::BTreeMap, path::Path, process::Command, sync::Mutex};

use crate::daemon::{DaemonBusy, DaemonClient, DaemonWritePending, FeedDomain};
use crate::ir::GraphRecord;

use crate::feed_formats::{self, FeedLineError};

mod requests;

use crate::serve_feed::FeedConfig;
pub use requests::{REQUEST_MAX_BYTES, REQUEST_MAX_RECORDS, SizedRecord, plan_requests};

/// The path of the run feed.
pub const FEED_RUNS_PATH: &str = "/feed/runs";
/// The path of the board feed.
pub const FEED_BOARD_PATH: &str = "/feed/board";
/// The path of the project feed.
pub const FEED_PROJECT_PATH: &str = "/feed/project";
/// The path of the log feed.
pub const FEED_LOGS_PATH: &str = "/feed/logs";
/// The path of the span feed (ADR `spans-in-the-index`).
pub const FEED_SPANS_PATH: &str = "/feed/spans";

/// The longest batch a data feed reads.
pub const DATA_BODY_MAX_BYTES: usize = 4 * 1024 * 1024;

/// The longest error detail an answer carries.
const DETAIL_MAX_CHARS: usize = 400;

/// One data feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFeed {
    /// `littleguy-run/1`.
    Runs,
    /// `board-post/1`.
    Board,
    /// Local project JSONL.
    Project,
    /// Log text of one agent.
    Logs,
    /// `span-rollup/1`.
    Spans,
}

impl DataFeed {
    /// The feed that serves `path`, if any.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        match path {
            FEED_RUNS_PATH => Some(Self::Runs),
            FEED_BOARD_PATH => Some(Self::Board),
            FEED_PROJECT_PATH => Some(Self::Project),
            FEED_LOGS_PATH => Some(Self::Logs),
            FEED_SPANS_PATH => Some(Self::Spans),
            _ => None,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Runs => "runs",
            Self::Board => "board",
            Self::Project => "project",
            Self::Logs => "logs",
            Self::Spans => "spans",
        }
    }
}

/// Why a batch was not written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataError {
    /// A line breaks a rule of its format.
    Invalid(FeedLineError),
    /// The query or the header of the batch is wrong.
    BadRequest(&'static str),
    /// Another batch is running.
    Busy,
    /// The daemon did not admit a request. Send the batch again after
    /// `retry_after_ms`.
    Overloaded(DaemonBusy),
    /// The daemon did not answer in time. A write that it admitted may still
    /// commit. The detail is bounded and one line.
    TimedOut(String),
    /// A reader or the daemon failed. The detail is bounded and one line.
    Failed(String),
}

impl DataError {
    /// The stable code of the error.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid_batch",
            Self::BadRequest(code) => code,
            Self::Busy => "feed_busy",
            Self::Overloaded(busy) => busy.code.as_str(),
            Self::TimedOut(_) => "daemon_timeout",
            Self::Failed(_) => "feed_failed",
        }
    }
}

/// The data feeds of one `eg serve`.
#[derive(Debug)]
pub struct DataFeeds {
    config: FeedConfig,
    running: Mutex<()>,
}

impl DataFeeds {
    /// Data feeds with `config`.
    #[must_use]
    pub const fn new(config: FeedConfig) -> Self {
        Self {
            config,
            running: Mutex::new(()),
        }
    }

    /// Writes one batch and answers the records sent to the daemon.
    ///
    /// `query` is the query string of the request, without `?`.
    ///
    /// # Errors
    ///
    /// Returns [`DataError`] when the batch is refused or not written.
    pub fn write(&self, feed: DataFeed, query: &str, body: &str) -> Result<usize, DataError> {
        let Ok(_guard) = self.running.try_lock() else {
            return Err(DataError::Busy);
        };
        let jsonl = match feed {
            DataFeed::Runs => feed_formats::import_littleguy_runs(body)
                .map_err(DataError::Invalid)?
                .to_jsonl()
                .map_err(|error| failed(&error.to_string()))?,
            DataFeed::Board => feed_formats::import_board_posts(body)
                .map_err(DataError::Invalid)?
                .to_jsonl()
                .map_err(|error| failed(&error.to_string()))?,
            DataFeed::Project => self.project(body)?,
            DataFeed::Logs => self.logs(query, body)?,
            DataFeed::Spans => {
                let repository = query_repo(query)?
                    .map_or_else(String::new, |repo| feed_formats::pick_repository_id(&repo));
                feed_formats::import_span_rollups(body, &repository)
                    .map_err(DataError::Invalid)?
                    .to_jsonl()
                    .map_err(|error| failed(&error.to_string()))?
            }
        };
        // A key names this batch at this time, not only its records. A
        // project that goes back to a state it had must be written again.
        self.config.records.forget();
        let run_id = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let hash = blake3::hash(jsonl.as_bytes()).to_hex().to_string();
        send_jsonl(
            &self.config.data_dir,
            &jsonl,
            &format!("{}-feed", feed.name()),
            &format!("{}-feed:{run_id}:{hash}", feed.name()),
        )
        .map_err(DataError::from)
    }

    /// Reads one local project JSONL file with `eg import-local-tasks`.
    fn project(&self, body: &str) -> Result<String, DataError> {
        let slug = project_slug(body)?;
        let root = self.config.feeds_dir.join("project");
        let tasks = root.join(".egregore").join("tasks");
        std::fs::create_dir_all(&tasks).map_err(|error| failed(&format!("tasks dir: {error}")))?;
        let file = tasks.join(format!("{slug}.jsonl"));
        std::fs::write(&file, body).map_err(|error| failed(&format!("write: {error}")))?;
        let out = root.join(format!("{slug}.graph.jsonl"));
        run(
            Command::new(&self.config.eg)
                .arg("import-local-tasks")
                .arg(&file)
                .arg("--out")
                .arg(&out)
                .arg("--repo-root")
                .arg(&root),
            "eg import-local-tasks",
        )?;
        let _ = std::fs::remove_file(&file);
        let jsonl = read_and_remove(&out)?;
        // The importer skips a line that breaks the format and writes a
        // `Diagnostic` for it. A feed writes all of a batch or none of it.
        if has_diagnostic(&jsonl) {
            return Err(DataError::Invalid(FeedLineError::batch(
                "task",
                "a line breaks the local project format",
            )));
        }
        Ok(jsonl)
    }

    /// Reads the log text of one agent with `eg scan-logs`.
    fn logs(&self, query: &str, body: &str) -> Result<String, DataError> {
        let agent = query_agent(query)?;
        if body.contains('\0') {
            return Err(DataError::BadRequest("invalid_log"));
        }
        let root = self.config.feeds_dir.join("logs");
        let dir = root.join(&agent);
        std::fs::create_dir_all(&dir).map_err(|error| failed(&format!("logs dir: {error}")))?;
        let hash = blake3::hash(body.as_bytes()).to_hex().to_string();
        let log = dir.join(format!("{}.log", &hash[..16]));
        std::fs::write(&log, body).map_err(|error| failed(&format!("write: {error}")))?;
        let out = dir.join(format!("{}.graph.jsonl", &hash[..16]));
        let scanned = run(
            Command::new(&self.config.eg)
                .arg("scan-logs")
                .arg(&log)
                .arg("--repo-path")
                .arg(&root)
                .arg("--repo-id-override")
                .arg(format!("littleguy/{agent}"))
                .arg("--out")
                .arg(&out),
            "eg scan-logs",
        );
        let _ = std::fs::remove_file(&log);
        scanned?;
        let jsonl = read_and_remove(&out)?;
        // `scan-logs` writes the repository ID on each log record but no
        // `Repository` node. Without the node no selector finds the
        // repository, so `forget-repo` could not drop the logs.
        let identity = crate::identity::compute_repository_identity(
            &root,
            Some(&format!("littleguy/{agent}")),
        );
        let (_, repository) = crate::repository_record_from_identity(&identity);
        let line = serde_json::to_string(&repository)
            .map_err(|error| failed(&format!("repository record: {error}")))?;
        Ok(format!("{line}\n{jsonl}"))
    }
}

/// Sends the records of a JSONL batch to the daemon that owns `data_dir`,
/// one domain after another, and answers the records sent.
///
/// The domains go in a fixed order, so an edge that crosses domains finds
/// the node it names when the node is in the same batch. Each domain goes in
/// one request when it can, or in the requests that [`plan_requests`] gives
/// (issue #515): no request passes [`REQUEST_MAX_BYTES`] or
/// [`REQUEST_MAX_RECORDS`], no request holds two revisions of one record,
/// and every record a record names goes first. Split requests defer their
/// index persist, and one checkpoint follows the last of them.
///
/// # Errors
///
/// Returns [`SendError::Busy`] when the daemon does not admit a request,
/// [`SendError::TimedOut`] when it does not answer in time, and
/// [`SendError::Failed`] with a one-line reason when a line is not a record,
/// a record ID names no domain a feed may write, or the daemon refuses a
/// record. The requests before the one that fails stay written.
pub fn send_jsonl(
    data_dir: &Path,
    jsonl: &str,
    session_id: &str,
    key: &str,
) -> Result<usize, SendError> {
    let plan =
        plan_jsonl(jsonl, (REQUEST_MAX_RECORDS, REQUEST_MAX_BYTES)).map_err(SendError::Failed)?;
    if plan.is_empty() {
        return Ok(0);
    }
    let client = DaemonClient::from_data_dir(data_dir)
        .map_err(|error| SendError::Failed(error.to_string()))?;
    let split = plan.iter().any(|(_, requests)| requests.len() > 1);
    let sent = send_plan(&client, &plan, (session_id, key), split);
    if split && sent.as_ref().is_ok_and(|&sent| sent > 0) {
        client
            .checkpoint()
            .map_err(|error| SendError::of_checkpoint(&error))?;
    } else if split {
        // The requests before a refused one stay written; persist them.
        let _ = client.checkpoint();
    }
    sent
}

/// Why a JSONL batch did not reach the store whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// The daemon did not admit a request. Send the batch again after
    /// `retry_after_ms`.
    Busy(DaemonBusy),
    /// The daemon did not answer in time. A write that it admitted may
    /// still commit, so a batch sent again may find it written.
    TimedOut(String),
    /// A line, the daemon or the connection failed.
    Failed(String),
}

impl SendError {
    /// Sorts a daemon client error. The busy answer keeps its own variant.
    /// A write the daemon still runs and an expired read or connect deadline
    /// are timeouts. Anything else is a failure.
    fn of_daemon(error: &anyhow::Error) -> Self {
        if let Some(busy) = error.downcast_ref::<DaemonBusy>() {
            return Self::Busy(*busy);
        }
        if let Some(pending) = error.downcast_ref::<DaemonWritePending>() {
            return Self::TimedOut(pending.to_string());
        }
        let expired = error.chain().any(|cause| {
            cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )
            })
        });
        if expired {
            // The alternate form keeps the cause: which read expired.
            Self::TimedOut(format!("{error:#}"))
        } else {
            Self::Failed(error.to_string())
        }
    }
}

impl SendError {
    /// Sorts an error of the checkpoint after every split request was
    /// written. A checkpoint that does not answer in time stays a timeout,
    /// so the feed answers `504 daemon_timeout`, not `502`.
    fn of_checkpoint(error: &anyhow::Error) -> Self {
        match Self::of_daemon(error) {
            Self::TimedOut(detail) => Self::TimedOut(format!(
                "every request was written, but the checkpoint did not answer in time: {detail}"
            )),
            Self::Busy(_) | Self::Failed(_) => Self::Failed(format!(
                "every request was written, but the checkpoint failed: {error}"
            )),
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(busy) => busy.fmt(f),
            Self::TimedOut(detail) | Self::Failed(detail) => f.write_str(detail),
        }
    }
}

impl From<SendError> for DataError {
    fn from(error: SendError) -> Self {
        match error {
            SendError::Busy(busy) => Self::Overloaded(busy),
            SendError::TimedOut(detail) => Self::TimedOut(bounded(&detail)),
            SendError::Failed(detail) => failed(&detail),
        }
    }
}

/// The daemon requests of a JSONL batch, per domain, in send order.
type FeedPlan = Vec<(FeedDomain, Vec<Vec<GraphRecord>>)>;

/// Reads a JSONL batch and plans its daemon requests.
fn plan_jsonl(jsonl: &str, bounds: (usize, usize)) -> Result<FeedPlan, String> {
    let mut groups: BTreeMap<FeedDomain, Vec<SizedRecord>> = BTreeMap::new();
    for (index, line) in jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: GraphRecord = serde_json::from_str(line)
            .map_err(|_| format!("line {} is not a graph record", index + 1))?;
        let domain = FeedDomain::of_id(record.id())
            .ok_or_else(|| format!("line {} names no domain a feed may write", index + 1))?;
        groups.entry(domain).or_default().push(SizedRecord {
            record,
            bytes: line.len() + 1,
        });
    }
    Ok(groups
        .into_iter()
        .map(|(domain, records)| (domain, plan_requests(records, bounds)))
        .collect())
}

/// Sends every request of `plan` and answers the records sent.
fn send_plan(
    client: &DaemonClient,
    plan: &FeedPlan,
    (session_id, key): (&str, &str),
    split: bool,
) -> Result<usize, SendError> {
    let mut sent = 0;
    for (domain, requests) in plan {
        for (number, records) in requests.iter().enumerate() {
            // One request keeps the key a feed has always used.
            let request_key = if requests.len() == 1 {
                format!("{key}:{}", domain.as_str())
            } else {
                format!("{key}:{}:batch:{number}", domain.as_str())
            };
            let response = client
                .ingest_feed_records(records, *domain, session_id, &request_key, !split)
                .map_err(|error| SendError::of_daemon(&error))?;
            if response.failed > 0 {
                let reason = response
                    .failures
                    .first()
                    .map(|failure| failure.message.clone())
                    .unwrap_or_default();
                let part = if requests.len() == 1 {
                    String::new()
                } else {
                    format!(" in request {} of {}", number + 1, requests.len())
                };
                return Err(SendError::Failed(format!(
                    "the daemon refused {} {} records{part}: {reason}",
                    response.failed,
                    domain.as_str()
                )));
            }
            sent += records.len();
        }
    }
    Ok(sent)
}

/// The project slug of a local project JSONL file, from its header line.
///
/// # Errors
///
/// Returns `invalid_project` when the first line is not a header with a
/// slug of 1 to 64 of `a-z`, `0-9`, `-`, `_` and `.`.
pub fn project_slug(body: &str) -> Result<String, DataError> {
    let refused = DataError::BadRequest("invalid_project");
    let first = body
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| refused.clone())?;
    let header: serde_json::Value = serde_json::from_str(first).map_err(|_| refused.clone())?;
    if header.get("kind").and_then(serde_json::Value::as_str) != Some("header") {
        return Err(refused);
    }
    let slug = header
        .get("project_slug")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let ok = (1..=64).contains(&slug.len())
        && slug != "."
        && slug != ".."
        && slug.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        });
    if ok {
        Ok(slug.to_owned())
    } else {
        Err(refused)
    }
}

/// The agent named by `agent=<name>` in a query string.
///
/// # Errors
///
/// Returns `invalid_agent` when the query names no agent, or a name that
/// is not 1 to 64 of `a-z`, `0-9`, `-`, `_` and `.`.
pub fn query_agent(query: &str) -> Result<String, DataError> {
    let mut agents = query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("agent="));
    match (agents.next(), agents.next()) {
        (Some(agent), None)
            if feed_formats::agent_name_ok(agent) && agent != "." && agent != ".." =>
        {
            Ok(agent.to_owned())
        }
        _ => Err(DataError::BadRequest("invalid_agent")),
    }
}

/// The pick named by `repo=<owner/name>` in a query string, if any.
///
/// # Errors
///
/// Returns `invalid_repo` when the query names two picks, or a name that
/// is not `owner/name`.
pub fn query_repo(query: &str) -> Result<Option<String>, DataError> {
    let mut repos = query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("repo="))
        .map(|repo| repo.replace("%2F", "/").replace("%2f", "/"));
    match (repos.next(), repos.next()) {
        (None, _) => Ok(None),
        (Some(repo), None) if feed_formats::pick_name_ok(&repo) => Ok(Some(repo)),
        _ => Err(DataError::BadRequest("invalid_repo")),
    }
}

/// Whether `jsonl` holds a `Diagnostic` node.
fn has_diagnostic(jsonl: &str) -> bool {
    jsonl.lines().any(|line| {
        serde_json::from_str::<GraphRecord>(line)
            .is_ok_and(|record| record.node_kind_name() == Some("Diagnostic"))
    })
}

fn read_and_remove(path: &Path) -> Result<String, DataError> {
    let text = std::fs::read_to_string(path).map_err(|error| failed(&format!("read: {error}")));
    let _ = std::fs::remove_file(path);
    text
}

fn failed(detail: &str) -> DataError {
    DataError::Failed(bounded(detail))
}

/// `detail` on one line, at most [`DETAIL_MAX_CHARS`] long.
fn bounded(detail: &str) -> String {
    let clean: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    clean.trim().chars().take(DETAIL_MAX_CHARS).collect()
}

fn run(command: &mut Command, what: &str) -> Result<String, DataError> {
    let output = command
        .output()
        .map_err(|error| failed(&format!("{what}: {error}")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        // stderr of a reader names a field or a path, never a batch value.
        Err(failed(&format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    use crate::daemon::BusyCode;
    use crate::ir::{SourceSpan, stable_id};

    /// One planned request of one code graph record.
    fn one_request_plan() -> FeedPlan {
        let record = GraphRecord::symbol(
            stable_id(&["node", "busy"]),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 1,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "f".to_owned(),
            "f".to_owned(),
        );
        vec![(FeedDomain::Codegraph, vec![vec![record]])]
    }

    /// A fake daemon. It answers its health check, then gives the next
    /// connection `ingest`: an answer, or `None` for no answer at all. It
    /// sends the first line of each request it reads to the receiver.
    fn fake_daemon(
        data_dir: &Path,
        health: bool,
        ingest: Option<(u16, String)>,
    ) -> (DaemonClient, mpsc::Receiver<String>) {
        fake_daemon_answers(data_dir, health, vec![ingest])
    }

    /// [`fake_daemon`] with one answer for each ingest request in turn.
    fn fake_daemon_answers(
        data_dir: &Path,
        health: bool,
        ingests: Vec<Option<(u16, String)>>,
    ) -> (DaemonClient, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener binds");
        let address = listener.local_addr().expect("a listener has an address");
        let identity = crate::daemon::store_identity_text(data_dir);
        let (seen_tx, seen_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let health_answer = health.then(|| {
                let body = serde_json::json!({
                    "api_version": "v1",
                    "status": "ok",
                    "version": env!("CARGO_PKG_VERSION"),
                    "data_dir": identity,
                });
                (200, body.to_string())
            });
            for answer in std::iter::once(health_answer).chain(ingests) {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut request = String::new();
                if answer.is_some() {
                    // The client ends its write half after the request.
                    let _ = stream.read_to_string(&mut request);
                }
                let line = request.lines().next().unwrap_or_default().to_owned();
                let _ = seen_tx.send(line);
                let Some((status, body)) = answer else {
                    // Hold the connection open past the client deadline.
                    std::thread::sleep(Duration::from_secs(4));
                    return;
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Answer\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let metadata = serde_json::from_value(serde_json::json!({
            "pid": std::process::id(),
            "address": address.to_string(),
            "token": "fake-token",
            "data_dir": data_dir,
            "version": env!("CARGO_PKG_VERSION"),
            "started_at_unix_ms": 0,
        }))
        .expect("the metadata reads");
        (DaemonClient::new(metadata), seen_rx)
    }

    #[test]
    fn a_full_write_queue_comes_back_as_busy_with_its_wait() {
        let temp = tempfile::tempdir().expect("a temp dir");
        let body = r#"{"error":{"code":"queue_full","message":"write queue is full","retry_after_ms":500}}"#;
        let (client, seen) = fake_daemon(temp.path(), true, Some((429, body.to_owned())));
        // No time to wait: the first busy answer comes back.
        let client = client.with_queue_full_budget(Duration::ZERO);
        let sent = send_plan(&client, &one_request_plan(), ("runs-feed", "key"), false);
        assert_eq!(
            sent,
            Err(SendError::Busy(DaemonBusy {
                code: BusyCode::QueueFull,
                retry_after_ms: 500,
            }))
        );
        assert_eq!(seen.recv().as_deref(), Ok("GET /v1/health HTTP/1.1"));
        assert_eq!(
            seen.recv().as_deref(),
            Ok("POST /v1/records/ingest HTTP/1.1")
        );
        // The feed answers the daemon code, not `feed_failed`.
        let error = DataError::from(sent.expect_err("busy"));
        assert_eq!(error.code(), "queue_full");
    }

    /// A full write queue for a moment is waited out: the same request goes
    /// again until the daemon takes it, and the batch is written.
    #[test]
    fn a_full_write_queue_for_a_moment_is_waited_out() {
        let temp = tempfile::tempdir().expect("a temp dir");
        let full =
            r#"{"error":{"code":"queue_full","message":"write queue is full","retry_after_ms":1}}"#;
        let written = serde_json::json!({
            "ok": true,
            "result": {
                "attempted": 1, "succeeded": 1, "failed": 0, "failures": [],
                "record_ids": [], "idempotent": false, "inserted": 1, "unchanged": 0,
            },
        });
        let (client, seen) = fake_daemon_answers(
            temp.path(),
            true,
            vec![
                Some((429, full.to_owned())),
                Some((429, full.to_owned())),
                Some((200, written.to_string())),
            ],
        );
        let sent = send_plan(&client, &one_request_plan(), ("runs-feed", "key"), false);
        assert_eq!(sent, Ok(1));
        let requests: Vec<String> = seen.try_iter().collect();
        assert_eq!(
            requests,
            [
                "GET /v1/health HTTP/1.1",
                "POST /v1/records/ingest HTTP/1.1",
                "POST /v1/records/ingest HTTP/1.1",
                "POST /v1/records/ingest HTTP/1.1",
            ]
        );
    }

    #[test]
    fn a_daemon_that_does_not_answer_comes_back_as_timed_out() {
        let temp = tempfile::tempdir().expect("a temp dir");
        // No health answer: the client read deadline expires.
        let (client, _seen) = fake_daemon(temp.path(), false, None);
        let sent = send_plan(&client, &one_request_plan(), ("runs-feed", "key"), false);
        let Err(SendError::TimedOut(detail)) = sent else {
            panic!("a silent daemon times out, got {sent:?}");
        };
        assert!(
            detail.contains("failed to read daemon response"),
            "{detail}"
        );
        let error = DataError::from(SendError::TimedOut(detail));
        assert_eq!(error.code(), "daemon_timeout");
    }

    #[test]
    fn a_write_the_daemon_still_runs_comes_back_as_timed_out_and_says_so() {
        let temp = tempfile::tempdir().expect("a temp dir");
        let body =
            r#"{"error":{"code":"write_pending","message":"still running","retry_after_ms":2000}}"#;
        let (client, _seen) = fake_daemon(temp.path(), true, Some((504, body.to_owned())));
        let sent = send_plan(&client, &one_request_plan(), ("runs-feed", "key"), false);
        let Err(SendError::TimedOut(detail)) = sent else {
            panic!("a pending write is a timeout, got {sent:?}");
        };
        assert!(detail.contains("accepted the write"), "{detail}");
    }

    #[test]
    fn another_daemon_answer_is_still_a_failure() {
        let temp = tempfile::tempdir().expect("a temp dir");
        let body = r#"{"error":{"code":"internal","message":"boom"}}"#;
        let (client, _seen) = fake_daemon(temp.path(), true, Some((500, body.to_owned())));
        let sent = send_plan(&client, &one_request_plan(), ("runs-feed", "key"), false);
        let Err(SendError::Failed(detail)) = sent else {
            panic!("a 500 is a failure, got {sent:?}");
        };
        assert!(detail.contains("HTTP 500"), "{detail}");
        assert_eq!(
            DataError::from(SendError::Failed(detail)).code(),
            "feed_failed"
        );
    }

    #[test]
    fn a_checkpoint_that_does_not_answer_in_time_stays_a_timeout() {
        let expired = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            .context("failed to read daemon response");
        let SendError::TimedOut(detail) = SendError::of_checkpoint(&expired) else {
            panic!("an expired checkpoint read is a timeout");
        };
        assert!(
            detail.starts_with("every request was written, but the checkpoint did not answer"),
            "{detail}"
        );
        assert_eq!(
            DataError::from(SendError::TimedOut(detail)).code(),
            "daemon_timeout"
        );
        let refused = anyhow::anyhow!("daemon checkpoint failed with HTTP 500");
        assert_eq!(
            SendError::of_checkpoint(&refused),
            SendError::Failed(
                "every request was written, but the checkpoint failed: daemon checkpoint failed with HTTP 500"
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_timeout_detail_is_bounded_and_one_line() {
        let long = format!("line one\nline two {}", "x".repeat(DETAIL_MAX_CHARS * 2));
        let DataError::TimedOut(detail) = DataError::from(SendError::TimedOut(long)) else {
            panic!("a timeout stays a timeout");
        };
        assert!(!detail.contains('\n'));
        assert_eq!(detail.chars().count(), DETAIL_MAX_CHARS);
    }

    #[test]
    fn a_busy_send_error_reads_as_its_code_and_wait() {
        let busy = SendError::Busy(DaemonBusy {
            code: BusyCode::QueueFull,
            retry_after_ms: 500,
        });
        assert_eq!(
            busy.to_string(),
            "the daemon is busy (queue_full); send again after 500 ms"
        );
    }

    #[test]
    fn paths_name_their_feeds() {
        assert_eq!(DataFeed::from_path("/feed/runs"), Some(DataFeed::Runs));
        assert_eq!(DataFeed::from_path("/feed/board"), Some(DataFeed::Board));
        assert_eq!(
            DataFeed::from_path("/feed/project"),
            Some(DataFeed::Project)
        );
        assert_eq!(DataFeed::from_path("/feed/logs"), Some(DataFeed::Logs));
        assert_eq!(DataFeed::from_path("/feed/spans"), Some(DataFeed::Spans));
        assert_eq!(DataFeed::from_path("/feed/code"), None);
        assert_eq!(DataFeed::from_path("/feed/runs/x"), None);
    }

    #[test]
    fn a_span_batch_names_at_most_one_pick() {
        assert_eq!(query_repo(""), Ok(None));
        assert_eq!(
            query_repo("repo=autumn-foundation/littleguy"),
            Ok(Some(String::from("autumn-foundation/littleguy")))
        );
        assert_eq!(
            query_repo("repo=autumn-foundation%2Flittleguy"),
            Ok(Some(String::from("autumn-foundation/littleguy")))
        );
        for bad in [
            "repo=littleguy",
            "repo=../x",
            "repo=a/b&repo=c/d",
            "repo=a/b/c",
            "repo=a/..",
        ] {
            assert_eq!(
                query_repo(bad),
                Err(DataError::BadRequest("invalid_repo")),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_span_of_a_pick_shares_the_repository_of_its_code() {
        let identity = crate::identity::compute_repository_identity(
            std::path::Path::new("/tmp/clone"),
            Some("autumn-foundation/littleguy"),
        );
        assert_eq!(
            feed_formats::pick_repository_id("autumn-foundation/littleguy"),
            identity.id
        );
    }

    #[test]
    fn the_log_feed_needs_one_safe_agent_name() {
        assert_eq!(query_agent("agent=vesper").as_deref(), Ok("vesper"));
        assert_eq!(query_agent("x=1&agent=a-b_c.d").as_deref(), Ok("a-b_c.d"));
        for bad in [
            "",
            "agent=",
            "agent=..",
            "agent=a/b",
            "agent=A",
            "agent=a&agent=b",
            "agent=a%2Fb",
        ] {
            assert_eq!(
                query_agent(bad),
                Err(DataError::BadRequest("invalid_agent")),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_project_feed_needs_a_header_with_a_safe_slug() {
        let ok = r#"{"kind":"header","schema_version":1,"project_slug":"inbox","created_at":"2026-12-07T00:00:00Z"}"#;
        assert_eq!(project_slug(ok).as_deref(), Ok("inbox"));
        for bad in [
            "",
            "not json",
            r#"{"kind":"task","project_slug":"inbox"}"#,
            r#"{"kind":"header","project_slug":"../x"}"#,
            r#"{"kind":"header","project_slug":".."}"#,
            r#"{"kind":"header","project_slug":"In Box"}"#,
            r#"{"kind":"header"}"#,
        ] {
            assert_eq!(
                project_slug(bad),
                Err(DataError::BadRequest("invalid_project")),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_failure_detail_is_bounded_and_one_line() {
        let DataError::Failed(detail) = failed(&"x\n".repeat(1_000)) else {
            unreachable!()
        };
        assert!(detail.chars().count() <= DETAIL_MAX_CHARS);
        assert!(!detail.contains('\n'));
    }
}
