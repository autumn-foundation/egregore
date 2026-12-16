//! Warden: HTTP-header and URL-query credentials must not survive into the graph.
//!
//! Threat model: an application (or an attacker who can make it log a request)
//! writes a line such as `x-api-key: <key>`, `Authorization: Basic <b64>` or
//! `GET /v1?access_token=<token>` into a log that an operator runs
//! `eg scan-logs` over; or an agent whose transcript is imported runs
//! `curl -H "x-api-key: <key>" …`. `docs/schema/redaction.md` names the
//! `api_token` class ("API keys, bearer tokens, OAuth access/refresh tokens")
//! as one that must be redacted before persistence, and reserves
//! `LogEvent.event_excerpt`, `ErrorSignature.template_excerpt` and
//! `ToolCall.arguments_summary` for that policy. The detectors only knew vendor
//! prefixes (`ghp_`, `sk-`, …), `Bearer <token>` and `UPPER_CASE` env
//! assignments, so every one of these forms was persisted verbatim.
//!
//! The test drives the real `egregore scan-logs` and `import-claude-code`
//! entry points over crafted inputs and greps the written graph for sentinel
//! credentials. A control asserts that header names and query keys with no
//! credential-shaped value are left alone.

#![allow(missing_docs)]

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::{Value, json};

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("binary should be built")
}

/// Sentinel credentials. None may appear anywhere in a written graph.
const SENTINELS: &[&str] = &[
    "WardenXApiKeySentinel0001",
    // base64("Warden:BasicSentinel0002")
    "V2FyZGVuOkJhc2ljU2VudGluZWwwMDAy",
    "WardenQueryKeySentinel0003",
    "WardenAccessTokSentinel0004",
    "WardenGitlabTokSentinel0006",
    "WardenGhTokenSentinel0007",
    "WardenJsonHdrSentinel0008",
    "WardenProxyAuthSentinel0009",
    "WardenRefreshSentinel0010",
    "WardenClientSecretSentinel0011",
];

fn plain_log() -> String {
    [
        "2026-12-01T10:00:00Z ERROR upstream rejected request x-api-key: WardenXApiKeySentinel0001",
        "2026-12-01T10:00:01Z ERROR proxy auth failed Authorization: Basic V2FyZGVuOkJhc2ljU2VudGluZWwwMDAy",
        "2026-12-01T10:00:02Z ERROR GET https://api.example.com/v1/items?api_key=WardenQueryKeySentinel0003&page=2 returned 401",
        "2026-12-01T10:00:03Z ERROR oauth callback https://app.example.com/cb?state=x&access_token=WardenAccessTokSentinel0004 expired",
        "2026-12-01T10:00:05Z ERROR gitlab call PRIVATE-TOKEN: WardenGitlabTokSentinel0006 rejected",
        "2026-12-01T10:00:06Z ERROR github call authorization: token WardenGhTokenSentinel0007 rejected",
        "2026-12-01T10:00:07Z ERROR request headers={\"X-Api-Key\": \"WardenJsonHdrSentinel0008\", \"accept\": \"*/*\"}",
        "2026-12-01T10:00:08Z ERROR tunnel refused Proxy-Authorization: Basic WardenProxyAuthSentinel0009",
        "2026-12-01T10:00:09Z ERROR token refresh POST /oauth/token?grant_type=refresh_token&refresh_token=WardenRefreshSentinel0010 failed",
        "",
    ]
    .join("\n")
}

fn jsonl_log() -> String {
    let line = json!({
        "timestamp": "2026-12-01T10:00:10Z",
        "level": "error",
        "message": "token exchange failed for https://idp.example.com/token?client_id=app&client_secret=WardenClientSecretSentinel0011",
    });
    format!("{line}\n")
}

fn scan_logs(log: &Path, repo: &Path, out: &Path) -> String {
    egregore()
        .arg("scan-logs")
        .arg(log)
        .arg("--repo-path")
        .arg(repo)
        .arg("--out")
        .arg(out)
        .arg("--repo-id-override")
        .arg("warden-http-cred-fixture")
        .assert()
        .success();
    fs::read_to_string(out).expect("scan-logs wrote its graph")
}

