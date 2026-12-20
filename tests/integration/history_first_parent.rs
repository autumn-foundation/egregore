#![allow(missing_docs)]

//! First-parent history replay (issue #651).
//!
//! A topo-order replay delta-encodes each commit against the commit replayed
//! just before it. On a history whose branches fork from an old trunk and
//! merge late, that commit is often not a parent, so a small merge re-emits
//! most of the tree. `scan-history --first-parent` replays only the trunk's
//! first-parent chain, so every delta base is the first parent, and a merge
//! records only what it brought into the trunk.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::{Command, Stdio},
};

use aletheia_egregore::history::{
    HistoryWalk, HistoryWindow, ReplayMode, write_repository_history_jsonl,
    write_repository_history_jsonl_with_mode,
};
use serde_json::Value;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-03-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-03-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn write(repo: &Path, relative: &str, contents: &str) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
}

fn dated(repo: &Path, args: &[&str], day: u32) {
    let date = format!("2026-03-{day:02}T00:00:00Z");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .stdin(Stdio::null())
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(repo: &Path, message: &str, day: u32) -> String {
    git(repo, &["add", "-A"]);
    dated(repo, &["commit", "-q", "-m", message], day);
    git(repo, &["rev-parse", "HEAD"])
}

/// The commits of the fixture, by role.
struct Shas {
    c1: String,
    feature: String,
    c2: String,
    c3: String,
    merge: String,
    c4: String,
}

/// The first part of the history: a trunk commit, a feature branch from
/// it, and a trunk commit that the branch does not have.
fn seed_first_part(repo: &Path) -> (String, String, String) {
    fs::create_dir_all(repo).expect("repo dir");
    git(repo, &["init", "-q", "-b", "trunk"]);
    git(repo, &["config", "user.email", "codegraph@example.invalid"]);
    git(repo, &["config", "user.name", "Codegraph"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    write(
        repo,
        "Cargo.toml",
        "[package]\nname = \"walk\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo,
        "src/lib.rs",
        "pub mod util;\npub fn entry() -> u32 { util::one() }\n",
    );
    write(repo, "src/util.rs", "pub fn one() -> u32 { 1 }\n");
    let c1 = commit(repo, "seed", 1);
    git(repo, &["checkout", "-q", "-b", "feature"]);
    write(repo, "src/feature.rs", "pub fn shiny() -> u32 { 7 }\n");
    let feature = commit(repo, "feature", 2);
    git(repo, &["checkout", "-q", "trunk"]);
    write(
        repo,
        "src/util.rs",
        "pub fn one() -> u32 { 1 }\npub fn two() -> u32 { one() + one() }\n",
    );
    let c2 = commit(repo, "trunk grows", 3);
    (c1, feature, c2)
}

/// The rest: another trunk commit, the late merge of the feature branch,
/// and a trunk commit after it.
fn seed_second_part(repo: &Path) -> (String, String, String) {
    write(
        repo,
        "src/other.rs",
        "pub fn other() -> u32 { crate::util::two() }\n",
    );
    write(
        repo,
        "src/lib.rs",
        "pub mod other;\npub mod util;\npub fn entry() -> u32 { util::one() }\n",
    );
    let c3 = commit(repo, "trunk adds other", 4);
    dated(
        repo,
        &["merge", "-q", "--no-ff", "-m", "merge feature", "feature"],
        5,
    );
    let merge = git(repo, &["rev-parse", "HEAD"]);
    write(
        repo,
        "src/lib.rs",
        "pub mod feature;\npub mod other;\npub mod util;\npub fn entry() -> u32 { util::one() + feature::shiny() }\n",
    );
    let c4 = commit(repo, "use the feature", 6);
    (c3, merge, c4)
}

fn seed(repo: &Path) -> Shas {
    let (c1, feature, c2) = seed_first_part(repo);
    let (c3, merge, c4) = seed_second_part(repo);
    Shas {
        c1,
        feature,
        c2,
        c3,
        merge,
        c4,
    }
}

fn streamed(repo: &Path, window: &HistoryWindow, walk: HistoryWalk) -> String {
    let out_dir = tempfile::tempdir().expect("out dir");
    let out = out_dir.path().join("history.jsonl");
    write_repository_history_jsonl(repo, None, window, walk, false, &out, usize::MAX)
        .expect("streamed replay");
    fs::read_to_string(&out).expect("read output")
}

fn values(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect()
}

fn of_kind<'a>(records: &'a [Value], kind: &str) -> Vec<&'a Value> {
    records
        .iter()
        .filter(|record| record["kind"] == kind)
        .collect()
}

/// Each replayed commit with the base of its delta.
fn delta_bases(records: &[Value]) -> BTreeMap<String, Option<String>> {
    of_kind(records, "Commit")
        .into_iter()
        .map(|commit| {
            (
                commit["name"].as_str().expect("sha").to_owned(),
                commit["history_delta"]["base_commit"]
                    .as_str()
                    .map(str::to_owned),
            )
        })
        .collect()
}

/// The paths of the `Change` records stamped with `sha`.
fn changed_paths(records: &[Value], sha: &str) -> BTreeSet<String> {
    of_kind(records, "Change")
        .into_iter()
        .filter(|change| change["temporal"]["git_commit"] == sha)
        .map(|change| {
            change["repo_relative_path"]
                .as_str()
                .expect("path")
                .to_owned()
        })
        .collect()
}

fn eg(args: &[&str]) -> (String, String, i32) {
    let output = assert_cmd::Command::cargo_bin("egregore")
        .expect("binary")
        .args(args)
        .output()
        .expect("run eg");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

fn path_arg(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

fn scan_history(repo: &Path, out: &Path, extra: &[&str]) -> (String, i32) {
    let mut args = vec![
        "scan-history",
        path_arg(repo),
        "--out",
        path_arg(out),
        "--no-index",
    ];
    args.extend(extra);
    let (_, stderr, code) = eg(&args);
    (stderr, code)
}

#[test]
fn a_topo_replay_encodes_some_commit_against_a_commit_that_is_not_its_parent() {
    // The fixture shows the cost that `--first-parent` removes: in topo
    // order, a trunk commit or the merge is encoded against the branch.
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let shas = seed(&repo);
    let records = values(&streamed(&repo, &HistoryWindow::Full, HistoryWalk::Topo));
    let bases = delta_bases(&records);
    assert_eq!(bases.len(), 6, "topo replays the branch commit too");
    let first_parent: BTreeMap<&str, &str> = [
        (shas.c2.as_str(), shas.c1.as_str()),
        (shas.c3.as_str(), shas.c2.as_str()),
        (shas.merge.as_str(), shas.c3.as_str()),
        (shas.c4.as_str(), shas.merge.as_str()),
    ]
    .into_iter()
    .collect();
    assert!(
        first_parent
            .iter()
            .any(|(sha, parent)| bases[*sha].as_deref() != Some(*parent)),
        "some trunk commit is encoded against the branch: {bases:?}"
    );
}

#[test]
fn a_first_parent_replay_walks_the_trunk_and_encodes_each_commit_against_its_first_parent() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let shas = seed(&repo);
    let text = streamed(&repo, &HistoryWindow::Full, HistoryWalk::FirstParent);
    let records = values(&text);
    let bases = delta_bases(&records);
    let want: BTreeMap<String, Option<String>> = [
        (shas.c1.clone(), None),
        (shas.c2.clone(), Some(shas.c1.clone())),
        (shas.c3.clone(), Some(shas.c2.clone())),
        (shas.merge.clone(), Some(shas.c3.clone())),
        (shas.c4.clone(), Some(shas.merge.clone())),
    ]
    .into_iter()
    .collect();
    assert_eq!(bases, want, "the branch commit is not replayed");
    assert!(!bases.contains_key(&shas.feature));

    // The merge records what it brought into the trunk: the feature file,
    // not the trunk files that its second parent lacks.
    assert_eq!(
        changed_paths(&records, &shas.merge),
        BTreeSet::from(["src/feature.rs".to_owned()])
    );

    // No edge points at a commit that was not replayed: the second parent
    // of the merge has no node, so it has no PARENT_OF edge either.
    let ids: BTreeSet<&str> = records
        .iter()
        .filter(|record| record["record_type"] == "node")
        .map(|record| record["id"].as_str().expect("id"))
        .collect();
    for edge in records.iter().filter(|r| r["record_type"] == "edge") {
        for end in ["source", "target"] {
            let id = edge[end].as_str().expect("endpoint");
            assert!(
                ids.contains(id),
                "{} edge {} dangles at {id}",
                edge["label"],
                edge["id"]
            );
        }
    }

    // The tip says how the history was walked, so a resume walks it alike.
    let tips = of_kind(&records, "HistoryReplayTip");
    assert_eq!(tips.len(), 1);
    assert_eq!(tips[0]["history_replay_tip"]["first_parent"], true);
    assert_eq!(tips[0]["history_replay_tip"]["covered_commit_count"], 5);
}

#[test]
fn a_topo_replay_writes_no_walk_field() {
    // The default output keeps its bytes: no `first_parent` key anywhere.
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed(&repo);
    let text = streamed(&repo, &HistoryWindow::Full, HistoryWalk::Topo);
    assert!(!text.contains("first_parent"));
}

#[test]
fn both_walks_agree_on_the_head_tree() {
    // The walk changes which commits are replayed, never what the head
    // commit's tree holds.
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let shas = seed(&repo);
    let head_facts = |walk: HistoryWalk| -> BTreeSet<String> {
        let text = streamed(&repo, &HistoryWindow::Full, walk);
        let records = aletheia_egregore::adapters::records_from_jsonl(&text).expect("parse");
        aletheia_egregore::history_delta::materialize(records)
            .into_iter()
            .filter_map(|record| {
                let value = serde_json::to_value(&record).expect("value");
                let tree_fact = matches!(
                    value["kind"].as_str().or_else(|| value["label"].as_str()),
                    Some("File" | "Module" | "Symbol" | "CALLS" | "DEFINES" | "CONTAINS")
                );
                (tree_fact && value["temporal"]["git_commit"] == shas.c4.as_str())
                    .then(|| value["id"].as_str().expect("id").to_owned())
            })
            .collect()
    };
    let topo = head_facts(HistoryWalk::Topo);
    let first_parent = head_facts(HistoryWalk::FirstParent);
    assert!(topo.len() > 5, "the head tree has facts: {}", topo.len());
    // CONTAINS edges from the commit to its changes are per commit and the
    // merge's differ, but the head commit's tree facts are the same set.
    assert_eq!(topo, first_parent);
}

#[test]
fn the_cached_and_the_reference_first_parent_replays_write_the_same_bytes() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed(&repo);
    let run = |mode: ReplayMode| {
        let out = temp.path().join(format!("{mode:?}.jsonl"));
        write_repository_history_jsonl_with_mode(
            &repo,
            None,
            &HistoryWindow::Full,
            HistoryWalk::FirstParent,
            false,
            &out,
            usize::MAX,
            mode,
        )
        .expect("replay");
        fs::read_to_string(&out).expect("read")
    };
    assert_eq!(run(ReplayMode::UnitCached), run(ReplayMode::Full));
}

#[test]
fn a_first_parent_window_counts_trunk_commits_and_says_so() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let shas = seed(&repo);
    let records = values(&streamed(
        &repo,
        &HistoryWindow::Count { max_commits: 3 },
        HistoryWalk::FirstParent,
    ));
    let replayed: BTreeSet<String> = delta_bases(&records).into_keys().collect();
    assert_eq!(
        replayed,
        BTreeSet::from([shas.c3.clone(), shas.merge.clone(), shas.c4])
    );
    let windows = of_kind(&records, "HistoryReplayWindow");
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["history_replay_window"]["first_parent"], true);
    // A topo window of the same size is a different node.
    let topo = values(&streamed(
        &repo,
        &HistoryWindow::Count { max_commits: 3 },
        HistoryWalk::Topo,
    ));
    assert_ne!(
        of_kind(&topo, "HistoryReplayWindow")[0]["id"],
        windows[0]["id"]
    );
}

