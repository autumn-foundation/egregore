//! What the tools and the lanes say about code that is gone (issue #848).

use std::fs;
use std::path::Path;
use std::process::Command;

use aletheia_egregore::engine::extract::{Dangling, Extractor, Repository, write_reports};
use aletheia_egregore::engine::store::{NodeLabel, Store, ValidTime, Value as Stored};
use aletheia_egregore::engine::tools::{failure_history, symbol_context, task_evidence};
use aletheia_egregore::ir::{EdgeLabel as Relation, GraphRecord, NodeKind};
use aletheia_egregore::local_project::{ImportOptions, import_local_tasks};
use serde_json::{Value, json};

const TASKS: &str = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"fix","title":"Fix the loop","body":"It never ends.","status":"open","priority":"high","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}"#;
const TASK: &str = ".egregore/tasks/demo.jsonl:fix";

/// A repository with commits, without a store.
struct Work {
    dir: tempfile::TempDir,
}

impl Work {
    fn new() -> Self {
        let work = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        work.git(0, &["init", "-q", "-b", "trunk"]);
        work
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, time: i64, args: &[&str]) -> String {
        let date = format!("@{time} +0000");
        let output = Command::new("git")
            .arg("-C")
            .arg(self.root())
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(args)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Commits `lib.rs` with this text, and gives the SHA.
    fn commit(&self, time: i64, lib: &str) -> String {
        fs::write(self.root().join("lib.rs"), lib).unwrap();
        self.git(time, &["add", "-A"]);
        self.git(time, &["commit", "-q", "-m", "a change"]);
        self.git(time, &["rev-parse", "HEAD"])
    }

    fn replay(&self, store: &Store, name: Option<&str>) {
        Extractor::new(store, Repository::of(self.root(), name))
            .replay(self.root(), None, |_| true)
            .unwrap();
    }
}

/// A store and its directory.
struct Data {
    dir: tempfile::TempDir,
    store: Store,
}

impl Data {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        Self { dir, store }
    }
}

/// The one deleted row of a refusal.
fn row(answer: &Value) -> &Value {
    let rows = answer["error"]["deleted"].as_array();
    let rows = rows.unwrap_or_else(|| panic!("no deleted rows: {answer}"));
    assert_eq!(rows.len(), 1, "{answer}");
    assert_eq!(rows[0]["status"], "deleted");
    &rows[0]
}

/// The deleted row of `name`, the same from both tools.
fn told(store: &Store, name: &str) -> Value {
    let failures = failure_history(store, name).unwrap();
    let context = symbol_context(store, name, None).unwrap();
    assert_eq!(context["error"]["code"], "no_match");
    assert_eq!(row(&failures), row(&context));
    row(&failures).clone()
}

#[test]
fn a_commit_that_removed_code_is_named() {
    let (work, data) = (Work::new(), Data::new());
    work.commit(100, "pub fn gone() {}\n");
    let moved = work.commit(200, "pub fn first() {}\npub fn gone() {}\n");
    work.commit(
        300,
        "pub fn first() {}\npub fn gone() {}\npub fn last() {}\n",
    );
    let removed = work.commit(400, "pub fn first() {}\n\npub fn last() {}\n");
    work.commit(500, "pub fn first() {}\n");
    work.replay(&data.store, Some("demo"));

    let row = told(&data.store, "gone");
    assert_eq!(row["kind"], "Symbol");
    assert_eq!(row["repo_relative_path"], "lib.rs");
    // The move is the last change of the place, and the span is of that commit.
    assert_eq!(row["git_commit"], moved.as_str());
    assert_eq!(row["span"]["start_line"], 2);
    let deletion = &row["deletion"];
    assert_eq!(deletion["basis"], "commit");
    assert_eq!(deletion["deleted_in_commit"], removed.as_str());
    assert_eq!(deletion["deleted_at"], "1970-01-01T00:06:40Z");
    assert_eq!(deletion["tombstone_record_id"], Value::Null);

    // The handles of the row lead to it too.
    for candidate in [row["record_id"].as_str().unwrap(), "lib.rs:2-2"] {
        let answer = symbol_context(&data.store, "", Some(candidate)).unwrap();
        assert_eq!(self::row(&answer), &row, "{candidate}");
    }
    let by_id = failure_history(&data.store, row["record_id"].as_str().unwrap()).unwrap();
    assert_eq!(self::row(&by_id), &row);

    let never = symbol_context(&data.store, "never", None).unwrap();
    assert_eq!(never["error"]["deleted"], Value::Null);
}

