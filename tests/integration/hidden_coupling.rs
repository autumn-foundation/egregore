//! Integration tests for `eg query hidden-coupling`: file pairs that keep
//! changing together in history while no code edge links them at HEAD.
#![allow(missing_docs)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use aletheia_egregore::{scan_repository, scan_repository_history};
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

fn commit(repo: &Path, message: &str, day: u32) -> String {
    git(repo, ["add", "-A"]);
    let date = format!("2026-01-{day:02}T00:00:00Z");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["commit", "--no-verify", "-m", message])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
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

fn schema(version: u32) -> String {
    format!(
        "pub const SCHEMA_FIELDS: [&str; 2] = [\"id\", \"name\"];\npub const SCHEMA_VERSION: u32 = {version};\n"
    )
}

fn mirror(version: u32) -> String {
    format!("pub fn mirror_columns() -> u32 {{ {version} }}\n")
}

fn util(version: u32) -> String {
    format!("pub fn helper() -> u32 {{ {version} }}\n")
}

fn api(version: u32) -> String {
    format!("use crate::util::helper;\n\npub fn handle() -> u32 {{ helper() + {version} }}\n")
}

fn standalone(name: &str, version: u32) -> String {
    format!("pub fn {name}() -> u32 {{ {version} }}\n")
}

