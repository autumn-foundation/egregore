//! Integration tests for auto-refresh: the history catch-up of `eg refresh`
//! and the `eg refresh --watch` loop.
//!
//! Coverage map:
//!   H1 — new commits after `eg init` are appended (`advanced`), and the store
//!        then converges with a fresh `eg init` (`already_current`, exit 3)
//!   H2 — `--no-history` leaves history alone (`not_requested`)
//!   H3 — no frontier: one full replay (`bootstrapped`), then convergence
//!   H4 — a store built without history reports `no_history`
//!   H5 — a branch switch off the stored line reports `diverged`, exit 0
//!   H6 — an encrypted store keeps no plaintext frontier
//!        (`skipped_encrypted_store`)
//!   H7 — a windowed `eg init` keeps no frontier
//!   H8 — working-tree edits outrank caught-up history, in `eg refresh` and
//!        in `eg init` on a dirty tree
//!   H9 — a second `eg init` retires what the tree no longer has, for a full
//!        and a bounded history, and outside Git (issue #676)
//!   H10 — a refresh after a second `eg init` does not trust the file cache
//!        an earlier refresh left (issue #676)
//!   H11 — a bounded store behind `HEAD` reports `bounded_history` with the
//!        remedy, and the remedy works (issue #676)
//!   H12 — a deleted caller's `CALLS` edge stays retired across a later
//!        `eg init`, which ingests the caller's commit again (issue #714)
//!   W1 — `--watch` refreshes at start, on an edit and on a commit, one JSON
//!        line each, and exits 0 at `--max-refreshes`
//!   W2 — `--watch` outside a Git tree exits 2 `not_a_git_repository`
//!   W3 — `--watch` with no store exits 2 `no_prior_scan`; of a subdirectory,
//!        exits 2 `watch_requires_repository_root`
//!   W4 — the watch flags require `--watch`

#![allow(missing_docs)]

use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use assert_cmd::Command;
use serde_json::Value;

fn eg() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

fn git(repo: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .expect("git should run");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A repository with one commit, `lib.rs` defining `alpha`.
fn repo_with_one_commit(root: &Path) -> std::path::PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("lib.rs"), "pub fn alpha() {}\n").expect("write");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "one"]);
    repo
}

fn commit_file(repo: &Path, file: &str, body: &str, message: &str) {
    std::fs::write(repo.join(file), body).expect("write");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", message]);
}

fn init_store(repo: &Path, data_dir: &Path, extra: &[&str]) {
    eg().arg("init")
        .arg(repo)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["--no-embed", "--format", "json"])
        .args(extra)
        .assert()
        .success();
}

fn refresh_json(repo: &Path, data_dir: &Path, extra: &[&str]) -> Value {
    let output = eg()
        .arg("refresh")
        .arg(repo)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["--format", "json"])
        .args(extra)
        .output()
        .expect("refresh runs");
    assert!(
        output.status.success(),
        "refresh failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("refresh report is JSON")
}

fn init_exit_code(repo: &Path, data_dir: &Path) -> i32 {
    eg().arg("init")
        .arg(repo)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["--no-embed", "--format", "json"])
        .output()
        .expect("init runs")
        .status
        .code()
        .expect("exit code")
}

fn head(repo: &Path) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn lifeline_commits(repo: &Path, data_dir: &Path, symbol: &str) -> Vec<String> {
    let output = eg()
        .current_dir(repo)
        .args(["query", "lifeline", symbol, "--data-dir"])
        .arg(data_dir)
        .output()
        .expect("lifeline runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|event| event["commit"].as_str().map(str::to_owned))
        .collect()
}

// ── H1 ────────────────────────────────────────────────────────────────────

#[test]
fn refresh_appends_new_commits_and_converges_with_init() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    assert!(
        data_dir.join("history-frontier.jsonl").is_file(),
        "a full-history init keeps its frontier beside the store"
    );

    commit_file(
        &repo,
        "lib.rs",
        "pub fn alpha() {}\npub fn beta() {}\n",
        "two",
    );
    let beta_commit = head(&repo);
    commit_file(&repo, "g.rs", "pub fn gamma() {}\n", "three");

    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "advanced", "{report}");
    assert_eq!(report["history"]["processed_commits"], 2);
    assert_eq!(report["history"]["tip"], head(&repo));
    assert!(report["history"]["records_written"].as_u64() > Some(0));
    assert_eq!(report["freshness_after_refresh"], "fresh");

    // The new commits are history now: beta was introduced at commit two.
    assert!(
        lifeline_commits(&repo, &data_dir, "beta").contains(&beta_commit),
        "lifeline should cite the commit that introduced beta"
    );
    // The caught-up store is what a fresh init would converge to.
    assert_eq!(init_exit_code(&repo, &data_dir), 3, "already_current");

    // Nothing new: the next refresh reports history current.
    let again = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(again["history"]["status"], "current");
    assert_eq!(again["history"]["processed_commits"], 0);
}

