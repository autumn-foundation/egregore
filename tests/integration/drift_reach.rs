//! Tests for `eg query drift-reach`: rank drifted symbols by how many callers
//! their drift can reach.
//!
//! The base fixture is checkable by hand:
//!
//! - `hot` has drift 0.4 and 0.2; callers `a` (resolved) and `b` (ambiguous)
//!   at hop 1, `c` → `a` (resolved) at hop 2 → reach 3, weight 1.2;
//! - `cold` has drift 0.9; caller `d` via `REFERENCES` (unlabeled) → reach 1,
//!   weight 0.9;
//! - `lonely` has drift 0.95 and no callers → reach 0, weight 0;
//! - `gone` drift 0.5 targets a symbol absent from the graph;
//! - `neg` drift −0.1 targets `cold` and is an invalid score.
//!
//! Ranking: hot (1.2) > cold (0.9) > lonely (0). Six drift records partition
//! into hot 2 + cold 1 + lonely 1 + gone 1 + invalid 1.

#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use aletheia_egregore::{
    CallResolution, EdgeLabel, EmbeddingModel, GraphRecord, MetricKind, NodeKind, SelectionBasis,
    SnapshotHead, SourceSnapshotPayload, SourceSpan, TemporalMetadata,
    ir::{Graph, SEMANTIC_SCHEMA_VERSION, SemanticDriftMetadata, stable_id},
    query::{
        DRIFT_REACH_DISCLAIMER, DriftReachError, DriftReachOptions, RepositoryIndex, drift_reach,
    },
};
use assert_cmd::Command;

const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-01-02T00:00:00Z";
const EPS: f64 = 1e-12;

const fn span(start_line: usize, end_line: usize) -> SourceSpan {
    SourceSpan {
        start_byte: 0,
        end_byte: 100,
        start_line,
        end_line,
        start_column: None,
        end_column: None,
    }
}

fn sym_id(path: &str, name: &str) -> String {
    stable_id(&["node", "Symbol", path, name])
}

fn file_id(path: &str) -> String {
    stable_id(&["node", "File", path])
}

fn repository(graph: &mut Graph, tag: &str) -> String {
    let id = stable_id(&["node", "Repository", tag]);
    graph.push(GraphRecord::node(
        id.clone(),
        NodeKind::Repository,
        None,
        None,
        Some(tag.to_owned()),
        format!("Repository {tag}"),
    ));
    id
}

fn file(graph: &mut Graph, repo_id: &str, path: &str) {
    graph.push(GraphRecord::syntax_node(
        file_id(path),
        NodeKind::File,
        path.to_owned(),
        span(1, 200),
        path.rsplit('/').next().unwrap().to_owned(),
        "rust",
        format!("Source file {path}"),
    ));
    graph.push(GraphRecord::edge(
        EdgeLabel::Contains,
        repo_id.to_owned(),
        file_id(path),
        None,
        format!("repo contains {path}"),
    ));
}

fn symbol(graph: &mut Graph, path: &str, name: &str, line: usize) -> String {
    let id = sym_id(path, name);
    graph.push(GraphRecord::syntax_node(
        id.clone(),
        NodeKind::Symbol,
        path.to_owned(),
        span(line, line + 5),
        name.to_owned(),
        "rust",
        format!("fn {name} in {path}"),
    ));
    graph.push(GraphRecord::edge(
        EdgeLabel::Defines,
        file_id(path),
        id.clone(),
        None,
        format!("{path} defines {name}"),
    ));
    id
}

fn calls(graph: &mut Graph, from: &str, to: &str, resolution: Option<CallResolution>) {
    let mut edge = GraphRecord::edge(
        EdgeLabel::Calls,
        from.to_owned(),
        to.to_owned(),
        Some("1.0".to_owned()),
        "call edge".to_owned(),
    );
    if let Some(r) = resolution {
        edge = edge.with_resolution(r);
    }
    graph.push(edge);
}

