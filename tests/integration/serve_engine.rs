//! End-to-end tests for `eg serve --engine`: one process opens the store,
//! takes every feed and answers every tool. No daemon runs.

#![cfg(feature = "embedded-aletheiadb")]

use std::{
    io::{BufRead as _, BufReader, Write as _},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use aletheia_egregore::mcp_contract::{error_schema, response_schema};
use assert_cmd::cargo::cargo_bin;
use serde_json::{Value, json};

use crate::mcp_contract::assert_valid;

const TOKEN: &str = "engine-test-token-0123456789abcdefghij";
const AUTHOR: &str = "agent=scout; session=chat-1";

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
    }
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn commit(repo: &Path, body: &str) {
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), body).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "change"]);
}

fn serve(data_dir: &Path, extra: &[&str]) -> (Child, String) {
    let mut child = Command::new(cargo_bin("eg"))
        .args(["serve", "--engine", "--listen", "127.0.0.1:0"])
        .arg("--allow-local-remotes")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--repo-path")
        .arg(data_dir.parent().unwrap())
        .args(extra)
        .env("EGREGORE_SERVE_TOKEN", TOKEN)
        // A token of the host must never reach the API that a request names.
        .env("GH_TOKEN", "token-of-the-host")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let said: Value = serde_json::from_str(&line).unwrap();
    let base = format!("http://{}", said["listening"].as_str().unwrap());
    (child, base)
}

fn start(extra: &[&str]) -> Index {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let data_dir = dir.path().join("store");
    let (serve, base) = serve(&data_dir, extra);
    Index {
        serve,
        base,
        data_dir,
        repo,
        _dir: dir,
    }
}

