#![allow(missing_docs)]
#![cfg(feature = "embeddings")]

//! The vectors of a store, from `eg embed` to the drift lanes (ADR
//! `vectors-in-the-store`).
//!
//! A server with the API of `OpenAI` stands in for the model. The vector of a
//! text depends only on its words, so the test knows what is near to what.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use aletheia_egregore::git_command::git;
use serde_json::{Value, json};

/// What a server got: the headers, and each text.
#[derive(Default)]
pub struct Got {
    heads: Vec<String>,
    texts: Vec<String>,
}

/// A model server that lives as long as the test process.
pub struct Server {
    pub url: String,
    got: Arc<Mutex<Got>>,
}

impl Server {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let url = format!("http://{}/v1", listener.local_addr().expect("an address"));
        let got = Arc::new(Mutex::new(Got::default()));
        let keep = Arc::clone(&got);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.expect("a connection"));
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).expect("a header") == 0 || line.trim().is_empty()
                    {
                        break;
                    }
                    if let Some(given) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = given.trim().parse().expect("a length");
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).expect("a body");
                let body: Value = serde_json::from_slice(&body).expect("JSON");
                let width = body["dimensions"].as_u64().unwrap_or(64);
                let texts = body["input"].as_array().expect("texts");
                let texts: Vec<&str> = texts.iter().filter_map(Value::as_str).collect();
                let data: Vec<Value> = texts
                    .iter()
                    .enumerate()
                    .map(|(at, text)| json!({ "index": at, "embedding": vector(text, width) }))
                    .collect();
                {
                    let mut got = keep.lock().expect("the list");
                    got.heads.push(head);
                    got.texts
                        .extend(texts.iter().map(|text| (*text).to_owned()));
                }
                let answer = json!({ "data": data }).to_string();
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .expect("an answer");
            }
        });
        Self { url, got }
    }

    pub fn take_texts(&self) -> Vec<String> {
        std::mem::take(&mut self.got.lock().expect("the list").texts)
    }
}

fn vector(text: &str, width: u64) -> Vec<f64> {
    let mut numbers = vec![0.001; usize::try_from(width).expect("a width")];
    for word in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if word.is_empty() {
            continue;
        }
        let hash = word.bytes().fold(7_u64, |sum, byte| {
            sum.wrapping_mul(31).wrapping_add(u64::from(byte))
        });
        numbers[usize::try_from(hash % width).expect("a place")] += 1.0;
    }
    numbers
}

/// A repository with a history: `total` changes what it does in the second
/// commit, and `steady` only its place.
struct Repo {
    dir: tempfile::TempDir,
    data: tempfile::TempDir,
    shas: Vec<String>,
}

const FIRST: &str = "pub fn total(items: &[u32]) -> u32 {\n    items.iter().sum()\n}\n\n\
pub fn steady(value: u32) -> u32 {\n    value + 1\n}\n\n\
pub fn caller() -> u32 {\n    total(&[1, 2])\n}\n\n\
pub fn outer() -> u32 {\n    caller()\n}\n";

const SECOND: &str = "//! Moved.\n\npub fn total(items: &[u32]) -> u32 {\n    \
let mut connection = Database::connect(\"warehouse\").unwrap();\n    \
connection.execute(DELETE_EVERY_ROW, retries, timeout, credentials);\n    \
connection.commit().unwrap();\n    connection.close();\n    0\n}\n\n\
pub fn steady(value: u32) -> u32 {\n    value + 1\n}\n\n\
pub fn caller() -> u32 {\n    total(&[1, 2])\n}\n\n\
pub fn outer() -> u32 {\n    caller()\n}\n";