fn drift_record(seed: &str, target: &str, score: f64) -> (String, GraphRecord) {
    let id = stable_id(&["node", "SemanticDrift", seed]);
    let node = GraphRecord::node(
        id.clone(),
        NodeKind::SemanticDrift,
        None,
        None,
        None,
        format!("drift {seed}"),
    )
    .with_domain("semantic", SEMANTIC_SCHEMA_VERSION)
    .with_semantic_drift(SemanticDriftMetadata {
        embedding_model: EmbeddingModel {
            provider: "test".to_owned(),
            name: "test-model".to_owned(),
            version: "v1".to_owned(),
            dim: 2,
            content_hash: "fixture".to_owned(),
        },
        target_record_id: target.to_owned(),
        prior_record_id: target.to_owned(),
        before_git_commit: "aaaa1111".to_owned(),
        after_git_commit: "bbbb2222".to_owned(),
        before_valid_time: T1.to_owned(),
        after_valid_time: T2.to_owned(),
        metric_kind: MetricKind::CosineDistance,
        score,
        selection_threshold: 0.1,
        selection_basis: SelectionBasis::ThresholdOnly,
    });
    (id, node)
}

fn drift(graph: &mut Graph, seed: &str, target: &str, score: f64) -> String {
    let (id, node) = drift_record(seed, target, score);
    graph.push(node);
    graph.push(GraphRecord::edge(
        EdgeLabel::DriftsFrom,
        id.clone(),
        target.to_owned(),
        None,
        "drifts from".to_owned(),
    ));
    id
}

struct Fixture {
    graph: Graph,
    hot: String,
    cold: String,
    lonely: String,
    a: String,
    b: String,
    c: String,
    d: String,
    drifts: Vec<String>,
}

fn seed() -> Fixture {
    let mut graph = Graph::new();
    let repo = repository(&mut graph, "repo-dr");
    file(&mut graph, &repo, "src/lib.rs");
    let hot = symbol(&mut graph, "src/lib.rs", "hot", 1);
    let cold = symbol(&mut graph, "src/lib.rs", "cold", 10);
    let lonely = symbol(&mut graph, "src/lib.rs", "lonely", 20);
    let a = symbol(&mut graph, "src/lib.rs", "a", 30);
    let b = symbol(&mut graph, "src/lib.rs", "b", 40);
    let c = symbol(&mut graph, "src/lib.rs", "c", 50);
    let d = symbol(&mut graph, "src/lib.rs", "d", 60);
    calls(&mut graph, &a, &hot, Some(CallResolution::Resolved));
    calls(&mut graph, &b, &hot, Some(CallResolution::Ambiguous));
    calls(&mut graph, &c, &a, Some(CallResolution::Resolved));
    graph.push(GraphRecord::edge(
        EdgeLabel::References,
        d.clone(),
        cold.clone(),
        Some("1.0".to_owned()),
        "reference".to_owned(),
    ));
    let gone = sym_id("src/lib.rs", "gone");
    let drifts = vec![
        drift(&mut graph, "hot-1", &hot, 0.4),
        drift(&mut graph, "hot-2", &hot, 0.2),
        drift(&mut graph, "cold-1", &cold, 0.9),
        drift(&mut graph, "lonely-1", &lonely, 0.95),
        drift(&mut graph, "gone-1", &gone, 0.5),
        drift(&mut graph, "neg-1", &cold, -0.1),
    ];
    Fixture {
        graph,
        hot,
        cold,
        lonely,
        a,
        b,
        c,
        d,
        drifts,
    }
}

const fn options() -> DriftReachOptions<'static> {
    DriftReachOptions {
        repo_scope: None,
        max_depth: 5,
        limit: 20,
        callers_per_row: 5,
    }
}

fn run(graph: &Graph, opts: &DriftReachOptions<'_>) -> aletheia_egregore::query::DriftReach {
    let records = graph.records();
    let index = RepositoryIndex::build(records);
    drift_reach(records, records, &index, opts).expect("drift-reach answers")
}

// ── core: spec invariants ────────────────────────────────────────────────────

