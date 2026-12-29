use std::collections::BTreeSet;

use super::*;
use crate::ir::{
    EdgeLabel, GraphRecord, NodeKind, SnapshotHead, SourceSnapshotPayload, TemporalMetadata,
};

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
    index.register("commit:c3", "c3", &marker(Some("c2"), &[]));
    index.register("commit:c0", "c0", &marker(None, &[]));
    index.register("commit:c2", "c2", &marker(Some("c1"), &["x"]));
    index.register("commit:c1", "c1", &marker(Some("c0"), &[]));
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
    index.register("commit:c2", "c2", &marker(Some("c1"), &[]));
    assert_eq!(index.live_version_at("x", "c2", ["c0"]), Some("c0"));
}

#[test]
fn live_version_on_a_branched_chain_stays_on_its_branch() {
    let mut index = DeltaChainIndex::default();
    index.register("commit:c0", "c0", &marker(None, &[]));
    index.register("commit:a1", "a1", &marker(Some("c0"), &[]));
    index.register("commit:a2", "a2", &marker(Some("a1"), &[]));
    index.register("commit:b1", "b1", &marker(Some("c0"), &[]));
    index.register("commit:b2", "b2", &marker(Some("b1"), &[]));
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

/// A fork and its upstream ingested together: both replays stamp the same
/// commit SHAs; returns the delta graph and the full-copy graph.
fn shared_sha_graphs() -> (Vec<GraphRecord>, Vec<GraphRecord>) {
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
    (delta, full)
}

#[test]
fn repositories_sharing_commit_shas_route_by_owner() {
    // A fork and its upstream ingested together: both replays stamp the
    // same commit SHAs, and each symbol is reachable from its own
    // repository through a `CONTAINS` edge.
    let (delta, full) = shared_sha_graphs();
    assert_eq!(canonical(&materialize(delta)), canonical(&full));
}

/// Codex review on upstream PR 536 (P1): a record another producer stamped
/// with a chain commit (a captured `BenchmarkRun`, a commit-pinned evidence
/// edge) describes that commit only and must not be carried to later ones.
#[test]
fn records_from_other_producers_are_not_inherited() {
    let commits = history(REPO, &sample_trees());
    let mut records = encoded(&commits);
    let first = &commits[0].sha;
    let t = temporal(first, None, 0);
    let bench = GraphRecord::node(
        "verification:v1:bench".to_owned(),
        NodeKind::BenchmarkRun,
        None,
        None,
        Some("bench".to_owned()),
        "benchmark run".to_owned(),
    )
    .with_temporal(t.clone());
    let evidence = GraphRecord::edge(
        EdgeLabel::Observes,
        "agent_memory:v1:obs".to_owned(),
        "sym:a".to_owned(),
        None,
        "observes a".to_owned(),
    )
    .with_temporal(t);
    records.push(bench.clone());
    records.push(evidence.clone());
    let out = materialize(records);
    for kept in [&bench, &evidence] {
        let copies: Vec<&GraphRecord> = out
            .iter()
            .filter(|record| record.id() == kept.id())
            .collect();
        assert_eq!(copies.len(), 1, "{} must not be copied", kept.id());
        assert_eq!(copies[0], kept, "{} must keep its own temporal", kept.id());
    }
}

/// Codex review on upstream PR 536 (P2): a legacy full-copy replay of
/// another repository that shares the chain's SHAs keeps its records as
/// stored, even when each SHA has a single delta-marked candidate.
#[test]
fn an_unmarked_repository_sharing_shas_is_left_alone() {
    let shas = ["s-c0", "s-c1", "s-c2"];
    let mut records = Vec::new();
    for repo in ["repo:delta", "repo:legacy"] {
        records.push(GraphRecord::node(
            repo.to_owned(),
            NodeKind::Repository,
            None,
            None,
            None,
            repo.to_owned(),
        ));
    }
    let mut encoder = DeltaEncoder::new();
    let mut parent: Option<&str> = None;
    for (index, sha) in shas.iter().enumerate() {
        let t = temporal(sha, parent, u32::try_from(index).unwrap_or(0));
        let owned = |repo: &str, name: &str| {
            let id = format!("{repo}:{name}");
            vec![
                GraphRecord::node(
                    id.clone(),
                    NodeKind::Symbol,
                    None,
                    None,
                    Some(name.to_owned()),
                    "v1".to_owned(),
                )
                .with_temporal(t.clone()),
                GraphRecord::edge(
                    EdgeLabel::Contains,
                    repo.to_owned(),
                    id,
                    None,
                    "contains".to_owned(),
                )
                .with_temporal(t.clone()),
            ]
        };
        let mut batch = vec![
            commit_node("repo:delta", sha, &t),
            repo_contains_commit("repo:delta", sha),
        ];
        batch.extend(owned("repo:delta", "kept"));
        records.extend(encoder.encode_commit(sha, batch));
        // The legacy replay: a full copy with no marker. Its `only_at_c0`
        // symbol exists at the first commit only.
        records.push(commit_node("repo:legacy", sha, &t));
        records.push(repo_contains_commit("repo:legacy", sha));
        records.extend(owned("repo:legacy", "every"));
        if index == 0 {
            records.extend(owned("repo:legacy", "only_at_c0"));
        }
        parent = Some(sha);
    }
    let out = materialize(records);
    let commits_of = |id: &str| -> BTreeSet<String> {
        out.iter()
            .filter(|record| record.id() == id)
            .filter_map(|record| record_commit(record).map(str::to_owned))
            .collect()
    };
    assert_eq!(
        commits_of("repo:legacy:only_at_c0"),
        BTreeSet::from(["s-c0".to_owned()]),
        "a legacy record is never fabricated at later commits"
    );
    assert_eq!(commits_of("repo:legacy:every").len(), 3);
    assert_eq!(
        commits_of("repo:delta:kept"),
        shas.iter().map(|sha| (*sha).to_owned()).collect(),
        "the delta chain still rebuilds its own records"
    );
}

/// Codex review on upstream PR 536 (P2): two repositories that share SHAs
/// with different replay windows keep their own markers, so an upstream
/// chain A→B→C still resolves after a fork rooted at C is registered.
#[test]
fn live_version_survives_a_second_repository_window_at_a_shared_sha() {
    let mut index = DeltaChainIndex::default();
    index.register("commit:up:a", "a", &marker(None, &[]));
    index.register("commit:up:b", "b", &marker(Some("a"), &[]));
    index.register("commit:up:c", "c", &marker(Some("b"), &[]));
    assert_eq!(index.live_version_at("up:sym", "c", ["a", "b"]), Some("b"));
    // The fork replayed only from C: its marker at C has no base.
    index.register("commit:fork:c", "c", &marker(None, &[]));
    assert_eq!(index.live_version_at("up:sym", "c", ["a", "b"]), Some("b"));
    assert_eq!(index.live_version_at("fork:sym", "c", ["c"]), Some("c"));
    // A fork chain that continues past C reaches back through upstream's
    // longer ancestry, and its own retirement still applies.
    index.register("commit:fork:d", "d", &marker(Some("c"), &["fork:gone"]));
    assert_eq!(index.live_version_at("up:sym", "d", ["a", "b"]), Some("b"));
    assert_eq!(index.live_version_at("fork:gone", "d", ["c"]), None);
    assert_eq!(index.live_version_at("fork:gone", "c", ["c"]), Some("c"));
}

/// Codex review on upstream PR 581 (P2): resuming one repository in a
/// shared frontier where another repository already replayed the new SHA
/// leaves that repository's records, and its marker, untouched.
#[test]
fn a_resume_leaves_another_repositorys_records_at_the_new_sha_alone() {
    let repository = |repo: &str| {
        GraphRecord::node(
            repo.to_owned(),
            NodeKind::Repository,
            None,
            None,
            None,
            repo.to_owned(),
        )
    };
    let owned_symbol = |repo: &str, name: &str, t: &TemporalMetadata| {
        let id = format!("{repo}:{name}");
        vec![
            GraphRecord::node(
                id.clone(),
                NodeKind::Symbol,
                None,
                None,
                Some(name.to_owned()),
                "v1".to_owned(),
            )
            .with_temporal(t.clone()),
            GraphRecord::edge(
                EdgeLabel::Contains,
                repo.to_owned(),
                id,
                None,
                "contains".to_owned(),
            )
            .with_temporal(t.clone()),
        ]
    };
    let (tip, next) = ("r-c0", "r-c1");
    let t0 = temporal(tip, None, 0);
    let t1 = temporal(next, Some(tip), 1);
    let mut records = vec![repository("repo:up"), repository("repo:fork")];
    // Prior frontier: upstream replayed only `tip`; the fork is ahead and
    // already replayed both commits as its own delta chain.
    let mut up_tip = vec![
        commit_node("repo:up", tip, &t0),
        repo_contains_commit("repo:up", tip),
    ];
    up_tip.extend(owned_symbol("repo:up", "s", &t0));
    records.extend(DeltaEncoder::new().encode_commit(tip, up_tip));
    let mut fork_encoder = DeltaEncoder::new();
    for (sha, t) in [(tip, &t0), (next, &t1)] {
        let mut batch = vec![
            commit_node("repo:fork", sha, t),
            repo_contains_commit("repo:fork", sha),
        ];
        batch.extend(owned_symbol("repo:fork", "f", t));
        records.extend(fork_encoder.encode_commit(sha, batch));
    }
    let fork_next_commit = records
        .iter()
        .find(|record| record.id() == format!("commit:repo:fork:{next}"))
        .cloned()
        .expect("fork commit node");
    // The resumed upstream replay of `next`, as a full copy.
    records.push(commit_node("repo:up", next, &t1));
    records.push(repo_contains_commit("repo:up", next));
    records.extend(owned_symbol("repo:up", "s", &t1));

    let out = encode_resumed(records, "repo:up", tip, &[next.to_owned()]);
    let find =
        |id: &str| -> Vec<&GraphRecord> { out.iter().filter(|record| record.id() == id).collect() };
    assert_eq!(
        find(&format!("commit:repo:fork:{next}")),
        vec![&fork_next_commit],
        "the fork's commit node and marker are untouched"
    );
    let up_next = find(&format!("commit:repo:up:{next}"));
    assert_eq!(up_next.len(), 1);
    assert_eq!(
        up_next[0]
            .history_delta()
            .and_then(|delta| delta.base_commit.as_deref()),
        Some(tip),
        "the resumed commit carries its own marker"
    );
    // Upstream's unchanged symbol is left out of the delta at `next`.
    assert!(
        find("repo:up:s")
            .iter()
            .all(|record| record_commit(record) == Some(tip))
    );
}

/// Codex review on upstream PR 581 (P2): a store that ingested a history
/// replay, then a plain scan, then a resumed replay must keep the resumed
/// commits (and the copies carried to them) after the scan, so a keep-last
/// lane picks the later replay's state.
#[test]
fn store_order_keeps_a_later_replay_after_an_intervening_scan() {
    let commits = history(REPO, &sample_trees());
    let mut encoder = DeltaEncoder::new();
    let mut stored = Vec::new();
    let scan = GraphRecord::node(
        "sym:a".to_owned(),
        NodeKind::Symbol,
        Some("src/lib.rs".to_owned()),
        None,
        Some("a".to_owned()),
        "fn a stale-scan".to_owned(),
    );
    let scan_edge = GraphRecord::edge(
        EdgeLabel::Calls,
        "sym:a".to_owned(),
        "sym:b".to_owned(),
        Some("1.0".to_owned()),
        "a calls b".to_owned(),
    );
    for (index, commit) in commits.iter().enumerate() {
        if index == 3 {
            stored.push(scan.clone());
            stored.push(scan_edge.clone());
        }
        stored.extend(encoder.encode_commit(&commit.sha, commit.records.clone()));
    }
    // The store's shape: nodes then edges, each in write order.
    let (nodes, edges): (Vec<GraphRecord>, Vec<GraphRecord>) = stored
        .into_iter()
        .partition(|record| !matches!(record, GraphRecord::Edge { .. }));
    let mut records = nodes;
    records.extend(edges);

    let out = materialize_in_store_order(records.clone());
    assert_eq!(canonical(&out), canonical(&materialize(records)));
    let position = |pred: &dyn Fn(&GraphRecord) -> bool| -> Vec<usize> {
        out.iter()
            .enumerate()
            .filter(|(_, record)| pred(record))
            .map(|(index, _)| index)
            .collect()
    };
    let later: BTreeSet<&str> = commits[3..].iter().map(|c| c.sha.as_str()).collect();
    let earlier: BTreeSet<&str> = commits[..3].iter().map(|c| c.sha.as_str()).collect();
    for (scan_record, is_edge) in [(&scan, false), (&scan_edge, true)] {
        let scan_at = position(&|record| record == scan_record)[0];
        let same = |record: &GraphRecord, shas: &BTreeSet<&str>| {
            record.id() == scan_record.id()
                && matches!(record, GraphRecord::Edge { .. }) == is_edge
                && record_commit(record).is_some_and(|sha| shas.contains(sha))
        };
        let after = position(&|record| same(record, &later));
        let before = position(&|record| same(record, &earlier));
        assert!(!after.is_empty() && !before.is_empty());
        assert!(
            after.iter().all(|&index| index > scan_at),
            "{}: later replay copies follow the scan",
            scan_record.id()
        );
        assert!(
            before.iter().all(|&index| index < scan_at),
            "{}: earlier replay copies precede the scan",
            scan_record.id()
        );
    }
}

/// The order `materialize_in_file_order` produced before the sort was keyed
/// on shared line pieces: every materialized record serialized whole, sorted by
/// the line. The oracle the line keys must reproduce exactly.
fn sorted_by_serialized_line(records: Vec<GraphRecord>) -> Vec<GraphRecord> {
    let mut keyed: Vec<(String, GraphRecord)> = records
        .into_iter()
        .map(|record| (serde_json::to_string(&record).expect("serialize"), record))
        .collect();
    keyed.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    keyed.into_iter().map(|(_, record)| record).collect()
}

fn tombstone(deleted_id: &str) -> GraphRecord {
    GraphRecord::Tombstone {
        id: format!("tombstone:{deleted_id}"),
        schema_version: 1,
        deleted_id: deleted_id.to_owned(),
        summary: "deleted".to_owned(),
        producer: None,
    }
}

/// A random delta-encoded history plus records the chains do not own: a
/// tombstone, an unstamped project node, an unstamped edge, and a symbol
/// whose text spells the line-splice placeholder.
fn mixed_random_graph(next: &mut impl FnMut(usize) -> usize) -> Vec<GraphRecord> {
    let names = ["a", "b", "c", "d"];
    let bodies = ["v1", "v2", "v3"];
    let commit_count = 1 + next(6);
    let mut trees = Vec::new();
    for _ in 0..commit_count {
        let mut symbols: Vec<(&str, &str)> = Vec::new();
        for name in names {
            if next(3) > 0 {
                symbols.push((name, bodies[next(3)]));
            }
        }
        let mut edges = Vec::new();
        for (from, _) in &symbols {
            for (to, _) in &symbols {
                if from != to && next(4) == 0 {
                    edges.push((*from, *to));
                }
            }
        }
        trees.push((symbols, edges));
    }
    let mut records = encoded(&history(REPO, &trees));
    let placeholder = serde_json::to_string(&splice_temporal()).expect("serialize");
    let t = temporal("other-sha", None, 59);
    records.push(symbol("spoof", &placeholder, &t));
    records.push(tombstone("sym:gone"));
    let mut task = GraphRecord::node(
        "project:v1:task".to_owned(),
        NodeKind::Task,
        None,
        None,
        None,
        "task".to_owned(),
    );
    if let GraphRecord::Node { schema_version, .. } = &mut task {
        *schema_version = crate::ir::PROJECT_SCHEMA_VERSION;
    }
    records.push(task);
    records.push(repo_contains_commit(REPO, "unstamped"));
    // Shuffle so origins and copies interleave in every order.
    for index in (1..records.len()).rev() {
        records.swap(index, next(index + 1));
    }
    records
}

/// Every rebuilt record, in stored order, with the index of its stored one.
fn materialize_indexed(records: Vec<GraphRecord>) -> Vec<(usize, GraphRecord)> {
    let rebuilt = Rebuilt::of(records, &HistoryView::EveryCommit);
    let mut origins = rebuilt.origins.clone();
    origins.sort_unstable();
    origins.into_iter().zip(rebuilt.in_stored_order()).collect()
}

#[test]
fn ids_compare_as_their_json_does() {
    let ids = [
        "", "a", "ab", "a b", "a!", "a\"", "a\\", "a\n", "a\u{1}", "a\u{1f}", "a\u{7f}", "aé",
        "aê", "a#", "Z", "a:1", "a:10", "\u{8}", "\t",
    ];
    let json = |id: &str| serde_json::to_string(id).expect("serialize");
    for left in ids {
        for right in ids {
            assert_eq!(
                compare_as_json(left, right),
                json(left).cmp(&json(right)),
                "{left:?} vs {right:?}"
            );
        }
    }
}

#[test]
fn line_keys_concatenate_to_the_serialized_line() {
    let commits = history(REPO, &sample_trees());
    let records = materialize_indexed(encoded(&commits));
    let mut keys = LineKeys::new();
    let mut spliced = 0;
    for (origin, mut record) in records {
        let key = keys.key(origin, &mut record);
        spliced += usize::from(matches!(key, LineKey::Spliced { .. }));
        let joined: Vec<u8> = keys.pieces(&key).concat();
        assert_eq!(
            String::from_utf8(joined).expect("utf-8"),
            serde_json::to_string(&record).expect("serialize")
        );
    }
    assert!(spliced > 0, "chain copies take the spliced key");
}

#[test]
fn a_record_spelling_the_placeholder_is_keyed_whole() {
    let placeholder = serde_json::to_string(&splice_temporal()).expect("serialize");
    // The placeholder's text inside a string value is escaped, so the
    // record still splits exactly once at its own temporal slot.
    let mut record = symbol("spoof", &placeholder, &temporal("s", None, 1));
    let mut keys = LineKeys::new();
    let key = keys.key(0, &mut record);
    assert_eq!(
        keys.pieces(&key).concat(),
        serde_json::to_string(&record)
            .expect("serialize")
            .into_bytes()
    );
    assert!(matches!(
        keys.key(0, &mut tombstone("x")),
        LineKey::Whole(_)
    ));
}

#[test]
fn concatenated_comparison_matches_string_order() {
    let words = ["", "a", "ab", "abc", "b", "ba", "{\"", "\"}", "aa"];
    let mut cuts = Vec::new();
    for x in words {
        for y in words {
            for z in words {
                cuts.push([x, y, z]);
            }
        }
    }
    for left in &cuts {
        for right in cuts.iter().step_by(7) {
            let expected = left.concat().cmp(&right.concat());
            let got = compare_concatenated(left.map(str::as_bytes), right.map(str::as_bytes));
            assert_eq!(got, expected, "{left:?} vs {right:?}");
        }
    }
}

#[test]
fn file_order_equals_sorting_by_serialized_line() {
    let mut seed: u64 = 0x001e_d6e5;
    let mut next = move |bound: usize| -> usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap_or(0) % bound
    };
    for _ in 0..200 {
        let records = mixed_random_graph(&mut next);
        let expected = sorted_by_serialized_line(materialize(records.clone()));
        assert_eq!(materialize_in_file_order(records), expected);
    }
}

