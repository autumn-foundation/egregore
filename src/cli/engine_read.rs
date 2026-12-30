//! What a lane of `eg query` reads from the new store (ADR
//! `the-database-is-the-engine`, step 6).
//!
//! `--data-dir` can name the old store or the new one. The new one gives a lane
//! only the records of its answer: [`crate::engine::records`] finds them
//! through the indexes and the links. A lane that is not in [`plan`] refuses
//! the new store. `docs/schema/lanes.md` has the list.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};

use super::{QuerySubcommand, RetiredCode, head_view_eligible, symbol_handle_selector};
use crate::adapters::read_copy::{ReadCopyDir, copy_store_tree};
use crate::engine::records::{self, Past, Trees};
use crate::engine::store::{Store, ValidTime};
use crate::graph_index::Selector;
use crate::ir::{GraphRecord, NodeKind};
use crate::query::Held;

/// What a lane reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EngineRead {
    /// Every record: the answer is about the whole code.
    Whole,
    /// These records.
    Only(Vec<Selector>),
    /// The commits, and the files that each one changed.
    Changes(Trees),
    /// The commits, and code of the past.
    Past(Past),
    /// Every report, and this code.
    Reports(Beside),
    /// What another read names, in the code of this commit.
    At(Trees, Box<Self>),
    /// What another read names, in the code of each commit.
    AtEach(Box<Self>),
    /// These records when they have a symbol with this ID or name, and what is
    /// in its file. Every record when not: the answer then suggests names.
    Symbol(String),
    /// These records when the handle names a node in them. Every record when
    /// not, as for [`EngineRead::Symbol`].
    Resolved(String, Vec<Selector>),
}

/// The code that an answer about reports needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Beside {
    /// What the reports name.
    Named,
    /// All of it: the answer finds code by its place or by its name.
    Code,
    /// All of it as it was at a commit, and the commits.
    At(Trees),
    /// The commits and the files that each one changed.
    Changes,
}

static SELECTED: Mutex<Option<EngineRead>> = Mutex::new(None);
/// For which commits the records of this command stand, set by the load.
static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// For which commits the snapshots of this command stand. A scan has one for
/// each commit.
pub(super) fn held() -> Held {
    let held = HELD.lock().ok().and_then(|mut held| held.take());
    held.unwrap_or_default()
}

/// Keeps what this command reads from a new store.
/// The new store has no windows yet, so a command with one gets nothing.
pub(super) fn select(subcommand: &QuerySubcommand, windowed: bool) {
    if let Ok(mut selected) = SELECTED.lock() {
        *selected = plan(subcommand).filter(|_| !windowed);
    }
}

/// What this command reads from `data_dir`, when that is a new store and the
/// command can read one.
pub(super) fn selected(data_dir: &Path) -> Option<EngineRead> {
    if !Store::is_in(data_dir) {
        return None;
    }
    SELECTED.lock().ok()?.clone()
}

