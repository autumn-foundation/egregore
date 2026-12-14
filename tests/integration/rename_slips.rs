//! Tests for `eg query rename-slips`: the identifier a copy-paste forgot to
//! rename.
//!
//! The fixture repo is scanned with the real extractor:
//!
//! - `src/left.rs::left_margin`, `src/right.rs::right_margin` and
//!   `src/top.rs::top_margin` share one token shape. `top` renames `left`
//!   consistently; `right` renames it everywhere but ONE place (the planted
//!   slip, seen from both other members).
//! - `src/edges.rs::link_in` / `link_out` pass the same two names in swapped
//!   order: two reciprocal slips (a deliberate swap, ranked last).
//! - `src/shadow.rs::wrap_a` / `wrap_b` differ only by shadowing a name
//!   versus binding a fresh one: no slip.
//! - `src/other.rs::unrelated` shares no shape; `tiny` is under 40 tokens.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::{Path, PathBuf};

use aletheia_egregore::{
    GraphRecord, TemporalMetadata,
    ir::Graph,
    query::{
        NearClonesError, RENAME_SLIPS_DISCLAIMER, RenameSlips, RenameSlipsOptions, RepositoryIndex,
        rename_slips,
    },
};
use assert_cmd::Command;

const LEFT: &str = r"pub fn left_margin(width: u32, left: u32) -> u32 {
    let mut total = 0;
    if left > width {
        total += left - width;
    } else {
        total += width - left;
    }
    let half = left / 2;
    total + half + left * 3
}
";

const RIGHT: &str = r"pub fn right_margin(width: u32, right: u32) -> u32 {
    let mut total = 0;
    if right > width {
        total += right - width;
    } else {
        total += width - left;
    }
    let half = right / 2;
    total + half + right * 3
}
";

const TOP: &str = r"pub fn top_margin(width: u32, top: u32) -> u32 {
    let mut total = 0;
    if top > width {
        total += top - width;
    } else {
        total += width - top;
    }
    let half = top / 2;
    total + half + top * 3
}
";

const EDGES: &str = r"pub fn link_in(graph: &mut Vec<(u32, u32)>, anchor: u32, peer: u32) -> usize {
    let before = graph.len();
    graph.push((anchor, peer));
    graph.push((peer, anchor));
    graph.retain(|edge| edge.0 != 0);
    let check = anchor + peer;
    graph.len() - before + check as usize
}

pub fn link_out(graph: &mut Vec<(u32, u32)>, anchor: u32, peer: u32) -> usize {
    let before = graph.len();
    graph.push((peer, anchor));
    graph.push((peer, anchor));
    graph.retain(|edge| edge.0 != 0);
    let check = anchor + peer;
    graph.len() - before + check as usize
}
";

const SHADOW: &str = r"pub fn wrap_a(listener: Vec<u8>) -> Option<usize> {
    check(&listener)?;
    let listener = convert(listener);
    let io = finish(listener)?;
    Some(io + listener_len(io))
}

pub fn wrap_b(listener: Vec<u8>) -> Option<usize> {
    check(&listener)?;
    let io = convert(listener);
    let io = finish(io)?;
    Some(io + listener_len(io))
}

fn check(_: &[u8]) -> Option<()> { Some(()) }
fn convert(v: Vec<u8>) -> usize { v.len() }
fn finish(v: usize) -> Option<usize> { Some(v) }
fn listener_len(v: usize) -> usize { v }
";

const OTHER: &str = r#"pub fn unrelated(name: &str) -> String {
    let mut out = String::new();
    while out.len() < 10 {
        out.push_str(name);
        out.push('-');
    }
    match out.as_str() {
        "" => String::from("empty"),
        _ => out,
    }
}

pub fn tiny() -> u8 {
    1
}
"#;

fn fixture_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"rsfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub mod left;\npub mod right;\npub mod top;\npub mod edges;\npub mod shadow;\npub mod other;\n",
    )
    .unwrap();
    std::fs::write(root.join("src/left.rs"), LEFT).unwrap();
    std::fs::write(root.join("src/right.rs"), RIGHT).unwrap();
    std::fs::write(root.join("src/top.rs"), TOP).unwrap();
    std::fs::write(root.join("src/edges.rs"), EDGES).unwrap();
    std::fs::write(root.join("src/shadow.rs"), SHADOW).unwrap();
    std::fs::write(root.join("src/other.rs"), OTHER).unwrap();
    dir
}

