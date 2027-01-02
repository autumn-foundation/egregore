//! `eg resolve-frames` on frames that have a name and no `file:line`, as a
//! release build prints them (issue #839).
//!
//! The backtraces are recorded from programs with the sources below, built with
//! `cargo build --release` by rustc 1.95.0 and 1.100.1. The two print other
//! names for the same function.

#![allow(missing_docs)]

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use aletheia_egregore::ir::{EdgeLabel, GraphRecord, NodeKind};
use aletheia_egregore::{log_graph, log_resolve, scan_repository};

const MANIFEST: &str = "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

const STORE: &str = r#"use std::fmt;
pub struct Pool(pub u32);
pub struct Gen<T>(pub T);
pub trait Job {
    fn run(&self);
    fn deflt(&self) { self.run(); }
}
impl Job for Pool {
    fn run(&self) { self.inherent(3); }
}
impl Pool {
    pub fn inherent(&self, n: u32) { Gen(n).gen_m(); }
}
impl<T: Copy + Into<u64>> Gen<T> {
    pub fn gen_m(&self) { println!("{self}"); }
}
impl<T: Copy + Into<u64>> fmt::Display for Gen<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        generic(self.0.into(), |x| nested(x));
        write!(f, "g")
    }
}
pub fn generic<F: Fn(u64)>(n: u64, f: F) { f(n); }
pub fn nested(n: u64) {
    fn helper(n: u64) { mac::made(n); }
    helper(n);
}
pub mod mac {
    macro_rules! mk { ($n:ident) => { pub fn $n(n: u64) { crate::deep::inner::go(n as u32) } } }
    mk!(made);
}
"#;

const APP: &[(&str, &str)] = &[
    ("Cargo.toml", MANIFEST),
    (
        "src/lib.rs",
        "pub mod store;\npub mod deep;\npub fn load() {}\n",
    ),
    ("src/deep/mod.rs", "pub mod inner;\n"),
    (
        "src/deep/inner.rs",
        "pub fn go(n: u32) { if n < 100 { panic!(\"deep\") } }\n",
    ),
    ("src/store.rs", STORE),
    (
        "src/main.rs",
        "fn load() {}\nfn step(p: &dyn my_app::store::Job) { p.deflt(); }\nfn main() { load(); step(&my_app::store::Pool(3)); }\n",
    ),
    (
        "src/bin/other-tool.rs",
        "fn load() { panic!(\"bin\") }\nfn main() { load(); }\n",
    ),
];

/// What each frame of `backtrace` resolves to: `resolution path:line` for each
/// target, sorted. A frame without an edge is `external`.
fn places(files: &[(&str, &str)], backtrace: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, text) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        fs::write(path, text).expect("write");
    }
    let mut records = scan_repository(dir.path())
        .expect("scan")
        .records()
        .to_vec();
    records.extend(log_records(dir.path(), backtrace));
    let result = log_resolve::resolve_frames(&records, None);
    records.extend(result.records);

    let place = |id: &str| {
        records.iter().find_map(|record| match record {
            GraphRecord::Node {
                id: other,
                kind: NodeKind::Symbol,
                repo_relative_path,
                span,
                ..
            } if other == id => {
                let line = span.as_ref().expect("span").start_line;
                Some(format!(
                    "{}:{line}",
                    repo_relative_path.as_deref().expect("path")
                ))
            }
            _ => None,
        })
    };
    (0..backtrace.len())
        .map(|index| {
            let mut targets: Vec<String> = records
                .iter()
                .filter_map(|record| match record {
                    GraphRecord::Edge {
                        label: EdgeLabel::FrameResolvesTo,
                        target,
                        frame_index: Some(at),
                        frame_resolution: Some(resolution),
                        ..
                    } if *at as usize == index => {
                        let place = place(target).unwrap_or_default();
                        Some(
                            format!("{} {place}", resolution.as_str())
                                .trim_end()
                                .to_owned(),
                        )
                    }
                    _ => None,
                })
                .collect();
            targets.sort_unstable();
            if targets.is_empty() {
                "external".to_owned()
            } else {
                targets.join(", ")
            }
        })
        .collect()
}

