//! Integration tests for `eg refresh` (issue #98).
//!
//! Coverage map:
//!   AC1  — end-to-end refresh workflow exists and succeeds
//!   AC2  — JSON report contains rebuilt/reused/tombstoned sets (proportional work)
//!   AC3  — query reflects add / remove / move transitions after refresh
//!   AC4  — resurrection: removed-then-re-added symbol is live again
//!   AC5  — no-op refresh (unchanged files) writes no new records or tombstones
//!   AC6  — successful refresh reports `freshness_after_refresh` = "fresh"
//!   AC7  — non-codegraph records survive a refresh unchanged
//!   AC8  — `embed_status` field documents embedding state
//!   AC9  — missing store → exit 2 `"no_prior_scan"`; wrong identity → exit 2 `"repository_identity_mismatch"`
//!   AC10 — identical rebuilt/reused/tombstoned sets across 5 independent runs

#![allow(missing_docs)]

use std::{fs, path::Path};

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

/// Initializes `repo` as a Git repo with one deterministic commit, so the tree
/// has a clean committed HEAD. `freshness_after_refresh` mirrors `eg freshness`,
/// which reports `unknown` for a non-Git directory and `fresh` only for a clean
/// tree at a committed HEAD (OO1).
fn git_init_commit(repo: &Path) {
    let run = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()
            .expect("git should run")
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    };
    run(&["init"]);
    run(&["config", "user.email", "test@example.invalid"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "commit.gpgsign", "false"]);
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);
}

/// Commits every change in `repo` one day after [`git_init_commit`].
#[cfg(feature = "embedded-aletheiadb")]
fn git_commit_all(repo: &Path, message: &str) {
    for args in [&["add", "-A"][..], &["commit", "-m", message][..]] {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-01-02T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-02T00:00:00Z")
            .output()
            .expect("git should run")
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }
}

/// Bootstrap: full `eg scan` + `eg ingest --adapter embedded` into `data_dir`.
/// This creates the embedded store that `eg refresh` will later update.
#[cfg(feature = "embedded-aletheiadb")]
fn initial_ingest(temp: &tempfile::TempDir, repo: &Path, data_dir: &Path) {
    let graph_path = temp.path().join("initial.jsonl");
    egregore()
        .arg("scan")
        .arg(repo)
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();
    egregore()
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("embedded")
        .arg("--data-dir")
        .arg(data_dir)
        .assert()
        .success();
}

// ── AC9: Precondition failure — no prior store ─────────────────────────────

/// AC9: `--data-dir` does not exist → exit 2 with `no_prior_scan` diagnostic.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_without_prior_store_exits_2_with_no_prior_scan() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write");
    let missing_store = temp.path().join("nonexistent-store");

    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&missing_store)
        .assert()
        .code(2)
        .stderr(predicate::str::contains(r#""code":"no_prior_scan""#));
}

// ── AC9: Precondition failure — wrong repository identity ──────────────────

/// AC9: Cache has a different `repository_id` → exit 2 with `repository_identity_mismatch`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_with_mismatched_repo_identity_exits_2() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // Inject a cache file claiming a completely different repository_id.
    let cache_path = data_dir.join("codegraph-cache.json");
    let wrong_cache = serde_json::json!({
        "schema_version": 4,
        "repository_id": "codegraph:v4:completely-different-repo-id",
        "files": { "src/lib.rs": { "hash": "aabbccdd", "records": [] } }
    });
    fs::write(
        &cache_path,
        serde_json::to_string_pretty(&wrong_cache).expect("json"),
    )
    .expect("write cache");

    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            r#""code":"repository_identity_mismatch""#,
        ));
}

// ── AC1 + AC2: Basic success, JSON report fields present ──────────────────

/// AC1 + AC2: `refresh` succeeds and `--format json` output contains all required fields.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_format_json_contains_required_fields() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON output");
    assert!(
        parsed.get("rebuilt_files").is_some(),
        "must have rebuilt_files"
    );
    assert!(
        parsed.get("reused_files").is_some(),
        "must have reused_files"
    );
    assert!(
        parsed.get("tombstoned_files").is_some(),
        "must have tombstoned_files"
    );
    assert!(
        parsed.get("rebuilt_count").is_some(),
        "must have rebuilt_count"
    );
    assert!(
        parsed.get("reused_count").is_some(),
        "must have reused_count"
    );
    assert!(
        parsed.get("tombstoned_count").is_some(),
        "must have tombstoned_count"
    );
    assert!(
        parsed.get("embed_status").is_some(),
        "must have embed_status"
    );
    assert!(
        parsed.get("freshness_after_refresh").is_some(),
        "must have freshness_after_refresh"
    );
}

