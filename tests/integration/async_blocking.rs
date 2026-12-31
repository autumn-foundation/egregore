//! Tests for `eg query async-blocking`: which calls in async Rust code block
//! the executor thread, and through which synchronous functions.
//!
//! The fixture crates are scanned with the real extractor.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        ASYNC_BLOCKING_DISCLAIMER, AsyncBlockingError, AsyncBlockingOptions, AsyncBlockingReport,
        BlockingKind, BlockingRule, RepositoryIndex, async_blocking,
    },
};
use assert_cmd::Command;

fn write_repo(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"asyncfix\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    for (path, body) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

fn scan_files(files: &[(&str, &str)]) -> Vec<GraphRecord> {
    let dir = tempfile::tempdir().expect("tempdir");
    write_repo(dir.path(), files);
    aletheia_egregore::scan_repository_at_with_override(
        dir.path(),
        "2026-12-28T00:00:00Z",
        Some("async-blocking-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn ask(
    records: &[GraphRecord],
    options: &AsyncBlockingOptions<'_>,
) -> Result<AsyncBlockingReport, AsyncBlockingError> {
    async_blocking(records, &RepositoryIndex::build(records), options)
}

fn leaf(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// `function: context operation -> chain -> api kind` per row, in answer order.
fn lines(report: &AsyncBlockingReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|row| {
            assert_eq!(row.hop, row.witness.len(), "one step per hop");
            assert_eq!(row.hop > 0, row.call_edge_record_id.is_some());
            let mut chain: Vec<&str> = row.witness.iter().map(|s| leaf(&s.symbol_name)).collect();
            chain.push(&row.api);
            format!(
                "{}: {} {} -> {} {}",
                leaf(&row.symbol_name),
                row.context,
                row.operation,
                chain.join(" -> "),
                row.kind
            )
        })
        .collect()
}

fn answer_of(source: &str) -> Result<AsyncBlockingReport, AsyncBlockingError> {
    ask(
        &scan_files(&[("src/lib.rs", source)]),
        &AsyncBlockingOptions::default(),
    )
}

/// The rows of one `src/lib.rs`.
fn rows_of(source: &str) -> Vec<String> {
    match answer_of(source) {
        Ok(report) => lines(&report),
        Err(AsyncBlockingError::NoBlockingCalls { .. }) => Vec::new(),
        Err(other) => panic!("{other}: {source}"),
    }
}

/// The rows of `async fn f() { body }`, without the function's name.
fn body_rows(body: &str) -> Vec<String> {
    rows_of(&format!(
        "use std::{{fs, thread}};\nuse std::process::Command;\n\
         pub async fn f(p: &str) {{\n    {body}\n}}\n"
    ))
    .iter()
    .map(|row| row.strip_prefix("f: ").unwrap_or(row).to_owned())
    .collect()
}

#[test]
fn a_blocking_api_in_an_async_body_is_a_row() {
    for (body, expected) in [
        (
            "thread::sleep(WAIT);",
            "async_fn thread::sleep -> std::thread::sleep sleep",
        ),
        (
            "let _x = fs::read(p);",
            "async_fn fs::read -> std::fs::read fs_read",
        ),
        (
            "std::fs::write(p, \"\").unwrap();",
            "async_fn std::fs::write -> std::fs::write fs_write",
        ),
        (
            "let _s = std::net::TcpStream::connect(p);",
            "async_fn std::net::TcpStream::connect -> std::net::TcpStream::connect network",
        ),
        (
            "let _a = (p, 80).to_socket_addrs();",
            "async_fn .to_socket_addrs -> std::net::ToSocketAddrs::to_socket_addrs network",
        ),
        (
            "let _r = reqwest::blocking::get(p);",
            "async_fn reqwest::blocking::get -> reqwest::blocking::get network",
        ),
        (
            "handle.block_on(work());",
            "async_fn .block_on -> block_on block_on",
        ),
        (
            "tokio::spawn(async move { thread::sleep(WAIT) });",
            "async_block thread::sleep -> std::thread::sleep sleep",
        ),
        (
            "names.iter().map(|n| fs::read(n)).count();",
            "async_fn fs::read -> std::fs::read fs_read",
        ),
    ] {
        assert_eq!(body_rows(body), [expected], "{body}");
    }
}

#[test]
fn a_command_blocks_where_it_is_waited_for() {
    for body in [
        "Command::new(\"git\").arg(p).output().unwrap();",
        "let mut c = Command::new(\"git\"); c.arg(p); c.output().unwrap();",
        "let c = &mut Command::new(\"git\"); c.output().unwrap();",
    ] {
        assert_eq!(
            body_rows(body),
            ["async_fn .output -> std::process::Command::output process"],
            "{body}"
        );
    }
    assert_eq!(
        body_rows("let mut child = Command::new(\"git\").spawn().unwrap(); child.wait().unwrap();"),
        ["async_fn .wait -> std::process::Child::wait process"]
    );
    // Building or starting one does not wait, and any type can have `output`.
    for body in [
        "let _c = Command::new(\"git\").arg(p);",
        "let _c = Command::new(\"git\").spawn();",
        "let _x = report.output();",
        "let _o = std::fs::OpenOptions::new();",
        "let c = Command::new(\"git\"); { let c = report(); c.output(); }",
        "tokio::process::Command::new(\"git\").output().await.unwrap();",
    ] {
        assert_eq!(body_rows(body), Vec::<String>::new(), "{body}");
    }
    assert_eq!(
        rows_of("pub async fn f(c: &mut Report) { c.output(); }"),
        Vec::<String>::new()
    );
    // The command comes from a function or a parameter.
    assert_eq!(
        rows_of(
            "use std::process::Command;\n\
             fn git() -> Command { Command::new(\"git\") }\n\
             fn run(cmd: &mut Command) -> bool { cmd.status().is_ok() }\n\
             pub async fn f() { git().arg(\"log\").output().unwrap(); }\n\
             pub async fn g() { run(&mut git()); }\n"
        ),
        [
            "f: async_fn .output -> std::process::Command::output process",
            "g: async_fn run -> run -> std::process::Command::status process",
        ]
    );
}

#[test]
fn a_file_builder_blocks_where_it_opens_the_file() {
    for (body, expected) in [
        (
            "fs::OpenOptions::new().append(true).open(p).unwrap();",
            "async_fn .open -> std::fs::OpenOptions::open fs_write",
        ),
        (
            "let o = fs::File::options(); o.open(p).unwrap();",
            "async_fn .open -> std::fs::OpenOptions::open fs_write",
        ),
        (
            "fs::DirBuilder::new().create(p).unwrap();",
            "async_fn .create -> std::fs::DirBuilder::create fs_write",
        ),
    ] {
        assert_eq!(body_rows(body), [expected], "{body}");
    }
    // `tokio::fs::DirBuilder::create` has this shape.
    assert_eq!(
        body_rows("let b = fs::DirBuilder::new(); spawn_blocking(move || b.create(p)).await;"),
        Vec::<String>::new()
    );
}

#[test]
fn what_runs_elsewhere_is_counted_and_not_listed() {
    for body in [
        "tokio::task::spawn_blocking(move || thread::sleep(WAIT)).await;",
        "tokio::task::block_in_place(|| thread::sleep(WAIT));",
        "thread::spawn(|| thread::sleep(WAIT));",
        "tokio::task::spawn_blocking(|| { names.iter().map(|n| fs::read(n)).count() });",
        "tokio::task::spawn_blocking(|| load());",
    ] {
        let source = format!(
            "use std::{{fs, thread}};\nfn load() {{ fs::read(\"a\").unwrap(); }}\n\
             pub async fn f() {{ {body} }}\n"
        );
        let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) = answer_of(&source) else {
            panic!("{body}");
        };
        assert_eq!(
            (coverage.offloaded_call_count, coverage.unjudged_call_count),
            (1, 0),
            "{body}"
        );
    }
    let source = "pub async fn f() { register(|| std::fs::read(\"a\")); }";
    let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) = answer_of(source) else {
        panic!("a closure that something unknown calls is not known to block");
    };
    assert_eq!(coverage.unjudged_call_count, 1);
    assert_eq!(coverage.async_function_count, 1);
}

#[test]
fn async_apis_and_synchronous_code_are_quiet() {
    for body in [
        "tokio::time::sleep(WAIT).await;",
        "tokio::fs::read(p).await.unwrap();",
        "let _l = std::net::TcpListener::bind(p);",
        "let _now = std::time::Instant::now();",
        "let _v = std::env::var(p);",
    ] {
        assert_eq!(body_rows(body), Vec::<String>::new(), "{body}");
    }
    assert_eq!(
        answer_of("pub fn f() { std::thread::sleep(WAIT) }"),
        Err(AsyncBlockingError::NoAsyncCode {
            unreadable_function_count: 0
        })
    );
}

/// The layers of a small service: the async code is two calls away from the
/// file it reads.
const SERVICE: [(&str, &str); 3] = [
    ("src/lib.rs", "pub mod api;\npub mod store;\n"),
    (
        "src/store.rs",
        "pub fn load(key: &str) -> Vec<u8> { read_page(key) }\n\
         fn read_page(key: &str) -> Vec<u8> { std::fs::read(key).unwrap() }\n\
         pub async fn load_async(key: &str) -> Vec<u8> { std::fs::read(key).unwrap() }\n\
         pub fn read_later(key: String) { std::thread::spawn(move || std::fs::read(key)); }\n\
         pub fn load_later(key: String) { tokio::task::spawn_blocking(move || read_page(&key)); }\n",
    ),
    (
        "src/api.rs",
        "use crate::store::{load, load_async, load_later};\n\
         pub async fn get(key: &str) -> Vec<u8> { load(key) }\n\
         pub async fn get_twice(key: &str) { load(key); load(key); }\n\
         pub async fn get_async(key: &str) -> Vec<u8> { load_async(key).await }\n\
         pub async fn get_later(key: &str) { load_later(key.to_owned()) }\n\
         pub async fn start(key: String) { crate::store::read_later(key) }\n\
         pub fn get_sync(key: &str) -> Vec<u8> { load(key) }\n",
    ),
];

#[test]
fn the_walk_goes_through_synchronous_functions_and_stops_at_async_ones() {
    let report = ask(&scan_files(&SERVICE), &AsyncBlockingOptions::default()).expect("answer");
    assert_eq!(
        lines(&report),
        [
            "load_async: async_fn std::fs::read -> std::fs::read fs_read",
            "get: async_fn load -> load -> read_page -> std::fs::read fs_read",
            "get_twice: async_fn load -> load -> read_page -> std::fs::read fs_read",
        ],
        "get_async only awaits, get_later and start hand the read to another thread, get_sync is not async"
    );
    assert_eq!(report.rows[2].site_count, 2);
    assert_eq!(report.coverage.async_function_count, 6);
    assert_eq!((report.function_count, report.total_row_count), (3, 3));
    assert_eq!(report.kind_counts.get("fs_read"), Some(&3));
}

/// The worst kind names the row. The others are not lost.
#[test]
fn a_call_that_blocks_in_several_ways_is_one_row_with_every_kind() {
    let records = scan_files(&[(
        "src/lib.rs",
        "fn sync() { std::fs::read(\"a\").unwrap(); send(); }\n\
         fn send() { std::net::TcpStream::connect(\"a\").unwrap(); }\n\
         pub async fn f() { sync() }\n",
    )]);
    let base = AsyncBlockingOptions::default();
    let kinds = ["network", "fs_read"];
    let report = ask(&records, &base).expect("answer");
    assert_eq!(
        lines(&report),
        ["f: async_fn sync -> sync -> send -> std::net::TcpStream::connect network"]
    );
    assert_eq!(report.rows[0].reached_kinds, kinds);
    let reads = AsyncBlockingOptions {
        kinds: &[BlockingKind::FsRead],
        ..base
    };
    let report = ask(&records, &reads).expect("answer");
    assert_eq!(
        lines(&report),
        ["f: async_fn sync -> sync -> std::fs::read fs_read"]
    );
    assert_eq!(report.rows[0].reached_kinds, kinds);
}

/// Issue #803: `AssertUnwindSafe` wraps a closure and does not call it.
#[test]
fn a_closure_in_a_wrapper_runs_where_the_call_around_it_says() {
    let ask = |body: &str| {
        answer_of(&format!(
            "use std::panic::{{AssertUnwindSafe, AssertUnwindSafe as Safe, catch_unwind}};\n\
             fn off<F: FnOnce() + Send>(work: F) {{\n\
                 tokio::task::spawn_blocking(AssertUnwindSafe(work));\n\
             }}\n\
             fn here<F: FnOnce()>(work: F) {{ catch_unwind(AssertUnwindSafe(work)).ok(); }}\n\
             fn keep<F: FnOnce()>(work: F) {{ let _later = AssertUnwindSafe(work); }}\n\
             fn now<F: FnOnce()>(work: F) {{ AssertUnwindSafe(work)(); }}\n\
             pub async fn f() {{ {body} }}\n\
             pub async fn anchor() {{ std::process::Command::new(\"git\").output(); }}\n"
        ))
        .expect("the anchor row")
    };
    // (rows, offloaded, unjudged), the row of `anchor` left out.
    for (body, expected) in [
        ("let _w = std::panic::AssertUnwindSafe(CLOSURE);", (0, 0, 1)),
        (
            "tokio::task::spawn_blocking(std::panic::AssertUnwindSafe(CLOSURE)).await;",
            (0, 1, 0),
        ),
        (
            "std::panic::catch_unwind(std::panic::AssertUnwindSafe(CLOSURE));",
            (1, 0, 0),
        ),
        ("let _w = Safe(CLOSURE);", (0, 0, 1)),
        (
            "tokio::task::spawn_blocking(Safe(CLOSURE)).await;",
            (0, 1, 0),
        ),
        ("catch_unwind(Safe(CLOSURE));", (1, 0, 0)),
        ("off(AssertUnwindSafe(CLOSURE));", (0, 1, 0)),
        ("off(CLOSURE);", (0, 1, 0)),
        ("here(CLOSURE);", (1, 0, 0)),
        ("keep(CLOSURE);", (0, 0, 1)),
        ("AssertUnwindSafe(CLOSURE)();", (1, 0, 0)),
        ("Safe(CLOSURE)();", (1, 0, 0)),
        ("now(CLOSURE);", (1, 0, 0)),
    ] {
        let report = ask(&body.replace("CLOSURE", "|| std::thread::sleep(WAIT)"));
        let coverage = &report.coverage;
        assert_eq!(
            (
                report.total_row_count - 1,
                coverage.offloaded_call_count,
                coverage.unjudged_call_count
            ),
            expected,
            "{body}"
        );
    }
}

/// `mcp::run_tool_off_the_workers` in this repository has this shape.
#[test]
fn a_closure_given_to_a_function_of_the_repository_runs_where_that_calls_it() {
    let helpers = "async fn off<F: FnOnce()>(work: F) {\n\
             tokio::task::spawn_blocking(move || { work(); }).await.unwrap();\n\
         }\n\
         async fn pass<F>(name: &str, work: F) where F: FnOnce() + Send {\n\
             trace(name); tokio::task::spawn_blocking(work).await.unwrap();\n\
         }\n\
         fn here<F: FnOnce()>(work: F) { work() }\n\
         async fn direct(work: impl FnOnce() + Send) {\n\
             tokio::task::spawn_blocking(move || work()).await.unwrap();\n\
         }\n\
         fn both<F: Fn()>(work: F) { work(); std::thread::spawn(work); }\n\
         pub mod a { pub fn run<F: FnOnce()>(work: F) { work() } }\n\
         pub mod b { pub fn run<F: FnOnce()>(work: F) { std::thread::spawn(work); } }\n\
         fn keep<F: FnOnce()>(work: F) { REGISTRY.push(work) }\n";
    let ask = |body: &str| {
        answer_of(&format!(
            "{helpers}pub async fn f() {{ {body} }}\n\
             pub async fn anchor() {{ std::thread::sleep(WAIT) }}\n"
        ))
        .expect("the anchor row")
    };
    let report = ask("off(|| { std::fs::read(\"a\").unwrap(); }).await");
    assert_eq!(report.total_row_count, 1);
    assert_eq!(report.coverage.offloaded_call_count, 1);

    let report = ask("here(|| { std::fs::read(\"a\").unwrap(); })");
    assert_eq!(
        lines(&report)[1],
        "f: async_fn std::fs::read -> std::fs::read fs_read"
    );

    // Handed on by name, as in `tokio::fs::asyncify`.
    let report = ask("pass(\"a\", || { std::fs::read(\"a\").unwrap(); }).await");
    assert_eq!(report.total_row_count, 1);
    assert_eq!(report.coverage.offloaded_call_count, 1);

    let report = ask("direct(|| { std::fs::read(\"a\").unwrap(); }).await");
    assert_eq!(report.coverage.offloaded_call_count, 1);

    // Stored, called on both threads, one of two of that name, or a method
    // that only shares its name with a function of the repository.
    for (body, count) in [
        ("keep(|| { std::fs::read(\"a\").unwrap(); })", 1),
        ("both(|| { std::fs::read(\"a\").unwrap(); })", 1),
        (
            "a::run(|| { std::fs::read(\"a\").unwrap(); }); \
             b::run(|| { std::fs::read(\"a\").unwrap(); });",
            2,
        ),
        (
            "here(|| {}); pool.here(|| { std::fs::read(\"a\").unwrap(); });",
            1,
        ),
    ] {
        let report = ask(body);
        assert_eq!(report.total_row_count, 1, "{body}");
        assert_eq!(report.coverage.unjudged_call_count, count, "{body}");
    }
}

/// The graph keeps one edge per callee, so two calls of one name that differ
/// in thread and in receiver leave the edge open.
#[test]
fn an_edge_that_fits_calls_on_two_threads_is_not_guessed() {
    let store =
        "pub struct A;\nimpl A { pub fn save(&self) { std::fs::write(\"a\", \"\").unwrap(); } }\n";
    let ask = |body: &str| {
        answer_of(&format!(
            "{store}pub async fn f(a: &A, o: Other) {{ {body} }}\n"
        ))
    };
    let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) =
        ask("a.save(); tokio::task::spawn_blocking(move || o.save());")
    else {
        panic!("which `save` is on the worker is not known");
    };
    assert_eq!(coverage.unproven_call_count, 1);
    // On one thread it does not matter which of them it is.
    let report = ask("a.save(); o.save();").expect("answer");
    assert_eq!(
        lines(&report),
        ["f: async_fn .save -> save -> std::fs::write fs_write"]
    );
}

