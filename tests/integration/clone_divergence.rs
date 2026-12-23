//! Integration tests for `eg query clone-divergence`: near-clone twins at the
//! newest indexed commit, ranked by the commits that edited one twin and not
//! the other (the missed-fix lead `near-clones` cannot see on its own).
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

/// A parser body: `guard` is the bounds check a fix adds, `tail` the last
/// statement both twins later change together.
fn parser(name: &str, guard: &str, tail: &str) -> String {
    format!(
        "pub fn {name}(input: &[u8]) -> Option<u32> {{\n    let mut total = 0u32;\n    \
         let mut index = 0usize;\n    {guard}while index < input.len() {{\n        \
         let byte = input[index];\n        if byte == b',' {{ break; }}\n        \
         total = total.checked_mul(10)?.checked_add(u32::from(byte - b'0'))?;\n        \
         index += 1;\n    }}\n    {tail}\n}}\n"
    )
}

fn sources(left: &str, right: &str) -> String {
    format!("{left}\n{right}\npub fn unrelated() -> u32 {{ let x = 1; let y = 2; x + y }}\n")
}

/// Three commits:
///
/// - c1: `parse_header` and `parse_footer` are byte-identical bodies.
/// - c2: a bounds fix lands in `parse_header` only (a lone edit that splits
///   identical twins).
/// - c3: both twins change their tail together (a co-edit).
fn seed(repo: &Path) -> [String; 3] {
    git(repo, ["init"]);
    git(repo, ["config", "user.email", "codegraph@example.invalid"]);
    git(repo, ["config", "user.name", "Codegraph Test"]);
    git(repo, ["config", "core.autocrlf", "false"]);
    git(repo, ["config", "commit.gpgsign", "false"]);
    let guard = "if input.is_empty() { return None; }\n    ";
    write(
        repo,
        "src/lib.rs",
        &sources(
            &parser("parse_header", "", "Some(total)"),
            &parser("parse_footer", "", "Some(total)"),
        ),
    );
    let first = commit(repo, "two parsers", "2026-01-01T00:00:00Z");
    write(
        repo,
        "src/lib.rs",
        &sources(
            &parser("parse_header", guard, "Some(total)"),
            &parser("parse_footer", "", "Some(total)"),
        ),
    );
    let second = commit(repo, "fix header bounds", "2026-01-02T00:00:00Z");
    write(
        repo,
        "src/lib.rs",
        &sources(
            &parser("parse_header", guard, "Some(total + 0)"),
            &parser("parse_footer", "", "Some(total + 0)"),
        ),
    );
    let third = commit(repo, "touch both tails", "2026-01-03T00:00:00Z");
    [first, second, third]
}

fn fixture() -> (tempfile::TempDir, PathBuf, [String; 3]) {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    let shas = seed(&repo);
    let jsonl = scan_repository_history(&repo)
        .expect("history should scan")
        .to_jsonl()
        .expect("history graph should serialize");
    let graph = temp.path().join("history.graph.jsonl");
    fs::write(&graph, &jsonl).expect("graph should be written");
    (temp, graph, shas)
}

fn run(graph: &Path, extra: &[&str]) -> std::process::Output {
    egregore()
        .args(["query", "clone-divergence", "--graph"])
        .arg(graph)
        .args(["--min-tokens", "20"])
        .args(extra)
        .output()
        .expect("eg should run")
}

