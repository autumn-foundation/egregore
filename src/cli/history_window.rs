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

use super::{HistoryRead, QuerySubcommand, head_view_eligible};
use crate::history_delta::{CommitFilter, HistoryView, HistoryWindow, RecordClasses};
use crate::ir::{EdgeLabel, NodeKind};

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
