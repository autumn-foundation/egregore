//! Gives the records of the ingested graph file back, and checks records
//! against the versions.

use super::super::{
    AdapterResult, EmbeddedAletheiaSink, neighborhood::Selection, read_back_error, shared_text,
};
use super::{ChangedInSlot, Entity, Part, refused};
use crate::adapters::{ExpectedRecordState, WriteOutcome, validate_adapter_record_version};
use crate::history_delta::{content_hash, is_replay_owned, sort_in_file_order};
use crate::history_lines::{CommitNo, RecordNo};
use crate::ir::{GraphRecord, HistoryDeltaPayload};
use crate::schema_version::{RecordVersion, UnknownSchemaVersion, is_known_record_version};
use ::aletheiadb::Timestamp;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

impl EmbeddedAletheiaSink {
    /// The transaction time of a read of the versions: the pin of this view,
    /// else now.
    pub(super) fn version_clock(&self) -> Timestamp {
        self.read_as_of.unwrap_or_else(::aletheiadb::time::now)
    }

    /// The record that `entity` holds at `at`, with no commit.
    pub(super) fn read_version(
        &self,
        id: &str,
        entity: Entity,
        at: Timestamp,
    ) -> AdapterResult<(RecordVersion, AdapterResult<GraphRecord>)> {
        let now = self.version_clock();
        let unreadable = |error: ::aletheiadb::Error| read_back_error(id, error.to_string());
        Ok(match entity {
            Entity::Node(node) => {
                let node = self
                    .db
                    .get_node_at_time(node, at, now)
                    .map_err(unreadable)?;
                (
                    Self::node_record_version_from_properties(&node, id, Some("node"))?,
                    Self::decode_node(id, &node),
                )
            }
            Entity::Edge(edge) => {
                let edge = self
                    .db
                    .get_edge_at_time(edge, at, now)
                    .map_err(unreadable)?;
                (
                    Self::edge_record_version_from_properties(&edge, id)?,
                    Self::decode_edge(id, &edge),
                )
            }
        })
    }

    /// What the tree record `record` is at `commit`, stamped with it. Hands
    /// a record of an unknown schema version to `unknown`.
    fn records_at(
        &self,
        commit: CommitNo,
        record: RecordNo,
        records: &mut Vec<GraphRecord>,
        unknown: &mut dyn FnMut(UnknownHistoryRecord),
    ) -> AdapterResult<()> {
        let members = self
            .history
            .lines
            .at(commit, record)
            .map_or(0, |(_, content)| content.members);
        for member in 0..members {
            match self.record_at(commit, record, member)? {
                Ok(stored) => records.push(stored),
                Err(row) => unknown(row),
            }
        }
        Ok(())
    }

    /// The tree record `id` at each commit that changed it, without those of
    /// an unknown schema version.
    pub(in crate::adapters::aletheiadb) fn history_observations(
        &self,
        id: &str,
    ) -> AdapterResult<Vec<GraphRecord>> {
        let mut records = Vec::new();
        if let Some(&number) = self.history.numbers.get(id) {
            for commit in self.history.observations(id) {
                self.records_at(commit, number, &mut records, &mut |_| {})?;
            }
        }
        Ok(records)
    }

    /// One member of [`Self::records_at`].
    fn record_at(
        &self,
        commit: CommitNo,
        record: RecordNo,
        member: u32,
    ) -> AdapterResult<Result<GraphRecord, UnknownHistoryRecord>> {
        let history = &self.history;
        let id = history.id(record);
        let missing = || read_back_error(id, "a history version is missing");
        let (writer, _) = history.lines.at(commit, record).ok_or_else(missing)?;
        let at = Timestamp::from(history.commit(writer).time);
        let entity = history.entity(writer, record, member).ok_or_else(missing)?;
        let (version, stored) = self.read_version(id, entity, at)?;
        let stored = stored.map(|mut stored| {
            history.commit(commit).stamp(&mut stored);
            stored
        });
        if is_known_record_version(&version) {
            return stored.map(Ok);
        }
        let raw_line = stored
            .ok()
            .and_then(|stored| serde_json::to_string(&stored).ok());
        Ok(Err(UnknownHistoryRecord {
            id: id.to_owned(),
            is_edge: matches!(entity, Entity::Edge(_)),
            version: UnknownSchemaVersion::new(version).with_raw_line(raw_line),
        }))
    }

