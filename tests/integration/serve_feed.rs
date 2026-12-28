//! End-to-end tests for the code feed of `eg serve` (ADR 0008).
//!
//! A real daemon owns a fresh store. `eg serve` clones a local git
//! repository, replays its history and sends the new records to the
//! daemon. An MCP call through the same `eg serve` then finds the symbol.

#![cfg(feature = "embedded-aletheiadb")]

use std::{
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use aletheia_egregore::{adapters::EmbeddedAletheiaSink, daemon::active_metadata};
use assert_cmd::cargo::cargo_bin;
use serde_json::{Value, json};

const TOKEN: &str = "feed-test-token-0123456789abcdefghijkl";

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
        let _ = Command::new(cargo_bin("egregore"))
            .args(["daemon", "stop", "--data-dir"])
            .arg(&self.data_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn commit(repo: &Path, file: &str, body: &str, message: &str) {
    let path = repo.join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("write");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", message]);
}

fn start() -> Index {
    start_with(&[])
}

/// Starts a daemon and `eg serve` with `serve_args` added.
fn start_with(serve_args: &[&str]) -> Index {
    start_binary(&cargo_bin("eg"), serve_args)
}

/// Starts a daemon and the `eg serve` of the binary `eg`.
fn start_binary(eg: &Path, serve_args: &[&str]) -> Index {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("widget");
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(
        &repo,
        "src/lib.rs",
        "pub fn feed_probe() -> u32 {\n    7\n}\n",
        "first",
    );

    let data_dir = dir.path().join("store");
    {
        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("store opens");
        sink.persist_indexes().expect("store persists");
    }
    let status = Command::new(cargo_bin("egregore"))
        .args(["daemon", "start", "--port", "0", "--data-dir"])
        .arg(&data_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("daemon start runs");
    assert!(status.success(), "daemon starts");
    let started = Instant::now();
    while active_metadata(&data_dir).unwrap_or(None).is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "daemon ready");
        thread::sleep(Duration::from_millis(100));
    }

    let mut serve = Command::new(eg)
        .args(["serve", "--listen", "127.0.0.1:0", "--allow-local-remotes"])
        .args(serve_args)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--repo-path")
        .arg(&repo)
        .env("EGREGORE_SERVE_TOKEN", TOKEN)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("eg serve starts");
    let stdout = serve.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("address");
    let announced: Value = serde_json::from_str(&line).expect("json");
    let base = format!("http://{}", announced["listening"].as_str().expect("addr"));
    Index {
        serve,
        base,
        data_dir,
        repo,
        _dir: dir,
    }
}

fn send(request: ureq::Request, body: Option<&Value>) -> (u16, Value) {
    let result = match body {
        Some(body) => request
            .set("Content-Type", "application/json")
            .send_string(&body.to_string()),
        None => request.call(),
    };
    let response = match result {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("transport error: {error}"),
    };
    let status = response.status();
    let value = serde_json::from_str(&response.into_string().expect("body")).expect("json");
    (status, value)
}

fn feed(index: &Index, body: &Value) -> (u16, Value) {
    send(
        ureq::post(&format!("{}/feed/code", index.base))
            .set("Authorization", &format!("Bearer {TOKEN}")),
        Some(body),
    )
}

fn remote(index: &Index) -> String {
    format!("file://{}", index.repo.display())
}

/// Starts a feed and waits for its run to end. Answers the run.
fn feed_and_wait(index: &Index) -> Value {
    feed_from_and_wait(index, &remote(index))
}

/// Starts a feed of `acme/widget` from `remote` and waits for its run.
fn feed_from_and_wait(index: &Index, remote: &str) -> Value {
    feed_body_and_wait(index, &json!({ "repo": "acme/widget", "remote": remote }))
}

/// Starts a feed of `acme/widget` with `body` and waits for its run.
fn feed_body_and_wait(index: &Index, body: &Value) -> Value {
    let (status, reply) = feed(index, body);
    assert_eq!(status, 202, "{reply}");
    let started = Instant::now();
    loop {
        let (status, body) = send(
            ureq::get(&format!("{}/feed/status", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            None,
        );
        assert_eq!(status, 200, "{body}");
        let run = body["repos"]["acme/widget"].clone();
        if run["state"] != "running" {
            return run;
        }
        assert!(started.elapsed() < Duration::from_mins(2), "feed ends");
        thread::sleep(Duration::from_millis(200));
    }
}

fn symbol_context(index: &Index, name: &str) -> Value {
    let (status, reply) = send(
        ureq::post(&format!("{}/mcp", index.base))
            .set("Authorization", &format!("Bearer {TOKEN}"))
            .set("Accept", "application/json, text/event-stream"),
        Some(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "symbol_context", "arguments": { "symbol_name": name } },
        })),
    );
    assert_eq!(status, 200, "{reply}");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    serde_json::from_str(text).expect("tool json")
}

#[test]
fn a_fed_repository_answers_over_mcp_and_refeeds_send_only_new_records() {
    let index = start();
    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");
    let sent_first = first["records_sent"].as_u64().expect("count");
    assert!(sent_first > 0, "{first}");
    assert_eq!(first["head"].as_str().map(str::len), Some(40), "{first}");
    // A history inside the window replays in full and says nothing of one.
    assert!(first.get("history_window").is_none(), "{first}");

    let found = symbol_context(&index, "feed_probe");
    assert_eq!(found["ok"], true, "{found}");

    let again = feed_and_wait(&index);
    assert_eq!(again["state"], "done", "{again}");
    assert_eq!(again["records_sent"], 0, "an unchanged repo sends nothing");

    commit(
        &index.repo,
        "src/more.rs",
        "pub fn second_probe() {}\n",
        "second",
    );
    let third = feed_and_wait(&index);
    assert_eq!(third["state"], "done", "{third}");
    let sent_third = third["records_sent"].as_u64().expect("count");
    assert!(sent_third > 0 && sent_third < sent_first * 4, "{third}");
    assert_ne!(third["head"], first["head"]);
    let second = symbol_context(&index, "more::second_probe");
    assert_eq!(second["ok"], true, "{second}");
}