fn assert_no_sentinel(graph: &str) {
    for sentinel in SENTINELS {
        assert!(
            !graph.contains(sentinel),
            "credential sentinel {sentinel} leaked into the graph:\n{}",
            graph
                .lines()
                .filter(|l| l.contains(sentinel))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

fn excerpts(graph: &str) -> Vec<String> {
    graph
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid json line"))
        .filter(|r| r["record_type"] == "node" && r["kind"] == "LogEvent")
        .filter_map(|r| r["log"]["event_excerpt"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn plain_text_log_header_and_query_credentials_never_reach_the_graph() {
    let temp = tempfile::tempdir().expect("temp dir");
    let log = temp.path().join("app.log");
    fs::write(&log, plain_log()).expect("write log");
    let graph = scan_logs(&log, temp.path(), &temp.path().join("log.graph.jsonl"));
    assert_no_sentinel(&graph);
    let excerpts = excerpts(&graph);
    assert_eq!(excerpts.len(), 9, "one event per line: {excerpts:?}");
    for excerpt in &excerpts {
        assert!(
            excerpt.contains("<REDACTED:api_token:"),
            "every credential line carries an api_token marker, got {excerpt}"
        );
    }
}

#[test]
fn jsonl_log_query_credentials_never_reach_the_graph() {
    let temp = tempfile::tempdir().expect("temp dir");
    let log = temp.path().join("app.jsonl");
    fs::write(&log, jsonl_log()).expect("write log");
    let graph = scan_logs(&log, temp.path(), &temp.path().join("log.graph.jsonl"));
    assert_no_sentinel(&graph);
    assert!(graph.contains("<REDACTED:api_token:"), "{graph}");
}

#[test]
fn credential_free_headers_and_query_strings_are_not_over_redacted() {
    let temp = tempfile::tempdir().expect("temp dir");
    let log = temp.path().join("app.log");
    fs::write(
        &log,
        [
            // Header names with no value, a short value, or a non-credential scheme.
            "2026-12-01T10:00:00Z ERROR missing header x-api-key",
            "2026-12-01T10:00:01Z ERROR rejected Authorization: Negotiate",
            "2026-12-01T10:00:02Z ERROR GET https://api.example.com/v1/items?page=2&sort=name returned 500",
            "2026-12-01T10:00:03Z ERROR GET https://api.example.com/v1/items?api_key=&page=2 returned 401",
            "",
        ]
        .join("\n"),
    )
    .expect("write log");
    let graph = scan_logs(&log, temp.path(), &temp.path().join("log.graph.jsonl"));
    assert!(
        !graph.contains("<REDACTED:"),
        "credential-free lines must not be redacted: {graph}"
    );
}

#[test]
fn transcript_curl_header_and_query_credentials_never_reach_the_graph() {
    let command = "curl -H \"x-api-key: WardenXApiKeySentinel0001\" \
                   -H \"Authorization: Basic V2FyZGVuOkJhc2ljU2VudGluZWwwMDAy\" \
                   \"https://api.example.com/v1?access_token=WardenAccessTokSentinel0004\"";
    let lines = [
        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"Call the API"}]},"timestamp":"2025-01-01T00:00:00Z","session_id":"sess_warden_http"}),
        json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_h1","name":"Bash","input":{"command":command}}]},"timestamp":"2025-01-01T00:00:01Z","session_id":"sess_warden_http"}),
        json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_h1","content":[{"type":"text","text":"{\"ok\":true}"}],"is_error":false}]},"timestamp":"2025-01-01T00:00:02Z","session_id":"sess_warden_http"}),
    ];
    let transcript = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let temp = tempfile::tempdir().expect("temp dir");
    let input = temp.path().join("transcript.jsonl");
    let out = temp.path().join("graph.jsonl");
    fs::write(&input, transcript).expect("write transcript");
    egregore()
        .arg("import-claude-code")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();
    let graph = fs::read_to_string(&out).expect("read graph");
    assert_no_sentinel(&graph);
    assert!(graph.contains("<REDACTED:api_token:"), "{graph}");
}

