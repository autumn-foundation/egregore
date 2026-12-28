//! The code rows of a task answer over a history store (issue #767).
//!
//! `eg query task`, the daemon's `criteria_for_task` verb and the
//! `task_evidence` tool list each cited code record once, as it is at `HEAD`,
//! and mark the ones that the current code no longer has.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use aletheia_egregore::daemon::DaemonClient;
use assert_cmd::Command;
use serde_json::{Value, json};

use crate::{
    history_head_view::{Fixture, fixture, git},
    mcp_symbol_at::start_daemon,
};

fn eg(args: &[&str]) -> std::process::Output {
    Command::cargo_bin("egregore")
        .expect("binary builds")
        .args(args)
        .env_remove("EGREGORE_HISTORY_VIEW")
        .output()
        .expect("eg runs")
}

fn eg_ok(args: &[&str]) {
    let output = eg(args);
    assert!(output.status.success(), "eg {args:?}: {output:?}");
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

fn lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .expect("a graph")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect()
}

/// The ID of the record of `kind` whose `field` is `value`.
fn id_of(graph: &[Value], kind: &str, field: &str, value: &str) -> String {
    graph
        .iter()
        .find(|record| record["kind"] == kind && record[field] == value)
        .and_then(|record| record["id"].as_str())
        .unwrap_or_else(|| panic!("no {kind} with {field} {value}"))
        .to_owned()
}

/// A graph with one task, and one failure on that task for each cited record.
struct Cited {
    fx: Fixture,
    graph: PathBuf,
    task: String,
}

/// `leaf` was edited twice and is live; `old::legacy` and `src/old.rs` were
/// deleted by the last commit; `gone` was deleted and came back.
const CITED: [(&str, &str, &str); 5] = [
    ("Symbol", "name", "leaf"),
    ("Symbol", "name", "gone"),
    ("Symbol", "name", "old::legacy"),
    ("File", "repo_relative_path", "src/lib.rs"),
    ("File", "repo_relative_path", "src/old.rs"),
];

fn cite(fx: Fixture, code_graph: &Path) -> Cited {
    let code = lines(code_graph);
    let tasks = fx.root.join("tasks");
    fs::create_dir_all(&tasks).expect("tasks dir");
    fs::write(
        tasks.join("p.jsonl"),
        concat!(
            r#"{"kind":"header","schema_version":1,"project_slug":"p","created_at":"2026-01-01T00:00:00Z"}"#,
            "\n",
            r#"{"kind":"task","local_id":"t","title":"T","body":"b","status":"open","priority":"normal","assignees":[],"labels":[],"created_at":"2026-01-02T00:00:00Z","updated_at":"2026-01-02T00:00:00Z"}"#,
            "\n",
        ),
    )
    .expect("write tasks");
    let part = fx.root.join("part.jsonl");
    eg_ok(&[
        "import-local-tasks",
        utf8(&tasks),
        "--out",
        utf8(&part),
        "--repo-root",
        utf8(&fx.root),
        "--transaction-time",
        "2026-01-02T00:00:00Z",
    ]);
    let task = id_of(&lines(&part), "Task", "kind", "Task");
    let mut all = fs::read_to_string(code_graph).expect("a graph");
    all.push_str(&fs::read_to_string(&part).expect("tasks graph"));
    for (kind, field, value) in CITED {
        eg_ok(&[
            "write",
            "failure",
            "--agent-id",
            "a",
            "--agent-kind",
            "codex",
            "--session-id",
            "s",
            "--observed-at",
            "2026-03-05T00:00:00Z",
            "--source-handle",
            "h",
            "--failure-kind",
            "command_failure",
            "--exit-code",
            "1",
            "--text",
            value,
            "--failed-on",
            &id_of(&code, kind, field, value),
            "--references-task",
            &task,
            "--out",
            utf8(&part),
        ]);
        all.push_str(&fs::read_to_string(&part).expect("failure graph"));
    }
    let graph = fx.root.join("cited.jsonl");
    fs::write(&graph, all).expect("write graph");
    Cited { fx, graph, task }
}

