//! Reads the part of the store that a question looks at.
//!
//! A full read costs gigabytes over a large store, and nearly all of it is
//! code that the question does not reach. This read walks the store's own
//! adjacency from the handle instead, and decodes only the records it meets.
//!
//! The walk picks record IDs, never versions: every stored version of a
//! picked ID is read, so the caller rebuilds history and liveness from the
//! same facts as over a full read. It errs on the side of more. Every record
//! outside the code graph (tasks, failures, logs) is picked, with the code
//! that it names.
//!
//! A history that is kept as versions is walked the same way, over the one
//! node or edge that each line of commits has for a record. The ID of a
//! record says its kind, its path, its name and the ends of an edge, so the
//! newest version tells them for all. The ID of a record that is deleted now
//! is still there. The `CHANGED_IN` edges of such a history are not stored:
//! [`Walk::hops`] and [`Walk::every_hop`] add them.

use std::collections::{BTreeMap, BTreeSet};

use ::aletheiadb::{Edge, EdgeId, GLOBAL_INTERNER, Node, NodeId};
use serde::de::DeserializeOwned;

use super::{AdapterResult, EmbeddedAletheiaSink, node_label, read_back_error};
use crate::{
    ir::{EdgeLabel, EvidenceLink, GraphRecord, LogPayload, NodeKind, SpanCode},
    query::{
        BLAST_RADIUS_TEST_DEPTH, IMPACT_INBOUND_LABELS, IMPACT_INBOUND_WALK_LABELS,
        IMPACT_OUTBOUND_LABELS, import_match_name, import_names_any,
    },
};

const CODE_PREFIX: &str = "codegraph:";
/// The kinds that say which commit is current, which repository owns what,
/// and which files the store cites.
const FRAME_KINDS: [NodeKind; 6] = [
    NodeKind::Repository,
    NodeKind::File,
    NodeKind::Commit,
    NodeKind::HistoryReplayWindow,
    NodeKind::HistoryReplayTip,
    NodeKind::ScanCoverage,
];
const CONTAINMENT: &[EdgeLabel] = &[EdgeLabel::Defines, EdgeLabel::Contains];

/// The record IDs that a partial read keeps.
#[derive(Debug, Default)]
pub(super) struct Selection {
    pub(super) nodes: BTreeSet<String>,
    pub(super) edges: BTreeSet<String>,
}

/// A question that a part of the store can answer.
#[derive(Debug, Clone, Copy)]
pub enum Question<'q> {
    /// What a change to `handle` reaches in `depth` hops.
    BlastRadius {
        /// A record ID, a file path or a symbol name.
        handle: &'q str,
        /// The hops of the code around it.
        depth: usize,
    },
    /// What tasks, agents and checks say about `handle`.
    Evidence {
        /// A record ID, a file path, a symbol name, a `file:start-end` handle,
        /// or the handle of a task or a source.
        handle: &'q str,
    },
    /// Which repositories the store holds, at which commit, with which files.
    Freshness,
    /// The symbols named `name`, at every commit.
    SymbolAt {
        /// The exact name.
        name: &'q str,
    },
    /// The span signatures with their buckets, and the code that they ran.
    HotPaths,
    /// The nodes `ids`, and which repository owns each.
    Nodes {
        /// The record IDs.
        ids: &'q [String],
    },
    /// The node `id`, and the nodes one edge away.
    Neighbors {
        /// The record ID.
        id: &'q str,
    },
    /// The files and symbols that differ between two commits.
    Changes {
        /// The older commit, or a prefix of it.
        base: &'q str,
        /// The newer commit, or a prefix of it.
        head: &'q str,
    },
    /// What the changes of [`Self::Changes`] reach in `depth` hops.
    RangeRadius {
        /// The older commit, or a prefix of it.
        base: &'q str,
        /// The newer commit, or a prefix of it.
        head: &'q str,
        /// The record IDs that the walk starts from.
        anchors: &'q [String],
        /// The hops of the code around them.
        depth: usize,
    },
}

