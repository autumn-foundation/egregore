//! `eg refresh` makes a new store say what the repository says.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::records::read;
use aletheia_egregore::engine::store::{Batch, Store, ValidTime};
use aletheia_egregore::engine::tools::{Sightings, symbol_context};
use aletheia_egregore::graph_index::Selector;
use aletheia_egregore::ir::GraphRecord;
use serde_json::{Value, json};

use super::lanes::commit_as;

/// A repository with one commit, and an empty new store.
struct Work {
    root: tempfile::TempDir,
    store: tempfile::TempDir,
}

fn save(root: &Path, seconds: i64) {
    commit_as(root, "ann", seconds, &["add", "-A"]);
    commit_as(root, "ann", seconds, &["commit", "-q", "-m", "more"]);
}

impl Work {
    fn new() -> Self {
        let work = Self {
            root: tempfile::tempdir().unwrap(),
            store: tempfile::tempdir().unwrap(),
        };
        drop(Store::open(work.store.path()).unwrap());
        commit_as(work.root.path(), "ann", 100, &["init", "-q", "-b", "trunk"]);
        work.put("one.rs", "pub fn one() -> u8 { 1 }\n");
        work.put("two.rs", "pub fn two() -> u8 { crate::one::one() }\n");
        save(work.root.path(), 100);
        work
    }

    fn put(&self, name: &str, text: &str) {
        std::fs::write(self.root.path().join(name), text).unwrap();
    }

    fn head(&self) -> String {
        let mut command = Command::new("git");
        command.current_dir(self.root.path());
        let output = command.args(["rev-parse", "HEAD"]).output().unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn run(&self, words: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_eg"));
        // The project file of this repository does not count.
        command.current_dir(self.root.path()).args(words);
        command.arg("--data-dir").arg(self.store.path());
        command.output().unwrap()
    }

    #[track_caller]
    fn refresh(&self, more: &[&str]) -> Value {
        let root = self.root.path().to_str().unwrap();
        let output = self.run(&[&["refresh", root, "--format", "json"], more].concat());
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn has(&self, symbol: &str) -> bool {
        let output = self.run(&["query", "symbol", symbol]);
        let said = String::from_utf8(output.stdout).unwrap();
        output.status.success() && !said.contains("\"deleted\"")
    }

    /// The store has the live code that a new store of this tree has.
    #[track_caller]
    fn is_as_new(&self) {
        let new = tempfile::tempdir().unwrap();
        let store = Store::open(new.path()).unwrap();
        let mut extractor = Extractor::new(&store, Repository::of(self.root.path(), None));
        extractor.scan(self.root.path(), ValidTime::now()).unwrap();
        store.save().unwrap();
        drop(store);
        let ask = |store: &Path| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_eg"));
            command.args(["query", "symbols", "*", "--data-dir"]);
            let output = command.arg(store).output().unwrap();
            let said = String::from_utf8(output.stdout).unwrap();
            let rows = said.lines().filter_map(|line| {
                let mut row: Value = serde_json::from_str(line).unwrap();
                if row["status"] == "deleted" {
                    return None;
                }
                // A new store of a tree has no commits.
                row.as_object_mut().unwrap().remove("git_commit");
                row["corpus_disclaimer"].take();
                Some(row.to_string())
            });
            rows.collect::<Vec<_>>()
        };
        let (here, there) = (ask(self.store.path()), ask(new.path()));
        assert!(!here.is_empty());
        assert_eq!(here, there);
    }
}

#[test]
fn a_refresh_writes_what_changed() {
    let work = Work::new();
    let first = work.refresh(&[]);
    assert_eq!(first["rebuilt_files"], json!(["one.rs", "two.rs"]));
    assert_eq!(first["history"]["status"], "bootstrapped");
    assert_eq!(first["freshness_after_refresh"], "fresh");
    work.is_as_new();

    let again = work.refresh(&[]);
    assert_eq!(again["rebuilt_count"], 0, "{again}");
    assert_eq!(again["reused_count"], 2, "{again}");
    assert_eq!(again["ingest_attempted"], 0, "{again}");
    assert_eq!(again["history"]["status"], "current");

    // An edit that no commit has.
    work.put("one.rs", "pub fn one() -> u8 { 1 }\npub fn three() {}\n");
    let edited = work.refresh(&[]);
    assert_eq!(edited["rebuilt_files"], json!(["one.rs"]));
    assert_eq!(edited["freshness_after_refresh"], "stale_dirty");
    assert!(work.has("three"));
    work.is_as_new();

    // The edit goes away, and the commit is what counts again.
    work.put("one.rs", "pub fn one() -> u8 { 1 }\n");
    let back = work.refresh(&[]);
    assert_eq!(back["rebuilt_files"], json!(["one.rs"]));
    assert_eq!(back["freshness_after_refresh"], "fresh");
    assert!(!work.has("three"));
    work.is_as_new();

    // Two commits, and one of them deletes a file.
    work.put("four.rs", "pub fn four() {}\n");
    save(work.root.path(), 200);
    std::fs::remove_file(work.root.path().join("two.rs")).unwrap();
    save(work.root.path(), 300);
    let ahead = work.refresh(&[]);
    assert_eq!(ahead["tombstoned_files"], json!(["two.rs"]));
    assert_eq!(ahead["rebuilt_files"], json!(["four.rs"]));
    assert_eq!(ahead["history"]["status"], "advanced");
    assert_eq!(ahead["history"]["processed_commits"], 2);
    work.is_as_new();
}

#[test]
fn a_refresh_without_history_writes_the_working_tree_only() {
    let work = Work::new();
    let done = work.refresh(&["--no-history"]);
    assert_eq!(done["rebuilt_count"], 2);
    assert_eq!(done["history"]["status"], "not_requested");
    assert_eq!(done["freshness_after_refresh"], "fresh");
    work.is_as_new();
    let commits = work.run(&["query", "churn"]);
    assert!(
        !String::from_utf8(commits.stdout)
            .unwrap()
            .contains("one.rs")
    );
}

#[test]
fn a_refresh_reads_commits_and_edits_at_once() {
    let work = Work::new();
    work.refresh(&[]);
    work.put("four.rs", "pub fn four() {}\n");
    save(work.root.path(), 200);
    work.put("one.rs", "pub fn one() -> u8 { 5 }\n");
    let done = work.refresh(&[]);
    assert_eq!(done["freshness_after_refresh"], "stale_dirty", "{done}");
    assert_eq!(done["rebuilt_files"], json!(["four.rs", "one.rs"]));
    assert_eq!(done["history"]["processed_commits"], 1);
    assert_eq!(done["freshness_after_refresh"], "stale_dirty");
    work.is_as_new();
}

#[test]
fn a_refresh_keeps_no_raw_literals() {
    let work = Work::new();
    let root = work.root.path().to_str().unwrap();
    let output = work.run(&["refresh", root, "--raw-literals"]);
    assert!(!output.status.success());
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("raw literals"), "{said}");
}