// ── AC5 + AC2: No-op for unchanged repo ───────────────────────────────────

/// AC5: Second refresh on an unchanged repo reports all files reused, none rebuilt/tombstoned.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_is_noop_when_files_unchanged() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // First refresh builds the cache.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Second refresh: nothing changed.
    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert_eq!(parsed["rebuilt_count"], 0, "no files should be rebuilt");
    assert_eq!(
        parsed["tombstoned_count"], 0,
        "no files should be tombstoned"
    );
    assert!(
        parsed["reused_count"].as_u64().unwrap_or(0) > 0,
        "unchanged files must be reused"
    );
}

// ── AC2: Proportional rebuild ──────────────────────────────────────────────

/// AC2: Only the changed file is rebuilt; the unchanged file is reused.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_rebuilds_only_changed_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write lib.rs");
    fs::write(repo.join("src/extra.rs"), "pub fn g() -> usize { 2 }\n").expect("write extra.rs");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // First refresh: both files rebuilt (no cache yet).
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Modify only lib.rs.
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 42 }\n").expect("modify lib.rs");

    // Second refresh: only lib.rs rebuilt, extra.rs reused.
    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert_eq!(parsed["rebuilt_count"], 1, "only the changed file rebuilt");
    assert_eq!(parsed["reused_count"], 1, "unchanged file reused");
    assert_eq!(parsed["tombstoned_count"], 0, "no tombstones");
    let rebuilt = parsed["rebuilt_files"].as_array().expect("array");
    assert!(
        rebuilt.iter().any(|f| f.as_str() == Some("src/lib.rs")),
        "rebuilt_files must contain src/lib.rs"
    );
    let reused = parsed["reused_files"].as_array().expect("array");
    assert!(
        reused.iter().any(|f| f.as_str() == Some("src/extra.rs")),
        "reused_files must contain src/extra.rs"
    );
}

// ── AC2: Removed file tombstoned ───────────────────────────────────────────

/// AC2: A deleted source file appears in `tombstoned_files` in the JSON report.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_tombstones_removed_file_in_report() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write lib.rs");
    fs::write(
        repo.join("src/gone.rs"),
        "pub fn will_go() -> usize { 0 }\n",
    )
    .expect("write gone.rs");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // First refresh creates the cache.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    fs::remove_file(repo.join("src/gone.rs")).expect("remove gone.rs");

    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert_eq!(parsed["tombstoned_count"], 1, "one file tombstoned");
    let tombstoned = parsed["tombstoned_files"].as_array().expect("array");
    assert!(
        tombstoned.iter().any(|f| f.as_str() == Some("src/gone.rs")),
        "tombstoned_files must contain src/gone.rs"
    );
}

// ── AC3 (add): New symbol visible after refresh ────────────────────────────

/// AC3: A symbol added to the working tree is returned by `eg query symbol` after refresh.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_query_reflects_added_symbol() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn original() -> usize { 1 }\n",
    )
    .expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Add a new function.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn original() -> usize { 1 }\npub fn brand_new() -> usize { 99 }\n",
    )
    .expect("update");

    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    egregore()
        .args(["query", "symbol", "brand_new", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("brand_new"));
}

// ── AC3 (remove): Deleted symbol absent after refresh ─────────────────────

/// AC3: A symbol removed from the working tree is no longer returned by `eg query symbol`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_query_does_not_return_removed_symbol() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn keep_me() -> usize { 1 }\npub fn remove_me() -> usize { 2 }\n",
    )
    .expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // First refresh puts both symbols in the store.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Remove one function.
    fs::write(repo.join("src/lib.rs"), "pub fn keep_me() -> usize { 1 }\n").expect("update");

    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    assert_marked_deleted(&data_dir, "remove_me");
}

// ── AC3 (move): Updated span after refresh ────────────────────────────────