#[test]
fn a_commit_that_removed_a_file_is_named() {
    let (work, data) = (Work::new(), Data::new());
    fs::write(work.root().join("old.rs"), "pub fn aged() {}\n").unwrap();
    let made = work.commit(100, "\n");
    fs::remove_file(work.root().join("old.rs")).unwrap();
    let removed = work.commit(200, "\n\n");
    work.replay(&data.store, Some("demo"));

    let answer = failure_history(&data.store, "old.rs").unwrap();
    let file = row(&answer);
    assert_eq!(file["kind"], "File");
    assert_eq!(file["git_commit"], made.as_str());
    assert_eq!(file["deletion"]["deleted_in_commit"], removed.as_str());
    let symbol = told(&data.store, "aged");
    assert_eq!(symbol["git_commit"], made.as_str());
    assert_eq!(symbol["span"]["start_line"], 1);
    assert_eq!(symbol["deletion"]["deleted_in_commit"], removed.as_str());
}

/// `docs/cli/query.md`: `commit` is one at or before `HEAD`.
#[test]
fn a_commit_that_is_not_before_head_is_not_blamed() {
    let (work, data) = (Work::new(), Data::new());
    let base = work.commit(100, "pub fn stays() {}\npub fn goes() {}\n");
    work.commit(
        200,
        "pub fn stays() {}\npub fn goes() {}\npub fn wip() {}\n",
    );
    work.replay(&data.store, Some("demo"));
    // The branch goes back, and no commit removed `wip`.
    work.git(200, &["reset", "-q", "--hard", &base]);
    work.replay(&data.store, Some("demo"));
    let deletion = &told(&data.store, "wip")["deletion"];
    assert_eq!(deletion["basis"], "absent_at_head", "{deletion}");
    assert_eq!(deletion["deleted_in_commit"], Value::Null);

    // A push replaces the commit that removed `goes`.
    let replaced = work.commit(300, "pub fn stays() {}\n");
    work.replay(&data.store, Some("demo"));
    let deletion = &told(&data.store, "goes")["deletion"];
    assert_eq!(deletion["deleted_in_commit"], replaced.as_str());
    work.git(300, &["reset", "-q", "--hard", &base]);
    let removed = work.commit(400, "pub fn stays() {}\npub fn new() {}\n");
    work.commit(500, "pub fn stays() {}\n");
    work.replay(&data.store, Some("demo"));
    let row = told(&data.store, "goes");
    assert_eq!(row["deletion"]["deleted_in_commit"], removed.as_str());
    assert_eq!(row["deletion"]["deleted_at"], "1970-01-01T00:06:40Z");
    let deletion = &told(&data.store, "wip")["deletion"];
    assert_eq!(deletion["basis"], "absent_at_head", "{deletion}");
}

#[test]
fn a_scan_of_uncommitted_work_names_no_commit() {
    let (work, data) = (Work::new(), Data::new());
    let head = work.commit(100, "pub fn stays() {}\npub fn goes() {}\n");
    work.replay(&data.store, Some("demo"));
    fs::write(work.root().join("lib.rs"), "pub fn stays() {}\n").unwrap();
    Extractor::new(&data.store, Repository::of(work.root(), Some("demo")))
        .scan(work.root(), ValidTime::from_seconds(200))
        .unwrap();
    let row = told(&data.store, "goes");
    assert_eq!(row["git_commit"], head.as_str());
    let deletion = &row["deletion"];
    assert_eq!(deletion["basis"], "refresh");
    assert_eq!(deletion["scanned_head_commit"], head.as_str());
    assert_eq!(deletion["tombstone_record_id"], Value::Null);
}