fn log_records(root: &Path, backtrace: &[&str]) -> Vec<GraphRecord> {
    let mut log =
        "thread 'main' (1) panicked at src/x.rs:2:17:\nboom\nstack backtrace:\n".to_owned();
    for (index, name) in backtrace.iter().enumerate() {
        writeln!(log, "{index:4}: {name}").expect("write");
    }
    let path = root.join("app.log");
    fs::write(&path, log).expect("write log");
    log_graph::scan_log_records(&path, root, "demo", "2026-07-01T00:00:00Z", false)
        .expect("scan log")
        .records
}

/// Fails for each frame that does not resolve to its place.
fn check(files: &[(&str, &str)], expected: &[(&str, &str)]) {
    let frames: Vec<&str> = expected.iter().map(|(frame, _)| *frame).collect();
    let found = places(files, &frames);
    let wrong: Vec<String> = expected
        .iter()
        .zip(&found)
        .filter(|((_, place), found)| place != found)
        .map(|((frame, place), found)| format!("{frame}\n  expected {place}\n  found    {found}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_frame_goes_to_the_function_with_its_whole_path() {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
        (
            "src/main.rs",
            "mod store;\nfn load() {}\nfn main() {\n    load();\n    store::load();\n}\n",
        ),
        ("src/store.rs", "pub fn load() { panic!(\"boom\"); }\n"),
    ];
    check(
        &files,
        &[
            ("__rustc::rust_begin_unwind", "external"),
            ("core::panicking::panic_fmt", "external"),
            ("app::store::load", "resolved src/store.rs:1"),
            ("app::main", "resolved src/main.rs:3"),
            ("app::load", "resolved src/main.rs:2"),
            // Another function with the name of one in the code.
            ("hyper::load", "unresolved"),
            ("hyper::proto::h1::load", "unresolved"),
            ("app::cache::load", "unresolved"),
            ("<app::store::Pool as app::Job>::load", "unresolved"),
            // The C function that starts the program.
            ("0x55e556492145 - main", "external"),
            ("0x55e556491f95 - _start", "unresolved"),
            ("0x0 - <unknown>", "unresolved"),
        ],
    );
}

/// The program of ripgrep, and a library with another name than its package
/// (issue #872).
#[test]
fn a_target_with_another_name_than_its_package_resolves() {
    let store = "pub struct Pool;\npub trait Job { fn go(&self); }\nimpl Job for Pool { fn go(&self) {} }\n\
                 pub fn load() { panic!(\"boom\"); }\n";
    let files = |targets: &str| {
        format!("[package]\nname = \"ripgrep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{targets}")
    };
    let manifest = files("[[bin]]\nname = \"rg\"\npath = \"src/main.rs\"\n");
    let main = "mod store;\nfn main() { store::load(); }\n";
    check(
        &[
            ("Cargo.toml", &manifest),
            ("src/main.rs", main),
            ("src/store.rs", store),
        ],
        &[
            ("rg::store::load", "resolved src/store.rs:4"),
            (
                "<rg::store::Pool as rg::store::Job>::go",
                "resolved src/store.rs:3",
            ),
            ("rg::main", "resolved src/main.rs:2"),
            ("rg::load", "unresolved"),
            ("grep::store::load", "unresolved"),
            ("ripgrep::main", "unresolved"),
        ],
    );

    // The names of symbols do not have the modules below `crates/core`.
    let manifest = files(
        "[lib]\nname = \"engine\"\n[[bin]]\nname = \"rg\"\npath = \"crates/core/main.rs\"\n\
         [[bin]]\nname = \"rg-dump\"\npath = \"src/dump.rs\"\n",
    );
    check(
        &[
            ("Cargo.toml", &manifest),
            (
                "src/lib.rs",
                "pub mod store;\npub mod dump;\npub fn load() {}\n",
            ),
            ("src/store.rs", store),
            ("src/dump.rs", "fn load() {}\nfn main() { load(); }\n"),
            (
                "crates/core/main.rs",
                "mod flags;\nfn load() {}\nfn main() {}\n",
            ),
            ("crates/core/flags/mod.rs", store),
        ],
        &[
            ("rg::main", "resolved crates/core/main.rs:3"),
            ("rg::load", "resolved crates/core/main.rs:2"),
            ("rg::flags::load", "resolved crates/core/flags/mod.rs:4"),
            (
                "<rg::flags::Pool as rg::flags::Job>::go",
                "resolved crates/core/flags/mod.rs:3",
            ),
            ("rg_dump::main", "resolved src/dump.rs:2"),
            ("rg_dump::load", "resolved src/dump.rs:1"),
            // The library has that file as a module too.
            ("engine::dump::load", "resolved src/dump.rs:1"),
            ("engine::load", "resolved src/lib.rs:3"),
            ("engine::store::load", "resolved src/store.rs:4"),
            (
                "<engine::store::Pool as engine::store::Job>::go",
                "resolved src/store.rs:3",
            ),
            ("engine::flags::load", "unresolved"),
        ],
    );
}

#[test]
fn a_backtrace_of_rustc_1_100_resolves() {
    check(
        APP,
        &[
            ("my_app::deep::inner::go", "resolved src/deep/inner.rs:1"),
            // A macro makes it, so the scan does not have it.
            ("my_app::store::mac::made", "unresolved"),
            ("my_app::store::nested::helper", "resolved src/store.rs:25"),
            ("my_app::store::nested", "resolved src/store.rs:24"),
            (
                "my_app::store::generic::<<my_app::store::Gen<u32> as core::fmt::Display>::fmt::{closure#0}>",
                "resolved src/store.rs:23",
            ),
            (
                "<my_app::store::Gen<u32> as core::fmt::Display>::fmt",
                "resolved src/store.rs:18",
            ),
            ("core::fmt::write", "external"),
            (
                "<my_app::store::Gen<u32>>::gen_m",
                "resolved src/store.rs:15",
            ),
            (
                "<my_app::store::Pool>::inherent",
                "resolved src/store.rs:12",
            ),
            (
                "<my_app::store::Pool as my_app::store::Job>::run",
                "resolved src/store.rs:9",
            ),
            // `Pool` does not have it, so it is the one of the trait.
            (
                "<my_app::store::Pool as my_app::store::Job>::deflt",
                "resolved src/store.rs:6",
            ),
            ("my_app::step", "resolved src/main.rs:2"),
            ("other_tool::load", "resolved src/bin/other-tool.rs:1"),
            // The library and the main program are two crates with one name.
            (
                "my_app::load",
                "ambiguous src/lib.rs:3, ambiguous src/main.rs:1",
            ),
        ],
    );
}

#[test]
fn a_backtrace_of_rustc_1_95_resolves() {
    check(
        APP,
        &[
            ("my_app::store::nested::helper", "resolved src/store.rs:25"),
            ("my_app::store::generic", "resolved src/store.rs:23"),
            (
                "<my_app::store::Gen<T> as core::fmt::Display>::fmt",
                "resolved src/store.rs:18",
            ),
            ("my_app::store::Gen<T>::gen_m", "resolved src/store.rs:15"),
            ("my_app::store::Pool::inherent", "resolved src/store.rs:12"),
            (
                "<my_app::store::Pool as my_app::store::Job>::run",
                "resolved src/store.rs:9",
            ),
            ("my_app::store::Job::deflt", "resolved src/store.rs:6"),
            ("my_app::step::{{closure}}", "resolved src/main.rs:2"),
        ],
    );
}

#[test]
fn a_full_backtrace_resolves_without_its_addresses_and_hashes() {
    check(
        APP,
        &[
            (
                "    0x55e5564b92e1 - <<std[487760b4f280168c]::sys::backtrace::BacktraceLock>::print::DisplayBacktrace as core[dae7ea8d17805511]::fmt::Display>::fmt",
                "external",
            ),
            (
                "    0x55e5564a3b3d - __rustc[488137f9e312a25f]::rust_begin_unwind",
                "external",
            ),
            (
                "    0x55e5564922f0 - my_app[75c470ab173128bd]::deep::inner::go",
                "resolved src/deep/inner.rs:1",
            ),
            (
                "    0x55e556492290 - <my_app[75c470ab173128bd]::store::Pool>::inherent",
                "resolved src/store.rs:12",
            ),
            (
                "    0x56155fd2250c - <my_app::store::Pool as my_app::store::Job>::run::h172704c319572b09",
                "resolved src/store.rs:9",
            ),
            (
                "    0x56155fd22406 - my_app::step::h72d18d814ed3d0b3",
                "resolved src/main.rs:2",
            ),
            (
                "    0x56155fd22399 - std::rt::lang_start::{{closure}}::hc34dc8802ddb0f03",
                "external",
            ),
        ],
    );
}

const BLOCKS: &str = r#"pub mod a {
    pub struct P(pub u8);
    impl PartialEq for P {
        fn eq(&self, _: &P) -> bool { true }
    }
    impl PartialEq<u8> for P {
        fn eq(&self, _: &u8) -> bool { true }
    }
    impl From<P> for std::io::Error {
        fn from(_: P) -> Self { std::io::Error::other("x") }
    }
    impl<'a, T: Copy> super::Tr<'a> for &'a T where T: Send {
        fn d(&self) {}
    }
    impl super::Tr<'_> for [u8; 4] {
        fn d(&self) { fn inn() {} inn(); }
    }
    impl super::Tr<'_> for dyn Fn(u8) -> u8 + Send {
        fn d(&self) {}
    }
    impl super::Tr<'_> for (u8, P) {
        fn d(&self) {}
    }
    impl super::b::B<u8, 3> {
        pub fn late(&self) {}
    }
}
pub mod b { pub struct B<T, const N: usize>(pub T); }
pub trait Tr<'a> { fn d(&self); }
#[no_mangle] pub extern "C-unwind" fn exported() {}
pub static F: fn() = || {};
"#;