/// An imported name, a method or a re-export next to a path that spells the
/// callee out is still a call.
#[test]
fn a_call_beside_a_spelled_out_one_is_not_dropped() {
    let source = |body: &str| {
        format!(
            "use crate::store::load;\nuse crate::prelude::load as again;\n\
             pub mod prelude {{ pub use crate::store::load; }}\n\
             pub struct A;\n\
             impl A {{ pub fn save(&self) {{ std::fs::write(\"a\", \"\").unwrap(); }} }}\n\
             pub mod store {{ pub fn load() {{ std::fs::read(\"a\").unwrap(); }} }}\n\
             pub async fn f(a: &A, b: A) {{ {body} }}\n"
        )
    };
    // Both are the callee, so each thread is known.
    let report = answer_of(&source(
        "load(); tokio::task::spawn_blocking(|| crate::store::load());",
    ))
    .expect("the imported call blocks the worker");
    assert_eq!(
        lines(&report),
        ["f: async_fn load -> load -> std::fs::read fs_read"]
    );
    assert_eq!(report.coverage.offloaded_call_count, 1);
    // Whether the first is the callee is open.
    for body in [
        "crate::prelude::load(); tokio::task::spawn_blocking(|| crate::store::load());",
        "a.save(); tokio::task::spawn_blocking(move || crate::A::save(&b));",
        "let load = pick(); load(); tokio::task::spawn_blocking(|| crate::store::load());",
    ] {
        let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) = answer_of(&source(body))
        else {
            panic!("{body}");
        };
        assert_eq!(
            (coverage.offloaded_call_count, coverage.unproven_call_count),
            (0, 1),
            "{body}"
        );
    }
    // A path that is another function of the repository is not this one.
    let report = answer_of(
        "pub mod a { pub fn load() {} }\n\
         pub mod b { pub fn load() { std::fs::read(\"a\").unwrap(); } }\n\
         pub async fn f() { crate::b::load(); spawn_blocking(|| crate::a::load()); }\n",
    )
    .expect("answer");
    assert_eq!(
        lines(&report),
        ["f: async_fn crate::b::load -> load -> std::fs::read fs_read"]
    );
    assert_eq!(report.coverage.unproven_call_count, 0);
}

