//! `eg scan`, `eg scan-history` and `eg refresh` on a source file with a very
//! long name in it.
//!
//! Every record made inside a scope repeats the scope's name: a method's
//! qualified name holds its type, an imported name's path holds the whole
//! group prefix. One long name and many short members therefore cost the
//! PRODUCT of the two. A 200 KB file that anyone can commit made the scan ask
//! for tens of gigabytes and abort, which lost every other file too. The file
//! is now skipped with a `name_too_long` `Diagnostic`, like the other skip
//! classes.
//!
//! Unix-only: `ulimit -v` turns the unbounded allocation into a fast abort
//! instead of exhausting the test host.

#![cfg(unix)]
#![allow(missing_docs)]

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use serde_json::Value;

/// Length of the hostile name: 100 KB.
const LONG: usize = 100_000;
/// Members that each repeat it.
const MEMBERS: usize = 10_000;

/// `count` members, each rendered from its index.
fn members(member: impl Fn(usize) -> String) -> String {
    (0..MEMBERS).fold(String::new(), |mut text, index| {
        writeln!(text, "{}", member(index)).expect("write to a string");
        text
    })
}

/// A git repository holding `files` and one ordinary file.
fn repo_with(files: &[(&str, String)]) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/good.rs"), "pub fn good() {}\n").expect("good source");
    for (path, text) in files {
        fs::write(repo.join(path), text).expect("source");
    }
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.invalid"],
        &["config", "user.name", "Test"],
        &["config", "commit.gpgsign", "false"],
        &["add", "-A"],
        &["commit", "-qm", "fixture"],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .expect("git should run");
        assert!(status.success(), "git {args:?} failed");
    }
    (temp, repo)
}

