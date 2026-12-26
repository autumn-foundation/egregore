//! Writes the commits of a graph file as versions.

use super::super::{
    AdapterError, AdapterResult, EmbeddedAletheiaSink, optional_str_property, read_back_error,
    shared_text,
};
use super::incoming::read_commit;
use super::{
    DELETED_PROPERTY, Entity, HistoryVersions, LINE_PROPERTY, LISTED_BYTES, MEMBER_PROPERTY,
    PART_LABEL, PLACEMENT_LABEL, Part, PlacedHistory, RECORDS_HELD, StoredCommit,
    VERSIONS_PER_PART, WRITES_PER_TRANSACTION, engine, refused,
};
use crate::adapters::{ExpectedRecordState, WriteOutcome, write_and_verify};
use crate::history_delta::content_hash;
use crate::history_delta::file::{FileCommit, HistoryFile};
use crate::history_lines::{
    CommitNo, Content, LineStart, MAX_NUMBER, Place, RecordNo, assign_lines,
};
use crate::ir::{GraphRecord, TemporalMetadata};
use ::aletheiadb::api::transaction::{WriteOps as _, WriteRequestOptions};
use ::aletheiadb::core::namespace::Namespace;
use ::aletheiadb::{NodeId, PropertyMap, PropertyMapBuilder, PropertyValue, Timestamp};
use chrono::DateTime;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

impl EmbeddedAletheiaSink {
    /// Whether the store keeps its code history as versions. Such a store
    /// takes every later history the same way.
    #[must_use]
    pub const fn has_versioned_history(&self) -> bool {
        !self.history.is_empty()
    }

    /// [`Self::place_history`] when it was asked for, or when the store keeps
    /// its history as versions already: a store has one layout for good.
    ///
    /// # Errors
    ///
    /// As [`Self::place_history`].
    pub fn place_history_if(
        &mut self,
        asked: bool,
        graph: &Path,
    ) -> AdapterResult<Option<PlacedHistory>> {
        if asked || self.has_versioned_history() {
            return self.place_history(graph).map(Some);
        }
        Ok(None)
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
        #[cfg(feature = "embeddings")]
        if !self.embedding_vectors.is_empty() {
            return Err(refused(
                "a versioned history takes no embeddings; ingest it without --embed, and embed \
                 the graph of eg scan",
            ));
        }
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
        let is_known = |sha: &str| history.by_sha.contains_key(sha);
        if new.iter().all(|sha| is_known(sha)) {
            // The ingest that follows checks each record.
            return Ok(());
        }
        let commits = std::mem::take(&mut file.commits);
        let checked = commits
            .iter()
            .filter(|commit| is_known(&commit.temporal.git_commit))
            // One that continues from a new commit waits until that is placed.
            .filter(|commit| commit.marker.base_commit.as_deref().is_none_or(is_known))
            .try_for_each(|commit| self.check_known_commit(file, commit));
        file.commits = commits;
        checked
    }

    /// Refuses a file whose tree at a stored commit is not the one that the
    /// store has: records that the file leaves out, as a scan of fewer files
    /// does, would stay in every later commit.
    ///
    /// The two agree on the commit that this one continues from, so it is
    /// enough that they agree on what changed since.
    fn check_known_commit(&self, file: &mut HistoryFile, commit: &FileCommit) -> AdapterResult<()> {
        let history = &self.history;
        let sha = commit.temporal.git_commit.as_str();
        let other = |record: &str| {
            Err(refused(format!(
                "the graph has not the same records as the store at commit {sha} ({record}); a \
                 history of other files, or one that another extractor read, needs a new store"
            )))
        };
        let mut given: HashMap<RecordNo, Content> = HashMap::new();
        for &offset in &commit.records {
            let mut record = file.read(offset)?;
            if self.check_known_record(sha, &record)?
                && history.part(&record) == Part::Tree
                && let Some(&number) = history.numbers.get(record.id())
            {
                let content = given.entry(number).or_insert(Content::GONE);
                content.members += 1;
                content.hash = content.hash.wrapping_add(content_hash(&mut record));
            }
        }
        let number = history.by_sha[sha];
        let there = |record| history.lines.at(number, record).map(|(_, content)| content);
        if let Some((&record, _)) = given.iter().find(|&(&r, &c)| there(r) != Some(c)) {
            return other(history.id(record));
        }
        let from = commit.marker.base_commit.as_deref();
        let delta = history
            .lines
            .delta(from.map(|from| history.by_sha[from]), number);
        if let Some(&record) = delta.changed.keys().find(|r| !given.contains_key(r)) {
            return other(history.id(record));
        }
        let retired: HashSet<RecordNo> = commit
            .marker
            .retired
            .iter()
            .filter_map(|id| history.numbers.get(id.as_str()).copied())
            .collect();
        let wrong = delta
            .retired
            .iter()
            .find(|&record| !retired.contains(record))
            .or_else(|| {
                retired
                    .iter()
                    .find(|&&record| there(record).is_some() && !given.contains_key(&record))
            });
        wrong.map_or(Ok(()), |&record| other(history.id(record)))
    }

