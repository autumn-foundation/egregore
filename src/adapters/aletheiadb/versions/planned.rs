//! Reads only the versions that a view of the history shows.
//!
//! A view of the current code, or of a few commits, shows a small part of
//! the versions. What it shows follows from the lines alone: which commit
//! changed which record. So the read is planned from those, by the same code
//! that plans a read of a graph file ([`HistoryReadPlanner`]), and only the
//! versions in the plan are read from the store.

use super::super::{
    AdapterResult, EmbeddedAletheiaSink, PhysicalRead, parse_edge_label, parse_node_kind,
    read_back_error, required_str_property,
};
use super::{Entity, StoredCommit, read::HistorySlot};
use crate::history_delta::{
    CommitFilter, CommitSelector, HistoryReadPlanner, HistoryView, PlacedRecords, RecordKind,
    RepositoryCoverage, StoreReadPlan, UnreadRecord, WindowGap,
};
use crate::history_lines::{CommitNo, RecordNo};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind, SnapshotHead};
use std::collections::{BTreeSet, HashMap};

/// A stored record that is decoded already, or a version that is not.
#[derive(Debug)]
enum Entry {
    Read(Box<GraphRecord>),
    Unread(HistorySlot),
}

/// What a plan needs to know of a versioned record beside its ID.
#[derive(Debug, Clone)]
struct Shape {
    kind: RecordKind,
    /// The ends of a `CONTAINS` edge.
    contains: Option<(String, String)>,
}

/// A read of a store with versioned history, before any version is read.
///
/// It shows what [`EmbeddedAletheiaSink::read_all_records_with_view`] does.
#[allow(missing_debug_implementations)]
pub struct PlannedRead<'s> {
    sink: &'s EmbeddedAletheiaSink,
    view: HistoryView,
    planner: HistoryReadPlanner,
    entries: Vec<Entry>,
    shapes: HashMap<RecordNo, Shape>,
}

/// A [`PlannedRead`] that knows which records it shows.
#[allow(missing_debug_implementations)]
pub struct PlannedView<'s> {
    sink: &'s EmbeddedAletheiaSink,
    plan: StoreReadPlan,
    entries: Vec<Entry>,
}

impl EmbeddedAletheiaSink {
    /// Plans a read of the store under `view`. `None` when the store keeps no
    /// history as versions, or when an ingest that was cut off left a commit
    /// without its `Commit` node: its records are on no chain, and their
    /// order takes a read of all of them.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a node or edge.
    pub fn plan_read(&self, view: &HistoryView) -> AdapterResult<Option<PlannedRead<'_>>> {
        let is_whole = |commit: &StoredCommit| self.node_lookup.contains(&commit.record_id);
        if !self.has_versioned_history() || !self.history.commits.iter().all(is_whole) {
            return Ok(None);
        }
        let shows_changes = self.commits_that_show_changes(view)?;
        let mut read = PlannedRead {
            sink: self,
            view: view.clone(),
            planner: HistoryReadPlanner::default(),
            entries: Vec::new(),
            shapes: HashMap::new(),
        };
        self.walk_physical(
            None,
            false,
            |commit| {
                shows_changes
                    .as_ref()
                    .is_none_or(|all| all.contains(&commit))
            },
            &mut read,
        )?;
        Ok(Some(read))
    }

    /// The commits whose `CHANGED_IN` edges `view` can show; `None` for all.
    ///
    /// These edges are more than half of a history, and each is there at its
    /// own commit only. One of them has to stand for the others, because the
    /// order of a store read asks whether a commit has edges.
    fn commits_that_show_changes(
        &self,
        view: &HistoryView,
    ) -> AdapterResult<Option<BTreeSet<CommitNo>>> {
        let history = &self.history;
        Ok(match view {
            // The checked-out commit, and the last commit of each chain, which
            // stands for it when it is not here. A later commit retires them.
            HistoryView::Head => {
                let heads = self.stamped_heads()?;
                let followed: BTreeSet<CommitNo> = history
                    .commits
                    .iter()
                    .filter_map(|commit| commit.replayed_after)
                    .collect();
                let last = (0..)
                    .zip(&history.commits)
                    .filter(|(commit, stored)| {
                        !followed.contains(commit) || heads.contains(&*stored.sha)
                    })
                    .map(|(commit, _)| commit);
                Some(last.collect())
            }
            HistoryView::Window(window)
                if window
                    .classes
                    .is_some_and(|classes| !classes.edges.contains(&EdgeLabel::ChangedIn)) =>
            {
                Some(BTreeSet::new())
            }
            HistoryView::Window(_) | HistoryView::EveryCommit => None,
        })
    }

    /// The commits that the `Repository` nodes are stamped with.
    fn stamped_heads(&self) -> AdapterResult<BTreeSet<String>> {
        let mut heads = BTreeSet::new();
        for repository in self.stored_repository_ids()? {
            if let Some(record) = self.read_back(&repository)?
                && let Some(snapshot) = record.source_snapshot()
                && let SnapshotHead::Commit { sha } = &snapshot.head
            {
                heads.insert(sha.clone());
            }
        }
        Ok(heads)
    }

    /// The kind of a versioned record, and its ends if it is a containment.
    /// Both are part of its ID, so any version tells them.
    fn shape_of(&self, entity: Entity, id: &str) -> AdapterResult<Shape> {
        let unreadable = |error: ::aletheiadb::Error| read_back_error(id, error.to_string());
        match entity {
            Entity::Node(node) => {
                let node = self.view_node(node).map_err(unreadable)?;
                let kind = required_str_property(id, "kind", node.get_property("kind"))?;
                Ok(Shape {
                    kind: RecordKind::Node(parse_node_kind(id, &kind)?),
                    contains: None,
                })
            }
            Entity::Edge(edge) => {
                let edge = self.view_edge(edge).map_err(unreadable)?;
                let text = |key: &str| required_str_property(id, key, edge.get_property(key));
                let label = parse_edge_label(id, &text("label")?)?;
                Ok(Shape {
                    kind: RecordKind::Edge(label),
                    contains: (label == EdgeLabel::Contains)
                        .then(|| {
                            Ok::<_, crate::adapters::AdapterError>((
                                text("source_codegraph_id")?,
                                text("target_codegraph_id")?,
                            ))
                        })
                        .transpose()?,
                })
            }
        }
    }
}

