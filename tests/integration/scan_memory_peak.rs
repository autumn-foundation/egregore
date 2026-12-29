//! `eg scan` holds a graph once, not several times over.
//!
//! The scan used to keep every serialized line, one text joined from them and
//! a second copy of that text, all beside the records they came from, and to
//! copy the record list each time it outgrew its allocation. A scan of this
//! repository peaked at 3.4 GB for a 490 MB graph.
//!
//! Unix-only: `ulimit -v` turns a peak over the limit into an abort.

#![cfg(unix)]
#![allow(missing_docs)]

use std::{
    fmt::Write as _,
    fs,
    process::{Command, Stdio},
};

/// Types with a method `f`, and functions that call an `f` on a receiver of
/// unknown type. Every such call links to every method.
const SIDE: usize = 400;

/// The address space the scan may use, in KiB. It took over 1,900,000 before,
/// and takes under 1,200,000 now.
const LIMIT_KIB: usize = 1_600_000;

/// The same in one file, where the graph has no edge for such a call. The
/// pairs were listed all the same: 2,500 × 2,500 took over 2,000,000 KiB, and
/// their sets take under 500,000 (issue #748).
const ONE_FILE_SIDE: usize = 2_500;
const ONE_FILE_LIMIT_KIB: usize = 1_000_000;

/// `side` types with a method `f`, and `side` functions that call an `f`.
fn types_and_callers(side: usize) -> (String, String) {
    let (mut types, mut callers) = (String::new(), String::new());
    for i in 0..side {
        writeln!(types, "pub struct S{i};impl S{i}{{pub fn f(&self){{}}}}").expect("text");
        writeln!(callers, "pub fn c{i}(){{g().f();}}").expect("text");
    }
    (types, callers)
}

/// The graph of a repository with these files in `src`, from a scan that may
/// not use more than `limit_kib` of address space.
fn scan_under(limit_kib: usize, files: &[(&str, &str)]) -> String {
    let temp = tempfile::tempdir().expect("temp dir");
    let src = temp.path().join("repo/src");
    fs::create_dir_all(&src).expect("src dir");
    for (name, text) in files {
        fs::write(src.join(name), text).expect("source");
    }
    let out = temp.path().join("graph.jsonl");
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!("ulimit -v {limit_kib}; exec \"$0\" \"$@\""))
        .arg(env!("CARGO_BIN_EXE_egregore"))
        .arg("scan")
        .arg(temp.path().join("repo"))
        .arg("--no-index")
        .arg("--out")
        .arg(&out)
        .stdin(Stdio::null())
        .output()
        .expect("sh should execute");
    assert!(
        output.status.success(),
        "the scan went over {limit_kib} KiB: status {:?}, stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    fs::read_to_string(&out).expect("a graph")
}

#[test]
fn a_scan_does_not_hold_its_graph_several_times() {
    let (types, callers) = types_and_callers(SIDE);
    let graph = scan_under(
        LIMIT_KIB,
        &[
            ("lib.rs", "pub mod d;pub mod c;\n"),
            ("d.rs", &types),
            ("c.rs", &callers),
        ],
    );

    // The memory is not saved by writing less: every ambiguous edge is there.
    let edges = graph
        .lines()
        .filter(|line| line.contains("\"CALLS\"") && line.contains("\"ambiguous\""))
        .count();
    assert_eq!(edges, SIDE * SIDE);
    assert!(graph.lines().is_sorted(), "lines are in canonical order");
}

#[test]
fn a_scan_does_not_list_the_pairs_that_get_no_edge() {
    let (types, callers) = types_and_callers(ONE_FILE_SIDE);
    let graph = scan_under(ONE_FILE_LIMIT_KIB, &[("lib.rs", &(types + &callers))]);
    let callers = graph
        .lines()
        .filter(|line| line.contains("\"symbol_kind\":\"function\""))
        .count();
    assert_eq!(callers, ONE_FILE_SIDE);
}
