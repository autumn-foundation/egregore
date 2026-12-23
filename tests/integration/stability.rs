//! Tests for `eg query stability`: Martin's instability, abstractness and
//! distance from the main sequence per file, plus Stable Dependencies
//! Principle violations.
//!
//! The base fixture is checkable by hand (I, A, D in per-mille):
//!
//! | file        | types            | Ca (from)          | Ce (to)          | I    | A    | D    | zone          |
//! |-------------|------------------|--------------------|------------------|------|------|------|---------------|
//! | api.rs      | trait Store      | core, app, flaky   | -                | 0    | 1000 | 0    | main_sequence |
//! | model.rs    | struct, enum     | core, app, util    | flaky            | 250  | 0    | 750  | pain          |
//! | util.rs     | none             | core, flaky        | model            | 333  | 0    | 667  | pain          |
//! | flaky.rs    | none             | model              | util, api        | 667  | 0    | 333  | main_sequence |
//! | core.rs     | struct Engine    | app                | api, util, model | 750  | 0    | 250  | main_sequence |
//! | app.rs      | none             | -                  | core, model, api | 1000 | 0    | 0    | main_sequence |
//! | lonely.rs   | none             | -                  | -                | -    | 0    | -    | isolated      |
//!
//! The one SDP violation: `model.rs` (I 250) -> `flaky.rs` (I 667), gap 417.
//!
//! Test code that must NOT count by default: `tests/it.rs` (a test-role file
//! calling `api.rs`), a test-role fn in `core.rs` calling `flaky.rs`, and a
//! test-role trait in `util.rs`. An ambiguous `app.rs -> lonely.rs` call is
//! tallied in `skipped_unresolved_edges` and keeps `lonely.rs` isolated.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::{Path, PathBuf};

use aletheia_egregore::{
    CallResolution, EdgeLabel, GraphRecord, NodeKind, SourceSpan, SymbolRole,
    ir::{Graph, stable_id},
    query::{
        RepositoryIndex, STABILITY_DISCLAIMER, Stability, StabilityError, StabilityOptions,
        StabilitySort, stability_files,
    },
};
use assert_cmd::Command;

const fn span() -> SourceSpan {
    SourceSpan {
        start_byte: 0,
        end_byte: 50,
        start_line: 1,
        end_line: 5,
        start_column: None,
        end_column: None,
    }
}

fn file_id(path: &str) -> String {
    stable_id(&["node", "File", path])
}

fn file(graph: &mut Graph, repo_id: &str, path: &str, role: Option<SymbolRole>) {
    let mut node = GraphRecord::syntax_node(
        file_id(path),
        NodeKind::File,
        path.to_owned(),
        span(),
        path.rsplit('/').next().unwrap_or(path).to_owned(),
        "rust",
        format!("Source file {path}"),
    );
    if let Some(role) = role {
        node = node.with_role(role);
    }
    graph.push(node);
    graph.push(GraphRecord::edge(
        EdgeLabel::Contains,
        repo_id.to_owned(),
        file_id(path),
        None,
        format!("repo contains {path}"),
    ));
}

fn symbol(
    graph: &mut Graph,
    path: &str,
    kind: &str,
    name: &str,
    role: Option<SymbolRole>,
) -> String {
    let id = stable_id(&["node", "Symbol", path, kind, name]);
    let mut node = GraphRecord::symbol(
        id.clone(),
        kind,
        path.to_owned(),
        span(),
        name.to_owned(),
        format!("{kind} {name} in {path}"),
    );
    if let Some(role) = role {
        node = node.with_role(role);
    }
    graph.push(node);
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
        format!("{} edge {from} -> {to}", label.as_str()),
    )
}

