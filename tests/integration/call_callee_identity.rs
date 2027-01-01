#![allow(missing_docs)]
//! A `resolved` CALLS edge points at the callee rustc picks, not at another
//! symbol that shares its name (issues #667, #656 and #709).
//!
//! Each fixture is one class of wrong edge measured against rust-analyzer on
//! regex, http, bytes and clap: a same-named type in another module, a
//! trait-impl method picked over one outside the graph, a local closure, and
//! an import alias. Every wrong case is paired with the nearest correct call,
//! so dropping edges wholesale cannot pass.

use std::{fmt::Write as _, fs, process::Command};

use aletheia_egregore::scan_repository_at_with_override;
use serde_json::Value;

const FIXED_TIME: &str = "2026-06-07T00:00:00Z";

struct Scan(Vec<Value>);

fn scan(files: &[(&str, &str)]) -> Scan {
    let temp = tempfile::tempdir().expect("tempdir");
    write(temp.path(), files);
    let jsonl =
        scan_repository_at_with_override(temp.path(), FIXED_TIME, Some("callee-identity-fixture"))
            .expect("fixture repo should scan")
            .to_jsonl()
            .expect("graph should serialize");
    Scan(
        jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("record should be valid JSON"))
            .collect(),
    )
}

fn write(root: &std::path::Path, files: &[(&str, &str)]) {
    for (relative, contents) in files {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, contents).expect("write");
    }
}

impl Scan {
    fn id(&self, name: &str) -> &str {
        self.0
            .iter()
            .find(|record| record["kind"] == "Symbol" && record["name"] == name)
            .unwrap_or_else(|| panic!("missing symbol {name}"))["id"]
            .as_str()
            .expect("id")
    }

    /// The label of the CALLS edge between two symbols: `None` without an
    /// edge, `Some("unlabeled")` for one with no resolution.
    fn call(&self, from: &str, to: &str) -> Option<&str> {
        let (source, target) = (self.id(from), self.id(to));
        self.0
            .iter()
            .find(|record| {
                record["label"] == "CALLS"
                    && record["source"] == source
                    && record["target"] == target
            })
            .map(|edge| edge["resolution"].as_str().unwrap_or("unlabeled"))
    }

    /// Whether `from` has a REFERENCES edge to `to`.
    fn references(&self, from: &str, to: &str) -> bool {
        let (source, target) = (self.id(from), self.id(to));
        self.0.iter().any(|record| {
            record["label"] == "REFERENCES"
                && record["source"] == source
                && record["target"] == target
        })
    }

    /// Whether `from` has an `unresolved` CALLS edge.
    fn has_unresolved_call(&self, from: &str) -> bool {
        let source = self.id(from);
        self.0.iter().any(|record| {
            record["label"] == "CALLS"
                && record["source"] == source
                && record["resolution"] == "unresolved"
        })
    }
}

const SYNTAX_CONFIG: &str = "pub struct Config;\n\nimpl Default for Config {\n    fn default() -> Config {\n        Config\n    }\n}\n\nimpl Config {\n    pub fn new() -> Config {\n        Config::default()\n    }\n}\n";

#[test]
fn path_call_ignores_a_same_named_type_of_another_module() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod syntax;\npub mod dense;\npub mod user;\n",
        ),
        ("src/syntax.rs", SYNTAX_CONFIG),
        (
            "src/dense.rs",
            "#[derive(Default)]\npub struct Config;\n\nimpl Config {\n    pub fn fresh() -> Config {\n        Config::default()\n    }\n\n    pub fn fresh_self() -> Config {\n        Self::default()\n    }\n}\n",
        ),
        (
            "src/user.rs",
            "use crate::dense;\nuse crate::syntax::Config;\n\npub fn imported() {\n    Config::default();\n}\n\npub fn through_module() {\n    dense::Config::default();\n}\n\npub fn absolute() {\n    crate::syntax::Config::default();\n}\n",
        ),
    ]);
    let default = "syntax::Default for Config::default";
    assert_eq!(scan.call("dense::Config::fresh", default), None);
    assert_eq!(scan.call("dense::Config::fresh_self", default), None);
    assert_eq!(scan.call("user::through_module", default), None);
    assert_eq!(scan.call("syntax::Config::new", default), Some("resolved"));
    assert_eq!(scan.call("user::imported", default), Some("resolved"));
    assert_eq!(scan.call("user::absolute", default), Some("resolved"));
}

#[test]
fn an_impl_in_another_module_still_belongs_to_its_type() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod dense;\npub mod other;\npub mod imp;\n",
        ),
        (
            "src/dense.rs",
            "pub struct Config;\n\npub fn go() {\n    Config::default();\n}\n",
        ),
        (
            "src/other.rs",
            "#[derive(Default)]\npub struct Config;\n\npub fn go() {\n    Config::default();\n}\n",
        ),
        (
            "src/imp.rs",
            "use crate::dense::Config;\n\nimpl Default for Config {\n    fn default() -> Config {\n        Config\n    }\n}\n",
        ),
    ]);
    let default = "imp::Default for Config::default";
    assert_eq!(scan.call("dense::go", default), Some("resolved"));
    assert_eq!(scan.call("other::go", default), None);
}

#[test]
fn self_call_on_an_external_type_is_not_resolved_to_a_trait_impl() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod sealed;\npub mod uri;\n"),
        (
            "src/sealed.rs",
            "pub trait Sealed {\n    fn as_str(&self) -> &str;\n}\n\nimpl Sealed for String {\n    fn as_str(&self) -> &str {\n        self\n    }\n}\n",
        ),
        (
            "src/uri.rs",
            "pub struct Uri;\n\nimpl PartialEq<Uri> for String {\n    fn eq(&self, _: &Uri) -> bool {\n        self.as_str().is_empty()\n    }\n}\n",
        ),
    ]);
    assert_eq!(
        scan.call(
            "uri::PartialEq<Uri> for String::eq",
            "sealed::Sealed for String::as_str"
        ),
        Some("ambiguous")
    );
}

#[test]
fn prelude_type_is_not_a_same_named_local_type() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod text;\npub mod user;\n"),
        (
            "src/text.rs",
            "pub struct String;\n\nimpl String {\n    pub fn new() -> String {\n        String\n    }\n}\n",
        ),
        (
            "src/user.rs",
            "pub fn prelude() {\n    String::new();\n}\n\npub fn local() {\n    use crate::text::String;\n    String::new();\n}\n",
        ),
    ]);
    let new = "text::String::new";
    assert_eq!(scan.call("user::prelude", new), Some("ambiguous"));
    assert_eq!(scan.call("user::local", new), Some("resolved"));
}

#[test]
fn self_call_on_an_alias_is_not_resolved_to_a_trait_impl() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod dense;\npub mod remap;\n"),
        (
            "src/dense.rs",
            "pub struct DFA<T>(T);\npub type OwnedDFA = DFA<Vec<u32>>;\n\nimpl<T> DFA<T> {\n    pub fn stride2(&self) -> usize {\n        1\n    }\n}\n\nimpl OwnedDFA {\n    pub fn shuffle(&self) -> usize {\n        self.stride2() + self.own()\n    }\n\n    fn own(&self) -> usize {\n        2\n    }\n}\n",
        ),
        (
            "src/remap.rs",
            "use crate::dense::OwnedDFA;\n\npub trait Remappable {\n    fn stride2(&self) -> usize;\n}\n\nimpl Remappable for OwnedDFA {\n    fn stride2(&self) -> usize {\n        3\n    }\n}\n",
        ),
    ]);
    let shuffle = "dense::OwnedDFA::shuffle";
    assert_eq!(
        scan.call(shuffle, "remap::Remappable for OwnedDFA::stride2"),
        Some("ambiguous")
    );
    assert_eq!(scan.call(shuffle, "dense::OwnedDFA::own"), Some("resolved"));
}

#[test]
fn self_call_that_needs_a_dereference_is_not_resolved_to_a_trait_impl() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct Buf;\n\npub trait BufMut {\n    fn left(&self) -> usize;\n    fn put(&mut self);\n}\n\nimpl BufMut for Buf {\n    fn left(&self) -> usize {\n        1\n    }\n\n    fn put(&mut self) {}\n}\n\nimpl Buf {\n    pub fn shared(&self) -> usize {\n        self.left()\n    }\n\n    pub fn exclusive(&mut self) -> usize {\n        self.put();\n        self.left()\n    }\n}\n",
    )]);
    let left = "BufMut for Buf::left";
    assert_eq!(scan.call("Buf::shared", left), Some("resolved"));
    assert_eq!(scan.call("Buf::exclusive", left), Some("ambiguous"));
    assert_eq!(
        scan.call("Buf::exclusive", "BufMut for Buf::put"),
        Some("resolved")
    );
}

#[test]
fn call_of_a_local_binding_has_no_edge() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        ("src/a.rs", "pub fn walk() -> i32 {\n    1\n}\n"),
        (
            "src/b.rs",
            "use crate::a::walk;\n\npub fn parameter(walk: impl FnOnce() -> i32) -> i32 {\n    walk()\n}\n\npub fn closure() -> i32 {\n    let walk = || 2;\n    walk()\n}\n\npub fn closure_parameter() {\n    each(|walk: fn() -> i32| walk());\n}\n\npub fn if_let(f: Option<fn() -> i32>) {\n    if let Some(walk) = f {\n        walk();\n    }\n}\n\npub fn arm(f: Option<fn() -> i32>) {\n    match f {\n        Some(walk) if walk() == 1 => {}\n        _ => {}\n    }\n}\n\npub fn looped(fs: Vec<fn() -> i32>) {\n    for walk in fs {\n        walk();\n    }\n}\n\npub fn each(_: impl Fn(fn() -> i32) -> i32) {}\n",
        ),
    ]);
    for caller in [
        "parameter",
        "closure",
        "closure_parameter",
        "if_let",
        "arm",
        "looped",
    ] {
        assert_eq!(
            scan.call(&format!("b::{caller}"), "a::walk"),
            None,
            "{caller}"
        );
        assert!(
            scan.has_unresolved_call(&format!("b::{caller}")),
            "{caller}"
        );
    }
}

#[test]
fn call_outside_a_local_bindings_scope_keeps_its_edge() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        ("src/a.rs", "pub fn walk() -> i32 {\n    1\n}\n"),
        (
            "src/b.rs",
            "use crate::a::walk;\n\npub fn initializer() -> i32 {\n    let walk = walk();\n    walk\n}\n\npub fn inner_block() -> i32 {\n    {\n        let walk = || 2;\n        walk();\n    }\n    walk()\n}\n\npub fn else_branch(f: Option<fn() -> i32>) {\n    if let Some(walk) = f {\n        walk();\n    } else {\n        walk();\n    }\n}\n\npub fn guard(n: i32) {\n    match n {\n        n if walk() == n => {}\n        _ => {}\n    }\n}\n\npub fn iterated() {\n    for walk in 0..walk() {}\n}\n",
        ),
    ]);
    for caller in [
        "initializer",
        "inner_block",
        "else_branch",
        "guard",
        "iterated",
    ] {
        assert_eq!(
            scan.call(&format!("b::{caller}"), "a::walk"),
            Some("resolved"),
            "{caller}"
        );
    }
}

#[test]
fn same_file_call_of_a_local_binding_has_no_edge() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub fn walk() -> i32 {\n    1\n}\n\npub fn local() -> i32 {\n    let walk = || 2;\n    walk()\n}\n\npub fn both() -> i32 {\n    let first = walk();\n    let walk = || first;\n    walk()\n}\n",
    )]);
    assert_eq!(scan.call("local", "walk"), None);
    assert_eq!(scan.call("both", "walk"), Some("resolved"));
}

#[test]
fn call_of_a_local_binding_inside_a_macro_has_no_edge() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub fn walk() -> i32 {\n    1\n}\n\npub fn checked() {\n    let walk = || 2;\n    assert_eq!(walk(), 2);\n}\n\npub fn real() {\n    assert_eq!(walk(), 1);\n}\n",
    )]);
    assert_eq!(scan.call("checked", "walk"), None);
    assert!(scan.has_unresolved_call("checked"));
    assert_eq!(scan.call("real", "walk"), Some("resolved"));
}

#[test]
fn macro_call_of_a_function_survives_a_local_of_the_same_name() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub fn walk() -> i32 {\n    1\n}\n\npub fn run() {\n    assert_eq!(walk(), 1);\n    {\n        let walk = || 2;\n        walk();\n    }\n}\n\npub fn labeled() {\n    assert_eq!(walk(), 1);\n    walk();\n    {\n        let walk = || 2;\n        walk();\n    }\n}\n",
    )]);
    assert_eq!(scan.call("run", "walk"), Some("resolved"));
    assert_eq!(scan.call("labeled", "walk"), Some("resolved"));
}

#[test]
fn qualified_macro_call_survives_a_local_of_the_same_name() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod m;\n\npub fn walk() -> bool {\n    true\n}\n\npub fn run() {\n    let walk = || false;\n    assert!(crate::walk());\n    walk();\n}\n\npub fn elsewhere() {\n    let walk = || false;\n    assert!(crate::m::walk());\n    walk();\n}\n",
        ),
        ("src/m.rs", "pub fn walk() -> bool {\n    true\n}\n"),
    ]);
    // `crate::walk` is one function, though `m` has a `walk` too (issue #739).
    assert_eq!(scan.call("run", "walk"), Some("resolved"));
    assert_eq!(scan.call("run", "m::walk"), None);
    assert_eq!(scan.call("elsewhere", "walk"), None);
}

