//! End-to-end tests for `eg serve` (ADR 0008).
//!
//! These start the real binary on a free loopback port and talk to it over
//! HTTP. No daemon runs, so a tool call that passes the gate and the author
//! check answers `daemon_not_running`. That is enough to prove which layer
//! refused or passed a request.

#![cfg(feature = "embedded-aletheiadb")]
use std::{
    io::{BufRead as _, BufReader},
    process::{Child, Command, Stdio},
};

use serde_json::{Value, json};

const TOKEN: &str = "test-serve-token-0123456789abcdef0123";

struct Served {
    child: Child,
    base: String,
    dir: tempfile::TempDir,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn eg_path() -> std::path::PathBuf {
    assert_cmd::cargo::cargo_bin("eg")
}

fn start(extra: &[&str]) -> Served {
    start_with_env(extra, &[])
}

fn start_with_env(extra: &[&str], envs: &[(&str, &str)]) -> Served {
    let dir = tempfile::tempdir().expect("temp dir");
    let data_dir = dir.path().join(".egregore");
    super::old_layout::begin(&data_dir);
    let mut child = Command::new(eg_path())
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--data-dir",
            data_dir.to_str().expect("utf-8"),
            "--repo-path",
            dir.path().to_str().expect("utf-8"),
        ])
        .args(extra)
        .envs(envs.iter().copied())
        .env("EGREGORE_SERVE_TOKEN", TOKEN)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("eg serve starts");
    let stdout = child.stdout.take().expect("stdout piped");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("eg serve prints its address");
    let announced: Value = serde_json::from_str(&line).expect("address line is JSON");
    let addr = announced["listening"]
        .as_str()
        .expect("listening")
        .to_owned();
    Served {
        child,
        base: format!("http://{addr}"),
        dir,
    }
}

fn post(served: &Served, auth: Option<&str>, author: Option<&str>, body: &Value) -> (u16, Value) {
    let mut request = ureq::post(&format!("{}/mcp", served.base))
        .set("Content-Type", "application/json")
        .set("Accept", "application/json, text/event-stream");
    if let Some(auth) = auth {
        request = request.set("Authorization", auth);
    }
    if let Some(author) = author {
        request = request.set("Egregore-Author", author);
    }
    let response = match request.send_string(&body.to_string()) {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("transport error: {error}"),
    };
    let status = response.status();
    let text = response.into_string().expect("body");
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

fn call(served: &Served, author: Option<&str>, tool: &str, arguments: &Value) -> Value {
    let (status, reply) = post(
        served,
        Some(&bearer()),
        author,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }),
    );
    assert_eq!(status, 200, "{reply}");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("tool reply carries text: {reply}"));
    serde_json::from_str(text).expect("tool text is JSON")
}

fn observation_args() -> Value {
    json!({
        "agent_id": "spoofed-agent",
        "session_id": "spoofed-session",
        "text": "the parser drops empty input",
        "confidence": 0.5,
        "source_handle": "test:serve",
        "evidence": [
            { "target_record_id": "codegraph:v9:abc", "target_domain": "codegraph" }
        ],
    })
}

#[test]
fn refuses_to_start_without_a_token() {
    let output = Command::new(eg_path())
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env_remove("EGREGORE_SERVE_TOKEN")
        .output()
        .expect("eg serve runs");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("EGREGORE_SERVE_TOKEN"), "{stderr}");
}

#[test]
fn refuses_a_short_token() {
    let output = Command::new(eg_path())
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("EGREGORE_SERVE_TOKEN", "short")
        .output()
        .expect("eg serve runs");
    assert!(!output.status.success());
}

#[test]
fn health_answers_without_a_token() {
    let served = start(&[]);
    let response = ureq::get(&format!("{}/health", served.base))
        .call()
        .expect("health answers");
    assert_eq!(response.status(), 200);
    let body: Value = serde_json::from_str(&response.into_string().expect("body")).expect("json");
    assert_eq!(body, json!({ "ok": true }));
}

