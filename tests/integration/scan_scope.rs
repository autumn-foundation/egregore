#![allow(missing_docs)]

//! `[scan] include` / `exclude` in `egregore.toml` scope every source walk.
//!
//! The pins were reserved by issue #99 and only warned until the dogfooding
//! follow-up to #532: scanning this repository indexed whole fixture crates
//! and corpus copies of real modules, which doubled symbol hits and listed 15
//! fake entry points in `query orient`. These tests pin the contract: an
//! excluded path is never extracted by `scan` or by `scan-history`, an
//! included-only scope drops everything else, an invalid glob fails the config
//! loudly, and the scan says on stderr that it ran scoped.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

fn git(repo: &Path, args: &[&str]) {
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
}

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
}

/// A repository with real source, a fixture crate and a corpus copy, all
/// tracked, in one commit.
fn seed_repo(repo: &Path) {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph"]);
    write(
        repo,
        "Cargo.toml",
        "[package]\nname = \"scoped\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\nexclude = [\"tests/fixtures\", \"corpus\"]\n",
    );
    write(repo, "src/lib.rs", "pub fn real_api() -> u32 { 1 }\n");
    write(
        repo,
        "tests/fixtures/toy/Cargo.toml",
        "[package]\nname = \"toy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo,
        "tests/fixtures/toy/src/lib.rs",
        "pub fn fixture_only() -> u32 { 2 }\n",
    );
    write(
        repo,
        "corpus/copy/lib.rs",
        "pub fn real_api() -> u32 { 1 }\n",
    );
    git(repo, &["add", "-A"]);
    let date = "2026-02-01T00:00:00Z";
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["commit", "-q", "-m", "seed"])
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .stdin(Stdio::null())
        .output()
        .expect("git commit");
    assert!(output.status.success(), "commit failed");
}

/// Runs `eg <args>` from `cwd` (where `egregore.toml` is discovered).
fn eg(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_eg"))
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("eg should run")
}

/// The repo-relative paths of every `File` node in a graph JSONL.
fn file_paths(graph: &Path) -> Vec<String> {
    let mut paths: Vec<String> = fs::read_to_string(graph)
        .expect("graph")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["kind"] == "File")
        .filter_map(|record| record["repo_relative_path"].as_str().map(str::to_owned))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Paths of every `DependencyDeclaration`'s manifest (crate attribution input).
fn manifest_paths(graph: &Path) -> Vec<String> {
    let mut paths: Vec<String> = fs::read_to_string(graph)
        .expect("graph")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|record| {
            record["crate_attribution"]["manifest_repo_relative_path"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

const EXCLUDE_CONFIG: &str = "[scan]\nexclude = [\"tests/fixtures/**\", \"corpus/**\"]\n";

#[test]
fn unscoped_scan_indexes_fixtures_and_corpus_copies() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let graph = temp.path().join("graph.jsonl");
    let output = eg(
        temp.path(),
        &[
            "scan",
            repo.to_str().expect("utf8"),
            "--out",
            graph.to_str().expect("utf8"),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        file_paths(&graph),
        [
            "corpus/copy/lib.rs",
            "src/lib.rs",
            "tests/fixtures/toy/src/lib.rs"
        ]
    );
}

#[test]
fn exclude_drops_the_subtrees_from_scan_and_says_so() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    fs::write(temp.path().join("egregore.toml"), EXCLUDE_CONFIG).expect("config");
    let graph = temp.path().join("graph.jsonl");
    let output = eg(
        temp.path(),
        &[
            "scan",
            repo.to_str().expect("utf8"),
            "--out",
            graph.to_str().expect("utf8"),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("note: scan scope from"), "{stderr}");
    assert_eq!(file_paths(&graph), ["src/lib.rs"]);
    // The fixture crate's manifest is out of scope too, so nothing is
    // attributed to it.
    assert!(
        !manifest_paths(&graph)
            .iter()
            .any(|path| path.starts_with("tests/fixtures/")),
        "{:?}",
        manifest_paths(&graph)
    );
    // The copy no longer shadows the real symbol.
    let symbols = eg(
        temp.path(),
        &[
            "query",
            "symbols",
            "*real_api*",
            "--graph",
            graph.to_str().expect("utf8"),
            "--format",
            "text",
        ],
    );
    let text = String::from_utf8_lossy(&symbols.stdout);
    assert!(text.contains("src/lib.rs"), "{text}");
    assert!(!text.contains("corpus/"), "{text}");
}

#[test]
fn include_only_scope_drops_everything_else() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    fs::write(
        temp.path().join("egregore.toml"),
        "[scan]\ninclude = [\"src/**\", \"Cargo.toml\"]\n",
    )
    .expect("config");
    let graph = temp.path().join("graph.jsonl");
    let output = eg(
        temp.path(),
        &[
            "scan",
            repo.to_str().expect("utf8"),
            "--out",
            graph.to_str().expect("utf8"),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(file_paths(&graph), ["src/lib.rs"]);
}

#[test]
fn history_replay_honors_the_same_scope() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    fs::write(temp.path().join("egregore.toml"), EXCLUDE_CONFIG).expect("config");
    let graph = temp.path().join("history.jsonl");
    let output = eg(
        temp.path(),
        &[
            "scan-history",
            repo.to_str().expect("utf8"),
            "--out",
            graph.to_str().expect("utf8"),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(file_paths(&graph), ["src/lib.rs"]);
}

#[test]
fn invalid_scope_glob_fails_the_config_loudly() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    fs::write(
        temp.path().join("egregore.toml"),
        "[scan]\nexclude = [\"a[b\"]\n",
    )
    .expect("config");
    let graph = temp.path().join("graph.jsonl");
    let output = eg(
        temp.path(),
        &[
            "scan",
            repo.to_str().expect("utf8"),
            "--out",
            graph.to_str().expect("utf8"),
        ],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("config_invalid"), "{stderr}");
    assert!(stderr.contains("scan.exclude"), "{stderr}");
    assert!(!graph.exists());
}

/// Outside Git the scan walks the filesystem; an excluded `<dir>/**` subtree
/// is pruned before it is read (Codex review on PR #605), and its files never
/// reach the graph.
#[test]
fn non_git_walk_prunes_excluded_subtrees() {
    let temp = tempfile::tempdir().expect("tempdir");
    let tree = temp.path().join("tree");
    write(&tree, "src/lib.rs", "pub fn real_api() -> u32 { 1 }\n");
    write(
        &tree,
        "vendor/dep/lib.rs",
        "pub fn vendored() -> u32 { 3 }\n",
    );
    write(
        &tree,
        "corpus/copy/lib.rs",
        "pub fn real_api() -> u32 { 1 }\n",
    );
    fs::write(
        temp.path().join("egregore.toml"),
        "[scan]\nexclude = [\"vendor/**\", \"corpus/**\"]\n",
    )
    .expect("config");
    let graph = temp.path().join("graph.jsonl");
    let output = eg(
        temp.path(),
        &[
            "scan",
            tree.to_str().expect("utf8"),
            "--out",
            graph.to_str().expect("utf8"),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(file_paths(&graph), ["src/lib.rs"]);
}