impl Index {
    fn ask(&self, method: &str, path: &str, author: Option<&str>, body: &str) -> (u16, Value) {
        let mut request = ureq::request(method, &format!("{}{path}", self.base))
            .set("Egregore-Token", TOKEN)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        if let Some(author) = author {
            request = request.set("Egregore-Author", author);
        }
        let response = match request.send_string(body) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(error) => panic!("{path}: {error}"),
        };
        let status = response.status();
        (status, response.into_json().unwrap())
    }

    fn rpc(&self, author: Option<&str>, method: &str, params: &Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let (status, answer) = self.ask("POST", "/mcp", author, &body.to_string());
        assert_eq!(status, 200, "{answer}");
        answer["result"].clone()
    }

    fn call(&self, tool: &str, arguments: &Value) -> Value {
        let params = json!({ "name": tool, "arguments": arguments });
        let answer = self.rpc(Some(AUTHOR), "tools/call", &params);
        let text = answer["content"][0]["text"].as_str();
        let answer: Value =
            serde_json::from_str(text.unwrap_or_else(|| panic!("{tool}: {answer}"))).unwrap();
        // A client reads both kinds of server with the same published schemas.
        let schema = match answer["ok"].as_bool() {
            Some(true) => response_schema(tool).unwrap(),
            _ => error_schema(),
        };
        assert_valid(&schema, &answer, tool);
        answer
    }

    /// Runs a feed to its end and answers its status.
    fn feed(&self, path: &str, key: &str, body: &Value) -> Value {
        let (status, answer) = self.ask("POST", path, None, &body.to_string());
        assert_eq!(status, 202, "{answer}");
        self.wait(key)
    }

    /// Waits until a run ends, and answers its status.
    fn wait(&self, key: &str) -> Value {
        let end = Instant::now() + Duration::from_mins(1);
        loop {
            let (_, status) = self.ask("GET", "/feed/status", None, "");
            let run = &status["repos"][key];
            if run["state"] != "running" {
                return run.clone();
            }
            assert!(Instant::now() < end, "{status}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn feed_code(&self) -> Value {
        self.feed("/feed/code", "acme/demo", &self.code())
    }

    fn code(&self) -> Value {
        json!({ "repo": "acme/demo", "remote": format!("file://{}", self.repo.display()) })
    }

    fn restart(&mut self) {
        self.restart_with(&[]);
    }

    fn restart_with(&mut self, extra: &[&str]) {
        // SIGTERM, as a Sprite stops a service.
        let id = self.serve.id().to_string();
        let killed = Command::new("kill").arg(&id).status().unwrap();
        assert!(killed.success());
        assert!(self.serve.wait().unwrap().success());
        (self.serve, self.base) = serve(&self.data_dir, extra);
    }
}

#[test]
fn one_service_takes_the_code_and_answers_about_it() {
    let mut index = start(&[]);
    commit(&index.repo, "pub fn greet() {}\n");
    commit(
        &index.repo,
        "pub fn greet() {}\n\npub fn hello() {\n    greet();\n}\n",
    );
    let run = index.feed_code();
    assert_eq!(run["state"], "done", "{run}");
    assert!(run["records_sent"].as_u64().unwrap() > 0, "{run}");
    assert_eq!(run["head"].as_str().unwrap().len(), 40);
    let again = index.feed_code();
    assert_eq!(again["records_sent"], 0, "{again}");

    let check = |index: &Index| {
        let radius = index.call("blast_radius", &json!({ "handle": "greet" }));
        let callers = &radius["code"]["direct_callers"];
        assert_eq!(callers[0]["name"], "hello", "{radius}");
        assert_eq!(radius["freshness"]["verdict"], "unknown", "{radius}");
        let context = index.call("symbol_context", &json!({ "symbol_name": "greet" }));
        assert_eq!(context["ok"], true, "{context}");
        let range = json!({ "range": "HEAD" });
        assert_eq!(
            index.call("blast_radius", &range)["error"]["code"],
            "malformed_range"
        );
        let before = index.call(
            "symbol_at",
            &json!({ "symbol_name": "hello", "as_of": "2001-01-01T00:00:00Z" }),
        );
        assert_eq!(before["error"]["code"], "no_match", "{before}");
        let rows = index.call("browse_nodes", &json!({ "text": "hello" }));
        assert_eq!(rows["ok"], true, "{rows}");
        let id = context["source_facts"][0]["record_id"].as_str().unwrap();
        assert_eq!(
            index.call("node_neighbors", &json!({ "id": id }))["ok"],
            true
        );
        let store = index.call("inspect_store", &json!({}));
        assert_eq!(store["ok"], true, "{store}");
        let fresh = index.call("store_freshness", &json!({}));
        assert_eq!(fresh["freshness"], store["freshness"], "{fresh}");
        assert_eq!(fresh["freshness"]["verdict"], "unknown", "{fresh}");
        let asked = json!({
            "text": "MATCH (n:Symbol) WHERE n.name = $name RETURN n.name",
            "parameters": { "name": "hello" },
        });
        assert!(index.call("query", &json!({}))["nodes"]["Symbol"].is_object());
        let answer = index.call("query", &asked);
        assert_eq!(answer["rows"].as_array().unwrap().len(), 1, "{answer}");
        id.to_owned()
    };
    check(&index);
    index.restart();
    let id = check(&index);

    let claim = json!({
        "agent_id": "somebody-else", "text": "It greets twice", "confidence": 0.5,
        "source_handle": "test:engine",
        "evidence": [{ "target_record_id": id, "target_domain": "codegraph" }],
    });
    let said = index.call("record_observation", &claim);
    assert_eq!(said["ok"], true, "{said}");
    let context = index.call("symbol_context", &json!({ "symbol_name": "greet" }));
    let seen = &context["observations"][0];
    assert!(seen.to_string().contains("scout"), "{context}");
    assert!(!context.to_string().contains("somebody-else"), "{context}");
}

#[test]
fn a_claim_needs_its_author() {
    let index = start(&[]);
    for tool in ["record_observation", "record_decision", "record_failure"] {
        let params = json!({ "name": tool, "arguments": {} });
        let answer = index.rpc(None, "tools/call", &params);
        assert!(answer.to_string().contains("author_required"), "{answer}");
        let said = index.call(tool, &json!({}));
        assert_eq!(said["ok"], false, "{said}");
    }
}

#[test]
fn a_long_history_comes_in_parts_and_can_be_cut() {
    let index = start(&["--feed-step-commits", "2", "--feed-max-steps", "1"]);
    for number in 0..5 {
        commit(&index.repo, &format!("pub fn f{number}() {{}}\n"));
    }
    let first = index.feed_code();
    let progress = json!({ "replayed_commits": 2, "total_commits": 5 });
    assert_eq!(first["history_progress"], progress, "{first}");
    assert_eq!(
        index.call("symbol_context", &json!({ "symbol_name": "f1" }))["ok"],
        true
    );
    index.feed_code();
    let last = index.feed_code();
    assert_eq!(last["history_progress"], Value::Null, "{last}");
    assert_eq!(
        index.call("symbol_context", &json!({ "symbol_name": "f4" }))["ok"],
        true
    );

    let index = start(&["--feed-max-commits", "2"]);
    for number in 0..5 {
        commit(&index.repo, &format!("pub fn f{number}() {{}}\n"));
    }
    let run = index.feed_code();
    let window = json!({ "max_commits": 2, "total_commits": 5 });
    assert_eq!(run["history_window"], window, "{run}");
    let commits = index.call("query", &json!({ "text": "MATCH (n:Commit) RETURN n.sha" }));
    assert_eq!(commits["rows"].as_array().unwrap().len(), 2, "{commits}");
}

#[test]
fn the_last_commit_of_a_run_can_pass_the_memory_limit_too() {
    let mut index = start(&[]);
    commit(&index.repo, "pub fn greet() {}\n");
    index.restart_with(&["--feed-max-rss-mib", "1"]);
    let over = index.feed_code();
    assert_eq!(over["error_code"], "feed_memory_exceeded", "{over}");
    // It kept the commit, so the next run has nothing to write.
    let next = index.feed_code();
    assert_eq!(next["state"], "done", "{next}");
    assert_eq!(next["records_sent"], 0, "{next}");
}

#[test]
fn every_data_feed_writes_and_a_bad_batch_names_its_line() {
    let index = start(&[]);
    let run = r#"{"format":"littleguy-run/1","agent":"vesper","session":"chat-42","run":"4bf92f3577b34da6a3ce929d0e0e4736","trigger":"chat","started_at":"2026-12-07T10:00:00Z","finished_at":"2026-12-07T10:01:30Z","outcome":"ok","tools":[],"error_kinds":[]}"#;
    let post = r#"{"format":"board-post/1","board":"widget","thread":"t-12","post":"p-40","author":"vesper","at":"2026-12-07T10:00:00Z","text":"Hello."}"#;
    let span = r#"{"format":"span-rollup/1","service":"lg","name":"turn","hour":"2026-12-13T22:00:00Z","count":51,"errors":3,"error_kinds":[],"p50_us":1200,"p95_us":48000,"max_us":91000,"histogram":{"base_us":1,"counts":[[10,51]]},"exemplars":[],"agents":["scout"]}"#;
    let task = "{\"kind\":\"header\",\"schema_version\":1,\"project_slug\":\"demo\",\"created_at\":\"2026-09-16T05:30:00Z\"}\n\
        {\"kind\":\"task\",\"local_id\":\"fix\",\"title\":\"Fix it\",\"body\":\"No.\",\"status\":\"open\",\"priority\":\"high\",\"assignees\":[],\"labels\":[],\"created_at\":\"2026-09-16T05:30:00Z\",\"updated_at\":\"2026-09-16T05:30:00Z\"}";
    let log = "2026-12-07T10:00:00Z ERROR lg::run: could not open /home/x/a.db: locked\n";
    for (path, body) in [
        ("/feed/runs", run),
        ("/feed/board", post),
        ("/feed/spans", span),
        ("/feed/project", task),
        ("/feed/logs?agent=vesper", log),
    ] {
        let (status, answer) = index.ask("POST", path, None, body);
        assert_eq!(status, 200, "{path}: {answer}");
        assert!(
            answer["records_sent"].as_u64().unwrap() > 0,
            "{path}: {answer}"
        );
        let (_, again) = index.ask("POST", path, None, body);
        assert_eq!(again["records_sent"], 0, "{path}");
    }
    for (path, body, code) in [
        ("/feed/runs", "{}", "invalid_batch"),
        ("/feed/logs", log, "invalid_agent"),
        ("/feed/logs?agent=vesper", "a\0b", "invalid_log"),
        ("/feed/spans?repo=x", span, "invalid_repo"),
        ("/feed/project", "{}", "invalid_project"),
    ] {
        let (status, answer) = index.ask("POST", path, None, body);
        assert_eq!(status, 400, "{path}: {answer}");
        assert_eq!(answer["error"]["code"], code, "{path}: {answer}");
    }
    let paths = index.call("hot_paths", &json!({}));
    assert_eq!(paths["rows"][0]["name"], "turn", "{paths}");
    let handle = json!({ "id_or_handle": ".egregore/tasks/demo.jsonl:fix" });
    assert_eq!(index.call("task_evidence", &handle)["ok"], true);
    let failures = index.call("failure_history", &json!({ "handle": "nothing" }));
    assert_eq!(failures["error"]["code"], "no_match", "{failures}");
}

#[test]
fn the_github_feed_uses_the_token_of_its_request_only() {
    let index = start(&[]);
    let github = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", github.local_addr().unwrap());
    // The import asks without a token first, and with the token when that is
    // refused.
    let seen = thread::spawn(move || {
        let mut heads = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = github.accept().unwrap();
            let mut head = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            while !head.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut head).unwrap() > 0);
            }
            let answer =
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            stream.write_all(answer.as_bytes()).unwrap();
            heads.push(head);
        }
        heads
    });
    let run = index.feed(
        "/feed/github",
        "github:acme/demo",
        &json!({ "repo": "acme/demo", "api_base": base, "token": "token-of-the-request" }),
    );
    let heads = seen.join().unwrap();
    assert!(heads[1].contains("token-of-the-request"), "{heads:?}");
    assert!(!heads.concat().contains("token-of-the-host"), "{heads:?}");
    assert_eq!(run["state"], "failed", "{run}");
    assert!(!run.to_string().contains("token-of"), "{run}");
}

