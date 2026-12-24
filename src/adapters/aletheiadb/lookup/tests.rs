//! The compact tables against the one-table-per-question index they replace.

use std::collections::BTreeSet;

use chrono::TimeDelta;
use rand::{Rng, SeedableRng, rngs::StdRng};

use super::*;
use crate::adapters::aletheiadb::{ReadBackCandidate, should_replace_read_back_candidate};

/// The index before it was compacted, kept as the reference.
#[derive(Default)]
struct Reference {
    latest: BTreeMap<String, ReadBackCandidate<NodeId>>,
    by_commit: BTreeMap<String, BTreeMap<String, ReadBackCandidate<NodeId>>>,
    by_observation: BTreeMap<String, BTreeMap<TemporalReadKey, ReadBackCandidate<NodeId>>>,
    non_temporal: BTreeMap<String, NodeId>,
    counts: BTreeMap<String, usize>,
}

fn keep_preferred<K: Ord>(
    slots: &mut BTreeMap<K, ReadBackCandidate<NodeId>>,
    key: K,
    candidate: &ReadBackCandidate<NodeId>,
) {
    if should_replace_read_back_candidate(slots.get(&key), candidate) {
        slots.insert(key, candidate.clone());
    }
}

impl Reference {
    fn insert(&mut self, id: &str, node: NodeId, key: Option<TemporalReadKey>) {
        *self.counts.entry(id.to_owned()).or_default() += 1;
        let candidate = ReadBackCandidate {
            storage_id: node,
            temporal_key: key.clone(),
        };
        keep_preferred(&mut self.latest, id.to_owned(), &candidate);
        if let Some(key) = key {
            let commit = key.git_commit.clone();
            let observations = self.by_observation.entry(id.to_owned()).or_default();
            keep_preferred(observations, key, &candidate);
            let commits = self.by_commit.entry(id.to_owned()).or_default();
            keep_preferred(commits, commit, &candidate);
        } else {
            let slot = self.non_temporal.entry(id.to_owned()).or_insert(node);
            *slot = node.max(*slot);
        }
    }

    fn endpoint(&self, id: &str, commit: Option<&str>) -> Result<Option<NodeId>, ()> {
        let commits = self.by_commit.get(id);
        if let Some(found) = commit.and_then(|commit| commits?.get(commit)) {
            return Ok(Some(found.storage_id));
        }
        if let Some(node) = self.non_temporal.get(id) {
            return Ok(Some(*node));
        }
        match commits {
            None => Ok(None),
            Some(commits) if commits.len() == 1 => {
                Ok(commits.values().next().map(|c| c.storage_id))
            }
            Some(_) => Err(()),
        }
    }
}

const COMMITS: [&str; 4] = ["bbbb", "aaaa", "dddd", "cccc"];

fn key(minutes: i64, commit: usize) -> TemporalReadKey {
    let at = DateTime::<Utc>::UNIX_EPOCH + TimeDelta::minutes(minutes);
    TemporalReadKey {
        valid_time: at,
        observed_at: at,
        git_commit: COMMITS[commit].to_owned(),
    }
}

