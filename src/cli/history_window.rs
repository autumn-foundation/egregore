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
//! - a window that leaves out a stored commit the query names (`--at`,
//!   `--as-of`, a range) or every stored commit is refused, because the
//!   answer would call stored data absent;
//! - any read but the head view is refused past `--history-budget` emitted
//!   records before anything is built.

use super::{HistoryRead, QuerySubcommand, WindowCheck, head_view_eligible};
use crate::history_delta::{
    CommitFilter, CommitSelector, HistoryView, HistoryWindow, RecordClasses,
};
use crate::ir::{EdgeLabel, NodeKind};

/// Records a history read may rebuild unless `--history-budget` says
/// otherwise: about what a 15 GB machine holds with room for the lane.
pub(crate) const DEFAULT_HISTORY_BUDGET: usize = 1_000_000;

/// The global history-window flags of `eg query`.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct HistoryWindowArgs {
    /// Rebuild only the newest N commits of each repository for a history
    /// read (history lanes, `--all-history`). Not for head-view lanes. Refused
    /// when it leaves out a commit the query names.
    #[arg(long, global = true, value_name = "N")]
    pub max_commits: Option<String>,
    /// Rebuild only commits committed at or after this RFC 3339 instant for
    /// a history read. Not for head-view lanes. Refused when it leaves out a
    /// commit the query names, or every commit.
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
        (Some(count), None) => Some((
            "max-commits",
            count,
            CommitFilter::Latest(positive("max-commits", count)?),
        )),
        (None, Some(since)) => Some((
            "commits-since",
            since,
            CommitFilter::Since(crate::history_delta::unix_seconds(since).ok_or_else(|| {
                invalid(
                    "commits-since",
                    format!("--commits-since must be an RFC 3339 instant, got {since:?}"),
                )
            })?),
        )),
        (None, None) => None,
    };
    let head = head_view_eligible(subcommand);
    if head {
        if let Some((flag, ..)) = window {
            return Err(HistoryWindowRefusal {
                code: "history_window_not_applicable",
                flag,
                message: format!(
                    "--{flag} narrows history reads (history lanes, --all-history); \
                     this lane reads the head view, which never rebuilds past commits"
                ),
            });
        }
        return Ok(HistoryRead {
            view: HistoryView::Head,
            budget: usize::MAX,
            window: None,
            over_budget_advice: "",
        });
    }
    let selector = commit_selector(subcommand);
    // A targeted lane reads exactly the commits it names, window or not: the
    // window check refuses a window that leaves one of them out.
    let targeted = selector.as_ref().filter(|_| is_targeted(subcommand));
    let over_budget_advice = match targeted {
        None => OVER_BUDGET_WINDOW,
        Some(CommitSelector::Commit(_)) => "raise --history-budget",
        Some(CommitSelector::AsOf(_)) => {
            "pin one commit with --at <sha>, or raise --history-budget"
        }
        Some(CommitSelector::Range { .. }) => "compare a shorter range, or raise --history-budget",
    };
    let commits = targeted
        .map(targeted_commits)
        .or_else(|| window.as_ref().map(|(_, _, commits)| commits.clone()))
        .unwrap_or(CommitFilter::All);
    let targeted = targeted.is_some();
    let window = window.map(|(flag, value, commits)| WindowCheck {
        commits,
        flag,
        value: value.trim().to_owned(),
        selector,
        repo: repo_selector(subcommand).cloned(),
        targeted,
    });
    Ok(HistoryRead {
        view: HistoryView::Window(HistoryWindow {
            commits,
            classes: lane_classes(subcommand),
        }),
        budget,
        window,
        over_budget_advice,
    })
}

/// What to do about an over-budget read that a window can narrow.
const OVER_BUDGET_WINDOW: &str =
    "narrow it with --max-commits <N> or --commits-since <RFC 3339>, or raise --history-budget";

