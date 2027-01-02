//! Warden: what an operator forgot stays forgotten for an agent that asks
//! through the MCP tools.
//!
//! Threat model: an agent with an MCP client on a shared store (`eg mcp`, or
//! `/mcp` of `eg serve` with the token) can read the text that the operator
//! took back with `eg forget`, and the source, the commit authors and the
//! claims of a repository that left with `eg forget-repo --confirm`. It asks
//! `query` for the nodes of a label, or `browse_nodes` and `node_neighbors` for
//! deleted code. The operator did what the docs say: `docs/cli/forget.md`
//! promises that no read of the current state returns the content, the MCP
//! tools included.
//!
//! Each test drives the real binary: `eg init` over Git repositories, `eg mcp`
//! over stdio, `eg forget` and `eg forget-repo`.

#![allow(missing_docs)]

use std::{
    fs,
    io::{BufRead as _, BufReader, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use serde_json::{Value, json};

use super::stored::{git, init};

/// An `eg mcp` on a store.
struct Agent {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    id: u64,
}

impl Agent {
    fn on(store: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_eg"))
            .args(["mcp", "--data-dir"])
            .arg(store)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("eg mcp starts");
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().expect("an output"));
        let mut agent = Self {
            child,
            input,
            output,
            id: 0,
        };
        let client = json!({ "name": "warden", "version": "1" });
        agent.rpc(
            "initialize",
            &json!({ "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": client }),
        );
        agent.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        agent
    }

    fn send(&mut self, message: &Value) {
        let input = self.input.as_mut().expect("an open input");
        writeln!(input, "{message}").expect("a request");
        input.flush().expect("a request");
    }

    fn rpc(&mut self, method: &str, params: &Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            let read = self.output.read_line(&mut line).expect("an answer");
            assert!(read > 0, "eg mcp ended");
            let answer: Value = serde_json::from_str(&line).expect("JSON");
            if answer["id"] == json!(id) {
                return answer;
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Value {
        let params = json!({ "name": tool, "arguments": arguments });
        let answer = self.rpc("tools/call", &params);
        let text = answer["result"]["content"][0]["text"].as_str();
        let text = text.unwrap_or_else(|| panic!("{tool}: {answer}"));
        serde_json::from_str(text).expect("JSON")
    }

    fn rows(&mut self, text: &str) -> Vec<Value> {
        let answer = self.call("query", &json!({ "text": text, "limit": 1000 }));
        let rows = answer["rows"].as_array();
        rows.unwrap_or_else(|| panic!("{text}: {answer}")).clone()
    }

    /// Everything that the tools say about every node, live or not.
    fn everything(&mut self) -> String {
        let schema = self.call("query", &json!({}));
        let mut said = Vec::new();
        let mut ids = Vec::new();
        for label in schema["nodes"].as_object().expect("labels").keys() {
            for row in self.rows(&format!("MATCH (n:{label}) RETURN n")) {
                ids.push(row["n"]["id"].clone());
                said.push(format!("query: {row}"));
            }
        }
        for id in ids {
            let answer = self.call("node_neighbors", &json!({ "id": id }));
            said.push(format!("node_neighbors: {answer}"));
            let answer = self.call("failure_history", &json!({ "handle": id }));
            said.push(format!("failure_history: {answer}"));
            let about = json!({ "symbol_name": "", "candidate": id });
            let answer = self.call("symbol_context", &about);
            said.push(format!("symbol_context: {answer}"));
        }
        let answer = self.call("browse_nodes", &json!({ "limit": 200 }));
        said.push(format!("browse_nodes: {answer}"));
        said.join("\n")
    }

    /// Records an observation about a node, and answers its ID.
    fn observes(&mut self, node: &str, text: &str) -> String {
        let claim = json!({
            "agent_id": "alice",
            "session_id": "s1",
            "observed_at": "2026-06-01T00:00:00Z",
            "source_handle": "notes.txt",
            "text": text,
            "confidence": 0.9,
            "evidence": [{ "target_record_id": node, "target_domain": "codegraph" }],
        });
        let answer = self.call("record_observation", &claim);
        let id = answer["record_id"].as_str();
        id.unwrap_or_else(|| panic!("{answer}")).to_owned()
    }

    fn symbol(&mut self, name: &str) -> String {
        let text = format!("MATCH (s:Symbol) WHERE s.short_name = '{name}' RETURN s");
        let rows = self.rows(&text);
        rows[0]["s"]["id"].as_str().expect("an ID").to_owned()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // The end of its input ends the server.
        drop(self.input.take());
        self.child.wait().ok();
    }
}

fn eg(store: &Path, words: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_eg"))
        .args(words)
        .arg("--data-dir")
        .arg(store)
        .output()
        .expect("eg runs");
    assert!(output.status.success(), "{words:?}: {output:?}");
    serde_json::from_slice(&output.stdout).expect("JSON")
}

/// A Git repository `acme/<name>` with one function that is there, and one that
/// the second commit deleted. Each part of it says `<NAME>-SENTINEL`.
fn repository(root: &Path, name: &str) -> PathBuf {
    let repo = root.join(name);
    fs::create_dir_all(repo.join("src")).unwrap();
    let mark = format!("{}-SENTINEL", name.to_uppercase());
    let manifest = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    fs::write(repo.join("Cargo.toml"), manifest).unwrap();
    let kept =
        format!("/// {mark} doc\npub fn {name}_kept() -> u32 {{ let {name}_a = 1; {name}_a }}\n");
    let old =
        format!("/// {mark} old\npub fn {name}_old() -> u32 {{ let {name}_b = 2; {name}_b }}\n");
    git(&repo, &["init", "-q", "-b", "main"], "2026-05-01T00:00:00Z");
    let url = format!("https://example.com/acme/{name}");
    git(
        &repo,
        &["remote", "add", "origin", &url],
        "2026-05-01T00:00:00Z",
    );
    for (text, day) in [(format!("{kept}{old}"), 1), (kept, 2)] {
        fs::write(repo.join("src/lib.rs"), text).unwrap();
        let date = format!("2026-05-0{day}T00:00:00Z");
        git(&repo, &["add", "."], &date);
        git(&repo, &["commit", "-qm", &format!("{mark} {day}")], &date);
    }
    repo
}

/// The lines of `said` that have one of `words`.
fn leaks<'s>(said: &'s str, words: &[&str]) -> Vec<&'s str> {
    let has = |line: &&str| words.iter().any(|word| line.contains(word));
    said.lines().filter(has).collect()
}

#[test]
fn no_tool_gives_the_text_of_a_forgotten_claim() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    init(&repository(temp.path(), "alpha"), &store, &[]);
    let mut agent = Agent::on(&store);
    let symbol = agent.symbol("alpha_kept");
    let secret = agent.observes(&symbol, "CUSTOMER-SENTINEL pays late");
    agent.observes(&symbol, "OTHER-SENTINEL stays");
    let said = agent.everything();
    assert!(!leaks(&said, &["CUSTOMER-SENTINEL"]).is_empty(), "{said}");
    drop(agent);

    let key = secret.rsplit(':').next().unwrap();
    let export = temp.path().join("export.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_eg"))
        .args(["export", "--data-dir"])
        .arg(&store)
        .arg("--out")
        .arg(&export)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let records = fs::read_to_string(&export).unwrap();
    let ids = records.lines().map(|line| {
        let record: Value = serde_json::from_str(line).unwrap();
        record["id"].as_str().unwrap_or_default().to_owned()
    });
    let mut ids = ids.filter(|id| id.contains(key));
    let record = ids.next().expect("the record of the claim");
    let done = eg(&store, &["forget", &record, "--reason", "a customer name"]);
    assert_eq!(done["action"], "retracted");

    let mut agent = Agent::on(&store);
    let said = agent.everything();
    assert_eq!(leaks(&said, &["CUSTOMER-SENTINEL"]), Vec::<&str>::new());
    assert!(!leaks(&said, &["OTHER-SENTINEL"]).is_empty(), "{said}");
    // Nor does a filter tell what it said.
    let guess = "MATCH (o:Observation) WHERE o.text STARTS WITH 'CUSTOMER' RETURN count(o)";
    let counted = agent.rows(guess);
    let count = counted[0].as_object().and_then(|row| row.values().next());
    assert_eq!(count, Some(&json!(0)), "{counted:?}");
}