/// The code came back on another line only, so its first end still counts.
#[test]
fn code_that_came_back_on_another_line_keeps_its_first_removal() {
    let (work, data) = (Work::new(), Data::new());
    let made = work.commit(100, "pub fn stays() {}\npub fn goes() {}\n");
    let removed = work.commit(200, "pub fn stays() {}\n");
    work.commit(300, "pub fn stays() {}\npub fn goes() {}\n");
    work.replay(&data.store, Some("demo"));
    work.git(300, &["reset", "-q", "--hard", &removed]);
    let check = || {
        let row = told(&data.store, "goes");
        assert_eq!(row["git_commit"], made.as_str());
        assert_eq!(row["deletion"]["deleted_in_commit"], removed.as_str());
        assert_eq!(row["deletion"]["deleted_at"], "1970-01-01T00:03:20Z");
    };
    // `HEAD` is the commit that removed it, and then one after that.
    work.replay(&data.store, Some("demo"));
    check();
    work.commit(400, "pub fn stays() {}\npub fn new() {}\n");
    work.replay(&data.store, Some("demo"));
    check();
}

/// Without a replay in between, the next commit ends the code that another
/// line brought back, and did not remove it.
#[test]
fn a_commit_whose_parent_had_no_such_code_is_not_blamed() {
    let (work, data) = (Work::new(), Data::new());
    work.commit(100, "pub fn stays() {}\npub fn goes() {}\n");
    let removed = work.commit(200, "pub fn stays() {}\n");
    work.commit(
        300,
        "pub fn stays() {}\npub fn goes() {}\npub fn wip() {}\n",
    );
    work.replay(&data.store, Some("demo"));
    work.git(300, &["reset", "-q", "--hard", &removed]);
    work.commit(400, "pub fn stays() {}\npub fn new() {}\n");
    work.replay(&data.store, Some("demo"));
    let goes = &told(&data.store, "goes")["deletion"];
    assert_eq!(goes["deleted_in_commit"], removed.as_str(), "{goes}");
    let wip = &told(&data.store, "wip")["deletion"];
    assert_eq!(wip["basis"], "absent_at_head", "{wip}");
}

