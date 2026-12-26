//! Finds stored records whose properties no longer decode, and takes them out
//! of the store (issue #613). Surfaced as `eg repair run --records`
//! (`docs/cli/repair.md`).

use std::{collections::BTreeSet, path::Path};

use ::aletheiadb::{
    Edge, EdgeId, Node, NodeId, PropertyMapBuilder, PropertyValue, api::transaction::WriteOps,
};
use serde::Serialize;

use super::{
    AdapterError, AdapterResult, EmbeddedAletheiaSink, IndexesOnClose, acquire_write_lease,
    classify_store_error, copy_store_for_read, read_back_error, temporal_read_key_from_properties,
};
use crate::{daemon::IngestDomain, schema_constraints::TOMBSTONE_LABEL};

/// Whether a stored record is a graph node, an edge or a tombstone.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredRecordType {
    /// A graph node record.
    Node,
    /// A deletion marker, stored as a node.
    Tombstone,
    /// A graph edge record.
    Edge,
}

/// Why a stored record does not decode.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UndecodableReason {
    /// The record has no readable record ID.
    MissingRecordId,
    /// A property is missing or holds a value that no Egregore build writes.
    UndecodableProperty,
}

/// What `--confirm` does with an undecodable record.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordRepairAction {
    /// Delete the stored version. Ingesting its source again restores it.
    Retire,
    /// Drop the tombstone's producer, give a damaged write sequence the newest
    /// value in the store, and keep the rest in place, so what it deleted
    /// stays deleted.
    RewriteTombstone,
    /// Nothing: an edge that this repair must not change (of a newer build, or
    /// not written by Egregore) ends at the node, and would go away with it.
    KeepProtectedEdge,
}

/// One stored record that does not decode. Holds no stored text apart from a
/// record ID of a known domain.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct UndecodableRecord {
    /// Node, edge or tombstone.
    pub record_type: StoredRecordType,
    /// The storage engine's own ID. Node and edge IDs are separate sequences.
    pub storage_id: u64,
    /// The stored record ID, when it is an ID of a known domain. Damage can
    /// swap one stored string for another, so this can name the wrong record.
    pub record_id: Option<String>,
    /// The domain of `record_id`.
    pub domain: Option<&'static str>,
    /// Why the record does not decode.
    pub reason: UndecodableReason,
    /// The property that failed first, when the failure names one.
    pub property: Option<String>,
    /// What `--confirm` does with the record.
    pub action: RecordRepairAction,
}

/// The result of reading every stored record once.
#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize)]
pub struct StoredRecordScan {
    /// Nodes and tombstones read.
    pub scanned_nodes: usize,
    /// Edges read.
    pub scanned_edges: usize,
    /// Nodes and edges with no Egregore property at all. Never changed.
    pub foreign_entities: usize,
    /// Records of a schema version this build does not know. Never changed.
    pub unknown_versions: usize,
    /// Readable edges that go away with an undecodable node at an end of them.
    pub attached_edges: usize,
    /// The undecodable records, nodes before edges, by storage ID.
    pub undecodable: Vec<UndecodableRecord>,
}

/// The report of one `eg repair run --records` session.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct StoredRecordRepairReport {
    /// The store before any change.
    pub scan: StoredRecordScan,
    /// Whether the store was changed.
    pub mutated: bool,
    /// The store after the change, read again from disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_scan: Option<StoredRecordScan>,
}

/// Reads every record of a private copy of the store. Changes nothing.
///
/// # Errors
///
/// Returns an error when the store cannot be copied or opened.
pub fn scan_stored_records(data_dir: &Path) -> AdapterResult<StoredRecordScan> {
    let (_copy, root) = copy_store_for_read(data_dir)?;
    EmbeddedAletheiaSink::open_unindexed(&root, None, None, IndexesOnClose::Leave)?
        .scan_undecodable()
}