#[test]
fn every_kind_of_impl_block_resolves() {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"f\"\nversion = \"0.1.0\"\n",
        ),
        ("src/lib.rs", BLOCKS),
    ];
    check(
        &files,
        &[
            // rustc 1.95.0
            ("<(u8,f::a::P) as f::Tr>::d", "resolved src/lib.rs:22"),
            (
                "<f::a::P as core::cmp::PartialEq<u8>>::eq",
                "resolved src/lib.rs:7",
            ),
            (
                "<f::a::P as core::cmp::PartialEq>::eq",
                "resolved src/lib.rs:4",
            ),
            (
                "f::a::<impl core::convert::From<f::a::P> for std::io::error::Error>::from",
                "resolved src/lib.rs:10",
            ),
            ("f::a::<impl f::Tr for &T>::d", "resolved src/lib.rs:13"),
            (
                "f::a::<impl f::Tr for [u8; 4]>::d",
                "resolved src/lib.rs:16",
            ),
            (
                "f::a::<impl f::Tr for [u8; 4]>::d::inn",
                "resolved src/lib.rs:16",
            ),
            (
                "f::a::<impl f::b::B<u8,3_usize>>::late",
                "resolved src/lib.rs:25",
            ),
            ("core::ops::function::FnOnce::call_once", "external"),
            // rustc 1.100.1
            ("<&u8 as f::Tr>::d", "resolved src/lib.rs:13"),
            ("<(u8, f::a::P) as f::Tr>::d", "resolved src/lib.rs:22"),
            ("<[u8; 4] as f::Tr>::d", "resolved src/lib.rs:16"),
            (
                "<core::io::error::Error as core::convert::From<f::a::P>>::from",
                "resolved src/lib.rs:10",
            ),
            ("<f::b::B<u8, 3>>::late", "resolved src/lib.rs:25"),
            (
                "<f::F::{closure#0} as core::ops::function::FnOnce<()>>::call_once",
                "resolved src/lib.rs:31",
            ),
            ("exported", "resolved src/lib.rs:30"),
            (
                "<dyn core::ops::function::Fn<(u8,), Output = u8> + core::marker::Send as f::Tr>::d",
                "resolved src/lib.rs:19",
            ),
        ],
    );
}

