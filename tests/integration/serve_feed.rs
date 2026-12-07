//! End-to-end tests for the code feed of `eg serve` (ADR 0008).
//!
//! A real daemon owns a fresh store. `eg serve` clones a local git
//! repository, replays its history and sends the new records to the
//! daemon. An MCP call through the same `eg serve` then finds the symbol.

#![cfg(feature = "embedded-aletheiadb")]

use std::{
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use aletheia_egregore::{adapters::EmbeddedAletheiaSink, daemon::active_metadata};
use assert_cmd::cargo::cargo_bin;
use serde_json::{Value, json};

const TOKEN: &str = "feed-test-token-0123456789abcdefghijkl";

struct Index {
    serve: Child,
    base: String,
    data_dir: PathBuf,
    repo: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Index {
    fn drop(&mut self) {
        let _ = self.serve.kill();
        let _ = self.serve.wait();
        let _ = Command::new(cargo_bin("egregore"))
            .args(["daemon", "stop", "--data-dir"])
            .arg(&self.data_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn commit(repo: &Path, file: &str, body: &str, message: &str) {
    let path = repo.join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("write");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", message]);
}

fn start() -> Index {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("widget");
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(
        &repo,
        "src/lib.rs",
        "pub fn feed_probe() -> u32 {\n    7\n}\n",
        "first",
    );

    let data_dir = dir.path().join("store");
    {
        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("store opens");
        sink.persist_indexes().expect("store persists");
    }
    let status = Command::new(cargo_bin("egregore"))
        .args(["daemon", "start", "--port", "0", "--data-dir"])
        .arg(&data_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("daemon start runs");
    assert!(status.success(), "daemon starts");
    let started = Instant::now();
    while active_metadata(&data_dir).unwrap_or(None).is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "daemon ready");
        thread::sleep(Duration::from_millis(100));
    }

    let mut serve = Command::new(cargo_bin("eg"))
        .args(["serve", "--listen", "127.0.0.1:0", "--allow-local-remotes"])
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--repo-path")
        .arg(&repo)
        .env("EGREGORE_SERVE_TOKEN", TOKEN)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("eg serve starts");
    let stdout = serve.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("address");
    let announced: Value = serde_json::from_str(&line).expect("json");
    let base = format!("http://{}", announced["listening"].as_str().expect("addr"));
    Index {
        serve,
        base,
        data_dir,
        repo,
        _dir: dir,
    }
}

fn send(request: ureq::Request, body: Option<&Value>) -> (u16, Value) {
    let result = match body {
        Some(body) => request
            .set("Content-Type", "application/json")
            .send_string(&body.to_string()),
        None => request.call(),
    };
    let response = match result {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("transport error: {error}"),
    };
    let status = response.status();
    let value = serde_json::from_str(&response.into_string().expect("body")).expect("json");
    (status, value)
}

fn feed(index: &Index, body: &Value) -> (u16, Value) {
    send(
        ureq::post(&format!("{}/feed/code", index.base))
            .set("Authorization", &format!("Bearer {TOKEN}")),
        Some(body),
    )
}

fn remote(index: &Index) -> String {
    format!("file://{}", index.repo.display())
}

/// Starts a feed and waits for its run to end. Answers the run.
fn feed_and_wait(index: &Index) -> Value {
    feed_from_and_wait(index, &remote(index))
}

/// Starts a feed of `acme/widget` from `remote` and waits for its run.
fn feed_from_and_wait(index: &Index, remote: &str) -> Value {
    let (status, reply) = feed(index, &json!({ "repo": "acme/widget", "remote": remote }));
    assert_eq!(status, 202, "{reply}");
    let started = Instant::now();
    loop {
        let (status, body) = send(
            ureq::get(&format!("{}/feed/status", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            None,
        );
        assert_eq!(status, 200, "{body}");
        let run = body["repos"]["acme/widget"].clone();
        if run["state"] != "running" {
            return run;
        }
        assert!(started.elapsed() < Duration::from_secs(120), "feed ends");
        thread::sleep(Duration::from_millis(200));
    }
}

fn symbol_context(index: &Index, name: &str) -> Value {
    let (status, reply) = send(
        ureq::post(&format!("{}/mcp", index.base))
            .set("Authorization", &format!("Bearer {TOKEN}"))
            .set("Accept", "application/json, text/event-stream"),
        Some(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "symbol_context", "arguments": { "symbol_name": name } },
        })),
    );
    assert_eq!(status, 200, "{reply}");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    serde_json::from_str(text).expect("tool json")
}

#[test]
fn a_fed_repository_answers_over_mcp_and_refeeds_send_only_new_records() {
    let index = start();
    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");
    let sent_first = first["records_sent"].as_u64().expect("count");
    assert!(sent_first > 0, "{first}");
    assert_eq!(first["head"].as_str().map(str::len), Some(40), "{first}");

    let found = symbol_context(&index, "feed_probe");
    assert_eq!(found["ok"], true, "{found}");

    let again = feed_and_wait(&index);
    assert_eq!(again["state"], "done", "{again}");
    assert_eq!(again["records_sent"], 0, "an unchanged repo sends nothing");

    commit(
        &index.repo,
        "src/more.rs",
        "pub fn second_probe() {}\n",
        "second",
    );
    let third = feed_and_wait(&index);
    assert_eq!(third["state"], "done", "{third}");
    let sent_third = third["records_sent"].as_u64().expect("count");
    assert!(sent_third > 0 && sent_third < sent_first * 4, "{third}");
    assert_ne!(third["head"], first["head"]);
    let second = symbol_context(&index, "more::second_probe");
    assert_eq!(second["ok"], true, "{second}");
}

#[test]
fn a_moved_remote_feeds_from_the_new_remote() {
    let index = start();
    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");

    let moved = index.repo.with_file_name("moved");
    std::fs::create_dir_all(&moved).expect("moved dir");
    git(&moved, &["init", "-q", "-b", "main"]);
    commit(&moved, "src/lib.rs", "pub fn moved_probe() {}\n", "moved");
    let run = feed_from_and_wait(&index, &format!("file://{}", moved.display()));
    assert_eq!(run["state"], "done", "{run}");
    // The clone follows the remote that the caller names, never the old one.
    let found = symbol_context(&index, "moved_probe");
    assert_eq!(found["ok"], true, "{found}");
}

#[test]
fn a_new_default_branch_feeds_from_its_head() {
    let index = start();
    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");
    git(&index.repo, &["branch", "-m", "main", "trunk"]);
    commit(
        &index.repo,
        "src/trunk.rs",
        "pub fn trunk_probe() {}\n",
        "trunk",
    );
    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
    let found = symbol_context(&index, "trunk::trunk_probe");
    assert_eq!(found["ok"], true, "{found}");
}

#[test]
fn a_history_that_returns_to_a_fed_head_is_written_again() {
    let index = start();
    assert_eq!(feed_and_wait(&index)["state"], "done");
    commit(
        &index.repo,
        "src/back.rs",
        "pub fn back_probe() {}\n",
        "back",
    );
    let ahead = feed_and_wait(&index);
    assert_eq!(ahead["state"], "done", "{ahead}");
    let head = ahead["head"].as_str().expect("head").to_owned();
    git(&index.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(feed_and_wait(&index)["state"], "done");
    git(&index.repo, &["reset", "-q", "--hard", &head]);
    let again = feed_and_wait(&index);
    assert_eq!(again["state"], "done", "{again}");
    let found = symbol_context(&index, "back::back_probe");
    assert_eq!(found["ok"], true, "{found}");
}

#[test]
fn feeds_refuse_bad_requests_and_need_the_token() {
    let index = start();
    let (status, _) = send(
        ureq::post(&format!("{}/feed/code", index.base)),
        Some(&json!({})),
    );
    assert_eq!(status, 401);
    let (status, reply) = feed(&index, &json!({ "repo": "../x", "remote": remote(&index) }));
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_repo"))
    );
    let (status, reply) = feed(
        &index,
        &json!({ "repo": "acme/widget", "remote": "http://example.com/x.git" }),
    );
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_remote"))
    );
    let (status, reply) = feed(&index, &json!({ "remote": 5 }));
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_feed"))
    );
}

#[test]
fn a_failed_clone_is_reported_without_the_credential() {
    let index = start();
    let (status, _) = feed(
        &index,
        &json!({
            "repo": "acme/missing",
            "remote": format!("file://{}/nope", index.repo.display()),
            "git_authorization": "Bearer secret-git-credential",
        }),
    );
    assert_eq!(status, 202);
    let started = Instant::now();
    let run = loop {
        let (_, body) = send(
            ureq::get(&format!("{}/feed/status", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            None,
        );
        let run = body["repos"]["acme/missing"].clone();
        if run["state"] != "running" {
            break run;
        }
        assert!(started.elapsed() < Duration::from_secs(60));
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(run["state"], "failed", "{run}");
    assert!(!run.to_string().contains("secret-git-credential"), "{run}");
}