/// Takes every undecodable record out of the store, in one transaction, under
/// the store's write lease.
///
/// # Errors
///
/// Returns [`AdapterError::Contended`] when another writer or a daemon owns
/// the store, and an error when the store cannot be opened or written.
pub fn repair_stored_records(data_dir: &Path) -> AdapterResult<StoredRecordRepairReport> {
    if !data_dir.is_dir() {
        return Err(AdapterError::Rejected {
            record_id: "embedded-store".to_owned(),
            message: format!("embedded store {} is not a directory", data_dir.display()),
        });
    }
    if let Some(message) = crate::repair::embedded_open_repair_gate(data_dir) {
        return Err(AdapterError::Contended {
            data_dir: data_dir.display().to_string(),
            message,
        });
    }
    let lease = acquire_write_lease(data_dir)?;
    let sink =
        EmbeddedAletheiaSink::open_unindexed(data_dir, Some(lease), None, IndexesOnClose::Persist)?;
    let scan = sink.scan_undecodable()?;
    let is_repairable =
        |row: &UndecodableRecord| row.action != RecordRepairAction::KeepProtectedEdge;
    if !scan.undecodable.iter().any(is_repairable) {
        return Ok(StoredRecordRepairReport {
            scan,
            mutated: false,
            post_scan: None,
        });
    }
    sink.retire_undecodable(&scan)?;
    sink.persist_indexes()?;
    drop(sink);
    let post_scan = scan_stored_records(data_dir)?;
    Ok(StoredRecordRepairReport {
        scan,
        mutated: true,
        post_scan: Some(post_scan),
    })
}

/// What one stored record reads as.
enum Verdict {
    Readable,
    Foreign,
    UnknownVersion,
    Undecodable {
        record_id: Option<String>,
        reason: UndecodableReason,
        property: Option<String>,
    },
}

impl Verdict {
    fn of<'a>(
        get: impl Fn(&str) -> Option<&'a PropertyValue>,
        decode: impl FnOnce(&str) -> AdapterResult<bool>,
    ) -> Self {
        let Some(record_id) = get("codegraph_id").and_then(PropertyValue::as_str) else {
            return if RECORD_PROPERTIES.iter().any(|key| get(key).is_some()) {
                Self::Undecodable {
                    record_id: None,
                    reason: UndecodableReason::MissingRecordId,
                    property: Some("codegraph_id".to_owned()),
                }
            } else {
                Self::Foreign
            };
        };
        match decode(record_id) {
            Ok(true) => Self::Readable,
            Ok(false) => Self::UnknownVersion,
            Err(error) => Self::Undecodable {
                record_id: known_record_id(record_id).map(str::to_owned),
                reason: UndecodableReason::UndecodableProperty,
                property: match &error {
                    AdapterError::ReadBack { message, .. } => failed_property(message),
                    _ => None,
                },
            },
        }
    }
}

/// Properties that only an Egregore write puts on a node or an edge. One of
/// them on an entity without a record ID marks a damaged record; an entity
/// with none belongs to another user of the same `AletheiaDB` store.
const RECORD_PROPERTIES: [&str; 3] = ["record_type", "egregore_seq", "producer_json"];

impl StoredRecordScan {
    fn count(
        &mut self,
        verdict: Verdict,
        record_type: StoredRecordType,
        storage_id: u64,
        action: RecordRepairAction,
    ) {
        match verdict {
            Verdict::Readable => {}
            Verdict::Foreign => self.foreign_entities += 1,
            Verdict::UnknownVersion => self.unknown_versions += 1,
            Verdict::Undecodable {
                record_id,
                reason,
                property,
            } => self.undecodable.push(UndecodableRecord {
                record_type,
                storage_id,
                domain: record_id
                    .as_deref()
                    .and_then(IngestDomain::of_id)
                    .map(IngestDomain::as_str),
                record_id,
                reason,
                property,
                action,
            }),
        }
    }
}