/// AC3: A symbol whose body shifted to a new line returns the updated `start_line`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_query_returns_updated_span_for_moved_symbol() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    // `move_me` starts on line 1.
    fs::write(repo.join("src/lib.rs"), "pub fn move_me() -> usize { 1 }\n").expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Push `move_me` to line 2 by prepending a comment.
    fs::write(
        repo.join("src/lib.rs"),
        "// preamble\npub fn move_me() -> usize { 1 }\n",
    )
    .expect("update");

    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    let stdout = egregore()
        .args(["query", "symbol", "move_me", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert_eq!(
        parsed["span"]["start_line"], 2,
        "moved symbol must report updated start_line = 2"
    );
}

// ── AC4: Resurrection ─────────────────────────────────────────────────────

/// AC4: A symbol removed in refresh 2 and re-added in refresh 3 is returned as live.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_resurrects_symbol_after_remove_then_readd() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn resurrect_me() -> usize { 1 }\n",
    )
    .expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // Refresh 1: `resurrect_me` enters the store.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Refresh 2: remove it.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn other_fn() -> usize { 0 }\n",
    )
    .expect("remove");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Verify it is gone.
    assert_marked_deleted(&data_dir, "resurrect_me");

    // Refresh 3: re-add it.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn other_fn() -> usize { 0 }\npub fn resurrect_me() -> usize { 1 }\n",
    )
    .expect("readd");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Must be live again — not permanently suppressed by its earlier
    // tombstone, and no longer marked deleted.
    let (code, rows) = symbol_rows(&data_dir, "resurrect_me", &[]);
    assert_eq!(code, Some(0));
    assert!(!rows.is_empty(), "resurrect_me is found");
    assert!(
        rows.iter().all(|row| row.get("status").is_none()),
        "a re-added symbol carries no deletion marker: {rows:?}"
    );
}

// ── AC6: Freshness reported after refresh ─────────────────────────────────

/// AC6: Successful refresh of a clean committed tree reports
/// `freshness_after_refresh = "fresh"`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_reports_freshness_after_refresh() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write");
    // Clean committed Git tree so the verdict is genuinely `fresh` (OO1): a
    // non-Git directory would now correctly report `unknown`, matching the
    // verdict `eg freshness` gives.
    git_init_commit(&repo);
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert_eq!(
        parsed["freshness_after_refresh"], "fresh",
        "successful refresh must report freshness_after_refresh = \"fresh\""
    );
}

// ── AC7: Trust preservation ────────────────────────────────────────────────

/// AC7: Agent-memory Observation records written to the store are not removed by refresh.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_preserves_non_codegraph_records() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // Cite a record that really resolves in the store: ingest quarantines an
    // observation whose evidence target does not (issue #241).
    let evidence_target = fs::read_to_string(temp.path().join("initial.jsonl"))
        .expect("initial graph")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|row| row["record_type"] == "node" && row["kind"] == "File")
        .and_then(|row| row["id"].as_str().map(str::to_owned))
        .expect("scan must emit a File node");

    // Write and ingest an Observation into the store.
    let obs_path = temp.path().join("obs.jsonl");
    egregore()
        .args([
            "write",
            "observation",
            "--agent-id",
            "test-agent",
            "--session-id",
            "sess-001",
            "--observed-at",
            "2026-06-01T00:00:00Z",
            "--source-handle",
            "src/lib.rs:sha256:abc",
            "--text",
            "observation that must survive refresh",
            "--evidence-domain",
            "codegraph",
            "--evidence-target",
            &evidence_target,
            "--out",
        ])
        .arg(&obs_path)
        .assert()
        .success();
    egregore()
        .arg("ingest")
        .arg(&obs_path)
        .arg("--adapter")
        .arg("embedded")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Modify a source file and refresh.
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 42 }\n").expect("modify");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Open the embedded store and verify the Observation record still exists.
    let sink = aletheia_egregore::adapters::EmbeddedAletheiaSink::open(&data_dir)
        .expect("embedded store should reopen after refresh");
    let records = sink
        .read_all_records()
        .expect("should read all records after refresh");
    assert!(
        records.iter().any(|r| matches!(
            r,
            aletheia_egregore::GraphRecord::Node {
                kind: aletheia_egregore::NodeKind::Observation,
                ..
            }
        )),
        "agent-memory Observation must survive refresh without deletion or corruption"
    );
}

