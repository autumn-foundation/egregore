//! End-to-end tests for `eg query blast-radius` and the MCP `blast_radius`
//! tool (ADR 0008).
//!
//! Fixture: `anchor` is called by `caller`, which `test_caller` (a stamped
//! test) calls. `lonely` shares the file with `anchor` and no test reaches
//! it. Task `t-open` names `caller`; `t-done` is closed. Signature `sig:hit`
//! resolves to `caller`; `sig:amb` names the anchor only ambiguously.

#![cfg(feature = "embedded-aletheiadb")]
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use aletheia_egregore::{
    GraphRecord,
    mcp::{tool_blast_radius_from_records, tool_freshness_stamp},
    mcp_contract::{error_schema, response_schema},
};
use assert_cmd::Command as CargoCommand;
use serde_json::{Value, json};

fn eg() -> CargoCommand {
    CargoCommand::cargo_bin("eg").expect("eg binary builds")
}

fn node(id: &str, kind: &str, extra: &Value) -> String {
    let mut v = json!({
        "record_type": "node",
        "id": id,
        "kind": kind,
        "schema_version": 1,
        "summary": format!("{kind} {id}"),
    });
    for (k, val) in extra.as_object().expect("extra is an object") {
        v[k] = val.clone();
    }
    v.to_string()
}

fn symbol(id: &str, name: &str, path: &str, role: &str) -> String {
    node(
        id,
        "Symbol",
        &json!({
            "name": name,
            "repo_relative_path": path,
            "role": role,
            "span": {"start_byte": 0, "end_byte": 10, "start_line": 1, "end_line": 3},
        }),
    )
}

fn task(id: &str, status: &str) -> String {
    node(
        id,
        "Task",
        &json!({
            "title": format!("Task {id}"),
            "status": status,
            "transaction_time": "2026-12-07T00:00:00Z",
        }),
    )
}

fn edge(id: &str, label: &str, source: &str, target: &str, extra: &Value) -> String {
    let mut v = json!({
        "record_type": "edge",
        "id": id,
        "schema_version": 1,
        "label": label,
        "source": source,
        "target": target,
        "summary": format!("{label} {source} -> {target}"),
    });
    for (k, val) in extra.as_object().expect("extra is an object") {
        v[k] = val.clone();
    }
    v.to_string()
}

fn fixture_lines() -> Vec<String> {
    let none = json!({});
    let resolved = json!({"resolution": "resolved"});
    vec![
        node(
            "file:lib",
            "File",
            &json!({"repo_relative_path": "src/lib.rs"}),
        ),
        symbol("sym:anchor", "anchor", "src/lib.rs", "production"),
        symbol("sym:lonely", "lonely", "src/lib.rs", "production"),
        symbol("sym:caller", "caller", "src/app.rs", "production"),
        symbol("sym:test_caller", "test_caller", "tests/app.rs", "test"),
        edge("e:def-anchor", "DEFINES", "file:lib", "sym:anchor", &none),
        edge("e:def-lonely", "DEFINES", "file:lib", "sym:lonely", &none),
        edge("e:call-1", "CALLS", "sym:caller", "sym:anchor", &resolved),
        edge(
            "e:call-2",
            "CALLS",
            "sym:test_caller",
            "sym:caller",
            &resolved,
        ),
        task("task:t-open", "open"),
        task("task:t-done", "closed_completed"),
        edge(
            "e:t1",
            "MENTIONS_SYMBOL",
            "task:t-open",
            "sym:caller",
            &none,
        ),
        edge(
            "e:t2",
            "MENTIONS_SYMBOL",
            "task:t-done",
            "sym:anchor",
            &none,
        ),
        node("sig:hit", "ErrorSignature", &json!({"schema_version": 3})),
        node("sig:amb", "ErrorSignature", &json!({"schema_version": 3})),
        edge(
            "e:f1",
            "FRAME_RESOLVES_TO",
            "sig:hit",
            "sym:caller",
            &json!({"frame_resolution": "resolved", "frame_index": 0, "schema_version": 3}),
        ),
        edge(
            "e:f2",
            "FRAME_RESOLVES_TO",
            "sig:amb",
            "sym:anchor",
            &json!({"frame_resolution": "ambiguous", "frame_index": 0, "schema_version": 3}),
        ),
    ]
}