#[test]
fn store_order_runs_equal_sorting_by_serialized_line() {
    let mut seed: u64 = 0x0005_701e;
    let mut next = move |bound: usize| -> usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap_or(0) % bound
    };
    for _ in 0..200 {
        let records = mixed_random_graph(&mut next);
        let materialized = materialize_indexed(records.clone());
        // Any subset of copies, in materialized order, sorts like the lines.
        let run: Vec<(usize, GraphRecord)> =
            materialized.into_iter().filter(|_| next(3) > 0).collect();
        let expected =
            sorted_by_serialized_line(run.iter().map(|(_, record)| record.clone()).collect());
        let mut placed = PlacedRecords::default();
        for (origin, record) in run {
            placed.push(origin, record);
        }
        assert_eq!(Rebuilt::placed(placed).in_file_order(), expected);
    }
}

#[test]
fn permute_in_place_follows_every_cycle() {
    let mut seed: u64 = 0x00be_e5ed;
    let mut next = move |bound: usize| -> usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap_or(0) % bound
    };
    for len in 0..40 {
        let mut source: Vec<usize> = (0..len).collect();
        for index in (1..len).rev() {
            source.swap(index, next(index + 1));
        }
        let mut items: Vec<usize> = (100..100 + len).collect();
        let expected: Vec<usize> = source.iter().map(|&from| 100 + from).collect();
        permute_in_place(&mut items, &source);
        assert_eq!(items, expected);
    }
}

