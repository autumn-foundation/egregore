//! Shared latest-write-wins liveness gate for `--graph` query lanes (issue #421).
//!
//! A `--graph` JSONL from `scan`/`ingest`/`export` is an APPEND-ONLY history: a
//! non-temporal node or edge re-ingested AFTER its own tombstone revives that id.
//! Embedded `EmbeddedAletheiaSink::read_all_records` (src/adapters/aletheiadb.rs)
//! already collapses to this current state — it drops a tombstone once a later
//! node write (higher `NodeId`) or edge write (higher `egregore_seq`) of the same
//! id supersedes it, both monotonic in write order. Several query lanes, however,
//! historically gated liveness with a set-membership test
//! (`tombstoned.contains(id) && !has_temporal.contains(id)`) that treats EVERY
//! tombstone as permanently active, so a node/edge re-added after its tombstone
//! stayed hidden over `--graph` while `--data-dir` returned it live — the two
//! supported transports DIVERGED.
//!
//! [`Liveness`] centralizes the correct, transport-agnostic rule in one place so
//! those lanes agree with the embedded read. Given the append-ordered record
//! slice it precomputes:
//!
//! * `last_tomb` — the greatest `Vec` index of a `Tombstone` per `deleted_id`;
//! * `last_write` — the greatest `Vec` index of a `Node`/`Edge` write per
//!   TOMBSTONED id (CROSS-KIND, drives tombstone liveness; an id with no
//!   tombstone is live whatever its writes, so it needs no entry);
//! * `has_temporal` — every TOMBSTONED id carrying a bitemporal/history version
//!   a tombstone can never suppress;
//! * `last_edge_write` / `last_node_write` — the greatest `Vec` index of an
//!   `Edge` / `Node` write per id (PER-KIND, drive version selection), built
//!   lazily on first use.
//!
//! [`Liveness::deleted`] reports a tombstone ACTIVE only when it is the id's most
//! recent write (no later `Node`/`Edge` write of that id follows it), with the
//! `has_temporal` exemption preserved — provably equivalent to the embedded
//! per-tombstone staleness check. [`Liveness::is_latest_edge_version`] selects,
//! for a lane that reads edge metadata (label/resolution/basis) for adjacency,
//! only the LATEST write of a given edge id computed over EDGES ONLY, mirroring
//! embedded `latest_edge_versions` (highest `egregore_seq`). The two write maps
//! are kept SEPARATE because this graph model lets a `Node` and an `Edge`
//! legitimately share one stable record ID (issue #391): keying edge-version
//! selection off the cross-kind map would let a later same-id node write suppress
//! every version of the edge, turning a live adjacency into a phantom absence.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use crate::ir::GraphRecord;
use crate::record_shape::{RecordShape, Shape};

/// Precomputed latest-write-wins liveness view over an append-ordered record
/// slice. See the module docs for the invariant and its equivalence to the
/// embedded current-state read.
///
/// Built tombstone-first: a tombstone can only affect the id it deletes, so
/// `last_write` and `has_temporal` are recorded only for ids that carry a
/// tombstone, and a slice with no tombstone (every plain `eg scan` graph)
/// costs one tag-only pass. The two per-kind version maps are built lazily, on
/// the first [`Liveness::is_latest_edge_version`] /
/// [`Liveness::is_latest_node_version`] call, because most callers only ask
/// [`Liveness::deleted`]. Every answer equals the eager all-id build (the
/// `matches_eager_reference_on_every_short_sequence` test enumerates it).
pub struct Liveness<'a, R = GraphRecord> {
    /// The append-ordered slice the lazy version maps are built from.
    records: &'a [R],
    /// Greatest index of a `Node`/`Edge` write per TOMBSTONED id (cross-kind).
    /// Lookup-only, so hashed: no answer depends on its iteration order.
    last_write: HashMap<&'a str, usize>,
    /// Greatest index of an `Edge` write per id (edge-only), built on first use.
    last_edge_write: OnceLock<BTreeMap<&'a str, usize>>,
    /// Greatest index of a `Node` write per id (node-only), built on first use.
    last_node_write: OnceLock<BTreeMap<&'a str, usize>>,
    /// Greatest index of a `Tombstone` per `deleted_id`. Hashed: every record
    /// write is looked up here, and [`Liveness::active_tombstoned_ids`]
    /// returns its keys as an ordered set, so no answer depends on its order.
    last_tomb: HashMap<&'a str, usize>,
    /// TOMBSTONED ids carrying a bitemporal/history version (never suppressed
    /// by a tombstone). Lookup-only.
    has_temporal: HashSet<&'a str>,
}

