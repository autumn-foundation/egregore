#![allow(missing_docs)]
//! A declaration is not a call or a use of the name it declares (issue #738).
//!
//! The same-file text pass reads the whole text of a function. The names that
//! the text declares, its own first, must not link it to another function of
//! the same name. Each case is paired with real uses that must keep an edge.

use std::{collections::BTreeSet, fs};

use aletheia_egregore::scan_repository_at_with_override;
use serde_json::Value;

/// The `CALLS` and `REFERENCES` edges of a one-file repository, by summary.
fn edges(file: &str, source: &str) -> BTreeSet<String> {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join(file), source).expect("write");
    scan_repository_at_with_override(temp.path(), "2026-06-07T00:00:00Z", Some("declared-names"))
        .expect("fixture repo should scan")
        .to_jsonl()
        .expect("graph should serialize")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("record should be valid JSON"))
        .filter(|record| record["label"] == "CALLS" || record["label"] == "REFERENCES")
        .map(|record| record["summary"].as_str().expect("summary").to_owned())
        .collect()
}

fn assert_edges(file: &str, source: &str, expected: &[&str]) {
    let expected: BTreeSet<String> = expected.iter().map(ToString::to_string).collect();
    assert_eq!(edges(file, source), expected, "{file}:\n{source}");
}

#[test]
fn same_named_functions_with_empty_bodies_have_no_edge() {
    for (file, source) in [
        (
            "a.rs",
            "pub struct A;\nimpl A {\n    pub fn go() {}\n}\n\
             pub struct B;\nimpl B {\n    pub fn go() {}\n}\n",
        ),
        (
            "generic.rs",
            "mod x {\n    pub fn go<T>(_: T) {}\n}\nmod y {\n    pub fn go<T>(_: T) {}\n}\n",
        ),
        (
            "a.py",
            "class A:\n    def go(self):\n        pass\n\nclass B:\n    def go(self):\n        pass\n",
        ),
        ("a.go", "package a\n\nfunc init() {}\nfunc init() {}\n"),
        (
            "a.ts",
            "export class A {\n  constructor() {}\n  go() {}\n  [Symbol.iterator]() {}\n}\n\
             export class B {\n  constructor() {}\n  go() {}\n  [Symbol.iterator]() {}\n}\n",
        ),
        (
            "arrow.ts",
            "namespace X {\n  export const go = () => 1;\n}\n\
             namespace Y {\n  export const go = () => 2;\n}\n",
        ),
    ] {
        assert_edges(file, source, &[]);
    }
}

#[test]
fn same_named_go_methods_only_reference_their_receivers() {
    assert_edges(
        "a.go",
        "package a\n\ntype A struct{}\ntype B struct{}\n\n\
         func (a A) Go() {}\nfunc (b B) Go() {}\n",
        &["A.Go references A", "B.Go references B"],
    );
}

#[test]
fn a_real_call_of_a_same_named_function_keeps_its_edge() {
    let rust = edges(
        "a.rs",
        "pub struct A;\nimpl A {\n    pub fn go() {\n        B::go();\n    }\n}\n\
         pub struct B;\nimpl B {\n    pub fn go() {}\n}\n",
    );
    assert!(
        rust.iter().any(|edge| edge.starts_with("A::go calls ")),
        "{rust:?}"
    );
    assert!(
        !rust.iter().any(|edge| edge.starts_with("B::go calls ")),
        "{rust:?}"
    );
    assert_edges(
        "a.py",
        "class A:\n    def go(self):\n        self.b.go()\n\n\
         class B:\n    def go(self):\n        pass\n",
        &["a.A.go calls go"],
    );
    assert_edges(
        "a.go",
        "package a\n\ntype A struct{ b B }\ntype B struct{}\n\n\
         func (a A) Go() { a.b.Go() }\nfunc (b B) Go() {}\n",
        &["A.Go calls Go", "A.Go references A", "B.Go references B"],
    );
    assert_edges(
        "a.ts",
        "export class A {\n  go() { new B().go(); }\n}\nexport class B {\n  go() {}\n}\n",
        &["a.A.go calls B", "a.A.go calls go"],
    );
}

#[test]
fn a_nested_declaration_is_no_call_either() {
    // `go` inside `outer` is another item than the module's `go`.
    assert_edges(
        "a.rs",
        "pub fn go() {}\npub fn outer() {\n    struct S;\n    impl S {\n        fn go() {}\n    }\n}\n",
        &["outer references S", "outer references impl S"],
    );
    // A decorator returns the function that it declares, and calls it nowhere.
    assert_edges(
        "a.py",
        "def outer():\n    def inner():\n        pass\n    return inner\n\n\
         def caller():\n    def called():\n        pass\n    called()\n",
        &["a.outer references inner", "a.caller calls called"],
    );
    assert_edges(
        "a.go",
        "package a\n\nfunc Close() {}\n\nfunc use(c interface{ Close() error }) {}\n",
        &[],
    );
    assert_edges(
        "a.ts",
        "export function go() {}\nexport function outer() {\n  return { go() {} };\n}\n",
        &[],
    );
}

#[test]
fn a_computed_method_name_still_references_its_key() {
    assert_edges(
        "a.ts",
        "const KEY = 'k';\nexport class A {\n  [KEY]() {}\n}\nexport class B {\n  [KEY]() {}\n}\n",
        &["a.A.[KEY] references KEY", "a.B.[KEY] references KEY"],
    );
}
