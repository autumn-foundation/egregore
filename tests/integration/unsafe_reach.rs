//! Tests for `eg query unsafe-reach`: which public entry points can reach
//! `unsafe` code, safe wrappers first, and through which call chain.
//!
//! The fixture crate is scanned with the real extractor:
//!
//! - `api::read_first` (safe) calls `raw::first`, which has an `unsafe`
//!   block (hop 1).
//! - `api::checked` (safe) has an `unsafe` block in its own body (hop 0).
//! - `api::raw_read` is itself `pub unsafe fn` with an inner block: an
//!   `unsafe_api` row, ranked after every safe wrapper.
//! - `api::Buf::peek` (safe `pub` method) calls `raw::deep` -> `raw::mid`
//!   (block, hop 2) -> `raw::raw_inner` (`unsafe fn`, hop 3).
//! - `api::plain` reaches nothing (clean).
//! - `unsafe impl Send for Handle` is counted, never walked.
//! - `raw::orphan` has a block no public entry point calls (unreached), and
//!   `Buf::hidden` is private, never an entry point.
//! - A `#[cfg(test)]` unsafe block never counts.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        RepositoryIndex, UNSAFE_REACH_DISCLAIMER, UnsafeReachError, UnsafeReachOptions,
        UnsafeReachReport, unsafe_reach,
    },
};
use assert_cmd::Command;

const LIB: &str = "pub mod api;\nmod raw;\n";

const API: &str = r"pub fn read_first(v: &[u8]) -> u8 {
    crate::raw::first(v)
}

pub fn checked(v: &[u8]) -> u8 {
    unsafe { *v.as_ptr() }
}

pub unsafe fn raw_read(p: *const u8) -> u8 {
    unsafe { *p }
}

pub fn plain(x: u8) -> u8 {
    x + 1
}

pub struct Buf;

impl Buf {
    pub fn peek(&self) -> u8 {
        crate::raw::deep()
    }

    fn hidden(&self) -> u8 {
        crate::raw::orphan()
    }
}

pub struct Handle(*const u8);

unsafe impl Send for Handle {}
";

const RAW: &str = r"pub(crate) fn first(v: &[u8]) -> u8 {
    unsafe { *v.get_unchecked(0) }
}

pub(crate) fn deep() -> u8 {
    mid()
}

fn mid() -> u8 {
    unsafe { raw_inner() }
}

unsafe fn raw_inner() -> u8 {
    7
}

pub(crate) fn orphan() -> u8 {
    unsafe { 3 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        unsafe {}
    }
}
";

fn fixture_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"ufix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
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
        ("src/raw.rs", RAW),
    ])
}

fn scan(root: &Path) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-16T00:00:00Z",
        Some("unsafe-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn run(records: &[GraphRecord], options: &UnsafeReachOptions<'_>) -> UnsafeReachReport {
    let index = RepositoryIndex::build(records);
    unsafe_reach(records, &index, options).expect("answer")
}

fn names(report: &UnsafeReachReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|r| {
            let mut tail: Vec<&str> = r.symbol_name.rsplit("::").take(2).collect();
            tail.reverse();
            tail.join("::")
        })
        .collect()
}

#[test]
fn ranks_safe_wrappers_first_by_reachable_unsafe_sites() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(&records, &UnsafeReachOptions::default());

    assert_eq!(report.disclaimer, UNSAFE_REACH_DISCLAIMER);
    assert_eq!(report.corpus_mode, "head_anchored");
    // Safe wrappers: peek (2 sites), then one site each by nearest hop:
    // checked (hop 0), read_first (hop 1). The unsafe API comes last even
    // though it reaches as many sites as peek.
    assert_eq!(
        names(&report),
        [
            "Buf::peek",
            "api::checked",
            "api::read_first",
            "api::raw_read"
        ],
        "{report:#?}"
    );
    let safeties: Vec<&str> = report.rows.iter().map(|r| r.entry_safety).collect();
    assert_eq!(
        safeties,
        ["safe_wrapper", "safe_wrapper", "safe_wrapper", "unsafe_api"]
    );

    let peek = &report.rows[0];
    assert_eq!(peek.rank, 1);
    assert_eq!(peek.entry_basis, "public_method");
    assert_eq!(peek.reachable_site_count, 2);
    assert_eq!(peek.unsafe_symbol_count, 2);
    assert_eq!(peek.direct_site_count, 0);
    assert_eq!(peek.nearest_hop, 2);
    assert_eq!(peek.nearest_site.category, "block");
    assert_eq!(peek.site_kinds.get("block"), Some(&1));
    assert_eq!(peek.site_kinds.get("fn"), Some(&1));
    assert_eq!(peek.path_resolution, "resolved");
    assert!(!peek.depth_capped);
    let chain: Vec<&str> = peek
        .witness
        .iter()
        .map(|s| s.symbol_name.rsplit("::").next().unwrap_or_default())
        .collect();
    assert_eq!(chain, ["peek", "deep", "mid"]);
    assert!(peek.witness[0].via_edge_record_id.is_none());
    assert!(peek.witness[2].via_edge_record_id.is_some());

    let checked = &report.rows[1];
    assert_eq!(checked.nearest_hop, 0);
    assert_eq!(checked.direct_site_count, 1);
    assert_eq!(checked.witness.len(), 1);

    let raw_read = &report.rows[3];
    assert_eq!(raw_read.direct_site_count, 2, "the unsafe fn and its block");
    assert_eq!(raw_read.nearest_hop, 0);
    assert_eq!(raw_read.nearest_site.category, "fn");
}

