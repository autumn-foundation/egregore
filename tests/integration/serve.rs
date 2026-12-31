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
    _dir: tempfile::TempDir,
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
        _dir: dir,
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
    // The store has no such evidence, so the call fails one layer further in.
    assert_eq!(reply["error"]["code"], "write_rejected", "{reply}");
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

/// Without `--embed`, `search_code` says so and loads no model. The model
/// cache is empty here and the network is closed, so a load would say something
/// else.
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
    let reply = call(
        &served,
        None,
        "search_code",
        &json!({ "query": "request timeout handling" }),
    );
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "embeddings_unavailable", "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("without --embed"), "{reply}");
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

/// The log of the index Sprite showed one start after another and never
/// why the last run ended (2026-12-24).
#[cfg(unix)]
#[test]
fn the_service_says_why_it_stops_and_how_the_last_run_ended() {
    {
        let run = serve_until;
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