#[test]
fn working_tree_edits_win_over_caught_up_history() {
    // Regression (PR #602 review): HEAD moved AND the file has uncommitted
    // edits on top. The current-state answer must be the working tree's.
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    commit_file(
        &repo,
        "lib.rs",
        "pub fn alpha() {}\npub fn beta() {}\n",
        "two",
    );
    std::fs::write(
        repo.join("lib.rs"),
        "pub fn alpha() {}\n\n\npub fn beta() {}\n",
    )
    .expect("edit");

    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "advanced", "{report}");
    assert_eq!(report["freshness_after_refresh"], "stale_dirty");

    assert_live_beta_on_line(&repo, &data_dir, 4);
}

#[test]
fn init_on_a_dirty_tree_answers_the_working_tree() {
    // Regression (PR #602): `eg init` ingested the tree, then history, so the
    // HEAD commit's version of an edited file outranked the edit.
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    commit_file(
        &repo,
        "lib.rs",
        "pub fn alpha() {}\npub fn beta() {}\n",
        "two",
    );
    std::fs::write(
        repo.join("lib.rs"),
        "pub fn alpha() {}\n\n\npub fn beta() {}\n",
    )
    .expect("edit");
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    assert_live_beta_on_line(&repo, &data_dir, 4);
}

#[test]
fn a_symbol_committed_then_deleted_uncommitted_is_not_live_after_refresh() {
    // Regression (PR #602 review, round 4): a commit adds `beta`, then an
    // uncommitted edit removes it again, all between two refreshes. The
    // catch-up stores `beta` stamped at HEAD and the file cache never held
    // it, so nothing retired it and it answered as live.
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    refresh_json(&repo, &data_dir, &[]);
    commit_file(
        &repo,
        "lib.rs",
        "pub fn alpha() {}\npub fn beta() {}\n",
        "two",
    );
    commit_file(&repo, "extra.rs", "pub fn gamma() {}\n", "three");
    std::fs::write(repo.join("lib.rs"), "pub fn alpha() {}\n").expect("edit");
    std::fs::remove_file(repo.join("extra.rs")).expect("remove");

    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "advanced", "{report}");
    assert_no_live_symbol(&repo, &data_dir, "beta");
    assert_no_live_symbol(&repo, &data_dir, "gamma");

    // Restoring the committed state brings both back as live rows.
    git(&repo, &["checkout", "--", "."]);
    refresh_json(&repo, &data_dir, &[]);
    assert_live_beta_on_line(&repo, &data_dir, 2);
    assert!(
        !live_symbol_rows(&repo, &data_dir, "gamma").is_empty(),
        "gamma is back in the working tree"
    );
}

#[test]
fn init_on_a_tree_that_deleted_a_committed_symbol_keeps_it_deleted() {
    // The same gap in `eg init`: history stamps `beta` at HEAD, the working
    // tree no longer has it.
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    commit_file(
        &repo,
        "lib.rs",
        "pub fn alpha() {}\npub fn beta() {}\n",
        "two",
    );
    std::fs::write(repo.join("lib.rs"), "pub fn alpha() {}\n").expect("edit");
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    assert_no_live_symbol(&repo, &data_dir, "beta");
    assert!(
        !live_symbol_rows(&repo, &data_dir, "alpha").is_empty(),
        "alpha is still live"
    );
}