#[test]
fn no_tool_gives_the_code_of_an_evicted_repository() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    for name in ["alpha", "beta"] {
        init(&repository(temp.path(), name), &store, &[]);
    }
    let said = Agent::on(&store).everything();
    let words = ["ALPHA-SENTINEL", "alpha"];
    assert!(!leaks(&said, &words).is_empty(), "{said}");

    let words_of_forget = ["forget-repo", "acme/alpha", "--reason", "it left"];
    let done = eg(&store, &[&words_of_forget[..], &["--confirm"]].concat());
    assert_eq!(done["action"], "evicted");

    let mut agent = Agent::on(&store);
    let said = agent.everything();
    assert_eq!(leaks(&said, &words), Vec::<&str>::new());
    // The other repository is whole, with its deleted code.
    for word in [
        "BETA-SENTINEL doc",
        "BETA-SENTINEL old",
        "beta_old",
        "beta_b",
    ] {
        assert!(!leaks(&said, &[word]).is_empty(), "{word}: {said}");
    }
    // The counts are those of the nodes that the answer can show.
    let listed = agent.call("browse_nodes", &json!({ "limit": 200 }));
    let shown = listed["nodes"].as_array().map(Vec::len);
    assert_eq!(
        listed["total"].as_u64(),
        shown.map(|n| n as u64),
        "{listed}"
    );
    drop(agent);
    // The name still finds the repository for a second run.
    let again = eg(&store, &[&words_of_forget[..], &["--confirm"]].concat());
    assert_eq!(again["action"], "already_evicted");
}

#[test]
fn a_claim_that_a_tool_wrote_goes_with_its_repository() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    for name in ["alpha", "beta"] {
        init(&repository(temp.path(), name), &store, &[]);
    }
    let mut agent = Agent::on(&store);
    for name in ["alpha", "beta"] {
        let symbol = agent.symbol(&format!("{name}_kept"));
        agent.observes(&symbol, &format!("CLAIM-{name}"));
    }
    drop(agent);

    let forget = [
        "forget-repo",
        "acme/alpha",
        "--reason",
        "it left",
        "--confirm",
    ];
    let done = eg(&store, &forget);
    // The claim and its two links. The agent stays: it has another claim.
    assert_eq!(done["planned"]["by_domain"]["agent_memory"], 3, "{done}");

    let mut agent = Agent::on(&store);
    let live = agent.rows("MATCH (o:Observation) WHERE o.live = true RETURN o.text");
    assert_eq!(live, [json!({ "o.text": "CLAIM-beta" })]);
}