/// A renamed import is the function it names, wherever a name is read.
#[test]
fn a_renamed_import_hides_nothing() {
    let store = "pub fn load() { std::fs::read(\"a\").unwrap(); }\n\
         pub fn git() -> std::process::Command { std::process::Command::new(\"git\") }\n\
         pub fn aside(work: impl FnOnce() + Send) { tokio::task::spawn_blocking(work); }\n";
    let ask = |source: &str| {
        let lib = format!("{source}\npub mod store;\n");
        ask(
            &scan_files(&[("src/lib.rs", &lib), ("src/store.rs", store)]),
            &AsyncBlockingOptions::default(),
        )
    };
    for (source, expected) in [
        (
            "use crate::store::load as read_config;\npub async fn f() { read_config(); }",
            "f: async_fn read_config -> load -> std::fs::read fs_read",
        ),
        (
            "use crate::store::load as read_config;\nfn mid() { read_config(); }\n\
             pub async fn f() { mid(); }",
            "f: async_fn mid -> mid -> load -> std::fs::read fs_read",
        ),
        (
            "use crate::store::git as tool;\npub async fn f() { tool().output().unwrap(); }",
            "f: async_fn .output -> std::process::Command::output process",
        ),
    ] {
        let report = ask(source).unwrap_or_else(|error| panic!("{error}: {source}"));
        assert_eq!(lines(&report), [expected], "{source}");
    }
    for source in [
        "use crate::store::aside as go;\npub async fn f() { go(|| crate::store::load()); }",
        "use tokio::task::spawn_blocking as go;\n\
         pub async fn f() { go(|| crate::store::load()).await; }",
    ] {
        let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) = ask(source) else {
            panic!("{source}");
        };
        assert_eq!(
            (coverage.offloaded_call_count, coverage.unjudged_call_count),
            (1, 0),
            "{source}"
        );
    }
}