    /// The records of `slots`, in the order of a graph file. Hands one of an
    /// unknown schema version to `unknown`.
    pub(in crate::adapters::aletheiadb) fn read_slots(
        &self,
        slots: Vec<HistorySlot>,
        unknown: &mut dyn FnMut(UnknownHistoryRecord),
    ) -> AdapterResult<Vec<GraphRecord>> {
        let mut records = Vec::with_capacity(slots.len());
        for slot in slots {
            match self.read_slot(slot)? {
                Ok(record) => records.push(record),
                Err(row) => unknown(row),
            }
        }
        sort_in_file_order(&mut records);
        Ok(records)
    }

    /// The record of `slot`, or its unknown schema version.
    pub(super) fn read_slot(
        &self,
        slot: HistorySlot,
    ) -> AdapterResult<Result<GraphRecord, UnknownHistoryRecord>> {
        match slot {
            HistorySlot::Version {
                commit,
                record,
                member,
            } => self.record_at(commit, record, member),
            HistorySlot::ChangedIn(slot) => self
                .history
                .changed_in_at(slot)
                .map(Ok)
                .ok_or_else(|| read_back_error("CHANGED_IN", "a history commit is missing")),
        }
    }

    /// The records of the ingested delta stream that are not stored as such:
    /// the tree records that each commit changed, and its `CHANGED_IN` edges.
    /// Each batch is one ingest, in the order of a graph file.
    ///
    /// # Errors
    ///
    /// Returns an error when a version does not read.
    pub(in crate::adapters::aletheiadb) fn history_records(
        &self,
        only: Option<&Selection>,
        left_out: &BTreeSet<String>,
    ) -> AdapterResult<HistoryRecords> {
        let mut read = HistoryRecords::default();
        for slots in self.history_slots(only, left_out, |_| true) {
            let mut unknown = |row| read.unknown.push(row);
            let nodes = self.read_slots(slots.nodes, &mut unknown)?;
            let edges = self.read_slots(slots.edges, &mut unknown)?;
            read.batches.push(HistoryBatch {
                batch: slots.batch,
                nodes,
                edges,
            });
        }
        Ok(read)
    }

    /// [`Self::history_records`] before any record is read, in no order
    /// within a batch. For a commit that `changed_in` does not want, one
    /// `CHANGED_IN` edge stands for all.
    pub(in crate::adapters::aletheiadb) fn history_slots(
        &self,
        only: Option<&Selection>,
        left_out: &BTreeSet<String>,
        changed_in: impl Fn(CommitNo) -> bool,
    ) -> Vec<HistorySlots> {
        let history = &self.history;
        // A history has millions of versions, so a selection is looked up by
        // number.
        let only = only.map(|only| {
            let numbers = |ids: &BTreeSet<String>| -> HashSet<RecordNo> {
                let known = ids.iter().filter_map(|id| history.numbers.get(id.as_str()));
                known.copied().collect()
            };
            (only, numbers(&only.nodes), numbers(&only.edges))
        });
        let only = only.as_ref();
        let wanted = |record: RecordNo, is_edge: bool| {
            only.is_none_or(|(_, nodes, edges)| {
                let numbers = if is_edge { edges } else { nodes };
                numbers.contains(&record)
            }) && (left_out.is_empty() || !left_out.contains(history.id(record)))
        };
        // A walk that picks a `CHANGED_IN` edge picks the record it is from.
        let changed = |record| only.is_none_or(|(_, nodes, _)| nodes.contains(&record));
        let wanted_edge = |id: &str| {
            !left_out.contains(id) && only.is_none_or(|(only, ..)| only.edges.contains(id))
        };
        let mut batches: BTreeMap<u64, HistorySlots> = BTreeMap::new();
        for (commit, stored) in (0..).zip(&history.commits) {
            let slots = batches.entry(stored.batch).or_default();
            slots.batch = stored.batch;
            let delta = history.lines.delta(stored.replayed_after, commit);
            for (&record, content) in &delta.changed {
                let is_edge = history.is_edge[record as usize];
                if wanted(record, is_edge) {
                    let slots = if is_edge {
                        &mut slots.edges
                    } else {
                        &mut slots.nodes
                    };
                    slots.extend((0..content.members).map(|member| HistorySlot::Version {
                        commit,
                        record,
                        member,
                    }));
                }
            }
            let most = if changed_in(commit) { usize::MAX } else { 1 };
            slots.edges.extend(
                history
                    .changed_in(commit, changed)
                    .filter(|(_, edge)| wanted_edge(edge.id()))
                    .take(most)
                    .map(|(slot, _)| HistorySlot::ChangedIn(slot)),
            );
        }
        batches.into_values().collect()
    }