fn seed() -> Graph {
    let mut g = Graph::new();
    let repo_id = stable_id(&["node", "Repository", "repo-st"]);
    g.push(GraphRecord::node(
        repo_id.clone(),
        NodeKind::Repository,
        None,
        None,
        Some("repo-st".to_owned()),
        "Repository repo-st".to_owned(),
    ));
    for path in [
        "src/api.rs",
        "src/model.rs",
        "src/util.rs",
        "src/flaky.rs",
        "src/core.rs",
        "src/app.rs",
        "src/lonely.rs",
    ] {
        file(&mut g, &repo_id, path, None);
    }
    file(&mut g, &repo_id, "tests/it.rs", Some(SymbolRole::Test));

    let store = symbol(&mut g, "src/api.rs", "trait", "Store", None);
    let row = symbol(&mut g, "src/model.rs", "struct", "Row", None);
    symbol(&mut g, "src/model.rs", "enum", "Kind", None);
    let row_new = symbol(&mut g, "src/model.rs", "method", "Row::new", None);
    let fmt = symbol(&mut g, "src/util.rs", "function", "fmt", None);
    symbol(
        &mut g,
        "src/util.rs",
        "trait",
        "MockTrait",
        Some(SymbolRole::Test),
    );
    let shiny = symbol(&mut g, "src/flaky.rs", "function", "shiny", None);
    let engine = symbol(&mut g, "src/core.rs", "struct", "Engine", None);
    let run = symbol(&mut g, "src/core.rs", "function", "run", None);
    let core_test = symbol(
        &mut g,
        "src/core.rs",
        "test",
        "tests::pokes_flaky",
        Some(SymbolRole::Test),
    );
    let main = symbol(&mut g, "src/app.rs", "function", "main", None);
    let alone = symbol(&mut g, "src/lonely.rs", "function", "alone", None);
    let it = symbol(
        &mut g,
        "tests/it.rs",
        "test",
        "uses_store",
        Some(SymbolRole::Test),
    );

    // core -> api, util, model
    g.push(edge(EdgeLabel::Implements, &engine, &store));
    g.push(edge(EdgeLabel::Calls, &run, &fmt));
    g.push(edge(EdgeLabel::Constructs, &run, &row));
    g.push(edge(EdgeLabel::Calls, &run, &row_new));
    // app -> core, model, api (the api link is a file-level import)
    g.push(edge(EdgeLabel::Calls, &main, &run));
    g.push(edge(EdgeLabel::References, &main, &row));
    g.push(edge(
        EdgeLabel::Imports,
        &file_id("src/app.rs"),
        &file_id("src/api.rs"),
    ));
    // util -> model
    g.push(edge(EdgeLabel::References, &fmt, &row));
    // flaky -> util, api
    g.push(edge(EdgeLabel::Calls, &shiny, &fmt));
    g.push(edge(EdgeLabel::References, &shiny, &store));
    // model -> flaky: the SDP violation.
    g.push(edge(EdgeLabel::Calls, &row_new, &shiny));
    // Intra-file: never counts.
    g.push(edge(EdgeLabel::References, &row_new, &row));
    // Test code: excluded by default.
    g.push(edge(EdgeLabel::Calls, &it, &store));
    g.push(edge(EdgeLabel::Calls, &core_test, &shiny));
    // A guessed target: disclosed, never counted.
    g.push(edge(EdgeLabel::Calls, &main, &alone).with_resolution(CallResolution::Ambiguous));
    g
}

const fn opts(by: StabilitySort) -> StabilityOptions<'static> {
    StabilityOptions {
        repo_scope: None,
        by,
        limit: 20,
        violations_limit: 20,
        zone_distance_permille: 500,
        include_tests: false,
    }
}

fn run_with(records: &[GraphRecord], options: &StabilityOptions<'_>) -> Stability {
    let index = RepositoryIndex::build(records);
    stability_files(records, &index, options).expect("files in scope")
}

fn run(by: StabilitySort) -> Stability {
    run_with(seed().records(), &opts(by))
}

fn paths(answer: &Stability) -> Vec<&str> {
    answer
        .files
        .iter()
        .map(|r| r.repo_relative_path.as_str())
        .collect()
}

