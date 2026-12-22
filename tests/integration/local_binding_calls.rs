#![allow(missing_docs)]
//! Calls to a local binding never bind a same-named function (issue #656).
//!
//! `walk()` inside `fn run(walk: impl FnOnce())` calls the parameter. Rust
//! resolves a bare callee innermost scope first, so a parameter, a `let`, a
//! closure parameter, or a pattern binding hides every function of that name.
//! Such a call is `unresolved`: the graph has no symbol for its target.

use std::{fs, path::Path};

use aletheia_egregore::{
    incremental::scan_repository_incremental_at, scan_repository_at_with_override,
};
use serde_json::Value;

const FIXED_TIME: &str = "2026-12-22T00:00:00Z";
const REPO_ID: &str = "local-binding-calls-fixture";

fn write_fixture(root: &Path, files: &[(&str, &str)]) {
    for (relative, contents) in files {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("fixture file should have a parent"))
            .expect("fixture parent dir should be created");
        fs::write(path, contents).expect("fixture file should be written");
    }
}

fn scan(files: &[(&str, &str)]) -> Vec<Value> {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    write_fixture(temp.path(), files);
    scan_repository_at_with_override(temp.path(), FIXED_TIME, Some(REPO_ID))
        .expect("fixture repo should scan")
        .to_jsonl()
        .expect("graph should serialize")
        .lines()
        .map(|line| serde_json::from_str(line).expect("record should be valid JSON"))
        .collect()
}

/// `(target name, resolution)` of every CALLS edge leaving `caller`, sorted.
fn calls_from(records: &[Value], caller: &str) -> Vec<(String, String)> {
    let name_of = |id: &Value| {
        records
            .iter()
            .find(|record| record["record_type"] == "node" && &record["id"] == id)
            .and_then(|record| record["name"].as_str())
            .unwrap_or_else(|| panic!("edge endpoint {id} should be a named node"))
            .to_owned()
    };
    assert!(
        records
            .iter()
            .any(|record| record["kind"] == "Symbol" && record["name"] == caller),
        "missing caller {caller}"
    );
    let mut calls: Vec<(String, String)> = records
        .iter()
        .filter(|record| record["record_type"] == "edge" && record["label"] == "CALLS")
        .filter(|record| name_of(&record["source"]) == caller)
        .map(|record| {
            (
                name_of(&record["target"]),
                record["resolution"].as_str().unwrap_or("none").to_owned(),
            )
        })
        .collect();
    calls.sort();
    calls
}

fn calls(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(name, resolution)| ((*name).to_owned(), (*resolution).to_owned()))
        .collect()
}

/// Scans `b_source` as `src/b.rs` beside an un-imported `a::walk`.
fn scan_beside_walk(b_source: &str) -> Vec<Value> {
    scan(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        ("src/a.rs", "pub fn walk() -> i32 {\n    1\n}\n"),
        ("src/b.rs", b_source),
    ])
}

const LOCAL: &[(&str, &str)] = &[("walk", "unresolved")];
const GLOBAL: &[(&str, &str)] = &[("a::walk", "resolved")];

#[test]
fn issue_656_parameter_and_let_closures_do_not_call_a_function_in_another_module() {
    let records = scan_beside_walk(
        "pub fn run(walk: impl FnOnce() -> i32) -> i32 {\n    walk()\n}\n\npub fn local() -> i32 {\n    let walk = || 2;\n    walk()\n}\n",
    );
    assert_eq!(calls_from(&records, "b::run"), calls(LOCAL));
    assert_eq!(calls_from(&records, "b::local"), calls(LOCAL));
}

#[test]
fn every_binding_form_hides_the_function_inside_its_scope() {
    for body in [
        "let (walk, _n) = pair(); walk();",
        "let mut walk = make(); walk();",
        "let Holder { walk } = holder; walk();",
        "let Holder { inner: walk } = holder; walk();",
        "for walk in list { walk(); }",
        "if let Some(walk) = opt { walk(); }",
        "if let Some(walk) = opt && walk() > 0 {}",
        "while let Some(walk) = opt { walk(); }",
        "match opt { Some(walk) if walk() > 0 => {} _ => {} }",
        "match opt { Some(walk) => { walk(); } None => {} }",
        "match opt { walk @ Some(_) => { walk(); } None => {} }",
        "let Some(walk) = opt else { return; }; walk();",
        "list.map(|walk| walk());",
        "list.map(|walk: fn() -> i32| walk());",
        "let walk = || 2; list.map(|_| { loop { walk(); } });",
        "let walk = || 2; assert_eq!(walk(), 2);",
    ] {
        let records = scan_beside_walk(&format!("pub fn run() {{\n    {body}\n}}\n"));
        let walk_calls: Vec<_> = calls_from(&records, "b::run")
            .into_iter()
            .filter(|(name, _)| name.ends_with("walk"))
            .collect();
        assert_eq!(walk_calls, calls(LOCAL), "{body}");
    }
}