/// What the answer to a [`Question`] reads, before any record is decoded.
#[derive(Debug)]
pub struct Reach(Option<Selection>);

impl Reach {
    /// The number of record IDs in it; `None` when it is the whole store.
    #[must_use]
    pub fn record_ids(&self) -> Option<usize> {
        let reach = self.0.as_ref()?;
        Some(reach.nodes.len() + reach.edges.len())
    }
}

/// One stored edge that the walk met.
struct Hop {
    edge: String,
    label: EdgeLabel,
    /// The record ID at the other end.
    far: String,
}

#[derive(Clone, Copy)]
enum Direction {
    In,
    Out,
}

/// The hops of one node, by the record ID of the edge. The first hop with an
/// ID stays.
struct Hops {
    direction: Direction,
    met: BTreeMap<String, Hop>,
}

impl Hops {
    const fn new(direction: Direction) -> Self {
        Self {
            direction,
            met: BTreeMap::new(),
        }
    }

    fn add(&mut self, hop: Hop) {
        self.met.entry(hop.edge.clone()).or_insert(hop);
    }

    /// Adds a stored edge, if it names its record and its far end.
    fn meet(&mut self, stored: &Edge, label: EdgeLabel) {
        let text = |key: &str| {
            stored
                .get_property(key)
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        let far = match self.direction {
            Direction::In => text("source_codegraph_id"),
            Direction::Out => text("target_codegraph_id"),
        };
        if let (Some(edge), Some(far)) = (text("codegraph_id"), far) {
            self.add(Hop { edge, label, far });
        }
    }
}

/// The label of a stored edge; `None` when this build does not know it.
fn label_of(edge: &Edge) -> Option<EdgeLabel> {
    GLOBAL_INTERNER
        .resolve_with(edge.label, EdgeLabel::from_relation)
        .flatten()
}

impl EmbeddedAletheiaSink {
    /// What the answer to `question` reads.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a node or edge.
    pub fn reach(&self, question: Question<'_>) -> AdapterResult<Reach> {
        let mut walk = Walk::of(self);
        // Two repositories that share a commit are told apart by every edge
        // of the store, so no part of it is enough.
        // The explorer picks what contains each node that it shows, up to the
        // repository, and that tells whose version it is.
        let by_containment = matches!(
            question,
            Question::Nodes { .. } | Question::Neighbors { .. }
        );
        if !by_containment && walk.repositories_share_a_commit()? {
            return Ok(Reach(None));
        }
        walk.frame()?;
        match question {
            Question::BlastRadius { handle, depth } => {
                walk.other_domains()?;
                walk.radius(handle, depth)?;
            }
            Question::Evidence { handle } => {
                walk.other_domains()?;
                walk.anchors(handle)?;
            }
            Question::Freshness => {}
            Question::SymbolAt { name } => {
                if !walk.every_stamp_has_a_commit()? {
                    return Ok(Reach(None));
                }
                for id in
                    walk.named(|kind, _, symbol| kind == NodeKind::Symbol && symbol == Some(name))?
                {
                    walk.pick(&id)?;
                }
            }
            Question::HotPaths => walk.spans()?,
            Question::Nodes { ids } => {
                for id in ids {
                    walk.pick_owned(id)?;
                }
            }
            Question::Neighbors { id } => {
                walk.pick_owned(id)?;
                for direction in [Direction::In, Direction::Out] {
                    for hop in walk.every_hop(id, direction)? {
                        walk.picked.edges.insert(hop.edge);
                        walk.pick_owned(&hop.far)?;
                    }
                }
            }
            Question::Changes { base, head } => {
                if !walk.changes(base, head)? {
                    return Ok(Reach(None));
                }
            }
            Question::RangeRadius {
                base,
                head,
                anchors,
                depth,
            } => {
                if !walk.changes(base, head)? {
                    return Ok(Reach(None));
                }
                walk.other_domains()?;
                walk.radius_of(anchors.iter().cloned().collect(), depth)?;
            }
        }
        Ok(Reach(Some(walk.picked)))
    }

