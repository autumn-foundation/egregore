//! Tests for `eg query swapped-args`: calls that pass two arguments of one
//! type in each other's place.
//!
//! The fixture crates are scanned with the real extractor.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        RepositoryIndex, SWAPPED_ARGS_DISCLAIMER, SwappedArgsCoverage, SwappedArgsError,
        SwappedArgsOptions, SwappedArgsReport, SwappedArgsRow, swapped_args,
    },
};
use assert_cmd::Command;

fn write_repo(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"swap-fix\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    for (path, body) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

fn scan_files(files: &[(&str, &str)]) -> Vec<GraphRecord> {
    scan_as("swapped-args-fixture", files)
}

fn ask(
    files: &[(&str, &str)],
    options: &SwappedArgsOptions<'_>,
) -> Result<SwappedArgsReport, SwappedArgsError> {
    let records = scan_files(files);
    swapped_args(&records, &RepositoryIndex::build(&records), options)
}

const EVERY: SwappedArgsOptions<'static> = SwappedArgsOptions {
    callee: None,
    repo: None,
    under: None,
    include_explained: true,
    include_ambiguous: false,
    include_tests: false,
    limit: 200,
};

const fn calls_of(callee: &str) -> SwappedArgsOptions<'_> {
    SwappedArgsOptions {
        callee: Some(callee),
        ..EVERY
    }
}

fn scan_as(name: &str, files: &[(&str, &str)]) -> Vec<GraphRecord> {
    let dir = tempfile::tempdir().expect("tempdir");
    write_repo(dir.path(), files);
    aletheia_egregore::scan_repository_at_with_override(
        dir.path(),
        "2026-12-31T00:00:00Z",
        Some(name),
    )
    .expect("scan")
    .into_records()
}

/// `caller:line verdict[/strength][/explained_by] argument>parameter ..`.
fn line(row: &SwappedArgsRow) -> String {
    let at = row
        .call_span
        .map_or_else(|| "-".to_owned(), |span| span.start_line.to_string());
    let verdict = [Some(row.verdict), row.strength, row.explained_by]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("/");
    let passed = row
        .arguments
        .iter()
        .map(|it| format!("{}>{}", it.argument.as_deref().unwrap_or("?"), it.parameter))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{}:{at} {verdict} {passed}", row.symbol_name)
}

fn lines_with(source: &str, options: &SwappedArgsOptions<'_>) -> Vec<String> {
    match ask(&[("src/lib.rs", source)], options) {
        Ok(report) => report.rows.iter().map(line).collect(),
        Err(SwappedArgsError::NoSwappedArguments { .. } | SwappedArgsError::NoCalls { .. }) => {
            Vec::new()
        }
        Err(other) => panic!("{other}"),
    }
}

fn lines(source: &str) -> Vec<String> {
    lines_with(source, &EVERY)
}

fn coverage(source: &str) -> SwappedArgsCoverage {
    let options = SwappedArgsOptions::default();
    match ask(&[("src/lib.rs", source)], &options) {
        Ok(report) => report.coverage,
        Err(SwappedArgsError::NoSwappedArguments { coverage }) => coverage,
        Err(other) => panic!("{other}"),
    }
}

/// `f` calls `copy(src: &str, dst: &str, times: u32)` with these arguments.
fn copy_call(arguments: &str) -> Vec<String> {
    lines(&format!(
        "pub fn copy(src: &str, dst: &str, times: u32) {{}}\n\
         pub fn f(src: &str, dst: &str, times: u32, job: Job) {{\n copy({arguments}); }}\n\
         pub struct Job {{ pub src: String, pub dst: String }}\n"
    ))
}

#[test]
fn arguments_named_like_each_others_parameter_are_a_swap() {
    for arguments in [
        "dst, src, times",
        "&dst, &src, 3",
        "&job.dst, &job.src, times",
        "job.dst.as_str(), src.trim_or(1).src(), times",
    ] {
        assert_eq!(
            copy_call(arguments),
            ["f:3 swapped/exact dst>src src>dst"],
            "{arguments}"
        );
    }
}

