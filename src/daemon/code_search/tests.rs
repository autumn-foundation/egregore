//! The worker and the verb over a real store, with a model that counts words.

use std::sync::{atomic::AtomicBool, atomic::Ordering, mpsc};

use super::*;
use crate::{
    adapters::ingest_records,
    daemon::{WriteCommand, handle_query, handle_status, tests as daemon_tests},
    history_delta::DeltaEncoder,
    ir::EmbeddingModel,
};

/// Texts with the same words get close vectors.
#[derive(Default)]
struct Words {
    /// While true, `embed` waits.
    held: AtomicBool,
    /// An `embed` waits now.
    waits: AtomicBool,
    broken: AtomicBool,
}

impl Embed for Words {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        while self.held.load(Ordering::SeqCst) {
            self.waits.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(1));
        }
        if self.broken.load(Ordering::SeqCst) {
            return Err("out of words".to_owned());
        }
        let vector = |text: &&str| {
            let mut vector = vec![0.01_f32; 256];
            for word in text
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| !word.is_empty())
            {
                vector[usize::from(blake3::hash(word.as_bytes()).as_bytes()[0])] += 1.0;
            }
            vector
        };
        Ok(texts.iter().map(vector).collect())
    }

    fn identity(&self) -> EmbeddingModel {
        EmbeddingModel {
            provider: "test".to_owned(),
            name: "words".to_owned(),
            version: "1".to_owned(),
            dim: 256,
            content_hash: "none".to_owned(),
        }
    }
}

struct Daemon {
    state: ServerState,
    search: Arc<CodeSearch>,
    model: Arc<Words>,
    running: Option<Running>,
    _dir: tempfile::TempDir,
    _write_rx: mpsc::Receiver<WriteCommand>,
}