#[test]
fn macro_call_survives_an_import_from_another_file() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod other;\n\npub fn walk() -> bool {\n    true\n}\n\npub fn run() {\n    assert!(walk());\n    {\n        use crate::other::walk;\n        walk();\n    }\n    {\n        let walk = || false;\n        walk();\n    }\n}\n",
        ),
        ("src/other.rs", "pub fn walk() -> bool {\n    true\n}\n"),
    ]);
    assert_eq!(scan.call("run", "walk"), Some("resolved"));
    assert_eq!(scan.call("run", "other::walk"), Some("resolved"));
}

#[test]
fn macro_call_of_a_function_survives_an_external_import_of_the_same_name() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub fn swap() -> bool {\n    true\n}\n\npub fn run() {\n    assert!(swap());\n    {\n        use std::mem::swap;\n        swap(&mut 1, &mut 2);\n    }\n}\n\npub fn external() {\n    use std::mem::swap;\n    assert_eq!(swap(&mut 1, &mut 2), ());\n    swap(&mut 1, &mut 2);\n}\n",
    )]);
    assert_eq!(scan.call("run", "swap"), Some("resolved"));
    assert_eq!(scan.call("external", "swap"), None);
}

#[test]
fn reexport_of_an_unknown_crate_is_not_a_certain_callee() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod api;\npub mod other;\npub mod user;\n",
        ),
        ("src/api.rs", "pub use vendor::read as exported;\n"),
        ("src/other.rs", "pub fn read() {}\n"),
        (
            "src/user.rs",
            "use crate::api::exported as invoke;\n\npub fn go() {\n    invoke();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("user::go", "other::read"), Some("ambiguous"));
}

#[test]
fn glob_reexport_from_outside_is_not_a_certain_callee() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod api;\npub mod chain;\npub mod local;\npub mod other;\npub mod user;\n",
        ),
        ("src/api.rs", "pub use std::mem::*;\n"),
        ("src/chain.rs", "pub use crate::api::*;\n"),
        (
            "src/local.rs",
            "pub use crate::other::{*};\npub use std::mem::*;\n",
        ),
        ("src/other.rs", "pub fn swap() {}\n"),
        (
            "src/user.rs",
            "pub fn outside() {\n    use crate::api::swap as invoke;\n    invoke();\n}\n\npub fn two_hops() {\n    use crate::chain::swap as invoke;\n    invoke();\n}\n\npub fn inside() {\n    use crate::local::swap as invoke;\n    invoke();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("user::outside", "other::swap"), Some("ambiguous"));
    assert_eq!(
        scan.call("user::two_hops", "other::swap"),
        Some("ambiguous")
    );
    assert_eq!(scan.call("user::inside", "other::swap"), Some("resolved"));
}

/// Scans a crate whose `user::go` calls `api::exported` as `invoke`, next to an
/// unrelated `other::exported` and the real callee `a::original`.
fn scan_call_through_api(modules: &[(&str, &str)]) -> Scan {
    let mut lib = "pub mod a;\npub mod other;\npub mod user;\n".to_owned();
    for (path, _) in modules {
        let module = path.trim_start_matches("src/").trim_end_matches(".rs");
        if !module.contains('/') {
            lib.extend(["pub mod ", module, ";\n"]);
        }
    }
    let mut files = vec![
        ("src/lib.rs", lib.as_str()),
        ("src/a.rs", "pub fn original() {}\n"),
        ("src/other.rs", "pub fn exported() {}\n"),
        (
            "src/user.rs",
            "use crate::api::exported as invoke;\n\npub fn go() {\n    invoke();\n}\n",
        ),
    ];
    files.extend_from_slice(modules);
    scan(&files)
}

const RENAMED: &str = "pub use crate::a::original as exported;\n";

#[test]
fn renamed_reexport_behind_a_glob_calls_what_it_names() {
    let api_chains: [&[(&str, &str)]; 4] = [
        // Issue #719 as reported.
        &[
            ("src/bridge.rs", RENAMED),
            ("src/api.rs", "pub use crate::bridge::*;\n"),
        ],
        // Two globs, one of them back to the start.
        &[
            ("src/bridge.rs", RENAMED),
            (
                "src/middle.rs",
                "pub use crate::api::*;\npub use crate::bridge::*;\n",
            ),
            ("src/api.rs", "pub use crate::middle::*;\n"),
        ],
        // A child module, not the crate-root module of the same name.
        &[
            ("src/bridge.rs", "pub use crate::other::exported;\n"),
            ("src/api.rs", "pub mod bridge;\npub use bridge::*;\n"),
            ("src/api/bridge.rs", RENAMED),
        ],
        // A glob from outside next to the one that holds the name.
        &[
            ("src/bridge.rs", RENAMED),
            (
                "src/api.rs",
                "pub use std::mem::*;\npub use crate::bridge::*;\n",
            ),
        ],
    ];
    for (case, modules) in api_chains.into_iter().enumerate() {
        let scan = scan_call_through_api(modules);
        assert_eq!(
            scan.call("user::go", "a::original"),
            Some("resolved"),
            "case {case}"
        );
        assert_eq!(
            scan.call("user::go", "other::exported"),
            None,
            "case {case}"
        );
    }
}

#[test]
fn glob_of_a_module_alias_opens_the_module_it_names() {
    let chains: [&[(&str, &str)]; 5] = [
        &[(
            "src/api.rs",
            "use crate::bridge as alias;\npub use self::alias::*;\n",
        )],
        &[(
            "src/api.rs",
            "use crate::bridge as alias;\npub use alias::*;\n",
        )],
        // The alias names the parent of the opened module.
        &[
            ("src/outer.rs", "pub mod inner;\n"),
            ("src/outer/inner.rs", "pub use crate::bridge::*;\n"),
            (
                "src/api.rs",
                "use crate::outer as alias;\npub use alias::inner::*;\n",
            ),
        ],
        // A function that shares its module's name is not an endless alias.
        &[
            (
                "src/api.rs",
                "pub mod foo;\npub use foo::foo;\npub use foo::*;\npub use crate::bridge::*;\n",
            ),
            ("src/api/foo.rs", "crate::declare!(foo);\n"),
        ],
        // Aliases that name each other end the lookup of that branch.
        &[
            ("src/looped.rs", "pub use crate::api::looped;\n"),
            (
                "src/api.rs",
                "pub use crate::looped::looped;\npub use looped::*;\npub use crate::bridge::*;\n",
            ),
        ],
    ];
    for (case, modules) in chains.into_iter().enumerate() {
        let mut modules = modules.to_vec();
        modules.push(("src/bridge.rs", RENAMED));
        let scan = scan_call_through_api(&modules);
        assert_eq!(
            scan.call("user::go", "a::original"),
            Some("resolved"),
            "case {case}"
        );
        assert_eq!(
            scan.call("user::go", "other::exported"),
            None,
            "case {case}"
        );
    }
}

#[test]
fn private_import_does_not_escape_through_a_child_modules_glob() {
    let scan = scan_call_through_api(&[
        (
            "src/bridge.rs",
            "use crate::a::original as exported;\n\npub mod inner {\n    pub use super::*;\n}\n",
        ),
        (
            "src/api.rs",
            "pub use crate::bridge::inner::*;\npub use crate::other::*;\n",
        ),
    ]);
    assert_eq!(scan.call("user::go", "other::exported"), Some("resolved"));
    assert_eq!(scan.call("user::go", "a::original"), None);
}

#[test]
fn restricted_item_does_not_leave_its_scope_through_a_glob() {
    let inners = [
        // Issue #728 as reported.
        "pub(super) use crate::a::original as exported;\n",
        "pub(in crate::bridge) use crate::a::original as exported;\n",
        "pub(self) use crate::a::original as exported;\n",
        // A restricted glob of a public item.
        "pub(super) use crate::a::renamed::*;\n",
        "fn exported() {}\n",
        "pub(self) fn exported() {}\n",
        "pub(super) fn exported() {}\n",
        "pub(in crate::bridge) fn exported() {}\n",
        // A private function shadows the globs of its module.
        "pub use crate::a::renamed::*;\n\nfn exported() {}\n",
    ];
    for inner in inners {
        let from_api = |other_glob: &str| {
            let api = format!("pub use crate::bridge::inner::*;\n{other_glob}");
            scan_call_through_api(&[
                ("src/bridge.rs", "pub mod inner;\n"),
                ("src/bridge/inner.rs", inner),
                (
                    "src/a.rs",
                    "pub fn original() {}\n\npub mod renamed {\n    pub use super::original as exported;\n}\n",
                ),
                ("src/api.rs", &api),
            ])
        };
        let scan = from_api("pub use crate::other::*;\n");
        assert_eq!(
            scan.call("user::go", "other::exported"),
            Some("resolved"),
            "{inner}"
        );
        assert_eq!(scan.call("user::go", "a::original"), None, "{inner}");
        if inner.contains("fn exported") {
            assert_eq!(
                scan.call("user::go", "bridge::inner::exported"),
                None,
                "{inner}"
            );
        }
        // The callee is in the other crate, so nothing here is a certain one.
        let scan = from_api("pub use vendor::*;\n");
        assert_eq!(scan.call("user::go", "a::original"), None, "{inner}");
        assert_eq!(
            scan.call("user::go", "other::exported"),
            Some("ambiguous"),
            "{inner}"
        );
    }
}

#[test]
fn restricted_item_passes_a_glob_inside_its_scope() {
    let cases = [
        ("pub(super)", "crate::bridge::hub"),
        ("pub(in crate::bridge)", "crate::bridge::hub"),
        ("pub(crate)", "crate::front"),
        ("pub(in crate)", "crate::front"),
        ("pub", "crate::front"),
    ];
    for (visibility, module) in cases {
        for item in ["fn exported() {}", "use crate::a::original as exported;"] {
            let inner = format!("{visibility} {item}\n");
            let peer =
                format!("use {module}::exported as invoke;\n\npub fn go() {{\n    invoke();\n}}\n");
            let scan = scan(&[
                (
                    "src/lib.rs",
                    "pub mod a;\npub mod bridge;\npub mod front;\npub mod other;\n",
                ),
                ("src/a.rs", "pub fn original() {}\n"),
                (
                    "src/bridge.rs",
                    "pub mod hub;\npub mod inner;\npub mod mid;\npub mod peer;\n",
                ),
                // `front` opens `inner` first, from outside its scope.
                (
                    "src/bridge/hub.rs",
                    "pub use crate::front::*;\npub use super::mid::*;\n",
                ),
                ("src/bridge/mid.rs", "pub use super::inner::*;\n"),
                ("src/bridge/inner.rs", &inner),
                ("src/bridge/peer.rs", &peer),
                ("src/front.rs", "pub use crate::bridge::inner::*;\n"),
                ("src/other.rs", "pub fn exported() {}\n"),
            ]);
            let callee = if item.starts_with("fn") {
                "bridge::inner::exported"
            } else {
                "a::original"
            };
            assert_eq!(
                scan.call("bridge::peer::go", callee),
                Some("resolved"),
                "{inner}"
            );
            assert_eq!(
                scan.call("bridge::peer::go", "other::exported"),
                None,
                "{inner}"
            );
        }
    }
}

#[test]
fn crate_visible_item_does_not_leave_its_crate_through_a_glob() {
    let scan = scan(&[
        (
            "crates/app/src/lib.rs",
            "pub mod api;\npub mod other;\npub mod user;\n",
        ),
        (
            "crates/app/src/api.rs",
            "pub use dep::inner::*;\npub use crate::other::*;\n",
        ),
        ("crates/app/src/other.rs", "pub fn exported() {}\n"),
        (
            "crates/app/src/user.rs",
            "use crate::api::exported as invoke;\nuse crate::api::shown;\n\npub fn go() {\n    invoke();\n    shown();\n}\n",
        ),
        ("crates/dep/src/lib.rs", "pub mod inner;\n"),
        (
            "crates/dep/src/inner.rs",
            "pub(crate) fn exported() {}\n\npub fn shown() {}\n",
        ),
    ]);
    assert_eq!(scan.call("user::go", "other::exported"), Some("resolved"));
    assert_eq!(scan.call("user::go", "inner::exported"), None);
    assert_eq!(scan.call("user::go", "inner::shown"), Some("resolved"));
}

#[test]
fn glob_ignores_a_root_module_that_a_child_module_shadows() {
    let scan = scan_call_through_api(&[
        ("src/bridge.rs", RENAMED),
        (
            "src/api.rs",
            "pub mod bridge {}\npub use bridge::*;\npub use crate::other::*;\n",
        ),
    ]);
    assert_eq!(scan.call("user::go", "other::exported"), Some("resolved"));
    assert_eq!(scan.call("user::go", "a::original"), None);
}

#[test]
fn private_import_shadows_the_globs_of_its_module() {
    let scan = scan_call_through_api(&[
        (
            "src/bridge.rs",
            "use crate::b::unrelated as exported;\npub use crate::b::*;\n",
        ),
        (
            "src/b.rs",
            "pub fn unrelated() {}\n\npub use crate::a::original as exported;\n",
        ),
        (
            "src/api.rs",
            "pub use crate::bridge::*;\npub use crate::other::*;\n",
        ),
    ]);
    assert_eq!(scan.call("user::go", "other::exported"), Some("resolved"));
    assert_eq!(scan.call("user::go", "a::original"), None);
    assert_eq!(scan.call("user::go", "b::unrelated"), None);
}