#[test]
fn a_call_in_order_or_without_telling_names_is_no_swap() {
    for arguments in [
        "src, dst, times",
        "dst, dst, times",
        "dst, \"src\", times",
        "\"dst\", \"src\", times",
        "dst, times, 1",
    ] {
        assert!(copy_call(arguments).is_empty(), "{arguments}");
    }
}

#[test]
fn only_parameters_of_one_type_are_compared() {
    // The compiler finds this one.
    let typed = "pub fn copy(src: &str, dst: &String) {}\n\
         pub fn f(src: &String, dst: &str) { copy(dst, src) }\n";
    assert!(lines(typed).is_empty());
    // Lifetimes do not keep two references apart.
    let borrowed = "pub fn copy<'a, 'b>(src: &'a str, dst: &'b str) {}\n\
         pub fn f(src: &str, dst: &str) { copy(dst, src) }\n";
    assert_eq!(lines(borrowed), ["f:2 swapped/exact dst>src src>dst"]);
}

#[test]
fn a_method_call_does_not_count_self() {
    let source = "pub struct Disk;\n\
         impl Disk {\n\
         pub fn link(&self, from: u32, to: u32) {}\n\
         pub fn a(&self, from: u32, to: u32) { self.link(to, from) }\n\
         pub fn b(&self, from: u32, to: u32) { Disk::link(self, to, from) }\n\
         pub fn c(&self, from: u32, to: u32) { Self::link(self, from, to) }\n\
         }\n";
    assert_eq!(
        lines(source),
        [
            "Disk::a:4 swapped/exact to>from from>to",
            "Disk::b:5 swapped/exact to>from from>to",
        ]
    );
    let typed = "pub struct Disk;\n\
         impl Disk { pub fn link(self: &Self, from: u32, to: u32) {} }\n\
         pub fn f(disk: &Disk, from: u32, to: u32) { disk.link(to, from) }\n";
    assert_eq!(lines(typed), ["f:3 swapped/exact to>from from>to"]);
}

#[test]
fn each_call_has_its_own_line() {
    let source = "pub fn span(start: usize, end: usize) -> usize { end - start }\n\
         pub fn f(start: usize, end: usize) {\n\
         span(start, 9);\n\
         let more = |n: usize| n;\n\
         more(\n\
         span(\n\
         end, start));\n\
         assert_eq!(span(start, 2), 1);\n\
         vec![span(0, 1), span(end, start)];\n\
         }\n";
    let found = lines(source);
    assert_eq!(
        found,
        [
            "f:6 swapped/exact end>start start>end",
            "f:9 swapped/exact end>start start>end"
        ]
    );
}

#[test]
fn a_swap_that_the_code_explains_says_so() {
    let source = "pub fn below(low: u8, high: u8) -> bool { low < high }\n\
         pub fn close(low: u8, high: u8) -> bool { below(low, high) || below(high, low) }\n\
         pub fn sorted(v: &mut Vec<u8>) { v.is_sorted_by(|low, high| below(high, low)); }\n\
         pub fn reversed(low: u8, high: u8) -> bool { below(high, low) }\n\
         pub fn wrong(low: u8, high: u8) -> bool { below(high, low) }\n";
    let explained = "high>low low>high";
    assert_eq!(
        lines(source),
        [
            format!("wrong:5 swapped/exact {explained}"),
            format!("close:2 swapped/exact/both_orders {explained}"),
            format!("sorted:3 swapped/exact/reversing_closure {explained}"),
            format!("reversed:4 swapped/exact/named_reversal {explained}"),
        ]
    );
    // By default they are counted.
    let report = ask(&[("src/lib.rs", source)], &SwappedArgsOptions::default()).unwrap();
    assert_eq!(report.total_row_count, 1);
    assert_eq!(report.coverage.explained_swap_count, 3);
    assert_eq!(report.coverage.judged_call_count, 5);
    assert_eq!(report.coverage.unclear_call_count, 0);
}