impl Daemon {
    /// A daemon over a store that already holds `records`. Its worker does not
    /// run yet.
    fn over(records: &[Value]) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let (mut state, _, write_rx) =
            daemon_tests::build_pressure_test_state(dir.path(), 1).expect("state");
        let model = Arc::new(Words::default());
        let loaded = Arc::clone(&model);
        let search = Arc::new(CodeSearch::new(Box::new(move || {
            Ok(Arc::clone(&loaded) as Arc<dyn Embed>)
        })));
        state.code_search = Some(Arc::clone(&search));
        let daemon = Self {
            state,
            search,
            model,
            running: None,
            _dir: dir,
            _write_rx: write_rx,
        };
        daemon.store(&parsed(records));
        daemon
    }

    fn started(records: &[Value]) -> Self {
        let mut daemon = Self::over(records);
        daemon.start();
        daemon.settle();
        daemon
    }

    fn start(&mut self) {
        self.running = Some(Running::start(&self.search, &self.state.sink).expect("starts"));
    }

    fn store(&self, records: &[GraphRecord]) {
        let mut sink = self.state.sink.write().expect("the store");
        let report = ingest_records(records, &mut *sink);
        drop(sink);
        assert_eq!(report.failed, 0, "{report:?}");
    }

    /// A write as the write worker does it.
    fn write(&self, records: &[Value]) {
        let records = parsed(records);
        self.store(&records);
        self.search.wrote(&records);
    }

    fn wait_for(&self, what: impl Fn(&Progress) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !what(&self.search.progress()) {
            assert!(Instant::now() < deadline, "{:?}", self.search.progress());
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits until every write so far has its vectors.
    fn settle(&self) {
        self.wait_for(|progress| progress.state == "ready" && progress.waiting == 0);
    }

    fn ask(&self, params: &Value) -> Value {
        let request = daemon_tests::capability_request(
            "POST",
            "/v1/query",
            &json!({ "request_id": "r", "verb": "code_search", "params": params }),
        );
        handle_query(&request, &self.state).body
    }

    fn names(&self, query: &str) -> Vec<String> {
        let answer = self.ask(&json!({ "query": query }));
        assert_eq!(answer["ok"], true, "{answer}");
        names_of(&answer)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.model.held.store(false, Ordering::SeqCst);
        if let Some(running) = self.running.take() {
            running.stop();
        }
    }
}

fn names_of(answer: &Value) -> Vec<String> {
    let rows = answer["result"]["records"].as_array().expect("rows");
    rows.iter()
        .map(|row| row["name"].as_str().expect("a name").to_owned())
        .collect()
}

fn parsed(records: &[Value]) -> Vec<GraphRecord> {
    records
        .iter()
        .map(|record| serde_json::from_value(record.clone()).expect("a record"))
        .collect()
}

fn id(name: &str) -> String {
    format!("codegraph:v1:{}", blake3::hash(name.as_bytes()).to_hex())
}

fn symbol(name: &str, body: &str) -> Value {
    json!({
        "record_type": "node", "id": id(name), "kind": "Symbol", "schema_version": 1,
        "name": name, "symbol_kind": "function", "role": "production",
        "repo_relative_path": "src/lib.rs",
        "span": { "start_byte": 0, "end_byte": 9, "start_line": 3, "end_line": 5 },
        "summary": format!("Function {name}\nSource:\n{body}"),
    })
}

fn node(name: &str, kind: &str) -> Value {
    json!({
        "record_type": "node", "id": id(name), "kind": kind, "schema_version": 1,
        "name": name, "summary": name,
    })
}

fn edge(label: &str, source: &str, target: &str) -> Value {
    json!({
        "record_type": "edge", "id": id(&format!("{label} {source} {target}")),
        "schema_version": 1, "label": label, "source": id(source), "target": id(target),
        "summary": label,
    })
}

fn tombstone(name: &str) -> Value {
    json!({
        "record_type": "tombstone", "id": id(&format!("deleted {name}")),
        "schema_version": 1, "deleted_id": id(name), "deleted_kind": "node",
        "summary": "deleted",
    })
}

#[test]
fn symbols_that_were_stored_before_the_start_are_found() {
    let mut helper = symbol("check_retry", "wait and retry the network request");
    helper["role"] = json!("test");
    let daemon = Daemon::started(&[
        symbol("send", "wait and retry the network request"),
        symbol("parse", "read tokens of the source file"),
        node("src/lib.rs", "File"),
        helper,
    ]);
    let answer = daemon.ask(&json!({ "query": "retry a network request", "limit": 1 }));
    let result = &answer["result"];
    assert_eq!(names_of(&answer), ["send"], "{answer}");
    let row = &result["records"][0];
    assert_eq!(row["record_id"], id("send"));
    assert_eq!(row["repo_relative_path"], "src/lib.rs");
    assert_eq!(row["span"]["start_line"], 3);
    assert_eq!(result["coverage"]["state"], "ready");
    assert_eq!(result["coverage"]["symbols"], 2, "no file and no test");
    assert_eq!(result["embedding_provenance"]["model_match"], true);
    assert_eq!(result["confidence"]["total_candidates"], 2);
    assert_eq!(result["confidence"]["best_score"], row["score"]);
    let status = handle_status(&daemon.state).body;
    assert_eq!(status["code_search"]["symbols"], 2, "{status}");
}

#[test]
fn a_pass_goes_over_every_batch() {
    let count = RECORDS_PER_READ * 2;
    let records: Vec<Value> = (0..count)
        .map(|number| symbol(&format!("f{number}"), &format!("body{number}")))
        .collect();
    let daemon = Daemon::started(&records);
    assert_eq!(daemon.search.progress().symbols, count);
}

#[test]
fn a_write_after_the_pass_is_found_with_its_last_text() {
    let daemon = Daemon::started(&[symbol("old", "alpha beta")]);
    daemon.write(&[symbol("new", "gamma delta")]);
    daemon.settle();
    assert_eq!(daemon.names("gamma delta")[0], "new");
    daemon.write(&[symbol("old", "gamma delta epsilon"), symbol("new", "zeta")]);
    daemon.settle();
    assert_eq!(daemon.names("gamma delta epsilon")[0], "old");
    assert_eq!(daemon.search.progress().symbols, 2);
    // It became a constant, which has no vector.
    let mut constant = symbol("old", "gamma delta epsilon");
    constant["symbol_kind"] = json!("const");
    daemon.write(&[constant]);
    daemon.settle();
    assert_eq!(daemon.names("gamma"), ["new"]);
}

#[test]
fn a_deleted_symbol_is_no_row_and_the_next_ones_take_its_place() {
    let mut records: Vec<Value> = (0..60)
        .map(|number| symbol(&format!("gone{number}"), "one two three"))
        .collect();
    records.push(symbol("live", "one two four"));
    let daemon = Daemon::started(&records);
    let tombstones: Vec<Value> = (0..60).map(|n| tombstone(&format!("gone{n}"))).collect();
    daemon.write(&tombstones);
    daemon.settle();
    let answer = daemon.ask(&json!({ "query": "one two three", "limit": 1 }));
    assert_eq!(names_of(&answer), ["live"], "{answer}");
    assert_eq!(answer["result"]["coverage"]["ranked"], 61);
    daemon.write(&[symbol("gone7", "one two three")]);
    daemon.settle();
    assert_eq!(daemon.names("one two three"), ["gone7", "live"]);
}

/// A history store says only in its commits what a later commit removed.
#[test]
fn a_symbol_that_a_later_commit_removed_is_no_row() {
    let sha = |commit: usize| format!("{:040x}", commit + 0xabc);
    let at = |mut record: Value, commit: usize| {
        let time = format!("2026-01-0{}T00:00:00Z", commit + 1);
        let parents = if commit == 0 {
            vec![]
        } else {
            vec![sha(commit - 1)]
        };
        record["temporal"] = json!({
            "valid_time": time, "observed_at": time,
            "git_commit": sha(commit), "git_parent_commits": parents,
        });
        record
    };
    let mut repository = node("repo", "Repository");
    repository["source_snapshot"] = json!({
        "head": { "state": "commit", "sha": sha(1) }, "dirty": false,
        "repository_id": id("repo"), "scanned_at": "2026-01-09T00:00:00Z",
    });
    let mut stored = parsed(&[repository]);
    let mut chain = DeltaEncoder::new();
    for (commit, names) in [&["kept", "removed"][..], &["kept"]]
        .into_iter()
        .enumerate()
    {
        let name = format!("commit{commit}");
        let mut head = node(&name, "Commit");
        head["name"] = json!(sha(commit));
        let mut batch = vec![
            at(head, commit),
            at(edge("CONTAINS", "repo", &name), commit),
        ];
        if commit > 0 {
            batch.push(at(edge("PARENT_OF", "commit0", &name), commit));
        }
        let mut file = node("src/lib.rs", "File");
        file["repo_relative_path"] = json!("src/lib.rs");
        batch.push(at(file, commit));
        batch.push(at(edge("CONTAINS", "repo", "src/lib.rs"), commit));
        for name in names {
            batch.push(at(symbol(name, "alpha beta gamma"), commit));
            batch.push(at(edge("DEFINES", "src/lib.rs", name), commit));
        }
        stored.extend(chain.encode_commit(&sha(commit), parsed(&batch)));
    }
    let mut daemon = Daemon::over(&[]);
    daemon.store(&stored);
    daemon.start();
    daemon.settle();
    let answer = daemon.ask(&json!({ "query": "alpha beta gamma" }));
    assert_eq!(names_of(&answer), ["kept"], "{answer}");
    assert_eq!(answer["result"]["records"][0]["repository_id"], id("repo"));

    // A refresh writes the current state, with no commit.
    let score = |daemon: &Daemon| {
        let answer = daemon.ask(&json!({ "query": "delta epsilon" }));
        answer["result"]["records"][0]["score"]
            .as_f64()
            .expect("a row")
    };
    let before = score(&daemon);
    daemon.write(&[symbol("kept", "delta epsilon")]);
    daemon.settle();
    assert!(score(&daemon) > before + 0.2, "the new body has the vector");
    let mut constant = symbol("kept", "delta epsilon");
    constant["symbol_kind"] = json!("const");
    daemon.write(&[constant]);
    daemon.settle();
    assert!(daemon.names("delta epsilon").is_empty());
}

#[test]
fn a_question_can_name_one_repository() {
    let mut records = Vec::new();
    for repo in ["left", "right"] {
        let (file, name) = (format!("{repo}/lib.rs"), format!("{repo}_send"));
        let mut stored = node(&file, "File");
        stored["repo_relative_path"] = json!(file);
        records.extend([
            node(repo, "Repository"),
            stored,
            symbol(&name, "send the packet"),
            edge("CONTAINS", repo, &file),
            edge("DEFINES", &file, &name),
        ]);
    }
    let daemon = Daemon::started(&records);
    assert_eq!(daemon.names("send packet").len(), 2);
    let answer = daemon.ask(&json!({ "query": "send packet", "repo": id("right") }));
    assert_eq!(names_of(&answer), ["right_send"], "{answer}");
    let unknown = daemon.ask(&json!({ "query": "send packet", "repo": "middle" }));
    assert_eq!(unknown["error"]["code"], "unknown_repository_selector");
}

#[test]
fn a_slow_model_blocks_no_read_and_no_write() {
    let mut daemon = Daemon::over(&[symbol("first", "alpha")]);
    daemon.model.held.store(true, Ordering::SeqCst);
    daemon.start();
    let building = daemon.ask(&json!({ "query": "alpha" }));
    assert_eq!(building["error"]["code"], "semantic_index_building");
    assert!(building["error"]["retry_after_ms"].is_u64(), "{building}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !daemon.model.waits.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the model was never asked");
        thread::sleep(Duration::from_millis(1));
    }
    // The worker sits in the model now, and the store stays free.
    for number in 0..50 {
        daemon.write(&[symbol(&format!("later{number}"), "alpha")]);
        assert!(daemon.state.sink.try_write().is_ok(), "nobody holds it");
    }
    assert_eq!(daemon.search.progress().waiting, 50);
    daemon.model.held.store(false, Ordering::SeqCst);
    daemon.wait_for(|progress| progress.state == "ready" && progress.symbols == 51);
}