/// `ureq::get` only builds the request.
#[test]
fn a_request_blocks_where_it_is_sent() {
    for (body, api) in [
        ("ureq::get(p).set(\"a\", \"b\").call();", "call"),
        (
            "let r = ureq::post(p); r.send_string(\"a\");",
            "send_string",
        ),
    ] {
        assert_eq!(
            body_rows(body),
            [format!("async_fn .{api} -> ureq::Request::{api} network")],
            "{body}"
        );
    }
    for body in [
        "let r = ureq::get(p); spawn_blocking(move || r.call());",
        "let _r = ureq::get(p);",
    ] {
        assert_eq!(body_rows(body), Vec::<String>::new(), "{body}");
    }
}

/// Another thing of the same name does not make an edge doubtful.
#[test]
fn a_call_that_cannot_be_the_callee_says_nothing_about_its_thread() {
    let store = "use store::load;\n\
         pub mod store { pub fn load() { std::fs::read(\"a\").unwrap(); } }\n";
    for body in [
        "o.load(); tokio::task::spawn_blocking(|| load());",
        "external::load(); tokio::task::spawn_blocking(|| crate::store::load());",
    ] {
        let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) =
            answer_of(&format!("{store}pub async fn f(o: Other) {{ {body} }}\n"))
        else {
            panic!("{body}");
        };
        assert_eq!(
            (coverage.offloaded_call_count, coverage.unproven_call_count),
            (1, 0),
            "{body}"
        );
    }
}

