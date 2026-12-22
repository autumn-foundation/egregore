//! How `eg query` reads a delta-encoded history graph (ADR 0015, ADR 0016).
//!
//! Every query command picks one [`HistoryRead`] before it loads:
//!
//! - current-state lanes on the head-view allow-list read the head view;
//! - a lane pinned to one commit (`--at <sha>`, `--as-of <instant>`) and a
//!   `deltas` / `public-api-deltas` range rebuild only the commits they
//!   need (plus every commit's topology);
//! - every other read rebuilds every commit, narrowed by the global window
//!   flags (`--max-commits`, `--commits-since`) and, for the history lanes,
//!   to the record kinds they read;
//! - any read but the head view is refused past `--history-budget` emitted
//!   records before anything is built.
//!
//! A window is never applied silently: [`to_json`] adds a `history_window`
//! object to a windowed answer, [`print_text`] a text line, and an answer
//! whose window left commits out reads `corpus_mode: windowed_union`.

use super::{HistoryRead, QuerySubcommand, head_view_eligible};
use crate::history_delta::{
    CommitFilter, HistoryView, HistoryWindow, RecordClasses, RepositoryCoverage,
};
use crate::ir::{EdgeLabel, NodeKind};
use crate::query::CorpusMode;
use serde_json::Value;
use std::sync::{Mutex, OnceLock};

/// Records a history read may rebuild unless `--history-budget` says
/// otherwise: about what a 15 GB machine holds with room for the lane.
pub(crate) const DEFAULT_HISTORY_BUDGET: usize = 1_000_000;

/// The global history-window flags of `eg query`.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct HistoryWindowArgs {
    /// Rebuild only the newest N commits of each repository for a history
    /// read (history lanes, `--all-history`). Not for head-view lanes.
    #[arg(long, global = true, value_name = "N")]
    pub max_commits: Option<String>,
    /// Rebuild only commits committed at or after this RFC 3339 instant for
    /// a history read. Not for head-view lanes.
    #[arg(long, global = true, value_name = "RFC3339")]
    pub commits_since: Option<String>,
    /// The most records a history read may rebuild before it is refused
    /// with `history_read_over_budget` (default 1000000).
    #[arg(long, global = true, value_name = "RECORDS")]
    pub history_budget: Option<String>,
}

/// The window flag this command was given.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestedWindow {
    /// `latest` (`--max-commits`) or `since` (`--commits-since`).
    selector: &'static str,
    /// The flag's value, as given.
    value: String,
}

static REQUESTED: OnceLock<RequestedWindow> = OnceLock::new();
/// What the window kept, set by the load; `None` when no delta-encoded
/// history was read, so the window cut nothing.
static COVERAGE: Mutex<Option<Vec<RepositoryCoverage>>> = Mutex::new(None);

/// Remembers the window flag of `args`, for the answer's disclosure.
pub(crate) fn note_requested(args: &HistoryWindowArgs) {
    let requested = match (&args.max_commits, &args.commits_since) {
        (Some(count), _) => ("latest", count),
        (None, Some(since)) => ("since", since),
        (None, None) => return,
    };
    let _ = REQUESTED.set(RequestedWindow {
        selector: requested.0,
        value: requested.1.trim().to_owned(),
    });
}

/// Remembers what this command's windowed load kept.
pub(crate) fn note_coverage(coverage: Option<Vec<RepositoryCoverage>>) {
    if let (Some(coverage), Ok(mut slot)) = (coverage, COVERAGE.lock()) {
        *slot = Some(coverage);
    }
}

/// The `history_window` disclosure of a windowed answer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct HistoryWindowDisclosure {
    /// `latest` (`--max-commits`) or `since` (`--commits-since`).
    selector: &'static str,
    /// The flag's value, as given.
    value: String,
    /// Whether the window was applied. `false` over a store with no
    /// delta-encoded history: every stored record was read.
    applied: bool,
    /// Commits inside the window, over all repositories.
    commit_count: usize,
    /// Commits recorded, over all repositories.
    total_commit_count: usize,
    /// The same per repository, with the window's oldest and newest commit.
    repositories: Vec<RepositoryCoverage>,
}

impl HistoryWindowDisclosure {
    /// Whether the window left commits out.
    const fn narrowed(&self) -> bool {
        self.commit_count < self.total_commit_count
    }
}

