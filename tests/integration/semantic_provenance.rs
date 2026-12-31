#![allow(missing_docs)]
//! Each `eg query semantic` answer begins with the provenance of its vectors
//! (issue #243): the model of the question, the model of the store, the
//! metric, a fingerprint and whether both models are one.

#![cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]

use assert_cmd::Command;
use serde_json::Value;

use crate::stored::Code;

fn semantic(code: &Code, format: &str) -> String {
    let output = Command::cargo_bin("eg")
        .expect("binary builds")
        .args(["query", "semantic", "request timeout", "--format", format])
        .arg("--data-dir")
        .arg(code.dir())
        .output()
        .expect("eg runs");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout).expect("utf8")
}

#[test]
fn an_answer_begins_with_the_provenance_of_its_vectors() {
    let code = Code::new(&[("src/lib.rs", "pub fn request_timeout() {}\n")]);
    let json = semantic(&code, "json");
    let first: Value = serde_json::from_str(json.lines().next().unwrap()).unwrap();
    let provenance = &first["embedding_provenance"];
    assert_eq!(provenance["query_model"], provenance["index_model"]);
    assert_eq!(provenance["model_match"], true, "{provenance}");
    assert_eq!(provenance["metric"], "cosine");
    let fingerprint = provenance["index_fingerprint"].as_str().unwrap();
    assert_eq!(fingerprint.len(), 64, "{fingerprint}");
    assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(semantic(&code, "json"), json, "one store has one answer");

    let text = semantic(&code, "text");
    let stamp = |line: &&str| line.starts_with("embedding_provenance:");
    assert_eq!(
        text.lines().position(|line| stamp(&line)),
        Some(0),
        "{text}"
    );
    assert_eq!(text.lines().filter(stamp).count(), 1, "{text}");
}