fn cited_history() -> Cited {
    let fx = fixture();
    let graph = fx.graph.clone();
    cite(fx, &graph)
}

impl Cited {
    fn repo(&self) -> PathBuf {
        self.fx.root.join("repo")
    }

    fn head(&self) -> String {
        let output = std::process::Command::new("git")
            .args(["-C", utf8(&self.repo()), "rev-parse", "HEAD"])
            .output()
            .expect("git runs");
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    fn store(&self) -> PathBuf {
        let store = self.fx.root.join("store");
        eg_ok(&[
            "ingest",
            utf8(&self.graph),
            "--adapter",
            "embedded",
            "--data-dir",
            utf8(&store),
            "--no-index",
        ]);
        store
    }

    fn task_over(&self, args: &[&str]) -> Value {
        let mut full = vec!["query", "task", self.task.as_str()];
        full.extend(args);
        let output = eg(&full);
        assert!(output.status.success(), "eg {full:?}: {output:?}");
        serde_json::from_slice(&output.stdout).expect("JSON output")
    }

    fn task_in_graph(&self, args: &[&str]) -> Value {
        let mut full = vec!["--graph", utf8(&self.graph)];
        full.extend(args);
        self.task_over(&full)
    }
}

/// What each code row says: its name or path, `status`, deletion basis, and
/// the commit that the row or the deletion cites.
fn rows(answer: &Value) -> Vec<String> {
    let mut rows: Vec<String> = answer["source_facts"]
        .as_array()
        .expect("source_facts")
        .iter()
        .map(|row| {
            let what = row["name"]
                .as_str()
                .filter(|_| row["kind"] == "Symbol")
                .or_else(|| row["repo_relative_path"].as_str())
                .expect("a name or a path");
            row["status"].as_str().map_or_else(
                || format!("{what} live {}", row["git_commit"].as_str().unwrap_or("-")),
                |status| {
                    format!(
                        "{what} {status} {} {}",
                        row["deletion"]["basis"].as_str().expect("a basis"),
                        row["deletion"]["deleted_in_commit"].as_str().unwrap_or("-"),
                    )
                },
            )
        })
        .collect();
    rows.sort();
    rows
}

/// `value` without its null fields, which only the daemon prints.
fn without_nulls(value: &Value) -> Value {
    match value {
        Value::Object(fields) => fields
            .iter()
            .filter(|(_, field)| !field.is_null())
            .map(|(key, field)| (key.clone(), without_nulls(field)))
            .collect(),
        Value::Array(items) => items.iter().map(without_nulls).collect(),
        other => other.clone(),
    }
}

fn rows_at_head(head: &str) -> Vec<String> {
    vec![
        format!("gone live {head}"),
        format!("leaf live {head}"),
        format!("old::legacy deleted commit {head}"),
        format!("src/lib.rs live {head}"),
        format!("src/old.rs deleted commit {head}"),
    ]
}

#[test]
fn each_cited_record_is_listed_once_at_head_and_deleted_ones_are_marked() {
    let cited = cited_history();
    let answer = cited.task_in_graph(&[]);
    assert_eq!(rows(&answer), rows_at_head(&cited.head()), "{answer:#}");
    assert_eq!(answer["corpus_mode"], "head_anchored");
    assert_eq!(answer["corpus_mode_source"], "default");
    assert!(answer["corpus_disclaimer"].is_string());

    // Live rows come first.
    let deleted: Vec<bool> = answer["source_facts"]
        .as_array()
        .expect("source_facts")
        .iter()
        .map(|row| row["status"] == "deleted")
        .collect();
    assert!(deleted.is_sorted(), "{deleted:?}");

    let explicit = cited.task_in_graph(&["--at-head"]);
    assert_eq!(explicit["source_facts"], answer["source_facts"]);
    assert_eq!(explicit["corpus_mode_source"], "explicit_flag");
}

#[test]
fn the_head_view_answers_a_task_as_the_full_rebuild_does() {
    let cited = cited_history();
    let run = |every: bool| {
        let mut command = Command::cargo_bin("egregore").expect("binary builds");
        command
            .args(["query", "task", &cited.task, "--graph", utf8(&cited.graph)])
            .env_remove("EGREGORE_HISTORY_VIEW");
        if every {
            command.env("EGREGORE_HISTORY_VIEW", "every");
        }
        String::from_utf8(command.output().expect("eg runs").stdout).expect("utf-8")
    };
    let head = run(false);
    assert!(head.contains("old::legacy"), "{head}");
    assert_eq!(head, run(true));
}

#[test]
fn all_history_lists_every_version_and_marks_none() {
    let cited = cited_history();
    let answer = cited.task_in_graph(&["--all-history"]);
    assert_eq!(answer["corpus_mode"], "union");
    assert_eq!(answer["corpus_mode_source"], "explicit_flag");
    let of = |name: &str| {
        rows(&answer)
            .iter()
            .filter(|row| row.starts_with(&format!("{name} live ")))
            .count()
    };
    assert_eq!(of("leaf"), 4, "one row per commit: {answer:#}");
    assert_eq!(of("old::legacy"), 3);
    assert_eq!(rows(&answer).len(), 4 + 2 + 3 + 4 + 3);

    let windowed = cited.task_in_graph(&["--all-history", "--max-commits", "1"]);
    assert_eq!(windowed["corpus_mode"], "windowed_union");
    assert_eq!(windowed["history_window"]["commit_count"], 1);
}

#[test]
fn contradicting_corpus_flags_are_refused() {
    let cited = cited_history();
    let output = eg(&[
        "query",
        "task",
        &cited.task,
        "--graph",
        utf8(&cited.graph),
        "--at-head",
        "--all-history",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let refusal: Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    assert_eq!(refusal["error"]["code"], "unsupported_combination");
}

#[test]
fn a_store_a_daemon_and_the_tool_give_the_rows_of_the_graph() {
    let cited = cited_history();
    let store = cited.store();
    let source = ["--data-dir", utf8(&store)];
    let at_head = cited.task_in_graph(&[]);
    let union = cited.task_in_graph(&["--all-history"]);
    assert_eq!(cited.task_over(&source), at_head);
    let all = ["--data-dir", utf8(&store), "--all-history"];
    assert_eq!(cited.task_over(&all), union);

    let _daemon = start_daemon(&store);
    let served = cited.task_over(&["--data-dir", utf8(&store), "--daemon"]);
    assert_eq!(
        without_nulls(&served["source_facts"]),
        at_head["source_facts"]
    );
    for field in ["corpus_mode", "corpus_mode_source", "corpus_disclaimer"] {
        assert_eq!(served[field], at_head[field], "{field}");
    }
    let served = cited.task_over(&["--data-dir", utf8(&store), "--daemon", "--all-history"]);
    assert_eq!(
        without_nulls(&served["source_facts"]),
        union["source_facts"]
    );
    assert_eq!(served["corpus_mode"], "union");
    assert_eq!(served["corpus_mode_source"], "explicit_flag");

    let client = DaemonClient::from_data_dir(&store).expect("daemon client");
    let tool = client
        .query_verb_raw("task_evidence", &json!({ "handle": cited.task }), None)
        .expect("the tool answers");
    assert_eq!(
        without_nulls(&tool["payload"]["source_facts"]),
        at_head["source_facts"]
    );
    assert_eq!(tool["payload"]["corpus_mode"], "head_anchored");

    let both = client.query_verb_raw(
        "criteria_for_task",
        &json!({ "task_id": cited.task, "all_history": true }),
        Some("2026-03-02T00:00:00Z"),
    );
    assert!(both.is_err(), "a union has no instant: {both:?}");
}

/// Code that a refresh retired is not in a store read, so its link used to be
/// listed as a missing record.
#[test]
fn code_that_a_refresh_retired_is_a_deleted_row_and_not_an_unresolved_link() {
    let cited = cited_history();
    let store = cited.store();
    fs::write(cited.repo().join("src/lib.rs"), "pub fn leaf() {}\n").expect("edit lib");
    eg_ok(&["refresh", utf8(&cited.repo()), "--data-dir", utf8(&store)]);
    let expected = {
        let head = cited.head();
        vec![
            "gone deleted refresh -".to_owned(),
            "leaf live -".to_owned(),
            format!("old::legacy deleted commit {head}"),
            "src/lib.rs live -".to_owned(),
            format!("src/old.rs deleted commit {head}"),
        ]
    };
    let answer = cited.task_over(&["--data-dir", utf8(&store)]);
    assert_eq!(rows(&answer), expected, "{answer:#}");
    let _daemon = start_daemon(&store);
    let served = cited.task_over(&["--data-dir", utf8(&store), "--daemon"]);
    assert_eq!(
        without_nulls(&served["source_facts"]),
        answer["source_facts"]
    );
}

#[test]
fn a_plain_scan_lists_live_code_and_marks_what_a_refresh_retired() {
    let fx = fixture();
    let repo = fx.root.join("repo");
    // The working tree still has the file that `HEAD` deleted.
    fs::write(repo.join("src/old.rs"), "pub fn legacy() {}\n").expect("write old");
    let lib = fs::read_to_string(repo.join("src/lib.rs")).expect("read lib");
    fs::write(repo.join("src/lib.rs"), format!("{lib}pub mod old;\n")).expect("edit lib");
    git(&repo, &["add", "-A"], "2026-03-05T00:00:00Z");
    let scan = fx.root.join("scan.jsonl");
    eg_ok(&["scan", utf8(&repo), "--out", utf8(&scan), "--no-index"]);
    // Without its snapshot stamp, the store does not know its `HEAD`.
    let unstamped: Vec<String> = lines(&scan)
        .into_iter()
        .map(|mut record| {
            if let Some(fields) = record.as_object_mut() {
                fields.remove("source_snapshot");
            }
            record.to_string()
        })
        .collect();
    fs::write(&scan, unstamped.join("\n") + "\n").expect("write scan");
    let cited = cite(fx, &scan);
    let answer = cited.task_in_graph(&[]);
    assert_eq!(answer["corpus_mode"], "single_snapshot");
    assert_eq!(
        rows(&answer),
        [
            "gone live -",
            "leaf live -",
            "old::legacy live -",
            "src/lib.rs live -",
            "src/old.rs live -"
        ],
        "{answer:#}"
    );

    // A second scan appended to the file replaces the versions of the first.
    let first = fs::read_to_string(&cited.graph).expect("read graph");
    fs::write(&cited.graph, format!("{first}{first}")).expect("append graph");
    for flags in [&[][..], &["--at-head"]] {
        let twice = cited.task_in_graph(flags);
        assert_eq!(twice["source_facts"], answer["source_facts"], "{flags:?}");
    }
    fs::write(&cited.graph, first).expect("restore graph");

    let store = cited.store();
    fs::remove_file(repo.join("src/old.rs")).expect("remove old");
    eg_ok(&["refresh", utf8(&repo), "--data-dir", utf8(&store)]);
    let answer = cited.task_over(&["--data-dir", utf8(&store)]);
    let of_old: Vec<String> = rows(&answer)
        .into_iter()
        .filter(|row| row.contains("old"))
        .collect();
    assert_eq!(
        of_old,
        [
            "old::legacy deleted refresh -",
            "src/old.rs deleted refresh -"
        ],
        "{answer:#}"
    );
    assert_eq!(answer["unresolved"], json!([]), "{answer:#}");
}

/// Eviction is a privacy action, not a deletion to search for.
#[test]
fn an_evicted_repository_has_no_code_row() {
    let cited = cited_history();
    let store = cited.store();
    let repository = id_of(&lines(&cited.graph), "Repository", "kind", "Repository");
    eg_ok(&[
        "forget-repo",
        &repository,
        "--data-dir",
        utf8(&store),
        "--reason",
        "test",
        "--confirm",
    ]);
    for flags in [&[][..], &["--all-history"]] {
        let mut args = vec!["--data-dir", utf8(&store)];
        args.extend(flags);
        let answer = cited.task_over(&args);
        assert_eq!(answer["source_facts"], json!([]), "{flags:?}: {answer:#}");
    }
}
