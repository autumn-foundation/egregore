//! Integration tests for `eg query hotspots`: rank live Rust callables by
//! how often their body changed across `scan-history` commits times their
//! structural complexity at the newest indexed commit (the churn x complexity
//! fusion issues #128 and #162 left open).
#![allow(missing_docs)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use aletheia_egregore::scan_repository_history;
use assert_cmd::Command as CargoCommand;

fn egregore() -> CargoCommand {
    CargoCommand::cargo_bin("egregore").expect("binary should be built")
}

fn git<const N: usize>(repo: &Path, args: [&str; N]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git command failed\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("git output should be utf-8")
        .trim()
        .to_owned()
}

fn write(repo: &Path, relative: &str, contents: &str) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("relative path should have parent"))
        .expect("fixture directory should be created");
    fs::write(path, contents).expect("fixture file should be written");
}

fn commit(repo: &Path, message: &str, date: &str) -> String {
    git(repo, ["add", "-A"]);
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["commit", "-m", message])
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .stdin(Stdio::null())
        .output()
        .expect("git commit should execute");
    assert!(
        output.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(repo, ["rev-parse", "HEAD"])
}

/// Three commits:
///
/// - `hot` is edited at c2 and c3 and gains a decision point each time
///   (complexity 2 → 3 → 4): two changes x complexity 4 = score 8.
/// - `simple` is edited at c2 and c3 but stays branch-free: 2 x 1 = 2.
/// - `cold` is the most complex function but never changes after c1: it is
///   complex, not hot, so it never ranks.
/// - `gone` is edited at c2 and its file is deleted at c3: deleted code is
///   absent at the anchor and never ranks as a live hotspot.
fn seed_hotspot_repo(repo: &Path) -> [String; 3] {
    git(repo, ["init"]);
    git(repo, ["config", "user.email", "codegraph@example.invalid"]);
    git(repo, ["config", "user.name", "Codegraph Test"]);
    git(repo, ["config", "core.autocrlf", "false"]);
    git(repo, ["config", "commit.gpgsign", "false"]);

    write(
        repo,
        "src/hot.rs",
        "pub fn hot(x: u32) -> u32 { if x > 1 { 1 } else { 2 } }\n",
    );
    write(repo, "src/simple.rs", "pub fn simple() -> u32 { 1 }\n");
    write(
        repo,
        "src/cold.rs",
        "pub fn cold(x: u32) -> u32 { if x > 1 && x < 5 || x == 9 { for _ in 0..x {} 1 } else { 2 } }\n",
    );
    write(
        repo,
        "src/gone.rs",
        "pub fn gone() -> u32 { if true { 1 } else { 2 } }\n",
    );
    let first = commit(repo, "initial files", "2026-01-01T00:00:00Z");

    write(
        repo,
        "src/hot.rs",
        "pub fn hot(x: u32) -> u32 { if x > 1 && x < 9 { 1 } else { 2 } }\n",
    );
    write(repo, "src/simple.rs", "pub fn simple() -> u32 { 2 }\n");
    write(
        repo,
        "src/gone.rs",
        "pub fn gone() -> u32 { if false { 1 } else { 2 } }\n",
    );
    let second = commit(repo, "edit hot, simple, gone", "2026-01-02T00:00:00Z");

    write(
        repo,
        "src/hot.rs",
        "pub fn hot(x: u32) -> u32 { if x > 1 && x < 9 || x == 0 { 1 } else { 2 } }\n",
    );
    write(repo, "src/simple.rs", "pub fn simple() -> u32 { 3 }\n");
    fs::remove_file(repo.join("src/gone.rs")).expect("gone.rs should be removed");
    let third = commit(
        repo,
        "edit hot, simple; delete gone",
        "2026-01-03T00:00:00Z",
    );

    [first, second, third]
}

fn fixture_history_graph() -> (tempfile::TempDir, PathBuf, [String; 3]) {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    let shas = seed_hotspot_repo(&repo);
    let jsonl = scan_repository_history(&repo)
        .expect("history should scan")
        .to_jsonl()
        .expect("history graph should serialize");
    let graph_path = temp.path().join("history.graph.jsonl");
    fs::write(&graph_path, &jsonl).expect("graph should be written");
    (temp, graph_path, shas)
}

fn run_json(graph: &Path, extra: &[&str]) -> serde_json::Value {
    let output = egregore()
        .args(["query", "hotspots", "--graph"])
        .arg(graph)
        .args(extra)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("stdout should be utf-8");
    serde_json::from_str(stdout.trim()).expect("stdout should be one JSON envelope")
}

fn name_of(row: &serde_json::Value) -> &str {
    row["symbol_name"].as_str().expect("symbol_name")
}