#[test]
fn mcp_without_the_token_is_unauthorized() {
    let served = start(&[]);
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let (status, body) = post(&served, None, None, &list);
    assert_eq!(status, 401);
    assert_eq!(body["error"]["code"], "unauthorized");
    let (status, _) = post(&served, Some("Bearer wrong"), None, &list);
    assert_eq!(status, 401);
}

#[test]
fn the_token_may_come_in_its_own_header_behind_a_proxy() {
    // A Sprite URL takes `Authorization` for its org token, so zerg sends
    // the serve token as `Egregore-Token`.
    let served = start(&[]);
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let send = |token: &str| {
        let response = match ureq::post(&format!("{}/mcp", served.base))
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("Authorization", "Bearer the-org-token-of-the-proxy")
            .set("Egregore-Token", token)
            .send_string(&list.to_string())
        {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(error) => panic!("transport error: {error}"),
        };
        response.status()
    };
    assert_eq!(send(TOKEN), 200);
    assert_eq!(send("wrong"), 401);
}

#[test]
fn tools_list_names_every_tool() {
    let served = start(&[]);
    let (status, body) = post(
        &served,
        Some(&bearer()),
        None,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    );
    assert_eq!(status, 200, "{body}");
    let mut names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    names.sort_unstable();
    assert!(names.contains(&"blast_radius"), "{names:?}");
    for tool in ["record_observation", "record_failure", "record_decision"] {
        assert!(names.contains(&tool), "{names:?}");
    }
}

#[test]
fn a_write_without_the_author_header_is_refused() {
    let served = start(&[]);
    let reply = call(&served, None, "record_observation", &observation_args());
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "author_required");
}

#[test]
fn every_write_tool_needs_the_author_header() {
    let served = start(&[]);
    for tool in ["record_failure", "record_decision"] {
        let reply = call(&served, None, tool, &json!({}));
        assert_eq!(reply["error"]["code"], "author_required", "{tool}: {reply}");
    }
}

#[test]
fn a_malformed_author_header_is_refused() {
    let served = start(&[]);
    let reply = call(
        &served,
        Some("agent=vesper"),
        "record_observation",
        &observation_args(),
    );
    assert_eq!(reply["error"]["code"], "author_malformed", "{reply}");
}

#[test]
fn a_write_with_the_author_header_passes_the_author_check() {
    let served = start(&[]);
    let reply = call(
        &served,
        Some("agent=vesper; session=run-42"),
        "record_observation",
        &observation_args(),
    );
    // No daemon runs, so the call fails one layer further in.
    let code = reply["error"]["code"].as_str().unwrap_or_default();
    assert!(
        code == "daemon_not_running" || code == "daemon_stale",
        "{reply}"
    );
}

#[test]
fn an_unknown_host_is_refused_and_an_allowed_one_passes() {
    let served = start(&["--allowed-host", "eg-test.sprites.app"]);
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let send = |host: &str| {
        let request = ureq::post(&format!("{}/mcp", served.base))
            .set("Host", host)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("Authorization", &bearer());
        match request.send_string(&list.to_string()) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response.status(),
            Err(error) => panic!("transport error: {error}"),
        }
    };
    assert_eq!(send("evil.example"), 403);
    assert_eq!(send("eg-test.sprites.app"), 200);
}

/// A Sprite proxy does not send the host of the Sprite URL, so zerg starts
/// `eg serve` with `--any-host`. The token still decides.
#[test]
fn any_host_takes_a_proxy_host_and_still_needs_the_token() {
    let served = start(&["--any-host"]);
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let send = |host: &str, auth: Option<String>| {
        let mut request = ureq::post(&format!("{}/mcp", served.base))
            .set("Host", host)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        if let Some(auth) = auth {
            request = request.set("Authorization", &auth);
        }
        match request.send_string(&list.to_string()) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response.status(),
            Err(error) => panic!("transport error: {error}"),
        }
    };
    assert_eq!(send("eg-mark-ab12.sprites.app", Some(bearer())), 200);
    assert_eq!(send("10.0.0.7:8080", Some(bearer())), 200);
    assert_eq!(send("evil.example", None), 401);
    assert_eq!(send("evil.example", Some("Bearer wrong".to_owned())), 401);
}

