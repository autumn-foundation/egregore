//! What a lane of `eg query` reads from the new store (ADR
//! `the-database-is-the-engine`, step 6).
//!
//! `--data-dir` can name the old store or the new one. The new one gives a lane
//! only the records of its answer: [`crate::engine::records`] finds them
//! through the indexes and the links. A lane that is not in [`plan_code`] refuses
//! the new store. `docs/schema/lanes.md` has the list.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};

use super::{QuerySubcommand, RetiredCode, head_view_eligible, symbol_handle_selector};
use crate::adapters::evidence_edges::missing_inline_evidence_edges;
use crate::adapters::read_copy::{ReadCopyDir, copy_store_tree};
use crate::current_view::SpanPins;
use crate::engine::records::{self, Cited, Past, Trees, Window};
use crate::engine::store::{Store, ValidTime};
use crate::graph_index::Selector;
use crate::ir::{EdgeLabel, GraphRecord, NodeKind};
use crate::log_resolve::resolve_frames;
use crate::query::{DRIFT_THRESHOLD, Held};

/// What a lane reads.
#[derive(Debug, Clone, PartialEq)]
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
    /// The code and the reports, each link with what read its file.
    Produced,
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
    /// The changes of meaning that moved a vector so far or more, and what
    /// changed.
    Drifts(f64),
    /// What another read gives, and the changes of meaning in it.
    WithDrifts(f64, Box<Self>),
}

/// The code that an answer about reports needs.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Beside {
    /// What the reports name.
    Named,
    /// All of it: the answer finds code by its place or by its name.
    Code,
    /// All of it as it was at a commit, and the commits.
    At(Trees),
    /// The commits and the files that each one changed.
    Changes,
    /// The commits, the files that each one changed, and all the code.
    Whole,
    /// The commits, and code of the past.
    Past(Past),
    /// As [`Self::Past`], with each place of the code that claims cite.
    Cited,
    /// All of the code at a commit, and at each commit what the frames of
    /// errors name.
    Frames(Trees),
    /// All of the code, and what the spans of an older build ran.
    Builds,
    /// As [`Self::Builds`], and the symbols that differ between two commits.
    Range(String, String),
    /// What this read names, in the code of each commit.
    Each(Box<EngineRead>),
}

static SELECTED: Mutex<Option<EngineRead>> = Mutex::new(None);
/// For which commits the records of this command stand, set by the load.
static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// Whether the store of this command has the commit of its code, set by the load.
static HAS_COMMIT: AtomicBool = AtomicBool::new(false);

/// Whether the store of this command has no vectors, or not all of them yet.
/// Set by a load that asks for drifts.
static NO_VECTORS: AtomicBool = AtomicBool::new(false);

/// Whether this command asked a store for drifts that has no vectors to
/// compare. An answer without drifts then says nothing about the code.
pub(super) fn has_no_vectors() -> bool {
    NO_VECTORS.load(Ordering::Relaxed)
}

/// Whether this command reads a store that has the commit of its code. The
/// records do not say it when they all come from files with edits.
pub(super) fn has_commit() -> bool {
    HAS_COMMIT.load(Ordering::Relaxed)
}

/// For which commits the snapshots of this command stand. A scan has one for
/// each commit.
pub(super) fn held() -> Held {
    let held = HELD.lock().ok().and_then(|mut held| held.take());
    held.unwrap_or_default()
}

/// Keeps what this command reads from a new store.
pub(super) fn select(subcommand: &QuerySubcommand) {
    if let Ok(mut selected) = SELECTED.lock() {
        *selected = plan(subcommand);
    }
}

/// Lets this command read all that a new store holds: the commits, the code and
/// the reports. This is for a command that only reads.
pub(super) fn select_all() {
    if let Ok(mut selected) = SELECTED.lock() {
        *selected = Some(EngineRead::Reports(Beside::Whole));
    }
}

