//! Integration tests for `eg query error-owners`: route an `ErrorSignature`
//! to the authors who own the files its resolved backtrace frames land in.
//!
//! The fixture engineers a known distribution so every score is checkable by
//! hand:
//!
//! - commits c1 (alice), c2 (bob), c3 (alice), linear;
//! - `src/hot.rs` changed in c1, c2, c3 → alice 2/3, bob 1/3;
//! - `src/cold.rs` added in c2 → bob 1/1;
//! - `src/gone.rs` added in c1, deleted in c2 → no ownership row at head.
//!
//! The signature carries six frames: two `resolved` into `hot.rs`, one
//! `path_only` onto `cold.rs`, one `resolved` into `gone.rs`, one `ambiguous`
//! and one `unresolved`. Routed frame mass is therefore 4 (hot 2, cold 1, gone
//! 1), giving:
//!
//! - bob   = (2·1/3 + 1·1) / 4 = 5/12
//! - alice = (2·2/3)       / 4 = 4/12
//! - unowned (gone.rs)         = 3/12

#![allow(missing_docs)]

use std::{fs, path::Path};

use aletheia_egregore::{
    GraphRecord, LOG_SCHEMA_VERSION, NodeKind, SourceSpan, TemporalMetadata,
    ir::{EdgeLabel, ErrorSignaturePayload, FrameResolution, LogPayload},
    log_stable_id,
    query::{
        ERROR_OWNERS_DISCLAIMER, ErrorOwnersError, ErrorOwnersOptions, UnroutedFrames, error_owners,
    },
    stable_id,
};
use assert_cmd::Command as CargoCommand;

const ANCHOR: &str = "codegraph:v1:repo_main";
const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-01-02T00:00:00Z";
const T3: &str = "2026-01-03T00:00:00Z";
const EPS: f64 = 1e-12;