fn row<'a>(answer: &'a Stability, path: &str) -> &'a aletheia_egregore::query::StabilityRow {
    answer
        .files
        .iter()
        .find(|r| r.repo_relative_path == path)
        .unwrap_or_else(|| panic!("{path} missing: {answer:?}"))
}

/// One row as `path ca ce I abstract/concrete A basis D zone sdp`.
fn summary(r: &aletheia_egregore::query::StabilityRow) -> String {
    let opt = |v: Option<u32>| v.map_or_else(|| "-".to_owned(), |v| v.to_string());
    format!(
        "{} ca={} ce={} I={} types={}/{} A={} {} D={} {} sdp={}",
        r.repo_relative_path,
        r.fan_in_files,
        r.fan_out_files,
        opt(r.instability_permille),
        r.abstract_types,
        r.concrete_types,
        r.abstractness_permille,
        r.abstractness_basis,
        opt(r.distance_permille),
        r.zone,
        r.sdp_violation_count,
    )
}

#[test]
fn metrics_match_the_hand_computed_table() {
    let answer = run(StabilitySort::Distance);
    let expected = [
        "src/api.rs ca=3 ce=0 I=0 types=1/0 A=1000 types D=0 main_sequence sdp=0",
        "src/model.rs ca=3 ce=1 I=250 types=0/2 A=0 types D=750 pain sdp=1",
        "src/util.rs ca=2 ce=1 I=333 types=0/0 A=0 no_types D=667 pain sdp=0",
        "src/flaky.rs ca=1 ce=2 I=667 types=0/0 A=0 no_types D=333 main_sequence sdp=0",
        "src/core.rs ca=1 ce=3 I=750 types=0/1 A=0 types D=250 main_sequence sdp=0",
        "src/app.rs ca=0 ce=3 I=1000 types=0/0 A=0 no_types D=0 main_sequence sdp=0",
        "src/lonely.rs ca=0 ce=0 I=- types=0/0 A=0 no_types D=- isolated sdp=0",
    ];
    for line in expected {
        let path = line.split(' ').next().unwrap_or_default();
        assert_eq!(summary(row(&answer, path)), line);
    }
    assert_eq!(answer.total_file_count, 7);
    assert_eq!(answer.excluded_test_files, 1);
    assert_eq!(answer.skipped_unresolved_edges, 1);
    assert_eq!(answer.zone_counts.pain, 2);
    assert_eq!(answer.zone_counts.main_sequence, 4);
    assert_eq!(answer.zone_counts.isolated, 1);
    assert_eq!(answer.zone_counts.uselessness, 0);
    assert_eq!(answer.disclaimer, STABILITY_DISCLAIMER);
}

#[test]
fn the_one_sdp_violation_is_stable_model_leaning_on_flaky() {
    let answer = run(StabilitySort::Distance);
    assert_eq!(answer.sdp_violation_total, 1, "{:?}", answer.sdp_violations);
    let v = &answer.sdp_violations[0];
    assert_eq!(
        (
            v.from_path.as_str(),
            v.from_instability_permille,
            v.to_path.as_str(),
            v.to_instability_permille,
            v.gap_permille,
            v.edges
        ),
        ("src/model.rs", 250, "src/flaky.rs", 667, 417, 1)
    );
    assert!(!answer.sdp_violations_truncated);
}

#[test]
fn every_sort_key_orders_by_its_own_measure() {
    assert_eq!(
        paths(&run(StabilitySort::Distance)),
        [
            "src/model.rs",
            "src/util.rs",
            "src/flaky.rs",
            "src/core.rs",
            // D ties at 0: more dependents first.
            "src/api.rs",
            "src/app.rs",
            // No distance: last.
            "src/lonely.rs",
        ]
    );
    let by_i = run(StabilitySort::Instability);
    assert_eq!(by_i.ranking_order, "ascending");
    assert_eq!(
        paths(&by_i),
        [
            "src/api.rs",
            "src/model.rs",
            "src/util.rs",
            "src/flaky.rs",
            "src/core.rs",
            "src/app.rs",
            "src/lonely.rs",
        ]
    );
    // Ca ties at 3: path ascending.
    assert_eq!(
        &paths(&run(StabilitySort::FanIn))[..2],
        ["src/api.rs", "src/model.rs"]
    );
    let by_fan_out = run(StabilitySort::FanOut);
    let by_out = paths(&by_fan_out);
    // Ce ties at 3: more dependents first.
    assert_eq!(&by_out[..2], ["src/core.rs", "src/app.rs"]);
    assert_eq!(paths(&run(StabilitySort::SdpViolations))[0], "src/model.rs");
    for (position, r) in run(StabilitySort::Distance).files.iter().enumerate() {
        assert_eq!(r.rank, position + 1);
    }
}

