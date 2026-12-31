//! Issue #229 — `eg init`: one-command repository bootstrap.
//!
//! The store itself is checked in `tests/engine/records/init.rs`.

#![allow(missing_docs)]
#![cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]

use assert_cmd::Command;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command as StdCommand, Stdio};

fn eg() -> Command {
    Command::cargo_bin("egregore").expect("egregore binary should run")
}

fn run_git(repo: &Path, args: &[&str]) -> String {
    let output = StdCommand::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git command failed: git {}\nstderr: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn init_git_repo(repo: &Path) {
    run_git(repo, &["init"]);
    run_git(repo, &["config", "user.email", "init-test@example.invalid"]);
    run_git(repo, &["config", "user.name", "Init Integration Test"]);
    run_git(repo, &["config", "core.autocrlf", "false"]);
    run_git(repo, &["config", "commit.gpgsign", "false"]);
}

fn commit_file(repo: &Path, relative: &str, content: &str, msg: &str) {
    let path = repo.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
    run_git(repo, &["add", relative]);
    run_git(repo, &["commit", "-m", msg]);
}

const LIB_V1: &str = r#"/// Request timeout handling for the init fixture crate.
pub fn process_timeout(config: &str) -> String {
    format!("processing {config} with timeout")
}
"#;

const LIB_V2: &str = r#"/// Request timeout handling for the init fixture crate.
pub fn process_timeout(config: &str) -> String {
    format!("processing {config} with timeout")
}

/// A named widget in the init fixture crate.
pub struct Widget {
    pub name: String,
}

impl Widget {
    /// Build a widget with a timeout-aware name.
    pub fn new(name: &str) -> Self {
        Self {
            name: format!("{name}-with-timeout"),
        }
    }
}
"#;

/// A representative temporary Rust crate with real Git history: two commits,
/// the second adding a struct plus an impl block.
fn fixture_git_repo() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path();
    init_git_repo(repo);
    commit_file(repo, "src/lib.rs", LIB_V1, "initial commit");
    commit_file(
        repo,
        "src/lib.rs",
        LIB_V2,
        "add Widget with timeout-aware constructor",
    );
    temp
}

/// Runs `eg init` and parses the JSON bootstrap report from stdout.
/// Returns `(exit code, report, stderr)`.
fn run_init(repo: &Path, data_dir: &Path, extra: &[&str]) -> (i32, Value, String) {
    let mut cmd = eg();
    cmd.arg("init")
        .arg(repo)
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--format")
        .arg("json");
    for arg in extra {
        cmd.arg(arg);
    }
    let output = cmd.output().expect("eg init should execute");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let report: Value = serde_json::from_str(&stdout).unwrap_or_else(|_| {
        panic!("eg init stdout should be a JSON report, got:\n{stdout}\nstderr:\n{stderr}")
    });
    (code, report, stderr)
}

