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

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use ::aletheiadb::{
    EdgeId, NodeId, PropertyMap, PropertyMapBuilder, PropertyValue, Timestamp,
    api::transaction::{WriteOps as _, WriteRequestOptions},
    core::namespace::Namespace,
};
use chrono::DateTime;

use super::{
    AdapterError, AdapterResult, EmbeddedAletheiaSink, neighborhood::Selection,
    optional_str_property, read_back_error, shared_text,
};
use crate::{
    adapters::{
        ExpectedRecordState, WriteOutcome, validate_adapter_record_version, write_and_verify,
    },
    history_delta::{
        content_hash,
        file::{FileCommit, HistoryFile},
        is_replay_owned, sort_in_file_order,
    },
    history_lines::{
        CommitNo, Content, Delta, HistoryLines, LineStart, MAX_NUMBER, Place, RecordNo,
        assign_lines,
    },
    ir::{EdgeLabel, GraphRecord, HistoryDeltaPayload, NodeKind, Producer, TemporalMetadata},
    schema_version::{RecordVersion, UnknownSchemaVersion, is_known_record_version},
    shared_value::Shared,
};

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
/// take. The refused ingest wrote nothing of that history.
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

/// A placement node as the open met it.
#[derive(Debug)]
struct SeenPlacement {
    node: NodeId,
    properties: PropertyMap,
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
    seen_placements: Vec<SeenPlacement>,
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

/// One version to write.
struct VersionWrite {
    record: RecordNo,
    member: u32,
    label: String,
    properties: PropertyMap,
    /// The IDs of an edge's ends.
    ends: Option<(String, String)>,
    /// Whether this version ends the entity.
    deleted: bool,
    /// The hash of the content to read back; `None` for a copy and an end.
    hash: Option<u64>,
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
            .map(|id| id.to_string())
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

    /// Notes an entity or a bookkeeping node met while the store opens.
    /// Answers whether the node was one.
    pub(super) fn note_node(&mut self, node: &::aletheiadb::Node) -> AdapterResult<bool> {
        if is_bookkeeping(node) {
            self.bookkeeping.insert(node.id);
            if node.has_label_str(PLACEMENT_LABEL) {
                self.seen_placements.push(SeenPlacement {
                    node: node.id,
                    properties: node.properties.clone(),
                });
            } else if let Some(versions) = node.get_property("versions") {
                self.seen_parts.insert(node.id, versions.clone());
            }
            return Ok(true);
        }
        let Some(key) = self.entity_key(false, |key| node.get_property(key))? else {
            return Ok(false);
        };
        self.nodes.insert(node.id, key.1);
        self.entities.insert(key, Entity::Node(node.id));
        Ok(true)
    }

    /// [`Self::note_node`] for an edge.
    pub(super) fn note_edge(&mut self, edge: &::aletheiadb::Edge) -> AdapterResult<bool> {
        let Some(key) = self.entity_key(true, |key| edge.get_property(key))? else {
            return Ok(false);
        };
        self.edges.insert(edge.id, key.1);
        self.entities.insert(key, Entity::Edge(edge.id));
        Ok(true)
    }

    fn entity_key<'p>(
        &mut self,
        is_edge: bool,
        property: impl Fn(&str) -> Option<&'p PropertyValue>,
    ) -> AdapterResult<Option<(u32, RecordNo, u32)>> {
        let Some(line) = property(LINE_PROPERTY) else {
            return Ok(None);
        };
        let id = super::required_str_property(
            "embedded-store",
            "codegraph_id",
            property("codegraph_id"),
        )?;
        let (Some(line), Some(member)) = (small(Some(line)), small(property(MEMBER_PROPERTY)))
        else {
            return Err(read_back_error(&id, "a history version has no line"));
        };
        self.next_line = self.next_line.max(line + 1);
        Ok(Some((line, self.number(&id, is_edge), member)))
    }

    /// Notes an ordinary record that is stamped with a commit.
    pub(super) fn note_about(&mut self, record: &str, sha: &str) {
        self.seen_about
            .push((shared_text(record), shared_text(sha)));
    }

    /// Reads the placements once every node and edge is noted. Answers the
    /// newest write sequence among them.
    ///
    /// # Errors
    ///
    /// Returns an error when a placement does not read.
    pub(super) fn finish_open(&mut self) -> AdapterResult<u64> {
        let mut newest = 0;
        let mut placements = Vec::new();
        for seen in std::mem::take(&mut self.seen_placements) {
            let placement = Placement(&seen.properties, seen.node);
            let (line, time) = (placement.small("line")?, placement.int("valid_micros")?);
            let clock = self.clocks.entry(line).or_insert(time);
            *clock = (*clock).max(time);
            self.next_line = self.next_line.max(line + 1);
            // A commit without an order was cut off.
            if seen.properties.get("order").is_some() {
                placements.push((placement.int("order")?, seen));
            }
        }
        placements.sort_unstable_by_key(|(order, _)| *order);
        let parts = std::mem::take(&mut self.seen_parts);
        let mut tips: HashMap<u32, CommitNo> = HashMap::new();
        let mut members: HashMap<(u32, RecordNo), u32> = HashMap::new();
        for (_, seen) in &placements {
            let batch = self.read_placement(
                &Placement(&seen.properties, seen.node),
                &parts,
                &mut tips,
                &mut members,
            )?;
            newest = newest.max(batch);
        }
        // An entity that no placement lists is from a commit that was cut
        // off. Its first version can be later than the next commit, and then
        // no version could go before it: a new entity takes its place.
        self.entities.retain(|&(line, record, member), _| {
            members
                .get(&(line, record))
                .is_some_and(|&members| member < members)
        });
        for (record, sha) in std::mem::take(&mut self.seen_about) {
            if let Some(&commit) = self.by_sha.get(&sha) {
                self.commits[commit as usize].about.insert(record);
            }
        }
        Ok(newest)
    }