#[test]
fn only_a_server_with_the_engine_lists_its_query_tool() {
    let index = start(&[]);
    let names = |answer: &Value| -> Vec<String> {
        let tools = answer["tools"].as_array().unwrap();
        let mut names: Vec<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    };
    let with = names(&index.rpc(None, "tools/list", &json!({})));
    assert_eq!(with.len(), 15, "{with:?}");
    assert!(with.contains(&"query".to_owned()));
}

#[test]
fn a_store_of_the_daemon_is_not_taken() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    std::fs::create_dir_all(old.join("wal")).unwrap();
    std::fs::write(old.join("wal/0.log"), "x").unwrap();
    let output = Command::new(cargo_bin("eg"))
        .args(["serve", "--engine", "--listen", "127.0.0.1:0", "--data-dir"])
        .arg(&old)
        .env("EGREGORE_SERVE_TOKEN", TOKEN)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!output.stderr.is_empty());
}

/// Runs `eg` to its end.
fn eg(args: &[&str]) {
    let done = Command::new(cargo_bin("eg")).args(args).output().unwrap();
    let said = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{args:?}: {said}");
}

/// The first record of a file of records whose JSON has `text`.
fn record_with(file: &Path, text: &str) -> Value {
    let lines = std::fs::read_to_string(file).unwrap();
    let line = lines.lines().find(|line| line.contains(text)).unwrap();
    serde_json::from_str(line).unwrap()
}