fn fixture_records() -> Vec<GraphRecord> {
    fixture_lines()
        .iter()
        .map(|l| serde_json::from_str(l).expect("valid fixture line"))
        .collect()
}

fn write_graph() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("graph.jsonl");
    fs::write(&path, fixture_lines().join("\n") + "\n").expect("write graph");
    (dir, path)
}

fn run(args: &[&str]) -> (Value, Option<i32>, Vec<u8>) {
    let output = eg().args(args).output().expect("eg runs");
    let payload: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is one JSON value ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (payload, output.status.code(), output.stdout)
}

fn ids(rows: &Value) -> Vec<String> {
    rows.as_array()
        .expect("array")
        .iter()
        .filter_map(|r| r["record_id"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn symbol_handle_returns_every_section() {
    let (_dir, graph) = write_graph();
    let (payload, code, _) = run(&[
        "query",
        "blast-radius",
        "anchor",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(code, Some(0), "{payload}");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["target_type"], "symbol");
    assert_eq!(ids(&payload["anchors"]), ["sym:anchor"]);
    assert!(ids(&payload["code"]["direct_callers"]).contains(&"sym:caller".to_owned()));
    let covering = &payload["tests"]["covering"];
    assert_eq!(ids(covering), ["sym:test_caller"]);
    assert_eq!(covering[0]["hop"], 2);
    assert_eq!(payload["project"]["status"], "available");
    let tasks: Vec<&str> = payload["project"]["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .filter_map(|t| t["task"]["record_id"].as_str())
        .collect();
    assert_eq!(tasks, ["task:t-open"], "{}", payload["project"]);
    assert_eq!(ids(&payload["runtime"]), ["sig:hit"]);
    assert_eq!(payload["runtime"][0]["trust_class"], "runtime_observation");
    assert!(
        payload["disclaimer"]
            .as_str()
            .is_some_and(|d| !d.is_empty())
    );
}

#[test]
fn file_handle_names_untested_symbols() {
    let (_dir, graph) = write_graph();
    let (payload, code, _) = run(&[
        "query",
        "blast-radius",
        "src/lib.rs",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(code, Some(0), "{payload}");
    assert_eq!(payload["target_type"], "file");
    assert!(
        ids(&payload["tests"]["untested_symbols"]).contains(&"sym:lonely".to_owned()),
        "{}",
        payload["tests"]
    );
}

#[test]
fn output_is_byte_identical_across_runs() {
    let (_dir, graph) = write_graph();
    let args = [
        "query",
        "blast-radius",
        "anchor",
        "--graph",
        graph.to_str().expect("utf-8"),
    ];
    let (_, _, a) = run(&args);
    let (_, _, b) = run(&args);
    assert_eq!(a, b);
}

#[test]
fn unknown_handle_exits_two() {
    let (_dir, graph) = write_graph();
    let (payload, code, _) = run(&[
        "query",
        "blast-radius",
        "no_such_symbol",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(code, Some(2), "{payload}");
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["code"], "no_match");
}

#[test]
fn handle_and_range_together_exit_one() {
    let (_dir, graph) = write_graph();
    let (payload, code, _) = run(&[
        "query",
        "blast-radius",
        "anchor",
        "--range",
        "a..b",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(code, Some(1));
    assert_eq!(payload["error"]["code"], "unsupported_combination");
}

#[test]
fn malformed_range_exits_one() {
    let (_dir, graph) = write_graph();
    let (payload, code, _) = run(&[
        "query",
        "blast-radius",
        "--range",
        "just-one",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(code, Some(1));
    assert_eq!(payload["error"]["code"], "malformed_range");
}

// ── Range mode over a real scan-history graph ──────────────────────────────

fn git<const N: usize>(repo: &Path, args: [&str; N]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-12-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-12-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn commit(repo: &Path, message: &str) -> String {
    git(repo, ["add", "."]);
    git(repo, ["commit", "-q", "-m", message]);
    git(repo, ["rev-parse", "HEAD"])
}

#[test]
fn range_anchors_on_the_changed_symbol_and_reaches_its_caller() {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    git(&repo, ["init", "-q"]);
    git(&repo, ["config", "user.email", "blast@example.invalid"]);
    git(&repo, ["config", "user.name", "Blast Test"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn leaf() -> u32 { 1 }\n\npub fn user() -> u32 { leaf() + 1 }\n",
    )
    .expect("write lib");
    let base = commit(&repo, "seed");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn leaf() -> u32 { 2 }\n\npub fn user() -> u32 { leaf() + 1 }\n",
    )
    .expect("write lib");
    let head = commit(&repo, "change leaf");

    let graph = dir.path().join("history.jsonl");
    eg().args([
        "scan-history",
        repo.to_str().expect("utf-8"),
        "--out",
        graph.to_str().expect("utf-8"),
        "--no-index",
    ])
    .assert()
    .success();

    let range = format!("{base}..{head}");
    let (payload, code, _) = run(&[
        "query",
        "blast-radius",
        "--range",
        &range,
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(code, Some(0), "{payload}");
    assert_eq!(payload["target_type"], "range");
    let anchor_names: Vec<&str> = payload["anchors"]
        .as_array()
        .expect("anchors")
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert!(anchor_names.contains(&"leaf"), "anchors: {anchor_names:?}");
    let callers: Vec<&str> = payload["code"]["direct_callers"]
        .as_array()
        .expect("callers")
        .iter()
        .filter_map(|r| r["name"].as_str())
        .collect();
    assert!(callers.contains(&"user"), "callers: {callers:?}");
    assert_eq!(payload["range"]["commit_count"], 1);
}

// ── MCP tool contract ──────────────────────────────────────────────────────

fn assert_valid(schema: &Value, instance: &Value) {
    let validator = jsonschema::validator_for(schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{instance}");
}

#[test]
fn mcp_success_conforms_to_published_schema() {
    let records = fixture_records();
    let mut payload = tool_blast_radius_from_records(&records, Some("anchor"), None, None, None);
    payload["freshness"] = tool_freshness_stamp(&records, Path::new("."), None);
    let schema = response_schema("blast_radius").expect("schema registered");
    assert_valid(&schema, &payload);
}

#[test]
fn mcp_matches_the_cli_answer() {
    let (_dir, graph) = write_graph();
    let (cli, _, _) = run(&[
        "query",
        "blast-radius",
        "anchor",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    let records = fixture_records();
    let mcp = tool_blast_radius_from_records(&records, Some("anchor"), None, None, None);
    assert_eq!(cli, mcp);
}

#[test]
fn mcp_errors_conform_to_the_error_envelope() {
    let records = fixture_records();
    for payload in [
        tool_blast_radius_from_records(&records, None, None, None, None),
        tool_blast_radius_from_records(&records, Some("nope"), None, None, None),
        tool_blast_radius_from_records(&records, Some("anchor"), Some("a..b"), None, None),
        tool_blast_radius_from_records(&records, None, Some("bad"), None, None),
        tool_blast_radius_from_records(&records, Some("anchor"), None, None, Some("no/repo")),
        tool_blast_radius_from_records(&records, None, Some("aaaa..bbbb"), None, None),
    ] {
        assert_eq!(payload["ok"], false, "{payload}");
        assert_valid(&error_schema(), &payload);
    }
}

/// A name that two symbols in one repository share widens the radius to
/// both, as the failure-history resolver does. Only a cross-repository
/// collision is ambiguous.
#[test]
fn shared_name_in_one_repository_anchors_on_both() {
    let mut lines = fixture_lines();
    lines.push(symbol(
        "sym:anchor2",
        "anchor",
        "src/other.rs",
        "production",
    ));
    let records: Vec<GraphRecord> = lines
        .iter()
        .map(|l| serde_json::from_str(l).expect("valid fixture line"))
        .collect();
    let payload = tool_blast_radius_from_records(&records, Some("anchor"), None, None, None);
    assert_eq!(
        ids(&payload["anchors"]),
        ["sym:anchor", "sym:anchor2"],
        "{payload}"
    );
    assert!(ids(&payload["tests"]["untested_symbols"]).contains(&"sym:anchor2".to_owned()));
}

// ── Span rows in the runtime section (ADR spans-in-the-index) ──────────────

fn span_line(hour: &str, line: u32, count: u64, errors: u64, histogram: &Value) -> String {
    json!({
        "format": "span-rollup/1",
        "service": "app",
        "name": format!("work {line}"),
        "code": {"path": "src/lib.rs", "line": line},
        "hour": hour,
        "count": count,
        "errors": errors,
        "p50_us": 4,
        "p95_us": 40,
        "max_us": 900,
        "histogram": {"base_us": 1, "counts": histogram},
    })
    .to_string()
}

#[test]
fn a_span_that_ran_the_anchor_joins_the_runtime_section() {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    git(&repo, ["init", "-q"]);
    git(&repo, ["config", "user.email", "blast@example.invalid"]);
    git(&repo, ["config", "user.name", "Blast Test"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn leaf() -> u32 {\n    1\n}\n\npub fn user() -> u32 {\n    leaf() + 1\n}\n",
    )
    .expect("write lib");
    commit(&repo, "seed");

    let code = dir.path().join("code.jsonl");
    eg().args([
        "scan",
        repo.to_str().expect("utf-8"),
        "--repo-id-override",
        "acme/app",
        "--out",
        code.to_str().expect("utf-8"),
        "--no-index",
    ])
    .assert()
    .success();

    // Line 2 runs `leaf`, line 6 runs `user`. The second hour of line 2 is
    // eight days before the newest hour, so it is outside the window.
    let batch = dir.path().join("spans.jsonl");
    let lines = [
        span_line("2026-12-13T22:00:00Z", 2, 10, 1, &json!([[2, 9], [9, 1]])),
        span_line("2026-12-13T23:00:00Z", 2, 10, 0, &json!([[2, 10]])),
        span_line("2026-12-05T22:00:00Z", 2, 50, 50, &json!([[20, 50]])),
        span_line("2026-12-13T23:00:00Z", 6, 3, 0, &json!([[1, 3]])),
    ];
    fs::write(&batch, lines.join("\n") + "\n").expect("write batch");
    let spans = dir.path().join("spans.graph.jsonl");
    eg().args([
        "import",
        "span-rollups",
        batch.to_str().expect("utf-8"),
        "--repo",
        "acme/app",
        "--out",
        spans.to_str().expect("utf-8"),
    ])
    .assert()
    .success();

    let graph = dir.path().join("graph.jsonl");
    let joined =
        fs::read_to_string(&code).expect("code") + &fs::read_to_string(&spans).expect("spans");
    fs::write(&graph, joined).expect("write graph");

    let (payload, status, first) = run(&[
        "query",
        "blast-radius",
        "leaf",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(status, Some(0), "{payload}");
    let spans: Vec<&Value> = payload["runtime"]
        .as_array()
        .expect("runtime")
        .iter()
        .filter(|row| row["source"] == "span")
        .collect();
    // `user` calls `leaf`, so both spans land in the radius.
    assert_eq!(spans.len(), 2, "{}", payload["runtime"]);
    assert_eq!(payload["counts"]["runtime_spans"], 2);
    let leaf = spans
        .iter()
        .find(|row| row["name"] == "work 2")
        .expect("the span of leaf");
    assert_eq!(leaf["frame_resolution"], "resolved");
    assert_eq!(leaf["basis"], "revision_unpinned");
    assert_eq!(leaf["trust_class"], "runtime_observation");
    let window = &leaf["window"];
    assert_eq!(window["end_hour"], "2026-12-13T23:00:00Z");
    assert_eq!(window["hours"], 168);
    assert_eq!(window["buckets"], 2);
    assert_eq!(window["count"], 20);
    assert_eq!(window["errors"], 1);
    assert_eq!(window["error_rate"], "0.0500");
    // Rank 19 of 20: index 2 holds 19, so the p95 is under 8 us.
    assert_eq!(window["p95_us_at_most"], 8);

    let (_, _, second) = run(&[
        "query",
        "blast-radius",
        "leaf",
        "--graph",
        graph.to_str().expect("utf-8"),
    ]);
    assert_eq!(first, second, "byte-identical across runs");
}
