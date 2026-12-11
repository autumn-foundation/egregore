//! Hostile GitHub issue text never reaches a terminal raw through a task
//! lane's `--format text` render.
//!
//! Threat model: an attacker who can open an issue on a repository an operator
//! imports with `eg import github` (anyone, on a public repository) controls
//! the issue TITLE. The importer redacts secrets but keeps the title's bytes,
//! which is right: the title is the record. When the operator then runs
//! `eg query task-list`, `task-ready` or `task-evidence-gate` with
//! `--format text`, a title carrying ANSI/OSC escapes and a carriage return
//! would clear the screen, retitle the window and overwrite the line with
//! forged text. The render is where the bytes must be neutralized, the same
//! funnel (`text_line!` → `embeddings::sanitized_handle`) PR #524 put on the
//! code lanes. JSON output is unaffected: `serde_json` escapes controls.
//!
//! Every lane below is driven through the real binary over the handoff the
//! real `import github` wrote from a local mock API (`--api-base`); no live
//! network is touched.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

const ESC: char = '\u{1b}';

/// The issue title an attacker files: clear screen, OSC window title, BEL,
/// then a carriage return that would overwrite the row with a forged line.
fn hostile_title() -> String {
    format!("WARDEN{ESC}[2J{ESC}]0;PWNED\u{7}\rFORGED LINE")
}

/// Serves every GET with a canned JSON body until the test process exits.
/// `/repos/o/r/issues` answers with the hostile issue; every other listing is
/// empty.
fn start_mock_github() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock addr");
    let issues = serde_json::json!([{
        "number": 1,
        "title": hostile_title(),
        "body": "Body.",
        "state": "open",
        "labels": [],
        "assignees": [],
        "user": {"login": "reporter"},
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-02T00:00:00Z",
        "html_url": "https://github.com/o/r/issues/1"
    }])
    .to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim_end().is_empty() {
                    break;
                }
            }
            let path = request_line.split_whitespace().nth(1).unwrap_or("/");
            let path = path.split('?').next().unwrap_or(path);
            let body = match path {
                "/repos/o/r" => "{\"full_name\":\"o/r\"}".to_owned(),
                "/repos/o/r/issues" => issues.clone(),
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

fn egregore(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_egregore"))
        .args(args)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute")
}

/// Any control character other than the line separator the renderer writes.
fn raw_controls(text: &str) -> Vec<char> {
    text.chars()
        .filter(|c| c.is_control() && *c != '\n')
        .collect()
}

#[test]
fn task_text_renders_neutralize_control_characters_from_imported_issue_titles() {
    let dir = tempfile::tempdir().expect("tempdir");
    let graph = dir.path().join("project.jsonl");
    let state = dir.path().join("state.json");
    let graph_s = graph.to_str().expect("utf-8 path");
    let state_s = state.to_str().expect("utf-8 path");
    let base = start_mock_github();

    let import = egregore(&[
        "import",
        "github",
        "o/r",
        "--out",
        graph_s,
        "--state-file",
        state_s,
        "--api-base",
        &base,
        "--transaction-time",
        "2026-02-01T00:00:00Z",
        "--no-backoff",
    ]);
    assert!(
        import.status.success(),
        "import github failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );
    // The importer keeps the title's bytes; the render must neutralize them.
    let handoff = std::fs::read_to_string(&graph).expect("read handoff");
    assert!(
        handoff.contains("PWNED"),
        "the hostile issue was not imported: {handoff}"
    );

    let lanes: Vec<Vec<&str>> = vec![
        vec!["task-list", "--graph", graph_s],
        vec!["task-ready", "--graph", graph_s],
        vec!["task-evidence-gate", "o/r#1", "--graph", graph_s],
    ];
    let mut leaks = Vec::new();
    for lane in &lanes {
        let mut args = vec!["query"];
        args.extend(lane.iter().copied());
        args.extend(["--format", "text"]);
        let output = egregore(&args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        // The lane must render the hostile row, or the check is vacuous.
        assert!(
            stdout.contains("PWNED") && stdout.contains("FORGED LINE"),
            "{} rendered no hostile row (exit {:?}): {stdout}\n{}",
            lane[0],
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let controls = raw_controls(&stdout);
        if !controls.is_empty() {
            leaks.push(format!("{}: {controls:?}", lane[0]));
        }
    }
    assert!(
        leaks.is_empty(),
        "raw control characters reached --format text output:\n{}",
        leaks.join("\n")
    );
}