#[test]
fn include_tests_counts_test_files_edges_and_types() {
    let records = seed().records().to_vec();
    let mut options = opts(StabilitySort::Distance);
    options.include_tests = true;
    let answer = run_with(&records, &options);
    assert_eq!(answer.excluded_test_files, 0);
    assert_eq!(answer.total_file_count, 8);
    // tests/it.rs now depends on api.rs.
    assert_eq!(row(&answer, "src/api.rs").fan_in_files, 4);
    // The test fn in core.rs now links core -> flaky.
    assert_eq!(row(&answer, "src/core.rs").fan_out_files, 4);
    assert_eq!(row(&answer, "src/flaky.rs").fan_in_files, 2);
    // The test-role trait in util.rs now counts as an abstract type.
    let util = row(&answer, "src/util.rs");
    assert_eq!((util.abstract_types, util.abstractness_permille), (1, 1000));
}

#[test]
fn limits_truncate_after_ordering_and_say_so() {
    let records = seed().records().to_vec();
    let mut options = opts(StabilitySort::Distance);
    options.limit = 2;
    options.violations_limit = 0;
    let answer = run_with(&records, &options);
    assert_eq!(paths(&answer), ["src/model.rs", "src/util.rs"]);
    assert!(answer.truncated);
    assert_eq!(answer.total_file_count, 7);
    // Zone counts cover every measured file, not only returned rows.
    assert_eq!(answer.zone_counts.main_sequence, 4);
    assert!(answer.sdp_violations.is_empty());
    assert_eq!(answer.sdp_violation_total, 1);
    assert!(answer.sdp_violations_truncated);
}

#[test]
fn zone_threshold_moves_files_between_zones() {
    let records = seed().records().to_vec();
    let mut options = opts(StabilitySort::Distance);
    options.zone_distance_permille = 700;
    let answer = run_with(&records, &options);
    assert_eq!(row(&answer, "src/model.rs").zone, "pain");
    assert_eq!(row(&answer, "src/util.rs").zone, "main_sequence");
    assert_eq!(answer.zone_distance_permille, 700);
}

#[test]
fn answer_is_independent_of_record_order() {
    let forward = seed().records().to_vec();
    let mut reversed = forward.clone();
    reversed.reverse();
    assert_eq!(
        run_with(&forward, &opts(StabilitySort::Distance)),
        run_with(&reversed, &opts(StabilitySort::Distance))
    );
}

#[test]
fn tombstoned_edge_drops_out() {
    let mut graph = seed();
    let row_new = stable_id(&["node", "Symbol", "src/model.rs", "method", "Row::new"]);
    let shiny = stable_id(&["node", "Symbol", "src/flaky.rs", "function", "shiny"]);
    let violating = edge(EdgeLabel::Calls, &row_new, &shiny);
    graph.push(GraphRecord::Tombstone {
        id: format!("tomb:{}", violating.id()),
        schema_version: 1,
        deleted_id: violating.id().to_owned(),
        summary: "gone".to_owned(),
        producer: None,
    });
    let answer = run_with(graph.records(), &opts(StabilitySort::Distance));
    assert_eq!(answer.sdp_violation_total, 0);
    assert_eq!(row(&answer, "src/model.rs").instability_permille, Some(0));
}

