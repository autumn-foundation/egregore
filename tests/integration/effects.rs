//! Tests for `eg query effects`: which functions touch the world outside the
//! process (child processes, sockets, files, environment, clock, exit), and
//! which of those effects one named function can reach.
//!
//! The fixture crate is scanned with the real extractor. Its imports cover
//! the forms the lane must read through: a nested group, `{self, ..}`, a
//! rename, a full path without an import, and a local module that shadows a
//! `std` name.

#![allow(missing_docs, clippy::doc_markdown)]

use std::{fmt::Write as _, path::Path};

use aletheia_egregore::{
    GraphRecord,
    query::{
        EFFECTS_DISCLAIMER, EffectKind, EffectRule, EffectsError, EffectsOptions, EffectsReport,
        RepositoryIndex, effects,
    },
};
use assert_cmd::Command;

const LIB: &str = "pub mod api;\nmod store;\nmod shadow;\nmod fs;\npub mod net;\n";

/// `run` (process, nested group), `load` (reaches `store::read_all`), `pure`.
const API: &str = r#"use std::{
    path::Path,
    process::{Command as Proc, Stdio},
};

pub fn run() -> bool {
    Proc::new("git").stdin(Stdio::null()).status().is_ok()
}

pub fn load(path: &Path) -> String {
    let text = crate::store::read_all(path);
    crate::store::save(path, &text);
    text
}

pub fn pure(x: u8) -> u8 {
    x + 1
}

pub fn quit() {
    std::process::exit(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawns() {
        Proc::new("true").status().ok();
    }
}
"#;

/// `std::fs::{self, File}`: `fs::..` binds through `self`.
const STORE: &str = r#"use std::fs::{self, File};
use std::path::Path;

pub fn read_all(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn read_twice(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn save(path: &Path, text: &str) {
    mark(path);
    fs::write(path, text).ok();
}

fn mark(path: &Path) {
    File::create(path).ok();
    std::env::var("MARK").ok();
    std::time::SystemTime::now();
}
"#;

/// The crate's own `fs` module: `fs::missing(..)` is not `std::fs`, and
/// `fs::read` here names a path that `use crate::fs` binds.
const SHADOW: &str = r"use crate::fs;

pub fn own() {
    fs::read(1);
}
";

const OWN_FS: &str = "pub fn present() -> u8 {\n    1\n}\n";

const NET: &str = r#"use tokio::net::TcpStream;

pub async fn dial() {
    TcpStream::connect("127.0.0.1:1").await.ok();
}

pub fn fetch() {
    ureq::get("http://localhost").call().ok();
}
"#;

fn fixture_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"efix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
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
        ("src/store.rs", STORE),
        ("src/shadow.rs", SHADOW),
        ("src/fs.rs", OWN_FS),
        ("src/net.rs", NET),
    ])
}

fn scan(root: &Path) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-22T00:00:00Z",
        Some("effects-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn ask(
    records: &[GraphRecord],
    options: &EffectsOptions<'_>,
) -> Result<EffectsReport, EffectsError> {
    effects(records, &RepositoryIndex::build(records), options)
}

/// `kind function api` per row, in answer order.
fn lines(report: &EffectsReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|r| format!("{} {} {}", r.kind, r.symbol_name, r.api))
        .collect()
}

