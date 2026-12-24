//! The records of a store, cut down to what the explorer reads.
//!
//! The explorer walks every record and reads a few fields of it, and shows
//! one record whole. `eg serve` held each one as a full
//! [`GraphRecord`] for that: about 1.7 GB for a store of 765,000 records,
//! beside the daemon that holds the store itself.
//!
//! [`SlimRecords`] keeps the fields that a [`RecordShape`] names. An id that
//! many edges name is one allocation. The whole record of each node stays as
//! compressed JSON, in blocks, so that the one a person opens is there too.
//! It reads from the answer of the daemon one record at a time, so the full
//! records never exist together.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use serde::de::{Deserialize, Deserializer, Error as _, SeqAccess, Visitor};
use serde_json::Value;

use crate::explore::{ROW_SUMMARY_MAX_CHARS, neighbors_of};
use crate::ir::{
    EdgeLabel, GraphRecord, NodeKind, RepositoryIdentityPayload, SourceSnapshotPayload,
};
use crate::record_shape::{EdgeShape, NodeShape, RecordShape, Shape};

/// The JSON of whole nodes that one block holds before compression. A block
/// is unpacked to read one node of it.
const BLOCK_BYTES: usize = 256 * 1024;

/// Every record of a store, slim.
#[derive(Debug, Default)]
pub struct SlimRecords {
    records: Vec<SlimRecord>,
    blocks: Vec<Box<[u8]>>,
}

impl SlimRecords {
    /// The records, in store order.
    #[must_use]
    pub fn records(&self) -> &[SlimRecord] {
        &self.records
    }

    /// The answer of [`explore::node_neighbors`](crate::explore::node_neighbors)
    /// over the whole records.
    #[must_use]
    pub fn node_neighbors(&self, id: &str, limit: Option<u64>) -> Value {
        neighbors_of(&self.records, id, limit, |position| self.whole(position))
    }

    /// The JSON of the whole node at `position`.
    fn whole(&self, position: usize) -> Option<Value> {
        let SlimRecord(Slim::Node(node)) = self.records.get(position)? else {
            return None;
        };
        let block = zstd::decode_all(&**self.blocks.get(node.whole.block)?).ok()?;
        serde_json::from_slice(block.get(node.whole.start..node.whole.end)?).ok()
    }
}

/// One record, slim.
#[derive(Debug)]
pub struct SlimRecord(Slim);

#[derive(Debug)]
enum Slim {
    Node(Box<SlimNode>),
    Edge {
        id: Box<str>,
        label: EdgeLabel,
        source: Arc<str>,
        target: Arc<str>,
        temporal: bool,
    },
    Tombstone {
        deleted_id: Arc<str>,
    },
}

#[derive(Debug)]
struct SlimNode {
    id: Arc<str>,
    kind: NodeKind,
    temporal: bool,
    stored_domain: Option<Arc<str>>,
    path: Option<Arc<str>>,
    symbol_kind: Option<Arc<str>>,
    name: Option<Box<str>>,
    title: Option<Box<str>>,
    summary: Box<str>,
    lines: Option<(usize, usize)>,
    whole: Place,
    /// Fields that few nodes have.
    rare: Option<Box<Rare>>,
}

#[derive(Debug)]
struct Rare {
    repository_identity: Option<RepositoryIdentityPayload>,
    source_snapshot: Option<SourceSnapshotPayload>,
    ingested_at: Option<Box<str>>,
    drift: Option<(Arc<str>, Arc<str>)>,
    log_repository: Option<Arc<str>>,
}

/// Where the JSON of a whole node is.
#[derive(Debug, Clone, Copy)]
struct Place {
    block: usize,
    start: usize,
    end: usize,
}

impl RecordShape for SlimRecord {
    #[inline]
    fn shape(&self) -> Shape<'_> {
        match &self.0 {
            Slim::Node(node) => {
                let rare = node.rare.as_deref();
                Shape::Node(NodeShape {
                    id: &node.id,
                    kind: node.kind,
                    stored_domain: node.stored_domain.as_deref(),
                    path: node.path.as_deref(),
                    name: node.name.as_deref(),
                    title: node.title.as_deref(),
                    symbol_kind: node.symbol_kind.as_deref(),
                    summary: &node.summary,
                    lines: node.lines,
                    temporal: node.temporal,
                    repository_identity: rare.and_then(|rare| rare.repository_identity.as_ref()),
                    source_snapshot: rare.and_then(|rare| rare.source_snapshot.as_ref()),
                    ingested_at: rare.and_then(|rare| rare.ingested_at.as_deref()),
                    drift: rare
                        .and_then(|rare| rare.drift.as_ref())
                        .map(|(target, prior)| (&**target, &**prior)),
                    log_repository: rare.and_then(|rare| rare.log_repository.as_deref()),
                })
            }
            Slim::Edge {
                id,
                label,
                source,
                target,
                temporal,
            } => Shape::Edge(EdgeShape {
                id,
                label: *label,
                source,
                target,
                temporal: *temporal,
            }),
            Slim::Tombstone { deleted_id } => Shape::Tombstone { deleted_id },
        }
    }
}

