//! Wayfinder: every `eg write …` `invalid_field` rejection names the accepted
//! shape in a stable `expected` field.
//!
//! Baseline (edge build of trunk b8b8fd9, 2026-12-21): 0 of the 19
//! CLI-reachable `invalid_field` modes below carried a remedy. The envelope
//! named the field only, so an agent had to open `--help` (14 modes) or guess
//! (5 modes whose rule `--help` never states) before its retry.
//!
//! The `expected` text is static and allow-listed: it never echoes the
//! rejected value (each case below passes a unique sentinel and asserts that
//! the sentinel is absent from stderr).

#![allow(missing_docs)]

use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

const SYM: &str = "codegraph:v9:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SENTINEL: &str = "WAYFINDER_SENTINEL";

fn eg() -> Command {
    Command::cargo_bin("eg").expect("eg binary should run")
}

fn provenance() -> Vec<String> {
    [
        "--agent-id",
        "a1",
        "--session-id",
        "s1",
        "--observed-at",
        "2026-05-30T10:00:00Z",
        "--source-handle",
        "src/lib.rs:sha256:abc",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn source_artifact() -> Vec<String> {
    [
        "--source-artifact-path",
        "logs/run.txt",
        "--source-artifact-hash",
        "sha256:abc",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).to_owned()).collect()
}

/// One rejection mode: subcommand args (without `--out`), the field the
/// envelope must name, and a substring the `expected` text must contain.
struct Case {
    name: &'static str,
    args: Vec<String>,
    field: &'static str,
    expected_contains: &'static str,
}

#[allow(clippy::too_many_lines)]
fn cases(patch: &Path) -> Vec<Case> {
    let patch = patch.to_str().expect("utf-8 temp path").to_owned();
    let big_stdout = format!("{SENTINEL}{}", "a".repeat(17_000));
    let ts_bad = format!("{SENTINEL} 10:00");
    let mut bad_time_prov = provenance();
    bad_time_prov[5].clone_from(&ts_bad);
    let p = provenance();
    let sa = source_artifact();
    let join = |parts: &[Vec<String>]| parts.concat();
    vec![
        Case {
            name: "observation.observed_at",
            args: join(&[
                owned(&["write", "observation"]),
                bad_time_prov.clone(),
                owned(&["--text", "x", "--evidence-target", SYM]),
            ]),
            field: "observed_at",
            expected_contains: "RFC 3339",
        },
        Case {
            name: "observation.agent_kind",
            args: join(&[
                owned(&["write", "observation"]),
                p.clone(),
                owned(&["--agent-kind", SENTINEL, "--text", "x"]),
                owned(&["--evidence-target", SYM]),
            ]),
            field: "agent_kind",
            expected_contains: "claude-code",
        },
        Case {
            name: "observation.confidence",
            args: join(&[
                owned(&["write", "observation"]),
                p.clone(),
                owned(&["--text", "x", "--confidence", "1.5"]),
                owned(&["--evidence-target", SYM]),
            ]),
            field: "confidence",
            expected_contains: "[0.0, 1.0]",
        },
        Case {
            name: "observation.evidence_domain",
            args: join(&[
                owned(&["write", "observation"]),
                p.clone(),
                owned(&["--text", "x", "--evidence-target", SYM]),
                owned(&["--evidence-domain", SENTINEL]),
            ]),
            field: "evidence_domain",
            expected_contains: "verification",
        },
        Case {
            name: "command-evidence.executed_at",
            args: join(&[
                owned(&["write", "command-evidence"]),
                p.clone(),
                sa.clone(),
                owned(&["--executed-at", SENTINEL, "--exit-code", "0"]),
            ]),
            field: "executed_at",
            expected_contains: "RFC 3339",
        },
        Case {
            name: "command-evidence.evidence_quality",
            args: join(&[
                owned(&["write", "command-evidence"]),
                p.clone(),
                sa.clone(),
                owned(&["--executed-at", "2026-05-30T10:00:00Z"]),
                owned(&["--exit-code", "0", "--evidence-quality", SENTINEL]),
            ]),
            field: "evidence_quality",
            expected_contains: "referenced_only",
        },
        Case {
            name: "command-evidence.stdout",
            args: join(&[
                owned(&["write", "command-evidence"]),
                p.clone(),
                sa.clone(),
                owned(&["--executed-at", "2026-05-30T10:00:00Z"]),
                owned(&["--exit-code", "0", "--stdout"]),
                vec![big_stdout],
            ]),
            field: "stdout",
            expected_contains: "16384 bytes",
        },
        Case {
            name: "artifact.patch_status",
            args: join(&[
                owned(&["write", "artifact"]),
                p.clone(),
                sa.clone(),
                vec!["--patch-file".to_owned(), patch.clone()],
                owned(&["--patch-status", SENTINEL]),
            ]),
            field: "patch_status",
            expected_contains: "applied_clean",
        },
        Case {
            name: "artifact.target_files",
            args: join(&[
                owned(&["write", "artifact"]),
                p.clone(),
                sa.clone(),
                vec!["--patch-file".to_owned(), patch.clone()],
                owned(&["--patch-status", "invalid_syntax"]),
                owned(&["--target-file", SENTINEL]),
            ]),
            field: "target_files",
            expected_contains: "invalid_syntax",
        },
        Case {
            name: "artifact.base_commit",
            args: join(&[
                owned(&["write", "artifact"]),
                p.clone(),
                sa.clone(),
                vec!["--patch-file".to_owned(), patch],
                owned(&["--patch-status", "invalid_no_base"]),
                owned(&["--base-commit", SENTINEL]),
            ]),
            field: "base_commit",
            expected_contains: "invalid_no_base",
        },
        Case {
            name: "verification.status",
            args: join(&[
                owned(&["write", "verification"]),
                p.clone(),
                sa.clone(),
                owned(&["--executed-at", "2026-05-30T10:00:00Z"]),
                owned(&["--status", SENTINEL, "--verification-kind", "test"]),
            ]),
            field: "status",
            expected_contains: "timeout",
        },
        Case {
            name: "verification.evidence_quality",
            args: join(&[
                owned(&["write", "verification"]),
                p.clone(),
                sa.clone(),
                owned(&["--executed-at", "2026-05-30T10:00:00Z"]),
                owned(&["--status", "pass", "--verification-kind", "test"]),
                owned(&["--evidence-quality", SENTINEL]),
            ]),
            field: "evidence_quality",
            expected_contains: "medium",
        },
        Case {
            name: "verification.linked_command_evidence_id",
            args: join(&[
                owned(&["write", "verification"]),
                p.clone(),
                sa,
                owned(&["--executed-at", "2026-05-30T10:00:00Z"]),
                owned(&["--status", "pass", "--verification-kind", "test"]),
                owned(&["--linked-command-evidence-id", SENTINEL]),
            ]),
            field: "linked_command_evidence_id",
            expected_contains: "agent_memory:v1:",
        },
        Case {
            name: "decision.confidence",
            args: join(&[
                owned(&["write", "decision"]),
                p.clone(),
                owned(&["--decision", "d", "--rationale", "r", "--scope", "crate"]),
                owned(&["--confidence", "2", "--evidence-target", SYM]),
            ]),
            field: "confidence",
            expected_contains: "[0.0, 1.0]",
        },
        Case {
            name: "decision.evidence_domain",
            args: join(&[
                owned(&["write", "decision"]),
                p.clone(),
                owned(&["--decision", "d", "--rationale", "r", "--scope", "crate"]),
                owned(&["--evidence-target", SYM, "--evidence-domain", SENTINEL]),
            ]),
            field: "evidence_domain",
            expected_contains: "codegraph",
        },
        Case {
            name: "failure.failure_kind",
            args: join(&[
                owned(&["write", "failure"]),
                p.clone(),
                owned(&["--agent-kind", "codex", "--failure-kind", SENTINEL]),
                owned(&["--text", "t", "--failed-on", SYM]),
            ]),
            field: "failure_kind",
            expected_contains: "workflow_blocked",
        },
        Case {
            name: "failure.exit_code",
            args: join(&[
                owned(&["write", "failure"]),
                p.clone(),
                owned(&["--agent-kind", "codex"]),
                owned(&["--failure-kind", "workflow_blocked", "--text", "t"]),
                owned(&["--exit-code", "1", "--failed-on", SYM]),
            ]),
            field: "exit_code",
            expected_contains: "command_failure",
        },
        Case {
            name: "failure.failed_on",
            args: join(&[
                owned(&["write", "failure"]),
                p.clone(),
                owned(&["--agent-kind", "codex"]),
                owned(&["--failure-kind", "command_failure", "--text", "t"]),
                owned(&["--failed-on", SENTINEL]),
            ]),
            field: "failed_on",
            expected_contains: "codegraph:",
        },
        Case {
            name: "failure.references_task",
            args: join(&[
                owned(&["write", "failure"]),
                p,
                owned(&["--agent-kind", "codex"]),
                owned(&["--failure-kind", "workflow_blocked", "--text", "t"]),
                owned(&["--references-task", SENTINEL]),
            ]),
            field: "references_task",
            expected_contains: "project:",
        },
    ]
}

/// Runs one case and returns `(exit code, stdout, parsed stderr envelope)`.
fn run(case: &Case, out: &Path) -> (Option<i32>, Vec<u8>, String, Value) {
    let output = eg()
        .args(&case.args)
        .arg("--out")
        .arg(out)
        .output()
        .expect("eg runs");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    let envelope: Value = serde_json::from_str(stderr.trim()).unwrap_or_else(|e| {
        panic!(
            "{}: stderr is not one JSON envelope ({e}): {stderr}",
            case.name
        )
    });
    (output.status.code(), output.stdout, stderr, envelope)
}

#[test]
fn every_cli_invalid_field_rejection_names_the_accepted_shape() {
    let temp = tempfile::tempdir().expect("temp dir");
    let patch = temp.path().join("p.diff");
    std::fs::write(
        &patch,
        "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n",
    )
    .expect("patch file");
    let out = temp.path().join("out.jsonl");
    let all = cases(&patch);
    assert_eq!(all.len(), 19, "the baseline inventory has 19 modes");
    let mut missing = Vec::new();
    for case in &all {
        let (code, stdout, stderr, envelope) = run(case, &out);
        // The existing contract is unchanged: exit 1, clean stdout, the
        // same code and field, and nothing written.
        assert_eq!(code, Some(1), "{}: exit code; stderr {stderr}", case.name);
        assert!(stdout.is_empty(), "{}: stdout must stay empty", case.name);
        assert_eq!(envelope["code"], "invalid_field", "{}: {stderr}", case.name);
        assert_eq!(envelope["field"], case.field, "{}: {stderr}", case.name);
        assert!(
            !out.exists(),
            "{}: a rejected write wrote output",
            case.name
        );
        assert!(
            !stderr.contains(SENTINEL),
            "{}: the envelope echoed the rejected value: {stderr}",
            case.name
        );
        match envelope["expected"].as_str() {
            Some(text) if text.contains(case.expected_contains) => {}
            _ => missing.push(format!("{}: {stderr}", case.name)),
        }
    }
    assert!(
        missing.is_empty(),
        "remedy present on {}/{} modes; missing:\n{}",
        all.len() - missing.len(),
        all.len(),
        missing.join("\n")
    );
}

#[test]
fn missing_field_envelope_is_byte_identical_to_the_shipped_shape() {
    let temp = tempfile::tempdir().expect("temp dir");
    let out = temp.path().join("out.jsonl");
    let output = eg()
        .args([
            "write",
            "observation",
            "--session-id",
            "s1",
            "--observed-at",
            "2026-05-30T10:00:00Z",
            "--source-handle",
            "h",
            "--text",
            "x",
            "--evidence-target",
            SYM,
            "--out",
        ])
        .arg(&out)
        .output()
        .expect("eg runs");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).expect("utf-8"),
        "{\"code\":\"missing_field\", \"field\":\"agent_id\"}\n"
    );
}