#[test]
fn any_host_and_allowed_host_conflict() {
    let output = Command::new(eg_path())
        .args(["serve", "--any-host", "--allowed-host", "eg.example"])
        .env("EGREGORE_SERVE_TOKEN", TOKEN)
        .output()
        .expect("eg runs");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}

#[test]
fn author_header_parses_strictly() {
    use aletheia_egregore::mcp::{Author, parse_author};
    assert_eq!(
        parse_author("agent=vesper; session=run-42"),
        Ok(Author {
            agent: "vesper".to_owned(),
            session: "run-42".to_owned(),
        })
    );
    assert_eq!(
        parse_author("session=s1;agent=a1").map(|a| a.agent),
        Ok("a1".to_owned())
    );
    for bad in [
        "",
        "agent=vesper",
        "session=s1",
        "agent=a; agent=b; session=s",
        "agent=a; session=s; role=admin",
        "agent=a b; session=s",
        "agent=; session=s",
        "agent=a\u{1b}[2J; session=s",
        "garbage",
    ] {
        assert!(parse_author(bad).is_err(), "{bad:?} must be refused");
    }
    let long = format!("agent={}; session=s", "a".repeat(129));
    assert!(parse_author(&long).is_err());
}

/// An `eg daemon run` on the store of a served index. The drop resumes a
/// frozen daemon, then kills it.
#[cfg(unix)]
struct Daemon {
    child: Child,
}

#[cfg(unix)]
impl Drop for Daemon {
    fn drop(&mut self) {
        let pid = self.child.id().to_string();
        let _ = Command::new("kill").args(["-CONT", &pid]).status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
impl Daemon {
    /// Freezes the daemon with `kill -STOP`: the runtime lock stays held
    /// and the kernel still accepts connections, but no call ever gets an
    /// answer.
    fn freeze(&self) {
        let pid = self.child.id().to_string();
        let stopped = Command::new("kill")
            .args(["-STOP", &pid])
            .status()
            .expect("kill runs");
        assert!(stopped.success(), "the daemon froze");
    }
}

/// Starts `eg daemon run` on the store of `served` and waits for it to run.
#[cfg(unix)]
fn start_daemon(served: &Served) -> Daemon {
    use std::time::{Duration, Instant};

    let data_dir = served.dir.path().join(".egregore");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    let child = Command::new(eg_path())
        .args(["daemon", "run", "--port", "0", "--data-dir"])
        .arg(&data_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the daemon starts");
    let daemon = Daemon { child };
    let metadata =
        aletheia_egregore::daemon::runtime_dir_for_data_dir(&data_dir).join("egregored.json");
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&metadata)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && value["state"] == "running"
        {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_mins(1),
            "the daemon reaches running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    daemon
}

/// A read tool that waits on a daemon that does not answer must not stop
/// `eg serve` from answering `/health`. Before the fix every tool ran on an
/// async worker thread: one worker here, so `/health` waited for the
/// whole daemon timeout. On a Sprite, zerg saw `/health` and `search_code`
/// time out at 120 seconds while the index was up.
#[cfg(unix)]
#[test]
fn health_answers_while_a_tool_waits_on_a_frozen_daemon() {
    use std::time::{Duration, Instant};

    let served = start_with_env(&[], &[("TOKIO_WORKER_THREADS", "1")]);
    let daemon = start_daemon(&served);
    daemon.freeze();
    let base = served.base.clone();
    let caller = std::thread::spawn(move || {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "browse_nodes", "arguments": {} },
        });
        let _ = ureq::post(&format!("{base}/mcp"))
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("Authorization", &bearer())
            .timeout(Duration::from_mins(1))
            .send_string(&body.to_string());
    });
    // Let the tool call reach the frozen daemon first.
    std::thread::sleep(Duration::from_millis(500));
    let asked = Instant::now();
    let health = ureq::get(&format!("{}/health", served.base))
        .timeout(Duration::from_secs(5))
        .call();
    let status = health.as_ref().map(ureq::Response::status).ok();
    assert_eq!(
        status,
        Some(200),
        "/health answered in {:?}: {:?}",
        asked.elapsed(),
        health.err()
    );
    drop(served);
    let _ = caller.join();
}