/// The in-place fingerprint the encoder uses must hash exactly what
/// [`group_fingerprint`] hashes (resume reads the store with the latter), and
/// must hand every record back with its temporal and producer intact.
#[test]
fn owned_group_fingerprint_matches_group_fingerprint_and_restores_records() {
    let t1 = temporal("c1", None, 1);
    let t2 = temporal("c2", Some("c1"), 2);
    let mut records = vec![
        symbol("a", "v1", &t1),
        calls("a", "b", &t1),
        // Same ID as the record above, different content and temporal: a
        // multi-record group whose lines must be sorted before hashing.
        GraphRecord::edge(
            EdgeLabel::Calls,
            "sym:a".to_owned(),
            "sym:b".to_owned(),
            None,
            "a calls b (ambiguous)".to_owned(),
        )
        .with_temporal(t2),
        commit_node(REPO, "c1", &t1),
        repo_contains_commit(REPO, "c1"),
    ];
    let original = records.clone();
    let groups: Vec<Vec<usize>> = vec![vec![0], vec![1, 2], vec![2, 1], vec![3], vec![4]];
    for indices in &groups {
        let want = group_fingerprint(indices.iter().map(|&index| &original[index]));
        let got = owned_group_fingerprint(&mut records, indices);
        assert_eq!(got, want, "group {indices:?}");
        assert_eq!(records, original, "records restored after {indices:?}");
    }
    // Temporal provenance never enters the fingerprint.
    let mut restamped = vec![symbol("a", "v1", &temporal("c9", None, 9))];
    assert_eq!(
        owned_group_fingerprint(&mut restamped, &[0]),
        owned_group_fingerprint(&mut records, &[0])
    );
}