#[test]
fn a_row_names_the_first_way_the_call_is_written() {
    assert_eq!(
        rows_of(
            "pub struct A;\nimpl A { fn save(&self) { std::fs::write(\"a\", \"\").unwrap(); }\n\
             pub async fn f(&self) { self.save(); Self::save(self); } }\n"
        ),
        ["f: async_fn .save -> save -> std::fs::write fs_write"]
    );
}

#[test]
fn a_name_that_the_source_does_not_prove_is_counted() {
    let unproven = |source: &str| match answer_of(source) {
        Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) => coverage.unproven_call_count,
        other => panic!("{other:?}: {source}"),
    };
    // No import, a local that shadows the import, a type of the function's own.
    for source in [
        "pub async fn f() { fs::read(\"a\"); }",
        "use std::thread::sleep;\npub async fn f(sleep: fn(u8)) { sleep(1); }",
        "use std::fs::File;\npub async fn f<File: Make>() { File::open(\"a\"); }",
        // Stored without its spaces, the parameter has the type `:::krate::Id`.
        "use std::fs::File;\npub async fn f<File: Make>(_: ::krate::Id) { File::open(\"a\"); }",
        "use std::fs::File;\npub async fn f() { struct File; File::open(\"a\"); }",
        "use std::fs::File;\npub struct S<T>(T);\n\
         impl<File: Make> S<File> { pub async fn f() { File::open(\"a\"); } }",
    ] {
        assert_eq!(unproven(source), 1, "{source}");
    }
    // An import settles that it is something else.
    assert_eq!(
        unproven("use tokio::fs;\npub async fn f() { fs::read(\"a\").await; }"),
        0
    );
}

#[test]
fn a_poll_function_is_async_code() {
    assert_eq!(
        rows_of(
            "impl Future for S { type Output = ();\n\
             fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {\n\
             std::thread::sleep(WAIT); Poll::Ready(()) } }\n"
        ),
        ["poll: poll_fn std::thread::sleep -> std::thread::sleep sleep"]
    );
}

#[test]
fn options_narrow_the_answer() {
    let mut files = SERVICE.to_vec();
    files.push((
        "src/jobs.rs",
        "pub async fn wait() { std::thread::sleep(WAIT); std::fs::write(\"a\", \"\").unwrap(); }\n\
         pub async fn query() { pg::Client::connect(\"db\"); }\n\
         #[cfg(test)]\nmod tests { #[tokio::test]\nasync fn t() { std::thread::sleep(WAIT) } }\n",
    ));
    let records = scan_files(&files);
    let base = AsyncBlockingOptions::default();
    let with = |options: AsyncBlockingOptions<'_>| ask(&records, &options);

    let all = with(base).expect("answer");
    let kinds: Vec<&str> = all.rows.iter().map(|row| row.kind).collect();
    assert_eq!(
        kinds,
        ["sleep", "fs_write", "fs_read", "fs_read", "fs_read"]
    );
    assert_eq!(all.coverage.test_row_count, 1);

    let jobs = with(AsyncBlockingOptions {
        under: Some("src/jobs.rs"),
        kinds: &[BlockingKind::FsWrite],
        ..base
    })
    .expect("answer");
    assert_eq!(
        lines(&jobs),
        ["wait: async_fn std::fs::write -> std::fs::write fs_write"]
    );

    let rule = [BlockingRule::parse("network=pg").expect("rule")];
    let also = with(AsyncBlockingOptions {
        also: &rule,
        kinds: &[BlockingKind::Network],
        ..base
    })
    .expect("answer");
    assert_eq!(
        lines(&also),
        ["query: async_fn pg::Client::connect -> pg::Client::connect network"]
    );
    for bad in ["pg", "slow=pg", "network=", "network=p g"] {
        assert!(BlockingRule::parse(bad).is_err(), "{bad}");
    }

    let tests = with(AsyncBlockingOptions {
        include_tests: true,
        ..base
    })
    .expect("answer");
    assert_eq!(tests.total_row_count, all.total_row_count + 1);
    assert_eq!(tests.coverage.test_row_count, 0);
    let test = with(AsyncBlockingOptions {
        entry: Some("jobs::tests::t"),
        ..base
    });
    assert_eq!(test.expect("asked for by name").total_row_count, 1);

    // `load` is one hop, its file read two. At 0 no callee is looked into.
    for (max_depth, rows, capped) in [(0, 3, 5), (1, 3, 3), (2, 5, 0)] {
        let report = with(AsyncBlockingOptions { max_depth, ..base }).expect("answer");
        assert_eq!(report.total_row_count, rows, "depth {max_depth}");
        assert_eq!(
            report.coverage.depth_capped_call_count, capped,
            "depth {max_depth}"
        );
    }

    let cut = with(AsyncBlockingOptions { limit: 1, ..base }).expect("answer");
    assert!(cut.truncated);
    assert_eq!((cut.rows.len(), cut.total_row_count), (1, 5));
    assert_eq!(cut.kind_counts, all.kind_counts, "counts are of all rows");

    assert_eq!(
        with(AsyncBlockingOptions {
            under: Some("nope"),
            ..base
        }),
        Err(AsyncBlockingError::ScopeNotFound {
            prefix: "nope".to_owned()
        })
    );
    assert_eq!(ask(&[], &base), Err(AsyncBlockingError::NoRustFunctions));
}

