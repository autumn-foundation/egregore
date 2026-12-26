//! Code history as `AletheiaDB` versions (ADR 0025).
//!
//! `eg ingest --history-versions` keeps one node or edge per code record and
//! writes each change to it as a new version, valid from the commit that made
//! it. [`crate::history_lines`] decides what to write; this module is where
//! it goes and how it comes back.
//!
//! # What is stored
//!
//! * **A record of the source tree** (a file, a symbol, a call, ...) is an
//!   *entity* of the line it changed on: a node or an edge with the record's
//!   own properties, `version_line` and `version_member`. A line that rests on
//!   another is a namespace. A record that went away gets a last version with
//!   its last content and `deleted: true`, so it stays searchable and comes
//!   back on the same entity.
//! * **A commit** has a [`PLACEMENT_LABEL`] node with its line, its time on the
//!   line, its base and the list of versions it wrote. It is written last, so
//!   a commit without one was cut off, and the next ingest writes it again.
//! * **Records about a commit** (`Commit`, `Change` and the edges to them) are
//!   ordinary records. The `CHANGED_IN` edges are not stored: the placement
//!   lists the changed records, and the edges are rebuilt from it.
//!
//! # What comes back
//!
//! [`EmbeddedAletheiaSink::history_records`] gives the records of the ingested
//! delta stream, so every reader of a `scan-history` ingest works unchanged.
//! The entities themselves are left out of every other read of the store: see
//! [`EmbeddedAletheiaSink::view_node_ids`].

mod incoming;
mod open;
mod read;
mod write;

pub(super) use open::is_bookkeeping;
pub(super) use read::Taken;

use super::{AdapterError, shared_text};
use crate::history_delta::content_hash;
use crate::history_lines::{CommitNo, Content, HistoryLines, Place, RecordNo};
use crate::ir::{
    EdgeLabel, GraphRecord, HistoryDeltaPayload, NodeKind, Producer, TemporalMetadata,
};
use crate::shared_value::Shared;
use ::aletheiadb::{EdgeId, NodeId, PropertyValue};
use chrono::DateTime;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// The label of the node that says where a commit is and what it wrote.
pub(super) const PLACEMENT_LABEL: &str = "HistoryCommit";
/// The label of a node with a part of what a commit wrote.
pub(super) const PART_LABEL: &str = "HistoryCommitPart";
/// The line of an entity. Only entities have it.
pub(super) const LINE_PROPERTY: &str = "version_line";
/// The place of an entity among those that share its ID.
const MEMBER_PROPERTY: &str = "version_member";
/// Set on the version that ends an entity.
const DELETED_PROPERTY: &str = "deleted";

/// The most writes in one transaction. `AletheiaDB` 0.5.0 takes about 1,000.
const WRITES_PER_TRANSACTION: usize = 500;
/// The most versions one part lists, about a megabyte.
const VERSIONS_PER_PART: usize = 50_000;
/// The bytes of one listed version: the kind, the entity, the members, the hash.
const LISTED_BYTES: usize = 1 + 8 + 4 + 8;
/// The most records of one commit that are held at once.
const RECORDS_HELD: usize = 50_000;

/// Starts the message of every refusal of a history that this layout does not
/// take. The commits that were placed before the refusal stay.
pub const HISTORY_VERSIONS_REFUSED_CODE: &str = "history_versions_refused";

fn refused(message: impl std::fmt::Display) -> AdapterError {
    AdapterError::Rejected {
        record_id: "embedded-store".to_owned(),
        message: format!("{HISTORY_VERSIONS_REFUSED_CODE}: {message}"),
    }
}

fn engine(error: impl std::fmt::Display) -> AdapterError {
    super::classify_store_error("embedded-store", error.to_string())
}

/// What a replayed record is to the version layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// Part of the source tree: it stays from commit to commit.
    Tree,
    /// A `CHANGED_IN` edge.
    ChangedIn,
    /// Any other record about one commit.
    Commit,
}

/// The stored node or edge of a record on one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entity {
    Node(NodeId),
    Edge(EdgeId),
}

/// What the `CHANGED_IN` edges of a commit say.
#[derive(Debug, Clone, Default)]
struct Changes {
    /// The ID and the path of each `Change` node.
    files: Vec<(Arc<str>, Arc<str>)>,
    /// Each changed record with its place in `files`, in order.
    records: Vec<(RecordNo, u32)>,
}