#[test]
fn a_type_is_told_from_another_with_its_name() {
    let files = [
        ("Cargo.toml", "[workspace]\nmembers = [\"one\", \"two\"]\n"),
        (
            "one/Cargo.toml",
            "[package]\nname = \"one\"\nversion = \"0.1.0\"\n",
        ),
        (
            "two/Cargo.toml",
            "[package]\nname = \"two\"\nversion = \"0.1.0\"\n",
        ),
        (
            "one/src/lib.rs",
            "pub mod a { pub struct S;\nimpl S { pub fn go(&self) {} }\nimpl From<std::fmt::Error> for S {\nfn from(_: std::fmt::Error) -> S { S } } }\npub mod b { pub struct S;\nimpl S { pub fn go(&self) {} pub fn only(&self) {} } }\npub mod c { use super::a::S;\nimpl S { pub fn far(&self) {} } }\npub fn run() {}\n",
        ),
        (
            "two/src/lib.rs",
            "pub struct S;\nimpl S { pub fn go(&self) {} }\npub fn run() {}\n",
        ),
    ];
    check(
        &files,
        &[
            ("<one::a::S>::go", "resolved one/src/lib.rs:2"),
            ("one::b::S::go", "resolved one/src/lib.rs:6"),
            ("two::S::go", "resolved two/src/lib.rs:2"),
            ("one::run", "resolved one/src/lib.rs:9"),
            ("two::run", "resolved two/src/lib.rs:3"),
            // The other `S` has it, so a macro made this one.
            ("<one::a::S>::only", "unresolved"),
            // `c` imports one of two types with this name. Which one is not
            // read, so it is no proof.
            ("<one::a::S>::far", "unresolved"),
            // A derive can make another `From` of the same type.
            (
                "<one::a::S as core::convert::From<core::fmt::Error>>::from",
                "resolved one/src/lib.rs:4",
            ),
            (
                "<one::a::S as core::convert::From<std::io::error::Error>>::from",
                "unresolved",
            ),
        ],
    );
}

