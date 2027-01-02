//! The read side for questions: find a node through an index, then follow its
//! links.
//!
//! Nothing here reads a label from end to end. [`Store::ask`] runs a query that
//! the caller wrote, so the caller keeps its list of queries and checks each
//! one with [`Store::explain`].

use std::collections::HashMap;

use aletheiadb::core::GLOBAL_INTERNER;
use aletheiadb::cypher::CypherParameterValue;
use aletheiadb::query::executor::EntityResult;
use aletheiadb::{Edge, EdgeId, NodeId, PropertyMap, PropertyValue, QueryResults, StorageError};

use super::question::Cell;
use super::{Store, all_known, damaged, state};
use crate::engine::store::batch::NodeRef;
use crate::engine::store::error::StoreError;
use crate::engine::store::schema::{EdgeLabel, KEY, NodeLabel, SINCE};
use crate::engine::store::time::ValidTime;
use crate::engine::store::value::Value;

/// The properties of a node or an edge as the store has them. A clone shares
/// them.
#[derive(Debug, Clone)]
pub struct Stored(pub(super) PropertyMap);

impl Stored {
    /// A text, or `None` when it is not there.
    #[must_use]
    pub fn text(&self, name: &str) -> Option<&str> {
        match self.0.get(name) {
            Some(PropertyValue::String(text)) => Some(text),
            _ => None,
        }
    }

    /// A whole number, or `None` when it is not there.
    #[must_use]
    pub fn integer(&self, name: &str) -> Option<i64> {
        match self.0.get(name) {
            Some(PropertyValue::Int(number)) => Some(*number),
            _ => None,
        }
    }

    /// Yes or no, or `None` when it is not there.
    #[must_use]
    pub fn flag(&self, name: &str) -> Option<bool> {
        match self.0.get(name) {
            Some(PropertyValue::Bool(flag)) => Some(*flag),
            _ => None,
        }
    }

    /// Every property, by name.
    #[must_use]
    pub fn properties(&self) -> Vec<(String, Cell)> {
        let mut all: Vec<(String, Cell)> = self
            .0
            .iter()
            .filter_map(|(name, value)| {
                let name = GLOBAL_INTERNER.resolve_with(*name, str::to_owned)?;
                Some((name, Cell::from(value)))
            })
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    /// Packed data, or `None` when it is not there.
    #[must_use]
    pub fn bytes(&self, name: &str) -> Option<&[u8]> {
        match self.0.get(name) {
            Some(PropertyValue::Bytes(bytes)) => Some(bytes),
            _ => None,
        }
    }
}

/// A node with its content. It can be deleted: see [`Entry::live`].
#[derive(Debug, Clone)]
pub struct Entry {
    id: NodeId,
    /// Its label.
    pub label: NodeLabel,
    /// The time from which this version is true.
    pub since: ValidTime,
    /// `false` when it is deleted. The content is then what it had before,
    /// unless it was [erased](Entry::is_erased).
    pub live: bool,
    /// Its content.
    pub stored: Stored,
}

impl Entry {
    /// Its key.
    #[must_use]
    pub fn key(&self) -> &str {
        self.stored.text(KEY).unwrap_or_default()
    }

    /// Whether somebody took it back or forgot it: then only its key is left.
    /// See [`Batch::erase`](crate::engine::store::Batch::erase).
    #[must_use]
    pub fn is_erased(&self) -> bool {
        !self.live && self.stored.0.len() == super::plan::OWN
    }

    /// Its label and key.
    #[must_use]
    pub fn node(&self) -> NodeRef {
        NodeRef::new(self.label, self.key())
    }

    /// Stands for the node while the store is open. It takes no memory to keep.
    #[must_use]
    pub const fn id(&self) -> EntryId {
        EntryId(self.id)
    }
}

/// Stands for a node while the store is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryId(pub(super) NodeId);

/// Which links of a node to follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Way {
    /// Those that end at it.
    In,
    /// Those that start at it.
    Out,
}

/// One live link of a node.
#[derive(Debug, Clone)]
pub struct Arrow {
    /// The node at the other end.
    pub other: EntryId,
    /// The content of the link.
    pub stored: Stored,
}

