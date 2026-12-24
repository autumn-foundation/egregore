//! Tests for `eg query panic-reach`: which public entry points can reach a
//! production panic, and through which call chain.
//!
//! The fixture crate is scanned with the real extractor:
//!
//! - `api::read_number` calls `inner::helper`, which unwraps (hop 1).
//! - `api::deep` calls `inner::middle`, which has a `panic!` and calls
//!   `helper` (2 sites, nearest at hop 1).
//! - `api::direct` expects in its own body (hop 0).
//! - `api::safe` reaches nothing (clean).
//! - `api::Gate::open` is a `pub` method of a public type calling a `todo!`
//!   stub; `Gate::hidden` is private and never an entry point.
//! - `inner::orphan` unwraps but no public entry point calls it (unreached).
//! - A `#[cfg(test)]` unwrap never counts.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        PANIC_REACH_DISCLAIMER, PanicReachError, PanicReachOptions, PanicReachReport,
        RepositoryIndex, panic_reach,
    },
};
use assert_cmd::Command;

const LIB: &str = "pub mod api;\nmod inner;\n";

const API: &str = r#"pub fn read_number(s: &str) -> u32 {
    crate::inner::helper(s)
}

pub fn deep(s: &str) -> u32 {
    crate::inner::middle(s)
}

pub fn direct(v: Option<u32>) -> u32 {
    v.expect("value")
}

pub fn safe(x: u32) -> u32 {
    x + 1
}

pub struct Gate;

impl Gate {
    pub fn open(&self) -> u32 {
        crate::inner::stub()
    }

    fn hidden(&self) -> u32 {
        crate::inner::orphan()
    }
}
"#;

const INNER: &str = r#"pub(crate) fn helper(s: &str) -> u32 {
    s.trim().len().checked_sub(0).unwrap() as u32
}

pub(crate) fn middle(s: &str) -> u32 {
    if s.is_empty() {
        panic!("empty input");
    }
    helper(s)
}

pub(crate) fn stub() -> u32 {
    todo!()
}

pub(crate) fn orphan() -> u32 {
    Some(3).unwrap()
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        Some(1).unwrap();
    }
}
"#;

fn fixture_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"pfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for (path, body) in files {
        std::fs::write(root.join(path), body).unwrap();
    }
    dir
}

fn default_fixture() -> tempfile::TempDir {
    fixture_repo(&[
        ("src/lib.rs", LIB),
        ("src/api.rs", API),
        ("src/inner.rs", INNER),
    ])
}

fn scan(root: &Path) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-15T00:00:00Z",
        Some("panic-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn run(records: &[GraphRecord], options: &PanicReachOptions<'_>) -> PanicReachReport {
    let index = RepositoryIndex::build(records);
    panic_reach(records, &index, options).expect("answer")
}

fn names(report: &PanicReachReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|r| {
            r.symbol_name
                .rsplit("::")
                .take(2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("::")
        })
        .collect()
}