/// What the store knows of a commit beside its line.
#[derive(Debug)]
struct StoredCommit {
    sha: Arc<str>,
    /// The record ID of its `Commit` node.
    record_id: Arc<str>,
    /// When its versions become valid, in microseconds.
    time: i64,
    /// The commit that was replayed before it.
    replayed_after: Option<CommitNo>,
    /// The write sequence of the ingest that brought it.
    batch: u64,
    temporal: Shared<TemporalMetadata>,
    producer: Option<Shared<Producer>>,
    /// The IDs of the ordinary records about it.
    about: HashSet<Arc<str>>,
    /// `None` when its `CHANGED_IN` edges are ordinary records.
    changes: Option<Changes>,
}

/// The version history of an open store.
#[derive(Debug, Default)]
pub(super) struct HistoryVersions {
    lines: HistoryLines,
    commits: Vec<StoredCommit>,
    by_sha: HashMap<Arc<str>, CommitNo>,
    /// The stored number of each line. A cut-off ingest can leave a gap.
    line_numbers: Vec<u32>,
    next_line: u32,
    /// The time of the newest version on each stored line, also of a commit
    /// that was cut off.
    clocks: HashMap<u32, i64>,
    /// Whether each line is a namespace: all but those that rest on nothing.
    named_lines: Vec<bool>,
    ids: Vec<Arc<str>>,
    /// Whether each record is an edge.
    is_edge: Vec<bool>,
    numbers: HashMap<Arc<str>, RecordNo>,
    entities: HashMap<(u32, RecordNo, u32), Entity>,
    nodes: HashMap<NodeId, RecordNo>,
    edges: HashMap<EdgeId, RecordNo>,
    /// Placement nodes and their parts.
    bookkeeping: HashSet<NodeId>,
    /// The IDs of the `Commit` and `Change` nodes of the placed commits.
    about_nodes: HashSet<Arc<str>>,
    /// What the open met, until [`Self::finish_open`] reads it.
    seen_placements: Vec<open::SeenPlacement>,
    seen_parts: HashMap<NodeId, PropertyValue>,
    seen_about: Vec<(Arc<str>, Arc<str>)>,
    /// The commits that this sink placed.
    placed_here: HashSet<CommitNo>,
    /// Records that a placement needed first and wrote itself, so that the
    /// ingest that follows reports them as written.
    written_first: HashSet<String>,
    /// Transactions left until a write fails, to cut an ingest off.
    #[cfg(test)]
    fail_after: Option<usize>,
}

/// What [`EmbeddedAletheiaSink::place_history`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlacedHistory {
    /// The commits that the store did not hold.
    pub commits: usize,
    /// The versions written for them.
    pub versions: usize,
}

impl HistoryVersions {
    pub(super) const fn is_empty(&self) -> bool {
        self.commits.is_empty()
    }

    pub(super) fn hides_node(&self, node: NodeId) -> bool {
        self.nodes.contains_key(&node) || self.bookkeeping.contains(&node)
    }

    pub(super) fn hides_edge(&self, edge: EdgeId) -> bool {
        self.edges.contains_key(&edge)
    }

    fn at(&self, id: &str, sha: &str) -> Option<(CommitNo, Content)> {
        let (&record, &commit) = (self.numbers.get(id)?, self.by_sha.get(sha)?);
        self.lines.at(commit, record)
    }

    /// Whether the tree record `id` is there at the commit `sha`.
    pub(super) fn holds_at(&self, id: &str, sha: &str) -> bool {
        self.at(id, sha).is_some()
    }

    /// The commits whose delta has the tree record `id`: those at which a
    /// `scan-history` file of this history has a line for it.
    fn observations(&self, id: &str) -> Vec<CommitNo> {
        let Some(&record) = self.numbers.get(id) else {
            return Vec::new();
        };
        (0..)
            .zip(&self.commits)
            .filter(|&(commit, stored)| {
                let content = |commit| self.lines.at(commit, record).map(|(_, content)| content);
                let now = content(commit);
                now.is_some() && now != stored.replayed_after.and_then(content)
            })
            .map(|(commit, _)| commit)
            .collect()
    }

    pub(super) fn observation_count(&self, id: &str) -> usize {
        self.observations(id).len()
    }

    /// The observation that speaks for `id` without a commit in the question:
    /// the last one, as for records with a version per commit.
    fn last_observation(&self, id: &str) -> Option<CommitNo> {
        self.observations(id).into_iter().max_by(|&a, &b| {
            let key = |commit| {
                let temporal = &self.commit(commit).temporal;
                let time = |text: &str| DateTime::parse_from_rfc3339(text).ok();
                (
                    time(&temporal.valid_time),
                    time(&temporal.observed_at),
                    &temporal.git_commit,
                )
            };
            key(a).cmp(&key(b))
        })
    }