#[test]
fn lists_every_production_effect_by_kind_through_every_import_form() {
    let dir = default_fixture();
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    assert_eq!(
        lines(&report),
        [
            "process api::run std::process::Command::new",
            "network net::dial tokio::net::TcpStream::connect",
            "fs_write store::save std::fs::write",
            "fs_write store::mark std::fs::File::create",
            "fs_read store::read_all std::fs::read_to_string",
            "fs_read store::read_twice std::fs::read_to_string",
            "env store::mark std::env::var",
            "clock store::mark std::time::SystemTime::now",
            "exit api::quit std::process::exit",
        ],
        "{report:#?}"
    );
    assert_eq!(report.disclaimer, EFFECTS_DISCLAIMER);
    assert_eq!(report.corpus_mode, "head_anchored");
    assert_eq!(report.total_row_count, 9);
    assert!(!report.truncated);
    assert_eq!(report.kind_counts.get("fs_read"), Some(&2));
    let run = &report.rows[0];
    assert_eq!(run.written_callee, "Proc::new");
    assert_eq!(run.repo_relative_path, "src/api.rs");
    assert_eq!(run.matched_by, "std_catalog");
    assert_eq!(run.path_basis, "file_import");
    assert_eq!(report.rows[8].path_basis, "full_path");
    assert_eq!(run.call_span.map(|s| s.start_line), Some(7));
    assert!(run.reach.is_none(), "no --from, no witness");
}

#[test]
fn a_call_site_shared_by_two_functions_is_cited_only_where_it_is() {
    // The graph keeps one marker per (file, written callee), placed at the
    // first call. `read_twice` makes the second call, so it must not cite the
    // line inside `read_all`.
    let dir = default_fixture();
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    let row = |name: &str| {
        report
            .rows
            .iter()
            .find(|r| r.symbol_name == name)
            .expect("row")
    };
    let first = row("store::read_all");
    assert_eq!(first.call_span.map(|s| s.start_line), Some(5));
    assert!(first.call_span_absent_reason.is_none());
    let second = row("store::read_twice");
    assert!(second.call_span.is_none());
    assert_eq!(
        second.call_span_absent_reason,
        Some("first_call_site_is_in_another_function")
    );
    assert_eq!(second.span.map(|s| s.start_line), Some(8));
}

#[test]
fn test_code_is_left_out_unless_asked_for() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let options = EffectsOptions {
        kinds: &[EffectKind::Process],
        ..EffectsOptions::default()
    };
    let production = ask(&records, &options).expect("answer");
    assert_eq!(
        lines(&production),
        ["process api::run std::process::Command::new"]
    );
    assert_eq!(production.test_row_count, 1, "the skipped row is counted");
    let all = ask(
        &records,
        &EffectsOptions {
            include_tests: true,
            ..options
        },
    )
    .expect("answer");
    assert_eq!(all.rows.len(), 2);
    assert_eq!(all.rows[1].role, Some("test"));
}

#[test]
fn from_walks_the_call_graph_and_cites_a_witness() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let options = EffectsOptions {
        from: Some("api::load"),
        ..EffectsOptions::default()
    };
    let report = ask(&records, &options).expect("answer");
    assert_eq!(
        lines(&report),
        [
            "fs_write store::save std::fs::write",
            "fs_write store::mark std::fs::File::create",
            "fs_read store::read_all std::fs::read_to_string",
            "env store::mark std::env::var",
            "clock store::mark std::time::SystemTime::now",
        ],
        "neither run's process nor read_twice is reachable: {report:#?}"
    );
    let from = report.from.as_ref().expect("resolved anchor");
    assert_eq!(from.symbol_name, "api::load");
    assert!(!from.depth_capped);
    let mark = report.rows[1].reach.as_ref().expect("witness");
    assert_eq!(mark.hop, 2);
    assert_eq!(mark.path_resolution, "resolved");
    let chain: Vec<&str> = mark
        .witness
        .iter()
        .map(|s| s.symbol_name.as_str())
        .collect();
    assert_eq!(chain, ["api::load", "store::save", "store::mark"]);

    // The bound cuts `mark` off and says so.
    let near = ask(
        &records,
        &EffectsOptions {
            max_depth: 1,
            ..options
        },
    )
    .expect("answer");
    assert_eq!(near.rows.len(), 2);
    assert!(near.from.expect("anchor").depth_capped);
}

