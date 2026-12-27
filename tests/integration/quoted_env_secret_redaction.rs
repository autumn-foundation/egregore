//! Warden: a quoted passphrase in a `KEY="…"` assignment is masked whole.
//!
//! Threat model: someone pastes `DB_PASSWORD="four plain words"` into a GitHub
//! issue, an agent runs it in a shell command, or a service logs it. An
//! operator imports that text. Every reader of the store (another agent over
//! MCP, a token holder of `eg serve`) can then read the passphrase, although
//! `docs/schema/redaction.md` names `env_secret` as a class that must be
//! redacted before persistence.
//!
//! Two copies of the environment detector disagreed. The span detector read a
//! quoted value to its closing quote. The whole-value detector, which every
//! importer and the write gate use, ended the value at the first space, so a
//! first word under the 8-byte floor made the whole field look harmless.
//! Neither knew the `\"…\"`, `$'…'` and `my\ words` spellings, and the span
//! detector did not see a quoted session cookie.
//!
//! Each case drives the real binary and looks for sentinels in what it wrote.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
};

use assert_cmd::Command;
use serde_json::{Value, json};

/// Each spelling of a passphrase with spaces, with the sentinel in it.
const SPELLINGS: &[(&str, &str)] = &[
    (
        r#"DB_PASSWORD="my dog has WardenDouble fleas""#,
        "WardenDouble",
    ),
    (
        "DB_PASSWORD='my dog has WardenSingle fleas'",
        "WardenSingle",
    ),
    (
        r#"{"cmd":"DB_PASSWORD=\"my dog has WardenJson fleas\" make"}"#,
        "WardenJson",
    ),
    ("DB_PASSWORD=$'my dog has WardenAnsi fleas'", "WardenAnsi"),
    (r"DB_PASSWORD=my\ dog\ has\ WardenSpace", "WardenSpace"),
    (
        r#"DB_PASSWORD="my \"dog\" has WardenInner fleas""#,
        "WardenInner",
    ),
];

fn egregore() -> Command {
    let mut command = Command::cargo_bin("egregore").expect("binary should be built");
    command.env_remove("GH_TOKEN").env_remove("GITHUB_TOKEN");
    command
}

/// Asserts that no sentinel is in `text`. Names each one that is.
fn assert_masked(text: &str) {
    let leaked: Vec<&str> = SPELLINGS
        .iter()
        .map(|(_, sentinel)| *sentinel)
        .filter(|sentinel| text.contains(sentinel))
        .collect();
    assert!(leaked.is_empty(), "passphrases survived: {leaked:?}");
    assert!(text.contains("<REDACTED:env_secret:"), "{text}");
}

/// Serves one issue whose body is `body`, and `[]` for every other list.
fn start_mock_github(body: &str) -> String {
    let at = "2026-01-02T00:00:00Z";
    let issues = json!([{
        "number": 1, "title": "Deploy fails", "body": body, "state": "open",
        "user": {"login": "reporter"}, "created_at": at, "updated_at": at,
        "html_url": "https://github.com/o/r/issues/1",
    }]);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim_end().is_empty() {
                    break;
                }
            }
            let path = request.split_whitespace().nth(1).unwrap_or("/");
            let body = match path.split('?').next().unwrap_or(path) {
                "/repos/o/r" => json!({"full_name": "o/r"}).to_string(),
                "/repos/o/r/issues" => issues.to_string(),
                _ => "[]".to_owned(),
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\
                 X-RateLimit-Remaining: 4999\r\nX-RateLimit-Reset: 9999999999\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    format!("http://{addr}")
}

