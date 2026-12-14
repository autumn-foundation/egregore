//! The embedded store's current-state read returns code nodes and edges in
//! WRITE order, so a keep-last consumer picks the same version of a stable ID
//! over `--data-dir` as over the append-ordered JSONL graph (issue #558
//! follow-up).
//!
//! Before, every commit-stamped observation was emitted ahead of every
//! unstamped node. A plain `eg scan` ingested BEFORE a `scan-history` replay
//! of a later HEAD therefore spoke for the symbol over `--data-dir`, citing
//! its stale span, while the JSONL concatenation of the same two writes cited
//! the HEAD span.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use assert_cmd::Command as CargoCommand;
use serde_json::Value;

fn git(repo: &Path, args: &[&str], date: &str) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .env("GIT_AUTHOR_NAME", "Order Fixture")
        .env("GIT_AUTHOR_EMAIL", "order@example.invalid")
        .env("GIT_COMMITTER_NAME", "Order Fixture")
        .env("GIT_COMMITTER_EMAIL", "order@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", repo)
        .stdin(Stdio::null())
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn egregore() -> CargoCommand {
    CargoCommand::cargo_bin("egregore").expect("binary builds")
}

fn query(args: &[&str], transport: &str, path: &Path) -> String {
    let out = egregore()
        .arg("query")
        .args(args)
        .arg(transport)
        .arg(path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).expect("utf-8")
}

/// `(start_line, git_commit)` of every `alpha` row in a `context` answer.
fn context_alpha(answer: &str) -> Vec<(u64, Option<String>)> {
    let value: Value = serde_json::from_str(answer).expect("json answer");
    value["source_facts"]
        .as_array()
        .expect("source_facts")
        .iter()
        .filter(|fact| fact["name"] == "alpha")
        .map(|fact| {
            (
                fact["span"]["start_line"].as_u64().expect("start_line"),
                fact["git_commit"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

/// `(start_line, git_commit)` of every live `alpha` row from `query symbol`.
fn symbol_alpha(answer: &str) -> Vec<(u64, Option<String>)> {
    answer
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("json row"))
        .map(|row| {
            (
                row["span"]["start_line"].as_u64().expect("start_line"),
                row["git_commit"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

#[test]
fn history_replay_after_plain_scan_wins_over_data_dir_as_over_graph() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    let (d1, d2) = ("2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z");
    git(&repo, &["init", "-q", "-b", "main"], d1);
    git(&repo, &["config", "commit.gpgsign", "false"], d1);
    fs::write(repo.join("lib.rs"), "pub fn alpha() -> u32 { 1 }\n").expect("write");
    git(&repo, &["add", "."], d1);
    git(&repo, &["commit", "-q", "-m", "c1"], d1);

    // 1. A plain scan of c1: `alpha` on line 1, unstamped.
    let scan = root.join("scan.jsonl");
    egregore()
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&scan)
        .assert()
        .success();

    // 2. c2 moves `alpha` to line 2; replay history to HEAD = c2.
    fs::write(repo.join("lib.rs"), "//\npub fn alpha() -> u32 { 1 }\n").expect("write");
    git(&repo, &["commit", "-q", "-am", "c2"], d2);
    let head = git(&repo, &["rev-parse", "HEAD"], d2);
    let history = root.join("history.jsonl");
    egregore()
        .arg("scan-history")
        .arg(&repo)
        .arg("--out")
        .arg(&history)
        .arg("--no-index")
        .assert()
        .success();

    // The same two writes, in the same order, over both transports.
    let store = root.join("store");
    for graph in [&scan, &history] {
        egregore()
            .arg("ingest")
            .arg(graph)
            .args(["--adapter", "embedded", "--data-dir"])
            .arg(&store)
            .assert()
            .success();
    }
    let both = root.join("both.jsonl");
    let mut jsonl = fs::read_to_string(&scan).expect("read scan");
    jsonl.push_str(&fs::read_to_string(&history).expect("read history"));
    fs::write(&both, jsonl).expect("write both");

    let expected = vec![(2, Some(head))];
    for (transport, path) in [("--graph", &both), ("--data-dir", &store)] {
        assert_eq!(
            context_alpha(&query(&["context", "alpha"], transport, path)),
            expected,
            "context: the later HEAD write speaks for alpha ({transport})"
        );
        assert_eq!(
            symbol_alpha(&query(&["symbol", "alpha"], transport, path)),
            expected,
            "symbol: the later HEAD write speaks for alpha ({transport})"
        );
    }
}