    /// Whether two repositories of the store have a commit with the same SHA.
    ///
    /// Only every edge of the store then tells whose a record at that commit
    /// is, so no part of the store does.
    pub(crate) fn repositories_share_a_commit(&self) -> AdapterResult<bool> {
        Walk::of(self).repositories_share_a_commit()
    }

    /// Every stored version of the nodes `ids`, and the commits of the store
    /// with the repository of each.
    ///
    /// The commits say at which of them a version is live, so the state of
    /// `ids` at every commit follows from these records as it does from
    /// [`Self::read_all_records_physical`], unless
    /// [`Self::repositories_share_a_commit`].
    pub(crate) fn read_with_commits(
        &self,
        ids: &BTreeSet<String>,
    ) -> AdapterResult<Vec<GraphRecord>> {
        let mut walk = Walk::of(self);
        walk.pick_kind(NodeKind::Commit)?;
        walk.picked.nodes.extend(ids.iter().cloned());
        self.read_physical(Some(&walk.picked), false)
    }

    /// The two fields of a stored node that name code: its evidence links and
    /// its log payload. The rest of the record is not decoded.
    fn links_and_log(
        &self,
        id: &str,
        node: NodeId,
    ) -> AdapterResult<(Option<Vec<EvidenceLink>>, Option<LogPayload>)> {
        let node = self
            .view_node(node)
            .map_err(|error| read_back_error(id, error.to_string()))?;
        let links = json_property(id, &node, "evidence_links_json")?;
        Ok((links, json_property(id, &node, "log_json")?))
    }

    /// How many records the store has taken: two reads with the same count
    /// read the same store.
    #[must_use]
    pub const fn writes(&self) -> u64 {
        self.write_seq
    }

    /// The records of `reach` that a client may see, in the order of
    /// [`Self::read_all_records_physical`]. As in
    /// [`Self::visit_current_records`], a record of an evicted repository or
    /// of an unknown schema version is left out.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a node or edge.
    pub fn read_reach(&self, reach: &Reach) -> AdapterResult<Vec<GraphRecord>> {
        self.read_physical(reach.0.as_ref(), true)
    }
}

/// The value of a property that holds JSON text; `None` without the property.
fn json_property<T: DeserializeOwned>(
    id: &str,
    node: &Node,
    key: &str,
) -> AdapterResult<Option<T>> {
    let Some(value) = node.get_property(key) else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| read_back_error(id, format!("embedded property {key} is not a string")))?;
    serde_json::from_str(text)
        .map(Some)
        .map_err(|error| read_back_error(id, format!("{key} invalid: {error}")))
}

/// The code locations that span signatures name.
#[derive(Default)]
struct SpanCodes {
    paths: BTreeSet<String>,
    names: BTreeSet<String>,
}

impl SpanCodes {
    fn add(&mut self, log: Option<&LogPayload>) {
        let Some(LogPayload::SpanSignature(span)) = log else {
            return;
        };
        match &span.code {
            Some(SpanCode::Line { path, .. }) => {
                self.paths.insert(path.clone());
            }
            Some(SpanCode::Function { function }) => {
                let simple = function.rsplit("::").next().unwrap_or(function);
                self.names.insert(simple.to_owned());
            }
            None => {}
        }
    }
}

/// One stored commit, as the delta chains and Git see it.
struct StoredCommit {
    /// The commit whose state its delta applies to.
    base: Option<String>,
    /// The record IDs that its delta drops.
    retired: Vec<String>,
}

/// The most pairs of commits that a range with short prefixes is tried for.
const MOST_RANGES: usize = 16;

