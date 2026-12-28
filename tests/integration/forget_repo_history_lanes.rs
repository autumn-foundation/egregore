//! Issue #561: after `eg forget-repo --confirm` on a `scan-history` store,
//! the union-corpus reads of `query subsystem --all-history`,
//! `query complexity` (union by default), and `query near-clones --all-history`
//! (and `query file --all-history`) must not answer with the evicted
//! repository's code. Issue #472 fixed the
//! same residual for `symbol` / `context` / `deps` / `transitive-callers`.
//!
//! The store is built the default way (real Git repos, `scan-history`,
//! embedded ingest) so the temporal snapshots are the ones operators get.
#![allow(missing_docs)]

use std::{
    path::Path,
    process::{Command as StdCommand, Stdio},
};

use assert_cmd::Command;

fn git(repo: &Path, args: &[&str], date: Option<&str>) {
    let mut command = StdCommand::new("git");
    command.arg("-C").arg(repo).args(args).stdin(Stdio::null());
    if let Some(date) = date {
        command
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = command.output().expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let output = StdCommand::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    String::from_utf8(output.stdout)
        .expect("utf-8 git output")
        .trim()
        .to_owned()
}

/// Runs `eg` and returns `(exit code, stdout)`; the caller decides what a
/// non-zero exit means (a lane with nothing to answer exits 2).
fn eg(args: &[&str]) -> (i32, String) {
    let output = Command::cargo_bin("eg")
        .expect("eg binary")
        .args(args)
        .output()
        .expect("eg should run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8(output.stdout).expect("utf-8 stdout"),
    )
}

fn eg_ok(args: &[&str]) -> String {
    let (code, stdout) = eg(args);
    assert_eq!(code, 0, "eg {args:?} failed: {stdout}");
    stdout
}

/// One single-commit repository whose `lib.rs` defines `function`, scanned
/// with `scan-history` and ingested into `store`.
fn add_repo(root: &Path, store: &Path, name: &str, function: &str, date: &str) {
    let source = format!("pub fn {function}(x: u32) -> u32 {{ if x > 1 {{ x }} else {{ 0 }} }}\n");
    add_repo_with(root, store, name, &source, date, &[]);
}

/// [`add_repo`] for any `source`, by the author `<name>@example.com`.
/// `ingest_args` go to `eg ingest`.
fn add_repo_with(
    root: &Path,
    store: &Path,
    name: &str,
    source: &str,
    date: &str,
    ingest_args: &[&str],
) {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"], None);
    git(&repo, &["config", "user.name", name], None);
    let email = format!("{name}@example.com");
    git(&repo, &["config", "user.email", &email], None);
    std::fs::write(repo.join("lib.rs"), source).expect("write lib.rs");
    git(&repo, &["add", "lib.rs"], None);
    git(&repo, &["commit", "-q", "-m", "c1"], Some(date));

    let graph = root.join(format!("{name}.jsonl"));
    let (repo_arg, graph_arg, store_arg) = (
        repo.to_str().expect("utf-8 path"),
        graph.to_str().expect("utf-8 path"),
        store.to_str().expect("utf-8 path"),
    );
    eg_ok(&["scan-history", repo_arg, "--out", graph_arg]);
    let mut ingest = vec![
        "ingest",
        graph_arg,
        "--adapter",
        "embedded",
        "--data-dir",
        store_arg,
    ];
    ingest.extend_from_slice(ingest_args);
    eg_ok(&ingest);
}

/// The three lanes from the issue plus `query file --all-history`, which the
/// fix's sweep found leaking the same way. Near-clones stays last: it is the
/// one lane with nothing left to answer once the pair's partner is evicted.
const LANES: [(&str, &[&str]); 4] = [
    (
        "subsystem --all-history",
        &["subsystem", "lib.rs", "--all-history"],
    ),
    ("complexity (default union)", &["complexity"]),
    ("file --all-history", &["file", "lib.rs", "--all-history"]),
    (
        "near-clones --all-history",
        &[
            "near-clones",
            "--min-tokens",
            "10",
            "--min-similarity",
            "50",
            "--rename-insensitive",
            "--all-history",
        ],
    ),
];

fn query(store: &Path, args: &[&str]) -> (i32, String) {
    let mut full = vec!["query"];
    full.extend_from_slice(args);
    full.extend_from_slice(&["--data-dir", store.to_str().expect("utf-8 path")]);
    eg(&full)
}

#[test]
fn evicted_repo_leaves_union_corpus_lanes_on_a_scan_history_store() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = temp.path().join("st");
    add_repo(
        temp.path(),
        &store,
        "keep",
        "kept_fn",
        "2026-01-01T00:00:00Z",
    );
    add_repo(
        temp.path(),
        &store,
        "gone",
        "gone_fn",
        "2026-01-02T00:00:00Z",
    );

    // Before eviction every lane sees the soon-to-be-evicted repository, so
    // the assertions below are not vacuous.
    for (lane, args) in LANES {
        let (code, stdout) = query(&store, args);
        assert_eq!(code, 0, "{lane} answers before eviction: {stdout}");
        assert!(
            stdout.contains("gone_fn"),
            "{lane} sees gone_fn before eviction: {stdout}"
        );
    }

    let root_commit = git_stdout(
        &temp.path().join("gone"),
        &["rev-list", "--max-parents=0", "HEAD"],
    );
    eg_ok(&[
        "forget-repo",
        &root_commit,
        "--data-dir",
        store.to_str().expect("utf-8 path"),
        "--reason",
        "test",
        "--transaction-time",
        "2026-04-01T00:00:00Z",
        "--confirm",
    ]);

    for (lane, args) in LANES {
        let (code, stdout) = query(&store, args);
        assert!(
            !stdout.contains("gone_fn"),
            "{lane} must not answer with the evicted repository (exit {code}): {stdout}"
        );
    }

    // The co-resident repository still answers on the lanes that rank or
    // list single symbols (near-clones needs a pair, which is now gone).
    for (lane, args) in &LANES[..3] {
        let (code, stdout) = query(&store, args);
        assert_eq!(code, 0, "{lane} still answers after eviction: {stdout}");
        assert!(
            stdout.contains("kept_fn"),
            "{lane} keeps the co-resident repository: {stdout}"
        );
    }

    // History is preserved: an explicit `--at <commit>` read still resolves
    // the evicted snapshot (docs/cli/forget-repo.md).
    let gone_head = git_stdout(&temp.path().join("gone"), &["rev-parse", "HEAD"]);
    let (code, stdout) = query(&store, &["symbol", "gone_fn", "--at", &gone_head]);
    assert_eq!(
        code, 0,
        "--at still resolves the evicted snapshot: {stdout}"
    );
    assert!(stdout.contains("gone_fn"), "{stdout}");
}

