#![allow(missing_docs)]

//! Per-commit history deltas (ADR 0009).
//!
//! `eg scan-history` writes only what changed at each commit. These tests pin
//! the reader contract: every lane answers over a delta graph, and over a
//! store it was ingested into, exactly as over a full-copy replay of the same
//! history, at every commit, including deleted and re-added symbols; and a
//! resumed replay continues the chain.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use aletheia_egregore::history::{HistoryWindow, scan_repository_history_with_window};
use aletheia_egregore::{Graph, GraphRecord, redaction::redact_code_graph};

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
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

fn write(repo: &Path, relative: &str, contents: &str) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
}

fn commit(repo: &Path, message: &str, day: u32) -> String {
    git(repo, &["add", "-A"]);
    let date = format!("2026-02-{day:02}T00:00:00Z");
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

fn init_repo(repo: &Path) {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph"]);
    write(
        repo,
        "Cargo.toml",
        "[package]\nname = \"deltas\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
}

/// The first commits: `helper` is added, then a commit that touches only an
/// unrelated file, then `helper` is deleted.
fn seed_first_commits(repo: &Path) -> Vec<String> {
    init_repo(repo);
    let mut shas = Vec::new();
    write(
        repo,
        "src/lib.rs",
        "pub mod util;\npub fn entry() -> u32 { util::helper() + util::other() }\n",
    );
    write(
        repo,
        "src/util.rs",
        "pub fn helper() -> u32 { 1 }\npub fn other() -> u32 { 2 }\n",
    );
    shas.push(commit(repo, "add helper", 1));
    write(repo, "README.md", "unrelated\n");
    shas.push(commit(repo, "touch readme", 2));
    write(
        repo,
        "src/lib.rs",
        "pub mod util;\npub fn entry() -> u32 { util::other() }\n",
    );
    write(repo, "src/util.rs", "pub fn other() -> u32 { 2 }\n");
    shas.push(commit(repo, "delete helper", 3));
    shas
}

/// Later commits: `helper` comes back, then `other` changes body.
fn seed_later_commits(repo: &Path) -> Vec<String> {
    let mut shas = Vec::new();
    write(
        repo,
        "src/lib.rs",
        "pub mod util;\npub fn entry() -> u32 { util::helper() + util::other() }\n",
    );
    write(
        repo,
        "src/util.rs",
        "pub fn helper() -> u32 { 1 }\npub fn other() -> u32 { 2 }\n",
    );
    shas.push(commit(repo, "re-add helper", 4));
    write(
        repo,
        "src/util.rs",
        "pub fn helper() -> u32 { 1 }\npub fn other() -> u32 { 3 + helper() }\n",
    );
    shas.push(commit(repo, "change other", 5));
    shas
}

fn eg(args: &[&str]) -> (String, i32) {
    let output = assert_cmd::Command::cargo_bin("egregore")
        .expect("binary")
        .args(args)
        .output()
        .expect("run eg");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

fn path_arg(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

/// The pre-delta `scan-history` output: in-memory full-copy replay,
/// redaction, canonical JSONL.
fn full_copy_jsonl(repo: &Path) -> String {
    let graph =
        scan_repository_history_with_window(repo, None, &HistoryWindow::Full).expect("replay");
    let identity = aletheia_egregore::identity::compute_repository_identity(repo, None);
    let mut records = graph.into_records();
    redact_code_graph(&mut records, false, &identity.id);
    Graph::from_records(records).to_jsonl().expect("jsonl")
}

fn scan_history(repo: &Path, out: &Path, resume_from: Option<&Path>) {
    let mut args = vec![
        "scan-history",
        path_arg(repo),
        "--out",
        path_arg(out),
        "--no-index",
    ];
    if let Some(frontier) = resume_from {
        args.extend(["--resume-from", path_arg(frontier)]);
    }
    let (_, code) = eg(&args);
    assert_eq!(code, 0, "scan-history {args:?}");
}

fn ingest(graph: &Path, data_dir: &Path) {
    let (_, code) = eg(&[
        "ingest",
        path_arg(graph),
        "--adapter",
        "embedded",
        "--data-dir",
        path_arg(data_dir),
        "--no-index",
    ]);
    assert_eq!(code, 0, "ingest {}", graph.display());
}

fn assert_same_answers(got: &[(String, String, i32)], want: &[(String, String, i32)]) {
    assert_eq!(got.len(), want.len());
    for (got, want) in got.iter().zip(want) {
        assert_eq!(got, want, "answers differ for {}", want.0);
    }
    // The comparison is not vacuous: every lane answers somewhere, and only
    // `util::helper` at the commit that deleted it is a no-match.
    let failures: Vec<&String> = want
        .iter()
        .filter(|(_, _, code)| *code != 0)
        .map(|(query, _, _)| query)
        .collect();
    assert!(
        failures
            .iter()
            .all(|query| query.contains("util::helper") && query.contains("--at")),
        "unexpected failures: {failures:?}"
    );
    assert_eq!(failures.len(), 1, "{failures:?}");
}

/// The answers compared at every commit: one lane per read shape.
fn answers(source: &[&str], shas: &[String]) -> Vec<(String, String, i32)> {
    let mut out = Vec::new();
    for sha in shas {
        for query in [
            vec!["query", "symbol", "util::helper", "--at", sha],
            vec!["query", "symbol", "util::other", "--at", sha],
            vec!["query", "deps", "entry", "--at", sha],
        ] {
            let mut args = query.clone();
            args.extend_from_slice(source);
            let (stdout, code) = eg(&args);
            out.push((format!("{query:?}"), stdout, code));
        }
    }
    for query in [
        vec!["query", "symbol", "util::helper"],
        vec!["query", "deps", "entry"],
        vec!["query", "lifeline", "util::helper"],
    ] {
        let mut args = query.clone();
        args.extend_from_slice(source);
        let (stdout, code) = eg(&args);
        out.push((format!("{query:?}"), stdout, code));
    }
    out
}

#[test]
fn delta_history_answers_like_the_full_copy_replay() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let mut shas = seed_first_commits(&repo);
    shas.extend(seed_later_commits(&repo));

    let delta = temp.path().join("delta.jsonl");
    scan_history(&repo, &delta, None);
    let full = temp.path().join("full.jsonl");
    let full_text = full_copy_jsonl(&repo);
    fs::write(&full, &full_text).expect("write full copy");

    let delta_text = fs::read_to_string(&delta).expect("read delta");
    assert!(
        delta_text.lines().count() < full_text.lines().count(),
        "deltas ({}) must be smaller than the full copy ({})",
        delta_text.lines().count(),
        full_text.lines().count()
    );
    let markers = aletheia_egregore::adapters::records_from_jsonl(&delta_text)
        .expect("parse")
        .iter()
        .filter(|record| record.history_delta().is_some())
        .count();
    assert_eq!(markers, shas.len(), "one delta marker per commit");
    let (_, code) = eg(&["validate", path_arg(&delta)]);
    assert_eq!(code, 0, "a delta graph validates clean");

    let reference = answers(&["--graph", path_arg(&full)], &shas);
    assert_same_answers(&answers(&["--graph", path_arg(&delta)], &shas), &reference);

    // A store the deltas were ingested into answers like the `--graph` read.
    if cfg!(feature = "embedded-aletheiadb") {
        let delta_store = temp.path().join("delta-store");
        ingest(&delta, &delta_store);
        assert_same_answers(
            &answers(&["--data-dir", path_arg(&delta_store)], &shas),
            &reference,
        );
    }
}

#[test]
fn deleted_symbol_stays_searchable_over_deltas() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let shas = seed_first_commits(&repo);
    let delta = temp.path().join("delta.jsonl");
    scan_history(&repo, &delta, None);
    // `helper` is gone at HEAD: the default lookup answers it as deleted.
    let (stdout, code) = eg(&[
        "query",
        "symbol",
        "util::helper",
        "--graph",
        path_arg(&delta),
    ]);
    assert_eq!(code, 0, "deleted symbol stays searchable: {stdout}");
    assert!(stdout.contains("\"status\":\"deleted\""), "{stdout}");
    // It is present at the unchanged middle commit, carried from the first.
    let (stdout, code) = eg(&[
        "query",
        "symbol",
        "util::helper",
        "--at",
        &shas[1],
        "--graph",
        path_arg(&delta),
    ]);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains(&shas[1]),
        "carried copy is stamped with its commit"
    );
}

#[test]
fn resumed_replay_continues_the_delta_chain() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let mut shas = seed_first_commits(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    scan_history(&repo, &frontier, None);
    shas.extend(seed_later_commits(&repo));

    let resumed = temp.path().join("resumed.jsonl");
    scan_history(&repo, &resumed, Some(&frontier));
    let fresh = temp.path().join("fresh.jsonl");
    scan_history(&repo, &fresh, None);
    // New commits are appended after the tip, so the resumed deltas are the
    // fresh replay's deltas, byte for byte.
    assert_eq!(
        fs::read_to_string(&resumed).expect("resumed"),
        fs::read_to_string(&fresh).expect("fresh")
    );

    // Ingesting only the new commits' lines on top of the frontier store
    // answers like the fresh store (the serve feed's incremental path).
    let frontier_text = fs::read_to_string(&frontier).expect("frontier");
    let prior: std::collections::BTreeSet<&str> = frontier_text.lines().collect();
    let resumed_text = fs::read_to_string(&resumed).expect("resumed");
    let new_lines: Vec<&str> = resumed_text
        .lines()
        .filter(|line| !prior.contains(line))
        .collect();
    let new_records = aletheia_egregore::adapters::records_from_jsonl(&new_lines.join("\n"))
        .expect("parse new lines");
    let first_new_marker = new_records
        .iter()
        .filter_map(GraphRecord::history_delta)
        .find(|marker| marker.base_commit.as_deref() == Some(shas[2].as_str()))
        .expect("first new commit is encoded against the frontier tip");
    assert!(
        first_new_marker.retired.iter().any(|id| id.contains(':')),
        "the tip's commit node is retired"
    );
    if !cfg!(feature = "embedded-aletheiadb") {
        return;
    }
    let increment = temp.path().join("increment.jsonl");
    fs::write(&increment, format!("{}\n", new_lines.join("\n"))).expect("write increment");
    let store = temp.path().join("store");
    ingest(&frontier, &store);
    ingest(&increment, &store);
    assert_same_answers(
        &answers(&["--data-dir", path_arg(&store)], &shas),
        &answers(&["--graph", path_arg(&fresh)], &shas),
    );
}

#[test]
fn a_shifted_history_window_ingests_over_the_earlier_window() {
    // The serve feed's bounded replay: each run replays the newest commits
    // only, so the window's first commit is re-rooted (a full copy with an
    // empty marker) when the window moves. Its commit node is then stored
    // twice at one commit, and an edge of a later commit that names it
    // must still resolve.
    if !cfg!(feature = "embedded-aletheiadb") {
        return;
    }
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let mut shas = seed_first_commits(&repo);
    let store = temp.path().join("store");
    let first = temp.path().join("first.jsonl");
    let (_, code) = eg(&[
        "scan-history",
        path_arg(&repo),
        "--max-commits",
        "3",
        "--out",
        path_arg(&first),
        "--no-index",
    ]);
    assert_eq!(code, 0, "first window");
    // Commits 1..=3; the shifted window is 3..=5, so commit 3 overlaps.
    ingest(&first, &store);

    shas.extend(seed_later_commits(&repo));
    let shifted = temp.path().join("shifted.jsonl");
    let (_, code) = eg(&[
        "scan-history",
        path_arg(&repo),
        "--max-commits",
        "3",
        "--out",
        path_arg(&shifted),
        "--no-index",
    ]);
    assert_eq!(code, 0, "shifted window");
    ingest(&shifted, &store);

    let head = shas.last().expect("head");
    let (stdout, code) = eg(&[
        "query",
        "symbol",
        "util::other",
        "--at",
        head,
        "--data-dir",
        path_arg(&store),
    ]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains(head.as_str()), "{stdout}");
}
