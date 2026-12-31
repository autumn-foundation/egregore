//! A `scan-history` edge that disappears at one commit and comes back at a
//! later one is live at the later one.
//!
//! The history graph carries one observation of the edge per commit that has
//! it, all under one stable edge ID. A reader that keeps only one of them can
//! keep the one from before the gap, and then `eg query deps` misses a live
//! dependency.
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
fn edge_that_reappears_at_head_is_live() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"], None);
    git(&repo, &["config", "user.name", "A"], None);
    git(&repo, &["config", "user.email", "a@x"], None);
    let calls = "pub fn helper() -> u32 { 1 }\npub fn alpha() -> u32 { helper() }\n";
    commit(&repo, calls, "c1", "2026-01-01T00:00:00Z");
    commit(
        &repo,
        "pub fn helper() -> u32 { 1 }\npub fn alpha() -> u32 { 2 }\n",
        "c2",
        "2026-01-02T00:00:00Z",
    );
    commit(&repo, calls, "c3", "2026-01-03T00:00:00Z");
    let head = head_sha(&repo);
    let graph = temp.path().join("history.graph.jsonl");
    let graph_arg = graph.to_str().expect("utf-8 path");
    let repo_arg = repo.to_str().expect("utf-8 path");
    eg(&["scan-history", repo_arg, "--out", graph_arg, "--no-index"]);

    for selector in [vec![], vec!["--at", head.as_str()]] {
        let mut deps = vec!["query", "deps", "alpha", "--graph", graph_arg];
        deps.extend(&selector);
        let (total, rows) = dependency_set(&eg(&deps));
        assert_eq!(total, 1, "alpha calls helper at HEAD ({selector:?})");
        assert_eq!(rows.len(), 1, "{selector:?}");

        let mut callers = vec!["query", "transitive-callers", "helper"];
        callers.extend(["--graph", graph_arg]);
        callers.extend(&selector);
        let stdout = eg(&callers);
        let summary = stdout.split(|byte| *byte == b'\n').next();
        let envelope: Value =
            serde_json::from_slice(summary.expect("summary line")).expect("summary is JSON");
        assert_eq!(
            envelope["total_reachable"].as_u64(),
            Some(1),
            "alpha is helper's caller at HEAD ({callers:?})"
        );
    }
}
