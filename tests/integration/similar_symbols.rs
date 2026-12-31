#![allow(missing_docs)]
//! `eg query similar <handle>` finds other code like a symbol (issue #154).
//!
//! The handle is a qualified name or a record ID. The answer has the most
//! similar other symbols and files, best first, and never the symbol itself.

#![cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]

use assert_cmd::Command;
use serde_json::Value;

use crate::stored::Code;

const LIB: &str = "\
/// Reads a file and answers its text.
pub fn read_file(path: &str) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Reads a file and answers its bytes.
pub fn read_file_bytes(path: &str) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

/// Reads a file and answers its lines.
pub fn read_file_lines(path: &str) -> Vec<String> {
    read_file(path).lines().map(str::to_owned).collect()
}
";

fn code() -> Code {
    // A library and a binary give their root functions the same name.
    let twin = "pub fn twin() {}\n";
    let lib = format!("{LIB}{twin}");
    Code::new(&[("src/lib.rs", &lib), ("src/main.rs", twin)])
}

/// The exit code, stdout and stderr of `eg query similar`.
fn similar(code: &Code, args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::cargo_bin("eg")
        .expect("binary builds")
        .args(["query", "similar"])
        .args(args)
        .arg("--data-dir")
        .arg(code.dir())
        .output()
        .expect("eg runs");
    let text = |bytes| String::from_utf8(bytes).expect("utf8");
    (
        output.status.code(),
        text(output.stdout),
        text(output.stderr),
    )
}

fn rows(code: &Code, args: &[&str]) -> Vec<Value> {
    let (status, out, err) = similar(code, args);
    assert_eq!(status, Some(0), "{out}{err}");
    let rows = out.lines().map(serde_json::from_str);
    rows.map(|row| row.expect("a JSON row")).collect()
}

#[test]
fn similar_code_comes_best_first_without_the_symbol_itself() {
    let code = code();
    let id = code.id("src/lib.rs", "read_file");
    let found = rows(&code, &["read_file", "--limit", "10"]);
    let names: Vec<_> = found
        .iter()
        .filter_map(|row| row["name"].as_str())
        .collect();
    assert!(names.contains(&"read_file_bytes"), "{names:?}");
    assert!(names.contains(&"read_file_lines"), "{names:?}");
    assert!(found.iter().all(|row| row["record_id"] != id.as_str()));
    let scores: Vec<_> = found
        .iter()
        .filter_map(|row| row["score"].as_f64())
        .collect();
    assert!(scores.is_sorted_by(|one, next| one >= next), "{scores:?}");
    for row in &found {
        for field in ["record_id", "name", "repo_relative_path", "span", "score"] {
            assert!(!row[field].is_null(), "{field}: {row}");
        }
    }
    // The record ID is a handle too, and the same question has one answer.
    assert_eq!(rows(&code, &[&id, "--limit", "10"]), found);
    assert_eq!(rows(&code, &["read_file", "--limit", "1"]).len(), 1);

    let (status, text, _) = similar(&code, &["read_file", "--format", "text"]);
    assert_eq!(status, Some(0));
    assert!(text.contains("read_file_bytes"), "{text}");
}

#[test]
fn a_handle_without_one_symbol_is_an_error() {
    let code = code();
    let (status, out, _) = similar(&code, &["nope::missing"]);
    assert_eq!(status, Some(1), "{out}");
    assert!(out.contains("\"code\":\"unknown_symbol_handle\""), "{out}");
    assert!(out.contains("nope::missing"), "{out}");

    let (status, out, _) = similar(&code, &["twin"]);
    assert_eq!(status, Some(1), "{out}");
    assert!(
        out.contains("\"code\":\"ambiguous_symbol_handle\""),
        "{out}"
    );
    for path in ["src/lib.rs", "src/main.rs"] {
        assert!(out.contains(&code.id(path, "twin")), "{path}: {out}");
    }
}

/// A test can be the question, and never an answer.
#[test]
fn a_test_finds_code_and_no_other_test() {
    let test = "#[test]\nfn checks() {}\n#[test]\nfn checks_again() {}\n";
    let code = Code::new(&[("src/lib.rs", LIB), ("tests/one.rs", test)]);
    let found = rows(&code, &["checks", "--limit", "25"]);
    let paths: Vec<_> = found
        .iter()
        .filter_map(|row| row["repo_relative_path"].as_str())
        .collect();
    assert!(!paths.is_empty());
    assert!(paths.iter().all(|path| *path == "src/lib.rs"), "{paths:?}");
}