fn scan(root: &Path) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-13T00:00:00Z",
        Some("rs-real"),
    )
    .expect("scan")
    .into_records()
}

fn run(records: &[GraphRecord], options: &RenameSlipsOptions<'_>) -> RenameSlips {
    let index = RepositoryIndex::build(records);
    rename_slips(records, &index, options).expect("answer")
}

fn suspects(answer: &RenameSlips) -> Vec<String> {
    answer
        .slips
        .iter()
        .map(|s| s.suspect.repo_relative_path.clone())
        .collect()
}

fn symbol_id(records: &[GraphRecord], path: &str) -> String {
    records
        .iter()
        .find_map(|r| match r {
            GraphRecord::Node {
                id,
                kind: aletheia_egregore::NodeKind::Symbol,
                repo_relative_path: Some(p),
                ..
            } if p == path => Some(id.clone()),
            _ => None,
        })
        .expect("symbol")
}

#[test]
fn planted_missed_rename_is_found_in_the_suspect_only() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let answer = run(&records, &RenameSlipsOptions::default());

    assert_eq!(answer.disclaimer, RENAME_SLIPS_DISCLAIMER);
    assert_eq!(answer.min_tokens, 40);
    let top = &answer.slips[0];
    assert_eq!(top.rank, 1);
    assert_eq!(top.suspect.repo_relative_path, "src/right.rs");
    assert!(top.suspect.qualified_name.ends_with("right_margin"));
    assert_eq!(top.found_identifier, "left");
    assert_eq!(top.expected_identifier, "right");
    assert_eq!(top.found_occurrence, 1);
    assert_eq!(top.found_occurrence_count, 1);
    // `left`/`top` occur 6 times; the suspect follows `right` at 5 of them.
    assert_eq!(top.aligned_occurrences, 6);
    assert_eq!(top.expected_occurrences, 5);
    assert_eq!(top.group_size, 3);
    assert_eq!(top.corroborating_member_count, 2);
    assert_eq!(
        top.corroborating_record_ids,
        {
            let mut ids = vec![
                symbol_id(&records, "src/left.rs"),
                symbol_id(&records, "src/top.rs"),
            ];
            ids.sort();
            ids
        },
        "both consistent copies flag the slip"
    );
    assert_eq!(top.reciprocal_token_index, None);
    assert!(top.suspect.span.start_line == 1 && top.suspect.token_count >= 40);
    // The consistent copies are never suspects.
    assert!(
        !suspects(&answer)
            .iter()
            .any(|p| p == "src/left.rs" || p == "src/top.rs"),
        "{answer:#?}"
    );
}

#[test]
fn swapped_arguments_are_reciprocal_and_ranked_after_real_slips() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let answer = run(&records, &RenameSlipsOptions::default());
    let swaps: Vec<_> = answer
        .slips
        .iter()
        .filter(|s| s.suspect.repo_relative_path == "src/edges.rs")
        .collect();
    assert!(!swaps.is_empty(), "{answer:#?}");
    assert!(
        swaps.iter().all(|s| s.reciprocal_token_index.is_some()),
        "{swaps:#?}"
    );
    for s in &swaps {
        let other = answer
            .slips
            .iter()
            .find(|o| {
                o.suspect.record_id == s.suspect.record_id
                    && Some(o.token_index) == s.reciprocal_token_index
            })
            .expect("the reciprocal slip is listed");
        assert_eq!(other.found_identifier, s.expected_identifier);
        assert_eq!(other.expected_identifier, s.found_identifier);
    }
    // Same corroboration (1) or less than the planted slip: ranked after it.
    assert!(answer.slips[0].reciprocal_token_index.is_none());
    // A shadowing difference is never a slip.
    assert!(!suspects(&answer).iter().any(|p| p == "src/shadow.rs"));
}

#[test]
fn min_corroboration_keeps_only_slips_seen_from_several_members() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let strict = run(
        &records,
        &RenameSlipsOptions {
            min_corroboration: 2,
            ..RenameSlipsOptions::default()
        },
    );
    assert_eq!(strict.min_corroboration, 2);
    assert_eq!(suspects(&strict), ["src/right.rs"], "{strict:#?}");
    let none = run(
        &records,
        &RenameSlipsOptions {
            min_corroboration: 3,
            ..RenameSlipsOptions::default()
        },
    );
    assert_eq!(none.total_slip_count, 0);
    assert_eq!(none.empty_reason, Some("no_rename_slips"));
    assert!(none.slips.is_empty());
}

