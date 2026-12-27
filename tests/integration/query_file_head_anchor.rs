#![allow(missing_docs)]

//! `eg query file` over a `scan-history` graph lists each symbol ONCE, at
//! HEAD (issue #519).
//!
//! The onramp report: after `eg init`, `eg query file src/lib.rs` printed every
//! symbol once per commit it existed at, so a first-time user saw duplicates
//! with no explanation. The current-state listing is now HEAD-anchored like
//! the other current-state lanes (issue #427): one row per symbol, its HEAD
//! version, with the corpus disclosed on each row. `--all-history` restores
//! the union listing, so deleted code stays reachable.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use assert_cmd::Command as CargoCommand;
use serde_json::Value;

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .expect("git should execute");
    assert!(status.success(), "git {args:?} failed");
}

/// Three commits: `a` exists throughout, `b` is added in commit 2, `gone` is
/// added in commit 1 and deleted in commit 3.
fn history_graph(temp: &Path) -> std::path::PathBuf {
    let repo = temp.join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir");
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &["config", "user.email", "codegraph@example.invalid"],
    );
    git(&repo, &["config", "user.name", "Codegraph Test"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let versions = [
        "pub fn a() -> u32 { 1 }\npub fn gone() -> u32 { 0 }\n",
        "pub fn a() -> u32 { 2 }\npub fn gone() -> u32 { 0 }\npub fn b() -> u32 { a() }\n",
        "pub fn a() -> u32 { 3 }\npub fn b() -> u32 { a() }\n",
    ];
    for (n, source) in versions.iter().enumerate() {
        fs::write(repo.join("src/lib.rs"), source).expect("write");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", &format!("commit {n}")]);
    }
    let graph = temp.join("history.graph.jsonl");
    CargoCommand::cargo_bin("egregore")
        .expect("binary")
        .arg("scan-history")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .arg("--no-index")
        .assert()
        .success();
    graph
}

fn query_file(graph: &Path, extra: &[&str]) -> (i32, Vec<Value>, String) {
    let output = CargoCommand::cargo_bin("egregore")
        .expect("binary")
        .args(["query", "file", "src/lib.rs", "--graph"])
        .arg(graph)
        .args(extra)
        .output()
        .expect("query should run");
    let rows = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    (
        output.status.code().unwrap_or(-1),
        rows,
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

fn names(rows: &[Value]) -> Vec<&str> {
    rows.iter().filter_map(|row| row["name"].as_str()).collect()
}

#[test]
fn query_file_lists_each_symbol_once_at_head_by_default() {
    let temp = tempfile::tempdir().expect("temp");
    let graph = history_graph(temp.path());
    let (code, rows, stdout) = query_file(&graph, &[]);
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(
        names(&rows),
        vec!["a", "b"],
        "one row per symbol current at HEAD; the deleted `gone` is not live"
    );
    for row in &rows {
        assert_eq!(row["corpus_mode"], "head_anchored", "{row}");
        assert_eq!(row["corpus_mode_source"], "default", "{row}");
    }
    // The HEAD version is the one shown: `a` is the commit-3 body.
    let head = rows[0]["git_commit"]
        .as_str()
        .expect("history row has a commit");
    let (_, explicit, _) = query_file(&graph, &["--at-head"]);
    assert_eq!(names(&explicit), vec!["a", "b"]);
    assert_eq!(explicit[0]["git_commit"].as_str(), Some(head));
    assert_eq!(explicit[0]["corpus_mode_source"], "explicit_flag");
}

#[test]
fn query_file_all_history_keeps_every_version_including_deleted_code() {
    let temp = tempfile::tempdir().expect("temp");
    let graph = history_graph(temp.path());
    let (code, rows, stdout) = query_file(&graph, &["--all-history"]);
    assert_eq!(code, 0, "{stdout}");
    let listed = names(&rows);
    assert_eq!(
        listed.iter().filter(|n| **n == "a").count(),
        3,
        "{listed:?}"
    );
    assert_eq!(
        listed.iter().filter(|n| **n == "b").count(),
        2,
        "{listed:?}"
    );
    assert_eq!(
        listed.iter().filter(|n| **n == "gone").count(),
        2,
        "deleted code stays reachable under --all-history: {listed:?}"
    );
    assert!(rows.iter().all(|row| row["corpus_mode"] == "union"));
}

#[test]
fn query_file_rejects_corpus_flags_with_a_temporal_pin() {
    let temp = tempfile::tempdir().expect("temp");
    let graph = history_graph(temp.path());
    for flags in [
        &["--at-head", "--all-history"][..],
        &["--all-history", "--as-of", "2026-01-01T00:00:00Z"][..],
        &["--at-head", "--at", "HEAD"][..],
    ] {
        let (code, _, stdout) = query_file(&graph, flags);
        assert_eq!(code, 1, "{flags:?}: {stdout}");
        assert!(
            stdout.contains("unsupported_combination"),
            "{flags:?}: {stdout}"
        );
    }
}

#[test]
fn query_file_over_a_plain_scan_is_unchanged_and_unstamped() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn a() -> u32 { 1 }\npub fn b() -> u32 { a() }\n",
    )
    .expect("write");
    let graph = temp.path().join("graph.jsonl");
    CargoCommand::cargo_bin("egregore")
        .expect("binary")
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let (code, rows, stdout) = query_file(&graph, &[]);
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(names(&rows), vec!["a", "b"]);
    assert!(
        rows.iter().all(|row| row.get("corpus_mode").is_none()),
        "a current-tree scan has one corpus; rows stay byte-identical: {stdout}"
    );
}

/// `eg refresh` retires a deleted file with a tombstone. The tombstone speaks
/// about the current tree only, so `--all-history` keeps the versions that
/// history recorded (`docs/cli/refresh.md`), as a fresh `eg init` does.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn query_file_all_history_keeps_a_file_that_a_refresh_retired() {
    for committed in [true, false] {
        let temp = tempfile::tempdir().expect("temp");
        let repo = temp.path().join("repo");
        let store = temp.path().join("store");
        fs::create_dir_all(&repo).expect("mkdir");
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &["config", "user.email", "codegraph@example.invalid"],
        );
        git(&repo, &["config", "user.name", "Codegraph Test"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        fs::write(repo.join("keep.rs"), "pub fn keep() {}\n").expect("write");
        fs::write(repo.join("old.rs"), "pub fn gone() {}\n").expect("write");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "add"]);
        let eg = |args: &[&str], path: Option<&Path>| {
            CargoCommand::cargo_bin("egregore")
                .expect("binary")
                .args(args)
                .args(path)
                .arg("--data-dir")
                .arg(&store)
                .output()
                .expect("eg should run")
        };
        assert!(eg(&["init", "--no-embed"], Some(&repo)).status.success());
        fs::remove_file(repo.join("old.rs")).expect("remove");
        if committed {
            git(&repo, &["commit", "-qam", "remove"]);
        }
        assert!(eg(&["refresh"], Some(&repo)).status.success());

        let union = eg(&["query", "file", "old.rs", "--all-history"], None);
        assert_eq!(union.status.code(), Some(0), "committed: {committed}");
        let rows: Vec<Value> = String::from_utf8_lossy(&union.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).expect("row"))
            .collect();
        assert_eq!(names(&rows), vec!["gone"], "committed: {committed}");
        assert!(rows[0]["git_commit"].is_string(), "{}", rows[0]);

        let head = eg(&["query", "file", "old.rs"], None);
        assert_eq!(head.status.code(), Some(2), "the file is not live");
    }
}