/// A commit prefix a stored SHA can start with: 1 to 64 hex digits (SHA-256
/// repositories have 64). Anything else (a ref name, a typo) names no stored
/// commit, so the lane reads every commit and reports it.
fn commit_prefix(value: &str) -> Option<String> {
    let value = value.trim();
    ((1..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

/// The filter that rebuilds only the commits `selector` names.
fn targeted_commits(selector: &CommitSelector) -> CommitFilter {
    match selector {
        CommitSelector::Commit(prefix) => CommitFilter::Pinned(vec![prefix.clone()]),
        CommitSelector::AsOf(as_of) => CommitFilter::AsOf(*as_of),
        CommitSelector::Range { base, head } => CommitFilter::Range {
            base: base.clone(),
            head: head.clone(),
        },
    }
}

/// Whether a lane's answer needs only the commits its [`commit_selector`]
/// names. An allow-list: `resolve` compares the pinned span with the current
/// one, and `coupling`, `ownership`, `origin` and `who` walk the history
/// before their pin, so they read every commit.
const fn is_targeted(subcommand: &QuerySubcommand) -> bool {
    use QuerySubcommand as Q;
    matches!(
        subcommand,
        Q::Deltas { .. }
            | Q::PublicApiDeltas { .. }
            | Q::Symbol { .. }
            | Q::File { .. }
            | Q::TransitiveCallers { .. }
            | Q::TransitiveCallees { .. }
            | Q::Deps { .. }
            | Q::Path { .. }
            | Q::WhoConstructs { .. }
            | Q::Uses { .. }
            | Q::Tests { .. }
            | Q::Implementors { .. }
            | Q::Locate { .. }
            | Q::UnwrapExpect { .. }
            | Q::DebtMarkers { .. }
            | Q::RiskMarkers { .. }
            | Q::UnsafeSites { .. }
            | Q::Suppressions { .. }
            | Q::At { .. }
    )
}

/// The commits `subcommand` names, for every lane that takes a commit;
/// `None` when it names none, or names them badly (the lane reports that).
///
/// `bench`, `failure-hotspots`, `retirement` and `error-context` also take
/// `--as-of`, but there it bounds run, memory or log times, not commits.
fn commit_selector(subcommand: &QuerySubcommand) -> Option<CommitSelector> {
    use QuerySubcommand as Q;
    let range = |base: &str, head: &str| {
        Some(CommitSelector::Range {
            base: commit_prefix(base)?,
            head: commit_prefix(head)?,
        })
    };
    let pinned = |at: Option<&String>, as_of: Option<&String>| match (at, as_of) {
        (Some(at), None) => commit_prefix(at).map(CommitSelector::Commit),
        (None, Some(as_of)) => crate::history_delta::unix_seconds(as_of).map(CommitSelector::AsOf),
        _ => None,
    };
    match subcommand {
        Q::Deltas { base, head, .. }
        | Q::PublicApiDeltas { base, head, .. }
        | Q::Changes { base, head, .. }
        | Q::LogDeltas { base, head, .. } => range(base, head),
        Q::Coupling {
            base,
            head,
            at,
            as_of,
            ..
        } => match (base, head, at, as_of) {
            (Some(base), Some(head), None, None) => range(base, head),
            (None, None, at, as_of) => pinned(at.as_ref(), as_of.as_ref()),
            _ => None,
        },
        Q::Symbol { at, as_of, .. }
        | Q::Who { at, as_of, .. }
        | Q::File { at, as_of, .. }
        | Q::Diagram { at, as_of, .. }
        | Q::Ownership { at, as_of, .. }
        | Q::Origin { at, as_of, .. }
        | Q::Resolve { at, as_of, .. }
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
        | Q::Bench { at, .. }
        | Q::ErrorContext { at, .. }
        | Q::VerificationCoverage { at, .. }
        | Q::At { at, .. } => pinned(at.as_ref(), None),
        _ => None,
    }
}

/// The `--repo` selector of `subcommand`, so the window check looks at the
/// commits of the repository the lane is scoped to. No wildcard arm: a new
/// lane fails to compile until it is listed.
#[allow(clippy::too_many_lines)]
const fn repo_selector(subcommand: &QuerySubcommand) -> Option<&String> {
    use QuerySubcommand as Q;
    match subcommand {
        Q::Symbol { repo, .. }
        | Q::Symbols { repo, .. }
        | Q::Who { repo, .. }
        | Q::File { repo, .. }
        | Q::DriftReach { repo, .. }
        | Q::LoadBearing { repo, .. }
        | Q::Stability { repo, .. }
        | Q::NearClones { repo, .. }
        | Q::CloneDivergence { repo, .. }
        | Q::RenameSlips { repo, .. }
        | Q::Drift { repo, .. }
        | Q::Clones { repo, .. }
        | Q::Policy { repo, .. }
        | Q::BeliefTimeline { repo, .. }
        | Q::Changes { repo, .. }
        | Q::Failures { repo, .. }
        | Q::BlastRadius { repo, .. }
        | Q::ChangeImpact { repo, .. }
        | Q::TransitiveCallers { repo, .. }
        | Q::Tests { repo, .. }
        | Q::Diagram { repo, .. }
        | Q::TransitiveCallees { repo, .. }
        | Q::Deps { repo, .. }
        | Q::PublicApi { repo, .. }
        | Q::Unreferenced { repo, .. }
        | Q::Advisories { repo, .. }
        | Q::AdvisoryPaths { repo, .. }
        | Q::ManifestDeps { repo, .. }
        | Q::PublicApiDeltas { repo, .. }
        | Q::Undocumented { repo, .. }
        | Q::Implementors { repo, .. }
        | Q::ProducerDrift { repo, .. }
        | Q::Cycles { repo, .. }
        | Q::DeadCode { repo, .. }
        | Q::Orient { repo, .. }
        | Q::Deltas { repo, .. }
        | Q::LogDeltas { repo, .. }
        | Q::ErrorContext { repo, .. }
        | Q::HotPaths { repo, .. }
        | Q::ErrorOwners { repo, .. }
        | Q::Coupling { repo, .. }
        | Q::HiddenCoupling { repo, .. }
        | Q::UnwrapExpect { repo, .. }
        | Q::DebtMarkers { repo, .. }
        | Q::Diagnostics { repo, .. }
        | Q::RiskMarkers { repo, .. }
        | Q::DeprecatedSymbols { repo, .. }
        | Q::RedactionAudit { repo, .. }
        | Q::UnsafeSites { repo, .. }
        | Q::Lifeline { repo, .. }
        | Q::Ownership { repo, .. }
        | Q::Origin { repo, .. }
        | Q::At { repo, .. }
        | Q::Locate { repo, .. }
        | Q::Churn { repo, .. }
        | Q::Complexity { repo, .. }
        | Q::Conflicts { repo, .. }
        | Q::VerificationCoverage { repo, .. }
        | Q::VerificationFreshness { repo, .. }
        | Q::Recency { repo, .. }
        | Q::Hotspots { repo, .. }
        | Q::PanicReach { repo, .. }
        | Q::UnsafeReach { repo, .. }
        | Q::Path { repo, .. }
        | Q::WhoImports { repo, .. }
        | Q::WhoConstructs { repo, .. }
        | Q::BlindSpots { repo, .. }
        | Q::TrackRecord { repo, .. }
        | Q::Uses { repo, .. }
        | Q::Suppressions { repo, .. }
        | Q::Effects { repo, .. }
        | Q::Since { repo, .. } => repo.as_ref(),
        #[cfg(feature = "embeddings")]
        Q::Semantic { repo, .. }
        | Q::SemanticContext { repo, .. }
        | Q::SemanticMemory { repo, .. } => repo.as_ref(),
        #[cfg(feature = "embeddings")]
        Q::Similar { .. } => None,
        Q::Context { .. }
        | Q::Bench { .. }
        | Q::Task { .. }
        | Q::TaskReady { .. }
        | Q::TaskOverlap { .. }
        | Q::TaskEvidenceGate { .. }
        | Q::Candidates { .. }
        | Q::Audit { .. }
        | Q::Retirement { .. }
        | Q::Memory { .. }
        | Q::FailureHotspots { .. }
        | Q::EvidenceFreshness { .. }
        | Q::Subsystem { .. }
        | Q::EvidencePath { .. }
        | Q::TrustAudit { .. }
        | Q::Cost { .. }
        | Q::Sessions { .. }
        | Q::Session { .. }
        | Q::Lanes { .. }
        | Q::Resolve { .. }
        | Q::TaskList { .. } => None,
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