/// `search_code` on a store with no vector index answers
/// `missing_semantic_index` before it loads an embedding model. A store that
/// `eg serve` feeds has no vectors. Before the fix each call loaded the
/// model first, and on a host with an empty model cache it downloaded the
/// model inside the call. Here the model cache is empty and the network is
/// closed, so a load fails with `embeddings_unavailable`.
#[cfg(all(unix, feature = "embeddings"))]
#[test]
fn search_code_on_a_store_without_vectors_loads_no_model() {
    let models = tempfile::tempdir().expect("empty model cache");
    let models_path = models.path().to_str().expect("utf-8").to_owned();
    let served = start_with_env(
        &[],
        &[
            ("HF_HOME", &models_path),
            ("HF_HUB_OFFLINE", "1"),
            ("HTTPS_PROXY", "http://127.0.0.1:9"),
            ("HTTP_PROXY", "http://127.0.0.1:9"),
            ("https_proxy", "http://127.0.0.1:9"),
            ("http_proxy", "http://127.0.0.1:9"),
        ],
    );
    let _daemon = start_daemon(&served);
    let reply = call(
        &served,
        None,
        "search_code",
        &json!({ "query": "request timeout handling" }),
    );
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "missing_semantic_index", "{reply}");
}

/// Scans `repo` and ingests it into the daemon of `served` under `key`.
#[cfg(unix)]
fn scan_and_ingest(served: &Served, repo: &std::path::Path, key: &str) {
    let graph = served.dir.path().join(format!("{key}.graph.jsonl"));
    let scan = Command::new(eg_path())
        .arg("scan")
        .arg(repo)
        .arg("--out")
        .arg(&graph)
        .output()
        .expect("eg scan runs");
    assert!(
        scan.status.success(),
        "{}",
        String::from_utf8_lossy(&scan.stderr)
    );
    let ingest = Command::new(eg_path())
        .arg("ingest")
        .arg(&graph)
        .args([
            "--adapter",
            "daemon",
            "--idempotency-key",
            key,
            "--data-dir",
        ])
        .arg(served.dir.path().join(".egregore"))
        .output()
        .expect("eg ingest runs");
    assert!(
        ingest.status.success(),
        "{}",
        String::from_utf8_lossy(&ingest.stderr)
    );
}

/// `eg serve` reuses the records of its last read while the store takes no
/// write, and reads again after one. A write that lands between two calls
/// shows in the second.
#[cfg(unix)]
#[test]
fn a_write_between_two_calls_shows_in_the_second() {
    let served = start(&[]);
    let _daemon = start_daemon(&served);
    let repo = tempfile::tempdir().expect("repo dir");
    std::fs::write(repo.path().join("alpha.rs"), "pub fn alpha_marker() {}\n").expect("write");
    scan_and_ingest(&served, repo.path(), "first");

    let alpha = call(
        &served,
        None,
        "browse_nodes",
        &json!({ "text": "alpha_marker" }),
    );
    assert!(alpha["total"].as_u64() > Some(0), "{alpha}");
    // Read twice with no write in between: the second call reuses the read.
    let before = call(
        &served,
        None,
        "browse_nodes",
        &json!({ "text": "beta_marker" }),
    );
    assert_eq!(before["total"], 0, "{before}");

    std::fs::write(repo.path().join("beta.rs"), "pub fn beta_marker() {}\n").expect("write");
    scan_and_ingest(&served, repo.path(), "second");

    let after = call(
        &served,
        None,
        "browse_nodes",
        &json!({ "text": "beta_marker" }),
    );
    assert!(after["total"].as_u64() > Some(0), "{after}");
}