#[test]
fn also_adds_third_party_calls_and_marks_them() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let rules = [EffectRule::parse("network=ureq").expect("rule")];
    let report = ask(
        &records,
        &EffectsOptions {
            kinds: &[EffectKind::Network],
            also: &rules,
            ..EffectsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(
        lines(&report),
        [
            "network net::dial tokio::net::TcpStream::connect",
            "network net::fetch ureq::get",
        ]
    );
    assert_eq!(report.rows[1].matched_by, "also");

    for bad in [
        "ureq",
        "wire=ureq",
        "network=",
        "network=a::",
        "network=a b",
    ] {
        assert!(EffectRule::parse(bad).is_err(), "{bad} must be refused");
    }
}

#[test]
fn an_import_that_does_not_prove_std_is_counted_not_claimed() {
    // One file binds `fs` twice: to `std::fs` and, in a nested module, to the
    // crate's own `fs`. Import facts are per file, so neither reading is
    // proven. A bare `fs::read` with no import at all is unproven too.
    let dir = fixture_repo(&[
        ("src/lib.rs", "mod fs;\npub mod two;\npub mod bare;\n"),
        ("src/fs.rs", OWN_FS),
        (
            "src/two.rs",
            "use std::fs;\n\npub fn a() {\n    fs::read(\"x\").ok();\n    std::fs::write(\"x\", \"y\").ok();\n}\n\npub mod inner {\n    use crate::fs;\n    pub fn b() {\n        fs::present();\n    }\n}\n",
        ),
        (
            "src/bare.rs",
            "use super::two::*;\n\npub fn c() {\n    fs::copy(\"a\", \"b\").ok();\n}\n",
        ),
    ]);
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    assert_eq!(lines(&report), ["fs_write two::a std::fs::write"]);
    assert_eq!(report.unproven_call_count, 2, "{report:#?}");
}

#[test]
fn a_local_name_that_shadows_an_imported_function_is_not_an_effect() {
    // `use std::fs::read` binds `read` for the file, but a parameter, a `let`,
    // a pattern, a closure parameter or a nested `fn` of the same name wins
    // inside a function. `Disk::read` names a method, which shadows nothing.
    let dir = fixture_repo(&[(
        "src/lib.rs",
        r#"use std::fs::read;

pub struct Disk;

impl Disk {
    pub fn read(&self) {
        read("x").ok();
    }
}

pub fn direct() {
    let bytes = read("x");
    std::fs::read("y").ok();
    drop(bytes);
}

pub fn by_param(read: fn(&str)) {
    read("x");
}

pub fn by_let() {
    let read = |_: &str| ();
    read("x");
}

pub fn by_pattern(maybe: Option<fn(&str)>) {
    if let Some(read) = maybe {
        read("x");
    }
}

pub fn by_closure() {
    let run = |read: fn(&str)| read("x");
    run(|_| ());
}

pub fn by_nested_fn() {
    fn read(_: &str) {}
    read("x");
}
"#,
    )]);
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    let mut rows: Vec<String> = report
        .rows
        .iter()
        .map(|r| format!("{} {}", r.symbol_name, r.written_callee))
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        ["Disk::read read", "direct read", "direct std::fs::read"]
    );
    assert!(
        report.unproven_call_count >= 4,
        "the shadowed calls are counted: {}",
        report.unproven_call_count
    );
}

#[test]
fn a_local_type_that_shadows_an_imported_type_is_not_an_effect() {
    // A type parameter of the function or of its `impl`, or an item declared
    // in the body, wins over `use std::process::Command`. Using the import as
    // a type argument or a bound shadows nothing.
    let dir = fixture_repo(&[(
        "src/lib.rs",
        r#"use std::process::Command;

pub struct Holder<T>(T);

impl<Command: dependency::Factory> Holder<Command> {
    pub fn by_impl_param(&self) {
        Command::new("x");
    }
}

impl<T> Holder<T> {
    pub fn direct_method(&self) {
        Command::new("x");
    }
}

pub fn direct<T: Into<Command>>(_: T) -> Option<Command> {
    Some(Command::new("x"))
}

pub fn by_fn_param<Command: dependency::Factory>() {
    Command::new("x");
}

pub fn by_local_type() {
    type Command = dependency::Tool;
    Command::new("x");
}
"#,
    )]);
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    let rows: Vec<&str> = report
        .rows
        .iter()
        .map(|r| r.symbol_name.rsplit("::").next().unwrap_or_default())
        .collect();
    assert_eq!(rows, ["direct_method", "direct"]);
    assert_eq!(report.unproven_call_count, 3);
}

