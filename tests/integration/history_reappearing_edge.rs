//! A `scan-history` edge that disappears at one commit and comes back at a
//! later one must read the same over `--data-dir` as over `--graph`.
//!
//! The history graph carries one physical observation of the edge per commit
//! that has it, all under one stable edge ID. The embedded current-state read
//! used to collapse those observations to a single write-ordered survivor, so
//! when that survivor was the pre-gap observation the HEAD-anchored and
//! `--at <commit>` views treated the edge as removed: `eg query deps` over the
//! store answered zero dependencies while the JSONL graph answered one.
#![allow(missing_docs)]

use std::{
    path::Path,
    process::{Command as StdCommand, Stdio},
};

use assert_cmd::Command;
use serde_json::Value;

fn git(repo: &Path, args: &[&str], date: Option<&str>) {
    let mut command = StdCommand::new("git");
    command.arg("-C").arg(repo).args(args).stdin(Stdio::null());
    if let Some(date) = date {
        command
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = command.output().expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(repo: &Path, source: &str, message: &str, date: &str) {
    std::fs::write(repo.join("lib.rs"), source).expect("write lib.rs");
    git(repo, &["add", "lib.rs"], None);
    git(repo, &["commit", "-q", "-m", message], Some(date));
}

fn head_sha(repo: &Path) -> String {
    let output = StdCommand::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git rev-parse");
    String::from_utf8(output.stdout)
        .expect("utf-8 sha")
        .trim()
        .to_owned()
}

fn eg(args: &[&str]) -> Vec<u8> {
    let output = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(args)
        .output()
        .expect("eg should run");
    assert!(
        output.status.success(),
        "eg {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// The summary's `total_dependencies` plus each dependency row's target and
/// edge record IDs. Spans and provenance stamps are left out: which commit
/// observation of an unchanged ID a lane displays is a separate question.
fn dependency_set(stdout: &[u8]) -> (u64, Vec<(String, String)>) {
    let mut lines = stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice::<Value>(line).expect("NDJSON line"));
    let envelope = lines.next().expect("summary line");
    let total = envelope["total_dependencies"]
        .as_u64()
        .expect("total_dependencies");
    let rows = lines
        .map(|row| {
            (
                row["record_id"].as_str().unwrap_or_default().to_owned(),
                row["edge_record_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    (total, rows)
}

#[test]
fn edge_that_reappears_at_head_is_live_over_data_dir() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"], None);
    git(&repo, &["config", "user.name", "A"], None);
    git(&repo, &["config", "user.email", "a@x"], None);
    let calls = "pub fn helper() -> u32 { 1 }\npub fn alpha() -> u32 { helper() }\n";
    commit(&repo, calls, "c1", "2026-01-01T00:00:00Z");
    let first = head_sha(&repo);
    commit(
        &repo,
        "pub fn helper() -> u32 { 1 }\npub fn alpha() -> u32 { 2 }\n",
        "c2",
        "2026-01-02T00:00:00Z",
    );
    commit(&repo, calls, "c3", "2026-01-03T00:00:00Z");
    let head = head_sha(&repo);
    // The store writes a graph's lines in sorted order, so the observation
    // that used to survive the collapse was the one whose commit SHA sorts
    // last. These fixed inputs give the pre-gap commit the larger SHA, which
    // is the shape that hid the edge at HEAD.
    assert!(
        first > head,
        "fixture precondition: c1 ({first}) must sort after c3 ({head})"
    );

    let graph = temp.path().join("history.graph.jsonl");
    let store = temp.path().join("store");
    let graph_arg = graph.to_str().expect("utf-8 path");
    let store_arg = store.to_str().expect("utf-8 path");
    eg(&[
        "scan-history",
        repo.to_str().expect("utf-8 path"),
        "--out",
        graph_arg,
        "--no-index",
    ]);
    eg(&[
        "ingest",
        graph_arg,
        "--adapter",
        "embedded",
        "--data-dir",
        store_arg,
        "--no-index",
    ]);

    for selector in [vec![], vec!["--at", head.as_str()]] {
        let mut over_graph = vec!["query", "deps", "alpha", "--graph", graph_arg];
        over_graph.extend(&selector);
        let mut over_store = vec!["query", "deps", "alpha", "--data-dir", store_arg];
        over_store.extend(&selector);
        let graph_set = dependency_set(&eg(&over_graph));
        let store_set = dependency_set(&eg(&over_store));
        assert_eq!(graph_set.0, 1, "alpha calls helper at HEAD ({selector:?})");
        assert_eq!(
            store_set, graph_set,
            "--data-dir must answer like --graph ({selector:?})"
        );

        let mut callers_graph = vec![
            "query",
            "transitive-callers",
            "helper",
            "--graph",
            graph_arg,
        ];
        callers_graph.extend(&selector);
        let mut callers_store = vec![
            "query",
            "transitive-callers",
            "helper",
            "--data-dir",
            store_arg,
        ];
        callers_store.extend(&selector);
        for args in [callers_graph, callers_store] {
            let stdout = eg(&args);
            let envelope: Value = serde_json::from_slice(
                stdout
                    .split(|byte| *byte == b'\n')
                    .next()
                    .expect("summary line"),
            )
            .expect("summary envelope is JSON");
            assert_eq!(
                envelope["total_reachable"].as_u64(),
                Some(1),
                "alpha is helper's caller at HEAD ({args:?})"
            );
        }
    }
}