#[test]
fn ranks_by_reach_weight_with_hand_checked_values() {
    let f = seed();
    let answer = run(&f.graph, &options());
    let order: Vec<&str> = answer
        .rows
        .iter()
        .map(|r| r.target_record_id.as_str())
        .collect();
    assert_eq!(
        order,
        vec![f.hot.as_str(), f.cold.as_str(), f.lonely.as_str()]
    );

    let hot = &answer.rows[0];
    assert_eq!(hot.rank, 1);
    assert_eq!(hot.name.as_deref(), Some("hot"));
    assert_eq!(hot.transitive_caller_count, 3);
    assert_eq!(hot.direct_caller_count, 2);
    assert_eq!(hot.drift_count, 2);
    assert!((hot.max_drift_score - 0.4).abs() < EPS);
    assert!((hot.reach_weight - 1.2).abs() < EPS);

    let cold = &answer.rows[1];
    assert_eq!(cold.transitive_caller_count, 1);
    assert!((cold.reach_weight - 0.9).abs() < EPS);

    let lonely = &answer.rows[2];
    assert_eq!(lonely.transitive_caller_count, 0);
    assert!(lonely.reach_weight.abs() < EPS);
    assert!(lonely.retest_first.is_empty());

    assert_eq!(answer.disclaimer, DRIFT_REACH_DISCLAIMER);
    assert!(!answer.truncated);
    assert!(answer.diagnostics.is_empty());
}

#[test]
fn drift_records_partition_into_rows_absent_and_invalid() {
    let f = seed();
    let answer = run(&f.graph, &options());
    let in_rows: usize = answer.rows.iter().map(|r| r.drift_count).sum();
    let absent: usize = answer
        .absent_targets
        .iter()
        .map(|t| t.drift_record_ids.len())
        .sum();
    assert_eq!(answer.total_drift_records, f.drifts.len());
    assert_eq!(
        in_rows + absent + answer.invalid_scores_skipped.len(),
        answer.total_drift_records,
        "I2: every drift record lands in exactly one place"
    );
    assert_eq!(answer.absent_targets.len(), 1);
    assert_eq!(
        answer.absent_targets[0].target_record_id,
        sym_id("src/lib.rs", "gone")
    );
    assert_eq!(answer.invalid_scores_skipped, vec![f.drifts[5].clone()]);
}

#[test]
fn drift_record_ids_order_by_score_then_id() {
    let f = seed();
    let answer = run(&f.graph, &options());
    assert_eq!(
        answer.rows[0].drift_record_ids,
        vec![f.drifts[0].clone(), f.drifts[1].clone()],
        "0.4 before 0.2"
    );
}

#[test]
fn caller_resolution_tally_sums_to_reach() {
    let f = seed();
    let answer = run(&f.graph, &options());
    for row in &answer.rows {
        let t = row.callers_by_path_resolution;
        assert_eq!(
            t.resolved + t.ambiguous + t.unresolved + t.unlabeled,
            row.transitive_caller_count,
            "I4 for {}",
            row.target_record_id
        );
    }
    let hot = answer.rows[0].callers_by_path_resolution;
    assert_eq!((hot.resolved, hot.ambiguous), (2, 1));
    assert_eq!(answer.rows[1].callers_by_path_resolution.unlabeled, 1);
}

#[test]
fn retest_first_lists_nearest_callers_by_hop_then_id() {
    let f = seed();
    let answer = run(&f.graph, &options());
    let hot = &answer.rows[0];
    let hops: Vec<usize> = hot.retest_first.iter().map(|l| l.hop).collect();
    assert_eq!(hops, vec![1, 1, 2]);
    let mut nearest: Vec<&str> = vec![f.a.as_str(), f.b.as_str()];
    nearest.sort_unstable();
    assert_eq!(hot.retest_first[0].record_id, nearest[0]);
    assert_eq!(hot.retest_first[1].record_id, nearest[1]);
    assert_eq!(hot.retest_first[2].record_id, f.c);
    assert_eq!(answer.rows[1].retest_first[0].record_id, f.d);

    let capped = run(
        &f.graph,
        &DriftReachOptions {
            callers_per_row: 1,
            ..options()
        },
    );
    assert_eq!(capped.rows[0].retest_first.len(), 1);
    assert_eq!(
        capped.rows[0].transitive_caller_count, 3,
        "the cap bounds the listing, never the count"
    );
}