impl EmbeddedAletheiaSink {
    fn scan_undecodable(&self) -> AdapterResult<StoredRecordScan> {
        let mut scan = StoredRecordScan::default();
        let mut node_ids = self.view_node_ids();
        node_ids.sort_unstable();
        let mut edge_ids = BTreeSet::new();
        for node_id in node_ids {
            edge_ids.extend(self.view_outgoing_edges(node_id));
            let node = self
                .view_node(node_id)
                .map_err(|error| read_back_error("embedded-store", error.to_string()))?;
            if super::versions::is_bookkeeping(&node) {
                continue;
            }
            let is_tombstone = node.has_label_str(TOMBSTONE_LABEL)
                || text(&node, "record_type") == Some("tombstone");
            let verdict = Verdict::of(
                |key| node.get_property(key),
                |record_id| {
                    Ok(self.node_decodes(record_id, node_id, &node, is_tombstone)?
                        && self.node_versions_decode(record_id, &node)?)
                },
            );
            let (record_type, action) = if !is_tombstone {
                (StoredRecordType::Node, RecordRepairAction::Retire)
            } else if deletes_without_producer(&node) {
                (
                    StoredRecordType::Tombstone,
                    RecordRepairAction::RewriteTombstone,
                )
            } else {
                (StoredRecordType::Tombstone, RecordRepairAction::Retire)
            };
            scan.scanned_nodes += 1;
            scan.count(verdict, record_type, node_id.as_u64(), action);
        }

        let retired_nodes: BTreeSet<u64> = scan
            .undecodable
            .iter()
            .filter(|row| row.action == RecordRepairAction::Retire)
            .map(|row| row.storage_id)
            .collect();
        let mut kept_nodes = BTreeSet::new();
        let mut readable_edges = Vec::new();
        for edge_id in edge_ids {
            let edge = self
                .view_edge(edge_id)
                .map_err(|error| read_back_error("embedded-store", error.to_string()))?;
            let verdict = Verdict::of(
                |key| edge.get_property(key),
                |record_id| {
                    let version = Self::edge_record_version_from_properties(&edge, record_id)?;
                    if !crate::schema_version::is_known_record_version(&version) {
                        return Ok(false);
                    }
                    self.read_edge_record_internal(record_id, edge_id)?;
                    check_write_seq(record_id, edge.get_property("egregore_seq"))?;
                    self.edge_versions_decode(record_id, &edge)
                },
            );
            let ends = [edge.source.as_u64(), edge.target.as_u64()];
            match verdict {
                Verdict::Readable => readable_edges.push(ends),
                Verdict::Foreign | Verdict::UnknownVersion => {
                    kept_nodes.extend(ends.into_iter().filter(|id| retired_nodes.contains(id)));
                }
                Verdict::Undecodable { .. } => {}
            }
            scan.scanned_edges += 1;
            scan.count(
                verdict,
                StoredRecordType::Edge,
                edge_id.as_u64(),
                RecordRepairAction::Retire,
            );
        }
        for row in &mut scan.undecodable {
            if row.record_type != StoredRecordType::Edge && kept_nodes.contains(&row.storage_id) {
                row.action = RecordRepairAction::KeepProtectedEdge;
            }
        }
        let is_retired = |id: &u64| retired_nodes.contains(id) && !kept_nodes.contains(id);
        scan.attached_edges = readable_edges
            .iter()
            .filter(|ends| ends.iter().any(is_retired))
            .count();
        Ok(scan)
    }