fn stage_statuses(report: &Value) -> BTreeMap<String, String> {
    report["stages"]
        .as_array()
        .expect("report should carry a stages array")
        .iter()
        .map(|stage| {
            (
                stage["name"].as_str().unwrap().to_owned(),
                stage["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Snapshot of the checkout safety invariants: HEAD, porcelain status, and
/// content hashes of every non-.git file.
fn checkout_snapshot(repo: &Path) -> (String, String, BTreeMap<String, String>) {
    let head = run_git(repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let status = run_git(repo, &["status", "--porcelain"]);
    let mut files = BTreeMap::new();
    let mut dirs = vec![repo.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().unwrap() != ".git" {
                    dirs.push(path);
                }
            } else {
                let rel = path
                    .strip_prefix(repo)
                    .unwrap()
                    .to_string_lossy()
                    .to_string();
                let hash = blake3::hash(&fs::read(&path).unwrap()).to_hex().to_string();
                files.insert(rel, hash);
            }
        }
    }
    (head, status, files)
}

fn query_lane(lane: &str, arg: &str, data_dir: &Path) -> std::process::Output {
    let mut cmd = eg();
    cmd.arg("query").arg(lane).arg(arg);
    cmd.arg("--data-dir").arg(data_dir);
    // `query context` always emits JSON and does not accept `--format`;
    // the symbol and semantic lanes need it for machine-readable output.
    if lane != "context" {
        cmd.arg("--format").arg("json");
    }
    cmd.output().expect("eg query should execute")
}

// ── AC: idempotency — second run is a no-op with exit 3 ─────────────────────

/// A second unchanged `eg init` converges to a no-op: exit code 3,
/// `status: "already_current"`, and unchanged counts.
#[test]
fn init_second_run_is_already_current() {
    let repo_temp = fixture_git_repo();
    let repo = repo_temp.path();
    let work_temp = tempfile::tempdir().expect("temp dir should be created");
    let store = work_temp.path().join("store");

    let (code, first, _) = run_init(repo, &store, &[]);
    assert_eq!(code, 0);
    assert_eq!(first["status"], "rebuilt");
    let total = first["records"]["total"].clone();

    let (code, second, _) = run_init(repo, &store, &[]);
    assert_eq!(code, 3, "second unchanged init should exit 3");
    assert_eq!(second["status"], "already_current");
    assert_eq!(second["records"]["total"], total);
    assert_eq!(
        second["stages"].as_array().unwrap().len(),
        0,
        "the no-op report carries no rebuilt stages"
    );

    // A third run after touching a tracked file rebuilds again.
    fs::write(repo.join("src/lib.rs"), format!("{LIB_V2}\n// touched\n")).unwrap();
    let (code, third, _) = run_init(repo, &store, &[]);
    assert_eq!(code, 0, "init after a tree change should rebuild");
    assert_eq!(third["status"], "rebuilt");
}

/// An identity override supplied ONLY through `egregore.toml` must drive init's
/// identity, idempotency probe and report exactly like the scans do: a second
/// unchanged run is `already_current`, not a rebuild under a mismatched
/// auto-detected identity.
#[test]
fn init_honors_a_config_only_repo_id_override() {
    let repo_temp = fixture_git_repo();
    let repo = repo_temp.path();
    let work_temp = tempfile::tempdir().expect("temp dir should be created");
    fs::write(
        work_temp.path().join("egregore.toml"),
        "repo_id_override = \"cfg-only-identity\"\n",
    )
    .unwrap();
    let store = work_temp.path().join("store");
    let run = |store: &Path| {
        let output = eg()
            .current_dir(work_temp.path())
            .arg("init")
            .arg(repo)
            .arg("--data-dir")
            .arg(store)
            .args(["--format", "json"])
            .output()
            .expect("eg init should execute");
        let code = output.status.code().unwrap_or(-1);
        let report: Value =
            serde_json::from_slice(&output.stdout).expect("stdout should be a JSON report");
        (code, report)
    };
    let (code, first) = run(&store);
    assert_eq!(code, 0);
    assert_eq!(first["status"], "rebuilt");
    assert_eq!(
        first["repository"]["identity_source"], "operator_override",
        "the report must name the configured identity, not an auto-detected one"
    );
    let (code, second) = run(&store);
    assert_eq!(code, 3, "unchanged second init must be already_current");
    assert_eq!(second["status"], "already_current");
}

/// `--no-embed` still parses and changes nothing: the store holds no vectors,
/// so each search makes them. The checkout stays as it was.
#[test]
fn init_with_no_embed_answers_and_leaves_the_checkout_alone() {
    let repo_temp = fixture_git_repo();
    let repo = repo_temp.path();
    let work_temp = tempfile::tempdir().expect("temp dir should be created");
    let store = work_temp.path().join("store");
    let before = checkout_snapshot(repo);
    let (code, report, _) = run_init(repo, &store, &["--no-embed"]);
    assert_eq!(code, 0);
    assert_eq!(report["status"], "rebuilt");
    assert_eq!(report["semantics"]["present"], true);
    assert_eq!(report["store_state"], "complete");
    assert_eq!(report["snapshot"]["head"], before.0.as_str());
    assert_eq!(checkout_snapshot(repo), before);
    for lane in ["symbol", "context"] {
        let answer = query_lane(lane, "Widget::new", &store);
        assert!(answer.status.success(), "{lane}: {answer:?}");
    }
}

// ── AC: non-Git repos skip history with named stages ────────────────────────

/// On a repository that is not a Git checkout, the history stages are
/// skipped with recorded reasons, the report names every stage, and the
/// resulting structural store is valid and queryable. The bootstrap is
/// `partial` (history was never available), not `rebuilt`.
#[test]
fn init_non_git_repo_skips_history_with_named_stages() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("plain");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), LIB_V1).unwrap();
    let store = temp.path().join("store");

    let (code, report, _) = run_init(&repo, &store, &[]);
    assert_eq!(code, 0, "init on a non-Git repo should still succeed");
    assert_eq!(report["status"], "partial");
    let stages = stage_statuses(&report);
    assert_eq!(stages["tree"], "completed");
    assert_eq!(stages["history"], "skipped");
    let skip_detail = report["stages"][0]["detail"].as_str().unwrap();
    assert!(
        skip_detail.contains("not_a_git_repository"),
        "the skip reason should name the preflight code, got: {skip_detail}"
    );
    assert_eq!(report["store_state"], "partial_history");
    assert!(report["records"]["total"].as_u64().unwrap() > 0);

    let symbol = query_lane("symbol", "process_timeout", &store);
    assert!(
        symbol.status.success(),
        "the tree store should be queryable"
    );
}

// ── AC: text format renders the same report ─────────────────────────────────

/// `--format text` renders the same bootstrap report as human-readable lines.
#[test]
fn init_text_format_renders_report() {
    let repo_temp = fixture_git_repo();
    let repo = repo_temp.path();
    let work_temp = tempfile::tempdir().expect("temp dir should be created");
    let store = work_temp.path().join("store");

    let output = eg()
        .arg("init")
        .arg(repo)
        .arg("--data-dir")
        .arg(&store)
        .arg("--format")
        .arg("text")
        .output()
        .expect("eg init should execute");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    for needle in [
        "init: rebuilt",
        "stage history: completed (records: 2)",
        "stage tree: completed",
        "semantics: present",
        "store_state: complete",
    ] {
        assert!(
            stdout.contains(needle),
            "text report should contain `{needle}`, got:\n{stdout}"
        );
    }
}

/// The store's snapshot must describe the tree that was scanned — including
/// its dirtiness. A dirty working tree is reported honestly (`dirty: true`);
/// reverting the edits afterwards rebuilds rather than converging to a false
/// `already_current` (the history batch's own `dirty=false` stamp is aligned
/// to the tree's snapshot before ingest).
#[test]
fn init_preserves_dirty_tree_snapshot() {
    let repo_temp = fixture_git_repo();
    let repo = repo_temp.path();
    let head = run_git(repo, &["rev-parse", "HEAD"]).trim().to_owned();
    // Dirty the tree without committing.
    fs::write(
        repo.join("src/lib.rs"),
        format!("{LIB_V2}\n// uncommitted scratch\n"),
    )
    .unwrap();

    let work_temp = tempfile::tempdir().expect("temp dir should be created");
    let store = work_temp.path().join("store");

    let (code, first, _) = run_init(repo, &store, &[]);
    assert_eq!(code, 0);
    assert_eq!(first["status"], "rebuilt");
    assert_eq!(first["snapshot"]["head"], head.as_str());
    assert_eq!(
        first["snapshot"]["dirty"], true,
        "the report must honestly reflect the dirty tree: {first}"
    );

    // Revert the dirty edit: the tree is clean at the same HEAD, but the
    // store was built from the dirty tree — init must rebuild, not no-op.
    run_git(repo, &["checkout", "--", "src/lib.rs"]);
    let (code, second, _) = run_init(repo, &store, &[]);
    assert_eq!(
        code, 0,
        "reverted dirty tree must rebuild, not report already_current"
    );
    assert_eq!(second["status"], "rebuilt");
    assert_eq!(second["snapshot"]["dirty"], false);

    // Now truly unchanged — converges to a no-op.
    let (code, third, _) = run_init(repo, &store, &[]);
    assert_eq!(code, 3);
    assert_eq!(third["status"], "already_current");
}

// ── AC: a store that cannot be made ─────────────────────────────────────────

/// A regular file stands where the parent of the data directory must be, so
/// no user can make the directory. The error names the cause.
#[test]
fn init_fails_when_the_store_cannot_be_made() {
    let temp = fixture_git_repo();
    let blocker = temp.path().join("blocker");
    fs::write(&blocker, b"not a directory").unwrap();
    let output = eg()
        .arg("init")
        .arg(temp.path())
        .arg("--data-dir")
        .arg(blocker.join("store"))
        .output()
        .expect("eg init should execute");
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("blocker"), "{stderr}");
}