#[test]
fn ranks_entry_points_by_reachable_production_sites() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(&records, &PanicReachOptions::default());

    assert_eq!(report.disclaimer, PANIC_REACH_DISCLAIMER);
    assert_eq!(report.corpus_mode, "head_anchored");
    // deep: panic! + unwrap (2). Then one site each, nearest hop ascending:
    // direct (hop 0), then read_number and Gate::open (hop 1) by path/name.
    assert_eq!(
        names(&report),
        ["api::deep", "api::direct", "Gate::open", "api::read_number"],
        "{report:#?}"
    );
    let deep = &report.rows[0];
    assert_eq!(deep.rank, 1);
    assert_eq!(deep.reachable_site_count, 2);
    assert_eq!(deep.panicking_symbol_count, 2);
    assert_eq!(deep.direct_site_count, 0);
    assert_eq!(deep.nearest_hop, 1);
    assert_eq!(deep.nearest_site.category, "panic");
    assert_eq!(deep.categories.get("panic"), Some(&1));
    assert_eq!(deep.categories.get("unwrap"), Some(&1));
    assert_eq!(deep.path_resolution, "resolved");
    assert_eq!(deep.entry_basis, "public_fn");
    assert!(!deep.depth_capped);
    let chain: Vec<&str> = deep
        .witness
        .iter()
        .map(|s| s.symbol_name.rsplit("::").next().unwrap_or_default())
        .collect();
    assert_eq!(chain, ["deep", "middle"]);
    assert!(deep.witness[0].via_edge_record_id.is_none());
    assert!(deep.witness[1].via_edge_record_id.is_some());

    let direct = &report.rows[1];
    assert_eq!(direct.nearest_hop, 0);
    assert_eq!(direct.direct_site_count, 1);
    assert_eq!(direct.nearest_site.category, "expect");
    assert_eq!(direct.witness.len(), 1);

    let open = &report.rows[2];
    assert_eq!(open.entry_basis, "public_method");
    assert_eq!(open.nearest_site.category, "stub");
    assert!(open.api_path.ends_with("Gate::open"), "{}", open.api_path);
}

#[test]
fn counts_clean_unreached_and_test_sites_honestly() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(&records, &PanicReachOptions::default());

    // read_number, deep, direct, safe, Gate::open; Gate::hidden is private.
    assert_eq!(report.entry_point_count, 5);
    assert_eq!(report.exposed_entry_point_count, 4);
    assert_eq!(report.clean_entry_point_count, 1);
    // helper unwrap, middle panic!, direct expect, stub todo!, orphan unwrap;
    // the #[cfg(test)] unwrap never counts.
    assert_eq!(report.site_count, 5);
    assert_eq!(
        report.unreached_site_count, 1,
        "orphan is only called privately"
    );
    assert!(!report.truncated);
}

#[test]
fn max_depth_bounds_the_walk_and_flags_capped_rows() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(
        &records,
        &PanicReachOptions {
            max_depth: 0,
            ..PanicReachOptions::default()
        },
    );
    assert_eq!(names(&report), ["api::direct"]);
    let report = run(
        &records,
        &PanicReachOptions {
            max_depth: 1,
            ..PanicReachOptions::default()
        },
    );
    let deep = report
        .rows
        .iter()
        .find(|r| r.symbol_name.ends_with("::deep"))
        .expect("deep row");
    assert_eq!(deep.reachable_site_count, 1, "helper sits at hop 2");
    assert!(deep.depth_capped);
}

#[test]
fn limit_truncates_with_a_signal() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(
        &records,
        &PanicReachOptions {
            limit: 2,
            ..PanicReachOptions::default()
        },
    );
    assert_eq!(report.rows.len(), 2);
    assert_eq!(report.returned_row_count, 2);
    assert_eq!(report.exposed_entry_point_count, 4);
    assert!(report.truncated);
}

#[test]
fn answer_is_independent_of_record_order() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let forward = run(&records, &PanicReachOptions::default());
    let mut reversed = records;
    reversed.reverse();
    let backward = run(&reversed, &PanicReachOptions::default());
    assert_eq!(
        serde_json::to_string(&forward).unwrap(),
        serde_json::to_string(&backward).unwrap()
    );
}

#[test]
fn typed_absences_are_distinct() {
    let index_of = |records: &[GraphRecord]| RepositoryIndex::build(records);

    let no_sites = fixture_repo(&[("src/lib.rs", "pub fn ok() -> u8 { 1 }\n")]);
    let records = scan(no_sites.path());
    assert_eq!(
        panic_reach(&records, &index_of(&records), &PanicReachOptions::default()),
        Err(PanicReachError::NoPanicSites)
    );

    let no_entries = fixture_repo(&[("src/lib.rs", "fn hidden() -> u8 { Some(1).unwrap() }\n")]);
    let records = scan(no_entries.path());
    assert_eq!(
        panic_reach(&records, &index_of(&records), &PanicReachOptions::default()),
        Err(PanicReachError::NoEntryPoints)
    );

    let unreached = fixture_repo(&[(
        "src/lib.rs",
        "pub fn ok() -> u8 { 1 }\nfn hidden() -> u8 { Some(1).unwrap() }\n",
    )]);
    let records = scan(unreached.path());
    assert_eq!(
        panic_reach(&records, &index_of(&records), &PanicReachOptions::default()),
        Err(PanicReachError::NoMatch { max_depth: 6 })
    );
}