// ── AC8: Embed status ──────────────────────────────────────────────────────

/// AC8: Without `--embed`, `embed_status` is `"not_requested"` in the JSON report.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_embed_status_is_not_requested_without_embed_flag() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // First refresh to build cache.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Second refresh (no changes): embed_status must be "not_requested".
    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert_eq!(
        parsed["embed_status"], "not_requested",
        "embed_status must be \"not_requested\" when --embed is absent"
    );
}

// ── AC3 (deleted file): Symbols from deleted file tombstoned ──────────────

/// AC3: Symbols from a deleted source file are no longer returned by `eg query symbol`
/// after refresh.  Regression: `file_tombstone` only tombstoned the File node, leaving
/// Symbol nodes and DEFINES edges live in the store.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_query_does_not_return_symbol_from_deleted_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn keep_me() -> usize { 1 }\n").expect("write lib.rs");
    fs::write(
        repo.join("src/gone.rs"),
        "pub fn in_gone_file() -> usize { 0 }\n",
    )
    .expect("write gone.rs");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // First refresh: both files in the store.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Verify `in_gone_file` is initially live in the store.
    {
        let sink = aletheia_egregore::adapters::EmbeddedAletheiaSink::open(&data_dir)
            .expect("store should open");
        let records = sink.read_all_records().expect("should read records");
        assert!(
            records.iter().any(|r| matches!(
                r,
                aletheia_egregore::GraphRecord::Node { name: Some(n), .. }
                    if n.contains("in_gone_file")
            )),
            "symbol from gone.rs must be live in the store before file deletion"
        );
    }

    // Delete gone.rs.
    fs::remove_file(repo.join("src/gone.rs")).expect("remove gone.rs");

    // Refresh: gone.rs tombstoned along with all its symbol records.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Symbols from the deleted file must not be live in the store after refresh.
    {
        let sink = aletheia_egregore::adapters::EmbeddedAletheiaSink::open(&data_dir)
            .expect("store should reopen after refresh");
        let records = sink
            .read_all_records()
            .expect("should read records after refresh");
        assert!(
            !records.iter().any(|r| matches!(
                r,
                aletheia_egregore::GraphRecord::Node { name: Some(n), .. }
                    if n.contains("in_gone_file")
            )),
            "symbol from deleted file must not be live in the store after refresh"
        );
    }
}

// ── AC3 (remove-again cycle): Second removal must re-dead the symbol ───────

/// AC3: A symbol removed, re-added, then removed again must remain dead after the
/// second removal.  Regression: the same tombstone ID was produced for every removal
/// of the same symbol, so the second write was skipped as Matched, leaving the
/// re-added node (with higher `egregore_seq`) as the winner.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_query_does_not_return_symbol_after_remove_readd_remove() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn cycle_me() -> usize { 1 }\n",
    )
    .expect("write");
    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);

    // Refresh 1: cycle_me enters the store.
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Refresh 2: remove cycle_me.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn other_fn() -> usize { 0 }\n",
    )
    .expect("remove");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();
    assert_marked_deleted(&data_dir, "cycle_me");

    // Refresh 3: re-add cycle_me.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn other_fn() -> usize { 0 }\npub fn cycle_me() -> usize { 1 }\n",
    )
    .expect("readd");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();
    egregore()
        .args(["query", "symbol", "cycle_me", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("cycle_me"));

    // Refresh 4: remove cycle_me again.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn other_fn() -> usize { 0 }\n",
    )
    .expect("remove again");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    // Must be dead again — the new tombstone must supersede the re-added node.
    assert_marked_deleted(&data_dir, "cycle_me");
}

// ── AC10: Determinism ──────────────────────────────────────────────────────