/// Lets this command read every report, and all of the code at one moment: now,
/// at a commit or at a time.
pub(super) fn select_reports(at: Option<&str>, as_of: Option<&str>) {
    let beside = if at.is_some() || as_of.is_some() {
        let (at, as_of) = (at.map(str::to_owned), as_of.map(str::to_owned));
        Beside::Frames(trees(at.as_ref(), as_of.as_ref()))
    } else {
        Beside::Code
    };
    if let Ok(mut selected) = SELECTED.lock() {
        *selected = Some(EngineRead::Reports(beside));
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

/// The changes of meaning in a store. None when it has no vectors, and then
/// [`has_no_vectors`] says so.
fn drifts(store: &Store, least: f64, only: Option<&[String]>) -> Result<records::Drifts> {
    let found = records::drifts(store, least, only)?;
    NO_VECTORS.store(found.is_none(), Ordering::Relaxed);
    Ok(found.unwrap_or_default())
}

/// What a lane reads, with the changes of meaning for a lane that has a place
/// for them.
fn plan(subcommand: &QuerySubcommand) -> Option<EngineRead> {
    use QuerySubcommand as Q;
    let read = plan_code(subcommand)?;
    Some(match subcommand {
        Q::Context { .. }
        | Q::Subsystem { .. }
        | Q::Deltas { .. }
        | Q::Changes { .. }
        | Q::Lifeline { .. } => EngineRead::WithDrifts(DRIFT_THRESHOLD, Box::new(read)),
        _ => read,
    })
}

/// What a lane reads. `None` for a lane, or a use of it, that cannot read the
/// new store yet: it needs records that [`records`] does not give, such as what
/// agents wrote.
fn plan_code(subcommand: &QuerySubcommand) -> Option<EngineRead> {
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
        Q::ProducerDrift { .. } => return Some(EngineRead::Produced),
        Q::Drift { threshold, .. } => {
            return Some(EngineRead::Drifts(threshold.unwrap_or(DRIFT_THRESHOLD)));
        }
        Q::DriftReach { threshold, .. } => {
            let least = threshold.unwrap_or(DRIFT_THRESHOLD);
            return Some(EngineRead::WithDrifts(least, Box::new(EngineRead::Whole)));
        }
        Q::Symbol {
            name,
            tx_as_of: Some(_),
            ..
        } => return Some(EngineRead::Past(Past::Learned(name.clone()))),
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
    if let EngineRead::Resolved(handle, _) = &read
        && super::records::is_task_shaped(handle)
    {
        // The task says which code it is about.
        let beside = match moment(subcommand) {
            _ if reads_current_code(subcommand) => Beside::Code,
            Moment::At(trees) => Beside::At(trees),
            Moment::Each => Beside::Each(Box::new(EngineRead::Whole)),
            Moment::Other => return None,
        };
        return Some(EngineRead::Reports(beside));
    }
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
        | Q::RiskMarkers { .. }
        | Q::Suppressions { .. }
        | Q::UnsafeSites { .. }
        | Q::UnsafeReach { .. }
        | Q::PanicReach { .. }
        | Q::Effects { .. }
        | Q::AsyncBlocking(_)
        | Q::DroppedErrors(_)
        | Q::LockOrder(_)
        | Q::WhoMatches(_)
        | Q::SwappedArgs(_)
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
        | Q::BlindSpots { .. }
        // The code that they ask about can be code that no report names.
        | Q::BeliefTimeline { .. }
        | Q::Conflicts { .. }
        | Q::Subsystem {
            all_history: false, ..
        }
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
        // `--as-of` is about the time of the errors.
        Q::ErrorContext { at, .. } => Some(Beside::Frames(trees(at.as_ref(), None))),
        Q::VerificationCoverage { at, .. } => Some(Beside::At(trees(at.as_ref(), None))),
        Q::Locate { at, as_of, .. } | Q::Resolve { at, as_of, .. } => {
            Some(Beside::At(trees(at.as_ref(), as_of.as_ref())))
        }
        // `--as-of` is about the time of the runs.
        Q::Bench { .. } => Some(Beside::Changes),
        Q::LogDeltas { .. } => Some(Beside::Frames(Trees::Head)),
        // The code has no time of writing, so `since` gives reports.
        Q::ErrorOwners { .. } | Q::Since { .. } => Some(Beside::Whole),
        Q::HotPaths { .. }
        | Q::BlastRadius {
            range: None,
            all_history: false,
            ..
        } => Some(Beside::Builds),
        Q::BlastRadius {
            range: Some(range),
            all_history: false,
            ..
        } => {
            let (base, head) = range.split_once("..").unwrap_or((range, range));
            Some(Beside::Range(base.to_owned(), head.to_owned()))
        }
        Q::Context { name, .. } => Some(Beside::Each(Box::new(EngineRead::Symbol(name.clone())))),
        Q::Task { .. }
        | Q::Failures { .. }
        | Q::Subsystem { .. }
        | Q::EvidencePath { .. }
        | Q::BlastRadius { .. } => Some(Beside::Each(Box::new(EngineRead::Whole))),
        Q::EvidenceFreshness { .. } => Some(Beside::Cited),
        Q::Origin { symbol, .. } => Some(Beside::Past(Past::Symbol(symbol.clone()))),
        Q::Changes { base, head, .. } => Some(Beside::Past(Past::Steps {
            base: base.clone(),
            head: head.clone(),
        })),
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
        let store = open_to_read(data_dir)?;
        HAS_COMMIT.store(records::has_commit(&store)?, Ordering::Relaxed);
        let mut records = self.read(&store)?;
        if !want_retired {
            return Ok((records, RetiredCode::default()));
        }
        let deleted = self.deleted(&store)?;
        records.extend(deleted.tombstones);
        let retired = RetiredCode {
            nodes: deleted.nodes,
            parents: deleted.parents,
            deletions: deleted.deletions,
        };
        Ok((records, retired))
    }

    /// Its records of an open store.
    pub(super) fn records(&self, store: &Store) -> Result<Vec<GraphRecord>> {
        self.read(store)
    }

    fn read(&self, store: &Store) -> Result<Vec<GraphRecord>> {
        let window = super::records::windowed_commits(|| Ok(records::commits(store)?))?;
        self.read_in(store, window.as_ref())
    }

    /// Reads the commits of a window only.
    fn read_in(&self, store: &Store, window: Window<'_>) -> Result<Vec<GraphRecord>> {
        match self {
            Self::At(trees, read) => {
                read.from(&|selectors| Ok(records::at(store, trees, selectors)?))
            }
            Self::AtEach(read) => {
                let budget = super::records::history_budget();
                read.from(&|selectors| {
                    let found = records::at_each(store, selectors, budget, window)?;
                    found.map_or_else(|| Err(super::records::over_budget()), Ok)
                })
            }
            Self::Changes(trees) => Ok(records::changes(store, trees, window)?),
            Self::Reports(beside) => reports(store, beside, window),
            Self::Produced => Ok(produced(reports(store, &Beside::Code, window)?)),
            Self::Past(past) => {
                let (records, held) = records::past(store, past, window)?;
                keep_held(held);
                Ok(records)
            }
            Self::Drifts(least) => {
                let found = drifts(store, *least, None)?;
                Ok([found.owners, found.records, found.targets].concat())
            }
            Self::WithDrifts(least, read) => {
                let mut records = read.read_in(store, window)?;
                let only = read.symbols_of(&records);
                let found = drifts(store, *least, only.as_deref())?;
                // A deleted symbol has no owner in the code of now.
                if matches!(**read, Self::Whole) {
                    let edges = found.owners.into_iter();
                    records.extend(edges.filter(|one| matches!(one, GraphRecord::Edge { .. })));
                }
                records.extend(found.records);
                Ok(records)
            }
            _ => self.from(&|selectors| Ok(records::read(store, selectors)?)),
        }
    }

    /// The record IDs of the symbols that an answer about one symbol is about.
    /// `None` for another answer.
    fn symbols_of(&self, records: &[GraphRecord]) -> Option<Vec<String>> {
        let handle = match self {
            Self::Reports(Beside::Each(read)) => match &**read {
                Self::Symbol(handle) => handle,
                _ => return None,
            },
            Self::Past(Past::Symbol(handle)) => handle,
            _ => return None,
        };
        let own = records.iter().filter_map(|record| match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::Symbol,
                name,
                ..
            } if id == handle || name.as_ref() == Some(handle) => Some(id.clone()),
            _ => None,
        });
        // Each commit has the symbol again.
        let own: BTreeSet<String> = own.collect();
        Some(own.into_iter().collect())
    }

    /// Reads code with `get`, which gives the records that selectors name.
    fn from(
        &self,
        get: &dyn Fn(&[Selector]) -> Result<Vec<GraphRecord>>,
    ) -> Result<Vec<GraphRecord>> {
        let whole = || get(&[Selector::Whole]);
        match self {
            // The others have no code of one moment.
            Self::Whole
            | Self::Produced
            | Self::Changes(_)
            | Self::Past(_)
            | Self::Reports(_)
            | Self::Drifts(_)
            | Self::WithDrifts(..) => whole(),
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
            Self::WithDrifts(_, read) => return read.deleted(store),
            _ => Selector::Whole,
        };
        Ok(records::deleted(store, &[named])?)
    }
}