/// What a framework calls from async code looks like any synchronous function,
/// as the tools of `eg mcp` do.
#[test]
fn an_entry_is_read_as_if_it_ran_on_a_worker() {
    let records = scan_files(&SERVICE);
    let entry = |entry| {
        ask(
            &records,
            &AsyncBlockingOptions {
                entry: Some(entry),
                ..AsyncBlockingOptions::default()
            },
        )
    };
    assert_eq!(
        lines(&entry("api::get_sync").expect("answer")),
        ["get_sync: entry load -> load -> read_page -> std::fs::read fs_read"]
    );
    assert_eq!(
        lines(&entry("api::get").expect("answer")),
        ["get: async_fn load -> load -> read_page -> std::fs::read fs_read"],
        "nothing but the entry"
    );
    let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) = entry("store::load_later")
    else {
        panic!("load_later hands the read to another thread");
    };
    assert_eq!(
        (coverage.async_function_count, coverage.offloaded_call_count),
        (1, 1)
    );
    assert_eq!(
        entry("api::nope").map_err(|e| (e.code(), e.exit_code())),
        Err(("no_match", 2))
    );
    let twins = scan_files(&[(
        "src/lib.rs",
        "#[cfg(unix)]\npub fn a() {}\n#[cfg(windows)]\npub fn a() {}\n",
    )]);
    let options = AsyncBlockingOptions {
        entry: Some("a"),
        ..AsyncBlockingOptions::default()
    };
    assert_eq!(
        ask(&twins, &options).map_err(|e| (e.code(), e.exit_code())),
        Err(("ambiguous_symbol", 1))
    );
}

#[test]
fn a_trait_declaration_is_neither_async_code_nor_unreadable() {
    assert_eq!(
        answer_of("pub trait T { async fn a(&self); fn b(&self); }"),
        Err(AsyncBlockingError::NoAsyncCode {
            unreadable_function_count: 0
        })
    );
}

#[test]
fn ambiguous_calls_are_followed_on_request_and_marked() {
    let records = scan_files(&[(
        "src/lib.rs",
        "pub struct A;\nimpl A { pub fn save(&self) {} }\n\
         pub struct B;\nimpl B { pub fn save(&self) { std::fs::write(\"b\", \"\").unwrap(); } }\n\
         pub async fn f(x: impl Save) { x.save() }\n",
    )]);
    let base = AsyncBlockingOptions::default();
    assert!(ask(&records, &base).is_err());
    let report = ask(
        &records,
        &AsyncBlockingOptions {
            include_ambiguous: true,
            ..base
        },
    )
    .expect("answer");
    assert_eq!(
        lines(&report),
        ["f: async_fn .save -> save -> std::fs::write fs_write"]
    );
    assert_eq!(report.rows[0].path_resolution, "ambiguous");
}

#[test]
fn a_call_in_a_macro_runs_where_the_macro_is() {
    assert_eq!(
        rows_of(
            "fn load() -> u8 { assert!(std::fs::read(\"a\").is_ok()); 1 }\n\
             pub async fn f() { println!(\"{}\", load()); }\n\
             pub async fn g() { vec![std::fs::read(\"a\")]; }\n"
        ),
        [
            "g: async_fn std::fs::read -> std::fs::read fs_read",
            "f: async_fn load -> load -> std::fs::read fs_read",
        ]
    );
}

/// `stringify!` and `quote!` run nothing of what they hold.
#[test]
fn a_quoting_macro_calls_nothing() {
    for body in [
        "let _s = stringify!(std::thread::sleep(WAIT));",
        "let _s = core::stringify!(std::thread::sleep(WAIT));",
        "let _t = quote! { std::fs::read(\"a\") };",
        "println!(\"{}\", stringify!(std::thread::sleep(WAIT)));",
    ] {
        assert_eq!(body_rows(body), Vec::<String>::new(), "{body}");
    }
    // What stands beside it still runs.
    assert_eq!(
        body_rows("println!(\"{} {}\", stringify!(a), std::fs::read(p));"),
        ["async_fn std::fs::read -> std::fs::read fs_read"]
    );
}

#[test]
fn macros_with_unread_code_are_counted() {
    let Err(AsyncBlockingError::NoBlockingCalls { coverage, .. }) = answer_of(
        "pub async fn f() { tokio::select! { _ = a() => b(|| std::thread::sleep(WAIT)), } println!(\"x\"); }\n\
         pub fn g() { tokio::join!(async { a() }); }\n",
    ) else {
        panic!("where the closure runs is not known");
    };
    assert_eq!(coverage.unread_macro_count, 1);
}

#[test]
fn the_answer_does_not_depend_on_record_order() {
    let mut records = scan_files(&SERVICE);
    let answer = ask(&records, &AsyncBlockingOptions::default()).expect("answer");
    records.reverse();
    assert_eq!(ask(&records, &AsyncBlockingOptions::default()), Ok(answer));
}