/// AC10: Applying the same working-tree change five times from independent identical
/// prior states produces byte-identical `rebuilt_files`/`reused_files`/`tombstoned_files`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_is_deterministic_across_five_runs() {
    let mut outputs: Vec<(serde_json::Value, serde_json::Value, serde_json::Value)> = Vec::new();

    for _ in 0..5 {
        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join("src")).expect("src dir");
        fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 1 }\n").expect("write lib.rs");
        fs::write(repo.join("src/extra.rs"), "pub fn g() -> usize { 2 }\n")
            .expect("write extra.rs");
        let data_dir = temp.path().join("store");
        initial_ingest(&temp, &repo, &data_dir);

        // First refresh builds the cache.
        egregore()
            .arg("refresh")
            .arg(&repo)
            .arg("--data-dir")
            .arg(&data_dir)
            .assert()
            .success();

        // Apply the same change: modify lib.rs.
        fs::write(repo.join("src/lib.rs"), "pub fn f() -> usize { 42 }\n").expect("modify");

        // Capture the report for the incremental refresh.
        let stdout = egregore()
            .arg("refresh")
            .arg(&repo)
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--format")
            .arg("json")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();

        let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
        outputs.push((
            parsed["rebuilt_files"].clone(),
            parsed["reused_files"].clone(),
            parsed["tombstoned_files"].clone(),
        ));
    }

    assert!(
        outputs.windows(2).all(|w| w[0] == w[1]),
        "refresh must produce byte-identical rebuilt/reused/tombstoned sets across 5 independent runs"
    );
}

// ── Cold cache: the FIRST refresh after a bootstrap retires stale records ──

