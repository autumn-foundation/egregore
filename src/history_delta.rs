//! Per-commit delta encoding of `scan-history` graphs.
//!
//! A full history replay extracts the whole tree at every commit, but most
//! records are identical from one commit to the next. A delta-encoded graph
//! writes a record at a commit only when it differs (temporal provenance
//! aside) from the record of the same ID at the commit replayed just before,
//! and lists on the commit's `Commit` node the IDs that disappeared
//! ([`HistoryDeltaPayload`]). On Egregore's own history this turns about
//! 527k records per commit into a few thousand.
//!
//! Readers keep their per-commit view: [`materialize`] rebuilds every
//! commit's full state from the deltas, stamping each carried record with the
//! commit's own temporal metadata, so the result is the graph a full-copy
//! replay would have written. It is idempotent: a graph that already repeats
//! every record at every commit (a legacy replay, or one already
//! materialized) comes back with the same records.
//!
//! # Encoding rule
//!
//! For a commit `C` replayed right after `B` (`base_commit`), with `S(X)` the
//! set of records stamped with commit `X` in a full-copy replay, grouped by
//! stable ID:
//!
//! * every group of `S(C)` whose content differs from the group of the same
//!   ID in `S(B)`, or has no group in `S(B)`, is written stamped with `C`;
//! * every ID with a group in `S(B)` and none in `S(C)` is listed in `C`'s
//!   `retired`;
//! * the first commit of a replay has no base and writes all of `S(C)`.
//!
//! Content means the record with its `temporal` and `producer` fields
//! removed; the replay stamps every record of a commit with that commit's
//! temporal metadata, so nothing else varies between two identical records.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::ir::{EdgeLabel, GraphRecord, HistoryDeltaPayload, NodeKind, TemporalMetadata};

/// Content fingerprint of one record group: a BLAKE3 hash.
pub type Fingerprint = [u8; 32];

/// Per-ID content fingerprints of one commit's state.
pub type DeltaState = HashMap<String, Fingerprint>;

/// The temporal metadata a record carries, if any.
const fn record_temporal(record: &GraphRecord) -> Option<&TemporalMetadata> {
    match record {
        GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
            temporal.as_ref()
        }
        GraphRecord::Tombstone { .. } => None,
    }
}

/// The commit SHA a record is stamped with, if any.
fn record_commit(record: &GraphRecord) -> Option<&str> {
    record_temporal(record).map(|temporal| temporal.git_commit.as_str())
}

/// Serialized content of a record: the record without its `temporal` and
/// `producer` fields.
fn content_json(record: &GraphRecord) -> String {
    let mut stripped = record.clone();
    match &mut stripped {
        GraphRecord::Node {
            temporal, producer, ..
        }
        | GraphRecord::Edge {
            temporal, producer, ..
        } => {
            *temporal = None;
            *producer = None;
        }
        GraphRecord::Tombstone { producer, .. } => *producer = None,
    }
    // Serializing a `GraphRecord` cannot fail: every field is a plain
    // string, number, or nested struct of them, with no non-string map keys.
    serde_json::to_string(&stripped).unwrap_or_default()
}

/// Fingerprint of a group of records that share one stable ID. Independent
/// of the order the group's records arrive in.
fn group_fingerprint<'a>(records: impl Iterator<Item = &'a GraphRecord>) -> Fingerprint {
    let mut lines: Vec<String> = records.map(content_json).collect();
    lines.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for line in &lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    *hasher.finalize().as_bytes()
}

/// Encodes a replay commit by commit (see the module docs for the rule).
///
/// Feed it each commit's records in replay order. It keeps one fingerprint
/// per stable ID of the previous commit, so its memory tracks one tree, not
/// the history.
#[derive(Debug, Default)]
pub struct DeltaEncoder {
    previous: Option<(String, DeltaState)>,
}

