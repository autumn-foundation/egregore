//! Tests for `eg query load-bearing`: rank files by size x the number of
//! other files that depend on them.
//!
//! The base fixture is checkable by hand:
//!
//! - `src/core.rs` (120 lines) defines `Hub` and `helper`. `a.rs` calls `Hub`,
//!   references `helper` and IMPORTS the file (3 edges); `b.rs` calls `Hub`
//!   (1 edge); `helper` -> `Hub` is intra-file and never counts.
//!   fan_in_files 2, fan_in_edges 4, load 240.
//! - `src/b.rs` (30 lines): `a.rs` calls `h` -> fan_in 1, load 30.
//! - `src/a.rs` (50 lines) and `src/lonely.rs` (500 lines): no fan-in, load 0.
//! - `src/nospan.rs` has no span: counted in `files_without_span`, never ranked.
//!
//! Default ranking (load): core (240) > b (30) > a (0) > lonely (0); the
//! zero-load tie breaks on path ascending.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::{Path, PathBuf};

use aletheia_egregore::{
    CallResolution, EdgeLabel, GraphRecord, NodeKind, SnapshotHead, SourceSnapshotPayload,
    SourceSpan, TemporalMetadata,
    ir::{Graph, stable_id},
    query::{
        LOAD_BEARING_DISCLAIMER, LoadBearingError, LoadBearingOptions, LoadBearingSort,
        RepositoryIndex, load_bearing_files,
    },
};
use assert_cmd::Command;

const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-01-02T00:00:00Z";

const fn span(end_line: usize, end_byte: usize) -> SourceSpan {
    SourceSpan {
        start_byte: 0,
        end_byte,
        start_line: 1,
        end_line,
        start_column: None,
        end_column: None,
    }
}

fn file_id(path: &str) -> String {
    stable_id(&["node", "File", path])
}

