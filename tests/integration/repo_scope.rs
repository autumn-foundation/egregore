//! Repository-scoped query workflows (issue #67).
//!
//! A shared local store may contain multiple repositories with colliding
//! repo-relative paths and symbol names. These tests pin the contract that
//! public code-oriented queries either scope to exactly one repository or keep
//! the repository boundary visible on every returned row — never silently
//! picking one repository.
#![allow(missing_docs)]

use std::{fs, path::PathBuf};

use aletheia_egregore::{
    EdgeLabel, EmbeddingModel, GraphRecord, IdentitySource, MetricKind, NodeKind,
    RepositoryIdentityPayload, SelectionBasis, SemanticDriftMetadata, SourceSpan, TemporalMetadata,
    ir::{Graph, stable_id},
};
use assert_cmd::Command;
use predicates::prelude::*;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const fn span(start_line: usize, end_line: usize) -> SourceSpan {
    SourceSpan {
        start_byte: start_line * 10,
        end_byte: end_line * 10,
        start_line,
        end_line,
        start_column: None,
        end_column: None,
    }
}

fn eg() -> Command {
    Command::cargo_bin("egregore").expect("binary should build")
}

/// Parses one-JSON-object-per-line stdout into values.
fn parse_jsonl(stdout: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("stdout line should be JSON"))
        .collect()
}

/// Parses the first JSON object found on stderr (machine-readable diagnostics).
fn parse_stderr_json(stderr: &[u8]) -> serde_json::Value {
    String::from_utf8_lossy(stderr)
        .lines()
        .find_map(|l| serde_json::from_str(l.trim()).ok())
        .expect("stderr should contain a machine-readable JSON diagnostic")
}

/// Seeds a store by really scanning two local repositories that both contain
/// `src/lib.rs` defining the same-named Rust symbol `widget`, then merging the
/// two scans into one multi-repo store file. No network, no git required:
/// operator overrides force distinct, deterministic repository identities.
///
/// Returns `(tempdir, store_path, repo_a_id, repo_b_id)`.
fn scanned_collision_store() -> (tempfile::TempDir, PathBuf, String, String) {
    let temp = tempfile::tempdir().expect("temp dir");

    for (dir, body) in [
        ("widget-a", "pub fn widget() -> u32 { 1 }\n"),
        ("widget-b", "pub fn widget() -> u32 { 2 }\n"),
    ] {
        let src = temp.path().join(dir).join("src");
        fs::create_dir_all(&src).expect("create src dir");
        fs::write(src.join("lib.rs"), body).expect("write lib.rs");
    }

    let out_a = temp.path().join("a.jsonl");
    let out_b = temp.path().join("b.jsonl");
    for (dir, out, override_id) in [
        ("widget-a", &out_a, "widget-a"),
        ("widget-b", &out_b, "widget-b"),
    ] {
        eg().arg("scan")
            .arg(temp.path().join(dir))
            .arg("--out")
            .arg(out)
            .args(["--repo-id-override", override_id])
            .assert()
            .success();
    }

    let merged = format!(
        "{}{}",
        fs::read_to_string(&out_a).expect("read scan a"),
        fs::read_to_string(&out_b).expect("read scan b"),
    );
    let store = temp.path().join("store.jsonl");
    fs::write(&store, merged).expect("write merged store");

    let repo_id = |jsonl: &str, basename: &str| -> String {
        jsonl
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["kind"] == "Repository" && v["repository_identity"]["basename"] == basename)
            .and_then(|v| v["id"].as_str().map(str::to_owned))
            .expect("scan output should contain the Repository record")
    };
    let store_text = fs::read_to_string(&store).expect("read store");
    let repo_a = repo_id(&store_text, "widget-a");
    let repo_b = repo_id(&store_text, "widget-b");
    assert_ne!(
        repo_a, repo_b,
        "fixture repos must have distinct identities"
    );

    (temp, store, repo_a, repo_b)
}

/// Builds a synthetic two-repository store with remote-derived identities,
/// history-backed colliding symbols, and one semantic drift record per repo.
///
/// Repo `acme/widget-a`: symbol `widget` at commits `aaaa0001…` (valid
/// 2026-01-01) and `aaaa000200000000` (valid 2026-01-03), plus a drift node
/// (score 0.5) targeting the later version.
/// Repo `acme/widget-b`: symbol `widget` at commit `aaaa000299990000` (valid
/// 2026-01-01), plus a drift node (score 0.4). The commit deliberately shares
/// the `aaaa0002` prefix with repo A's second commit so commit-prefix
/// ambiguity across the repository boundary can be exercised.
///
/// Returns `(tempdir, store_path, repo_a_id, repo_b_id)`.
#[allow(clippy::too_many_lines, clippy::type_complexity)]
fn synthetic_collision_store() -> (tempfile::TempDir, PathBuf, String, String) {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("history.jsonl");

    let mut graph = Graph::new();
    let mut repo_ids = Vec::new();

    // Both repositories deliberately share the basename `widget` so the bare
    // basename is an ambiguous human selector while the display names stay
    // unique.
    let repos: [(&str, &str, &str, &[(&str, &str)], f64); 2] = [
        (
            "acme/widget-a",
            "widget",
            "https://example.com/acme/widget-a",
            &[
                ("aaaa000100000000", "2026-01-01T00:00:00Z"),
                ("aaaa000200000000", "2026-01-03T00:00:00Z"),
            ],
            0.5,
        ),
        (
            "acme/widget-b",
            "widget",
            "https://example.com/acme/widget-b",
            &[("aaaa000299990000", "2026-01-01T00:00:00Z")],
            0.4,
        ),
    ];

    for (display, basename, remote, commits, drift_score) in repos {
        let repo_id = stable_id(&["repository", "remote", remote]);
        repo_ids.push(repo_id.clone());
        graph.push(
            GraphRecord::node(
                repo_id.clone(),
                NodeKind::Repository,
                None,
                None,
                Some(display.to_owned()),
                format!("Repository {display}"),
            )
            .with_repository_identity(RepositoryIdentityPayload {
                identity_source: IdentitySource::Remote,
                remote_url: Some(remote.to_owned()),
                root_commit_sha: None,
                canonical_path: None,
                basename: basename.to_owned(),
            }),
        );

        let file_id = stable_id(&["node", "file", &repo_id, "src/lib.rs"]);
        graph.push(GraphRecord::node(
            file_id.clone(),
            NodeKind::File,
            Some("src/lib.rs".to_owned()),
            None,
            Some("src/lib.rs".to_owned()),
            format!("Rust source file src/lib.rs in {display}"),
        ));
        graph.push(GraphRecord::edge(
            EdgeLabel::Contains,
            repo_id.clone(),
            file_id.clone(),
            Some("1.0".to_owned()),
            "Repository contains source file".to_owned(),
        ));

        let mut last_symbol_id = String::new();
        for (commit, valid_time) in commits {
            let symbol_id = stable_id(&[
                "node",
                "symbol",
                "function",
                &repo_id,
                "src/lib.rs",
                "widget",
                commit,
            ]);
            graph.push(
                GraphRecord::symbol(
                    symbol_id.clone(),
                    "function",
                    "src/lib.rs".to_owned(),
                    span(10, 20),
                    "widget".to_owned(),
                    format!("Rust function widget in {display} at {commit}"),
                )
                .with_temporal(TemporalMetadata {
                    git_commit: (*commit).to_owned(),
                    git_parent_commits: vec![],
                    valid_time: (*valid_time).to_owned(),
                    author_time: None,
                    observed_at: (*valid_time).to_owned(),
                    valid_time_source: None,
                }),
            );
            graph.push(GraphRecord::edge(
                EdgeLabel::Defines,
                file_id.clone(),
                symbol_id.clone(),
                Some("1.0".to_owned()),
                "file defines symbol".to_owned(),
            ));
            last_symbol_id = symbol_id;
        }

        let drift_id = stable_id(&["node", "semantic-drift", &repo_id, "widget"]);
        graph.push(
            GraphRecord::node(
                drift_id.clone(),
                NodeKind::SemanticDrift,
                Some("src/lib.rs".to_owned()),
                None,
                Some("widget".to_owned()),
                format!("semantic drift for widget in {display}"),
            )
            .with_semantic_drift(SemanticDriftMetadata {
                embedding_model: EmbeddingModel {
                    provider: "test".to_owned(),
                    name: "test-model-v1".to_owned(),
                    version: "v1".to_owned(),
                    dim: 384,
                    content_hash: "fixture".to_owned(),
                },
                target_record_id: last_symbol_id.clone(),
                prior_record_id: last_symbol_id.clone(),
                before_git_commit: "aaaaaaaa".to_owned(),
                after_git_commit: "bbbbbbbb".to_owned(),
                before_valid_time: "2026-01-01T00:00:00Z".to_owned(),
                after_valid_time: "2026-01-03T00:00:00Z".to_owned(),
                metric_kind: MetricKind::CosineDistance,
                score: drift_score,
                selection_threshold: 0.2,
                selection_basis: SelectionBasis::ThresholdOnly,
            }),
        );
        graph.push(GraphRecord::edge(
            EdgeLabel::DriftsFrom,
            drift_id,
            last_symbol_id,
            Some("1.0".to_owned()),
            "drift targets symbol".to_owned(),
        ));
    }

    let jsonl = graph.to_jsonl().expect("serialize graph");
    fs::write(&store, jsonl).expect("write fixture");
    let repo_b = repo_ids.pop().expect("repo b id");
    let repo_a = repo_ids.pop().expect("repo a id");
    (temp, store, repo_a, repo_b)
}