    /// Whether the node reads as a record of a known version (`false`: of an
    /// unknown one). Checks what an open reads as well as what a query reads.
    fn node_decodes(
        &self,
        record_id: &str,
        node_id: NodeId,
        node: &Node,
        is_tombstone: bool,
    ) -> AdapterResult<bool> {
        let record_type = if is_tombstone { "tombstone" } else { "node" };
        let version =
            Self::node_record_version_from_properties(node, record_id, Some(record_type))?;
        if !crate::schema_version::is_known_record_version(&version) {
            return Ok(false);
        }
        if text(node, "record_type") != Some(record_type) {
            return Err(read_back_error(record_id, "record_type invalid"));
        }
        if is_tombstone {
            self.read_tombstone_record_internal(record_id, node_id)?;
        } else {
            temporal_read_key_from_properties(record_id, |key| node.get_property(key))?;
            self.read_node_record_internal(record_id, node_id)?;
        }
        check_write_seq(record_id, node.get_property("egregore_seq"))?;
        Ok(true)
    }

    /// Whether every version of a node of the version layout (ADR 0025)
    /// reads as a record of a known version. History reads need each of them.
    fn node_versions_decode(&self, record_id: &str, node: &Node) -> AdapterResult<bool> {
        if node.get_property(super::versions::LINE_PROPERTY).is_none() {
            return Ok(true);
        }
        let history = self
            .db
            .get_node_history(node.id)
            .map_err(|error| read_back_error(record_id, error.to_string()))?;
        let mut past = node.clone();
        for version in history.versions {
            past.properties = version.properties;
            let known = Self::node_record_version_from_properties(&past, record_id, Some("node"))?;
            if !crate::schema_version::is_known_record_version(&known) {
                return Ok(false);
            }
            Self::decode_node(record_id, &past)?;
        }
        Ok(true)
    }

    /// [`Self::node_versions_decode`] for an edge.
    fn edge_versions_decode(&self, record_id: &str, edge: &Edge) -> AdapterResult<bool> {
        if edge.get_property(super::versions::LINE_PROPERTY).is_none() {
            return Ok(true);
        }
        let history = self
            .db
            .get_edge_history(edge.id)
            .map_err(|error| read_back_error(record_id, error.to_string()))?;
        let mut past = edge.clone();
        for version in history.versions {
            past.properties = version.properties;
            let known = Self::edge_record_version_from_properties(&past, record_id)?;
            if !crate::schema_version::is_known_record_version(&known) {
                return Ok(false);
            }
            Self::decode_edge(record_id, &past)?;
        }
        Ok(true)
    }

    /// The highest readable write sequence in the store. A tombstone that gets
    /// it is older than no stored write, so it deletes its target.
    fn newest_write_seq(&self) -> AdapterResult<u64> {
        let unreadable =
            |error: ::aletheiadb::core::Error| read_back_error("embedded-store", error.to_string());
        let mut newest = 0;
        for node_id in self.view_node_ids() {
            let node = self.view_node(node_id).map_err(unreadable)?;
            newest = newest.max(write_seq(node.get_property("egregore_seq")).unwrap_or(0));
            for edge_id in self.view_outgoing_edges(node_id) {
                let edge = self.view_edge(edge_id).map_err(unreadable)?;
                newest = newest.max(write_seq(edge.get_property("egregore_seq")).unwrap_or(0));
            }
        }
        Ok(newest)
    }