impl Repo {
    fn new() -> Self {
        let mut repo = Self {
            dir: tempfile::tempdir().expect("a directory"),
            data: tempfile::tempdir().expect("a directory"),
            shas: Vec::new(),
        };
        repo.git(0, &["init", "-q", "-b", "trunk"]);
        repo.put(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        repo.put("src/lib.rs", FIRST);
        repo.commit(1_700_000_000);
        repo.put("src/lib.rs", SECOND);
        repo.commit(1_700_001_000);
        repo
    }

    fn put(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("a directory");
        std::fs::write(path, text).expect("a file");
    }

    fn git(&self, time: i64, args: &[&str]) -> String {
        let date = format!("@{time} +0000");
        let output = git()
            .arg("-C")
            .arg(self.dir.path())
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(args)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .output()
            .expect("git");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .to_owned()
    }

    fn commit(&mut self, time: i64) {
        self.git(time, &["add", "-A"]);
        self.git(time, &["commit", "-q", "-m", "change"]);
        self.shas.push(self.git(time, &["rev-parse", "HEAD"]));
    }

    fn store(&self) -> PathBuf {
        self.data.path().join("store")
    }

    fn eg(&self, args: &[&str]) -> Output {
        self.eg_at("", args)
    }

    /// `eg` with the address of the model server in the environment.
    fn eg_at(&self, url: &str, args: &[&str]) -> Output {
        let mut eg = assert_cmd::Command::cargo_bin("egregore").expect("eg");
        eg.args(args)
            .env_remove("OPENAI_API_KEY")
            .env("EGREGORE_EMBED_API_KEY", "a-key")
            .env("EGREGORE_EMBED_URL", url)
            // No test may load a model from elsewhere.
            .env("HF_HUB_OFFLINE", "1")
            .env("HF_HOME", self.data.path())
            .output()
            .expect("a run")
    }

    fn init(&self) {
        let (dir, store) = (self.dir.path().to_owned(), self.store());
        ok(&self.eg(&["init", text(&dir), "--data-dir", text(&store)]));
    }

    fn embed(&self, server: &Server, model: &str, more: &[&str]) -> Value {
        let store = self.store();
        let mut args = vec!["embed", "--data-dir", text(&store), "--embed-model", model];
        args.extend(more);
        ok(&self.eg_at(&server.url, &args)).remove(0)
    }

    fn query(&self, url: &str, lane: &[&str]) -> Output {
        let store = self.store();
        let mut args = vec!["query"];
        args.extend(lane);
        args.extend(["--data-dir", text(&store)]);
        self.eg_at(url, &args)
    }
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a path in UTF-8")
}

/// The JSON of each line of a run that worked.
fn ok(output: &Output) -> Vec<Value> {
    assert!(output.status.success(), "{output:?}");
    lines(output)
}

fn lines(output: &Output) -> Vec<Value> {
    let text = String::from_utf8(output.stdout.clone()).expect("text");
    if let Ok(whole) = serde_json::from_str(&text) {
        return vec![whole];
    }
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("JSON: {line}")))
        .collect()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_temporal_index_of_the_store_answers_the_drift_lanes() {
    let (server, repo) = (Server::new(), Repo::new());
    repo.init();

    // Without vectors, each lane says so, and how to get them.
    let none = repo.query("", &["drift"]);
    assert_eq!(none.status.code(), Some(2));
    assert!(stderr(&none).contains("no_vectors"), "{none:?}");
    assert!(stderr(&none).contains("eg embed"), "{none:?}");
    let none = repo.query("", &["drift-reach"]);
    assert_eq!(none.status.code(), Some(2));
    assert_eq!(lines(&none)[0]["error"]["code"], "no_vectors");

    let report = repo.embed(&server, "openai:words", &[]);
    assert_eq!(report["embedding_model"]["provider"], "openai_compatible");
    assert_eq!(report["embedding_model"]["dim"], 64);
    assert_eq!(report["swapped"], false);
    assert!(
        server.got.lock().unwrap().heads[0].contains("Authorization: Bearer a-key"),
        "the key of this server"
    );

    // The model is not asked again: the store has each vector.
    server.take_texts();
    let drift = ok(&repo.query("", &["drift"]));
    assert_eq!(drift.len(), 1, "only `total` changed: {drift:?}");
    let drift = &drift[0];
    assert_eq!(drift["name"], "total");
    assert_eq!(drift["before_commit"], repo.shas[0]);
    assert_eq!(drift["after_commit"], repo.shas[1]);
    assert_eq!(drift["embedding_model_name"], "words");
    assert_eq!(drift["repo_relative_path"], "src/lib.rs");
    assert_eq!(drift["span"]["start_line"], 3);
    assert_eq!(drift["repository"], drift["repository"].as_str().unwrap());
    assert!(drift["score"].as_f64().unwrap() >= 0.2, "{drift}");
    assert!(server.take_texts().is_empty());

    // A threshold that nothing reaches is another answer than no vectors.
    let none = repo.query("", &["drift", "--threshold", "1.0"]);
    assert_eq!(none.status.code(), Some(2));
    assert!(stderr(&none).contains("no match found"), "{none:?}");

    let reach = ok(&repo.query("", &["drift-reach"])).remove(0);
    assert_eq!(reach["rows"][0]["name"], "total", "{reach}");
    assert_eq!(reach["rows"][0]["transitive_caller_count"], 2);
    assert_eq!(reach["rows"][0]["drift_record_ids"][0], drift["record_id"]);

    let context = ok(&repo.query("", &["context", "total"])).remove(0);
    let history = context["drift_history"].as_array().expect("a history");
    assert_eq!(history.len(), 1, "{context}");
    assert_eq!(history[0]["record_id"], drift["record_id"]);
    let context = ok(&repo.query("", &["context", "steady"])).remove(0);
    assert_eq!(context["drift_history"], json!([]));

    // The lanes about a range and about one symbol have a place for it too.
    let range = ["deltas", &repo.shas[0][..], &repo.shas[1]];
    let deltas = ok(&repo.query("", &range)).remove(0);
    let rows = &deltas["semantic_drift"]["rows"];
    assert_eq!(rows[0]["record_id"], drift["record_id"], "{deltas}");
    let life = ok(&repo.query("", &["lifeline", "total"]));
    let life = serde_json::to_string(&life).expect("JSON");
    assert!(
        life.contains(drift["record_id"].as_str().unwrap()),
        "{life}"
    );
}