#[test]
fn cli_json_is_byte_identical_and_exit_codes_hold() {
    let dir = default_fixture();
    let graph = dir.path().join("graph.jsonl");
    Command::cargo_bin("eg")
        .unwrap()
        .args(["scan"])
        .arg(dir.path())
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let first = Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "panic-reach", "--graph"])
        .arg(&graph)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let second = Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "panic-reach", "--graph"])
        .arg(&graph)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(first, second);
    let json: serde_json::Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["result"]["rows"].as_array().map(Vec::len), Some(4));

    let text = Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "panic-reach", "--format", "text", "--graph"])
        .arg(&graph)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("via "), "{text}");
    assert!(text.contains("Leads, not proof"), "{text}");

    Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "panic-reach", "--limit", "0", "--graph"])
        .arg(&graph)
        .assert()
        .code(1);
    Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "panic-reach", "--max-depth", "33", "--graph"])
        .arg(&graph)
        .assert()
        .code(1);

    let clean = fixture_repo(&[("src/lib.rs", "pub fn ok() -> u8 { 1 }\n")]);
    let clean_graph = clean.path().join("graph.jsonl");
    Command::cargo_bin("eg")
        .unwrap()
        .args(["scan"])
        .arg(clean.path())
        .arg("--out")
        .arg(&clean_graph)
        .assert()
        .success();
    let out = Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "panic-reach", "--graph"])
        .arg(&clean_graph)
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["error"]["code"], "no_panic_sites");
}

#[test]
fn ambiguous_edges_are_walked_only_on_request_and_disclosed() {
    // A bare `dupe()` matches two in-repo definitions: an ambiguous edge to
    // each. Only one of them panics.
    let dir = fixture_repo(&[
        ("src/lib.rs", "pub mod beta;\nmod alpha;\nmod delta;\n"),
        (
            "src/alpha.rs",
            "pub fn dupe() -> u8 {\n    Some(1).unwrap()\n}\n",
        ),
        ("src/delta.rs", "pub fn dupe() -> u8 {\n    2\n}\n"),
        (
            "src/beta.rs",
            "pub fn calls_dupe() -> u8 {\n    dupe()\n}\n",
        ),
    ]);
    let records = scan(dir.path());
    let index = RepositoryIndex::build(&records);
    assert_eq!(
        panic_reach(&records, &index, &PanicReachOptions::default()),
        Err(PanicReachError::NoMatch { max_depth: 6 }),
        "resolved-only walk never follows an ambiguous edge"
    );
    let report = run(
        &records,
        &PanicReachOptions {
            include_ambiguous: true,
            ..PanicReachOptions::default()
        },
    );
    assert_eq!(report.traversal, "outbound CALLS, resolved and ambiguous");
    assert_eq!(names(&report), ["beta::calls_dupe"]);
    let row = &report.rows[0];
    assert_eq!(row.path_resolution, "ambiguous");
    assert_eq!(row.witness[1].via_resolution, Some("ambiguous"));
    assert_eq!(row.reachable_site_count, 1);
}

