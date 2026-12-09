//! Chunked JSONL ingest (issue #519).
//!
//! `eg ingest --adapter embedded` without `--embed`, and `eg init`'s history
//! batch, stream the graph file from disk in bounded chunks instead of
//! loading it whole. The contract is equivalence: the same store and the same
//! summary as the whole-batch path. A graph that is not in canonical order
//! takes the whole-batch path, so ingesting a canonical graph and a shuffled
//! copy of it pins the two paths against each other on the real store.

#![allow(missing_docs)]
#![cfg(feature = "embedded-aletheiadb")]

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use assert_cmd::Command as CargoCommand;

fn egregore() -> CargoCommand {
    CargoCommand::cargo_bin("egregore").expect("binary should run")
}

fn git(repo: &Path, args: &[&str]) {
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
}

fn write(repo: &Path, relative: &str, contents: &str) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
}

/// Three commits: seed, modify, delete — so the history graph carries
/// several versions per ID and records that leave the tree.
fn seed_repo(repo: &Path) {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph Test"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    write(
        repo,
        "src/lib.rs",
        "pub mod a;\npub mod b;\npub fn root() -> u32 { a::new() + b::new() }\n",
    );
    write(repo, "src/a.rs", "pub fn new() -> u32 { 1 }\n");
    write(repo, "src/b.rs", "pub fn new() -> u32 { 2 }\n");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "seed"]);
    write(
        repo,
        "src/a.rs",
        "pub fn new() -> u32 { 10 }\npub fn other() -> u32 { new() }\n",
    );
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "modify a"]);
    fs::remove_file(repo.join("src/b.rs")).expect("rm");
    write(
        repo,
        "src/lib.rs",
        "pub mod a;\npub fn root() -> u32 { a::new() }\n",
    );
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "delete b"]);
}

fn ingest(graph: &Path, data_dir: &Path) -> String {
    let output = egregore()
        .args(["ingest"])
        .arg(graph)
        .args(["--adapter", "embedded", "--no-index", "--data-dir"])
        .arg(data_dir)
        .output()
        .expect("ingest should run");
    assert!(
        output.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8")
}

fn exported(data_dir: &Path, out: &Path) -> Vec<String> {
    egregore()
        .args(["export", "--data-dir"])
        .arg(data_dir)
        .arg("--out")
        .arg(out)
        .assert()
        .success();
    let mut lines: Vec<String> = fs::read_to_string(out)
        .expect("export")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    lines.sort();
    lines
}

#[test]
fn chunked_and_whole_batch_ingest_build_the_same_store() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let canonical = temp.path().join("history.jsonl");
    egregore()
        .arg("scan-history")
        .arg(&repo)
        .arg("--out")
        .arg(&canonical)
        .arg("--no-index")
        .assert()
        .success();
    // Reversed line order: every class is out of ID order, so this copy
    // takes the whole-batch path.
    let text = fs::read_to_string(&canonical).expect("history");
    let mut lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() > 20, "a history-sized graph");
    lines.reverse();
    let shuffled = temp.path().join("shuffled.jsonl");
    fs::write(&shuffled, lines.join("\n") + "\n").expect("write shuffled");

    let chunked_store = temp.path().join("chunked");
    let whole_store = temp.path().join("whole");
    let chunked_summary = ingest(&canonical, &chunked_store);
    let whole_summary = ingest(&shuffled, &whole_store);
    assert_eq!(chunked_summary, whole_summary, "same ingest summary");
    assert!(chunked_summary.contains("failed: 0"), "{chunked_summary}");

    assert_eq!(
        exported(&chunked_store, &temp.path().join("chunked.export.jsonl")),
        exported(&whole_store, &temp.path().join("whole.export.jsonl")),
        "same store contents"
    );

    // A re-ingest through the chunked path is a no-op upsert.
    let again = ingest(&canonical, &chunked_store);
    assert!(again.contains("inserted: 0"), "{again}");
}

#[test]
fn chunked_ingest_reports_a_bad_line_like_the_whole_batch_path() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph = temp.path().join("bad.jsonl");
    fs::write(&graph, "\n{not json\n").expect("write");
    let output = egregore()
        .args(["ingest"])
        .arg(&graph)
        .args(["--adapter", "embedded", "--no-index", "--data-dir"])
        .arg(temp.path().join("store"))
        .output()
        .expect("ingest should run");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to parse graph JSONL") && stderr.contains("line 2"),
        "{stderr}"
    );
    assert!(
        !temp.path().join("store").exists(),
        "nothing is written for an unparseable graph"
    );
}
