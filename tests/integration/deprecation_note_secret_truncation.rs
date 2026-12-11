//! Warden regression: a secret in a `#[deprecated]` note must never reach the
//! graph partially, cut in half by the 256-character bound.
//!
//! Threat model: anyone who can land a commit in a repository (or a vendored
//! crate) that an operator runs `eg scan` on, and anyone downstream who reads
//! the resulting graph (`eg query deprecated-symbols`, an export, `eg serve`'s
//! code feed), obtains a prefix of an API token pasted into a
//! `#[deprecated(note = "...")]` payload, even though
//! `docs/cli/deprecated-symbols.md` promises the payload is passed through
//! redaction policy v1.
//!
//! Mechanism: `deprecation_literal_text` bounded the decoded note to
//! `MAX_DEPRECATION_STRING_LEN` characters BEFORE redacting it. When the cut
//! lands inside a token, the surviving prefix (`ghp_` plus fewer than 20
//! characters) is too short for the `api_token` detector, so the redactor
//! passes it through verbatim and the leaked bytes are persisted.
//!
//! The test drives the real `egregore scan` binary over a crafted fixture and
//! greps the written graph and the `--format text` render for the sentinel.

#![allow(missing_docs)]

use std::fs;

use assert_cmd::Command;

/// The token: `ghp_` plus 32 characters (well past the 20-character detector
/// floor). The sentinel is the part a truncated prefix would leak.
const TOKEN: &str = "ghp_WardenSentinel0123456789abcdefAB";
const SENTINEL: &str = "WardenSentinel";

/// Builds a note whose 256-character bound cuts the token right after the
/// sentinel: 238 filler characters, then `ghp_` (4) and `WardenSentinel` (14).
fn hostile_note() -> String {
    let filler = format!("{} ", "x".repeat(237));
    assert_eq!(filler.chars().count(), 238);
    let note = format!("{filler}{TOKEN}");
    let bounded: String = note.chars().take(256).collect();
    assert!(
        bounded.ends_with("ghp_WardenSentinel"),
        "fixture must place the cut inside the token: {bounded}"
    );
    note
}

fn lib_rs(note: &str) -> String {
    format!(
        "#[deprecated(since = \"1.0.0\", note = \"{note}\")]\npub fn old_api() -> usize {{\n    1\n}}\n\n#[deprecated = \"{note}\"]\npub fn older_api() -> usize {{\n    2\n}}\n\npub fn caller() -> usize {{\n    old_api() + older_api()\n}}\n"
    )
}

fn assert_no_sentinel(label: &str, text: &str) {
    let leaked: Vec<&str> = text.lines().filter(|l| l.contains(SENTINEL)).collect();
    assert!(
        leaked.is_empty(),
        "token prefix leaked into {label}:\n{}",
        leaked.join("\n")
    );
}

#[test]
fn deprecation_note_token_cut_by_the_bound_is_redacted_not_leaked() {
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    fs::write(repo.join("src/lib.rs"), lib_rs(&hostile_note())).expect("lib.rs");
    let graph = temp.path().join("graph.jsonl");

    Command::cargo_bin("egregore")
        .expect("binary should be built")
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let jsonl = fs::read_to_string(&graph).expect("scan wrote its graph");
    assert!(
        jsonl.contains("old_api") && jsonl.contains("older_api"),
        "fixture symbols must be in the graph"
    );
    assert_no_sentinel("the scan graph", &jsonl);

    for format in ["json", "text"] {
        let output = Command::cargo_bin("egregore")
            .expect("binary should be built")
            .args(["query", "deprecated-symbols", "--graph"])
            .arg(&graph)
            .args(["--format", format])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let stdout = String::from_utf8(output).expect("utf8 stdout");
        assert!(stdout.contains("old_api"), "lane must list the symbol");
        assert!(
            stdout.contains("<REDACTED:api_token:"),
            "the note must carry an api_token redaction marker ({format}):\n{stdout}"
        );
        assert_no_sentinel(&format!("deprecated-symbols --format {format}"), &stdout);
    }
}
