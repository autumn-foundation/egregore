//! Tests for `eg query near-clones`: pairs of Rust functions whose bodies
//! are almost, but not exactly, the same.
//!
//! The fixture repo is scanned with the real extractor:
//!
//! - `src/orig.rs::total` is the original (well over 40 tokens).
//! - `src/edited.rs::total_edited` is a copy with one extra statement: a
//!   Type-3 clone, high verbatim similarity.
//! - `src/renamed.rs::sum_all` is a copy with every local renamed and one
//!   literal changed: low verbatim similarity, 100% rename-insensitive.
//! - `src/exact.rs::total` is byte-identical to the original: counted in
//!   `exact_pairs_excluded`, never listed.
//! - `src/other.rs::unrelated` shares nothing; `src/other.rs::tiny` is under
//!   40 tokens and only counted.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::{Path, PathBuf};

use aletheia_egregore::{
    GraphRecord, TemporalMetadata,
    ir::Graph,
    query::{
        NEAR_CLONE_FAMILIES_DISCLAIMER, NEAR_CLONES_DISCLAIMER, NearCloneFamilies, NearClones,
        NearClonesError, NearClonesOptions, RepositoryIndex, near_clone_families, near_clone_pairs,
    },
};
use assert_cmd::Command;

const ORIG: &str = r"pub fn total(items: &[u32], limit: u32) -> u32 {
    let mut sum = 0;
    let mut skipped = 0;
    for item in items {
        if *item > limit {
            skipped += 1;
            continue;
        }
        if *item % 2 == 0 {
            sum += item * 2;
        } else {
            sum += item + 7;
        }
    }
    if skipped > items.len() / 2 {
        sum = sum.saturating_sub(skipped as u32);
    }
    while sum > 1000 {
        sum -= 100;
    }
    sum
}
";

const EDITED: &str = r"pub fn total_edited(items: &[u32], limit: u32) -> u32 {
    let mut sum = 0;
    let mut skipped = 0;
    for item in items {
        if *item > limit {
            skipped += 1;
            continue;
        }
        if *item % 2 == 0 {
            sum += item * 2;
        } else {
            sum += item + 7;
        }
    }
    if skipped > items.len() / 2 {
        sum = sum.saturating_sub(skipped as u32);
    }
    while sum > 1000 {
        sum -= 100;
    }
    dbg!(sum);
    sum
}
";

const RENAMED: &str = r"pub fn sum_all(values: &[u32], cap: u32) -> u32 {
    let mut acc = 0;
    let mut dropped = 0;
    for value in values {
        if *value > cap {
            dropped += 1;
            continue;
        }
        if *value % 2 == 0 {
            acc += value * 3;
        } else {
            acc += value + 9;
        }
    }
    if dropped > values.len() / 2 {
        acc = acc.saturating_sub(dropped as u32);
    }
    while acc > 1000 {
        acc -= 100;
    }
    acc
}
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
        "[package]\nname = \"ncfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub mod orig;\npub mod edited;\npub mod renamed;\npub mod exact;\npub mod other;\n",
    )
    .unwrap();
    std::fs::write(root.join("src/orig.rs"), ORIG).unwrap();
    std::fs::write(root.join("src/edited.rs"), EDITED).unwrap();
    std::fs::write(root.join("src/renamed.rs"), RENAMED).unwrap();
    std::fs::write(root.join("src/exact.rs"), ORIG).unwrap();
    std::fs::write(root.join("src/other.rs"), OTHER).unwrap();
    // A copy outside `src/`, for the `--under` test.
    std::fs::write(root.join("tests/copy.rs"), EDITED).unwrap();
    dir
}

fn scan(root: &Path) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-11T00:00:00Z",
        Some("nc-real"),
    )
    .expect("scan")
    .into_records()
}

fn run(records: &[GraphRecord], options: &NearClonesOptions<'_>) -> NearClones {
    let index = RepositoryIndex::build(records);
    near_clone_pairs(records, &index, options).expect("answer")
}

fn names(answer: &NearClones) -> Vec<(String, String)> {
    answer
        .pairs
        .iter()
        .map(|p| {
            (
                format!("{}:{}", p.a.repo_relative_path, p.a.qualified_name),
                format!("{}:{}", p.b.repo_relative_path, p.b.qualified_name),
            )
        })
        .collect()
}

fn has_pair(answer: &NearClones, x: &str, y: &str) -> bool {
    names(answer).iter().any(|(a, b)| {
        (a.starts_with(x) && b.starts_with(y)) || (a.starts_with(y) && b.starts_with(x))
    })
}