#[test]
fn no_file_in_scope_is_typed_no_match() {
    let records: Vec<GraphRecord> = Vec::new();
    let index = RepositoryIndex::build(&records);
    let err = stability_files(&records, &index, &opts(StabilitySort::Distance)).unwrap_err();
    assert_eq!(err, StabilityError::NoMatch);
    assert_eq!((err.code(), err.exit_code()), ("no_match", 2));
}

// ── CLI ──────────────────────────────────────────────────────────────────

fn write_graph(graph: &Graph) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.jsonl");
    std::fs::write(&path, graph.to_jsonl().expect("serialize")).expect("write");
    (dir, path)
}

fn cli(path: &Path, extra: &[&str]) -> (i32, String) {
    let out = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(["query", "stability", "--graph"])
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
    let (_t, path) = write_graph(&seed());
    let (code, first) = cli(&path, &[]);
    assert_eq!(code, 0, "{first}");
    let (_, second) = cli(&path, &[]);
    assert_eq!(first, second, "byte-identical across runs");
    assert_eq!(first.lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(first.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["ranking_basis"], "distance");
    assert_eq!(v["files"][0]["repo_relative_path"], "src/model.rs");
    assert_eq!(v["files"][0]["zone"], "pain");
    assert_eq!(v["sdp_violations"][0]["to_path"], "src/flaky.rs");
    assert_eq!(v["corpus_mode"], "single_snapshot");
    // An isolated file carries no instability or distance at all.
    let lonely = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["repo_relative_path"] == "src/lonely.rs")
        .unwrap();
    assert!(lonely.get("instability_permille").is_none());
    assert!(lonely.get("distance_permille").is_none());
}

#[test]
fn cli_text_format_and_sort_flag() {
    let (_t, path) = write_graph(&seed());
    let (code, text) = cli(&path, &["--format", "text", "--by", "sdp-violations"]);
    assert_eq!(code, 0, "{text}");
    let mut lines = text.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("stability: 7 of 7 file(s) by sdp_violations (descending); zones pain=2"),
        "{text}"
    );
    assert!(text.contains("#1 src/model.rs zone=pain D=0.750 I=0.250 A=0.000 ca=3 ce=1"));
    assert!(text.contains("src/lonely.rs zone=isolated D=- I=-"));
    assert!(text.contains("sdp violations: 1 of 1\n"));
    assert!(text.contains("  src/model.rs (I=0.250) -> src/flaky.rs (I=0.667) gap=0.417 edges=1"));
}

#[test]
fn cli_exit_codes_for_bad_bounds_and_no_files() {
    let (_t, path) = write_graph(&seed());
    for bad in [
        &["--limit", "0"][..],
        &["--limit", "501"],
        &["--violations-limit", "501"],
        &["--zone-distance", "0"],
        &["--zone-distance", "1001"],
    ] {
        let (code, stdout) = cli(&path, bad);
        assert_eq!(code, 1, "{bad:?}: {stdout}");
        let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(v["error"]["code"], "invalid_limit", "{bad:?}");
    }
    let (_t2, empty) = write_graph(&Graph::new());
    let (code, stdout) = cli(&empty, &[]);
    assert_eq!(code, 2, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["error"]["code"], "no_match");
}

// ── End to end over a real scan ───────────────────────────────────────────