/// Runs the binary with a 3 GB address-space cap.
fn capped(args: &[&str]) -> Output {
    Command::new("sh")
        .arg("-c")
        .arg("ulimit -v 3000000; exec \"$0\" \"$@\"")
        .arg(env!("CARGO_BIN_EXE_egregore"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("sh should execute")
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("UTF-8 path")
}

/// Runs `command` over `repo` and returns the records it wrote.
fn records_of(command: &str, repo: &Path, out: &Path) -> Vec<Value> {
    let output = capped(&[command, utf8(repo), "--out", utf8(out)]);
    assert!(
        output.status.success(),
        "eg {command} did not survive a long name: status {:?}, stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    fs::read_to_string(out)
        .expect("a graph")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON record"))
        .collect()
}

fn has(records: &[Value], kind: &str, path: &str, name: Option<&str>) -> bool {
    records.iter().any(|record| {
        record["kind"] == kind
            && record["repo_relative_path"] == path
            && name.is_none_or(|name| record["name"] == name)
    })
}

/// The file is skipped by name, and its neighbour is still indexed.
fn assert_only_skipped(records: &[Value], path: &str) {
    assert!(
        has(records, "Diagnostic", path, Some("name_too_long")),
        "no name_too_long diagnostic for {path}"
    );
    assert!(!has(records, "File", path, None), "{path} was indexed");
    assert!(
        has(records, "Symbol", "src/good.rs", None),
        "the ordinary file was lost"
    );
}

fn assert_scan_skips(path: &str, text: String) {
    let (temp, repo) = repo_with(&[(path, text)]);
    let records = records_of("scan", &repo, &temp.path().join("graph.jsonl"));
    assert_only_skipped(&records, path);
}

#[test]
fn scan_survives_a_long_rust_import_prefix() {
    let long = "a".repeat(LONG);
    let names = members(|i| format!("q{i},"));
    assert_scan_skips("src/hostile.rs", format!("use {long}::{{{names}}};\n"));
}

#[test]
fn scan_survives_a_long_rust_module_name() {
    let long = "a".repeat(LONG);
    let functions = members(|i| format!("pub fn q{i}() {{}}"));
    assert_scan_skips("src/hostile.rs", format!("mod {long} {{\n{functions}}}\n"));
}

#[test]
fn scan_survives_a_long_rust_impl_type() {
    let long = "a".repeat(LONG);
    let methods = members(|i| format!("pub fn q{i}() {{}}"));
    assert_scan_skips("src/hostile.rs", format!("impl {long} {{\n{methods}}}\n"));
}

#[test]
fn scan_survives_a_long_python_class_name() {
    let long = "a".repeat(LONG);
    let methods = members(|i| format!("  def q{i}(self): pass"));
    assert_scan_skips("src/hostile.py", format!("class {long}:\n{methods}"));
}

#[test]
fn scan_survives_a_long_typescript_class_name() {
    let long = "a".repeat(LONG);
    let methods = members(|i| format!("q{i}() {{}}"));
    assert_scan_skips(
        "src/hostile.ts",
        format!("export class {long} {{\n{methods}}}\n"),
    );
}

/// Every item in a gated scope records the scope's condition.
#[test]
fn scan_survives_a_long_cfg_condition() {
    let gate = format!("cfg(feature = \"{}\")", "a".repeat(LONG));
    let functions = members(|i| format!("pub fn q{i}() {{}}"));
    let path = "src/hostile.rs";
    assert_scan_skips(path, format!("#[{gate}]\nmod m {{\n{functions}}}\n"));
    assert_scan_skips(path, format!("{functions}#![{gate}]\n"));
}

/// The condition on `mod m;` reaches every item of the module's own file.
#[test]
fn scan_survives_a_long_cfg_condition_on_a_module_in_another_file() {
    let gate = format!("#[cfg(feature = \"{}\")]", "a".repeat(LONG));
    let functions = members(|i| format!("pub fn q{i}() {{}}"));
    let (temp, repo) = repo_with(&[
        ("src/lib.rs", format!("{gate}\nmod m;\n")),
        ("src/m.rs", functions),
    ]);
    let records = records_of("scan", &repo, &temp.path().join("graph.jsonl"));
    assert_only_skipped(&records, "src/lib.rs");
    assert!(has(&records, "File", "src/m.rs", None));
}

/// Every record of a package repeats the package's name.
#[test]
fn scan_survives_a_long_package_name() {
    let functions = members(|i| format!("pub fn q{i}() {{}}"));
    let manifest = format!(
        "[package]\nname = \"{}\"\nversion = \"0.1.0\"\n",
        "a".repeat(LONG)
    );
    let (temp, repo) = repo_with(&[("Cargo.toml", manifest), ("src/lib.rs", functions)]);
    let records = records_of("scan", &repo, &temp.path().join("graph.jsonl"));
    let file = records
        .iter()
        .find(|record| record["kind"] == "File" && record["repo_relative_path"] == "src/lib.rs")
        .expect("the source file is indexed");
    assert_eq!(
        file["crate_attribution"]["unattributed_reason"], "unnamed_package",
        "{file}"
    );
}

/// No single name is long here: the nesting is.
#[test]
fn scan_survives_nested_scopes_that_add_up_to_a_long_name() {
    let depth = 100;
    let open = format!("mod {} {{\n", "a".repeat(LONG / depth)).repeat(depth);
    let functions = members(|i| format!("pub fn q{i}() {{}}"));
    assert_scan_skips(
        "src/hostile.rs",
        format!("{open}{functions}{}\n", "}".repeat(depth)),
    );
}

#[test]
fn scan_history_survives_a_long_name() {
    let long = "a".repeat(LONG);
    let methods = members(|i| format!("pub fn q{i}() {{}}"));
    let path = "src/hostile.rs";
    let (temp, repo) = repo_with(&[(path, format!("impl {long} {{\n{methods}}}\n"))]);
    let records = records_of("scan-history", &repo, &temp.path().join("history.jsonl"));
    assert_only_skipped(&records, path);
}