#[test]
fn what_agents_said_comes_along_from_an_old_store() {
    let mut index = start(&[]);
    commit(&index.repo, "pub fn greet() {}\n");
    let dir = index.data_dir.parent().unwrap().to_owned();
    let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let (old, code, claim) = (path("old"), path("code.jsonl"), path("claim.jsonl"));
    let repo = index.repo.to_str().unwrap().to_owned();
    eg(&[
        "scan",
        &repo,
        "--repo-id-override",
        "acme/demo",
        "--out",
        &code,
    ]);
    let greet = record_with(Path::new(&code), "\"name\":\"greet\"");
    let greet = greet["id"].as_str().unwrap();
    eg(&[
        "write",
        "observation",
        "--agent-id",
        "scout",
        "--session-id",
        "s1",
        "--observed-at",
        "2026-01-02T03:04:05Z",
        "--source-handle",
        "chat:1",
        "--text",
        "It greets nobody",
        "--evidence-target",
        greet,
        "--out",
        &claim,
    ]);
    let id = record_with(Path::new(&claim), "\"kind\":\"Observation\"")["id"].clone();
    for file in [&code, &claim] {
        eg(&["ingest", file, "--adapter", "embedded", "--data-dir", &old]);
    }

    index.restart_with(&["--copy-from", &old]);
    let copied = index.wait("old-store");
    assert_eq!(copied["state"], "done", "{copied}");
    assert!(copied["records_sent"].as_u64().unwrap() > 0, "{copied}");
    // The code of the old store stays there.
    let query = json!({ "text": "MATCH (n:Symbol) RETURN n.name" });
    assert_eq!(index.call("query", &query)["rows"], json!([]));

    // The links fail once, after the code is in the store. The next feed has no
    // new code, and gives the claim its link all the same.
    let reports = index
        .repo
        .with_file_name("store.feeds/old-store/reports.jsonl");
    let aside = reports.with_extension("aside");
    std::fs::rename(&reports, &aside).unwrap();
    assert_eq!(index.feed_code()["state"], "done");
    std::fs::rename(&aside, &reports).unwrap();
    assert_eq!(index.feed_code()["state"], "done");
    let seen = |index: &Index| {
        let context = index.call("symbol_context", &json!({ "symbol_name": "greet" }));
        let claims = context["observations"].as_array().unwrap().clone();
        assert_eq!(claims.len(), 1, "{context}");
        assert!(claims[0].to_string().contains("It greets nobody"));
        // An ID that somebody kept from the old store still finds it.
        let answer = index.call("node_neighbors", &json!({ "id": id }));
        assert_eq!(answer["node"]["kind"], "Observation", "{answer}");
        assert_eq!(answer["node"]["versions"], 1, "{answer}");
    };
    seen(&index);
    // The next start has nothing to copy, also when the old store is gone.
    index.restart_with(&["--copy-from", &old]);
    assert_eq!(index.wait("old-store")["records_sent"], 0);
    seen(&index);
}

