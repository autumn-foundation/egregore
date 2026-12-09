//! Warden regression: credential-bearing URLs in a captured log must not survive
//! `eg scan-logs` into the graph.
//!
//! Threat model: an attacker (or just an unlucky application) whose log line
//! carries a database URL with an embedded password — `postgres://user:pw@host/db`
//! — gets that password persisted verbatim in `ErrorSignature.template_excerpt`,
//! `LogEvent.event_excerpt`, and the signature `summary` of the graph that
//! `eg scan-logs` writes, even though `docs/schema/redaction.md` names
//! `database_url` as a class that must be redacted before persistence and promises
//! "a secret never enters the fingerprint hash preimage".
//!
//! Mechanism: `template-v1` normalization ran BEFORE secret detection and rewrote
//! `//user` into `<PATH>`, destroying the `scheme://user:password@` shape the
//! `database_url` detector keys on while leaving the password bytes in place.
//!
//! The test drives the real `egregore scan-logs` binary over a crafted plain-text
//! log and a jsonl-v1 log, then greps the written graph for sentinel passwords.

#![allow(missing_docs)]

use std::fs;

use assert_cmd::Command;
use serde_json::Value;

/// Sentinel passwords. None of them may appear anywhere in the written graph.
const SENTINELS: &[&str] = &[
    "WardenPgPw0001",
    "WardenMyPw0002",
    "WardenRdPw0003",
    "WardenMgPw0004",
    "WardenJsPw0005",
];

fn plain_log() -> String {
    [
        "2026-12-01T10:00:00Z ERROR db connect failed url=postgres://admin:WardenPgPw0001@db.internal:5432/prod",
        "2026-12-01T10:00:01Z ERROR replica lost mysql://root:WardenMyPw0002@10.0.0.9/app",
        "2026-12-01T10:00:02Z ERROR cache down redis://:WardenRdPw0003@cache:6379/0",
        "2026-12-01T10:00:03Z ERROR mongo auth mongodb+srv://svc:WardenMgPw0004@cluster0.example.net/db",
        "",
    ]
    .join("\n")
}

fn jsonl_log() -> String {
    let line = serde_json::json!({
        "timestamp": "2026-12-01T10:00:04Z",
        "level": "error",
        "message": "pool init failed for postgresql://app:WardenJsPw0005@pg/app",
    });
    format!("{line}\n")
}

fn scan(log: &std::path::Path, repo: &std::path::Path, out: &std::path::Path) -> String {
    Command::cargo_bin("egregore")
        .expect("binary should be built")
        .arg("scan-logs")
        .arg(log)
        .arg("--repo-path")
        .arg(repo)
        .arg("--out")
        .arg(out)
        .arg("--repo-id-override")
        .arg("warden-log-fixture")
        .assert()
        .success();
    fs::read_to_string(out).expect("scan-logs wrote its graph")
}

fn assert_no_sentinel_and_marked(jsonl: &str, expected_signatures: usize) {
    for sentinel in SENTINELS {
        assert!(
            !jsonl.contains(sentinel),
            "credential sentinel {sentinel} leaked into the scan-logs graph:\n{}",
            jsonl
                .lines()
                .filter(|l| l.contains(sentinel))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    let signatures: Vec<Value> = jsonl
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid json line"))
        .filter(|r| r["record_type"] == "node" && r["kind"] == "ErrorSignature")
        .collect();
    assert_eq!(signatures.len(), expected_signatures);
    for sig in &signatures {
        let excerpt = sig["log"]["template_excerpt"].as_str().unwrap_or_default();
        assert!(
            excerpt.starts_with("<REDACTED:database_url:"),
            "credential-URL signature must carry a database_url marker, got {excerpt}"
        );
        assert_eq!(sig["redaction_policy_version"], "v1");
    }
}

#[test]
fn plain_text_log_database_url_passwords_never_reach_the_graph() {
    let temp = tempfile::tempdir().expect("temp dir");
    let log = temp.path().join("app.log");
    fs::write(&log, plain_log()).expect("write log");
    let jsonl = scan(&log, temp.path(), &temp.path().join("log.graph.jsonl"));
    assert_no_sentinel_and_marked(&jsonl, 4);
}

#[test]
fn jsonl_log_database_url_passwords_never_reach_the_graph() {
    let temp = tempfile::tempdir().expect("temp dir");
    let log = temp.path().join("app.jsonl");
    fs::write(&log, jsonl_log()).expect("write log");
    let jsonl = scan(&log, temp.path(), &temp.path().join("log.graph.jsonl"));
    assert_no_sentinel_and_marked(&jsonl, 1);
}

#[test]
fn credential_free_database_urls_are_not_over_redacted() {
    // A URL with no password is not a secret; the fix must not turn every
    // `postgres://` mention into a marker (it detects on the raw message, which
    // already exempts `scheme://user@host` and `scheme://host`).
    let temp = tempfile::tempdir().expect("temp dir");
    let log = temp.path().join("app.log");
    fs::write(
        &log,
        "2026-12-01T10:00:00Z ERROR connect failed postgres://readonly@db.internal/prod\n",
    )
    .expect("write log");
    let jsonl = scan(&log, temp.path(), &temp.path().join("log.graph.jsonl"));
    assert!(
        !jsonl.contains("<REDACTED:"),
        "a credential-free URL must not be redacted: {jsonl}"
    );
}
