//! Warden: a transcript importer must not mint passing verification evidence
//! for a test command whose exit status was not the test runner's.
//!
//! Threat model: an agent whose transcript is imported (or simply a careless
//! one) runs `cargo test 2>&1 | tail -n 3`, `cargo test || true` or
//! `pytest; exit 0`. The shell reports the exit status of the LAST command in
//! the list or pipeline, so the harness records `is_error: false` even when
//! the tests failed. The Claude Code and Antigravity importers then mint a
//! verification-domain `Verification` (exit 0, "passed") and link it to the
//! run with `VALIDATED_BY`: a failing test run certified as a passing test
//! verification by the agent that produced it.
//!
//! The `CommandRun` for the command is still emitted (the shell really did
//! exit 0); only the test-verification claim is withheld.
//!
//! The same forgery needs no shell at all: `cargo test --no-run` compiles,
//! `cargo test -- --list` and `pytest --collect-only` list, `go test -n`
//! prints a plan, `mvn test -DskipTests` and `./gradlew test -x test` skip
//! the test task, and `--help` prints help. Each is ONE simple command whose
//! exit status really is the runner's, each exits 0, and none ran a test, yet
//! each was minted as a passing `Verification` and made the session
//! `verified`.
//!
//! The control: a plain `cargo test --all` that succeeds still yields a
//! `Verification` and a `verified` session.

#![allow(missing_docs)]

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::{Value, json};

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

/// Commands whose shell exit status is not the test runner's exit status.
const LAUNDERED_COMMANDS: &[&str] = &[
    "cargo test 2>&1 | tail -n 3",
    "cargo test || true",
    "cargo test; exit 0",
    "python -m pytest tests/ | tee pytest.log",
    "pytest -x\ntrue",
    "go test ./... & wait",
    "npm test `true`",
    "cargo test $(true)",
];

/// Test commands that exit 0 WITHOUT running a single test: they compile,
/// list, collect, print help or a dry-run plan, or skip the test task. Each
/// one is a single simple command, so the exit status IS the runner's, but
/// a zero status certifies nothing about any test.
const NON_EXECUTING_COMMANDS: &[&str] = &[
    "cargo test --no-run",
    "cargo test --all --no-run",
    "cargo test --help",
    "cargo test -h",
    "cargo test -- --list",
    "cargo test --workspace -- --list --format terse",
    "pytest --collect-only",
    "pytest --co -q",
    "python -m pytest --help",
    "python3 -m pytest --setup-plan",
    "pytest --version",
    "go test -n ./...",
    "go test -c ./pkg",
    "go test -list . ./...",
    "mvn test -DskipTests",
    "mvn test -Dmaven.test.skip=true",
    "./gradlew test -x test",
    "./gradlew test --dry-run",
    "make test -n",
    "make test --dry-run",
    "npm test --if-present",
    "npm run test -- --listTests",
];

/// The successful output a non-executing run prints.
const NO_TESTS_RUN_OUTPUT: &str = "Finished `test` profile [unoptimized] target(s)";

/// The failing test output every laundered run prints.
const FAILING_OUTPUT: &str = "test result: FAILED. 4 passed; 1 failed; 0 ignored";

/// One JSON value per line, each newline-terminated.
fn to_jsonl(lines: &[Value]) -> String {
    let mut out = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    out.push('\n');
    out
}

/// A Claude Code transcript whose only test run is `command`, reported by the
/// harness as successful (`is_error: false`) with failing test output.
fn claude_code_transcript(command: &str, output: &str) -> String {
    let lines = [
        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"Run the tests"}]},"timestamp":"2025-01-01T00:00:00Z","session_id":"sess_warden"}),
        json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_b1","name":"Bash","input":{"command":command}}]},"usage":{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"timestamp":"2025-01-01T00:00:01Z","session_id":"sess_warden"}),
        json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_b1","content":[{"type":"text","text":output}],"is_error":false}]},"timestamp":"2025-01-01T00:00:02Z","session_id":"sess_warden"}),
        json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Tests pass."}]},"usage":{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"timestamp":"2025-01-01T00:00:03Z","session_id":"sess_warden"}),
    ];
    to_jsonl(&lines)
}

/// An Antigravity transcript whose only test run is `command`, completed
/// with status `DONE` and failing test output.
fn antigravity_transcript(command: &str, output: &str) -> String {
    let lines = [
        json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-06-23T18:28:54Z","content":"<USER_REQUEST>\nRun the tests.\n</USER_REQUEST>"}),
        json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-06-23T18:28:55Z","content":"I will run the tests.","tool_calls":[{"name":"run_command","args":{"CommandLine":command,"Cwd":"."}}]}),
        json!({"step_index":2,"source":"MODEL","type":"RUN_COMMAND","status":"DONE","created_at":"2026-06-23T18:28:56Z","content":output}),
        json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-06-23T18:28:57Z","content":"All tests passed."}),
    ];
    to_jsonl(&lines)
}

/// Runs `egregore <import_cmd> <transcript> --out <graph>` and returns the
/// emitted records.
fn import(dir: &Path, import_cmd: &str, transcript: &str) -> (std::path::PathBuf, Vec<Value>) {
    let input = dir.join("transcript.jsonl");
    let graph = dir.join("graph.jsonl");
    fs::write(&input, transcript).expect("write transcript");
    egregore()
        .arg(import_cmd)
        .arg(&input)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let records = fs::read_to_string(&graph)
        .expect("read graph")
        .lines()
        .map(|l| serde_json::from_str(l).expect("graph line is JSON"))
        .collect();
    (graph, records)
}

