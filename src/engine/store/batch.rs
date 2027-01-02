//! What one commit or one report says.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::engine::store::error::StoreError;
use crate::engine::store::schema::{EdgeLabel, Kind, NodeLabel, Property};
use crate::engine::store::time::ValidTime;
use crate::engine::store::value::{Properties, Value};

/// Names a node: its label and its key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeRef {
    /// The label.
    pub label: NodeLabel,
    /// The key, unique in the label.
    pub key: String,
}

impl NodeRef {
    /// The node of `label` with this key.
    pub fn new(label: NodeLabel, key: impl Into<String>) -> Self {
        Self {
            label,
            key: key.into(),
        }
    }

    /// The node that a tool names `<Label>:<key>`. `None` for another text,
    /// such as the path `Symbol::new`.
    #[must_use]
    pub fn from_tool(id: &str) -> Option<Self> {
        let (label, key) = id.split_once(':')?;
        let is_key = !key.is_empty() && !key.starts_with(':');
        let label = NodeLabel::from_name(label).filter(|_| is_key)?;
        Some(Self::new(label, key))
    }
}

impl fmt::Display for NodeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {:?}", self.label.name(), self.key)
    }
}

/// Names an edge. There is at most one live edge with this name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgeRef {
    /// Where it starts.
    pub source: NodeRef,
    /// The label.
    pub label: EdgeLabel,
    /// Where it ends.
    pub target: NodeRef,
}

impl EdgeRef {
    /// The edge of `label` from `source` to `target`.
    #[must_use]
    pub const fn new(source: NodeRef, label: EdgeLabel, target: NodeRef) -> Self {
        Self {
            source,
            label,
            target,
        }
    }
}

impl fmt::Display for EdgeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} -{}-> {}",
            self.source,
            self.label.name(),
            self.target
        )
    }
}

/// What must be there and what must be gone, from one moment.
///
/// [`Store::apply`](crate::engine::store::Store::apply) writes it in one transaction: all of
/// it or nothing. Each method checks its part against the schema at once, so
/// an error names the call that made it.
#[derive(Debug, Clone)]
pub struct Batch {
    pub(in crate::engine::store) at: ValidTime,
    pub(in crate::engine::store) corrects: bool,
    /// The nodes that change at another time than `at`.
    pub(in crate::engine::store) times: BTreeMap<NodeRef, ValidTime>,
    /// `None` for a node that must be gone.
    pub(in crate::engine::store) nodes: BTreeMap<NodeRef, Option<Properties>>,
    /// Those of the nodes that must be gone whose content goes too.
    pub(in crate::engine::store) erased: BTreeSet<NodeRef>,
    /// `None` for an edge that must be gone.
    pub(in crate::engine::store) edges: BTreeMap<EdgeRef, Option<Properties>>,
}

impl Batch {
    /// An empty batch. What it says is true from `at`.
    ///
    /// A batch that changes what an earlier one wrote needs a later time. For
    /// a commit with a date that is not later, use the time of the commit
    /// before it and one microsecond. Then a read of any moment is exact.
    /// Otherwise the current state is still right, but around that moment the
    /// past can show an edge whose end is deleted.
    ///
    /// The parts of one large write can share a time.
    #[must_use]
    pub const fn new(at: ValidTime) -> Self {
        Self {
            at,
            corrects: false,
            times: BTreeMap::new(),
            nodes: BTreeMap::new(),
            erased: BTreeSet::new(),
            edges: BTreeMap::new(),
        }
    }

    /// This batch says better what the last one said, and nothing changed in
    /// the world. A better parser that reads the same commit again does this.
    ///
    /// A node or edge with other content keeps its time, so it does not look
    /// changed. What it said before stays in the database, at the time when it
    /// was written, and [`Store::history`](crate::engine::store::Store::history) leaves it
    /// out. A node or edge that was missing, or that should not be there,
    /// starts or ends at the time of the batch.
    #[must_use]
    pub const fn correcting(mut self) -> Self {
        self.corrects = true;
        self
    }