impl DeltaEncoder {
    /// An encoder for a replay's first commit, which has no base.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An encoder that continues a replay whose last commit was `base_sha`
    /// with state `state` (a resumed replay).
    #[must_use]
    pub const fn resume(base_sha: String, state: DeltaState) -> Self {
        Self {
            previous: Some((base_sha, state)),
        }
    }

    /// Encodes one commit. `records` holds everything the replay produced
    /// for the commit; records not stamped with `sha` pass through untouched
    /// and are not part of the delta. The commit's `Commit` node gets the
    /// [`HistoryDeltaPayload`]. Output order is input order, minus the
    /// records the delta leaves out.
    ///
    /// A batch with no `Commit` node stamped with `sha` cannot carry a
    /// delta marker, so it is passed through whole and the next commit
    /// starts a new chain with no base.
    pub fn encode_commit(&mut self, sha: &str, records: Vec<GraphRecord>) -> Vec<GraphRecord> {
        let commit_index = records.iter().position(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::Commit,
                    ..
                }
            ) && record_commit(record) == Some(sha)
        });
        let Some(commit_index) = commit_index else {
            self.previous = None;
            return records;
        };

        let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (index, record) in records.iter().enumerate() {
            if record_commit(record) == Some(sha) {
                groups.entry(record.id()).or_default().push(index);
            }
        }
        let mut state: DeltaState = HashMap::with_capacity(groups.len());
        let mut keep = vec![true; records.len()];
        let (base_commit, previous_state) = match self.previous.take() {
            Some((base, state)) => (Some(base), state),
            None => (None, DeltaState::new()),
        };
        for (id, indices) in &groups {
            let fingerprint = group_fingerprint(indices.iter().map(|&index| &records[index]));
            if previous_state.get(*id) == Some(&fingerprint) {
                for &index in indices {
                    keep[index] = false;
                }
            }
            state.insert((*id).to_owned(), fingerprint);
        }
        let mut retired: Vec<String> = previous_state
            .into_keys()
            .filter(|id| !state.contains_key(id))
            .collect();
        retired.sort_unstable();
        // The commit node's ID names its SHA, so it is never unchanged; keep
        // it unconditionally anyway, since it carries the marker.
        keep[commit_index] = true;

        let payload = HistoryDeltaPayload {
            base_commit,
            retired,
        };
        let encoded = records
            .into_iter()
            .enumerate()
            .filter(|(index, _)| keep[*index])
            .map(|(index, record)| {
                if index == commit_index {
                    record.with_history_delta(payload.clone())
                } else {
                    record
                }
            })
            .collect();
        self.previous = Some((sha.to_owned(), state));
        encoded
    }
}

/// One delta-encoded commit found in a graph.
#[derive(Debug)]
struct ChainNode {
    repository: String,
    sha: String,
    base: Option<String>,
    retired: Vec<String>,
    temporal: TemporalMetadata,
}

/// The delta chains of a graph: every delta-marked `Commit` node, its base
/// link, and the records stamped with it.
#[derive(Debug)]
struct Chains {
    nodes: Vec<ChainNode>,
    /// Parent chain node (the base commit's node) of each node.
    parent: Vec<Option<usize>>,
    /// Records routed to each node, by index into the graph.
    routed: Vec<Vec<usize>>,
    /// Whether each record of the graph was routed to some node.
    is_routed: Vec<bool>,
}