#[test]
fn counts_disclose_the_compared_corpus() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let answer = run(&records, &RenameSlipsOptions::default());
    // `tiny` and the shadow helpers are under 40 tokens.
    assert!(answer.skipped_small_symbol_count >= 1);
    assert_eq!(answer.skipped_without_body_count, 0);
    // left/right/top, link_in/link_out, wrap_a/wrap_b.
    assert_eq!(answer.clone_group_count, 3, "{answer:#?}");
    assert_eq!(answer.grouped_symbol_count, 7);
    assert_eq!(answer.returned_slip_count, answer.slips.len());
    assert_eq!(answer.total_slip_count, answer.slips.len());
    assert!(!answer.truncated);
}

#[test]
fn limit_truncates_after_ordering_and_says_so() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let full = run(&records, &RenameSlipsOptions::default());
    assert!(full.total_slip_count >= 3, "{full:#?}");
    let one = run(
        &records,
        &RenameSlipsOptions {
            limit: 1,
            ..RenameSlipsOptions::default()
        },
    );
    assert!(one.truncated);
    assert_eq!(one.returned_slip_count, 1);
    assert_eq!(one.total_slip_count, full.total_slip_count);
    assert_eq!(one.slips[0], full.slips[0]);
    for w in full.slips.windows(2) {
        assert!(w[0].corroborating_member_count >= w[1].corroborating_member_count);
    }
}

#[test]
fn under_scopes_the_corpus() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let only_edges = run(
        &records,
        &RenameSlipsOptions {
            under: Some("src/edges.rs"),
            ..RenameSlipsOptions::default()
        },
    );
    assert!(
        suspects(&only_edges).iter().all(|p| p == "src/edges.rs"),
        "{only_edges:#?}"
    );
    assert!(only_edges.total_slip_count > 0);
}

#[test]
fn answer_is_independent_of_record_order() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let mut reversed = records.clone();
    reversed.reverse();
    let a = serde_json::to_string(&run(&records, &RenameSlipsOptions::default())).unwrap();
    let b = serde_json::to_string(&run(&reversed, &RenameSlipsOptions::default())).unwrap();
    assert_eq!(a, b);
}

#[test]
fn tombstoned_member_drops_out() {
    let dir = fixture_repo();
    let mut records = scan(dir.path());
    let right = symbol_id(&records, "src/right.rs");
    records.push(GraphRecord::Tombstone {
        id: format!("tomb_{right}"),
        schema_version: aletheia_egregore::SCHEMA_VERSION,
        deleted_id: right,
        summary: "removed".to_owned(),
        producer: None,
    });
    let answer = run(&records, &RenameSlipsOptions::default());
    assert!(!suspects(&answer).iter().any(|p| p == "src/right.rs"));
}

fn temporal(commit: &str, valid_time: &str) -> TemporalMetadata {
    TemporalMetadata {
        git_commit: commit.to_owned(),
        git_parent_commits: Vec::new(),
        valid_time: valid_time.to_owned(),
        author_time: Some(valid_time.to_owned()),
        observed_at: valid_time.to_owned(),
        valid_time_source: Some("git_commit_committer_date".to_owned()),
    }
}

/// One version speaks per ID, picked by valid time, never by slice position.
#[test]
fn fixed_newer_version_clears_the_slip_in_any_record_order() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let right = symbol_id(&records, "src/right.rs");
    let mut versions = Vec::new();
    for record in &records {
        if record.id() == right {
            versions.push(
                record
                    .clone()
                    .with_temporal(temporal("aaaa", "2026-01-01T00:00:00Z")),
            );
            let mut newer = record
                .clone()
                .with_temporal(temporal("bbbb", "2026-02-01T00:00:00Z"));
            if let GraphRecord::Node { summary, .. } = &mut newer {
                *summary = format!(
                    "Rust function rsfix::right::right_margin\nSource:\n{}",
                    TOP.replace("top", "right")
                );
            }
            versions.push(newer);
        }
    }
    let base: Vec<GraphRecord> = records
        .iter()
        .filter(|r| r.id() != right)
        .cloned()
        .collect();
    for order in [versions.clone(), versions.iter().rev().cloned().collect()] {
        let mut slice = base.clone();
        slice.extend(order);
        let answer = run(&slice, &RenameSlipsOptions::default());
        assert!(
            !suspects(&answer).iter().any(|p| p == "src/right.rs"),
            "the newer, fixed version must speak: {answer:#?}"
        );
    }
}