/// Values for the parameters of a query, by name.
pub type Parameters<'a> = &'a [(&'a str, Value)];

impl Store {
    /// The node with this label and key, deleted or not.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn entry(&self, node: &NodeRef) -> Result<Option<Entry>, StoreError> {
        self.id(node)?
            .map(|id| self.read_entry(EntryId(id)))
            .transpose()
    }

    /// The node that `id` stands for.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn read_entry(&self, id: EntryId) -> Result<Entry, StoreError> {
        let node = self.db.get_node(id.0)?;
        let label = label_of(|name| node.has_label_str(name))?;
        entry(id.0, label, node.properties)
    }

    /// The node as it was `at` a time, as the store knew it at the time
    /// `known`, or as it knows it now. `None` when it was not there yet.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn entry_at(
        &self,
        node: &NodeRef,
        at: ValidTime,
        known: Option<ValidTime>,
    ) -> Result<Option<Entry>, StoreError> {
        let Some(id) = self.id(node)? else {
            return Ok(None);
        };
        let known = known.map_or_else(all_known, ValidTime::stamp);
        match self.db.get_node_at_time(id, at.stamp(), known) {
            Ok(past) => entry(id, node.label, past.properties).map(Some),
            Err(aletheiadb::Error::Storage(StorageError::NodeNotFound(_))) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// When the store learned what this version of a node says, as it knew it
    /// at the time `known`. `None` when it did not know it then.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn learned(
        &self,
        version: &Entry,
        known: Option<ValidTime>,
    ) -> Result<Option<ValidTime>, StoreError> {
        let known = known.map_or(i64::MAX, ValidTime::micros);
        let history = self.db.get_node_history(version.id)?;
        let of_version = history.versions.iter().filter(|stored| {
            matches!(stored.properties.get(SINCE), Some(PropertyValue::Int(since))
                if *since == version.since.micros())
        });
        Ok(of_version
            .map(|stored| stored.temporal.transaction_time().start().wallclock())
            .filter(|learned| *learned <= known)
            .max()
            .map(ValidTime::from_micros))
    }

    /// The node as the store had it at the time `known`, by what it knew then.
    /// `None` when it had none, or had a deleted one.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn known(&self, node: &Entry, known: ValidTime) -> Result<Option<Entry>, StoreError> {
        let history = self.db.get_node_history(node.id)?;
        let of_then = history.versions.into_iter().rfind(|stored| {
            stored.temporal.transaction_time().start().wallclock() <= known.micros()
        });
        let of_then = of_then.map(|stored| entry(node.id, node.label, stored.properties));
        Ok(of_then.transpose()?.filter(|entry| entry.live))
    }

    /// Each version of a node, the oldest first. A deletion is one. A version
    /// that a [correction](crate::engine::store::Batch::correcting) replaced
    /// is not.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn past(&self, id: EntryId) -> Result<Vec<Entry>, StoreError> {
        let node = self.db.get_node(id.0)?;
        let label = label_of(|name| node.has_label_str(name))?;
        let mut past: Vec<Entry> = Vec::new();
        for version in self.db.get_node_history(id.0)?.versions {
            let version = entry(id.0, label, version.properties)?;
            // Only a correction has the time of the version before it.
            past.pop_if(|last| last.since == version.since);
            past.push(version);
        }
        Ok(past)
    }

    /// How many versions a node has, a deletion included.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn versions(&self, id: EntryId) -> Result<usize, StoreError> {
        Ok(self.db.get_node_history(id.0)?.versions.len())
    }

    /// The live links of a node with this label.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn arrows(
        &self,
        id: EntryId,
        way: Way,
        label: EdgeLabel,
    ) -> Result<Vec<Arrow>, StoreError> {
        self.edges(id, way, label)
            .into_iter()
            .map(|edge| Ok(arrow(self.db.get_edge(edge)?, way)))
            .collect()
    }

    /// The links of a node with this label as they were `at` a time, as the
    /// store knows it now.
    ///
    /// No index has the labels of the past, so this reads each link that the
    /// node had then.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn arrows_at(
        &self,
        id: EntryId,
        way: Way,
        label: EdgeLabel,
        at: ValidTime,
    ) -> Result<Vec<Arrow>, StoreError> {
        let arrows = self.all_arrows_at(id, way, at)?;
        let own = arrows.into_iter().filter(|(own, _)| *own == label);
        Ok(own.map(|(_, arrow)| arrow).collect())
    }

    /// Every link of a node as it was `at` a time, with its label. A caller
    /// that wants several labels reads each link once.
    ///
    /// # Errors
    ///
    /// When the store is damaged.
    pub fn all_arrows_at(
        &self,
        id: EntryId,
        way: Way,
        at: ValidTime,
    ) -> Result<Vec<(EdgeLabel, Arrow)>, StoreError> {
        let (at, known) = (at.stamp(), all_known());
        let edges = match way {
            Way::In => self.db.get_incoming_edges_at_time(id.0, at, known),
            Way::Out => self.db.get_outgoing_edges_at_time(id.0, at, known),
        };
        let mut arrows = Vec::with_capacity(edges.len());
        for edge in edges {
            let edge = self.db.get_edge_at_time(edge, at, known)?;
            let label = EdgeLabel::ALL
                .into_iter()
                .find(|label| edge.has_label_str(label.name()));
            if let Some(label) = label {
                arrows.push((label, arrow(edge, way)));
            }
        }
        Ok(arrows)
    }

    /// How many live links of a node have this label.
    #[must_use]
    pub fn degree(&self, id: EntryId, way: Way, label: EdgeLabel) -> usize {
        self.edges(id, way, label).len()
    }

    fn edges(&self, id: EntryId, way: Way, label: EdgeLabel) -> Vec<EdgeId> {
        match way {
            Way::In => self.db.get_incoming_edges_with_label(id.0, label.name()),
            Way::Out => self.db.get_outgoing_edges_with_label(id.0, label.name()),
        }
    }

    /// The nodes that a query in Cypher returns, in its order. `question` must
    /// come from the program, never from a person or an agent, because Cypher
    /// can write.
    ///
    /// # Errors
    ///
    /// When the query is wrong or returns something else than nodes.
    pub fn ask(
        &self,
        question: &'static str,
        with: Parameters<'_>,
    ) -> Result<Vec<Entry>, StoreError> {
        self.answers(question, with)?
            .map(|row| node_of(question, row?.entity))
            .collect()
    }

    /// Gives `take` each node that a query in Cypher returns, one at a time, so
    /// that a query over a whole label needs no memory for it.
    ///
    /// # Errors
    ///
    /// When the query is wrong or returns something else than nodes.
    pub fn visit(
        &self,
        question: &'static str,
        with: Parameters<'_>,
        mut take: impl FnMut(Entry),
    ) -> Result<(), StoreError> {
        for row in self.answers(question, with)? {
            take(node_of(question, row?.entity)?);
        }
        Ok(())
    }

    /// The number that a query in Cypher returns in its one row.
    ///
    /// # Errors
    ///
    /// When the query is wrong or returns something else.
    pub fn count(&self, question: &'static str, with: Parameters<'_>) -> Result<usize, StoreError> {
        let row = self.answers(question, with)?.next().transpose()?;
        let mut columns = row.and_then(|row| row.columns).unwrap_or_default();
        match columns.pop() {
            Some((_, PropertyValue::Int(count))) if columns.is_empty() => {
                Ok(usize::try_from(count).unwrap_or_default())
            }
            _ => Err(StoreError::WrongAnswer(question)),
        }
    }

    /// How the engine would run a query in Cypher. It runs nothing.
    ///
    /// # Errors
    ///
    /// When the query is wrong.
    pub fn explain(&self, question: &str, with: Parameters<'_>) -> Result<String, StoreError> {
        let rows = self
            .db
            .execute_cypher_with_params(&format!("EXPLAIN {question}"), parameters(with))?;
        let mut plan = String::new();
        for row in rows {
            for (_, value) in row?.columns.unwrap_or_default() {
                if let PropertyValue::String(text) = &value {
                    plan.push_str(text);
                    plan.push('\n');
                }
            }
        }
        Ok(plan)
    }

    fn answers(&self, question: &str, with: Parameters<'_>) -> Result<QueryResults, StoreError> {
        Ok(self
            .db
            .execute_cypher_with_params(question, parameters(with))?)
    }
}