impl Chains {
    /// Finds the delta chains of `records`; `None` when no `Commit` node
    /// carries a delta marker.
    fn build(records: &[GraphRecord]) -> Option<Self> {
        if !records
            .iter()
            .any(|record| record.history_delta().is_some())
        {
            return None;
        }
        // Commit node ID → owning repository, from `Repository CONTAINS
        // Commit` edges.
        let commit_ids: HashSet<&str> = records
            .iter()
            .filter(|record| {
                matches!(
                    record,
                    GraphRecord::Node {
                        kind: NodeKind::Commit,
                        ..
                    }
                )
            })
            .map(GraphRecord::id)
            .collect();
        let mut repository_of_commit: HashMap<&str, &str> = HashMap::new();
        for record in records {
            if let GraphRecord::Edge {
                label: EdgeLabel::Contains,
                source,
                target,
                ..
            } = record
                && commit_ids.contains(target.as_str())
            {
                repository_of_commit.insert(target.as_str(), source.as_str());
            }
        }

        // One node per (repository, sha); a later marker wins, as a later
        // write does in a store.
        let mut by_key: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut nodes: Vec<ChainNode> = Vec::new();
        for record in records {
            let (Some(delta), Some(temporal)) = (record.history_delta(), record_temporal(record))
            else {
                continue;
            };
            let repository = repository_of_commit
                .get(record.id())
                .copied()
                .unwrap_or_default()
                .to_owned();
            let node = ChainNode {
                repository: repository.clone(),
                sha: temporal.git_commit.clone(),
                base: delta.base_commit.clone(),
                retired: delta.retired.clone(),
                temporal: temporal.clone(),
            };
            match by_key.entry((repository, temporal.git_commit.clone())) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(nodes.len());
                    nodes.push(node);
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    nodes[*entry.get()] = node;
                }
            }
        }
        let parent: Vec<Option<usize>> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                node.base
                    .as_ref()
                    .and_then(|base| by_key.get(&(node.repository.clone(), base.clone())))
                    .copied()
                    .filter(|&parent| parent != index)
            })
            .collect();

        let (routed, is_routed) = route_records(records, &nodes);
        Some(Self {
            nodes,
            parent,
            routed,
            is_routed,
        })
    }

    /// Applies node `node`'s delta to `state` (ID → record indices).
    fn apply<'a>(
        &self,
        node: usize,
        records: &'a [GraphRecord],
        state: &mut HashMap<&'a str, Vec<usize>>,
    ) {
        for id in &self.nodes[node].retired {
            state.remove(id.as_str());
        }
        let mut upserts: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for &index in &self.routed[node] {
            upserts.entry(records[index].id()).or_default().push(index);
        }
        state.extend(upserts);
    }

    /// Children of every node, in node order.
    fn children(&self) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); self.nodes.len()];
        for (node, parent) in self.parent.iter().enumerate() {
            if let Some(parent) = parent {
                children[*parent].push(node);
            }
        }
        children
    }

    /// The path from a root to `node`, root first; `None` when the base
    /// links loop.
    fn path_to(&self, node: usize) -> Option<Vec<usize>> {
        let mut path = vec![node];
        let mut seen = HashSet::from([node]);
        let mut current = node;
        while let Some(parent) = self.parent[current] {
            if !seen.insert(parent) {
                return None;
            }
            path.push(parent);
            current = parent;
        }
        path.reverse();
        Some(path)
    }
}

/// Routes each record stamped with a chain SHA to that SHA's node(s);
/// returns the records of each node and whether each record was routed.
fn route_records(records: &[GraphRecord], nodes: &[ChainNode]) -> (Vec<Vec<usize>>, Vec<bool>) {
    let mut nodes_by_sha: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        nodes_by_sha
            .entry(node.sha.as_str())
            .or_default()
            .push(index);
    }
    let shared = nodes_by_sha.values().any(|nodes| nodes.len() > 1);
    let owners = if shared {
        record_owners(records)
    } else {
        HashMap::new()
    };
    let mut routed = vec![Vec::new(); nodes.len()];
    let mut is_routed = vec![false; records.len()];
    for (index, record) in records.iter().enumerate() {
        let Some(sha) = record_commit(record) else {
            continue;
        };
        let Some(candidates) = nodes_by_sha.get(sha) else {
            continue;
        };
        is_routed[index] = true;
        if candidates.len() == 1 {
            routed[candidates[0]].push(index);
            continue;
        }
        let owned: Vec<usize> = owners
            .get(record.id())
            .map(|owner| {
                candidates
                    .iter()
                    .copied()
                    .filter(|&node| nodes[node].repository == *owner)
                    .collect()
            })
            .unwrap_or_default();
        let targets = if owned.is_empty() {
            candidates.clone()
        } else {
            owned
        };
        for node in targets {
            routed[node].push(index);
        }
    }
    (routed, is_routed)
}