fn run_json(graph: &Path, extra: &[&str]) -> serde_json::Value {
    let output = run(graph, extra);
    assert!(
        output.status.success(),
        "clone-divergence failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("stdout should be one JSON envelope")
}

#[test]
fn a_fix_in_one_twin_ranks_as_a_twin_split_over_real_history() {
    let (_temp, graph, [first, second, third]) = fixture();
    let parsed = run_json(&graph, &[]);
    assert_eq!(parsed["ok"], true);
    let result = &parsed["result"];
    assert_eq!(result["head_pair_count"], 1);
    assert_eq!(result["total_pair_count"], 1);
    assert_eq!(result["anchors"][0]["commit_sha"], third.as_str());
    let pair = &result["pairs"][0];
    let names = [
        pair["a"]["qualified_name"].as_str().expect("name"),
        pair["b"]["qualified_name"].as_str().expect("name"),
    ];
    assert!(
        names.iter().any(|n| n.ends_with("parse_header")),
        "{names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with("parse_footer")),
        "{names:?}"
    );
    assert_eq!(pair["twin_since_commit"], first.as_str());
    assert_eq!(pair["twin_since_similarity_basis_points"], 10_000);
    assert_eq!(pair["peak_commit"], first.as_str());
    assert_eq!(pair["co_edit_count"], 1);
    assert_eq!(pair["lone_edit_count"], 1);
    assert_eq!(pair["twin_split_count"], 1);
    assert_eq!(pair["diverging_lone_edit_count"], 1);
    let edit = &pair["lone_edits"][0];
    assert_eq!(edit["commit"], second.as_str());
    assert_eq!(edit["twin_split"], true);
    assert_eq!(edit["similarity_before_basis_points"], 10_000);
    let side = edit["edited"].as_str().expect("side");
    assert!(
        pair[side]["qualified_name"]
            .as_str()
            .expect("name")
            .ends_with("parse_header"),
        "the fixed twin is parse_header"
    );
    assert_eq!(edit["edited_record_id"], pair[side]["record_id"]);
    assert!(pair["divergence_basis_points"].as_u64().expect("bp") > 0);
}

#[test]
fn clone_divergence_is_byte_identical_across_runs() {
    let (_temp, graph, _) = fixture();
    for format in ["json", "text"] {
        let first = run(&graph, &["--format", format]);
        assert!(first.status.success());
        for _ in 0..3 {
            let again = run(&graph, &["--format", format]);
            assert_eq!(first.stdout, again.stdout, "{format} output must be stable");
        }
    }
}

#[test]
fn text_format_cites_both_twins_and_the_lone_edit() {
    let (_temp, graph, [_, second, _]) = fixture();
    let output = run(&graph, &["--format", "text"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("utf-8");
    assert!(
        text.starts_with("clone-divergence: 1 of 1 pair(s)"),
        "{text}"
    );
    assert!(text.contains("parse_header @ src/lib.rs:"), "{text}");
    assert!(text.contains("parse_footer @ src/lib.rs:"), "{text}");
    assert!(text.contains(&format!("{second} ")), "{text}");
    assert!(text.contains("twin split"), "{text}");
    assert!(text.contains("note: Leads, not proof"), "{text}");
}

#[test]
fn a_window_that_hides_the_fix_reports_no_lone_edits() {
    // History windows narrow the delta-encoded graph `eg scan-history` writes.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    seed(&repo);
    let graph = temp.path().join("history.graph.jsonl");
    egregore()
        .args(["scan-history"])
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    assert_eq!(run_json(&graph, &[])["result"]["total_pair_count"], 1);
    let parsed = run_json(&graph, &["--max-commits", "1"]);
    assert_eq!(parsed["result"]["head_pair_count"], 1);
    assert_eq!(parsed["result"]["total_pair_count"], 0);
    assert_eq!(parsed["result"]["empty_reason"], "no_lone_edits");
}

#[test]
fn clone_divergence_over_a_plain_scan_reports_no_history() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    seed(&repo);
    let graph = temp.path().join("graph.jsonl");
    egregore()
        .args(["scan"])
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let output = run(&graph, &[]);
    assert_eq!(output.status.code(), Some(2));
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be one JSON envelope");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"]["code"], "no_history");
}

#[test]
fn an_under_prefix_with_no_symbols_is_no_match() {
    let (_temp, graph, _) = fixture();
    let output = run(&graph, &["--under", "docs"]);
    assert_eq!(output.status.code(), Some(2));
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be one JSON envelope");
    assert_eq!(parsed["error"]["code"], "no_match");
}