#[test]
fn counts_clean_unreached_impl_and_test_sites_honestly() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(&records, &UnsafeReachOptions::default());

    // read_first, checked, raw_read, plain, Buf::peek; Buf::hidden is private.
    assert_eq!(report.entry_point_count, 5);
    assert_eq!(report.exposed_entry_point_count, 4);
    assert_eq!(report.safe_wrapper_count, 3);
    assert_eq!(report.unsafe_api_count, 1);
    assert_eq!(report.clean_entry_point_count, 1);
    // checked, raw_read (fn + block), first, mid, raw_inner, orphan. The
    // cfg(test) block never counts; the unsafe impl is counted separately.
    assert_eq!(report.site_count, 7, "{report:#?}");
    assert_eq!(report.unreached_site_count, 1, "orphan's block");
    assert_eq!(report.unattributed_site_count, 0);
    assert_eq!(report.impl_site_count, 1);
}

#[test]
fn max_depth_bounds_the_walk_and_flags_capped_rows() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(
        &records,
        &UnsafeReachOptions {
            max_depth: 0,
            ..UnsafeReachOptions::default()
        },
    );
    assert_eq!(names(&report), ["api::checked", "api::raw_read"]);
    let report = run(
        &records,
        &UnsafeReachOptions {
            max_depth: 2,
            ..UnsafeReachOptions::default()
        },
    );
    let peek = report
        .rows
        .iter()
        .find(|r| r.symbol_name.ends_with("::peek"))
        .expect("peek row");
    assert_eq!(peek.reachable_site_count, 1, "raw_inner sits at hop 3");
    assert!(peek.depth_capped);
}

#[test]
fn limit_truncates_with_a_signal() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let report = run(
        &records,
        &UnsafeReachOptions {
            limit: 2,
            ..UnsafeReachOptions::default()
        },
    );
    assert_eq!(report.rows.len(), 2);
    assert_eq!(report.returned_row_count, 2);
    assert_eq!(report.exposed_entry_point_count, 4);
    assert_eq!(report.safe_wrapper_count, 3, "counts are pre-truncation");
    assert!(report.truncated);
}

#[test]
fn answer_is_independent_of_record_order() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let forward = run(&records, &UnsafeReachOptions::default());
    let mut reversed = records;
    reversed.reverse();
    let backward = run(&reversed, &UnsafeReachOptions::default());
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
        unsafe_reach(
            &records,
            &index_of(&records),
            &UnsafeReachOptions::default()
        ),
        Err(UnsafeReachError::NoUnsafeSites)
    );

    // An `unsafe impl` alone is not a walkable site.
    let impl_only = fixture_repo(&[(
        "src/lib.rs",
        "pub fn ok() -> u8 { 1 }\npub struct H(*const u8);\nunsafe impl Send for H {}\n",
    )]);
    let records = scan(impl_only.path());
    assert_eq!(
        unsafe_reach(
            &records,
            &index_of(&records),
            &UnsafeReachOptions::default()
        ),
        Err(UnsafeReachError::NoUnsafeSites)
    );

    let no_entries = fixture_repo(&[("src/lib.rs", "fn hidden() -> u8 { unsafe { 1 } }\n")]);
    let records = scan(no_entries.path());
    assert_eq!(
        unsafe_reach(
            &records,
            &index_of(&records),
            &UnsafeReachOptions::default()
        ),
        Err(UnsafeReachError::NoEntryPoints)
    );

    let unreached = fixture_repo(&[(
        "src/lib.rs",
        "pub fn ok() -> u8 { 1 }\nfn hidden() -> u8 { unsafe { 1 } }\n",
    )]);
    let records = scan(unreached.path());
    assert_eq!(
        unsafe_reach(
            &records,
            &index_of(&records),
            &UnsafeReachOptions::default()
        ),
        Err(UnsafeReachError::NoMatch { max_depth: 6 })
    );
}