#[test]
fn no_rust_function_in_scope_is_typed_no_match() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let index = RepositoryIndex::build(&records);
    let err = rename_slips(
        &records,
        &index,
        &RenameSlipsOptions {
            under: Some("docs"),
            ..RenameSlipsOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(err, NearClonesError::NoMatch);
    assert_eq!(err.code(), "no_match");
    assert_eq!(err.exit_code(), 2);
}

fn write_graph(records: &[GraphRecord]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.jsonl");
    let mut graph = Graph::new();
    for record in records {
        graph.push(record.clone());
    }
    std::fs::write(&path, graph.to_jsonl().expect("serialize")).expect("write");
    (dir, path)
}

fn cli(path: &Path, extra: &[&str]) -> (i32, String) {
    let out = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(["query", "rename-slips", "--graph"])
        .arg(path)
        .args(extra)
        .output()
        .expect("run eg");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn cli_json_answer_is_one_line_byte_stable_and_carries_no_body_text() {
    let dir = fixture_repo();
    let (_t, path) = write_graph(&scan(dir.path()));
    let (code, first) = cli(&path, &[]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first.trim_end().lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(first.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["corpus_mode"], "single_snapshot");
    assert_eq!(v["slips"][0]["rank"], 1);
    assert_eq!(v["slips"][0]["found_identifier"], "left");
    assert_eq!(v["slips"][0]["expected_identifier"], "right");
    assert!(v["slips"][0]["suspect"]["span"]["start_line"].is_number());
    // Identifiers only: no operator, literal or statement text leaks.
    for body_fragment in ["total +=", "width -", "\"empty\"", "push_str"] {
        assert!(!first.contains(body_fragment), "{body_fragment}: {first}");
    }
    let (_, second) = cli(&path, &[]);
    assert_eq!(first, second, "output must be byte-identical across runs");
}

#[test]
fn cli_text_format_names_the_slip_and_the_swap() {
    let dir = fixture_repo();
    let (_t, path) = write_graph(&scan(dir.path()));
    let (code, stdout) = cli(&path, &["--format", "text"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.starts_with("rename-slips: "), "{stdout}");
    assert!(stdout.contains("note: "), "disclaimer must be printed");
    let first = stdout.lines().find(|l| l.starts_with("#1 ")).expect("row");
    assert!(
        first.contains("src/right.rs") && first.contains("`left`") && first.contains("`right`"),
        "{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("src/edges.rs") && l.contains("swaps with token")),
        "{stdout}"
    );
}

#[test]
fn cli_exit_codes_for_bad_input_empty_and_no_match() {
    let dir = fixture_repo();
    let (_t, path) = write_graph(&scan(dir.path()));
    for bad in [
        ["--limit", "0"],
        ["--limit", "501"],
        ["--min-tokens", "9"],
        ["--min-corroboration", "0"],
    ] {
        let (code, stdout) = cli(&path, &bad);
        assert_eq!(code, 1, "{bad:?}: {stdout}");
        assert!(stdout.contains("invalid_limit"), "{stdout}");
    }
    let (code, _) = cli(&path, &["--at-head", "--all-history"]);
    assert_eq!(code, 1);

    let (code, stdout) = cli(&path, &["--min-corroboration", "5"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("no_rename_slips"), "{stdout}");

    let (code, stdout) = cli(&path, &["--under", "docs"]);
    assert_eq!(code, 2);
    assert!(stdout.contains("no_match"), "{stdout}");
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn cli_data_dir_matches_graph_answer() {
    let dir = fixture_repo();
    let (temp, path) = write_graph(&scan(dir.path()));
    let data_dir = temp.path().join("store");
    Command::cargo_bin("eg")
        .expect("eg binary")
        .arg("ingest")
        .arg(&path)
        .args(["--adapter", "embedded", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();
    let (code, from_graph) = cli(&path, &[]);
    assert_eq!(code, 0, "{from_graph}");
    let output = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(["query", "rename-slips", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run eg");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        from_graph,
        "--graph and --data-dir must agree byte for byte"
    );
}
