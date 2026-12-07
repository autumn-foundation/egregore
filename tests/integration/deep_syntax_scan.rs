//! `eg scan` / `eg scan-history` on a source file whose syntax tree nests
//! deeper than the extractors' recursive walk can follow.
//!
//! Before this fix a generated 10 000-term `1 + 1 + …` expression (or deeply
//! nested braces, modules, closures, `use` trees, builder chains, or nested
//! TypeScript functions) overflowed the main-thread stack inside the
//! recursive Tree-sitter walk and ABORTED the process (`SIGABRT`, exit 134):
//! no graph was written and every other file of the scan was lost. The
//! contract now mirrors the issue-#438 skip classes: the file is SKIPPED with
//! a deterministic `syntax_too_deep` `Diagnostic`, coverage counts it
//! unindexed, every other file extracts normally, and history replay records
//! the same class per commit instead of aborting.

#![allow(missing_docs)]

use std::{fs, path::Path, process::Command};

use serde_json::Value;

fn run_git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .expect("git should run");
    assert!(status.success(), "git {args:?} failed");
}

fn parse_jsonl(jsonl: &str) -> Vec<Value> {
    jsonl
        .lines()
        .map(|line| serde_json::from_str(line).expect("record should be valid JSON"))
        .collect()
}

/// A Rust expression nested 10 000 levels deep: valid syntax Tree-sitter
/// parses without trouble, far beyond `MAX_SYNTAX_DEPTH`.
fn deep_rust_source() -> String {
    let terms = vec!["1"; 10_000].join(" + ");
    format!("pub fn generated() -> u64 {{ {terms} }}\n")
}

/// Nested TypeScript functions — the TypeScript walker's recursion shape.
fn deep_typescript_source() -> String {
    format!("{}{}\n", "function f() {".repeat(5_000), "}".repeat(5_000))
}

fn git_fixture_repo(temp: &tempfile::TempDir) -> std::path::PathBuf {
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/good.rs"), "pub fn good() -> u32 { 1 }\n").expect("good source");
    fs::write(repo.join("src/deep.rs"), deep_rust_source()).expect("deep rust source");
    fs::write(repo.join("src/deep.ts"), deep_typescript_source()).expect("deep ts source");
    run_git(&repo, &["init"]);
    run_git(&repo, &["config", "user.email", "test@example.invalid"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    run_git(&repo, &["add", "-A", "-f"]);
    run_git(&repo, &["commit", "-m", "fixture"]);
    repo
}

fn run_eg(args: &[&std::ffi::OsStr]) -> std::process::Output {
    assert_cmd::Command::cargo_bin("egregore")
        .expect("binary should run")
        .args(args)
        .output()
        .expect("eg should run")
}

fn assert_skipped_too_deep(records: &[Value], path: &str) {
    let diagnostic = records
        .iter()
        .find(|r| {
            r["record_type"] == "node"
                && r["kind"] == "Diagnostic"
                && r["repo_relative_path"] == path
        })
        .unwrap_or_else(|| panic!("a Diagnostic must name the skipped deep file {path}"));
    assert_eq!(
        diagnostic["name"], "syntax_too_deep",
        "diagnostic must carry the syntax_too_deep class: {diagnostic}"
    );
    assert!(
        diagnostic["summary"]
            .as_str()
            .is_some_and(|s| s.contains("extraction depth limit")),
        "diagnostic must state the depth-limit reason: {diagnostic}"
    );
    assert!(
        !records.iter().any(|r| {
            r["record_type"] == "node" && r["kind"] == "File" && r["repo_relative_path"] == path
        }),
        "the skipped deep file {path} must not receive a File node"
    );
}

#[test]
fn scan_skips_too_deep_sources_instead_of_aborting() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = git_fixture_repo(&temp);
    let graph_path = repo.join("graph.jsonl");

    let output = run_eg(&[
        "scan".as_ref(),
        repo.as_os_str(),
        "--out".as_ref(),
        graph_path.as_os_str(),
    ]);
    assert!(
        output.status.success(),
        "scan must exit 0 on a too-deep source (was SIGABRT): status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let records = parse_jsonl(&fs::read_to_string(&graph_path).expect("scan should write JSONL"));
    assert!(
        records.iter().any(|r| {
            r["record_type"] == "node"
                && r["kind"] == "Symbol"
                && r["repo_relative_path"] == "src/good.rs"
        }),
        "the shallow file must still be extracted"
    );
    assert_skipped_too_deep(&records, "src/deep.rs");
    assert_skipped_too_deep(&records, "src/deep.ts");

    let coverage = records
        .iter()
        .find(|r| r["record_type"] == "node" && r["kind"] == "ScanCoverage")
        .expect("ScanCoverage node");
    assert_eq!(coverage["scan_coverage"]["files_walked"], 3, "{coverage}");
    assert_eq!(coverage["scan_coverage"]["files_indexed"], 1, "{coverage}");

    assert_cmd::Command::cargo_bin("egregore")
        .expect("binary")
        .arg("validate")
        .arg(&graph_path)
        .assert()
        .success();
}

#[test]
fn scan_history_skips_too_deep_sources_instead_of_aborting() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = git_fixture_repo(&temp);
    let graph_path = repo.join("history.jsonl");

    let output = run_eg(&[
        "scan-history".as_ref(),
        repo.as_os_str(),
        "--out".as_ref(),
        graph_path.as_os_str(),
    ]);
    assert!(
        output.status.success(),
        "scan-history must exit 0 on a too-deep committed source (was SIGABRT): status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let records =
        parse_jsonl(&fs::read_to_string(&graph_path).expect("scan-history should write JSONL"));
    for path in ["src/deep.rs", "src/deep.ts"] {
        assert!(
            records.iter().any(|r| {
                r["record_type"] == "node"
                    && r["kind"] == "Diagnostic"
                    && r["repo_relative_path"] == path
                    && r["name"] == "syntax_too_deep"
            }),
            "history replay must record the syntax_too_deep diagnostic for {path}"
        );
    }
    assert!(
        records.iter().any(|r| {
            r["record_type"] == "node"
                && r["kind"] == "Symbol"
                && r["repo_relative_path"] == "src/good.rs"
        }),
        "history replay must still extract the good file"
    );
}