#[test]
fn ambiguous_edges_are_walked_only_on_request_and_disclosed() {
    // A bare `dupe()` matches two in-repo definitions: an ambiguous edge to
    // each. Only one of them has unsafe code.
    let dir = fixture_repo(&[
        ("src/lib.rs", "pub mod beta;\nmod alpha;\nmod delta;\n"),
        (
            "src/alpha.rs",
            "pub fn dupe() -> u8 {\n    unsafe { 1 }\n}\n",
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
        unsafe_reach(&records, &index, &UnsafeReachOptions::default()),
        Err(UnsafeReachError::NoMatch { max_depth: 6 }),
        "resolved-only walk never follows an ambiguous edge"
    );
    let report = run(
        &records,
        &UnsafeReachOptions {
            include_ambiguous: true,
            ..UnsafeReachOptions::default()
        },
    );
    assert_eq!(report.traversal, "outbound CALLS, resolved and ambiguous");
    assert_eq!(names(&report), ["beta::calls_dupe"]);
    let row = &report.rows[0];
    assert_eq!(row.path_resolution, "ambiguous");
    assert_eq!(row.witness[1].via_resolution, Some("ambiguous"));
}

fn eg_scan(root: &Path, graph: &Path) {
    Command::cargo_bin("eg")
        .unwrap()
        .args(["scan"])
        .arg(root)
        .arg("--out")
        .arg(graph)
        .assert()
        .success();
}

fn eg_unsafe_reach(extra: &[&str], graph: &Path) -> assert_cmd::assert::Assert {
    Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "unsafe-reach"])
        .args(extra)
        .arg("--graph")
        .arg(graph)
        .assert()
}

#[test]
fn cli_json_is_byte_identical_and_exit_codes_hold() {
    let dir = default_fixture();
    let graph = dir.path().join("graph.jsonl");
    eg_scan(dir.path(), &graph);
    let first = eg_unsafe_reach(&[], &graph)
        .success()
        .get_output()
        .stdout
        .clone();
    let second = eg_unsafe_reach(&[], &graph)
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(first, second);
    let json: serde_json::Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["result"]["rows"].as_array().map(Vec::len), Some(4));
    assert_eq!(json["result"]["rows"][0]["entry_safety"], "safe_wrapper");

    let text = eg_unsafe_reach(&["--format", "text"], &graph)
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("[safe_wrapper public_method]"), "{text}");
    assert!(text.contains("=> unsafe block at"), "{text}");
    assert!(text.contains("Leads, not proof"), "{text}");

    eg_unsafe_reach(&["--limit", "0"], &graph).code(1);
    eg_unsafe_reach(&["--max-depth", "33"], &graph).code(1);

    let clean = fixture_repo(&[("src/lib.rs", "pub fn ok() -> u8 { 1 }\n")]);
    let clean_graph = clean.path().join("graph.jsonl");
    eg_scan(clean.path(), &clean_graph);
    let out = eg_unsafe_reach(&[], &clean_graph)
        .code(2)
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["error"]["code"], "no_unsafe_sites");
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
    // Commit one: `gone` has an unsafe block. Commit two deletes it and adds
    // `kept`, whose block is the same site ID (file, kind, ordinal 0).
    let dir = fixture_repo(&[("src/lib.rs", "pub fn gone() -> u8 {\n    unsafe { 1 }\n}\n")]);
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "nova@example.invalid"]);
    git(root, &["config", "user.name", "Nova"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "one"]);
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn plain() -> u8 {\n    0\n}\n\npub fn kept() -> u8 {\n    unsafe { 2 }\n}\n",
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
    let stdout = eg_unsafe_reach(&[], &history)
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
    assert_eq!(json["result"]["entry_point_count"], 2);
    assert_eq!(rows[0]["nearest_site"]["span"]["start_line"], 6);
}

#[test]
fn a_foreign_unsafe_fn_inside_a_safe_wrapper_does_not_make_it_unsafe_api() {
    // The foreign declaration is an `fn` unsafe site with no Symbol of its
    // own, so span containment attributes it to `wrap`. It must not lend
    // its safety contract to the safe wrapper around it.
    let dir = fixture_repo(&[(
        "src/lib.rs",
        "pub fn wrap() -> i32 {\n    unsafe extern \"C\" {\n        unsafe fn abs(x: i32) -> i32;\n    }\n    unsafe { abs(-1) }\n}\n",
    )]);
    let records = scan(dir.path());
    let report = run(&records, &UnsafeReachOptions::default());
    assert_eq!(names(&report), ["wrap"], "{report:#?}");
    assert_eq!(report.rows[0].entry_safety, "safe_wrapper");
    assert_eq!(report.unsafe_api_count, 0);
}
