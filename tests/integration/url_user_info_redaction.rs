//! Warden: the password in `https://user:password@host` is masked.
//!
//! Threat model: git, pip, curl and proxies all take a login in the URL. It
//! ends up in a log line (`fatal: unable to access 'https://ci:…@git…'`), in a
//! shell command of an agent, in a pasted GitHub issue, in a commit message or
//! in a string literal. An operator imports that text or scans that repository.
//! Every reader of the store (another agent over MCP, a token holder of
//! `eg serve`) can then read the password. `docs/schema/redaction.md` promises
//! that credentials carried in HTTP form are masked wherever they appear.
//!
//! The detectors knew such a login only behind seven database schemes, spelled
//! exactly. The email detector, which could have caught `password@host.com` by
//! accident, skips a host that is followed by `/` or a port, as it must for
//! `git@host/…`.
//!
//! Each case drives the real binary and looks for sentinels in what it wrote.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process,
};

use assert_cmd::Command;
use serde_json::{Value, json};

/// Each spelling of a login in a URL, with the sentinel in the secret part.
const SPELLINGS: &[(&str, &str)] = &[
    (
        "git clone https://deploy:WardenGit0001@git.example.com/team/app.git",
        "WardenGit0001",
    ),
    (
        "unable to access 'https://ci:Wd!WardenPunct0002@git.example.com/team/app.git/'",
        "WardenPunct0002",
    ),
    (
        "https_proxy=http://svc:WardenProxy0003@proxy.example.com:3128",
        "WardenProxy0003",
    ),
    (
        "amqps://svc:WardenAmqp0004@mq.example.com/jobs",
        "WardenAmqp0004",
    ),
    (
        "postgresql+psycopg2://app:WardenDialect0005@db.example.com/app",
        "WardenDialect0005",
    ),
    (
        "git push https://WardenUser0006:x-oauth-basic@git.example.com/team/app.git",
        "WardenUser0006",
    ),
    (
        "curl http://admin:WardenLocal0007@localhost:9200/_cat",
        "WardenLocal0007",
    ),
    (
        "pip install --index-url HTTPS://bot:WardenIp0008@10.0.0.4/simple app",
        "WardenIp0008",
    ),
    (
        "git fetch https://bot:p@WardenAt0009@git.example.com/team/app.git",
        "WardenAt0009",
    ),
    // The user name is a token that another part of the detector knows.
    (
        "git clone https://ghp_abcdefghijklmnopqrstuvwxyz0123456789:WardenBoth0010@git.example.com/app.git",
        "WardenBoth0010",
    ),
];

/// Text that looks like a login in a URL and is none.
const HARMLESS: &[&str] = &[
    "GET https://api.example.com:8443/v1/items?page=2 returned 500",
    "cannot fetch ssh://git@git.example.com/team/app.git",
    "cannot fetch https://deploy@git.example.com/team/app.git",
    "listening on http://localhost:8080/@scope/pkg",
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
    assert!(leaked.is_empty(), "URL passwords survived: {leaked:?}");
    assert!(
        text.contains("<REDACTED:api_token:") || text.contains("«redacted:secret»"),
        "{text}"
    );
}

/// Every spelling, one per line.
fn all_spellings() -> String {
    let lines: Vec<&str> = SPELLINGS.iter().map(|(line, _)| *line).collect();
    lines.join("\n")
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
fn import_github_masks_a_url_password() {
    let base = start_mock_github(&format!(
        "The deploy fails with:\n\n{}\n\nAny idea?",
        all_spellings()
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

/// Scans a log with one error per line of `messages`, and returns the graph.
fn scan_logs<'a>(messages: impl Iterator<Item = &'a str>) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let log = dir.path().join("app.log");
    let lines: Vec<String> = messages
        .map(|message| format!("2026-01-02T03:00:00Z ERROR {message}\n"))
        .collect();
    fs::write(&log, lines.concat()).expect("write log");
    let out = dir.path().join("log.jsonl");
    egregore()
        .arg("scan-logs")
        .arg(&log)
        .arg("--repo-path")
        .arg(dir.path())
        .arg("--out")
        .arg(&out)
        .args(["--repo-id-override", "warden-url-login"])
        .assert()
        .success();
    fs::read_to_string(&out).expect("read graph")
}

#[test]
fn scan_logs_masks_a_url_password() {
    assert_masked(&scan_logs(SPELLINGS.iter().map(|(line, _)| *line)));
}

#[test]
fn scan_logs_keeps_a_url_without_a_password() {
    let graph = scan_logs(HARMLESS.iter().copied());
    assert!(!graph.contains("<REDACTED:"), "{graph}");
}

/// Imports a transcript in which the agent runs `command`, and returns the graph.
fn import_transcript(dir: &Path, command: &str) -> String {
    let session = "sess_warden_url";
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
fn import_claude_code_masks_a_url_password() {
    let dir = tempfile::tempdir().expect("temp dir");
    let graphs: Vec<String> = SPELLINGS
        .iter()
        .map(|(command, _)| import_transcript(dir.path(), command))
        .collect();
    assert_masked(&graphs.concat());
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
fn capture_tests_masks_a_url_password_and_keeps_the_command() {
    let graph = capture_tests(&format!("{} && cargo test --workspace", all_spellings()));
    assert_masked(&graph);
    assert!(graph.contains("cargo test --workspace"), "{graph}");
    assert!(graph.contains("@git.example.com/team/app.git"), "{graph}");
}

/// Runs git in `repo`.
fn git(repo: &Path, args: &[&str]) {
    let status = process::Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=Warden", "-c", "user.email=w@example.com"])
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?}");
}

#[test]
fn scan_history_masks_a_url_password_in_source_and_in_a_commit_message() {
    for (line, _) in SPELLINGS {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("src")).expect("mkdir");
        fs::write(
            repo.join("src/lib.rs"),
            format!("/// Runs `{line}`.\npub const COMMAND: &str = \"{line}\";\n"),
        )
        .expect("write source");
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", &format!("fix: {line}")]);
        let out = dir.path().join("history.jsonl");
        egregore()
            .arg("scan-history")
            .arg(&repo)
            .arg("--out")
            .arg(&out)
            .assert()
            .success();
        assert_masked(&fs::read_to_string(&out).expect("read graph"));
    }
}