#[test]
fn real_scan_sees_the_trait_file_as_abstract_and_stable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"stfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub mod api;\npub mod engine;\npub mod app;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/api.rs"),
        "pub trait Store {\n    fn get(&self) -> i32;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/engine.rs"),
        "use crate::api::Store;\n\npub struct Engine;\n\nimpl Store for Engine {\n    fn get(&self) -> i32 {\n        1\n    }\n}\n\npub fn make() -> Engine {\n    Engine\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/app.rs"),
        "use crate::api::Store;\n\npub fn main_value() -> i32 {\n    crate::engine::make().get()\n}\n",
    )
    .unwrap();
    let records = aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-20T00:00:00Z",
        Some("st-real"),
    )
    .expect("scan")
    .into_records();
    let answer = run_with(&records, &opts(StabilitySort::Instability));
    let api = row(&answer, "src/api.rs");
    assert_eq!(
        (
            api.abstract_types,
            api.concrete_types,
            api.abstractness_permille
        ),
        (1, 0, 1000),
        "{api:?}"
    );
    assert!(
        api.fan_in_files >= 2,
        "engine and app import Store: {api:?}"
    );
    assert_eq!(api.fan_out_files, 0, "{api:?}");
    assert_eq!(api.zone, "main_sequence", "{api:?}");
    let engine = row(&answer, "src/engine.rs");
    assert_eq!(engine.concrete_types, 1, "{engine:?}");
    assert!(
        engine.fan_out_files >= 1,
        "engine depends on api: {engine:?}"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn cli_data_dir_matches_graph_answer() {
    let (temp, path) = write_graph(&seed());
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
        .args(["query", "stability", "--data-dir"])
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

/// Codex P2 on #657: a `use` inside an inline `#[cfg(test)] mod tests` mints
/// a file-level `IMPORTS` edge whose source is the production **File**. By
/// default it must not count; a production `use` of the same module must.
#[test]
fn real_scan_drops_a_test_only_inline_import_by_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"sttm\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub mod api;\npub mod prod;\npub mod user;\npub mod facade;\npub mod grouped;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/api.rs"),
        "pub trait Store {\n    fn get(&self) -> i32;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/prod.rs"),
        "pub fn work() -> i32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    use crate::api::Store;\n\n    #[test]\n    fn t() {\n        let _ = super::work();\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/user.rs"),
        "use crate::api::Store;\n\npub fn read(s: &dyn Store) -> i32 {\n    s.get()\n}\n\n#[cfg(test)]\nmod tests {\n    use crate::api::Store;\n}\n",
    )
    .unwrap();
    // Codex P2 on #657: a production `pub use` re-export plus a test `use`
    // of the same path is production coupling.
    std::fs::write(
        root.join("src/facade.rs"),
        "pub use crate::api::Store;\n\n#[cfg(test)]\nmod tests {\n    use crate::api::Store;\n}\n",
    )
    .unwrap();
    // Round 3: a production group import of the same module.
    std::fs::write(
        root.join("src/grouped.rs"),
        "use crate::api::{Store};\n\npub fn read(s: &dyn Store) -> i32 {\n    s.get()\n}\n\n#[cfg(test)]\nmod tests {\n    use crate::api::Store;\n}\n",
    )
    .unwrap();
    let records = aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-20T00:00:00Z",
        Some("st-tm"),
    )
    .expect("scan")
    .into_records();

    let answer = run_with(&records, &opts(StabilitySort::Distance));
    let prod = row(&answer, "src/prod.rs");
    assert_eq!(prod.fan_out_files, 0, "test-only import counted: {prod:?}");
    let user = row(&answer, "src/user.rs");
    assert!(
        user.fan_out_files >= 1,
        "production import dropped: {user:?}"
    );
    let facade = row(&answer, "src/facade.rs");
    assert_eq!(facade.fan_out_files, 1, "re-export dropped: {facade:?}");
    let grouped = row(&answer, "src/grouped.rs");
    assert!(
        grouped.fan_out_files >= 1,
        "group import dropped: {grouped:?}"
    );
    assert_eq!(answer.test_only_import_edges, 1, "{answer:?}");

    let mut with_tests = opts(StabilitySort::Distance);
    with_tests.include_tests = true;
    let answer = run_with(&records, &with_tests);
    assert_eq!(row(&answer, "src/prod.rs").fan_out_files, 1);
    assert_eq!(answer.test_only_import_edges, 0);
}

fn scan_fixture(files: &[(&str, &str)]) -> Vec<GraphRecord> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"stscope\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for (path, source) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-20T00:00:00Z",
        Some("st-scope"),
    )
    .expect("scan")
    .into_records()
}

