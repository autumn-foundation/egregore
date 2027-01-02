//! From a batch to the writes that it needs.

use std::collections::{BTreeMap, HashMap, HashSet};

use aletheiadb::{
    EdgeId, NodeId, PropertyMap, PropertyMapBuilder, TimeRange, Timestamp, WriteOps as _,
    WriteTransaction,
};

use super::{Receipt, Store, Tally, all_known, state};
use crate::engine::store::batch::{Batch, EdgeRef, NodeRef};
use crate::engine::store::error::StoreError;
use crate::engine::store::rule::{Action, Stored, Wanted, choose, next_time, version_time};
use crate::engine::store::schema::{EdgeLabel, KEY, LIVE, SINCE};
use crate::engine::store::time::ValidTime;
use crate::engine::store::value::Properties;

/// The properties that the store adds to each node: the key, the state and the
/// time.
pub(super) const OWN: usize = 3;

/// What a batch says of a node.
#[derive(Debug, Clone, Copy)]
enum Says<'b> {
    There(&'b Properties),
    Gone,
    Erased,
}

/// The end of an edge: a node of the store, or one that this plan makes.
#[derive(Debug, Clone, Copy)]
enum End {
    Stored(NodeId),
    New(usize),
}

/// An end of an edge that is there after the batch.
#[derive(Debug, Clone, Copy)]
struct LiveEnd {
    end: End,
    /// No edge at it can start before this.
    from: Timestamp,
}

#[derive(Debug)]
struct NewNode {
    label: &'static str,
    properties: PropertyMap,
    at: Timestamp,
}

#[derive(Debug)]
struct NewEdge {
    source: End,
    label: &'static str,
    target: End,
    properties: PropertyMap,
    at: Timestamp,
}

/// The writes of one batch, each one chosen by the write rule.
#[derive(Debug)]
pub(super) struct Plan {
    pub(super) receipt: Receipt,
    at: Timestamp,
    corrects: bool,
    new_nodes: Vec<NewNode>,
    changed_nodes: Vec<(NodeId, &'static str, PropertyMap, Timestamp)>,
    new_edges: Vec<NewEdge>,
    changed_edges: Vec<(EdgeId, PropertyMap, Timestamp)>,
    ended_edges: Vec<(EdgeId, Timestamp)>,
}

/// The nodes and edges that the plan has looked up.
struct Seen<'a> {
    store: &'a Store,
    /// `None` for a node that is not there, or that the batch removes.
    ends: HashMap<&'a NodeRef, Option<LiveEnd>>,
    /// The time of the batch.
    at: Timestamp,
    out: HashMap<(NodeId, EdgeLabel), HashMap<NodeId, EdgeId>>,
    /// The edges out of a node that were there at a moment and have ended.
    ended: HashMap<(NodeId, Timestamp), Vec<EdgeId>>,
}

impl Plan {
    pub(super) fn new(store: &Store, batch: &Batch, now: ValidTime) -> Result<Self, StoreError> {
        let mut plan = Self {
            receipt: Receipt::default(),
            at: ValidTime::from_micros(next_time(batch.at.micros(), now.micros(), None)).stamp(),
            corrects: batch.corrects,
            new_nodes: Vec::new(),
            changed_nodes: Vec::new(),
            new_edges: Vec::new(),
            changed_edges: Vec::new(),
            ended_edges: Vec::new(),
        };
        let mut seen = Seen {
            store,
            ends: HashMap::new(),
            at: plan.at,
            out: HashMap::new(),
            ended: HashMap::new(),
        };
        let mut ended = Ended::new();
        for (node, wanted) in &batch.nodes {
            let asked = batch.times.get(node).copied();
            let says = match wanted {
                Some(properties) => Says::There(properties),
                None if batch.erased.contains(node) => Says::Erased,
                None => Says::Gone,
            };
            plan.node(&mut seen, &mut ended, (node, asked), says, now)?;
        }
        for (edge, wanted) in &batch.edges {
            let asked = batch.edge_time(edge);
            plan.edge(&mut seen, &mut ended, (edge, asked), wanted.as_ref(), now)?;
        }
        plan.receipt.edges.deleted = ended.len();
        for (id, at) in ended {
            // The end is not part of the life of the edge, so an edge can end
            // when its last version starts.
            let at = at.max(last_life(store, id)?.start());
            plan.ended_edges.push((id, at));
        }
        Ok(plan)
    }