// ---------------------------------------------------------------------------
// AC: scoped symbol lookup returns only the selected repository, with a fully
// citable row shape (record ID, schema version, repository identity handle,
// path, span).
// ---------------------------------------------------------------------------

#[test]
fn scoped_symbol_query_returns_only_selected_repo_rows() {
    let (_temp, store, repo_a, repo_b) = scanned_collision_store();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--repo", "widget-a"])
        .assert()
        .success();

    let rows = parse_jsonl(&assert.get_output().stdout);
    assert!(!rows.is_empty(), "scoped query should match repo A symbol");
    for row in &rows {
        assert_eq!(row["repository_id"].as_str(), Some(repo_a.as_str()));
        assert_eq!(row["repository"].as_str(), Some("widget-a"));
        assert!(row["record_id"].is_string(), "row must carry record_id");
        assert!(
            row["schema_version"].is_number(),
            "row must carry schema_version"
        );
        assert_eq!(row["repo_relative_path"].as_str(), Some("src/lib.rs"));
        assert!(
            row["span"].is_object(),
            "row must carry span when available"
        );
        assert_ne!(
            row["repository_id"].as_str(),
            Some(repo_b.as_str()),
            "no repo B rows may leak into a repo A scoped result"
        );
    }
}

#[test]
fn scoped_symbol_query_accepts_stable_repository_record_id() {
    let (_temp, store, repo_a, _repo_b) = scanned_collision_store();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--repo", &repo_a])
        .assert()
        .success();

    let rows = parse_jsonl(&assert.get_output().stdout);
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row["repository_id"].as_str(), Some(repo_a.as_str()));
    }
}

// ---------------------------------------------------------------------------
// AC: unscoped collision queries return every matching repository with
// repository identity on every row — never an implicit single-repo pick.
// ---------------------------------------------------------------------------

#[test]
fn unscoped_symbol_collision_returns_all_repos_with_identity_on_every_row() {
    let (_temp, store, repo_a, repo_b) = scanned_collision_store();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .assert()
        .success();

    let rows = parse_jsonl(&assert.get_output().stdout);
    let repos: std::collections::BTreeSet<&str> = rows
        .iter()
        .map(|r| {
            r["repository_id"]
                .as_str()
                .expect("every row must carry repository_id in a multi-repo store")
        })
        .collect();
    assert!(repos.contains(repo_a.as_str()), "repo A row missing");
    assert!(repos.contains(repo_b.as_str()), "repo B row missing");
    for row in &rows {
        assert!(
            row["repository"].is_string(),
            "every row must carry the human repository handle"
        );
    }
}

// ---------------------------------------------------------------------------
// AC: scoped file lookup excludes the colliding path in the other repository
// and reports it only through diagnostics/counts.
// ---------------------------------------------------------------------------

#[test]
fn scoped_file_query_excludes_other_repo_and_reports_exclusion_diagnostic() {
    let (_temp, store, repo_a, repo_b) = scanned_collision_store();

    let assert = eg()
        .args(["query", "file", "src/lib.rs", "--graph"])
        .arg(&store)
        .args(["--repo", "widget-a"])
        .assert()
        .success();

    let output = assert.get_output();
    let rows = parse_jsonl(&output.stdout);
    assert!(!rows.is_empty(), "repo A defines widget in src/lib.rs");
    for row in &rows {
        assert_eq!(row["repository_id"].as_str(), Some(repo_a.as_str()));
        assert_ne!(row["repository_id"].as_str(), Some(repo_b.as_str()));
    }

    let diag = parse_stderr_json(&output.stderr);
    assert_eq!(
        diag["code"].as_str(),
        Some("excluded_other_repositories"),
        "exclusion must be reported as a stable diagnostic: {diag}"
    );
    assert_eq!(diag["excluded_repository_count"].as_u64(), Some(1));
    assert!(diag["excluded_row_count"].as_u64().unwrap_or(0) >= 1);
}

#[test]
fn unscoped_file_collision_returns_identity_on_every_row() {
    let (_temp, store, repo_a, repo_b) = scanned_collision_store();

    let assert = eg()
        .args(["query", "file", "src/lib.rs", "--graph"])
        .arg(&store)
        .assert()
        .success();

    let rows = parse_jsonl(&assert.get_output().stdout);
    let repos: std::collections::BTreeSet<&str> = rows
        .iter()
        .map(|r| {
            r["repository_id"]
                .as_str()
                .expect("every row must carry repository_id in a multi-repo store")
        })
        .collect();
    assert!(repos.contains(repo_a.as_str()));
    assert!(repos.contains(repo_b.as_str()));
}

// ---------------------------------------------------------------------------
// AC: repository selection supports the stable record ID plus a human-usable
// selector; unknown/ambiguous selectors fail with stable machine-readable
// diagnostics.
// ---------------------------------------------------------------------------

