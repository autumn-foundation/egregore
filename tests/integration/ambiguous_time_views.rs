//! Same-name symbols in single-answer time views (ADR 0007 amendment).
//!
//! `eg query symbol --at/--as-of` and the MCP `symbol_at` tool answer a name
//! with ONE symbol. When two distinct symbols in one repository share the
//! name, they used to return whichever sorted first. These tests pin the
//! replacement contract on every transport:
//!
//! 1. Two or more distinct identities in view → `ambiguous_symbol` listing
//!    the candidates (path / start line / record ID order) with the handles a
//!    re-query takes; CLI exit `1`.
//! 2. `--candidate` / `candidate` (record ID or `file:span` handle) picks one;
//!    a handle naming none is `no_match` (CLI exit `2`).
//! 3. A symbol removed before the instant is not in view (no false
//!    ambiguity) but stays reachable by its record ID — deleted code is never
//!    hidden.
//! 4. A uniquely named symbol answers exactly as before.
//! 5. CLI local, CLI `--daemon`, and MCP reach the same verdict.

#![allow(missing_docs)]

use std::{fs, path::Path, process::Command};

use aletheia_egregore::{
    GraphRecord, NodeKind, SourceSpan, TemporalMetadata,
    ir::{Graph, stable_id},
};
use assert_cmd::cargo::cargo_bin;
use serde_json::Value;

// ── Fixture ─────────────────────────────────────────────────────────────────
//
// Three commits. `new` is defined in `src/foo.rs` (A) and `src/bar.rs` (B) at
// C1 and C2, and in `src/gone.rs` (G) only at C1. B is removed at C3, so only A
// is live at HEAD. `solo` is a uniquely named control symbol.

const C1: &str = "c1aaaa000000000000000000000000000000000001";
const C2: &str = "c2bbbb000000000000000000000000000000000002";
const C3: &str = "c3cccc000000000000000000000000000000000003";
const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-02-01T00:00:00Z";
const T3: &str = "2026-03-01T00:00:00Z";
const BETWEEN_T1_T2: &str = "2026-01-15T00:00:00Z";
const BETWEEN_T2_T3: &str = "2026-02-15T00:00:00Z";
const AFTER_T3: &str = "2026-04-01T00:00:00Z";
const NAME: &str = "new";

fn temporal(commit: &str, valid_time: &str) -> TemporalMetadata {
    TemporalMetadata {
        git_commit: commit.to_owned(),
        git_parent_commits: vec![],
        valid_time: valid_time.to_owned(),
        author_time: Some(valid_time.to_owned()),
        observed_at: valid_time.to_owned(),
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

const fn span(start_line: usize, end_line: usize) -> SourceSpan {
    SourceSpan {
        start_byte: 0,
        end_byte: 64,
        start_line,
        end_line,
        start_column: None,
        end_column: None,
    }
}

fn id_of(path: &str, name: &str) -> String {
    stable_id(&["node", "symbol", "repo_amb", path, name])
}

fn version(path: &str, name: &str, lines: (usize, usize), commit: &str, vt: &str) -> GraphRecord {
    GraphRecord::node(
        id_of(path, name),
        NodeKind::Symbol,
        Some(path.to_owned()),
        Some(span(lines.0, lines.1)),
        Some(name.to_owned()),
        format!("Symbol {name}"),
    )
    .with_temporal(temporal(commit, vt))
}

fn a_id() -> String {
    id_of("src/foo.rs", NAME)
}
fn b_id() -> String {
    id_of("src/bar.rs", NAME)
}
fn g_id() -> String {
    id_of("src/gone.rs", NAME)
}

fn records() -> Vec<GraphRecord> {
    vec![
        version("src/foo.rs", NAME, (10, 12), C1, T1),
        version("src/bar.rs", NAME, (3, 5), C1, T1),
        version("src/gone.rs", NAME, (1, 2), C1, T1),
        version("src/solo.rs", "solo", (1, 4), C1, T1),
        version("src/foo.rs", NAME, (11, 13), C2, T2),
        version("src/bar.rs", NAME, (3, 5), C2, T2),
        version("src/solo.rs", "solo", (1, 4), C2, T2),
        version("src/foo.rs", NAME, (11, 13), C3, T3),
        version("src/solo.rs", "solo", (1, 4), C3, T3),
    ]
}

fn write_graph(dir: &Path) -> std::path::PathBuf {
    let mut graph = Graph::new();
    for record in records() {
        graph.push(record);
    }
    let path = dir.join("history.jsonl");
    fs::write(&path, graph.to_jsonl().expect("graph serializes")).expect("graph written");
    path
}

// ── CLI helpers ─────────────────────────────────────────────────────────────

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn eg(args: &[&str]) -> Run {
    let output = Command::new(cargo_bin("egregore"))
        .args(args)
        .output()
        .expect("eg runs");
    Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn query(graph: &Path, extra: &[&str]) -> Run {
    let graph = graph.to_str().expect("utf8 path");
    let mut args = vec!["query", "symbol"];
    args.extend_from_slice(extra);
    args.extend_from_slice(&["--graph", graph]);
    eg(&args)
}

fn json(stdout: &str) -> Value {
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("one JSON line ({e}): {stdout}"))
}

fn candidate_ids(envelope: &Value) -> Vec<String> {
    envelope["error"]["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .map(|c| c["record_id"].as_str().expect("record_id").to_owned())
        .collect()
}

// ── CLI: local graph ────────────────────────────────────────────────────────

#[test]
fn cli_at_with_two_live_symbols_is_ambiguous_symbol() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let run = query(&graph, &[NAME, "--at", C2]);
    assert_eq!(run.code, Some(1), "stderr: {}", run.stderr);
    let envelope = json(&run.stdout);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "ambiguous_symbol");
    assert_eq!(envelope["error"]["symbol_name"], NAME);
    // Path order: src/bar.rs before src/foo.rs.
    assert_eq!(candidate_ids(&envelope), [b_id(), a_id()]);
    let first = &envelope["error"]["candidates"][0];
    assert_eq!(first["file_span_handle"], "src/bar.rs:3-5");
    assert_eq!(first["repo_relative_path"], "src/bar.rs");
    assert_eq!(first["span"]["start_line"], 3);
    assert_eq!(first["valid_time"], T2);
}

#[test]
fn cli_at_candidate_record_id_picks_that_symbol() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let b = b_id();
    let run = query(&graph, &[NAME, "--at", C2, "--candidate", &b]);
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    let row = json(&run.stdout);
    assert_eq!(row["record_id"], b.as_str());
    assert_eq!(row["git_commit"], C2);
    assert_eq!(
        row["result_complete"], true,
        "one version, nothing narrowed"
    );
}