#[test]
fn a_first_parent_resume_writes_the_bytes_of_a_fresh_first_parent_replay() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let frontier = temp.path().join("frontier.jsonl");
    let (stderr, code) = scan_history(&repo, &frontier, &["--first-parent"]);
    assert_eq!(code, 0, "{stderr}");
    seed_second_part(&repo);

    let resumed = temp.path().join("resumed.jsonl");
    let (stderr, code) = scan_history(
        &repo,
        &resumed,
        &["--first-parent", "--resume-from", path_arg(&frontier)],
    );
    assert_eq!(code, 0, "{stderr}");
    // The resume reads three trunk commits after the tip: c3, the merge and
    // c4. The branch commit is not one of them.
    assert!(stderr.contains("\"processed\":3"), "{stderr}");
    let fresh = temp.path().join("fresh.jsonl");
    let (stderr, code) = scan_history(&repo, &fresh, &["--first-parent"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        fs::read_to_string(&resumed).expect("resumed"),
        fs::read_to_string(&fresh).expect("fresh")
    );
}

#[test]
fn a_resume_refuses_a_frontier_of_the_other_walk() {
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    let topo = temp.path().join("topo.jsonl");
    let first_parent = temp.path().join("first-parent.jsonl");
    assert_eq!(scan_history(&repo, &topo, &[]).1, 0);
    assert_eq!(scan_history(&repo, &first_parent, &["--first-parent"]).1, 0);
    seed_second_part(&repo);

    let out = temp.path().join("out.jsonl");
    for (frontier, extra) in [(&topo, vec!["--first-parent"]), (&first_parent, vec![])] {
        let mut args = extra.clone();
        args.extend(["--resume-from", path_arg(frontier)]);
        let (stderr, code) = scan_history(&repo, &out, &args);
        assert_eq!(code, 2, "{stderr}");
        assert!(
            stderr.contains("\"code\":\"history_walk_mismatch\""),
            "{stderr}"
        );
        assert!(!out.exists(), "a refused resume writes nothing");
    }
}

#[test]
fn a_first_parent_resume_refuses_a_tip_that_left_the_trunk() {
    // A frontier made on a branch that later merges as HEAD's second
    // parent: its tip is an ancestor of HEAD but not on HEAD's first-parent
    // chain, so a fresh first-parent replay never visits it.
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    seed_first_part(&repo);
    git(&repo, &["checkout", "-q", "feature"]);
    let frontier = temp.path().join("frontier.jsonl");
    let (stderr, code) = scan_history(&repo, &frontier, &["--first-parent"]);
    assert_eq!(code, 0, "{stderr}");
    git(&repo, &["checkout", "-q", "trunk"]);
    seed_second_part(&repo);

    let out = temp.path().join("out.jsonl");
    let (stderr, code) = scan_history(
        &repo,
        &out,
        &["--first-parent", "--resume-from", path_arg(&frontier)],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("\"code\":\"history_tip_off_trunk\""),
        "{stderr}"
    );
    assert!(!out.exists(), "a refused resume writes nothing");
}