fn temporal(commit: &str, parents: &[&str], valid_time: &str) -> TemporalMetadata {
    TemporalMetadata {
        git_commit: commit.to_owned(),
        git_parent_commits: parents.iter().map(|s| (*s).to_owned()).collect(),
        valid_time: valid_time.to_owned(),
        author_time: Some(valid_time.to_owned()),
        observed_at: valid_time.to_owned(),
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

fn commit(sha: &str, parents: &[&str], valid_time: &str, name: &str, email: &str) -> GraphRecord {
    GraphRecord::node(
        stable_id(&["node", "commit", "repo_test", sha]),
        NodeKind::Commit,
        None,
        None,
        Some(sha.to_owned()),
        format!("Commit {sha}"),
    )
    .with_temporal(temporal(sha, parents, valid_time))
    .with_author(Some(name.to_owned()), Some(email.to_owned()))
}

fn file_snapshot(path: &str, commit: &str, valid_time: &str) -> GraphRecord {
    GraphRecord::node(
        stable_id(&["node", "file", "repo_test", path]),
        NodeKind::File,
        Some(path.to_owned()),
        None,
        Some(path.to_owned()),
        format!("Rust source file {path}"),
    )
    .with_temporal(temporal(commit, &[], valid_time))
}

fn file_id(path: &str) -> String {
    stable_id(&["node", "file", "repo_test", path])
}

fn change(path: &str, status: &str, commit: &str, valid_time: &str) -> GraphRecord {
    GraphRecord::node(
        stable_id(&["node", "change", "repo_test", commit, status, path]),
        NodeKind::Change,
        Some(path.to_owned()),
        None,
        Some(format!("{status} {path}")),
        format!("Git change {status} to {path} in commit {commit}"),
    )
    .with_temporal(temporal(commit, &[], valid_time))
}

fn symbol(name: &str, path: &str) -> (String, GraphRecord) {
    let id = stable_id(&["node", "symbol", path, name]);
    let node = GraphRecord::node(
        id.clone(),
        NodeKind::Symbol,
        Some(path.to_owned()),
        Some(SourceSpan {
            start_byte: 0,
            end_byte: 40,
            start_line: 1,
            end_line: 5,
            start_column: None,
            end_column: None,
        }),
        Some(name.to_owned()),
        format!("symbol {name}"),
    );
    (id, node)
}

fn error_signature(seed: &str) -> (String, GraphRecord) {
    let id = log_stable_id(&["error_signature", ANCHOR, "template-v1", seed, "error"]);
    let node = GraphRecord::node(
        id.clone(),
        NodeKind::ErrorSignature,
        None,
        None,
        Some("error signature".to_owned()),
        format!("error signature {seed}"),
    )
    .with_domain("log", LOG_SCHEMA_VERSION)
    .with_log(LogPayload::ErrorSignature(ErrorSignaturePayload {
        fingerprint_algorithm: "template-v1".to_owned(),
        template_excerpt: format!("template {seed}"),
        severity: "error".to_owned(),
        occurrence_count: 7,
        first_seen: T3.to_owned(),
        last_seen: T3.to_owned(),
        frames: None,
        repository_id: String::new(),
    }))
    .with_valid_time(T3, "log_event_timestamp");
    (id, node)
}

fn frame(sig: &str, target: &str, index: u32, resolution: FrameResolution) -> GraphRecord {
    GraphRecord::Edge {
        id: log_stable_id(&[
            "edge",
            "FRAME_RESOLVES_TO",
            sig,
            &index.to_string(),
            target,
            resolution.as_str(),
        ]),
        schema_version: LOG_SCHEMA_VERSION,
        label: EdgeLabel::FrameResolvesTo,
        source: sig.to_owned(),
        target: target.to_owned(),
        confidence: Some("1.0".to_owned()),
        resolution: None,
        frame_resolution: Some(resolution),
        frame_index: Some(index),
        basis: None,
        call_site_spans: None,
        is_exhaustive: None,
        import_scope: None,
        temporal: None,
        summary: format!("frame {index} of {sig} resolves to {target}"),
        producer: None,
    }
}

fn history() -> Vec<GraphRecord> {
    vec![
        commit("c1sha0000", &[], T1, "Alice Dev", "alice@example.com"),
        commit(
            "c2sha0000",
            &["c1sha0000"],
            T2,
            "Bob Dev",
            "bob@example.com",
        ),
        commit(
            "c3sha0000",
            &["c2sha0000"],
            T3,
            "Alice Dev",
            "alice@example.com",
        ),
        file_snapshot("src/hot.rs", "c1sha0000", T1),
        file_snapshot("src/hot.rs", "c2sha0000", T2),
        file_snapshot("src/hot.rs", "c3sha0000", T3),
        change("src/hot.rs", "A", "c1sha0000", T1),
        change("src/hot.rs", "M", "c2sha0000", T2),
        change("src/hot.rs", "M", "c3sha0000", T3),
        file_snapshot("src/cold.rs", "c2sha0000", T2),
        file_snapshot("src/cold.rs", "c3sha0000", T3),
        change("src/cold.rs", "A", "c2sha0000", T2),
        file_snapshot("src/gone.rs", "c1sha0000", T1),
        change("src/gone.rs", "A", "c1sha0000", T1),
        change("src/gone.rs", "D", "c2sha0000", T2),
    ]
}

/// The signature, its six frames, and their targets (no history).
fn signature_records() -> (String, Vec<GraphRecord>) {
    let (sig_id, sig) = error_signature("boom");
    let (parse_id, parse_node) = symbol("parse", "src/hot.rs");
    let (tokenize_id, tokenize_node) = symbol("tokenize", "src/hot.rs");
    let (gone, gone_node) = symbol("legacy", "src/gone.rs");
    let (diag, diag_node) = symbol("unresolved_marker", "src/hot.rs");
    let cold_file = file_id("src/cold.rs");
    let records = vec![
        sig,
        parse_node,
        tokenize_node,
        gone_node,
        diag_node,
        frame(&sig_id, &parse_id, 0, FrameResolution::Resolved),
        frame(&sig_id, &tokenize_id, 1, FrameResolution::Resolved),
        frame(&sig_id, &cold_file, 2, FrameResolution::PathOnly),
        frame(&sig_id, &gone, 3, FrameResolution::Resolved),
        frame(&sig_id, &parse_id, 4, FrameResolution::Ambiguous),
        frame(&sig_id, &diag, 5, FrameResolution::Unresolved),
    ];
    (sig_id, records)
}

fn fixture() -> (String, Vec<GraphRecord>) {
    let (sig_id, mut records) = signature_records();
    records.extend(history());
    (sig_id, records)
}

const fn options() -> ErrorOwnersOptions<'static> {
    ErrorOwnersOptions {
        repo_scope: None,
        threshold_percent: 50,
        limit: 10,
        embedded_source: false,
    }
}

#[test]
fn ranks_owners_by_routed_frame_mass() {
    let (sig_id, records) = fixture();
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    assert_eq!(answer.signature_ids, vec![sig_id]);
    assert_eq!(answer.routed_frame_count, 4);
    assert_eq!(answer.total_candidate_owners, 2);
    assert!(!answer.truncated);

    let bob = &answer.candidate_owners[0];
    assert_eq!(bob.rank, 1);
    assert_eq!(bob.author_email.as_deref(), Some("bob@example.com"));
    assert!((bob.score - 5.0 / 12.0).abs() < EPS, "bob {}", bob.score);
    assert_eq!(bob.frame_hits, 3);
    let bob_paths: Vec<&str> = bob
        .files
        .iter()
        .map(|f| f.repo_relative_path.as_str())
        .collect();
    assert_eq!(bob_paths, vec!["src/cold.rs", "src/hot.rs"]);

    let alice = &answer.candidate_owners[1];
    assert_eq!(alice.rank, 2);
    assert_eq!(alice.author_email.as_deref(), Some("alice@example.com"));
    assert!(
        (alice.score - 4.0 / 12.0).abs() < EPS,
        "alice {}",
        alice.score
    );
    assert_eq!(alice.files[0].file_record_id, file_id("src/hot.rs"));
    assert!(answer.diagnostics.is_empty());
    assert_eq!(answer.disclaimer, ERROR_OWNERS_DISCLAIMER);
}

#[test]
fn owner_scores_and_unowned_share_partition_the_frame_mass() {
    let (sig_id, records) = fixture();
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    assert!((answer.unowned_frame_share - 0.25).abs() < EPS);
    let total: f64 =
        answer.candidate_owners.iter().map(|o| o.score).sum::<f64>() + answer.unowned_frame_share;
    assert!((total - 1.0).abs() < EPS, "partition sums to {total}");
    for owner in &answer.candidate_owners {
        assert!((0.0..=1.0).contains(&owner.score));
    }
}

#[test]
fn ambiguous_and_unresolved_frames_are_tallied_never_routed() {
    let (sig_id, records) = fixture();
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    assert_eq!(
        answer.unrouted_frames,
        UnroutedFrames {
            ambiguous: 1,
            unresolved: 1,
            target_without_path: 0,
        }
    );
    // The ambiguous frame 4 points into hot.rs but must not add a hit there.
    let hot = answer
        .routed_paths
        .iter()
        .find(|p| p.repo_relative_path == "src/hot.rs")
        .expect("hot routed");
    assert_eq!(hot.frame_hits, 2);
    let indexes: Vec<u32> = hot.frames.iter().map(|f| f.frame_index).collect();
    assert_eq!(indexes, vec![0, 1]);
    assert_eq!(hot.ownership_status, "owned");
    assert_eq!(hot.total_commits, 3);
    assert_eq!(hot.anchor_commit.as_deref(), Some("c3sha0000"));
}

#[test]
fn file_deleted_before_head_is_reported_unowned_not_dropped() {
    let (sig_id, records) = fixture();
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    let gone = answer
        .routed_paths
        .iter()
        .find(|p| p.repo_relative_path == "src/gone.rs")
        .expect("gone.rs must still be listed");
    assert_eq!(gone.ownership_status, "path_not_at_anchor");
    assert_eq!(gone.frame_hits, 1);
    assert!(gone.file_record_id.is_none());
    assert!(gone.authors.is_empty());
}

#[test]
fn frame_target_absent_from_store_counts_as_target_without_path() {
    let (sig_id, mut records) = fixture();
    records.push(frame(
        &sig_id,
        "codegraph:v1:missing",
        6,
        FrameResolution::Resolved,
    ));
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    assert_eq!(answer.unrouted_frames.target_without_path, 1);
    assert_eq!(answer.routed_frame_count, 4);
}

#[test]
fn signature_without_frames_reports_no_routable_frames() {
    let (sig_id, sig) = error_signature("quiet");
    let mut records = vec![sig];
    records.extend(history());
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    assert_eq!(answer.diagnostics, vec!["no_routable_frames"]);
    assert!(answer.candidate_owners.is_empty());
    assert!(answer.unowned_frame_share.abs() < EPS);
}

#[test]
fn only_deleted_files_reports_no_owned_paths() {
    let (sig_id, sig) = error_signature("ghost");
    let (gone, gone_node) = symbol("legacy", "src/gone.rs");
    let mut records = vec![
        sig,
        gone_node,
        frame(&sig_id, &gone, 0, FrameResolution::Resolved),
    ];
    records.extend(history());
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    assert_eq!(answer.diagnostics, vec!["no_owned_paths"]);
    assert!((answer.unowned_frame_share - 1.0).abs() < EPS);
}

#[test]
fn plain_scan_graph_without_commits_is_no_history() {
    let (sig_id, records) = signature_records();
    let err = error_owners(&records, &sig_id, &options()).unwrap_err();
    assert_eq!(err, ErrorOwnersError::NoHistory);
}

#[test]
fn unknown_handle_is_no_match() {
    let (_, records) = fixture();
    let err = error_owners(&records, "definitely_not_a_symbol", &options()).unwrap_err();
    assert_eq!(
        err,
        ErrorOwnersError::NoMatch {
            handle: "definitely_not_a_symbol".to_owned(),
        }
    );
}

#[test]
fn symbol_name_handle_resolves_through_frames() {
    let (sig_id, records) = fixture();
    let answer = error_owners(&records, "tokenize", &options()).expect("answer");
    assert_eq!(answer.signature_ids, vec![sig_id]);
    assert_eq!(answer.handle, "tokenize");
}

#[test]
fn out_of_range_threshold_and_limit_are_rejected() {
    let (sig_id, records) = fixture();
    let mut opts = options();
    opts.threshold_percent = 0;
    assert_eq!(
        error_owners(&records, &sig_id, &opts).unwrap_err(),
        ErrorOwnersError::InvalidThreshold {
            threshold_percent: 0
        }
    );
    let mut opts = options();
    opts.limit = 0;
    assert!(matches!(
        error_owners(&records, &sig_id, &opts).unwrap_err(),
        ErrorOwnersError::InvalidLimit { limit: 0, .. }
    ));
}

#[test]
fn limit_truncates_after_ranking() {
    let (sig_id, records) = fixture();
    let mut opts = options();
    opts.limit = 1;
    let answer = error_owners(&records, &sig_id, &opts).expect("answer");
    assert!(answer.truncated);
    assert_eq!(answer.total_candidate_owners, 2);
    assert_eq!(answer.candidate_owners.len(), 1);
    assert_eq!(
        answer.candidate_owners[0].author_email.as_deref(),
        Some("bob@example.com")
    );
}

#[test]
fn answer_is_byte_identical_across_runs_and_record_order() {
    let (sig_id, records) = fixture();
    let first = serde_json::to_string(&error_owners(&records, &sig_id, &options()).unwrap())
        .expect("serialize");
    let again = serde_json::to_string(&error_owners(&records, &sig_id, &options()).unwrap())
        .expect("serialize");
    assert_eq!(first, again);
    let mut reversed = records;
    reversed.reverse();
    let flipped = serde_json::to_string(&error_owners(&reversed, &sig_id, &options()).unwrap())
        .expect("serialize");
    assert_eq!(first, flipped, "record order must not change the answer");
}

#[test]
fn ambiguous_frame_with_many_candidates_counts_once() {
    let (sig_id, mut records) = fixture();
    // `resolve-frames` mints one edge PER CANDIDATE for an ambiguous frame, all
    // sharing frame index 4; the fixture already holds one, add two more.
    let (alt_id, alt_node) = symbol("parse_alt", "src/cold.rs");
    let (second_id, second_node) = symbol("parse_other", "src/hot.rs");
    records.push(alt_node);
    records.push(second_node);
    records.push(frame(&sig_id, &alt_id, 4, FrameResolution::Ambiguous));
    records.push(frame(&sig_id, &second_id, 4, FrameResolution::Ambiguous));
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    assert_eq!(answer.unrouted_frames.ambiguous, 1);
    assert_eq!(answer.unrouted_frames.unresolved, 1);
}

#[test]
fn unattributed_target_never_borrows_another_repositorys_authors() {
    // The history belongs to a Repository node; the frame targets carry the
    // same relative paths but no repository attribution. Matching by path alone
    // would hand the frames to that repository's authors.
    let (sig_id, signature) = signature_records();
    let history = history();
    let repo_id = stable_id(&["node", "Repository", "other_repo"]);
    let mut records = signature;
    records.push(GraphRecord::node(
        repo_id.clone(),
        NodeKind::Repository,
        None,
        None,
        Some("other_repo".to_owned()),
        "Repository other_repo".to_owned(),
    ));
    for record in &history {
        records.push(GraphRecord::edge(
            EdgeLabel::Contains,
            repo_id.clone(),
            record.id().to_owned(),
            None,
            "contains".to_owned(),
        ));
    }
    records.extend(history);
    let answer = error_owners(&records, &sig_id, &options()).expect("answer");
    // The `path_only` frame targets the repository's own `cold.rs` File node,
    // so that one frame is legitimately attributed and owned by bob.
    assert_eq!(answer.candidate_owners.len(), 1);
    assert_eq!(
        answer.candidate_owners[0].author_email.as_deref(),
        Some("bob@example.com")
    );
    assert!((answer.candidate_owners[0].score - 0.25).abs() < EPS);
    // The unattributed symbols in hot.rs must NOT borrow the repository's
    // hot.rs authors by path.
    let hot = answer
        .routed_paths
        .iter()
        .find(|p| p.repo_relative_path == "src/hot.rs")
        .expect("hot routed");
    assert!(hot.repository_id.is_none());
    assert_eq!(hot.ownership_status, "path_not_at_anchor");
    assert!(hot.authors.is_empty());
    assert!((answer.unowned_frame_share - 0.75).abs() < EPS);
}

fn write_graph(records: &[GraphRecord], path: &Path) {
    let mut out = String::new();
    for r in records {
        out.push_str(&serde_json::to_string(r).unwrap());
        out.push('\n');
    }
    fs::write(path, out).unwrap();
}

#[test]
fn cli_is_byte_stable_and_honors_exit_codes() {
    let temp = tempfile::tempdir().unwrap();
    let graph = temp.path().join("combined.jsonl");
    let (sig_id, records) = fixture();
    write_graph(&records, &graph);

    let mut outputs = Vec::new();
    for _ in 0..3 {
        let assert = CargoCommand::cargo_bin("egregore")
            .unwrap()
            .args(["query", "error-owners", &sig_id])
            .arg("--graph")
            .arg(&graph)
            .assert()
            .success();
        outputs.push(String::from_utf8(assert.get_output().stdout.clone()).unwrap());
    }
    assert_eq!(outputs[0], outputs[1]);
    assert_eq!(outputs[1], outputs[2]);
    let body: serde_json::Value = serde_json::from_str(&outputs[0]).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(
        body["candidate_owners"][0]["author_email"],
        "bob@example.com"
    );

    let text = CargoCommand::cargo_bin("egregore")
        .unwrap()
        .args(["query", "error-owners", &sig_id, "--format", "text"])
        .arg("--graph")
        .arg(&graph)
        .assert()
        .success();
    let text = String::from_utf8(text.get_output().stdout.clone()).unwrap();
    assert!(text.contains("#1 Bob Dev <bob@example.com>"), "{text}");
    assert!(text.contains("status=path_not_at_anchor"), "{text}");

    let missing = CargoCommand::cargo_bin("egregore")
        .unwrap()
        .args(["query", "error-owners", "nope_nothing_here"])
        .arg("--graph")
        .arg(&graph)
        .assert()
        .code(2);
    let body: serde_json::Value = serde_json::from_slice(&missing.get_output().stdout).unwrap();
    assert_eq!(body["error"]["code"], "no_match");

    let (sig_only, scan_records) = signature_records();
    let scan_graph = temp.path().join("scan.jsonl");
    write_graph(&scan_records, &scan_graph);
    let no_history = CargoCommand::cargo_bin("egregore")
        .unwrap()
        .args(["query", "error-owners", &sig_only])
        .arg("--graph")
        .arg(&scan_graph)
        .assert()
        .code(2);
    let body: serde_json::Value = serde_json::from_slice(&no_history.get_output().stdout).unwrap();
    assert_eq!(body["error"]["code"], "no_history");

    CargoCommand::cargo_bin("egregore")
        .unwrap()
        .args(["query", "error-owners", &sig_id, "--threshold", "0"])
        .arg("--graph")
        .arg(&graph)
        .assert()
        .code(1);
}
