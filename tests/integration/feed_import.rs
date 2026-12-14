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

const SPAN: &str = r#"{"format":"span-rollup/1","service":"littleguy","revision":"0c039b0e5a1f4b8f0d6a2c9e7b1d3f5a8c0e2d4b","name":"execute_tool {name}","code":{"path":"crates/littleguy/src/tools/run.rs","line":88},"hour":"2026-12-13T22:00:00Z","count":3,"errors":1,"error_kinds":["timeout"],"p50_us":900,"p95_us":4000,"max_us":4100,"histogram":{"base_us":1,"counts":[[9,2],[11,1]]},"exemplars":["4bf92f3577b34da6a3ce929d0e0e4736"],"agents":["vesper"]}"#;

#[test]
#[cfg(feature = "embedded-aletheiadb")]
fn a_span_batch_imports_and_round_trips_through_the_store() {
    let dir = tempfile::tempdir().expect("temp dir");
    let input = dir.path().join("spans.jsonl");
    let out = dir.path().join("spans.graph.jsonl");
    let data = dir.path().join("store");
    std::fs::write(&input, SPAN).expect("write");
    let imported = Command::new(cargo_bin("eg"))
        .args(["import", "span-rollups"])
        .arg(&input)
        .args(["--repo", "autumn-foundation/littleguy", "--out"])
        .arg(&out)
        .output()
        .expect("eg runs");
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let written = std::fs::read_to_string(&out).expect("output");
    assert!(written.contains("\"kind\":\"SpanSignature\""), "{written}");
    assert!(written.contains("\"kind\":\"SpanBucket\""), "{written}");
    assert!(!written.contains("timeout\",\"prompt"), "{written}");
    let validated = Command::new(cargo_bin("eg"))
        .arg("validate")
        .arg(&out)
        .output()
        .expect("eg runs");
    assert!(
        validated.status.success(),
        "{}",
        String::from_utf8_lossy(&validated.stdout)
    );
    let ingested = Command::new(cargo_bin("eg"))
        .arg("ingest")
        .arg(&out)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data)
        .output()
        .expect("eg runs");
    assert!(
        ingested.status.success(),
        "{}",
        String::from_utf8_lossy(&ingested.stderr)
    );
    let exported = dir.path().join("export.jsonl");
    let export = Command::new(cargo_bin("eg"))
        .arg("export")
        .arg("--data-dir")
        .arg(&data)
        .arg("--out")
        .arg(&exported)
        .output()
        .expect("eg runs");
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let back = std::fs::read_to_string(&exported).expect("export");
    assert!(back.contains("\"log_kind\":\"span_bucket\""), "{back}");
    assert!(back.contains("\"histogram\":[[9,2],[11,1]]"), "{back}");
}

#[test]
fn a_span_batch_with_a_bad_pick_writes_nothing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let input = dir.path().join("spans.jsonl");
    let out = dir.path().join("out.jsonl");
    std::fs::write(&input, SPAN).expect("write");
    let output = Command::new(cargo_bin("eg"))
        .args(["import", "span-rollups"])
        .arg(&input)
        .args(["--repo", "../escape", "--out"])
        .arg(&out)
        .output()
        .expect("eg runs");
    assert!(!output.status.success());
    assert!(!out.exists());
}
