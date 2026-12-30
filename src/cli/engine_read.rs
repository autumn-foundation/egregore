//! What a lane of `eg query` reads from the new store (ADR
//! `the-database-is-the-engine`, step 6).
//!
//! `--data-dir` can name the old store or the new one. The new one gives a lane
//! only the records of its answer: [`crate::engine::records`] finds them
//! through the indexes and the links. A lane that is not in [`plan`] refuses
//! the new store. `docs/schema/lanes.md` has the list.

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
    /// These records when they have a symbol with this ID or name, and what is
    /// in its file. Every record when not: the answer then suggests names.
    Symbol(String),
    /// These records when the handle names a node in them. Every record when
    /// not, as for [`EngineRead::Symbol`].
    Resolved(String, Vec<Selector>),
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
/// new store yet: it needs records that [`records`] does not give, such as the
/// code at an earlier time or what agents wrote.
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
    if !reads_current_code(subcommand) {
        return None;
    }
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
        | Q::Orient { .. } => EngineRead::Whole,
        _ => return None,
    };
    Some(read)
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

/// Whether this use of a lane is about the code as it is now.
fn reads_current_code(subcommand: &QuerySubcommand) -> bool {
    match subcommand {
        // These two are not in the list of the history view.
        QuerySubcommand::Diagram { at, as_of, .. } => at.is_none() && as_of.is_none(),
        QuerySubcommand::ChangeImpact { all_history, .. } => !all_history,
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
        let whole = || Ok(records::read(store, &[Selector::Whole])?);
        match self {
            Self::Whole => whole(),
            Self::Changes(trees) => Ok(records::changes(store, trees)?),
            Self::Past(past) => {
                let (records, held) = records::past(store, past)?;
                if let Ok(mut slot) = HELD.lock() {
                    *slot = Some(held);
                }
                Ok(records)
            }
            Self::Only(selectors) => Ok(records::read(store, selectors)?),
            Self::Symbol(handle) => {
                let found = records::read(store, &[symbol_handle_selector(handle)])?;
                let paths = super::records::paths_of_symbol(&found, handle);
                if paths.is_empty() {
                    return whole();
                }
                let mut selectors = vec![symbol_handle_selector(handle)];
                selectors.extend(paths.into_iter().map(Selector::ByPath));
                Ok(records::read(store, &selectors)?)
            }
            Self::Resolved(handle, selectors) => {
                anyhow::ensure!(
                    !super::records::is_task_shaped(handle),
                    "{handle} names a task, and the new store gives this command only code yet: \
                     see docs/schema/lanes.md"
                );
                let found = records::read(store, selectors)?;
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
            Self::Symbol(handle) => symbol_handle_selector(handle),
            _ => Selector::Whole,
        };
        Ok(records::deleted(store, &[named])?)
    }
}