/// Owning repository of each record, by undirected reachability over edges
/// from each `Repository` node. Only needed when two repositories in one
/// graph share a commit SHA; a record reachable from several repositories
/// (or none) gets no owner and is routed to every candidate.
fn record_owners(records: &[GraphRecord]) -> HashMap<String, String> {
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for record in records {
        match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::Repository,
                ..
            } => roots.push(id.as_str()),
            GraphRecord::Edge {
                id, source, target, ..
            } => {
                for (from, to) in [
                    (id.as_str(), source.as_str()),
                    (id.as_str(), target.as_str()),
                    (source.as_str(), id.as_str()),
                    (target.as_str(), id.as_str()),
                ] {
                    adjacency.entry(from).or_default().push(to);
                }
            }
            GraphRecord::Node { .. } | GraphRecord::Tombstone { .. } => {}
        }
    }
    roots.sort_unstable();
    roots.dedup();
    let root_set: HashSet<&str> = roots.iter().copied().collect();
    let mut owner: HashMap<String, String> = HashMap::new();
    let mut contested: HashSet<String> = HashSet::new();
    for root in roots {
        let mut seen: HashSet<&str> = HashSet::from([root]);
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            match owner.get(id) {
                Some(existing) if existing != root => {
                    contested.insert(id.to_owned());
                }
                Some(_) => {}
                None => {
                    owner.insert(id.to_owned(), root.to_owned());
                }
            }
            if let Some(neighbors) = adjacency.get(id) {
                for &next in neighbors {
                    // Another repository's node bounds this one's walk.
                    if !root_set.contains(next) && seen.insert(next) {
                        stack.push(next);
                    }
                }
            }
        }
    }
    for id in contested {
        owner.remove(&id);
    }
    owner
}

/// Rebuilds every commit's full state from a delta-encoded graph.
///
/// Each record routed to a delta chain is emitted once per commit it is
/// part of, stamped with that commit's temporal metadata, in place of the
/// one stored copy; every other record passes through unchanged. A graph
/// with no delta-marked `Commit` node is returned as is.
#[must_use]
pub fn materialize(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    let Some(chains) = Chains::build(&records) else {
        return records;
    };
    let children = chains.children();
    // Commits each routed record is part of, in visit order.
    let mut copies: Vec<Vec<u32>> = vec![Vec::new(); records.len()];
    let mut visited = vec![false; chains.nodes.len()];
    let roots: Vec<usize> = (0..chains.nodes.len())
        .filter(|&node| chains.parent[node].is_none())
        .collect();
    for root in roots {
        // Depth-first; a node with several children hands each a copy of
        // its state (only after a rewritten history shares a prefix).
        let mut stack: Vec<(usize, HashMap<&str, Vec<usize>>)> = vec![(root, HashMap::new())];
        while let Some((node, mut state)) = stack.pop() {
            visited[node] = true;
            chains.apply(node, &records, &mut state);
            let node_tag = u32::try_from(node).unwrap_or(u32::MAX);
            for indices in state.values() {
                for &index in indices {
                    copies[index].push(node_tag);
                }
            }
            let kids = &children[node];
            if let Some((last, rest)) = kids.split_last() {
                for &kid in rest {
                    stack.push((kid, state.clone()));
                }
                stack.push((*last, state));
            }
        }
    }
    // Records of nodes no root reaches (a base loop) stay as stored.
    let mut output = Vec::with_capacity(records.len());
    for (index, record) in records.into_iter().enumerate() {
        let tags = &copies[index];
        if !chains.is_routed[index] || tags.is_empty() {
            output.push(record);
            continue;
        }
        if tags
            .iter()
            .any(|&tag| !visited.get(tag as usize).copied().unwrap_or(false))
        {
            output.push(record);
            continue;
        }
        let (last, rest) = tags.split_last().unwrap_or((&tags[0], &[]));
        for &tag in rest {
            output.push(
                record
                    .clone()
                    .with_temporal(chains.nodes[tag as usize].temporal.clone()),
            );
        }
        output.push(record.with_temporal(chains.nodes[*last as usize].temporal.clone()));
    }
    output
}