#[test]
fn a_call_of_another_function_of_that_name_explains_nothing() {
    let source = "pub mod a { pub fn copy(src: u8, dst: u8) {} }\n\
         pub mod b { pub fn copy(src: u8, dst: u8) {} }\n\
         pub fn f(src: u8, dst: u8) { a::copy(src, dst);\n b::copy(dst, src); }\n";
    assert_eq!(lines(source), ["f:4 swapped/exact dst>src src>dst"]);
}

#[test]
fn a_closure_with_other_parameters_explains_nothing() {
    let source = "pub fn below(low: u8, high: u8) -> bool { low < high }\n\
         pub fn f(low: u8, high: u8) { run(|n, m| below(high, low)); run(|high, low| below(high, low)); }\n\
         pub fn run(c: impl Fn(u8, u8) -> bool) {}\n";
    let found = lines(source);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|line| line.contains("swapped/exact high")));
}

#[test]
fn the_closure_right_around_the_call_counts() {
    let source = "pub fn below(low: u8, high: u8) -> bool { low < high }\n\
         pub fn f(v: &[Vec<u8>]) { v.iter().any(|it| it.is_sorted_by(|low, high| below(high, low))); }\n";
    let found = lines(source);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("/reversing_closure "), "{found:?}");
}

#[test]
fn strong_names_come_first() {
    let source = "pub fn pick(a: u8, b: u8) {}\n\
         pub fn move_all(src_dir: u8, dst_dir: u8) {}\n\
         pub fn copy(src: u8, dst: u8) {}\n\
         pub fn letters(a: u8, b: u8) { pick(b, a) }\n\
         pub fn partial(src: u8, dst: u8) { move_all(dst, src) }\n\
         pub fn exact(src: u8, dst: u8) { copy(dst, src) }\n";
    assert_eq!(
        lines(source),
        [
            "exact:6 swapped/exact dst>src src>dst",
            "partial:5 swapped/partial dst>src_dir src>dst_dir",
            "letters:4 swapped/letters b>a a>b",
        ]
    );
}

#[test]
fn the_strongest_pair_of_a_call_is_the_row() {
    let source = "pub fn draw(top_edge: u8, left: u8, right: u8, bottom_edge: u8) {}\n\
         pub fn f(top: u8, left: u8, right: u8, bottom: u8) { draw(bottom, right, left, top) }\n";
    let report = ask(&[("src/lib.rs", source)], &EVERY).unwrap();
    assert_eq!(
        report.rows.iter().map(line).collect::<Vec<_>>(),
        ["f:2 swapped/exact right>left left>right"]
    );
    let positions: Vec<usize> = report.rows[0]
        .arguments
        .iter()
        .map(|it| it.position)
        .collect();
    assert_eq!(positions, [1, 2]);
    assert_eq!(report.rows[0].parameter_type.as_deref(), Some("u8"));
}

#[test]
fn a_callee_lists_every_call_with_a_verdict() {
    let source = "pub mod fs { pub fn copy(src: &str, dst: &str, times: u32) {} }\n\
         use fs::copy;\n\
         pub fn ok(src: &str, dst: &str) { copy(src, dst, 1) }\n\
         pub fn bad(src: &str, dst: &str) { copy(dst, src, 1) }\n\
         pub fn vague(left: &str) { copy(left, \"x\", 1) }\n\
         pub fn half(src: &str) { copy(\"x\", src, 1) }\n\
         pub fn other(low: u8, high: u8) { pair(high, low) }\n\
         pub fn pair(low: u8, high: u8) {}\n";
    let expected = [
        "bad:4 swapped/exact dst>src src>dst",
        "vague:5 unclear left>src ?>dst",
        "half:6 unclear ?>src src>dst",
        "ok:3 in_order src>src dst>dst",
    ];
    for handle in ["copy", "fs::copy"] {
        assert_eq!(lines_with(source, &calls_of(handle)), expected, "{handle}");
    }
    let report = ask(&[("src/lib.rs", source)], &calls_of("copy")).unwrap();
    assert_eq!(report.callee.unwrap().symbol_name, "fs::copy");
    assert_eq!(report.verdict_counts["unclear"], 2);
    assert_eq!(report.coverage.unclear_call_count, 2);
    assert_eq!(report.coverage.judged_call_count, 4);
    assert_eq!(report.verdict_counts["swapped"], 1);
    assert_eq!(report.verdict_counts["in_order"], 1);
    assert_eq!(report.rows[1].parameter_type, None);
}