    fn id(&self, record: RecordNo) -> &str {
        &self.ids[record as usize]
    }

    fn number(&mut self, id: &str, is_edge: bool) -> RecordNo {
        if let Some(&number) = self.numbers.get(id) {
            return number;
        }
        let id = shared_text(id);
        let number = RecordNo::try_from(self.ids.len()).unwrap_or(RecordNo::MAX);
        self.ids.push(Arc::clone(&id));
        self.is_edge.push(is_edge);
        self.numbers.insert(id, number);
        number
    }

    fn commit(&self, commit: CommitNo) -> &StoredCommit {
        &self.commits[commit as usize]
    }

    fn stored_line(&self, commit: CommitNo) -> u32 {
        self.line_numbers[self.lines.line(commit) as usize]
    }

    fn entity(&self, commit: CommitNo, record: RecordNo, member: u32) -> Option<Entity> {
        self.entities
            .get(&(self.stored_line(commit), record, member))
            .copied()
    }

    /// The node that an edge to `id` points at from `commit`: the one that
    /// says what `id` is there, else the last one there was.
    pub(super) fn node_at(&self, id: &str, commit: Option<&str>) -> Option<NodeId> {
        let &record = self.numbers.get(id)?;
        let (commit, _) = commit
            .and_then(|sha| self.at(id, sha))
            .or_else(|| self.lines.at(self.last_observation(id)?, record))?;
        match self.entity(commit, record, 0)? {
            Entity::Node(node) => Some(node),
            Entity::Edge(_) => None,
        }
    }

    /// How many records the history has.
    #[cfg(feature = "embeddings")]
    pub(super) const fn record_count(&self) -> usize {
        self.ids.len()
    }

    /// The newest commits, the latest first: those that are no parent of a
    /// stored commit. There is one per repository, and one per head that a
    /// rebase left behind.
    ///
    /// The last commit of a replay is not always one: older commits can come
    /// later.
    #[cfg(feature = "embeddings")]
    pub(super) fn newest_commits(&self) -> Vec<CommitNo> {
        let parents: HashSet<&str> = self
            .commits
            .iter()
            .flat_map(|commit| &commit.temporal.git_parent_commits)
            .map(String::as_str)
            .collect();
        let mut newest: Vec<(i64, CommitNo)> = (0..)
            .zip(&self.commits)
            .filter(|(_, stored)| !parents.contains(&*stored.sha))
            .map(|(commit, stored)| (stored.time, commit))
            .collect();
        newest.sort_unstable();
        newest.into_iter().rev().map(|(_, commit)| commit).collect()
    }

    /// The IDs of `count` records from number `from` on.
    #[cfg(feature = "embeddings")]
    pub(super) fn ids_from(&self, from: usize, count: usize) -> impl Iterator<Item = &Arc<str>> {
        self.ids.iter().skip(from).take(count)
    }

    /// The node that says what `id` is at the first of `commits` that has it;
    /// `None` for an edge and for a record that is at none of them.
    #[cfg(feature = "embeddings")]
    pub(super) fn node_at_first(&self, id: &str, commits: &[CommitNo]) -> Option<NodeId> {
        let &record = self.numbers.get(id)?;
        let (commit, _) = commits
            .iter()
            .find_map(|&commit| self.lines.at(commit, record))?;
        match self.entity(commit, record, 0)? {
            Entity::Node(node) => Some(node),
            Entity::Edge(_) => None,
        }
    }

    /// The node that says what `record` is on a line that rests on `base`.
    fn node_on(&self, line: u32, base: Option<CommitNo>, record: RecordNo) -> Option<NodeId> {
        let entity = self.entities.get(&(line, record, 0)).copied().or_else(|| {
            let (commit, _) = self.lines.at(base?, record)?;
            self.entity(commit, record, 0)
        });
        match entity? {
            Entity::Node(node) => Some(node),
            Entity::Edge(_) => None,
        }
    }

    /// What part of the layout a replayed record belongs to.
    fn part(&self, record: &GraphRecord) -> Part {
        match record {
            GraphRecord::Node { kind, .. } => match kind {
                NodeKind::Commit | NodeKind::Change => Part::Commit,
                _ => Part::Tree,
            },
            GraphRecord::Edge { label, source, .. } => match label {
                EdgeLabel::ChangedIn => Part::ChangedIn,
                EdgeLabel::ParentOf => Part::Commit,
                EdgeLabel::Contains if self.about_nodes.contains(source.as_str()) => Part::Commit,
                _ => Part::Tree,
            },
            GraphRecord::Tombstone { .. } => Part::Commit,
        }
    }