/// [`materialize`], in canonical graph-file order.
///
/// When anything was rebuilt, the records are sorted by their serialized
/// line: the order a full-copy `scan-history` file read back in. A graph
/// with no delta marker is returned as is, in its own order.
#[must_use]
pub fn materialize_in_file_order(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    if !records
        .iter()
        .any(|record| record.history_delta().is_some())
    {
        return records;
    }
    let mut keyed: Vec<(String, GraphRecord)> = materialize(records)
        .into_iter()
        .map(|record| (serde_json::to_string(&record).unwrap_or_default(), record))
        .collect();
    keyed.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    keyed.into_iter().map(|(_, record)| record).collect()
}

/// [`materialize`] for a store read.
///
/// Every rebuilt chain record is put in canonical graph-file order (sorted
/// by serialized line), nodes where the first chain node stood and edges
/// where the first chain edge stood, while every other record keeps its
/// place. A lane that breaks ties by input
/// order therefore picks among a commit's copies exactly as it does over the
/// `--graph` file, so the two transports agree. A graph with no delta marker
/// is returned as is.
#[must_use]
pub fn materialize_in_store_order(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    let chain_shas: HashSet<String> = records
        .iter()
        .filter(|record| record.history_delta().is_some())
        .filter_map(|record| record_commit(record).map(str::to_owned))
        .collect();
    if chain_shas.is_empty() {
        return records;
    }
    let materialized = materialize(records);
    let is_chain =
        |record: &GraphRecord| record_commit(record).is_some_and(|sha| chain_shas.contains(sha));
    let sorted = |records: Vec<GraphRecord>| {
        let mut keyed: Vec<(String, GraphRecord)> = records
            .into_iter()
            .map(|record| (serde_json::to_string(&record).unwrap_or_default(), record))
            .collect();
        keyed.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        keyed.into_iter().map(|(_, record)| record)
    };
    let mut chain_nodes = Vec::new();
    let mut chain_edges = Vec::new();
    // Slot markers: where the sorted chain nodes / edges go.
    let mut layout: Vec<Option<GraphRecord>> = Vec::with_capacity(materialized.len());
    let (mut node_slot, mut edge_slot) = (None, None);
    for record in materialized {
        if is_chain(&record) {
            if matches!(record, GraphRecord::Edge { .. }) {
                edge_slot.get_or_insert(layout.len());
                if edge_slot == Some(layout.len()) {
                    layout.push(None);
                }
                chain_edges.push(record);
            } else {
                node_slot.get_or_insert(layout.len());
                if node_slot == Some(layout.len()) {
                    layout.push(None);
                }
                chain_nodes.push(record);
            }
        } else {
            layout.push(Some(record));
        }
    }
    let mut chain_nodes = Some(sorted(chain_nodes));
    let mut chain_edges = Some(sorted(chain_edges));
    let mut output = Vec::with_capacity(layout.len());
    for (slot, record) in layout.into_iter().enumerate() {
        match record {
            Some(record) => output.push(record),
            None if Some(slot) == node_slot => {
                output.extend(chain_nodes.take().into_iter().flatten());
            }
            None => output.extend(chain_edges.take().into_iter().flatten()),
        }
    }
    output
}

/// The encoder state at `tip_sha` of `repository_id`'s delta chain.
///
/// For resuming a replay: the content fingerprint of every record group the
/// commit's full state holds. `None` when the graph has no delta chain
/// node for that commit (a legacy full-copy graph): a resume then starts a
/// new chain.
#[must_use]
pub fn chain_state_at(
    records: &[GraphRecord],
    repository_id: &str,
    tip_sha: &str,
) -> Option<DeltaState> {
    let chains = Chains::build(records)?;
    let node = chains
        .nodes
        .iter()
        .position(|node| node.sha == tip_sha && node.repository == repository_id)?;
    let path = chains.path_to(node)?;
    let mut state: HashMap<&str, Vec<usize>> = HashMap::new();
    for node in path {
        chains.apply(node, records, &mut state);
    }
    Some(
        state
            .into_iter()
            .map(|(id, indices)| {
                (
                    id.to_owned(),
                    group_fingerprint(indices.iter().map(|&index| &records[index])),
                )
            })
            .collect(),
    )
}