    fn read_placement(
        &mut self,
        placement: &Placement<'_>,
        parts: &HashMap<NodeId, PropertyValue>,
        tips: &mut HashMap<u32, CommitNo>,
        members: &mut HashMap<(u32, RecordNo), u32>,
    ) -> AdapterResult<u64> {
        let line = placement.small("line")?;
        let commit_named = |key: &str| -> AdapterResult<Option<CommitNo>> {
            placement
                .optional_text(key)?
                .map(|sha| {
                    self.by_sha
                        .get(sha)
                        .copied()
                        .ok_or_else(|| placement.unreadable(key))
                })
                .transpose()
        };
        let (base, replayed_after) = (
            commit_named("base_commit")?,
            commit_named("replayed_after")?,
        );
        let mut writes = Vec::new();
        for part in chunks::<8>(placement.bytes("parts")?) {
            let versions = NodeId::new(u64::from_le_bytes(part))
                .ok()
                .and_then(|part| parts.get(&part)?.as_bytes())
                .ok_or_else(|| placement.unreadable("parts"))?;
            for listed in versions.chunks_exact(LISTED_BYTES) {
                let (kind, listed) = (listed[0], &listed[1..]);
                let entity = u64_at(listed, 0);
                let record = if kind == 0 {
                    NodeId::new(entity).ok().and_then(|id| self.nodes.get(&id))
                } else {
                    EdgeId::new(entity).ok().and_then(|id| self.edges.get(&id))
                };
                // `eg repair` can take a damaged entity out of the store.
                let Some(&record) = record else {
                    continue;
                };
                let count = u32::from_le_bytes([listed[8], listed[9], listed[10], listed[11]]);
                let content = Content {
                    members: count,
                    hash: u64_at(listed, 12),
                };
                // The marker of a record that is gone is on its first member.
                let most = members.entry((line, record)).or_default();
                *most = (*most).max(count.max(1));
                writes.push((record, content));
            }
        }
        let place = tips
            .get(&line)
            .map_or(Place::NewLine(base), |&tip| Place::After(tip));
        if let Place::NewLine(_) = place {
            self.line_numbers.push(line);
            self.named_lines.push(base.is_some());
        }
        let json = |key: &str| placement.text(key);
        let changes = placement
            .optional_text("changes_json")?
            .map(|files| -> AdapterResult<Changes> {
                let files: Vec<(String, String)> = serde_json::from_str(files)
                    .map_err(|_| placement.unreadable("changes_json"))?;
                let mut records = Vec::new();
                for entry in chunks::<12>(placement.bytes("changed")?) {
                    let file = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
                    let node = NodeId::new(u64_at(&entry, 0)).ok();
                    if let Some(&record) = node.and_then(|node| self.nodes.get(&node))
                        && (file as usize) < files.len()
                    {
                        records.push((record, file));
                    }
                }
                records.sort_unstable();
                Ok(Changes {
                    files: files
                        .iter()
                        .map(|(id, path)| (shared_text(id), shared_text(path)))
                        .collect(),
                    records,
                })
            })
            .transpose()?;
        let batch = u64::try_from(placement.int("batch")?).unwrap_or(0);
        let stored = StoredCommit {
            sha: shared_text(json("commit")?),
            record_id: shared_text(json("commit_record")?),
            time: placement.int("valid_micros")?,
            replayed_after,
            batch,
            temporal: serde_json::from_str::<TemporalMetadata>(json("temporal_json")?)
                .map_err(|_| placement.unreadable("temporal_json"))?
                .into(),
            producer: placement
                .optional_text("producer_json")?
                .map(serde_json::from_str::<Producer>)
                .transpose()
                .map_err(|_| placement.unreadable("producer_json"))?
                .map(Into::into),
            about: HashSet::new(),
            changes,
        };
        let number = self.push(place, base, stored, writes);
        tips.insert(line, number);
        Ok(batch)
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

/// The properties of a placement node.
struct Placement<'p>(&'p PropertyMap, NodeId);

impl<'p> Placement<'p> {
    fn unreadable(&self, key: &str) -> AdapterError {
        read_back_error(
            "embedded-store",
            format!(
                "the {key} of {PLACEMENT_LABEL} node {} does not read",
                self.1.as_u64()
            ),
        )
    }

    fn int(&self, key: &str) -> AdapterResult<i64> {
        self.0
            .get(key)
            .and_then(PropertyValue::as_int)
            .ok_or_else(|| self.unreadable(key))
    }

    fn small(&self, key: &str) -> AdapterResult<u32> {
        small(self.0.get(key)).ok_or_else(|| self.unreadable(key))
    }

    fn optional_text(&self, key: &str) -> AdapterResult<Option<&'p str>> {
        self.0
            .get(key)
            .map(|value| value.as_str().ok_or_else(|| self.unreadable(key)))
            .transpose()
    }

    fn text(&self, key: &str) -> AdapterResult<&'p str> {
        self.optional_text(key)?.ok_or_else(|| self.unreadable(key))
    }

    fn bytes(&self, key: &str) -> AdapterResult<&'p [u8]> {
        self.0
            .get(key)
            .and_then(PropertyValue::as_bytes)
            .ok_or_else(|| self.unreadable(key))
    }
}

/// `bytes` in pieces of `N`.
fn chunks<const N: usize>(bytes: &[u8]) -> impl Iterator<Item = [u8; N]> + '_ {
    bytes
        .chunks_exact(N)
        .filter_map(|chunk| chunk.try_into().ok())
}

