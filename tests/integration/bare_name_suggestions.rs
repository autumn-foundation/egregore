//! Wayfinder: a bare symbol name on a symbol-handle lane.
//!
//! Stored Rust symbol names are module-qualified (`a::leaf`), so the name an
//! agent reads in source (`fn leaf`) resolves to nothing. Before this contract
//! the `no_match` envelope for `leaf` was indistinguishable from the one for a
//! name that exists nowhere, and it named no remedy, on every symbol-handle
//! lane of the "what breaks if I change X" flow.
//!
//! The contract pinned here is additive: the code stays `no_match` and the
//! exit stays `2`, but when live symbols are named `<module path>::<handle>`
//! the envelope also carries a bounded, deterministically ordered
//! `suggestions` list (record ID, qualified name, path, `file:span` handle),
//! the full `suggestions_total`, and a `hint`. A suggestion is never applied
//! for the caller (ADR 0007: never a guess). A name that exists nowhere keeps
//! the envelope it had.
#![allow(missing_docs)]

use std::{fmt::Write as _, fs, path::Path};

use assert_cmd::Command;
use serde_json::Value;

fn eg() -> Command {
    Command::cargo_bin("eg").expect("eg binary should run")
}

/// Writes a three-file crate where `leaf` and `Widget` live in module `a`,
/// `helper` exists in both `a` and `b`, and `top` sits at the crate root.
fn write_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).expect("src dir");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    fs::write(
        root.join("src/lib.rs"),
        "pub mod a;\npub mod b;\n/// Top.\npub fn top() -> u32 { a::helper() + b::helper() }\n",
    )
    .expect("lib.rs");
    fs::write(
        root.join("src/a.rs"),
        "pub fn helper() -> u32 { leaf() }\npub fn leaf() -> u32 { 1 }\npub struct Widget { pub x: u32 }\n",
    )
    .expect("a.rs");
    fs::write(
        root.join("src/b.rs"),
        "pub fn helper() -> u32 { crate::a::leaf() + 2 }\n",
    )
    .expect("b.rs");
}

struct Scanned {
    _temp: tempfile::TempDir,
    graph: String,
}

fn scan_fixture() -> Scanned {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    write_fixture(&repo);
    let graph = temp.path().join("graph.jsonl");
    eg().args(["scan"])
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    Scanned {
        graph: graph.to_string_lossy().into_owned(),
        _temp: temp,
    }
}

/// Every symbol-handle lane of the change-impact flow, with the argument list
/// that puts `handle` in its symbol position.
fn lane_args(lane: &str, handle: &str, graph: &str) -> Vec<String> {
    let mut args = vec!["query".to_owned(), lane.to_owned()];
    if lane == "path" {
        args.push("top".to_owned());
    }
    args.push(handle.to_owned());
    args.push("--graph".to_owned());
    args.push(graph.to_owned());
    args
}

const FUNCTION_LANES: &[&str] = &[
    "context",
    "change-impact",
    "blast-radius",
    "transitive-callers",
    "transitive-callees",
    "deps",
    "tests",
    "diagram",
    "failures",
    "belief-timeline",
    "path",
];

/// Runs a lane and returns `(exit code, stdout, stderr, parsed envelope)`. The
/// envelope is read from whichever stream carries it (belief-timeline writes
/// its error envelopes to stderr; the other lanes to stdout).
fn run(args: &[String]) -> (i32, String, String, Value) {
    let out = eg().args(args).output().expect("run eg");
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let stderr = String::from_utf8(out.stderr).expect("utf8 stderr");
    let body = if stdout.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let envelope: Value = serde_json::from_str(body)
        .unwrap_or_else(|e| panic!("{args:?}: envelope is not one JSON value ({e}): {body}"));
    (out.status.code().unwrap_or(-1), stdout, stderr, envelope)
}