/// Random linear histories over a few symbols and calls.
fn random_trees(next: &mut impl FnMut(usize) -> usize) -> Vec<Tree<'static>> {
    const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
    const BODIES: [&str; 3] = ["v1", "v2", "v3"];
    let commit_count = 1 + next(8);
    let mut trees = Vec::new();
    for _ in 0..commit_count {
        let symbols: Vec<(&str, &str)> = NAMES
            .iter()
            .filter(|_| next(3) > 0)
            .copied()
            .collect::<Vec<_>>()
            .into_iter()
            .map(|name| (name, BODIES[next(3)]))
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
    trees
}

fn lcg(seed: u64) -> impl FnMut(usize) -> usize {
    let mut seed = seed;
    move |bound: usize| -> usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap_or(0) % bound
    }
}

/// The head view by its definition, from the full-copy commits: the tip
/// commit's records, plus every record of an earlier commit whose ID the
/// next commit no longer has (the last version before a retirement), when it
/// is a node or a containment edge.
fn head_view_oracle(commits: &[Commit]) -> Vec<GraphRecord> {
    let mut out = Vec::new();
    for (index, commit) in commits.iter().enumerate() {
        let Some(next) = commits.get(index + 1) else {
            out.extend(commit.records.iter().cloned());
            continue;
        };
        let next_ids: HashSet<&str> = next.records.iter().map(GraphRecord::id).collect();
        out.extend(
            commit
                .records
                .iter()
                .filter(|record| !next_ids.contains(record.id()))
                .filter(|record| match record {
                    GraphRecord::Edge { label, .. } => {
                        matches!(label, EdgeLabel::Contains | EdgeLabel::Defines)
                    }
                    _ => true,
                })
                .cloned(),
        );
    }
    out
}

#[test]
fn head_view_is_the_tip_state_plus_the_last_version_of_each_retired_id() {
    let mut next = lcg(0x4ead);
    for _ in 0..300 {
        let commits = history(REPO, &random_trees(&mut next));
        let view = materialize_head_view_in_file_order(encoded(&commits));
        // The non-temporal `CONTAINS` edges are kept as stored, once each:
        // the oracle's full copies carry one per commit, so compare the
        // stamped records and the edge set separately.
        let stamped = |records: &[GraphRecord]| -> Vec<String> {
            canonical(
                &records
                    .iter()
                    .filter(|record| record_temporal(record).is_some())
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(stamped(&view), stamped(&head_view_oracle(&commits)));
        let mut unstamped: Vec<String> = canonical(
            &view
                .iter()
                .filter(|record| record_temporal(record).is_none())
                .cloned()
                .collect::<Vec<_>>(),
        );
        unstamped.dedup();
        let mut expected: Vec<String> = canonical(
            &full_copy(&commits)
                .into_iter()
                .filter(|record| record_temporal(record).is_none())
                .collect::<Vec<_>>(),
        );
        expected.dedup();
        assert_eq!(unstamped, expected);
    }
}

#[test]
fn head_view_drops_superseded_versions_and_keeps_deleted_ones() {
    let commits = history(REPO, &sample_trees());
    let view = materialize_head_view_in_file_order(encoded(&commits));
    let symbols: Vec<(String, String)> = view
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                kind: NodeKind::Symbol,
                name,
                temporal: Some(t),
                ..
            } => Some((name.clone().unwrap_or_default(), t.git_commit.clone())),
            _ => None,
        })
        .collect();
    // `a` and `c` are live at the tip; `b` is live at the tip again (it came
    // back), and its version deleted at c3 is kept at c2, where it was last
    // live; nothing else from c0..c2 survives.
    let mut sorted = symbols;
    sorted.sort();
    let sha = |n: usize| format!("{REPO}-c{n}");
    assert_eq!(
        sorted,
        vec![
            ("a".to_owned(), sha(4)),
            ("b".to_owned(), sha(2)),
            ("b".to_owned(), sha(4)),
            ("c".to_owned(), sha(4)),
        ]
    );
}

/// The `Repository` node of [`REPO`], stamped with the checkout HEAD `sha`.
fn stamped_repository(sha: &str) -> GraphRecord {
    GraphRecord::node(
        REPO.to_owned(),
        NodeKind::Repository,
        None,
        None,
        None,
        REPO.to_owned(),
    )
    .with_source_snapshot(SourceSnapshotPayload {
        head: SnapshotHead::Commit {
            sha: sha.to_owned(),
        },
        dirty: false,
        repository_id: REPO.to_owned(),
        scanned_at: "2026-01-01T00:00:00Z".to_owned(),
    })
}

/// A history whose commits branch at random: each one follows any earlier
/// commit. Returns the commits, the parent of each, and the encoded graph.
fn random_branches(
    next: &mut impl FnMut(usize) -> usize,
) -> (Vec<Commit>, Vec<Option<usize>>, Vec<GraphRecord>) {
    let mut commits: Vec<Commit> = Vec::new();
    let mut parents = Vec::new();
    let mut graph = Vec::new();
    for (index, tree) in random_trees(next).into_iter().enumerate() {
        let parent = (index > 0).then(|| next(index));
        // The tree at this place of a straight history, with its own SHA.
        let mut commit = history(REPO, &[tree]).remove(0);
        commit.sha = format!("{REPO}-c{index}");
        let t = temporal(
            &commit.sha,
            parent.map(|parent| commits[parent].sha.as_str()),
            u32::try_from(index).unwrap_or(0),
        );
        let changes = commit.records.split_off(2);
        commit.records = vec![
            commit_node(REPO, &commit.sha, &t),
            repo_contains_commit(REPO, &commit.sha),
        ];
        commit
            .records
            .extend(changes.into_iter().map(|r| r.with_temporal(t.clone())));
        let mut encoder = parent.map_or_else(DeltaEncoder::new, |parent| {
            let base = commits[parent].sha.clone();
            let state = chain_state_at(&graph, REPO, &base).expect("the state of the parent");
            DeltaEncoder::resume(base, state)
        });
        graph.extend(encoder.encode_commit(&commit.sha, commit.records.clone()));
        commits.push(commit);
        parents.push(parent);
    }
    (commits, parents, graph)
}