/// History:
///
/// - day 1, root: every file (a boundary commit, skipped);
/// - days 2-4: `schema.rs` + `mirror.rs` together (no edge links them);
/// - days 5-7: `api.rs` + `util.rs` together (`api.rs` imports and calls
///   `util.rs`);
/// - days 8-10: `old_a.rs` + `old_b.rs` together, then day 11 deletes
///   `old_b.rs` (a retired pair);
/// - a branch edits `schema.rs` + `mirror.rs` once more (day 12) while trunk
///   edits `other.rs` (day 13); a `--no-ff` merge (day 14) is skipped;
/// - day 15: one bulk commit touches every live file.
fn seed(repo: &Path) -> String {
    git(repo, ["init", "-b", "main"]);
    git(repo, ["config", "user.email", "codegraph@example.invalid"]);
    git(repo, ["config", "user.name", "Codegraph Test"]);
    git(repo, ["config", "core.autocrlf", "false"]);
    git(repo, ["config", "commit.gpgsign", "false"]);
    write(
        repo,
        "src/lib.rs",
        "pub mod api;\npub mod mirror;\npub mod old_a;\npub mod old_b;\npub mod other;\npub mod schema;\npub mod util;\n",
    );
    write(repo, "src/schema.rs", &schema(1));
    write(repo, "src/mirror.rs", &mirror(1));
    write(repo, "src/util.rs", &util(1));
    write(repo, "src/api.rs", &api(1));
    write(repo, "src/old_a.rs", &standalone("old_a", 1));
    write(repo, "src/old_b.rs", &standalone("old_b", 1));
    write(repo, "src/other.rs", &standalone("other", 1));
    commit(repo, "root", 1);
    for (step, day) in (2..=4).enumerate() {
        let v = u32::try_from(step).expect("small") + 2;
        write(repo, "src/schema.rs", &schema(v));
        write(repo, "src/mirror.rs", &mirror(v));
        commit(repo, "schema and mirror", day);
    }
    for (step, day) in (5..=7).enumerate() {
        let v = u32::try_from(step).expect("small") + 2;
        write(repo, "src/util.rs", &util(v));
        write(repo, "src/api.rs", &api(v));
        commit(repo, "api and util", day);
    }
    for (step, day) in (8..=10).enumerate() {
        let v = u32::try_from(step).expect("small") + 2;
        write(repo, "src/old_a.rs", &standalone("old_a", v));
        write(repo, "src/old_b.rs", &standalone("old_b", v));
        commit(repo, "old pair", day);
    }
    fs::remove_file(repo.join("src/old_b.rs")).expect("old_b should be removed");
    write(
        repo,
        "src/lib.rs",
        "pub mod api;\npub mod mirror;\npub mod old_a;\npub mod other;\npub mod schema;\npub mod util;\n",
    );
    commit(repo, "retire old_b", 11);
    git(repo, ["checkout", "-b", "topic"]);
    write(repo, "src/schema.rs", &schema(9));
    write(repo, "src/mirror.rs", &mirror(9));
    commit(repo, "schema and mirror on a branch", 12);
    git(repo, ["checkout", "main"]);
    write(repo, "src/other.rs", &standalone("other", 2));
    commit(repo, "other on trunk", 13);
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge", "--no-ff", "--no-edit", "topic"])
        .env("GIT_AUTHOR_DATE", "2026-01-14T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-14T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git merge should execute");
    assert!(
        output.status.success(),
        "git merge failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    write(repo, "src/schema.rs", &schema(20));
    write(repo, "src/mirror.rs", &mirror(20));
    write(repo, "src/util.rs", &util(20));
    write(repo, "src/api.rs", &api(20));
    write(repo, "src/old_a.rs", &standalone("old_a", 20));
    write(repo, "src/other.rs", &standalone("other", 20));
    commit(repo, "bulk", 15)
}

fn fixture() -> (tempfile::TempDir, PathBuf, String) {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    let head = seed(&repo);
    let jsonl = scan_repository_history(&repo)
        .expect("history should scan")
        .to_jsonl()
        .expect("history graph should serialize");
    let graph = temp.path().join("history.graph.jsonl");
    fs::write(&graph, &jsonl).expect("graph should be written");
    (temp, graph, head)
}

fn run(graph: &Path, extra: &[&str]) -> std::process::Output {
    egregore()
        .args(["query", "hidden-coupling", "--graph"])
        .arg(graph)
        .args(extra)
        .output()
        .expect("eg should run")
}

fn run_json(graph: &Path, extra: &[&str]) -> serde_json::Value {
    let output = run(graph, extra);
    assert!(
        output.status.success(),
        "hidden-coupling failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).expect("stdout should be one JSON envelope")
}

fn paths(pair: &serde_json::Value) -> (String, String) {
    (
        pair["a"]["repo_relative_path"]
            .as_str()
            .expect("a path")
            .to_owned(),
        pair["b"]["repo_relative_path"]
            .as_str()
            .expect("b path")
            .to_owned(),
    )
}

#[test]
fn a_pair_that_co_changes_with_no_edge_is_the_only_hidden_row() {
    let (_temp, graph, head) = fixture();
    let parsed = run_json(&graph, &[]);
    assert_eq!(parsed["ok"], true);
    let result = &parsed["result"];
    assert_eq!(result["total_pair_count"], 1, "{result:#}");
    let pair = &result["pairs"][0];
    assert_eq!(
        paths(pair),
        ("src/mirror.rs".to_owned(), "src/schema.rs".to_owned())
    );
    // Days 2-4 plus the branch commit; the merge and the bulk commit are not
    // co-changes at the default (the bulk one is, but it is the only other).
    assert_eq!(pair["structural_link"], "none");
    assert_eq!(pair["link_labels"], serde_json::json!([]));
    assert_eq!(pair["trust"], "historical_co_change_lead");
    assert_eq!(pair["co_change_count"], 5, "{pair:#}");
    assert_eq!(pair["a"]["change_count"], 5);
    assert_eq!(pair["b"]["change_count"], 5);
    assert_eq!(pair["coupling_basis_points"], 10_000);
    assert_eq!(pair["last_co_change_commit"], head.as_str());
    assert_eq!(pair["rank"], 1);
    assert_eq!(result["merge_commits_skipped"], 1);
    assert_eq!(result["boundary_commits_skipped"], 1);
    assert_eq!(result["large_commits_skipped"], 0);
    assert_eq!(result["linked_pair_count"], 1, "api.rs imports util.rs");
    assert_eq!(result["retired_pair_count"], 1, "old_b.rs is gone at HEAD");
    assert_eq!(result["hidden_pair_count"], 1);
    assert_eq!(result["structure_corpus_mode"], "head_anchored");
    assert_eq!(result["coupling_metric"], "jaccard_v1");
    assert!(
        result["disclaimer"]
            .as_str()
            .expect("disclaimer")
            .starts_with("Leads, not proof")
    );
}

#[test]
fn include_linked_lists_the_linked_pair_with_its_edge_labels() {
    let (_temp, graph, _) = fixture();
    let result = &run_json(&graph, &["--include-linked"])["result"];
    assert_eq!(result["total_pair_count"], 2, "{result:#}");
    let linked = result["pairs"]
        .as_array()
        .expect("pairs")
        .iter()
        .find(|pair| pair["structural_link"] == "direct")
        .expect("a linked row");
    assert_eq!(
        paths(linked),
        ("src/api.rs".to_owned(), "src/util.rs".to_owned())
    );
    let labels = linked["link_labels"].as_array().expect("labels");
    assert!(!labels.is_empty());
    assert_eq!(linked["co_change_count"], 4);
}

#[test]
fn bulk_commits_over_the_file_cap_are_skipped_and_counted() {
    let (_temp, graph, head) = fixture();
    let result = &run_json(&graph, &["--max-commit-files", "3"])["result"];
    assert_eq!(result["large_commits_skipped"], 1);
    let pair = &result["pairs"][0];
    assert_eq!(pair["co_change_count"], 4);
    assert_ne!(pair["last_co_change_commit"], head.as_str());
}

#[test]
fn under_keeps_pairs_touching_the_prefix() {
    let (_temp, graph, _) = fixture();
    let result = &run_json(&graph, &["--include-linked", "--under", "src/api.rs"])["result"];
    assert_eq!(result["total_pair_count"], 1);
    assert_eq!(
        paths(&result["pairs"][0]),
        ("src/api.rs".to_owned(), "src/util.rs".to_owned())
    );
}

/// Snag 2026-12-20: an `--under` prefix that names no live file is `no_match`
/// (exit 2), never an exit-0 empty answer whose diagnostic claims no pair
/// co-changed. Segment-aware: `src/ap` is not `src/api.rs`.
#[test]
fn under_naming_no_live_file_is_no_match() {
    let (_temp, graph, _) = fixture();
    for prefix in ["nosuch", "src/ap", ""] {
        let output = run(&graph, &["--under", prefix]);
        assert_eq!(output.status.code(), Some(2), "--under {prefix:?}");
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("stdout should be one JSON envelope");
        assert_eq!(parsed["error"]["code"], "no_match", "--under {prefix:?}");
    }
}

#[test]
fn a_high_min_support_answers_an_explicit_empty_with_a_diagnostic() {
    let (_temp, graph, _) = fixture();
    let result = &run_json(&graph, &["--min-support", "6"])["result"];
    assert_eq!(result["total_pair_count"], 0);
    assert_eq!(result["pairs"], serde_json::json!([]));
    assert_eq!(result["diagnostics"][0]["code"], "no_co_changing_pair");
}

#[test]
fn only_linked_pairs_report_every_co_changing_pair_is_linked() {
    let (_temp, graph, _) = fixture();
    let result = &run_json(&graph, &["--under", "src/util.rs"])["result"];
    assert_eq!(result["total_pair_count"], 0);
    assert_eq!(result["linked_pair_count"], 1);
    assert_eq!(
        result["diagnostics"][0]["code"],
        "every_co_changing_pair_is_linked"
    );
}

#[test]
fn output_is_byte_identical_across_runs_and_record_orders() {
    let (temp, graph, _) = fixture();
    let first = run(&graph, &["--include-linked"]);
    let second = run(&graph, &["--include-linked"]);
    assert!(first.status.success());
    assert_eq!(first.stdout, second.stdout);
    let text = fs::read_to_string(&graph).expect("graph should read");
    let mut lines: Vec<&str> = text.lines().collect();
    lines.reverse();
    let reversed = temp.path().join("reversed.graph.jsonl");
    fs::write(&reversed, lines.join("\n") + "\n").expect("reversed graph should be written");
    let third = run(&reversed, &["--include-linked"]);
    assert!(
        third.status.success(),
        "{}",
        String::from_utf8_lossy(&third.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&third.stdout)
    );
}

#[test]
fn text_format_renders_one_line_per_pair() {
    let (_temp, graph, _) = fixture();
    let output = run(&graph, &["--format", "text"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("utf-8");
    assert!(
        text.starts_with("hidden-coupling: 1 of 1 pair(s)"),
        "{text}"
    );
    assert!(
        text.contains("#1 src/mirror.rs  <->  src/schema.rs  co_changes=5 (5/5)  coupling=100.00%"),
        "{text}"
    );
    assert!(text.contains("note: Leads, not proof"), "{text}");
}

#[test]
fn a_snapshot_graph_without_history_is_no_history() {
    let (temp, _, _) = fixture();
    let plain = scan_repository(temp.path().join("repo"))
        .expect("scan should succeed")
        .to_jsonl()
        .expect("graph should serialize");
    let graph = temp.path().join("plain.graph.jsonl");
    fs::write(&graph, plain).expect("graph should be written");
    let output = run(&graph, &[]);
    assert_eq!(output.status.code(), Some(2));
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json");
    assert_eq!(parsed["error"]["code"], "no_history");
}

#[test]
fn out_of_range_bounds_are_refused() {
    let (_temp, graph, _) = fixture();
    for (flag, value) in [
        ("--min-support", "0"),
        ("--max-commit-files", "1"),
        ("--limit", "501"),
    ] {
        let output = run(&graph, &[flag, value]);
        assert_eq!(output.status.code(), Some(1), "{flag} {value}");
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json");
        assert_eq!(parsed["error"]["code"], "invalid_limit");
        assert_eq!(parsed["error"]["flag"], flag);
    }
}

#[test]
fn a_windowed_read_of_a_delta_encoded_graph_skips_the_window_start() {
    let (temp, _, _) = fixture();
    let graph = temp.path().join("delta.graph.jsonl");
    let scan = egregore()
        .args(["scan-history"])
        .arg(temp.path().join("repo"))
        .arg("--out")
        .arg(&graph)
        .output()
        .expect("scan-history should run");
    assert!(
        scan.status.success(),
        "{}",
        String::from_utf8_lossy(&scan.stderr)
    );
    let full = &run_json(&graph, &[])["result"];
    assert_eq!(full["pairs"][0]["co_change_count"], 5, "{full:#}");
    assert_eq!(full["linked_pair_count"], 1);
    // The newest five commits: the branch commit, `other`, the merge, the
    // bulk commit and `retire old_b`; the oldest of them has no parent in the
    // window and is a boundary commit.
    let windowed = &run_json(&graph, &["--max-commits", "5", "--min-support", "1"])["result"];
    assert_eq!(windowed["commit_count"], 5, "{windowed:#}");
    assert_eq!(windowed["boundary_commits_skipped"], 1);
    assert_eq!(windowed["merge_commits_skipped"], 1);
}

/// Issue #664: a `src/main.rs` that no file mentions must not take away the
/// `use crate::…` edge between two library files, so neither lane may answer
/// as if the edge were missing.
#[test]
fn a_main_beside_lib_keeps_the_library_import_edges() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("both");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    git(&repo, ["init", "-q"]);
    git(&repo, ["config", "user.email", "t@example.com"]);
    git(&repo, ["config", "user.name", "t"]);
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
    );
    write(&repo, "src/lib.rs", "pub mod a;\npub mod b;\n");
    write(&repo, "src/main.rs", "fn main() {}\n");
    for day in 1..=4 {
        write(&repo, "src/a.rs", &format!("pub struct X;\n// v{day}\n"));
        write(
            &repo,
            "src/b.rs",
            &format!("use crate::a::X;\npub fn f() -> X {{ X }}\n// v{day}\n"),
        );
        commit(&repo, "edit both", day);
    }

    let query = |graph: String, lane: &str| -> serde_json::Value {
        let path = temp.path().join(format!("{lane}.jsonl"));
        fs::write(&path, graph).expect("graph should be written");
        let stdout = egregore()
            .args(["query", lane, "--format", "json", "--graph"])
            .arg(&path)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&stdout).expect("answer should be JSON")
    };

    let history = scan_repository_history(&repo)
        .expect("history scan should work")
        .to_jsonl()
        .expect("graph should serialize");
    let coupling = query(history, "hidden-coupling");
    assert_eq!(
        coupling["result"]["pairs"],
        serde_json::json!([]),
        "an import links the pair, so it is not hidden: {coupling}"
    );

    let tree = scan_repository(&repo)
        .expect("scan should work")
        .to_jsonl()
        .expect("graph should serialize");
    let stability = query(tree, "stability");
    let files: Vec<_> = stability["files"]
        .as_array()
        .expect("files array")
        .iter()
        .map(|f| {
            (
                &f["repo_relative_path"],
                &f["fan_in_files"],
                &f["fan_out_files"],
            )
        })
        .filter(|(path, ..)| *path == "src/a.rs" || *path == "src/b.rs")
        .map(|(path, fan_in, fan_out)| format!("{path} {fan_in} {fan_out}"))
        .collect();
    assert_eq!(files, ["\"src/a.rs\" 1 0", "\"src/b.rs\" 0 1"]);
}