#[test]
fn a_forgotten_repository_comes_back_with_a_refresh() {
    let work = Work::new();
    work.refresh(&[]);
    let forget = ["forget-repo", "--reason", "by mistake", "--confirm"];
    let name = eg_name(&work);
    let output = work.run(&[&forget[..], &[&name]].concat());
    assert!(output.status.success(), "{output:?}");
    assert!(!work.has("one"));
    let back = work.refresh(&[]);
    assert_eq!(back["rebuilt_files"], json!(["one.rs", "two.rs"]));
    assert_eq!(back["history"]["status"], "bootstrapped");
    assert!(work.has("one") && work.has("two"));
    work.is_as_new();
    // The next one finds nothing new.
    assert_eq!(work.refresh(&[])["ingest_attempted"], 0);
    let churn = work.run(&["query", "churn"]);
    assert!(String::from_utf8(churn.stdout).unwrap().contains("one.rs"));
}

/// The record ID of the one repository.
fn eg_name(work: &Work) -> String {
    let output = work.run(&["inspect"]);
    let said: Value = serde_json::from_slice(&output.stdout).unwrap();
    said["repositories"][0]["id"].as_str().unwrap().to_owned()
}

/// The freshness of a store is about its source files. A scan reads more.
#[test]
fn a_refresh_reads_a_changed_manifest() {
    let work = Work::new();
    let manifest = |version: &str| {
        let package = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n";
        let text = format!("{package}\n[dependencies]\nserde = \"{version}\"\n");
        work.put("Cargo.toml", &text);
    };
    manifest("1");
    save(work.root.path(), 300);
    work.refresh(&[]);
    let versions = |wanted: &str| {
        let output = work.run(&["query", "manifest-deps", "--name", "serde"]);
        assert!(output.status.success(), "{output:?}");
        let said = String::from_utf8(output.stdout).unwrap();
        assert!(said.contains(&format!("\"{wanted}\"")), "{wanted}: {said}");
    };
    versions("1");
    manifest("2");
    work.refresh(&[]);
    versions("2");
    // The edit goes, and the tree is that of the commit again.
    manifest("1");
    work.refresh(&[]);
    versions("1");
    assert_eq!(work.refresh(&[])["ingest_attempted"], 0);
}

