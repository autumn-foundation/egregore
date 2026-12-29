//! The feeds: a batch of lines in, reports in the store.
//!
//! The rules of each format are those of `eg` (`docs/schema/`). A batch is
//! written when each line of it is good. The code feed is
//! [`Extractor::scan`](crate::engine::extract::Extractor::scan) or
//! [`Extractor::replay`](crate::engine::extract::Extractor::replay).

use std::path::Path;

use crate::engine::store::{Batch, Store, ValidTime};
use crate::feed_formats::{
    FeedLineError, agent_name_ok, import_board_posts, import_littleguy_runs, import_span_rollups,
    pick_name_ok, pick_repository_id,
};
use crate::github::error::GithubError;
use crate::github::import::{ImportOptions, run_import};
use crate::github::state::State;
use crate::ir::GraphRecord;
use crate::local_project;
use crate::log_graph::scan_log_records;
use thiserror::Error;

use crate::engine::extract::error::ExtractError;
use crate::engine::extract::reports::{Dangling, Reported, write_reports};
use crate::engine::extract::{Repository, key};

/// Why a batch was not written.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FeedError {
    /// A line breaks the format.
    #[error("line {}: {} {}", .0.line, .0.field, .0.problem)]
    Line(FeedLineError),
    /// The name of an agent is not 1 to 64 of `a-z`, `0-9`, `-`, `_`, `.`.
    #[error("not the name of an agent")]
    Agent,
    /// The name of a repository is not `owner/name`.
    #[error("not the name of a repository")]
    Repo,
    /// The text is not a log.
    #[error("not a text log")]
    Log,
    /// The project has no good header.
    #[error("the first line is not a header with a project slug")]
    Header,
    /// GitHub refused, or did not answer.
    #[error("GitHub: {0:?}")]
    Github(GithubError),
    /// The store refused.
    #[error(transparent)]
    Write(#[from] ExtractError),
    /// The batch cannot be kept on disk while it is read.
    #[error("a file of the batch: {0}")]
    File(#[from] std::io::Error),
}

/// Writes the runs of agents (`littleguy-run/1`).
///
/// # Errors
///
/// When a line breaks the format, or the store refuses.
pub fn runs(store: &Store, lines: &str) -> Result<Reported, FeedError> {
    let graph = import_littleguy_runs(lines).map_err(FeedError::Line)?;
    write(store, graph.records(), None)
}

/// Writes the posts of the fleet's board (`board-post/1`).
///
/// # Errors
///
/// When a line breaks the format, or the store refuses.
pub fn board(store: &Store, lines: &str) -> Result<Reported, FeedError> {
    let graph = import_board_posts(lines).map_err(FeedError::Line)?;
    write(store, graph.records(), None)
}

/// Writes hours of spans (`span-rollup/1`). `repo` is the `owner/name` of the
/// code that ran, when the index has it.
///
/// # Errors
///
/// When `repo` is no name, a line breaks the format, or the store refuses.
pub fn spans(store: &Store, repo: Option<&str>, lines: &str) -> Result<Reported, FeedError> {
    if repo.is_some_and(|repo| !pick_name_ok(repo)) {
        return Err(FeedError::Repo);
    }
    let id = repo.map(pick_repository_id).unwrap_or_default();
    let graph = import_span_rollups(lines, &id).map_err(FeedError::Line)?;
    write(store, graph.records(), None)
}

/// Writes the errors in the log text of an agent. A text is one source, so
/// the same text again adds nothing.
///
/// # Errors
///
/// When `agent` is no name, the text is not a log, or the store refuses.
pub fn logs(store: &Store, agent: &str, text: &str) -> Result<Reported, FeedError> {
    if !agent_name_ok(agent) || matches!(agent, "." | "..") {
        return Err(FeedError::Agent);
    }
    let root = tempfile::tempdir()?;
    let repository = Repository::of(root.path(), Some(&format!("littleguy/{agent}")));
    let name = key::of_text(text);
    let file = root.path().join(agent).join(format!("{name}.log"));
    keep(&file, text)?;
    let now = ValidTime::now();
    // Every hour of a log has its own time. This one is on records that the
    // store does not keep.
    let time = "1970-01-01T00:00:00Z";
    let scan = scan_log_records(&file, root.path(), &repository.id, time, false)
        .map_err(|_| FeedError::Log)?;
    let node = repository.node();
    // An agent can have the name of a repository of code. Its node says more.
    if store.get(&node).map_err(ExtractError::from)?.is_none() {
        let mut batch = Batch::new(now);
        batch
            .put(node, repository.properties())
            .and_then(|batch| store.apply(batch))
            .map_err(ExtractError::from)?;
    }
    write(store, &scan.records, None)
}

/// Writes the tasks of a local project file.
///
/// # Errors
///
/// When a line breaks the format, or the store refuses.
pub fn project(store: &Store, lines: &str) -> Result<Reported, FeedError> {
    let slug = local_project::header_slug(lines).ok_or(FeedError::Header)?;
    let root = tempfile::tempdir()?;
    let file = root.path().join(format!(".egregore/tasks/{slug}.jsonl"));
    keep(&file, lines)?;
    let options = local_project::ImportOptions::default();
    let read = local_project::import_local_tasks(&file, root.path(), &options)
        .map_err(ExtractError::from)?;
    if read.diagnostic_count > 0 {
        let problem = "a line breaks the local project format";
        return Err(FeedError::Line(FeedLineError::batch("task", problem)));
    }
    write(store, read.graph.records(), None)
}

/// Writes the issues, pull requests and reviews of a repository on GitHub
/// that changed since `state`.
///
/// It answers the state for the next call. Keep that only when this call
/// ends well: a call that fails must read the same changes again.
///
/// # Errors
///
/// When GitHub or the store refuses.
pub fn github(
    store: &Store,
    options: &ImportOptions<'_>,
    state: State,
) -> Result<(Reported, State), FeedError> {
    let read = run_import(options, state).map_err(FeedError::Github)?;
    let records = read
        .jsonl
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(GraphRecord::from_json_str)
        .collect::<Result<Vec<_>, _>>()
        .map_err(std::io::Error::from)?;
    let done = write(store, &records, Some(options.source_repo))?;
    Ok((done, read.state))
}

/// A feed can name what no other feed has sent yet, so a link with no other
/// end is left out and counted.
fn write(
    store: &Store,
    records: &[GraphRecord],
    repo: Option<&str>,
) -> Result<Reported, FeedError> {
    Ok(write_reports(store, records, repo, Dangling::LeaveOut)?)
}

fn keep(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, text)
}