/// Issue #779: the head view of a graph with branches is the state at the
/// stamped HEAD, wherever that is, plus the last version on each line of what
/// HEAD does not have.
#[test]
fn head_view_is_the_state_at_the_stamped_head_of_a_branched_history() {
    let mut next = lcg(0x0779);
    let mut behind = 0;
    for round in 0..300 {
        let (commits, parents, mut graph) = random_branches(&mut next);
        let head = next(commits.len());
        behind += usize::from(parents.contains(&Some(head)));
        // An earlier ingest left another HEAD; the last write counts.
        graph.insert(0, stamped_repository(&commits[next(commits.len())].sha));
        graph.push(stamped_repository(&commits[head].sha));

        let ids = |commit: usize| -> HashSet<&str> {
            commits[commit]
                .records
                .iter()
                .map(GraphRecord::id)
                .collect()
        };
        let at_head = ids(head);
        let mut expected = commits[head].records.clone();
        for (index, commit) in commits.iter().enumerate() {
            let kids: Vec<HashSet<&str>> = (0..commits.len())
                .filter(|&kid| parents[kid] == Some(index))
                .map(ids)
                .collect();
            expected.extend(
                commit
                    .records
                    .iter()
                    .filter(|record| kept_when_retired(record))
                    .filter(|record| !at_head.contains(record.id()))
                    .filter(|record| {
                        kids.is_empty() || kids.iter().any(|kid| !kid.contains(record.id()))
                    })
                    .cloned(),
            );
        }
        let view = materialize_head_view_in_file_order(graph.clone());
        assert_eq!(stamped(&view), stamped(&expected), "round {round}");
        assert_eq!(planned(&graph), Some(view), "round {round}");
    }
    assert!(behind > 50, "HEAD is often behind another commit: {behind}");
}

/// [`HistoryReadPlanner`] over `records` under `view`, as the streaming
/// loader runs it.
fn planned_view(records: &[GraphRecord], view: &HistoryView) -> Option<Vec<GraphRecord>> {
    let mut planner = HistoryReadPlanner::default();
    for record in records {
        planner.push(record);
    }
    let plan = planner.plan(view)?;
    let mut placed = PlacedRecords::default();
    for (index, record) in records.iter().enumerate() {
        if plan.keeps(index) {
            plan.place(index, record.clone(), &mut placed);
        }
    }
    assert_eq!(
        placed.records.len(),
        plan.emitted(),
        "emitted() counts what is placed"
    );
    Some(HistoryReadPlan::into_file_order(placed))
}

/// [`planned_view`] under the head view.
fn planned(records: &[GraphRecord]) -> Option<Vec<GraphRecord>> {
    planned_view(records, &HistoryView::Head)
}

#[test]
fn the_streaming_plan_equals_the_in_memory_head_view() {
    let mut next = lcg(0x57ea);
    let mut planned_count = 0;
    for round in 0..300 {
        let records = if round % 3 == 0 {
            mixed_random_graph(&mut next)
        } else {
            encoded(&history(REPO, &random_trees(&mut next)))
        };
        let expected = materialize_head_view_in_file_order(records.clone());
        if let Some(streamed) = planned(&records) {
            planned_count += 1;
            assert_eq!(
                streamed
                    .iter()
                    .map(|record| serde_json::to_string(record).expect("serialize"))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|record| serde_json::to_string(record).expect("serialize"))
                    .collect::<Vec<_>>(),
                "round {round}"
            );
        }
    }
    assert!(planned_count > 200, "most graphs take the streaming plan");
}

#[test]
fn the_streaming_plan_defers_to_the_whole_read_when_repositories_share_shas() {
    // Two repositories with chain nodes at the same SHAs need ownership
    // routing over every edge, which the plan's stubs do not keep.
    let (delta, _) = shared_sha_graphs();
    assert!(planned(&delta).is_none());
    // The in-memory head view still routes them by owner.
    let view = materialize_head_view_in_file_order(delta);
    assert!(view.iter().any(|record| record.id() == "repo:fork:y"));
}

/// A windowed rebuild by its definition, from the full-copy commits: the
/// stamped records of the selected commits, of the kept kinds; with
/// `topology`, every commit's own `Commit` node too.
fn window_oracle(
    commits: &[Commit],
    selected: &dyn Fn(usize) -> bool,
    classes: Option<RecordClasses>,
    topology: bool,
) -> Vec<GraphRecord> {
    let mut out = Vec::new();
    for (index, commit) in commits.iter().enumerate() {
        for record in &commit.records {
            if record_temporal(record).is_none() {
                continue;
            }
            let kind = RecordKind::of(record);
            let kept_kind = classes.is_none_or(|classes| classes.keeps(kind));
            let in_window = selected(index) && kept_kind;
            // A targeted read keeps each File version once, where it was
            // written: the first commit of a run that carries it unchanged.
            let written_here = index == 0
                || !commits[index - 1]
                    .records
                    .iter()
                    .any(|previous| unstamped(previous) == unstamped(record));
            let file_version =
                kind == RecordKind::Node(NodeKind::File) && kept_kind && written_here;
            if in_window || (topology && (kind.is_topology() || file_version)) {
                out.push(record.clone());
            }
        }
    }
    out
}

/// `record` serialized without its temporal stamp.
fn unstamped(record: &GraphRecord) -> serde_json::Value {
    let mut value = serde_json::to_value(record).expect("serialize");
    if let Some(object) = value.as_object_mut() {
        object.remove("temporal");
    }
    value
}

/// Adds to each commit a `File` node per path `next` picks, with one of two
/// summaries, so a path comes, changes, goes and comes back.
fn with_files(commits: &mut [Commit], next: &mut impl FnMut(usize) -> usize) {
    for commit in commits.iter_mut() {
        let Some(t) = record_temporal(&commit.records[0]).cloned() else {
            continue;
        };
        for path in ["src/a.rs", "src/b.rs"] {
            if next(3) > 0 {
                commit.records.push(
                    GraphRecord::node(
                        format!("file:{path}"),
                        NodeKind::File,
                        Some(path.to_owned()),
                        None,
                        Some(path.to_owned()),
                        format!("file {path} v{}", next(2)),
                    )
                    .with_temporal(t.clone()),
                );
            }
        }
    }
}

/// The stamped records of `records`, canonical.
fn stamped(records: &[GraphRecord]) -> Vec<String> {
    canonical(
        &records
            .iter()
            .filter(|record| record_temporal(record).is_some())
            .cloned()
            .collect::<Vec<_>>(),
    )
}

const COMMITS_ONLY: RecordClasses = RecordClasses {
    nodes: &[NodeKind::Commit],
    edges: &[],
};