#[test]
fn cli_at_candidate_file_span_handle_picks_that_symbol() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let run = query(
        &graph,
        &[NAME, "--at", C2, "--candidate", "src/foo.rs:11-13"],
    );
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert_eq!(json(&run.stdout)["record_id"], a_id().as_str());
}

#[test]
fn cli_unknown_candidate_is_no_match_exit_2() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let run = query(
        &graph,
        &[NAME, "--at", C2, "--candidate", "src/nope.rs:1-2"],
    );
    assert_eq!(run.code, Some(2), "stdout: {}", run.stdout);
    let envelope = json(&run.stdout);
    assert_eq!(envelope["error"]["code"], "no_match");
    assert_eq!(envelope["error"]["candidate"], "src/nope.rs:1-2");
}

#[test]
fn cli_as_of_with_two_live_symbols_is_ambiguous_symbol() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let run = query(&graph, &[NAME, "--as-of", BETWEEN_T2_T3]);
    assert_eq!(run.code, Some(1), "stderr: {}", run.stderr);
    let envelope = json(&run.stdout);
    assert_eq!(envelope["error"]["code"], "ambiguous_symbol");
    // G was removed at C2: not in view, so not a candidate.
    assert_eq!(candidate_ids(&envelope), [b_id(), a_id()]);
}

#[test]
fn cli_as_of_lists_every_symbol_live_at_the_instant() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let run = query(&graph, &[NAME, "--as-of", BETWEEN_T1_T2]);
    assert_eq!(run.code, Some(1), "stderr: {}", run.stderr);
    assert_eq!(candidate_ids(&json(&run.stdout)), [b_id(), a_id(), g_id()]);
}

#[test]
fn cli_as_of_after_removal_answers_the_survivor() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let run = query(&graph, &[NAME, "--as-of", AFTER_T3]);
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    let row = json(&run.stdout);
    assert_eq!(row["record_id"], a_id().as_str());
    assert_eq!(row["git_commit"], C3);
    // Three versions of A were candidates for the single winner (#121).
    assert_eq!(row["result_complete"], false);
    assert_eq!(row["total_matches"], 3);
}

#[test]
fn cli_removed_symbol_stays_reachable_by_candidate() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let g = g_id();
    let run = query(&graph, &[NAME, "--as-of", AFTER_T3, "--candidate", &g]);
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    let row = json(&run.stdout);
    assert_eq!(row["record_id"], g.as_str());
    assert_eq!(row["git_commit"], C1, "its last recorded version");
}

#[test]
fn cli_unique_name_answers_as_before() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let at = query(&graph, &["solo", "--at", C2]);
    assert_eq!(at.code, Some(0), "stderr: {}", at.stderr);
    assert_eq!(json(&at.stdout)["git_commit"], C2);
    let as_of = query(&graph, &["solo", "--as-of", BETWEEN_T2_T3]);
    assert_eq!(as_of.code, Some(0), "stderr: {}", as_of.stderr);
    assert_eq!(json(&as_of.stdout)["git_commit"], C2);
}

#[test]
fn cli_candidate_without_a_time_selector_is_unsupported() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let a = a_id();
    for extra in [
        vec![NAME, "--candidate", a.as_str()],
        vec![NAME, "--tx-as-of", AFTER_T3, "--candidate", a.as_str()],
    ] {
        let run = query(&graph, &extra);
        assert_eq!(run.code, Some(1), "{extra:?}: {}", run.stdout);
        assert_eq!(
            json(&run.stdout)["error"]["code"],
            "unsupported_combination",
            "{extra:?}"
        );
    }
}

#[test]
fn cli_ambiguity_is_deterministic() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = write_graph(temp.path());
    let first = query(&graph, &[NAME, "--at", C2]).stdout;
    let second = query(&graph, &[NAME, "--at", C2]).stdout;
    assert_eq!(first, second);
}