/// What a lane reads. `None` for a lane, or a use of it, that cannot read the
/// new store yet: it needs records that [`records`] does not give, such as what
/// agents wrote.
fn plan(subcommand: &QuerySubcommand) -> Option<EngineRead> {
    use QuerySubcommand as Q;
    match subcommand {
        Q::Churn { .. } | Q::Coupling { .. } | Q::HiddenCoupling { .. } => {
            return Some(EngineRead::Changes(Trees::Head));
        }
        Q::Ownership { at, as_of, .. } => {
            return Some(EngineRead::Changes(trees(at.as_ref(), as_of.as_ref())));
        }
        Q::Recency { .. } | Q::Hotspots { .. } | Q::CloneDivergence { .. } => {
            return Some(EngineRead::Past(Past::Versions));
        }
        Q::Lifeline { symbol, .. } => {
            return Some(EngineRead::Past(Past::Symbol(symbol.clone())));
        }
        // It gives the last version at that time, also of a deleted symbol, and
        // counts those before it.
        Q::Symbol {
            name,
            package: None,
            at: None,
            as_of: Some(_),
            tx_as_of: None,
            ..
        } => return Some(EngineRead::Past(Past::Symbol(name.clone()))),
        Q::Deltas { base, head, .. } => return Some(range(base, head, false)),
        Q::PublicApiDeltas {
            base,
            head,
            callers,
            ..
        } => return Some(range(base, head, *callers)),
        Q::Who {
            name, at, as_of, ..
        } => {
            let trees = trees(at.as_ref(), as_of.as_ref());
            return Some(EngineRead::Past(Past::Who(name.clone(), trees)));
        }
        _ => {}
    }
    if let Some(beside) = plan_reports(subcommand) {
        return Some(EngineRead::Reports(beside));
    }
    let read = plan_now(subcommand)?;
    if reads_current_code(subcommand) {
        return Some(read);
    }
    let read = Box::new(read);
    match moment(subcommand) {
        Moment::At(trees) => Some(EngineRead::At(trees, read)),
        Moment::Each => Some(EngineRead::AtEach(read)),
        Moment::Other => None,
    }
}

/// What a lane about the code reads of the code at one moment.
fn plan_now(subcommand: &QuerySubcommand) -> Option<EngineRead> {
    use QuerySubcommand as Q;
    let reach = |handle: &str, reach: Selector| {
        let selectors = vec![
            symbol_handle_selector(handle),
            Selector::ByPath(handle.to_owned()),
            reach,
        ];
        EngineRead::Resolved(handle.to_owned(), selectors)
    };
    let read = match subcommand {
        // A package can belong to two repositories, and only the whole code
        // says so.
        Q::Symbol {
            name,
            package: None,
            ..
        } => EngineRead::Symbol(name.clone()),
        Q::Deps { handle, .. } => {
            EngineRead::Resolved(handle.clone(), vec![symbol_handle_selector(handle)])
        }
        Q::TransitiveCallers { handle, .. } | Q::Tests { handle, .. } => {
            reach(handle, Selector::Callers(handle.clone()))
        }
        Q::TransitiveCallees { handle, .. } => reach(handle, Selector::Callees(handle.clone())),
        Q::ChangeImpact { handle, depth, .. } => {
            let (handle, depth) = (handle.clone(), *depth);
            let impact = Selector::Impact {
                handle: handle.clone(),
                depth,
            };
            EngineRead::Resolved(handle, vec![impact])
        }
        // The owner of an import is found from its file up, which only the
        // whole code has.
        Q::WhoImports { repo: None, .. } => {
            EngineRead::Only(vec![Selector::ByKind(NodeKind::Import.as_str().to_owned())])
        }
        Q::File { path, .. } => EngineRead::Only(vec![Selector::ByPath(path.clone())]),
        Q::At { location, .. } => match super::parse_file_line_location(location) {
            Ok((path, _)) => EngineRead::Only(vec![Selector::ByPath(path.to_owned())]),
            Err(_) => return None,
        },
        Q::Symbol { .. }
        | Q::Symbols { .. }
        | Q::WhoImports { .. }
        | Q::Implementors { .. }
        | Q::Uses { .. }
        | Q::Path { .. }
        | Q::Diagram { .. }
        | Q::WhoConstructs { .. }
        | Q::Cycles { .. }
        | Q::LoadBearing { .. }
        | Q::Stability { .. }
        | Q::Orient { .. }
        | Q::PublicApi { .. }
        | Q::Undocumented { .. }
        | Q::Unreferenced { .. }
        | Q::DeadCode { .. }
        | Q::DeprecatedSymbols { .. }
        | Q::Complexity { .. }
        | Q::Diagnostics { .. }
        | Q::BlindSpots { .. }
        | Q::RiskMarkers { .. }
        | Q::Suppressions { .. }
        | Q::UnsafeSites { .. }
        | Q::UnsafeReach { .. }
        | Q::PanicReach { .. }
        | Q::Effects { .. }
        | Q::AsyncBlocking(_)
        | Q::DroppedErrors(_)
        | Q::LockOrder(_)
        | Q::TestHazards { .. }
        | Q::HashOrder { .. }
        | Q::CallHabits { .. }
        | Q::UnwrapExpect { .. }
        | Q::DebtMarkers { .. }
        | Q::ManifestDeps { .. }
        | Q::Advisories { .. }
        | Q::AdvisoryPaths { .. }
        | Q::Clones { .. }
        | Q::NearClones { .. }
        | Q::RenameSlips { .. }
        | Q::StaleMentions { .. } => EngineRead::Whole,
        _ => return None,
    };
    Some(read)
}

