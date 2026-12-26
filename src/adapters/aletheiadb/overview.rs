//! A pass over every node of a store that decodes no record.
//!
//! A decoded record takes about 3 KB, and a store holds hundreds of thousands
//! of them. The engine lends each stored node instead, and this pass reads the
//! few fields that a list of the store matches and counts.
//!
//! It shows the versions that [`EmbeddedAletheiaSink::visit_current_records`]
//! gives, so a list agrees with a full read.

use std::{collections::BTreeSet, sync::Arc};

use ::aletheiadb::{EdgeId, Node, NodeId, PropertyValue};

use super::{
    AdapterResult, EmbeddedAletheiaSink, neighborhood::Selection, parse_edge_label,
    parse_node_kind, read_back_error, required_u32_property, shared_text,
};
use crate::{
    ir::{EdgeLabel, GraphRecord, LogPayload, NodeKind},
    record_shape::{EdgeShape, NodeShape, RecordShape, Shape},
    schema_version::{is_accepted_version, node_domain},
};

const PASS: &str = "overview";

/// How many nodes go by between two calls of `keep_on`.
const KEEP_ON_EVERY: usize = 1024;

/// What says which repository owns a node, and no more: the input of
/// [`RepositoryIndex::build_from`](crate::query::RepositoryIndex::build_from).
pub enum OwnershipRecord {
    /// A node whose owner a payload names, or a repository.
    Whole(Box<GraphRecord>),
    /// Any other node.
    Node {
        /// The record ID.
        id: Arc<str>,
        /// The kind.
        kind: NodeKind,
        /// The path of a file or a diagnostic.
        path: Option<Arc<str>>,
        /// The repository that a log node names.
        log_repository: Option<Arc<str>>,
    },
    /// An edge between a container and its content, or from a drift node.
    Edge {
        /// The record ID.
        id: Arc<str>,
        /// The label.
        label: EdgeLabel,
        /// The record ID of the source.
        source: Arc<str>,
        /// The record ID of the target.
        target: Arc<str>,
    },
}

impl RecordShape for OwnershipRecord {
    fn shape(&self) -> Shape<'_> {
        match self {
            Self::Whole(record) => record.shape(),
            Self::Node {
                id,
                kind,
                path,
                log_repository,
            } => Shape::Node(NodeShape {
                path: path.as_deref(),
                log_repository: log_repository.as_deref(),
                ..bare_node(id, *kind)
            }),
            Self::Edge {
                id,
                label,
                source,
                target,
            } => Shape::Edge(EdgeShape {
                id,
                label: *label,
                source,
                target,
                temporal: false,
            }),
        }
    }
}

const fn bare_node(id: &str, kind: NodeKind) -> NodeShape<'_> {
    NodeShape {
        id,
        kind,
        stored_domain: None,
        path: None,
        name: None,
        title: None,
        symbol_kind: None,
        summary: "",
        lines: None,
        temporal: false,
        repository_identity: None,
        source_snapshot: None,
        ingested_at: None,
        drift: None,
        log_repository: None,
    }
}

fn text<'n>(node: &'n Node, key: &str) -> Option<&'n str> {
    node.get_property(key).and_then(PropertyValue::as_str)
}

/// The text of `value` as the engine shares it.
fn shared(value: Option<&PropertyValue>) -> Option<Arc<str>> {
    match value {
        Some(PropertyValue::String(text)) => Some(Arc::clone(text)),
        _ => None,
    }
}

/// The fields of a stored node that a list matches; `None` when this build
/// does not know its schema version. The summary is empty.
fn shape_of<'n>(id: &'n str, node: &'n Node) -> AdapterResult<Option<NodeShape<'n>>> {
    let kind = text(node, "kind")
        .ok_or_else(|| read_back_error(id, "missing embedded string property kind"))?;
    let stored_domain = text(node, "domain");
    let version = required_u32_property(id, "schema_version", node.get_property("schema_version"))?;
    if !is_accepted_version(node_domain(id, kind, stored_domain), version) {
        return Ok(None);
    }
    Ok(Some(NodeShape {
        stored_domain,
        path: text(node, "repo_relative_path"),
        name: text(node, "name"),
        title: text(node, "title"),
        ..bare_node(id, parse_node_kind(id, kind)?)
    }))
}