    /// What the store says about a replayed record of a placed commit, when
    /// it is kept as versions.
    ///
    /// The producer does not count: another run, or another release that
    /// reads the same facts, says nothing new about a commit.
    pub(in crate::adapters::aletheiadb) fn history_record_state(
        &self,
        record: &GraphRecord,
    ) -> AdapterResult<Option<ExpectedRecordState>> {
        let Some(commit) = self.placed_commit(record) else {
            return Ok(None);
        };
        let history = &self.history;
        let id = record.id();
        let matches = match history.part(record) {
            Part::Commit => return Ok(None),
            Part::ChangedIn if history.commit(commit).changes.is_none() => return Ok(None),
            _ if record.temporal() != Some(&*history.commit(commit).temporal) => false,
            Part::ChangedIn => history.has_changed_in(commit, record),
            Part::Tree => {
                let Some(&number) = history.numbers.get(id) else {
                    return Ok(Some(ExpectedRecordState::Missing));
                };
                let Some((_, content)) = history.lines.at(commit, number) else {
                    return Ok(Some(ExpectedRecordState::Missing));
                };
                let hash = content_hash(&mut record.clone());
                if content.members == 1 {
                    hash == content.hash
                } else {
                    let mut members = Vec::new();
                    self.records_at(commit, number, &mut members, &mut |_| {})?;
                    members
                        .iter_mut()
                        .any(|member| content_hash(member) == hash)
                }
            }
        };
        Ok(Some(if matches {
            ExpectedRecordState::Matched
        } else {
            ExpectedRecordState::Mismatched
        }))
    }

    /// The placed commit that a replay stamped `record` with.
    fn placed_commit(&self, record: &GraphRecord) -> Option<CommitNo> {
        if self.history.is_empty() || !is_replay_owned(record) {
            return None;
        }
        let sha = record.temporal()?.git_commit.as_str();
        self.history.by_sha.get(sha).copied()
    }

    /// Works out what to do with a record that a caller wants written.
    pub(in crate::adapters::aletheiadb) fn take_history_record(
        &mut self,
        record: &GraphRecord,
    ) -> AdapterResult<Taken> {
        if self.history.is_empty() {
            return Ok(Taken::Ordinary);
        }
        if self.history.written_first.remove(record.id())
            && self.expected_record_state(record)? == ExpectedRecordState::Matched
        {
            return Ok(Taken::Held(WriteOutcome::Inserted));
        }
        let Some(temporal) = record.temporal().filter(|_| is_replay_owned(record)) else {
            return Ok(Taken::Ordinary);
        };
        let sha = temporal.git_commit.as_str();
        let Some(&commit) = self.history.by_sha.get(sha) else {
            return Err(refused(format!(
                "commit {sha} is not in the store, which keeps its history as versions; \
                 ingest the whole graph file with eg ingest"
            )));
        };
        if self.check_known_record(sha, record)? {
            let outcome = if self.history.placed_here.contains(&commit) {
                WriteOutcome::Inserted
            } else {
                WriteOutcome::Unchanged
            };
            return Ok(Taken::Held(outcome));
        }
        if self.has_same_about(record) {
            return Ok(Taken::Held(WriteOutcome::Unchanged));
        }
        let id = shared_text(record.id());
        if matches!(record, GraphRecord::Node { .. }) {
            self.history.about_nodes.insert(Arc::clone(&id));
        }
        self.history.commits[commit as usize].about.insert(id);
        if record.history_delta().is_some() {
            return Ok(Taken::As(Box::new(self.as_stored(commit, record))));
        }
        Ok(Taken::Ordinary)
    }