/// What a lane that joins reports needs of the code. `None` for another lane,
/// and for a use that is about old code: that is not here yet.
fn plan_reports(subcommand: &QuerySubcommand) -> Option<Beside> {
    use QuerySubcommand as Q;
    match subcommand {
        Q::TaskReady { .. }
        | Q::TaskOverlap { .. }
        | Q::TaskEvidenceGate { .. }
        | Q::TaskList { .. }
        | Q::Candidates { .. }
        | Q::Policy { .. }
        | Q::Audit { .. }
        | Q::Retirement { .. }
        | Q::Memory { .. }
        | Q::BeliefTimeline { .. }
        | Q::Conflicts { .. }
        | Q::Sessions { .. }
        | Q::Session { .. }
        | Q::TrackRecord { .. }
        | Q::Cost { .. } => Some(Beside::Named),
        Q::Task {
            all_history: false, ..
        }
        | Q::Failures {
            all_history: false, ..
        }
        | Q::FailureHotspots { .. }
        | Q::Subsystem {
            all_history: false, ..
        }
        | Q::BlastRadius {
            range: None,
            all_history: false,
            ..
        }
        | Q::ErrorContext { at: None, .. }
        | Q::EvidencePath {
            all_history: false, ..
        }
        | Q::Context {
            all_history: false, ..
        }
        | Q::Locate {
            at: None,
            as_of: None,
            ..
        }
        | Q::Resolve {
            at: None,
            as_of: None,
            ..
        }
        | Q::TrustAudit { .. }
        | Q::RedactionAudit { .. }
        | Q::VerificationCoverage { at: None, .. }
        | Q::VerificationFreshness { .. } => Some(Beside::Code),
        Q::ErrorContext {
            at, as_of: None, ..
        }
        | Q::VerificationCoverage { at, .. } => Some(Beside::At(trees(at.as_ref(), None))),
        Q::Locate { at, as_of, .. } | Q::Resolve { at, as_of, .. } => {
            Some(Beside::At(trees(at.as_ref(), as_of.as_ref())))
        }
        // `--as-of` is about the time of the runs.
        Q::Bench { .. } | Q::LogDeltas { .. } => Some(Beside::Changes),
        _ => None,
    }
}

/// The commit that `--at` or `--as-of` names, or that of now.
fn trees(at: Option<&String>, as_of: Option<&String>) -> Trees {
    let until = |as_of: &String| {
        // The lane itself says what is wrong with another text.
        let time = chrono::DateTime::parse_from_rfc3339(as_of).ok()?;
        let time = ValidTime::from_micros(time.timestamp_micros());
        Some(Trees::Until(time))
    };
    let trees = at.cloned().map(Trees::Sha);
    let trees = trees.or_else(|| as_of.and_then(until));
    trees.unwrap_or(Trees::Head)
}

fn range(base: &str, head: &str, callers: bool) -> EngineRead {
    EngineRead::Past(Past::Range {
        base: base.to_owned(),
        head: head.to_owned(),
        callers,
    })
}