/// Builds [`SlimRecords`] from full records, one at a time.
#[derive(Default)]
struct Slimmer {
    slim: SlimRecords,
    /// The texts that several records name.
    shared: HashSet<Arc<str>>,
    /// The JSON of the block under way.
    block: Vec<u8>,
}

impl Slimmer {
    fn push(&mut self, record: &GraphRecord) -> Result<(), Box<dyn std::error::Error>> {
        let slim = match record.shape() {
            Shape::Node(node) => {
                let whole = self.keep_whole(record)?;
                Slim::Node(Box::new(self.node(&node, whole)))
            }
            Shape::Edge(edge) => Slim::Edge {
                id: edge.id.into(),
                label: edge.label,
                source: self.share(edge.source),
                target: self.share(edge.target),
                temporal: edge.temporal,
            },
            Shape::Tombstone { deleted_id } => Slim::Tombstone {
                deleted_id: self.share(deleted_id),
            },
        };
        self.slim.records.push(SlimRecord(slim));
        Ok(())
    }

    fn node(&mut self, node: &NodeShape<'_>, whole: Place) -> SlimNode {
        let rare = Rare {
            repository_identity: node.repository_identity.cloned(),
            source_snapshot: node.source_snapshot.cloned(),
            // Only the entry of a repository reads it.
            ingested_at: node
                .ingested_at
                .filter(|_| node.kind == NodeKind::Repository)
                .map(Into::into),
            drift: node
                .drift
                .map(|(target, prior)| (self.share(target), self.share(prior))),
            log_repository: node.log_repository.map(|id| self.share(id)),
        };
        let is_rare = rare.repository_identity.is_some()
            || rare.source_snapshot.is_some()
            || rare.ingested_at.is_some()
            || rare.drift.is_some()
            || rare.log_repository.is_some();
        SlimNode {
            id: self.share(node.id),
            kind: node.kind,
            temporal: node.temporal,
            stored_domain: node.stored_domain.map(|domain| self.share(domain)),
            path: node.path.map(|path| self.share(path)),
            symbol_kind: node.symbol_kind.map(|kind| self.share(kind)),
            name: node.name.map(Into::into),
            title: node.title.map(Into::into),
            summary: row_summary(node.summary).into(),
            lines: node.lines,
            whole,
            rare: is_rare.then(|| Box::new(rare)),
        }
    }

    fn share(&mut self, text: &str) -> Arc<str> {
        if let Some(kept) = self.shared.get(text) {
            return Arc::clone(kept);
        }
        let text: Arc<str> = text.into();
        self.shared.insert(Arc::clone(&text));
        text
    }

    /// Adds the JSON of `record` to the block under way.
    fn keep_whole(&mut self, record: &GraphRecord) -> Result<Place, Box<dyn std::error::Error>> {
        if self.block.len() >= BLOCK_BYTES {
            self.close_block()?;
        }
        let start = self.block.len();
        serde_json::to_writer(&mut self.block, record)?;
        Ok(Place {
            block: self.slim.blocks.len(),
            start,
            end: self.block.len(),
        })
    }

    fn close_block(&mut self) -> std::io::Result<()> {
        let packed = zstd::encode_all(self.block.as_slice(), 1)?;
        self.slim.blocks.push(packed.into_boxed_slice());
        self.block.clear();
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<SlimRecords> {
        if !self.block.is_empty() {
            self.close_block()?;
        }
        self.slim.records.shrink_to_fit();
        Ok(self.slim)
    }
}

/// `summary`, cut one character past what a row shows. The row then still
/// marks the cut.
fn row_summary(summary: &str) -> &str {
    summary
        .char_indices()
        .nth(ROW_SUMMARY_MAX_CHARS + 1)
        .map_or(summary, |(end, _)| &summary[..end])
}

impl<'de> Deserialize<'de> for SlimRecords {
    /// Reads a JSON array of whole records.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Records;

        impl<'de> Visitor<'de> for Records {
            type Value = SlimRecords;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array of graph records")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<SlimRecords, A::Error> {
                let mut slimmer = Slimmer::default();
                while let Some(record) = seq.next_element::<GraphRecord>()? {
                    slimmer.push(&record).map_err(A::Error::custom)?;
                }
                slimmer.finish().map_err(A::Error::custom)
            }
        }

        deserializer.deserialize_seq(Records)
    }
}

#[cfg(test)]
mod tests;