    /// `record` as it is stored: a `Commit` node without the IDs that it
    /// retired, which the versions say.
    fn as_stored(&self, commit: CommitNo, record: &GraphRecord) -> GraphRecord {
        let mut record = record.clone();
        if let GraphRecord::Node {
            history_delta: Some(marker),
            ..
        } = &mut record
        {
            let from = self.history.commit(commit).replayed_after;
            **marker = HistoryDeltaPayload {
                base_commit: from.map(|from| self.history.commit(from).sha.to_string()),
                retired: Vec::new(),
            };
        }
        record
    }

    /// Whether the store holds an ordinary record about a placed commit with
    /// the content of `record`.
    fn has_same_about(&self, record: &GraphRecord) -> bool {
        match record {
            GraphRecord::Node { id, temporal, .. } => temporal
                .as_deref()
                .and_then(|temporal| self.node_lookup.node_for_commit(id, &temporal.git_commit))
                .and_then(|node| self.read_node_record(id, node).ok())
                .is_some_and(|stored| self.same_placed_record(&stored, record)),
            GraphRecord::Edge { id, .. } => self
                .edge_ids_by_record
                .get(id)
                .into_iter()
                .flatten()
                .filter_map(|&edge| self.read_edge_record(id, edge).ok())
                .any(|stored| self.same_placed_record(&stored, record)),
            GraphRecord::Tombstone { .. } => false,
        }
    }

    /// Whether two records about a placed commit say the same. How the
    /// commit was replayed, and by whom, is not part of that.
    pub(in crate::adapters::aletheiadb) fn same_placed_record(
        &self,
        stored: &GraphRecord,
        record: &GraphRecord,
    ) -> bool {
        let content = |record: &GraphRecord| {
            let mut record = record.clone();
            if let GraphRecord::Node { history_delta, .. } = &mut record {
                *history_delta = None;
            }
            content_hash(&mut record)
        };
        self.placed_commit(record).is_some()
            && stored.temporal() == record.temporal()
            && content(stored) == content(record)
    }

    /// The last observation of the tree record `id`.
    pub(in crate::adapters::aletheiadb) fn read_back_tree_record(
        &self,
        id: &str,
    ) -> AdapterResult<Option<GraphRecord>> {
        let Some(commit) = self.history.last_observation(id) else {
            return Ok(None);
        };
        let mut records = Vec::new();
        self.records_at(commit, self.history.numbers[id], &mut records, &mut |_| {})?;
        Ok(records.pop())
    }

    /// The `CHANGED_IN` edge with this ID, which is not stored. Looks through
    /// every commit, so only an answer to a client asks for it.
    pub(in crate::adapters::aletheiadb) fn read_back_changed_in(
        &self,
        id: &str,
    ) -> Option<GraphRecord> {
        let commits = CommitNo::try_from(self.history.commits.len()).ok()?;
        (0..commits).rev().find_map(|commit| {
            self.history
                .changed_in(commit, |_| true)
                .find_map(|(_, edge)| (edge.id() == id).then_some(edge))
        })
    }