/// Which code a lane is about, when it is not that of now.
enum Moment {
    At(Trees),
    Each,
    /// What the store knew at a time: `--tx-as-of`.
    Other,
}

fn moment(subcommand: &QuerySubcommand) -> Moment {
    use QuerySubcommand as Q;
    let (at, as_of) = match subcommand {
        Q::Symbol {
            tx_as_of: Some(_), ..
        }
        | Q::File {
            tx_as_of: Some(_), ..
        } => return Moment::Other,
        Q::Symbol { at, as_of, .. }
        | Q::File { at, as_of, .. }
        | Q::Deps { at, as_of, .. }
        | Q::TransitiveCallers { at, as_of, .. }
        | Q::TransitiveCallees { at, as_of, .. }
        | Q::Tests { at, as_of, .. }
        | Q::Diagram { at, as_of, .. }
        | Q::Path { at, as_of, .. }
        | Q::WhoConstructs { at, as_of, .. }
        | Q::Implementors { at, as_of, .. }
        | Q::Uses { at, as_of, .. } => (at.as_ref(), as_of.as_ref()),
        Q::At { at, .. }
        | Q::RiskMarkers { at, .. }
        | Q::Suppressions { at, .. }
        | Q::UnsafeSites { at, .. }
        | Q::UnwrapExpect { at, .. }
        | Q::DebtMarkers { at, .. } => (at.as_ref(), None),
        // The others have `--all-history` only.
        _ => (None, None),
    };
    if at.is_none() && as_of.is_none() {
        Moment::Each
    } else {
        Moment::At(trees(at, as_of))
    }
}

/// Whether this use of a lane is about the code as it is now.
fn reads_current_code(subcommand: &QuerySubcommand) -> bool {
    match subcommand {
        // These are not in the list of the history view.
        QuerySubcommand::Diagram { at, as_of, .. } => at.is_none() && as_of.is_none(),
        QuerySubcommand::ChangeImpact { all_history, .. }
        | QuerySubcommand::NearClones { all_history, .. }
        | QuerySubcommand::RenameSlips { all_history, .. } => !all_history,
        QuerySubcommand::Complexity { .. }
        | QuerySubcommand::UnsafeReach { .. }
        | QuerySubcommand::PanicReach { .. }
        | QuerySubcommand::Advisories { .. }
        | QuerySubcommand::AdvisoryPaths { .. } => true,
        _ => head_view_eligible(subcommand),
    }
}

impl EngineRead {
    /// Reads from a private copy of the store, so the store does not change.
    pub(super) fn load(
        &self,
        data_dir: &Path,
        want_retired: bool,
    ) -> Result<(Vec<GraphRecord>, RetiredCode)> {
        let copy =
            ReadCopyDir::claim(data_dir).context("failed to create a temporary store copy")?;
        let root = copy.path().join("store");
        copy_store_tree(data_dir, &root)
            .with_context(|| format!("failed to copy store {}", data_dir.display()))?;
        let store = Store::open_copy(&root)
            .with_context(|| format!("failed to open store {}", data_dir.display()))?;
        let mut records = self.read(&store)?;
        if !want_retired {
            return Ok((records, RetiredCode::default()));
        }
        let deleted = self.deleted(&store)?;
        records.extend(deleted.tombstones);
        let retired = RetiredCode {
            nodes: deleted.nodes,
            parents: deleted.parents,
            commits: deleted.commits,
        };
        Ok((records, retired))
    }

    fn read(&self, store: &Store) -> Result<Vec<GraphRecord>> {
        match self {
            Self::At(trees, read) => {
                read.from(&|selectors| Ok(records::at(store, trees, selectors)?))
            }
            Self::AtEach(read) => {
                let budget = super::records::history_budget();
                read.from(&|selectors| {
                    let found = records::at_each(store, selectors, budget)?;
                    found.map_or_else(|| Err(super::records::over_budget()), Ok)
                })
            }
            Self::Changes(trees) => Ok(records::changes(store, trees)?),
            Self::Reports(beside) => reports(store, beside),
            Self::Past(past) => {
                let (records, held) = records::past(store, past)?;
                if let Ok(mut slot) = HELD.lock() {
                    *slot = Some(held);
                }
                Ok(records)
            }
            _ => self.from(&|selectors| Ok(records::read(store, selectors)?)),
        }
    }