    /// The `CHANGED_IN` edges of `commit` that are not stored.
    fn changed_in(&self, commit: CommitNo) -> Vec<GraphRecord> {
        let stored = self.commit(commit);
        let mut edges = Vec::new();
        if let Some(changes) = &stored.changes {
            for &(record, file) in &changes.records {
                let (change, path) = &changes.files[file as usize];
                edges.extend(changed_in_pair(
                    self.id(record),
                    &stored.record_id,
                    change,
                    path,
                    &stored.sha,
                ));
            }
        }
        for edge in &mut edges {
            stored.stamp(edge);
        }
        edges
    }

    /// Whether `edge` is one of [`Self::changed_in`].
    fn has_changed_in(&self, commit: CommitNo, edge: &GraphRecord) -> bool {
        let stored = self.commit(commit);
        let GraphRecord::Edge { source, .. } = edge else {
            return false;
        };
        let (Some(changes), Some(&record)) = (&stored.changes, self.numbers.get(source.as_str()))
        else {
            return false;
        };
        let first = changes.records.partition_point(|&(r, _)| r < record);
        changes.records[first..]
            .iter()
            .take_while(|&&(r, _)| r == record)
            .any(|&(_, file)| {
                let (change, path) = &changes.files[file as usize];
                changed_in_pair(source, &stored.record_id, change, path, &stored.sha)
                    .iter()
                    .any(|stated| {
                        content_hash(&mut stated.clone()) == content_hash(&mut edge.clone())
                    })
            })
    }

    /// The IDs that are there at `commit` only: the records about it.
    fn only_at(&self, commit: CommitNo) -> BTreeSet<String> {
        self.commit(commit)
            .about
            .iter()
            .map(ToString::to_string)
            .chain(
                self.changed_in(commit)
                    .iter()
                    .map(|edge| edge.id().to_owned()),
            )
            .collect()
    }

    /// The delta marker of the placed commit `sha`, as the replay wrote it.
    ///
    /// The store keeps none of the retired IDs: what the versions say and
    /// what the marker says could then differ.
    pub(super) fn marker(&self, sha: &str) -> Option<HistoryDeltaPayload> {
        let &commit = self.by_sha.get(sha)?;
        let Some(from) = self.commit(commit).replayed_after else {
            return Some(HistoryDeltaPayload {
                base_commit: None,
                retired: Vec::new(),
            });
        };
        let mut retired = self.only_at(from);
        let delta = self.lines.delta(Some(from), commit);
        retired.extend(
            delta
                .retired
                .iter()
                .map(|&record| self.id(record).to_owned()),
        );
        Some(HistoryDeltaPayload {
            base_commit: Some(self.commit(from).sha.to_string()),
            retired: retired.into_iter().collect(),
        })
    }

    /// Adds a commit that the store holds in full.
    fn push(
        &mut self,
        place: Place,
        base: Option<CommitNo>,
        stored: StoredCommit,
        writes: impl IntoIterator<Item = (RecordNo, Content)>,
    ) -> CommitNo {
        let number = self.lines.push(place, base, writes);
        self.about_nodes.insert(Arc::clone(&stored.record_id));
        self.by_sha.insert(Arc::clone(&stored.sha), number);
        self.commits.push(stored);
        number
    }
}

impl StoredCommit {
    /// Gives `record` the Git facts and the producer of this commit.
    fn stamp(&self, record: &mut GraphRecord) {
        match record {
            GraphRecord::Node {
                temporal, producer, ..
            }
            | GraphRecord::Edge {
                temporal, producer, ..
            } => {
                *temporal = Some(self.temporal.clone());
                producer.clone_from(&self.producer);
            }
            GraphRecord::Tombstone { .. } => {}
        }
    }
}

/// The two `CHANGED_IN` edges that a replay writes for a record of a changed
/// file: to the commit, and to the `Change` of the file.
fn changed_in_pair(
    record: &str,
    commit: &str,
    change: &str,
    path: &str,
    sha: &str,
) -> [GraphRecord; 2] {
    let short = sha.get(..12).unwrap_or(sha);
    [("commit", commit), ("change", change)].map(|(what, target)| {
        GraphRecord::edge(
            EdgeLabel::ChangedIn,
            record.to_owned(),
            target.to_owned(),
            Some("1.0".to_owned()),
            format!("{path} changed in {what} {short}"),
        )
    })
}

#[cfg(test)]
mod tests;