fn arrow(edge: Edge, way: Way) -> Arrow {
    let other = match way {
        Way::In => edge.source,
        Way::Out => edge.target,
    };
    Arrow {
        other: EntryId(other),
        stored: Stored(edge.properties),
    }
}

fn node_of(question: &'static str, entity: EntityResult) -> Result<Entry, StoreError> {
    match entity {
        EntityResult::Node(node) => {
            let label = label_of(|name| node.has_label_str(name))?;
            entry(node.id, label, node.properties)
        }
        _ => Err(StoreError::WrongAnswer(question)),
    }
}

pub(super) fn parameters(with: Parameters<'_>) -> HashMap<String, CypherParameterValue> {
    with.iter()
        .filter_map(|(name, value)| {
            let value = match value {
                Value::Text(text) => CypherParameterValue::String(text.clone()),
                Value::Integer(number) => CypherParameterValue::Int(*number),
                Value::Flag(flag) => CypherParameterValue::Bool(*flag),
                // No query compares packed data.
                Value::Bytes(_) => return None,
            };
            Some(((*name).to_owned(), value))
        })
        .collect()
}

pub(super) fn label_of(has: impl Fn(&str) -> bool) -> Result<NodeLabel, StoreError> {
    NodeLabel::ALL
        .into_iter()
        .find(|label| has(label.name()))
        .ok_or_else(|| StoreError::Damaged {
            place: "a node".to_owned(),
            reason: "a label that the store never writes",
        })
}

pub(super) fn entry(
    id: NodeId,
    label: NodeLabel,
    properties: PropertyMap,
) -> Result<Entry, StoreError> {
    let stored = Stored(properties);
    let node = NodeRef::new(label, stored.text(KEY).unwrap_or_default());
    if node.key.is_empty() {
        return Err(damaged(&node, "no key"));
    }
    let (since, live) = state(&node, &stored.0)?;
    Ok(Entry {
        id,
        label,
        since,
        live,
        stored,
    })
}