#[test]
fn glob_of_super_leads_to_the_parent_modules_reexport() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod a;\npub mod api;\npub mod other;\npub mod user;\n\npub use a::original as exported;\n",
        ),
        ("src/a.rs", "pub fn original() {}\n"),
        ("src/api.rs", "pub use super::*;\n"),
        ("src/other.rs", "pub fn exported() {}\n"),
        (
            "src/user.rs",
            "use crate::api::exported as invoke;\n\npub fn go() {\n    invoke();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("user::go", "a::original"), Some("resolved"));
    assert_eq!(scan.call("user::go", "other::exported"), None);
}

#[test]
fn glob_that_does_not_hold_the_name_is_not_a_certain_callee() {
    let cases: [&[(&str, &str)]; 3] = [
        &[("src/api.rs", "pub use vendor::*;\n")],
        // The macro may declare `exported`.
        &[
            ("src/bridge.rs", "crate::declare!(exported);\n"),
            ("src/api.rs", "pub use crate::bridge::*;\n"),
        ],
        // A private import does not leave its module through a glob.
        &[
            ("src/bridge.rs", "use crate::a::original as exported;\n"),
            (
                "src/api.rs",
                "pub use crate::bridge::*;\npub use vendor::*;\n",
            ),
        ],
    ];
    for (case, modules) in cases.into_iter().enumerate() {
        let scan = scan_call_through_api(modules);
        assert_eq!(scan.call("user::go", "a::original"), None, "case {case}");
        assert_eq!(
            scan.call("user::go", "other::exported"),
            Some("ambiguous"),
            "case {case}"
        );
    }
}

#[test]
fn reexport_of_an_external_function_behind_a_glob_has_no_callee_here() {
    let scan = scan_call_through_api(&[
        ("src/bridge.rs", "pub use std::mem::swap as exported;\n"),
        ("src/api.rs", "pub use crate::bridge::*;\n"),
    ]);
    assert_eq!(scan.call("user::go", "other::exported"), None);
    assert!(scan.has_unresolved_call("user::go"));
}

#[test]
fn integration_test_reaches_a_library_function_next_to_a_glob() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod de;\n\npub use de::*;\n\npub fn open() {}\n",
        ),
        ("src/de.rs", "pub fn from_str() {}\n"),
        (
            "tests/it.rs",
            "use my_package::{from_str, open};\n\n#[test]\nfn own() {\n    from_str();\n    open();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("own", "de::from_str"), Some("resolved"));
    assert_eq!(scan.call("own", "open"), Some("resolved"));
}

#[test]
fn receiver_type_is_read_where_the_binding_is_declared() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\npub mod user;\n"),
        (
            "src/a.rs",
            "pub struct Config;\n\nimpl Config {\n    pub fn go(&self) {}\n}\n",
        ),
        (
            "src/b.rs",
            "pub struct Other;\n\nimpl Other {\n    pub fn go(&self) {}\n}\n",
        ),
        (
            "src/user.rs",
            "use crate::a::Config;\n\npub fn parameter(x: Config) {\n    use crate::b::Other as Config;\n    x.go();\n}\n\npub fn outer_let() {\n    let x: Config = make();\n    {\n        use crate::b::Other as Config;\n        x.go();\n    }\n}\n\npub fn inner_let() {\n    use crate::b::Other as Config;\n    let x: Config = make();\n    x.go();\n}\n",
        ),
    ]);
    for caller in ["parameter", "outer_let"] {
        let from = format!("user::{caller}");
        assert_eq!(
            scan.call(&from, "a::Config::go"),
            Some("resolved"),
            "{caller}"
        );
        assert_eq!(scan.call(&from, "b::Other::go"), None, "{caller}");
    }
    assert_eq!(scan.call("user::inner_let", "a::Config::go"), None);
}

#[test]
fn import_of_a_reexport_calls_what_the_reexport_names() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod a;\npub mod api;\npub mod front;\npub mod other;\npub mod user;\n",
        ),
        ("src/a.rs", "pub fn original() {}\n"),
        (
            "src/api.rs",
            "pub use crate::a::original as exported;\npub use std::mem::swap;\n",
        ),
        ("src/front.rs", "pub use crate::api::exported as shown;\n"),
        (
            "src/other.rs",
            "pub fn exported() {}\n\npub fn shown() {}\n\npub fn swap() {}\n",
        ),
        (
            "src/user.rs",
            "use crate::api::exported as invoke;\nuse crate::api::swap;\nuse crate::front::shown;\nuse crate::other::exported;\n\npub fn renamed() {\n    invoke();\n}\n\npub fn two_hops() {\n    shown();\n}\n\npub fn external() {\n    swap();\n}\n\npub fn direct() {\n    exported();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("user::renamed", "a::original"), Some("resolved"));
    assert_eq!(scan.call("user::renamed", "other::exported"), None);
    assert_eq!(scan.call("user::two_hops", "a::original"), Some("resolved"));
    assert_eq!(scan.call("user::two_hops", "other::shown"), None);
    assert_eq!(scan.call("user::external", "other::swap"), None);
    assert_eq!(
        scan.call("user::direct", "other::exported"),
        Some("resolved")
    );
}

#[test]
fn import_names_the_callee_of_a_bare_call() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n"),
        (
            "src/a.rs",
            "pub fn s() {}\n\npub fn size() {}\n\npub fn swap() {}\n",
        ),
        ("src/b.rs", "pub fn size() {}\n"),
        (
            "src/c.rs",
            "use std::mem;\nuse std::mem::swap;\nuse crate::b::size;\nuse crate::a::size as renamed;\n\npub fn std_alias() {\n    use core::mem::size_of as s;\n    s::<u8>();\n}\n\npub fn std_import(a: &mut u8, b: &mut u8) {\n    swap(a, b);\n    mem::swap(a, b);\n}\n\npub fn picks_b() {\n    size();\n}\n\npub fn picks_a() {\n    renamed();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("c::std_alias", "a::s"), None);
    assert_eq!(scan.call("c::std_import", "a::swap"), None);
    assert_eq!(scan.call("c::picks_b", "b::size"), Some("resolved"));
    assert_eq!(scan.call("c::picks_b", "a::size"), None);
    assert_eq!(scan.call("c::picks_a", "a::size"), Some("resolved"));
}

#[test]
fn reference_receiver_is_not_resolved_to_an_owned_trait_impl() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod map;\nuse map::Map;\n\npub fn shared(map: &Map) {\n    map.into_iter();\n}\n\npub fn owned(map: Map) {\n    map.into_iter();\n}\n",
        ),
        (
            "src/map.rs",
            "pub struct Map;\n\nimpl IntoIterator for Map {\n    type Item = u8;\n    type IntoIter = std::vec::IntoIter<u8>;\n\n    fn into_iter(self) -> Self::IntoIter {\n        Vec::new().into_iter()\n    }\n}\n\nimpl<'a> IntoIterator for &'a Map {\n    type Item = u8;\n    type IntoIter = std::vec::IntoIter<u8>;\n\n    fn into_iter(self) -> Self::IntoIter {\n        Vec::new().into_iter()\n    }\n}\n",
        ),
    ]);
    let into_iter = "map::IntoIterator for Map::into_iter";
    assert_eq!(scan.call("shared", into_iter), Some("ambiguous"));
    assert_eq!(scan.call("owned", into_iter), Some("resolved"));
}

#[test]
fn typed_receiver_of_a_same_named_external_type_is_not_resolved() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct Error;\n\nimpl Error {\n    pub fn depth(&self) -> usize {\n        1\n    }\n}\n\npub fn foreign(err: walkdir::Error) -> usize {\n    err.depth()\n}\n\npub fn own(err: &Error) -> usize {\n    err.depth()\n}\n",
    )]);
    assert_eq!(scan.call("foreign", "Error::depth"), Some("ambiguous"));
    assert_eq!(scan.call("own", "Error::depth"), Some("resolved"));
}

#[test]
fn unknown_crate_name_means_the_package_only_in_an_auxiliary_target() {
    let library = "pub mod de;\npub mod user;\n\npub use de::from_str;\n";
    let scan = scan(&[
        ("src/lib.rs", library),
        ("src/de.rs", "pub fn from_str() {}\n"),
        (
            "src/user.rs",
            "use toml::from_str;\n\npub fn foreign() {\n    from_str();\n}\n",
        ),
        (
            "tests/it.rs",
            "use my_package::from_str;\n\n#[test]\nfn own() {\n    from_str();\n}\n",
        ),
    ]);
    assert_eq!(
        scan.call("user::foreign", "de::from_str"),
        Some("ambiguous")
    );
    assert_eq!(scan.call("own", "de::from_str"), Some("resolved"));
}

#[test]
fn binary_reaches_its_library_by_package_name() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod repo;\n"),
        (
            "src/repo.rs",
            "pub struct Index;\n\nimpl Index {\n    pub fn owner(&self) {}\n}\n\npub fn open() {}\n",
        ),
        (
            "src/main.rs",
            "use my_package::repo::{Index, open};\n\nfn show(index: &Index) {\n    index.owner();\n    open();\n}\n\nfn main() {}\n",
        ),
    ]);
    assert_eq!(scan.call("show", "repo::Index::owner"), Some("resolved"));
    assert_eq!(scan.call("show", "repo::open"), Some("resolved"));
}

#[test]
fn path_through_a_re_export_reaches_the_definition() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod query;\npub mod cli;\n"),
        (
            "src/query/mod.rs",
            "pub mod repo;\npub use repo::{Index, open};\n",
        ),
        (
            "src/query/repo.rs",
            "pub struct Index;\n\nimpl Index {\n    pub fn owner(&self) {}\n}\n\npub fn open() {}\n",
        ),
        (
            "src/cli.rs",
            "use super::*;\n\npub fn show(index: &query::Index) {\n    index.owner();\n}\n\npub fn load() {\n    use query::open;\n    open();\n}\n",
        ),
    ]);
    assert_eq!(
        scan.call("cli::show", "query::repo::Index::owner"),
        Some("resolved")
    );
    assert_eq!(
        scan.call("cli::load", "query::repo::open"),
        Some("resolved")
    );
}

#[test]
fn function_wins_over_an_imported_module_of_the_same_name() {
    let scan = scan(&[(
        "src/lib.rs",
        "use scip::types::descriptor;\n\nfn descriptor() {}\n\npub fn build() {\n    descriptor();\n}\n",
    )]);
    assert_eq!(scan.call("build", "descriptor"), Some("resolved"));
}

#[test]
fn a_variable_does_not_shadow_a_module_of_the_same_name() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod syntax;\npub mod api;\n"),
        (
            "src/syntax.rs",
            "pub struct Config;\n\nimpl Config {\n    pub fn octal(&self) {}\n}\n",
        ),
        (
            "src/api.rs",
            "use crate::syntax;\n\npub struct Config;\n\npub fn build(syntax: &syntax::Config) {\n    syntax.octal();\n    syntax::Config::octal(syntax);\n}\n",
        ),
    ]);
    assert_eq!(
        scan.call("api::build", "syntax::Config::octal"),
        Some("resolved")
    );
}

/// The issue #716 repro: a private function of another module is no candidate.
#[test]
fn bare_call_means_the_callers_own_module() {
    let scan = scan(&[
        ("src/lib.rs", "mod a;\nmod b;\nmod c;\n"),
        (
            "src/a.rs",
            "use crate::c::*;\n\npub(crate) fn now() -> u8 {\n    1\n}\n\npub fn plain() {\n    let n = now();\n    take(&n);\n}\n\nfn take(_: &u8) {}\n",
        ),
        ("src/b.rs", "fn now() -> u8 {\n    2\n}\n"),
        (
            "src/c.rs",
            "pub fn now() -> u8 {\n    3\n}\n\npub struct Clock;\n\nimpl Clock {\n    pub fn now(&self) -> u8 {\n        now()\n    }\n}\n",
        ),
    ]);
    assert_eq!(scan.call("a::plain", "a::now"), Some("resolved"));
    assert_eq!(scan.call("a::plain", "b::now"), None);
    assert_eq!(scan.call("a::plain", "c::now"), None);
    assert_eq!(scan.call("c::Clock::now", "c::now"), Some("resolved"));
    assert_eq!(scan.call("c::Clock::now", "a::now"), None);
}

/// `main.rs` and `lib.rs` share a crate root, so the file tells them apart.
#[test]
fn bare_call_in_a_binary_means_the_binarys_own_function() {
    let scan = scan(&[
        ("src/lib.rs", "pub fn run() {}\n"),
        ("src/main.rs", "fn run() {}\n\nfn main() {\n    run();\n}\n"),
    ]);
    let source = scan.id("main");
    let calls: Vec<_> = scan
        .0
        .iter()
        .filter(|record| record["label"] == "CALLS" && record["source"] == source)
        .collect();
    let [call] = calls.as_slice() else {
        panic!("one call expected: {calls:?}");
    };
    assert_eq!(call["resolution"], "resolved");
    let target = scan
        .0
        .iter()
        .find(|record| record["id"] == call["target"])
        .expect("target");
    assert_eq!(target["repo_relative_path"], "src/main.rs");
}