fn u64_at(bytes: &[u8], start: usize) -> u64 {
    bytes
        .get(start..start + 8)
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

/// Whether the node holds facts of the version layout and no record.
pub(super) fn is_bookkeeping(node: &::aletheiadb::Node) -> bool {
    node.has_label_str(PLACEMENT_LABEL) || node.has_label_str(PART_LABEL)
}

fn small(value: Option<&PropertyValue>) -> Option<u32> {
    value
        .and_then(PropertyValue::as_int)
        .and_then(|value| u32::try_from(value).ok())
}

fn shared_producer(record: &GraphRecord) -> Option<Shared<Producer>> {
    match record {
        GraphRecord::Node { producer, .. }
        | GraphRecord::Edge { producer, .. }
        | GraphRecord::Tombstone { producer, .. } => producer.clone(),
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

/// The records of one commit of a graph file, sorted by what they are.
struct IncomingCommit {
    delta: Delta,
    /// The records of the tree, by record number, in file order.
    tree: BTreeMap<RecordNo, Vec<Incoming>>,
    about: HashSet<Arc<str>>,
    changes: Option<Changes>,
    record_id: Arc<str>,
    producer: Option<Shared<Producer>>,
}

/// A record of the tree, held or to be read again from the file.
struct Incoming {
    offset: u64,
    hash: u64,
    held: Option<Box<GraphRecord>>,
}

impl EmbeddedAletheiaSink {
    /// Whether the store keeps its code history as versions. Such a store
    /// takes every later history the same way.
    #[must_use]
    pub const fn has_versioned_history(&self) -> bool {
        !self.history.is_empty()
    }

    /// Writes the commits of the graph file at `graph` as versions: every
    /// commit that the store does not hold, in replay order.
    ///
    /// An ingest of the same file must follow. It writes the records about
    /// each commit, and checks every other record against the versions.
    ///
    /// # Errors
    ///
    /// Refuses, with [`HISTORY_VERSIONS_REFUSED_CODE`] and before it writes
    /// anything, a file that is not one delta-encoded replay and a store that
    /// holds the history as copies. Fails when a write fails: the commits
    /// before it stay, and the same ingest goes on from there.
    pub fn place_history(&mut self, graph: &Path) -> AdapterResult<PlacedHistory> {
        let mut file = HistoryFile::open(graph)?;
        if file.commits.is_empty() && file.without_marker.is_none() {
            return Ok(PlacedHistory::default());
        }
        self.check_placeable(&mut file)?;
        let mut history = std::mem::take(&mut self.history);
        let placed = self.place_commits(&mut history, &mut file);
        self.history = history;
        placed
    }

    fn check_placeable(&self, file: &mut HistoryFile) -> AdapterResult<()> {
        let history = &self.history;
        if let Some(commit) = &file.without_marker {
            return Err(refused(format!(
                "the records of commit {commit} are not delta-encoded; run eg scan-history again"
            )));
        }
        if file.mixes_versions {
            return Err(refused(
                "the graph holds records both with and without a commit under one ID; \
                 ingest the output of eg scan-history on its own",
            ));
        }
        let new: HashSet<&str> = file
            .commits
            .iter()
            .map(|commit| commit.temporal.git_commit.as_str())
            .collect();
        for commit in &file.commits {
            if let Some(base) = &commit.marker.base_commit
                && !new.contains(base.as_str())
                && !history.by_sha.contains_key(base.as_str())
            {
                return Err(refused(format!(
                    "commit {} continues from {base}, which the store does not hold as versions",
                    commit.temporal.git_commit
                )));
            }
        }
        for commit in &file.commits {
            let sha = &commit.temporal.git_commit;
            match history.by_sha.get(sha.as_str()) {
                Some(&stored) if *history.commit(stored).record_id != *commit.record_id => {
                    return Err(refused(format!(
                        "the store holds commit {sha} for another repository"
                    )));
                }
                None if self.node_lookup.contains(&commit.record_id) => {
                    return Err(refused(format!(
                        "the store holds commit {sha} as copies; \
                         ingest the history into a new store"
                    )));
                }
                Some(_) | None => {}
            }
        }
        let is_known = |commit: &&FileCommit| {
            history
                .by_sha
                .contains_key(commit.temporal.git_commit.as_str())
        };
        if file.commits.iter().all(|commit| is_known(&commit)) {
            // The ingest that follows checks each record.
            return Ok(());
        }
        let known: Vec<(String, Vec<u64>)> = file
            .commits
            .iter()
            .filter(is_known)
            .map(|commit| (commit.temporal.git_commit.clone(), commit.records.clone()))
            .collect();
        for (sha, records) in known {
            for offset in records {
                self.check_known_record(&sha, &file.read(offset)?)?;
            }
        }
        Ok(())
    }

    fn place_commits(
        &mut self,
        history: &mut HistoryVersions,
        file: &mut HistoryFile,
    ) -> AdapterResult<PlacedHistory> {
        history.placed_here.clear();
        history.written_first.clear();
        let mut commits = std::mem::take(&mut file.commits);
        commits.retain(|commit| {
            !history
                .by_sha
                .contains_key(commit.temporal.git_commit.as_str())
        });
        if commits.is_empty() {
            return Ok(PlacedHistory::default());
        }
        if !self.active_eviction_tombstoned_ids()?.is_empty() {
            return Err(refused(
                "a repository was evicted from the store with eg forget-repo, and its \
                 history cannot be told from a new one; ingest it into a new store",
            ));
        }
        // The tree hangs off its `Repository`, which has no commit.
        for offset in std::mem::take(&mut file.repositories) {
            let record = file.read(offset)?;
            if write_and_verify(&record, self)? == WriteOutcome::Inserted {
                history.written_first.insert(record.id().to_owned());
            }
        }
        let batch: Vec<(&str, Option<&str>)> = commits
            .iter()
            .map(|commit| {
                let parents = &commit.temporal.git_parent_commits;
                (
                    commit.temporal.git_commit.as_str(),
                    parents.first().map(String::as_str),
                )
            })
            .collect();
        let starts = assign_lines(&batch, |sha| {
            history
                .by_sha
                .get(sha)
                .map(|&commit| history.lines.is_tip(commit))
        });
        self.write_seq += 1;
        let batch = self.write_seq;
        let mut placed = PlacedHistory::default();
        for commit in &commits {
            let start = starts[commit.temporal.git_commit.as_str()];
            placed.versions += self.place_commit(history, file, commit, start, batch)?;
            placed.commits += 1;
        }
        Ok(placed)
    }

    /// Refuses a file that reads a stored commit otherwise than the store
    /// has it, as another extractor can: its later deltas do not apply here.
    fn check_known_record(&self, sha: &str, record: &GraphRecord) -> AdapterResult<()> {
        match self.history_record_state(record)? {
            Some(ExpectedRecordState::Missing | ExpectedRecordState::Mismatched) => {
                Err(refused(format!(
                    "record {} is not what the store holds at commit {sha}; a history that \
                     another extractor read needs a new store",
                    record.id()
                )))
            }
            Some(ExpectedRecordState::Matched) | None => Ok(()),
        }
    }

    fn place_commit(
        &mut self,
        history: &mut HistoryVersions,
        file: &mut HistoryFile,
        commit: &FileCommit,
        start: LineStart<'_>,
        batch: u64,
    ) -> AdapterResult<usize> {
        let sha = commit.temporal.git_commit.as_str();
        let mut incoming = read_commit(history, file, commit)?;
        if history.ids.len() >= MAX_NUMBER || history.commits.len() >= MAX_NUMBER {
            return Err(refused("the history has too many records"));
        }
        let from = incoming.delta.from;
        let place = match start {
            LineStart::Continues(parent) => Place::After(history.by_sha[parent]),
            LineStart::Branches(parent) => Place::NewLine(Some(history.by_sha[parent])),
            LineStart::Starts => Place::NewLine(from),
        };
        let merged: Vec<CommitNo> = commit
            .temporal
            .git_parent_commits
            .iter()
            .skip(1)
            .filter_map(|parent| history.by_sha.get(parent.as_str()).copied())
            .collect();
        let plan = history.lines.plan(place, &merged, &incoming.delta);
        let (number, named) = match place {
            Place::After(previous) => (
                history.stored_line(previous),
                history.named_lines[history.lines.line(previous) as usize],
            ),
            Place::NewLine(base) => (history.next_line, base.is_some()),
        };
        let newest = history.clocks.get(&number).copied().unwrap_or(0);
        let line = Line {
            number,
            time: valid_micros(&commit.temporal)?.max(newest + 1),
            namespace: named.then(|| format!("history:line:{number}")),
        };
        if let (Place::NewLine(_), Some(name)) = (place, &line.namespace) {
            // Only so that the engine lists it: it is there already after an
            // ingest that was cut off, which is no error.
            let _ = self.db.create_namespace(name, None);
        }

        let placement = self.begin_placement(history, sha, &line)?;

        let mut writes = Vec::new();
        // An edge needs both its ends, so the nodes go first.
        for edges in [false, true] {
            for (&record, &content) in &plan.writes {
                if history.is_edge[record as usize] != edges {
                    continue;
                }
                let reads = history.lines.before(place, plan.base, record);
                if let Some(records) = incoming.tree.remove(&record) {
                    for (member, incoming) in (0..).zip(records) {
                        let read = match incoming.held {
                            Some(record) => *record,
                            None => file.read(incoming.offset)?,
                        };
                        let mut write = self.version_of(read, record, member);
                        write.hash = Some(incoming.hash);
                        writes.push(write);
                    }
                } else if content.is_present() {
                    let (source, _) = from
                        .and_then(|from| history.lines.at(from, record))
                        .ok_or_else(|| {
                            read_back_error(history.id(record), "the version to copy is missing")
                        })?;
                    for member in 0..content.members {
                        writes.push(self.stored_version(history, source, record, member)?);
                    }
                }
                // Members that are gone. A line with no entity of its own
                // needs one marker, on the first member.
                if let Some((at, reads)) = reads {
                    for member in content.members..reads.members {
                        let own = history.entities.get(&(line.number, record, member));
                        if own.is_some() || member == 0 {
                            let mut end = self.stored_version(history, at, record, member)?;
                            end.deleted = true;
                            writes.push(end);
                        }
                    }
                }
                if writes.len() >= RECORDS_HELD {
                    self.write_versions(history, commit, &line, std::mem::take(&mut writes))?;
                }
            }
            self.write_versions(history, commit, &line, std::mem::take(&mut writes))?;
        }

        let stored = StoredCommit {
            sha: shared_text(sha),
            record_id: incoming.record_id,
            time: line.time,
            replayed_after: from,
            batch,
            temporal: commit.temporal.clone().into(),
            producer: incoming.producer,
            about: incoming.about,
            changes: incoming.changes,
        };
        self.write_placement(history, placement, &stored, &line, plan.base, &plan.writes)?;
        if let Place::NewLine(_) = place {
            history.line_numbers.push(line.number);
            history.named_lines.push(named);
            history.next_line = line.number + 1;
        }
        let versions = plan.writes.len();
        let number = history.push(place, plan.base, stored, plan.writes);
        history.placed_here.insert(number);
        Ok(versions)
    }

    /// The version that holds `record`, with no commit of its own.
    fn version_of(
        &mut self,
        mut record: GraphRecord,
        number: RecordNo,
        member: u32,
    ) -> VersionWrite {
        match &mut record {
            GraphRecord::Node {
                temporal, producer, ..
            }
            | GraphRecord::Edge {
                temporal, producer, ..
            } => {
                *temporal = None;
                *producer = None;
            }
            GraphRecord::Tombstone { .. } => {}
        }
        let (label, properties, ends) = match &record {
            GraphRecord::Edge { source, target, .. } => {
                let edge = self.prepare_edge_write(&record);
                let ends = (source.clone(), target.clone());
                (edge.label, edge.properties, Some(ends))
            }
            GraphRecord::Node { .. } | GraphRecord::Tombstone { .. } => {
                let node = self.prepare_node_write(&record);
                (node.label.to_owned(), node.properties, None)
            }
        };
        VersionWrite {
            record: number,
            member,
            label,
            properties: without(&properties, &["egregore_seq", "embedding"]),
            ends,
            deleted: false,
            hash: None,
        }
    }

    /// The stored version that `commit` wrote, to write it again elsewhere.
    fn stored_version(
        &self,
        history: &HistoryVersions,
        commit: CommitNo,
        record: RecordNo,
        member: u32,
    ) -> AdapterResult<VersionWrite> {
        let missing = || read_back_error(history.id(record), "a history version is missing");
        let at = Timestamp::from(history.commit(commit).time);
        let entity = history.entity(commit, record, member).ok_or_else(missing)?;
        let now = self.version_clock();
        let (label, properties) = match entity {
            Entity::Node(node) => {
                let node = self.db.get_node_at_time(node, at, now).map_err(engine)?;
                (node.label, node.properties)
            }
            Entity::Edge(edge) => {
                let edge = self.db.get_edge_at_time(edge, at, now).map_err(engine)?;
                (edge.label, edge.properties)
            }
        };
        let label = ::aletheiadb::GLOBAL_INTERNER
            .resolve_with(label, str::to_owned)
            .ok_or_else(missing)?;
        let end = |key: &str| optional_str_property(history.id(record), key, properties.get(key));
        let ends = end("source_codegraph_id")?.zip(end("target_codegraph_id")?);
        let properties = without(
            &properties,
            &[
                ::aletheiadb::core::namespace::NAMESPACE_KEY,
                DELETED_PROPERTY,
            ],
        );
        Ok(VersionWrite {
            record,
            member,
            label,
            properties,
            ends,
            deleted: false,
            hash: None,
        })
    }

    /// The transaction time of a read of the versions: the pin of this view,
    /// else now.
    fn version_clock(&self) -> Timestamp {
        self.read_as_of.unwrap_or_else(::aletheiadb::time::now)
    }

    fn write_versions(
        &self,
        history: &mut HistoryVersions,
        commit: &FileCommit,
        line: &Line,
        writes: Vec<VersionWrite>,
    ) -> AdapterResult<()> {
        for chunk in writes.chunks(WRITES_PER_TRANSACTION) {
            self.write_version_chunk(history, commit, line, chunk)?;
        }
        Ok(())
    }

    fn write_version_chunk(
        &self,
        history: &mut HistoryVersions,
        commit: &FileCommit,
        line: &Line,
        chunk: &[VersionWrite],
    ) -> AdapterResult<()> {
        #[cfg(test)]
        if let Some(left) = &mut history.fail_after {
            *left = left
                .checked_sub(1)
                .ok_or_else(|| refused("cut off by the test"))?;
        }
        let mut ends = Vec::with_capacity(chunk.len());
        for write in chunk {
            let key = (line.number, write.record, write.member);
            ends.push(match &write.ends {
                Some((source, target)) if !history.entities.contains_key(&key) => Some((
                    self.end_node(history, commit, line, write, source)?,
                    self.end_node(history, commit, line, write, target)?,
                )),
                _ => None,
            });
        }
        let options = || WriteRequestOptions::new().with_valid_from(Timestamp::from(line.time));
        let namespace = line
            .namespace
            .as_ref()
            .map(Namespace::new)
            .transpose()
            .map_err(engine)?;
        let creation = || match &namespace {
            Some(namespace) => options().with_namespace(namespace.clone()),
            None => options(),
        };
        let written = self
            .db
            .write(|tx| {
                let mut written = Vec::with_capacity(chunk.len());
                for (write, ends) in chunk.iter().zip(&ends) {
                    let key = (line.number, write.record, write.member);
                    let properties = write
                        .properties
                        .iter()
                        .fold(PropertyMapBuilder::new(), |map, (key, value)| {
                            map.insert_by_key(*key, value.clone())
                        })
                        .insert(LINE_PROPERTY, i64::from(line.number))
                        .insert(MEMBER_PROPERTY, i64::from(write.member));
                    let properties = if write.deleted {
                        properties.insert(DELETED_PROPERTY, true)
                    } else {
                        properties
                    }
                    .build();
                    let entity = match (history.entities.get(&key), ends) {
                        (Some(&Entity::Node(node)), _) => {
                            tx.replace_node_with_options(
                                node,
                                &write.label,
                                properties,
                                options(),
                            )?;
                            Entity::Node(node)
                        }
                        (Some(&Entity::Edge(edge)), _) => {
                            tx.replace_edge_with_options(edge, properties, options())?;
                            Entity::Edge(edge)
                        }
                        (None, Some((source, target))) => {
                            Entity::Edge(tx.create_edge_with_options(
                                *source,
                                *target,
                                &write.label,
                                properties,
                                creation(),
                            )?)
                        }
                        (None, None) => Entity::Node(tx.create_node_with_options(
                            &write.label,
                            properties,
                            creation(),
                        )?),
                    };
                    written.push((key, entity));
                }
                Ok::<_, ::aletheiadb::Error>(written)
            })
            .map_err(engine)?;
        for ((key, entity), write) in written.into_iter().zip(chunk) {
            history.entities.insert(key, entity);
            match entity {
                Entity::Node(node) => history.nodes.insert(node, key.1),
                Entity::Edge(edge) => history.edges.insert(edge, key.1),
            };
            // Read back what was written, as every other write path does.
            if let Some(hash) = write.hash {
                let id = history.id(key.1);
                let at = Timestamp::from(line.time);
                let mut stored = self.read_version(id, entity, at)?.1?;
                if content_hash(&mut stored) != hash {
                    return Err(read_back_error(id, "record mismatch"));
                }
            }
        }
        Ok(())
    }

    /// The node at one end of a new edge.
    fn end_node(
        &self,
        history: &HistoryVersions,
        commit: &FileCommit,
        line: &Line,
        edge: &VersionWrite,
        id: &str,
    ) -> AdapterResult<NodeId> {
        let own = history
            .numbers
            .get(id)
            .and_then(|&record| history.entities.get(&(line.number, record, 0)));
        if let Some(&Entity::Node(node)) = own {
            return Ok(node);
        }
        let parents = &commit.temporal.git_parent_commits;
        parents
            .iter()
            .map(String::as_str)
            .chain(commit.marker.base_commit.as_deref())
            .find_map(|sha| {
                let (at, _) = history.at(id, sha)?;
                match history.entity(at, *history.numbers.get(id)?, 0)? {
                    Entity::Node(node) => Some(node),
                    Entity::Edge(_) => None,
                }
            })
            .or_else(|| history.node_at(id, None))
            .or_else(|| self.node_lookup.latest_node(id))
            .ok_or_else(|| AdapterError::Rejected {
                record_id: history.id(edge.record).to_owned(),
                message: format!("node {id} has not been written"),
            })
    }

    /// Notes where the versions of a commit go before the first one is
    /// written. If the ingest is cut off, the next one writes after them.
    fn begin_placement(
        &self,
        history: &mut HistoryVersions,
        sha: &str,
        line: &Line,
    ) -> AdapterResult<NodeId> {
        let properties = PropertyMapBuilder::new()
            .insert("commit", sha)
            .insert("line", i64::from(line.number))
            .insert("valid_micros", line.time)
            .build();
        let node = self
            .db
            .create_node(PLACEMENT_LABEL, properties)
            .map_err(engine)?;
        history.bookkeeping.insert(node);
        history.clocks.insert(line.number, line.time);
        Ok(node)
    }

    fn write_placement(
        &self,
        history: &mut HistoryVersions,
        placement: NodeId,
        commit: &StoredCommit,
        line: &Line,
        base: Option<CommitNo>,
        wrote: &BTreeMap<RecordNo, Content>,
    ) -> AdapterResult<()> {
        let mut parts = Vec::new();
        let wrote: Vec<(RecordNo, Content)> = wrote.iter().map(|(&r, &c)| (r, c)).collect();
        for listed in wrote.chunks(VERSIONS_PER_PART) {
            let mut bytes = Vec::with_capacity(listed.len() * LISTED_BYTES);
            for &(record, content) in listed {
                let entity = history
                    .entities
                    .get(&(line.number, record, 0))
                    .ok_or_else(|| read_back_error(history.id(record), "no version written"))?;
                let (kind, entity) = match entity {
                    Entity::Node(node) => (0, node.as_u64()),
                    Entity::Edge(edge) => (1, edge.as_u64()),
                };
                bytes.push(kind);
                bytes.extend(entity.to_le_bytes());
                bytes.extend(content.members.to_le_bytes());
                bytes.extend(content.hash.to_le_bytes());
            }
            let properties = PropertyMapBuilder::new()
                .insert("versions", PropertyValue::Bytes(bytes.into()))
                .build();
            let part = self
                .db
                .create_node(PART_LABEL, properties)
                .map_err(engine)?;
            history.bookkeeping.insert(part);
            parts.extend(part.as_u64().to_le_bytes());
        }
        let json = |value: serde_json::Result<String>| value.map_err(engine);
        let mut properties = PropertyMapBuilder::new()
            .insert("commit", &*commit.sha)
            .insert("commit_record", &*commit.record_id)
            .insert("order", as_int(history.commits.len()))
            .insert("line", i64::from(line.number))
            .insert("valid_micros", line.time)
            .insert("batch", i64::try_from(commit.batch).unwrap_or(i64::MAX))
            .insert("parts", PropertyValue::Bytes(parts.into()))
            .insert(
                "temporal_json",
                json(serde_json::to_string(&*commit.temporal))?.as_str(),
            );
        if let Some(base) = base {
            properties = properties.insert("base_commit", &*history.commit(base).sha);
        }
        if let Some(from) = commit.replayed_after {
            properties = properties.insert("replayed_after", &*history.commit(from).sha);
        }
        if let Some(producer) = &commit.producer {
            let producer = json(serde_json::to_string(&**producer))?;
            properties = properties.insert("producer_json", producer.as_str());
        }
        if let Some(changes) = &commit.changes {
            let mut changed: Vec<u8> = Vec::with_capacity(changes.records.len() * 12);
            for &(record, file) in &changes.records {
                let node = history
                    .node_on(line.number, base, record)
                    .ok_or_else(|| read_back_error(history.id(record), "no version written"))?;
                changed.extend(node.as_u64().to_le_bytes());
                changed.extend(file.to_le_bytes());
            }
            let files: Vec<(&str, &str)> = changes
                .files
                .iter()
                .map(|(id, path)| (&**id, &**path))
                .collect();
            properties = properties
                .insert(
                    "changes_json",
                    json(serde_json::to_string(&files))?.as_str(),
                )
                .insert("changed", PropertyValue::Bytes(changed.into()));
        }
        self.db
            .write(|tx| tx.update_node(placement, properties.build()))
            .map_err(engine)
    }

    /// The record that `entity` holds at `at`, with no commit.
    fn read_version(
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
        let history = &self.history;
        let id = history.id(record);
        let Some((writer, content)) = history.lines.at(commit, record) else {
            return Ok(());
        };
        let at = Timestamp::from(history.commit(writer).time);
        for member in 0..content.members {
            let entity = history
                .entity(writer, record, member)
                .ok_or_else(|| read_back_error(id, "a history version is missing"))?;
            let (version, stored) = self.read_version(id, entity, at)?;
            let stored = stored.map(|mut stored| {
                history.commit(commit).stamp(&mut stored);
                stored
            });
            if is_known_record_version(&version) {
                records.push(stored?);
            } else {
                let raw_line = stored
                    .ok()
                    .and_then(|stored| serde_json::to_string(&stored).ok());
                unknown(UnknownHistoryRecord {
                    id: id.to_owned(),
                    is_edge: matches!(entity, Entity::Edge(_)),
                    version: UnknownSchemaVersion::new(version).with_raw_line(raw_line),
                });
            }
        }
        Ok(())
    }

    /// The records of the ingested delta stream that are not stored as such:
    /// the tree records that each commit changed, and its `CHANGED_IN` edges.
    /// Each batch is one ingest, in the order of a graph file.
    ///
    /// # Errors
    ///
    /// Returns an error when a version does not read.
    pub(super) fn history_records(
        &self,
        only: Option<&Selection>,
        left_out: &BTreeSet<String>,
    ) -> AdapterResult<HistoryRecords> {
        let history = &self.history;
        let mut read = HistoryRecords::default();
        let wanted = |id: &str, is_edge: bool| {
            !left_out.contains(id)
                && only.is_none_or(|only| {
                    let ids = if is_edge { &only.edges } else { &only.nodes };
                    ids.contains(id)
                })
        };
        let mut batches: BTreeMap<u64, Vec<GraphRecord>> = BTreeMap::new();
        for (commit, stored) in (0..).zip(&history.commits) {
            let records = batches.entry(stored.batch).or_default();
            let delta = history.lines.delta(stored.replayed_after, commit);
            for &record in delta.changed.keys() {
                if wanted(history.id(record), history.is_edge[record as usize]) {
                    self.records_at(commit, record, records, &mut |unknown| {
                        read.unknown.push(unknown);
                    })?;
                }
            }
            records.extend(
                history
                    .changed_in(commit)
                    .into_iter()
                    .filter(|edge| wanted(edge.id(), true)),
            );
        }
        for (batch, mut records) in batches {
            sort_in_file_order(&mut records);
            let (nodes, edges) = records
                .into_iter()
                .partition(|record| matches!(record, GraphRecord::Node { .. }));
            read.batches.push(HistoryBatch {
                batch,
                nodes,
                edges,
            });
        }
        Ok(read)
    }

    /// What the store says about a replayed record of a placed commit, when
    /// it is kept as versions.
    ///
    /// The producer does not count: another run, or another release that
    /// reads the same facts, says nothing new about a commit.
    pub(super) fn history_record_state(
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

    /// Takes a record that the version layout has a place for. `None` leaves
    /// it to the ordinary write path.
    pub(super) fn absorb_history_record(
        &mut self,
        record: &GraphRecord,
    ) -> Option<AdapterResult<WriteOutcome>> {
        if self.history.is_empty() {
            return None;
        }
        if self.history.written_first.remove(record.id())
            && matches!(
                self.expected_record_state(record),
                Ok(ExpectedRecordState::Matched)
            )
        {
            return Some(Ok(WriteOutcome::Inserted));
        }
        if !is_replay_owned(record) {
            return None;
        }
        let sha = record.temporal()?.git_commit.as_str();
        let Some(&commit) = self.history.by_sha.get(sha) else {
            return Some(Err(refused(format!(
                "commit {sha} is not in the store, which keeps its history as versions; \
                 ingest the whole graph file with eg ingest"
            ))));
        };
        match self.history_record_state(record) {
            Err(error) => Some(Err(error)),
            Ok(Some(ExpectedRecordState::Matched)) => {
                Some(Ok(if self.history.placed_here.contains(&commit) {
                    WriteOutcome::Inserted
                } else {
                    WriteOutcome::Unchanged
                }))
            }
            Ok(Some(ExpectedRecordState::Mismatched | ExpectedRecordState::Missing)) => {
                self.check_known_record(sha, record).err().map(Err)
            }
            Ok(None) => {
                if self.has_same_about(record) {
                    return Some(Ok(WriteOutcome::Unchanged));
                }
                let id = shared_text(record.id());
                if matches!(record, GraphRecord::Node { .. }) {
                    self.history.about_nodes.insert(Arc::clone(&id));
                }
                self.history.commits[commit as usize].about.insert(id);
                Some(match record {
                    GraphRecord::Node { .. } => self.write_node(&self.as_stored(commit, record)),
                    GraphRecord::Edge { .. } => self.write_edge(record),
                    GraphRecord::Tombstone { .. } => return None,
                })
            }
        }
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
            *marker = Box::new(HistoryDeltaPayload {
                base_commit: from.map(|from| self.history.commit(from).sha.to_string()),
                retired: Vec::new(),
            });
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
    pub(super) fn same_placed_record(&self, stored: &GraphRecord, record: &GraphRecord) -> bool {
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
    pub(super) fn read_back_tree_record(&self, id: &str) -> AdapterResult<Option<GraphRecord>> {
        let Some(commit) = self.history.last_observation(id) else {
            return Ok(None);
        };
        let mut records = Vec::new();
        self.records_at(commit, self.history.numbers[id], &mut records, &mut |_| {})?;
        Ok(records.pop())
    }

    /// The `CHANGED_IN` edge with this ID, which is not stored. Looks through
    /// every commit, so only an answer to a client asks for it.
    pub(super) fn read_back_changed_in(&self, id: &str) -> Option<GraphRecord> {
        let commits = CommitNo::try_from(self.history.commits.len()).ok()?;
        (0..commits).rev().find_map(|commit| {
            self.history
                .changed_in(commit)
                .into_iter()
                .find(|edge| edge.id() == id)
        })
    }

    /// Gives a placed `Commit` node back its whole delta marker.
    pub(super) fn with_history_marker(&self, mut record: GraphRecord) -> GraphRecord {
        if let GraphRecord::Node {
            history_delta: Some(marker),
            temporal: Some(temporal),
            ..
        } = &mut record
            && let Some(whole) = self.history.marker(&temporal.git_commit)
        {
            *marker = Box::new(whole);
        }
        record
    }

    /// The write path of a store with versioned history: what the versions
    /// hold is checked, and the rest is written as usual.
    pub(super) fn write_with_versions(
        &mut self,
        records: &[&GraphRecord],
    ) -> Vec<AdapterResult<WriteOutcome>> {
        let mut rest = Vec::new();
        let mut results: Vec<Option<AdapterResult<WriteOutcome>>> = records
            .iter()
            .map(|&record| {
                let taken = match validate_adapter_record_version(record) {
                    Ok(()) => self.absorb_history_record(record),
                    Err(error) => Some(Err(error)),
                };
                if taken.is_none() {
                    rest.push(record);
                }
                taken
            })
            .collect();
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

/// The records that [`EmbeddedAletheiaSink::history_records`] rebuilt.
#[derive(Debug, Default)]
pub(super) struct HistoryRecords {
    pub(super) batches: Vec<HistoryBatch>,
    /// The records of a schema version that this build does not know.
    pub(super) unknown: Vec<UnknownHistoryRecord>,
}

/// The rebuilt records of one ingest.
#[derive(Debug)]
pub(super) struct HistoryBatch {
    /// The write sequence of the ingest.
    pub(super) batch: u64,
    pub(super) nodes: Vec<GraphRecord>,
    pub(super) edges: Vec<GraphRecord>,
}

#[derive(Debug)]
pub(super) struct UnknownHistoryRecord {
    pub(super) id: String,
    pub(super) is_edge: bool,
    pub(super) version: UnknownSchemaVersion,
}

/// Where the versions of one commit go.
struct Line {
    number: u32,
    time: i64,
    namespace: Option<String>,
}

fn as_int(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// When a commit's versions become valid: its committer date. `AletheiaDB`
/// takes no time far ahead, so a date in the future counts as now; the
/// commit's records keep the real one.
fn valid_micros(temporal: &TemporalMetadata) -> AdapterResult<i64> {
    let time = DateTime::parse_from_rfc3339(&temporal.valid_time).map_err(|_| {
        refused(format!(
            "commit {} has no usable valid time",
            temporal.git_commit
        ))
    })?;
    Ok(time
        .timestamp_micros()
        .min(::aletheiadb::time::now().wallclock()))
}

fn without(properties: &PropertyMap, names: &[&str]) -> PropertyMap {
    let names: Vec<_> = names
        .iter()
        .filter_map(|name| ::aletheiadb::GLOBAL_INTERNER.get_id(name))
        .collect();
    properties
        .iter()
        .filter(|(key, _)| !names.contains(key))
        .map(|(key, value)| (*key, value.clone()))
        .collect()
}

/// Reads one commit of a graph file and sorts its records.
///
/// Refuses a commit that the version layout would not give back exactly.
fn read_commit(
    history: &mut HistoryVersions,
    file: &mut HistoryFile,
    commit: &FileCommit,
) -> AdapterResult<IncomingCommit> {
    let sha = commit.temporal.git_commit.as_str();
    let mut about = HashSet::new();
    let mut rest = Vec::new();
    let mut changed_in = Vec::new();
    let mut files: Vec<(Arc<str>, Arc<str>)> = Vec::new();
    let mut commit_node: Option<(Arc<str>, Option<Shared<Producer>>)> = None;
    let check = |record: &GraphRecord| {
        validate_adapter_record_version(record)?;
        if record.temporal() == Some(&commit.temporal) {
            Ok(())
        } else {
            Err(refused(format!(
                "record {} has other Git facts than its commit {sha}",
                record.id()
            )))
        }
    };
    // Nodes first: whether a CONTAINS edge is about the commit depends on
    // its target. A graph file has its edges before its nodes.
    let held = commit.records.len() <= RECORDS_HELD;
    for &offset in &commit.records {
        let record = file.read(offset)?;
        check(&record)?;
        if let GraphRecord::Node {
            id,
            kind: kind @ (NodeKind::Commit | NodeKind::Change),
            repo_relative_path,
            ..
        } = &record
        {
            let id = shared_text(id);
            history.about_nodes.insert(Arc::clone(&id));
            about.insert(Arc::clone(&id));
            if *kind == NodeKind::Commit {
                commit_node = Some((id, shared_producer(&record)));
            } else {
                files.push((
                    id,
                    shared_text(repo_relative_path.as_deref().unwrap_or_default()),
                ));
            }
        } else {
            rest.push((offset, held.then(|| Box::new(record))));
        }
    }
    let (record_id, producer) =
        commit_node.ok_or_else(|| refused(format!("commit {sha} has no Commit node")))?;
    let mut tree: BTreeMap<RecordNo, Vec<Incoming>> = BTreeMap::new();
    for (offset, held) in rest {
        let mut record = match held {
            Some(record) => record,
            None => Box::new(file.read(offset)?),
        };
        match history.part(&record) {
            Part::Commit => {
                about.insert(shared_text(record.id()));
            }
            Part::ChangedIn => changed_in.push(record),
            Part::Tree => {
                if record.producer() != producer.as_deref() {
                    return Err(refused(format!(
                        "record {} has another producer than its commit {sha}",
                        record.id()
                    )));
                }
                let is_edge = matches!(*record, GraphRecord::Edge { .. });
                let number = history.number(record.id(), is_edge);
                let hash = content_hash(&mut record);
                tree.entry(number).or_default().push(Incoming {
                    offset,
                    hash,
                    held: (commit.records.len() <= RECORDS_HELD).then_some(record),
                });
            }
        }
    }
    let changes = compact_changes(
        history,
        files,
        &changed_in,
        &record_id,
        sha,
        producer.as_ref(),
    );
    if changes.is_none() {
        about.extend(changed_in.iter().map(|edge| shared_text(edge.id())));
    }
    let from = commit
        .marker
        .base_commit
        .as_deref()
        .map(|base| history.by_sha[base]);
    let changed: BTreeMap<RecordNo, Content> = tree
        .iter()
        .map(|(&record, members)| {
            let content = Content {
                members: u32::try_from(members.len()).unwrap_or(u32::MAX),
                hash: members
                    .iter()
                    .fold(0, |sum: u64, member| sum.wrapping_add(member.hash)),
            };
            (record, content)
        })
        .collect();
    let same = changed.iter().find(|&(&record, &content)| {
        from.and_then(|from| history.lines.at(from, record))
            .is_some_and(|(_, before)| before == content)
    });
    if let Some((&record, _)) = same {
        return Err(refused(format!(
            "commit {sha} lists record {}, which it does not change",
            history.id(record)
        )));
    }
    let mut retired = BTreeSet::new();
    let mut only_before = from.map(|from| history.only_at(from)).unwrap_or_default();
    for id in &commit.marker.retired {
        if only_before.remove(id) {
            continue;
        }
        // An ID that was not there takes nothing away. It can be about a
        // commit whose ingest was cut off before its records were written.
        if let Some(from) = from
            && let Some(&record) = history.numbers.get(id.as_str())
            && history.lines.at(from, record).is_some()
        {
            retired.insert(record);
        }
    }
    if let Some(id) = only_before.first() {
        return Err(refused(format!(
            "record {id} is about the commit before {sha} but stays after it"
        )));
    }
    Ok(IncomingCommit {
        delta: Delta {
            from,
            changed,
            retired,
        },
        tree,
        about,
        changes,
        record_id,
        producer,
    })
}

/// The changed records of each `Change`, when that is all that the
/// `CHANGED_IN` edges of the commit say.
fn compact_changes(
    history: &HistoryVersions,
    files: Vec<(Arc<str>, Arc<str>)>,
    edges: &[Box<GraphRecord>],
    commit: &str,
    sha: &str,
    producer: Option<&Shared<Producer>>,
) -> Option<Changes> {
    let places: HashMap<&str, u32> = files.iter().map(|(id, _)| &**id).zip(0..).collect();
    let bare = |record: &GraphRecord| content_hash(&mut record.clone());
    let mut records = Vec::with_capacity(edges.len() / 2);
    let mut expected = Vec::with_capacity(edges.len());
    let mut stated = Vec::with_capacity(edges.len());
    for edge in edges {
        if edge.producer() != producer.map(|producer| &**producer) {
            return None;
        }
        stated.push(bare(edge));
        let GraphRecord::Edge { source, target, .. } = &**edge else {
            continue;
        };
        if let Some(&file) = places.get(target.as_str()) {
            let record = *history.numbers.get(source.as_str())?;
            if history.is_edge[record as usize] {
                return None;
            }
            records.push((record, file));
            let (change, path) = &files[file as usize];
            expected.extend(
                changed_in_pair(source, commit, change, path, sha)
                    .iter()
                    .map(bare),
            );
        }
    }
    stated.sort_unstable();
    expected.sort_unstable();
    records.sort_unstable();
    (stated == expected).then_some(Changes { files, records })
}

#[cfg(test)]
mod tests;