#[test]
fn a_path_written_with_spaces_is_read_like_any_other() {
    let dir = fixture_repo(&[(
        "src/lib.rs",
        "use std :: fs;\n\npub fn a() {\n    std :: fs :: read(\"x\").ok();\n    fs :: write(\"x\", \"y\").ok();\n}\n",
    )]);
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    assert_eq!(
        lines(&report),
        ["fs_write a std::fs::write", "fs_read a std::fs::read"]
    );
    assert_eq!(report.rows[1].written_callee, "std :: fs :: read");
}

#[test]
fn a_conflicting_alias_is_counted_by_what_it_could_name() {
    // `Proc` and `slurp` appear in no catalog entry; what they are bound to
    // does. `Other` is ambiguous too, but neither reading is an effect.
    let dir = fixture_repo(&[(
        "src/lib.rs",
        r#"mod one {
    use std::process::Command as Proc;
    use std::fs::read as slurp;
    use alpha::Thing as Other;
    pub fn a() {
        Proc::new("x");
        slurp("x").ok();
        Other::new();
    }
}
mod two {
    use clap::Command as Proc;
    use beta::slurp;
    use beta::Thing as Other;
}
"#,
    )]);
    assert_eq!(
        ask(&scan(dir.path()), &EffectsOptions::default()),
        Err(EffectsError::NoEffects {
            unproven_call_count: 2,
            test_row_count: 0,
            depth_capped: false,
        })
    );
}

#[test]
fn an_import_that_starts_with_an_imported_name_is_followed_to_its_full_path() {
    // Two steps (`slurp`), three (`Proc`), and an import of its own head's
    // name (`fs`). `::disk` is a crate, not the import named `disk`.
    let dir = fixture_repo(&[
        (
            "src/lib.rs",
            r#"use std as base;
use base::process as proc;
use proc::Command as Proc;
use std::fs as disk;
use disk::read as slurp;
use ::disk::write as absolute;

pub mod own;

pub fn load() {
    slurp("x").ok();
}

pub fn run() {
    Proc::new("x");
}

pub fn elsewhere() {
    absolute("x", "y");
}
"#,
        ),
        (
            "src/own.rs",
            "use fs::read as fs;\n\npub fn own() {\n    fs(\"x\");\n}\n",
        ),
    ]);
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    assert_eq!(
        lines(&report),
        [
            "process run std::process::Command::new",
            "fs_read load std::fs::read",
        ]
    );
    assert!(report.rows.iter().all(|r| r.path_basis == "file_import"));
    assert_eq!(report.unproven_call_count, 0, "{report:#?}");
}

#[test]
fn a_chain_of_imports_continues_in_the_parent_module_it_reaches() {
    // `cmd.rs` finds `disk` through its glob; what `disk` starts with is then
    // read in `lib.rs`, where `base` is bound, not in `cmd.rs`.
    let dir = fixture_repo(&[
        (
            "src/lib.rs",
            "use std as base;\nuse base::fs as disk;\n\npub mod cmd;\n",
        ),
        (
            "src/cmd.rs",
            "use super::*;\nuse disk::read;\nuse other::base;\n\npub fn run() {\n    read(\"x\").ok();\n}\n",
        ),
    ]);
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    assert_eq!(lines(&report), ["fs_read cmd::run std::fs::read"]);
    assert_eq!(report.rows[0].path_basis, "super_glob");
}