#[test]
fn the_command_answers_with_stable_codes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    write_repo(&repo, &SERVICE);
    let graph = dir.path().join("g.jsonl");
    let eg = |args: &[&str]| {
        let output = Command::cargo_bin("egregore")
            .expect("binary")
            .args(args)
            .output()
            .expect("run");
        (
            output.status.code(),
            String::from_utf8(output.stdout).expect("utf-8"),
        )
    };
    let repo = repo.to_str().expect("utf-8");
    let graph = graph.to_str().expect("utf-8");
    assert_eq!(eg(&["scan", repo, "--out", graph]).0, Some(0));

    let lane = ["query", "async-blocking", "--graph", graph];
    let run = |more: &[&str]| eg(&[&lane[..], more].concat());
    let (code, json) = run(&[]);
    assert_eq!(code, Some(0), "{json}");
    assert_eq!(json, run(&[]).1, "byte-identical");
    let json: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(json["result"]["rows"][1]["operation"], "load");
    assert_eq!(json["result"]["rows"][1]["hop"], 2);
    assert_eq!(json["result"]["async_function_count"], 6);

    let (code, text) = run(&["--format", "text", "--under", "src/api.rs"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("load x2 <- api::get_twice src/api.rs:3"),
        "{text}"
    );
    assert!(
        text.contains("hop 2 resolved: store::load -> store::read_page -> std::fs::read"),
        "{text}"
    );
    assert!(text.contains(ASYNC_BLOCKING_DISCLAIMER), "{text}");

    let failure = |more: &[&str]| {
        let (code, out) = run(more);
        let out: serde_json::Value = serde_json::from_str(&out).expect("json");
        (
            code,
            out["error"]["code"].as_str().unwrap_or("").to_owned(),
            out,
        )
    };
    let (code, name, out) = failure(&["--kind", "network"]);
    assert_eq!((code, name.as_str()), (Some(2), "no_blocking_calls"));
    assert_eq!(out["error"]["coverage"]["async_function_count"], 6);
    for (args, code, name) in [
        (["--under", "nope"], 2, "scope_not_found"),
        (["--limit", "0"], 1, "invalid_limit"),
        (["--also", "slow=x"], 1, "invalid_also"),
        (["--entry", "nope"], 2, "no_match"),
    ] {
        let (got, got_name, _) = failure(&args);
        assert_eq!((got, got_name.as_str()), (Some(code), name));
    }
}

/// The answer for `source`, with one more row so that there is one. Gives
/// (rows, offloaded, unjudged, unproven) without that row.
fn counts_of(source: &str) -> (usize, usize, usize, usize) {
    let report = answer_of(&format!(
        "{source}\npub async fn anchor() {{ std::process::Command::new(\"git\").output(); }}\n"
    ))
    .unwrap_or_else(|error| panic!("{error}: {source}"));
    let coverage = &report.coverage;
    (
        report.total_row_count - 1,
        coverage.offloaded_call_count,
        coverage.unjudged_call_count,
        coverage.unproven_call_count,
    )
}

/// Issue #827: `inner::load` ends with `load`, and is not what `crate::load`
/// names.
#[test]
fn a_path_from_the_crate_down_names_one_function() {
    for (source, expected) in [
        (
            "pub fn load() {}\n\
             pub mod inner { pub fn load() { std::fs::read(\"a\").unwrap(); } }\n\
             pub async fn f() { crate::load(); spawn_blocking(|| crate::inner::load()).await; }",
            (0, 1, 0, 0),
        ),
        // The other way round, the row stays.
        (
            "pub fn load() { std::fs::read(\"a\").unwrap(); }\n\
             pub mod inner { pub fn load() {} }\n\
             pub async fn f() { crate::load(); spawn_blocking(|| crate::inner::load()).await; }",
            (1, 0, 0, 0),
        ),
        // The same with an import, and with paths from the module of the caller.
        (
            "use crate::load as top;\npub fn load() {}\n\
             pub mod inner { pub fn load() { std::fs::read(\"a\").unwrap(); } }\n\
             pub async fn f() { top(); spawn_blocking(|| crate::inner::load()).await; }",
            (0, 1, 0, 0),
        ),
        (
            "pub mod a { pub fn load() {} }\n\
             pub mod b { pub mod a { pub fn load() { std::fs::read(\"a\").unwrap(); } } }\n\
             pub async fn f() { a::load(); spawn_blocking(|| b::a::load()).await; }",
            (0, 1, 0, 0),
        ),
        (
            "pub mod a { pub fn load() {} }\n\
             pub mod b { pub mod a { pub fn load() { std::fs::read(\"a\").unwrap(); } }\n\
             pub async fn f() { a::load(); spawn_blocking(|| crate::a::load()).await; } }",
            (1, 0, 0, 0),
        ),
        (
            "pub fn load() {}\n\
             pub mod b { pub fn load() { std::fs::read(\"a\").unwrap(); }\n\
             pub async fn f() { super::load(); spawn_blocking(|| self::load()).await; } }",
            (0, 1, 0, 0),
        ),
    ] {
        assert_eq!(counts_of(source), expected, "{source}");
    }
}

/// A binary in `src/server/main.rs` is a crate: its names start with `server::`
/// and its paths with `crate::`.
#[test]
fn a_crate_path_in_a_nested_binary_starts_at_that_binary() {
    let records = scan_files(&[
        ("src/lib.rs", "pub fn load() {}\n"),
        (
            "src/server/main.rs",
            "fn load() { std::fs::read(\"a\").unwrap(); }\n\
             async fn f() { crate::load(); spawn_blocking(|| asyncfix::load()).await; }\n\
             fn main() {}\n",
        ),
    ]);
    let options = AsyncBlockingOptions {
        include_ambiguous: true,
        ..AsyncBlockingOptions::default()
    };
    let report = ask(&records, &options).expect("answer");
    assert_eq!(
        lines(&report),
        ["f: async_fn crate::load -> load -> std::fs::read fs_read"]
    );
}