/// Delta-encodes the commits `new_commits` (in replay order) of a resumed
/// replay whose prior part ends at `tip_sha`.
///
/// `records` holds the prior graph plus every record of the new commits as a
/// full-copy replay wrote them. When the prior graph is delta-encoded the
/// first new commit is encoded against the tip's state; otherwise (a legacy
/// full-copy frontier) the new commits start a chain of their own.
#[must_use]
pub fn encode_resumed(
    records: Vec<GraphRecord>,
    repository_id: &str,
    tip_sha: &str,
    new_commits: &[String],
) -> Vec<GraphRecord> {
    if new_commits.is_empty() {
        return records;
    }
    let mut encoder = chain_state_at(&records, repository_id, tip_sha)
        .map_or_else(DeltaEncoder::new, |state| {
            DeltaEncoder::resume(tip_sha.to_owned(), state)
        });
    let new: HashSet<&str> = new_commits.iter().map(String::as_str).collect();
    let mut kept: Vec<GraphRecord> = Vec::with_capacity(records.len());
    let mut by_commit: HashMap<String, Vec<GraphRecord>> = HashMap::new();
    for record in records {
        match record_commit(&record) {
            Some(sha) if new.contains(sha) => {
                by_commit.entry(sha.to_owned()).or_default().push(record);
            }
            _ => kept.push(record),
        }
    }
    for sha in new_commits {
        let batch = by_commit.remove(sha).unwrap_or_default();
        kept.extend(encoder.encode_commit(sha, batch));
    }
    kept
}

/// Where each delta-encoded commit sits in its chain: the chain's root
/// commit and the distance from it.
#[derive(Debug, Clone)]
struct ChainPosition {
    root: String,
    depth: usize,
}

/// Delta-chain lookups for a store that ingests a delta-encoded graph.
///
/// An edge stamped with commit `C` links to its endpoints' versions live at
/// `C`. In a delta-encoded graph an endpoint that did not change at `C` has
/// no version stamped `C`; its live version is the one written at the
/// nearest earlier commit of the chain, unless the endpoint was retired in
/// between. [`Self::live_version_at`] finds it.
#[derive(Debug, Default)]
pub struct DeltaChainIndex {
    /// Each registered commit's marker.
    markers: HashMap<String, HistoryDeltaPayload>,
    /// Record ID → commits that retired it.
    retired_at: HashMap<String, HashSet<String>>,
    /// Chain positions, rebuilt after a registration.
    positions: std::sync::Mutex<Option<(HashMap<String, ChainPosition>, bool)>>,
}

impl DeltaChainIndex {
    /// Registers commit `sha`'s marker, replacing an earlier one.
    pub fn register(&mut self, sha: &str, payload: &HistoryDeltaPayload) {
        if let Some(previous) = self.markers.insert(sha.to_owned(), payload.clone()) {
            for id in &previous.retired {
                if let Some(shas) = self.retired_at.get_mut(id) {
                    shas.remove(sha);
                }
            }
        }
        for id in &payload.retired {
            self.retired_at
                .entry(id.clone())
                .or_default()
                .insert(sha.to_owned());
        }
        *self
            .positions
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Whether no commit is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.markers.is_empty()
    }