/// `eg query semantic --daemon` on a store with no vector index answers the
/// no-embeddings outcome (exit 2, with the provenance line) before it loads
/// an embedding model, as the embedded lane does. Before, it loaded the
/// model first; with an empty model cache and no network that failed with
/// exit 1.
#[cfg(all(unix, feature = "embeddings"))]
#[test]
fn cli_semantic_over_the_daemon_on_a_store_without_vectors_loads_no_model() {
    let served = start(&[]);
    let _daemon = start_daemon(&served);
    let models = tempfile::tempdir().expect("empty model cache");
    let output = Command::new(eg_path())
        .args([
            "query",
            "semantic",
            "request timeout handling",
            "--daemon",
            "--format",
            "json",
            "--data-dir",
        ])
        .arg(served.dir.path().join(".egregore"))
        .env("HF_HOME", models.path())
        .env("HF_HUB_OFFLINE", "1")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .env("http_proxy", "http://127.0.0.1:9")
        .output()
        .expect("eg query semantic runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stdout}\n{stderr}");
    assert!(stderr.contains("store may not have embeddings"), "{stderr}");
    assert!(stdout.contains("embedding_provenance"), "{stdout}");
}

/// The stderr lines of a service that name an event, in order.
#[cfg(unix)]
fn events(stderr: &str) -> Vec<Value> {
    stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| {
            line["egregore_event"]
                .as_str()
                .is_some_and(|event| event.starts_with("service_"))
        })
        .collect()
}