    fn place_commits(
        &mut self,
        history: &mut HistoryVersions,
        file: &mut HistoryFile,
    ) -> AdapterResult<PlacedHistory> {
        history.placed_here.clear();
        history.written_first.clear();
        let commits = std::mem::take(&mut file.commits);
        let is_new = |commit: &&FileCommit| {
            !history
                .by_sha
                .contains_key(commit.temporal.git_commit.as_str())
        };
        let new: HashSet<String> = commits
            .iter()
            .filter(is_new)
            .map(|commit| commit.temporal.git_commit.clone())
            .collect();
        if new.is_empty() {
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
            .filter(is_new)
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
            if !new.contains(&commit.temporal.git_commit) {
                let from = commit.marker.base_commit.as_ref();
                if from.is_some_and(|from| new.contains(from)) {
                    std::mem::swap(&mut self.history, history);
                    let checked = self.check_known_commit(file, commit);
                    std::mem::swap(&mut self.history, history);
                    checked?;
                }
                continue;
            }
            let start = starts[commit.temporal.git_commit.as_str()];
            placed.versions += self.place_commit(history, file, commit, start, batch)?;
            placed.commits += 1;
        }
        Ok(placed)
    }

    /// Refuses a file that reads a stored commit otherwise than the store
    /// has it, as another extractor can: its later deltas do not apply here.
    /// Answers whether the versions hold the record.
    pub(super) fn check_known_record(
        &self,
        sha: &str,
        record: &GraphRecord,
    ) -> AdapterResult<bool> {
        match self.history_record_state(record)? {
            Some(ExpectedRecordState::Missing | ExpectedRecordState::Mismatched) => {
                Err(refused(format!(
                    "record {} is not what the store holds at commit {sha}; a history that \
                     another extractor read needs a new store",
                    record.id()
                )))
            }
            Some(ExpectedRecordState::Matched) => Ok(true),
            None => Ok(false),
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
        let line = self.line_for(history, place, &commit.temporal)?;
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
                    self.write_versions(history, commit, &line, &writes)?;
                    writes.clear();
                }
            }
            self.write_versions(history, commit, &line, &writes)?;
            writes.clear();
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
            history.named_lines.push(line.namespace.is_some());
            history.next_line = line.number + 1;
        }
        let versions = plan.writes.len();
        let number = history.push(place, plan.base, stored, plan.writes);
        history.placed_here.insert(number);
        Ok(versions)
    }

    /// Where and when the next commit at `place` writes its versions.
    fn line_for(
        &self,
        history: &HistoryVersions,
        place: Place,
        temporal: &TemporalMetadata,
    ) -> AdapterResult<Line> {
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
            time: valid_micros(temporal)?.max(newest + 1),
            namespace: named.then(|| format!("history:line:{number}")),
        };
        if let (Place::NewLine(_), Some(name)) = (place, &line.namespace) {
            // Only so that the engine lists it: it is there already after an
            // ingest that was cut off, which is no error.
            let _ = self.db.create_namespace(name, None);
        }
        Ok(line)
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

    fn write_versions(
        &self,
        history: &mut HistoryVersions,
        commit: &FileCommit,
        line: &Line,
        writes: &[VersionWrite],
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
        let creation = || {
            namespace.as_ref().map_or_else(options, |namespace| {
                options().with_namespace(namespace.clone())
            })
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