    /// Gives a placed `Commit` node back its whole delta marker.
    pub(in crate::adapters::aletheiadb) fn with_history_marker(
        &self,
        mut record: GraphRecord,
    ) -> GraphRecord {
        if let GraphRecord::Node {
            history_delta: Some(marker),
            temporal: Some(temporal),
            ..
        } = &mut record
            && let Some(whole) = self.history.marker(&temporal.git_commit)
        {
            **marker = whole;
        }
        record
    }

    /// The write path of a store with versioned history: what the versions
    /// hold is checked, and the rest is written as usual.
    pub(in crate::adapters::aletheiadb) fn write_with_versions(
        &mut self,
        records: &[&GraphRecord],
    ) -> Vec<AdapterResult<WriteOutcome>> {
        let mut rest = Vec::new();
        let mut results: Vec<Option<AdapterResult<WriteOutcome>>> = records
            .iter()
            .map(|&record| {
                let taken = validate_adapter_record_version(record)
                    .and_then(|()| self.take_history_record(record));
                match taken {
                    Ok(Taken::Held(outcome)) => return Some(Ok(outcome)),
                    Ok(Taken::As(stored)) => rest.push(Cow::Owned(*stored)),
                    Ok(Taken::Ordinary) => rest.push(Cow::Borrowed(record)),
                    Err(error) => return Some(Err(error)),
                }
                None
            })
            .collect();
        let rest: Vec<&GraphRecord> = rest.iter().map(AsRef::as_ref).collect();
        let mut written = self.write_records_bulk(&rest).into_iter();
        for slot in results.iter_mut().filter(|slot| slot.is_none()) {
            *slot = written.next();
        }
        results
            .into_iter()
            .map(|result| result.unwrap_or_else(|| Err(refused("a record was not written"))))
            .collect()
    }
}

/// What becomes of a record in a store with versioned history.
#[derive(Debug)]
pub(in crate::adapters::aletheiadb) enum Taken {
    /// The versions hold it, or the store has it already.
    Held(WriteOutcome),
    /// It is written in this form.
    As(Box<GraphRecord>),
    /// It is written as it is.
    Ordinary,
}

/// The records that [`EmbeddedAletheiaSink::history_records`] rebuilt.
#[derive(Debug, Default)]
pub(in crate::adapters::aletheiadb) struct HistoryRecords {
    pub(in crate::adapters::aletheiadb) batches: Vec<HistoryBatch>,
    /// The records of a schema version that this build does not know.
    pub(in crate::adapters::aletheiadb) unknown: Vec<UnknownHistoryRecord>,
}

/// A rebuilt record that is not read yet.
#[derive(Debug, Clone, Copy)]
pub(in crate::adapters::aletheiadb) enum HistorySlot {
    /// A tree record that `commit` changed.
    Version {
        commit: CommitNo,
        record: RecordNo,
        member: u32,
    },
    /// A `CHANGED_IN` edge, which is made and not read.
    ChangedIn(ChangedInSlot),
}

/// The records of one [`HistoryBatch`] before they are read.
#[derive(Debug, Default)]
pub(in crate::adapters::aletheiadb) struct HistorySlots {
    pub(in crate::adapters::aletheiadb) batch: u64,
    pub(in crate::adapters::aletheiadb) nodes: Vec<HistorySlot>,
    pub(in crate::adapters::aletheiadb) edges: Vec<HistorySlot>,
}

/// The rebuilt records of one ingest.
#[derive(Debug)]
pub(in crate::adapters::aletheiadb) struct HistoryBatch {
    /// The write sequence of the ingest.
    pub(in crate::adapters::aletheiadb) batch: u64,
    pub(in crate::adapters::aletheiadb) nodes: Vec<GraphRecord>,
    pub(in crate::adapters::aletheiadb) edges: Vec<GraphRecord>,
}

#[derive(Debug)]
pub(in crate::adapters::aletheiadb) struct UnknownHistoryRecord {
    pub(in crate::adapters::aletheiadb) id: String,
    pub(in crate::adapters::aletheiadb) is_edge: bool,
    pub(in crate::adapters::aletheiadb) version: UnknownSchemaVersion,
}
