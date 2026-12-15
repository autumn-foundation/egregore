//! Characterization tests for the issue #196 scope-rejection contract shared
//! by the five marker-inventory lanes: `debt-markers`, `unwrap-expect`,
//! `unsafe-sites`, `suppressions` and `risk-markers`.
//!
//! Each lane documents the same "Empty vs not-found honesty (issue #196)"
//! table in its `docs/cli/<lane>.md`: a malformed `--path` prefix and an
//! ambiguous `--at` prefix exit 1, an unmatched prefix and an unknown commit
//! exit 2, and every rejection prints one `{"ok":false,"error":{...}}`
//! envelope. These tests pin the exact stdout bytes and exit code of every
//! rejection for every lane, so the five lanes cannot drift apart.
#![allow(missing_docs, clippy::doc_markdown)]

use aletheia_egregore::{
    GraphRecord, NodeKind, TemporalMetadata,
    ir::{Graph, stable_id},
};
use assert_cmd::Command;

/// The five lanes that share the scope-rejection contract.
const LANES: [&str; 5] = [
    "debt-markers",
    "unwrap-expect",
    "unsafe-sites",
    "suppressions",
    "risk-markers",
];

fn temporal(commit: &str) -> TemporalMetadata {
    TemporalMetadata {
        git_commit: commit.to_owned(),
        git_parent_commits: Vec::new(),
        valid_time: "2026-01-01T00:00:00Z".to_owned(),
        author_time: None,
        observed_at: "2026-01-01T00:00:00Z".to_owned(),
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

fn file(path: &str, commit: Option<&str>) -> GraphRecord {
    let id = stable_id(&["node", "File", path, commit.unwrap_or("current")]);
    let record = GraphRecord::node(
        id,
        NodeKind::File,
        Some(path.to_owned()),
        None,
        None,
        format!("File {path}"),
    );
    match commit {
        Some(sha) => record.with_temporal(temporal(sha)),
        None => record,
    }
}

/// One current-tree file plus two history versions whose commits share the
/// `abcd` prefix, so `--at abcd` is ambiguous and `--at abcd1111` resolves.
fn seed() -> (tempfile::TempDir, String) {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("scope.jsonl");
    let mut graph = Graph::new();
    graph.push(file("src/lib.rs", None));
    graph.push(file("src/lib.rs", Some("abcd1111")));
    graph.push(file("src/lib.rs", Some("abcd2222")));
    std::fs::write(&path, graph.to_jsonl().expect("serialize")).expect("write graph");
    let graph_path = path.to_str().expect("utf-8 path").to_owned();
    (temp, graph_path)
}

fn run(lane: &str, graph: &str, extra: &[&str]) -> (String, i32) {
    let mut args = vec!["query", lane, "--graph", graph];
    args.extend_from_slice(extra);
    let output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .args(&args)
        .output()
        .expect("spawn egregore");
    (
        String::from_utf8(output.stdout).expect("utf-8 stdout"),
        output.status.code().expect("exit code"),
    )
}

/// Every rejection: the flags, the exact stdout line, and the exit code.
const CASES: [(&[&str], &str, i32); 4] = [
    (
        &["--path", "/"],
        r#"{"error":{"code":"malformed_prefix","message":"prefix must be non-empty after stripping trailing slashes","prefix":"/"},"ok":false}"#,
        1,
    ),
    (
        &["--path", "src/nonexistent"],
        r#"{"error":{"code":"scope_not_found","message":"no file in the selected store slice lies under `src/nonexistent`","prefix":"src/nonexistent"},"ok":false}"#,
        2,
    ),
    (
        &["--at", "deadbeef"],
        r#"{"error":{"code":"unknown_commit","commit":"deadbeef","message":"no record in the selected store slice carries commit `deadbeef`"},"ok":false}"#,
        2,
    ),
    (
        &["--at", "abcd"],
        r#"{"error":{"code":"ambiguous_commit","commit":"abcd","message":"commit prefix `abcd` matches 2 commits"},"ok":false}"#,
        1,
    ),
];

#[test]
fn every_marker_inventory_lane_rejects_scopes_with_identical_envelopes() {
    let (_temp, graph) = seed();
    for lane in LANES {
        for (flags, expected_stdout, expected_exit) in CASES {
            let (stdout, exit) = run(lane, &graph, flags);
            assert_eq!(
                stdout,
                format!("{expected_stdout}\n"),
                "{lane} {flags:?}: stdout drifted from the #196 envelope"
            );
            assert_eq!(exit, expected_exit, "{lane} {flags:?}: exit code drifted");
        }
    }
}

#[test]
fn rejection_envelopes_are_independent_of_text_format() {
    // The rejection envelope is JSON even under `--format text`: a scripted
    // caller can always parse the failure.
    let (_temp, graph) = seed();
    for lane in LANES {
        let (stdout, exit) = run(lane, &graph, &["--at", "abcd", "--format", "text"]);
        assert_eq!(
            stdout,
            format!("{}\n", CASES[3].1),
            "{lane}: --format text changed the rejection envelope"
        );
        assert_eq!(exit, 1, "{lane}: --format text changed the exit code");
    }
}

#[test]
fn a_resolvable_commit_prefix_is_not_rejected() {
    let (_temp, graph) = seed();
    for lane in LANES {
        let (stdout, exit) = run(lane, &graph, &["--at", "abcd1111"]);
        assert_eq!(exit, 0, "{lane}: unique prefix rejected: {stdout}");
        assert!(
            stdout.contains(r#""at_commit": "abcd1111""#),
            "{lane}: resolved commit missing from the envelope: {stdout}"
        );
    }
}
