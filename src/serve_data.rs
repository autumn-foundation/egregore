//! The data feeds of `eg serve` (ADR 0008).
//!
//! zerg sends data, never records. Each feed takes one batch in the body
//! of a `POST`, reads it, and writes it to the store before it answers. A batch
//! that breaks a rule of its format writes nothing.
//!
//! | Path | Body | Reader |
//! |---|---|---|
//! | `/feed/runs` | `littleguy-run/1` JSONL | [`feeds::runs`] |
//! | `/feed/board` | `board-post/1` JSONL | [`feeds::board`] |
//! | `/feed/project` | One local project JSONL file | [`feeds::project`] |
//! | `/feed/logs?agent=<name>` | Log text of one agent | [`feeds::logs`] |
//! | `/feed/spans[?repo=<owner/name>]` | `span-rollup/1` JSONL | [`feeds::spans`] |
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

use std::sync::{Arc, Mutex};

use crate::engine::extract::feeds::{self, FeedError};
use crate::engine::service::Engine;
use crate::feed_formats::{self, FeedLineError};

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
    /// The write failed. The detail is bounded and one line.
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
            Self::Failed(_) => "feed_failed",
        }
    }
}

/// The data feeds of one `eg serve`.
#[derive(Debug)]
pub struct DataFeeds {
    engine: Arc<Engine>,
    running: Mutex<()>,
}

impl DataFeeds {
    /// Data feeds that write to `engine`.
    #[must_use]
    pub const fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            running: Mutex::new(()),
        }
    }

    /// Writes one batch and answers how many versions of nodes
    /// and links are new.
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
        write_to_engine(&self.engine, feed, query, body)
    }
}

/// Writes one batch to the store of this process, and answers how many
/// versions of nodes and links are new.
fn write_to_engine(
    engine: &Engine,
    feed: DataFeed,
    query: &str,
    body: &str,
) -> Result<usize, DataError> {
    let written = match feed {
        DataFeed::Runs => engine.feed(|store| feeds::runs(store, body)),
        DataFeed::Board => engine.feed(|store| feeds::board(store, body)),
        DataFeed::Project => engine.feed(|store| feeds::project(store, body)),
        DataFeed::Logs => {
            let agent = query_agent(query)?;
            engine.feed(|store| feeds::logs(store, &agent, body))
        }
        DataFeed::Spans => {
            let repo = query_repo(query)?;
            engine.feed(|store| feeds::spans(store, repo.as_deref(), body))
        }
    };
    written.map_err(|error| match error {
        FeedError::Line(line) => DataError::Invalid(line),
        FeedError::Agent => DataError::BadRequest("invalid_agent"),
        FeedError::Repo => DataError::BadRequest("invalid_repo"),
        FeedError::Log => DataError::BadRequest("invalid_log"),
        FeedError::Header => DataError::BadRequest("invalid_project"),
        error @ (FeedError::Github(_) | FeedError::Write(_) | FeedError::File(_)) => {
            failed(&error.to_string())
        }
    })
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_failure_detail_is_bounded_and_one_line() {
        let DataError::Failed(detail) = failed(&"x\n".repeat(1_000)) else {
            unreachable!()
        };
        assert!(detail.chars().count() <= DETAIL_MAX_CHARS);
        assert!(!detail.contains('\n'));
    }
}