    fn node<'a>(
        &mut self,
        seen: &mut Seen<'a>,
        ended: &mut Ended,
        (node, asked): (&'a NodeRef, Option<ValidTime>),
        says: Says<'_>,
        now: ValidTime,
    ) -> Result<(), StoreError> {
        let (wanted, state_wanted) = match says {
            Says::There(properties) => (Some(properties), Wanted::Present),
            Says::Gone => (None, Wanted::Gone),
            Says::Erased => (None, Wanted::Erased),
        };
        let db = &seen.store.db;
        let id = seen.store.id(node)?;
        let before = id.map(|id| db.get_node(id)).transpose()?;
        let (stored, since) = match &before {
            None => (Stored::Absent, None),
            Some(before) => {
                let (since, live) = state(node, &before.properties)?;
                let stored = if live { Stored::Live } else { Stored::Deleted };
                (stored, Some(since.micros()))
            }
        };
        if let (Some(before), Some(wanted), Stored::Live) = (&before, wanted, stored) {
            // A caller gives each fixed property, so a lookup by one finds the
            // node at each time of its life. A node that comes back starts
            // another life.
            for property in node.label.properties().iter().filter(|p| p.fixed) {
                let same = match (
                    wanted.get(property.name),
                    before.properties.get(property.name),
                ) {
                    (Some(new), Some(old)) => new.is(old),
                    _ => false,
                };
                if !same {
                    return Err(StoreError::FixedProperty {
                        node: node.clone(),
                        property: property.name,
                    });
                }
            }
        }
        let same = match (&before, says) {
            (Some(before), Says::There(wanted)) => equal(wanted, &before.properties, OWN),
            (Some(before), Says::Erased) => before.properties.len() == OWN,
            _ => false,
        };
        let asked = asked.map_or_else(|| self.at.wallclock(), ValidTime::micros);
        let at = self.time(stored, state_wanted, (asked, now), since);
        let action = choose(stored, state_wanted, same);
        count(&mut self.receipt.nodes, action);
        match (action, id, wanted) {
            (Action::Create, _, Some(wanted)) => {
                self.new_nodes.push(NewNode {
                    label: node.label.name(),
                    properties: node_map(node, wanted, at),
                    at: at.stamp(),
                });
            }
            (Action::Update, Some(id), Some(wanted)) => {
                self.changed_nodes.push((
                    id,
                    node.label.name(),
                    node_map(node, wanted, at),
                    at.stamp(),
                ));
            }
            (Action::Delete, Some(id), _) => {
                if let Some(before) = before {
                    let kept = match says {
                        Says::Erased => PropertyMapBuilder::new().insert(KEY, node.key.as_str()),
                        _ => PropertyMapBuilder::from_map(before.properties),
                    };
                    let properties = kept.insert(LIVE, false).insert(SINCE, at.micros()).build();
                    self.changed_nodes
                        .push((id, node.label.name(), properties, at.stamp()));
                }
                // An edge at a deleted node would answer it as live.
                let mut edges = db.get_outgoing_edges(id);
                for label in EdgeLabel::ALL {
                    if !label.outlives_target() {
                        edges.extend(db.get_incoming_edges_with_label(id, label.name()));
                    }
                }
                for edge in edges {
                    end_edge(ended, edge, at.stamp());
                }
            }
            _ => {}
        }
        let end = match (wanted, id, since) {
            (None, _, _) => None,
            (Some(_), Some(id), Some(since)) => Some(LiveEnd {
                end: End::Stored(id),
                from: match stored {
                    Stored::Deleted | Stored::Absent => at.stamp(),
                    Stored::Live => seen.live_from(node, id, since)?,
                },
            }),
            (Some(_), _, _) => Some(LiveEnd {
                end: End::New(self.new_nodes.len() - 1),
                from: at.stamp(),
            }),
        };
        seen.ends.insert(node, end);
        Ok(())
    }

