#![allow(missing_docs)]

use std::{fs, path::PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

fn fixture_repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_basic")
}

#[test]
fn dry_run_ingest_preserves_jsonl_for_retry() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let graph_path = temp.path().join("graph.jsonl");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();

    let before = fs::read_to_string(&graph_path).expect("scan should write graph JSONL");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("dry-run")
        .assert()
        .success()
        .stdout(predicate::str::contains("attempted:"))
        .stdout(predicate::str::contains("succeeded:"))
        .stdout(predicate::str::contains("failed: 0"))
        .stderr(predicate::str::is_empty());

    let after = fs::read_to_string(&graph_path).expect("graph JSONL should still exist");
    assert_eq!(before, after, "dry-run ingest must preserve retry input");
}
