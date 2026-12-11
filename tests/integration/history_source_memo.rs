#![allow(missing_docs)]

//! History replay reuses an unchanged blob's extraction across commits.
//!
//! `scan-history` keys each source extraction by `(path, blob OID)` and reuses
//! it at the next commit when neither changed, instead of re-reading and
//! re-parsing every file of every tree. These tests pin that the reuse is
//! invisible: every commit's records in a full replay are IDENTICAL to a
//! one-commit window replay of that same commit (which starts with an empty
//! memo and so extracts every blob fresh), across a modify, a revert to an
//! earlier blob, a same-content rename, a delete and a re-add, and a
//! non-UTF-8 blob that must still get its own diagnostic at every commit.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use aletheia_egregore::GraphRecord;
use aletheia_egregore::history::{HistoryWindow, scan_repository_history_with_window};
use aletheia_egregore::ir::EdgeLabel;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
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

fn write(repo: &Path, relative: &str, contents: &[u8]) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
}

fn commit(repo: &Path, message: &str, day: u32) -> String {
    git(repo, &["add", "-A"]);
    let date = format!("2026-01-{day:02}T00:00:00Z");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["commit", "-q", "-m", message])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .stdin(Stdio::null())
        .output()
        .expect("git commit");
    assert!(output.status.success(), "commit failed");
    git(repo, &["rev-parse", "HEAD"])
}

const UTIL_A: &[u8] = b"pub fn helper() -> u32 { 1 }\n";
const UTIL_B: &[u8] = b"pub fn helper() -> u32 { 2 }\n\npub fn extra() -> u32 { helper() }\n";
const LIB: &[u8] = b"mod util;\n\npub fn entry() -> u32 { util::helper() }\n";

/// Five commits: add; modify `util.rs`; revert it to its first blob and move
/// `lib.rs` to `moved.rs` unchanged (same blob, new path); delete `util.rs`;
/// re-add it with its first blob. `bad.rs` is non-UTF-8 throughout.
fn seed_repo(repo: &Path) -> Vec<String> {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph Test"]);
    git(repo, &["config", "core.autocrlf", "false"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    let mut shas = Vec::new();
    write(repo, "src/lib.rs", LIB);
    write(repo, "src/util.rs", UTIL_A);
    write(repo, "src/bad.rs", b"pub fn bad() {}\n// \xff\xfe\n");
    shas.push(commit(repo, "add", 1));
    write(repo, "src/util.rs", UTIL_B);
    shas.push(commit(repo, "modify util", 2));
    write(repo, "src/util.rs", UTIL_A);
    fs::remove_file(repo.join("src/lib.rs")).expect("remove lib");
    write(repo, "src/moved.rs", LIB);
    shas.push(commit(repo, "revert util, move lib", 3));
    fs::remove_file(repo.join("src/util.rs")).expect("remove util");
    shas.push(commit(repo, "delete util", 4));
    write(repo, "src/util.rs", UTIL_A);
    shas.push(commit(repo, "re-add util", 5));
    shas
}

fn record_commit(record: &GraphRecord) -> Option<&str> {
    match record {
        GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
            temporal.as_ref().map(|t| t.git_commit.as_str())
        }
        GraphRecord::Tombstone { .. } => None,
    }
}

/// This commit's records, serialized and sorted. `PARENT_OF` edges are left
/// out: a one-commit window deliberately omits them (its parent is outside
/// the window), which is unrelated to source extraction.
fn commit_slice(records: &[GraphRecord], sha: &str) -> Vec<String> {
    let mut slice: Vec<String> = records
        .iter()
        .filter(|record| record_commit(record) == Some(sha))
        .filter(|record| {
            !matches!(
                record,
                GraphRecord::Edge {
                    label: EdgeLabel::ParentOf,
                    ..
                }
            )
        })
        .map(|record| serde_json::to_string(record).expect("serialize"))
        .collect();
    slice.sort();
    slice
}

#[test]
fn full_replay_matches_fresh_per_commit_extraction() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let shas = seed_repo(&repo);

    let full = scan_repository_history_with_window(&repo, None, &HistoryWindow::Full)
        .expect("full replay");
    let full_records = full.records();

    for (index, sha) in shas.iter().enumerate() {
        let window = HistoryWindow::Range {
            from: index.checked_sub(1).map(|parent| shas[parent].clone()),
            to: Some(sha.clone()),
        };
        let fresh =
            scan_repository_history_with_window(&repo, None, &window).expect("window replay");
        let expected = commit_slice(fresh.records(), sha);
        assert!(!expected.is_empty(), "commit {index} replayed no records");
        assert_eq!(
            commit_slice(full_records, sha),
            expected,
            "commit {index} ({sha}) differs between the memoized full replay and a fresh \
             one-commit replay"
        );
    }
}

#[test]
fn unchanged_non_utf8_blob_gets_a_diagnostic_at_every_commit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let shas = seed_repo(&repo);

    let full = scan_repository_history_with_window(&repo, None, &HistoryWindow::Full)
        .expect("full replay");
    for sha in &shas {
        let diagnostics = commit_slice(full.records(), sha)
            .into_iter()
            .filter(|line| line.contains("\"non_utf8_source\""))
            .count();
        assert_eq!(diagnostics, 1, "commit {sha} lost its non-UTF-8 diagnostic");
    }
}

#[test]
fn moved_and_readded_blobs_carry_their_own_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let shas = seed_repo(&repo);

    let full = scan_repository_history_with_window(&repo, None, &HistoryWindow::Full)
        .expect("full replay");
    let has_file = |sha: &str, path: &str| {
        commit_slice(full.records(), sha).iter().any(|line| {
            line.contains("\"kind\":\"File\"")
                && line.contains(&format!("\"repo_relative_path\":\"{path}\""))
        })
    };
    // Commit 3 moved lib.rs to moved.rs with the same blob.
    assert!(has_file(&shas[2], "src/moved.rs"));
    assert!(!has_file(&shas[2], "src/lib.rs"));
    // Commit 4 deleted util.rs; commit 5 re-added its first blob.
    assert!(!has_file(&shas[3], "src/util.rs"));
    assert!(has_file(&shas[4], "src/util.rs"));
}