impl<'a, R: RecordShape> Liveness<'a, R> {
    /// Builds the liveness view: one pass collects the tombstones, and only when
    /// there is at least one a second pass records the writes of tombstoned ids.
    pub fn new(records: &'a [R]) -> Self {
        let mut last_tomb: HashMap<&'a str, usize> = HashMap::new();
        for (index, r) in records.iter().enumerate() {
            if let Shape::Tombstone { deleted_id } = r.shape() {
                last_tomb.insert(deleted_id, index);
            }
        }
        let mut last_write: HashMap<&'a str, usize> = HashMap::new();
        let mut has_temporal: HashSet<&'a str> = HashSet::new();
        if !last_tomb.is_empty() {
            for (index, r) in records.iter().enumerate() {
                let (id, temporal) = match r.shape() {
                    Shape::Node(node) => (node.id, node.temporal),
                    Shape::Edge(edge) => (edge.id, edge.temporal),
                    Shape::Tombstone { .. } => continue,
                };
                if let Some((&key, _)) = last_tomb.get_key_value(id) {
                    last_write.insert(key, index);
                    if temporal {
                        has_temporal.insert(key);
                    }
                }
            }
        }
        Self {
            records,
            last_write,
            last_edge_write: OnceLock::new(),
            last_node_write: OnceLock::new(),
            last_tomb,
            has_temporal,
        }
    }