#[test]
fn scanned_source_header_and_query_credentials_never_reach_the_graph() {
    // A hostile (or careless) repository embeds a credential in a string
    // literal; the const signature and file summary capture the literal.
    let temp = tempfile::tempdir().expect("temp dir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir");
    fs::write(
        repo.join("src/lib.rs"),
        "/// Header the client sends.\n\
         pub const AUTH_HEADER: &str = \"Authorization: Basic V2FyZGVuOkJhc2ljU2VudGluZWwwMDAy\";\n\
         /// Endpoint the client calls.\n\
         pub const ENDPOINT: &str = \"https://api.example.com/v1?api_key=WardenQueryKeySentinel0003\";\n",
    )
    .expect("write source");
    let out = temp.path().join("graph.jsonl");
    egregore()
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();
    let graph = fs::read_to_string(&out).expect("read graph");
    assert_no_sentinel(&graph);
    assert!(
        graph.contains("Authorization: Basic «redacted:secret»"),
        "the header name and scheme stay as context: {graph}"
    );
}

/// Credentials whose value contains a byte outside the URL-safe / base64
/// alphabet (`!`, `$`, `@`, `*`, `^`, …). Passwords routinely do. The value
/// used to end at the first such byte, so a short head (`Wd`) fell under the
/// 8-byte floor and the WHOLE credential was persisted, or a long head was
/// masked and the tail after the punctuation was persisted.
const PUNCTUATED_SENTINELS: &[&str] = &[
    "PunctQuerySentinel0012",
    "PunctHeaderSentinel0013",
    "PunctTailSentinel0014",
    "PunctJsonHdrSentinel0015",
    "PunctCurlSentinel0016",
];

fn assert_no_punctuated_sentinel(graph: &str) {
    for sentinel in PUNCTUATED_SENTINELS {
        assert!(
            !graph.contains(sentinel),
            "punctuated credential {sentinel} leaked into the graph:\n{}",
            graph
                .lines()
                .filter(|l| l.contains(sentinel))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

#[test]
fn punctuated_header_and_query_credentials_never_reach_the_graph() {
    let temp = tempfile::tempdir().expect("temp dir");
    let log = temp.path().join("app.log");
    fs::write(
        &log,
        [
            "2026-12-01T10:00:00Z ERROR login GET https://app.example.com/login?user=bob&password=Wd!PunctQuerySentinel0012 returned 401",
            "2026-12-01T10:00:01Z ERROR upstream rejected x-api-key: Wd$PunctHeaderSentinel0013",
            "2026-12-01T10:00:02Z ERROR GET https://api.example.com/v1?client_secret=abcdefgh*PunctTailSentinel0014&page=2 returned 401",
            "2026-12-01T10:00:03Z ERROR request headers={\"X-Api-Key\": \"Wd^PunctJsonHdrSentinel0015\", \"accept\": \"*/*\"}",
            "",
        ]
        .join("\n"),
    )
    .expect("write log");
    let graph = scan_logs(&log, temp.path(), &temp.path().join("log.graph.jsonl"));
    assert_no_punctuated_sentinel(&graph);
    let excerpts = excerpts(&graph);
    assert_eq!(excerpts.len(), 4, "one event per line: {excerpts:?}");
    for excerpt in &excerpts {
        assert!(
            excerpt.contains("<REDACTED:api_token:"),
            "every credential line carries an api_token marker, got {excerpt}"
        );
    }
    // The query value ends at the next parameter, which stays as context.
    assert!(
        excerpts.iter().any(|e| e.contains("&page=")),
        "the following query parameter is not swallowed: {excerpts:?}"
    );
}

#[test]
fn transcript_punctuated_curl_credentials_never_reach_the_graph() {
    let command = "curl -H 'x-api-key: Wd@PunctCurlSentinel0016' \
                   'https://api.example.com/login?password=Wd!PunctQuerySentinel0012'";
    let lines = [
        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"Log in"}]},"timestamp":"2025-01-01T00:00:00Z","session_id":"sess_warden_punct"}),
        json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_p1","name":"Bash","input":{"command":command}}]},"timestamp":"2025-01-01T00:00:01Z","session_id":"sess_warden_punct"}),
        json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_p1","content":[{"type":"text","text":"{\"ok\":true}"}],"is_error":false}]},"timestamp":"2025-01-01T00:00:02Z","session_id":"sess_warden_punct"}),
    ];
    let transcript = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let temp = tempfile::tempdir().expect("temp dir");
    let input = temp.path().join("transcript.jsonl");
    let out = temp.path().join("graph.jsonl");
    fs::write(&input, transcript).expect("write transcript");
    egregore()
        .arg("import-claude-code")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();
    let graph = fs::read_to_string(&out).expect("read graph");
    assert_no_punctuated_sentinel(&graph);
    assert!(graph.contains("<REDACTED:api_token:"), "{graph}");
}