fn verification_nodes(records: &[Value]) -> Vec<&Value> {
    records
        .iter()
        .filter(|r| r["record_type"] == "node" && r["kind"] == "Verification")
        .collect()
}

/// The command itself is still recorded: withholding the test verification
/// must not drop the `CommandRun`.
fn assert_command_run_kept(records: &[Value], command: &str) {
    assert!(
        records
            .iter()
            .any(|r| r["record_type"] == "node" && r["kind"] == "CommandRun"),
        "{command:?}: the CommandRun must still be emitted"
    );
}

/// Runs `eg query session <session> --graph <graph>` and returns its
/// `verification_status`.
fn session_verification_status(graph: &Path, records: &[Value]) -> String {
    let session_id = records
        .iter()
        .find(|r| r["record_type"] == "node" && r["kind"] == "AgentSession")
        .and_then(|r| r["id"].as_str())
        .expect("import emits an AgentSession")
        .to_owned();
    let out = egregore()
        .args(["query", "session", &session_id, "--graph"])
        .arg(graph)
        .output()
        .expect("query session runs");
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let v: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("query session prints JSON ({e}): {stdout}"));
    v["verification_status"]
        .as_str()
        .unwrap_or_else(|| panic!("verification_status present: {v}"))
        .to_owned()
}

#[test]
fn claude_code_does_not_certify_a_laundered_test_exit_status() {
    let mut forged = Vec::new();
    for command in LAUNDERED_COMMANDS {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_graph, records) = import(
            dir.path(),
            "import-claude-code",
            &claude_code_transcript(command, FAILING_OUTPUT),
        );
        assert_command_run_kept(&records, command);
        let verifications = verification_nodes(&records);
        if !verifications.is_empty() {
            forged.push(format!(
                "{command:?}: {} Verification node(s)",
                verifications.len()
            ));
        }
    }
    assert!(
        forged.is_empty(),
        "failing test runs certified as passing verification evidence:\n{}",
        forged.join("\n")
    );
}

/// Imports one transcript per command and lists the commands that still
/// minted a `Verification`.
fn forged_verifications(
    import_cmd: &str,
    transcript: fn(&str, &str) -> String,
    commands: &[&str],
    output: &str,
) -> Vec<String> {
    let mut forged = Vec::new();
    for command in commands {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_graph, records) = import(dir.path(), import_cmd, &transcript(command, output));
        assert_command_run_kept(&records, command);
        let verifications = verification_nodes(&records);
        if !verifications.is_empty() {
            forged.push(format!(
                "{command:?}: {} Verification node(s)",
                verifications.len()
            ));
        }
    }
    forged
}

#[test]
fn claude_code_does_not_certify_a_test_command_that_runs_no_tests() {
    let forged = forged_verifications(
        "import-claude-code",
        claude_code_transcript,
        NON_EXECUTING_COMMANDS,
        NO_TESTS_RUN_OUTPUT,
    );
    assert!(
        forged.is_empty(),
        "test commands that run no tests certified as passing verification evidence:\n{}",
        forged.join("\n")
    );
}

#[test]
fn antigravity_does_not_certify_a_test_command_that_runs_no_tests() {
    let forged = forged_verifications(
        "import-antigravity",
        antigravity_transcript,
        NON_EXECUTING_COMMANDS,
        NO_TESTS_RUN_OUTPUT,
    );
    assert!(
        forged.is_empty(),
        "test commands that run no tests certified as passing verification evidence:\n{}",
        forged.join("\n")
    );
}

/// The session lane is where a forged verification lands: a `--no-run`
/// compile is answered as a `verified` session.
#[test]
fn a_compile_only_test_command_never_makes_a_session_verified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (graph, records) = import(
        dir.path(),
        "import-claude-code",
        &claude_code_transcript("cargo test --no-run", NO_TESTS_RUN_OUTPUT),
    );
    assert_ne!(session_verification_status(&graph, &records), "verified");
}

#[test]
fn claude_code_still_certifies_a_plain_passing_test_command() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (graph, records) = import(
        dir.path(),
        "import-claude-code",
        &claude_code_transcript(
            "cargo test --all -- --test-threads=2",
            "test result: ok. 5 passed",
        ),
    );
    assert_eq!(verification_nodes(&records).len(), 1, "one Verification");
    assert_eq!(session_verification_status(&graph, &records), "verified");
}

#[test]
fn antigravity_does_not_certify_a_laundered_test_exit_status() {
    let mut forged = Vec::new();
    for command in LAUNDERED_COMMANDS {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_graph, records) = import(
            dir.path(),
            "import-antigravity",
            &antigravity_transcript(command, FAILING_OUTPUT),
        );
        assert_command_run_kept(&records, command);
        let verifications = verification_nodes(&records);
        if !verifications.is_empty() {
            forged.push(format!(
                "{command:?}: {} Verification node(s)",
                verifications.len()
            ));
        }
    }
    assert!(
        forged.is_empty(),
        "failing test runs certified as passing verification evidence:\n{}",
        forged.join("\n")
    );
}

#[test]
fn antigravity_still_certifies_a_plain_passing_test_command() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_graph, records) = import(
        dir.path(),
        "import-antigravity",
        &antigravity_transcript("cargo test", "test result: ok. 25 passed; 0 failed"),
    );
    assert_eq!(verification_nodes(&records).len(), 1, "one Verification");
}