/// The history of `eg scan-history` is the oracle: one line, the same commits.
#[test]
fn a_replaced_push_gives_the_answer_of_a_fresh_history() {
    let (work, data) = (Work::new(), Data::new());
    let base = work.commit(100, "pub fn stays() {}\npub fn goes() {}\n");
    // The old line moves `goes` and then removes it.
    work.commit(200, "\n\npub fn stays() {}\npub fn goes() {}\n");
    work.commit(300, "pub fn stays() {}\n");
    work.replay(&data.store, Some("demo"));
    work.git(300, &["reset", "-q", "--hard", &base]);
    // The first commit of the new line removes it, so the store writes nothing.
    work.commit(400, "pub fn stays() {}\n\npub fn new() {}\n");
    work.commit(500, "pub fn stays() {}\n");
    work.replay(&data.store, Some("demo"));
    let from_tool = told(&data.store, "goes");
    // The place in the row is a handle, also when the old line had another.
    let picked = symbol_context(&data.store, "", Some("lib.rs:2-2")).unwrap();
    assert_eq!(row(&picked), &from_tool);
    let graph = data.dir.path().join("history.jsonl");
    let scanned = Command::new(env!("CARGO_BIN_EXE_eg"))
        .arg("scan-history")
        .arg(work.root())
        .arg("--out")
        .arg(&graph)
        .output()
        .unwrap();
    assert!(scanned.status.success(), "{scanned:?}");
    let Data { dir, store } = data;
    drop(store);
    let ask = |from: &str, path: &Path| {
        let output = Command::new(env!("CARGO_BIN_EXE_eg"))
            .args(["query", "symbol", "goes", from])
            .arg(path)
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let (new, old) = (ask("--data-dir", dir.path()), ask("--graph", &graph));
    assert_eq!(old["deletion"]["basis"], "commit", "{old}");
    for name in ["deletion", "span"] {
        assert_eq!(new[name], old[name], "{name}");
        assert_eq!(from_tool[name], old[name], "{name}");
    }
    assert_eq!(from_tool["git_commit"], old["git_commit"]);
}

/// The containment of deleted code ended with it, so only the past tells two
/// repositories with one name apart.
#[test]
fn repositories_with_one_name_keep_their_commits() {
    let data = Data::new();
    let mut removed = Vec::new();
    for (host, name) in [("one.example", "one"), ("two.example", "two")] {
        let work = Work::new();
        let remote = format!("https://{host}/ada/same");
        work.git(0, &["remote", "add", "origin", &remote]);
        work.commit(100, &format!("pub fn {name}() {{}}\n"));
        removed.push((name, work.commit(200, "\n")));
        work.replay(&data.store, None);
    }
    for (name, commit) in removed {
        let row = told(&data.store, name);
        assert_eq!(row["repo_relative_path"], "lib.rs");
        assert_eq!(row["deletion"]["deleted_in_commit"], commit.as_str());
    }
}

#[test]
fn the_evidence_of_a_task_says_what_removed_its_code() {
    let (work, data) = (Work::new(), Data::new());
    let made = work.commit(100, "pub fn goes() {}\n");
    work.replay(&data.store, Some("demo"));
    let symbols = data
        .store
        .with(NodeLabel::Symbol, "short_name", &Stored::from("goes"));
    let key = symbols.unwrap().remove(0).key;
    let symbol = format!("Symbol:{key}");
    let file = work.root().join(".egregore/tasks/demo.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, TASKS).unwrap();
    let read = import_local_tasks(&file, work.root(), &ImportOptions::default()).unwrap();
    let mut records = read.graph.records().to_vec();
    let task = records.iter().find_map(|record| match record {
        GraphRecord::Node { id, kind, .. } if *kind == NodeKind::Task => Some(id.clone()),
        _ => None,
    });
    // The store finds code by the start of the old record ID.
    let old = format!("codegraph:v12:{key}{}", "0".repeat(32));
    let link = "link".to_owned();
    let mentions = Relation::MentionsSymbol;
    records.push(GraphRecord::project_edge(
        mentions,
        task.unwrap(),
        old,
        None,
        link,
    ));
    write_reports(&data.store, &records, None, Dangling::Refuse).unwrap();
    let removed = work.commit(200, "\n");
    work.replay(&data.store, Some("demo"));

    let answer = task_evidence(&data.store, TASK).unwrap();
    let facts = answer["source_facts"].as_array().unwrap();
    let fact = facts.iter().find(|fact| fact["record_id"] == json!(symbol));
    let fact = fact.unwrap_or_else(|| panic!("{answer}"));
    assert_eq!(fact["status"], "deleted");
    assert_eq!(fact["git_commit"], made.as_str());
    assert_eq!(fact["deletion"]["basis"], "commit");
    assert_eq!(fact["deletion"]["deleted_in_commit"], removed.as_str());
}

/// `eg query symbol` on the same store says the same.
#[test]
fn a_lane_says_what_the_tools_say() {
    let (work, data) = (Work::new(), Data::new());
    let base = work.commit(100, "pub fn stays() {}\npub fn goes() {}\n");
    work.commit(
        200,
        "pub fn stays() {}\npub fn goes() {}\npub fn wip() {}\n",
    );
    work.replay(&data.store, Some("demo"));
    work.git(200, &["reset", "-q", "--hard", &base]);
    work.replay(&data.store, Some("demo"));
    work.commit(300, "pub fn stays() {}\n");
    work.replay(&data.store, Some("demo"));
    let told = ["goes", "wip"].map(|name| (name, told(&data.store, name)["deletion"].clone()));
    assert_eq!(told[0].1["basis"], "commit");
    assert_eq!(told[1].1["basis"], "absent_at_head");
    let Data { dir, store } = data;
    drop(store);
    for (name, deletion) in told {
        let output = Command::new(env!("CARGO_BIN_EXE_eg"))
            .args(["query", "symbol", name, "--data-dir"])
            .arg(dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let row = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| row["status"] == "deleted");
        let row = row.unwrap_or_else(|| panic!("{name}: {text}"));
        assert_eq!(row["deletion"], deletion, "{name}");
    }
}