/// Issue #659: `#[path]` gives `src/api.rs` the module name `implementation`,
/// and an unrelated inline `api` module takes the name its file name suggests.
/// Only the resolver knows which of the two a `use` line names.
#[test]
fn renamed_module_keeps_its_production_import() {
    let records = scan_fixture(&[
        (
            "src/lib.rs",
            "#[path = \"api.rs\"]\npub mod implementation;\npub mod api {\n    pub struct Mock;\n}\npub mod facade;\n",
        ),
        ("src/api.rs", "pub struct Store;\n"),
        (
            "src/facade.rs",
            "pub use crate::implementation::Store;\n\n#[cfg(test)]\nmod tests {\n    use crate::api::Mock;\n}\n",
        ),
    ]);
    let answer = run_with(&records, &opts(StabilitySort::Distance));
    let facade = row(&answer, "src/facade.rs");
    assert_eq!(facade.fan_out_files, 1, "production import dropped");
    assert_eq!(row(&answer, "src/api.rs").fan_in_files, 1);
    // The test-only import of the inline module in `src/lib.rs`.
    assert_eq!(answer.test_only_import_edges, 1, "{answer:?}");
}

/// Test imports the file-name heuristic could not attribute: a crate-root
/// group, another workspace-style crate root (`stscope::…` from a binary), and
/// a `use` line gated on its own.
#[test]
fn every_resolved_test_only_import_is_left_out() {
    let records = scan_fixture(&[
        ("src/lib.rs", "pub mod api;\npub mod gated;\n"),
        ("src/api.rs", "pub struct Store;\n"),
        ("src/gated.rs", "#[cfg(test)]\nuse crate::api::Store;\n"),
        (
            "src/bin/tool.rs",
            "fn main() {}\n\n#[cfg(test)]\nmod tests {\n    use stscope::api::Store;\n}\n",
        ),
    ]);
    let answer = run_with(&records, &opts(StabilitySort::Distance));
    assert_eq!(row(&answer, "src/gated.rs").fan_out_files, 0);
    assert_eq!(row(&answer, "src/bin/tool.rs").fan_out_files, 0);
    assert_eq!(answer.test_only_import_edges, 2, "{answer:?}");
}

/// Codex P2 on #705: a braced or relative production import beside a direct
/// test import is still a production dependency.
#[test]
fn grouped_and_relative_production_imports_keep_the_dependency() {
    let test_use = "#[cfg(test)]\nmod tests {\n    use crate::api::Store;\n}\n";
    let grouped = format!("use crate::{{api::Store}};\n{test_use}");
    let relative = format!("use super::api::Store;\n{test_use}");
    let records = scan_fixture(&[
        (
            "src/lib.rs",
            "pub mod api;\npub mod grouped;\npub mod relative;\n",
        ),
        ("src/api.rs", "pub struct Store;\n"),
        ("src/grouped.rs", &grouped),
        ("src/relative.rs", &relative),
    ]);
    let answer = run_with(&records, &opts(StabilitySort::Distance));
    assert_eq!(row(&answer, "src/api.rs").fan_in_files, 2, "{answer:?}");
    assert_eq!(answer.test_only_import_edges, 0);
}

/// A graph written before issue #659 has no scope on its edges: unknown is
/// never read as test-only.
#[test]
fn import_edge_without_a_scope_always_counts() {
    let mut records = scan_fixture(&[
        ("src/lib.rs", "pub mod api;\npub mod gated;\n"),
        ("src/api.rs", "pub struct Store;\n"),
        (
            "src/gated.rs",
            "#[cfg(test)]\nmod tests {\n    use crate::api::Store;\n}\n",
        ),
    ]);
    for record in &mut records {
        if let GraphRecord::Edge { import_scope, .. } = record {
            *import_scope = None;
        }
    }
    let answer = run_with(&records, &opts(StabilitySort::Distance));
    assert_eq!(row(&answer, "src/gated.rs").fan_out_files, 1);
    assert_eq!(answer.test_only_import_edges, 0);
}