/// A new store that this command only reads. Another process can have it open,
/// so this is a copy, which goes when it is dropped.
pub(super) struct ReadStore {
    store: Store,
    _copy: ReadCopyDir,
}

impl std::ops::Deref for ReadStore {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

/// Opens a copy of a new store.
pub(super) fn open_to_read(data_dir: &Path) -> Result<ReadStore> {
    let copy = ReadCopyDir::claim(data_dir).context("failed to create a temporary store copy")?;
    let root = copy.path().join("store");
    copy_store_tree(data_dir, &root)
        .with_context(|| format!("failed to copy store {}", data_dir.display()))?;
    let store = Store::open_copy(&root)
        .map_err(|error| super::engine_write::open_error(data_dir, error))?;
    Ok(ReadStore { store, _copy: copy })
}

/// Every report, and the code that goes with them.
pub(super) fn reports(
    store: &Store,
    beside: &Beside,
    window: Window<'_>,
) -> Result<Vec<GraphRecord>> {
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
        Beside::Changes => records::changes(store, &Trees::Head, window)?,
        Beside::Whole => {
            let mut code = records::changes(store, &Trees::Head, window)?;
            code.extend(records::read(store, &[Selector::Whole])?);
            code
        }
        Beside::Past(past) => past_and_changes(store, past, window)?,
        Beside::Cited => {
            let past = Past::Cited(cited_code(&records));
            let mut code = past_and_changes(store, &past, window)?;
            // The file of now says less than that of a commit, so a claim would
            // see a change between the two.
            let files = code.iter().filter(|record| is_file(record)).map(version);
            let dated: HashSet<String> = files
                .filter_map(|(id, commit)| commit.map(|_| id))
                .collect();
            code.retain(|r| !is_file(r) || version(r).1.is_some() || !dated.contains(r.id()));
            code
        }
        Beside::Frames(trees) => frames(store, &records, trees, window)?,
        Beside::Builds => {
            let (mut code, now) = builds(store, &records, window)?;
            code.extend(now);
            code
        }
        Beside::Range(base, head) => changed_between(store, &records, base, head)?,
        Beside::Each(read) => EngineRead::AtEach(read.clone()).read_in(store, window)?,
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
    let links = links_of_claims(&records);
    records.extend(links);
    Ok(records)
}

/// The edge of each evidence link whose target is in `records` (issue #907).
///
/// The store has such a link as a field of its report, and the lanes that walk
/// edges need the edge too. A link to something that is not there stays in the
/// report only, and an edge that somebody forgot does not come back.
///
/// The commit of a link stays in the report: it says at which commit the claim
/// saw the code, and is no version of the edge. An edge with that commit would
/// go from each answer about the code of now.
fn links_of_claims(records: &[GraphRecord]) -> Vec<GraphRecord> {
    let mut links = missing_inline_evidence_edges(records, &|_| false);
    if links.is_empty() {
        return links;
    }
    let mut nodes: HashSet<&str> = HashSet::new();
    let mut gone: HashSet<&str> = HashSet::new();
    for record in records {
        match record {
            GraphRecord::Node { id, .. } => {
                nodes.insert(id);
            }
            GraphRecord::Tombstone { deleted_id, .. } => {
                gone.insert(deleted_id);
            }
            GraphRecord::Edge { .. } => {}
        }
    }
    links.retain(|link| {
        matches!(link, GraphRecord::Edge { id, target, .. }
            if nodes.contains(target.as_str()) && !gone.contains(id.as_str()))
    });
    for link in &mut links {
        if let GraphRecord::Edge { temporal, .. } = link {
            *temporal = None;
        }
    }
    links
}

/// Code of the past, and every commit with the files that it changed.
fn past_and_changes(store: &Store, past: &Past, window: Window<'_>) -> Result<Vec<GraphRecord>> {
    let (code, held) = records::past(store, past, window)?;
    keep_held(held);
    // Both have the commits, and only this one has those of a merge.
    let mut all = records::changes(store, &Trees::Head, window)?;
    let files: HashSet<_> = code.iter().filter(|r| is_file(r)).map(version).collect();
    all.retain(|record| !is_file(record) || !files.contains(&version(record)));
    let known: HashSet<(String, Option<String>)> = all.iter().map(version).collect();
    all.extend(code.into_iter().filter(|r| !known.contains(&version(r))));
    Ok(all)
}

/// Says for each link of the code what read the file that it comes from. The
/// store says it for a file, and the records of the nodes have it.
fn produced(mut records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    let of_node = |record: &GraphRecord| match record {
        GraphRecord::Node {
            id,
            producer: Some(producer),
            ..
        } => Some((id.clone(), producer.clone())),
        _ => None,
    };
    let producers: HashMap<_, _> = records.iter().filter_map(of_node).collect();
    for record in &mut records {
        if let GraphRecord::Edge {
            source,
            target,
            producer: own @ None,
            ..
        } = record
        {
            // The link from a repository to a file comes from the file.
            let found = producers.get(&*source).or_else(|| producers.get(&*target));
            *own = found.cloned();
        }
    }
    records
}

fn keep_held(held: Held) {
    if let Ok(mut slot) = HELD.lock() {
        *slot = Some(held);
    }
}

/// What differs between two commits, before and with the code of now.
fn changed_between(
    store: &Store,
    reports: &[GraphRecord],
    base: &str,
    head: &str,
) -> Result<Vec<GraphRecord>> {
    let range = Past::Range {
        base: base.to_owned(),
        head: head.to_owned(),
        callers: false,
    };
    let (between, stands) = records::past(store, &range, None)?;
    keep_held(stands);
    let known: HashSet<_> = between.iter().map(version).collect();
    let (older, now) = builds(store, reports, None)?;
    let mut all = with_whole_files(store, older)?;
    all.retain(|record| !known.contains(&version(record)));
    // A link of now comes last, a file or symbol of the range stays.
    let links: HashSet<_> = now.iter().filter(|r| is_edge(r)).map(version).collect();
    all.extend(between.into_iter().filter(|r| !links.contains(&version(r))));
    let is_new = |r: &GraphRecord| is_edge(r) || !known.contains(&version(r));
    all.extend(now.into_iter().filter(is_new));
    Ok(all)
}

const fn is_edge(record: &GraphRecord) -> bool {
    matches!(record, GraphRecord::Edge { .. })
}

const fn is_file(record: &GraphRecord) -> bool {
    matches!(
        record,
        GraphRecord::Node {
            kind: NodeKind::File,
            ..
        }
    )
}

/// `code`, with each file of an older commit as a range has it. A range
/// compares files by all that they hold, and the code of one commit says less.
fn with_whole_files(store: &Store, mut code: Vec<GraphRecord>) -> Result<Vec<GraphRecord>> {
    let files = code.iter().filter(|record| is_file(record));
    let older: BTreeSet<String> = files.map(|file| file.id().to_owned()).collect();
    let (whole, _) = records::past(store, &Past::Named(older), None)?;
    let whole = whole.into_iter().filter(is_file);
    let mut whole: HashMap<_, _> = whole.map(|file| (version(&file), file)).collect();
    for record in code.iter_mut().filter(|record| is_file(record)) {
        if let Some(file) = whole.remove(&version(record)) {
            *record = file;
        }
    }
    Ok(code)
}

/// The commits, and all of the code at one of them. A repository without a
/// history has code of now too.
fn whole(store: &Store, trees: &Trees, window: Window<'_>) -> Result<Vec<GraphRecord>> {
    if !matches!(trees, Trees::Head) {
        return Ok(records::at(store, trees, &[Selector::Whole])?);
    }
    let mut code = records::read(store, &[Selector::Whole])?;
    let known: HashSet<String> = code.iter().map(|record| record.id().to_owned()).collect();
    let (commits, _) = records::past(store, &Past::Named(BTreeSet::new()), window)?;
    code.extend(commits.into_iter().filter(|r| !known.contains(r.id())));
    Ok(code)
}

/// The ID of a record and the commit that it is of.
fn version(record: &GraphRecord) -> (String, Option<String>) {
    let (GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. }) = record else {
        return (record.id().to_owned(), None);
    };
    let commit = temporal.as_ref().map(|at| at.git_commit.clone());
    (record.id().to_owned(), commit)
}