fn src_only<'a>() -> NearClonesOptions<'a> {
    NearClonesOptions {
        under: Some("src"),
        ..NearClonesOptions::default()
    }
}

#[test]
fn edited_copy_pairs_with_original_and_exact_copy_is_only_counted() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let answer = run(&records, &src_only());

    assert_eq!(answer.disclaimer, NEAR_CLONES_DISCLAIMER);
    assert_eq!(answer.token_mode, "verbatim");
    assert_eq!(answer.shingle_width, 5);
    assert!(
        has_pair(&answer, "src/orig.rs", "src/edited.rs"),
        "{answer:#?}"
    );
    assert!(
        has_pair(&answer, "src/exact.rs", "src/edited.rs"),
        "{answer:#?}"
    );
    // orig.rs and exact.rs hold byte-identical bodies: counted, never listed.
    assert!(!has_pair(&answer, "src/orig.rs", "src/exact.rs"));
    assert_eq!(answer.exact_pairs_excluded, 1);
    // The unrelated function pairs with nothing.
    assert!(
        names(&answer)
            .iter()
            .all(|(a, b)| !a.contains("unrelated") && !b.contains("unrelated"))
    );
    // `tiny` is below the 40-token floor.
    assert_eq!(answer.skipped_small_symbol_count, 1);
    // orig, edited, renamed, exact, unrelated.
    assert_eq!(answer.compared_symbol_count, 5);
    let top = &answer.pairs[0];
    assert_eq!(top.rank, 1);
    assert!(top.a.record_id < top.b.record_id, "a holds the lower ID");
    assert!(top.similarity_basis_points >= 8000 && top.similarity_basis_points < 10_000);
    assert_eq!(
        u64::from(top.similarity_basis_points),
        (top.shared_shingles * 10_000 / top.union_shingles) as u64
    );
    assert!(top.a.token_count >= 40 && top.b.token_count >= 40);
}

#[test]
fn renamed_copy_needs_rename_insensitive_mode() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let verbatim = run(&records, &src_only());
    assert!(
        !has_pair(&verbatim, "src/orig.rs", "src/renamed.rs"),
        "renaming every local breaks most verbatim shingles: {verbatim:#?}"
    );

    let renamed = run(
        &records,
        &NearClonesOptions {
            rename_insensitive: true,
            ..src_only()
        },
    );
    assert_eq!(renamed.token_mode, "rename_insensitive");
    let pair = renamed
        .pairs
        .iter()
        .find(|p| {
            let paths = [
                p.a.repo_relative_path.as_str(),
                p.b.repo_relative_path.as_str(),
            ];
            paths.contains(&"src/orig.rs") && paths.contains(&"src/renamed.rs")
        })
        .expect("renamed copy found");
    assert_eq!(pair.similarity_basis_points, 10_000, "{pair:#?}");
    assert_eq!(pair.shared_shingles, pair.union_shingles);
}

#[test]
fn under_and_threshold_scope_the_answer() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let everywhere = run(&records, &NearClonesOptions::default());
    assert!(has_pair(&everywhere, "src/orig.rs", "tests/copy.rs"));
    assert!(!has_pair(&everywhere, "src/edited.rs", "tests/copy.rs"));
    // tests/copy.rs is byte-identical to src/edited.rs.
    assert_eq!(everywhere.exact_pairs_excluded, 2);
    let src = run(&records, &src_only());
    assert!(
        src.pairs
            .iter()
            .all(|p| p.a.repo_relative_path.starts_with("src/")
                && p.b.repo_relative_path.starts_with("src/"))
    );

    let strict = run(
        &records,
        &NearClonesOptions {
            min_similarity_percent: 100,
            ..src_only()
        },
    );
    assert_eq!(strict.total_pair_count, 0);
    assert_eq!(strict.empty_reason, Some("no_near_clone_pairs"));
    assert!(strict.pairs.is_empty());
}

#[test]
fn limit_truncates_after_ordering_and_says_so() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let full = run(&records, &NearClonesOptions::default());
    assert!(full.total_pair_count >= 2, "{full:#?}");
    let one = run(
        &records,
        &NearClonesOptions {
            limit: 1,
            ..NearClonesOptions::default()
        },
    );
    assert!(one.truncated);
    assert_eq!(one.returned_pair_count, 1);
    assert_eq!(one.total_pair_count, full.total_pair_count);
    assert_eq!(one.pairs[0], full.pairs[0]);
    // Ordering: similarity never rises down the list.
    for w in full.pairs.windows(2) {
        let (p, q) = (&w[0], &w[1]);
        assert!(
            p.shared_shingles * q.union_shingles >= q.shared_shingles * p.union_shingles,
            "{full:#?}"
        );
    }
}