#[test]
fn max_depth_bounds_reach_and_counts_callers_beyond_it() {
    let f = seed();
    let answer = run(
        &f.graph,
        &DriftReachOptions {
            max_depth: 1,
            ..options()
        },
    );
    let hot = answer
        .rows
        .iter()
        .find(|r| r.target_record_id == f.hot)
        .unwrap();
    assert_eq!(hot.transitive_caller_count, 2);
    assert_eq!(hot.callers_beyond_max_depth, 1);
}

#[test]
fn limit_truncates_after_ranking() {
    let f = seed();
    let answer = run(
        &f.graph,
        &DriftReachOptions {
            limit: 1,
            ..options()
        },
    );
    assert!(answer.truncated);
    assert_eq!(answer.rows.len(), 1);
    assert_eq!(answer.rows[0].target_record_id, f.hot);
    assert_eq!(answer.total_drifted_symbols, 3);
}

#[test]
fn ties_break_by_reach_then_score_then_target_id() {
    // Two targets with the same weight 1.0: x (score 0.5, 2 callers) and
    // y (score 1.0, 1 caller). More callers wins the tie.
    let mut graph = Graph::new();
    let repo = repository(&mut graph, "repo-tie");
    file(&mut graph, &repo, "src/t.rs");
    let x = symbol(&mut graph, "src/t.rs", "x", 1);
    let y = symbol(&mut graph, "src/t.rs", "y", 10);
    let p = symbol(&mut graph, "src/t.rs", "p", 20);
    let q = symbol(&mut graph, "src/t.rs", "q", 30);
    calls(&mut graph, &p, &x, Some(CallResolution::Resolved));
    calls(&mut graph, &q, &x, Some(CallResolution::Resolved));
    calls(&mut graph, &p, &y, Some(CallResolution::Resolved));
    drift(&mut graph, "x", &x, 0.5);
    drift(&mut graph, "y", &y, 1.0);
    let answer = run(&graph, &options());
    assert_eq!(answer.rows[0].target_record_id, x);
    assert_eq!(answer.rows[1].target_record_id, y);
}

#[test]
fn non_finite_score_is_skipped_not_ranked() {
    let f = seed();
    let mut records = f.graph.records().to_vec();
    let (nan_id, nan_node) = drift_record("nan-1", &f.hot, f64::NAN);
    records.push(nan_node);
    let index = RepositoryIndex::build(&records);
    let answer = drift_reach(&records, &records, &index, &options()).unwrap();
    assert!(answer.invalid_scores_skipped.contains(&nan_id));
    assert!(answer.rows.iter().all(|r| r.reach_weight.is_finite()));
    assert!((answer.rows[0].max_drift_score - 0.4).abs() < EPS);
}

#[test]
fn tombstoned_drift_record_is_ignored() {
    let f = seed();
    let mut records = f.graph.records().to_vec();
    records.push(GraphRecord::Tombstone {
        id: stable_id(&["tombstone", &f.drifts[2]]),
        schema_version: SEMANTIC_SCHEMA_VERSION,
        deleted_id: f.drifts[2].clone(),
        summary: "record deleted".to_owned(),
        producer: None,
    });
    let index = RepositoryIndex::build(&records);
    let answer = drift_reach(&records, &records, &index, &options()).unwrap();
    assert_eq!(answer.total_drift_records, f.drifts.len() - 1);
    // cold now only has the invalid negative drift, so it is no longer ranked.
    assert!(answer.rows.iter().all(|r| r.target_record_id != f.cold));
}

#[test]
fn no_drift_records_is_a_typed_error() {
    let mut graph = Graph::new();
    let repo = repository(&mut graph, "repo-empty");
    file(&mut graph, &repo, "src/e.rs");
    symbol(&mut graph, "src/e.rs", "e", 1);
    let records = graph.records();
    let index = RepositoryIndex::build(records);
    let err = drift_reach(records, records, &index, &options()).unwrap_err();
    assert!(matches!(err, DriftReachError::NoDrift { .. }));
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn out_of_range_options_are_rejected() {
    let f = seed();
    let records = f.graph.records();
    let index = RepositoryIndex::build(records);
    for bad in [
        DriftReachOptions {
            max_depth: 0,
            ..options()
        },
        DriftReachOptions {
            limit: 0,
            ..options()
        },
        DriftReachOptions {
            limit: 501,
            ..options()
        },
        DriftReachOptions {
            callers_per_row: 51,
            ..options()
        },
    ] {
        let err = drift_reach(records, records, &index, &bad).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err:?}");
    }
}