#[test]
fn a_cycle_of_imports_ends_without_an_effect() {
    let dir = fixture_repo(&[(
        "src/lib.rs",
        "use b::read as a;\nuse a::write as b;\n\npub fn run() {\n    a(\"x\");\n    b(\"x\");\n}\n",
    )]);
    assert_eq!(
        ask(&scan(dir.path()), &EffectsOptions::default()),
        Err(EffectsError::NoEffects {
            unproven_call_count: 0,
            test_row_count: 0,
            depth_capped: false,
        })
    );
}

#[test]
fn a_conflict_inside_a_chain_of_imports_is_counted() {
    // `slurp` has one binding, but the `disk` it starts with has two. `fs` in
    // `twice.rs` names a module and a function, so `fs(..)` could be either.
    let dir = fixture_repo(&[
        (
            "src/lib.rs",
            "pub mod twice;\n\nmod one {\n    use std::fs as disk;\n    use disk::read as slurp;\n    pub fn run() {\n        slurp(\"x\").ok();\n    }\n}\nmod two {\n    use crate::store as disk;\n}\n",
        ),
        (
            "src/twice.rs",
            "use std::fs;\nuse fs::read as fs;\n\npub fn run() {\n    fs(\"x\").ok();\n}\n",
        ),
    ]);
    assert_eq!(
        ask(&scan(dir.path()), &EffectsOptions::default()),
        Err(EffectsError::NoEffects {
            unproven_call_count: 2,
            test_row_count: 0,
            depth_capped: false,
        })
    );
}

#[test]
fn a_chain_with_too_many_readings_is_counted_not_walked() {
    // Forty names with two bindings each: 2^40 paths `n0` could be.
    let mut source = String::new();
    for i in 0..40 {
        let next = i + 1;
        writeln!(source, "use n{next}::a as n{i};\nuse n{next}::b as n{i};").unwrap();
    }
    source.push_str("\npub fn run() {\n    n0(\"x\");\n}\n");
    let dir = fixture_repo(&[("src/lib.rs", &source)]);
    assert_eq!(
        ask(&scan(dir.path()), &EffectsOptions::default()),
        Err(EffectsError::NoEffects {
            unproven_call_count: 1,
            test_row_count: 0,
            depth_capped: false,
        })
    );
}

#[test]
fn a_super_glob_reads_the_parent_modules_imports() {
    // `cmd::run` and `cmd::deep::run` see the root's private `use std::fs`
    // through `use super::*`; `alone` has no glob, so its `fs` is unproven.
    let dir = fixture_repo(&[
        (
            "src/lib.rs",
            "use std::fs;\n\npub mod alone;\npub mod cmd;\n\npub fn root() {\n    fs::remove_file(\"x\").ok();\n}\n",
        ),
        (
            "src/cmd.rs",
            "use super::*;\n\npub mod deep;\n\npub fn run() {\n    fs::write(\"x\", \"y\").ok();\n}\n",
        ),
        (
            "src/alone.rs",
            "pub fn run() {\n    fs::write(\"x\", \"y\").ok();\n}\n",
        ),
    ]);
    std::fs::create_dir_all(dir.path().join("src/cmd")).unwrap();
    std::fs::write(
        dir.path().join("src/cmd/deep.rs"),
        "use super::*;\n\npub fn run() {\n    fs::copy(\"x\", \"y\").ok();\n}\n",
    )
    .unwrap();
    let report = ask(&scan(dir.path()), &EffectsOptions::default()).expect("answer");
    let bases: Vec<String> = report
        .rows
        .iter()
        .map(|r| format!("{} {} {}", r.symbol_name, r.api, r.path_basis))
        .collect();
    assert_eq!(
        bases,
        [
            "cmd::run std::fs::write super_glob",
            "cmd::deep::run std::fs::copy super_glob",
            "root std::fs::remove_file file_import",
        ]
    );
    assert_eq!(report.unproven_call_count, 1, "alone::run");
}