/// A commit reads only what it changed, so a file can keep what an older `eg`
/// read. The store says so.
#[test]
fn the_store_says_which_eg_read_a_file() {
    let work = Work::new();
    work.refresh(&[]);
    let ask = || {
        let output = work.run(&["query", "producer-drift"]);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let said = ask();
    let said = &said["counts"];
    assert_eq!(said["drifted"], 0, "{said}");
    assert!(said["current"].as_u64() > Some(6), "{said}");

    // The store as an older grammar left it.
    let store = Store::open(work.store.path()).unwrap();
    let file = Repository::of(work.root.path(), None).file("one.rs");
    let mut properties = store
        .get(&file)
        .unwrap()
        .unwrap()
        .live()
        .unwrap()
        .properties;
    let old = "egregore 0.0.9\ntree_sitter 0.1.0";
    properties.insert("reader", old.into());
    let mut batch = Batch::new(ValidTime::now());
    batch.put(file, properties).unwrap();
    store.apply(&batch).unwrap();
    store.save().unwrap();
    drop(store);
    let said = ask();
    let counts = &said["counts"];
    assert!(counts["drifted"].as_u64() > Some(2), "{said}");
    assert!(counts["current"].as_u64() > Some(2), "{said}");
    assert!(said.to_string().contains("0.0.9"), "{said}");

    // Another commit of the file reads it again.
    work.put("one.rs", "pub fn one() -> u8 { 2 }\n");
    save(work.root.path(), 300);
    work.refresh(&[]);
    assert_eq!(ask()["counts"]["drifted"], 0);
}

/// `--tx-as-of` is about what the store knew, and not about what was true.
#[test]
fn a_question_about_what_the_store_knew_gets_that() {
    let work = Work::new();
    let now = || chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let before = now();
    work.refresh(&[]);
    let first = now();
    work.put("one.rs", "\n\npub fn one() -> u16 { 1 }\n");
    std::fs::remove_file(work.root.path().join("two.rs")).unwrap();
    save(work.root.path(), 200);
    work.refresh(&[]);
    let second = now();

    let ask = |name: &str, when: &str| {
        let output = work.run(&["query", "symbol", name, "--tx-as-of", when]);
        let said: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), said)
    };
    let line = |said: &Value| said["records"][0]["span"]["start_line"].clone();
    let (status, said) = ask("one", &first);
    assert_eq!((status, line(&said)), (Some(0), json!(1)), "{said}");
    let known = said["records"][0]["transaction_time"].as_str().unwrap();
    assert!(before.as_str() < known && known < first.as_str(), "{said}");
    let (status, said) = ask("one", &second);
    assert_eq!((status, line(&said)), (Some(0), json!(3)), "{said}");
    let known = said["records"][0]["transaction_time"].as_str().unwrap();
    assert!(first.as_str() < known, "{said}");
    // Nothing was there before the first refresh, and `two` went with the
    // second one.
    assert_eq!(ask("one", &before).1["records"], json!([]));
    assert_eq!(ask("two", &first).1["records"][0]["name"], "two");
    assert_eq!(ask("two", &second).1["records"], json!([]));

    #[cfg(feature = "embeddings")]
    {
        let ask = |when: &str| {
            let question = ["query", "semantic", "the function two", "--tx-as-of", when];
            let output = work.run(&question);
            let said = String::from_utf8(output.stdout).unwrap();
            (output.status.code(), said)
        };
        let (status, said) = ask(&first);
        assert_eq!(status, Some(0), "{said}");
        assert!(said.contains("\"name\":\"two\""), "{said}");
        assert!(said.contains("\"tx_as_of\""), "{said}");
        let (_, said) = ask(&second);
        assert!(!said.contains("\"name\":\"two\""), "{said}");
        assert_eq!(ask(&before).0, Some(2));
    }
}