/// All of the code at a commit, the commits, and at each commit the code that
/// the frames of errors name, now and at that commit.
fn frames(
    store: &Store,
    reports: &[GraphRecord],
    trees: &Trees,
    window: Window<'_>,
) -> Result<Vec<GraphRecord>> {
    let mut code = whole(store, trees, window)?;
    let target = |record: &GraphRecord| match record {
        GraphRecord::Edge {
            label: EdgeLabel::FrameResolvesTo,
            target,
            ..
        } => Some(target.clone()),
        _ => None,
    };
    let mut named: BTreeSet<String> = reports.iter().filter_map(target).collect();
    if let Trees::Sha(prefix) = trees {
        let known: Vec<GraphRecord> = reports.iter().chain(&code).cloned().collect();
        let shas = known.iter().filter_map(|record| match record {
            GraphRecord::Node {
                kind: NodeKind::Commit,
                name: Some(sha),
                ..
            } => Some(sha),
            _ => None,
        });
        for sha in shas.filter(|sha| sha.starts_with(prefix.as_str())) {
            let found = resolve_frames(&known, Some(sha));
            named.extend(found.records.iter().filter_map(target));
        }
    }
    let (past, _) = records::past(store, &Past::Named(named), window)?;
    code.extend(past);
    Ok(code)
}

