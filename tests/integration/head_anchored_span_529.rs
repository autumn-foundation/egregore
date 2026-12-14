//! Issue #529: HEAD-anchored `deps`, `transitive-callees`, `transitive-callers`
//! and `path` must cite a symbol's span from its HEAD version, never from an
//! older commit's version of the same stable ID.
//!
//! Fixture (the issue's churny history): `alpha` sits on line 2 at c1, moves to
//! line 12 at c2 (ten comment lines inserted above it), and is back on line 2 at
//! c3 = HEAD. Before the fix the HEAD-anchored corpus kept every version of an ID
//! that had a HEAD version, and these lanes picked one by record order, so they
//! cited the c2 span (line 12, a comment line at HEAD). Both transports are
//! checked, and must agree byte-for-byte.
#![allow(missing_docs)]

use std::{
    fs,
    path::Path,
    process::{Command as StdCommand, Stdio},
};

use assert_cmd::Command;
use serde_json::Value;

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

fn git(repo: &Path, date: &str, args: &[&str]) -> String {
    let output = StdCommand::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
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

const AT_LINE_2: &str = "pub fn helper() -> u32 { 1 }\npub fn alpha() -> u32 { helper() }\n";
const AT_LINE_12: &str = "pub fn helper() -> u32 { 1 }\n//\n//\n//\n//\n//\n//\n//\n//\n//\n//\npub fn alpha() -> u32 { helper() }\n";

struct Fixture {
    _dir: tempfile::TempDir,
    graph: String,
    data_dir: String,
    head: String,
}

/// Builds the c1/c2/c3 repository, runs `scan-history`, and ingests the graph
/// into an embedded store.
fn churny_fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("r");
    fs::create_dir_all(&repo).expect("repo dir");
    let d0 = "2026-01-01T00:00:00Z";
    git(&repo, d0, &["init", "-q", "-b", "main"]);
    git(&repo, d0, &["config", "user.name", "A"]);
    git(&repo, d0, &["config", "user.email", "a@example.invalid"]);
    git(&repo, d0, &["config", "commit.gpgsign", "false"]);
    let mut head = String::new();
    for (date, body, msg) in [
        ("2026-01-01T00:00:00Z", AT_LINE_2, "c1"),
        ("2026-01-02T00:00:00Z", AT_LINE_12, "c2"),
        ("2026-01-03T00:00:00Z", AT_LINE_2, "c3"),
    ] {
        fs::write(repo.join("lib.rs"), body).expect("write lib.rs");
        git(&repo, date, &["add", "lib.rs"]);
        git(&repo, date, &["commit", "-q", "-m", msg]);
        head = git(&repo, date, &["rev-parse", "HEAD"]);
    }

    let graph = dir.path().join("h.jsonl");
    let data_dir = dir.path().join("st");
    let graph = graph.to_str().expect("utf-8").to_owned();
    let data_dir = data_dir.to_str().expect("utf-8").to_owned();
    egregore()
        .args([
            "scan-history",
            repo.to_str().expect("utf-8"),
            "--out",
            &graph,
        ])
        .assert()
        .success();
    egregore()
        .args([
            "ingest",
            &graph,
            "--adapter",
            "embedded",
            "--data-dir",
            &data_dir,
        ])
        .assert()
        .success();
    Fixture {
        _dir: dir,
        graph,
        data_dir,
        head,
    }
}

fn run(args: &[&str]) -> String {
    let output = egregore().args(args).output().expect("query runs");
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8")
}

/// Collects every `alpha` object carrying a span anywhere in a JSONL answer.
fn alpha_citations(stdout: &str) -> Vec<Value> {
    fn walk(value: &Value, out: &mut Vec<Value>) {
        match value {
            Value::Object(map) => {
                if map.get("name").and_then(Value::as_str) == Some("alpha")
                    && map.contains_key("span")
                {
                    out.push(value.clone());
                }
                map.values().for_each(|v| walk(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let value: Value = serde_json::from_str(line).expect("JSONL line");
        walk(&value, &mut out);
    }
    out
}

fn assert_cites_head_span(lane: &[&str], fixture: &Fixture) {
    let mut answers = Vec::new();
    for transport in [
        ["--graph", fixture.graph.as_str()],
        ["--data-dir", fixture.data_dir.as_str()],
    ] {
        let mut args = lane.to_vec();
        args.extend(transport);
        let stdout = run(&args);
        let first: Value =
            serde_json::from_str(stdout.lines().next().expect("summary line")).expect("JSON");
        assert_eq!(first["corpus_mode"], "head_anchored", "{args:?}: {first}");
        let cites = alpha_citations(&stdout);
        assert!(!cites.is_empty(), "{args:?} cites no alpha span: {stdout}");
        for cite in &cites {
            assert_eq!(
                cite["span"]["start_line"], 2,
                "{args:?} cited a non-HEAD alpha span: {cite}"
            );
            if let Some(commit) = cite.get("git_commit") {
                assert_eq!(commit, fixture.head.as_str(), "{args:?}: {cite}");
            }
        }
        answers.push(stdout);
    }
    assert_eq!(
        answers[0], answers[1],
        "{lane:?}: --graph and --data-dir answers differ"
    );
}

#[test]
fn head_anchored_lanes_cite_the_head_version_span() {
    let fixture = churny_fixture();
    // The differential oracle from the issue: `query symbol` already answers
    // line 2, so the lanes below must agree with it.
    let symbol = run(&["query", "symbol", "alpha", "--graph", &fixture.graph]);
    assert!(
        alpha_citations(&symbol)
            .iter()
            .all(|c| c["span"]["start_line"] == 2),
        "query symbol oracle moved: {symbol}"
    );

    assert_cites_head_span(&["query", "deps", "alpha"], &fixture);
    assert_cites_head_span(&["query", "transitive-callees", "alpha"], &fixture);
    assert_cites_head_span(&["query", "transitive-callers", "helper"], &fixture);
    assert_cites_head_span(&["query", "path", "alpha", "helper"], &fixture);
}