fn git(repo: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .stdin(std::process::Stdio::null())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

#[test]
fn history_graphs_are_head_anchored() {
    // Commit one: `gone` unwraps. Commit two deletes it and adds `kept`.
    let dir = fixture_repo(&[(
        "src/lib.rs",
        "pub fn gone() -> u8 {\n    Some(1).unwrap()\n}\n",
    )]);
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "nova@example.invalid"]);
    git(root, &["config", "user.name", "Nova"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "one"]);
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn kept(v: Option<u8>) -> u8 {\n    v.expect(\"kept\")\n}\n",
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "two"]);
    let out = tempfile::tempdir().expect("tempdir");
    let history = out.path().join("history.jsonl");
    Command::cargo_bin("eg")
        .unwrap()
        .arg("scan-history")
        .arg(root)
        .arg("--out")
        .arg(&history)
        .assert()
        .success();
    let stdout = Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "panic-reach", "--graph"])
        .arg(&history)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    let rows = json["result"]["rows"].as_array().expect("rows");
    let names: Vec<&str> = rows
        .iter()
        .filter_map(|r| r["symbol_name"].as_str())
        .collect();
    assert_eq!(names, ["kept"], "{json}");
    assert_eq!(json["result"]["site_count"], 1);
    assert_eq!(rows[0]["nearest_site"]["category"], "expect");
}

fn history_graph(root: &Path, commits: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "nova@example.invalid"]);
    git(root, &["config", "user.name", "Nova"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    for (n, lib) in commits.iter().enumerate() {
        std::fs::write(root.join("src/lib.rs"), lib).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", &format!("c{n}")]);
    }
    let out = tempfile::tempdir().expect("tempdir");
    let history = out.path().join("history.jsonl");
    Command::cargo_bin("eg")
        .unwrap()
        .arg("scan-history")
        .arg(root)
        .arg("--out")
        .arg(&history)
        .assert()
        .success();
    (out, history)
}

/// Reads a `scan-history` file the way the CLI does: delta-encoded history
/// is materialized into full per-commit records.
fn load(path: &Path) -> Vec<GraphRecord> {
    let raw = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).expect("record"))
        .collect();
    aletheia_egregore::history_delta::materialize_in_file_order(raw)
}

#[test]
fn a_site_id_that_moves_between_functions_is_attributed_at_head() {
    // The first unwrap of the file keeps its stable ID (file, category,
    // ordinal) when it moves from `later` to `early`; the HEAD version wins.
    let dir = fixture_repo(&[("src/lib.rs", "")]);
    let (_out, history) = history_graph(
        dir.path(),
        &[
            "pub fn early() -> u8 {\n    1\n}\n\npub fn later() -> u8 {\n    Some(1).unwrap()\n}\n",
            "pub fn early() -> u8 {\n    Some(1).unwrap()\n}\n\npub fn later() -> u8 {\n    1\n}\n",
        ],
    );
    let records = load(&history);
    let report = run(&records, &PanicReachOptions::default());
    assert_eq!(names(&report), ["early"], "{report:#?}");
    assert_eq!(report.site_count, 1);
    let span = report.rows[0].nearest_site.span.expect("span");
    assert_eq!(span.start_line, 2, "the HEAD span, not the first commit's");
}

#[test]
fn binary_crate_methods_never_count_as_library_entry_points() {
    // `src/bin/tool.rs` declares its own `Gate` at its crate root, which
    // shares the library root's empty module path.
    let dir = fixture_repo(&[(
        "src/lib.rs",
        "pub struct Gate;\n\nimpl Gate {\n    pub fn open(&self) -> u8 {\n        1\n    }\n}\n",
    )]);
    std::fs::create_dir_all(dir.path().join("src/bin")).unwrap();
    std::fs::write(
        dir.path().join("src/bin/tool.rs"),
        "struct Gate;\n\nimpl Gate {\n    pub fn boom(&self) -> u8 {\n        Some(1).unwrap()\n    }\n}\n\nfn main() {\n    Gate.boom();\n}\n",
    )
    .unwrap();
    let records = scan(dir.path());
    let index = RepositoryIndex::build(&records);
    let answer = panic_reach(&records, &index, &PanicReachOptions::default());
    assert_eq!(answer, Err(PanicReachError::NoMatch { max_depth: 6 }));
}

