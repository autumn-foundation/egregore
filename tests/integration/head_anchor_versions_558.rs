//! Issue #558: over a `scan-history` graph, the HEAD-anchored corpus holds ONE
//! observation per live record — the one current at the stamped HEAD — not
//! every historical version of each record that survives to HEAD.
//!
//! The fixture is a real three-commit Git repository with fixed dates:
//!   * c1 writes `lib.rs` (`alpha` on line 1) and `b.rs` (`gamma`);
//!   * c2 pushes `alpha` down to line 2;
//!   * c3 adds `c.rs`, leaving `lib.rs` and `b.rs` untouched.
//!
//! Before the fix `query context alpha` and `query subsystem` listed `alpha`
//! at line 1 (c1) AND line 2, and the untouched `gamma` once per commit, under
//! a `head_anchored` envelope — the same answer as `--all-history`.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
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
        .env("GIT_AUTHOR_NAME", "Snag Fixture")
        .env("GIT_AUTHOR_EMAIL", "snag@example.invalid")
        .env("GIT_COMMITTER_NAME", "Snag Fixture")
        .env("GIT_COMMITTER_EMAIL", "snag@example.invalid")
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

struct Fixture {
    _dir: tempfile::TempDir,
    graph: PathBuf,
    head: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    let (d1, d2, d3) = (
        "2026-01-01T00:00:00Z",
        "2026-01-02T00:00:00Z",
        "2026-01-03T00:00:00Z",
    );
    git(&repo, &["init", "-q", "-b", "main"], d1);
    git(&repo, &["config", "commit.gpgsign", "false"], d1);
    fs::write(repo.join("lib.rs"), "pub fn alpha() -> u32 { 1 }\n").expect("write");
    fs::write(repo.join("b.rs"), "pub fn gamma() -> u32 { 3 }\n").expect("write");
    git(&repo, &["add", "."], d1);
    git(&repo, &["commit", "-q", "-m", "c1"], d1);
    fs::write(repo.join("lib.rs"), "//\npub fn alpha() -> u32 { 1 }\n").expect("write");
    git(&repo, &["commit", "-q", "-am", "c2"], d2);
    fs::write(repo.join("c.rs"), "pub fn delta() {}\n").expect("write");
    git(&repo, &["add", "c.rs"], d3);
    git(&repo, &["commit", "-q", "-m", "c3"], d3);
    let head = git(&repo, &["rev-parse", "HEAD"], d3);

    let graph = dir.path().join("history.jsonl");
    egregore()
        .args(["scan-history", repo.to_str().expect("utf-8"), "--out"])
        .arg(&graph)
        .arg("--no-index")
        .assert()
        .success();
    Fixture {
        _dir: dir,
        graph,
        head,
    }
}

/// Runs `eg query <args> --graph` and parses the JSON answer.
fn query(fx: &Fixture, args: &[&str]) -> Value {
    let out = egregore()
        .arg("query")
        .args(args)
        .arg("--graph")
        .arg(&fx.graph)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).expect("json answer")
}

/// `(start_line, git_commit)` of every source fact named `name`.
fn fact_versions(answer: &Value, name: &str) -> Vec<(u64, String)> {
    let mut versions: Vec<(u64, String)> = answer["source_facts"]
        .as_array()
        .expect("source_facts array")
        .iter()
        .filter(|fact| fact["name"] == name)
        .map(|fact| {
            (
                fact["span"]["start_line"].as_u64().expect("start_line"),
                fact["git_commit"].as_str().expect("git_commit").to_owned(),
            )
        })
        .collect();
    versions.sort();
    versions
}

#[test]
fn context_head_anchored_lists_only_the_head_version() {
    let fx = fixture();
    let answer = query(&fx, &["context", "alpha"]);
    assert_eq!(answer["corpus_mode"], "head_anchored", "{answer}");
    assert_eq!(
        fact_versions(&answer, "alpha"),
        vec![(2, fx.head)],
        "one alpha fact, at its HEAD line"
    );
    assert_eq!(fact_versions(&answer, "lib.rs").len(), 1, "one File fact");
}

#[test]
fn context_all_history_still_lists_every_version() {
    let fx = fixture();
    let answer = query(&fx, &["context", "alpha", "--all-history"]);
    assert_eq!(answer["corpus_mode"], "union", "{answer}");
    let lines: Vec<u64> = fact_versions(&answer, "alpha")
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    assert!(
        lines.contains(&1) && lines.contains(&2),
        "the union keeps the stale c1 span: {lines:?}"
    );
}

#[test]
fn subsystem_head_anchored_lists_each_record_once() {
    let fx = fixture();
    let lib = query(&fx, &["subsystem", "lib.rs"]);
    assert_eq!(lib["corpus_mode"], "head_anchored", "{lib}");
    assert_eq!(
        fact_versions(&lib, "alpha"),
        vec![(2, fx.head.clone())],
        "moved symbol: HEAD span only"
    );

    // `gamma` never changed: one row, not one per commit.
    let b = query(&fx, &["subsystem", "b.rs"]);
    assert_eq!(
        fact_versions(&b, "gamma"),
        vec![(1, fx.head)],
        "untouched symbol: one row"
    );
    assert_eq!(
        fact_versions(&b, "b.rs").len(),
        1,
        "untouched file: one row"
    );
}

#[test]
fn subsystem_all_history_still_lists_every_version() {
    let fx = fixture();
    let b = query(&fx, &["subsystem", "b.rs", "--all-history"]);
    assert_eq!(b["corpus_mode"], "union", "{b}");
    assert!(
        fact_versions(&b, "gamma").len() > 1,
        "the union keeps per-commit versions"
    );
}