#[test]
fn a_super_glob_inside_an_inline_module_does_not_reach_the_parent_file() {
    // `mod tests { use super::*; }` opens `own.rs` itself, not the crate root,
    // so the root's `use std::fs` says nothing about `fs` in `own.rs`.
    let dir = fixture_repo(&[
        ("src/lib.rs", "use std::fs;\n\npub mod own;\n"),
        (
            "src/own.rs",
            "pub fn run() {\n    fs::write(\"x\", \"y\").ok();\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n",
        ),
    ]);
    assert_eq!(
        ask(&scan(dir.path()), &EffectsOptions::default()),
        Err(EffectsError::NoEffects {
            unproven_call_count: 1,
            test_row_count: 0,
            depth_capped: false,
        })
    );
}

#[test]
fn under_narrows_to_a_path_prefix() {
    let dir = default_fixture();
    let records = scan(dir.path());
    let under = |prefix| {
        ask(
            &records,
            &EffectsOptions {
                under: Some(prefix),
                ..EffectsOptions::default()
            },
        )
    };
    assert_eq!(under("src/api.rs").expect("answer").rows.len(), 2);
    assert_eq!(
        under("src/nope"),
        Err(EffectsError::ScopeNotFound {
            prefix: "src/nope".to_owned()
        })
    );
    assert!(matches!(
        under("src/fs.rs"),
        Err(EffectsError::NoEffects { .. })
    ));
}

#[test]
fn absences_are_typed() {
    let records = scan(default_fixture().path());
    let from = |handle| {
        ask(
            &records,
            &EffectsOptions {
                from: Some(handle),
                ..EffectsOptions::default()
            },
        )
    };
    assert!(matches!(
        from("api::pure"),
        Err(EffectsError::NoEffects { .. })
    ));
    assert_eq!(
        from("api::absent"),
        Err(EffectsError::SymbolNotFound {
            handle: "api::absent".to_owned()
        })
    );
    let empty = fixture_repo(&[("src/lib.rs", "pub struct S;\n")]);
    assert_eq!(
        ask(&scan(empty.path()), &EffectsOptions::default()),
        Err(EffectsError::NoRustFunctions)
    );
}

#[test]
fn an_ambiguous_from_name_lists_its_candidates() {
    let dir = fixture_repo(&[
        (
            "src/lib.rs",
            "pub fn main_like() {\n    std::process::exit(1)\n}\n",
        ),
        (
            "src/main.rs",
            "fn main_like() {\n    std::process::exit(2)\n}\n\nfn main() {}\n",
        ),
    ]);
    let records = scan(dir.path());
    let options = EffectsOptions {
        from: Some("main_like"),
        ..EffectsOptions::default()
    };
    let Err(EffectsError::AmbiguousSymbol { candidates, .. }) = ask(&records, &options) else {
        panic!("two functions share the name");
    };
    assert_eq!(candidates.len(), 2);
    // A candidate's record ID selects it.
    let picked = ask(
        &records,
        &EffectsOptions {
            from: Some(&candidates[0]),
            ..options
        },
    )
    .expect("answer");
    assert_eq!(picked.rows.len(), 1);
}

#[test]
fn ambiguous_edges_are_walked_only_on_request() {
    let dir = fixture_repo(&[
        ("src/lib.rs", "pub mod beta;\nmod alpha;\nmod delta;\n"),
        (
            "src/alpha.rs",
            "pub fn dupe() {\n    std::process::exit(1)\n}\n",
        ),
        ("src/delta.rs", "pub fn dupe() {}\n"),
        ("src/beta.rs", "pub fn calls_dupe() {\n    dupe()\n}\n"),
    ]);
    let records = scan(dir.path());
    let options = EffectsOptions {
        from: Some("beta::calls_dupe"),
        ..EffectsOptions::default()
    };
    assert!(matches!(
        ask(&records, &options),
        Err(EffectsError::NoEffects { .. })
    ));
    let report = ask(
        &records,
        &EffectsOptions {
            include_ambiguous: true,
            ..options
        },
    )
    .expect("answer");
    let reach = report.rows[0].reach.as_ref().expect("witness");
    assert_eq!(reach.path_resolution, "ambiguous");
}