/// What the lane is for: the parameters change places, and every call that
/// nobody touched shows up, though the crate still compiles.
#[test]
fn a_reordered_signature_turns_every_call_in_order_into_a_swap() {
    let source = |parameters: &str| {
        format!(
            "pub fn copy({parameters}) {{}}\n\
             pub fn a(src: &str, dst: &str) {{ copy(src, dst) }}\n\
             pub fn b(src: &str, dst: &str) {{ copy(&src, dst.trim()) }}\n\
             pub fn c(src_path: &str, dst_path: &str) {{ copy(src_path, dst_path) }}\n"
        )
    };
    let verdicts = |parameters: &str| -> Vec<&'static str> {
        ask(&[("src/lib.rs", &source(parameters))], &calls_of("copy"))
            .unwrap()
            .rows
            .iter()
            .map(|row| row.verdict)
            .collect()
    };
    assert_eq!(verdicts("src: &str, dst: &str"), ["in_order"; 3]);
    assert_eq!(
        verdicts("dst: &str, src: &str"),
        ["swapped", "swapped", "unclear"]
    );
}

#[test]
fn an_edge_does_not_vouch_for_another_function_of_that_name() {
    // One `copy` is ours, the other comes from elsewhere.
    let source = "pub fn copy(src: &str, dst: &str) {}\n\
         pub fn f(src: &str, dst: &str) { copy(src, dst); other::copy(dst, src); }\n";
    assert!(lines(source).is_empty());
    assert_eq!(coverage(source).unproven_call_count, 2);
    // Nobody can swap these, so nothing is left to prove.
    let typed = source.replace("dst: &str) {}", "dst: u8) {}");
    assert_eq!(coverage(&typed).unproven_call_count, 0);
    // A path that names the module of the function is enough.
    let two = "pub mod fs { pub fn copy(src: &str, dst: &str) {} }\n\
         pub fn f(src: &str, dst: &str) { fs::copy(dst, src); other::copy(dst, src); }\n";
    assert_eq!(lines(two), ["f:- swapped/exact dst>src src>dst"]);
}

#[test]
fn two_functions_of_one_name_keep_their_calls() {
    let source = "pub struct A; pub struct B;\n\
         impl A { pub fn new(src: u8, dst: u8) -> Self { A } }\n\
         impl B { pub fn new(dst: u8, src: u8) -> Self { B } }\n\
         pub fn f(src: u8, dst: u8) {\n\
         A::new(src, dst);\n\
         B::new(src, dst);\n\
         B::new(dst, src); }\n";
    let report = ask(&[("src/lib.rs", source)], &EVERY).unwrap();
    assert_eq!(
        report.rows.iter().map(line).collect::<Vec<_>>(),
        ["f:6 swapped/exact src>dst dst>src/"
            .trim_end_matches('/')
            .replace("swapped/exact", "swapped/exact/both_orders")]
    );
    assert_eq!(report.rows[0].callee.symbol_name, "B::new");
    assert_eq!(
        lines_with(source, &calls_of("A::new")),
        ["f:5 in_order src>src dst>dst"]
    );
}

