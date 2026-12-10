use std::collections::BTreeSet;

use super::*;
use crate::ir::{EdgeLabel, GraphRecord, NodeKind, TemporalMetadata};

fn temporal(sha: &str, parent: Option<&str>, second: u32) -> TemporalMetadata {
    TemporalMetadata {
        git_commit: sha.to_owned(),
        git_parent_commits: parent.map(str::to_owned).into_iter().collect(),
        valid_time: format!("2026-01-01T00:00:{second:02}Z"),
        author_time: None,
        observed_at: format!("2026-01-01T00:00:{second:02}Z"),
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

const REPO: &str = "repo:test";

fn commit_node(repo: &str, sha: &str, t: &TemporalMetadata) -> GraphRecord {
    GraphRecord::node(
        format!("commit:{repo}:{sha}"),
        NodeKind::Commit,
        None,
        None,
        Some(sha.to_owned()),
        format!("Git commit {sha}"),
    )
    .with_temporal(t.clone())
}

fn repo_contains_commit(repo: &str, sha: &str) -> GraphRecord {
    GraphRecord::edge(
        EdgeLabel::Contains,
        repo.to_owned(),
        format!("commit:{repo}:{sha}"),
        Some("1.0".to_owned()),
        format!("Repository contains commit {sha}"),
    )
}

fn symbol(name: &str, body: &str, t: &TemporalMetadata) -> GraphRecord {
    GraphRecord::node(
        format!("sym:{name}"),
        NodeKind::Symbol,
        Some("src/lib.rs".to_owned()),
        None,
        Some(name.to_owned()),
        format!("fn {name} {body}"),
    )
    .with_temporal(t.clone())
}

fn calls(from: &str, to: &str, t: &TemporalMetadata) -> GraphRecord {
    GraphRecord::edge(
        EdgeLabel::Calls,
        format!("sym:{from}"),
        format!("sym:{to}"),
        Some("1.0".to_owned()),
        format!("{from} calls {to}"),
    )
    .with_temporal(t.clone())
}

/// One commit of a synthetic replay: the full tree as a full-copy replay
/// writes it, plus the commit's non-temporal `CONTAINS` edge.
struct Commit {
    sha: String,
    records: Vec<GraphRecord>,
}

/// Builds the commits of a history whose trees are given as
/// `(name, body)` symbols plus `(from, to)` call edges.
/// One commit's `(name, body)` symbols.
type Symbols<'a> = Vec<(&'a str, &'a str)>;

/// One commit's tree: `(name, body)` symbols and `(from, to)` call edges.
type Tree<'a> = (Vec<(&'a str, &'a str)>, Vec<(&'a str, &'a str)>);

fn history(repo: &str, trees: &[Tree<'_>]) -> Vec<Commit> {
    let mut commits = Vec::new();
    let mut parent: Option<String> = None;
    for (index, (symbols, edges)) in trees.iter().enumerate() {
        let sha = format!("{repo}-c{index}");
        let t = temporal(&sha, parent.as_deref(), u32::try_from(index).unwrap_or(0));
        let mut records = vec![
            commit_node(repo, &sha, &t),
            repo_contains_commit(repo, &sha),
        ];
        for (name, body) in symbols {
            records.push(symbol(name, body, &t));
        }
        for (from, to) in edges {
            records.push(calls(from, to, &t));
        }
        parent = Some(sha.clone());
        commits.push(Commit { sha, records });
    }
    commits
}

fn full_copy(commits: &[Commit]) -> Vec<GraphRecord> {
    commits
        .iter()
        .flat_map(|commit| commit.records.iter().cloned())
        .collect()
}

fn encoded(commits: &[Commit]) -> Vec<GraphRecord> {
    let mut encoder = DeltaEncoder::new();
    commits
        .iter()
        .flat_map(|commit| encoder.encode_commit(&commit.sha, commit.records.clone()))
        .collect()
}

/// Canonical form for comparing graphs: sorted serialized lines, with the
/// delta marker removed (a full-copy replay has none).
fn canonical(records: &[GraphRecord]) -> Vec<String> {
    let mut lines: Vec<String> = records
        .iter()
        .map(|record| {
            let mut record = record.clone();
            if let GraphRecord::Node { history_delta, .. } = &mut record {
                *history_delta = None;
            }
            serde_json::to_string(&record).expect("serialize")
        })
        .collect();
    lines.sort();
    lines
}

fn with_markers(records: &[GraphRecord]) -> Vec<String> {
    let mut lines: Vec<String> = records
        .iter()
        .map(|record| serde_json::to_string(record).expect("serialize"))
        .collect();
    lines.sort();
    lines
}

fn sample_trees() -> Vec<Tree<'static>> {
    vec![
        (vec![("a", "v1"), ("b", "v1")], vec![("a", "b")]),
        // Unchanged commit.
        (vec![("a", "v1"), ("b", "v1")], vec![("a", "b")]),
        // `b` changes, `c` appears with a new edge.
        (
            vec![("a", "v1"), ("b", "v2"), ("c", "v1")],
            vec![("a", "b"), ("b", "c")],
        ),
        // `b` and its edges are deleted.
        (vec![("a", "v1"), ("c", "v1")], vec![]),
        // `b` comes back with its first body, and so does the edge.
        (
            vec![("a", "v1"), ("b", "v1"), ("c", "v1")],
            vec![("a", "b")],
        ),
    ]
}

#[test]
fn materialized_deltas_equal_the_full_copy_replay() {
    let commits = history(REPO, &sample_trees());
    let delta = encoded(&commits);
    assert_eq!(
        canonical(&materialize(delta)),
        canonical(&full_copy(&commits))
    );
}

#[test]
fn deltas_skip_unchanged_records_and_list_retired_ids() {
    let commits = history(REPO, &sample_trees());
    let delta = encoded(&commits);
    let by_commit = ids_by_commit(&delta);
    // The unchanged commit writes only its own commit node.
    assert_eq!(
        by_commit[&format!("{REPO}-c1")],
        BTreeSet::from([format!("commit:{REPO}:{REPO}-c1")])
    );
    let markers: Vec<&HistoryDeltaPayload> = delta
        .iter()
        .filter_map(GraphRecord::history_delta)
        .collect();
    assert_eq!(markers.len(), 5);
    assert_eq!(markers[0].base_commit, None);
    assert_eq!(markers[1].base_commit.as_deref(), Some("repo:test-c0"));
    // c1 retires c0's commit node; c3 retires `b` and both of its edges.
    assert_eq!(markers[1].retired, vec![format!("commit:{REPO}:{REPO}-c0")]);
    let b_edges: Vec<String> = [
        calls("a", "b", &temporal("x", None, 0)),
        calls("b", "c", &temporal("x", None, 0)),
    ]
    .iter()
    .map(|edge| edge.id().to_owned())
    .collect();
    for id in b_edges.iter().chain(std::iter::once(&"sym:b".to_owned())) {
        assert!(markers[3].retired.contains(id), "{id} retired at c3");
    }
    // Delta output is much smaller than the full copy.
    assert!(delta.len() < full_copy(&commits).len());
}

#[test]
fn a_graph_without_markers_is_returned_unchanged() {
    let commits = history(REPO, &sample_trees());
    let full = full_copy(&commits);
    assert_eq!(materialize(full.clone()), full);
}

#[test]
fn materialize_is_idempotent() {
    let commits = history(REPO, &sample_trees());
    let once = materialize(encoded(&commits));
    let twice = materialize(once.clone());
    assert_eq!(canonical(&twice), canonical(&once));
}

#[test]
fn a_resumed_replay_encodes_against_the_tip_state() {
    let commits = history(REPO, &sample_trees());
    let (prior, new) = commits.split_at(2);
    let mut records = encoded(prior);
    for commit in new {
        records.extend(commit.records.iter().cloned());
    }
    let new_shas: Vec<String> = new.iter().map(|commit| commit.sha.clone()).collect();
    let resumed = encode_resumed(records, REPO, &prior[1].sha, &new_shas);
    assert_eq!(with_markers(&resumed), with_markers(&encoded(&commits)));
    assert_eq!(
        canonical(&materialize(resumed)),
        canonical(&full_copy(&commits))
    );
}

#[test]
fn a_resume_over_a_full_copy_frontier_starts_a_new_chain() {
    let commits = history(REPO, &sample_trees());
    let (prior, new) = commits.split_at(2);
    let mut records = full_copy(prior);
    for commit in new {
        records.extend(commit.records.iter().cloned());
    }
    let new_shas: Vec<String> = new.iter().map(|commit| commit.sha.clone()).collect();
    let resumed = encode_resumed(records, REPO, &prior[1].sha, &new_shas);
    let first_new = resumed
        .iter()
        .find_map(GraphRecord::history_delta)
        .expect("marker");
    assert_eq!(first_new.base_commit, None);
    assert_eq!(
        canonical(&materialize(resumed)),
        canonical(&full_copy(&commits))
    );
}

#[test]
fn chains_of_two_repositories_stay_apart() {
    let one = history("repo:one", &sample_trees());
    let two = history(
        "repo:two",
        &[
            (vec![("x", "v1")], vec![]),
            (vec![("x", "v2"), ("y", "v1")], vec![("x", "y")]),
        ],
    );
    let mut delta = encoded(&one);
    delta.extend(encoded(&two));
    let mut full = full_copy(&one);
    full.extend(full_copy(&two));
    assert_eq!(canonical(&materialize(delta)), canonical(&full));
}

#[test]
fn a_rewritten_history_branches_from_the_shared_prefix() {
    // Two replays of one repository share c0..c1 and then diverge, as a
    // full replay after a force-push writes them into one store.
    let first = history(REPO, &sample_trees());
    let mut rewritten_trees = sample_trees();
    rewritten_trees.truncate(2);
    rewritten_trees.push((vec![("a", "v9")], vec![]));
    let mut second = history(REPO, &rewritten_trees);
    // Give the diverging commit its own SHA.
    let sha = format!("{REPO}-r2");
    let t = temporal(&sha, Some(&format!("{REPO}-c1")), 9);
    second[2] = Commit {
        sha: sha.clone(),
        records: vec![
            commit_node(REPO, &sha, &t),
            repo_contains_commit(REPO, &sha),
            symbol("a", "v9", &t),
        ],
    };
    let mut delta = encoded(&first);
    delta.extend(encoded(&second));
    let materialized = materialize(delta);
    let at_r2: BTreeSet<String> = ids_by_commit(&materialized)[&sha].clone();
    assert_eq!(
        at_r2,
        BTreeSet::from([format!("commit:{REPO}:{sha}"), "sym:a".to_owned()])
    );
    let mut full = full_copy(&first);
    full.extend(second[2].records.iter().cloned());
    // Every shared-prefix record is duplicated by the second replay; compare
    // without duplicates.
    let mut got = canonical(&materialized);
    got.dedup();
    let mut want = canonical(&full);
    want.dedup();
    assert_eq!(got, want);
}

/// Deterministic pseudo-random histories: every encoding materializes back
/// to its full copy, and a resume at any point encodes the same deltas.
#[test]
fn random_histories_round_trip() {
    let mut seed: u64 = 0x5eed;
    let mut next = move |bound: usize| -> usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap_or(0) % bound
    };
    let names = ["a", "b", "c", "d", "e", "f"];
    let bodies = ["v1", "v2", "v3"];
    for _ in 0..200 {
        let commit_count = 1 + next(8);
        let mut trees = Vec::new();
        for _ in 0..commit_count {
            let symbols: Vec<(&str, &str)> = names
                .iter()
                .filter(|_| next(3) > 0)
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .map(|name| (name, bodies[next(3)]))
                .collect();
            let mut edges = Vec::new();
            for (from, _) in &symbols {
                for (to, _) in &symbols {
                    if from != to && next(5) == 0 {
                        edges.push((*from, *to));
                    }
                }
            }
            trees.push((symbols, edges));
        }
        let commits = history(REPO, &trees);
        let delta = encoded(&commits);
        assert_eq!(
            canonical(&materialize(delta.clone())),
            canonical(&full_copy(&commits))
        );
        let cut = next(commit_count);
        if cut > 0 {
            let (prior, new) = commits.split_at(cut);
            let mut records = encoded(prior);
            for commit in new {
                records.extend(commit.records.iter().cloned());
            }
            let new_shas: Vec<String> = new.iter().map(|commit| commit.sha.clone()).collect();
            let resumed = encode_resumed(records, REPO, &prior[cut - 1].sha, &new_shas);
            assert_eq!(with_markers(&resumed), with_markers(&delta));
        }
    }
}

fn marker(base: Option<&str>, retired: &[&str]) -> HistoryDeltaPayload {
    HistoryDeltaPayload {
        base_commit: base.map(str::to_owned),
        retired: retired.iter().map(|id| (*id).to_owned()).collect(),
    }
}

#[test]
fn live_version_follows_the_chain_and_stops_at_a_retirement() {
    let mut index = DeltaChainIndex::default();
    assert!(index.is_empty());
    // Registered out of order, as a sorted ingest writes commit nodes.
    index.register("c3", &marker(Some("c2"), &[]));
    index.register("c0", &marker(None, &[]));
    index.register("c2", &marker(Some("c1"), &["x"]));
    index.register("c1", &marker(Some("c0"), &[]));
    assert!(!index.is_empty());
    let versions = ["c0"];
    assert_eq!(index.live_version_at("x", "c0", versions), Some("c0"));
    assert_eq!(index.live_version_at("x", "c1", versions), Some("c0"));
    // Retired at c2: nothing is live at c2 or c3.
    assert_eq!(index.live_version_at("x", "c2", versions), None);
    assert_eq!(index.live_version_at("x", "c3", versions), None);
    // Re-added at c3.
    let versions = ["c0", "c3"];
    assert_eq!(index.live_version_at("x", "c3", versions), Some("c3"));
    assert_eq!(index.live_version_at("x", "c1", versions), Some("c0"));
    // A commit outside every chain answers nothing.
    assert_eq!(index.live_version_at("x", "zz", versions), None);
    // Re-registering a commit replaces its retirements.
    index.register("c2", &marker(Some("c1"), &[]));
    assert_eq!(index.live_version_at("x", "c2", ["c0"]), Some("c0"));
}

#[test]
fn live_version_on_a_branched_chain_stays_on_its_branch() {
    let mut index = DeltaChainIndex::default();
    index.register("c0", &marker(None, &[]));
    index.register("a1", &marker(Some("c0"), &[]));
    index.register("a2", &marker(Some("a1"), &[]));
    index.register("b1", &marker(Some("c0"), &[]));
    index.register("b2", &marker(Some("b1"), &[]));
    // A version written on branch `a` is not live on branch `b`.
    assert_eq!(index.live_version_at("x", "b2", ["c0", "a1"]), Some("c0"));
    assert_eq!(index.live_version_at("x", "a2", ["c0", "a1"]), Some("a1"));
}

#[test]
fn store_order_keeps_other_records_in_place_and_sorts_chain_copies() {
    let commits = history(REPO, &sample_trees());
    let mut records = vec![GraphRecord::node(
        "project:v1:first".to_owned(),
        NodeKind::Task,
        None,
        None,
        None,
        "first".to_owned(),
    )];
    records.extend(encoded(&commits));
    records.push(GraphRecord::node(
        "project:v1:last".to_owned(),
        NodeKind::Task,
        None,
        None,
        None,
        "last".to_owned(),
    ));
    let store = materialize_in_store_order(records.clone());
    assert_eq!(store.first().map(GraphRecord::id), Some("project:v1:first"));
    assert_eq!(store.last().map(GraphRecord::id), Some("project:v1:last"));
    assert_eq!(canonical(&store), canonical(&materialize(records.clone())));
    // Chain copies are in the `--graph` order, nodes first.
    let nodes_then_edges = |records: &[GraphRecord]| -> Vec<String> {
        let (mut nodes, mut edges): (Vec<String>, Vec<String>) = records
            .iter()
            .filter(|record| record_commit(record).is_some())
            .map(|record| serde_json::to_string(record).expect("serialize"))
            .partition(|line| line.starts_with(r#"{"record_type":"node""#));
        nodes.append(&mut edges);
        nodes
    };
    assert_eq!(
        nodes_then_edges(&store),
        nodes_then_edges(&materialize_in_file_order(records))
    );
    // No marker: unchanged.
    let full = full_copy(&commits);
    assert_eq!(materialize_in_store_order(full.clone()), full);
}

#[test]
fn repositories_sharing_commit_shas_route_by_owner() {
    // A fork and its upstream ingested together: both replays stamp the
    // same commit SHAs, and each symbol is reachable from its own
    // repository through a `CONTAINS` edge.
    let shas = ["shared-c0", "shared-c1", "shared-c2"];
    let trees: [(&str, Vec<Symbols<'_>>); 2] = [
        (
            "repo:upstream",
            vec![
                vec![("a", "v1"), ("b", "v1")],
                vec![("a", "v1")],
                vec![("a", "v2")],
            ],
        ),
        (
            "repo:fork",
            vec![
                vec![("x", "v1")],
                vec![("x", "v1"), ("y", "v1")],
                vec![("y", "v1")],
            ],
        ),
    ];
    let mut delta = Vec::new();
    let mut full = Vec::new();
    for (repo, commits) in &trees {
        let mut encoder = DeltaEncoder::new();
        let mut parent: Option<&str> = None;
        for (index, symbols) in commits.iter().enumerate() {
            let sha = shas[index];
            let t = temporal(sha, parent, u32::try_from(index).unwrap_or(0));
            let mut records = vec![commit_node(repo, sha, &t), repo_contains_commit(repo, sha)];
            for (name, body) in symbols {
                let id = format!("{repo}:{name}");
                records.push(
                    GraphRecord::node(
                        id.clone(),
                        NodeKind::Symbol,
                        None,
                        None,
                        Some((*name).to_owned()),
                        (*body).to_owned(),
                    )
                    .with_temporal(t.clone()),
                );
                records.push(
                    GraphRecord::edge(
                        EdgeLabel::Contains,
                        (*repo).to_owned(),
                        id,
                        None,
                        "contains".to_owned(),
                    )
                    .with_temporal(t.clone()),
                );
            }
            full.extend(records.iter().cloned());
            delta.extend(encoder.encode_commit(sha, records));
            parent = Some(sha);
        }
    }
    for repo in ["repo:upstream", "repo:fork"] {
        delta.push(GraphRecord::node(
            repo.to_owned(),
            NodeKind::Repository,
            None,
            None,
            None,
            repo.to_owned(),
        ));
        full.push(GraphRecord::node(
            repo.to_owned(),
            NodeKind::Repository,
            None,
            None,
            None,
            repo.to_owned(),
        ));
    }
    assert_eq!(canonical(&materialize(delta)), canonical(&full));
}