/// Two modules of one file: each caller reaches its own function, whichever
/// the file defines last.
#[test]
fn bare_call_means_the_own_module_within_one_file() {
    let scan = scan(&[(
        "src/lib.rs",
        "mod a {\n    pub fn now() -> u8 {\n        1\n    }\n\n    pub fn plain() -> u8 {\n        now()\n    }\n}\n\nmod b {\n    pub fn now() -> u8 {\n        2\n    }\n\n    pub fn plain() -> u8 {\n        now()\n    }\n\n    pub fn both(clock: &Clock) -> u8 {\n        now() + clock.now()\n    }\n\n    pub struct Clock;\n\n    impl Clock {\n        pub fn now(&self) -> u8 {\n            3\n        }\n    }\n}\n\npub fn root() -> u8 {\n    a::now()\n}\n",
    )]);
    assert_eq!(scan.call("a::plain", "a::now"), Some("resolved"));
    assert_eq!(scan.call("a::plain", "b::now"), None);
    assert_eq!(scan.call("a::plain", "b::Clock::now"), None);
    assert_eq!(scan.call("b::plain", "b::now"), Some("resolved"));
    assert_eq!(scan.call("b::plain", "a::now"), None);
    assert_eq!(scan.call("b::both", "b::now"), Some("resolved"));
    assert_eq!(scan.call("b::both", "b::Clock::now"), Some("resolved"));
    assert_eq!(scan.call("root", "a::now"), Some("resolved"));
}

/// A name that something nearer or a `cfg` can bind stays uncertain.
#[test]
fn own_module_function_yields_to_nearer_names() {
    let other = "pub fn now() -> u8 {\n    2\n}\n";
    for (case, body) in [
        (
            "an import in the block",
            "pub fn plain() {\n    use crate::b::now;\n    now();\n}\n",
        ),
        (
            "an import around a nested function",
            "pub fn plain() {\n    use crate::b::now;\n    fn nested() {\n        now();\n    }\n    nested();\n}\n",
        ),
    ] {
        let source = format!("fn now() -> u8 {{\n    1\n}}\n\n{body}");
        let scan = scan(&[
            ("src/lib.rs", "mod a;\nmod b;\n"),
            ("src/a.rs", &source),
            ("src/b.rs", other),
        ]);
        let caller = if body.contains("nested") {
            "a::nested"
        } else {
            "a::plain"
        };
        assert_eq!(scan.call(caller, "b::now"), Some("resolved"), "{case}");
        assert_ne!(scan.call(caller, "a::now"), Some("resolved"), "{case}");
    }
    for (case, source, caller) in [
        (
            "a glob import in the block",
            "fn now() -> u8 {\n    1\n}\n\npub fn plain() {\n    use crate::b::*;\n    now();\n}\n",
            "a::plain",
        ),
        (
            "a sibling function in the enclosing body",
            "fn now() -> u8 {\n    1\n}\n\npub fn plain() {\n    fn now() {}\n    fn nested() {\n        now();\n    }\n    nested();\n}\n",
            "a::nested",
        ),
        (
            "a foreign function in the block",
            "fn now() -> u8 {\n    1\n}\n\npub fn plain() {\n    extern \"C\" {\n        fn now() -> u8;\n    }\n    unsafe { now() };\n}\n",
            "a::plain",
        ),
        (
            "a cfg alternative import",
            "#[cfg(unix)]\nfn now() -> u8 {\n    1\n}\n#[cfg(not(unix))]\nuse crate::b::now;\n\npub fn plain() {\n    now();\n}\n",
            "a::plain",
        ),
    ] {
        let scan = scan(&[
            ("src/lib.rs", "mod a;\nmod b;\n"),
            ("src/a.rs", source),
            ("src/b.rs", other),
        ]);
        let source = scan.id(caller);
        let resolved = scan.0.iter().any(|record| {
            record["label"] == "CALLS"
                && record["source"] == source
                && record["resolution"] == "resolved"
        });
        assert!(!resolved, "{case}");
    }
}

/// `cfg` alternatives of one function are all candidates, and only they are.
#[test]
fn cfg_alternatives_of_the_own_function_are_the_only_candidates() {
    let scan = scan(&[
        ("src/lib.rs", "mod a;\nmod b;\n"),
        (
            "src/a.rs",
            "#[cfg(unix)]\nfn now() -> u8 {\n    1\n}\n\n#[cfg(not(unix))]\nfn now() -> u8 {\n    2\n}\n\npub fn plain() {\n    now();\n}\n",
        ),
        ("src/b.rs", "pub fn now() -> u8 {\n    3\n}\n"),
    ]);
    let source = scan.id("a::plain");
    let calls: Vec<_> = scan
        .0
        .iter()
        .filter(|record| record["label"] == "CALLS" && record["source"] == source)
        .collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls.iter().all(|call| call["resolution"] == "ambiguous"));
    assert_eq!(scan.call("a::plain", "b::now"), None);
}

/// The issue #739 repro: a path names one function of the file, whichever of
/// that name the file defines last.
#[test]
fn path_call_means_the_function_at_that_path_within_one_file() {
    for path in ["super::f", "crate::f"] {
        let source =
            format!("pub fn f() {{}}\n\nmod t {{\n    fn f() {{\n        {path}()\n    }}\n}}\n");
        let helper = scan(&[("src/lib.rs", &source)]);
        assert_eq!(helper.call("t::f", "f"), Some("resolved"), "{path}");

        let source = format!(
            "pub fn f() {{}}\n\nmod t {{\n    fn f() {{}}\n\n    fn g() {{\n        {path}()\n    }}\n\n    fn in_macro() {{\n        assert_eq!({path}(), ());\n    }}\n\n    fn both() {{\n        f();\n        {path}();\n    }}\n}}\n"
        );
        let sibling = scan(&[("src/lib.rs", &source)]);
        for caller in ["t::g", "t::in_macro"] {
            assert_eq!(sibling.call(caller, "f"), Some("resolved"), "{path}");
            assert_eq!(sibling.call(caller, "t::f"), None, "{path}");
        }
        assert_eq!(sibling.call("t::both", "f"), Some("resolved"), "{path}");
        assert_eq!(sibling.call("t::both", "t::f"), Some("resolved"), "{path}");
    }
}

/// The same for a path through a child module, `self` or an import.
#[test]
fn path_call_through_a_module_means_that_modules_function() {
    let scan = scan(&[(
        "src/lib.rs",
        "mod a {\n    pub fn f() {}\n}\n\nmod b {\n    pub fn f() {}\n}\n\nfn child() {\n    a::f();\n}\n\nfn own() {\n    self::a::f();\n}\n\nmod c {\n    use crate::a as z;\n\n    fn alias() {\n        z::f();\n    }\n\n    fn local_alias() {\n        use super::a as y;\n        y::f();\n    }\n}\n",
    )]);
    for caller in ["child", "own", "c::alias", "c::local_alias"] {
        assert_eq!(scan.call(caller, "a::f"), Some("resolved"), "{caller}");
        assert_eq!(scan.call(caller, "b::f"), None, "{caller}");
    }
    let mut ids: Vec<_> = scan.0.iter().map(|record| &record["id"]).collect();
    let records = ids.len();
    ids.sort_by_key(ToString::to_string);
    ids.dedup();
    assert_eq!(ids.len(), records, "each edge is stored once");
}

/// An import of the callee's name in the target module is a `cfg` alternative,
/// and `crate::` in a shared test helper is not the helper file.
#[test]
fn path_call_yields_to_what_else_can_bind_the_name() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "mod b;\n#[cfg(unix)]\nfn f() {}\n#[cfg(not(unix))]\nuse b::f;\n\nmod t {\n    fn f() {}\n\n    fn g() {\n        super::f();\n    }\n}\n",
        ),
        ("src/b.rs", "pub fn f() {}\n"),
        ("tests/it.rs", "mod common;\n\nfn setup() {}\n"),
        (
            "tests/common/mod.rs",
            "fn setup() {}\n\npub fn go() {\n    crate::setup();\n}\n",
        ),
    ]);
    assert_ne!(scan.call("t::g", "f"), Some("resolved"));
    let source = scan.id("go");
    assert!(!scan.0.iter().any(|record| {
        record["label"] == "CALLS"
            && record["source"] == source
            && record["resolution"] == "resolved"
    }));
}

/// A call that names a type reaches its method, though a later type of the
/// file has a method of the same name.
#[test]
fn method_call_means_the_named_types_own_method_within_one_file() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct A;\n\nimpl A {\n    pub fn go() {}\n\n    pub fn run(&self) {}\n\n    fn associated() {\n        Self::go();\n    }\n\n    fn receiver(&self) {\n        self.run();\n    }\n}\n\npub struct B;\n\nimpl B {\n    pub fn go() {}\n\n    pub fn run(&self) {}\n}\n\nmod m {\n    fn by_path() {\n        super::A::go();\n    }\n\n    fn typed(a: &super::A) {\n        a.run();\n    }\n}\n",
    )]);
    for (caller, method) in [
        ("A::associated", "go"),
        ("A::receiver", "run"),
        ("m::by_path", "go"),
        ("m::typed", "run"),
    ] {
        assert_eq!(
            scan.call(caller, &format!("A::{method}")),
            Some("resolved"),
            "{caller}"
        );
        assert_eq!(scan.call(caller, &format!("B::{method}")), None, "{caller}");
    }
}

/// The issue #853 repro: a receiver of unknown type can have each method of the
/// name, wherever the methods are. The file's last one is no better a guess.
#[test]
fn untyped_receiver_means_every_method_of_the_name() {
    const TYPES: &str = "pub struct A;\n\nimpl A {\n    pub fn go(&self) {}\n}\n\npub struct B;\n\nimpl B {\n    pub fn go(&self) {}\n}\n\npub trait T {\n    fn go(&self) {}\n}\n\npub fn make() -> A {\n    A\n}\n";
    const CALLER: &str = "pub fn caller() {\n    let x = make();\n    x.go();\n}\n";
    let one_file = scan(&[("src/lib.rs", &format!("{TYPES}\n{CALLER}"))]);
    let two_files = scan(&[
        ("src/lib.rs", "mod types;\nmod user;\n"),
        ("src/types.rs", TYPES),
        (
            "src/user.rs",
            &format!("use crate::types::make;\n\n{CALLER}"),
        ),
    ]);
    // The trait's method has the name `go`, without its trait.
    for method in ["A::go", "B::go", "go"] {
        assert_eq!(
            one_file.call("caller", method),
            Some("ambiguous"),
            "{method}"
        );
        assert_eq!(
            two_files.call("user::caller", &format!("types::{method}")),
            Some("ambiguous"),
            "{method}"
        );
    }
}

/// A known type still decides, and a body with both kinds of call has one edge
/// per method, with the stronger label.
#[test]
fn untyped_receiver_does_not_weaken_a_typed_one() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct A;\n\nimpl A {\n    pub fn go(&self) {}\n}\n\npub struct B;\n\nimpl B {\n    pub fn go(&self) {}\n}\n\nfn first(a: &A) {\n    a.go();\n}\n\nfn last(b: &B) {\n    b.go();\n}\n\nfn both(a: &A) {\n    a.go();\n    make().go();\n}\n",
    )]);
    for (caller, a, b) in [
        ("first", Some("resolved"), None),
        ("last", None, Some("resolved")),
        ("both", Some("resolved"), Some("ambiguous")),
    ] {
        assert_eq!(scan.call(caller, "A::go"), a, "{caller}");
        assert_eq!(scan.call(caller, "B::go"), b, "{caller}");
    }
}

/// `x.go()` never calls a function `go`, also when that is the file's last
/// definition of the name.
#[test]
fn method_call_does_not_mean_a_function() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct A;\n\nimpl A {\n    pub fn go(&self) {}\n\n    pub fn on_self(&self) {\n        self.go();\n    }\n}\n\npub fn caller() {\n    make().go();\n}\n\npub fn go() {}\n",
    )]);
    assert_eq!(scan.call("caller", "A::go"), Some("ambiguous"));
    assert_eq!(scan.call("A::on_self", "A::go"), Some("resolved"));
    for caller in ["caller", "A::on_self"] {
        assert_eq!(scan.call(caller, "go"), None, "{caller}");
    }
}

/// A call form without a call-site fact keeps its textual edge next to a call
/// that the repo-wide pass owns, and no edge is stored twice.
#[test]
fn qualified_trait_call_survives_a_path_call_of_the_same_name() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct A;\n\nimpl A {\n    pub fn f() {}\n}\n\npub trait T {\n    fn f();\n}\n\npub struct B;\n\nimpl T for B {\n    fn f() {}\n}\n\npub fn plain() {\n    A::f();\n    <B as T>::f();\n}\n\npub fn in_macro() {\n    A::f();\n    assert_eq!(<B as T>::f(), ());\n}\n\npub fn both() {\n    A::f();\n    B::f();\n    <B as T>::f();\n}\n",
    )]);
    for caller in ["plain", "in_macro"] {
        assert_eq!(scan.call(caller, "A::f"), Some("resolved"), "{caller}");
        assert_eq!(
            scan.call(caller, "T for B::f"),
            Some("unlabeled"),
            "{caller}"
        );
    }
    assert_eq!(scan.call("both", "A::f"), Some("resolved"));
    let edges = |target: &str| {
        let (source, target) = (scan.id("both"), scan.id(target));
        scan.0
            .iter()
            .filter(|record| {
                record["label"] == "CALLS"
                    && record["source"] == source
                    && record["target"] == target
            })
            .count()
    };
    assert_eq!(edges("T for B::f"), 1);
}