/// Issue #832: a lazy iterator calls its closures where its items are pulled.
#[test]
fn a_lazy_closure_runs_where_the_iterator_is_consumed() {
    let count = |body: &str| {
        counts_of(&format!(
            "pub async fn f(paths: Vec<String>, one: Option<String>) {{ {body} }}"
        ))
    };
    let (row, offloaded, unjudged, nothing) =
        ((1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 0));
    for (body, expected) in [
        // Bound here, consumed there.
        (
            "let reads = paths.into_iter().map(|p| std::fs::read(p)); \
             tokio::task::spawn_blocking(move || reads.collect::<Vec<_>>()).await;",
            offloaded,
        ),
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)).enumerate(); \
             let mut more = reads.rev(); \
             std::thread::spawn(move || { for r in &mut more {} });",
            offloaded,
        ),
        // The consumer alone says that it is an iterator.
        (
            "let reads = source.map(|p| std::fs::read(p)); \
             spawn_blocking(move || reads.count()).await;",
            offloaded,
        ),
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)); \
             spawn_blocking(move || other.iter().chain(reads).count()).await;",
            offloaded,
        ),
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)); register(move || reads.count());",
            unjudged,
        ),
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)); \
             tokio::join!(spawn_blocking(move || reads.count()));",
            unjudged,
        ),
        (
            "let _reads = paths.iter().map(|p| std::fs::read(p));",
            nothing,
        ),
        // Consumed on this thread, at least in part.
        ("paths.iter().map(|p| std::fs::read(p)).count();", row),
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)); for r in reads {}",
            row,
        ),
        (
            "let mut reads = paths.into_iter().map(|p| std::fs::read(p)); \
             let first = reads.next(); spawn_blocking(move || reads.count()).await;",
            row,
        ),
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)); println!(\"{}\", reads.count());",
            row,
        ),
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)); \
             tokio::spawn(async move { reads.count() });",
            row,
        ),
        // A later variable of that name is another one.
        (
            "let reads = paths.iter().map(|p| std::fs::read(p)); let reads = reads.count(); \
             spawn_blocking(move || reads.count()).await;",
            row,
        ),
        // `Option::map` runs at once.
        (
            "let text = one.map(|p| std::fs::read(p)); spawn_blocking(move || store(text)).await;",
            row,
        ),
        (
            "let text = one.map(|p| std::fs::read(p)); \
             spawn_blocking(move || { for t in text {} }).await;",
            row,
        ),
        (
            "let text = one.map(|p| std::fs::read(p)); \
             spawn_blocking(move || other.iter().chain(text).count()).await;",
            row,
        ),
        (
            "let text = one.map(|p| std::fs::read(p)); let all = other.iter().chain(text); \
             spawn_blocking(move || all.count()).await;",
            row,
        ),
        (
            "let text = paths.iter().next().map(|p| std::fs::read(p)); \
             spawn_blocking(move || store(text)).await;",
            row,
        ),
    ] {
        assert_eq!(count(body), expected, "{body}");
    }
}

/// Issue #833: each closure of a call has an answer of its own.
#[test]
fn a_function_answers_for_each_of_its_closures() {
    let count = |body: &str| {
        let body = body.replace("SLEEP", "|| std::thread::sleep(WAIT)");
        counts_of(&format!(
            "pub struct S;\n\
             impl S {{\n\
                 fn m<F: FnOnce(), G: FnOnce()>(&self, a: F, b: G) {{ a(); std::thread::spawn(b); }}\n\
                 fn boxed<F: FnOnce()>(self: Box<Self>, _a: F, b: impl Fn()) {{ b(); }}\n\
                 pub async fn f(self) {{ {body} }}\n\
             }}\n\
             pub trait Each {{ fn each<F: FnOnce()>(&self, _work: F) {{}} }}\n\
             fn run<F: FnOnce(), G: FnOnce()>(first: F, _second: G) {{ first(); }}\n\
             fn both<F: FnOnce(), G: FnOnce()>(here: F, there: G) {{\n\
                 here(); std::thread::spawn(there);\n\
             }}\n\
             fn keep<F: FnOnce(), G: FnOnce()>(here: F, kept: G) -> Kept<G> {{\n\
                 here(); Kept {{ kept }}\n\
             }}\n\
             fn lazily<F: Fn(u8)>(work: F) {{\n\
                 let all = (0..9).map(work); std::thread::spawn(move || all.count());\n\
             }}\n\
"
        ))
    };
    let (row, offloaded, unjudged, nothing) =
        ((1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 0));
    for (body, expected) in [
        ("run(|| {}, SLEEP);", nothing),
        ("run(SLEEP, || {});", row),
        (
            "run(|| {}, || { tokio::spawn(async { std::thread::sleep(WAIT) }); });",
            nothing,
        ),
        ("both(SLEEP, || {});", row),
        ("both(|| {}, SLEEP);", offloaded),
        ("both(std::panic::AssertUnwindSafe(SLEEP), || {});", row),
        (
            "both(|| {}, std::panic::AssertUnwindSafe(SLEEP));",
            offloaded,
        ),
        ("both(/* first */ SLEEP, || {});", row),
        ("keep(|| {}, SLEEP);", unjudged),
        ("keep(SLEEP, || {});", row),
        ("lazily(SLEEP);", offloaded),
        // `self` is the first argument of a path call only.
        ("self.m(SLEEP, || {});", row),
        ("self.m(|| {}, SLEEP);", offloaded),
        ("S::m(&self, SLEEP, || {});", row),
        ("S::m(&self, || {}, SLEEP);", offloaded),
        ("S::boxed(self, SLEEP, || {});", nothing),
        ("S::boxed(self, || {}, SLEEP);", row),
        // An `impl` may do more than the trait does.
        ("Each::each(&self, SLEEP);", unjudged),
    ] {
        assert_eq!(count(body), expected, "{body}");
    }
}
