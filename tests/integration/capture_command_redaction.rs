//! Warden: a credential in a captured command line never reaches the graph.
//!
//! Threat model: a CI pipeline (or an operator) records the exact command that
//! produced a verification artefact with `--command`, and that command line
//! carries a credential (`GITHUB_TOKEN=ghp_… cargo test`,
//! `DATABASE_URL=postgres://u:pw@db/x cargo llvm-cov`). Anyone who can read the
//! resulting store or export (a teammate, an `eg serve` token holder, an MCP
//! agent) then reads the CI credential from the verification record, although
//! `docs/cli/capture-tests.md`, `capture-coverage.md` and `capture-bench.md`
//! promise that tokens and environment values never appear inline.
//!
//! Each test drives the real `eg` binary over shipped fixtures with sentinel
//! secrets and asserts: no sentinel byte in the output JSONL, every emitted
//! record clears the repository's own redaction gate
//! ([`aletheia_egregore::redaction::validate_record`]), and the non-secret
//! part of the command survives (per-span redaction, not a blanket wipe).

#![allow(missing_docs)]

use std::{fs, path::PathBuf};

use assert_cmd::Command;

use aletheia_egregore::{ir::GraphRecord, redaction::validate_record};

/// A sentinel GitHub token (`ghp_` + 36 alphanumerics).
const TOKEN_SENTINEL: &str = "ghp_WardenSentinel0123456789abcdefghijklm";
/// A sentinel database-URL password.
const PASSWORD_SENTINEL: &str = "WardenDbSentinelPw99";

fn hostile_command(tool: &str) -> String {
    format!(
        "GITHUB_TOKEN={TOKEN_SENTINEL} DATABASE_URL=postgres://ci:{PASSWORD_SENTINEL}@db/x {tool}"
    )
}

fn fixtures(lane: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(lane)
}

fn eg() -> Command {
    Command::cargo_bin("eg").expect("eg binary should build")
}

/// Asserts the emitted JSONL carries no sentinel, every record passes the
/// redaction gate, and the non-secret `tool` text survived.
fn assert_command_redacted(lane: &str, out: &std::path::Path, tool: &str) {
    let jsonl = fs::read_to_string(out).expect("capture should write the output file");
    assert!(
        !jsonl.contains(TOKEN_SENTINEL),
        "{lane}: raw GitHub token from --command reached the graph:\n{jsonl}"
    );
    assert!(
        !jsonl.contains(PASSWORD_SENTINEL),
        "{lane}: raw database password from --command reached the graph:\n{jsonl}"
    );
    for line in jsonl.lines() {
        let record: GraphRecord = serde_json::from_str(line).expect("every line is a GraphRecord");
        validate_record(&record)
            .unwrap_or_else(|e| panic!("{lane}: record fails the redaction gate: {e}"));
    }
    assert!(
        jsonl.contains(tool),
        "{lane}: the non-secret command text `{tool}` should survive redaction:\n{jsonl}"
    );
    assert!(
        jsonl.contains("<REDACTED:"),
        "{lane}: the redaction should leave an auditable marker:\n{jsonl}"
    );
}

#[test]
fn capture_tests_redacts_credentials_in_command() {
    let temp = tempfile::tempdir().expect("temp dir");
    let out = temp.path().join("tests.jsonl");
    let tool = "cargo test -p mini_crate -- --format json";
    eg().args(["capture-tests", "--input"])
        .arg(fixtures("capture_tests").join("passing.json"))
        .arg("--out")
        .arg(&out)
        .args([
            "--session-id",
            "sess-warden",
            "--commit",
            "abc123",
            "--suite",
            "unit",
            "--exit-code",
            "0",
            "--executed-at",
            "2026-12-18T00:00:00Z",
            "--command",
        ])
        .arg(hostile_command(tool))
        .assert()
        .success();
    assert_command_redacted("capture-tests", &out, tool);
}

#[test]
fn capture_coverage_redacts_credentials_in_command() {
    let temp = tempfile::tempdir().expect("temp dir");
    let out = temp.path().join("coverage.jsonl");
    let tool = "cargo llvm-cov --json";
    eg().args(["capture-coverage", "--input"])
        .arg(fixtures("capture_coverage").join("sample.json"))
        .arg("--out")
        .arg(&out)
        .args([
            "--session-id",
            "sess-warden",
            "--commit",
            "abc123",
            "--exit-code",
            "0",
            "--executed-at",
            "2026-12-18T00:00:00Z",
            "--command",
        ])
        .arg(hostile_command(tool))
        .assert()
        .success();
    assert_command_redacted("capture-coverage", &out, tool);
}

#[test]
fn capture_bench_redacts_credentials_in_command() {
    let temp = tempfile::tempdir().expect("temp dir");
    let out = temp.path().join("bench.jsonl");
    let tool = "cargo bench --bench scan";
    eg().args(["capture-bench", "--input"])
        .arg(fixtures("capture_bench").join("criterion-with-baseline"))
        .arg("--out")
        .arg(&out)
        .args([
            "--session-id",
            "sess-warden",
            "--commit",
            "abc123",
            "--suite",
            "benches",
            "--executed-at",
            "2026-12-18T00:00:00Z",
            "--command",
        ])
        .arg(hostile_command(tool))
        .assert()
        .success();
    assert_command_redacted("capture-bench", &out, tool);
}

/// `capture-proof` records the verifier argv it ran; a credential passed
/// through `--verus-arg` must not land raw in the `CommandRun` summary.
#[cfg(unix)]
#[test]
fn capture_proof_redacts_credentials_in_verifier_argv() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("temp dir");
    let src = fixtures("capture_proof");
    for name in ["verus-stub", "proof_pass.rs"] {
        fs::copy(src.join(name), temp.path().join(name)).expect("fixture should copy");
    }
    let stub = temp.path().join("verus-stub");
    let mut perms = fs::metadata(&stub).expect("stub").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&stub, perms).expect("chmod");
    let out = temp.path().join("proof.jsonl");
    eg().args(["capture-proof", "--target"])
        .arg(temp.path().join("proof_pass.rs"))
        .arg("--verus-bin")
        .arg(&stub)
        .arg(format!("--verus-arg=--log-token={TOKEN_SENTINEL}"))
        .args([
            "--session",
            "sess-warden",
            "--commit",
            "abc123",
            "--executed-at",
            "2026-12-18T00:00:00Z",
            "--out",
        ])
        .arg(&out)
        .assert()
        .success();
    assert_command_redacted("capture-proof", &out, "proof_pass.rs");
}
