//! A file that parses with errors says so (issue #777).
//!
//! Tree-sitter recovers from a syntax error by leaving code out, so functions
//! next to it can have no record. The file then has a `syntax_error` marker,
//! and no answer about it says `complete`.
#![allow(missing_docs)]

use std::{fs, path::Path, process::Command};

use aletheia_egregore::{
    EdgeLabel, GraphRecord, NodeKind, SourceSpan, scan_repository_at_with_override,
    scan_repository_history_with_override,
};
use assert_cmd::Command as CargoCommand;
use serde_json::Value;

const RUST_CONFLICT: &str = "pub fn keep() {}\n<<<<<<< HEAD\npub fn ours() {}\n=======\n\
                             pub fn theirs() {}\n>>>>>>> side\npub fn after() {}\n";

struct Marker {
    id: String,
    path: String,
    span: SourceSpan,
    summary: String,
}

/// The syntax-error markers of `records`. Each one is contained by its file.
fn markers(records: &[GraphRecord]) -> Vec<Marker> {
    let found: Vec<Marker> = records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::Diagnostic,
                name: Some(name),
                repo_relative_path: Some(path),
                span: Some(span),
                summary,
                ..
            } if name == "syntax_error" => Some(Marker {
                id: id.clone(),
                path: path.clone(),
                span: *span,
                summary: summary.clone(),
            }),
            _ => None,
        })
        .collect();
    for marker in &found {
        assert!(
            records.iter().any(|record| matches!(
                record,
                GraphRecord::Edge { label: EdgeLabel::Contains, target, .. } if *target == marker.id
            )),
            "{} has no owner",
            marker.path
        );
    }
    found
}

fn scan(files: &[(&str, &str)]) -> (tempfile::TempDir, Vec<GraphRecord>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).expect("repo dir");
    for (path, text) in files {
        fs::write(repo.join(path), text).expect("source file");
    }
    let graph = scan_repository_at_with_override(&repo, "2026-01-01T00:00:00Z", Some("demo"))
        .expect("the tree scans");
    fs::write(
        dir.path().join("graph.jsonl"),
        graph.to_jsonl().expect("graph serializes"),
    )
    .expect("graph file");
    (dir, graph.records().to_vec())
}

fn query(dir: &Path, args: &[&str]) -> Vec<Value> {
    let output = CargoCommand::cargo_bin("egregore")
        .expect("binary")
        .arg("query")
        .args(args)
        .arg("--graph")
        .arg(dir.join("graph.jsonl"))
        .output()
        .expect("query runs");
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON row"))
        .collect()
}

#[test]
fn a_conflict_leaves_a_marker_at_the_first_error_in_every_language() {
    let conflict = |ours: &str, theirs: &str, keep: &str| {
        format!("{keep}<<<<<<< HEAD\n{ours}=======\n{theirs}>>>>>>> side\n")
    };
    let python = conflict("def b(): pass\n", "def c(): pass\n", "def a(): pass\n");
    let go = conflict("func b() {}\n", "func c() {}\n", "package p\nfunc a() {}\n");
    let ts = conflict(
        "function b() {}\n",
        "function c() {}\n",
        "function a() {}\n",
    );
    let files = [
        ("a.rs", RUST_CONFLICT),
        ("b.py", python.as_str()),
        ("c.go", go.as_str()),
        ("d.ts", ts.as_str()),
        ("e.tsx", ts.as_str()),
    ];
    let (_dir, records) = scan(&files);
    let found = markers(&records);
    let paths: Vec<&str> = found.iter().map(|marker| marker.path.as_str()).collect();
    assert_eq!(paths, ["a.rs", "b.py", "c.go", "d.ts", "e.tsx"]);
    for (marker, (path, text)) in found.iter().zip(files) {
        assert!(marker.summary.starts_with("syntax error: "), "{path}");
        assert!(marker.span.end_byte <= text.len(), "{path}");
        assert!(
            marker.span.start_byte <= text.find("<<<").unwrap() + 7,
            "{path}: {:?}",
            marker.span
        );
    }
}

#[test]
fn code_that_parses_has_no_marker() {
    let (_dir, records) = scan(&[
        (
            "a.rs",
            "fn f(e: E) { match e { E::A { a, #[cfg(x)] b, .. } => {} } }\n",
        ),
        ("b.py", "def a(): pass\n"),
        ("c.go", "package p\nfunc a() {}\n"),
        ("d.ts", "export function a() {}\n"),
        ("empty.rs", ""),
    ]);
    assert!(markers(&records).is_empty());
}

#[test]
fn a_token_that_the_parser_had_to_add_is_an_error_too() {
    let (_dir, records) = scan(&[("a.rs", "pub fn a() { let x = 1 }\n")]);
    let found = markers(&records);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].span.start_line, 1);
}

#[test]
fn no_answer_about_a_broken_file_says_complete() {
    let (dir, _records) = scan(&[
        ("a.rs", "pub fn keep() {}\n<\npub fn lost() {}\n"),
        ("b.rs", "pub fn whole() {}\n"),
    ]);
    let dir = dir.path();
    let broken = query(dir, &["file", "a.rs"]);
    assert!(!broken.is_empty());
    for row in &broken {
        assert_eq!(row["extraction_completeness"], "partial");
        assert_eq!(row["diagnostics"][0]["repo_relative_path"], "a.rs");
    }
    assert_eq!(
        query(dir, &["symbol", "keep"])[0]["extraction_completeness"],
        "partial"
    );
    let gaps = query(dir, &["diagnostics", "--file", "a.rs"]);
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0]["name"], "syntax_error");
    assert!(gaps[0]["repository_id"].is_string());

    assert_eq!(
        query(dir, &["file", "b.rs"])[0]["extraction_completeness"],
        "complete"
    );
    assert_eq!(
        query(dir, &["diagnostics", "--file", "b.rs"])[0]["empty_reason"],
        "no_gaps_in_scope"
    );
}

#[test]
fn a_replay_marks_the_commit_with_the_error_and_not_the_one_that_fixes_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "{args:?}");
    };
    git(&["init", "-q"]);
    for (text, message) in [(RUST_CONFLICT, "broken"), ("pub fn keep() {}\n", "fixed")] {
        fs::write(repo.join("a.rs"), text).expect("source file");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", message]);
    }
    let graph = scan_repository_history_with_override(repo, Some("demo")).expect("replay");
    let found = markers(graph.records());
    assert_eq!(found.len(), 1);
    // The fix retires the marker.
    let jsonl = graph.to_jsonl().expect("graph serializes");
    fs::write(repo.join("graph.jsonl"), jsonl).expect("graph file");
    assert_eq!(
        query(repo, &["diagnostics", "--file", "a.rs"])[0]["empty_reason"],
        "no_gaps_in_scope"
    );
}