/// The issue #847 repro: a bare call under `use super::*` means the parent's
/// function, whatever else has that name further down the file.
#[test]
fn bare_call_through_a_glob_means_the_function_it_brings_in() {
    const TESTS: &str = "\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use proptest::prelude::*;\n\n    #[test]\n    fn t() {\n        load();\n    }\n\n    #[test]\n    fn in_macro() {\n        assert_eq!(load(), ());\n    }\n}\n";
    for (later, other) in [
        (
            "pub struct T;\n\nimpl T {\n    pub fn load(&self) {}\n}\n",
            "T::load",
        ),
        ("pub mod other {\n    pub fn load() {}\n}\n", "other::load"),
    ] {
        let source = format!("pub fn load() {{}}\n\n{later}{TESTS}");
        let scan = scan(&[
            ("src/lib.rs", source.as_str()),
            ("src/far.rs", "pub fn load() {}\n"),
        ]);
        for caller in ["tests::t", "tests::in_macro"] {
            assert_eq!(scan.call(caller, "load"), Some("resolved"), "{other}");
            assert_eq!(scan.call(caller, other), None, "{other}");
            assert_eq!(scan.call(caller, "far::load"), None, "{other}");
        }
    }
}

/// The same with a trait method, which has the function's name in the graph.
#[test]
fn bare_call_through_a_glob_does_not_mean_a_trait_method() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub fn load() {}\n\npub trait T {\n    fn load(&self) {}\n}\n\nmod tests {\n    use super::*;\n\n    fn t() {\n        load();\n    }\n}\n",
    )]);
    let source = scan.id("tests::t");
    let lines: Vec<&Value> = scan
        .0
        .iter()
        .filter(|record| record["label"] == "CALLS" && record["source"] == source)
        .flat_map(|edge| scan.0.iter().filter(|node| node["id"] == edge["target"]))
        .map(|node| &node["span"]["start_line"])
        .collect();
    assert_eq!(lines, [1]);
}

/// Every way to write a glob of a module of the same file, and globs of globs.
#[test]
fn glob_paths_within_one_file_lead_to_their_module() {
    let scan = scan(&[(
        "src/lib.rs",
        "mod a {\n    pub fn load() {}\n}\n\nmod relay {\n    pub use super::a::*;\n}\n\nmod absolute {\n    use crate::a::*;\n\n    fn go() {\n        load();\n    }\n}\n\nmod grouped {\n    use super::{a::{*}};\n\n    fn go() {\n        load();\n    }\n}\n\nmod relayed {\n    use super::relay::*;\n\n    fn go() {\n        load();\n    }\n}\n\nmod outer {\n    use inner::*;\n\n    mod inner {\n        pub fn store() {}\n    }\n\n    fn go() {\n        store();\n    }\n\n    mod tests {\n        use super::*;\n\n        fn t() {\n            store();\n        }\n    }\n}\n\nmod z {\n    pub fn load() {}\n\n    pub fn store() {}\n}\n",
    )]);
    for caller in ["absolute::go", "grouped::go", "relayed::go"] {
        assert_eq!(scan.call(caller, "a::load"), Some("resolved"), "{caller}");
        assert_eq!(scan.call(caller, "z::load"), None, "{caller}");
    }
    for caller in ["outer::go", "outer::tests::t"] {
        assert_eq!(
            scan.call(caller, "outer::inner::store"),
            Some("resolved"),
            "{caller}"
        );
        assert_eq!(scan.call(caller, "z::store"), None, "{caller}");
    }
}

/// A function under a `cfg` can give way to another glob's function (Codex on
/// PR 863). Alone behind the globs, it is still the callee.
#[test]
fn conditional_function_behind_one_of_several_globs_is_not_certain() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "mod far;\n\nmod a {\n    #[cfg(unix)]\n    pub fn load() {}\n\n    #[cfg(unix)]\n    pub fn store() {}\n}\n\nmod b {\n    use super::a::*;\n    use super::far::*;\n\n    fn go() {\n        load();\n    }\n}\n\nmod c {\n    use super::a::*;\n\n    fn go() {\n        store();\n    }\n}\n",
        ),
        (
            "src/far.rs",
            "#[cfg(not(unix))]\npub fn load() {}\n\npub mod other {\n    pub fn store() {}\n}\n",
        ),
    ]);
    assert_eq!(scan.call("b::go", "a::load"), Some("ambiguous"));
    assert_eq!(scan.call("b::go", "far::load"), Some("ambiguous"));
    assert_eq!(scan.call("c::go", "a::store"), Some("resolved"));
    assert_eq!(scan.call("c::go", "far::other::store"), None);
}

/// The same with the `cfg` on a re-export between the caller and the function.
#[test]
fn conditional_reexport_behind_one_of_several_globs_is_not_certain() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "mod far;\n\nmod a {\n    pub fn load() {}\n}\n\nmod relay {\n    #[cfg(unix)]\n    pub use super::a::*;\n}\n\nmod b {\n    use super::far::*;\n    use super::relay::*;\n\n    fn go() {\n        load();\n    }\n}\n",
        ),
        ("src/far.rs", "#[cfg(not(unix))]\npub fn load() {}\n"),
    ]);
    assert_eq!(scan.call("b::go", "a::load"), Some("ambiguous"));
    assert_eq!(scan.call("b::go", "far::load"), Some("ambiguous"));
}

/// The same with the `cfg` on the module. One around the caller too is no
/// reason for doubt.
#[test]
fn conditional_module_behind_one_of_several_globs_is_not_certain() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "mod far;\n\n#[cfg(unix)]\nmod a {\n    pub fn load() {}\n}\n#[cfg(not(unix))]\nmod a {}\n\nmod b {\n    use super::a::*;\n    use super::far::*;\n\n    fn go() {\n        load();\n    }\n}\n\n#[cfg(test)]\nmod tests {\n    fn store() {}\n\n    mod inner {\n        use super::*;\n        use proptest::prelude::*;\n\n        fn t() {\n            store();\n        }\n    }\n}\n",
        ),
        (
            "src/far.rs",
            "#[cfg(not(unix))]\npub fn load() {}\n\npub mod other {\n    pub fn store() {}\n}\n",
        ),
    ]);
    assert_eq!(scan.call("b::go", "a::load"), Some("ambiguous"));
    assert_eq!(scan.call("b::go", "far::load"), Some("ambiguous"));
    assert_eq!(
        scan.call("tests::inner::t", "tests::store"),
        Some("resolved")
    );
}

/// A `const`, `static` or `extern` item hides the globs of its module too.
#[test]
fn value_item_hides_the_globs_of_its_module() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "mod far;\n\nmod b {\n    pub fn load() {}\n}\n\nfn actual() {}\n\nmod constant {\n    pub use super::b::*;\n    pub const load: fn() = super::actual;\n\n    fn go() {\n        load();\n    }\n}\n\nmod foreign {\n    pub use super::b::*;\n\n    unsafe extern \"C\" {\n        pub safe fn load();\n    }\n}\n\nmod through_constant {\n    use super::constant::*;\n\n    fn go() {\n        load();\n    }\n}\n\nmod through_foreign {\n    use super::foreign::*;\n\n    fn go() {\n        load();\n    }\n}\n",
        ),
        ("src/far.rs", "pub fn load() {}\n"),
    ]);
    for caller in [
        "constant::go",
        "through_constant::go",
        "through_foreign::go",
    ] {
        assert_ne!(scan.call(caller, "b::load"), Some("resolved"), "{caller}");
    }
}

/// A function under a `cfg` hides a glob of its module only while the `cfg` is
/// on (issue #867): what the glob brings in is a candidate too.
#[test]
fn conditional_function_does_not_hide_the_globs_of_its_module() {
    let scan = scan(&[
        (
            "src/lib.rs",
            r#"
mod far;
mod fallback { pub fn load() {} pub fn both() {} pub fn gated() {} pub fn remote() {} }
mod relay {
    pub use crate::fallback::*;
    #[cfg(feature = "local")]
    pub fn load() {}
    #[cfg(unix)]
    pub fn both() {}
    #[cfg(not(unix))]
    pub fn both() {}
    #[cfg(unix)]
    pub fn gated() {}
    #[cfg(unix)]
    pub fn alone() {}
    fn own() { load(); }
    fn own_both() { both(); }
    #[cfg(unix)]
    fn own_gated() { gated(); }
    #[cfg(all(unix, feature = "local"))]
    fn own_gated_twice() { gated(); }
    fn own_alone() { alone(); }
}
mod user {
    use crate::relay::*;
    fn go() { load(); }
    fn go_both() { both(); }
}
mod outside {
    use crate::far::*;
    #[cfg(unix)]
    fn remote() {}
    fn go() { remote(); }
}
"#,
        ),
        (
            "src/far.rs",
            "pub fn load() {}\npub fn remote() {}\npub mod other { pub fn alone() {} }\n",
        ),
    ]);
    for caller in ["user::go", "relay::own"] {
        for callee in ["relay::load", "fallback::load"] {
            assert_eq!(scan.call(caller, callee), Some("ambiguous"), "{caller}");
        }
        assert_eq!(scan.call(caller, "far::load"), None, "{caller}");
    }
    // One of two opposite `cfg` alternatives is always there.
    for caller in ["user::go_both", "relay::own_both"] {
        assert_eq!(scan.call(caller, "relay::both"), Some("ambiguous"));
        assert_eq!(scan.call(caller, "fallback::both"), None, "{caller}");
    }
    // The caller exists only while the function does.
    for caller in ["relay::own_gated", "relay::own_gated_twice"] {
        assert_eq!(scan.call(caller, "relay::gated"), Some("resolved"));
        assert_eq!(scan.call(caller, "fallback::gated"), None, "{caller}");
    }
    // The glob brings in no such function.
    assert_eq!(
        scan.call("relay::own_alone", "relay::alone"),
        Some("resolved")
    );
    assert_eq!(scan.call("relay::own_alone", "far::other::alone"), None);
    // The file does not show what the glob brings in.
    for callee in ["outside::remote", "far::remote"] {
        assert_eq!(
            scan.call("outside::go", callee),
            Some("ambiguous"),
            "{callee}"
        );
    }
}

