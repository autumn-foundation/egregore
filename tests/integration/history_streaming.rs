#![allow(missing_docs)]

//! Bounded-memory `scan-history` (issue #519).
//!
//! History replay used to hold every commit's records in one in-memory graph
//! and serialize the whole sorted output at the end, so RAM grew with
//! commits × tree size (a few commits of this repository OOM-killed a 15 GB
//! container). The streamed writer replays one commit at a time, spills to
//! disk, and k-way merges sorted runs. It writes per-commit deltas, so these
//! tests pin that the streamed output, rebuilt to every commit's full state,
//! is IDENTICAL to the old in-memory replay → redact → `to_jsonl` sequence,
//! for every window form, under a run budget small enough to force many
//! spilled runs.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use aletheia_egregore::history::{
    HistoryWalk, HistoryWindow, scan_repository_history_with_window, write_repository_history_jsonl,
};
use aletheia_egregore::{Graph, GraphRecord, redaction::redact_code_graph};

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

fn write(repo: &Path, relative: &str, contents: &str) {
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

/// A multi-file, multi-language history with cross-file calls (including an
/// ambiguous one), a deletion, a manifest, and a committed secret so the
/// per-commit redaction diagnostic is exercised.
fn seed_repo(repo: &Path) -> Vec<String> {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph Test"]);
    git(repo, &["config", "core.autocrlf", "false"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    let mut shas = Vec::new();
    write(
        repo,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write(
        repo,
        "src/lib.rs",
        "pub mod a;\npub mod b;\npub fn root() -> u32 { a::new() + b::new() }\n",
    );
    write(repo, "src/a.rs", "pub fn new() -> u32 { 1 }\n");
    write(repo, "src/b.rs", "pub fn new() -> u32 { 2 }\n");
    shas.push(commit(repo, "seed", 1));
    write(
        repo,
        "src/c.rs",
        "pub fn caller() -> u32 { new() }\n// API_KEY=\"hunterSECRETtokenValueLong123\"\npub const TOKEN: &str = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\";\n",
    );
    write(repo, "tool.py", "def helper():\n    return 1\n");
    shas.push(commit(repo, "add c and python", 2));
    write(
        repo,
        "src/a.rs",
        "pub fn new() -> u32 { 10 }\npub fn other() -> u32 { new() }\n",
    );
    shas.push(commit(repo, "modify a", 3));
    fs::remove_file(repo.join("src/b.rs")).expect("rm");
    write(
        repo,
        "src/lib.rs",
        "pub mod a;\npub fn root() -> u32 { a::new() }\n",
    );
    shas.push(commit(repo, "delete b", 4));
    write(
        repo,
        "web/app.ts",
        "export function boot(): number { return 1; }\n",
    );
    shas.push(commit(repo, "add ts", 5));
    shas
}

/// The pre-#519 `scan-history` output: in-memory replay, whole-graph
/// redaction, `Graph::to_jsonl`.
fn in_memory_jsonl(repo: &Path, window: &HistoryWindow, raw_literals: bool) -> String {
    let graph = scan_repository_history_with_window(repo, None, window).expect("replay");
    let identity = aletheia_egregore::identity::compute_repository_identity(repo, None);
    let repository_id = identity.id;
    let mut records = graph.into_records();
    redact_code_graph(&mut records, raw_literals, &repository_id);
    Graph::from_records(records).to_jsonl().expect("jsonl")
}

/// The streamed (delta-encoded) output rebuilt to every commit's full
/// state, in canonical file order, with the delta markers removed: the
/// bytes a full-copy replay writes.
fn materialized_jsonl(streamed: &str) -> String {
    let records = aletheia_egregore::adapters::records_from_jsonl(streamed).expect("parse");
    let records = aletheia_egregore::history_delta::materialize(records)
        .into_iter()
        .map(|mut record| {
            if let GraphRecord::Node { history_delta, .. } = &mut record {
                *history_delta = None;
            }
            record
        })
        .collect();
    Graph::from_records(records).to_jsonl().expect("jsonl")
}

fn streamed_jsonl(
    repo: &Path,
    window: &HistoryWindow,
    raw_literals: bool,
    budget: usize,
) -> String {
    let out_dir = tempfile::tempdir().expect("out dir");
    let out = out_dir.path().join("history.jsonl");
    let stats = write_repository_history_jsonl(
        repo,
        None,
        window,
        HistoryWalk::Topo,
        raw_literals,
        &out,
        budget,
    )
    .expect("streamed replay");
    let text = fs::read_to_string(&out).expect("read output");
    assert_eq!(stats.records, text.lines().count());
    // The spill directory is removed: only the output remains.
    let leftovers: Vec<_> = fs::read_dir(out_dir.path())
        .expect("ls")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(leftovers, vec![std::ffi::OsString::from("history.jsonl")]);
    text
}

#[test]
fn streamed_history_materializes_to_the_in_memory_replay_for_every_window() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let shas = seed_repo(&repo);
    let windows = [
        HistoryWindow::Full,
        HistoryWindow::Count { max_commits: 2 },
        HistoryWindow::Since {
            instant: "2026-01-03T00:00:00Z".to_owned(),
        },
        HistoryWindow::Range {
            from: Some(shas[1].clone()),
            to: Some(shas[3].clone()),
        },
    ];
    for window in &windows {
        for raw_literals in [false, true] {
            let expected = in_memory_jsonl(&repo, window, raw_literals);
            // One run (everything fits) and a budget that spills every few
            // lines must both rebuild the in-memory bytes exactly, and write
            // fewer records than the full copy.
            for budget in [usize::MAX, 512] {
                let streamed = streamed_jsonl(&repo, window, raw_literals, budget);
                assert_eq!(
                    materialized_jsonl(&streamed),
                    expected,
                    "window {window:?}, raw_literals {raw_literals}, budget {budget}"
                );
                if !matches!(window, HistoryWindow::Count { .. }) {
                    assert!(
                        streamed.lines().count() < expected.lines().count(),
                        "window {window:?}: deltas must be smaller than the full copy"
                    );
                }
            }
        }
    }
}

#[test]
fn streamed_history_keeps_the_per_commit_redaction_diagnostic() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let text = materialized_jsonl(&streamed_jsonl(&repo, &HistoryWindow::Full, false, 256));
    assert!(
        !text.contains("hunterSECRETtokenValueLong123"),
        "a committed secret must never reach the streamed output"
    );
    let redaction_diagnostics = text
        .lines()
        .filter(|line| line.contains("\"redaction_evidence\""))
        .count();
    // The secret lives in src/c.rs from commit 2 onward: one diagnostic per
    // commit that carries it (commits 2..=5), never one merged across commits.
    assert_eq!(
        redaction_diagnostics, 4,
        "one redaction diagnostic per commit"
    );
}

#[test]
fn eg_scan_history_streams_and_validates_clean() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let out = temp.path().join("history.graph.jsonl");
    assert_cmd::Command::cargo_bin("egregore")
        .expect("binary")
        .arg("scan-history")
        .arg(&repo)
        .arg("--out")
        .arg(&out)
        .arg("--no-index")
        .assert()
        .success();
    let expected = in_memory_jsonl(&repo, &HistoryWindow::Full, false);
    assert_eq!(
        materialized_jsonl(&fs::read_to_string(&out).expect("read")),
        expected
    );
    assert_cmd::Command::cargo_bin("egregore")
        .expect("binary")
        .arg("validate")
        .arg(&out)
        .assert()
        .success();
    // No spill directory is left beside the output.
    let stray: Vec<_> = fs::read_dir(temp.path())
        .expect("ls")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(".egregore-"))
        .collect();
    assert!(stray.is_empty(), "spill directories left behind: {stray:?}");
}