// ── Issue #519: history window flags on `eg init` ───────────────────────────

/// A four-commit fixture: the default (full history) and each window form
/// must select exactly the documented commits.
fn four_commit_repo() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path();
    init_git_repo(repo);
    for n in 1..=4 {
        commit_file(
            repo,
            "src/lib.rs",
            &format!("pub fn f{n}() -> u32 {{ {n} }}\n"),
            &format!("commit {n}"),
        );
    }
    temp
}

/// Kinds of every record in an embedded store, via `eg export`.
fn exported_kinds(data_dir: &Path) -> Vec<String> {
    let out_dir = tempfile::tempdir().expect("export dir");
    let out = out_dir.path().join("export.jsonl");
    eg().arg("export")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();
    fs::read_to_string(&out)
        .expect("export should be readable")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["record_type"] == "node")
        .filter_map(|record| record["kind"].as_str().map(ToOwned::to_owned))
        .collect()
}

fn count_kind(kinds: &[String], kind: &str) -> usize {
    kinds.iter().filter(|k| *k == kind).count()
}

#[test]
fn init_max_commits_bounds_the_history_replay() {
    let temp = four_commit_repo();
    let store_dir = tempfile::tempdir().unwrap();
    let store = store_dir.path().join("store");
    let (code, report, stderr) = run_init(temp.path(), &store, &["--max-commits", "2"]);
    assert_eq!(
        code, 0,
        "windowed init should build the store; stderr:\n{stderr}"
    );
    let stages = stage_statuses(&report);
    assert_eq!(stages["history"], "completed");
    let kinds = exported_kinds(&store);
    assert_eq!(
        count_kind(&kinds, "Commit"),
        2,
        "exactly the 2 newest commits are replayed"
    );

    // Idempotent: the windowed store already holds the HEAD commit.
    let (code, report, _) = run_init(temp.path(), &store, &["--max-commits", "2"]);
    assert_eq!(code, 3, "second windowed init is already current");
    assert_eq!(report["status"], "already_current");
}