/// The code that spans name in the commit of their build, and the commits with
/// all of the code of now. The second part goes last, because the last version
/// speaks for an ID.
fn builds(
    store: &Store,
    reports: &[GraphRecord],
    window: Window<'_>,
) -> Result<(Vec<GraphRecord>, Vec<GraphRecord>)> {
    let code = whole(store, &Trees::Head, window)?;
    let known: Vec<GraphRecord> = reports.iter().chain(&code).cloned().collect();
    let mut older = Vec::new();
    if let Some(pins) = SpanPins::of(&known) {
        for (revision, selectors) in pins.selectors() {
            older.extend(records::at(store, &Trees::Sha(revision), &selectors)?);
        }
    }
    Ok((older, code))
}

/// The code that claims cite, and the commits at which they saw it.
fn cited_code(reports: &[GraphRecord]) -> Cited {
    let mut cited = Cited::default();
    for record in reports {
        match record {
            GraphRecord::Node {
                kind: NodeKind::Observation | NodeKind::Decision,
                evidence_links: Some(links),
                ..
            } => {
                for link in links
                    .iter()
                    .filter(|link| link.target_domain == "codegraph")
                {
                    let id = link.target_record_id.as_ref().filter(|id| !id.is_empty());
                    match (id, &link.target_repo_relative_path) {
                        (Some(id), _) => drop(cited.ids.insert(id.clone())),
                        (None, Some(path)) => drop(cited.paths.insert(path.clone())),
                        (None, None) => {}
                    }
                    let commits = [&link.as_of_commit, &link.target_git_commit];
                    cited.commits.extend(commits.into_iter().flatten().cloned());
                }
            }
            GraphRecord::Edge {
                label,
                target,
                temporal,
                ..
            } if label.is_evidence_link_label() && target.starts_with("codegraph:") => {
                cited.ids.insert(target.clone());
                let commit = temporal.as_ref().map(|at| at.git_commit.clone());
                cited.commits.extend(commit);
            }
            _ => {}
        }
    }
    cited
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