#[test]
fn a_window_is_the_full_rebuild_at_the_selected_commits() {
    let mut next = lcg(0x3d0e);
    for round in 0..400 {
        let mut commits = history(REPO, &random_trees(&mut next));
        with_files(&mut commits, &mut next);
        let count = commits.len();
        let classes = (round % 3 == 1).then_some(COMMITS_ONLY);
        let pick = next(count);
        let other = next(count);
        let (filter, selected, topology): (CommitFilter, Box<dyn Fn(usize) -> bool>, bool) =
            match round % 8 {
                0 | 1 => (CommitFilter::All, Box::new(|_| true), false),
                2 | 3 => {
                    let keep = 1 + pick;
                    (
                        CommitFilter::Latest(keep),
                        Box::new(move |index| index + keep >= count),
                        false,
                    )
                }
                4 | 5 => {
                    let since = unix_seconds(&format!("2026-01-01T00:00:{pick:02}Z"))
                        .expect("instant parses");
                    (
                        CommitFilter::Since(since),
                        Box::new(move |index| index >= pick),
                        false,
                    )
                }
                6 => (
                    CommitFilter::Pinned(vec![commits[pick].sha.clone()]),
                    Box::new(move |index| index == pick),
                    true,
                ),
                _ => {
                    let (base, head) = (pick.min(other), pick.max(other));
                    (
                        CommitFilter::Range {
                            base: commits[base].sha.clone(),
                            head: commits[head].sha.clone(),
                        },
                        Box::new(move |index| (base..=head).contains(&index)),
                        true,
                    )
                }
            };
        let view = HistoryView::Window(HistoryWindow {
            commits: filter,
            classes,
        });
        let records = encoded(&commits);
        let built = materialize_view_in_file_order(records.clone(), &view);
        assert_eq!(
            stamped(&built),
            stamped(&window_oracle(&commits, &*selected, classes, topology)),
            "round {round}: {view:?}"
        );
        assert_eq!(
            planned_emission(&records, &view),
            built.len(),
            "round {round}"
        );
        let streamed = planned_view(&records, &view).expect("one chain plans");
        assert_eq!(canonical(&streamed), canonical(&built), "round {round}");
    }
}

#[test]
fn a_window_of_every_commit_is_the_full_rebuild() {
    let commits = history(REPO, &sample_trees());
    let records = encoded(&commits);
    let view = HistoryView::Window(HistoryWindow {
        commits: CommitFilter::All,
        classes: None,
    });
    assert_eq!(
        canonical(&materialize_view_in_file_order(records.clone(), &view)),
        canonical(&materialize_in_file_order(records))
    );
}

#[test]
fn a_prefix_matching_two_commits_keeps_both() {
    let commits = history(REPO, &sample_trees());
    let view = HistoryView::Window(HistoryWindow {
        // Every synthetic SHA starts with the repository name.
        commits: CommitFilter::Pinned(vec![REPO.to_owned()]),
        classes: None,
    });
    let built = materialize_view_in_file_order(encoded(&commits), &view);
    assert_eq!(
        stamped(&built),
        stamped(&window_oracle(&commits, &|_| true, None, true))
    );
}

/// Codex review on upstream PR 625 (P2): two repositories of one store share
/// commit SHAs, so each end of a range matches once per repository. Each
/// repository's range is still kept whole, middle commits included, so a
/// lane scoped to either repository attributes a change to the commit that
/// made it.
#[test]
fn a_range_over_repositories_sharing_shas_keeps_each_whole_range() {
    let (delta, full) = shared_sha_graphs();
    let view = HistoryView::Window(HistoryWindow {
        commits: CommitFilter::Range {
            base: "shared-c0".to_owned(),
            head: "shared-c2".to_owned(),
        },
        classes: None,
    });
    let built = materialize_view_in_file_order(delta, &view);
    assert!(
        built.iter().any(|record| record_temporal(record)
            .is_some_and(|t| t.git_commit == "shared-c1")
            && record.id() == "repo:fork:y"),
        "the fork's middle commit is in the window"
    );
    assert_eq!(stamped(&built), stamped(&full));
}

/// Codex review on upstream PR 625 (P2): a record another producer stamped
/// with a chain commit (a semantic-drift measurement) is stored once and
/// never copied. A targeted read keeps it even at a commit it does not
/// select, as the full rebuild does, so `deltas` still tells a measured
/// store from an unmeasured one; a `--max-commits` window still drops it.
#[test]
fn a_targeted_read_keeps_other_producers_records_outside_its_commits() {
    let commits = history(REPO, &sample_trees());
    let mut records = encoded(&commits);
    let first = commits[0].sha.clone();
    let last = commits[commits.len() - 1].sha.clone();
    let drift = GraphRecord::node(
        "semantic_drift:v1:a".to_owned(),
        NodeKind::SemanticDrift,
        None,
        None,
        Some("a".to_owned()),
        "drift of a".to_owned(),
    )
    .with_temporal(temporal(&first, None, 0));
    records.push(drift.clone());
    let has_drift = |view: HistoryView| {
        materialize_view_in_file_order(records.clone(), &view)
            .iter()
            .any(|record| record == &drift)
    };
    let window = |commits| {
        HistoryView::Window(HistoryWindow {
            commits,
            classes: None,
        })
    };
    assert!(has_drift(window(CommitFilter::Pinned(vec![last.clone()]))));
    assert!(has_drift(window(CommitFilter::Range {
        base: last.clone(),
        head: last,
    })));
    assert!(!has_drift(window(CommitFilter::Latest(1))));
}

/// [`window_gap`], checked to agree with the streaming planner's.
fn gap_of(
    records: &[GraphRecord],
    window: &CommitFilter,
    selector: Option<&CommitSelector>,
    repository: Option<&str>,
) -> Option<WindowGap> {
    let mut planner = HistoryReadPlanner::default();
    for record in records {
        planner.push(record);
    }
    let gap = window_gap(records, window, selector, false, repository);
    assert_eq!(planner.window_gap(window, selector, false, repository), gap);
    gap
}

/// Issue #627: over random histories, a gap is exactly the named commits a
/// window leaves out, or every commit.
#[test]
fn a_window_gap_is_the_named_commits_the_window_leaves_out() {
    let mut next = lcg(0x0627);
    for round in 0..200 {
        let commits = history(REPO, &random_trees(&mut next));
        let count = commits.len();
        let records = encoded(&commits);
        let sha = |index: usize| commits[index].sha.clone();
        let instant = |second: usize| {
            unix_seconds(&format!("2026-01-01T00:00:{second:02}Z")).expect("instant parses")
        };
        // Commit `i` is committed at second `i`; the window starts at `first`.
        let (window, first) = if round % 2 == 0 {
            let keep = 1 + next(count);
            (CommitFilter::Latest(keep), count - keep)
        } else {
            let first = next(count + 1);
            (CommitFilter::Since(instant(first)), first)
        };
        let (one, other) = (next(count), next(count));
        let (base, head) = (one.min(other), one.max(other));
        let cases = [
            (None, vec![]),
            (Some(CommitSelector::Commit(sha(one))), vec![one]),
            (Some(CommitSelector::Commit("absent".to_owned())), vec![]),
            (Some(CommitSelector::AsOf(instant(one))), vec![one]),
            (Some(CommitSelector::AsOf(instant(0) - 1)), vec![]),
            (
                Some(CommitSelector::Range {
                    base: sha(base),
                    head: sha(head),
                }),
                vec![base, head],
            ),
        ];
        for (selector, named) in cases {
            let mut outside: Vec<String> = named
                .into_iter()
                .filter(|&index| index < first)
                .map(sha)
                .collect();
            outside.sort_unstable();
            outside.dedup();
            let expected = if first >= count {
                Some(WindowGap::Empty {
                    newest: sha(count - 1),
                })
            } else {
                (!outside.is_empty()).then_some(WindowGap::CommitsOutside(outside))
            };
            assert_eq!(
                gap_of(&records, &window, selector.as_ref(), None),
                expected,
                "round {round}: {window:?} {selector:?}"
            );
        }
    }
}

