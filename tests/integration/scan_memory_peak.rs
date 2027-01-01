//! `eg scan` holds a graph once, not several times over.
//!
//! The scan used to keep every serialized line, one text joined from them and
//! a second copy of that text, all beside the records they came from, and to
//! copy the record list each time it outgrew its allocation. A scan of this
//! repository peaked at 3.4 GB for a 490 MB graph. After that it still built
//! the record of every call edge before it wrote the first one, and a scan of
//! the glam crate ran out of memory on a machine with 15 GB.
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

/// The address space the scan may use, in KiB. It takes under 400,000. With
/// each call edge held as a record it took over 1,100,000.
const LIMIT_KIB: usize = 800_000;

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

/// Scans `files`, which hold the callers and the types, and checks that the
/// memory is not saved by writing less: every ambiguous edge is there.
fn assert_every_pair(files: &[(&str, &str)]) {
    let graph = scan_under(LIMIT_KIB, files);
    let edges = graph
        .lines()
        .filter(|line| line.contains("\"CALLS\"") && line.contains("\"ambiguous\""))
        .count();
    assert_eq!(edges, SIDE * SIDE);
    assert!(graph.lines().is_sorted(), "lines are in canonical order");
}

#[test]
fn a_scan_does_not_hold_its_graph_several_times() {
    let (types, callers) = types_and_callers(SIDE);
    assert_every_pair(&[
        ("lib.rs", "pub mod d;pub mod c;\n"),
        ("d.rs", &types),
        ("c.rs", &callers),
    ]);
}

/// One file costs what two files cost (issue #853).
#[test]
fn a_scan_of_one_file_does_not_hold_its_graph_several_times() {
    let (types, callers) = types_and_callers(SIDE);
    assert_every_pair(&[("lib.rs", &(types + &callers))]);
}