/// The lanes that still answered with the evicted repository after #472 and
/// #561. Each took the store as it is read, with no eviction check of its own.
const UNCHECKED_LANES: [&[&str]; 11] = [
    &["ownership"],
    &["ownership", "lib.rs"],
    &["belief-timeline", "gone_fn"],
    &["diagram", "gone_fn"],
    &["debt-markers", "--all-history"],
    &["deps", "gone_fn", "--all-history"],
    &["transitive-callees", "gone_fn", "--all-history"],
    &["transitive-callers", "gone_helper", "--all-history"],
    &["path", "gone_fn", "gone_helper", "--all-history"],
    &["blast-radius", "gone_fn", "--all-history"],
    &["change-impact", "gone_helper", "--all-history"],
];

/// The record ID of the node called `name` in the graph file of `repo`.
fn record_id(root: &Path, repo: &str, name: &str) -> String {
    let graph = std::fs::read_to_string(root.join(format!("{repo}.jsonl"))).expect("graph");
    graph
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("record"))
        .find(|record| record["name"] == name)
        .and_then(|record| record["id"].as_str().map(str::to_owned))
        .expect("record of the name")
}

/// Asserts that no lane, and no file made to leave the machine, holds
/// anything of `gone` after its eviction.
fn assert_eviction_reaches_every_answer(ingest_args: &[&str]) {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path();
    let store = root.join("st");
    let store_arg = store.to_str().expect("utf-8 path");
    for (name, date) in [
        ("kept", "2026-01-01T00:00:00Z"),
        ("gone", "2026-01-02T00:00:00Z"),
    ] {
        let source = format!(
            "pub fn {name}_fn() -> u32 {{ {name}_helper() }}\n\
             // TODO: {name}_note\n\
             pub fn {name}_helper() -> u32 {{ 1 }}\n"
        );
        add_repo_with(root, &store, name, &source, date, ingest_args);
    }

    // What a lane can say about `gone`. The operator types `gone_fn` or
    // `gone_helper`, so an echo of the argument alone is no answer.
    let gone_ids = [
        record_id(root, "gone", "gone_fn"),
        record_id(root, "gone", "gone_helper"),
    ];
    let says_gone = |stdout: &str| {
        ["gone@example.com", "gone_note", "lib.rs#gone_fn"]
            .into_iter()
            .chain(gone_ids.iter().map(String::as_str))
            .any(|sentinel| stdout.contains(sentinel))
    };
    let bundle = root.join("bundle.json");
    let export_bundle = || {
        let _ = std::fs::remove_file(&bundle);
        eg(&[
            "bundle",
            "export",
            "--root-selector",
            "symbol:gone_fn",
            "--data-dir",
            store_arg,
            "--out",
            bundle.to_str().expect("utf-8 path"),
        ]);
        std::fs::read_to_string(&bundle).unwrap_or_default()
    };
    let scip = root.join("index.scip");
    let export_scip = || {
        let scip_arg = scip.to_str().expect("utf-8 path");
        eg_ok(&["export", "scip", "--data-dir", store_arg, "--out", scip_arg]);
        String::from_utf8_lossy(&std::fs::read(&scip).expect("scip index")).into_owned()
    };

    for lane in UNCHECKED_LANES {
        let (code, stdout) = query(&store, lane);
        assert!(
            says_gone(&stdout),
            "{lane:?} answers before eviction (exit {code}): {stdout}"
        );
    }
    assert!(says_gone(&export_bundle()), "the bundle before eviction");
    assert!(export_scip().contains("gone_fn"), "the index before it");

    let gone = root.join("gone");
    let root_commit = git_stdout(&gone, &["rev-list", "--max-parents=0", "HEAD"]);
    eg_ok(&[
        "forget-repo",
        &root_commit,
        "--data-dir",
        store_arg,
        "--reason",
        "offboarded",
        "--confirm",
    ]);

    let mut leaks = Vec::new();
    for lane in UNCHECKED_LANES {
        let (_, stdout) = query(&store, lane);
        if says_gone(&stdout) {
            leaks.push(format!("query {}", lane.join(" ")));
        }
    }
    if says_gone(&export_bundle()) {
        leaks.push("bundle export".to_owned());
    }
    let index = export_scip();
    if index.contains("gone_fn") {
        leaks.push("export scip".to_owned());
    }
    assert!(
        leaks.is_empty(),
        "these still hold the evicted repository:\n{}",
        leaks.join("\n")
    );

    // The other repository still answers.
    assert!(index.contains("kept_fn"), "{index}");
    let (code, stdout) = query(&store, &["ownership"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("kept@example.com"), "{stdout}");

    // A read that names the commit still sees the history (issue #231).
    let head = git_stdout(&gone, &["rev-parse", "HEAD"]);
    for lane in [["ownership", "lib.rs"], ["deps", "gone_fn"]] {
        let (code, stdout) = query(&store, &[lane[0], lane[1], "--at", &head]);
        assert_eq!(code, 0, "{lane:?} --at: {stdout}");
        assert!(says_gone(&stdout), "{lane:?} --at: {stdout}");
    }
}

#[test]
fn eviction_reaches_every_answer_over_a_history_of_copies() {
    assert_eviction_reaches_every_answer(&[]);
}

#[test]
fn eviction_reaches_every_answer_over_a_history_of_versions() {
    assert_eviction_reaches_every_answer(&["--history-versions"]);
}