#[test]
fn a_method_that_the_scan_does_not_have_is_not_another_one() {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
        (
            "src/lib.rs",
            "#[derive(PartialEq)]\npub struct P(u8);\nimpl PartialEq<u8> for P {\n    fn eq(&self, _: &u8) -> bool { true }\n}\nimpl std::fmt::Write for P {\n    fn write_fmt(&mut self, _: std::fmt::Arguments<'_>) -> std::fmt::Result { Ok(()) }\n}\n",
        ),
    ];
    check(
        &files,
        &[
            (
                "<app::P as core::cmp::PartialEq<u8>>::eq",
                "resolved src/lib.rs:4",
            ),
            // The derive makes this one.
            ("<app::P as core::cmp::PartialEq>::eq", "unresolved"),
            (
                "<app::P as core::fmt::Write>::write_fmt",
                "resolved src/lib.rs:7",
            ),
            ("<app::P as std::io::Write>::write_fmt", "unresolved"),
        ],
    );
}

#[test]
fn a_type_inside_another_is_told_from_one_with_its_name() {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
        (
            "src/lib.rs",
            "pub trait Job { fn go(&self); }\npub mod a { pub struct P;\nimpl super::Job for [P; 2] { fn go(&self) {} } }\npub mod b { pub struct P;\nimpl super::Job for [P; 2] { fn go(&self) {} } }\nimpl Job for (u8, a::P) { fn go(&self) {} }\nimpl Job for (u8, b::P) { fn go(&self) {} }\nimpl Job for Vec<a::P> { fn go(&self) {} }\nimpl Job for Vec<b::P> { fn go(&self) {} }\n",
        ),
    ];
    check(
        &files,
        &[
            ("<(u8, app::a::P) as app::Job>::go", "resolved src/lib.rs:6"),
            ("<(u8, app::b::P) as app::Job>::go", "resolved src/lib.rs:7"),
            (
                "<alloc::vec::Vec<app::b::P> as app::Job>::go",
                "resolved src/lib.rs:9",
            ),
            // The source writes `P` in both.
            ("<[app::a::P; 2] as app::Job>::go", "resolved src/lib.rs:3"),
            ("<[app::b::P; 2] as app::Job>::go", "resolved src/lib.rs:5"),
            ("<(u8, app::c::P) as app::Job>::go", "unresolved"),
        ],
    );
}