#[test]
fn clone_divergence_rejects_out_of_range_bounds() {
    let (_temp, graph, _) = fixture();
    for (flag, bad) in [
        ("--limit", "0"),
        ("--limit", "501"),
        ("--min-similarity", "49"),
    ] {
        let output = run(&graph, &[flag, bad]);
        assert_eq!(output.status.code(), Some(1), "{flag} {bad}");
    }
}

/// Issue #648: a copy and a fix made on different lines of history.
///
/// `parse_header` exists at the root. One line pastes `parse_footer` from it,
/// the other fixes `parse_header`, and `main` merges `side`. Returns the graph
/// and the copy, fix and merge commits.
fn concurrent_copy(copy_on_side: bool) -> (tempfile::TempDir, PathBuf, [String; 3]) {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir should be created");
    git(&repo, ["init", "-b", "main"]);
    git(&repo, ["config", "user.email", "codegraph@example.invalid"]);
    git(&repo, ["config", "user.name", "Codegraph Test"]);
    git(&repo, ["config", "core.autocrlf", "false"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);
    let guard = "if input.is_empty() { return None; }\n    ";
    write(
        &repo,
        "src/header.rs",
        &parser("parse_header", "", "Some(total)"),
    );
    commit(&repo, "original", "2026-01-01T00:00:00Z");
    git(&repo, ["branch", "side"]);
    let (copy_line, fix_line) = if copy_on_side {
        ("side", "main")
    } else {
        ("main", "side")
    };
    git(&repo, ["checkout", "-q", copy_line]);
    write(
        &repo,
        "src/footer.rs",
        &parser("parse_footer", "", "Some(total)"),
    );
    let copy = commit(&repo, "copy", "2026-01-02T00:00:00Z");
    git(&repo, ["checkout", "-q", fix_line]);
    write(
        &repo,
        "src/header.rs",
        &parser("parse_header", guard, "Some(total)"),
    );
    let fix = commit(&repo, "fix", "2026-01-03T00:00:00Z");
    git(&repo, ["checkout", "-q", "main"]);
    git(&repo, ["merge", "-q", "--no-ff", "--no-commit", "side"]);
    let merge = commit(&repo, "merge", "2026-01-04T00:00:00Z");

    let jsonl = scan_repository_history(&repo)
        .expect("history should scan")
        .to_jsonl()
        .expect("history graph should serialize");
    let graph = temp.path().join("history.graph.jsonl");
    fs::write(&graph, &jsonl).expect("graph should be written");
    (temp, graph, [copy, fix, merge])
}

#[test]
fn a_copy_that_missed_a_fix_across_a_merge_is_a_twin_split() {
    for copy_on_side in [true, false] {
        let (_temp, graph, [copy, fix, merge]) = concurrent_copy(copy_on_side);
        let parsed = run_json(&graph, &[]);
        let result = &parsed["result"];
        assert_eq!(result["head_pair_count"], 1, "copy_on_side={copy_on_side}");
        assert_eq!(result["untouched_pair_count"], 0, "{result}");
        assert_eq!(result["total_pair_count"], 1, "{result}");
        let pair = &result["pairs"][0];
        assert_eq!(pair["twin_since_commit"], copy.as_str());
        assert_eq!(pair["peak_similarity_basis_points"], 10_000);
        assert!(pair["divergence_basis_points"].as_u64().expect("bp") > 0);
        assert_eq!(pair["lone_edit_count"], 1);
        assert_eq!(pair["twin_split_count"], 1);
        let edit = &pair["lone_edits"][0];
        assert_eq!(edit["commit"], merge.as_str());
        assert_eq!(edit["merged_in"]["parent_commit"], fix.as_str());
        assert_eq!(edit["merged_in"]["introduced_by_commit"], fix.as_str());
        let side = edit["edited"].as_str().expect("side");
        assert!(
            pair[side]["qualified_name"]
                .as_str()
                .expect("name")
                .ends_with("parse_header"),
            "the fixed twin is parse_header"
        );

        let text = run(&graph, &["--format", "text"]);
        let text = String::from_utf8(text.stdout).expect("utf-8");
        assert!(text.contains(&format!("merged in from {fix}")), "{text}");
    }
}