#[test]
fn test_role_public_helpers_are_not_entry_points() {
    let dir = fixture_repo(&[(
        "src/lib.rs",
        "pub fn ok() -> u8 {\n    1\n}\n\nfn boom() -> u8 {\n    Some(1).unwrap()\n}\n\n#[cfg(test)]\npub mod helpers {\n    pub fn h() -> u8 {\n        crate::boom()\n    }\n}\n",
    )]);
    let records = scan(dir.path());
    let index = RepositoryIndex::build(&records);
    let answer = panic_reach(&records, &index, &PanicReachOptions::default());
    assert_eq!(answer, Err(PanicReachError::NoMatch { max_depth: 6 }));
}

#[test]
fn an_older_edge_written_after_the_head_edge_does_not_hide_the_call() {
    // The call `entry -> helper` exists at both commits under one stable edge
    // ID. History files are not in commit order, so move the first commit's
    // copy after the HEAD copy: the HEAD edge must still be walked.
    let dir = fixture_repo(&[("src/lib.rs", "")]);
    let (_out, history) = history_graph(
        dir.path(),
        &[
            "pub fn entry() -> u8 {\n    helper()\n}\n\nfn helper() -> u8 {\n    Some(1).unwrap()\n}\n",
            "pub fn entry() -> u8 {\n    helper() + 1\n}\n\nfn helper() -> u8 {\n    Some(1).unwrap()\n}\n",
        ],
    );
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .output()
        .expect("git");
    let first = String::from_utf8(output.stdout).unwrap().trim().to_owned();
    let is_old_call = |r: &GraphRecord| {
        matches!(
            r,
            GraphRecord::Edge { label: aletheia_egregore::EdgeLabel::Calls, temporal: Some(t), .. }
                if t.git_commit == first
        )
    };
    let records = load(&history);
    assert!(
        records.iter().any(is_old_call),
        "fixture has a first-commit call"
    );
    let (old, mut reordered): (Vec<_>, Vec<_>) = records.into_iter().partition(is_old_call);
    reordered.extend(old);
    let report = run(&reordered, &PanicReachOptions::default());
    assert_eq!(names(&report), ["entry"], "{report:#?}");
    assert_eq!(report.rows[0].nearest_hop, 1);
}

#[test]
fn methods_of_generic_public_types_are_entry_points() {
    // The extractor names these methods `impl<T> Gate<T>::open`; the owner
    // must still resolve to the public `Gate`.
    let dir = fixture_repo(&[
        ("src/lib.rs", "pub mod api;\n"),
        (
            "src/api.rs",
            "pub struct Gate<T>(pub T);\n\nimpl<T: Clone> Gate<T> {\n    pub fn open(&self) -> u8 {\n        panic!(\"boom\")\n    }\n}\n",
        ),
    ]);
    let records = scan(dir.path());
    let report = run(&records, &PanicReachOptions::default());
    assert_eq!(report.entry_point_count, 1);
    let row = &report.rows[0];
    assert_eq!(row.entry_basis, "public_method");
    assert_eq!(row.api_path, "api::Gate::open");
    assert_eq!(row.nearest_site.category, "panic");
}

/// `api_path`s of the `public_method` rows, sorted.
fn method_paths(files: &[(&str, &str)]) -> Vec<String> {
    let dir = fixture_repo(&[]);
    for (path, body) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let records = scan(dir.path());
    let index = RepositoryIndex::build(&records);
    let mut paths: Vec<String> = match panic_reach(&records, &index, &PanicReachOptions::default())
    {
        Ok(report) => report
            .rows
            .into_iter()
            .filter(|row| row.entry_basis == "public_method")
            .map(|row| row.api_path)
            .collect(),
        Err(PanicReachError::NoEntryPoints) => Vec::new(),
        Err(other) => panic!("unexpected absence: {other}"),
    };
    paths.sort();
    paths
}

