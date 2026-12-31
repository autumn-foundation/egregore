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

use assert_cmd::Command;
use serde_json::Value;

use crate::history_head_view::{Fixture, fixture};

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