#[test]
fn another_model_takes_the_place_of_the_first() {
    let (server, repo) = (Server::new(), Repo::new());
    repo.init();
    repo.embed(&server, "openai:words", &[]);
    let count = server.take_texts().len();
    assert!(count > 0);

    // The same model again has nothing to do.
    let again = repo.embed(&server, "openai:words", &[]);
    assert_eq!(
        (&again["texts_embedded"], &again["versions_written"]),
        (&json!(0), &json!(0)),
        "{again}"
    );

    server.take_texts();
    let ask = ["semantic", "database connection execute commit"];
    let first = ok(&repo.query(&server.url, &ask));
    // `{"confidence": ..}` comes with the rows.
    let row = first.iter().find(|line| line["name"].is_string());
    assert_eq!(row.expect("a row")["name"], "total", "{first:?}");
    assert_eq!(row.expect("a row")["confidence_band"], "uncalibrated");
    let sent = server.take_texts();
    assert!(
        sent.iter().all(|text| text == ask[1]),
        "only the question goes to the server: {sent:?}"
    );

    // Another width, and then a model with the same width as the first.
    for (model, more, width) in [
        ("openai:words", &["--embed-dimensions", "32"][..], 32),
        ("openai:other", &[][..], 64),
    ] {
        server.take_texts();
        let report = repo.embed(&server, model, more);
        assert_eq!(report["swapped"], true, "{report}");
        assert_eq!(report["embedding_model"]["dim"], width);
        assert!(server.take_texts().len() >= count, "every text again");
        let drift = ok(&repo.query("", &["drift"]));
        assert_eq!(drift.len(), 1, "{drift:?}");
        assert_eq!(drift[0]["embedding_model_dim"], width);
        let rows = ok(&repo.query(&server.url, &ask));
        let row = rows.iter().find(|line| line["name"].is_string());
        assert_eq!(row.expect("a row")["name"], "total", "{rows:?}");
    }

    // A question cannot go to a model that did not make the vectors.
    let wrong = repo.query(
        &server.url,
        &["semantic", "x", "--embed-model", "openai:words"],
    );
    assert!(!wrong.status.success(), "{wrong:?}");
}

#[test]
fn a_refresh_keeps_the_vectors_up_to_date() {
    let (server, mut repo) = (Server::new(), Repo::new());
    repo.init();
    let (dir, store) = (repo.dir.path().to_owned(), repo.store());
    let refresh = [
        "refresh",
        text(&dir),
        "--data-dir",
        text(&store),
        "--format",
        "json",
    ];
    let report = ok(&repo.eg(&refresh)).remove(0);
    assert_eq!(report["embed_status"], "not_requested", "{report}");

    repo.embed(&server, "openai:words", &[]);
    server.take_texts();
    repo.put("src/lib.rs", FIRST);
    repo.commit(1_700_002_000);
    repo.put("src/new.rs", "pub fn brand_new_thing() {}\n");
    repo.commit(1_700_003_000);
    let report = ok(&repo.eg_at(&server.url, &refresh)).remove(0);
    assert_eq!(report["embed_status"], "current", "{report}");
    let sent = server.take_texts();
    assert!(
        sent.iter().any(|text| text.contains("brand_new_thing")),
        "{sent:?}"
    );
    // `total` is as it was first, and the store knows that vector.
    assert!(!sent.iter().any(|text| text.contains("steady")), "{sent:?}");

    let drift = ok(&repo.query("", &["drift"]));
    let pairs: Vec<(&Value, &Value)> = drift
        .iter()
        .map(|row| (&row["before_commit"], &row["after_commit"]))
        .collect();
    assert_eq!(pairs.len(), 2, "there and back: {drift:?}");
    assert!(pairs.contains(&(&json!(repo.shas[1]), &json!(repo.shas[2]))));

    // A server that is away leaves the code right and says so.
    repo.put("src/later.rs", "pub fn later() {}\n");
    repo.commit(1_700_004_000);
    let report = repo.eg_at("http://127.0.0.1:9/v1", &refresh);
    assert_eq!(ok(&report)[0]["embed_status"], "failed");
    assert!(stderr(&report).contains("eg embed"), "{report:?}");
}

