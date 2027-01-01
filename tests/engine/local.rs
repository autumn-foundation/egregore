//! `eg mcp` on a new store, next to other processes that use it.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::{Store, ValidTime};
use serde_json::{Value, json};

/// One `eg mcp`, spawned as an agent host does it.
struct Agent {
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
    asked: u64,
}

impl Agent {
    fn new(store: &Path) -> Self {
        Self::with(store, &[])
    }

    fn with(store: &Path, environment: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_eg"))
            .envs(environment.iter().copied())
            .arg("mcp")
            .arg("--data-dir")
            .arg(store)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (to, from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let from = BufReader::new(from);
        let mut agent = Self {
            child,
            to,
            from,
            asked: 0,
        };
        let me = json!({ "name": "test", "version": "1" });
        let hello = json!({
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": me,
        });
        agent.ask("initialize", &hello);
        writeln!(
            agent.to,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        )
        .unwrap();
        agent
    }

    fn ask(&mut self, method: &str, params: &Value) -> Value {
        self.asked += 1;
        let ask = json!({
            "jsonrpc": "2.0", "id": self.asked, "method": method, "params": params,
        });
        writeln!(self.to, "{ask}").unwrap();
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].take()
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Value {
        let answer = self.ask(
            "tools/call",
            &json!({ "name": tool, "arguments": arguments }),
        );
        let text = answer["content"][0]["text"].as_str();
        serde_json::from_str(text.unwrap_or_else(|| panic!("{answer}"))).unwrap()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn scan(store: &Path, root: &Path, text: &str) {
    std::fs::write(root.join("lib.rs"), text).unwrap();
    let store = Store::open(store).unwrap();
    let mut extractor = Extractor::new(&store, Repository::of(root, Some("demo")));
    extractor.scan(root, ValidTime::now()).unwrap();
    store.save().unwrap();
}

fn context(agent: &mut Agent, symbol: &str) -> Value {
    agent.call("symbol_context", &json!({ "symbol_name": symbol }))
}

/// The ID of the symbol that the answer is about.
fn id_of(answer: &Value) -> Value {
    let text = answer.to_string();
    let id = text.split_once("\"record_id\":\"").unwrap().1;
    json!(id.split_once('"').unwrap().0)
}

/// What an agent says about a symbol.
fn claim(about: &Value) -> Value {
    json!({
        "agent_id": "ann", "agent_kind": "claude-code", "session_id": "s1",
        "observed_at": "2026-12-30T10:00:00Z", "source_handle": "chat:1",
        "text": "one is slow", "confidence": 0.9,
        "evidence": [{ "target_record_id": about, "target_domain": "codegraph" }],
    })
}

#[test]
fn two_agents_share_a_store_and_see_what_the_other_writes() {
    let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    scan(dir.path(), root.path(), "pub fn one() {}\n");
    let (mut ann, mut bob) = (Agent::new(dir.path()), Agent::new(dir.path()));
    let tools = ann.ask("tools/list", &json!({})).to_string();
    assert!(tools.contains("\"query\""), "{tools}");
    let found = context(&mut ann, "one");
    assert_eq!(found["ok"], true, "{found}");
    let id = id_of(&found);
    assert!(!context(&mut bob, "one").to_string().contains("one is slow"));

    let done = ann.call("record_observation", &claim(&id));
    assert_eq!(done["ok"], true, "{done}");
    let seen = context(&mut bob, "one").to_string();
    assert!(seen.contains("one is slow"), "{seen}");
    // A scan by another process shows too.
    assert_eq!(context(&mut bob, "two")["ok"], false);
    scan(
        dir.path(),
        root.path(),
        "pub fn one() {}\npub fn two() {}\n",
    );
    assert_eq!(context(&mut bob, "two")["ok"], true);
}

#[test]
fn a_read_works_next_to_a_server_and_a_write_says_why_not() {
    let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    scan(dir.path(), root.path(), "pub fn one() {}\n");
    let mut ann = Agent::new(dir.path());
    let store = Store::open(dir.path()).unwrap();
    let claim = claim(&id_of(&context(&mut ann, "one")));
    let done = ann.call("record_observation", &claim);
    assert_eq!(done["error"]["code"], "store_contended", "{done}");
    drop(store);
    assert_eq!(ann.call("record_observation", &claim)["ok"], true);
}

#[test]
fn an_agent_without_a_store_hears_how_to_make_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut ann = Agent::new(&dir.path().join("none"));
    for tool in ["inspect_store", "store_freshness", "query"] {
        let said = ann.call(tool, &json!({}));
        assert_eq!(said["error"]["code"], "store_not_found", "{tool}: {said}");
        assert!(said.to_string().contains("eg init"), "{said}");
    }
    assert!(!dir.path().join("none").exists());
}

/// The rows of a query stay those of its first page.
#[test]
fn the_pages_of_a_query_outlive_a_write() {
    let (root, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    scan(
        dir.path(),
        root.path(),
        "pub fn one() {}\npub fn two() {}\n",
    );
    let mut ann = Agent::new(dir.path());
    let text = "MATCH (n:Symbol) RETURN n.name";
    let first = ann.call("query", &json!({ "text": text, "limit": 1 }));
    assert!(first["cursor"].is_string(), "{first}");
    scan(dir.path(), root.path(), "pub fn three() {}\n");
    let next = ann.call("query", &json!({ "cursor": first["cursor"], "limit": 1 }));
    assert_eq!(next["ok"], true, "{next}");
}

/// `eg mcp` answers from a copy of a store that something else fills. A model
/// behind an API then gets the question, and never the code: who fills the store
/// sends that once.
#[cfg(feature = "embeddings")]
#[test]
fn a_question_sends_no_code_to_a_model_behind_an_api() {
    use aletheia_egregore::code_search::Embed;
    use aletheia_egregore::engine::tools::CodeVectors;
    use aletheia_egregore::ir::EmbeddingModel;
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    /// What the API gives for each text.
    struct Flat;
    impl Embed for Flat {
        fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
            Ok(vec![vec![1.0; 8]; texts.len()])
        }
        fn identity(&self) -> EmbeddingModel {
            EmbeddingModel {
                provider: "openai_compatible".to_owned(),
                name: "flat".to_owned(),
                version: "1".to_owned(),
                dim: 8,
                content_hash: "unknown".to_owned(),
            }
        }
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let keep = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                if let Some(given) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = given.trim().parse().unwrap();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            let texts = body["input"].as_array().unwrap();
            let one = |at| json!({ "index": at, "embedding": vec![1.0; 8] });
            let data: Vec<Value> = (0..texts.len()).map(one).collect();
            let texts = texts.iter().map(|text| text.as_str().unwrap().to_owned());
            keep.lock().unwrap().extend(texts);
            let answer = json!({ "data": data }).to_string();
            let length = answer.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n");
            write!(stream.get_mut(), "{head}Connection: close\r\n\r\n{answer}").unwrap();
        }
    });

    let (store, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    scan(store.path(), root.path(), "pub fn first() {}\n");
    {
        let store = Store::open(store.path()).unwrap();
        let vectors = CodeVectors::default();
        vectors.follow(&store, &Flat, |_| true).unwrap();
        store.save().unwrap();
    }
    // Nobody has made a vector for this one.
    scan(
        store.path(),
        root.path(),
        "pub fn first() {}\npub fn second() {}\n",
    );
    let mut agent = Agent::with(store.path(), &[("EGREGORE_EMBED_URL", &url)]);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let answer = loop {
        let answer = agent.call("search_code", &json!({ "query": "the question" }));
        if answer["ok"] == true {
            break answer;
        }
        assert!(std::time::Instant::now() < end, "{answer}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(answer["matches"][0]["name"], "first", "{answer}");
    let seen = seen.lock().unwrap().clone();
    assert!(seen.contains(&"the question".to_owned()), "{seen:?}");
    assert!(!seen.iter().any(|text| text.contains("pub fn")), "{seen:?}");
}
