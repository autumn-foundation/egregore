//! Issue #585: `eg query symbols` over a `scan-history` store must not list
//! deleted symbols as live nor return one row per historical version.
//!
//! Like `eg query symbol` (issue #456), the lane HEAD-anchors by default: each
//! live symbol is one row at its HEAD version, and a matching symbol the
//! current code no longer has comes back once, after the live rows, as a
//! `status: "deleted"` row (deleted code stays searchable, never answered as
//! live). `--all-history` opts into the union of every commit snapshot.
#![allow(clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command as StdCommand, Stdio},
};

use assert_cmd::Command;
use serde_json::Value;

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

fn git(repo: &Path, args: &[&str], date: Option<&str>) -> String {
    let mut cmd = StdCommand::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "a")
        .env("GIT_AUTHOR_EMAIL", "a@x.test")
        .env("GIT_COMMITTER_NAME", "a")
        .env("GIT_COMMITTER_EMAIL", "a@x.test")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null());
    if let Some(date) = date {
        cmd.env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let out = cmd.output().expect("git should run");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

struct Fixture {
    temp: tempfile::TempDir,
    graph: PathBuf,
    c1: String,
    c2: String,
}

/// The issue's two-commit repro: c1 defines `a::keep`, `a::drop_me` and
/// `b::gone`; c2 removes `drop_me` from `src/a.rs` and deletes `src/b.rs`.
fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    git(&repo, &["init", "-q", "-b", "main"], None);
    fs::write(
        repo.join("src/a.rs"),
        "pub fn keep() {}\npub fn drop_me() {}\n",
    )
    .expect("write a.rs");
    fs::write(repo.join("src/b.rs"), "pub fn gone() {}\n").expect("write b.rs");
    git(&repo, &["add", "-A"], None);
    git(
        &repo,
        &["commit", "-qm", "c1"],
        Some("2026-01-01T00:00:00Z"),
    );
    let c1 = git(&repo, &["rev-parse", "HEAD"], None);
    // c2 also moves `keep` down a line so its HEAD span differs from c1's.
    fs::write(repo.join("src/a.rs"), "\npub fn keep() {}\n").expect("rewrite a.rs");
    git(&repo, &["rm", "-q", "src/b.rs"], None);
    git(&repo, &["add", "-A"], None);
    git(
        &repo,
        &["commit", "-qm", "c2"],
        Some("2026-01-02T00:00:00Z"),
    );
    let c2 = git(&repo, &["rev-parse", "HEAD"], None);
    let graph = temp.path().join("g.jsonl");
    egregore()
        .arg("scan-history")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    Fixture {
        temp,
        graph,
        c1,
        c2,
    }
}

fn rows(store_flag: &str, store: &Path, extra: &[&str]) -> (Vec<Value>, String) {
    let out = egregore()
        .args(["query", "symbols", "*"])
        .args(extra)
        .arg(store_flag)
        .arg(store)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).expect("utf8");
    let rows = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("JSON row"))
        .collect();
    (rows, text)
}

fn summary(rows: &[Value]) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|r| {
            (
                r["name"].as_str().expect("name").to_owned(),
                r["git_commit"].as_str().unwrap_or("").to_owned(),
                r["status"].as_str().unwrap_or("live").to_owned(),
            )
        })
        .collect()
}

fn assert_head_anchored(fx: &Fixture, rows: &[Value]) {
    let got = summary(rows);
    assert_eq!(
        got,
        vec![
            ("a::keep".to_owned(), fx.c2.clone(), "live".to_owned()),
            ("a::drop_me".to_owned(), fx.c1.clone(), "deleted".to_owned()),
            ("b::gone".to_owned(), fx.c1.clone(), "deleted".to_owned()),
        ],
        "{rows:#?}"
    );
    // The single live row cites HEAD's span, never the stale c1 one.
    assert_eq!(rows[0]["span"]["start_line"], 2, "{}", rows[0]);
    for row in &rows[1..] {
        assert_eq!(row["deletion"]["basis"], "commit", "{row}");
        assert_eq!(
            row["deletion"]["deleted_in_commit"],
            fx.c2.as_str(),
            "{row}"
        );
    }
    for row in rows {
        assert_eq!(row["corpus_mode"], "head_anchored", "{row}");
    }
}

#[test]
fn symbols_default_head_anchors_and_marks_deleted() {
    let fx = fixture();
    let (rows, _) = rows("--graph", &fx.graph, &[]);
    assert_head_anchored(&fx, &rows);
    assert!(rows.iter().all(|r| r["corpus_mode_source"] == "default"));
}

#[test]
fn symbols_explicit_at_head_matches_default() {
    let fx = fixture();
    let (rows, _) = rows("--graph", &fx.graph, &["--at-head"]);
    assert_head_anchored(&fx, &rows);
    assert!(
        rows.iter()
            .all(|r| r["corpus_mode_source"] == "explicit_flag")
    );
}

#[test]
fn symbols_pattern_narrows_deleted_rows_too() {
    let fx = fixture();
    let out = egregore()
        .args(["query", "symbols", "gone", "--graph"])
        .arg(&fx.graph)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let rows: Vec<Value> = String::from_utf8(out)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("JSON row"))
        .collect();
    assert_eq!(
        summary(&rows),
        vec![("b::gone".to_owned(), fx.c1, "deleted".to_owned())]
    );
}

#[test]
fn symbols_all_history_is_the_union_of_every_version() {
    let fx = fixture();
    let (rows, _) = rows("--graph", &fx.graph, &["--all-history"]);
    let mut got = summary(&rows);
    got.sort();
    let mut want = vec![
        ("a::drop_me".to_owned(), fx.c1.clone(), "live".to_owned()),
        ("a::keep".to_owned(), fx.c1.clone(), "live".to_owned()),
        ("a::keep".to_owned(), fx.c2.clone(), "live".to_owned()),
        ("b::gone".to_owned(), fx.c1, "live".to_owned()),
    ];
    want.sort();
    assert_eq!(got, want, "{rows:#?}");
    assert!(rows.iter().all(|r| r["corpus_mode"] == "union"));
}

#[test]
fn symbols_conflicting_corpus_flags_are_rejected() {
    let fx = fixture();
    let out = egregore()
        .args([
            "query",
            "symbols",
            "*",
            "--at-head",
            "--all-history",
            "--graph",
        ])
        .arg(&fx.graph)
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let body: Value = serde_json::from_slice(&out).expect("JSON envelope");
    assert_eq!(body["error"]["code"], "unsupported_combination", "{body}");
}

#[test]
fn symbols_default_is_byte_identical_across_runs() {
    let fx = fixture();
    let (_, first) = rows("--graph", &fx.graph, &[]);
    for _ in 0..3 {
        assert_eq!(rows("--graph", &fx.graph, &[]).1, first);
    }
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn symbols_data_dir_matches_graph() {
    let fx = fixture();
    let data_dir = fx.temp.path().join("store");
    egregore()
        .arg("ingest")
        .arg(&fx.graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();
    let (store_rows, store_text) = rows("--data-dir", &data_dir, &[]);
    assert_head_anchored(&fx, &store_rows);
    assert_eq!(store_text, rows("--graph", &fx.graph, &[]).1);
}