/// Two modules of one name are `cfg` alternatives (Codex on PR 879): an item of
/// one does not hide the globs of the other.
#[test]
fn item_of_a_module_alternative_does_not_hide_the_globs_of_the_other() {
    let scan = scan(&[
        (
            "src/lib.rs",
            r"
mod choice {
    #[cfg(unix)]
    mod sys {
        pub struct Make();
        pub fn load() {}
        pub fn both() {}
        fn own() { Make(); load(); }
    }
    #[cfg(not(unix))]
    mod sys { pub use crate::fallback::*; pub fn both() {} }
    use sys::*;
    fn go() { Make(); load(); both(); }
    #[cfg(unix)]
    fn go_unix() { Make(); load(); }
}
mod inner {
    mod sys { #![cfg(unix)] pub struct Make(); }
    mod sys { #![cfg(not(unix))] pub use crate::fallback::*; }
    use sys::*;
    fn go() { Make(); }
}
mod filed {
    #[cfg(unix)]
    mod sys { pub fn load() {} }
    #[cfg(not(unix))]
    mod sys;
    use sys::*;
    fn go() { load(); }
}
mod alone {
    #[cfg(unix)]
    mod sys { pub use crate::fallback::*; pub struct Make(); pub fn load() {} }
    use sys::*;
    fn go() { Make(); load(); }
}
mod fallback { pub fn Make() {} pub fn load() {} pub fn both() {} }
",
        ),
        ("src/filed/sys.rs", "pub fn load() {}\n"),
    ]);
    let function = "fallback::Make";
    assert!(scan.call("choice::go", function).is_some());
    assert!(scan.call("inner::go", function).is_some());
    for (caller, make) in [
        ("choice::go_unix", "choice::sys::Make"),
        ("choice::sys::own", "choice::sys::Make"),
        ("alone::go", "alone::sys::Make"),
    ] {
        assert!(scan.call(caller, make).is_some(), "{caller}");
        assert_eq!(scan.call(caller, function), None, "{caller}");
    }
    for callee in ["choice::sys::load", "fallback::load"] {
        assert_eq!(scan.call("choice::go", callee), Some("ambiguous"));
    }
    assert_eq!(scan.call("choice::go", "fallback::both"), None);
    for (caller, load) in [
        ("choice::go_unix", "choice::sys::load"),
        ("choice::sys::own", "choice::sys::load"),
        ("alone::go", "alone::sys::load"),
    ] {
        assert_eq!(scan.call(caller, load), Some("resolved"), "{caller}");
        assert_eq!(scan.call(caller, "fallback::load"), None, "{caller}");
    }
    // The other alternative is in another file: every `load` is a candidate.
    assert_eq!(scan.call("filed::go", "fallback::load"), Some("ambiguous"));
}

/// A `cfg_attr` takes an item away only when it adds a `cfg` (Codex on PR 879).
/// Its own predicate is no condition for the item.
#[test]
fn cfg_attr_is_a_condition_only_when_it_adds_a_cfg() {
    let scan = scan(&[(
        "src/lib.rs",
        r#"
mod fallback { pub fn added() {} pub fn nested() {} pub fn harmless() {} pub fn gated() {} }
#[cfg_attr(unix, allow(dead_code))]
mod user {
    use crate::fallback::*;
    #[cfg_attr(unix, cfg(feature = "local"))]
    fn added() {}
    #[cfg_attr(unix, inline, cfg_attr(test, cfg(feature = "local")))]
    fn nested() {}
    #[cfg_attr(unix, inline)]
    fn harmless() {}
    #[cfg(unix)]
    fn gated() {}
    fn go() { added(); nested(); harmless(); gated(); }
    #[cfg_attr(unix, inline)]
    fn go_attributed() { gated(); }
    #[cfg_attr(unix, cfg(feature = "local"))]
    fn go_added() { added(); }
}
"#,
    )]);
    for (caller, name) in [
        ("user::go", "added"),
        ("user::go", "nested"),
        ("user::go", "gated"),
        ("user::go_attributed", "gated"),
    ] {
        for module in ["user", "fallback"] {
            let callee = format!("{module}::{name}");
            assert_eq!(scan.call(caller, &callee), Some("ambiguous"), "{callee}");
        }
    }
    for (caller, name) in [("user::go", "harmless"), ("user::go_added", "added")] {
        assert_eq!(
            scan.call(caller, &format!("user::{name}")),
            Some("resolved")
        );
        assert_eq!(scan.call(caller, &format!("fallback::{name}")), None);
    }
}

/// The constructor of a tuple struct hides the globs of its module (issue
/// #867). A struct with named fields has none.
#[test]
fn tuple_struct_hides_the_globs_of_its_module() {
    let scan = scan(&[(
        "src/lib.rs",
        r"
mod a {
    pub use crate::b::*;
    pub struct Load();
    pub struct Named {}
    pub const VALUE: fn() = crate::b::Load;
    fn own() { Load(); }
}
mod user {
    use crate::a::*;
    fn go() { Load(); }
    fn go_twice() { Load(); Load(); }
    fn go_named() { Named(); }
    fn go_value() { VALUE(); }
    fn other() { struct Local(); }
    fn go_local() { Local(); }
}
mod b { pub fn Load() {} pub fn Named() {} pub fn Local() {} pub fn VALUE() {} }
",
    )]);
    for caller in ["a::own", "user::go", "user::go_twice"] {
        assert!(scan.call(caller, "a::Load").is_some(), "{caller}");
        assert_eq!(scan.call(caller, "b::Load"), None, "{caller}");
    }
    assert!(scan.call("user::go_value", "a::VALUE").is_some());
    assert_eq!(scan.call("user::go_value", "b::VALUE"), None);
    assert_eq!(scan.call("user::go_named", "b::Named"), Some("resolved"));
    assert_eq!(scan.call("user::go_local", "b::Local"), Some("resolved"));
}

/// Where the globs of the file do not decide the callee, every function of the
/// name is a candidate, and a method never is.
#[test]
fn glob_that_does_not_decide_the_callee_leaves_every_function_a_candidate() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "mod far;\n\nmod a {\n    fn load() {}\n\n    pub fn cfg() {}\n\n    pub fn block() {}\n}\n\nmod b {\n    pub fn cfg() {}\n\n    pub fn block() {}\n}\n\nmod private {\n    use crate::a::*;\n    use crate::far::*;\n\n    fn go() {\n        load();\n    }\n}\n\nmod alternatives {\n    #[cfg(unix)]\n    use crate::a::*;\n    #[cfg(not(unix))]\n    use crate::b::*;\n\n    fn go() {\n        cfg();\n    }\n}\n\nmod in_block {\n    fn go() {\n        use crate::a::*;\n        block();\n    }\n}\n\nmod imported {\n    use crate::far::only_far;\n\n    mod tests {\n        use super::*;\n\n        fn t() {\n            only_far();\n        }\n    }\n}\n\npub struct T;\n\nimpl T {\n    pub fn load(&self) {}\n\n    pub fn only_far(&self) {}\n\n    pub fn external(&self) {}\n}\n\nmod outside {\n    use dep::*;\n\n    fn go() {\n        external();\n    }\n}\n",
        ),
        ("src/far.rs", "pub fn load() {}\n\npub fn only_far() {}\n"),
    ]);
    for (caller, callees) in [
        ("private::go", ["a::load", "far::load"]),
        ("alternatives::go", ["a::cfg", "b::cfg"]),
        ("in_block::go", ["a::block", "b::block"]),
    ] {
        for callee in callees {
            assert_eq!(scan.call(caller, callee), Some("ambiguous"), "{callee}");
        }
    }
    assert_eq!(scan.call("private::go", "T::load"), None);
    assert!(scan.call("imported::tests::t", "far::only_far").is_some());
    assert_eq!(scan.call("imported::tests::t", "T::only_far"), None);
    assert_eq!(scan.call("outside::go", "T::external"), None);
    assert!(scan.has_unresolved_call("outside::go"));
}

/// A same-named function in a child module does not hide the root's import.
#[test]
fn child_module_function_does_not_hide_an_import() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "mod b;\nuse b::now;\n\nmod inner {\n    fn now() {}\n}\n\npub fn plain() {\n    now();\n}\n",
        ),
        ("src/b.rs", "pub fn now() {}\n"),
    ]);
    assert_eq!(scan.call("plain", "b::now"), Some("resolved"));
    assert_eq!(scan.call("plain", "inner::now"), None);
}

/// The issue #656 repro, through the binary.
#[test]
fn transitive_callers_skip_callers_of_a_same_named_closure() {
    let temp = tempfile::tempdir().expect("tempdir");
    write(
        temp.path(),
        &[
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            (
                "src/a.rs",
                "pub fn walk() -> i32 {\n    1\n}\n\npub fn real() -> i32 {\n    walk()\n}\n",
            ),
            (
                "src/b.rs",
                "pub fn run(walk: impl FnOnce() -> i32) -> i32 {\n    walk()\n}\n",
            ),
        ],
    );
    let graph = temp.path().join("g.jsonl");
    let eg = env!("CARGO_BIN_EXE_eg");
    let scanned = Command::new(eg)
        .args(["scan".as_ref(), temp.path(), "--out".as_ref(), &graph])
        .output()
        .expect("eg scan");
    assert!(scanned.status.success(), "{scanned:?}");
    let answer = Command::new(eg)
        .args(["query", "transitive-callers", "a::walk", "--format", "text"])
        .arg("--graph")
        .arg(&graph)
        .output()
        .expect("eg query");
    let text = String::from_utf8_lossy(&answer.stdout);
    assert!(text.contains("a::real"), "{text}");
    assert!(!text.contains("b::run"), "{text}");
}

/// Scans one function per `(name, body)` in module `b`, which imports the
/// function `a::walk`.
fn scan_callers_of_walk<'a>(callers: impl Iterator<Item = (&'a str, &'a str)>) -> Scan {
    let mut module = "use crate::a::walk;\n\n".to_owned();
    for (name, body) in callers {
        writeln!(module, "pub fn {name}() {{\n    {body}\n}}\n").expect("write to a string");
    }
    scan(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        ("src/a.rs", "pub fn walk() -> bool {\n    true\n}\n"),
        ("src/b.rs", &module),
    ])
}

/// Two unrelated types with a `walk`, so a method name alone decides nothing.
const TWO_WALKERS: &str = "pub struct S;\npub struct Other;\n\nimpl Other {\n    pub fn walk(&self) -> bool {\n        false\n    }\n}\n\nimpl S {\n    pub fn walk(&self) -> bool {\n        true\n    }\n";

#[test]
fn macro_method_call_survives_a_local_of_the_same_name() {
    // The issue's own example, with the calls also in the other order.
    let scan = scan(&[(
        "src/lib.rs",
        &format!(
            "{TWO_WALKERS}\n    pub fn run(&self) {{\n        assert!(self.walk());\n        let walk = || false;\n        walk();\n    }}\n\n    pub fn reversed(&self) {{\n        let walk = || false;\n        walk();\n        assert!(self.walk());\n    }}\n\n    pub fn local_only(&self) {{\n        let walk = || false;\n        assert!(walk());\n    }}\n}}\n"
        ),
    )]);
    for caller in ["S::run", "S::reversed"] {
        assert_eq!(scan.call(caller, "S::walk"), Some("resolved"), "{caller}");
        assert_eq!(scan.call(caller, "Other::walk"), None, "{caller}");
        assert!(scan.has_unresolved_call(caller), "{caller}");
    }
    assert_eq!(scan.call("S::local_only", "S::walk"), None);
    assert!(scan.has_unresolved_call("S::local_only"));
}

#[test]
fn macro_method_call_is_labeled_by_what_its_receiver_proves() {
    let scan = scan(&[(
        "src/lib.rs",
        &format!(
            "{TWO_WALKERS}}}\n\npub fn typed(s: &S) {{\n    let walk = || false;\n    assert!(s.walk() && walk());\n}}\n\npub fn untyped() {{\n    let walk = || false;\n    let s = make();\n    assert!(s.walk() || walk());\n}}\n\npub fn rebound(s: &S, all: Vec<Other>) {{\n    let walk = || false;\n    assert!(walk() && all.iter().all(|s| s.walk()));\n}}\n\npub fn field(s: &Pair) {{\n    let walk = || false;\n    assert!(walk() && s.s.walk());\n}}\n"
        ),
    )]);
    assert_eq!(scan.call("typed", "S::walk"), Some("resolved"));
    assert_eq!(scan.call("typed", "Other::walk"), None);
    for caller in ["untyped", "rebound", "field"] {
        for callee in ["S::walk", "Other::walk"] {
            assert_eq!(
                scan.call(caller, callee),
                Some("ambiguous"),
                "{caller} -> {callee}"
            );
        }
    }
}

#[test]
fn every_call_form_in_a_macro_reaches_its_callee_in_another_file() {
    let calls = [
        ("bare", "assert!(walk());"),
        ("turbofish", "assert!(walk::<Vec<Vec<u8>>>());"),
        ("path", "assert!(crate::a::walk());"),
        ("nested", "assert_eq!(vec![Some(walk())], [None]);"),
        ("inner_macro", "println!(\"{}\", format!(\"{}\", walk()));"),
        ("braces", "tokio::select! { x = other() => { walk(); } }"),
        ("comment", "assert!(walk /* c */ ());"),
        ("named_argument", "println!(\"{walk}\", walk = walk());"),
        ("negated", "assert!(!walk());"),
        ("range", "assert!((0..walk()).any(|n| n));"),
    ];
    let scan = scan_callers_of_walk(calls.iter().map(|(name, body)| (*name, *body)));
    for (name, call) in calls {
        assert_eq!(
            scan.call(&format!("b::{name}"), "a::walk"),
            Some("resolved"),
            "{call}"
        );
    }
}

#[test]
fn macro_tokens_that_call_no_function_make_no_call() {
    let bodies = [
        ("macro_name", "println!(\"{}\", walk!(1));"),
        ("field", "assert!(s.walk);"),
        ("value", "assert!(run(walk));"),
        ("attribute", "items! { #[walk(a)] struct A; }"),
        ("text", "println!(\"walk()\"); /* walk() */"),
        ("comparison", "assert!(walk > (1));"),
        (
            "function_body",
            "check! { fn f(n: u8) -> [u8; 1] { walk(); } }",
        ),
        (
            "impl_body",
            "check! { impl T for S { fn f(&self) { walk(); } } }",
        ),
        (
            "trait_body",
            "check! { trait T { fn f(&self) { walk(); } } }",
        ),
        (
            "module_body",
            "check! { mod m { fn f() { crate::a::walk(); } } }",
        ),
        (
            "macro_body",
            "check! { macro_rules! m { () => { crate::a::walk(); } } }",
        ),
        (
            "macro_body_in_parentheses",
            "check! { macro_rules! m (() => { walk() }); }",
        ),
        (
            "macro_body_in_brackets",
            "check! { macro_rules! m [() => { walk() }]; }",
        ),
        (
            "macro_named_walk",
            "check! { macro_rules! walk (() => {}); }",
        ),
        (
            "macro_with_interpolated_name",
            "quote! { macro_rules! #name { () => { walk() } } }",
        ),
    ];
    let scan = scan_callers_of_walk(bodies.iter().map(|(name, body)| (*name, *body)));
    for (name, body) in bodies {
        assert_eq!(scan.call(&format!("b::{name}"), "a::walk"), None, "{body}");
    }
}