/// The first `eg refresh` after `eg scan` + `eg ingest` has no cache to diff
/// against. It used to re-ingest the tree but tombstone NOTHING, so a deleted
/// file's symbols and a renamed function's old name stayed live forever (every
/// other test in this file primes the cache with a no-op refresh first, which
/// is why none caught it). The refresh now recovers the diff from the store —
/// and touches neither a co-resident repository nor anything still present.
#[cfg(feature = "embedded-aletheiadb")]
#[allow(clippy::too_many_lines)]
#[test]
fn first_refresh_after_bootstrap_retires_deleted_and_renamed_symbols() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn keep_me() -> usize { 1 }\npub fn old_name() -> usize { 2 }\n",
    )
    .expect("write lib.rs");
    fs::write(
        repo.join("src/gone.rs"),
        "pub fn will_go() -> usize { 0 }\n",
    )
    .expect("write gone.rs");
    git_init_commit(&repo);

    // A second, unrelated repository shares the store and must be untouched.
    let other = temp.path().join("other");
    fs::create_dir_all(other.join("src")).expect("other src dir");
    fs::write(
        other.join("src/lib.rs"),
        "pub fn neighbour() -> usize { 3 }\n",
    )
    .expect("write other");
    git_init_commit(&other);

    let data_dir = temp.path().join("store");
    initial_ingest(&temp, &repo, &data_dir);
    let other_graph = temp.path().join("other.jsonl");
    egregore()
        .arg("scan")
        .arg(&other)
        .arg("--out")
        .arg(&other_graph)
        .assert()
        .success();
    egregore()
        .arg("ingest")
        .arg(&other_graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    // Edit BEFORE any refresh, so the first refresh runs with no cache.
    fs::remove_file(repo.join("src/gone.rs")).expect("remove gone.rs");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn keep_me() -> usize { 1 }\npub fn new_name() -> usize { 2 }\n",
    )
    .expect("rename function");

    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .args(["--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert!(
        report["cold_cache_retired_records"].as_u64().unwrap_or(0) >= 2,
        "the cold refresh must retire the stale records: {report}"
    );

    // The deleted file's symbol and the renamed function's old name are
    // retired (still searchable, marked deleted); the rest stays live.
    assert_marked_deleted(&data_dir, "gone::will_go");
    assert_marked_deleted(&data_dir, "old_name");
    assert_live(&data_dir, "new_name");
    assert_live(&data_dir, "keep_me");
    // A co-resident repository's symbol must never be retired.
    assert_live(&data_dir, "neighbour");

    // A second refresh now has a cache and has nothing left to retire.
    let stdout = egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .args(["--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: serde_json::Value = serde_json::from_slice(&stdout).expect("valid JSON");
    assert_eq!(report["cold_cache_retired_records"], 0, "{report}");
    assert_eq!(report["rebuilt_count"], 0, "{report}");
}

// ── Deleted code stays searchable, marked deleted ──

/// A removed symbol is never answered as LIVE: `eg query symbol` returns it
/// only as rows marked `status: deleted` (deleted code stays searchable).
#[cfg(feature = "embedded-aletheiadb")]
fn assert_marked_deleted(data_dir: &Path, name: &str) {
    let (code, rows) = symbol_rows(data_dir, name, &[]);
    assert_eq!(code, Some(0), "{name} stays searchable");
    assert!(!rows.is_empty(), "{name} has a deleted row");
    assert!(
        rows.iter().all(|row| row["status"] == "deleted"),
        "{name} must not answer as live: {rows:?}"
    );
}

/// `name` answers with at least one LIVE row (no deletion marker).
#[cfg(feature = "embedded-aletheiadb")]
fn assert_live(data_dir: &Path, name: &str) {
    let (code, rows) = symbol_rows(data_dir, name, &[]);
    assert_eq!(code, Some(0), "{name} must be live");
    assert!(
        rows.iter().any(|row| row.get("status").is_none()),
        "{name} has a live row: {rows:?}"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
fn symbol_rows(
    data_dir: &std::path::Path,
    name: &str,
    extra: &[&str],
) -> (Option<i32>, Vec<Value>) {
    let output = egregore()
        .args(["query", "symbol", name, "--data-dir"])
        .arg(data_dir)
        .args(extra)
        .output()
        .expect("query should run");
    let rows = String::from_utf8(output.stdout)
        .expect("utf8 stdout")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row.get("name").and_then(Value::as_str) == Some(name))
        .collect();
    (output.status.code(), rows)
}

#[cfg(feature = "embedded-aletheiadb")]
fn head_sha(repo: &std::path::Path) -> String {
    String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse")
            .stdout,
    )
    .expect("utf8 sha")
    .trim()
    .to_owned()
}

/// `eg init` replays Git history, so every symbol also has a commit-stamped
/// version at HEAD, and tombstones never suppress history versions. Deleting
/// a file in the working tree and refreshing therefore used to leave the
/// deleted symbol answering as an ordinary LIVE row from the HEAD snapshot.
/// It must instead come back marked `status: deleted` with a `refresh`
/// basis, citing the retiring tombstone — never silently live, never hidden.
/// A symbol deleted by a COMMIT comes back marked too, naming the commit.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
#[allow(clippy::too_many_lines)]
fn deleted_symbols_on_init_store_are_marked_not_live_and_not_hidden() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn keep_me() -> usize { 1 }\n").expect("write lib.rs");
    fs::write(
        repo.join("src/gone.rs"),
        "pub fn will_go() -> usize { 0 }\n",
    )
    .expect("write gone.rs");
    fs::write(
        repo.join("src/cg.rs"),
        "pub fn committed_gone() -> u8 { 3 }\n",
    )
    .expect("write cg.rs");
    git_init_commit(&repo);
    let introducing = head_sha(&repo);
    fs::remove_file(repo.join("src/cg.rs")).expect("remove cg.rs");
    git_commit_all(&repo, "remove cg");
    let removing = head_sha(&repo);

    let data_dir = temp.path().join("store");
    egregore()
        .arg("init")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--no-embed")
        .assert()
        .success();

    // Uncommitted working-tree edits: one deletion, one addition.
    fs::remove_file(repo.join("src/gone.rs")).expect("remove gone.rs");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn keep_me() -> usize { 1 }\npub fn added() -> usize { 2 }\n",
    )
    .expect("add a function");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    let (code, rows) = symbol_rows(&data_dir, "gone::will_go", &[]);
    assert_eq!(code, Some(0), "a deleted symbol stays searchable");
    assert_eq!(rows.len(), 1, "one row for the deleted symbol: {rows:?}");
    assert_eq!(
        rows[0]["status"], "deleted",
        "never presented as live: {:?}",
        rows[0]
    );
    assert_eq!(rows[0]["deletion"]["basis"], "refresh");
    assert_eq!(
        rows[0]["deletion"]["scanned_head_commit"],
        removing.as_str()
    );
    assert!(
        rows[0]["deletion"]["tombstone_record_id"]
            .as_str()
            .is_some(),
        "the retiring tombstone is cited: {:?}",
        rows[0]
    );
    assert_eq!(rows[0]["repo_relative_path"], "src/gone.rs");

    let (code, rows) = symbol_rows(&data_dir, "cg::committed_gone", &[]);
    assert_eq!(
        code,
        Some(0),
        "a symbol deleted by a commit stays searchable"
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], "deleted");
    assert_eq!(rows[0]["deletion"]["basis"], "commit");
    assert_eq!(rows[0]["deletion"]["deleted_in_commit"], removing.as_str());
    assert!(rows[0]["deletion"]["deleted_at"].as_str().is_some());
    assert_eq!(
        rows[0]["git_commit"],
        introducing.as_str(),
        "last version before removal"
    );

    for live in ["added", "keep_me"] {
        let (code, rows) = symbol_rows(&data_dir, live, &[]);
        assert_eq!(code, Some(0), "{live} is live");
        assert!(
            rows.iter()
                .all(|row| row.get("status").is_none() && row.get("deletion").is_none()),
            "a live row carries no deletion marker: {rows:?}"
        );
    }

    // The commit-pinned view is unchanged: at HEAD the committed file still
    // has the symbol, so it is an ordinary row there.
    let (code, rows) = symbol_rows(&data_dir, "gone::will_go", &["--at", &removing]);
    assert_eq!(code, Some(0));
    assert!(
        rows.iter().all(|row| row.get("status").is_none()),
        "{rows:?}"
    );

    // Lifeline still finds the refresh-deleted symbol's history.
    let lifeline = egregore()
        .args(["query", "lifeline", "gone::will_go", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("lifeline should run");
    assert_eq!(
        lifeline.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&lifeline.stdout)
    );
    assert!(String::from_utf8_lossy(&lifeline.stdout).contains("\"introduced\""));

    // A HEAD-anchored graph lane does not treat the deleted symbol as live.
    egregore()
        .args(["query", "deps", "gone::will_go", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .code(2);

    // An unknown name is still a plain no-match.
    let (code, _) = symbol_rows(&data_dir, "never_existed", &[]);
    assert_eq!(code, Some(2));
}

/// `eg refresh` catches history up (ADR 0012), so a symbol whose removal it
/// replays has a recorded removing commit, exactly like a fresh `eg init` of
/// the same history. It must answer `basis: commit` naming that commit, not
/// `basis: refresh` ("whether the removal is committed is not recorded"),
/// whether the refresh first saw the deletion committed or still in the tree.
/// A deletion that is still uncommitted keeps `basis: refresh`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_caught_up_deletion_names_its_commit_like_a_fresh_init() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn keep_me() -> usize { 1 }\n").expect("write lib.rs");
    fs::write(repo.join("src/cg.rs"), "pub fn committed_gone() {}\n").expect("write cg.rs");
    fs::write(repo.join("src/wt.rs"), "pub fn tree_first() {}\n").expect("write wt.rs");
    git_init_commit(&repo);

    let data_dir = temp.path().join("store");
    egregore()
        .arg("init")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--no-embed")
        .assert()
        .success();
    let refresh = || {
        egregore()
            .arg("refresh")
            .arg(&repo)
            .arg("--data-dir")
            .arg(&data_dir)
            .assert()
            .success();
    };

    // `wt.rs` leaves the tree first; the refresh sees an uncommitted removal.
    fs::remove_file(repo.join("src/wt.rs")).expect("remove wt.rs");
    refresh();
    let (_, rows) = symbol_rows(&data_dir, "wt::tree_first", &[]);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["deletion"]["basis"], "refresh", "{rows:?}");

    // Both removals are committed; this refresh replays that commit.
    fs::remove_file(repo.join("src/cg.rs")).expect("remove cg.rs");
    git_commit_all(&repo, "remove cg and wt");
    let removing = head_sha(&repo);
    refresh();

    for name in ["cg::committed_gone", "wt::tree_first"] {
        let (code, rows) = symbol_rows(&data_dir, name, &[]);
        assert_eq!(code, Some(0), "{name} stays searchable");
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!(rows[0]["status"], "deleted", "{name}: {rows:?}");
        assert_eq!(rows[0]["deletion"]["basis"], "commit", "{name}: {rows:?}");
        assert_eq!(
            rows[0]["deletion"]["deleted_in_commit"],
            removing.as_str(),
            "{name}: {rows:?}"
        );
        assert!(
            rows[0]["deletion"]["deleted_at"].as_str().is_some(),
            "{name}: {rows:?}"
        );
    }

    // The partial-name lane shares the deletion marker (#585).
    let output = egregore()
        .args(["query", "symbols", "*_gone*", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("symbols should run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\"basis\":\"commit\"") && !stdout.contains("\"basis\":\"refresh\""),
        "{stdout}"
    );
}

/// A side branch removed a symbol, but the merge kept it from the other
/// parent, so the committed HEAD still has it. Deleting it in the working
/// tree and refreshing is an uncommitted removal: it must stay
/// `basis: refresh`, never name the side branch's removal as the commit.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn refresh_deletion_of_a_symbol_the_merge_kept_stays_refresh() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn keep_me() -> usize { 1 }\n").expect("write lib.rs");
    fs::write(repo.join("src/kept.rs"), "pub fn merge_kept() {}\n").expect("write kept.rs");
    git_init_commit(&repo);
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-01-03T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-03T00:00:00Z")
            .output()
            .expect("git should run")
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    };
    let trunk = String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["branch", "--show-current"])
            .output()
            .expect("git branch")
            .stdout,
    )
    .expect("utf8 branch")
    .trim()
    .to_owned();
    git(&["checkout", "-q", "-b", "side"]);
    fs::remove_file(repo.join("src/kept.rs")).expect("remove kept.rs on side");
    git_commit_all(&repo, "side removes kept");
    git(&["checkout", "-q", &trunk]);
    fs::write(repo.join("src/lib.rs"), "pub fn keep_me() -> usize { 2 }\n").expect("edit lib.rs");
    git(&["commit", "-qam", "trunk edits lib"]);
    git(&[
        "merge",
        "-q",
        "--no-ff",
        "-s",
        "ours",
        "side",
        "-m",
        "merge keeps kept",
    ]);
    assert!(repo.join("src/kept.rs").exists(), "the merge kept the file");

    let data_dir = temp.path().join("store");
    egregore()
        .arg("init")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--no-embed")
        .assert()
        .success();
    fs::remove_file(repo.join("src/kept.rs")).expect("remove kept.rs");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    let (code, rows) = symbol_rows(&data_dir, "kept::merge_kept", &[]);
    assert_eq!(code, Some(0), "stays searchable");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], "deleted", "{rows:?}");
    assert_eq!(rows[0]["deletion"]["basis"], "refresh", "{rows:?}");
}