#[test]
fn unknown_repo_selector_fails_with_stable_diagnostic() {
    let (_temp, store, _repo_a, _repo_b) = scanned_collision_store();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--repo", "no-such-repo"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty());

    let diag = parse_stderr_json(&assert.get_output().stderr);
    assert_eq!(diag["code"].as_str(), Some("unknown_repository_selector"));
    assert_eq!(diag["selector"].as_str(), Some("no-such-repo"));
}

#[test]
fn ambiguous_repo_selector_fails_with_stable_diagnostic_listing_candidates() {
    // Two distinct repositories whose identity payloads share the basename
    // `widget`: the bare basename selector cannot pick one.
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("ambiguous.jsonl");

    let mut graph = Graph::new();
    let mut ids = Vec::new();
    for owner in ["acme", "globex"] {
        let remote = format!("https://example.com/{owner}/widget");
        let repo_id = stable_id(&["repository", "remote", &remote]);
        ids.push(repo_id.clone());
        graph.push(
            GraphRecord::node(
                repo_id,
                NodeKind::Repository,
                None,
                None,
                Some(format!("{owner}/widget")),
                format!("Repository {owner}/widget"),
            )
            .with_repository_identity(RepositoryIdentityPayload {
                identity_source: IdentitySource::Remote,
                remote_url: Some(remote),
                root_commit_sha: None,
                canonical_path: None,
                basename: "widget".to_owned(),
            }),
        );
    }
    fs::write(&store, graph.to_jsonl().expect("serialize")).expect("write fixture");
    ids.sort();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--repo", "widget"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty());

    let diag = parse_stderr_json(&assert.get_output().stderr);
    assert_eq!(diag["code"].as_str(), Some("ambiguous_repository_selector"));
    assert_eq!(diag["selector"].as_str(), Some("widget"));
    let candidates: Vec<&str> = diag["candidates"]
        .as_array()
        .expect("candidates listed")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        candidates,
        ids.iter().map(String::as_str).collect::<Vec<_>>()
    );
}

/// Builds a one-repository store shaped like a real remote-backed scan: the
/// identity payload's `basename` is the remote path (`acme/widget`), not the
/// final path segment. Returns `(tempdir, store_path, repo_id)`.
fn remote_basename_store() -> (tempfile::TempDir, PathBuf, String) {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("remote.jsonl");

    let mut graph = Graph::new();
    let repo_id = stable_id(&["repository", "remote", "https://example.com/acme/widget"]);
    graph.push(
        GraphRecord::node(
            repo_id.clone(),
            NodeKind::Repository,
            None,
            None,
            Some("acme/widget".to_owned()),
            "Repository acme/widget".to_owned(),
        )
        .with_repository_identity(RepositoryIdentityPayload {
            identity_source: IdentitySource::Remote,
            remote_url: Some("https://example.com/acme/widget".to_owned()),
            root_commit_sha: None,
            canonical_path: None,
            // Real remote scans store the remote path here, not `widget`.
            basename: "acme/widget".to_owned(),
        }),
    );
    let file_id = stable_id(&["node", "file", &repo_id, "src/lib.rs"]);
    graph.push(GraphRecord::node(
        file_id.clone(),
        NodeKind::File,
        Some("src/lib.rs".to_owned()),
        None,
        Some("src/lib.rs".to_owned()),
        "Rust source file src/lib.rs".to_owned(),
    ));
    graph.push(GraphRecord::edge(
        EdgeLabel::Contains,
        repo_id.clone(),
        file_id.clone(),
        Some("1.0".to_owned()),
        "Repository contains source file".to_owned(),
    ));
    let symbol_id = stable_id(&["node", "symbol", "function", &repo_id, "widget"]);
    graph.push(GraphRecord::symbol(
        symbol_id.clone(),
        "function",
        "src/lib.rs".to_owned(),
        span(10, 20),
        "widget".to_owned(),
        "Rust function widget".to_owned(),
    ));
    graph.push(GraphRecord::edge(
        EdgeLabel::Defines,
        file_id,
        symbol_id,
        Some("1.0".to_owned()),
        "file defines symbol".to_owned(),
    ));
    fs::write(&store, graph.to_jsonl().expect("serialize")).expect("write fixture");
    (temp, store, repo_id)
}

#[test]
fn remote_repo_resolves_short_basename_selector() {
    // A normal GitHub-style remote identity stores `acme/widget` as both the
    // display name and the payload basename; the human-usable short name
    // `widget` must still resolve.
    let (_temp, store, repo_id) = remote_basename_store();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--repo", "widget"])
        .assert()
        .success();
    let rows = parse_jsonl(&assert.get_output().stdout);
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row["repository_id"].as_str(), Some(repo_id.as_str()));
    }
}

#[test]
fn tombstoned_repository_is_not_selectable_and_does_not_create_ambiguity() {
    // An incremental scan that re-identifies a repository tombstones the old
    // `Repository` record. The stale identity must neither resolve as a
    // selector nor make a live repository's selector ambiguous.
    let (_temp, store, repo_id) = remote_basename_store();

    // Append a tombstoned old repository that shares the `widget` short name.
    let mut graph = Graph::new();
    let stale_repo_id = stable_id(&["repository", "remote", "https://example.com/old/widget"]);
    graph.push(
        GraphRecord::node(
            stale_repo_id.clone(),
            NodeKind::Repository,
            None,
            None,
            Some("old/widget".to_owned()),
            "Repository old/widget".to_owned(),
        )
        .with_repository_identity(RepositoryIdentityPayload {
            identity_source: IdentitySource::Remote,
            remote_url: Some("https://example.com/old/widget".to_owned()),
            root_commit_sha: None,
            canonical_path: None,
            basename: "old/widget".to_owned(),
        }),
    );
    graph.push(GraphRecord::Tombstone {
        id: stable_id(&["tombstone", &stale_repo_id]),
        schema_version: aletheia_egregore::SCHEMA_VERSION,
        deleted_id: stale_repo_id.clone(),
        summary: "repository identity changed".to_owned(),
        producer: None,
    });
    let mut store_text = fs::read_to_string(&store).expect("read store");
    store_text.push_str(&graph.to_jsonl().expect("serialize"));
    fs::write(&store, store_text).expect("append stale repo");

    // The stale handle must not resolve.
    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--repo", "old/widget"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty());
    let diag = parse_stderr_json(&assert.get_output().stderr);
    assert_eq!(diag["code"].as_str(), Some("unknown_repository_selector"));

    // The shared short name must resolve to the live repository, not turn
    // ambiguous because of the tombstoned one.
    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--repo", "widget"])
        .assert()
        .success();
    let rows = parse_jsonl(&assert.get_output().stdout);
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row["repository_id"].as_str(), Some(repo_id.as_str()));
    }
}

// ---------------------------------------------------------------------------
// AC: temporal selectors compose with repository scope; single-result temporal
// paths never pick a repository implicitly on a collision.
// ---------------------------------------------------------------------------

#[test]
fn as_of_composes_with_repo_scope() {
    let (_temp, store, repo_a, _repo_b) = synthetic_collision_store();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--as-of", "2026-01-02T00:00:00Z"])
        .args(["--repo", "acme/widget-a"])
        .assert()
        .success();

    let rows = parse_jsonl(&assert.get_output().stdout);
    assert_eq!(rows.len(), 1, "one repo, one time view, one row");
    assert_eq!(rows[0]["repository_id"].as_str(), Some(repo_a.as_str()));
    assert_eq!(rows[0]["repository"].as_str(), Some("acme/widget-a"));
    assert_eq!(
        rows[0]["git_commit"].as_str(),
        Some("aaaa000100000000"),
        "the 2026-01-01 version is the one valid at the requested instant"
    );
}