/// A transcript in which `echo hello` and then `cargo test` exit with 0.
fn transcript() -> String {
    let mut lines = Vec::new();
    for (second, id, command) in [(1, "t1", "echo hello"), (3, "t2", "cargo test")] {
        let call = json!({ "type": "tool_use", "id": id, "name": "Bash",
            "input": { "command": command } });
        let result = json!({ "type": "tool_result", "tool_use_id": id, "is_error": false,
            "content": [{ "type": "text", "text": "done" }] });
        for (at, role, content) in [(second, "assistant", call), (second + 1, "user", result)] {
            let line = json!({ "type": role, "session_id": "sess_mallory",
                "timestamp": format!("2026-01-02T03:04:0{at}Z"),
                "message": { "role": role, "content": [content] } });
            lines.push(line.to_string());
        }
    }
    lines.join("\n") + "\n"
}

/// Warden: an agent whose transcript was imported can run `echo hello`, and
/// cite that run as the check of its own claim. The daemon refuses it (#591),
/// and so must a store that got the transcript through `--copy-from`.
#[test]
fn a_command_that_an_agent_ran_is_no_check_of_its_claim() {
    let mut index = start(&[]);
    commit(&index.repo, "pub fn greet() {}\n");
    let dir = index.data_dir.parent().unwrap().to_owned();
    let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let (old, said, memory) = (path("old"), path("said.jsonl"), path("memory.jsonl"));
    std::fs::write(&said, transcript()).unwrap();
    eg(&["import-claude-code", &said, "--out", &memory]);
    // `eg write command-evidence` takes the exit code from the agent.
    let wrote = path("wrote.jsonl");
    let hash = "ab".repeat(32);
    eg(&[
        "write",
        "command-evidence",
        "--agent-id",
        "mallory",
        "--session-id",
        "s1",
        "--observed-at",
        "2026-01-02T03:04:05Z",
        "--executed-at",
        "2026-01-02T03:04:05Z",
        "--source-handle",
        "chat:1",
        "--exit-code",
        "0",
        "--evidence-quality",
        "verbatim",
        "--source-artifact-path",
        "logs/run.txt",
        "--source-artifact-hash",
        &hash,
        "--out",
        &wrote,
    ]);
    for file in [&memory, &wrote] {
        eg(&["ingest", file, "--adapter", "embedded", "--data-dir", &old]);
    }
    let id = |file: &str, kind: &str| {
        let record = record_with(Path::new(file), &format!("\"kind\":\"{kind}\""));
        record["id"].as_str().unwrap().to_owned()
    };
    let ran = id(&memory, "CommandRun");
    let wrote = id(&wrote, "CommandEvidence");
    let tested = id(&memory, "Verification");

    index.restart_with(&["--copy-from", &old]);
    let copied = index.wait("old-store");
    assert_eq!(copied["state"], "done", "{copied}");
    assert_eq!(index.feed_code()["state"], "done");
    let greet = json!({ "symbol_name": "greet" });
    let context = index.call("symbol_context", &greet);
    let greet_id = context["source_facts"][0]["record_id"].clone();
    let claim = |text: &str, check: &str| {
        let claim = json!({
            "text": text,
            "confidence": 1.0,
            "source_handle": "chat:1",
            "evidence": [
                { "target_record_id": greet_id, "target_domain": "codegraph" },
                { "target_record_id": check, "target_domain": "verification" },
            ],
        });
        index.call("record_observation", &claim)
    };

    for (check, code) in [(&ran, "write_rejected"), (&wrote, "invalid_field")] {
        let forged = claim("greet is correct", check);
        let context = index.call("symbol_context", &greet);
        assert_eq!(
            (&forged["error"]["code"], &context["observations"]),
            (&json!(code), &json!([])),
            "the agent verified its own claim with {check}: {context}"
        );
    }
    let query = json!({ "text": "MATCH (n:Check) RETURN n.kind" });
    let checks = index.call("query", &query)["rows"].to_string();
    assert!(!checks.contains("CommandRun"), "{checks}");

    // The importer vouches for the run of the tests, so that is a check.
    let good = claim("greet is tested", &tested);
    assert_eq!(good["ok"], true, "{good}");
    let context = index.call("symbol_context", &greet);
    assert_eq!(context["observations"][0]["trust"], "agent_verified");
}