/// Edits that nobody has committed belong to no commit.
#[test]
fn a_question_about_a_commit_does_not_see_the_edits_after_it() {
    let work = Work::new();
    work.put("one.rs", "pub fn one() -> u8 { 2 }\npub fn gone() {}\n");
    save(work.root.path(), 200);
    work.refresh(&[]);
    let sha = |work: &Work| {
        let mut command = Command::new("git");
        command.current_dir(work.root.path());
        let output = command.args(["rev-parse", "HEAD"]).output().unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let second = sha(&work);
    let ask = || {
        let questions: [&[&str]; 7] = [
            &["symbol", "one", "--at", &second],
            &["symbol", "gone", "--at", &second],
            &["symbol", "five", "--at", &second],
            &["file", "one.rs", "--at", &second],
            &["deps", "two", "--at", &second],
            &["lifeline", "one"],
            &["lifeline", "five"],
        ];
        questions.map(|words| {
            let output = work.run(&[&["query"], words].concat());
            let said = String::from_utf8(output.stdout).unwrap();
            (words.join(" "), output.status.code(), said)
        })
    };
    let committed = ask();
    assert_eq!(committed[0].1, Some(0), "{committed:?}");
    work.put("one.rs", "\npub fn one() -> u16 { 5 }\npub fn five() {}\n");
    work.refresh(&[]);
    assert!(work.has("five"));
    assert_eq!(ask(), committed);
    // So a claim about it at that commit is about nothing.
    let row = work.run(&["query", "symbol", "five"]);
    let row: Value = serde_json::from_slice(&row.stdout).unwrap();
    let id = row["record_id"].as_str().unwrap();
    let store = Store::open(work.store.path()).unwrap();
    let seen = Sightings::new(&store).unwrap().at(id, &second).unwrap();
    assert_eq!(seen, Some(false));
    drop(store);
    // The working tree is that of the commit again.
    work.put("one.rs", "pub fn one() -> u8 { 2 }\npub fn gone() {}\n");
    work.refresh(&[]);
    assert_eq!(ask(), committed);
    // The next commit has the edits, and the one before it still does not.
    work.put("one.rs", "\npub fn one() -> u16 { 5 }\npub fn five() {}\n");
    work.refresh(&[]);
    save(work.root.path(), 300);
    work.refresh(&[]);
    assert_eq!(ask()[..5], committed[..5]);
    let third = sha(&work);
    let output = work.run(&["query", "symbol", "five", "--at", &third]);
    assert!(output.status.success(), "{output:?}");
    // A refresh without the history leaves a commit out, and its code is not
    // that of the one before it.
    work.put("one.rs", "pub fn six() {}\n");
    save(work.root.path(), 400);
    work.refresh(&["--no-history"]);
    let output = work.run(&["query", "symbol", "five", "--at", &third]);
    assert!(output.status.success(), "{output:?}");
}

/// A row names a commit only when that commit has the lines of the row.
#[test]
fn code_that_nobody_committed_names_no_commit() {
    let work = Work::new();
    let manifest = "[package]\nname = \"d\"\nversion = \"0.1.0\"\n[dependencies]\nserde = \"1\"\n";
    work.put("Cargo.toml", manifest);
    std::fs::create_dir(work.root.path().join("src")).unwrap();
    work.put("src/lib.rs", "pub mod far;\npub mod new;\n");
    work.put("src/far.rs", "pub fn far() {}\n");
    save(work.root.path(), 200);
    work.refresh(&[]);
    let head = work.head();
    let ask = |words: &[&str]| -> Value {
        let output = work.run(&[&["query"], words].concat());
        assert!(output.status.success(), "{words:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let commit = |name: &str| ask(&["symbol", name])["git_commit"].clone();
    assert_eq!(commit("one"), json!(head));

    // `one` is the same as in the commit, and its line is not.
    let first = "pub fn one() -> u8 { 1 }\n";
    work.put("one.rs", &format!("pub fn draft() {{}}\n{first}"));
    work.put("src/new.rs", "pub fn fresh() { crate::far::far(); }\n");
    work.put("Cargo.toml", &format!("{manifest}rand = \"0.8\"\n"));
    // A scan reads the files that Git knows.
    commit_as(work.root.path(), "ann", 200, &["add", "src/new.rs"]);
    work.refresh(&[]);
    for name in ["draft", "one", "new::fresh"] {
        assert_eq!(commit(name), Value::Null, "{name}");
    }
    assert_eq!(commit("far::far"), json!(head));
    // The lane says which code answered, also for a file that is all new.
    let rows = work.run(&["query", "file", "src/new.rs"]);
    let row: Value = serde_json::from_slice(&rows.stdout).unwrap();
    assert_eq!(row["corpus_mode"], "head_anchored", "{row}");
    assert_eq!(row["git_commit"], Value::Null);

    // A link belongs to the commit when both of its ends do.
    let near = ask(&["blast-radius", "far::far"]);
    let code = &near["code"];
    let caller = &code["direct_callers"][0];
    assert_eq!(caller["name"], "new::fresh", "{near}");
    assert_eq!(caller["edge_git_commit"], Value::Null, "{near}");
    let file = &code["containing_context"][0];
    assert_eq!(file["edge_git_commit"], json!(head), "{near}");

    // The files of the commit are as the commit has them.
    let export = tempfile::tempdir().unwrap();
    let file = export.path().join("all.jsonl");
    let done = work.run(&["export", "--out", file.to_str().unwrap()]);
    assert!(done.status.success(), "{done:?}");
    let lines = |path: &str| -> Vec<Value> {
        let said = std::fs::read_to_string(&file).unwrap();
        let records = said
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap());
        let own = records.filter(|r| r["kind"] == "File" && r["repo_relative_path"] == path);
        let committed = own.filter(|r| r["temporal"]["git_commit"] == head.as_str());
        committed.map(|r| r["span"]["end_line"].clone()).collect()
    };
    assert_eq!(lines("one.rs"), [json!(1)]);
    assert_eq!(lines("src/far.rs"), [json!(1)]);
    assert!(lines("src/new.rs").is_empty());

    // The records of each kind agree, and the tools say the same.
    let store = Store::open(work.store.path()).unwrap();
    let records = read(&store, &[Selector::Whole]).unwrap();
    let mut ids = BTreeMap::new();
    for record in &records {
        let GraphRecord::Node {
            kind,
            name,
            repo_relative_path: Some(path),
            temporal,
            ..
        } = record
        else {
            continue;
        };
        let name = name.clone().unwrap_or_default();
        // The manifest has no text in the store, so its own record says nothing
        // that the commit does not.
        let edited = ["one.rs", "src/new.rs"].contains(&path.as_str()) || name == "rand";
        let named = temporal.as_ref().map(|at| at.git_commit.as_str());
        let expected = (!edited).then_some(head.as_str());
        assert_eq!(named, expected, "{kind:?} {name} in {path}");
        ids.insert(name, record.id().to_owned());
    }
    assert!(ids.contains_key("rand") && ids.contains_key("serde"));
    let seen = Sightings::new(&store).unwrap();
    assert_eq!(seen.now(&ids["draft"]).unwrap(), None);
    assert_eq!(seen.now(&ids["far::far"]).unwrap(), Some(head.clone()));
    for name in ["draft", "one", "far::far"] {
        let said = symbol_context(&store, name, None).unwrap();
        let fact = &said["source_facts"][0];
        assert_eq!(fact["name"], name, "{said}");
        assert!(fact["valid_time"].is_string(), "{said}");
        let edited = name != "far::far";
        assert_eq!(fact["git_commit"].is_null(), edited, "{said}");
    }
    drop(seen);
    drop(store);
}

/// A file whose edit is gone is that of the commit, while another has edits.
#[test]
fn code_whose_edit_was_taken_back_names_the_commit() {
    let work = Work::new();
    work.refresh(&[]);
    let head = work.head();
    let commits = |name: &str| {
        let row = work.run(&["query", "symbol", name]);
        let row: Value = serde_json::from_slice(&row.stdout).unwrap();
        let store = Store::open(work.store.path()).unwrap();
        let said = symbol_context(&store, name, None).unwrap();
        let fact = &said["source_facts"][0];
        assert_eq!(fact["name"], name, "{said}");
        [row["git_commit"].clone(), fact["git_commit"].clone()]
    };
    work.put("one.rs", "pub fn one() -> u16 { 1 }\n");
    work.put("two.rs", "pub fn two() -> u16 { 2 }\n");
    work.refresh(&[]);
    assert_eq!(commits("one"), [Value::Null, Value::Null]);
    work.put("one.rs", "pub fn one() -> u8 { 1 }\n");
    work.refresh(&[]);
    assert_eq!(commits("one"), [json!(head), json!(head)]);
    assert_eq!(commits("two"), [Value::Null, Value::Null]);
    // The next commit has the other edit.
    save(work.root.path(), 300);
    work.refresh(&[]);
    assert_eq!(commits("two"), [json!(work.head()), json!(work.head())]);
}

/// A range names what its commits changed, and no edit that came later.
#[test]
fn a_range_does_not_start_from_code_that_nobody_committed() {
    let work = Work::new();
    work.put("one.rs", "pub fn one() -> u8 { 2 }\n");
    save(work.root.path(), 200);
    work.refresh(&[]);
    let mut log = Command::new("git");
    log.current_dir(work.root.path());
    let log = log.args(["log", "--format=%H"]).output().unwrap();
    let log = String::from_utf8(log.stdout).unwrap();
    let (head, base) = log.trim().split_once('\n').unwrap();
    let range = format!("{base}..{head}");
    let anchors = || {
        let output = work.run(&["query", "blast-radius", "--range", &range]);
        let said: Value = serde_json::from_slice(&output.stdout).unwrap();
        let anchors = said["anchors"].as_array().unwrap().iter();
        anchors.map(|a| a["name"].clone()).collect::<Vec<_>>()
    };
    let committed = anchors();
    assert!(committed.contains(&json!("one")), "{committed:?}");
    work.put("two.rs", "pub fn two() -> u8 { 3 }\npub fn draft() {}\n");
    work.refresh(&[]);
    assert_eq!(anchors(), committed);
}

#[test]
fn a_changed_scope_that_nobody_committed_counts() {
    let work = Work::new();
    std::fs::create_dir(work.root.path().join("b")).unwrap();
    work.put("b/three.rs", "pub fn three() {}\n");
    save(work.root.path(), 200);
    work.refresh(&[]);
    assert!(work.has("three"));

    // A new file, then the same file in a commit with an edit, then its removal.
    work.put("egregore.toml", "[scan]\nexclude = [\"b/**\"]\n");
    work.refresh(&[]);
    assert!(!work.has("three"));
    save(work.root.path(), 300);
    work.refresh(&[]);
    work.put("egregore.toml", "[scan]\nexclude = []\n");
    work.refresh(&[]);
    assert!(work.has("three"));
    work.put("egregore.toml", "[scan]\nexclude = [\"b/**\"]\n");
    work.refresh(&[]);
    assert!(!work.has("three"));
    std::fs::remove_file(work.root.path().join("egregore.toml")).unwrap();
    work.refresh(&[]);
    assert!(work.has("three"));
}

/// Each lane that names deleted code says how it left as `query symbol` does.
#[test]
fn lanes_agree_on_what_deleted_code() {
    let work = Work::new();
    work.put("one.rs", "pub fn load_one() {}\n");
    work.put("two.rs", "pub fn load_two() {}\n");
    work.put("README.md", "Call `load_one` and `load_two` first.\n");
    save(work.root.path(), 200);
    work.refresh(&[]);
    std::fs::remove_file(work.root.path().join("two.rs")).unwrap();
    save(work.root.path(), 300);
    let removal = work.head();
    work.refresh(&[]);
    // Nobody commits this one.
    work.put("one.rs", "");
    work.refresh(&[]);

    let root = work.root.path().to_str().unwrap();
    let ask = |lane: &[&str]| -> Value {
        let output = work.run(&[&["query"], lane].concat());
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{lane:?}: {output:?}"))
    };
    let stale = ask(&["stale-mentions", "--repo-path", root]);
    for (name, basis) in [("load_two", "commit"), ("load_one", "refresh")] {
        let symbol = ask(&["symbol", name]);
        let (record, left) = (&symbol["record_id"], &symbol["deletion"]);
        assert_eq!(left["basis"], basis, "{symbol}");
        if basis == "commit" {
            assert_eq!(left["deleted_in_commit"], removal.as_str());
        }
        for lane in ["failures", "context"] {
            let said = ask(&[lane, name]);
            assert_eq!(
                &said["error"]["deleted"][0]["deletion"], left,
                "{lane}: {said}"
            );
        }
        let rows = stale["result"]["rows"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|row| &row["deleted"]["record_id"] == record);
        let row = row.unwrap_or_else(|| panic!("no row of {name}: {stale}"));
        assert_eq!(&row["deleted"]["deletion"], left, "stale-mentions: {row}");
    }
}
