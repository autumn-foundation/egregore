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

// ── MCP + daemon ────────────────────────────────────────────────────────────

#[cfg(feature = "embedded-aletheiadb")]
mod mcp_and_daemon {
    use super::*;
    use aletheia_egregore::{
        adapters::{EmbeddedAletheiaSink, GraphSink},
        mcp::{SymbolAtSelector, tool_symbol_at_from_records, tool_symbol_at_from_tx_verb_result},
    };
    use serde_json::json;

    fn mcp(selector: SymbolAtSelector<'_>, candidate: Option<&str>) -> Value {
        tool_symbol_at_from_records(&records(), NAME, selector, candidate)
    }

    fn code(payload: &Value) -> &str {
        payload["error"]["code"].as_str().unwrap_or("<ok>")
    }

    #[test]
    fn mcp_commit_with_two_live_symbols_is_ambiguous_symbol() {
        let payload = mcp(SymbolAtSelector::Commit(C2), None);
        assert_eq!(code(&payload), "ambiguous_symbol", "got: {payload}");
        assert_eq!(candidate_ids(&payload), [b_id(), a_id()]);
        assert_eq!(
            payload["error"]["candidates"][1]["file_span_handle"],
            "src/foo.rs:11-13"
        );
    }

    #[test]
    fn mcp_as_of_with_two_live_symbols_is_ambiguous_symbol() {
        let payload = mcp(SymbolAtSelector::AsOf(BETWEEN_T2_T3), None);
        assert_eq!(code(&payload), "ambiguous_symbol", "got: {payload}");
        assert_eq!(candidate_ids(&payload), [b_id(), a_id()]);
    }

    #[test]
    fn mcp_tx_as_of_with_two_live_symbols_is_ambiguous_symbol() {
        let payload = mcp(
            SymbolAtSelector::TxAsOf {
                tx_as_of: BETWEEN_T2_T3,
                valid_time: None,
            },
            None,
        );
        assert_eq!(code(&payload), "ambiguous_symbol", "got: {payload}");
        assert_eq!(candidate_ids(&payload), [b_id(), a_id()]);
    }

    #[test]
    fn mcp_after_removal_answers_the_survivor_on_every_selector() {
        for selector in [
            SymbolAtSelector::Commit(C3),
            SymbolAtSelector::AsOf(AFTER_T3),
            SymbolAtSelector::TxAsOf {
                tx_as_of: AFTER_T3,
                valid_time: None,
            },
        ] {
            let payload = mcp(selector, None);
            assert_eq!(payload["ok"], true, "{selector:?}: {payload}");
            assert_eq!(
                payload["symbol"]["record_id"],
                a_id().as_str(),
                "{selector:?}"
            );
        }
    }

    #[test]
    fn mcp_candidate_picks_one_on_every_selector() {
        let b = b_id();
        for selector in [
            SymbolAtSelector::Commit(C2),
            SymbolAtSelector::AsOf(BETWEEN_T2_T3),
            SymbolAtSelector::TxAsOf {
                tx_as_of: BETWEEN_T2_T3,
                valid_time: None,
            },
        ] {
            let by_id = mcp(selector, Some(&b));
            assert_eq!(by_id["ok"], true, "{selector:?}: {by_id}");
            assert_eq!(by_id["symbol"]["record_id"], b.as_str());
            let by_handle = mcp(selector, Some("src/bar.rs:3-5"));
            assert_eq!(by_handle["symbol"]["record_id"], b.as_str(), "{selector:?}");
        }
    }

    #[test]
    fn mcp_removed_symbol_stays_reachable_by_candidate() {
        let g = g_id();
        let payload = mcp(SymbolAtSelector::AsOf(AFTER_T3), Some(&g));
        assert_eq!(payload["ok"], true, "got: {payload}");
        assert_eq!(payload["symbol"]["record_id"], g.as_str());
        assert_eq!(payload["symbol"]["git_commit"], C1);
    }

    #[test]
    fn mcp_unknown_candidate_is_no_match() {
        let payload = mcp(SymbolAtSelector::Commit(C2), Some("nope"));
        assert_eq!(code(&payload), "no_match");
        assert_eq!(payload["error"]["candidate"], "nope");
    }

