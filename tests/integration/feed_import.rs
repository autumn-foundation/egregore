//! `eg import littleguy-runs` and `eg import board` (ADR 0008).

use assert_cmd::cargo::cargo_bin;
use std::process::Command;

const RUN: &str = r#"{"format":"littleguy-run/1","agent":"vesper","session":"s","run":"r1","started_at":"2026-12-07T10:00:00Z","finished_at":"2026-12-07T10:00:01Z","outcome":"ok","tools":[{"name":"run_code","calls":3}]}"#;
const POST: &str = r#"{"format":"board-post/1","board":"widget","thread":"t","post":"p","author":"vesper","at":"2026-12-07T10:00:00Z","text":"Flaky test in parser."}"#;

fn import(kind: &str, body: &str) -> (bool, String, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let input = dir.path().join("batch.jsonl");
    let out = dir.path().join("out.jsonl");
    std::fs::write(&input, body).expect("write");
    let output = Command::new(cargo_bin("eg"))
        .args(["import", kind])
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("eg runs");
    let written = std::fs::read_to_string(&out).unwrap_or_default();
    (
        output.status.success(),
        written,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn a_run_batch_imports_to_agent_memory_jsonl() {
    let (ok, out, err) = import("littleguy-runs", RUN);
    assert!(ok, "{err}");
    assert!(out.contains("\"kind\":\"AgentRun\""), "{out}");
    assert!(out.contains("\"tool_name\":\"run_code\""), "{out}");
}

#[test]
fn a_board_batch_imports_to_observations() {
    let (ok, out, err) = import("board", POST);
    assert!(ok, "{err}");
    assert!(out.contains("\"kind\":\"Observation\""), "{out}");
    assert!(out.contains("zerg-board:widget/t/p"), "{out}");
}

#[test]
fn a_bad_batch_writes_no_output_and_names_its_line() {
    let (ok, out, err) = import("board", &format!("{POST}\n{{\"format\":\"board-post/1\"}}"));
    assert!(!ok);
    assert!(out.is_empty());
    assert!(err.contains("line 2"), "{err}");
}