/// Runs `eg` with `args` until `ready` holds, sends `signal`, and answers
/// the exit status and the events of the run.
#[cfg(unix)]
fn run_until_signal(
    args: &[&str],
    ready: impl Fn(&str, u32) -> bool,
    signal: &str,
) -> (std::process::ExitStatus, Vec<Value>) {
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("out");
    let err = dir.path().join("err");
    let mut child = Command::new(eg_path())
        .args(args)
        .env("EGREGORE_SERVE_TOKEN", TOKEN)
        .stdout(std::fs::File::create(&out).expect("stdout file"))
        .stderr(std::fs::File::create(&err).expect("stderr file"))
        .spawn()
        .expect("eg starts");
    let start = Instant::now();
    while !ready(&std::fs::read_to_string(&out).expect("stdout"), child.id()) {
        assert!(start.elapsed() < Duration::from_mins(1), "eg is ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    let sent = Command::new("kill")
        .args([signal, &child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(sent.success());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        if start.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            panic!("eg did not stop after {signal}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stderr = std::fs::read_to_string(&err).expect("stderr");
    (status, events(&stderr))
}

/// Runs `eg serve` over `data_dir` until `signal`.
#[cfg(unix)]
fn serve_until(data_dir: &str, signal: &str) -> (std::process::ExitStatus, Vec<Value>) {
    run_until_signal(
        &["serve", "--listen", "127.0.0.1:0", "--data-dir", data_dir],
        |out, _| out.contains("listening"),
        signal,
    )
}

/// Runs `eg daemon run` over `data_dir` until `signal`.
#[cfg(unix)]
fn daemon_until(data_dir: &str, signal: &str) -> (std::process::ExitStatus, Vec<Value>) {
    let runtime =
        aletheia_egregore::daemon::runtime_dir_for_data_dir(std::path::Path::new(data_dir));
    let metadata = runtime.join("egregored.json");
    run_until_signal(
        &["daemon", "run", "--port", "0", "--data-dir", data_dir],
        // A killed run leaves `running` behind, so the process ID counts too.
        |_, pid| {
            std::fs::read_to_string(&metadata)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|value| value["state"] == "running" && value["pid"] == pid)
        },
        signal,
    )
}

/// The log of the index Sprite showed one start after another and never
/// why the last run ended (2026-12-24).
#[cfg(unix)]
#[test]
fn both_services_say_why_they_stop_and_how_the_last_run_ended() {
    for run in [serve_until, daemon_until] {
        let dir = tempfile::tempdir().expect("temp dir");
        let data_dir = dir.path().join(".egregore");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let data_dir = data_dir.to_str().expect("utf-8");

        let (status, first) = run(data_dir, "-TERM");
        assert!(status.success(), "a stop is no failure: {status}");
        assert_eq!(first[0]["egregore_event"], "service_start");
        assert_eq!(first[0]["last_run"], "none");
        assert_eq!(first[1]["egregore_event"], "service_stopping");
        assert_eq!(first[2]["egregore_event"], "service_stop");
        assert_eq!(first[2]["reason"], "sigterm");

        let (status, second) = run(data_dir, "-KILL");
        assert!(!status.success());
        assert_eq!(second.len(), 1, "a killed run says nothing: {second:?}");
        assert_eq!(second[0]["last_run"], "clean");
        assert_eq!(second[0]["last_reason"], "sigterm");

        let (_, third) = run(data_dir, "-INT");
        assert_eq!(third[0]["last_run"], "unclean");
        assert_eq!(third[0]["last_phase"], "serving");
        if cfg!(target_os = "linux") {
            assert_eq!(third[0]["same_boot"], true);
        }
        assert_eq!(third[2]["reason"], "interrupt");
    }
}

/// A SIGTERM takes the same way out as `eg daemon stop`: the metadata says
/// `stopped`, so a repair does not find a live daemon.
#[cfg(unix)]
#[test]
fn a_sigterm_leaves_the_daemon_metadata_stopped() {
    let dir = tempfile::tempdir().expect("temp dir");
    let data_dir = dir.path().join(".egregore");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    daemon_until(data_dir.to_str().expect("utf-8"), "-TERM");
    let metadata =
        aletheia_egregore::daemon::runtime_dir_for_data_dir(&data_dir).join("egregored.json");
    let metadata: Value =
        serde_json::from_str(&std::fs::read_to_string(metadata).expect("metadata")).expect("JSON");
    assert_eq!(metadata["state"], "stopped");
}

/// A tool call on a frozen daemon lasts minutes. It must not hold up the
/// stop, or the Sprite kills `eg serve` before it says why it stopped.
#[cfg(unix)]
#[test]
fn a_call_in_flight_does_not_hold_up_the_stop() {
    use std::time::{Duration, Instant};

    let mut served = start(&[]);
    let daemon = start_daemon(&served);
    daemon.freeze();
    let base = served.base.clone();
    std::thread::spawn(move || {
        let _ = ureq::post(&format!("{base}/mcp"))
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("Authorization", &bearer())
            .send_string(
                &json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "search_code", "arguments": { "query": "x" } },
                })
                .to_string(),
            );
    });
    std::thread::sleep(Duration::from_secs(1));
    let pid = served.child.id().to_string();
    let _ = Command::new("kill").args(["-TERM", &pid]).status();
    let start = Instant::now();
    while served.child.try_wait().expect("wait").is_none() {
        assert!(start.elapsed() < Duration::from_secs(9), "eg serve stops");
        std::thread::sleep(Duration::from_millis(50));
    }
    let record = served.dir.path().join(".egregore.feeds/eg-serve.run.json");
    let record = std::fs::read_to_string(record).expect("the run record");
    assert!(record.contains("sigterm"), "{record}");
}