#[test]
fn answer_is_independent_of_record_order_and_limit_is_disclosed() {
    let dir = default_fixture();
    let mut records = scan(dir.path());
    let options = EffectsOptions {
        limit: 3,
        ..EffectsOptions::default()
    };
    let forward = ask(&records, &options).expect("answer");
    assert_eq!(forward.rows.len(), 3);
    assert_eq!(forward.total_row_count, 9);
    assert!(forward.truncated);
    records.reverse();
    let backward = ask(&records, &options).expect("answer");
    assert_eq!(
        serde_json::to_string(&forward).unwrap(),
        serde_json::to_string(&backward).unwrap()
    );
}

fn eg_scan(command: &str, repo: &Path, out: &Path) {
    Command::cargo_bin("eg")
        .unwrap()
        .arg(command)
        .arg(repo)
        .arg("--out")
        .arg(out)
        .assert()
        .success();
}

fn eg_effects(extra: &[&str], graph: &Path) -> assert_cmd::assert::Assert {
    Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "effects"])
        .args(extra)
        .arg("--graph")
        .arg(graph)
        .assert()
}

fn stdout_json(assert: &assert_cmd::assert::Assert) -> serde_json::Value {
    serde_json::from_slice(&assert.get_output().stdout).expect("json stdout")
}

#[test]
fn cli_answers_are_byte_identical_and_exit_codes_hold() {
    let dir = default_fixture();
    let out = tempfile::tempdir().expect("tempdir");
    let graph = out.path().join("g.jsonl");
    eg_scan("scan", dir.path(), &graph);
    let first = eg_effects(&[], &graph).success();
    let second = eg_effects(&[], &graph).success();
    assert_eq!(first.get_output().stdout, second.get_output().stdout);
    let json = stdout_json(&first);
    assert_eq!(json["ok"], true);
    assert_eq!(json["result"]["total_row_count"], 9);

    let text = eg_effects(
        &[
            "--from",
            "api::load",
            "--kind",
            "env,clock",
            "--format",
            "text",
        ],
        &graph,
    );
    let text = String::from_utf8_lossy(&text.success().get_output().stdout).into_owned();
    assert!(text.contains("std::env::var"), "{text}");
    assert!(text.contains("load -> "), "{text}");
    assert!(text.contains("Leads, not proof"), "{text}");

    let missing = eg_effects(&["--from", "api::absent"], &graph).code(2);
    assert_eq!(stdout_json(&missing)["error"]["code"], "no_match");
    let clean = eg_effects(&["--from", "api::pure"], &graph).code(2);
    assert_eq!(stdout_json(&clean)["error"]["code"], "no_effects");
    eg_effects(&["--limit", "0"], &graph).code(1);
    eg_effects(&["--from", "api::load", "--max-depth", "33"], &graph).code(1);
    eg_effects(&["--also", "wire=ureq"], &graph).code(1);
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
fn history_graphs_answer_for_head_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn gone() {\n    std::process::exit(1)\n}\n",
    )
    .unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "nova@example.invalid"]);
    git(&repo, &["config", "user.name", "Nova"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn kept() {\n    std::env::var(\"X\").ok();\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "two"]);
    let graph = dir.path().join("g.jsonl");
    eg_scan("scan-history", &repo, &graph);
    let json = stdout_json(&eg_effects(&[], &graph).success());
    let rows = json["result"]["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{json}");
    assert_eq!(rows[0]["symbol_name"], "kept");
}