/// Each type of an `impl` block, and its frame by rustc 1.95.0 and 1.100.1.
/// `P` and `T` are in the modules `a` and `b`.
const FUNCTION_TYPES: &[[&str; 3]] = &[
    [
        "fn(a::P)",
        "<fn(app::a::P) as app::Job>::go",
        "<fn(app::a::P) as app::Job>::go",
    ],
    [
        "fn(b::P)",
        "<fn(app::b::P) as app::Job>::go",
        "<fn(app::b::P) as app::Job>::go",
    ],
    [
        "fn(a::P, b::P) -> a::P",
        "<fn(app::a::P,app::b::P) .> app::a::P as app::Job>::go",
        "<fn(app::a::P, app::b::P) -> app::a::P as app::Job>::go",
    ],
    [
        "fn() -> b::P",
        "<fn() .> app::b::P as app::Job>::go",
        "<fn() -> app::b::P as app::Job>::go",
    ],
    ["fn()", "<fn() as app::Job>::go", "<fn() as app::Job>::go"],
    [
        "fn(u8,) -> ()",
        "<fn(u8) as app::Job>::go",
        "<fn(u8) as app::Job>::go",
    ],
    [
        "unsafe fn(a::P)",
        "<unsafe fn(app::a::P) as app::Job>::go",
        "<unsafe fn(app::a::P) as app::Job>::go",
    ],
    [
        r#"extern "C" fn(a::P)"#,
        r#"<extern "C" fn(app::a::P) as app::Job>::go"#,
        r#"<extern "C" fn(app::a::P) as app::Job>::go"#,
    ],
    [
        r#"unsafe extern "C" fn(a::P, ...)"#,
        r#"<unsafe extern "C" fn(app::a::P, ::.) as app::Job>::go"#,
        r#"<unsafe extern "C" fn(app::a::P, ...) as app::Job>::go"#,
    ],
    [
        r#"extern "system" fn(b::P)"#,
        r#"<extern "system" fn(app::b::P) as app::Job>::go"#,
        r#"<extern "system" fn(app::b::P) as app::Job>::go"#,
    ],
    [
        "for<'x> fn(&'x a::P) -> &'x u8",
        "<fn(&app::a::P) .> &u8 as app::Job>::go",
        "<for<'a> fn(&'a app::a::P) -> &'a u8 as app::Job>::go",
    ],
    [
        "fn(x: b::P, _: u8)",
        "<fn(app::b::P,u8) as app::Job>::go",
        "<fn(app::b::P, u8) as app::Job>::go",
    ],
    [
        "fn(fn(a::P) -> u8) -> fn(b::P)",
        "<fn(fn(app::a::P) .> u8) .> fn(app::b::P) as app::Job>::go",
        "<fn(fn(app::a::P) -> u8) -> fn(app::b::P) as app::Job>::go",
    ],
    [
        "Option<fn(a::P)>",
        "<core::option::Option<fn(app::a::P)> as app::Job>::go",
        "<core::option::Option<fn(app::a::P)> as app::Job>::go",
    ],
    [
        "fn() -> !",
        "<fn() .> ! as app::Job>::go",
        "<fn() -> ! as app::Job>::go",
    ],
    [
        "Box<dyn Fn(a::P) -> u8>",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(app::a::P,)>+Output = u8> as app::Job>::go",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(app::a::P,), Output = u8>> as app::Job>::go",
    ],
    [
        "Box<dyn Fn(b::P) -> u8>",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(app::b::P,)>+Output = u8> as app::Job>::go",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(app::b::P,), Output = u8>> as app::Job>::go",
    ],
    [
        "Box<dyn Fn(a::P)>",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(app::a::P,)>+Output = ()> as app::Job>::go",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(app::a::P,), Output = ()>> as app::Job>::go",
    ],
    [
        "Box<dyn FnMut() + Send>",
        "<alloc::boxed::Box<dyn core::ops::function::FnMut<()>+Output = ()+core::marker::Send> as app::Job>::go",
        "<alloc::boxed::Box<dyn core::ops::function::FnMut<(), Output = ()> + core::marker::Send> as app::Job>::go",
    ],
    [
        "Box<dyn FnOnce(a::P, b::P) -> b::P + Send + Sync + 'static>",
        "<alloc::boxed::Box<dyn core::ops::function::FnOnce<(app::a::P,app::b::P)>+Output = app::b::P+core::marker::Sync+core::marker::Send> as app::Job>::go",
        "<alloc::boxed::Box<dyn core::ops::function::FnOnce<(app::a::P, app::b::P), Output = app::b::P> + core::marker::Send + core::marker::Sync> as app::Job>::go",
    ],
    [
        "Box<dyn Send + a::T + Sync>",
        "<alloc::boxed::Box<dyn app::a::T+core::marker::Sync+core::marker::Send> as app::Job>::go",
        "<alloc::boxed::Box<dyn app::a::T + core::marker::Send + core::marker::Sync> as app::Job>::go",
    ],
    [
        "Box<dyn (Fn(u8) -> u8) + Send>",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(u8,)>+Output = u8+core::marker::Send> as app::Job>::go",
        "<alloc::boxed::Box<dyn core::ops::function::Fn<(u8,), Output = u8> + core::marker::Send> as app::Job>::go",
    ],
    [
        "*const fn(a::P)",
        "<*const fn(app::a::P) as app::Job>::go",
        "<*const fn(app::a::P) as app::Job>::go",
    ],
    [
        "[fn(b::P);3]",
        "<[fn(app::b::P); 3] as app::Job>::go",
        "<[fn(app::b::P); 3] as app::Job>::go",
    ],
    [
        "dyn a::T",
        "<dyn app::a::T as app::Job>::go",
        "<dyn app::a::T as app::Job>::go",
    ],
    [
        "dyn b::T",
        "<dyn app::b::T as app::Job>::go",
        "<dyn app::b::T as app::Job>::go",
    ],
    [
        "dyn a::T + Send",
        "<dyn app::a::T+core::marker::Send as app::Job>::go",
        "<dyn app::a::T + core::marker::Send as app::Job>::go",
    ],
    [
        "dyn for<'x> Fn(&'x a::P) -> &'x u8",
        "<dyn core::ops::function::Fn<(&app::a::P,)>+Output = &u8 as app::Job>::go",
        "<dyn for<'a> core::ops::function::Fn<(&'a app::a::P,), Output = &'a u8> as app::Job>::go",
    ],
    [
        "dyn a::G<a::P, O = b::P>",
        "<dyn app::a::G<app::a::P>+O = app::b::P as app::Job>::go",
        "<dyn app::a::G<app::a::P, O = app::b::P> as app::Job>::go",
    ],
    [
        "dyn a::G<b::P, O=u8>",
        "<dyn app::a::G<app::b::P>+O = u8 as app::Job>::go",
        "<dyn app::a::G<app::b::P, O = u8> as app::Job>::go",
    ],
    [
        "dyn std::any::Any + Send",
        "<dyn core::any::Any+core::marker::Send as app::Job>::go",
        "<dyn core::any::Any + core::marker::Send as app::Job>::go",
    ],
    [
        "dyn Iterator<Item = a::P>",
        "<dyn core::iter::traits::iterator::Iterator+Item = app::a::P as app::Job>::go",
        "<dyn core::iter::traits::iterator::Iterator<Item = app::a::P> as app::Job>::go",
    ],
    [
        "dyn Fn((u8,a::P))",
        "<dyn core::ops::function::Fn<((u8,app::a::P),)>+Output = () as app::Job>::go",
        "<dyn core::ops::function::Fn<((u8, app::a::P),), Output = ()> as app::Job>::go",
    ],
    [
        "dyn Send",
        "<dyn core::marker::Send as app::Job>::go",
        "<dyn core::marker::Send as app::Job>::go",
    ],
    [
        "dyn Fn(&dyn a::T)",
        "<dyn core::ops::function::Fn<(&dyn app::a::T,)>+Output = () as app::Job>::go",
        "<dyn for<'a> core::ops::function::Fn<(&'a dyn app::a::T + 'a,), Output = ()> as app::Job>::go",
    ],
];