    /// Greatest index of an `Edge` write per id, built on first use.
    fn last_edge_write(&self) -> &BTreeMap<&'a str, usize> {
        self.last_edge_write.get_or_init(|| {
            let mut map = BTreeMap::new();
            for (index, r) in self.records.iter().enumerate() {
                if let Shape::Edge(edge) = r.shape() {
                    map.insert(edge.id, index);
                }
            }
            map
        })
    }

    /// Greatest index of a `Node` write per id, built on first use.
    fn last_node_write(&self) -> &BTreeMap<&'a str, usize> {
        self.last_node_write.get_or_init(|| {
            let mut map = BTreeMap::new();
            for (index, r) in self.records.iter().enumerate() {
                if let Shape::Node(node) = r.shape() {
                    map.insert(node.id, index);
                }
            }
            map
        })
    }

    /// True when `id`'s most recent write is a tombstone — i.e. a tombstone
    /// exists and no later non-tombstone write of that id follows it (or none
    /// exists at all). An id carrying a bitemporal/history version is exempt and
    /// never reported deleted. A tombstone with NO later re-add still deletes its
    /// id (parity with the embedded read).
    pub fn deleted(&self, id: &str) -> bool {
        !self.has_temporal.contains(id) && self.tombstone_active(id)
    }

    /// True when `id`'s most recent write is a tombstone, WITHOUT the
    /// bitemporal exemption of [`Liveness::deleted`]. For a caller that applies
    /// its own temporal handling but still needs latest-write-wins for ordinary
    /// tombstones: a tombstone followed by a later same-id write is stale.
    pub fn tombstone_active(&self, id: &str) -> bool {
        self.last_tomb
            .get(id)
            .is_some_and(|&ti| self.last_write.get(id).is_none_or(|&wi| ti > wi))
    }

    /// Every id whose tombstone is still active (see
    /// [`Liveness::tombstone_active`]).
    pub fn active_tombstoned_ids(&self) -> BTreeSet<&'a str> {
        self.last_tomb
            .keys()
            .copied()
            .filter(|id| self.tombstone_active(id))
            .collect()
    }

    /// True when the record at append index `index` is the LATEST write of edge
    /// `edge_id` computed over EDGES ONLY. A lane that reads edge metadata for
    /// adjacency includes an edge record only when this holds, so a stale earlier
    /// version — or a later same-id NODE write (issue #391) — never shadows the
    /// edge's current metadata (mirrors embedded `latest_edge_versions`).
    pub fn is_latest_edge_version(&self, edge_id: &str, index: usize) -> bool {
        self.last_edge_write().get(edge_id) == Some(&index)
    }

    /// True when the record at append index `index` is the LATEST write of node
    /// `node_id` computed over NODES ONLY — the node-side mirror of
    /// [`Self::is_latest_edge_version`].
    ///
    /// A lane that reads a node's own relationship metadata (`superseded_by`,
    /// `evidence_links`) must select only the latest version: an append-only
    /// `--graph` that rewrites a non-temporal node to REMOVE a
    /// `SUPERSEDES`/`CONTRADICTS` link leaves both physical versions live
    /// (neither is tombstoned), so reading every version would resurrect the
    /// withdrawn relationship while the embedded read — which retains only the
    /// latest node write — would not.
    ///
    /// Computed over NODES ONLY for the same reason the edge map is edge-only
    /// (issue #391): a node and an edge may legitimately share one stable record
    /// ID, and keying off the cross-kind map would let a later same-id EDGE
    /// write suppress the node's current metadata.
    ///
    /// Callers must apply this only to NON-temporal nodes: bitemporal history
    /// versions of one id are distinct legitimate snapshots, not stale rewrites.
    pub fn is_latest_node_version(&self, node_id: &str, index: usize) -> bool {
        self.last_node_write().get(node_id) == Some(&index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{EdgeLabel, NodeKind, SourceSpan, TemporalMetadata};

    fn node(id: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Symbol,
            Some("src/lib.rs".to_owned()),
            Some(SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 2,
                start_column: None,
                end_column: None,
            }),
            Some("foo".to_owned()),
            "symbol foo".to_owned(),
        )
    }

    fn edge(id_label: EdgeLabel, source: &str, target: &str) -> GraphRecord {
        GraphRecord::edge(
            id_label,
            source.to_owned(),
            target.to_owned(),
            Some("1.0".to_owned()),
            "edge".to_owned(),
        )
    }

    fn tombstone(deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("codegraph:v5:tomb_{deleted_id}"),
            schema_version: 5,
            deleted_id: deleted_id.to_owned(),
            summary: "removed".to_owned(),
            producer: None,
        }
    }

    #[test]
    fn tombstone_with_no_reingest_deletes_id() {
        let records = vec![node("codegraph:v5:a"), tombstone("codegraph:v5:a")];
        let liveness = Liveness::new(&records);
        assert!(liveness.deleted("codegraph:v5:a"));
    }

    #[test]
    fn node_reingested_after_tombstone_is_live() {
        // Append order: node, Tombstone(node), node again → latest write wins.
        let records = vec![
            node("codegraph:v5:a"),
            tombstone("codegraph:v5:a"),
            node("codegraph:v5:a"),
        ];
        let liveness = Liveness::new(&records);
        assert!(!liveness.deleted("codegraph:v5:a"));
    }

    #[test]
    fn temporal_version_exempts_from_deletion() {
        let live = node("codegraph:v5:a").with_temporal(TemporalMetadata {
            git_commit: "abcdef".to_owned(),
            git_parent_commits: Vec::new(),
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        });
        let records = vec![live, tombstone("codegraph:v5:a")];
        let liveness = Liveness::new(&records);
        assert!(!liveness.deleted("codegraph:v5:a"));
    }

    #[test]
    fn absent_id_is_not_deleted() {
        let records: Vec<GraphRecord> = vec![node("codegraph:v5:a")];
        let liveness = Liveness::new(&records);
        assert!(!liveness.deleted("codegraph:v5:ghost"));
    }

    #[test]
    fn latest_edge_version_is_the_greatest_edge_index() {
        let e0 = edge(EdgeLabel::Calls, "codegraph:v5:a", "codegraph:v5:b");
        let e1 = edge(EdgeLabel::Calls, "codegraph:v5:a", "codegraph:v5:b");
        let edge_id = e0.id().to_owned();
        assert_eq!(edge_id, e1.id());
        let records = vec![e0, e1];
        let liveness = Liveness::new(&records);
        assert!(!liveness.is_latest_edge_version(&edge_id, 0));
        assert!(liveness.is_latest_edge_version(&edge_id, 1));
    }

    #[test]
    fn later_node_sharing_edge_id_does_not_shadow_edge_version() {
        // A Node written AFTER an edge with the same stable id must not win the
        // edge-only selection (issue #391): the edge's own index stays latest.
        let e = edge(EdgeLabel::Calls, "codegraph:v5:a", "codegraph:v5:b");
        let shared = e.id().to_owned();
        let shadow = node(&shared);
        let records = vec![e, shadow];
        let liveness = Liveness::new(&records);
        assert!(liveness.is_latest_edge_version(&shared, 0));
    }

    /// The eager all-id build the tombstone-first [`Liveness`] replaced: every
    /// map over every id, in one pass. Kept as the reference model.
    struct Eager<'a> {
        last_write: BTreeMap<&'a str, usize>,
        last_edge_write: BTreeMap<&'a str, usize>,
        last_node_write: BTreeMap<&'a str, usize>,
        last_tomb: BTreeMap<&'a str, usize>,
        has_temporal: BTreeSet<&'a str>,
    }

    impl<'a> Eager<'a> {
        fn new(records: &'a [GraphRecord]) -> Self {
            let mut e = Eager {
                last_write: BTreeMap::new(),
                last_edge_write: BTreeMap::new(),
                last_node_write: BTreeMap::new(),
                last_tomb: BTreeMap::new(),
                has_temporal: BTreeSet::new(),
            };
            for (index, r) in records.iter().enumerate() {
                match r {
                    GraphRecord::Node { id, temporal, .. } => {
                        e.last_write.insert(id.as_str(), index);
                        e.last_node_write.insert(id.as_str(), index);
                        if temporal.is_some() {
                            e.has_temporal.insert(id.as_str());
                        }
                    }
                    GraphRecord::Edge { id, temporal, .. } => {
                        e.last_write.insert(id.as_str(), index);
                        e.last_edge_write.insert(id.as_str(), index);
                        if temporal.is_some() {
                            e.has_temporal.insert(id.as_str());
                        }
                    }
                    GraphRecord::Tombstone { deleted_id, .. } => {
                        e.last_tomb.insert(deleted_id.as_str(), index);
                    }
                }
            }
            e
        }

        fn tombstone_active(&self, id: &str) -> bool {
            self.last_tomb
                .get(id)
                .is_some_and(|&ti| self.last_write.get(id).is_none_or(|&wi| ti > wi))
        }

        fn deleted(&self, id: &str) -> bool {
            !self.has_temporal.contains(id) && self.tombstone_active(id)
        }
    }

    fn history() -> TemporalMetadata {
        TemporalMetadata {
            git_commit: "abcdef".to_owned(),
            git_parent_commits: Vec::new(),
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        }
    }

    fn edge_with_id(id: &str) -> GraphRecord {
        let mut e = edge(EdgeLabel::Calls, "codegraph:v5:s", "codegraph:v5:t");
        if let GraphRecord::Edge { id: edge_id, .. } = &mut e {
            id.clone_into(edge_id);
        }
        e
    }

    /// Bounded model check of the tombstone-first build against the eager
    /// reference: every append sequence of up to five records over two ids and
    /// five record shapes (node, temporal node, edge, temporal edge, tombstone;
    /// a node and an edge may share an id, issue #391) answers every query —
    /// `deleted`, `tombstone_active`, `active_tombstoned_ids` and both
    /// version selectors at every index — exactly as the eager build does.
    #[test]
    fn matches_eager_reference_on_every_short_sequence() {
        const IDS: [&str; 3] = ["codegraph:v5:a", "codegraph:v5:b", "codegraph:v5:ghost"];
        let make = |op: usize| -> GraphRecord {
            let id = IDS[op / 5];
            match op % 5 {
                0 => node(id),
                1 => node(id).with_temporal(history()),
                2 => edge_with_id(id),
                3 => edge_with_id(id).with_temporal(history()),
                _ => tombstone(id),
            }
        };
        let alphabet: usize = 10; // five shapes over the two real ids
        let mut checked = 0_usize;
        for len in 0..=5_u32 {
            for code in 0..alphabet.pow(len) {
                let mut rest = code;
                let records: Vec<GraphRecord> = (0..len)
                    .map(|_| {
                        let op = rest % alphabet;
                        rest /= alphabet;
                        make(op)
                    })
                    .collect();
                let fast = Liveness::new(&records);
                let eager = Eager::new(&records);
                for id in IDS {
                    assert_eq!(fast.deleted(id), eager.deleted(id), "{records:?} {id}");
                    assert_eq!(
                        fast.tombstone_active(id),
                        eager.tombstone_active(id),
                        "{records:?} {id}"
                    );
                    for index in 0..=records.len() {
                        assert_eq!(
                            fast.is_latest_edge_version(id, index),
                            eager.last_edge_write.get(id) == Some(&index),
                            "{records:?} {id} {index}"
                        );
                        assert_eq!(
                            fast.is_latest_node_version(id, index),
                            eager.last_node_write.get(id) == Some(&index),
                            "{records:?} {id} {index}"
                        );
                    }
                }
                let eager_active: BTreeSet<&str> = eager
                    .last_tomb
                    .keys()
                    .copied()
                    .filter(|id| eager.tombstone_active(id))
                    .collect();
                assert_eq!(fast.active_tombstoned_ids(), eager_active, "{records:?}");
                checked += 1;
            }
        }
        assert_eq!(checked, 111_111);
    }

    #[test]
    fn graph_without_tombstones_records_no_writes() {
        let records = vec![node("codegraph:v5:a"), edge_with_id("codegraph:v5:b")];
        let liveness = Liveness::new(&records);
        assert!(liveness.last_tomb.is_empty());
        assert!(liveness.last_write.is_empty());
        assert!(liveness.has_temporal.is_empty());
        assert!(liveness.last_edge_write.get().is_none());
        assert!(liveness.last_node_write.get().is_none());
        assert!(liveness.is_latest_edge_version("codegraph:v5:b", 1));
        assert!(liveness.is_latest_node_version("codegraph:v5:a", 0));
    }

    #[test]
    fn only_tombstoned_ids_are_tracked() {
        let records = vec![
            node("codegraph:v5:a"),
            node("codegraph:v5:b").with_temporal(history()),
            tombstone("codegraph:v5:a"),
            node("codegraph:v5:a"),
        ];
        let liveness = Liveness::new(&records);
        assert_eq!(
            liveness.last_write.keys().copied().collect::<Vec<_>>(),
            vec!["codegraph:v5:a"]
        );
        assert!(liveness.has_temporal.is_empty());
        assert!(!liveness.deleted("codegraph:v5:a"));
        assert!(!liveness.deleted("codegraph:v5:b"));
    }
}