/// With a skewed clock a window can hold both ends of a range and miss a
/// commit between them.
#[test]
fn a_window_that_misses_the_middle_of_a_range_is_a_gap() {
    let mut commits = history(REPO, &sample_trees());
    let middle = commits[1].sha.clone();
    for record in &mut commits[1].records {
        if let GraphRecord::Node {
            temporal: Some(t), ..
        }
        | GraphRecord::Edge {
            temporal: Some(t), ..
        } = record
        {
            "2025-01-01T00:00:00Z".clone_into(&mut t.valid_time);
        }
    }
    let range = CommitSelector::Range {
        base: commits[0].sha.clone(),
        head: commits[2].sha.clone(),
    };
    let since = CommitFilter::Since(unix_seconds("2026-01-01T00:00:00Z").expect("parses"));
    assert_eq!(
        gap_of(&encoded(&commits), &since, Some(&range), None),
        Some(WindowGap::CommitsOutside(vec![middle]))
    );
}

/// A window can hold commits of one repository and none of another; the
/// check looks only at the repository a query is scoped to. A graph with no
/// delta chain is never cut, so it has no gap.
#[test]
fn a_window_gap_is_limited_to_the_scoped_repository() {
    let old = history(REPO, &sample_trees());
    let mut new = history("fork", &sample_trees());
    for commit in &mut new {
        for record in &mut commit.records {
            if let GraphRecord::Node {
                temporal: Some(t), ..
            }
            | GraphRecord::Edge {
                temporal: Some(t), ..
            } = record
            {
                t.valid_time = t.valid_time.replace("2026-", "2027-");
            }
        }
    }
    let mut records = encoded(&old);
    records.extend(encoded(&new));
    let since = CommitFilter::Since(unix_seconds("2027-01-01T00:00:00Z").expect("parses"));
    assert_eq!(gap_of(&records, &since, None, None), None);
    assert_eq!(gap_of(&records, &since, None, Some("fork")), None);
    assert_eq!(
        gap_of(&records, &since, None, Some(REPO)),
        Some(WindowGap::Empty {
            newest: old[old.len() - 1].sha.clone()
        })
    );
    // Codex review on PR 690: an `--as-of` query about the fork must not be
    // refused for the other repository's old commit. A targeted read answers
    // either one in full; any other lane needs `--repo` to tell them apart.
    let as_of = CommitSelector::AsOf(unix_seconds("2027-06-01T00:00:00Z").expect("parses"));
    assert_eq!(window_gap(&records, &since, Some(&as_of), true, None), None);
    assert_eq!(gap_of(&records, &since, Some(&as_of), Some("fork")), None);
    assert_eq!(
        gap_of(&records, &since, Some(&as_of), None),
        Some(WindowGap::CommitsOutside(vec![
            old[old.len() - 1].sha.clone()
        ]))
    );
    // A range is still refused when no repository has all of it in the window.
    let range = CommitSelector::Range {
        base: old[0].sha.clone(),
        head: old[1].sha.clone(),
    };
    assert!(window_gap(&records, &since, Some(&range), true, None).is_some());
    assert_eq!(gap_of(&full_copy(&old), &since, None, None), None);
}

/// The tip state that the stub planner computes for a resume (issue #651),
/// or the reason it gives way to the in-memory read.
fn stub_state(records: &[GraphRecord], repository_id: &str, tip: &str) -> Option<DeltaState> {
    let mut planner = HistoryReadPlanner::default();
    for record in records {
        planner.push(record);
    }
    match planner.resume_state(repository_id, tip) {
        ResumeStatePlan::NoChain => None,
        ResumeStatePlan::NeedsOwners => panic!("single-repository graphs need no owners"),
        ResumeStatePlan::State(mut state) => {
            for (index, record) in records.iter().enumerate() {
                if state.wants(index) {
                    state.push(index, record);
                }
            }
            Some(state.finish())
        }
    }
}

#[test]
fn the_stub_resume_state_is_the_chain_state_at_every_commit() {
    let commits = history(REPO, &sample_trees());
    let records = encoded(&commits);
    for commit in &commits {
        assert_eq!(
            stub_state(&records, REPO, &commit.sha),
            chain_state_at(&records, REPO, &commit.sha),
            "commit {}",
            commit.sha
        );
    }
    // A full-copy frontier has no chain: the resume starts a new one.
    assert_eq!(
        stub_state(&full_copy(&commits), REPO, &commits[1].sha),
        None
    );
    // A tip that no chain node names has no state either.
    assert_eq!(stub_state(&records, REPO, "no-such-sha"), None);
}

#[test]
fn the_stub_resume_state_matches_on_random_histories() {
    let mut seed: u64 = 0x0651;
    let mut next = move |bound: usize| -> usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap_or(0) % bound
    };
    let names = ["a", "b", "c", "d", "e"];
    let bodies = ["v1", "v2", "v3"];
    for _ in 0..100 {
        let commit_count = 1 + next(7);
        let mut trees = Vec::new();
        for _ in 0..commit_count {
            let kept: Vec<&str> = names.iter().copied().filter(|_| next(3) > 0).collect();
            let symbols: Vec<(&str, &str)> = kept
                .into_iter()
                .map(|name| (name, bodies[next(3)]))
                .collect();
            let mut edges = Vec::new();
            for (from, _) in &symbols {
                for (to, _) in &symbols {
                    if from != to && next(4) == 0 {
                        edges.push((*from, *to));
                    }
                }
            }
            trees.push((symbols, edges));
        }
        let commits = history(REPO, &trees);
        let records = encoded(&commits);
        let tip = &commits[next(commit_count)].sha;
        assert_eq!(
            stub_state(&records, REPO, tip),
            chain_state_at(&records, REPO, tip)
        );
    }
}

#[test]
fn repositories_sharing_commit_shas_resume_in_memory() {
    // Routing at a shared SHA walks every edge, which a stub does not keep.
    let (records, _) = shared_sha_graphs();
    let mut planner = HistoryReadPlanner::default();
    for record in &records {
        planner.push(record);
    }
    assert!(matches!(
        planner.resume_state("repo:upstream", "shared-c2"),
        ResumeStatePlan::NeedsOwners
    ));
}

/// The stub read from `line` and the stub of the record it decodes to.
fn both_stubs(line: &str) -> (Option<ChainStub>, ChainStub) {
    let mut shas = SharedShas::default();
    let record = GraphRecord::from_json_str(line).expect("a record line");
    (
        stub::stub_from_line(line, &mut shas),
        ChainStub::of(&record, &mut shas),
    )
}

