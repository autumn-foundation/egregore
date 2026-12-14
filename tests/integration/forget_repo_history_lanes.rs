//! Issue #561: after `eg forget-repo --confirm` on a `scan-history` store,
//! the union-corpus reads of `query subsystem --all-history`,
//! `query complexity` (union by default), and `query near-clones --all-history`
//! (and `query file --all-history`) must not answer with the evicted
//! repository's code. Issue #472 fixed the
//! same residual for `symbol` / `context` / `deps` / `transitive-callers`.
//!
//! The store is built the default way (real Git repos, `scan-history`,
//! embedded ingest) so the temporal snapshots are the ones operators get.
#![allow(missing_docs)]

use std::{
    path::Path,
    process::{Command as StdCommand, Stdio},
};

use assert_cmd::Command;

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

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let output = StdCommand::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    String::from_utf8(output.stdout)
        .expect("utf-8 git output")
        .trim()
        .to_owned()
}

/// Runs `eg` and returns `(exit code, stdout)`; the caller decides what a
/// non-zero exit means (a lane with nothing to answer exits 2).
fn eg(args: &[&str]) -> (i32, String) {
    let output = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(args)
        .output()
        .expect("eg should run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8(output.stdout).expect("utf-8 stdout"),
    )
}

fn eg_ok(args: &[&str]) -> String {
    let (code, stdout) = eg(args);
    assert_eq!(code, 0, "eg {args:?} failed: {stdout}");
    stdout
}

/// One single-commit repository whose `lib.rs` defines `function`, scanned
/// with `scan-history` and ingested into `store`.
fn add_repo(root: &Path, store: &Path, name: &str, function: &str, date: &str) {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"], None);
    git(&repo, &["config", "user.name", "A"], None);
    git(&repo, &["config", "user.email", "a@example.com"], None);
    std::fs::write(
        repo.join("lib.rs"),
        format!("pub fn {function}(x: u32) -> u32 {{ if x > 1 {{ x }} else {{ 0 }} }}\n"),
    )
    .expect("write lib.rs");
    git(&repo, &["add", "lib.rs"], None);
    git(&repo, &["commit", "-q", "-m", "c1"], Some(date));

    let graph = root.join(format!("{name}.jsonl"));
    let (repo_arg, graph_arg, store_arg) = (
        repo.to_str().expect("utf-8 path"),
        graph.to_str().expect("utf-8 path"),
        store.to_str().expect("utf-8 path"),
    );
    eg_ok(&["scan-history", repo_arg, "--out", graph_arg]);
    eg_ok(&[
        "ingest",
        graph_arg,
        "--adapter",
        "embedded",
        "--data-dir",
        store_arg,
    ]);
}

/// The three lanes from the issue plus `query file --all-history`, which the
/// fix's sweep found leaking the same way. Near-clones stays last: it is the
/// one lane with nothing left to answer once the pair's partner is evicted.
const LANES: [(&str, &[&str]); 4] = [
    (
        "subsystem --all-history",
        &["subsystem", "lib.rs", "--all-history"],
    ),
    ("complexity (default union)", &["complexity"]),
    ("file --all-history", &["file", "lib.rs", "--all-history"]),
    (
        "near-clones --all-history",
        &[
            "near-clones",
            "--min-tokens",
            "10",
            "--min-similarity",
            "50",
            "--rename-insensitive",
            "--all-history",
        ],
    ),
];

fn query(store: &Path, args: &[&str]) -> (i32, String) {
    let mut full = vec!["query"];
    full.extend_from_slice(args);
    full.extend_from_slice(&["--data-dir", store.to_str().expect("utf-8 path")]);
    eg(&full)
}

#[test]
fn evicted_repo_leaves_union_corpus_lanes_on_a_scan_history_store() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("st");
    add_repo(
        temp.path(),
        &store,
        "keep",
        "kept_fn",
        "2026-01-01T00:00:00Z",
    );
    add_repo(
        temp.path(),
        &store,
        "gone",
        "gone_fn",
        "2026-01-02T00:00:00Z",
    );

    // Before eviction every lane sees the soon-to-be-evicted repository, so
    // the assertions below are not vacuous.
    for (lane, args) in LANES {
        let (code, stdout) = query(&store, args);
        assert_eq!(code, 0, "{lane} answers before eviction: {stdout}");
        assert!(
            stdout.contains("gone_fn"),
            "{lane} sees gone_fn before eviction: {stdout}"
        );
    }

    let root_commit = git_stdout(
        &temp.path().join("gone"),
        &["rev-list", "--max-parents=0", "HEAD"],
    );
    eg_ok(&[
        "forget-repo",
        &root_commit,
        "--data-dir",
        store.to_str().expect("utf-8 path"),
        "--reason",
        "test",
        "--transaction-time",
        "2026-04-01T00:00:00Z",
        "--confirm",
    ]);

    for (lane, args) in LANES {
        let (code, stdout) = query(&store, args);
        assert!(
            !stdout.contains("gone_fn"),
            "{lane} must not answer with the evicted repository (exit {code}): {stdout}"
        );
    }

    // The co-resident repository still answers on the lanes that rank or
    // list single symbols (near-clones needs a pair, which is now gone).
    for (lane, args) in &LANES[..3] {
        let (code, stdout) = query(&store, args);
        assert_eq!(code, 0, "{lane} still answers after eviction: {stdout}");
        assert!(
            stdout.contains("kept_fn"),
            "{lane} keeps the co-resident repository: {stdout}"
        );
    }

    // History is preserved: an explicit `--at <commit>` read still resolves
    // the evicted snapshot (docs/cli/forget-repo.md).
    let gone_head = git_stdout(&temp.path().join("gone"), &["rev-parse", "HEAD"]);
    let (code, stdout) = query(&store, &["symbol", "gone_fn", "--at", &gone_head]);
    assert_eq!(
        code, 0,
        "--at still resolves the evicted snapshot: {stdout}"
    );
    assert!(stdout.contains("gone_fn"), "{stdout}");
}