    /// Reads code with `get`, which gives the records that selectors name.
    fn from(
        &self,
        get: &dyn Fn(&[Selector]) -> Result<Vec<GraphRecord>>,
    ) -> Result<Vec<GraphRecord>> {
        let whole = || get(&[Selector::Whole]);
        match self {
            // The others have no code of one moment.
            Self::Whole | Self::Changes(_) | Self::Past(_) | Self::Reports(_) => whole(),
            Self::At(_, read) | Self::AtEach(read) => read.from(get),
            Self::Only(selectors) => get(selectors),
            Self::Symbol(handle) => {
                let found = get(&[symbol_handle_selector(handle)])?;
                let paths = super::records::paths_of_symbol(&found, handle);
                if paths.is_empty() {
                    return whole();
                }
                let mut selectors = vec![symbol_handle_selector(handle)];
                selectors.extend(paths.into_iter().map(Selector::ByPath));
                get(&selectors)
            }
            Self::Resolved(handle, selectors) => {
                anyhow::ensure!(
                    !super::records::is_task_shaped(handle),
                    "{handle} names a task, and the new store gives this command only code yet: \
                     see docs/schema/lanes.md"
                );
                let found = get(selectors)?;
                if super::records::resolves(&found, handle) {
                    Ok(found)
                } else {
                    whole()
                }
            }
        }
    }

    /// The deleted code that the answer can name.
    fn deleted(&self, store: &Store) -> Result<records::Deleted> {
        let named = match self {
            // The code of a commit has what was deleted later.
            Self::At(..) | Self::AtEach(_) => return Ok(records::Deleted::default()),
            Self::Symbol(handle) => symbol_handle_selector(handle),
            _ => Selector::Whole,
        };
        Ok(records::deleted(store, &[named])?)
    }
}

/// Every report, and the code that goes with them.
fn reports(store: &Store, beside: &Beside) -> Result<Vec<GraphRecord>> {
    let records::Reports {
        mut records,
        unkept,
    } = records::reports(store)?;
    if unkept > 0 {
        eprintln!(
            "{unkept} reports came from an older eg, and this command cannot read them: \
             send them again"
        );
    }
    let code = match beside {
        Beside::Code => records::read(store, &[Selector::Whole])?,
        Beside::At(trees) => records::at(store, trees, &[Selector::Whole])?,
        Beside::Changes => records::changes(store, &Trees::Head)?,
        Beside::Named => {
            let named = named_code(&records);
            let named: Vec<Selector> = named.into_iter().map(Selector::ById).collect();
            records::read(store, &named)?
        }
    };
    // A feed can name the repository of its records itself.
    let known: HashSet<String> = code.iter().map(|record| record.id().to_owned()).collect();
    records.retain(|record| !known.contains(record.id()));
    records.extend(code);
    Ok(records)
}

/// The record IDs of the code that reports name.
fn named_code(reports: &[GraphRecord]) -> BTreeSet<String> {
    let mut named = BTreeSet::new();
    let mut name = |id: &str| {
        if id.starts_with("codegraph:") {
            named.insert(id.to_owned());
        }
    };
    for record in reports {
        match record {
            GraphRecord::Edge { source, target, .. } => {
                name(source);
                name(target);
            }
            GraphRecord::Node { evidence_links, .. } => {
                let targets = evidence_links.iter().flatten();
                targets
                    .filter_map(|link| link.target_record_id.as_deref())
                    .for_each(&mut name);
            }
            GraphRecord::Tombstone { .. } => {}
        }
    }
    named
}