    /// The node is there, with exactly these properties.
    ///
    /// # Errors
    ///
    /// When the schema refuses it, or the batch names the node already.
    pub fn put(&mut self, node: NodeRef, properties: Properties) -> Result<&mut Self, StoreError> {
        if node.key.is_empty() {
            return Err(StoreError::EmptyKey(node.label.name()));
        }
        let schema = node.label.properties();
        check(node.label.name(), schema, &properties)?;
        if let Some(missing) = schema
            .iter()
            .find(|p| p.fixed && !properties.contains_key(p.name))
        {
            return Err(StoreError::MissingProperty {
                node,
                property: missing.name,
            });
        }
        self.node(node, Some(properties))
    }

    /// The node is gone, and so is each edge at it. Its last content stays
    /// searchable, as [`Found::Deleted`](crate::engine::store::Found::Deleted). When the node
    /// comes back, its edges must be given again.
    ///
    /// # Errors
    ///
    /// When the batch names the node already.
    pub fn remove(&mut self, node: NodeRef) -> Result<&mut Self, StoreError> {
        self.node(node, None)
    }

    /// The node is gone, as after [`Batch::remove`], and so is its last content.
    /// That is for what somebody took back or forgot. No read of the current
    /// state finds it, also not by a filter: only the key is left. The versions
    /// of the past keep it.
    ///
    /// # Errors
    ///
    /// When the batch names the node already.
    pub fn erase(&mut self, node: NodeRef) -> Result<&mut Self, StoreError> {
        self.node(node.clone(), None)?;
        self.erased.insert(node);
        Ok(self)
    }

    /// What the batch says of the node is true from `at`. Reports of many
    /// moments can then share one transaction. The time of the batch must not
    /// be later. An edge of the batch changes at the later time of its ends.
    pub fn date(&mut self, node: NodeRef, at: ValidTime) -> &mut Self {
        self.times.insert(node, at);
        self
    }

    /// The time from which what the batch says of an edge is true.
    pub(in crate::engine::store) fn edge_time(&self, edge: &EdgeRef) -> ValidTime {
        let time = |node| self.times.get(node).copied().unwrap_or(self.at);
        time(&edge.source).max(time(&edge.target))
    }

    /// The edge is there, with exactly these properties.
    ///
    /// # Errors
    ///
    /// When the schema refuses it, or the batch names the edge already.
    pub fn link(&mut self, edge: EdgeRef, properties: Properties) -> Result<&mut Self, StoreError> {
        if !edge.label.joins(edge.source.label, edge.target.label) {
            return Err(StoreError::WrongEnds(edge));
        }
        check(edge.label.name(), edge.label.properties(), &properties)?;
        self.edge(edge, Some(properties))
    }

    /// The edge is gone.
    ///
    /// # Errors
    ///
    /// When the batch names the edge already.
    pub fn unlink(&mut self, edge: EdgeRef) -> Result<&mut Self, StoreError> {
        self.edge(edge, None)
    }

    fn node(&mut self, node: NodeRef, wanted: Option<Properties>) -> Result<&mut Self, StoreError> {
        if self.nodes.contains_key(&node) {
            return Err(StoreError::NodeTwice(node));
        }
        self.nodes.insert(node, wanted);
        Ok(self)
    }

    fn edge(&mut self, edge: EdgeRef, wanted: Option<Properties>) -> Result<&mut Self, StoreError> {
        if self.edges.contains_key(&edge) {
            return Err(StoreError::EdgeTwice(edge));
        }
        self.edges.insert(edge, wanted);
        Ok(self)
    }
}

fn check(
    label: &'static str,
    schema: &[Property],
    properties: &Properties,
) -> Result<(), StoreError> {
    for (&property, value) in properties {
        let Some(declared) = schema.iter().find(|p| p.name == property) else {
            return Err(StoreError::UnknownProperty { label, property });
        };
        let fits = match value {
            Value::Text(_) => declared.kind == Kind::Text,
            Value::Integer(_) => declared.kind == Kind::Integer,
            Value::Flag(_) => declared.kind == Kind::Flag,
            Value::Bytes(_) => declared.kind == Kind::Bytes,
        };
        if !fits {
            return Err(StoreError::WrongType { label, property });
        }
    }
    Ok(())
}