#[test]
fn mixed_attributed_and_legacy_as_of_collision_is_ambiguous() {
    // One repository-attributed `widget` plus one legacy `widget` with no
    // repository topology: an unscoped single-answer time view cannot tell
    // which one the caller means, so it must fail closed instead of printing
    // both rows.
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("mixed.jsonl");

    let mut graph = Graph::new();
    let repo_id = stable_id(&["repository", "remote", "https://example.com/acme/widget"]);
    graph.push(
        GraphRecord::node(
            repo_id.clone(),
            NodeKind::Repository,
            None,
            None,
            Some("acme/widget".to_owned()),
            "Repository acme/widget".to_owned(),
        )
        .with_repository_identity(RepositoryIdentityPayload {
            identity_source: IdentitySource::Remote,
            remote_url: Some("https://example.com/acme/widget".to_owned()),
            root_commit_sha: None,
            canonical_path: None,
            basename: "widget".to_owned(),
        }),
    );
    let file_id = stable_id(&["node", "file", &repo_id, "src/lib.rs"]);
    graph.push(GraphRecord::node(
        file_id.clone(),
        NodeKind::File,
        Some("src/lib.rs".to_owned()),
        None,
        Some("src/lib.rs".to_owned()),
        "Rust source file src/lib.rs".to_owned(),
    ));
    graph.push(GraphRecord::edge(
        EdgeLabel::Contains,
        repo_id.clone(),
        file_id.clone(),
        Some("1.0".to_owned()),
        "Repository contains source file".to_owned(),
    ));
    let attributed_id = stable_id(&["node", "symbol", "function", &repo_id, "widget"]);
    graph.push(
        GraphRecord::symbol(
            attributed_id.clone(),
            "function",
            "src/lib.rs".to_owned(),
            span(10, 20),
            "widget".to_owned(),
            "attributed widget".to_owned(),
        )
        .with_temporal(TemporalMetadata {
            git_commit: "cccc000100000000".to_owned(),
            git_parent_commits: vec![],
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        }),
    );
    graph.push(GraphRecord::edge(
        EdgeLabel::Defines,
        file_id,
        attributed_id,
        Some("1.0".to_owned()),
        "file defines symbol".to_owned(),
    ));
    // Legacy record: same name, valid_time present, no repository topology.
    graph.push(
        GraphRecord::symbol(
            stable_id(&["node", "symbol", "legacy", "widget"]),
            "function",
            "legacy/lib.rs".to_owned(),
            span(5, 9),
            "widget".to_owned(),
            "legacy widget".to_owned(),
        )
        .with_temporal(TemporalMetadata {
            git_commit: "dddd000100000000".to_owned(),
            git_parent_commits: vec![],
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        }),
    );
    fs::write(&store, graph.to_jsonl().expect("serialize")).expect("write fixture");

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--as-of", "2026-01-02T00:00:00Z"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty());
    let diag = parse_stderr_json(&assert.get_output().stderr);
    assert_eq!(diag["code"].as_str(), Some("ambiguous_repository"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn tx_as_of_scoped_to_fork_parent_repo_is_not_marked_removed() {
    // Fork scenario: repo B continued from repo A's commit, so B's commit is a
    // strict descendant of A's in the shared commit DAG. A's symbol has no
    // snapshot at B's commit (different repository, different stable ID), but
    // a query scoped to repo A must not treat B's descendant commit as
    // evidence that A's symbol was removed.
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("fork.jsonl");

    let mut graph = Graph::new();
    let mut repo_ids = Vec::new();
    let forks: [(&str, &str, &str, &[&str], &str); 2] = [
        (
            "acme/fork-a",
            "https://example.com/acme/fork-a",
            "f1f1000100000000",
            &[],
            "2026-01-01T00:00:00Z",
        ),
        (
            "acme/fork-b",
            "https://example.com/acme/fork-b",
            "f2f2000200000000",
            &["f1f1000100000000"],
            "2026-01-02T00:00:00Z",
        ),
    ];
    for (display, remote, commit, parents, valid_time) in forks {
        let repo_id = stable_id(&["repository", "remote", remote]);
        repo_ids.push(repo_id.clone());
        graph.push(
            GraphRecord::node(
                repo_id.clone(),
                NodeKind::Repository,
                None,
                None,
                Some(display.to_owned()),
                format!("Repository {display}"),
            )
            .with_repository_identity(RepositoryIdentityPayload {
                identity_source: IdentitySource::Remote,
                remote_url: Some(remote.to_owned()),
                root_commit_sha: None,
                canonical_path: None,
                basename: display.rsplit('/').next().unwrap_or(display).to_owned(),
            }),
        );
        let file_id = stable_id(&["node", "file", &repo_id, "src/lib.rs"]);
        graph.push(GraphRecord::node(
            file_id.clone(),
            NodeKind::File,
            Some("src/lib.rs".to_owned()),
            None,
            Some("src/lib.rs".to_owned()),
            format!("Rust source file src/lib.rs in {display}"),
        ));
        graph.push(GraphRecord::edge(
            EdgeLabel::Contains,
            repo_id.clone(),
            file_id.clone(),
            Some("1.0".to_owned()),
            "Repository contains source file".to_owned(),
        ));
        let symbol_id = stable_id(&["node", "symbol", "function", &repo_id, "forked"]);
        graph.push(
            GraphRecord::symbol(
                symbol_id.clone(),
                "function",
                "src/lib.rs".to_owned(),
                span(10, 20),
                "forked".to_owned(),
                format!("Rust function forked in {display}"),
            )
            .with_temporal(TemporalMetadata {
                git_commit: commit.to_owned(),
                git_parent_commits: parents.iter().map(|p| (*p).to_owned()).collect(),
                valid_time: valid_time.to_owned(),
                author_time: None,
                observed_at: valid_time.to_owned(),
                valid_time_source: None,
            }),
        );
        graph.push(GraphRecord::edge(
            EdgeLabel::Defines,
            file_id,
            symbol_id,
            Some("1.0".to_owned()),
            "file defines symbol".to_owned(),
        ));
    }
    fs::write(&store, graph.to_jsonl().expect("serialize")).expect("write fixture");
    let repo_a = repo_ids.first().expect("repo a id").clone();

    let assert = eg()
        .args(["query", "symbol", "forked", "--graph"])
        .arg(&store)
        .args(["--tx-as-of", "2026-02-01T00:00:00Z"])
        .args(["--repo", "acme/fork-a"])
        .assert()
        .success();
    let envelope = parse_jsonl(&assert.get_output().stdout)
        .pop()
        .expect("tx envelope");
    let rows = envelope["records"].as_array().expect("records array");
    assert_eq!(
        rows.len(),
        1,
        "repo A's symbol must not be marked removed by repo B's fork commit: {envelope}"
    );
    assert_eq!(rows[0]["repository_id"].as_str(), Some(repo_a.as_str()));
    let diagnostics = envelope["diagnostics"].as_array().expect("diagnostics");
    assert!(
        !diagnostics
            .iter()
            .any(|d| d["code"] == "absent_at_transaction"),
        "scoped view must not carry the cross-repo removal diagnostic: {envelope}"
    );
}

#[test]
fn at_commit_prefix_ambiguity_is_scoped_to_selected_repo() {
    let (_temp, store, repo_a, _repo_b) = synthetic_collision_store();

    // `aaaa0002` matches repo A's `aaaa000200000000` and repo B's
    // `aaaa000299990000`: unscoped, the prefix is genuinely ambiguous.
    eg().args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--at", "aaaa0002"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("ambiguous commit prefix"));

    // Scoped to repo A the prefix matches exactly one commit: the scoped
    // query must succeed instead of failing on the other repository's commit.
    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--at", "aaaa0002"])
        .args(["--repo", "acme/widget-a"])
        .assert()
        .success();
    let rows = parse_jsonl(&assert.get_output().stdout);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["git_commit"].as_str(), Some("aaaa000200000000"));
    assert_eq!(rows[0]["repository_id"].as_str(), Some(repo_a.as_str()));
}

#[test]
fn unscoped_as_of_collision_fails_with_ambiguous_repository_diagnostic() {
    let (_temp, store, repo_a, repo_b) = synthetic_collision_store();

    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--as-of", "2026-01-02T00:00:00Z"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty());

    let diag = parse_stderr_json(&assert.get_output().stderr);
    assert_eq!(diag["code"].as_str(), Some("ambiguous_repository"));
    let mut expected = vec![repo_a.as_str(), repo_b.as_str()];
    expected.sort_unstable();
    let repos: Vec<&str> = diag["repositories"]
        .as_array()
        .expect("repositories listed")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(repos, expected, "ambiguity must list every candidate repo");
}

#[test]
fn tx_as_of_rows_carry_repository_identity_and_compose_with_repo_scope() {
    let (_temp, store, repo_a, repo_b) = synthetic_collision_store();

    // Unscoped: complete repository-disambiguated rows.
    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--tx-as-of", "2026-02-01T00:00:00Z"])
        .assert()
        .success();
    let envelope = parse_jsonl(&assert.get_output().stdout)
        .pop()
        .expect("tx envelope");
    let rows = envelope["records"].as_array().expect("records array");
    let repos: std::collections::BTreeSet<&str> = rows
        .iter()
        .map(|r| {
            r["repository_id"]
                .as_str()
                .expect("every tx row must carry repository_id")
        })
        .collect();
    assert!(repos.contains(repo_a.as_str()));
    assert!(repos.contains(repo_b.as_str()));

    // Scoped: only the selected repository's rows.
    let assert = eg()
        .args(["query", "symbol", "widget", "--graph"])
        .arg(&store)
        .args(["--tx-as-of", "2026-02-01T00:00:00Z"])
        .args(["--repo", "acme/widget-b"])
        .assert()
        .success();
    let envelope = parse_jsonl(&assert.get_output().stdout)
        .pop()
        .expect("tx envelope");
    let rows = envelope["records"].as_array().expect("records array");
    assert!(!rows.is_empty());
    for row in rows {
        assert_eq!(row["repository_id"].as_str(), Some(repo_b.as_str()));
    }
}

// ---------------------------------------------------------------------------
// AC: drift workflows carry repository identity and scope without merging
// records across the repository boundary.
// ---------------------------------------------------------------------------

#[test]
fn drift_rows_carry_repository_identity_and_scope_filters_them() {
    let (_temp, store, repo_a, repo_b) = synthetic_collision_store();

    let assert = eg()
        .args(["query", "drift", "--graph"])
        .arg(&store)
        .assert()
        .success();
    let rows = parse_jsonl(&assert.get_output().stdout);
    assert_eq!(rows.len(), 2, "one drift row per repository");
    let repos: std::collections::BTreeSet<&str> = rows
        .iter()
        .map(|r| {
            r["repository_id"]
                .as_str()
                .expect("every drift row must carry repository_id")
        })
        .collect();
    assert!(repos.contains(repo_a.as_str()));
    assert!(repos.contains(repo_b.as_str()));

    let assert = eg()
        .args(["query", "drift", "--graph"])
        .arg(&store)
        .args(["--repo", "acme/widget-b"])
        .assert()
        .success();
    let rows = parse_jsonl(&assert.get_output().stdout);
    assert_eq!(rows.len(), 1, "scoped drift returns only repo B's record");
    assert_eq!(rows[0]["repository_id"].as_str(), Some(repo_b.as_str()));
}

// ---------------------------------------------------------------------------
// AC: deterministic ordering, diagnostics, and pass/fail behavior across 5
// repeated runs of the same scoped and unscoped collision queries.
// ---------------------------------------------------------------------------

#[test]
fn repeated_collision_queries_are_deterministic_across_5_runs() {
    let (_temp, store, _repo_a, _repo_b) = scanned_collision_store();

    let run = |args: &[&str]| -> (Vec<u8>, Vec<u8>) {
        let assert = eg()
            .args(["query"])
            .args(args)
            .arg("--graph")
            .arg(&store)
            .assert()
            .success();
        let out = assert.get_output();
        (out.stdout.clone(), out.stderr.clone())
    };

    let scoped_first = run(&["symbol", "widget", "--repo", "widget-a"]);
    let unscoped_first = run(&["symbol", "widget"]);
    let file_first = run(&["file", "src/lib.rs", "--repo", "widget-a"]);
    for _ in 0..4 {
        assert_eq!(
            run(&["symbol", "widget", "--repo", "widget-a"]),
            scoped_first,
            "scoped symbol output must be byte-identical across runs"
        );
        assert_eq!(
            run(&["symbol", "widget"]),
            unscoped_first,
            "unscoped symbol output must be byte-identical across runs"
        );
        assert_eq!(
            run(&["file", "src/lib.rs", "--repo", "widget-a"]),
            file_first,
            "scoped file output (rows and diagnostics) must be byte-identical"
        );
    }
}

// ---------------------------------------------------------------------------
// AC: output carries only bounded handles — never raw record bodies, source
// text payloads, or summaries.
// ---------------------------------------------------------------------------

#[test]
fn scoped_query_output_never_includes_raw_payloads() {
    let (_temp, store, _repo_a, _repo_b) = scanned_collision_store();

    for args in [
        vec!["symbol", "widget", "--repo", "widget-a"],
        vec!["file", "src/lib.rs", "--repo", "widget-a"],
        vec!["symbol", "widget"],
    ] {
        let assert = eg()
            .args(["query"])
            .args(&args)
            .arg("--graph")
            .arg(&store)
            .assert()
            .success();
        let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
        assert!(
            !stdout.contains("Source:"),
            "raw source payload leaked into query output for {args:?}"
        );
        assert!(
            !stdout.contains("\"summary\""),
            "record summary leaked into query output for {args:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// AC: the daemon query verbs honor the same repository scope contract:
// `params.repo` filters rows, every row carries repository identity, and
// selector failures map to the stable error codes.
// ---------------------------------------------------------------------------

/// Ingests a graph JSONL into an embedded store and spawns a daemon for it,
/// waiting until the runtime metadata reports a running daemon.
#[cfg(feature = "embedded-aletheiadb")]
fn ingest_and_start_daemon(
    store: &std::path::Path,
    data_dir: &std::path::Path,
) -> std::process::Child {
    use std::process::{Command as ProcessCommand, Stdio};

    eg().arg("ingest")
        .arg(store)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(data_dir)
        .assert()
        .success();

    let daemon = ProcessCommand::new(assert_cmd::cargo::cargo_bin("egregore"))
        .arg("daemon")
        .arg("run")
        .arg("--data-dir")
        .arg(data_dir)
        .args(["--port", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("daemon should spawn");

    let mut runtime_name = data_dir
        .file_name()
        .expect("data dir has a name")
        .to_os_string();
    runtime_name.push(".egregore-runtime");
    let runtime_metadata = data_dir.with_file_name(runtime_name).join("egregored.json");
    let started = std::time::Instant::now();
    loop {
        if let Ok(contents) = fs::read_to_string(&runtime_metadata)
            && contents.contains("\"running\"")
        {
            break;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "daemon should start and write running metadata"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    daemon
}

#[cfg(feature = "embedded-aletheiadb")]
fn stop_daemon(data_dir: &std::path::Path, daemon: &mut std::process::Child) {
    eg().args(["daemon", "stop", "--data-dir"])
        .arg(data_dir)
        .assert()
        .success();
    let _ = daemon.wait();
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn daemon_query_verbs_scope_by_repository_and_reject_unknown_selectors() {
    let (temp, store, repo_a, repo_b) = scanned_collision_store();
    let data_dir = temp.path().join("egregore-store");
    let mut daemon = ingest_and_start_daemon(&store, &data_dir);

    let result = std::panic::catch_unwind(|| {
        // Scoped daemon symbol query: only repo A rows, each with identity.
        let assert = eg()
            .args(["query", "symbol", "widget", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .args(["--repo", "widget-a"])
            .assert()
            .success();
        let rows = parse_jsonl(&assert.get_output().stdout);
        assert!(!rows.is_empty(), "daemon scoped query should match repo A");
        for row in &rows {
            assert_eq!(row["repository_id"].as_str(), Some(repo_a.as_str()));
            assert_eq!(row["repository"].as_str(), Some("widget-a"));
        }

        // Unscoped daemon collision query: rows from both repos, identity on every row.
        let assert = eg()
            .args(["query", "symbol", "widget", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .assert()
            .success();
        let rows = parse_jsonl(&assert.get_output().stdout);
        let repos: std::collections::BTreeSet<&str> = rows
            .iter()
            .map(|r| {
                r["repository_id"]
                    .as_str()
                    .expect("every daemon row must carry repository_id")
            })
            .collect();
        assert!(repos.contains(repo_a.as_str()));
        assert!(repos.contains(repo_b.as_str()));

        // Scoped daemon file query: rows restricted to the selected repository,
        // with the same-path collision in the other repository reported through
        // the documented exclusion diagnostic — never silently dropped.
        let assert = eg()
            .args(["query", "file", "src/lib.rs", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .args(["--repo", &repo_b])
            .assert()
            .success();
        let output = assert.get_output();
        let rows = parse_jsonl(&output.stdout);
        assert!(!rows.is_empty());
        for row in &rows {
            assert_eq!(row["repository_id"].as_str(), Some(repo_b.as_str()));
        }
        let diag = parse_stderr_json(&output.stderr);
        assert_eq!(
            diag["code"].as_str(),
            Some("excluded_other_repositories"),
            "daemon scoped file query must report the excluded collision: {diag}"
        );
        assert_eq!(diag["excluded_repository_count"].as_u64(), Some(1));

        // Unknown selector: the daemon-routed CLI must keep the same
        // machine-readable stderr contract as the local paths.
        let assert = eg()
            .args(["query", "symbol", "widget", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .args(["--repo", "no-such-repo"])
            .assert()
            .failure()
            .stdout(predicate::str::is_empty());
        let diag = parse_stderr_json(&assert.get_output().stderr);
        assert_eq!(diag["code"].as_str(), Some("unknown_repository_selector"));
        assert_eq!(diag["selector"].as_str(), Some("no-such-repo"));
    });

    stop_daemon(&data_dir, &mut daemon);

    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn daemon_temporal_queries_compose_with_repo_scope_and_fail_closed_on_collisions() {
    let (temp, store, repo_a, repo_b) = synthetic_collision_store();
    let data_dir = temp.path().join("egregore-history-store");
    let mut daemon = ingest_and_start_daemon(&store, &data_dir);

    let result = std::panic::catch_unwind(|| {
        // Commit-prefix ambiguity is scoped to the selected repository: the
        // `aaaa0002` prefix collides across repos, but repo A has exactly one
        // matching commit, so the scoped daemon query must succeed.
        let assert = eg()
            .args(["query", "symbol", "widget", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .args(["--at", "aaaa0002"])
            .args(["--repo", "acme/widget-a"])
            .assert()
            .success();
        let rows = parse_jsonl(&assert.get_output().stdout);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["git_commit"].as_str(), Some("aaaa000200000000"));
        assert_eq!(rows[0]["repository_id"].as_str(), Some(repo_a.as_str()));

        // Unscoped single-answer time view on a collision fails closed with
        // the same ambiguous_repository diagnostic as the non-daemon CLI.
        let assert = eg()
            .args(["query", "symbol", "widget", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .args(["--as-of", "2026-01-02T00:00:00Z"])
            .assert()
            .code(1)
            .stdout(predicate::str::is_empty());
        let diag = parse_stderr_json(&assert.get_output().stderr);
        assert_eq!(diag["code"].as_str(), Some("ambiguous_repository"));

        // Scoped, the same time view returns exactly the selected repo's row.
        let assert = eg()
            .args(["query", "symbol", "widget", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .args(["--as-of", "2026-01-02T00:00:00Z"])
            .args(["--repo", "acme/widget-b"])
            .assert()
            .success();
        let rows = parse_jsonl(&assert.get_output().stdout);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["repository_id"].as_str(), Some(repo_b.as_str()));

        // Both fixture repositories share the basename `widget`: the daemon
        // rejection must carry the candidate repository IDs so scripts can
        // retry with an exact selector, matching the local-path contract.
        let assert = eg()
            .args(["query", "symbol", "widget", "--daemon", "--data-dir"])
            .arg(&data_dir)
            .args(["--repo", "widget"])
            .assert()
            .code(1)
            .stdout(predicate::str::is_empty());
        let diag = parse_stderr_json(&assert.get_output().stderr);
        assert_eq!(diag["code"].as_str(), Some("ambiguous_repository_selector"));
        assert_eq!(diag["selector"].as_str(), Some("widget"));
        let mut expected = vec![repo_a.as_str(), repo_b.as_str()];
        expected.sort_unstable();
        let candidates: Vec<&str> = diag["candidates"]
            .as_array()
            .expect("daemon rejection must list candidate repository IDs")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(candidates, expected);
    });

    stop_daemon(&data_dir, &mut daemon);

    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

// ---------------------------------------------------------------------------
// AC: scoped lookup that matches nothing in the selected repository is a
// clean no-match, not a silent fallback to another repository.
// ---------------------------------------------------------------------------

#[test]
fn scoped_file_query_with_no_match_in_selected_repo_exits_no_match() {
    let temp = tempfile::tempdir().expect("temp dir");

    // repo A has src/lib.rs; repo B has src/other.rs only.
    let src_a = temp.path().join("widget-a").join("src");
    fs::create_dir_all(&src_a).expect("create src");
    fs::write(src_a.join("lib.rs"), "pub fn widget() -> u32 { 1 }\n").expect("write");
    let src_b = temp.path().join("widget-b").join("src");
    fs::create_dir_all(&src_b).expect("create src");
    fs::write(src_b.join("other.rs"), "pub fn widget() -> u32 { 2 }\n").expect("write");

    let out_a = temp.path().join("a.jsonl");
    let out_b = temp.path().join("b.jsonl");
    for (dir, out, override_id) in [
        ("widget-a", &out_a, "widget-a"),
        ("widget-b", &out_b, "widget-b"),
    ] {
        eg().arg("scan")
            .arg(temp.path().join(dir))
            .arg("--out")
            .arg(out)
            .args(["--repo-id-override", override_id])
            .assert()
            .success();
    }
    let store = temp.path().join("store.jsonl");
    fs::write(
        &store,
        format!(
            "{}{}",
            fs::read_to_string(&out_a).expect("read a"),
            fs::read_to_string(&out_b).expect("read b")
        ),
    )
    .expect("write store");

    // src/other.rs exists only in repo B; scoping to repo A must be a no-match
    // (exit 2), never a silent answer from repo B.
    eg().args(["query", "file", "src/other.rs", "--graph"])
        .arg(&store)
        .args(["--repo", "widget-a"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty());
}

// ---------------------------------------------------------------------------
// Issue #783: extraction markers of a colliding path stay in the repository
// that produced them, in either store order.
// ---------------------------------------------------------------------------

/// Two repositories with `src/lib.rs` and a shared symbol, one store file per
/// merge order. Only `widget-b` has markers in it: an unresolved call, a macro
/// and an unresolved trait dispatch.
///
/// Returns `(tempdir, [a then b, b then a], marker_ids_of_b)`.
fn scanned_marker_collision() -> (tempfile::TempDir, [PathBuf; 2], Vec<String>) {
    let temp = tempfile::tempdir().expect("temp dir");
    let mut scans = Vec::new();
    for (dir, body) in [
        ("widget-a", "pub fn clean() {}\npub fn shared() {}\n"),
        (
            "widget-b",
            "pub trait Remote {\n    fn go(&self);\n}\npub fn gap(far: &dyn Remote) {\n    \
             other::missing();\n    todo!();\n    far.go();\n}\npub fn shared() {}\n",
        ),
    ] {
        let src = temp.path().join(dir).join("src");
        fs::create_dir_all(&src).expect("create src dir");
        fs::write(src.join("lib.rs"), body).expect("write lib.rs");
        let out = temp.path().join(format!("{dir}.jsonl"));
        eg().arg("scan")
            .arg(temp.path().join(dir))
            .arg("--out")
            .arg(&out)
            .args(["--repo-id-override", dir])
            .assert()
            .success();
        scans.push(fs::read_to_string(&out).expect("read scan"));
    }
    let markers = |jsonl: &str| -> Vec<serde_json::Value> {
        parse_jsonl(jsonl.as_bytes())
            .into_iter()
            .filter(|record| record["kind"] == "Diagnostic")
            .collect()
    };
    assert!(markers(&scans[0]).is_empty(), "widget-a must scan clean");
    let of_b = markers(&scans[1]);
    for prefix in ["other::missing", "todo!", "unresolved_dispatch: "] {
        assert!(
            of_b.iter()
                .any(|m| m["name"].as_str().is_some_and(|n| n.starts_with(prefix))),
            "widget-b needs a `{prefix}` marker: {of_b:?}"
        );
    }
    let mut ids: Vec<String> = of_b
        .iter()
        .map(|m| m["id"].as_str().expect("marker id").to_owned())
        .collect();
    ids.sort();

    let stores = [("ab.jsonl", 0, 1), ("ba.jsonl", 1, 0)].map(|(name, first, second)| {
        let store = temp.path().join(name);
        fs::write(&store, format!("{}{}", scans[first], scans[second])).expect("write store");
        store
    });
    (temp, stores, ids)
}

/// The sorted record IDs of the markers that `rows` list.
fn listed_markers<'r>(rows: impl IntoIterator<Item = &'r serde_json::Value>) -> Vec<String> {
    let mut ids: Vec<String> = rows
        .into_iter()
        .filter_map(|row| row["diagnostics"].as_array())
        .flatten()
        .map(|marker| marker["record_id"].as_str().expect("record_id").to_owned())
        .collect();
    ids.sort();
    ids
}

fn query_rows(store: &PathBuf, args: &[&str]) -> Vec<serde_json::Value> {
    let assert = eg()
        .arg("query")
        .args(args)
        .arg("--graph")
        .arg(store)
        .assert()
        .success();
    parse_jsonl(&assert.get_output().stdout)
}

#[test]
fn scoped_file_query_lists_only_its_own_repositorys_markers() {
    let (_temp, stores, markers) = scanned_marker_collision();
    for store in &stores {
        let clean = query_rows(store, &["file", "src/lib.rs", "--repo", "widget-a"]);
        assert_eq!(clean.len(), 2);
        assert_eq!(listed_markers(&clean), Vec::<String>::new());
        for row in &clean {
            assert_eq!(row["extraction_completeness"], "complete", "{row}");
        }

        let partial = query_rows(store, &["file", "src/lib.rs", "--repo", "widget-b"]);
        assert_eq!(listed_markers(&partial), markers);
        for row in &partial {
            assert_eq!(row["extraction_completeness"], "partial", "{row}");
        }
    }
}

#[test]
fn unscoped_file_query_keeps_markers_on_their_own_repositorys_rows() {
    let (_temp, stores, markers) = scanned_marker_collision();
    let answers = stores.each_ref().map(|store| {
        let rows = query_rows(store, &["file", "src/lib.rs"]);
        for row in &rows {
            let expected = if row["repository"] == "widget-b" {
                "partial"
            } else {
                "complete"
            };
            assert_eq!(row["extraction_completeness"], expected, "{row}");
        }
        let first_of_b = rows
            .iter()
            .find(|row| row["repository"] == "widget-b")
            .expect("a widget-b row");
        assert_eq!(listed_markers([first_of_b]), markers);
        assert_eq!(listed_markers(&rows), markers, "listed once");
        rows
    });
    assert_eq!(answers[0], answers[1], "store order must not matter");
}

#[test]
fn role_scope_keeps_the_markers_of_a_partial_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let src = temp.path().join("repo/src");
    fs::create_dir_all(&src).expect("create src dir");
    fs::write(
        src.join("lib.rs"),
        "pub fn gap() {\n    other::missing();\n}\n#[test]\nfn checks() {}\n",
    )
    .expect("write lib.rs");
    let store = temp.path().join("g.jsonl");
    eg().arg("scan")
        .arg(temp.path().join("repo"))
        .arg("--out")
        .arg(&store)
        .assert()
        .success();
    for role in ["all", "production", "test"] {
        let rows = query_rows(&store, &["file", "src/lib.rs", "--role", role]);
        assert_eq!(rows[0]["extraction_completeness"], "partial");
        assert_eq!(listed_markers([&rows[0]]).len(), 1, "--role {role}");
    }
}

#[test]
fn symbol_lanes_read_completeness_from_their_own_repository() {
    let (_temp, stores, _) = scanned_marker_collision();
    for store in &stores {
        for lane in [["symbol", "shared"], ["symbols", "share*"]] {
            let rows = query_rows(store, &lane);
            assert_eq!(rows.len(), 2);
            for row in rows {
                let expected = if row["repository"] == "widget-b" {
                    "partial"
                } else {
                    "complete"
                };
                assert_eq!(row["extraction_completeness"], expected, "{row}");
            }
        }
    }
}

#[test]
fn diagnostics_lane_scopes_markers_of_a_colliding_path() {
    let (_temp, stores, markers) = scanned_marker_collision();
    for store in &stores {
        let clean = query_rows(store, &["diagnostics", "--repo", "widget-a"]);
        assert_eq!(clean[0]["empty_reason"], "no_gaps_in_scope");

        for args in [&["diagnostics", "--repo", "widget-b"][..], &["diagnostics"]] {
            let rows = query_rows(store, args);
            let mut ids: Vec<&str> = rows
                .iter()
                .map(|row| row["record_id"].as_str().expect("record_id"))
                .collect();
            ids.sort_unstable();
            assert_eq!(ids, markers);
            for row in &rows {
                assert_eq!(row["repository"], "widget-b", "{row}");
            }
        }
    }
}

#[test]
fn risk_markers_lane_scopes_markers_of_a_colliding_path() {
    let (_temp, stores, _) = scanned_marker_collision();
    for store in &stores {
        let markers = |args: &[&str]| -> Vec<serde_json::Value> {
            let assert = eg()
                .args(["query", "risk-markers", "--graph"])
                .arg(store)
                .args(args)
                .assert()
                .success();
            let answer: serde_json::Value =
                serde_json::from_slice(&assert.get_output().stdout).expect("JSON envelope");
            answer["markers"].as_array().expect("markers").clone()
        };
        assert!(markers(&["--repo", "widget-a"]).is_empty());
        for args in [&["--repo", "widget-b"][..], &[]] {
            let rows = markers(args);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["macro_name"], "todo!");
            assert_eq!(rows[0]["repository"], "widget-b");
        }
    }
}

/// Scans repositories `one` (2 functions) and `two` (3), both with a
/// `src/lib.rs`, into one graph file each.
fn scan_one_and_two(root: &std::path::Path) -> Vec<PathBuf> {
    let mut scans = Vec::new();
    for (dir, body) in [
        ("one", "pub fn a() {}\npub fn b() { a(); }\n"),
        (
            "two",
            "pub fn x() {}\npub fn y() { x(); }\npub fn z() { x(); }\n",
        ),
    ] {
        let src = root.join(dir).join("src");
        fs::create_dir_all(&src).expect("create src dir");
        fs::write(src.join("lib.rs"), body).expect("write lib.rs");
        let out = root.join(format!("{dir}.jsonl"));
        eg().arg("scan")
            .arg(root.join(dir))
            .arg("--out")
            .arg(&out)
            .args(["--repo-id-override", dir])
            .assert()
            .success();
        scans.push(out);
    }
    scans
}

/// `query orient` over two repositories with `src/lib.rs`, in both record
/// orders and through both transports (issue #778).
#[test]
fn unscoped_orient_keeps_each_repository_its_own_tree_in_any_order() {
    let temp = tempfile::tempdir().expect("temp dir");
    let scans = scan_one_and_two(temp.path());
    let file_id = |scan: &PathBuf| {
        parse_jsonl(&fs::read(scan).expect("read scan"))
            .into_iter()
            .find(|record| record["kind"] == "File")
            .and_then(|record| record["id"].as_str().map(str::to_owned))
            .expect("scan has a File record")
    };
    let expected_files = [file_id(&scans[0]), file_id(&scans[1])];
    let orient = |source: &[&std::ffi::OsStr], extra: &[&str]| {
        let assert = eg()
            .args(["query", "orient"])
            .args(source)
            .args(extra)
            .assert()
            .success();
        String::from_utf8(assert.get_output().stdout.clone()).expect("utf8")
    };

    let mut answers = Vec::new();
    for (name, order) in [("one-two", [0, 1]), ("two-one", [1, 0])] {
        let graph = temp.path().join(format!("{name}.jsonl"));
        let store = temp.path().join(name);
        let mut merged = String::new();
        for scan in order.map(|i| &scans[i]) {
            merged.push_str(&fs::read_to_string(scan).expect("read scan"));
            if cfg!(feature = "embedded-aletheiadb") {
                eg().arg("ingest")
                    .arg(scan)
                    .args(["--adapter", "embedded", "--no-index", "--data-dir"])
                    .arg(&store)
                    .assert()
                    .success();
            }
        }
        fs::write(&graph, merged).expect("write merged graph");
        let mut sources = vec![["--graph".as_ref(), graph.as_os_str()]];
        if cfg!(feature = "embedded-aletheiadb") {
            sources.push(["--data-dir".as_ref(), store.as_os_str()]);
        }
        for source in sources {
            answers.push((orient(&source, &[]), orient(&source, &["--format", "text"])));
        }
    }
    for answer in &answers[1..] {
        assert_eq!(answer, &answers[0], "order or transport changed the answer");
    }

    let (json, text) = &answers[0];
    let parsed: serde_json::Value = serde_json::from_str(json).expect("valid JSON");
    let result = &parsed["result"];
    let tree = result["module_tree"].as_array().expect("module tree");
    assert_eq!(tree.len(), 2, "{json}");
    for (root, (repository, symbols, file)) in tree.iter().zip([
        ("one", 2, &expected_files[0]),
        ("two", 3, &expected_files[1]),
    ]) {
        assert_eq!(root["repository"], repository);
        assert!(root["repository_id"].is_string());
        assert_eq!(root["path"], "src");
        assert_eq!(root["symbol_count"], symbols);
        assert_eq!(root["children"][0]["path"], "src/lib.rs");
        assert_eq!(root["children"][0]["symbol_count"], symbols);
        assert_eq!(root["children"][0]["record_id"], **file);
    }
    assert_eq!(result["entry_points"][0]["repository"], "one");
    assert_eq!(result["entry_points"][1]["repository"], "two");
    for section in ["entry_points", "top_referenced_symbols"] {
        let rows = result[section].as_array().expect("rows");
        for repository in ["one", "two"] {
            assert!(
                rows.iter().any(|row| row["repository"] == repository),
                "{section} names {repository}: {json}"
            );
        }
        assert!(rows.iter().all(|row| row["repository_id"].is_string()));
    }
    assert!(text.contains("\nRepository one ("), "{text}");
    assert!(text.contains("\nRepository two ("), "{text}");
    assert!(text.contains(&format!("- src/lib.rs ({}) [one]", expected_files[0])));

    // A scoped map is the same tree, and needs no repository heading.
    let graph = temp.path().join("one-two.jsonl");
    let source = ["--graph".as_ref(), graph.as_os_str()];
    let scoped: serde_json::Value =
        serde_json::from_str(&orient(&source, &["--repo", "two"])).expect("valid JSON");
    assert_eq!(
        scoped["result"]["module_tree"],
        serde_json::json!([tree[1]])
    );
    let scoped_text = orient(&source, &["--repo", "two", "--format", "text"]);
    assert!(!scoped_text.contains("Repository two"), "{scoped_text}");
}