#[test]
fn ambiguous_calls_are_read_on_request_only() {
    let source = "pub struct A; pub struct B;\n\
         impl A { pub fn link(&self, from: u8, to: u8) {} }\n\
         impl B { pub fn link(&self, from: u8, to: u8) {} }\n\
         pub fn f(it: &impl Any, from: u8, to: u8) { it.link(to, from) }\n";
    assert!(lines(source).is_empty());
    assert_eq!(coverage(source).ambiguous_call_count, 1);
    let options = SwappedArgsOptions {
        include_ambiguous: true,
        ..EVERY
    };
    let report = ask(&[("src/lib.rs", source)], &options).unwrap();
    assert_eq!(report.rows.len(), 1);
    assert_eq!(report.rows[0].resolution, "ambiguous");
    // Candidates that disagree prove nothing.
    let mixed = source.replace(
        "impl B { pub fn link(&self, from: u8, to: u8)",
        "impl B { pub fn link(&self, to: u8, from: u8)",
    );
    assert!(lines_with(&mixed, &options).is_empty());
    // Asked about one candidate, the row cites that one.
    for handle in ["A::link", "B::link"] {
        let options = SwappedArgsOptions {
            callee: Some(handle),
            ..options
        };
        let records = scan_files(&[("src/lib.rs", source)]);
        let index = RepositoryIndex::build(&records);
        let report = swapped_args(&records, &index, &options).unwrap();
        let row = &report.rows[0];
        assert_eq!(row.callee.symbol_name, handle);
        assert!(records.iter().any(|record| matches!(
            record,
            GraphRecord::Edge { id, target, .. }
                if *id == row.call_edge_record_id && *target == row.callee.record_id
        )));
    }
}

#[test]
fn a_candidate_that_cannot_take_the_call_is_no_candidate() {
    let options = SwappedArgsOptions {
        include_ambiguous: true,
        ..EVERY
    };
    for other in [
        "&self, from: u8",
        "from: u8, to: u8",
        "&self, a: u8, b: u8, c: u8",
    ] {
        let source = format!(
            "pub struct A; pub struct B;\n\
             impl A {{ pub fn link(&self, from: u8, to: u8) {{}} }}\n\
             impl B {{ pub fn link({other}) {{}} }}\n\
             pub fn f(it: &impl Any, from: u8, to: u8) {{ it.link(to, from) }}\n"
        );
        assert_eq!(
            lines_with(&source, &options),
            ["f:- swapped/exact to>from from>to"],
            "{other}"
        );
    }
}

/// Scans `source` and stores `signature` as the signature of `name`.
fn scan_with_signature(source: &str, name: &str, signature: Option<&str>) -> Vec<GraphRecord> {
    let mut records = scan_files(&[("src/lib.rs", source)]);
    let mut changed = 0;
    for record in &mut records {
        if let GraphRecord::Node {
            name: Some(found),
            signature: stored @ Some(_),
            ..
        } = record
            && found == name
        {
            *stored = signature.map(str::to_owned);
            changed += 1;
        }
    }
    assert_eq!(changed, 1, "one function is named {name}");
    records
}

/// Signatures that the lane cannot read: none, and one that does not parse.
const UNREADABLE: [Option<&str>; 2] = [None, Some("pub fn (src: u8,")];

#[test]
fn a_function_without_a_readable_signature_hides_no_other_of_its_name() {
    let source = "pub mod a { pub fn copy(src: u8, dst: u8) {} }\n\
         pub mod b { pub fn copy(src: u8, dst: u8) {} }\n\
         pub fn f(src: u8, dst: u8) { a::copy(dst, src); b::copy(src, dst); }\n";
    for signature in UNREADABLE {
        let records = scan_with_signature(source, "b::copy", signature);
        let index = RepositoryIndex::build(&records);
        let report = swapped_args(&records, &index, &EVERY).unwrap();
        let rows: Vec<String> = report.rows.iter().map(line).collect();
        assert_eq!(rows, ["f:3 swapped/exact dst>src src>dst"]);
        assert_eq!(report.rows[0].callee.symbol_name, "a::copy");
        assert_eq!(report.coverage.judged_call_count, 1);
        assert_eq!(report.coverage.unproven_call_count, 1);
        // The other call is not one of the function asked about.
        let report = swapped_args(&records, &index, &calls_of("a::copy")).unwrap();
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.coverage.unproven_call_count, 0);
    }
}