/// The record IDs that a tombstone keeps from a client.
struct Hidden {
    /// The ones without a current-state version.
    deleted: BTreeSet<String>,
    /// The ones without any version.
    evicted: BTreeSet<String>,
}

impl EmbeddedAletheiaSink {
    fn hidden(&self) -> AdapterResult<Hidden> {
        Ok(Hidden {
            deleted: self.active_deleted_ids()?,
            evicted: self.active_eviction_tombstoned_ids()?,
        })
    }

    /// The versions of `id` that a client may see, from the first write to the
    /// last. A version that this build does not know is one of them.
    fn visible_versions(&self, id: &str, hidden: &Hidden) -> AdapterResult<Vec<NodeId>> {
        let deleted = hidden.deleted.contains(id);
        if id.starts_with("project:v1:") {
            // A project record is written again to change it, and each write
            // counts.
            let mut versions: Vec<NodeId> = if deleted {
                Vec::new()
            } else {
                self.node_lookup.nodes_of(id).collect()
            };
            versions.sort_unstable();
            return Ok(versions);
        }
        let mut versions: Vec<NodeId> = Vec::new();
        if !hidden.evicted.contains(id) {
            versions.extend(self.node_lookup.commit_nodes_of(id));
        }
        if !deleted {
            versions.extend(self.node_lookup.non_temporal_node(id));
        }
        if versions.len() > 1 {
            let mut written = versions
                .into_iter()
                .map(|node| Ok((self.node_write_seq(PASS, node)?, node)))
                .collect::<AdapterResult<Vec<_>>>()?;
            written.sort_unstable();
            versions = written.into_iter().map(|(_, node)| node).collect();
        }
        Ok(versions)
    }