#[test]
fn a_hosted_model_needs_a_choice_and_a_key() {
    let repo = Repo::new();
    repo.init();
    let store = repo.store();
    let args = |model| ["embed", "--data-dir", text(&store), "--embed-model", model];
    let no_key = repo.eg(&args("openai:text-embedding-3-small"));
    assert!(!no_key.status.success());
    assert!(stderr(&no_key).contains("OPENAI_API_KEY"), "{no_key:?}");
    let far = repo.eg_at("http://example.com/v1", &args("openai:words"));
    assert!(!far.status.success());
    assert!(stderr(&far).contains("https"), "{far:?}");
    // Nothing was written.
    let none = repo.query("", &["drift"]);
    assert!(stderr(&none).contains("no_vectors"), "{none:?}");
}

#[test]
fn a_question_sends_no_record_to_a_server() {
    let (server, mut repo) = (Server::new(), Repo::new());
    repo.put(
        "tests/total.rs",
        "#[test]\nfn adds_up() {\n    demo::total(&[1]);\n}\n",
    );
    repo.commit(1_700_002_000);
    repo.init();
    let store = repo.store();
    let target = format!("codegraph:v12:{}", "0".repeat(64));
    for (key, claim) in [
        ("one", "The retry limit is three."),
        ("two", "The retry limit is 3."),
    ] {
        let out = repo.data.path().join(key);
        let wrote = repo.eg(&[
            "write",
            "observation",
            "--agent-id",
            "ada",
            "--session-id",
            "s-1",
            "--observed-at",
            "2026-06-20T10:00:00Z",
            "--confidence",
            "0.8",
            "--source-handle",
            "session:s-1",
            "--evidence-target",
            &target,
            "--text",
            claim,
            "--out",
            text(&out),
        ]);
        assert!(wrote.status.success(), "{wrote:?}");
        let taken = repo.eg(&[
            "ingest",
            text(&out),
            "--adapter",
            "embedded",
            "--data-dir",
            text(&store),
        ]);
        assert!(taken.status.success(), "{taken:?}");
    }
    repo.embed(&server, "openai:words", &[]);

    // The collapse of near claims uses the vectors that the store has.
    server.take_texts();
    let ask = "what is the retry limit";
    let memory = [
        "semantic-memory",
        ask,
        "--collapse",
        "--collapse-mode",
        "embedding-cosine",
    ];
    let rows = repo.query(&server.url, &memory);
    assert!(rows.status.success(), "{rows:?}");
    assert!(
        String::from_utf8_lossy(&rows.stdout).contains("embedding-cosine"),
        "{rows:?}"
    );
    assert_eq!(server.take_texts(), [ask]);

    // A test has no vector, and neither has code that came after the last run.
    repo.put("src/later.rs", "pub fn later() {}\n");
    repo.commit(1_700_003_000);
    let dir = repo.dir.path().to_owned();
    let refresh = ["refresh", text(&dir), "--data-dir", text(&store)];
    let report = repo.eg_at("http://127.0.0.1:9/v1", &refresh);
    assert!(report.status.success(), "{report:?}");
    for name in ["adds_up", "later::later"] {
        let none = repo.query(&server.url, &["similar", name]);
        assert_eq!(none.status.code(), Some(1), "{name}: {none:?}");
        assert_eq!(lines(&none)[0]["error"]["code"], "anchor_not_embedded");
    }
    // The vector of the anchor is the question, so nothing goes out here either.
    ok(&repo.query("", &["similar", "total"]));
    assert!(server.take_texts().is_empty());
}