    #[test]
    fn mcp_tx_verb_rows_apply_the_same_rule() {
        let row = |id: &str, path: &str| {
            json!({
                "record_id": id, "name": NAME, "kind": "Symbol",
                "repo_relative_path": path, "span": { "start_line": 1, "end_line": 2 },
                "git_commit": C2, "valid_time": T2, "transaction_time": T2,
            })
        };
        let result = json!({ "records": [row("r-b", "src/b.rs"), row("r-a", "src/a.rs")], "diagnostics": [] });
        let ambiguous = tool_symbol_at_from_tx_verb_result(NAME, T2, None, None, &result);
        assert_eq!(code(&ambiguous), "ambiguous_symbol", "got: {ambiguous}");
        assert_eq!(candidate_ids(&ambiguous), ["r-a", "r-b"]);
        let picked = tool_symbol_at_from_tx_verb_result(NAME, T2, None, Some("r-b"), &result);
        assert_eq!(picked["symbol"]["record_id"], "r-b");
    }

    #[test]
    fn mcp_ambiguous_symbol_conforms_to_the_error_schema() {
        let schema = aletheia_egregore::mcp_contract::error_schema();
        let validator = jsonschema::validator_for(&schema).expect("schema compiles");
        let payload = mcp(SymbolAtSelector::Commit(C2), None);
        let errors: Vec<String> = validator
            .iter_errors(&payload)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:?}\n{payload}");
    }

    #[test]
    fn mcp_and_cli_pick_the_same_symbol() {
        let temp = tempfile::tempdir().expect("temp dir");
        let graph = write_graph(temp.path());
        let b = b_id();
        let cli = query(&graph, &[NAME, "--as-of", BETWEEN_T2_T3, "--candidate", &b]);
        assert_eq!(cli.code, Some(0), "stderr: {}", cli.stderr);
        let cli_row = json(&cli.stdout);
        let tool = mcp(SymbolAtSelector::AsOf(BETWEEN_T2_T3), Some(&b));
        for field in [
            "record_id",
            "repo_relative_path",
            "span",
            "git_commit",
            "valid_time",
        ] {
            assert_eq!(tool["symbol"][field], cli_row[field], "{field}");
        }
        // And the same ambiguity verdict without a candidate.
        let cli_amb = json(&query(&graph, &[NAME, "--as-of", BETWEEN_T2_T3]).stdout);
        let tool_amb = mcp(SymbolAtSelector::AsOf(BETWEEN_T2_T3), None);
        assert_eq!(
            cli_amb["error"]["candidates"],
            tool_amb["error"]["candidates"]
        );
    }

    fn seed_store(data_dir: &Path) {
        let mut sink = EmbeddedAletheiaSink::open(data_dir).expect("store opens");
        for record in records() {
            sink.write_record(&record).expect("record writes");
        }
        sink.persist_indexes().expect("indexes persist");
    }

    #[test]
    fn daemon_route_reaches_the_same_verdict() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("egregore-data");
        seed_store(&data_dir);
        let _daemon = crate::mcp_symbol_at::start_daemon(&data_dir);
        let dir = data_dir.to_str().expect("utf8 path");
        let via_daemon = |extra: &[&str]| {
            let mut args = vec!["query", "symbol", NAME, "--data-dir", dir, "--daemon"];
            args.extend_from_slice(extra);
            eg(&args)
        };

        let at = via_daemon(&["--at", C2]);
        assert_eq!(
            at.code,
            Some(1),
            "stdout: {} stderr: {}",
            at.stdout,
            at.stderr
        );
        let envelope = json(&at.stdout);
        assert_eq!(envelope["error"]["code"], "ambiguous_symbol");
        assert_eq!(candidate_ids(&envelope), [b_id(), a_id()]);

        let as_of = via_daemon(&["--as-of", BETWEEN_T2_T3]);
        assert_eq!(
            as_of.code,
            Some(1),
            "stdout: {} stderr: {}",
            as_of.stdout,
            as_of.stderr
        );
        assert_eq!(candidate_ids(&json(&as_of.stdout)), [b_id(), a_id()]);

        let b = b_id();
        let picked = via_daemon(&["--at", C2, "--candidate", &b]);
        assert_eq!(picked.code, Some(0), "stderr: {}", picked.stderr);
        assert_eq!(json(&picked.stdout)["record_id"], b.as_str());

        let survivor = via_daemon(&["--as-of", AFTER_T3]);
        assert_eq!(survivor.code, Some(0), "stderr: {}", survivor.stderr);
        assert_eq!(json(&survivor.stdout)["record_id"], a_id().as_str());
    }
}