#[test]
fn a_call_outside_the_binding_scope_still_calls_the_function() {
    for body in [
        // A binding is not visible in its own initializer.
        "let walk = walk();",
        "walk(); let walk = 1;",
        "{ let walk = 1; } walk();",
        "for walk in walk() {}",
        "if let Some(walk) = walk() {}",
        "if let Some(walk) = opt {} else { walk(); }",
        "let Some(walk) = opt else { walk(); return; };",
        "match opt { Some(walk) => {} None => { walk(); } }",
        "list.map(|walk| 1); walk();",
        // Only names a pattern binds count, not paths, types, or guards.
        "match opt { walk::Kind => { walk(); } _ => {} }",
        "match opt { Some(n) if walk() > n => { walk(); } _ => {} }",
        "list.map(|n: walk::Kind| walk());",
        // An item in an inner block hides the outer binding.
        "let walk = 1; { use crate::a::walk; walk(); }",
        // A path never names a local binding.
        "let walk = 1; crate::a::walk();",
    ] {
        let records = scan_beside_walk(&format!("pub fn run() {{\n    {body}\n}}\n"));
        let walk_calls: Vec<_> = calls_from(&records, "b::run")
            .into_iter()
            .filter(|(name, _)| name.ends_with("walk"))
            .collect();
        assert_eq!(walk_calls, calls(GLOBAL), "{body}");
    }
}

#[test]
fn a_nested_function_cannot_see_the_enclosing_functions_bindings() {
    let records = scan_beside_walk(
        "pub fn run(walk: i32) -> i32 {\n    fn inner() -> i32 {\n        walk()\n    }\n    inner()\n}\n",
    );
    assert_eq!(calls_from(&records, "b::inner"), calls(GLOBAL));
}

#[test]
fn a_same_file_function_is_not_called_through_a_local_binding() {
    let records = scan(&[(
        "src/lib.rs",
        "pub fn walk() -> i32 {\n    1\n}\n\npub fn run(walk: impl FnOnce() -> i32) -> i32 {\n    walk()\n}\n\npub fn checked() {\n    let walk = || 2;\n    assert_eq!(walk(), 2);\n}\n",
    )]);
    assert_eq!(calls_from(&records, "run"), calls(LOCAL));
    let checked: Vec<_> = calls_from(&records, "checked")
        .into_iter()
        .filter(|(name, _)| name.contains("walk"))
        .collect();
    assert_eq!(checked, calls(LOCAL));
}

#[test]
fn a_body_that_calls_both_keeps_the_same_file_edge_with_only_the_real_span() {
    let records = scan(&[(
        "src/lib.rs",
        "pub fn walk() -> i32 {\n    1\n}\n\npub fn run() -> i32 {\n    let first = walk();\n    let walk = || first;\n    walk()\n}\n",
    )]);
    assert_eq!(
        calls_from(&records, "run"),
        calls(&[("walk", "resolved"), ("walk", "unresolved")])
    );
    let edge = records
        .iter()
        .find(|record| record["label"] == "CALLS" && record["resolution"] == "resolved")
        .expect("the call before the binding should keep its edge");
    let spans = edge["call_site_spans"].as_array().expect("resolved spans");
    assert_eq!(spans.len(), 1, "{spans:?}");
    assert_eq!(spans[0]["start_line"], 6);
}

#[test]
fn an_incremental_scan_drops_the_edge_when_a_binding_appears() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    let cache = temp.path().join("cache.json");
    let caller = |parameters: &str| format!("pub fn run({parameters}) -> i32 {{\n    walk()\n}}\n");
    write_fixture(
        &repo,
        &[
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("src/a.rs", "pub fn walk() -> i32 {\n    1\n}\n"),
            ("src/b.rs", &caller("")),
        ],
    );
    let resolved = |jsonl: &str| {
        jsonl
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("valid JSON"))
            .filter(|record| {
                record["record_type"] == "edge"
                    && record["label"] == "CALLS"
                    && record["resolution"] == "resolved"
            })
            .count()
    };
    let before = scan_repository_incremental_at(&repo, &cache, FIXED_TIME).expect("first scan");
    assert_eq!(resolved(&before.graph.to_jsonl().expect("jsonl")), 1);

    write_fixture(&repo, &[("src/b.rs", &caller("walk: fn() -> i32"))]);
    for _ in 0..2 {
        let after = scan_repository_incremental_at(&repo, &cache, FIXED_TIME).expect("rescan");
        assert_eq!(resolved(&after.graph.to_jsonl().expect("jsonl")), 0);
    }
}