/// Each question has the same answer as before, for any writes in any order.
/// Few times and commits, so that ties are common.
#[test]
fn answers_match_the_reference() {
    let mut rng = StdRng::seed_from_u64(0x1D_100C);
    for _ in 0..500 {
        let mut index = NodeLookupIndex::default();
        let mut reference = Reference::default();
        let ids = ["a", "b", "c", "absent"];
        for _ in 0..rng.gen_range(0..40) {
            let id = rng.gen_range(0..3);
            let node = rng.gen_range(0u16..60);
            let stamp = rng
                .gen_bool(0.7)
                .then(|| (rng.gen_range(0i64..3), rng.gen_range(0usize..4)));
            let node = NodeId::new(u64::from(node)).expect("valid id");
            let key = stamp.map(|(minutes, commit)| key(minutes, commit));
            index.insert(Arc::from(ids[id]), node, key.clone());
            reference.insert(ids[id], node, key);
        }
        assert!(
            index
                .record_ids()
                .eq(reference.latest.keys().map(String::as_str))
        );
        for id in ids {
            assert_eq!(index.contains(id), reference.latest.contains_key(id));
            assert_eq!(
                index.latest_node(id),
                reference.latest.get(id).map(|c| c.storage_id)
            );
            assert_eq!(
                index.non_temporal_node(id),
                reference.non_temporal.get(id).copied()
            );
            assert_eq!(
                index.has_commit_version(id),
                reference.by_commit.contains_key(id)
            );
            assert_eq!(
                index.candidate_count(id),
                reference.counts.get(id).copied().unwrap_or_default()
            );
            assert_eq!(
                index.endpoint_node(id, None).map_err(|_| ()),
                reference.endpoint(id, None)
            );
            for (commit, name) in COMMITS.into_iter().enumerate() {
                let at_commit = reference.by_commit.get(id).and_then(|c| c.get(name));
                assert_eq!(
                    index.node_for_commit(id, name),
                    at_commit.map(|c| c.storage_id)
                );
                assert_eq!(
                    index.endpoint_node(id, Some(name)).map_err(|_| ()),
                    reference.endpoint(id, Some(name))
                );
                for minutes in 0..3 {
                    let key = key(minutes, commit);
                    let seen = reference.by_observation.get(id).and_then(|o| o.get(&key));
                    assert_eq!(
                        index.node_for_observation(id, &key),
                        seen.map(|c| c.storage_id)
                    );
                }
            }
        }
        let mut commit_nodes: Vec<_> = index.commit_nodes().collect();
        commit_nodes.sort_unstable();
        let mut expected: Vec<_> = reference
            .by_commit
            .iter()
            .flat_map(|(id, commits)| commits.values().map(|c| (id.as_str(), c.storage_id)))
            .collect();
        expected.sort_unstable();
        assert_eq!(commit_nodes, expected);
        assert!(
            index.non_temporal_nodes().eq(reference
                .non_temporal
                .iter()
                .map(|(id, node)| (id.as_str(), *node)))
        );
    }
}

#[test]
fn a_record_with_one_version_allocates_no_list() {
    let mut index = NodeLookupIndex::default();
    let node = NodeId::new(1).expect("valid id");
    index.insert(Arc::from("a"), node, Some(key(0, 0)));
    assert!(matches!(index.versions["a"], Versions::One(_)));
    assert!(size_of::<Versions>() <= 48, "{}", size_of::<Versions>());

    let mut edges = EdgeLookupIndex::default();
    edges.push(Arc::from("e"), EdgeId::new(1).expect("valid id"));
    edges.note_seq(Arc::from("e"), 0, true);
    assert!(matches!(edges.edges["e"].ids, EdgeIds::One(_)));
    assert!(size_of::<StoredEdge>() <= 40, "{}", size_of::<StoredEdge>());
}

#[test]
fn edges_keep_creation_order_and_the_latest_sequences() {
    let mut edges = EdgeLookupIndex::default();
    let id = |n| EdgeId::new(n).expect("valid id");
    assert_eq!(edges.get("e"), None);
    assert_eq!(edges.seqs("e"), EdgeWriteSeqs::default());
    for (edge, seq, stamped) in [(5, 0, false), (3, 9, true), (4, 7, false)] {
        edges.push(Arc::from("e"), id(edge));
        edges.note_seq(Arc::from("e"), seq, stamped);
    }
    assert_eq!(edges.get("e"), Some(&[id(5), id(3), id(4)][..]));
    assert_eq!(edges.seqs("e").any(), Some(9));
    assert_eq!(edges.seqs("e").current_state(), Some(7));
    // A sequence of zero is a sequence.
    edges.note_seq(Arc::from("z"), 0, false);
    assert_eq!(edges.seqs("z").current_state(), Some(0));
    assert_eq!(edges.get("z"), None);
}

#[test]
fn shared_text_is_one_string_in_memory() {
    let (a, b) = (shared_text("lookup-shared"), shared_text("lookup-shared"));
    assert!(Arc::ptr_eq(&a, &b));
    assert_eq!(&*a, "lookup-shared");
    let distinct: BTreeSet<_> = [a, shared_text("lookup-other")].into_iter().collect();
    assert_eq!(distinct.len(), 2);
}