#[test]
fn answer_is_independent_of_record_order() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let mut reversed = records.clone();
    reversed.reverse();
    let a = serde_json::to_string(&run(&records, &NearClonesOptions::default())).unwrap();
    let b = serde_json::to_string(&run(&reversed, &NearClonesOptions::default())).unwrap();
    assert_eq!(a, b);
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
fn tombstoned_symbol_drops_out() {
    let dir = fixture_repo();
    let mut records = scan(dir.path());
    let edited = symbol_id(&records, "src/edited.rs");
    records.push(GraphRecord::Tombstone {
        id: format!("tomb_{edited}"),
        schema_version: aletheia_egregore::SCHEMA_VERSION,
        deleted_id: edited,
        summary: "removed".to_owned(),
        producer: None,
    });
    let answer = run(&records, &src_only());
    assert!(!has_pair(&answer, "src/orig.rs", "src/edited.rs"));
    assert_eq!(answer.compared_symbol_count, 4);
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

/// One version speaks per ID, picked by valid time, never by slice position
/// (the embedded store returns versions in commit-SHA order).
#[test]
fn version_pick_is_by_valid_time_not_record_order() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let edited = symbol_id(&records, "src/edited.rs");
    let mut versions = Vec::new();
    for record in &records {
        if record.id() == edited {
            // Older version: the edited copy, still a near clone.
            versions.push(
                record
                    .clone()
                    .with_temporal(temporal("aaaa", "2026-01-01T00:00:00Z")),
            );
            // Newer version: the body was rewritten into something unrelated.
            let mut newer = record
                .clone()
                .with_temporal(temporal("bbbb", "2026-02-01T00:00:00Z"));
            if let GraphRecord::Node { summary, .. } = &mut newer {
                *summary = format!(
                    "Rust function ncfix::edited::total_edited\nSource:\n{}",
                    OTHER.replace("unrelated", "total_edited")
                );
            }
            versions.push(newer);
        }
    }
    let base: Vec<GraphRecord> = records
        .iter()
        .filter(|r| r.id() != edited)
        .cloned()
        .collect();
    for order in [versions.clone(), versions.iter().rev().cloned().collect()] {
        let mut slice = base.clone();
        slice.extend(order);
        let answer = run(&slice, &src_only());
        assert!(
            !has_pair(&answer, "src/orig.rs", "src/edited.rs"),
            "the newer, unrelated version must speak: {answer:#?}"
        );
    }
}