fn function_types(types: &[&str]) -> String {
    let mut source = "pub mod a { pub struct P; pub trait T {} pub trait G<X> { type O; } }\n\
         pub mod b { pub struct P; pub trait T {} }\n\
         pub trait Job { fn go(&self); }\n"
        .to_owned();
    for of in types {
        writeln!(source, "impl Job for {of} {{ fn go(&self) {{}} }}").expect("write");
    }
    source
}

/// Issue #868: types with one name in two modules, in a function pointer or a
/// trait object.
#[test]
fn a_function_type_is_told_from_another_with_its_names() {
    let types: Vec<&str> = FUNCTION_TYPES.iter().map(|[of, ..]| *of).collect();
    let source = function_types(&types);
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
        ("src/lib.rs", source.as_str()),
    ];
    let expected: Vec<String> = (0..types.len())
        .map(|index| format!("resolved src/lib.rs:{}", index + 4))
        .collect();
    for compiler in [1, 2] {
        let frames: Vec<&str> = FUNCTION_TYPES.iter().map(|row| row[compiler]).collect();
        let found = places(&files, &frames);
        for ((frame, found), expected) in frames.iter().zip(&found).zip(&expected) {
            assert_eq!(found, expected, "{frame}");
        }
    }
}

/// A macro makes the block for `b`, so the scan has only the one for `a`.
#[test]
fn a_function_type_that_the_scan_does_not_have_is_not_another_one() {
    for (of, frame) in [
        ("fn(a::P)", "<fn(app::b::P) as app::Job>::go"),
        ("fn() -> a::P", "<fn() -> app::b::P as app::Job>::go"),
        ("fn() -> a::P", "<fn() .> app::b::P as app::Job>::go"),
        ("fn(a::P)", "<unsafe fn(app::a::P) as app::Job>::go"),
        ("fn(a::P)", "<fn(app::a::P, u8) as app::Job>::go"),
        ("dyn a::T", "<dyn app::b::T as app::Job>::go"),
        (
            "dyn a::T",
            "<dyn app::a::T + core::marker::Send as app::Job>::go",
        ),
        (
            "Box<dyn Fn(a::P)>",
            "<alloc::boxed::Box<dyn core::ops::function::Fn<(app::b::P,), Output = ()>> as app::Job>::go",
        ),
        (
            "dyn Fn() -> a::P",
            "<dyn core::ops::function::Fn<(), Output = app::b::P> as app::Job>::go",
        ),
        (
            "dyn Iterator<Item = a::P>",
            "<dyn core::iter::traits::iterator::Iterator+Item = app::b::P as app::Job>::go",
        ),
    ] {
        let source = function_types(&[of]);
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", source.as_str()),
        ];
        assert_eq!(places(&files, &[frame]), ["unresolved"], "{of} and {frame}");
    }
}

#[test]
fn a_test_and_a_raw_name_resolve() {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
        (
            "src/lib.rs",
            "pub fn r#type() {}\nmod tests {\n    #[test]\n    fn checks() { fn inner() {} inner(); }\n}\n",
        ),
    ];
    check(
        &files,
        &[
            ("app::type", "resolved src/lib.rs:1"),
            ("app::r#type", "resolved src/lib.rs:1"),
            ("app::tests::checks", "resolved src/lib.rs:4"),
            ("app::tests::checks::{{closure}}", "resolved src/lib.rs:4"),
            ("app::tests::checks::inner", "resolved src/lib.rs:4"),
        ],
    );
}

#[test]
fn a_python_function_is_never_a_rust_frame() {
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
        ("src/lib.rs", "pub fn other() {}\n"),
        ("load.py", "def load():\n    pass\n"),
    ];
    check(&files, &[("app::load", "unresolved")]);
}