#[test]
fn init_without_window_flags_still_replays_full_history() {
    let temp = four_commit_repo();
    let store_dir = tempfile::tempdir().unwrap();
    let store = store_dir.path().join("store");
    let (code, _, stderr) = run_init(temp.path(), &store, &[]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let kinds = exported_kinds(&store);
    assert_eq!(
        count_kind(&kinds, "Commit"),
        4,
        "the default stays full history"
    );
}

#[test]
fn init_since_and_range_windows_select_the_documented_commits() {
    let temp = four_commit_repo();
    let repo = temp.path();
    let shas: Vec<String> = run_git(repo, &["rev-list", "--reverse", "HEAD"])
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(shas.len(), 4);

    let store_dir = tempfile::tempdir().unwrap();
    let range_store = store_dir.path().join("range");
    let (code, _, stderr) = run_init(repo, &range_store, &["--from", &shas[1], "--to", &shas[3]]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert_eq!(count_kind(&exported_kinds(&range_store), "Commit"), 2);

    let since_store = store_dir.path().join("since");
    let (code, _, stderr) = run_init(repo, &since_store, &["--since", "1970-01-01T00:00:00Z"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert_eq!(count_kind(&exported_kinds(&since_store), "Commit"), 4);
}

/// Runs `eg init` expecting a pre-write refusal: exit 2, the single-line JSON
/// diagnostic on stderr, and no store written.
fn assert_init_window_refused(extra: &[&str], expected_code: &str) {
    let temp = four_commit_repo();
    let store_dir = tempfile::tempdir().unwrap();
    let store = store_dir.path().join("store");
    let output = eg()
        .arg("init")
        .arg(temp.path())
        .arg("--data-dir")
        .arg(&store)
        .args(extra)
        .output()
        .expect("eg init should execute");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "{extra:?} must refuse; stderr:\n{stderr}"
    );
    let diag: Value = serde_json::from_str(stderr.lines().last().unwrap_or_default())
        .unwrap_or_else(|_| panic!("stderr should end with a JSON diagnostic:\n{stderr}"));
    assert_eq!(diag["code"], expected_code, "{extra:?}");
    assert!(
        !store.exists(),
        "{extra:?}: a refused window must not write the store"
    );
}

#[test]
fn init_refuses_bad_windows_before_writing_anything() {
    assert_init_window_refused(&["--max-commits", "0"], "invalid_window");
    assert_init_window_refused(&["--max-commits", "lots"], "invalid_window");
    assert_init_window_refused(&["--since", "yesterday"], "invalid_window");
    assert_init_window_refused(
        &["--max-commits", "1", "--since", "2026-01-01T00:00:00Z"],
        "conflicting_window",
    );
    assert_init_window_refused(&["--since", "2999-01-01T00:00:00Z"], "empty_window");
    assert_init_window_refused(&["--from", "no-such-rev"], "unresolvable_rev");
}