/// Bodies that bind `walk` inside a macro, and whether their call of `walk`
/// still names the function `a::walk`.
const MACRO_BINDINGS: &[(&str, &str, bool)] = &[
    (
        "branch_precondition",
        "select! { walk = f, if g => { walk(); } }",
        false,
    ),
    (
        "branch_precondition_expression",
        "select! { n = f => g, Some(walk) = h, if g => walk(), }",
        false,
    ),
    (
        "in_branch_precondition",
        "select! { walk = f, if walk() => { 1 } }",
        true,
    ),
    (
        "after_branch_precondition",
        "select! { walk = f, if g => { 1 } n = h => { walk() } }",
        true,
    ),
    (
        "after_branch_precondition_expression",
        "select! { walk = f, if g => 1, n = h, if g => walk() }",
        true,
    ),
    (
        "named_argument_before_if",
        "check!(walk = f, if g { 1 } else { 2 }, n => walk());",
        true,
    ),
    (
        "inner_closure_parameters",
        "check!(|walk: F| move |_: (), _: ()| walk());",
        false,
    ),
    (
        "inner_closure_last_parameter",
        "check!(|n: u8| |m: u8, walk: F| walk());",
        false,
    ),
    (
        "after_inner_closure_parameters",
        "check!(|walk: F| |_: (), _: ()| 1, walk());",
        true,
    ),
    (
        "after_closure_with_function_type",
        "check!(|walk: fn() -> u8, n: u8| 1, walk(), { 1 });",
        true,
    ),
    (
        "after_leading_bar_arms",
        "check! { | walk => 1, | n => walk() }",
        true,
    ),
    (
        "after_macro_definition",
        "check! { macro_rules! m { () => { 1 } } walk(); }",
        true,
    ),
    ("nested_closure", "check!(|_: ()| |walk: F| walk());", false),
    (
        "closure_after_operator",
        "assert!(f == |walk| walk());",
        false,
    ),
    ("bit_or", "assert!(a | b | walk());", true),
    ("after_item", "check! { fn f() { 1 } walk(); }", true),
    (
        "generic_comma",
        "assert!(run(|walk| apply::<A, B<C>>(walk())));",
        false,
    ),
    (
        "return_generic_comma",
        "assert!(run(|walk| -> R<A, B> { walk() }));",
        false,
    ),
    (
        "after_generic_comma",
        "assert!(run(|walk| f::<A, B>(1), walk()));",
        true,
    ),
    (
        "block_initializer",
        "check! { if let Some(walk) = { f } { walk() } else { 1 } }",
        false,
    ),
    (
        "match_initializer",
        "check! { if let Some(walk) = match f { _ => g } { walk() } }",
        false,
    ),
    (
        "if_initializer",
        "check! { for walk in if f { g } else { h } { walk() } }",
        false,
    ),
    (
        "in_block_initializer",
        "check! { if let Some(walk) = { walk() } { 1 } }",
        true,
    ),
    (
        "tuple_initializer",
        "check! { while let Some(walk) = f.next()? { walk() } }",
        false,
    ),
    ("closure", "assert!(run(|walk| walk()));", false),
    (
        "typed_closure",
        "assert!(run(|n: u8, walk: F| walk()));",
        false,
    ),
    (
        "block_closure",
        "assert!(run(|walk| -> bool { walk() }));",
        false,
    ),
    ("after_closure", "assert!(run(|walk| 1, walk()));", true),
    (
        "after_block_closure",
        "check! { run(|walk| { 1 }); walk() }",
        true,
    ),
    ("closure_type", "assert!(run(|n: walk| walk()));", true),
    ("statement", "check! { let walk = f; walk(); }", false),
    ("initializer", "check! { let walk = walk(); }", true),
    (
        "outside_block",
        "check! { { let walk = f; } walk(); }",
        true,
    ),
    (
        "if_let",
        "check! { if let Some(walk) = f { walk(); } }",
        false,
    ),
    (
        "else_branch",
        "check! { if let Some(walk) = f { 1 } else { walk(); } }",
        true,
    ),
    (
        "let_chain",
        "check! { if let Some(walk) = f && walk() { 1 } }",
        false,
    ),
    (
        "loop_variable",
        "check! { for walk in f { walk(); } }",
        false,
    ),
    ("iterated", "check! { for walk in walk() { 1 } }", true),
    ("branch", "select! { walk = f => walk(), }", false),
    ("branch_block", "select! { walk = f => { walk(); } }", false),
    ("future", "select! { walk = walk() => 1, }", true),
    (
        "other_branch",
        "select! { walk = f => 1, _ = g => walk(), }",
        true,
    ),
    (
        "after_block_branch",
        "select! { walk = f => { 1 } _ = g => walk(), }",
        true,
    ),
    ("arm", "check! { match f { Some(walk) => walk(), } }", false),
    (
        "field_arm",
        "check! { match f { P { f: walk } => walk(), } }",
        false,
    ),
    (
        "field_name",
        "check! { match f { P { walk: f } => walk(), } }",
        true,
    ),
    (
        "arm_guard",
        "check! { match f { Some(walk) if walk() => 1, } }",
        false,
    ),
    (
        "next_arm",
        "check! { match f { Some(walk) => 1, _ => walk(), } }",
        true,
    ),
    (
        "matches_guard",
        "assert!(matches!(f, Some(walk) if walk()));",
        false,
    ),
    ("declared", "check! { walk(); fn walk() {} }", false),
];

#[test]
fn names_bound_inside_a_macro_are_not_functions() {
    let scan = scan_callers_of_walk(MACRO_BINDINGS.iter().map(|(name, body, _)| (*name, *body)));
    for (name, body, is_function) in MACRO_BINDINGS {
        let caller = format!("b::{name}");
        let expected = is_function.then_some("resolved");
        assert_eq!(scan.call(&caller, "a::walk"), expected, "{body}");
        if !is_function {
            assert!(scan.has_unresolved_call(&caller), "{body}");
        }
    }
}

#[test]
fn macro_call_of_an_external_function_is_unresolved() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub fn read() {\n    assert!(std::fs::read(\"f\").is_ok());\n}\n\npub fn construct() {\n    assert_eq!(Some(1), Ok(2));\n}\n",
    )]);
    assert!(scan.has_unresolved_call("read"));
    assert!(!scan.has_unresolved_call("construct"));
}

#[test]
fn macro_call_of_a_block_local_function_binds_it() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod a;\n\npub fn run() {\n    fn helper() -> bool {\n        true\n    }\n    assert!(helper());\n}\n",
        ),
        ("src/a.rs", "pub fn helper() -> bool {\n    false\n}\n"),
    ]);
    assert_eq!(scan.call("run", "helper"), Some("resolved"));
    assert_eq!(scan.call("run", "a::helper"), None);
}

#[test]
fn resolved_macro_call_cites_the_call_not_the_macro() {
    let source = "pub struct S;\n\nimpl S {\n    pub fn walk(&self) -> bool {\n        true\n    }\n\n    pub fn run(&self) {\n        assert!(\n            self.walk(),\n            \"no\"\n        );\n    }\n}\n";
    let scan = scan(&[("src/lib.rs", source)]);
    let edge = scan
        .0
        .iter()
        .find(|record| {
            record["label"] == "CALLS"
                && record["source"] == scan.id("S::run")
                && record["target"] == scan.id("S::walk")
        })
        .expect("edge");
    let spans = edge["call_site_spans"].as_array().expect("spans");
    assert_eq!(spans.len(), 1);
    let byte = |key: &str| usize::try_from(spans[0][key].as_u64().expect(key)).expect("usize");
    assert_eq!(&source[byte("start_byte")..byte("end_byte")], "self.walk()");
    assert_eq!(spans[0]["start_line"], 10);
}

/// A call through a renamed module means the function of the module that the
/// import names, not one in a module that is really called so (issue #873).
#[test]
fn path_call_through_a_renamed_module_means_the_module_it_names() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod sync;\npub mod tests;\n"),
        ("src/sync/mod.rs", "pub mod oneshot;\n"),
        ("src/sync/oneshot.rs", "pub fn channel() {}\n"),
        (
            "src/tests/mod.rs",
            "pub mod loom_oneshot;\npub mod user;\npub mod own;\npub mod parent;\npub mod gone;\n",
        ),
        ("src/tests/loom_oneshot.rs", "pub fn channel() {}\n"),
        (
            "src/tests/user.rs",
            "use crate::tests::loom_oneshot as oneshot;\n\npub fn f() {\n    oneshot::channel();\n}\n\npub fn in_macro() {\n    assert_eq!(oneshot::channel(), ());\n}\n\npub fn in_block() {\n    use crate::sync::oneshot as chosen;\n    chosen::channel();\n}\n",
        ),
        // The caller's file has a function of the name too.
        (
            "src/tests/own.rs",
            "use crate::tests::loom_oneshot as oneshot;\n\nfn channel() {}\n\npub fn g() {\n    oneshot::channel();\n}\n\npub fn h() {\n    channel();\n}\n",
        ),
        (
            "src/tests/parent.rs",
            "use crate::tests as all;\n\npub fn nested() {\n    all::loom_oneshot::channel();\n}\n",
        ),
        // Nothing in the repository is the callee.
        (
            "src/tests/gone.rs",
            "use tokio::sync::watch as oneshot;\n\npub fn outside() {\n    oneshot::channel();\n}\n",
        ),
    ]);
    let (real, loom) = ("sync::oneshot::channel", "tests::loom_oneshot::channel");
    for caller in ["user::f", "user::in_macro", "own::g", "parent::nested"] {
        let caller = format!("tests::{caller}");
        assert_eq!(scan.call(&caller, loom), Some("resolved"), "{caller}");
        assert_eq!(scan.call(&caller, real), None, "{caller}");
        assert_eq!(scan.call(&caller, "tests::own::channel"), None, "{caller}");
    }
    assert_eq!(scan.call("tests::user::in_block", real), Some("resolved"));
    assert_eq!(scan.call("tests::user::in_block", loom), None);
    assert_eq!(
        scan.call("tests::own::h", "tests::own::channel"),
        Some("resolved")
    );
    assert_eq!(scan.call("tests::gone::outside", real), None);
    assert_eq!(scan.call("tests::gone::outside", loom), None);
    assert!(scan.has_unresolved_call("tests::gone::outside"));
}

/// The rename can stand in another module, which re-exports the module.
#[test]
fn path_call_through_a_renamed_reexport_of_a_module_follows_it() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod sync;\npub mod loom;\npub mod other;\npub mod user;\n",
        ),
        ("src/sync.rs", "pub use crate::loom::mocked as oneshot;\n"),
        ("src/loom.rs", "pub mod mocked;\n"),
        ("src/loom/mocked.rs", "pub fn channel() {}\n"),
        (
            "src/other.rs",
            "pub mod oneshot {\n    pub fn channel() {}\n}\n",
        ),
        (
            "src/user.rs",
            "use crate::sync::oneshot;\n\npub fn f() {\n    oneshot::channel();\n}\n\npub fn full() {\n    crate::sync::oneshot::channel();\n}\n",
        ),
    ]);
    for caller in ["user::f", "user::full"] {
        assert_eq!(
            scan.call(caller, "loom::mocked::channel"),
            Some("resolved"),
            "{caller}"
        );
        assert_eq!(
            scan.call(caller, "other::oneshot::channel"),
            None,
            "{caller}"
        );
    }
}

/// A renamed type is the type that the import names, not one that is really
/// called so.
#[test]
fn call_through_a_renamed_type_means_the_type_it_names() {
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod a;\npub mod b;\npub mod user;\npub mod one;\n",
        ),
        (
            "src/a.rs",
            "pub struct Widget;\nimpl Widget {\n    pub fn new() -> Widget {\n        Widget\n    }\n    pub fn go(&self) {}\n}\n",
        ),
        (
            "src/b.rs",
            "pub struct Other;\nimpl Other {\n    pub fn new() -> Other {\n        Other\n    }\n    pub fn go(&self) {}\n}\n",
        ),
        (
            "src/user.rs",
            "use crate::a::Widget as Other;\n\npub fn make() {\n    Other::new();\n}\n\npub fn run(w: &Other) {\n    w.go();\n}\n",
        ),
        (
            "src/one.rs",
            "use self::inner::Thing as Renamed;\nmod inner {\n    pub struct Thing;\n    impl Thing {\n        pub fn build() {}\n    }\n}\npub fn same_file() {\n    Renamed::build();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("user::make", "a::Widget::new"), Some("resolved"));
    assert_eq!(scan.call("user::make", "b::Other::new"), None);
    assert_eq!(scan.call("user::run", "a::Widget::go"), Some("resolved"));
    assert_eq!(scan.call("user::run", "b::Other::go"), None);
    assert_eq!(
        scan.call("one::same_file", "one::inner::Thing::build"),
        Some("resolved")
    );
}

/// A renamed function of the caller's own file is its callee (issue #873).
#[test]
fn bare_call_of_a_renamed_function_of_the_same_file_reaches_it() {
    let scan = scan(&[(
        "src/lib.rs",
        "use crate::b::save as keep;\nuse crate::load as top;\n\npub fn load() {}\npub mod b {\n    pub fn save() {}\n}\npub mod inner {\n    pub fn load() {}\n}\npub fn f() {\n    top();\n}\npub fn g() {\n    keep();\n}\npub fn in_macro() {\n    assert_eq!(top(), ());\n}\n",
    )]);
    assert_eq!(scan.call("f", "load"), Some("resolved"));
    assert_eq!(scan.call("f", "inner::load"), None);
    assert_eq!(scan.call("g", "b::save"), Some("resolved"));
    assert_eq!(scan.call("in_macro", "load"), Some("resolved"));
}

/// Type arguments do not change what a call is (issue #871).
#[test]
fn same_file_call_with_type_arguments_is_a_call() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub fn load<T>() {}\npub struct S;\nimpl S {\n    pub fn make<T>() {}\n    pub fn run<T>(&self) {}\n}\npub fn turbofish() {\n    load::<u8>();\n}\npub fn path() {\n    crate::load::<Vec<Vec<u8>>>();\n}\npub fn assoc() {\n    S::make::<u8>();\n}\npub fn method(s: &S) {\n    s.run::<u8>();\n}\npub fn untyped() {\n    make().run::<u8>();\n}\npub fn in_macro() {\n    assert_eq!(load::<u8>(), ());\n}\npub fn value() {\n    let _: fn() = load::<u8>;\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn t() {\n        load::<u8>();\n    }\n}\n",
    )]);
    for (caller, callee) in [
        ("turbofish", "load"),
        ("path", "load"),
        ("in_macro", "load"),
        ("tests::t", "load"),
        ("assoc", "S::make"),
        ("method", "S::run"),
    ] {
        assert_eq!(scan.call(caller, callee), Some("resolved"), "{caller}");
        assert!(!scan.references(caller, callee), "{caller}");
    }
    assert_eq!(scan.call("untyped", "S::run"), Some("ambiguous"));
    assert_eq!(scan.call("value", "load"), None);
    assert!(scan.references("value", "load"));
}

