//! Warden: no line of a private key survives redaction.
//!
//! Threat model: someone pastes a private key into a GitHub issue, comment or
//! review, or a service logs its environment. An operator imports that text
//! with `eg import github`, or captures it with `eg scan-logs
//! --protected-raw-artifacts`. Every reader of the store (another agent over
//! MCP, a token holder of `eg serve`) can then read the key, even after the
//! author deleted it on GitHub. `docs/schema/redaction.md` names
//! `ssh_private_key` as a class that must be redacted before persistence.
//!
//! Two flaws let the key through:
//!
//! - The GitHub importer redacted each line on its own. Only the `BEGIN` line
//!   looks like a secret, so the base64 lines under it were stored.
//! - `NAME_KEY=\"-----BEGIN … PRIVATE KEY-----` (a quote inside JSON) and
//!   `NAME_KEY=$'-----BEGIN …` (a shell string) also match the environment
//!   detector, from a byte earlier and only to the first space. The span
//!   detector returned that match alone, so the `BEGIN` was masked and the key
//!   after it was no longer seen.
//!
//! Each case drives the real binary and looks for sentinels in what it wrote.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};

fn egregore(args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_egregore"))
        .args(args)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute");
    assert!(
        output.status.success(),
        "egregore {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// A key block of `label` whose body lines carry `sentinel`, joined by `eol`
/// and with `prefix` before each line.
fn key(label: &str, sentinel: &str, prefix: &str, eol: &str) -> String {
    [
        format!("-----BEGIN {label}-----"),
        format!("MIIEvgIBADANBgkqhkiG9w0BAQEFAASC{sentinel}A"),
        format!("b3BlbnNzaC1rZXktdjEAAAAABG5vbmUA{sentinel}B"),
        format!("{sentinel}C=="),
        format!("-----END {label}-----"),
    ]
    .map(|line| format!("{prefix}{line}"))
    .join(eol)
}

/// Asserts that no sentinel is in `text`. Names each one that is.
fn assert_no_key(text: &str, sentinels: &[&str]) {
    let leaked: Vec<&&str> = sentinels.iter().filter(|s| text.contains(**s)).collect();
    assert!(leaked.is_empty(), "private key lines survived: {leaked:?}");
}

/// Serves each path of `routes` with its JSON, and `[]` for any other.
fn start_mock_github(routes: Vec<(&'static str, Value)>) -> String {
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
            let path = path.split('?').next().unwrap_or(path);
            let body = routes
                .iter()
                .find(|(route, _)| *route == path)
                .map_or_else(|| "[]".to_owned(), |(_, body)| body.to_string());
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

/// A GitHub API whose every free-text field holds a private key.
fn routes_with_keys() -> Vec<(&'static str, Value)> {
    let at = "2026-01-02T00:00:00Z";
    let issue_body = format!(
        "Deploy fails with this key:\r\n\r\n```\r\n{}\r\n```\r\n\r\nAny idea why it fails?\r\n\
         {}\r\nbetween\r\n{}\r\nAPP_SECRET=\"correct-horse first line\nWardenQuotedSecret line\"\nlast words",
        key("OPENSSH PRIVATE KEY", "WardenIssueKey", "", "\r\n"),
        key("DSA PRIVATE KEY", "WardenDsaKey", "", "\r\n"),
        key("PGP PRIVATE KEY BLOCK", "WardenPgpKey", "", "\r\n"),
    );
    let hunk = format!(
        "@@ -0,0 +1,7 @@\n+# deploy key\n{}\n+after the key",
        key("RSA PRIVATE KEY", "WardenHunkKey", "+", "\n")
    );
    // GitHub cuts a hunk at the commented line, so a key can lack its END.
    let cut = key("RSA PRIVATE KEY", "WardenCutHunkKey", "+", "\n");
    let cut_hunk = format!(
        "@@ -0,0 +1,9 @@\n+# cut key\n{}",
        cut.rsplit_once('\n').expect("a last line").0
    );
    let comment = |id: u64, body: String, hunk: &str| {
        json!({
            "id": id, "body": body, "user": {"login": "rev"}, "path": "deploy/key.pem",
            "diff_hunk": hunk, "created_at": at, "updated_at": at,
            "pull_request_url": "https://api.github.com/repos/o/r/pulls/2",
        })
    };
    let ec = |sentinel: &str| key("EC PRIVATE KEY", sentinel, "", "\n");
    vec![
        ("/repos/o/r", json!({"full_name": "o/r"})),
        (
            "/repos/o/r/issues",
            json!([{
                "number": 1, "title": "Deploy key", "body": issue_body, "state": "open",
                "user": {"login": "reporter"}, "created_at": at, "updated_at": at,
                "html_url": "https://github.com/o/r/issues/1",
            }]),
        ),
        (
            "/repos/o/r/pulls",
            json!([{
                "number": 2, "title": "Add key", "body": ec("WardenPullKey"), "state": "open",
                "user": {"login": "author"}, "created_at": at, "updated_at": at,
                "html_url": "https://github.com/o/r/pull/2",
            }]),
        ),
        (
            "/repos/o/r/issues/comments",
            json!([{
                "id": 10, "body": ec("WardenCommentKey"), "user": {"login": "c"},
                "issue_url": "https://api.github.com/repos/o/r/issues/1",
                "html_url": "https://github.com/o/r/issues/1#issuecomment-10",
                "created_at": at, "updated_at": at,
            }]),
        ),
        (
            "/repos/o/r/pulls/2/reviews",
            json!([{
                "id": 20, "body": ec("WardenReviewKey"), "state": "APPROVED",
                "user": {"login": "rev"}, "submitted_at": at,
            }]),
        ),
        (
            "/repos/o/r/pulls/comments",
            json!([
                comment(30, ec("WardenInlineKey"), &hunk),
                comment(31, "cut".to_owned(), &cut_hunk),
            ]),
        ),
        (
            "/repos/o/r/issues/2/timeline",
            json!([{
                "event": "review_dismissed", "id": 40, "created_at": at,
                "actor": {"login": "author"},
                "dismissed_review": {
                    "review_id": 20, "state": "approved",
                    "dismissal_message": ec("WardenDismissKey"),
                },
            }]),
        ),
    ]
}

#[test]
fn import_github_masks_every_line_of_a_private_key() {
    const SENTINELS: &[&str] = &[
        "WardenIssueKey",
        "WardenDsaKey",
        "WardenPgpKey",
        "WardenPullKey",
        "WardenCommentKey",
        "WardenReviewKey",
        "WardenInlineKey",
        "WardenHunkKey",
        "WardenCutHunkKey",
        "WardenDismissKey",
        "WardenQuotedSecret",
    ];
    let base = start_mock_github(routes_with_keys());
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("project.jsonl");
    let state = dir.path().join("state.json");
    egregore(&[
        "import",
        "github",
        "o/r",
        "--out",
        out.to_str().expect("utf-8 path"),
        "--state-file",
        state.to_str().expect("utf-8 path"),
        "--api-base",
        &base,
        "--transaction-time",
        "2026-02-01T00:00:00Z",
        "--no-backoff",
    ]);
    let handoff = fs::read_to_string(&out).expect("read handoff");

    // Each surface was imported, or the check below proves nothing.
    for kept in [
        "Deploy fails with this key:",
        "Any idea why it fails?",
        "between",
        "last words",
        "# deploy key",
        "+after the key",
        "# cut key",
        "pr_review_comment",
        "review_dismissed",
        "issue_comment",
    ] {
        assert!(handoff.contains(kept), "{kept:?} is missing: {handoff}");
    }
    assert!(handoff.contains("<REDACTED:ssh_private_key:"));
    assert_no_key(&handoff, SENTINELS);
}

/// Every file under `dir`, as one text.
fn read_all(dir: &Path) -> String {
    let mut text = String::new();
    for entry in fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            text.push_str(&read_all(&path));
        } else {
            text.push_str(&String::from_utf8_lossy(
                &fs::read(&path).expect("read file"),
            ));
        }
    }
    text
}

#[test]
fn protected_log_capture_masks_a_private_key_assigned_to_a_variable() {
    let dir = tempfile::tempdir().expect("temp dir");
    let log = dir.path().join("app.log");
    fs::write(
        &log,
        format!(
            "2026-01-02T03:00:00Z INFO environment follows\n\
             PLAIN_PRIVATE_KEY={}\n\
             between the keys\n\
             {{\"cmd\":\"SSH_PRIVATE_KEY=\\\"{}\\\" make deploy\"}}\n\
             TLS_PRIVATE_KEY=$'{}'\n\
             2026-01-02T03:00:05Z ERROR handshake failed\n",
            key("PRIVATE KEY", "WardenPlainKey", "", "\n"),
            key("RSA PRIVATE KEY", "WardenJsonKey", "", "\\n"),
            key("EC PRIVATE KEY", "WardenShellKey", "", "\n"),
        ),
    )
    .expect("write log");
    let store = dir.path().join("protected");
    let path = |path: &Path| path.to_str().expect("utf-8 path").to_owned();
    egregore(&[
        "scan-logs",
        &path(&log),
        "--repo-path",
        &path(dir.path()),
        "--out",
        &path(&dir.path().join("log.jsonl")),
        "--repo-id-override",
        "warden-private-key",
        "--protected-raw-artifacts",
        "--protected-store",
        &path(&store),
        "--producer",
        "op-1",
        "--captured-at",
        "2026-02-01T00:00:00Z",
    ]);

    let stored = read_all(&store);
    assert!(stored.contains("environment follows"));
    assert!(stored.contains("handshake failed"));
    assert!(stored.contains("between the keys"));
    assert_no_key(
        &stored,
        &["WardenPlainKey", "WardenJsonKey", "WardenShellKey"],
    );
}