impl PhysicalRead for PlannedRead<'_> {
    fn expect(&mut self, records: usize) {
        self.entries.reserve(records);
    }

    fn record(&mut self, record: GraphRecord) {
        self.planner.push(&record);
        self.entries.push(Entry::Read(Box::new(record)));
    }

    fn history(&mut self, slots: Vec<HistorySlot>) -> AdapterResult<()> {
        let history = &self.sink.history;
        for slot in slots {
            match slot {
                HistorySlot::ChangedIn(slot) => {
                    let edge = history.changed_in_at(slot).ok_or_else(|| {
                        read_back_error("CHANGED_IN", "a history commit is missing")
                    })?;
                    self.planner.push(&edge);
                }
                HistorySlot::Version { commit, record, .. } => {
                    let id = history.id(record);
                    if !self.shapes.contains_key(&record) {
                        let entity = history
                            .lines
                            .at(commit, record)
                            .and_then(|(writer, _)| history.entity(writer, record, 0))
                            .ok_or_else(|| read_back_error(id, "a history version is missing"))?;
                        let shape = self.sink.shape_of(entity, id)?;
                        self.shapes.insert(record, shape);
                    }
                    let shape = &self.shapes[&record];
                    self.planner.push_unread(&UnreadRecord {
                        id,
                        kind: shape.kind,
                        sha: &history.commit(commit).sha,
                        contains: shape
                            .contains
                            .as_ref()
                            .map(|(source, target)| (source.as_str(), target.as_str())),
                    });
                }
            }
            self.entries.push(Entry::Unread(slot));
        }
        Ok(())
    }
}

impl<'s> PlannedRead<'s> {
    /// [`crate::history_delta::window_gap`] over the store.
    #[must_use]
    pub fn window_gap(
        &self,
        window: &CommitFilter,
        selector: Option<&CommitSelector>,
        targeted: bool,
        repository: Option<&str>,
    ) -> Option<WindowGap> {
        self.planner
            .window_gap(window, selector, targeted, repository)
    }

    /// The `Repository` nodes and the tombstones of the store.
    #[must_use]
    pub fn repositories(&self) -> Vec<GraphRecord> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Read(record) => Some(&**record),
                Entry::Unread(_) => None,
            })
            .filter(|record| {
                matches!(
                    record,
                    GraphRecord::Tombstone { .. }
                        | GraphRecord::Node {
                            kind: NodeKind::Repository,
                            ..
                        }
                )
            })
            .cloned()
            .collect()
    }

    /// Works out what the read shows. `None` when that takes every record:
    /// two repositories share a commit.
    #[must_use]
    pub fn plan(self) -> Option<PlannedView<'s>> {
        Some(PlannedView {
            sink: self.sink,
            plan: self.planner.store_plan(&self.view)?,
            entries: self.entries,
        })
    }
}

impl PlannedView<'_> {
    /// The number of records that the read gives.
    #[must_use]
    pub fn emitted(&self) -> usize {
        self.plan.plan.emitted()
    }

    /// The number of versions that the read takes from the store.
    #[cfg(test)]
    pub(super) fn versions_read(&self) -> usize {
        self.entries
            .iter()
            .enumerate()
            .filter(|(index, entry)| {
                matches!(entry, Entry::Unread(HistorySlot::Version { .. }))
                    && self.plan.plan.keeps(*index)
            })
            .count()
    }

    /// What a window keeps of each repository's commits.
    #[must_use]
    pub fn window_coverage(&self) -> Option<&[RepositoryCoverage]> {
        self.plan.plan.window_coverage()
    }

    /// Reads the shown records, in store order.
    ///
    /// # Errors
    ///
    /// Returns an error when a version does not read, or is of a schema
    /// version that this build does not know.
    pub fn read(self) -> AdapterResult<Vec<GraphRecord>> {
        let placed = PlacedRecords::with_capacity(self.emitted());
        self.read_into(placed, |_| true)
    }

    /// [`Self::read`] of the records that are `wanted`, which must not look
    /// at `temporal`. How many those are shows only as they are read, so no
    /// room is taken for all that the view shows.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn read_wanted(
        self,
        wanted: impl Fn(&GraphRecord) -> bool,
    ) -> AdapterResult<Vec<GraphRecord>> {
        self.read_into(PlacedRecords::default(), wanted)
    }

    fn read_into(
        self,
        mut placed: PlacedRecords,
        wanted: impl Fn(&GraphRecord) -> bool,
    ) -> AdapterResult<Vec<GraphRecord>> {
        let plan = &self.plan.plan;
        for (index, entry) in self.entries.into_iter().enumerate() {
            if !plan.keeps(index) {
                continue;
            }
            let record = match entry {
                Entry::Read(record) => *record,
                Entry::Unread(slot) => self
                    .sink
                    .read_slot(slot)?
                    .map_err(|row| read_back_error(&row.id, row.version.to_string()))?,
            };
            if wanted(&record) {
                plan.place(index, record, &mut placed);
            }
        }
        Ok(self.plan.in_store_order(placed))
    }
}