    fn retire_undecodable(&self, scan: &StoredRecordScan) -> AdapterResult<()> {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        let mut rewrites = Vec::new();
        for row in &scan.undecodable {
            let invalid = |error: ::aletheiadb::core::Error| {
                read_back_error("embedded-store", error.to_string())
            };
            if row.record_type == StoredRecordType::Edge {
                edges.push(EdgeId::new(row.storage_id).map_err(|e| invalid(e.into()))?);
                continue;
            }
            let node_id = NodeId::new(row.storage_id).map_err(|e| invalid(e.into()))?;
            match row.action {
                RecordRepairAction::Retire => nodes.push(node_id),
                RecordRepairAction::RewriteTombstone => rewrites.push(node_id),
                RecordRepairAction::KeepProtectedEdge => {}
            }
        }
        // The cascade below deletes the damaged edges of a damaged node, and
        // one transaction must not delete an edge twice.
        let doomed: BTreeSet<NodeId> = nodes.iter().copied().collect();
        let mut loose_edges = Vec::new();
        for edge_id in edges {
            let edge = self
                .view_edge(edge_id)
                .map_err(|error| read_back_error("embedded-store", error.to_string()))?;
            if !doomed.contains(&edge.source) && !doomed.contains(&edge.target) {
                loose_edges.push(edge_id);
            }
        }
        let mut damaged_seqs = BTreeSet::new();
        for &node_id in &rewrites {
            let node = self
                .view_node(node_id)
                .map_err(|error| read_back_error("embedded-store", error.to_string()))?;
            if check_write_seq("", node.get_property("egregore_seq")).is_err() {
                damaged_seqs.insert(node_id);
            }
        }
        let newest_seq = if damaged_seqs.is_empty() {
            String::new()
        } else {
            self.newest_write_seq()?.to_string()
        };
        self.db
            .write(|tx| {
                for edge_id in loose_edges {
                    tx.delete_edge(edge_id)?;
                }
                for node_id in nodes {
                    tx.delete_node_cascade(node_id)?;
                }
                for node_id in rewrites {
                    tx.remove_node_property(node_id, "producer_json")?;
                    if damaged_seqs.contains(&node_id) {
                        let newest = PropertyMapBuilder::new()
                            .insert("egregore_seq", newest_seq.as_str())
                            .build();
                        tx.update_node(node_id, newest)?;
                    }
                }
                Ok(())
            })
            .map_err(|error: ::aletheiadb::core::Error| {
                classify_store_error("embedded-store", error.to_string())
            })
    }
}

/// Whether the tombstone still says what it deleted, and when, so that
/// a rewrite of its producer and write sequence makes it readable.
fn deletes_without_producer(node: &Node) -> bool {
    let is_record_id = |key| text(node, key).and_then(known_record_id).is_some();
    is_record_id("codegraph_id")
        && is_record_id("deleted_id")
        && text(node, "record_type") == Some("tombstone")
        && text(node, "summary").is_some()
        && node
            .get_property("schema_version")
            .and_then(PropertyValue::as_int)
            .is_some_and(|version| u32::try_from(version).is_ok())
}

/// Fails on a write sequence that no Egregore build writes. An open fails on
/// one that is not text, and reads one that is not a number as absent, which
/// brings back an edge that a tombstone deleted. No record read looks at it.
fn check_write_seq(record_id: &str, value: Option<&PropertyValue>) -> AdapterResult<()> {
    if value.is_none() || write_seq(value).is_some() {
        Ok(())
    } else {
        Err(read_back_error(record_id, "egregore_seq invalid"))
    }
}

fn write_seq(value: Option<&PropertyValue>) -> Option<u64> {
    value?.as_str()?.parse().ok()
}

fn text<'a>(node: &'a Node, key: &str) -> Option<&'a str> {
    node.get_property(key).and_then(PropertyValue::as_str)
}

/// `value` when it has the form of a record ID of a known domain. Any other
/// value can be stored free text that damage put in the place of the ID, so
/// no diagnostic repeats it.
pub(super) fn known_record_id(value: &str) -> Option<&str> {
    let is_handle = value.chars().all(|c| !c.is_control() && !c.is_whitespace());
    (is_handle && IngestDomain::of_id(value).is_some()).then_some(value)
}

/// The property that a read-back message of this adapter names. Never returns
/// the rest of the message, which can repeat the stored value.
fn failed_property(message: &str) -> Option<String> {
    let words: Vec<&str> = message.split_whitespace().collect();
    let name = match words.as_slice() {
        ["unknown", "embedded", "node", "kind", ..] => "kind",
        ["unknown", "embedded", "edge", "label", ..] => "label",
        [name, "invalid" | "invalid:" | "parse", ..] => name,
        _ => {
            let at = words.iter().position(|word| *word == "property")?;
            words.get(at + 1)?
        }
    };
    name.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        .then(|| name.to_owned())
}

#[cfg(test)]
mod tests;