    /// Computes every registered commit's chain position, and whether any
    /// commit is the base of two others (a branched chain).
    fn compute_positions(&self) -> (HashMap<String, ChainPosition>, bool) {
        let mut positions: HashMap<String, ChainPosition> = HashMap::new();
        let mut children: HashMap<&str, usize> = HashMap::new();
        for marker in self.markers.values() {
            if let Some(base) = &marker.base_commit {
                *children.entry(base.as_str()).or_default() += 1;
            }
        }
        let branched = children.values().any(|&count| count > 1);
        for start in self.markers.keys() {
            if positions.contains_key(start) {
                continue;
            }
            // Walk up to a commit with a known position or a root.
            let mut path: Vec<&str> = vec![start.as_str()];
            let mut seen: HashSet<&str> = HashSet::from([start.as_str()]);
            let mut anchor: Option<ChainPosition> = None;
            loop {
                let current = path[path.len() - 1];
                let base = self
                    .markers
                    .get(current)
                    .and_then(|marker| marker.base_commit.as_deref())
                    .filter(|base| self.markers.contains_key(*base));
                let Some(base) = base else {
                    break;
                };
                if let Some(known) = positions.get(base) {
                    anchor = Some(known.clone());
                    break;
                }
                if !seen.insert(base) {
                    // A base loop: treat the loop entry as a root.
                    break;
                }
                path.push(base);
            }
            let (root, mut depth) = anchor.map_or_else(
                || (path[path.len() - 1].to_owned(), 0),
                |known| (known.root, known.depth + 1),
            );
            for sha in path.iter().rev() {
                positions.insert(
                    (*sha).to_owned(),
                    ChainPosition {
                        root: root.clone(),
                        depth,
                    },
                );
                depth += 1;
            }
        }
        (positions, branched)
    }

    /// Whether `ancestor` is `commit` or one of its bases.
    fn is_ancestor(&self, ancestor: &str, commit: &str) -> bool {
        let mut current = commit;
        let mut steps = 0usize;
        loop {
            if current == ancestor {
                return true;
            }
            steps += 1;
            match self
                .markers
                .get(current)
                .and_then(|marker| marker.base_commit.as_deref())
            {
                Some(base) if steps <= self.markers.len() => current = base,
                _ => return false,
            }
        }
    }

    /// The commit, among `version_shas` (the commits `record_id` has a
    /// stored version at), whose version is live at `commit`: the nearest
    /// one at or before `commit` on its chain, with no retirement of
    /// `record_id` in between. `None` when `commit` is not a registered
    /// chain commit or no version is live there.
    pub fn live_version_at<'a>(
        &self,
        record_id: &str,
        commit: &str,
        version_shas: impl IntoIterator<Item = &'a str>,
    ) -> Option<&'a str> {
        let mut cache = self
            .positions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (positions, branched) = cache.get_or_insert_with(|| self.compute_positions());
        let branched = *branched;
        let at = positions.get(commit)?;
        let on_path = |sha: &str, position: &ChainPosition| {
            position.root == at.root
                && position.depth <= at.depth
                && (!branched || self.is_ancestor(sha, commit))
        };
        let (live, live_depth) = version_shas
            .into_iter()
            .filter_map(|sha| positions.get(sha).map(|position| (sha, position)))
            .filter(|(sha, position)| on_path(sha, position))
            .max_by_key(|(_, position)| position.depth)
            .map(|(sha, position)| (sha, position.depth))?;
        let retired_since = self.retired_at.get(record_id).is_some_and(|shas| {
            shas.iter().any(|sha| {
                positions
                    .get(sha.as_str())
                    .is_some_and(|position| position.depth > live_depth && on_path(sha, position))
            })
        });
        drop(cache);
        (!retired_since).then_some(live)
    }
}

/// The IDs `materialize` would list as present at each delta-chain commit,
/// keyed by commit SHA. Test and diagnostic helper.
#[cfg(test)]
fn ids_by_commit(records: &[GraphRecord]) -> BTreeMap<String, std::collections::BTreeSet<String>> {
    let mut by_commit: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    for record in records {
        if let Some(sha) = record_commit(record) {
            by_commit
                .entry(sha.to_owned())
                .or_default()
                .insert(record.id().to_owned());
        }
    }
    by_commit
}

#[cfg(test)]
mod tests;