#[test]
fn a_model_that_fails_is_named_and_what_it_missed_waits() {
    let mut daemon = Daemon::over(&[symbol("first", "alpha")]);
    daemon.model.broken.store(true, Ordering::SeqCst);
    daemon.start();
    daemon.wait_for(|progress| progress.state == "unavailable");
    let answer = daemon.ask(&json!({ "query": "alpha" }));
    assert_eq!(answer["error"]["code"], "embedding_model_unavailable");
    let message = answer["error"]["message"].as_str().expect("a message");
    assert!(message.contains("out of words"), "{message}");
    daemon.write(&[symbol("second", "beta")]);
    assert_eq!(daemon.search.progress().waiting, 1);
    // The stop does not wait for the next try.
    let before = Instant::now();
    daemon.running.take().expect("runs").stop();
    assert!(before.elapsed() < STOP_WAIT);
}

#[test]
fn what_cannot_be_answered_has_its_own_code() {
    let mut daemon = Daemon::started(&[]);
    let code = |params: Value| daemon.ask(&params)["error"]["code"].clone();
    assert_eq!(code(json!({})), "missing_field");
    assert_eq!(code(json!({ "query": "  " })), "missing_field");
    assert_eq!(code(json!({ "query": "a", "limit": -1 })), "bad_request");
    // A store with no code is an empty answer, not a missing index.
    let empty = daemon.ask(&json!({ "query": "a" }));
    assert_eq!(empty["ok"], true, "{empty}");
    assert_eq!(empty["result"]["records"], json!([]));
    assert!(empty["result"].get("confidence").is_none());
    daemon.state.code_search = None;
    let off = daemon.ask(&json!({ "query": "a" }));
    assert_eq!(off["error"]["code"], "missing_semantic_index");
    assert_eq!(
        handle_status(&daemon.state).body["code_search"],
        Value::Null
    );
}

#[test]
fn an_idle_model_leaves_the_memory_and_comes_back() {
    let before = Instant::now();
    let daemon = Daemon::started(&[symbol("first", "alpha")]);
    let loaded = || daemon.search.model.lock().expect("the model").is_some();
    assert!(loaded());
    daemon.search.release_idle(before);
    assert!(loaded(), "used since the cutoff");
    daemon.search.release_idle(Instant::now());
    assert!(!loaded());
    assert_eq!(daemon.names("alpha"), ["first"]);
}