#[test]
fn import_github_masks_a_quoted_passphrase() {
    let lines: Vec<&str> = SPELLINGS.iter().map(|(line, _)| *line).collect();
    let base = start_mock_github(&format!(
        "The deploy fails with:\n\n{}\n\nAny idea?",
        lines.join("\n")
    ));
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("project.jsonl");
    egregore()
        .args(["import", "github", "o/r", "--api-base", &base, "--out"])
        .arg(&out)
        .arg("--state-file")
        .arg(dir.path().join("state.json"))
        .args(["--transaction-time", "2026-02-01T00:00:00Z", "--no-backoff"])
        .assert()
        .success();
    let handoff = fs::read_to_string(&out).expect("read handoff");
    assert!(handoff.contains("The deploy fails with:"), "{handoff}");
    assert!(handoff.contains("Any idea?"), "{handoff}");
    assert_masked(&handoff);
}

/// Imports a transcript in which the agent runs `command`, and returns the graph.
fn import_transcript(dir: &Path, command: &str) -> String {
    let session = "sess_warden_quoted";
    let line = |second: u8, role: &str, content: Value| {
        json!({
            "type": role, "message": {"role": role, "content": [content]},
            "timestamp": format!("2025-01-01T00:00:0{second}Z"), "session_id": session,
        })
        .to_string()
    };
    let transcript = [
        line(0, "user", json!({"type": "text", "text": "Deploy it"})),
        line(
            1,
            "assistant",
            json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": command}}),
        ),
        line(
            2,
            "user",
            json!({
                "type": "tool_result", "tool_use_id": "toolu_1", "is_error": false,
                "content": [{"type": "text", "text": command}],
            }),
        ),
    ]
    .join("\n");
    let input = dir.join("transcript.jsonl");
    let out = dir.join("transcript.graph.jsonl");
    fs::write(&input, transcript + "\n").expect("write transcript");
    egregore()
        .arg("import-claude-code")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .assert()
        .success();
    fs::read_to_string(&out).expect("read graph")
}

#[test]
fn import_claude_code_masks_a_quoted_passphrase() {
    for (command, _) in SPELLINGS {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_masked(&import_transcript(
            dir.path(),
            &format!("{command} ./deploy.sh"),
        ));
    }
}

#[test]
fn scan_logs_masks_a_quoted_passphrase() {
    let dir = tempfile::tempdir().expect("temp dir");
    let log = dir.path().join("app.log");
    let lines: Vec<String> = SPELLINGS
        .iter()
        .map(|(line, _)| format!("2026-01-02T03:00:00Z ERROR cannot start with {line}"))
        .collect();
    fs::write(&log, lines.join("\n") + "\n").expect("write log");
    let out = dir.path().join("log.jsonl");
    egregore()
        .arg("scan-logs")
        .arg(&log)
        .arg("--repo-path")
        .arg(dir.path())
        .arg("--out")
        .arg(&out)
        .args(["--repo-id-override", "warden-quoted-env"])
        .assert()
        .success();
    assert_masked(&fs::read_to_string(&out).expect("read graph"));
}

/// Captures a test run whose command line is `command`, and returns the graph.
fn capture_tests(command: &str) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("tests.jsonl");
    egregore()
        .args(["capture-tests", "--input"])
        .arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/capture_tests/passing.json"),
        )
        .arg("--out")
        .arg(&out)
        .args(["--session-id", "sess-warden", "--commit", "abc123"])
        .args(["--suite", "unit", "--exit-code", "0"])
        .args([
            "--executed-at",
            "2026-12-18T00:00:00Z",
            "--command",
            command,
        ])
        .assert()
        .success();
    fs::read_to_string(&out).expect("read graph")
}

#[test]
fn capture_tests_masks_a_quoted_passphrase_and_keeps_the_command() {
    for (command, _) in SPELLINGS {
        let graph = capture_tests(&format!("{command} cargo test --workspace"));
        assert_masked(&graph);
        assert!(graph.contains("cargo test --workspace"), "{graph}");
    }
}

#[test]
fn capture_tests_masks_a_quoted_session_cookie() {
    let graph = capture_tests(r#"curl -b 'session="WardenCookie0123"' localhost && cargo test"#);
    assert!(!graph.contains("WardenCookie"), "{graph}");
    assert!(graph.contains("<REDACTED:session_cookie:"), "{graph}");
    assert!(graph.contains("localhost && cargo test"), "{graph}");
}