/// A store built with `eg scan` + `eg ingest` has no history snapshots, and
/// its serving read drops tombstoned nodes outright — so a symbol deleted in
/// the working tree and refreshed used to be unfindable. It must come back
/// marked deleted, from both `--data-dir` and an exported `--graph`.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn deleted_symbol_on_scan_ingest_store_is_searchable_and_marked() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), "pub fn keep_me() -> usize { 1 }\n").expect("write lib.rs");
    fs::write(
        repo.join("src/gone.rs"),
        "pub fn will_go() -> usize { 0 }\n",
    )
    .expect("write gone.rs");
    git_init_commit(&repo);
    let graph = temp.path().join("graph.jsonl");
    egregore()
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let data_dir = temp.path().join("store");
    egregore()
        .arg("ingest")
        .arg(&graph)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();
    fs::remove_file(repo.join("src/gone.rs")).expect("remove gone.rs");
    egregore()
        .arg("refresh")
        .arg(&repo)
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    let (code, rows) = symbol_rows(&data_dir, "gone::will_go", &[]);
    assert_eq!(code, Some(0), "deleted symbol must be findable");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], "deleted");
    assert_eq!(rows[0]["deletion"]["basis"], "refresh");

    let exported = temp.path().join("export.jsonl");
    egregore()
        .args(["export", "--data-dir"])
        .arg(&data_dir)
        .arg("--out")
        .arg(&exported)
        .assert()
        .success();
    let output = egregore()
        .args(["query", "symbol", "gone::will_go", "--graph"])
        .arg(&exported)
        .output()
        .expect("graph query should run");
    assert_eq!(output.status.code(), Some(0));
    let row: Value = serde_json::from_str(
        String::from_utf8(output.stdout)
            .expect("utf8")
            .lines()
            .next()
            .expect("a row"),
    )
    .expect("json row");
    assert_eq!(row["status"], "deleted");
    assert_eq!(row["deletion"]["basis"], "refresh");

    let (code, rows) = symbol_rows(&data_dir, "keep_me", &[]);
    assert_eq!(code, Some(0));
    assert!(
        rows.iter().all(|row| row.get("status").is_none()),
        "{rows:?}"
    );
}