#[test]
fn repo_scope_keeps_only_that_repositorys_drift() {
    let mut f = seed();
    let other = repository(&mut f.graph, "repo-other");
    file(&mut f.graph, &other, "src/other.rs");
    let foreign = symbol(&mut f.graph, "src/other.rs", "foreign", 1);
    calls(&mut f.graph, &f.a, &foreign, Some(CallResolution::Resolved));
    drift(&mut f.graph, "foreign-1", &foreign, 0.99);
    let records = f.graph.records();
    let index = RepositoryIndex::build(records);

    let unscoped = drift_reach(records, records, &index, &options()).unwrap();
    assert!(unscoped.rows.iter().any(|r| r.target_record_id == foreign));

    let main_repo = stable_id(&["node", "Repository", "repo-dr"]);
    let scoped = drift_reach(
        records,
        records,
        &index,
        &DriftReachOptions {
            repo_scope: Some(&main_repo),
            ..options()
        },
    )
    .unwrap();
    assert!(scoped.rows.iter().all(|r| r.target_record_id != foreign));
    // The `gone` drift names an absent target, so it cannot be attributed to
    // any repository and is conservatively left out of a scoped answer.
    assert_eq!(scoped.total_drift_records, 5);
}

#[test]
fn answer_is_identical_across_runs_and_record_order() {
    let f = seed();
    let reference = serde_json::to_string(&run(&f.graph, &options())).unwrap();
    for _ in 0..5 {
        assert_eq!(
            serde_json::to_string(&run(&f.graph, &options())).unwrap(),
            reference
        );
    }
    let mut reversed = f.graph.records().to_vec();
    reversed.reverse();
    let index = RepositoryIndex::build(&reversed);
    let answer = drift_reach(&reversed, &reversed, &index, &options()).unwrap();
    assert_eq!(serde_json::to_string(&answer).unwrap(), reference);
}

// ── CLI ──────────────────────────────────────────────────────────────────────

fn eg() -> Command {
    Command::cargo_bin("eg").expect("eg binary")
}

fn write_graph(graph: &Graph) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("drift_reach.jsonl");
    fs::write(&path, graph.to_jsonl().expect("serialize")).expect("write");
    (temp, path)
}

fn cli(path: &Path, extra: &[&str]) -> (i32, String) {
    let mut args = vec!["query", "drift-reach", "--graph", path.to_str().unwrap()];
    args.extend_from_slice(extra);
    let output = eg().args(&args).output().expect("run eg");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8(output.stdout).expect("utf8"),
    )
}

#[test]
fn cli_emits_ranked_json_envelope() {
    let f = seed();
    let (_t, path) = write_graph(&f.graph);
    let (code, stdout) = cli(&path, &[]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["corpus_mode"], "single_snapshot");
    assert_eq!(v["rows"][0]["target_record_id"], f.hot);
    assert_eq!(v["rows"][0]["transitive_caller_count"], 3);
    assert_eq!(v["rows"][0]["repo_relative_path"], "src/lib.rs");
    assert_eq!(
        v["absent_targets"][0]["target_record_id"],
        sym_id("src/lib.rs", "gone")
    );
    assert_eq!(v["disclaimer"], DRIFT_REACH_DISCLAIMER);
}

#[test]
fn cli_is_byte_identical_across_runs_in_both_formats() {
    let f = seed();
    let (_t, path) = write_graph(&f.graph);
    for format in ["json", "text"] {
        let (_, first) = cli(&path, &["--format", format]);
        for _ in 0..3 {
            assert_eq!(cli(&path, &["--format", format]).1, first, "{format}");
        }
    }
}