struct Walk<'s> {
    sink: &'s EmbeddedAletheiaSink,
    picked: Selection,
    /// Nodes whose containers are picked.
    climbed: BTreeSet<String>,
}

impl<'s> Walk<'s> {
    fn of(sink: &'s EmbeddedAletheiaSink) -> Self {
        Self {
            sink,
            picked: Selection::default(),
            climbed: BTreeSet::new(),
        }
    }

    fn property(&self, node: NodeId, key: &str) -> AdapterResult<Option<String>> {
        self.sink
            .db
            .with_node(node, |node| {
                node.get_property(key)
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            })
            .map_err(|error| read_back_error("reach", error.to_string()))
    }

    /// Every node that holds a version of `id`.
    fn nodes_of(&self, id: &str) -> Vec<NodeId> {
        let mut nodes: Vec<NodeId> = self.sink.node_lookup.nodes_of(id).collect();
        nodes.extend(self.sink.history.nodes_of(id));
        nodes
    }

    /// Every node with the label of `kind`, also one of a versioned history.
    fn of_kind(&self, kind: NodeKind) -> Vec<NodeId> {
        self.sink.db.scan_nodes_by_label(node_label(kind)).collect()
    }

    fn is_kind(&self, id: &str, wanted: &[NodeKind]) -> AdapterResult<bool> {
        for node in self.nodes_of(id) {
            if let Some(kind) = self.property(node, "kind")?
                && wanted.iter().any(|wanted| wanted.as_str() == kind)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The edges with one of `labels` at any version of `id`.
    fn hops(
        &self,
        id: &str,
        labels: &[EdgeLabel],
        direction: Direction,
    ) -> AdapterResult<Vec<Hop>> {
        let mut hops = Hops::new(direction);
        for node in self.nodes_of(id) {
            for &label in labels {
                let db = &self.sink.db;
                let edges = match direction {
                    Direction::In => db.get_incoming_edges_with_label(node, label.as_str()),
                    Direction::Out => db.get_outgoing_edges_with_label(node, label.as_str()),
                };
                for stored in self.view_edges(edges) {
                    hops.meet(&stored?, label);
                }
            }
        }
        if labels.contains(&EdgeLabel::ChangedIn) {
            self.meet_changed_in(&mut hops, id);
        }
        Ok(hops.met.into_values().collect())
    }

    /// The edges with any label at any version of `id`: [`Self::hops`] with
    /// every label, in one question to the store for each version.
    fn every_hop(&self, id: &str, direction: Direction) -> AdapterResult<Vec<Hop>> {
        let mut hops = Hops::new(direction);
        for node in self.nodes_of(id) {
            let db = &self.sink.db;
            let edges = match direction {
                Direction::In => db.get_incoming_edges(node),
                Direction::Out => db.get_outgoing_edges(node),
            };
            let mut labeled: Vec<(EdgeLabel, Edge)> = Vec::with_capacity(edges.len());
            for stored in self.view_edges(edges) {
                let stored = stored?;
                labeled.extend(label_of(&stored).map(|label| (label, stored)));
            }
            // Of two edges with one record ID, `hops` keeps the first by label.
            labeled.sort_by_key(|&(label, _)| label);
            for (label, stored) in labeled {
                hops.meet(&stored, label);
            }
        }
        self.meet_changed_in(&mut hops, id);
        Ok(hops.met.into_values().collect())
    }

    fn view_edges(&self, edges: Vec<EdgeId>) -> impl Iterator<Item = AdapterResult<Edge>> {
        self.sink.stored_edges(edges).into_iter().map(|edge| {
            self.sink
                .view_edge(edge)
                .map_err(|error| read_back_error("reach", error.to_string()))
        })
    }

    /// Adds the `CHANGED_IN` edges of a versioned history.
    fn meet_changed_in(&self, hops: &mut Hops, id: &str) {
        let history = &self.sink.history;
        let edges = match hops.direction {
            Direction::In => history.changed_in_to(id),
            Direction::Out => history.changed_in_of(id),
        };
        for edge in edges {
            if let GraphRecord::Edge {
                id,
                label,
                source,
                target,
                ..
            } = edge
            {
                let far = match hops.direction {
                    Direction::In => source,
                    Direction::Out => target,
                };
                hops.add(Hop {
                    edge: id,
                    label,
                    far,
                });
            }
        }
    }

    /// Picks a node and every container above it, which say who owns it.
    fn pick(&mut self, id: &str) -> AdapterResult<()> {
        let mut stack = vec![id.to_owned()];
        while let Some(id) = stack.pop() {
            self.picked.nodes.insert(id.clone());
            if !self.climbed.insert(id.clone()) || !id.starts_with(CODE_PREFIX) {
                continue;
            }
            let mut above = self.hops(&id, CONTAINMENT, Direction::In)?;
            if self.is_kind(&id, &[NodeKind::Import])? {
                above.extend(self.hops(&id, &[EdgeLabel::Imports], Direction::In)?);
            }
            for hop in above {
                self.picked.edges.insert(hop.edge);
                stack.push(hop.far);
            }
        }
        Ok(())
    }

    /// [`Self::pick`], with the code that a drift node is about: that code
    /// says who owns it.
    fn pick_owned(&mut self, id: &str) -> AdapterResult<()> {
        self.pick(id)?;
        if !self.is_kind(id, &[NodeKind::SemanticDrift])? {
            return Ok(());
        }
        for hop in self.hops(id, &[EdgeLabel::DriftsFrom], Direction::Out)? {
            self.pick_hop(&hop)?;
        }
        for node in self.nodes_of(id) {
            for key in ["drift_target_record_id", "drift_prior_record_id"] {
                if let Some(about) = self.property(node, key)? {
                    self.pick(&about)?;
                }
            }
        }
        Ok(())
    }

    fn pick_hop(&mut self, hop: &Hop) -> AdapterResult<()> {
        self.picked.edges.insert(hop.edge.clone());
        self.pick(&hop.far)
    }

    fn repositories_share_a_commit(&self) -> AdapterResult<bool> {
        let mut commits: BTreeMap<String, String> = BTreeMap::new();
        for node in self.of_kind(NodeKind::Commit) {
            if let (Some(sha), Some(id)) = (
                self.property(node, "git_commit")?,
                self.property(node, "codegraph_id")?,
            ) && commits
                .insert(sha, id.clone())
                .is_some_and(|other| other != id)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The commits, the repositories and what places the current one.
    fn frame(&mut self) -> AdapterResult<()> {
        FRAME_KINDS
            .into_iter()
            .try_for_each(|kind| self.pick_kind(kind))
    }

    /// [`Self::pick`] for every node of `kind`.
    fn pick_kind(&mut self, kind: NodeKind) -> AdapterResult<()> {
        for node in self.of_kind(kind) {
            if let Some(id) = self.property(node, "codegraph_id")? {
                self.pick(&id)?;
            }
        }
        Ok(())
    }

    /// The edges between commits.
    fn topology(&mut self) -> AdapterResult<()> {
        for node in self.of_kind(NodeKind::Commit) {
            if let Some(id) = self.property(node, "codegraph_id")? {
                for hop in self.hops(&id, &[EdgeLabel::ParentOf], Direction::Out)? {
                    self.picked.edges.insert(hop.edge);
                }
            }
        }
        Ok(())
    }

    /// Whether each commit that a record is stamped with has a `Commit` node.
    /// If not, the commits that the store knows show in no partial read.
    fn every_stamp_has_a_commit(&self) -> AdapterResult<bool> {
        let mut commits = BTreeSet::new();
        for node in self.of_kind(NodeKind::Commit) {
            commits.extend(self.property(node, "git_commit")?);
        }
        let sink = self.sink;
        Ok(sink
            .node_lookup
            .commit_names()
            .chain(sink.history.commit_names())
            .all(|name| commits.contains(name)))
    }

    /// The stored commits, by SHA.
    fn commits(&self) -> AdapterResult<BTreeMap<String, StoredCommit>> {
        let ids: BTreeSet<String> = self
            .of_kind(NodeKind::Commit)
            .into_iter()
            .filter_map(|node| self.property(node, "codegraph_id").transpose())
            .collect::<AdapterResult<_>>()?;
        let mut commits = BTreeMap::new();
        for id in ids {
            // The version that a read of the store gives.
            let Some(node) = self.sink.node_lookup.latest_node(&id) else {
                continue;
            };
            if !self.sink.is_known_node(&id, node)? {
                continue;
            }
            let Some(sha) = self.property(node, "git_commit")? else {
                continue;
            };
            let record = self.sink.read_node_record(&id, node)?;
            let delta = record.history_delta();
            commits.insert(
                sha,
                StoredCommit {
                    base: delta.and_then(|delta| delta.base_commit.clone()),
                    retired: delta.map_or_else(Vec::new, |delta| delta.retired.clone()),
                },
            );
        }
        Ok(commits)
    }

    /// Every file and symbol whose state can differ between `base` and `head`.
    ///
    /// A delta chain stores a record only at the commits that changed it. So
    /// the two states differ in what is stored, or retired, on the chain
    /// between them. A commit outside a chain has its whole state stored.
    ///
    /// `false` when the prefixes match too many commits to work that out.
    fn changes(&mut self, base: &str, head: &str) -> AdapterResult<bool> {
        self.topology()?;
        let commits = self.commits()?;
        let matching = |prefix: &str| -> Vec<&str> {
            let prefix = prefix.to_lowercase();
            commits
                .keys()
                .filter(|sha| sha.to_lowercase().starts_with(&prefix))
                .map(String::as_str)
                .collect()
        };
        let (bases, heads) = (matching(base), matching(head));
        if bases.len() * heads.len() > MOST_RANGES {
            return Ok(false);
        }
        let chain = |sha: &str| -> BTreeSet<String> {
            let mut chain = BTreeSet::new();
            let mut next = Some(sha.to_owned());
            while let Some(sha) = next {
                next = commits.get(&sha).and_then(|commit| commit.base.clone());
                if !chain.insert(sha) {
                    break;
                }
            }
            chain
        };
        let mut between: BTreeSet<String> = BTreeSet::new();
        for base in &bases {
            let base_chain = chain(base);
            for head in &heads {
                between.extend(base_chain.symmetric_difference(&chain(head)).cloned());
                between.extend([(*base).to_owned(), (*head).to_owned()]);
            }
        }
        let mut ids: BTreeSet<String> = self
            .sink
            .node_lookup
            .ids_at(&between)
            .map(str::to_owned)
            .chain(self.sink.history.ids_changed_at(&between))
            .collect();
        for sha in &between {
            ids.extend(
                commits
                    .get(sha)
                    .into_iter()
                    .flat_map(|commit| commit.retired.iter().cloned()),
            );
        }
        for id in ids {
            if self.is_kind(&id, &[NodeKind::File, NodeKind::Symbol])? {
                self.pick(&id)?;
            }
        }
        Ok(true)
    }

    /// Every record outside the code graph, its edges, and the code that it
    /// names by an edge, by an evidence link or by a span location.
    ///
    /// The vector nodes of an embedded store stay out: there is one for each
    /// symbol, and no answer reads them.
    fn other_domains(&mut self) -> AdapterResult<()> {
        let mut others: Vec<String> = self
            .sink
            .node_lookup
            .record_ids()
            .filter(|id| !id.starts_with(CODE_PREFIX))
            .map(str::to_owned)
            .collect();
        // A history replay gives its drift nodes the prefix of the code.
        for node in self.of_kind(NodeKind::SemanticDrift) {
            others.extend(
                self.property(node, "codegraph_id")?
                    .filter(|id| id.starts_with(CODE_PREFIX)),
            );
        }
        let mut span_code = SpanCodes::default();
        for id in others {
            if self.is_kind(&id, &[NodeKind::EmbeddingVector])? {
                continue;
            }
            self.picked.nodes.insert(id.clone());
            let nodes: Vec<NodeId> = self.sink.node_lookup.nodes_of(&id).collect();
            for node in nodes {
                if !self.sink.is_known_node(&id, node)? {
                    continue;
                }
                let (links, log) = self.sink.links_and_log(&id, node)?;
                for link in links.iter().flatten() {
                    if let Some(target) = &link.target_record_id
                        && target.starts_with(CODE_PREFIX)
                    {
                        self.pick(target)?;
                    }
                }
                span_code.add(log.as_ref());
            }
            for direction in [Direction::In, Direction::Out] {
                for hop in self.every_hop(&id, direction)? {
                    self.pick_hop(&hop)?;
                }
            }
        }
        self.code_of_spans(&span_code)
    }

    /// Every span signature and bucket, and the code that the signatures name.
    fn spans(&mut self) -> AdapterResult<()> {
        let mut span_code = SpanCodes::default();
        for kind in [NodeKind::SpanSignature, NodeKind::SpanBucket] {
            for node in self.of_kind(kind) {
                let Some(id) = self.property(node, "codegraph_id")? else {
                    continue;
                };
                if kind == NodeKind::SpanSignature && self.sink.is_known_node(&id, node)? {
                    span_code.add(self.sink.links_and_log(&id, node)?.1.as_ref());
                }
                self.picked.nodes.insert(id);
            }
        }
        self.code_of_spans(&span_code)
    }

    fn code_of_spans(&mut self, code: &SpanCodes) -> AdapterResult<()> {
        if code.paths.is_empty() && code.names.is_empty() {
            return Ok(());
        }
        for id in self.named(|kind, path, name| {
            path.is_some_and(|path| code.paths.contains(path))
                || (kind == NodeKind::Symbol && name.is_some_and(|name| code.names.contains(name)))
        })? {
            self.pick(&id)?;
        }
        Ok(())
    }

    /// The files and symbols that `wanted` accepts by path and name.
    fn named(
        &self,
        wanted: impl Fn(NodeKind, Option<&str>, Option<&str>) -> bool,
    ) -> AdapterResult<BTreeSet<String>> {
        let mut ids = BTreeSet::new();
        for kind in [NodeKind::File, NodeKind::Symbol] {
            for node in self.of_kind(kind) {
                let id = self
                    .sink
                    .db
                    .with_node(node, |node| {
                        let text =
                            |key: &str| node.get_property(key).and_then(|value| value.as_str());
                        wanted(kind, text("repo_relative_path"), text("name"))
                            .then(|| text("codegraph_id").map(str::to_owned))
                            .flatten()
                    })
                    .map_err(|error| read_back_error("reach", error.to_string()))?;
                ids.extend(id);
            }
        }
        Ok(ids)
    }

    /// The code that `handle` names, and the edges inside that set.
    fn anchors(&mut self, handle: &str) -> AdapterResult<()> {
        // `file:start-end` names a symbol of the file.
        let file = handle.rsplit_once(':').map(|(path, _)| path);
        let mut found = self.named(|kind, path, name| match kind {
            NodeKind::File => path == Some(handle),
            _ => name == Some(handle) || (path.is_some() && path == file),
        })?;
        if !self.nodes_of(handle).is_empty() {
            found.insert(handle.to_owned());
        }
        for id in &found {
            self.pick(id)?;
        }
        // The frame holds every file, so an edge between a picked symbol and
        // its file counts as one inside the set.
        for id in found {
            for hop in self.every_hop(&id, Direction::Out)? {
                if self.picked.nodes.contains(&hop.far) {
                    self.picked.edges.insert(hop.edge);
                }
            }
        }
        Ok(())
    }

    /// The code around `handle`.
    fn radius(&mut self, handle: &str, depth: usize) -> AdapterResult<()> {
        // A name that only ends in the handle is what a `no_match` suggests.
        let mut found = self.named(|kind, path, name| match kind {
            NodeKind::File => path == Some(handle),
            _ => name.is_some_and(|name| {
                name == handle
                    || name
                        .strip_suffix(handle)
                        .is_some_and(|rest| rest.ends_with("::") || rest.ends_with('.'))
            }),
        })?;
        if !self.nodes_of(handle).is_empty() {
            found.insert(handle.to_owned());
        }
        self.radius_of(found, depth)
    }

    /// The code around the records `found` and all that they contain.
    fn radius_of(&mut self, mut found: BTreeSet<String>, depth: usize) -> AdapterResult<()> {
        let mut seeds = BTreeSet::new();
        while let Some(id) = found.pop_first() {
            self.pick(&id)?;
            if !seeds.insert(id.clone()) {
                continue;
            }
            for hop in self.hops(&id, CONTAINMENT, Direction::Out)? {
                if self.is_kind(
                    &hop.far,
                    &[NodeKind::Symbol, NodeKind::Module, NodeKind::File],
                )? {
                    self.pick_hop(&hop)?;
                    found.insert(hop.far);
                }
            }
        }
        self.impact(&seeds, depth)?;
        self.imports(&seeds)?;
        self.tests(seeds)
    }

    fn impact(&mut self, seeds: &BTreeSet<String>, depth: usize) -> AdapterResult<()> {
        let mut walked = BTreeSet::new();
        let mut frontier = seeds.clone();
        for _ in 0..depth {
            let mut next = BTreeSet::new();
            for id in frontier {
                if !walked.insert(id.clone()) {
                    continue;
                }
                for hop in self.hops(&id, IMPACT_INBOUND_LABELS, Direction::In)? {
                    self.pick_hop(&hop)?;
                    if IMPACT_INBOUND_WALK_LABELS.contains(&hop.label) {
                        next.insert(hop.far);
                    }
                }
                for hop in self.hops(&id, IMPACT_OUTBOUND_LABELS, Direction::Out)? {
                    self.pick_hop(&hop)?;
                    next.insert(hop.far);
                }
            }
            frontier = next;
        }
        Ok(())
    }

    /// The imports whose path names a seed. No edge joins the two.
    fn imports(&mut self, seeds: &BTreeSet<String>) -> AdapterResult<()> {
        let mut wanted = BTreeSet::new();
        for id in seeds {
            for node in self.nodes_of(id) {
                if let Some(name) = self.property(node, "name")? {
                    wanted.insert(import_match_name(&name).to_owned());
                }
            }
        }
        for node in self.of_kind(NodeKind::Import) {
            if let (Some(id), Some(name)) = (
                self.property(node, "codegraph_id")?,
                self.property(node, "name")?,
            ) && import_names_any(&name, &wanted)
            {
                self.pick(&id)?;
            }
        }
        Ok(())
    }

    /// The callers that a covering test can be among.
    fn tests(&mut self, seeds: BTreeSet<String>) -> AdapterResult<()> {
        let mut seen = seeds.clone();
        let mut frontier = seeds;
        for _ in 0..BLAST_RADIUS_TEST_DEPTH {
            let mut next = BTreeSet::new();
            for id in frontier {
                for hop in self.hops(&id, crate::query::COVERING_TEST_LABELS, Direction::In)? {
                    self.pick_hop(&hop)?;
                    if seen.insert(hop.far.clone()) {
                        next.insert(hop.far);
                    }
                }
            }
            frontier = next;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