fn symbol_rows(repo: &Path, data_dir: &Path, name: &str) -> Vec<Value> {
    let output = eg()
        .current_dir(repo)
        .args(["query", "symbol", name, "--format", "json", "--data-dir"])
        .arg(data_dir)
        .output()
        .expect("query runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn live_symbol_rows(repo: &Path, data_dir: &Path, name: &str) -> Vec<Value> {
    symbol_rows(repo, data_dir, name)
        .into_iter()
        .filter(|row| row["status"] != "deleted" && row.get("name").is_some())
        .collect()
}

fn assert_no_live_symbol(repo: &Path, data_dir: &Path, name: &str) {
    let rows = symbol_rows(repo, data_dir, name);
    let live = live_symbol_rows(repo, data_dir, name);
    assert!(live.is_empty(), "{name} must not answer as live: {rows:?}");
    assert!(
        rows.iter().any(|row| row["status"] == "deleted"),
        "{name} stays searchable as a deleted row: {rows:?}"
    );
}

fn assert_live_beta_on_line(repo: &Path, data_dir: &Path, start_line: u64) {
    let output = eg()
        .current_dir(repo)
        .args(["query", "symbol", "beta", "--format", "json", "--data-dir"])
        .arg(data_dir)
        .output()
        .expect("query runs");
    let rows: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let live: Vec<&Value> = rows
        .iter()
        .filter(|row| row["status"] != "deleted")
        .collect();
    assert!(!live.is_empty(), "beta should be live: {rows:?}");
    assert!(
        live.iter()
            .all(|row| row["span"]["start_line"] == start_line),
        "the working tree puts beta on line {start_line}: {live:?}"
    );
}

// ── H2 ────────────────────────────────────────────────────────────────────

#[test]
fn refresh_no_history_leaves_history_alone() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    commit_file(&repo, "g.rs", "pub fn gamma() {}\n", "two");

    let report = refresh_json(&repo, &data_dir, &["--no-history"]);
    assert_eq!(report["history"]["status"], "not_requested");
    // History still stops at the first commit: init must rebuild it.
    assert_ne!(init_exit_code(&repo, &data_dir), 3);
}

// ── H3 ────────────────────────────────────────────────────────────────────

#[test]
fn refresh_without_a_frontier_replays_history_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    std::fs::remove_file(data_dir.join("history-frontier.jsonl")).expect("rm frontier");
    commit_file(&repo, "g.rs", "pub fn gamma() {}\n", "two");

    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "bootstrapped", "{report}");
    assert_eq!(report["history"]["processed_commits"], 2);
    assert!(data_dir.join("history-frontier.jsonl").is_file());
    assert_eq!(init_exit_code(&repo, &data_dir), 3);

    // The next commit resumes from the frontier the bootstrap kept.
    commit_file(&repo, "h.rs", "pub fn eta() {}\n", "three");
    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "advanced");
    assert_eq!(report["history"]["processed_commits"], 1);
}

// ── H4 ────────────────────────────────────────────────────────────────────

#[test]
fn refresh_of_a_store_without_history_reports_no_history() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    let graph = temp.path().join("graph.jsonl");
    eg().arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    eg().arg("ingest")
        .arg(&graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();
    commit_file(&repo, "g.rs", "pub fn gamma() {}\n", "two");

    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "no_history");
    assert!(!data_dir.join("history-frontier.jsonl").exists());
}

// ── H5 ────────────────────────────────────────────────────────────────────

#[test]
fn refresh_after_a_branch_switch_reports_diverged() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    commit_file(&repo, "b.rs", "pub fn beta() {}\n", "two");
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    let stored_tip = head(&repo);

    git(&repo, &["checkout", "-qb", "side", "HEAD~1"]);
    commit_file(&repo, "d.rs", "pub fn delta() {}\n", "side");

    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "diverged", "{report}");
    assert_eq!(report["history"]["tip"], stored_tip.as_str());
    let message = report["history"]["message"].as_str().expect("message");
    assert!(message.contains("history-frontier.jsonl"), "{message}");
    // The tree itself was still refreshed.
    assert!(
        report["rebuilt_files"]
            .as_array()
            .expect("array")
            .iter()
            .any(|file| file == "d.rs")
    );
}

// ── H6 ────────────────────────────────────────────────────────────────────

