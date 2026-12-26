//! Reads the version layout back when a store opens.

use super::super::{
    AdapterError, AdapterResult, read_back_error, required_str_property, shared_text,
};
use super::{
    Changes, Entity, HistoryVersions, LINE_PROPERTY, LISTED_BYTES, MEMBER_PROPERTY, PART_LABEL,
    PLACEMENT_LABEL, StoredCommit,
};
use crate::history_lines::{CommitNo, Content, Place, RecordNo};
use crate::ir::{Producer, TemporalMetadata};
use ::aletheiadb::{EdgeId, NodeId, PropertyMap, PropertyValue};
use std::collections::{HashMap, HashSet};

impl HistoryVersions {
    /// Notes an entity or a bookkeeping node met while the store opens.
    /// Answers whether the node was one.
    pub(in crate::adapters::aletheiadb) fn note_node(
        &mut self,
        node: &::aletheiadb::Node,
    ) -> AdapterResult<bool> {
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
    pub(in crate::adapters::aletheiadb) fn note_edge(
        &mut self,
        edge: &::aletheiadb::Edge,
    ) -> AdapterResult<bool> {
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
        let id = required_str_property("embedded-store", "codegraph_id", property("codegraph_id"))?;
        let (Some(line), Some(member)) = (small(Some(line)), small(property(MEMBER_PROPERTY)))
        else {
            return Err(read_back_error(&id, "a history version has no line"));
        };
        self.next_line = self.next_line.max(line + 1);
        Ok(Some((line, self.number(&id, is_edge), member)))
    }

    /// Notes an ordinary record that is stamped with a commit.
    pub(in crate::adapters::aletheiadb) fn note_about(&mut self, record: &str, sha: &str) {
        self.seen_about
            .push((shared_text(record), shared_text(sha)));
    }

    /// Reads the placements once every node and edge is noted. Answers the
    /// newest write sequence among them.
    ///
    /// # Errors
    ///
    /// Returns an error when a placement does not read.
    pub(in crate::adapters::aletheiadb) fn finish_open(&mut self) -> AdapterResult<u64> {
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
}

/// A placement node as the open met it.
#[derive(Debug)]
pub(super) struct SeenPlacement {
    node: NodeId,
    properties: PropertyMap,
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
pub(in crate::adapters::aletheiadb) fn is_bookkeeping(node: &::aletheiadb::Node) -> bool {
    node.has_label_str(PLACEMENT_LABEL) || node.has_label_str(PART_LABEL)
}

fn small(value: Option<&PropertyValue>) -> Option<u32> {
    value
        .and_then(PropertyValue::as_int)
        .and_then(|value| u32::try_from(value).ok())
}
