//! Reads of the physical inventory: every stored version of every record,
//! with no temporal deduplication, tombstone filtering or version collapse.

use std::collections::BTreeSet;

use super::{
    AdapterResult, EmbeddedAletheiaSink, InspectStoreReport, optional_str_property, read_back_error,
};
use crate::{ir::GraphRecord, schema_version::UnknownSchemaVersion};

/// Whether a stored version is an edge, a node or a tombstone, in the order
/// the three appear in a canonical graph file.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum StoredVersionClass {
    /// A graph edge.
    Edge,
    /// A graph node.
    Node,
    /// A deletion marker.
    Tombstone,
}

/// The body of a [`StoredVersion`].
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum StoredVersionBody {
    /// A record whose `(domain, kind, schema_version)` tuple is known.
    Known(Box<GraphRecord>),
    /// A record of an unknown tuple, with its line where one can be rebuilt.
    Unknown(UnknownSchemaVersion),
}

/// One physical version of a record, with its place in the write order.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct StoredVersion {
    /// Edge, node or tombstone.
    pub class: StoredVersionClass,
    /// The stable record ID.
    pub record_id: String,
    /// Orders the versions of one class by when they were written: the
    /// `egregore_seq` stamp (0 on a record older than the stamp), then the
    /// storage ID, which the store assigns in write order.
    pub write_order: (u64, u64),
    /// For a tombstone that a later write of its target supersedes, the ID it
    /// deleted. Such a tombstone hides nothing in the store.
    pub superseded_deletion_of: Option<String>,
    /// The stored content.
    pub body: StoredVersionBody,
}

impl EmbeddedAletheiaSink {
    /// Reads all physical records stored in the database for inspection.
    /// This retrieves every single node, tombstone, and edge physically stored in `AletheiaDB`
    /// without temporal deduplication, tombstone filtering, or schema version validation.
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record cannot be read.
    pub fn inspect_all_records(&self) -> AdapterResult<InspectStoreReport> {
        let mut report = InspectStoreReport::default();
        self.for_each_stored_version(&mut |version| match version.body {
            StoredVersionBody::Known(record) => report.records.push(*record),
            StoredVersionBody::Unknown(unknown) => report.unknown_schema_versions.push(unknown),
        })?;
        Ok(report)
    }

    /// The inventory of [`Self::inspect_all_records`], with each version's
    /// place in the write order (`eg export`, issue #713).
    ///
    /// # Errors
    ///
    /// Returns an error if a physical record cannot be read.
    pub fn stored_versions(&self) -> AdapterResult<Vec<StoredVersion>> {
        let mut versions = Vec::new();
        self.for_each_stored_version(&mut |version| versions.push(version))?;
        Ok(versions)
    }