#[test]
fn methods_of_a_qualified_impl_self_type_are_entry_points() {
    // Issue #619: the owner keeps the path as written (`crate::Gate`), but the
    // public type is keyed `Gate`.
    let paths = method_paths(&[(
        "src/lib.rs",
        "pub struct Gate;\npub struct Wide<T>(T);\n\
         impl crate::Gate { pub fn open(&self) { panic!() } }\n\
         impl self::Wide<u8> { pub fn narrow(&self) { panic!() } }\n\
         impl<F: Fn() -> u8> crate::Wide<F> where F: Clone { pub fn call(&self) { panic!() } }\n",
    )]);
    assert_eq!(paths, ["Gate::open", "Wide::call", "Wide::narrow"]);
}

#[test]
fn methods_of_an_impl_in_another_module_are_entry_points() {
    // Issue #619: these owners carry the impl module's prefix (`api::ext::…`),
    // not the type's declaring path.
    let paths = method_paths(&[
        ("src/lib.rs", "pub mod api;\n"),
        (
            "src/api/mod.rs",
            "mod ext;\nmod globbed;\nmod used;\npub struct Gate;\npub struct Wide<T>(T);\npub struct Tall<T>(T);\n",
        ),
        (
            "src/api/ext.rs",
            "impl super::Gate { pub fn open(&self) { panic!() } }\n\
             impl<T> super::Wide<T> { pub fn generic(&self) { panic!() } }\n\
             impl super::Wide<u8> { pub fn concrete(&self) { panic!() } }\n",
        ),
        (
            "src/api/globbed.rs",
            "use super::*;\nimpl<T> Tall<T> { pub fn globbed(&self) { panic!() } }\n",
        ),
        (
            "src/api/used.rs",
            "use super::{Gate, Tall as Alias};\nuse crate::api;\n\
             impl Gate { pub fn shut(&self) { panic!() } }\n\
             impl<T> Alias<T> { pub fn aliased(&self) { panic!() } }\n\
             impl<T> api::Wide<T> { pub fn through_module(&self) { panic!() } }\n",
        ),
    ]);
    assert_eq!(
        paths,
        [
            "api::Gate::open",
            "api::Gate::shut",
            "api::Tall::aliased",
            "api::Tall::globbed",
            "api::Wide::concrete",
            "api::Wide::generic",
            "api::Wide::through_module",
        ]
    );
}

#[test]
fn an_impl_through_a_reexported_path_reaches_the_reexported_type() {
    let paths = method_paths(&[
        (
            "src/lib.rs",
            "mod imp;\nmod ext;\npub use imp::Gate as Door;\n",
        ),
        ("src/imp.rs", "pub struct Gate;\n"),
        (
            "src/ext.rs",
            "impl crate::Door { pub fn a(&self) { panic!() } }\n\
             impl crate::imp::Gate { pub fn b(&self) { panic!() } }\n",
        ),
    ]);
    assert_eq!(paths, ["Door::a", "Door::b"]);
}

#[test]
fn a_same_named_private_type_never_lends_its_methods_to_the_public_one() {
    // Each impl names a private type; a public type shares only its leaf name
    // with it, or sits where a leaf-only match would look.
    let paths = method_paths(&[
        (
            "src/lib.rs",
            "pub mod api;\nmod hidden;\npub struct Wide<T>(T);\npub struct Gate;\n\
             impl<T> hidden::Wide<T> { pub fn at_root(&self) { panic!() } }\n",
        ),
        (
            "src/hidden.rs",
            "pub struct Wide<T>(T);\npub struct Gate;\n",
        ),
        (
            "src/api.rs",
            "use crate::hidden::Gate;\npub struct Wide<T>(T);\n\
             impl<T> crate::hidden::Wide<T> { pub fn qualified(&self) { panic!() } }\n\
             impl Gate { pub fn imported(&self) { panic!() } }\n",
        ),
    ]);
    assert_eq!(paths, Vec::<String>::new());
}