const BUFFER: &str = "pub struct Buffer;\nimpl Buffer {\n    pub fn go(&self) {}\n}\npub trait Show {\n    fn show(&self);\n}\nimpl Show for Buffer {\n    fn show(&self) {}\n}\npub type Stream<'a> = &'a Buffer;\npub type Plain = Buffer;\npub type Chain = Plain;\npub type Foreign = std::collections::BTreeSet<u8>;\npub type Number = u64;\npub type Same<T> = T;\npub struct Decoy;\nimpl Decoy {\n    pub fn go(&self) {}\n}\n";

/// A receiver typed by a type alias has the methods of the aliased type
/// (issue #885).
#[test]
fn receiver_typed_by_an_alias_means_the_aliased_types_method() {
    let user = "use crate::buffer::{Chain, Foreign, Number, Plain, Same, Show, Stream};\n\npub fn by_ref(x: Stream) {\n    x.go();\n}\npub fn by_plain(x: &Plain) {\n    x.go();\n}\npub fn by_chain(x: Chain) {\n    x.go();\n}\npub fn in_macro(x: Stream) {\n    assert_eq!(x.go(), ());\n}\npub fn trait_method(x: Stream) {\n    x.show();\n}\npub fn twice(x: &Stream) {\n    x.show();\n}\npub fn by_foreign(x: Foreign) {\n    x.go();\n}\npub fn by_number(x: Number) {\n    x.go();\n}\npub fn by_parameter(x: Same<u8>) {\n    x.go();\n}\n";
    // The only method `go` of the caller's file is another type's.
    let own = "use crate::buffer::{Buffer, Stream};\n\npub struct Own;\nimpl Own {\n    pub fn go(&self) {}\n}\npub fn alias(x: Stream) {\n    x.go();\n}\npub fn plain(x: &Buffer) {\n    x.go();\n}\n";
    let scan = scan(&[
        (
            "src/lib.rs",
            "pub mod buffer;\npub mod own;\npub mod user;\n",
        ),
        ("src/own.rs", own),
        ("src/buffer.rs", BUFFER),
        ("src/user.rs", user),
    ]);
    for caller in ["by_ref", "by_plain", "by_chain", "in_macro"] {
        let caller = format!("user::{caller}");
        assert_eq!(
            scan.call(&caller, "buffer::Buffer::go"),
            Some("resolved"),
            "{caller}"
        );
        assert_eq!(scan.call(&caller, "buffer::Decoy::go"), None, "{caller}");
    }
    for caller in ["own::alias", "own::plain"] {
        assert_eq!(scan.call(caller, "buffer::Buffer::go"), Some("resolved"));
        assert_eq!(scan.call(caller, "own::Own::go"), None, "{caller}");
    }
    let show = "buffer::Show for Buffer::show";
    assert_eq!(scan.call("user::trait_method", show), Some("resolved"));
    // `impl Show for &Buffer` would win, and the graph cannot rule it out.
    assert_eq!(scan.call("user::twice", show), Some("ambiguous"));
    for caller in ["by_foreign", "by_number", "by_parameter"] {
        let caller = format!("user::{caller}");
        for callee in ["buffer::Buffer::go", "buffer::Decoy::go"] {
            assert_eq!(scan.call(&caller, callee), Some("ambiguous"), "{caller}");
        }
    }
}

/// The same rule holds in one file, and for an alias that depends on a `cfg`.
#[test]
fn receiver_typed_by_an_alias_within_one_file() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct A;\nimpl A {\n    pub fn go(&self) {}\n}\npub struct B;\nimpl B {\n    pub fn go(&self) {}\n    pub fn only(&self) {}\n}\ntype First<'a> = &'a A;\n#[cfg(unix)]\ntype Os = A;\n#[cfg(not(unix))]\ntype Os = B;\npub fn first(x: First) {\n    x.go();\n}\npub fn os(x: &Os) {\n    x.go();\n}\npub fn missing(x: First) {\n    x.only();\n}\n",
    )]);
    assert_eq!(scan.call("first", "A::go"), Some("resolved"));
    assert_eq!(scan.call("first", "B::go"), None);
    assert_eq!(scan.call("os", "A::go"), Some("ambiguous"));
    assert_eq!(scan.call("os", "B::go"), Some("ambiguous"));
    assert_eq!(scan.call("missing", "B::only"), None);
}

/// `impl Show for Plain {}` is an impl for the type behind the alias, so its
/// trait default is in reach under each name of the type.
#[test]
fn trait_default_implemented_for_an_alias_is_found() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod buffer;\npub mod user;\n"),
        (
            "src/buffer.rs",
            "pub trait Show {\n    fn show(&self) {}\n}\npub trait Hide {\n    fn hide(&self) {}\n}\npub struct Buffer;\npub type Plain = Buffer;\npub type Chain = Plain;\nimpl Show for Plain {}\nimpl Hide for Buffer {}\n",
        ),
        (
            "src/user.rs",
            "use crate::buffer::{Buffer, Chain, Hide, Plain, Show};\n\npub fn alias(x: Plain) {\n    x.show();\n    x.hide();\n}\npub fn chain(x: &Chain) {\n    x.show();\n    x.hide();\n}\npub fn real(x: &Buffer) {\n    x.show();\n    x.hide();\n}\n",
        ),
    ]);
    for caller in ["alias", "chain", "real"] {
        let caller = format!("user::{caller}");
        for callee in ["buffer::show", "buffer::hide"] {
            assert_eq!(
                scan.call(&caller, callee),
                Some("resolved"),
                "{caller} {callee}"
            );
        }
    }
}

/// `impl B for Held` with `type Held<'a> = &'a Buffer;` is an impl for the
/// reference, so it is no second candidate on a `Buffer`.
#[test]
fn trait_implemented_for_a_reference_alias_is_not_the_pointees() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub trait A {\n    fn go(&self) {}\n}\npub mod b {\n    pub trait B {\n        fn go(&self) {}\n        fn only(&self) {}\n    }\n}\npub struct Buffer;\npub type Held<'a> = &'a Buffer;\nimpl A for Buffer {}\nimpl b::B for Held<'_> {}\npub fn value(x: Buffer) {\n    x.go();\n}\npub fn held(x: Held) {\n    use b::B;\n    x.only();\n}\n",
    )]);
    assert_eq!(scan.call("value", "go"), Some("resolved"));
    assert_eq!(scan.call("value", "b::go"), None);
    assert_eq!(scan.call("held", "b::only"), Some("resolved"));
}

/// A method in an `impl` for a reference alias belongs to the reference
/// (issue #918). The callee that rustc picks is always a candidate.
#[test]
fn method_implemented_for_a_reference_alias_is_not_the_pointees() {
    let scan = scan(&[(
        "src/lib.rs",
        "pub struct Buffer;\npub type Plain = Buffer;\npub type Held<'a> = &'a Buffer;\npub type HeldMut<'a> = &'a mut Buffer;\npub mod a {\n    pub trait A {\n        fn go(&self) {}\n    }\n}\nuse a::A;\npub trait B {\n    fn go(&self);\n    fn only(&self);\n    fn take(self);\n}\nimpl A for Buffer {}\nimpl B for Held<'_> {\n    fn go(&self) {}\n    fn only(&self) {}\n    fn take(self) {}\n}\nimpl Buffer {\n    pub fn grow(&mut self) {}\n}\npub trait C {\n    fn grow(&self);\n}\nimpl C for HeldMut<'_> {\n    fn grow(&self) {}\n}\npub fn plain(x: Plain) {\n    x.go();\n    x.only();\n}\npub fn plain_take(x: Plain) {\n    x.take();\n}\npub fn held(x: Held) {\n    x.go();\n    x.only();\n    x.take();\n}\npub fn plain_ref(x: &Plain) {\n    x.go();\n    x.only();\n}\npub fn held_mut(x: HeldMut) {\n    x.grow();\n}\n",
    )]);
    let of_held = |name: &str| format!("B for Held<'_>::{name}");
    assert_eq!(scan.call("plain", "a::go"), Some("resolved"));
    assert_eq!(scan.call("plain", &of_held("go")), None);
    // `A::go` comes first, but only when `A` is in scope, which is not known.
    for caller in ["held", "plain_ref"] {
        for callee in ["a::go", &of_held("go")] {
            assert_eq!(scan.call(caller, callee), Some("ambiguous"), "{caller}");
        }
    }
    // `x.only()` on a `Buffer` is an error: `&Buffer` has the method, and a
    // call borrows once only.
    assert_eq!(scan.call("plain", &of_held("only")), None);
    for caller in ["held", "plain_ref"] {
        assert_eq!(scan.call(caller, &of_held("only")), Some("resolved"));
    }
    for caller in ["held", "plain_take"] {
        assert_eq!(scan.call(caller, &of_held("take")), Some("resolved"));
    }
    assert_eq!(scan.call("held_mut", "Buffer::grow"), Some("resolved"));
    assert_eq!(scan.call("held_mut", "C for HeldMut<'_>::grow"), None);
}

/// Two `impl`s for references are both candidates, in any order of the file: the
/// trait of the first can be out of scope. An `impl` for two references is a
/// method of a receiver with two.
#[test]
fn methods_of_several_reference_aliases_are_told_apart() {
    let head = "pub struct Buffer;\npub type Plain = Buffer;\npub type Shared<'a> = &'a Buffer;\npub type Mutable<'a> = &'a mut Buffer;\npub type Double<'a> = &'a Shared<'a>;\npub trait A {\n    fn go(self);\n}\npub trait B {\n    fn go(self);\n}\npub trait D {\n    fn twice(&self);\n}\nimpl D for Double<'_> {\n    fn twice(&self) {}\n}\npub fn plain(x: Plain) {\n    x.go();\n    x.twice();\n}\npub fn double(x: Double) {\n    x.twice();\n}\n";
    let mutable = "impl A for Mutable<'_> {\n    fn go(self) {}\n}\n";
    let shared = "impl B for Shared<'_> {\n    fn go(self) {}\n}\n";
    for source in [
        format!("{head}{mutable}{shared}"),
        format!("{head}{shared}{mutable}"),
    ] {
        let scan = scan(&[("src/lib.rs", &source)]);
        for callee in ["B for Shared<'_>::go", "A for Mutable<'_>::go"] {
            assert_eq!(scan.call("plain", callee), Some("ambiguous"), "{callee}");
        }
        let twice = "D for Double<'_>::twice";
        assert_eq!(scan.call("double", twice), Some("ambiguous"));
        assert_eq!(scan.call("plain", twice), None);
    }
}

/// A method call never dereferences a raw pointer: `x.is_null()` is the
/// pointer's own method, also behind a type alias.
#[test]
fn receiver_held_by_a_raw_pointer_is_not_the_pointee() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod buffer;\npub mod user;\n"),
        (
            "src/buffer.rs",
            "pub struct Buffer;\nimpl Buffer {\n    pub fn is_null(&self) {}\n}\npub trait Show {\n    fn is_aligned(&self) {}\n}\npub type Ptr = *const Buffer;\npub type Chain = Ptr;\npub type Held<'a> = &'a *mut Buffer;\n",
        ),
        (
            "src/user.rs",
            "use crate::buffer::{Buffer, Chain, Held, Ptr, Show};\n\npub fn alias(x: Ptr) {\n    x.is_null();\n}\npub fn chain(x: Chain) {\n    x.is_null();\n}\npub fn held(x: Held) {\n    x.is_null();\n}\npub fn plain(x: *const Buffer) {\n    x.is_null();\n}\npub fn local(y: usize) {\n    let x: *mut Buffer = y as *mut Buffer;\n    x.is_null();\n}\npub fn object(x: *const dyn Show) {\n    x.is_aligned();\n}\npub fn value(x: &Buffer) {\n    x.is_null();\n}\n",
        ),
    ]);
    for caller in ["alias", "chain", "held", "plain", "local"] {
        let caller = format!("user::{caller}");
        assert_ne!(
            scan.call(&caller, "buffer::Buffer::is_null"),
            Some("resolved"),
            "{caller}"
        );
    }
    assert_ne!(
        scan.call("user::object", "buffer::is_aligned"),
        Some("resolved")
    );
    assert_eq!(
        scan.call("user::value", "buffer::Buffer::is_null"),
        Some("resolved")
    );
}

/// A crate that the graph does not name is not read as the package's own
/// library when only the function's name is the same.
#[test]
fn renamed_foreign_crate_in_a_test_is_not_the_own_library() {
    let scan = scan(&[
        ("src/lib.rs", "pub mod sync;\npub fn load() {}\n"),
        ("src/sync.rs", "pub fn open() {}\n"),
        (
            "tests/it.rs",
            "use my_crate::sync;\nuse third_party as dep;\n\nmod near {\n    pub fn load() {}\n}\nuse near as close;\n\nfn foreign() {\n    dep::load();\n}\nfn own() {\n    sync::open();\n}\nfn child() {\n    close::load();\n}\n",
        ),
    ]);
    assert_eq!(scan.call("foreign", "load"), None);
    assert_eq!(scan.call("own", "sync::open"), Some("resolved"));
    assert_eq!(scan.call("child", "near::load"), Some("resolved"));
}

/// The same holds for the type arguments of TypeScript.
#[test]
fn call_with_type_arguments_is_a_call_in_typescript() {
    let scan = scan(&[(
        "a.ts",
        "export function load<T>() {}\nclass Box {\n  run<T>() {}\n}\nexport function go() {\n  load<number>();\n}\nexport function method(b: Box) {\n  b.run<number>();\n}\n",
    )]);
    assert_eq!(scan.call("a.go", "a.load"), Some("unlabeled"));
    assert_eq!(scan.call("a.method", "a.Box.run"), Some("unlabeled"));
}