    /// Hands `visit` every physical node and tombstone, then every physical
    /// edge.
    fn for_each_stored_version(&self, visit: &mut dyn FnMut(StoredVersion)) -> AdapterResult<()> {
        const OPERATION: &str = "for_each_stored_version";

        for node_id in self.view_node_ids() {
            let node = self
                .view_node(node_id)
                .map_err(|error| read_back_error(OPERATION, error.to_string()))?;
            let property =
                |key: &str| optional_str_property(OPERATION, key, node.get_property(key));
            let Some(record_id) = property("codegraph_id")? else {
                continue;
            };
            let record_type = property("record_type")?;
            let is_tombstone = record_type.as_deref() == Some("tombstone");
            let version = Self::node_record_version_from_properties(
                &node,
                &record_id,
                record_type.as_deref(),
            )?;
            let record = if is_tombstone {
                self.read_tombstone_record_internal(&record_id, node_id)
            } else {
                self.read_node_record_internal(&record_id, node_id)
            };
            // An older copy of a tombstone ID was only written again because a
            // write in between had superseded it.
            let superseded = is_tombstone
                && (self.tombstone_ids.get(&record_id) != Some(&node_id)
                    || self.stored_tombstone_is_stale(&record_id)?);
            let superseded_deletion_of = if superseded {
                property("deleted_id")?
            } else {
                None
            };
            visit(StoredVersion {
                class: if is_tombstone {
                    StoredVersionClass::Tombstone
                } else {
                    StoredVersionClass::Node
                },
                record_id,
                write_order: (
                    parse_seq(property("egregore_seq")?.as_deref()),
                    node_id.as_u64(),
                ),
                superseded_deletion_of,
                body: stored_body(version, record)?,
            });
        }

        for node_id in self.view_node_ids() {
            for edge_id in self.view_outgoing_edges(node_id) {
                let edge = self
                    .view_edge(edge_id)
                    .map_err(|error| read_back_error(OPERATION, error.to_string()))?;
                let property =
                    |key: &str| optional_str_property(OPERATION, key, edge.get_property(key));
                let Some(record_id) = property("codegraph_id")? else {
                    continue;
                };
                let version = Self::edge_record_version_from_properties(&edge, &record_id)?;
                let record = self.read_edge_record_internal(&record_id, edge_id);
                visit(StoredVersion {
                    class: StoredVersionClass::Edge,
                    record_id,
                    write_order: (
                        parse_seq(property("egregore_seq")?.as_deref()),
                        edge_id.as_u64(),
                    ),
                    superseded_deletion_of: None,
                    body: stored_body(version, record)?,
                });
            }
        }
        self.for_each_history_record(visit)
    }

    /// Hands `visit` the records that the version layout keeps, as the
    /// versions of a `scan-history` file.
    fn for_each_history_record(&self, visit: &mut dyn FnMut(StoredVersion)) -> AdapterResult<()> {
        let history = self.history_records(None, &BTreeSet::new())?;
        for batch in history.batches {
            for (place, record) in (0..).zip(batch.nodes.into_iter().chain(batch.edges)) {
                visit(StoredVersion {
                    class: match record {
                        GraphRecord::Node { .. } => StoredVersionClass::Node,
                        GraphRecord::Edge { .. } => StoredVersionClass::Edge,
                        GraphRecord::Tombstone { .. } => StoredVersionClass::Tombstone,
                    },
                    record_id: record.id().to_owned(),
                    write_order: (batch.batch, place),
                    superseded_deletion_of: None,
                    body: StoredVersionBody::Known(Box::new(record)),
                });
            }
        }
        for (place, unknown) in (0..).zip(history.unknown) {
            visit(StoredVersion {
                class: if unknown.is_edge {
                    StoredVersionClass::Edge
                } else {
                    StoredVersionClass::Node
                },
                record_id: unknown.id,
                write_order: (0, place),
                superseded_deletion_of: None,
                body: StoredVersionBody::Unknown(unknown.version),
            });
        }
        Ok(())
    }
}

/// A missing or unreadable stamp reads as 0, as every other read of it does.
fn parse_seq(stamp: Option<&str>) -> u64 {
    stamp.and_then(|value| value.parse().ok()).unwrap_or(0)
}

/// Sorts a decoded record under its known or unknown version.
///
/// A record of an unknown version keeps its canonical line, so `eg export`
/// can write it verbatim (issue #155). A record written by `eg ingest` always
/// carries every required property; only a raw-injected one lacks a line, and
/// export reports it as skipped. A record of a known version must decode.
fn stored_body(
    version: crate::schema_version::RecordVersion,
    record: AdapterResult<GraphRecord>,
) -> AdapterResult<StoredVersionBody> {
    if crate::schema_version::is_known_record_version(&version) {
        return Ok(StoredVersionBody::Known(Box::new(record?)));
    }
    let raw_line = record
        .ok()
        .and_then(|record| serde_json::to_string(&record).ok());
    Ok(StoredVersionBody::Unknown(
        UnknownSchemaVersion::new(version).with_raw_line(raw_line),
    ))
}