/// This command's window, once its records are loaded; `None` without a
/// window flag.
pub(crate) fn disclosure() -> Option<HistoryWindowDisclosure> {
    let requested = REQUESTED.get()?;
    let coverage = COVERAGE.lock().ok().and_then(|slot| slot.clone());
    let applied = coverage.is_some();
    let repositories = coverage.unwrap_or_default();
    Some(HistoryWindowDisclosure {
        selector: requested.selector,
        value: requested.value.clone(),
        applied,
        commit_count: repositories.iter().map(|r| r.commit_count).sum(),
        total_commit_count: repositories.iter().map(|r| r.total_commit_count).sum(),
        repositories,
    })
}

/// `mode`, or [`CorpusMode::WindowedUnion`] for a union read whose window
/// left commits out.
pub(crate) fn windowed_corpus(mode: CorpusMode) -> CorpusMode {
    match mode {
        CorpusMode::Union if disclosure().is_some_and(|window| window.narrowed()) => {
            CorpusMode::WindowedUnion
        }
        other => other,
    }
}

/// [`windowed_corpus`] for the `corpus_mode` string of a library report.
pub(crate) fn corpus_label(corpus_mode: &'static str) -> &'static str {
    if corpus_mode == CorpusMode::Union.as_str() {
        windowed_corpus(CorpusMode::Union).as_str()
    } else {
        corpus_mode
    }
}

/// The scope selector `coupling` echoes: a window that left commits out is
/// not `full_history`.
pub(crate) fn scope_selector(selector: &'static str) -> &'static str {
    match disclosure() {
        Some(window) if selector == "full_history" && window.narrowed() => {
            if window.selector == "latest" {
                "window_latest"
            } else {
                "window_since"
            }
        }
        _ => selector,
    }
}

/// Serializes one JSON answer, with the `history_window` disclosure when the
/// command has a window flag; without one, exactly `serde_json::to_string`.
pub(crate) fn to_json<T: serde::Serialize + ?Sized>(answer: &T) -> serde_json::Result<String> {
    disclosure().map_or_else(
        || serde_json::to_string(answer),
        |window| serde_json::to_string(&disclose(serde_json::to_value(answer)?, &window)?),
    )
}

/// [`to_json`], pretty-printed.
pub(crate) fn to_json_pretty<T: serde::Serialize + ?Sized>(
    answer: &T,
) -> serde_json::Result<String> {
    disclosure().map_or_else(
        || serde_json::to_string_pretty(answer),
        |window| serde_json::to_string_pretty(&disclose(serde_json::to_value(answer)?, &window)?),
    )
}

/// Adds `window` to an answer: to its `result` or `error` object when it is
/// an envelope around one, else to the answer itself. A `union` corpus there
/// becomes `windowed_union` when the window left commits out.
fn disclose(mut answer: Value, window: &HistoryWindowDisclosure) -> serde_json::Result<Value> {
    let inner = ["result", "error"]
        .into_iter()
        .find(|key| answer.get("ok").is_some() && answer.get(key).is_some_and(Value::is_object));
    let target = match inner {
        Some(key) => answer.get_mut(key),
        None => Some(&mut answer),
    };
    if let Some(target) = target.and_then(Value::as_object_mut) {
        target.insert("history_window".to_owned(), serde_json::to_value(window)?);
        if window.narrowed()
            && target.get("corpus_mode").and_then(Value::as_str) == Some(CorpusMode::Union.as_str())
        {
            let mode = CorpusMode::WindowedUnion;
            target.insert("corpus_mode".to_owned(), mode.as_str().into());
            if target.contains_key("corpus_disclaimer") {
                target.insert("corpus_disclaimer".to_owned(), mode.disclaimer().into());
            }
        }
    }
    Ok(answer)
}

/// The text form of the disclosure: one line, plus one per repository.
/// `None` without a window flag.
pub(crate) fn text() -> Option<String> {
    use std::fmt::Write as _;

    let window = disclosure()?;
    let flag = if window.selector == "latest" {
        "--max-commits"
    } else {
        "--commits-since"
    };
    let mut out = format!("history window: {flag} {}", window.value);
    if !window.applied {
        out.push_str(" not applied (no delta-encoded history in the store)");
        return Some(out);
    }
    let _ = write!(
        out,
        " kept {} of {} commit(s)",
        window.commit_count, window.total_commit_count
    );
    for repository in &window.repositories {
        let range = match (&repository.oldest_commit, &repository.newest_commit) {
            (Some(oldest), Some(newest)) => format!("{oldest}..{newest}"),
            _ => "no commit".to_owned(),
        };
        let line = format!(
            "{range} ({} of {}) [{}]",
            repository.commit_count, repository.total_commit_count, repository.repository_id
        );
        let _ = write!(out, "\n  {}", crate::embeddings::sanitized_handle(&line));
    }
    Some(out)
}

/// Prints [`text`] on stdout, or nothing without a window flag.
pub(crate) fn print_text() {
    if let Some(text) = text() {
        println!("{text}");
    }
}

/// Prints [`text`] on stderr, after a text-mode error.
pub(crate) fn eprint_text() {
    if let Some(text) = text() {
        eprintln!("{text}");
    }
}

/// A window flag that cannot be honored; reported as a JSON envelope with
/// exit code 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistoryWindowRefusal {
    /// Stable code: `invalid_history_window`, `conflicting_history_window`
    /// or `history_window_not_applicable`.
    pub code: &'static str,
    /// The flag at fault.
    pub flag: &'static str,
    /// One-line explanation.
    pub message: String,
}

impl std::fmt::Display for HistoryWindowRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HistoryWindowRefusal {}

const fn invalid(flag: &'static str, message: String) -> HistoryWindowRefusal {
    HistoryWindowRefusal {
        code: "invalid_history_window",
        flag,
        message,
    }
}

fn positive(flag: &'static str, value: &str) -> Result<usize, HistoryWindowRefusal> {
    match value.trim().parse::<usize>() {
        Ok(number) if number > 0 => Ok(number),
        _ => Err(invalid(
            flag,
            format!("--{flag} must be a positive integer, got {value:?}"),
        )),
    }
}

/// The read `subcommand` makes under `args`.
///
/// # Errors
///
/// A [`HistoryWindowRefusal`] when a flag is malformed, both window flags are
/// given, or a window flag is given to a lane that reads the head view.
pub(crate) fn resolve_history_read(
    subcommand: &QuerySubcommand,
    args: &HistoryWindowArgs,
) -> Result<HistoryRead, HistoryWindowRefusal> {
    let budget = args
        .history_budget
        .as_deref()
        .map(|value| positive("history-budget", value))
        .transpose()?
        .unwrap_or(DEFAULT_HISTORY_BUDGET);
    let window = match (&args.max_commits, &args.commits_since) {
        (Some(_), Some(_)) => {
            return Err(HistoryWindowRefusal {
                code: "conflicting_history_window",
                flag: "max-commits",
                message: "pass only one of --max-commits or --commits-since".to_owned(),
            });
        }
        (Some(count), None) => Some(CommitFilter::Latest(positive("max-commits", count)?)),
        (None, Some(since)) => Some(CommitFilter::Since(
            crate::history_delta::unix_seconds(since).ok_or_else(|| {
                invalid(
                    "commits-since",
                    format!("--commits-since must be an RFC 3339 instant, got {since:?}"),
                )
            })?,
        )),
        (None, None) => None,
    };
    let head = head_view_eligible(subcommand);
    if head {
        if window.is_some() {
            let flag = if args.max_commits.is_some() {
                "max-commits"
            } else {
                "commits-since"
            };
            return Err(HistoryWindowRefusal {
                code: "history_window_not_applicable",
                flag,
                message: format!(
                    "--{flag} narrows history reads (history lanes, --all-history, --at); \
                     this lane reads the head view, which never rebuilds past commits"
                ),
            });
        }
        return Ok(HistoryRead {
            view: HistoryView::Head,
            budget: usize::MAX,
        });
    }
    let commits = window.unwrap_or_else(|| targeted_commits(subcommand));
    Ok(HistoryRead {
        view: HistoryView::Window(HistoryWindow {
            commits,
            classes: lane_classes(subcommand),
        }),
        budget,
    })
}

/// A commit prefix a targeted read can match: 4 to 40 hex digits. Anything
/// else (a ref name, a typo) reads every commit so the lane reports it.
fn commit_prefix(value: &str) -> Option<String> {
    let value = value.trim();
    ((4..=40).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

/// The commits a lane with no window flag needs. `resolve` is not here: it
/// compares the pinned span with the current one, so it reads every commit.
fn targeted_commits(subcommand: &QuerySubcommand) -> CommitFilter {
    use QuerySubcommand as Q;
    let pinned = |at: Option<&String>, as_of: Option<&String>| match (at, as_of) {
        (Some(at), None) => commit_prefix(at).map_or(CommitFilter::All, |prefix| {
            CommitFilter::Pinned(vec![prefix])
        }),
        (None, Some(as_of)) => {
            crate::history_delta::unix_seconds(as_of).map_or(CommitFilter::All, CommitFilter::AsOf)
        }
        _ => CommitFilter::All,
    };
    match subcommand {
        Q::Deltas { base, head, .. } | Q::PublicApiDeltas { base, head, .. } => {
            match (commit_prefix(base), commit_prefix(head)) {
                (Some(base), Some(head)) => CommitFilter::Range { base, head },
                _ => CommitFilter::All,
            }
        }
        Q::Symbol { at, as_of, .. }
        | Q::File { at, as_of, .. }
        | Q::TransitiveCallers { at, as_of, .. }
        | Q::TransitiveCallees { at, as_of, .. }
        | Q::Deps { at, as_of, .. }
        | Q::Path { at, as_of, .. }
        | Q::WhoConstructs { at, as_of, .. }
        | Q::Uses { at, as_of, .. }
        | Q::Tests { at, as_of, .. }
        | Q::Implementors { at, as_of, .. }
        | Q::Locate { at, as_of, .. } => pinned(at.as_ref(), as_of.as_ref()),
        Q::UnwrapExpect { at, .. }
        | Q::DebtMarkers { at, .. }
        | Q::RiskMarkers { at, .. }
        | Q::UnsafeSites { at, .. }
        | Q::Suppressions { at, .. }
        | Q::At { at, .. } => pinned(at.as_ref(), None),
        _ => CommitFilter::All,
    }
}

/// What every history lane reads to scope rows to a repository and file.
const SCOPE_NODES: [NodeKind; 3] = [NodeKind::Repository, NodeKind::File, NodeKind::Commit];

const CHANGE_NODES: &[NodeKind] = &[
    SCOPE_NODES[0],
    SCOPE_NODES[1],
    SCOPE_NODES[2],
    NodeKind::Change,
];
const CHANGE_EDGES: &[EdgeLabel] = &[
    EdgeLabel::Contains,
    EdgeLabel::ChangedIn,
    EdgeLabel::ParentOf,
];
const SYMBOL_NODES: &[NodeKind] = &[
    SCOPE_NODES[0],
    SCOPE_NODES[1],
    SCOPE_NODES[2],
    NodeKind::Module,
    NodeKind::Symbol,
];
const SYMBOL_EDGES: &[EdgeLabel] = &[EdgeLabel::Contains, EdgeLabel::Defines, EdgeLabel::ParentOf];
const API_NODES: &[NodeKind] = &[
    SCOPE_NODES[0],
    SCOPE_NODES[1],
    SCOPE_NODES[2],
    NodeKind::Module,
    NodeKind::Symbol,
    NodeKind::Import,
];
const API_EDGES: &[EdgeLabel] = &[
    EdgeLabel::Contains,
    EdgeLabel::Defines,
    EdgeLabel::ParentOf,
    EdgeLabel::Calls,
    EdgeLabel::Imports,
];

/// The record kinds a history lane reads, so a rebuild skips the rest
/// (mostly `CALLS` edges). `None` for every other lane.
const fn lane_classes(subcommand: &QuerySubcommand) -> Option<RecordClasses> {
    use QuerySubcommand as Q;
    match subcommand {
        Q::Churn { .. } | Q::Coupling { .. } | Q::HiddenCoupling { .. } | Q::Ownership { .. } => {
            Some(RecordClasses {
                nodes: CHANGE_NODES,
                edges: CHANGE_EDGES,
            })
        }
        Q::Recency { .. } | Q::Lifeline { .. } | Q::Deltas { .. } | Q::CloneDivergence { .. } => {
            Some(RecordClasses {
                nodes: SYMBOL_NODES,
                edges: SYMBOL_EDGES,
            })
        }
        Q::PublicApiDeltas { .. } => Some(RecordClasses {
            nodes: API_NODES,
            edges: API_EDGES,
        }),
        _ => None,
    }
}