#[test]
fn hotspots_rank_changed_complex_code_over_real_history() {
    let (_temp, graph, shas) = fixture_history_graph();
    let parsed = run_json(&graph, &[]);
    assert_eq!(parsed["ok"], true);
    let result = &parsed["result"];
    let rows = result["symbols"].as_array().expect("symbols array");

    let names: Vec<&str> = rows.iter().map(name_of).collect();
    assert_eq!(rows.len(), 2, "only hot and simple rank, got {names:?}");
    assert!(names[0].ends_with("hot"), "hot ranks first: {names:?}");
    assert!(
        names[1].ends_with("simple"),
        "simple ranks second: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.ends_with("cold")),
        "complex but unchanged code is not a hotspot"
    );
    assert!(
        !names.iter().any(|n| n.ends_with("gone")),
        "code deleted before the anchor commit never ranks"
    );

    let hot = &rows[0];
    assert_eq!(hot["rank"], 1);
    assert_eq!(hot["change_count"], 2);
    assert_eq!(hot["complexity"], 4);
    assert_eq!(hot["hotspot_score"], 8);
    assert_eq!(hot["introduced_complexity"], 2);
    assert_eq!(hot["complexity_growth"], 2);
    assert_eq!(hot["last_change_commit"], shas[2].as_str());
    assert_eq!(hot["repo_relative_path"], "src/hot.rs");
    assert_eq!(hot["symbol_kind"], "function");
    assert!(hot["record_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(hot["span"].is_object(), "a callable row cites its span");

    let simple = &rows[1];
    assert_eq!(simple["change_count"], 2);
    assert_eq!(simple["complexity"], 1);
    assert_eq!(simple["hotspot_score"], 2);
    assert_eq!(simple["complexity_growth"], 0);

    assert_eq!(result["ranking_basis"], "change_count_x_complexity");
    assert_eq!(result["total_symbol_count"], 2);
    assert_eq!(result["returned_symbol_count"], 2);
    assert_eq!(result["truncated"], false);
    let anchors = result["anchors"].as_array().expect("anchors array");
    assert_eq!(anchors.len(), 1);
    assert_eq!(anchors[0]["commit_sha"], shas[2].as_str());
    assert_eq!(result["corpus_mode"], "union");
    assert!(
        result["disclaimer"]
            .as_str()
            .is_some_and(|d| d.starts_with("Leads, not proof")),
        "every answer carries the leads-not-proof disclaimer"
    );
}

#[test]
fn hotspots_are_byte_identical_across_five_runs() {
    let (_temp, graph, _shas) = fixture_history_graph();
    let run = |format: &str| {
        egregore()
            .args(["query", "hotspots", "--format", format, "--graph"])
            .arg(&graph)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone()
    };
    for format in ["json", "text"] {
        let first = run(format);
        for _ in 0..4 {
            assert_eq!(run(format), first, "{format} output drifted between runs");
        }
    }
}

#[test]
fn hotspots_limit_truncates_and_says_so() {
    let (_temp, graph, _shas) = fixture_history_graph();
    let parsed = run_json(&graph, &["--limit", "1"]);
    let result = &parsed["result"];
    let rows = result["symbols"].as_array().expect("symbols array");
    assert_eq!(rows.len(), 1);
    assert!(name_of(&rows[0]).ends_with("hot"));
    assert_eq!(result["truncated"], true);
    assert_eq!(result["total_symbol_count"], 2);
    assert_eq!(result["returned_symbol_count"], 1);
}

#[test]
fn hotspots_reject_out_of_range_limit() {
    let (_temp, graph, _shas) = fixture_history_graph();
    for bad in ["0", "501"] {
        let output = egregore()
            .args(["query", "hotspots", "--limit", bad, "--graph"])
            .arg(&graph)
            .assert()
            .code(1)
            .get_output()
            .stderr
            .clone();
        let stderr = String::from_utf8(output).expect("stderr should be utf-8");
        assert!(stderr.contains("invalid_limit"), "stderr: {stderr}");
    }
}

#[test]
fn hotspots_text_format_lists_score_and_its_factors() {
    let (_temp, graph, _shas) = fixture_history_graph();
    let output = egregore()
        .args(["query", "hotspots", "--format", "text", "--graph"])
        .arg(&graph)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(output).expect("stdout should be utf-8");
    let hot_line = text
        .lines()
        .find(|l| l.starts_with("1. src/hot.rs:"))
        .unwrap_or_else(|| panic!("rank 1 row in:\n{text}"));
    assert!(hot_line.contains("score=8"), "{hot_line}");
    assert!(hot_line.contains("changes=2"), "{hot_line}");
    assert!(hot_line.contains("complexity=4 (+2)"), "{hot_line}");
    assert!(text.contains("Leads, not proof"), "{text}");
}

#[test]
fn hotspots_over_a_plain_scan_report_no_history() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    seed_hotspot_repo(&repo);
    let graph = temp.path().join("graph.jsonl");
    egregore()
        .args(["scan"])
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();

    let output = egregore()
        .args(["query", "hotspots", "--graph"])
        .arg(&graph)
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value =
        serde_json::from_slice(&output).expect("stdout should be one JSON envelope");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"]["code"], "no_history");
}

#[test]
fn hotspots_report_no_match_when_nothing_changed_twice() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    git(&repo, ["init"]);
    git(&repo, ["config", "user.email", "codegraph@example.invalid"]);
    git(&repo, ["config", "user.name", "Codegraph Test"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);
    write(&repo, "src/lib.rs", "pub fn only() -> u32 { 1 }\n");
    commit(&repo, "only commit", "2026-01-01T00:00:00Z");
    let jsonl = scan_repository_history(&repo)
        .expect("history should scan")
        .to_jsonl()
        .expect("history graph should serialize");
    let graph = temp.path().join("history.graph.jsonl");
    fs::write(&graph, jsonl).expect("graph should be written");

    let output = egregore()
        .args(["query", "hotspots", "--graph"])
        .arg(&graph)
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value =
        serde_json::from_slice(&output).expect("stdout should be one JSON envelope");
    assert_eq!(parsed["error"]["code"], "no_match");
}

#[test]
fn hotspots_query_does_not_mutate_the_checkout() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    seed_hotspot_repo(&repo);
    let head_before = git(&repo, ["rev-parse", "HEAD"]);
    let jsonl = scan_repository_history(&repo)
        .expect("history should scan")
        .to_jsonl()
        .expect("history graph should serialize");
    let graph = temp.path().join("history.graph.jsonl");
    fs::write(&graph, jsonl).expect("graph should be written");
    run_json(&graph, &[]);
    assert_eq!(git(&repo, ["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&repo, ["status", "--porcelain"]), "");
}