    fn edge<'a>(
        &mut self,
        seen: &mut Seen<'a>,
        ended: &mut Ended,
        (edge, asked): (&'a EdgeRef, ValidTime),
        wanted: Option<&Properties>,
        now: ValidTime,
    ) -> Result<(), StoreError> {
        let asked = ValidTime::from_micros(next_time(asked.micros(), now.micros(), None)).stamp();
        let source = seen.end(&edge.source)?;
        let target = match seen.end(&edge.target)? {
            None if edge.label.outlives_target() => seen.any_end(&edge.target)?,
            live => live,
        };
        let id = match (source, target) {
            (
                Some(LiveEnd {
                    end: End::Stored(source),
                    ..
                }),
                Some(LiveEnd {
                    end: End::Stored(target),
                    ..
                }),
            ) => seen.edge(source, edge.label, target)?,
            _ => None,
        };
        let same = match (id, wanted) {
            (Some(id), Some(wanted)) => equal(wanted, &seen.store.db.get_edge(id)?.properties, 0),
            _ => false,
        };
        let stored = if id.is_some() {
            Stored::Live
        } else {
            Stored::Absent
        };
        let action = choose(stored, wanted_state(wanted), same);
        // `ended` counts the deletes, because a node can end the same edge.
        if action != Action::Delete {
            count(&mut self.receipt.edges, action);
        }
        match (action, id, wanted) {
            (Action::Create, _, Some(wanted)) => {
                let missing = |node: &NodeRef| StoreError::MissingEnd {
                    edge: edge.clone(),
                    missing: node.clone(),
                };
                let source = source.ok_or_else(|| missing(&edge.source))?;
                let target = target.ok_or_else(|| missing(&edge.target))?;
                let from = asked.max(source.from).max(target.from);
                let (source, target) = (source.end, target.end);
                let at = match (source, target) {
                    (End::Stored(source), End::Stored(target)) => {
                        seen.free_from(source, edge.label, target, from)?
                    }
                    _ => from,
                };
                self.new_edges.push(NewEdge {
                    source,
                    label: edge.label.name(),
                    target,
                    properties: map(wanted).build(),
                    at,
                });
            }
            (Action::Update, Some(id), Some(wanted)) => {
                let at = self.edge_time(seen.store, id, (asked.wallclock(), now))?;
                self.changed_edges.push((id, map(wanted).build(), at));
            }
            (Action::Delete, Some(id), _) => {
                end_edge(ended, id, asked);
            }
            _ => {}
        }
        Ok(())
    }

    /// The time of the next version of an edge. An edge does not keep its time
    /// as a property: there are many, and few change.
    fn edge_time(
        &self,
        store: &Store,
        id: EdgeId,
        asked_and_now: (i64, ValidTime),
    ) -> Result<Timestamp, StoreError> {
        let before = Some(last_life(store, id)?.start().wallclock());
        let at = self.time(Stored::Live, Wanted::Present, asked_and_now, before);
        Ok(at.stamp())
    }

    /// The time of the next version of a node or edge.
    const fn time(
        &self,
        stored: Stored,
        wanted: Wanted,
        (asked, now): (i64, ValidTime),
        before: Option<i64>,
    ) -> ValidTime {
        let at = version_time(self.corrects, stored, wanted, asked, now.micros(), before);
        ValidTime::from_micros(at)
    }

    pub(super) fn write(&self, tx: &mut WriteTransaction) -> Result<(), StoreError> {
        let mut made = Vec::with_capacity(self.new_nodes.len());
        for node in &self.new_nodes {
            made.push(tx.create_node_with_valid_time(
                node.label,
                node.properties.clone(),
                Some(node.at),
            )?);
        }
        for (id, label, properties, at) in &self.changed_nodes {
            // `replace` also takes away a property that the write leaves out.
            tx.replace_node_with_valid_time(*id, label, properties.clone(), Some(*at))?;
        }
        let id = |end| match end {
            End::Stored(id) => id,
            End::New(place) => made[place],
        };
        for edge in &self.new_edges {
            tx.create_edge_with_valid_time(
                id(edge.source),
                id(edge.target),
                edge.label,
                edge.properties.clone(),
                Some(edge.at),
            )?;
        }
        for (id, properties, at) in &self.changed_edges {
            tx.replace_edge_with_valid_time(*id, properties.clone(), Some(*at))?;
        }
        for (id, at) in &self.ended_edges {
            // A retraction keeps the edge readable at the times before it.
            tx.retract_edge(*id, *at)?;
        }
        Ok(())
    }
}

impl<'a> Seen<'a> {
    fn end(&mut self, node: &'a NodeRef) -> Result<Option<LiveEnd>, StoreError> {
        if let Some(end) = self.ends.get(node) {
            return Ok(*end);
        }
        let end = match self.store.id(node)? {
            Some(id) => {
                let (since, live) = state(node, &self.store.db.get_node(id)?.properties)?;
                if live {
                    let from = self.live_from(node, id, since.micros())?;
                    let end = End::Stored(id);
                    Some(LiveEnd { end, from })
                } else {
                    None
                }
            }
            None => None,
        };
        self.ends.insert(node, end);
        Ok(end)
    }

    /// A node that is deleted, or that the batch removes. An edge can join it
    /// from its first version on.
    fn any_end(&self, node: &NodeRef) -> Result<Option<LiveEnd>, StoreError> {
        let Some(id) = self.store.id(node)? else {
            return Ok(None);
        };
        let history = self.store.db.get_node_history(id)?;
        let first = history.versions.first();
        let first = first.map(|version| state(node, &version.properties));
        let from = first
            .transpose()?
            .map_or(self.at, |(since, _)| since.stamp());
        Ok(Some(LiveEnd {
            end: End::Stored(id),
            from: from.max(self.at),
        }))
    }