    /// The ID of every stored node record, in order.
    fn node_record_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.node_lookup.record_ids().collect();
        if self.has_versioned_history() {
            ids.extend(self.history.node_records());
            ids.sort_unstable();
            ids.dedup();
        }
        ids
    }

    /// The nodes that hold a versioned history of `id`. The fields that a
    /// list matches are part of the ID, so any version tells them.
    fn versioned_nodes(&self, id: &str, hidden: &Hidden) -> BTreeSet<NodeId> {
        if hidden.evicted.contains(id) {
            return BTreeSet::new();
        }
        self.history.nodes_of(id)
    }

    fn lend_node<T>(
        &self,
        node: NodeId,
        read: impl FnOnce(&Node) -> AdapterResult<T>,
    ) -> AdapterResult<T> {
        self.db
            .with_node(node, read)
            .map_err(|error| read_back_error(PASS, error.to_string()))?
    }

    /// Gives `visit` the current version of each live node, in the order of
    /// the record IDs, with the fields that a list matches: the ID, the kind,
    /// the domain, the name, the path and the title.
    ///
    /// `keep_on` runs now and then, and its error ends the pass.
    pub(crate) fn visit_node_shapes(
        &self,
        mut keep_on: impl FnMut() -> AdapterResult<()>,
        mut visit: impl FnMut(&NodeShape<'_>),
    ) -> AdapterResult<()> {
        let hidden = self.hidden()?;
        for (number, id) in self.node_record_ids().into_iter().enumerate() {
            if number % KEEP_ON_EVERY == 0 {
                keep_on()?;
            }
            let ordinary = self.visible_versions(id, &hidden)?;
            let versioned = self.versioned_nodes(id, &hidden);
            for node in ordinary.into_iter().rev().chain(versioned) {
                let known = self.lend_node(node, |node| {
                    let shape = shape_of(id, node)?;
                    Ok(shape.map(|shape| visit(&shape)).is_some())
                })?;
                if known {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Every fact of the store that says which repository owns a node.
    ///
    /// `keep_on` runs now and then, and its error ends the pass.
    pub(crate) fn ownership_records(
        &self,
        mut keep_on: impl FnMut() -> AdapterResult<()>,
    ) -> AdapterResult<Vec<OwnershipRecord>> {
        let hidden = self.hidden()?;
        let mut records = Vec::new();
        for (number, id) in self.node_record_ids().into_iter().enumerate() {
            if number % KEEP_ON_EVERY == 0 {
                keep_on()?;
            }
            for node in self.visible_versions(id, &hidden)? {
                let Some(kind) =
                    self.lend_node(node, |node| Ok(shape_of(id, node)?.map(|shape| shape.kind)))?
                else {
                    continue;
                };
                records.push(match kind {
                    NodeKind::Repository | NodeKind::SemanticDrift => {
                        OwnershipRecord::Whole(Box::new(self.read_node_record(id, node)?))
                    }
                    _ => self.lend_node(node, |node| owned_node(id, kind, node))?,
                });
            }
        }
        self.versioned_ownership(&hidden, &mut keep_on, &mut records)?;
        for (number, (id, versions)) in self.edge_ids_by_record.iter().enumerate() {
            if number % KEEP_ON_EVERY == 0 {
                keep_on()?;
            }
            // Every version of an edge has the same label.
            if !versions
                .first()
                .map_or(Ok(false), |&edge| self.tells_the_owner(id, edge))?
            {
                continue;
            }
            let only = Selection {
                nodes: BTreeSet::new(),
                edges: BTreeSet::from([id.to_owned()]),
            };
            for (id, edge) in self.latest_edge_versions(&hidden.deleted, Some(&only))? {
                if self.is_known_edge(&id, edge)? {
                    records.push(self.owning_edge(&id, edge)?);
                }
            }
        }
        Ok(records)
    }

    /// The part of [`Self::ownership_records`] that a versioned history has.
    fn versioned_ownership(
        &self,
        hidden: &Hidden,
        keep_on: &mut impl FnMut() -> AdapterResult<()>,
        records: &mut Vec<OwnershipRecord>,
    ) -> AdapterResult<()> {
        for (number, id) in self.history.node_records().enumerate() {
            if number % KEEP_ON_EVERY == 0 {
                keep_on()?;
            }
            for node in self.versioned_nodes(id, hidden) {
                let Some(kind) =
                    self.lend_node(node, |node| Ok(shape_of(id, node)?.map(|shape| shape.kind)))?
                else {
                    continue;
                };
                if matches!(kind, NodeKind::Repository | NodeKind::SemanticDrift) {
                    let whole = self.history_observations(id)?.into_iter();
                    records.extend(whole.map(|record| OwnershipRecord::Whole(Box::new(record))));
                    break;
                }
                records.push(self.lend_node(node, |node| owned_node(id, kind, node))?);
            }
        }
        for (number, (id, edge)) in self.history.edge_records().enumerate() {
            if number % KEEP_ON_EVERY == 0 {
                keep_on()?;
            }
            if !hidden.evicted.contains(id)
                && self.tells_the_owner(id, edge)?
                && self.is_known_edge(id, edge)?
            {
                records.push(self.owning_edge(id, edge)?);
            }
        }
        Ok(())
    }

    /// Whether the label of `edge` can say who owns a node.
    fn tells_the_owner(&self, id: &str, edge: EdgeId) -> AdapterResult<bool> {
        let edge = self
            .view_edge(edge)
            .map_err(|error| read_back_error(id, error.to_string()))?;
        Ok(matches!(
            edge.get_property("label").and_then(PropertyValue::as_str),
            Some("CONTAINS" | "DEFINES" | "IMPORTS" | "DRIFTS_FROM")
        ))
    }

    fn owning_edge(&self, id: &str, edge: EdgeId) -> AdapterResult<OwnershipRecord> {
        let edge = self
            .view_edge(edge)
            .map_err(|error| read_back_error(id, error.to_string()))?;
        let field = |key: &str| {
            shared(edge.get_property(key))
                .ok_or_else(|| read_back_error(id, format!("missing {key}")))
        };
        Ok(OwnershipRecord::Edge {
            id: field("codegraph_id")?,
            label: parse_edge_label(id, &field("label")?)?,
            source: field("source_codegraph_id")?,
            target: field("target_codegraph_id")?,
        })
    }
}

fn owned_node(id: &str, kind: NodeKind, node: &Node) -> AdapterResult<OwnershipRecord> {
    let log_repository = text(node, "log_json")
        .map(serde_json::from_str::<LogPayload>)
        .transpose()
        .map_err(|error| read_back_error(id, format!("log_json invalid: {error}")))?
        .map(|log| shared_text(log.repository_id()));
    Ok(OwnershipRecord::Node {
        id: shared(node.get_property("codegraph_id")).unwrap_or_else(|| shared_text(id)),
        kind,
        path: shared(
            node.get_property("repo_relative_path")
                .filter(|_| matches!(kind, NodeKind::File | NodeKind::Diagnostic)),
        ),
        log_repository,
    })
}