#[test]
fn refresh_of_an_encrypted_store_keeps_no_plaintext_frontier() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let key = temp.path().join("store.key");
    eg().arg("keygen").arg("--out").arg(&key).assert().success();
    let graph = temp.path().join("graph.jsonl");
    eg().arg("scan-history")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let data_dir = temp.path().join("store");
    eg().arg("ingest")
        .arg(&graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .arg("--encrypted")
        .arg("--key-file")
        .arg(&key)
        .assert()
        .success();
    commit_file(&repo, "g.rs", "pub fn gamma() {}\n", "two");

    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "skipped_encrypted_store");
    assert!(!data_dir.join("history-frontier.jsonl").exists());
}

// ── H7 ────────────────────────────────────────────────────────────────────

#[test]
fn a_windowed_init_keeps_no_frontier() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &["--max-commits", "1"]);
    assert!(!data_dir.join("history-frontier.jsonl").exists());
}

// ── H9 ────────────────────────────────────────────────────────────────────

fn assert_live(repo: &Path, data_dir: &Path, name: &str) {
    assert!(
        !live_symbol_rows(repo, data_dir, name).is_empty(),
        "{name} must be live: {:?}",
        symbol_rows(repo, data_dir, name)
    );
}

fn second_init_retires_renamed_and_deleted_code(window: &[&str]) {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    commit_file(&repo, "gone.rs", "pub fn doomed() {}\n", "two");
    commit_file(&repo, "lib.rs", "pub fn old_name() {}\n", "three");
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, window);
    assert_live(&repo, &data_dir, "old_name");
    assert_live(&repo, &data_dir, "doomed");

    std::fs::remove_file(repo.join("gone.rs")).expect("remove");
    commit_file(&repo, "lib.rs", "pub fn new_name() {}\n", "rename");
    init_store(&repo, &data_dir, window);

    assert_live(&repo, &data_dir, "new_name");
    assert_no_live_symbol(&repo, &data_dir, "old_name");
    assert_no_live_symbol(&repo, &data_dir, "doomed");

    // The first refresh finds nothing left to retire.
    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["cold_cache_retired_records"], 0);
    assert_no_live_symbol(&repo, &data_dir, "old_name");

    // A name that comes back is live again.
    commit_file(&repo, "lib.rs", "pub fn old_name() {}\n", "rename back");
    init_store(&repo, &data_dir, window);
    assert_live(&repo, &data_dir, "old_name");
    assert_no_live_symbol(&repo, &data_dir, "new_name");
}

#[test]
fn a_second_init_retires_renamed_code_with_full_history() {
    second_init_retires_renamed_and_deleted_code(&[]);
}

#[test]
fn a_second_init_retires_renamed_code_with_bounded_history() {
    second_init_retires_renamed_and_deleted_code(&["--max-commits", "2"]);
}

#[test]
fn a_second_init_outside_git_retires_renamed_code() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("plain");
    std::fs::create_dir_all(&repo).expect("mkdir");
    std::fs::write(repo.join("lib.rs"), "pub fn old_name() {}\n").expect("write");
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    assert_live(&repo, &data_dir, "old_name");
    std::fs::write(repo.join("lib.rs"), "pub fn new_name() {}\n").expect("write");
    init_store(&repo, &data_dir, &[]);
    assert_live(&repo, &data_dir, "new_name");
    // There is no commit version to answer; the tombstone keeps the old name searchable as deleted.
    assert_no_live_symbol(&repo, &data_dir, "old_name");
}

#[test]
fn a_second_init_leaves_other_repositories_in_the_store_alone() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let other_root = temp.path().join("other");
    let other = other_root.join("repo");
    std::fs::create_dir_all(&other).expect("mkdir");
    git(&other, &["init", "-q"]);
    git(&other, &["config", "commit.gpgsign", "false"]);
    // Another root commit, so another repository identity.
    commit_file(&other, "lib.rs", "pub fn elsewhere() {}\n", "other root");
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    init_store(&other, &data_dir, &[]);
    commit_file(&repo, "lib.rs", "pub fn renamed() {}\n", "rename");
    init_store(&repo, &data_dir, &[]);
    assert_no_live_symbol(&repo, &data_dir, "alpha");
    assert_live(&repo, &data_dir, "elsewhere");
}

// ── H10 ───────────────────────────────────────────────────────────────────