#[test]
fn a_cross_module_impl_is_read_at_head_only() {
    // The impl moves from the public type to a private one: the old
    // impl-to-type edge must not keep the method on the public type.
    let lib = |ty: &str| {
        format!(
            "pub struct Gate;\nstruct Inner;\npub fn go() {{ panic!() }}\n\
             mod ext {{ impl crate::{ty} {{ pub fn open(&self) {{ panic!() }} }} }}\n"
        )
    };
    let dir = fixture_repo(&[]);
    let (_out, history) = history_graph(dir.path(), &[&lib("Inner"), &lib("Gate")]);
    let report = run(&load(&history), &PanicReachOptions::default());
    assert_eq!(report.entry_point_count, 2, "{report:#?}");

    let dir = fixture_repo(&[]);
    let (_out, history) = history_graph(dir.path(), &[&lib("Gate"), &lib("Inner")]);
    let report = run(&load(&history), &PanicReachOptions::default());
    assert_eq!(report.entry_point_count, 1, "{report:#?}");
}

#[test]
fn a_function_local_import_binds_only_inside_that_function() {
    // The extractor hangs a block-local `use` on the file, so its scope has to
    // come from its span.
    let paths = method_paths(&[
        (
            "src/lib.rs",
            "mod hidden;\nmod ext;\npub struct Gate<T>(T);\npub struct Wide<T>(T);\n\
             impl<T> Gate<T> { pub fn open(&self) { panic!() } }\n\
             fn helper() { use crate::hidden::Gate; }\n",
        ),
        (
            "src/hidden.rs",
            "pub struct Gate<T>(T);\npub struct Wide<T>(T);\n",
        ),
        (
            "src/ext.rs",
            "use crate::Wide;\n\
             impl<T> Wide<T> { pub fn module_import(&self) { panic!() } }\n\
             fn local() {\n    use crate::hidden::Wide;\n    \
             impl<T> Wide<T> { pub fn local_import(&self) { panic!() } }\n}\n",
        ),
    ]);
    assert_eq!(paths, ["Gate::open", "Wide::module_import"]);
}

#[test]
fn a_type_that_is_public_in_one_cfg_only_keeps_its_methods() {
    // The extractor binds the impl to one of the two declarations; the type is
    // on the surface when either is public.
    let public = "#[cfg(feature = \"api\")]\npub struct Gate;\n";
    let private = "#[cfg(not(feature = \"api\"))]\nstruct Gate;\n";
    let body = "impl Gate { pub fn open(&self) { panic!() } }\n";
    for lib in [
        format!("{public}{private}{body}"),
        format!("{private}{public}{body}"),
    ] {
        assert_eq!(
            method_paths(&[("src/lib.rs", &lib)]),
            ["Gate::open"],
            "{lib}"
        );
    }
}

#[test]
fn a_private_type_of_the_binary_never_lends_methods_to_the_library() {
    let paths = method_paths(&[
        ("src/lib.rs", "pub struct Gate;\n"),
        (
            "src/main.rs",
            "struct Gate;\nimpl Gate { pub fn open(&self) { panic!() } }\nfn main() {}\n",
        ),
    ]);
    assert_eq!(paths, Vec::<String>::new());
}

#[test]
fn workspace_members_lend_methods_only_to_their_own_types() {
    // Issue #737: both members declare `Gate`, and only `a` exports it.
    let gate = "impl Gate { pub fn open(&self) -> u8 { Some(1).unwrap() } }\n";
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, decl) in [("a", "pub struct Gate;\n"), ("b", "struct Gate;\n")] {
        let root = dir.path().join("crates").join(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), format!("{decl}{gate}")).unwrap();
    }
    let records = scan(dir.path());
    let report = run(&records, &PanicReachOptions::default());
    let files: Vec<&str> = report
        .rows
        .iter()
        .map(|row| row.repo_relative_path.as_str())
        .collect();
    assert_eq!(files, ["crates/a/src/lib.rs"]);
}