#[test]
fn a_candidate_without_a_readable_signature_may_take_the_call() {
    let source = "pub struct A; pub struct B;\n\
         impl A { pub fn link(&self, from: u8, to: u8) {} }\n\
         impl B { pub fn link(&self, to: u8, from: u8) {} }\n\
         pub fn f(it: &impl Any, from: u8, to: u8) { it.link(to, from) }\n";
    let options = SwappedArgsOptions {
        include_ambiguous: true,
        ..EVERY
    };
    for signature in UNREADABLE {
        let records = scan_with_signature(source, "B::link", signature);
        let index = RepositoryIndex::build(&records);
        let error = swapped_args(&records, &index, &options).unwrap_err();
        let SwappedArgsError::NoSwappedArguments { coverage } = error else {
            panic!("{error}");
        };
        assert_eq!(coverage.unproven_call_count, 1);
    }
}

#[test]
fn a_function_that_cannot_take_the_call_has_no_row_for_it() {
    let source = "pub struct A; pub struct B;\n\
         impl A { pub fn link(&self, from: u8, to: u8) {} }\n\
         impl B { pub fn link(&self, from: u8, to: u8, more: u8) {} }\n\
         pub fn f(it: &impl Any, from: u8, to: u8) { it.link(to, from) }\n";
    let asked = |handle| {
        let options = SwappedArgsOptions {
            include_ambiguous: true,
            ..calls_of(handle)
        };
        ask(&[("src/lib.rs", source)], &options).map(|report| report.rows.len())
    };
    assert_eq!(asked("A::link").unwrap(), 1);
    assert_eq!(asked("B::link").unwrap_err().code(), "no_calls");
}

#[test]
fn a_call_of_a_local_closure_is_not_a_call_of_the_function() {
    let copies = |body: &str| {
        lines_with(
            &format!(
                "pub struct S; impl S {{ pub fn copy(src: u8, dst: u8) {{}} }}\n\
                 pub fn copy(src: u8, dst: u8) {{}}\n\
                 pub fn f(src: u8, dst: u8) {{ {body} }}\n"
            ),
            &SwappedArgsOptions {
                include_ambiguous: true,
                ..EVERY
            },
        )
    };
    let closure = "let copy = |dst: u8, src: u8| {}; copy(dst, src);";
    assert!(copies(closure).is_empty());
    assert!(copies(&format!("copy(0, 0); {closure}")).is_empty());
    let local_type = "struct S; impl S { fn copy(dst: u8, src: u8) {} } S::copy(dst, src);";
    assert!(copies(&format!("{{ S::copy(0, 0); }} {{ {local_type} }}")).is_empty());
    assert_eq!(copies("copy(dst, src);").len(), 1);
}

#[test]
fn test_code_is_counted_unless_asked_for() {
    let source = "pub fn copy(src: &str, dst: &str) {}\n\
         #[test]\nfn swaps() { let (src, dst) = (\"a\", \"b\"); copy(dst, src); }\n";
    assert!(lines(source).is_empty());
    assert_eq!(coverage(source).test_row_count, 1);
    let options = SwappedArgsOptions {
        include_tests: true,
        ..EVERY
    };
    assert_eq!(
        lines_with(source, &options),
        ["swaps:3 swapped/exact dst>src src>dst"]
    );
}

#[test]
fn a_nested_function_makes_its_own_calls() {
    let source = "pub fn copy(src: u8, dst: u8) {}\n\
         pub fn outer(src: u8, dst: u8) {\n\
         fn inner(src: u8, dst: u8) { copy(dst, src) }\n\
         copy(src, dst); inner(src, dst); }\n";
    let found = lines(source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("inner:3 "), "{found:?}");
}