#[test]
fn a_refresh_after_a_second_init_retires_what_that_init_wrote() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    // This refresh caches `lib.rs` with `alpha`.
    refresh_json(&repo, &data_dir, &[]);
    // The second init stores `beta`; then the file returns to its cached
    // bytes, so a cache kept across the init would report nothing to retire.
    commit_file(&repo, "lib.rs", "pub fn beta() {}\n", "beta");
    init_store(&repo, &data_dir, &[]);
    assert_live(&repo, &data_dir, "beta");
    commit_file(&repo, "lib.rs", "pub fn alpha() {}\n", "alpha again");
    refresh_json(&repo, &data_dir, &[]);
    assert_live(&repo, &data_dir, "alpha");
    assert_no_live_symbol(&repo, &data_dir, "beta");
}

// ── H11 ───────────────────────────────────────────────────────────────────

#[test]
fn refresh_of_a_bounded_store_names_the_bound_and_the_remedy() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    commit_file(&repo, "b.rs", "pub fn beta() {}\n", "two");
    let window_tip = head(&repo);
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &["--max-commits", "2"]);

    // The window reaches HEAD: the history the store holds is current.
    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "current");
    assert_eq!(report["history"]["tip"], window_tip);

    commit_file(&repo, "c.rs", "pub fn gamma() {}\n", "three");
    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "bounded_history");
    assert_eq!(report["history"]["tip"], window_tip);
    assert_eq!(report["history"]["processed_commits"], 0);
    let message = report["history"]["message"].as_str().expect("message");
    assert!(message.contains("eg init"), "{message}");
    assert!(message.contains("--max-commits 2"), "{message}");

    // Text output carries the remedy too.
    let text = eg()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .args(["--format", "text"])
        .output()
        .expect("refresh runs");
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(text.contains("history: bounded_history"), "{text}");
    assert!(text.contains("--max-commits 2"), "{text}");

    // The remedy works: the new commit is in the history.
    init_store(&repo, &data_dir, &["--max-commits", "2"]);
    let report = refresh_json(&repo, &data_dir, &[]);
    assert_eq!(report["history"]["status"], "current");
    assert_eq!(report["history"]["tip"], head(&repo));
    eg().args(["query", "symbol", "gamma", "--at"])
        .arg(head(&repo))
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();
}

// ── H12 ───────────────────────────────────────────────────────────────────

/// Whether `eg query unreferenced` lists `callee`, the only-called-from-`b.rs`
/// function of [`a_deleted_callers_edge_stays_retired`].
fn callee_is_unreferenced(repo: &Path, data_dir: &Path) -> bool {
    let output = eg()
        .current_dir(repo)
        .args(["query", "unreferenced", "--data-dir"])
        .arg(data_dir)
        .output()
        .expect("query runs");
    String::from_utf8_lossy(&output.stdout).contains("callee")
}

/// Deletes the only caller of `callee`, retires it with `retire`, then edits
/// the callee's file and runs `eg init` again.
fn a_deleted_callers_edge_stays_retired(retire: impl Fn(&Path, &Path)) {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("mkdir");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"d\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write");
    std::fs::write(repo.join("src/a.rs"), "pub fn callee() {}\n").expect("write");
    std::fs::write(
        repo.join("src/b.rs"),
        "pub fn caller() { crate::a::callee() }\n",
    )
    .expect("write");
    commit_file(&repo, "src/lib.rs", "pub mod a;\npub mod b;\n", "one");
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);
    assert!(!callee_is_unreferenced(&repo, &data_dir));

    std::fs::remove_file(repo.join("src/b.rs")).expect("remove");
    commit_file(&repo, "src/lib.rs", "pub mod a;\n", "two");
    retire(&repo, &data_dir);
    assert!(callee_is_unreferenced(&repo, &data_dir));

    // This init ingests commit one, and its CALLS edge, again.
    std::fs::write(
        repo.join("src/a.rs"),
        "pub fn callee() {}\npub fn other() {}\n",
    )
    .expect("write");
    init_store(&repo, &data_dir, &[]);
    assert!(
        callee_is_unreferenced(&repo, &data_dir),
        "the deleted caller must not count as a reference again"
    );

    // A caller that really comes back counts again.
    std::fs::write(
        repo.join("src/b.rs"),
        "pub fn caller() { crate::a::callee() }\n",
    )
    .expect("write");
    commit_file(&repo, "src/lib.rs", "pub mod a;\npub mod b;\n", "three");
    init_store(&repo, &data_dir, &[]);
    assert!(!callee_is_unreferenced(&repo, &data_dir));
}