#[test]
fn cli_text_format_names_each_row() {
    let f = seed();
    let (_t, path) = write_graph(&f.graph);
    let (code, stdout) = cli(&path, &["--format", "text"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("#1 hot"), "{stdout}");
    assert!(stdout.contains("reach=3"), "{stdout}");
    assert!(stdout.contains("absent target"), "{stdout}");
}

#[test]
fn cli_exit_codes_for_no_drift_and_bad_input() {
    let mut graph = Graph::new();
    let repo = repository(&mut graph, "repo-empty");
    file(&mut graph, &repo, "src/e.rs");
    symbol(&mut graph, "src/e.rs", "e", 1);
    let (_t, path) = write_graph(&graph);
    let (code, stdout) = cli(&path, &[]);
    assert_eq!(code, 2);
    assert!(stdout.contains("no_drift"), "{stdout}");
    // Issue #675: the remedy must not name an eg step that cannot help.
    assert!(stdout.contains("no eg command writes them"), "{stdout}");
    assert!(stdout.contains("external producer"), "{stdout}");
    assert!(!stdout.contains("--embed"), "{stdout}");
    assert!(!stdout.contains("scan-history"), "{stdout}");

    let f = seed();
    let (_t2, path) = write_graph(&f.graph);
    let (code, stdout) = cli(&path, &["--max-depth", "0"]);
    assert_eq!(code, 1);
    assert!(stdout.contains("invalid_max_depth"), "{stdout}");
    let (code, _) = cli(&path, &["--at-head", "--all-history"]);
    assert_eq!(code, 1);
}

fn temporal(commit: &str, valid_time: &str) -> TemporalMetadata {
    TemporalMetadata {
        git_commit: commit.to_owned(),
        git_parent_commits: Vec::new(),
        valid_time: valid_time.to_owned(),
        author_time: Some(valid_time.to_owned()),
        observed_at: valid_time.to_owned(),
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

/// History store with HEAD at c2. At c1 `old_caller` calls `target`; at c2
/// that call is gone and `new_caller` calls it. The drift record itself is
/// anchored at c1, so it must survive head-anchoring while the walk counts
/// only the HEAD caller.
fn seed_history() -> (Graph, String, String, String) {
    let mut graph = Graph::new();
    let repo_id = stable_id(&["node", "Repository", "repo-drh"]);
    graph.push(
        GraphRecord::node(
            repo_id.clone(),
            NodeKind::Repository,
            None,
            None,
            Some("repo-drh".to_owned()),
            "Repository repo-drh".to_owned(),
        )
        .with_source_snapshot(SourceSnapshotPayload {
            head: SnapshotHead::Commit {
                sha: "bbbb2222".to_owned(),
            },
            dirty: false,
            repository_id: repo_id.clone(),
            scanned_at: T2.to_owned(),
        }),
    );
    for (sha, vt) in [("aaaa1111", T1), ("bbbb2222", T2)] {
        let commit_id = stable_id(&["node", "commit", "repo-drh", sha]);
        graph.push(
            GraphRecord::node(
                commit_id.clone(),
                NodeKind::Commit,
                None,
                None,
                Some(sha.to_owned()),
                format!("Commit {sha}"),
            )
            .with_temporal(temporal(sha, vt)),
        );
        graph.push(GraphRecord::edge(
            EdgeLabel::Contains,
            repo_id.clone(),
            commit_id,
            None,
            format!("repo contains commit {sha}"),
        ));
    }
    file(&mut graph, &repo_id, "src/h.rs");
    let hist_symbol = |graph: &mut Graph, name: &str, sha: &str, vt: &str| -> String {
        let id = sym_id("src/h.rs", name);
        graph.push(
            GraphRecord::syntax_node(
                id.clone(),
                NodeKind::Symbol,
                "src/h.rs".to_owned(),
                span(1, 10),
                name.to_owned(),
                "rust",
                format!("fn {name}"),
            )
            .with_temporal(temporal(sha, vt)),
        );
        graph.push(
            GraphRecord::edge(
                EdgeLabel::Defines,
                file_id("src/h.rs"),
                id.clone(),
                None,
                format!("defines {name}"),
            )
            .with_temporal(temporal(sha, vt)),
        );
        id
    };
    let target = hist_symbol(&mut graph, "target", "aaaa1111", T1);
    let old_caller = hist_symbol(&mut graph, "old_caller", "aaaa1111", T1);
    hist_symbol(&mut graph, "target", "bbbb2222", T2);
    let new_caller = hist_symbol(&mut graph, "new_caller", "bbbb2222", T2);
    for (from, sha, vt) in [(&old_caller, "aaaa1111", T1), (&new_caller, "bbbb2222", T2)] {
        graph.push(
            GraphRecord::edge(
                EdgeLabel::Calls,
                from.clone(),
                target.clone(),
                Some("1.0".to_owned()),
                "historical call".to_owned(),
            )
            .with_resolution(CallResolution::Resolved)
            .with_temporal(temporal(sha, vt)),
        );
    }
    let (_drift_id, drift_node) = drift_record("hist-1", &target, 0.5);
    graph.push(drift_node.with_temporal(temporal("aaaa1111", T1)));
    (graph, target, old_caller, new_caller)
}

#[test]
fn cli_head_anchors_the_caller_walk_by_default() {
    let (graph, target, old_caller, new_caller) = seed_history();
    let (_t, path) = write_graph(&graph);

    let (code, stdout) = cli(&path, &[]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["corpus_mode"], "head_anchored");
    let row = &v["rows"][0];
    assert_eq!(row["target_record_id"], target);
    assert_eq!(row["transitive_caller_count"], 1);
    assert_eq!(row["retest_first"][0]["record_id"], new_caller);

    let (code, stdout) = cli(&path, &["--all-history"]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["corpus_mode"], "union");
    assert_eq!(v["rows"][0]["transitive_caller_count"], 2);
    assert!(
        v["rows"][0]["retest_first"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["record_id"].as_str() == Some(old_caller.as_str()))
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn cli_data_dir_matches_graph_answer() {
    let f = seed();
    // The embedded sink rejects an edge to a missing node, so drop the drift
    // that targets the absent `gone` symbol (and its DRIFTS_FROM edge).
    let gone = sym_id("src/lib.rs", "gone");
    let gone_drift = &f.drifts[4];
    let mut graph = Graph::new();
    for record in f.graph.records() {
        let dangling = match record {
            GraphRecord::Edge { target, .. } => *target == gone,
            _ => record.id() == gone_drift,
        };
        if !dangling {
            graph.push(record.clone());
        }
    }
    let (temp, path) = write_graph(&graph);
    let data_dir = temp.path().join("store");
    eg().arg("ingest")
        .arg(&path)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    let (code, from_graph) = cli(&path, &[]);
    assert_eq!(code, 0, "{from_graph}");
    let output = eg()
        .args(["query", "drift-reach", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run eg");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        from_graph,
        "--graph and --data-dir must agree byte for byte"
    );
}

/// Regression (Codex review on #530): over a HEAD-anchored walk, an ID's
/// non-HEAD versions must not speak for it. The stale c1 version of `target`
/// (line 40) is written AFTER the HEAD version (line 1), so a last-wins pick
/// over the retained versions would report the stale span.
#[test]
fn cli_head_anchored_walk_reports_head_spans_not_stale_versions() {
    let (graph, target, _old, _new) = seed_history();
    let mut records = graph.records().to_vec();
    let stale = GraphRecord::syntax_node(
        target.clone(),
        NodeKind::Symbol,
        "src/h.rs".to_owned(),
        span(40, 45),
        "target".to_owned(),
        "rust",
        "fn target".to_owned(),
    )
    .with_temporal(temporal("aaaa1111", T1));
    records.push(stale);
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("ordered.jsonl");
    let mut body = String::new();
    for record in &records {
        body.push_str(&serde_json::to_string(record).expect("serialize"));
        body.push('\n');
    }
    fs::write(&path, body).expect("write");

    let (code, stdout) = cli(&path, &[]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["corpus_mode"], "head_anchored");
    assert_eq!(v["rows"][0]["target_record_id"], target);
    assert_eq!(
        v["rows"][0]["span"]["start_line"], 1,
        "the HEAD version's span must win: {stdout}"
    );
}