#[test]
fn every_absence_has_its_own_code() {
    let copy = "pub fn copy(src: &str, dst: &str) {}\npub fn one(src: &str) {}\n\
         pub fn blank(_: u8, (a, b): u8, c: u8) {}\n\
         pub mod a { pub fn twin(x: u8) {} }\npub mod b { pub fn twin(x: u8) {} }\n";
    let under = SwappedArgsOptions {
        under: Some("docs"),
        ..EVERY
    };
    for (source, options, code, exit) in [
        (copy, &EVERY, "no_swapped_arguments", 2),
        (copy, &calls_of("copy"), "no_calls", 2),
        (copy, &calls_of("one"), "no_swappable_parameters", 2),
        (copy, &calls_of("blank"), "no_swappable_parameters", 2),
        (copy, &calls_of("opy"), "no_match", 2),
        (copy, &calls_of(" "), "no_match", 2),
        (copy, &calls_of("twin"), "ambiguous_symbol", 1),
        (copy, &under, "scope_not_found", 2),
        ("pub struct S;\n", &EVERY, "no_rust_functions", 2),
    ] {
        let error = ask(&[("src/lib.rs", source)], options).unwrap_err();
        assert_eq!(
            (error.code(), error.exit_code()),
            (code, exit),
            "{options:?}"
        );
    }
}

#[test]
fn under_keeps_the_calls_of_a_path() {
    let files = [
        (
            "src/lib.rs",
            "pub mod a; pub mod b;\npub fn copy(src: u8, dst: u8) {}\n",
        ),
        (
            "src/a.rs",
            "pub fn f(src: u8, dst: u8) { crate::copy(dst, src) }\n",
        ),
        (
            "src/b.rs",
            "pub fn g(src: u8, dst: u8) { crate::copy(dst, src) }\n",
        ),
    ];
    let report = ask(
        &files,
        &SwappedArgsOptions {
            under: Some("src/b.rs"),
            ..EVERY
        },
    )
    .unwrap();
    assert_eq!(report.rows.len(), 1);
    assert_eq!(report.rows[0].repo_relative_path, "src/b.rs");
    assert_eq!(report.rows[0].callee.repo_relative_path, "src/lib.rs");
}

#[test]
fn repo_keeps_the_functions_of_one_repository() {
    let source = "pub fn copy(src: u8, dst: u8) {}\n\
         pub fn f(src: u8, dst: u8) { copy(dst, src) }\n";
    let mut records = scan_as("one", &[("src/lib.rs", source)]);
    records.extend(scan_as("two", &[("src/lib.rs", source)]));
    let index = RepositoryIndex::build(&records);
    let every = swapped_args(&records, &index, &EVERY).unwrap();
    assert_eq!(every.rows.len(), 2);
    let wanted = every.rows[1].repository_id.clone();
    assert_ne!(every.rows[0].repository_id, wanted);
    let options = SwappedArgsOptions {
        repo: wanted.as_deref(),
        ..EVERY
    };
    let one = swapped_args(&records, &index, &options).unwrap();
    assert_eq!(one.rows, every.rows[1..]);
}

/// A macro whose input is not read as code may hold one of the calls, so the
/// places do not pair up with the calls that are left.
#[test]
fn a_call_in_an_unread_macro_takes_the_line_away() {
    let source = "pub fn copy(src: u8, dst: u8) {}\n\
         pub fn f(src: u8, dst: u8) { copy(dst, src); custom!(copy(src, dst)); }\n";
    assert_eq!(lines(source), ["f:- swapped/exact dst>src src>dst"]);
    // The one place of the graph is the call in the macro.
    let elsewhere = source.replace("{ copy(dst, src);", "{ other::copy(dst, src);");
    assert!(lines(&elsewhere).is_empty());
}