    fn edge(
        &mut self,
        source: NodeId,
        label: EdgeLabel,
        target: NodeId,
    ) -> Result<Option<EdgeId>, StoreError> {
        if let Some(edges) = self.out.get(&(source, label)) {
            return Ok(edges.get(&target).copied());
        }
        let edges = self.store.edges_out(source, label)?;
        let id = edges.get(&target).copied();
        self.out.insert((source, label), edges);
        Ok(id)
    }

    /// The first moment from which an edge can join a live node: the time of
    /// the batch, or the time when the node was last made or brought back.
    /// A change of its content does not count.
    fn live_from(&self, node: &NodeRef, id: NodeId, since: i64) -> Result<Timestamp, StoreError> {
        if since <= self.at.wallclock() {
            return Ok(self.at);
        }
        let mut from = since;
        for version in self.store.db.get_node_history(id)?.versions.iter().rev() {
            let (since, live) = state(node, &version.properties)?;
            if !live {
                break;
            }
            from = since.micros();
        }
        Ok(ValidTime::from_micros(from).stamp().max(self.at))
    }

    /// The first moment from `at` on at which the edge is not there already.
    ///
    /// Versions that share a time are a microsecond apart, so an edge can end
    /// just after the time of the batch that brings it back. Batches in time
    /// order leave no gap between those lives, so this finds the last one.
    fn free_from(
        &mut self,
        source: NodeId,
        label: EdgeLabel,
        target: NodeId,
        at: Timestamp,
    ) -> Result<Timestamp, StoreError> {
        let db = &self.store.db;
        let ended = |at| -> Vec<EdgeId> {
            let live: HashSet<EdgeId> = db.get_outgoing_edges(source).into_iter().collect();
            let mut past = db.get_outgoing_edges_at_time(source, at, all_known());
            past.retain(|id| !live.contains(id));
            past
        };
        let mut free = at;
        let mut past = self
            .ended
            .entry((source, at))
            .or_insert_with(|| ended(at))
            .clone();
        loop {
            let mut next = free;
            for id in past {
                let edge = db.get_edge_at_time(id, free, all_known())?;
                if edge.target == target && edge.has_label_str(label.name()) {
                    next = next.max(last_life(self.store, id)?.end());
                }
            }
            if next == free {
                return Ok(free);
            }
            free = next;
            past = ended(free);
        }
    }
}

/// The edges that end, and when.
type Ended = BTreeMap<EdgeId, Timestamp>;

/// An edge ends when the first of its ends goes.
fn end_edge(ended: &mut Ended, id: EdgeId, at: Timestamp) {
    let end = ended.entry(id).or_insert(at);
    *end = at.min(*end);
}

/// The time in which the last version of an edge is true.
fn last_life(store: &Store, id: EdgeId) -> Result<TimeRange, StoreError> {
    store
        .db
        .get_edge_history(id)?
        .versions
        .last()
        .map(|version| version.temporal.valid_time())
        .ok_or_else(|| StoreError::Damaged {
            place: format!("edge {id}"),
            reason: "no version",
        })
}

const fn wanted_state(wanted: Option<&Properties>) -> Wanted {
    if wanted.is_some() {
        Wanted::Present
    } else {
        Wanted::Gone
    }
}

const fn count(tally: &mut Tally, action: Action) {
    match action {
        Action::Create => tally.created += 1,
        Action::Update => tally.updated += 1,
        Action::Delete => tally.deleted += 1,
        Action::Nothing => tally.unchanged += 1,
    }
}

/// Whether the store holds exactly `wanted`, next to `extra` properties of its
/// own.
pub(super) fn equal(wanted: &Properties, stored: &PropertyMap, extra: usize) -> bool {
    stored.len() == wanted.len() + extra
        && wanted
            .iter()
            .all(|(name, value)| stored.get(name).is_some_and(|old| value.is(old)))
}

fn map(properties: &Properties) -> PropertyMapBuilder {
    properties
        .iter()
        .fold(PropertyMapBuilder::new(), |map, (name, value)| {
            map.insert(name, value.to_property())
        })
}

fn node_map(node: &NodeRef, properties: &Properties, at: ValidTime) -> PropertyMap {
    map(properties)
        .insert(KEY, node.key.as_str())
        .insert(LIVE, true)
        .insert(SINCE, at.micros())
        .build()
}