#[test]
fn no_rust_function_in_scope_is_typed_no_match() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let index = RepositoryIndex::build(&records);
    let err = near_clone_pairs(
        &records,
        &index,
        &NearClonesOptions {
            under: Some("docs"),
            ..NearClonesOptions::default()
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
        .args(["query", "near-clones", "--graph"])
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
fn cli_json_answer_is_one_line_and_byte_stable() {
    let dir = fixture_repo();
    let (_t, path) = write_graph(&scan(dir.path()));
    let (code, first) = cli(&path, &["--under", "src"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first.trim_end().lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(first.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["corpus_mode"], "single_snapshot");
    assert_eq!(v["exact_pairs_excluded"], 1);
    assert_eq!(v["pairs"][0]["rank"], 1);
    assert!(v["pairs"][0]["a"]["span"]["start_line"].is_number());
    // No body or token text leaks: the body's distinctive literal is absent.
    assert!(!first.contains("1000"), "no source text in the answer");
    let (_, second) = cli(&path, &["--under", "src"]);
    assert_eq!(first, second, "output must be byte-identical across runs");
}

#[test]
fn cli_text_format_and_rename_flag() {
    let dir = fixture_repo();
    let (_t, path) = write_graph(&scan(dir.path()));
    let (code, stdout) = cli(
        &path,
        &["--under", "src", "--rename-insensitive", "--format", "text"],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.starts_with("near-clones: "), "{stdout}");
    assert!(stdout.contains("rename_insensitive"), "{stdout}");
    assert!(stdout.contains("note: "), "disclaimer must be printed");
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with('#') && l.contains("src/renamed.rs") && l.contains("100.00%")),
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
        ["--min-similarity", "49"],
        ["--min-similarity", "101"],
        ["--min-tokens", "9"],
    ] {
        let (code, stdout) = cli(&path, &bad);
        assert_eq!(code, 1, "{bad:?}: {stdout}");
        assert!(stdout.contains("invalid_limit"), "{stdout}");
    }
    let (code, _) = cli(&path, &["--at-head", "--all-history"]);
    assert_eq!(code, 1);

    // Nothing qualifies: a well-formed empty answer, exit 0.
    let (code, stdout) = cli(&path, &["--min-similarity", "100", "--under", "src"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("no_near_clone_pairs"), "{stdout}");

    // Nothing in scope: typed no_match, exit 2.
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
        .args(["query", "near-clones", "--data-dir"])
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

// ---------------------------------------------------------------------------
// `--families`: connected components of the near-clone pairs.
// ---------------------------------------------------------------------------

fn families(records: &[GraphRecord], options: &NearClonesOptions<'_>) -> NearCloneFamilies {
    let index = RepositoryIndex::build(records);
    near_clone_families(records, &index, options).expect("answer")
}

fn family_paths(answer: &NearCloneFamilies, rank: usize) -> Vec<String> {
    answer.families[rank - 1]
        .members
        .iter()
        .map(|m| m.member.repo_relative_path.clone())
        .collect()
}

fn path_of(answer: &NearCloneFamilies, record_id: &str) -> String {
    answer
        .families
        .iter()
        .flat_map(|f| &f.members)
        .find(|m| m.member.record_id == record_id)
        .map(|m| m.member.repo_relative_path.clone())
        .expect("member")
}

#[test]
fn families_group_exact_and_edited_copies_and_flag_the_divergent_one() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let answer = families(&records, &src_only());

    assert_eq!(answer.disclaimer, NEAR_CLONE_FAMILIES_DISCLAIMER);
    assert_eq!(answer.grouping, "families");
    assert_eq!(answer.total_family_count, 1, "{answer:#?}");
    assert_eq!(answer.empty_reason, None);
    let mut paths = family_paths(&answer, 1);
    paths.sort();
    assert_eq!(paths, ["src/edited.rs", "src/exact.rs", "src/orig.rs"]);

    let family = &answer.families[0];
    assert_eq!(family.rank, 1);
    assert_eq!(family.member_count, 3);
    assert_eq!(family.file_count, 3);
    // orig.rs and exact.rs are byte-identical: two distinct bodies.
    assert_eq!(family.distinct_body_count, 2);
    assert_eq!(family.linked_pair_count, 3);
    assert_eq!(answer.linked_pair_count, 3);
    assert_eq!(answer.exact_pair_count, 1);
    assert_eq!(answer.family_member_count, 3);
    assert_eq!(family.max_similarity_basis_points, 10_000);
    assert!(family.min_similarity_basis_points >= 8_000);
    assert!(family.min_similarity_basis_points < 10_000);

    // Members in record-ID order, with mean similarity in [min, max].
    for w in family.members.windows(2) {
        assert!(w[0].member.record_id < w[1].member.record_id);
    }
    for m in &family.members {
        assert!(m.mean_similarity_basis_points >= family.min_similarity_basis_points);
        assert!(m.mean_similarity_basis_points <= family.max_similarity_basis_points);
    }

    // The edited copy is the one least like its siblings.
    let divergent = family
        .most_divergent_record_id
        .as_deref()
        .expect("three members name a divergent one");
    assert_eq!(path_of(&answer, divergent), "src/edited.rs");

    // duplicate_tokens = total - largest member.
    let largest = family
        .members
        .iter()
        .map(|m| m.member.token_count)
        .max()
        .unwrap();
    assert_eq!(
        family.total_tokens,
        family
            .members
            .iter()
            .map(|m| m.member.token_count)
            .sum::<usize>()
    );
    assert_eq!(family.duplicate_tokens, family.total_tokens - largest);
}

#[test]
fn families_with_rename_insensitive_absorb_the_renamed_copy() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let answer = families(
        &records,
        &NearClonesOptions {
            rename_insensitive: true,
            ..src_only()
        },
    );
    assert_eq!(answer.token_mode, "rename_insensitive");
    assert_eq!(answer.total_family_count, 1, "{answer:#?}");
    let mut paths = family_paths(&answer, 1);
    paths.sort();
    assert_eq!(
        paths,
        [
            "src/edited.rs",
            "src/exact.rs",
            "src/orig.rs",
            "src/renamed.rs"
        ]
    );
    // The unrelated function joins no family.
    assert!(
        answer
            .families
            .iter()
            .flat_map(|f| &f.members)
            .all(|m| !m.member.qualified_name.contains("unrelated"))
    );
}

#[test]
fn two_member_family_names_no_divergent_member() {
    let dir = fixture_repo();
    let mut records = scan(dir.path());
    let exact = symbol_id(&records, "src/exact.rs");
    records.push(GraphRecord::Tombstone {
        id: format!("tomb_{exact}"),
        schema_version: aletheia_egregore::SCHEMA_VERSION,
        deleted_id: exact,
        summary: "removed".to_owned(),
        producer: None,
    });
    let answer = families(&records, &src_only());
    assert_eq!(answer.total_family_count, 1, "{answer:#?}");
    let family = &answer.families[0];
    assert_eq!(family.member_count, 2);
    assert_eq!(family.most_divergent_record_id, None);
    assert_eq!(
        family.min_similarity_basis_points,
        family.max_similarity_basis_points
    );
    assert_eq!(answer.exact_pair_count, 0);
}

#[test]
fn families_empty_answer_and_limit_are_explicit() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    // At 100% only the byte-identical orig/exact pair (and edited/tests copy
    // when unscoped) qualify: exact copies are family members here.
    let strict = families(
        &records,
        &NearClonesOptions {
            min_similarity_percent: 100,
            ..NearClonesOptions::default()
        },
    );
    assert_eq!(strict.total_family_count, 2, "{strict:#?}");
    assert!(strict.families.iter().all(|f| f.distinct_body_count == 1));
    assert_eq!(strict.exact_pair_count, strict.linked_pair_count);

    let one = families(
        &records,
        &NearClonesOptions {
            min_similarity_percent: 100,
            limit: 1,
            ..NearClonesOptions::default()
        },
    );
    assert!(one.truncated);
    assert_eq!(one.returned_family_count, 1);
    assert_eq!(one.total_family_count, 2);
    assert_eq!(one.families[0], strict.families[0]);

    // Only `unrelated` in scope: nothing to link, a well-formed empty answer.
    let lonely = families(
        &records,
        &NearClonesOptions {
            under: Some("src/other.rs"),
            ..NearClonesOptions::default()
        },
    );
    assert_eq!(lonely.total_family_count, 0);
    assert_eq!(lonely.empty_reason, Some("no_near_clone_families"));
    assert!(lonely.families.is_empty());
}

#[test]
fn families_are_independent_of_record_order() {
    let dir = fixture_repo();
    let records = scan(dir.path());
    let mut reversed = records.clone();
    reversed.reverse();
    let options = NearClonesOptions {
        rename_insensitive: true,
        ..NearClonesOptions::default()
    };
    let a = serde_json::to_string(&families(&records, &options)).unwrap();
    let b = serde_json::to_string(&families(&reversed, &options)).unwrap();
    assert_eq!(a, b);
}

#[test]
fn cli_families_json_and_text() {
    let dir = fixture_repo();
    let (_t, path) = write_graph(&scan(dir.path()));
    let (code, first) = cli(&path, &["--families", "--rename-insensitive"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first.trim_end().lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(first.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["grouping"], "families");
    assert_eq!(v["corpus_mode"], "single_snapshot");
    assert!(
        v.get("pairs").is_none(),
        "families mode lists families only"
    );
    assert_eq!(v["families"][0]["rank"], 1);
    // orig, edited, renamed, exact and tests/copy.rs.
    assert_eq!(v["families"][0]["member_count"], 5);
    assert!(v["families"][0]["members"][0]["span"]["start_line"].is_number());
    // No body or token text leaks (`10000` basis points would match a bare
    // `1000`, so probe body-only identifiers instead).
    assert!(
        !first.contains("saturating_sub") && !first.contains("dropped"),
        "no source text in the answer"
    );
    let (_, second) = cli(&path, &["--families", "--rename-insensitive"]);
    assert_eq!(first, second, "output must be byte-identical across runs");

    let (code, text) = cli(&path, &["--families", "--format", "text"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.starts_with("near-clone families: "), "{text}");
    assert!(text.contains("note: "), "disclaimer must be printed");
    assert!(
        text.lines()
            .any(|l| l.starts_with("#1 ") && l.contains("duplicate tokens")),
        "{text}"
    );
    assert!(text.contains("(most divergent)"), "{text}");

    let (code, empty) = cli(&path, &["--families", "--under", "src/other.rs"]);
    assert_eq!(code, 0, "{empty}");
    assert!(empty.contains("no_near_clone_families"), "{empty}");
    let (code, _) = cli(&path, &["--families", "--under", "docs"]);
    assert_eq!(code, 2);
    let (code, _) = cli(&path, &["--families", "--limit", "0"]);
    assert_eq!(code, 1);
}