fn sym_id(path: &str, name: &str) -> String {
    stable_id(&["node", "Symbol", path, name])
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

fn file_node(path: &str, file_span: Option<SourceSpan>) -> GraphRecord {
    file_span.map_or_else(
        || {
            GraphRecord::node(
                file_id(path),
                NodeKind::File,
                Some(path.to_owned()),
                None,
                Some(path.to_owned()),
                format!("Source file {path}"),
            )
        },
        |s| {
            GraphRecord::syntax_node(
                file_id(path),
                NodeKind::File,
                path.to_owned(),
                s,
                path.rsplit('/').next().unwrap_or(path).to_owned(),
                "rust",
                format!("Source file {path}"),
            )
        },
    )
}

fn file(graph: &mut Graph, repo_id: &str, path: &str, file_span: Option<SourceSpan>) {
    graph.push(file_node(path, file_span));
    graph.push(GraphRecord::edge(
        EdgeLabel::Contains,
        repo_id.to_owned(),
        file_id(path),
        None,
        format!("repo contains {path}"),
    ));
}

fn symbol(graph: &mut Graph, path: &str, name: &str) -> String {
    let id = sym_id(path, name);
    graph.push(GraphRecord::syntax_node(
        id.clone(),
        NodeKind::Symbol,
        path.to_owned(),
        span(5, 50),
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

fn edge(label: EdgeLabel, from: &str, to: &str) -> GraphRecord {
    GraphRecord::edge(
        label,
        from.to_owned(),
        to.to_owned(),
        Some("1.0".to_owned()),
        format!("{} edge", label.as_str()),
    )
}

struct Fixture {
    graph: Graph,
    hub: String,
}

fn seed() -> Fixture {
    let mut graph = Graph::new();
    let repo = repository(&mut graph, "repo-lb");
    file(&mut graph, &repo, "src/core.rs", Some(span(120, 3400)));
    file(&mut graph, &repo, "src/a.rs", Some(span(50, 1500)));
    file(&mut graph, &repo, "src/b.rs", Some(span(30, 900)));
    file(&mut graph, &repo, "src/lonely.rs", Some(span(500, 20_000)));
    file(&mut graph, &repo, "src/nospan.rs", None);
    let hub = symbol(&mut graph, "src/core.rs", "Hub");
    let helper = symbol(&mut graph, "src/core.rs", "helper");
    let f = symbol(&mut graph, "src/a.rs", "f");
    let g = symbol(&mut graph, "src/a.rs", "g");
    let h = symbol(&mut graph, "src/b.rs", "h");
    symbol(&mut graph, "src/lonely.rs", "alone");
    graph.push(edge(EdgeLabel::Calls, &f, &hub));
    graph.push(edge(EdgeLabel::References, &g, &helper));
    graph.push(edge(
        EdgeLabel::Imports,
        &file_id("src/a.rs"),
        &file_id("src/core.rs"),
    ));
    graph.push(edge(EdgeLabel::Calls, &h, &hub));
    graph.push(edge(EdgeLabel::Calls, &helper, &hub)); // intra-file: never counts
    graph.push(edge(EdgeLabel::Calls, &f, &h));
    Fixture { graph, hub }
}

const fn opts(by: LoadBearingSort) -> LoadBearingOptions<'static> {
    LoadBearingOptions {
        repo_scope: None,
        by,
        limit: 20,
        dependents_per_row: 5,
    }
}

fn run(graph: &Graph, by: LoadBearingSort) -> aletheia_egregore::query::LoadBearing {
    let records = graph.records().to_vec();
    let index = RepositoryIndex::build(&records);
    load_bearing_files(&records, &index, &opts(by)).expect("files in scope")
}

fn paths(answer: &aletheia_egregore::query::LoadBearing) -> Vec<&str> {
    answer
        .files
        .iter()
        .map(|r| r.repo_relative_path.as_str())
        .collect()
}

#[test]
fn default_ranking_is_size_times_distinct_dependent_files() {
    let answer = run(&seed().graph, LoadBearingSort::Load);
    assert_eq!(
        paths(&answer),
        ["src/core.rs", "src/b.rs", "src/a.rs", "src/lonely.rs"]
    );
    let core = &answer.files[0];
    assert_eq!(core.rank, 1);
    assert_eq!(core.lines, 120);
    assert_eq!(core.bytes, 3400);
    assert_eq!(core.symbol_count, 2);
    assert_eq!(core.fan_in_files, 2);
    assert_eq!(
        core.fan_in_edges, 4,
        "intra-file helper->Hub must not count"
    );
    assert_eq!(core.load, 240);
    assert_eq!(core.file_record_id, file_id("src/core.rs"));
    let deps: Vec<(&str, usize)> = core
        .top_dependents
        .iter()
        .map(|d| (d.repo_relative_path.as_str(), d.edges))
        .collect();
    assert_eq!(deps, [("src/a.rs", 3), ("src/b.rs", 1)]);

    let b = &answer.files[1];
    assert_eq!((b.fan_in_files, b.fan_in_edges, b.load), (1, 1, 30));
    assert_eq!(answer.files[3].load, 0);
    assert_eq!(answer.ranking_basis, "load");
    assert_eq!(answer.tie_break, "repo_relative_path");
    assert_eq!(answer.disclaimer, LOAD_BEARING_DISCLAIMER);
}

#[test]
fn file_without_span_is_disclosed_never_ranked_as_zero() {
    let answer = run(&seed().graph, LoadBearingSort::Lines);
    assert_eq!(answer.files_without_span, 1);
    assert_eq!(answer.total_file_count, 4);
    assert!(!paths(&answer).contains(&"src/nospan.rs"));
}

#[test]
fn every_sort_key_orders_by_its_own_measure() {
    let g = seed().graph;
    assert_eq!(
        paths(&run(&g, LoadBearingSort::Lines)),
        ["src/lonely.rs", "src/core.rs", "src/a.rs", "src/b.rs"]
    );
    assert_eq!(
        paths(&run(&g, LoadBearingSort::Bytes)),
        ["src/lonely.rs", "src/core.rs", "src/a.rs", "src/b.rs"]
    );
    assert_eq!(
        paths(&run(&g, LoadBearingSort::Symbols)),
        ["src/a.rs", "src/core.rs", "src/b.rs", "src/lonely.rs"]
    );
    assert_eq!(
        paths(&run(&g, LoadBearingSort::FanIn)),
        ["src/core.rs", "src/b.rs", "src/a.rs", "src/lonely.rs"]
    );
}

#[test]
fn limit_truncates_after_ordering_and_says_so() {
    let records = seed().graph.records().to_vec();
    let index = RepositoryIndex::build(&records);
    let mut o = opts(LoadBearingSort::Load);
    o.limit = 2;
    o.dependents_per_row = 1;
    let answer = load_bearing_files(&records, &index, &o).unwrap();
    assert!(answer.truncated);
    assert_eq!(answer.returned_file_count, 2);
    assert_eq!(answer.total_file_count, 4);
    assert_eq!(answer.files[0].top_dependents.len(), 1);
    assert_eq!(
        answer.files[0].fan_in_files, 2,
        "cap never shrinks the count"
    );
}

#[test]
fn tombstoned_edge_and_file_drop_out() {
    let f = seed();
    let mut graph = f.graph;
    let tomb = |deleted: String| GraphRecord::Tombstone {
        id: format!("tomb:{deleted}"),
        schema_version: 1,
        deleted_id: deleted,
        summary: "gone".to_owned(),
        producer: None,
    };
    let b_call = edge(EdgeLabel::Calls, &sym_id("src/b.rs", "h"), &f.hub);
    graph.push(tomb(b_call.id().to_owned()));
    graph.push(tomb(file_id("src/lonely.rs")));
    let answer = run(&graph, LoadBearingSort::Load);
    assert!(!paths(&answer).contains(&"src/lonely.rs"));
    let core = &answer.files[0];
    assert_eq!((core.fan_in_files, core.fan_in_edges), (1, 3));
}

#[test]
fn rewritten_edge_counts_once() {
    let f = seed();
    let mut graph = f.graph;
    graph.push(edge(EdgeLabel::Calls, &sym_id("src/b.rs", "h"), &f.hub));
    let answer = run(&graph, LoadBearingSort::Load);
    assert_eq!(answer.files[0].fan_in_edges, 4);
}

#[test]
fn ambiguous_and_unresolved_calls_never_count_but_are_disclosed() {
    let f = seed();
    let mut graph = f.graph;
    let lonely_alone = sym_id("src/lonely.rs", "alone");
    for (resolution, seed_name) in [
        (CallResolution::Ambiguous, "amb"),
        (CallResolution::Unresolved, "unres"),
        (CallResolution::UnresolvedDispatch, "dyn"),
    ] {
        let caller = symbol(&mut graph, "src/b.rs", seed_name);
        graph.push(edge(EdgeLabel::Calls, &caller, &lonely_alone).with_resolution(resolution));
    }
    let resolved = symbol(&mut graph, "src/a.rs", "firm");
    graph.push(
        edge(EdgeLabel::Calls, &resolved, &lonely_alone).with_resolution(CallResolution::Resolved),
    );
    let answer = run(&graph, LoadBearingSort::FanIn);
    let lonely = answer
        .files
        .iter()
        .find(|r| r.repo_relative_path == "src/lonely.rs")
        .unwrap();
    assert_eq!((lonely.fan_in_files, lonely.fan_in_edges), (1, 1));
    assert_eq!(lonely.top_dependents[0].repo_relative_path, "src/a.rs");
    assert_eq!(answer.skipped_unresolved_edges, 3);
}

#[test]
fn answer_is_independent_of_record_order() {
    let records = seed().graph.records().to_vec();
    let mut reversed = records.clone();
    reversed.reverse();
    let index = RepositoryIndex::build(&records);
    let rindex = RepositoryIndex::build(&reversed);
    let a = load_bearing_files(&records, &index, &opts(LoadBearingSort::Load)).unwrap();
    let b = load_bearing_files(&reversed, &rindex, &opts(LoadBearingSort::Load)).unwrap();
    assert_eq!(
        serde_json::to_string(&a).unwrap(),
        serde_json::to_string(&b).unwrap()
    );
}

#[test]
fn no_file_in_scope_is_typed_no_match() {
    let mut graph = Graph::new();
    repository(&mut graph, "empty");
    let records = graph.records().to_vec();
    let index = RepositoryIndex::build(&records);
    let err = load_bearing_files(&records, &index, &opts(LoadBearingSort::Load)).unwrap_err();
    assert_eq!(err, LoadBearingError::NoMatch);
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn repo_scope_keeps_same_path_in_two_repos_apart() {
    let mut graph = seed().graph;
    let other = repository(&mut graph, "repo-other");
    // Same path, different repository: distinct record id keyed by repo tag.
    let other_file = stable_id(&["node", "File", "repo-other", "src/core.rs"]);
    graph.push(GraphRecord::syntax_node(
        other_file.clone(),
        NodeKind::File,
        "src/core.rs".to_owned(),
        span(10, 100),
        "core.rs".to_owned(),
        "rust",
        "other core".to_owned(),
    ));
    graph.push(GraphRecord::edge(
        EdgeLabel::Contains,
        other.clone(),
        other_file.clone(),
        None,
        "contains".to_owned(),
    ));
    let records = graph.records().to_vec();
    let index = RepositoryIndex::build(&records);
    let mut o = opts(LoadBearingSort::Load);
    o.repo_scope = Some(other.as_str());
    let answer = load_bearing_files(&records, &index, &o).unwrap();
    assert_eq!(answer.files.len(), 1);
    assert_eq!(answer.files[0].file_record_id, other_file);
    assert_eq!(
        answer.files[0].fan_in_files, 0,
        "no fan-in leaks across repos"
    );
    assert_eq!(answer.files[0].symbol_count, 0);
}

// ── CLI ───────────────────────────────────────────────────────────────────

fn write_graph(graph: &Graph) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.jsonl");
    std::fs::write(&path, graph.to_jsonl().expect("serialize")).expect("write");
    (dir, path)
}

fn cli(path: &Path, extra: &[&str]) -> (i32, String) {
    let out = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(["query", "load-bearing", "--graph"])
        .arg(path)
        .args(extra)
        .output()
        .expect("run eg");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn cli_json_answer_is_one_line_and_byte_stable() {
    let (_t, path) = write_graph(&seed().graph);
    let (code, first) = cli(&path, &[]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first.trim_end().lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(first.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["corpus_mode"], "single_snapshot");
    assert_eq!(v["files"][0]["repo_relative_path"], "src/core.rs");
    assert_eq!(v["files"][0]["load"], 240);
    assert_eq!(v["files_without_span"], 1);
    assert_eq!(v["skipped_unresolved_edges"], 0);
    let (_, second) = cli(&path, &[]);
    assert_eq!(first, second, "output must be byte-identical across runs");
}

#[test]
fn cli_by_lines_and_text_format() {
    let (_t, path) = write_graph(&seed().graph);
    let (code, stdout) = cli(&path, &["--by", "lines", "--format", "text"]);
    assert_eq!(code, 0, "{stdout}");
    let first_row = stdout
        .lines()
        .find(|l| l.starts_with("#1 "))
        .expect("ranked row");
    assert!(first_row.contains("src/lonely.rs"), "{stdout}");
    assert!(first_row.contains("lines=500"), "{stdout}");
    assert!(stdout.contains("note: "), "disclaimer must be printed");
}

#[test]
fn cli_exit_codes_for_bad_input_and_no_files() {
    let (_t, path) = write_graph(&seed().graph);
    let (code, stdout) = cli(&path, &["--limit", "0"]);
    assert_eq!(code, 1);
    assert!(stdout.contains("invalid_limit"), "{stdout}");
    let (code, stdout) = cli(&path, &["--dependents-per-row", "51"]);
    assert_eq!(code, 1);
    assert!(stdout.contains("invalid_limit"), "{stdout}");
    let (code, _) = cli(&path, &["--at-head", "--all-history"]);
    assert_eq!(code, 1);

    let mut empty = Graph::new();
    repository(&mut empty, "empty");
    let (_t2, path) = write_graph(&empty);
    let (code, stdout) = cli(&path, &[]);
    assert_eq!(code, 2);
    assert!(stdout.contains("no_match"), "{stdout}");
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

/// History store with HEAD at c2. `src/core.rs` grows from 40 to 120 lines.
/// At c1 `src/old.rs` calls `Hub`; at c2 `old.rs` is gone and `src/new.rs`
/// calls it. HEAD-anchored: one dependent, 120 lines. Union: both dependents.
fn seed_history() -> Graph {
    seed_history_with("aaaa1111", "bbbb2222")
}

/// [`seed_history`] with explicit commit SHAs for c1 (T1) and c2 (T2, HEAD).
fn seed_history_with(c1: &str, c2: &str) -> Graph {
    let mut graph = Graph::new();
    let repo_id = stable_id(&["node", "Repository", "repo-lbh"]);
    graph.push(
        GraphRecord::node(
            repo_id.clone(),
            NodeKind::Repository,
            None,
            None,
            Some("repo-lbh".to_owned()),
            "Repository repo-lbh".to_owned(),
        )
        .with_source_snapshot(SourceSnapshotPayload {
            head: SnapshotHead::Commit { sha: c2.to_owned() },
            dirty: false,
            repository_id: repo_id.clone(),
            scanned_at: T2.to_owned(),
        }),
    );
    for (sha, vt) in [(c1, T1), (c2, T2)] {
        let commit_id = stable_id(&["node", "commit", "repo-lbh", sha]);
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
    let versioned = |graph: &mut Graph, rec: GraphRecord, sha: &str, vt: &str| {
        graph.push(rec.with_temporal(temporal(sha, vt)));
    };
    for (path, lines, sha, vt) in [
        ("src/core.rs", 40, c1, T1),
        ("src/old.rs", 10, c1, T1),
        ("src/core.rs", 120, c2, T2),
        ("src/new.rs", 10, c2, T2),
    ] {
        versioned(&mut graph, file_node(path, Some(span(lines, 999))), sha, vt);
        versioned(
            &mut graph,
            GraphRecord::edge(
                EdgeLabel::Contains,
                repo_id.clone(),
                file_id(path),
                None,
                format!("contains {path}"),
            ),
            sha,
            vt,
        );
    }
    let sym = |graph: &mut Graph, path: &str, name: &str, sha: &str, vt: &str| -> String {
        let id = sym_id(path, name);
        graph.push(
            GraphRecord::syntax_node(
                id.clone(),
                NodeKind::Symbol,
                path.to_owned(),
                span(5, 50),
                name.to_owned(),
                "rust",
                format!("fn {name}"),
            )
            .with_temporal(temporal(sha, vt)),
        );
        graph.push(
            GraphRecord::edge(
                EdgeLabel::Defines,
                file_id(path),
                id.clone(),
                None,
                format!("defines {name}"),
            )
            .with_temporal(temporal(sha, vt)),
        );
        id
    };
    let hub = sym(&mut graph, "src/core.rs", "Hub", c1, T1);
    let old = sym(&mut graph, "src/old.rs", "old", c1, T1);
    sym(&mut graph, "src/core.rs", "Hub", c2, T2);
    let new = sym(&mut graph, "src/new.rs", "new", c2, T2);
    for (from, sha, vt) in [(&old, c1, T1), (&new, c2, T2)] {
        graph.push(edge(EdgeLabel::Calls, from, &hub).with_temporal(temporal(sha, vt)));
    }
    graph
}

#[test]
fn cli_head_anchors_by_default_and_all_history_reads_the_union() {
    let (_t, path) = write_graph(&seed_history());
    let (code, stdout) = cli(&path, &[]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["corpus_mode"], "head_anchored");
    let top = &v["files"][0];
    assert_eq!(top["repo_relative_path"], "src/core.rs");
    assert_eq!(top["lines"], 120);
    assert_eq!(top["fan_in_files"], 1);
    assert_eq!(top["top_dependents"][0]["repo_relative_path"], "src/new.rs");
    assert!(
        !stdout.contains("src/old.rs"),
        "a file absent at HEAD is neither ranked nor a dependent: {stdout}"
    );

    let (code, stdout) = cli(&path, &["--all-history"]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["corpus_mode"], "union");
    assert_eq!(v["files"][0]["fan_in_files"], 2);
}

// ── End to end over a real scan ───────────────────────────────────────────

#[test]
fn real_scan_ranks_the_shared_module_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"lbfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub mod core;\npub mod a;\npub mod b;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/core.rs"),
        "pub fn hub() -> i32 {\n    1\n}\n\npub fn other() -> i32 {\n    2\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/a.rs"),
        "pub fn a() -> i32 {\n    crate::core::hub() + crate::core::other()\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/b.rs"),
        "pub fn b() -> i32 {\n    crate::core::hub()\n}\n",
    )
    .unwrap();
    let records = aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-10T00:00:00Z",
        Some("lb-real"),
    )
    .expect("scan")
    .into_records();
    let index = RepositoryIndex::build(&records);
    let answer = load_bearing_files(&records, &index, &opts(LoadBearingSort::Load)).unwrap();
    let core = &answer.files[0];
    assert_eq!(core.repo_relative_path, "src/core.rs", "{answer:?}");
    assert!(
        core.fan_in_files >= 2,
        "a.rs and b.rs call into core: {core:?}"
    );
    assert_eq!(core.lines, 7);
}

/// Over the HEAD-anchored view an ID's non-HEAD versions must not speak for
/// it (the Codex finding on #530): a stale c1 `core.rs` (40 lines) written
/// AFTER the HEAD version must not replace the HEAD measure (120 lines).
#[test]
fn cli_head_anchored_view_reports_head_size_not_stale_versions() {
    let mut graph = seed_history();
    graph.push(
        file_node("src/core.rs", Some(span(40, 999))).with_temporal(temporal("aaaa1111", T1)),
    );
    let (_t, path) = write_graph(&graph);
    let (code, stdout) = cli(&path, &[]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["files"][0]["repo_relative_path"], "src/core.rs");
    assert_eq!(v["files"][0]["lines"], 120);
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn cli_data_dir_matches_graph_answer() {
    let (temp, path) = write_graph(&seed().graph);
    let data_dir = temp.path().join("store");
    Command::cargo_bin("eg")
        .expect("eg binary")
        .arg("ingest")
        .arg(&path)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();
    let (code, from_graph) = cli(&path, &[]);
    assert_eq!(code, 0, "{from_graph}");
    let output = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(["query", "load-bearing", "--data-dir"])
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

/// Codex P2 on #539: the embedded store returns history versions in
/// commit-SHA order, not write order. Over the union, the version that
/// speaks for an ID must not depend on record order: the later valid time
/// wins whichever way the slice arrives.
#[test]
fn union_version_pick_is_independent_of_record_order() {
    let records = seed_history().records().to_vec();
    let mut reversed = records.clone();
    reversed.reverse();
    for slice in [&records, &reversed] {
        let index = RepositoryIndex::build(slice);
        let answer = load_bearing_files(slice, &index, &opts(LoadBearingSort::Lines)).unwrap();
        let core = answer
            .files
            .iter()
            .find(|r| r.repo_relative_path == "src/core.rs")
            .unwrap();
        assert_eq!(core.lines, 120, "the T2 version must win in either order");
    }
}

/// Codex P2 on #539, end to end: c2 (the later write, T2) has the smaller
/// SHA, so the embedded store returns it first. `--all-history` must still
/// agree byte for byte with the JSONL answer.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn cli_all_history_data_dir_matches_graph_when_sha_order_disagrees_with_time() {
    let (temp, path) = write_graph(&seed_history_with("ffff1111", "0000aaaa"));
    let data_dir = temp.path().join("store");
    Command::cargo_bin("eg")
        .expect("eg binary")
        .arg("ingest")
        .arg(&path)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();
    let (code, from_graph) = cli(&path, &["--all-history", "--by", "lines"]);
    assert_eq!(code, 0, "{from_graph}");
    let v: serde_json::Value = serde_json::from_str(from_graph.trim()).unwrap();
    assert_eq!(v["files"][0]["lines"], 120);
    let output = Command::cargo_bin("eg")
        .expect("eg binary")
        .args([
            "query",
            "load-bearing",
            "--all-history",
            "--by",
            "lines",
            "--data-dir",
        ])
        .arg(&data_dir)
        .output()
        .expect("run eg");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8(output.stdout).unwrap(), from_graph);
}