fn suggestion_names(envelope: &Value) -> Vec<String> {
    envelope["error"]["suggestions"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| row["name"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn bare_name_of_a_nested_symbol_suggests_its_qualified_name_on_every_lane() {
    let scanned = scan_fixture();
    for lane in FUNCTION_LANES {
        let (code, _, _, envelope) = run(&lane_args(lane, "leaf", &scanned.graph));
        assert_eq!(code, 2, "{lane}: exit code stays 2: {envelope}");
        assert_eq!(
            envelope["error"]["code"], "no_match",
            "{lane}: code stays no_match: {envelope}"
        );
        assert_eq!(
            suggestion_names(&envelope),
            vec!["a::leaf".to_owned()],
            "{lane}: bare `leaf` suggests `a::leaf`: {envelope}"
        );
        assert_eq!(envelope["error"]["suggestions_total"], 1, "{lane}");
        let row = &envelope["error"]["suggestions"][0];
        assert!(
            row["record_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("codegraph:v")),
            "{lane}: suggestion cites a record ID: {row}"
        );
        assert_eq!(row["repo_relative_path"], "src/a.rs", "{lane}");
        assert_eq!(row["file_span_handle"], "src/a.rs:2-2", "{lane}");
        assert!(
            envelope["error"]["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("module-qualified")),
            "{lane}: hint names the remedy: {envelope}"
        );
    }
}

#[test]
fn a_suggested_name_resolves_on_rerun() {
    let scanned = scan_fixture();
    for lane in FUNCTION_LANES {
        let (_, _, _, envelope) = run(&lane_args(lane, "leaf", &scanned.graph));
        let suggested = envelope["error"]["suggestions"][0]["name"]
            .as_str()
            .expect("a suggestion")
            .to_owned();
        let out = eg()
            .args(lane_args(lane, &suggested, &scanned.graph))
            .output()
            .expect("run eg");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{lane}: re-running with the suggested name answers: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn bare_name_shared_by_two_modules_lists_both_in_stable_order() {
    let scanned = scan_fixture();
    let (code, _, _, envelope) = run(&lane_args("change-impact", "helper", &scanned.graph));
    assert_eq!(code, 2);
    assert_eq!(envelope["error"]["code"], "no_match");
    assert_eq!(
        suggestion_names(&envelope),
        vec!["a::helper".to_owned(), "b::helper".to_owned()]
    );
    assert_eq!(envelope["error"]["suggestions_total"], 2);
}

#[test]
fn bare_type_name_on_who_constructs_suggests_the_qualified_type() {
    let scanned = scan_fixture();
    let args: Vec<String> = [
        "query",
        "who-constructs",
        "Widget",
        "--graph",
        &scanned.graph,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let (code, _, _, envelope) = run(&args);
    assert_eq!(code, 2);
    assert_eq!(envelope["error"]["code"], "no_match");
    assert_eq!(suggestion_names(&envelope), vec!["a::Widget".to_owned()]);
}

#[test]
fn name_that_exists_nowhere_keeps_its_envelope_unchanged() {
    let scanned = scan_fixture();
    for lane in FUNCTION_LANES {
        let (code, _, _, envelope) = run(&lane_args(lane, "nosuch", &scanned.graph));
        assert_eq!(code, 2, "{lane}");
        assert_eq!(envelope["error"]["code"], "no_match", "{lane}");
        let error = envelope["error"].as_object().expect("error object");
        for key in ["suggestions", "suggestions_total", "hint"] {
            assert!(
                !error.contains_key(key),
                "{lane}: a name with no qualified match adds no `{key}`: {envelope}"
            );
        }
    }
}

#[test]
fn qualified_or_canonical_handles_never_get_suggestions() {
    let scanned = scan_fixture();
    // Already qualified, but wrong module: no suffix guessing across modules.
    let (code, _, _, envelope) = run(&lane_args("deps", "c::leaf", &scanned.graph));
    assert_eq!(code, 2);
    assert!(envelope["error"].get("suggestions").is_none(), "{envelope}");
}

#[test]
fn suggestion_envelope_is_byte_identical_across_runs() {
    let scanned = scan_fixture();
    for lane in FUNCTION_LANES {
        let args = lane_args(lane, "helper", &scanned.graph);
        let (_, out1, err1, _) = run(&args);
        let (_, out2, err2, _) = run(&args);
        assert_eq!(out1, out2, "{lane}: stdout deterministic");
        assert_eq!(err1, err2, "{lane}: stderr deterministic");
    }
}

#[test]
fn suggestions_match_with_and_without_the_sidecar_index() {
    let scanned = scanned_with_index();
    let indexed: Vec<_> = FUNCTION_LANES
        .iter()
        .map(|lane| run(&lane_args(lane, "leaf", &scanned.graph)).1)
        .collect();
    let idx = format!("{}.idx", scanned.graph);
    fs::remove_file(&idx).expect("remove sidecar index");
    let cold: Vec<_> = FUNCTION_LANES
        .iter()
        .map(|lane| run(&lane_args(lane, "leaf", &scanned.graph)).1)
        .collect();
    assert_eq!(indexed, cold, "the .idx fast path and the cold read agree");
}

/// A scanned fixture whose graph has a valid `.idx` sidecar (built explicitly
/// so the test does not depend on whether `scan` writes one).
fn scanned_with_index() -> Scanned {
    let scanned = scan_fixture();
    eg().args(["index", &scanned.graph]).assert().success();
    assert!(Path::new(&format!("{}.idx", scanned.graph)).exists());
    scanned
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn mcp_blast_radius_tool_carries_the_same_suggestions() {
    let scanned = scan_fixture();
    let records: Vec<aletheia_egregore::GraphRecord> = fs::read_to_string(&scanned.graph)
        .expect("read graph")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("graph record"))
        .collect();
    let payload = aletheia_egregore::mcp::tool_blast_radius_from_records(
        &records,
        Some("leaf"),
        None,
        None,
        None,
    );
    assert_eq!(payload["error"]["code"], "no_match", "{payload}");
    assert_eq!(suggestion_names(&payload), vec!["a::leaf".to_owned()]);
}

#[test]
fn a_same_named_repository_does_not_hide_suggestions_on_the_index_path() {
    // A repository directory named `leaf` mints a `Repository` node named
    // `leaf`; the by-name closure hits it, yet no symbol is named `leaf`.
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("leaf");
    write_fixture(&repo);
    let graph = temp.path().join("graph.jsonl");
    eg().arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let graph = graph.to_string_lossy().into_owned();
    eg().args(["index", &graph]).assert().success();
    for lane in ["context", "deps"] {
        let (code, _, _, envelope) = run(&lane_args(lane, "leaf", &graph));
        assert_eq!(code, 2, "{lane}");
        assert_eq!(
            suggestion_names(&envelope),
            vec!["a::leaf".to_owned()],
            "{lane}: a same-named non-symbol node keeps the suggestions: {envelope}"
        );
    }
}

#[test]
fn a_tombstoned_same_named_symbol_does_not_hide_suggestions_on_the_index_path() {
    // Append a live `leaf` symbol in another file plus its tombstone: the
    // by-name closure hits the deleted `leaf`, yet the lanes treat it as gone.
    let scanned = scan_fixture();
    let dead_id = "codegraph:v11:".to_owned() + &"d".repeat(64);
    let dead = serde_json::json!({
        "record_type": "node", "id": dead_id, "kind": "Symbol", "schema_version": 11,
        "repo_relative_path": "src/gone.rs", "name": "leaf", "summary": "fn leaf in src/gone.rs",
    });
    let tomb = serde_json::json!({
        "record_type": "tombstone", "id": "codegraph:v11:".to_owned() + &"e".repeat(64),
        "schema_version": 11, "deleted_id": dead_id, "summary": "deleted",
    });
    let mut text = fs::read_to_string(&scanned.graph).expect("graph");
    writeln!(text, "{dead}\n{tomb}").expect("append records");
    fs::write(&scanned.graph, text).expect("rewrite graph");
    eg().args(["index", &scanned.graph]).assert().success();
    let (code, _, _, envelope) = run(&lane_args("context", "leaf", &scanned.graph));
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(
        suggestion_names(&envelope),
        vec!["a::leaf".to_owned()],
        "a deleted same-named symbol keeps the suggestions: {envelope}"
    );
    fs::remove_file(format!("{}.idx", scanned.graph)).expect("remove idx");
    let (_, _, _, cold) = run(&lane_args("context", "leaf", &scanned.graph));
    assert_eq!(envelope, cold, "indexed and cold reads agree");
}

#[test]
fn context_hint_names_a_remedy_that_resolves_a_record_id() {
    // `query context` reads its positional argument as a name only; a record
    // ID goes through `--candidate`. Its hint must say so, and following it
    // must answer.
    let scanned = scan_fixture();
    let (_, _, _, envelope) = run(&lane_args("context", "leaf", &scanned.graph));
    let hint = envelope["error"]["hint"].as_str().expect("hint");
    assert!(
        hint.contains("--candidate"),
        "context hint names --candidate: {hint}"
    );
    let id = envelope["error"]["suggestions"][0]["record_id"]
        .as_str()
        .expect("record id")
        .to_owned();
    eg().args([
        "query",
        "context",
        "leaf",
        "--candidate",
        &id,
        "--graph",
        &scanned.graph,
    ])
    .assert()
    .success();
}