#[test]
fn a_method_edge_does_not_vouch_for_a_function() {
    let source = "pub struct Disk;\n\
         impl Disk { pub fn link(&self, from: u8, to: u8) {} }\n\
         pub fn f(disk: &Disk, from: u8, to: u8) { disk.link(from, to); link(disk, to, from); }\n";
    assert!(lines(source).is_empty());
}

#[test]
fn a_type_in_the_path_tells_two_functions_of_one_name_apart() {
    // `Other` is not in the repository, so the places do not pair up.
    let source = "pub struct A; pub struct B;\n\
         impl A { pub fn new(src: u8, dst: u8) -> Self { A }\n\
         pub fn again(src: u8, dst: u8) { Self::new(dst, src); Other::new(dst, src); } }\n\
         impl B { pub fn new(dst: u8, src: u8) -> Self { B } }\n\
         pub fn f(src: u8, dst: u8) { A::new(src, dst); B::new(src, dst); Other::new(1, 2); }\n";
    assert_eq!(
        lines(source),
        [
            "A::again:- swapped/exact dst>src src>dst",
            "f:- swapped/exact src>dst dst>src",
        ]
    );
}

#[test]
fn the_answer_does_not_depend_on_record_order() {
    let mut records = scan_files(&[(
        "src/lib.rs",
        "pub fn copy(src: u8, dst: u8) {}\npub fn low(low: u8, high: u8) {}\n\
         pub fn f(src: u8, dst: u8) { copy(dst, src); copy(dst, src); }\n\
         pub fn g(low_a: u8, high_a: u8) { low(high_a, low_a); copy(1, 2) }\n",
    )]);
    let answer = |records: &[GraphRecord], limit| {
        let options = SwappedArgsOptions { limit, ..EVERY };
        let report = swapped_args(records, &RepositoryIndex::build(records), &options).unwrap();
        serde_json::to_string(&report).unwrap()
    };
    let first = answer(&records, 200);
    assert_eq!(answer(&records, 200), first);
    records.reverse();
    assert_eq!(answer(&records, 200), first);
    let cut: serde_json::Value = serde_json::from_str(&answer(&records, 1)).unwrap();
    assert_eq!(cut["truncated"], true);
    assert_eq!(cut["total_row_count"], 3);
    assert_eq!(cut["rows"].as_array().unwrap().len(), 1);
    assert_eq!(cut["disclaimer"], SWAPPED_ARGS_DISCLAIMER);
    let whole: serde_json::Value = serde_json::from_str(&answer(&records, 3)).unwrap();
    assert_eq!(whole["truncated"], false, "the limit is the number of rows");
}

#[test]
fn the_command_prints_json_and_text() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_repo(
        &repo,
        &[(
            "src/lib.rs",
            "pub fn copy(src: &str, dst: &str) {}\n\
             pub fn f(src: &str, dst: &str) {\n copy(dst, src) }\n",
        )],
    );
    let graph = dir.path().join("graph.jsonl");
    let eg = || Command::new(env!("CARGO_BIN_EXE_egregore"));
    eg().arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let run = |args: &[&str]| {
        let output = eg()
            .args(["query", "swapped-args"])
            .args(args)
            .arg("--graph")
            .arg(&graph)
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    let (code, json) = run(&[]);
    assert_eq!(code, 0);
    let answer: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["result"]["rows"][0]["call_span"]["start_line"], 3);

    let (code, text) = run(&["--format", "text"]);
    assert_eq!(code, 0);
    assert!(
        text.contains("swapped (exact) copy: dst as src, src as dst [&str]"),
        "{text}"
    );
    assert!(text.contains("in f src/lib.rs:3; resolved call "), "{text}");

    let (code, json) = run(&["--callee", "f"]);
    let answer: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(code, 2);
    assert_eq!(answer["error"]["code"], "no_calls");
    assert_eq!(answer["error"]["coverage"]["judged_call_count"], 0);
    assert_eq!(run(&["--limit", "0"]).0, 1);
}
