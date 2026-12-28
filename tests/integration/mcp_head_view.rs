//! Issue #756: over a store that holds Git history, the `symbol_context` and
//! `failure_history` tools answer about the code at `HEAD`, as `eg query
//! context` and `eg query failures` do. A live symbol is one symbol with one
//! span. Deleted code is a miss that names the deletion, so it is not hidden.
//!
//! The daemon verbs asked here are what `eg mcp` and `eg serve` send for the
//! two tools (ADR 0024). The command line reads the same store directly.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use aletheia_egregore::daemon::DaemonClient;
use assert_cmd::Command;
use serde_json::{Value, json};

use crate::{
    history_head_view::git,
    mcp_symbol_at::{RunningDaemon, start_daemon},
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
    assert!(output.status.success(), "{args:?}: {output:?}");
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

fn write(repo: &Path, path: &str, text: &str) {
    let full = repo.join(path);
    fs::create_dir_all(full.parent().expect("a parent")).expect("a directory");
    fs::write(full, text).expect("write");
}

fn commit(repo: &Path, day: u32) -> String {
    let date = format!("2026-01-{day:02}T00:00:00Z");
    git(repo, &["add", "-A"], &date);
    git(repo, &["commit", "-q", "-m", "change"], &date);
    let head = std::process::Command::new("git")
        .args(["-C", utf8(repo), "rev-parse", "HEAD"])
        .output()
        .expect("git runs");
    String::from_utf8(head.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

/// `lib.rs` holds `edited`, which moves down a line, and `back`, which is
/// deleted and comes back. `a.rs` loses `gone`, and then moves with `kept`.
/// Returns the commits, oldest first.
fn moved_module(repo: &Path) -> [String; 3] {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q", "-b", "main"], "2026-01-01T00:00:00Z");
    git(
        repo,
        &["config", "commit.gpgsign", "false"],
        "2026-01-01T00:00:00Z",
    );
    let both = "mod a;\npub fn edited() {}\npub fn back() {}\n";
    write(repo, "src/lib.rs", both);
    write(repo, "src/a.rs", "pub fn kept() {}\npub fn gone() {}\n");
    let first = commit(repo, 1);
    write(repo, "src/lib.rs", "mod a;\n\npub fn edited() {}\n");
    write(repo, "src/a.rs", "pub fn kept() {}\n");
    let second = commit(repo, 2);
    fs::remove_file(repo.join("src/a.rs")).expect("remove");
    write(repo, "src/a/mod.rs", "pub fn kept() {}\n");
    write(
        repo,
        "src/lib.rs",
        "mod a;\n\npub fn edited() {}\n\npub fn back() {}\n",
    );
    [first, second, commit(repo, 3)]
}

/// The ID of the symbol `name` at `path`, at any commit of the store.
fn symbol_id(data_dir: &Path, name: &str, path: &str) -> String {
    let output = eg(&[
        "query",
        "symbol",
        name,
        "--all-history",
        "--data-dir",
        utf8(data_dir),
    ]);
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["repo_relative_path"] == path)
        .and_then(|row| row["record_id"].as_str().map(str::to_owned))
        .unwrap_or_else(|| panic!("no {name} at {path}"))
}

struct Served {
    _dir: tempfile::TempDir,
    data_dir: PathBuf,
    commits: [String; 3],
    client: DaemonClient,
    _daemon: RunningDaemon,
}

/// Serves the history of [`moved_module`], once `prepare` ran on the store.
fn serve(prepare: impl FnOnce(&Path, &Path, &str)) -> Served {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    let data_dir = dir.path().join("store");
    let commits = moved_module(&repo);
    ingest_history(&repo, &data_dir);
    prepare(&repo, &data_dir, &commits[0]);
    Served::over(dir, data_dir, commits)
}

fn ingest_history(repo: &Path, data_dir: &Path) {
    let graph = repo.with_extension("jsonl");
    eg_ok(&[
        "scan-history",
        utf8(repo),
        "--out",
        utf8(&graph),
        "--no-index",
    ]);
    ingest(&graph, data_dir);
}

fn ingest(graph: &Path, data_dir: &Path) {
    eg_ok(&[
        "ingest",
        utf8(graph),
        "--adapter",
        "embedded",
        "--data-dir",
        utf8(data_dir),
        "--no-index",
    ]);
}

/// What an answer says about the code: the refusal, or the facts and targets.
fn says(answer: &Value) -> Value {
    if answer["ok"] != true {
        return json!({
            "code": answer["error"]["code"],
            "candidates": answer["error"]["candidates"],
            "deleted": answer["error"]["deleted"],
        });
    }
    let facts = answer["source_facts"].as_array().map(|facts| {
        let mut facts: Vec<String> = facts
            .iter()
            .map(|fact| {
                let fields = ["record_id", "repo_relative_path", "span", "git_commit"];
                json!(fields.map(|field| &fact[field])).to_string()
            })
            .collect();
        facts.sort();
        facts
    });
    json!({
        "facts": facts,
        "targets": answer["target_ids"],
        "failures": ids(answer, "agent_failures"),
        "observations": ids(answer, "observations"),
    })
}

fn ids(answer: &Value, section: &str) -> Vec<String> {
    answer[section]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["record_id"].as_str().map(str::to_owned))
        .collect()
}

impl Served {
    fn over(dir: tempfile::TempDir, data_dir: PathBuf, commits: [String; 3]) -> Self {
        let daemon = start_daemon(&data_dir);
        let client = DaemonClient::from_data_dir(&data_dir).expect("daemon client");
        Self {
            _dir: dir,
            data_dir,
            commits,
            client,
            _daemon: daemon,
        }
    }

    fn tool(&self, verb: &str, params: &Value) -> Value {
        self.client
            .query_verb_raw(verb, params, None)
            .unwrap_or_else(|error| panic!("{verb} {params}: {error:#}"))["payload"]
            .clone()
    }

    /// The answer of the command line.
    fn command(&self, args: &[&str]) -> Value {
        let source = ["--data-dir", utf8(&self.data_dir)];
        let output = eg(&[&["query"], args, &source].concat());
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{args:?}: {output:?}"))
    }

    /// `symbol_context` of a name, checked against `eg query context`.
    fn context(&self, name: &str) -> Value {
        let tool = self.tool("symbol_context", &json!({ "name": name }));
        let command = self.command(&["context", name]);
        assert_eq!(says(&tool), says(&command_answer(command)), "{name}");
        tool
    }

    /// `failure_history` of a handle, checked against `eg query failures`.
    fn failures(&self, handle: &str) -> Value {
        let tool = self.tool("failure_history", &json!({ "handle": handle }));
        let command = self.command(&["failures", handle]);
        assert_eq!(says(&tool), says(&command_answer(command)), "{handle}");
        tool
    }
}

/// The command line says `ok` only when it refuses.
fn command_answer(mut answer: Value) -> Value {
    if answer.get("ok").is_none() {
        answer["ok"] = json!(true);
    }
    answer
}

/// Where the deleted code behind a refusal was, and how it left: the path,
/// the basis and the commit that removed it.
fn deletions(answer: &Value) -> Vec<[&str; 3]> {
    answer["error"]["deleted"]
        .as_array()
        .unwrap_or_else(|| panic!("no deletion is named: {answer}"))
        .iter()
        .map(|row| {
            assert_eq!(row["status"], "deleted");
            let deletion = &row["deletion"];
            [
                &row["repo_relative_path"],
                &deletion["basis"],
                &deletion["deleted_in_commit"],
            ]
            .map(|field| field.as_str().unwrap_or_default())
        })
        .collect()
}

/// The lines where `name` starts, in the source facts of an answer.
fn starts(answer: &Value, name: &str) -> Vec<(String, u64)> {
    answer["source_facts"]
        .as_array()
        .unwrap_or_else(|| panic!("no facts: {answer}"))
        .iter()
        .filter(|fact| fact["name"] == name)
        .map(|fact| {
            (
                fact["repo_relative_path"]
                    .as_str()
                    .expect("path")
                    .to_owned(),
                fact["span"]["start_line"].as_u64().expect("line"),
            )
        })
        .collect()
}

#[test]
fn deleted_code_is_told_as_deleted_and_a_moved_symbol_is_one_symbol() {
    let served = serve(|_, _, _| {});
    let [_, second, third] = &served.commits;
    for answer in [served.context("a::gone"), served.failures("a::gone")] {
        assert_eq!(answer["error"]["code"], "no_match");
        assert_eq!(deletions(&answer), [["src/a.rs", "commit", second]]);
    }
    let file = served.failures("src/a.rs");
    assert_eq!(file["error"]["code"], "no_match");
    assert_eq!(deletions(&file), [["src/a.rs", "commit", third]]);

    assert_eq!(
        starts(&served.context("a::kept"), "a::kept"),
        [("src/a/mod.rs".to_owned(), 1)]
    );
    for handle in ["a::kept", "src/a/mod.rs", "edited", "src/lib.rs"] {
        assert_eq!(served.failures(handle)["ok"], true, "{handle}");
    }

    // The old copy is no candidate either, by its ID or by its span.
    let old = symbol_id(&served.data_dir, "a::kept", "src/a.rs");
    for candidate in [old.as_str(), "src/a.rs:1-1"] {
        let tool = served.tool("symbol_context", &json!({ "candidate": candidate }));
        let command = served.command(&["context", "a::kept", "--candidate", candidate]);
        assert_eq!(says(&tool), says(&command), "{candidate}");
        assert_eq!(tool["error"]["code"], "no_match", "{candidate}: {tool}");
        assert_eq!(deletions(&tool), [["src/a.rs", "commit", third]]);
    }
    assert_eq!(
        deletions(&served.failures(&old)),
        [["src/a.rs", "commit", third]]
    );
}

/// A handle that the store never held is a miss with no deletion.
#[test]
fn a_handle_that_never_was_names_no_deletion() {
    let served = serve(|_, _, _| {});
    for answer in [served.context("never"), served.failures("src/never.rs")] {
        assert_eq!(answer["error"]["code"], "no_match");
        assert!(answer["error"].get("deleted").is_none(), "{answer}");
    }
}

/// A store without history leaves the code that a refresh retired out of its
/// reads, and the refusal names it all the same.
#[test]
fn code_that_a_refresh_retired_is_told_without_history() {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    let data_dir = dir.path().join("store");
    moved_module(&repo);
    let graph = dir.path().join("graph.jsonl");
    eg_ok(&["scan", utf8(&repo), "--out", utf8(&graph), "--no-index"]);
    ingest(&graph, &data_dir);
    fs::remove_file(repo.join("src/a/mod.rs")).expect("remove");
    eg_ok(&["refresh", utf8(&repo), "--data-dir", utf8(&data_dir)]);
    let served = Served::over(dir, data_dir, [(); 3].map(|()| String::new()));
    for answer in [
        served.context("a::kept"),
        served.failures("a::kept"),
        served.failures("src/a/mod.rs"),
    ] {
        assert_eq!(answer["ok"], false);
        assert_eq!(deletions(&answer), [["src/a/mod.rs", "refresh", ""]]);
    }
}

#[test]
fn a_symbol_with_old_versions_is_listed_once_where_it_is_now() {
    let served = serve(|_, _, _| {});
    let facts = |name| starts(&served.context(name), name);
    assert_eq!(facts("edited"), [("src/lib.rs".to_owned(), 3)]);
    assert_eq!(facts("back"), [("src/lib.rs".to_owned(), 5)]);
}

#[test]
fn a_refresh_replaces_the_versions_of_head() {
    let served = serve(|repo, data_dir, _| {
        write(repo, "src/lib.rs", "mod a;\n\n\n\n\npub fn edited() {}\n");
        eg_ok(&["refresh", utf8(repo), "--data-dir", utf8(data_dir)]);
    });
    assert_eq!(
        starts(&served.context("edited"), "edited"),
        [("src/lib.rs".to_owned(), 6)]
    );
    // `back` was live at HEAD, and the refresh retired it.
    for answer in [served.context("back"), served.failures("back")] {
        assert_eq!(answer["ok"], false);
        assert_eq!(deletions(&answer), [["src/lib.rs", "refresh", ""]]);
    }
}

#[test]
fn deleted_code_of_each_repository_in_a_shared_store_is_absent() {
    let served = serve(|repo, data_dir, _| {
        let other = repo.with_file_name("other");
        fs::create_dir_all(&other).expect("repo dir");
        let date = "2026-02-01T00:00:00Z";
        git(&other, &["init", "-q", "-b", "main"], date);
        git(&other, &["config", "commit.gpgsign", "false"], date);
        write(&other, "src/lib.rs", "pub fn far() {}\npub fn lost() {}\n");
        commit(&other, 11);
        write(&other, "src/lib.rs", "pub fn far() {}\n");
        commit(&other, 12);
        ingest_history(&other, data_dir);
    });
    for name in ["a::gone", "lost"] {
        assert_eq!(served.context(name)["error"]["code"], "no_match", "{name}");
        assert_eq!(served.failures(name)["error"]["code"], "no_match", "{name}");
    }
    for name in ["a::kept", "far"] {
        assert_eq!(starts(&served.context(name), name).len(), 1, "{name}");
    }
}

/// An agent record that cites the code at an older commit is still about the
/// symbol, so the cut to `HEAD` must not lose it.
#[test]
fn a_failure_recorded_at_an_older_commit_is_still_told() {
    let served = serve(|repo, data_dir, first| {
        let batch = repo.with_file_name("failure.jsonl");
        let target = symbol_id(data_dir, "edited", "src/lib.rs");
        eg_ok(&[
            "write",
            "failure",
            "--agent-id",
            "vesper",
            "--agent-kind",
            "other",
            "--session-id",
            "run-1",
            "--observed-at",
            "2026-01-02T10:00:00Z",
            "--source-handle",
            "run:1",
            "--failure-kind",
            "command_failure",
            "--text",
            "the edit broke the build",
            "--failed-on",
            &target,
            "--out",
            utf8(&batch),
        ]);
        let text = fs::read_to_string(&batch).expect("the batch");
        let pinned: Vec<String> = text
            .lines()
            .map(|line| {
                let mut record: Value = serde_json::from_str(line).expect("a record");
                let links = record.get_mut("evidence_links");
                for link in links.and_then(Value::as_array_mut).into_iter().flatten() {
                    link["as_of_commit"] = json!(first);
                }
                record.to_string()
            })
            .collect();
        let pinned = pinned.join("\n");
        assert!(pinned.contains(first), "{pinned}");
        fs::write(&batch, pinned).expect("write");
        ingest(&batch, data_dir);
    });
    assert_eq!(ids(&served.failures("edited"), "agent_failures").len(), 1);
    served.context("edited");
}