#[test]
fn a_moved_remote_feeds_from_the_new_remote() {
    let index = start();
    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");

    let moved = index.repo.with_file_name("moved");
    std::fs::create_dir_all(&moved).expect("moved dir");
    git(&moved, &["init", "-q", "-b", "main"]);
    commit(&moved, "src/lib.rs", "pub fn moved_probe() {}\n", "moved");
    let run = feed_from_and_wait(&index, &format!("file://{}", moved.display()));
    assert_eq!(run["state"], "done", "{run}");
    // The clone follows the remote that the caller names, never the old one.
    let found = symbol_context(&index, "moved_probe");
    assert_eq!(found["ok"], true, "{found}");
}

#[test]
fn a_new_default_branch_feeds_from_its_head() {
    let index = start();
    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");
    git(&index.repo, &["branch", "-m", "main", "trunk"]);
    commit(
        &index.repo,
        "src/trunk.rs",
        "pub fn trunk_probe() {}\n",
        "trunk",
    );
    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
    let found = symbol_context(&index, "trunk::trunk_probe");
    assert_eq!(found["ok"], true, "{found}");
}

#[test]
fn a_history_that_returns_to_a_fed_head_is_written_again() {
    let index = start();
    assert_eq!(feed_and_wait(&index)["state"], "done");
    commit(
        &index.repo,
        "src/back.rs",
        "pub fn back_probe() {}\n",
        "back",
    );
    let ahead = feed_and_wait(&index);
    assert_eq!(ahead["state"], "done", "{ahead}");
    let head = ahead["head"].as_str().expect("head").to_owned();
    git(&index.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(feed_and_wait(&index)["state"], "done");
    git(&index.repo, &["reset", "-q", "--hard", &head]);
    let again = feed_and_wait(&index);
    assert_eq!(again["state"], "done", "{again}");
    let found = symbol_context(&index, "back::back_probe");
    assert_eq!(found["ok"], true, "{found}");
}

// ── Bounded runs (issue #533) ────────────────────────────────────────────────

#[test]
fn a_long_history_replays_only_its_newest_commits() {
    let index = start_with(&["--feed-max-commits", "2"]);
    commit(&index.repo, "src/b.rs", "pub fn b_probe() {}\n", "b");
    commit(&index.repo, "src/c.rs", "pub fn c_probe() {}\n", "c");

    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");
    assert_eq!(
        first["history_window"],
        json!({ "max_commits": 2, "total_commits": 3 }),
        "{first}"
    );
    assert!(
        first["records_sent"].as_u64().expect("count") > 0,
        "{first}"
    );
    let found = symbol_context(&index, "c::c_probe");
    assert_eq!(found["ok"], true, "{found}");

    // A bounded output is no frontier, yet a refeed still sends only what
    // is new.
    let again = feed_and_wait(&index);
    assert_eq!(again["state"], "done", "{again}");
    assert_eq!(again["records_sent"], 0, "{again}");

    commit(&index.repo, "src/d.rs", "pub fn d_probe() {}\n", "d");
    let next = feed_and_wait(&index);
    assert_eq!(next["state"], "done", "{next}");
    assert_eq!(
        next["history_window"],
        json!({ "max_commits": 2, "total_commits": 4 }),
        "{next}"
    );
    assert!(next["records_sent"].as_u64().expect("count") > 0, "{next}");
    let found = symbol_context(&index, "d::d_probe");
    assert_eq!(found["ok"], true, "{found}");

    // A caller narrows the window, never widens it.
    let narrow = feed_body_and_wait(
        &index,
        &json!({ "repo": "acme/widget", "remote": remote(&index), "max_commits": 1 }),
    );
    assert_eq!(narrow["state"], "done", "{narrow}");
    assert_eq!(
        narrow["history_window"],
        json!({ "max_commits": 1, "total_commits": 4 }),
        "{narrow}"
    );
    for bad in [0, 3] {
        let (status, reply) = feed(
            &index,
            &json!({ "repo": "acme/widget", "remote": remote(&index), "max_commits": bad }),
        );
        assert_eq!(
            (status, reply["error"]["code"].as_str()),
            (400, Some("invalid_max_commits")),
            "{bad}: {reply}"
        );
    }
}

/// The count, the oldest and the newest commit of the one window that the
/// frontier of `acme/widget` names.
fn fed_window(index: &Index) -> (u64, String, String) {
    let windows: Vec<Value> = feed_frontier(index)
        .into_iter()
        .filter(|record| record["kind"] == "HistoryReplayWindow")
        .collect();
    let [window] = windows.as_slice() else {
        panic!("one window, not {windows:?}");
    };
    let payload = &window["history_replay_window"];
    let sha = |name: &str| payload[name].as_str().expect("a commit").to_owned();
    (
        payload["selected_commit_count"].as_u64().expect("a count"),
        sha("oldest_commit_sha"),
        sha("newest_commit_sha"),
    )
}

/// A window that slides writes the whole tree again at its new first commit.
/// Each push of littleguy sent 290,000 of its 815,000 records again.
#[test]
fn a_bounded_history_goes_on_from_its_last_run() {
    let index = start();
    for name in ["b", "c", "d"] {
        commit(
            &index.repo,
            &format!("src/{name}.rs"),
            &format!("pub fn {name}_probe() {{}}\n"),
            name,
        );
    }
    let bounded = |max_commits: u32| {
        let run = feed_body_and_wait(
            &index,
            &json!({ "repo": "acme/widget", "remote": remote(&index), "max_commits": max_commits }),
        );
        assert_eq!(run["state"], "done", "{run}");
        run
    };
    bounded(2);
    let (count, oldest, _) = fed_window(&index);
    assert_eq!((count, oldest), (2, rev_parse(&index.repo, "HEAD~1")));

    // A new commit is added to the window. The oldest commit stays.
    let kept = rev_parse(&index.repo, "HEAD~1");
    commit(&index.repo, "src/e.rs", "pub fn e_probe() {}\n", "e");
    bounded(2);
    assert_eq!(
        fed_window(&index),
        (3, kept, rev_parse(&index.repo, "HEAD"))
    );
    assert_eq!(symbol_context(&index, "e::e_probe")["ok"], true);
    assert_eq!(bounded(2)["records_sent"], 0);

    // More new commits than the bound: the newest ones only.
    for name in ["f", "g", "h"] {
        commit(
            &index.repo,
            &format!("src/{name}.rs"),
            &format!("pub fn {name}_probe() {{}}\n"),
            name,
        );
    }
    bounded(2);
    assert_eq!(fed_window(&index).0, 2);

    // A wider bound asks for older commits, so it replays them.
    bounded(4);
    assert_eq!(
        fed_window(&index),
        (
            4,
            rev_parse(&index.repo, "HEAD~3"),
            rev_parse(&index.repo, "HEAD")
        )
    );

    // Without a bound, the whole history comes.
    let whole = feed_and_wait(&index);
    assert_eq!(whole["state"], "done", "{whole}");
    assert!(whole.get("history_window").is_none(), "{whole}");
    assert!(
        feed_frontier(&index)
            .iter()
            .any(|record| record["kind"] == "HistoryReplayTip"),
        "a full history ends at a tip"
    );
}

/// The clone of `acme/widget` that the feed keeps.
fn feed_clone(index: &Index) -> std::path::PathBuf {
    let mut feeds = index.data_dir.as_os_str().to_owned();
    feeds.push(".feeds");
    std::path::PathBuf::from(feeds).join("acme+widget")
}

fn is_shallow(clone: &Path) -> bool {
    let out = Command::new("git")
        .arg("-C")
        .arg(clone)
        .args(["rev-parse", "--is-shallow-repository"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&out.stdout).trim() == "true"
}

#[test]
fn a_long_history_replays_in_steps_that_keep_their_progress() {
    let index = start_with(&["--feed-step-commits", "2", "--feed-max-steps", "1"]);
    for name in ["b", "c", "d", "e"] {
        commit(
            &index.repo,
            &format!("src/{name}.rs"),
            &format!("pub fn {name}_probe() {{}}\n"),
            name,
        );
    }

    // The clone deepens in steps of two until the history is whole.
    let first = feed_and_wait(&index);
    assert_eq!(first["state"], "done", "{first}");
    assert!(!is_shallow(&feed_clone(&index)), "the clone is whole");
    assert_eq!(
        first["history_progress"],
        json!({ "replayed_commits": 2, "total_commits": 5 }),
        "{first}"
    );
    assert!(
        first["records_sent"].as_u64().expect("count") > 0,
        "{first}"
    );
    let second_commit = Command::new("git")
        .arg("-C")
        .arg(&index.repo)
        .args(["rev-parse", "HEAD~3"])
        .output()
        .expect("git runs");
    assert_eq!(
        first["head"].as_str(),
        Some(String::from_utf8_lossy(&second_commit.stdout).trim()),
        "a run that stopped part way names the commit it reached"
    );
    assert_eq!(symbol_context(&index, "b::b_probe")["ok"], true);
    assert_ne!(symbol_context(&index, "e::e_probe")["ok"], true);

    // Each run goes on from the last step.
    let second = feed_and_wait(&index);
    assert_eq!(
        second["history_progress"],
        json!({ "replayed_commits": 4, "total_commits": 5 }),
        "{second}"
    );
    let third = feed_and_wait(&index);
    assert_eq!(third["state"], "done", "{third}");
    assert!(third.get("history_progress").is_none(), "{third}");
    assert_eq!(symbol_context(&index, "e::e_probe")["ok"], true);

    // The steps built a whole frontier: a refeed sends nothing.
    let again = feed_and_wait(&index);
    assert_eq!(again["records_sent"], 0, "{again}");
}

/// The frontier of the code feed of `acme/widget`, as records.
fn feed_frontier(index: &Index) -> Vec<Value> {
    let mut path = feed_clone(index).into_os_string();
    path.push(".history.jsonl");
    std::fs::read_to_string(path)
        .expect("frontier")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect()
}

fn rev_parse(repo: &Path, rev: &str) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", rev])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Adds a branch from the first commit, a trunk commit, and the late merge
/// of the branch. Answers the branch commit.
fn late_merge(repo: &Path) -> String {
    git(repo, &["checkout", "-q", "-b", "side", "HEAD"]);
    commit(repo, "src/side.rs", "pub fn side_probe() {}\n", "side");
    let side = rev_parse(repo, "HEAD");
    git(repo, &["checkout", "-q", "main"]);
    commit(repo, "src/trunk.rs", "pub fn trunk_probe() {}\n", "trunk");
    git(
        repo,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    side
}

#[test]
fn the_feed_replays_the_first_parent_chain() {
    // A topo replay of late merges re-emits most of the tree at each merge
    // and passed the memory cap on a real repository (issue #651).
    let index = start();
    let side = late_merge(&index.repo);
    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
    let frontier = feed_frontier(&index);
    let commits: Vec<&str> = frontier
        .iter()
        .filter(|record| record["kind"] == "Commit")
        .map(|record| record["name"].as_str().expect("sha"))
        .collect();
    assert_eq!(commits.len(), 3, "first, trunk and the merge: {commits:?}");
    assert!(!commits.contains(&side.as_str()));
    let tip = frontier
        .iter()
        .find(|record| record["kind"] == "HistoryReplayTip")
        .expect("tip");
    assert_eq!(tip["history_replay_tip"]["first_parent"], true);
    // The merge brought the side branch in, so its symbol is found.
    assert_eq!(symbol_context(&index, "side::side_probe")["ok"], true);

    // A window counts trunk commits: three of them, not four.
    let windowed = feed_body_and_wait(
        &index,
        &json!({ "repo": "acme/widget", "remote": remote(&index), "max_commits": 2 }),
    );
    assert_eq!(
        windowed["history_window"],
        json!({ "max_commits": 2, "total_commits": 3 }),
        "{windowed}"
    );
}

#[test]
fn a_topo_frontier_from_an_older_eg_gives_way_to_a_first_parent_replay() {
    let index = start();
    late_merge(&index.repo);
    assert_eq!(feed_and_wait(&index)["state"], "done");
    // Put a topo-order frontier where an older `eg serve` left one.
    let mut frontier = feed_clone(&index).into_os_string();
    frontier.push(".history.jsonl");
    let status = Command::new(cargo_bin("egregore"))
        .arg("scan-history")
        .arg(feed_clone(&index))
        .arg("--out")
        .arg(&frontier)
        .args(["--repo-id-override", "acme/widget", "--no-index"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("scan-history runs");
    assert!(status.success());

    commit(
        &index.repo,
        "src/later.rs",
        "pub fn later_probe() {}\n",
        "later",
    );
    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
    let tip = feed_frontier(&index)
        .into_iter()
        .find(|record| record["kind"] == "HistoryReplayTip")
        .expect("tip");
    assert_eq!(tip["history_replay_tip"]["first_parent"], true, "{tip}");
    assert_eq!(symbol_context(&index, "later::later_probe")["ok"], true);
}

#[test]
fn a_history_of_exactly_one_step_clones_whole() {
    // The first step reaches the root commit, so a deepen brings nothing
    // and must not ask to unshallow a whole clone.
    let index = start_with(&["--feed-step-commits", "2"]);
    commit(&index.repo, "src/b.rs", "pub fn b_probe() {}\n", "b");
    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
    assert!(!is_shallow(&feed_clone(&index)));
    assert_eq!(symbol_context(&index, "b::b_probe")["ok"], true);
}

#[test]
fn a_shallow_clone_of_an_unrelated_remote_gives_way_to_a_new_clone() {
    let index = start();
    commit(&index.repo, "src/b.rs", "pub fn b_probe() {}\n", "b");
    // An earlier run left a shallow clone of another repository, and the
    // pick now names this one. Its boundary can never become whole here.
    let other = tempfile::tempdir().expect("temp dir");
    git(other.path(), &["init", "-q", "-b", "main"]);
    commit(other.path(), "src/x.rs", "pub fn x_probe() {}\n", "x");
    commit(other.path(), "src/y.rs", "pub fn y_probe() {}\n", "y");
    let clone = feed_clone(&index);
    std::fs::create_dir_all(clone.parent().expect("feeds dir")).expect("feeds dir");
    let status = Command::new("git")
        .args(["clone", "-q", "--depth=1", "--single-branch"])
        .arg(format!("file://{}", other.path().display()))
        .arg(&clone)
        .status()
        .expect("git runs");
    assert!(status.success());
    assert!(is_shallow(&clone));

    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
    assert!(!is_shallow(&clone));
    assert_eq!(symbol_context(&index, "b::b_probe")["ok"], true);
}

#[test]
fn a_shallow_clone_that_a_run_left_behind_deepens_on() {
    let index = start();
    commit(&index.repo, "src/b.rs", "pub fn b_probe() {}\n", "b");
    commit(&index.repo, "src/c.rs", "pub fn c_probe() {}\n", "c");
    // An earlier run lost its link after the first step of its clone.
    let clone = feed_clone(&index);
    std::fs::create_dir_all(clone.parent().expect("feeds dir")).expect("feeds dir");
    let status = Command::new("git")
        .args([
            "clone",
            "-q",
            "--depth=1",
            "--single-branch",
            &remote(&index),
        ])
        .arg(&clone)
        .status()
        .expect("git runs");
    assert!(status.success());
    assert!(is_shallow(&clone));

    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
    assert!(!is_shallow(&clone), "the run fetched the rest");
    assert_eq!(symbol_context(&index, "b::b_probe")["ok"], true);
    assert_eq!(symbol_context(&index, "c::c_probe")["ok"], true);
}

#[test]
fn the_default_window_is_the_full_history_and_a_request_may_narrow_it() {
    let index = start();
    commit(&index.repo, "src/b.rs", "pub fn b_probe() {}\n", "b");
    commit(&index.repo, "src/c.rs", "pub fn c_probe() {}\n", "c");
    // No --feed-max-commits: every commit replays, as `eg init` does.
    let full = feed_and_wait(&index);
    assert_eq!(full["state"], "done", "{full}");
    assert!(full.get("history_window").is_none(), "{full}");
    // With no server bound, a request still narrows its own run.
    let narrow = feed_body_and_wait(
        &index,
        &json!({ "repo": "acme/widget", "remote": remote(&index), "max_commits": 1 }),
    );
    assert_eq!(narrow["state"], "done", "{narrow}");
    assert_eq!(
        narrow["history_window"],
        json!({ "max_commits": 1, "total_commits": 3 }),
        "{narrow}"
    );
    let (status, reply) = feed(
        &index,
        &json!({ "repo": "acme/widget", "remote": remote(&index), "max_commits": 0 }),
    );
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_max_commits")),
        "{reply}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_replay_over_the_memory_cap_fails_cleanly_and_reports_why() {
    let index = start_with(&["--feed-max-rss-mib", "1"]);
    // Enough source that the replay outlives the first checks of the watch,
    // which come every 100 ms.
    let mut many = String::new();
    for n in 0..3_000 {
        use std::fmt::Write as _;
        let _ = writeln!(
            many,
            "pub fn probe_{n}(x: u32) -> u32 {{ probe_{}(x) }}",
            n + 1
        );
    }
    for file in 0..20 {
        commit(&index.repo, &format!("src/m{file}.rs"), &many, "bulk");
    }
    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["error_code"], "feed_memory_exceeded", "{run}");
    let error = run["error"].as_str().expect("error");
    assert!(error.starts_with("eg scan-history was stopped"), "{run}");
    assert!(run["finished_at"].is_string(), "{run}");
    // The failed run left nothing behind that a later run would take for
    // its own output, and the server takes the next run.
    let feeds = PathBuf::from(format!("{}.feeds", index.data_dir.display()));
    assert!(!feeds.join("acme+widget.history.jsonl").exists());
    let again = feed_and_wait(&index);
    assert_eq!(again["error_code"], "feed_memory_exceeded", "{again}");
}

#[test]
fn feeds_refuse_bad_requests_and_need_the_token() {
    let index = start();
    let (status, _) = send(
        ureq::post(&format!("{}/feed/code", index.base)),
        Some(&json!({})),
    );
    assert_eq!(status, 401);
    let (status, reply) = feed(&index, &json!({ "repo": "../x", "remote": remote(&index) }));
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_repo"))
    );
    let (status, reply) = feed(
        &index,
        &json!({ "repo": "acme/widget", "remote": "http://example.com/x.git" }),
    );
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_remote"))
    );
    let (status, reply) = feed(&index, &json!({ "remote": 5 }));
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_feed"))
    );
}

#[test]
fn a_failed_clone_is_reported_without_the_credential() {
    let index = start();
    let (status, _) = feed(
        &index,
        &json!({
            "repo": "acme/missing",
            "remote": format!("file://{}/nope", index.repo.display()),
            "git_authorization": "Bearer secret-git-credential",
        }),
    );
    assert_eq!(status, 202);
    let started = Instant::now();
    let run = loop {
        let (_, body) = send(
            ureq::get(&format!("{}/feed/status", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            None,
        );
        let run = body["repos"]["acme/missing"].clone();
        if run["state"] != "running" {
            break run;
        }
        assert!(started.elapsed() < Duration::from_mins(1));
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(run["state"], "failed", "{run}");
    assert!(!run.to_string().contains("secret-git-credential"), "{run}");
}

// ── Data feeds ────────────────────────────────────────────────────────────────

const RUN: &str = r#"{"format":"littleguy-run/1","agent":"vesper","session":"chat-42","run":"4bf92f35","trigger":"chat","started_at":"2026-12-07T10:00:00Z","finished_at":"2026-12-07T10:01:30Z","outcome":"error","tools":[{"name":"board__post","calls":2,"errors":1},{"name":"run_code","calls":1}],"error_kinds":["tool_error"]}"#;

const POST: &str = r#"{"format":"board-post/1","board":"widget","thread":"t-12","post":"p-40","author":"vesper","at":"2026-12-07T10:02:00Z","text":"The parser change broke the empty-input case."}"#;

const SPAN: &str = r#"{"format":"span-rollup/1","service":"littleguy","revision":"0c039b0e5a1f4b8f0d6a2c9e7b1d3f5a8c0e2d4b","name":"execute_tool {name}","code":{"path":"crates/littleguy/src/tools/run.rs","line":88},"hour":"2026-12-13T22:00:00Z","count":3,"errors":1,"error_kinds":["timeout"],"p50_us":900,"p95_us":4000,"max_us":4100,"histogram":{"base_us":1,"counts":[[9,2],[11,1]]},"exemplars":["4bf92f3577b34da6a3ce929d0e0e4736"],"agents":["vesper"]}"#;

const LOG: &str = "2026-12-07T10:00:00Z WARN lg::engine: model call failed: timeout after 30s\n\
                   2026-12-07T10:05:00Z ERROR lg::tools: tool board__post failed: 429\n";

fn post_data(index: &Index, path: &str, body: &str) -> (u16, Value) {
    let response = match ureq::post(&format!("{}{path}", index.base))
        .set("Authorization", &format!("Bearer {TOKEN}"))
        .send_string(body)
    {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("transport error: {error}"),
    };
    let status = response.status();
    let value = serde_json::from_str(&response.into_string().expect("body")).expect("json");
    (status, value)
}

/// The count of stored versions of `kind` in the store, read from a copy.
fn count(index: &Index, kind: &str) -> u64 {
    let output = Command::new(cargo_bin("eg"))
        .args(["inspect", "--data-dir"])
        .arg(&index.data_dir)
        .output()
        .expect("inspect runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("contains no Egregore records") {
        return 0;
    }
    assert!(output.status.success(), "{stderr}");
    let report: Value = serde_json::from_slice(&output.stdout).expect("inspect json");
    let prefix = format!("{kind} v");
    report["domain_counts"]
        .as_object()
        .into_iter()
        .flat_map(|classes| classes.values())
        .filter_map(Value::as_object)
        .flat_map(|counts| counts.iter())
        .filter(|(name, _)| name.starts_with(&prefix))
        .filter_map(|(_, n)| n.as_u64())
        .sum()
}

#[test]
fn runs_and_posts_are_written_once_however_often_they_come() {
    let index = start();
    let (status, reply) = post_data(&index, "/feed/runs", RUN);
    assert_eq!(status, 200, "{reply}");
    assert!(reply["records_sent"].as_u64().unwrap_or(0) > 0, "{reply}");
    let (status, reply) = post_data(&index, "/feed/board", POST);
    assert_eq!(status, 200, "{reply}");
    // A batch sent again writes the same records, not new ones.
    let (status, _) = post_data(&index, "/feed/runs", RUN);
    assert_eq!(status, 200);
    let (status, _) = post_data(&index, "/feed/board", POST);
    assert_eq!(status, 200);
    assert_eq!(count(&index, "AgentRun"), 1);
    assert_eq!(count(&index, "ToolCall"), 2);
    assert_eq!(count(&index, "Observation"), 1);
    assert_eq!(count(&index, "Artifact"), 1);
}

/// The stored versions of every record kind, by class and kind.
fn counts(index: &Index) -> Value {
    let output = Command::new(cargo_bin("eg"))
        .args(["inspect", "--data-dir"])
        .arg(&index.data_dir)
        .output()
        .expect("inspect runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("inspect json");
    report["domain_counts"].clone()
}

/// Issue #639: a feed that timed out sends its batch again, under a new
/// idempotency key, and the first send may have committed.
#[test]
fn a_redelivered_batch_adds_nothing_in_any_feed() {
    let index = start();
    let project = concat!(
        r#"{"kind":"header","schema_version":1,"project_slug":"inbox","created_at":"2026-12-07T00:00:00Z"}"#,
        "\n",
        r#"{"kind":"task","local_id":"proposal-7","title":"Fix the empty input case","status":"open","priority":"normal","assignees":["vesper"],"labels":["branch"],"created_at":"2026-12-07T10:00:00Z","updated_at":"2026-12-07T10:00:00Z"}"#,
        "\n",
    );
    let batches = [
        ("/feed/runs", RUN),
        ("/feed/board", POST),
        ("/feed/logs?agent=vesper", LOG),
        ("/feed/spans?repo=acme/widget", SPAN),
        ("/feed/project", project),
    ];
    for (path, body) in batches {
        let (status, reply) = post_data(&index, path, body);
        assert_eq!(status, 200, "{path}: {reply}");
        let first = counts(&index);
        // An importer stamps the second it runs in. The batch comes again in
        // a later one.
        thread::sleep(Duration::from_millis(1_100));
        let (status, reply) = post_data(&index, path, body);
        assert_eq!(status, 200, "{path}: {reply}");
        assert_eq!(counts(&index), first, "{path}");
    }
}

#[test]
fn a_batch_with_two_runs_of_one_session_or_two_posts_of_one_author_is_written() {
    let index = start();
    let second = RUN.replace("4bf92f35", "5c0a1b2d");
    let (status, reply) = post_data(&index, "/feed/runs", &format!("{RUN}\n{second}"));
    assert_eq!(status, 200, "{reply}");
    let other = POST.replace("p-40", "p-41");
    let (status, reply) = post_data(&index, "/feed/board", &format!("{POST}\n{other}"));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(count(&index, "AgentRun"), 2);
    assert_eq!(count(&index, "Observation"), 2);
}

#[test]
fn a_batch_that_breaks_a_rule_writes_nothing() {
    let index = start();
    let bad = RUN.replace("\"outcome\":\"error\"", "\"outcome\":\"maybe\"");
    let (status, reply) = post_data(&index, "/feed/runs", &format!("{RUN}\n{bad}"));
    assert_eq!(status, 400, "{reply}");
    assert_eq!(reply["error"]["code"], "invalid_batch");
    assert_eq!(reply["error"]["line"], 2);
    assert_eq!(reply["error"]["field"], "outcome");
    let (status, reply) = post_data(&index, "/feed/board", "{\"format\":\"board-post/1\"}");
    assert_eq!(
        (status, reply["error"]["field"].as_str()),
        (400, Some("board"))
    );
    assert_eq!(count(&index, "AgentRun"), 0);
}

#[test]
fn the_logs_of_an_agent_become_error_signatures() {
    let index = start();
    let log = "2026-12-07T10:00:00Z WARN lg::engine: model call failed: timeout after 30s\n\
               2026-12-07T10:05:00Z ERROR lg::tools: tool board__post failed: 429\n";
    let (status, reply) = post_data(&index, "/feed/logs?agent=vesper", log);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(count(&index, "ErrorSignature"), 2);
    // A second batch of the same hour is its own log source.
    let (status, _) = post_data(
        &index,
        "/feed/logs?agent=vesper",
        "2026-12-07T10:20:00Z WARN lg::engine: model call failed: timeout after 41s\n",
    );
    assert_eq!(status, 200);
    assert_eq!(count(&index, "LogSource"), 2);
    // The logs of an agent are one repository, so forget-repo can drop them.
    assert!(count(&index, "Repository") >= 1);
    let plan = Command::new(cargo_bin("eg"))
        .args([
            "forget-repo",
            "littleguy/vesper",
            "--reason",
            "test",
            "--data-dir",
        ])
        .arg(&index.data_dir)
        .output()
        .expect("forget-repo runs");
    assert!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan: Value = serde_json::from_slice(&plan.stdout).expect("plan json");
    assert!(
        plan["planned"]["by_domain"]["log"].as_u64().unwrap_or(0) > 0,
        "{plan}"
    );
    for query in ["", "?agent=../x", "?agent=Vesper"] {
        let (status, reply) = post_data(&index, &format!("/feed/logs{query}"), log);
        assert_eq!(
            (status, reply["error"]["code"].as_str()),
            (400, Some("invalid_agent"))
        );
    }
}

/// An install of a new `eg` takes the file of the running one away. Each
/// feed runs a reader as a child, and that child must still start.
#[cfg(target_os = "linux")]
#[test]
fn a_feed_runs_after_an_install_took_the_binary_away() {
    let bin = tempfile::tempdir().expect("temp dir");
    let eg = bin.path().join("eg");
    std::fs::copy(cargo_bin("eg"), &eg).expect("copy eg");
    let index = start_binary(&eg, &[]);
    std::fs::remove_file(&eg).expect("remove eg");

    let (status, reply) = post_data(&index, "/feed/logs?agent=vesper", LOG);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(count(&index, "ErrorSignature"), 2);

    let run = feed_and_wait(&index);
    assert_eq!(run["state"], "done", "{run}");
}

#[test]
fn an_inbox_project_becomes_tasks() {
    let index = start();
    let project = concat!(
        r#"{"kind":"header","schema_version":1,"project_slug":"inbox","created_at":"2026-12-07T00:00:00Z"}"#,
        "\n",
        r#"{"kind":"task","local_id":"proposal-7","title":"Fix the empty input case","status":"open","priority":"normal","assignees":["vesper"],"labels":["branch"],"created_at":"2026-12-07T10:00:00Z","updated_at":"2026-12-07T10:00:00Z"}"#,
        "\n",
    );
    let (status, reply) = post_data(&index, "/feed/project", project);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(count(&index, "Task"), 1);
    // A task line that breaks the format refuses the whole batch.
    let broken = format!("{project}{{\"kind\":\"task\",\"local_id\":\"proposal-8\"}}\n");
    let broken = broken.replace("proposal-7", "proposal-9");
    let (status, reply) = post_data(&index, "/feed/project", &broken);
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_batch")),
        "{reply}"
    );
    assert_eq!(count(&index, "Task"), 1);
    let (status, reply) = post_data(&index, "/feed/project", "{\"kind\":\"task\"}");
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_project"))
    );
}

#[test]
fn a_project_batch_keeps_the_external_link_of_a_criterion() {
    // Issue #578: the feed left every EXTERNAL_HANDLE edge to the daemon,
    // which makes only a task's source link from node fields, so the
    // criterion's link was lost.
    let index = start();
    let project = concat!(
        r#"{"kind":"header","schema_version":1,"project_slug":"inbox","created_at":"2026-12-07T00:00:00Z"}"#,
        "\n",
        r#"{"kind":"task","local_id":"proposal-7","title":"Fix the empty input case","status":"open","priority":"normal","assignees":["vesper"],"labels":["branch"],"created_at":"2026-12-07T10:00:00Z","updated_at":"2026-12-07T10:00:00Z"}"#,
        "\n",
        r#"{"kind":"acceptance_criterion","local_id":"proposal-7-ac-1","parent_task_local_id":"proposal-7","ordinal":1,"text":"Empty input answers an error.","status":"unverified","updated_at":"2026-12-07T10:00:00Z"}"#,
        "\n",
        r#"{"kind":"external_link","local_id":"proposal-7-ac-1-gh","parent_local_id":"proposal-7-ac-1","system":"github","url":"https://github.com/acme/widget/issues/7","system_native_id":"acme/widget#7","discovered_at":"2026-12-07T10:00:00Z","updated_at":"2026-12-07T10:00:00Z"}"#,
        "\n",
    );
    let (status, reply) = post_data(&index, "/feed/project", project);
    assert_eq!(status, 200, "{reply}");
    // The task's source link and the criterion's link.
    assert_eq!(count(&index, "EXTERNAL_HANDLE"), 2);
    assert_eq!(count(&index, "OWNED_BY_TASK"), 1);
}

#[test]
fn a_project_batch_with_two_revisions_of_one_task_keeps_both() {
    // Issue #515: two revisions of one task make two Task nodes with one
    // ID. One daemon request refuses that, so the feed sends them in order.
    let index = start();
    let project = concat!(
        r#"{"kind":"header","schema_version":1,"project_slug":"inbox","created_at":"2026-12-07T00:00:00Z"}"#,
        "\n",
        r#"{"kind":"task","local_id":"proposal-7","title":"Fix the empty input case","status":"open","priority":"normal","assignees":["vesper"],"labels":["branch"],"created_at":"2026-12-07T10:00:00Z","updated_at":"2026-12-07T10:00:00Z"}"#,
        "\n",
        r#"{"kind":"task","local_id":"proposal-7","title":"Fix the empty input case","status":"closed_completed","priority":"normal","assignees":["vesper"],"labels":["branch"],"created_at":"2026-12-07T10:00:00Z","updated_at":"2026-12-07T11:00:00Z"}"#,
        "\n",
    );
    let (status, reply) = post_data(&index, "/feed/project", project);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(count(&index, "Task"), 2, "both revisions are stored");
}

#[test]
fn a_github_feed_never_echoes_its_token() {
    let index = start();
    let github = |body: &Value| {
        send(
            ureq::post(&format!("{}/feed/github", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            Some(body),
        )
    };
    let (status, reply) = github(&json!({
        "repo": "acme/widget", "api_base": "http://example.com", "token": "t",
    }));
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_api_base"))
    );
    let (status, reply) = github(&json!({
        "repo": "acme/widget", "api_base": "https://x.example", "token": "",
    }));
    assert_eq!(
        (status, reply["error"]["code"].as_str()),
        (400, Some("invalid_git_authorization"))
    );
    // Nothing listens on port 1, so the run fails.
    let (status, reply) = github(&json!({
        "repo": "acme/widget", "api_base": "http://127.0.0.1:1", "token": "secret-github-token",
    }));
    assert_eq!(status, 202, "{reply}");
    let started = Instant::now();
    let run = loop {
        let (_, body) = send(
            ureq::get(&format!("{}/feed/status", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            None,
        );
        let run = body["repos"]["github:acme/widget"].clone();
        if run["state"] != "running" {
            break run;
        }
        assert!(started.elapsed() < Duration::from_mins(2));
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(run["state"], "failed", "{run}");
    assert!(!run.to_string().contains("secret-github-token"), "{run}");
}

/// A GitHub API on loopback that answers one issue and one pull request
/// under `/proxy`, and keeps the `Authorization` of each request.
fn mock_github() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::Write as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/proxy", listener.local_addr().expect("addr"));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let mut authorized = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.trim_end().strip_prefix("Authorization: ") {
                    log.lock().expect("log").push(value.to_owned());
                    authorized = true;
                }
            }
            // zerg's `/sm` proxy answers 401 to a call with no token, as a
            // proxy that holds the credential does.
            if !authorized {
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            let path = path.strip_prefix("/proxy").unwrap_or("/");
            let body = if path.starts_with("/repos/acme/widget/issues?") {
                json!([{
                    "number": 1, "title": "Empty input breaks the parser", "body": "Body.",
                    "state": "open", "labels": [], "assignees": [], "user": {"login": "mark"},
                    "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-02T00:00:00Z",
                    "html_url": "https://github.com/acme/widget/issues/1"
                }])
                .to_string()
            } else if path.starts_with("/repos/acme/widget/pulls?") {
                json!([{
                    "number": 7, "title": "Fix the empty input", "body": "PR body.",
                    "state": "open", "draft": false, "labels": [], "assignees": [],
                    "user": {"login": "vesper"},
                    "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-02T00:00:00Z",
                    "head": {"ref": "lg/vesper/empty", "sha": "abc123"},
                    "base": {"ref": "main", "sha": "def456"},
                    "html_url": "https://github.com/acme/widget/pull/7"
                }])
                .to_string()
            } else if path.starts_with("/repos/acme/widget/issues/comments?") {
                // A comment makes a review with a `REFERENCES_TASK` edge
                // between two project nodes.
                json!([{
                    "id": 501, "body": "Reproduced on main.", "user": {"login": "mark"},
                    "issue_url": "https://api.github.com/repos/acme/widget/issues/1",
                    "created_at": "2026-12-02T00:00:00Z", "updated_at": "2026-12-02T00:00:00Z",
                    "html_url": "https://github.com/acme/widget/issues/1#issuecomment-501"
                }])
                .to_string()
            } else if path == "/repos/acme/widget" {
                json!({ "full_name": "acme/widget" }).to_string()
            } else {
                "[]".to_owned()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\
                 X-RateLimit-Remaining: 4999\r\nX-RateLimit-Reset: 9999999999\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (base, seen)
}

#[test]
fn a_github_feed_imports_through_the_named_api_base() {
    let index = start();
    let (api_base, seen) = mock_github();
    let (status, reply) = send(
        ureq::post(&format!("{}/feed/github", index.base))
            .set("Authorization", &format!("Bearer {TOKEN}")),
        Some(&json!({ "repo": "acme/widget", "api_base": api_base, "token": "zerg-index-token" })),
    );
    assert_eq!(status, 202, "{reply}");
    let started = Instant::now();
    let run = loop {
        let (_, body) = send(
            ureq::get(&format!("{}/feed/status", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            None,
        );
        let run = body["repos"]["github:acme/widget"].clone();
        if run["state"] != "running" {
            break run;
        }
        assert!(started.elapsed() < Duration::from_mins(2));
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(run["state"], "done", "{run}");
    assert!(run["records_sent"].as_u64().unwrap_or(0) > 0, "{run}");
    assert!(count(&index, "Task") >= 2, "an issue and a pull request");
    assert!(count(&index, "Review") >= 1, "the comment");
    let seen = seen.lock().expect("log").clone();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|value| value == "Bearer zerg-index-token"),
        "{seen:?}"
    );
}

/// Runs one GitHub feed through `api_base` and answers its finished run.
fn github_run(index: &Index, api_base: &str) -> Value {
    let (status, reply) = send(
        ureq::post(&format!("{}/feed/github", index.base))
            .set("Authorization", &format!("Bearer {TOKEN}")),
        Some(&json!({ "repo": "acme/widget", "api_base": api_base, "token": "zerg-index-token" })),
    );
    assert_eq!(status, 202, "{reply}");
    let started = Instant::now();
    loop {
        let (_, body) = send(
            ureq::get(&format!("{}/feed/status", index.base))
                .set("Authorization", &format!("Bearer {TOKEN}")),
            None,
        );
        let run = body["repos"]["github:acme/widget"].clone();
        if run["state"] != "running" {
            break run;
        }
        assert!(started.elapsed() < Duration::from_mins(2));
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_github_import_that_the_daemon_did_not_take_is_imported_again() {
    let index = start();
    let (api_base, _) = mock_github();
    let daemon = |verb: &str| {
        let status = Command::new(cargo_bin("egregore"))
            .args(["daemon", verb])
            .args(if verb == "start" {
                &["--port", "0"][..]
            } else {
                &[][..]
            })
            .arg("--data-dir")
            .arg(&index.data_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("daemon runs");
        assert!(status.success(), "daemon {verb}");
    };
    daemon("stop");
    let failed = github_run(&index, &api_base);
    assert_eq!(failed["state"], "failed", "{failed}");
    daemon("start");
    let started = Instant::now();
    while active_metadata(&index.data_dir).unwrap_or(None).is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "daemon ready");
        thread::sleep(Duration::from_millis(100));
    }
    // The failed run kept no checkpoint, so the issue and the pull request
    // come again and reach the store.
    let done = github_run(&index, &api_base);
    assert_eq!(done["state"], "done", "{done}");
    assert!(count(&index, "Task") >= 2, "{done}");
}