/// One stamped record of every node kind and edge label, plus tombstones,
/// domains spelled each way, and text that needs JSON escapes.
fn one_record_of_each_kind() -> Vec<GraphRecord> {
    let t = temporal("sha-\"1\"\\é\n", Some("parent\t0"), 1);
    let mut records = vec![tombstone("sym:gone"), tombstone("codegraph:v9:\"x\"")];
    for kind in NodeKind::ALL {
        for domain in [None, Some("codegraph"), Some("code_graph")] {
            let mut node = GraphRecord::node(
                format!("codegraph:v1:{kind:?}\"\u{1f600}\\"),
                kind,
                Some("src/lib.rs".to_owned()),
                None,
                Some("name".to_owned()),
                "say \"hi\"\n\"history_delta\":{}".to_owned(),
            )
            .with_temporal(t.clone());
            if let GraphRecord::Node { domain: slot, .. } = &mut node {
                *slot = domain.map(str::to_owned).map(Into::into);
            }
            records.push(node.clone().with_history_delta(marker(None, &[])));
            records.push(node.with_history_delta(marker(Some("b\"ase"), &["x", "y\\z"])));
        }
    }
    for label in EdgeLabel::ALL {
        let edge = GraphRecord::edge(
            label,
            "codegraph:v1:from\"".to_owned(),
            "codegraph:v1:to\\".to_owned(),
            Some("1.0".to_owned()),
            "edge".to_owned(),
        );
        records.push(edge.clone());
        records.push(edge.with_temporal(t.clone()));
    }
    records
}

#[test]
fn a_stub_read_from_a_line_equals_the_stub_of_its_record() {
    let mut records = one_record_of_each_kind();
    records.push(stamped_repository("c0"));
    let mut next = lcg(0x0652);
    for _ in 0..50 {
        records.extend(mixed_random_graph(&mut next));
    }
    for record in &records {
        let line = serde_json::to_string(record).expect("serialize");
        let (light, full) = both_stubs(&line);
        assert_eq!(light, Some(full), "{line}");
    }
}

#[test]
fn a_planner_fed_lines_plans_what_a_planner_fed_records_plans() {
    let mut next = lcg(0x0653);
    for round in 0..100 {
        let records = mixed_random_graph(&mut next);
        let mut by_line = HistoryReadPlanner::default();
        for (index, record) in records.iter().enumerate() {
            let mut line = serde_json::to_string(record).expect("serialize");
            if index % 5 == 0 {
                // A foreign writer may put the tag last: that line takes the
                // full decoding.
                let rest = line.strip_prefix('{').expect("an object");
                let (tag, rest) = rest.split_once(',').expect("fields");
                line = format!("{{{},{tag}}}", rest.strip_suffix('}').expect("an object"));
            }
            by_line.push_line(&line, index + 1).expect("a record line");
        }
        let mut by_record = HistoryReadPlanner::default();
        for record in &records {
            by_record.push(record);
        }
        assert_eq!(by_line.stubs, by_record.stubs, "round {round}");
    }
}

#[test]
fn a_line_the_stub_cannot_vouch_for_gives_the_full_decodings_error() {
    let t = temporal("c0", None, 0);
    let node = serde_json::to_string(&symbol("a", "v1", &t)).expect("serialize");
    let edge = serde_json::to_string(&calls("a", "b", &t)).expect("serialize");
    let grave = serde_json::to_string(&tombstone("sym:a")).expect("serialize");
    let version = format!("\"schema_version\":{}", crate::ir::SCHEMA_VERSION);
    let bad = [
        "{".to_owned(),
        "[]".to_owned(),
        "{}".to_owned(),
        format!("{node}x"),
        node[..node.len() - 1].to_owned(),
        node.replace(&version, "\"schema_version\":4000000"),
        edge.replace(&version, "\"schema_version\":4000000"),
        grave.replace("\"schema_version\":1", "\"schema_version\":4000000"),
        node.replace(&version, "\"schema_version\":\"1\""),
        node.replace("\"kind\":\"Symbol\"", "\"kind\":\"Sigil\""),
        node.replace("\"id\":", "\"ident\":"),
        node.replace("\"git_commit\":\"c0\"", "\"git_commit\":7"),
        node.replace("\"valid_time\":", "\"valid_tide\":"),
        edge.replace("\"label\":\"CALLS\"", "\"label\":\"HUMS\""),
        edge.replace("\"target\":", "\"tarmac\":"),
        node.replace("{\"record_type\":\"node\"", "{\"record_type\":\"blob\""),
        format!(
            "{},\"record_type\":\"node\"}}",
            node.strip_suffix('}').expect("an object")
        ),
        format!(
            "{},\"id\":\"b\"}}",
            node.strip_suffix('}').expect("an object")
        ),
    ];
    for line in &bad {
        assert!(line != &node && line != &edge && line != &grave, "{line}");
        let expected = crate::adapters::record_from_jsonl_line(line, 7).expect_err(line);
        let actual = HistoryReadPlanner::default()
            .push_line(line, 7)
            .expect_err(line);
        assert_eq!(actual.to_string(), expected.to_string(), "{line}");
    }
}

/// [`StoreHistory::rebuild`] of some records is the matching subsequence of
/// the full rebuild, under every view, with a plain scan and an unrelated
/// record written between two replays (issue #638).
#[test]
fn a_partial_store_rebuild_is_a_subsequence_of_the_full_one() {
    let mut next = lcg(0x0638);
    for round in 0..200 {
        let commits = history(REPO, &random_trees(&mut next));
        let mut encoder = DeltaEncoder::new();
        let split = next(commits.len() + 1);
        let mut stored = Vec::new();
        for (index, commit) in commits.iter().enumerate() {
            if index == split {
                for id in ["sym:a", "project:v1:task"] {
                    stored.push(GraphRecord::node(
                        id.to_owned(),
                        NodeKind::Symbol,
                        None,
                        None,
                        Some("a".to_owned()),
                        "unstamped".to_owned(),
                    ));
                }
            }
            stored.extend(encoder.encode_commit(&commit.sha, commit.records.clone()));
        }
        let (mut records, edges): (Vec<GraphRecord>, Vec<GraphRecord>) = stored
            .into_iter()
            .partition(|record| !matches!(record, GraphRecord::Edge { .. }));
        records.extend(edges);

        let plan = StoreHistory::of(&records).expect("a delta-encoded history");
        let views = [
            HistoryView::EveryCommit,
            HistoryView::Head,
            HistoryView::Window(HistoryWindow {
                commits: CommitFilter::Pinned(vec![commits[next(commits.len())].sha.clone()]),
                classes: None,
            }),
        ];
        for view in &views {
            let full = materialize_in_store_order_with(records.clone(), view);
            assert_eq!(plan.rebuild(&records, view, |_| true), full);
            let is_v1 = |record: &GraphRecord| matches!(record, GraphRecord::Node { summary, .. } if summary.contains("v1"));
            let is_a = |record: &GraphRecord| record.id() == "sym:a";
            let is_edge = |record: &GraphRecord| matches!(record, GraphRecord::Edge { .. });
            let filters: [&dyn Fn(&GraphRecord) -> bool; 3] = [&is_v1, &is_a, &is_edge];
            for (filter, wanted) in filters.iter().enumerate() {
                let want: Vec<GraphRecord> = full
                    .iter()
                    .filter(|record| wanted(record))
                    .cloned()
                    .collect();
                assert_eq!(
                    plan.rebuild(&records, view, wanted),
                    want,
                    "round {round}, filter {filter}, {view:?}"
                );
            }
        }
    }
}