#[test]
fn a_deleted_callers_edge_stays_retired_after_init_then_init() {
    a_deleted_callers_edge_stays_retired(|repo, data_dir| init_store(repo, data_dir, &[]));
}

#[test]
fn a_deleted_callers_edge_stays_retired_after_refresh_then_init() {
    a_deleted_callers_edge_stays_retired(|repo, data_dir| {
        refresh_json(repo, data_dir, &[]);
    });
}

// ── W1 ────────────────────────────────────────────────────────────────────

/// Waits for the next stdout line of the watch process, failing the test if
/// none arrives within a minute (a debug build refresh takes seconds).
fn next_line(lines: &mpsc::Receiver<String>) -> Value {
    let line = lines
        .recv_timeout(Duration::from_mins(1))
        .expect("watch should print a report line");
    serde_json::from_str(&line).expect("each watch line is one JSON object")
}

#[test]
fn watch_refreshes_on_start_edit_and_commit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let data_dir = temp.path().join("store");
    init_store(&repo, &data_dir, &[]);

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("egregore"))
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .args([
            "--format",
            "json",
            "--watch",
            "--poll-interval-ms",
            "100",
            "--max-refreshes",
            "3",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("watch starts");
    let stdout = child.stdout.take().expect("stdout");
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    // 1. Start: history is current. `eg init` writes no file cache, so the
    //    first refresh builds it (every file counts as rebuilt once).
    let start = next_line(&lines);
    assert_eq!(start["history"]["status"], "current", "{start}");
    assert_eq!(start["freshness_after_refresh"], "fresh");

    // 2. An uncommitted edit: lib.rs rebuilt, HEAD unchanged.
    std::fs::write(repo.join("lib.rs"), "pub fn alpha() {}\npub fn beta() {}\n").expect("edit");
    let edit = next_line(&lines);
    assert_eq!(edit["history"]["status"], "head_unchanged", "{edit}");
    assert_eq!(edit["rebuilt_files"], serde_json::json!(["lib.rs"]));
    assert_eq!(edit["freshness_after_refresh"], "stale_dirty");

    // 3. The commit: history advances by one commit, the tree is clean.
    git(&repo, &["commit", "-qam", "two"]);
    let commit = next_line(&lines);
    assert_eq!(commit["history"]["status"], "advanced", "{commit}");
    assert_eq!(commit["history"]["processed_commits"], 1);
    assert_eq!(commit["freshness_after_refresh"], "fresh");

    let status = child.wait().expect("watch exits");
    assert!(status.success(), "watch exits 0 at --max-refreshes");
    assert_eq!(init_exit_code(&repo, &data_dir), 3);
}

// ── W2 / W3 / W4 ──────────────────────────────────────────────────────────

#[test]
fn watch_outside_a_git_tree_exits_2() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("store");
    std::fs::create_dir_all(&data_dir).expect("mkdir");
    let plain = temp.path().join("plain");
    std::fs::create_dir_all(&plain).expect("mkdir");
    let output = eg()
        .arg("refresh")
        .arg(&plain)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--watch")
        .output()
        .expect("runs");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains(r#""code":"not_a_git_repository""#));
}

#[test]
fn watch_of_a_subdirectory_exits_2() {
    // A subdirectory scan walks untracked files the probe cannot see.
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    std::fs::create_dir_all(repo.join("sub")).expect("mkdir");
    let data_dir = temp.path().join("store");
    std::fs::create_dir_all(&data_dir).expect("mkdir");
    let output = eg()
        .arg("refresh")
        .arg(repo.join("sub"))
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--watch")
        .output()
        .expect("runs");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains(r#""code":"watch_requires_repository_root""#)
    );
}

#[test]
fn watch_without_a_store_exits_2_no_prior_scan() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_one_commit(temp.path());
    let output = eg()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(temp.path().join("missing"))
        .arg("--watch")
        .output()
        .expect("runs");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains(r#""code":"no_prior_scan""#));
}

#[test]
fn watch_flags_require_watch() {
    for flag in [
        &["--poll-interval-ms", "500"][..],
        &["--settle-polls", "2"][..],
        &["--max-refreshes", "1"][..],
    ] {
        eg().args(["refresh", ".", "--data-dir", "nowhere"])
            .args(flag)
            .assert()
            .failure()
            .code(2);
    }
}
