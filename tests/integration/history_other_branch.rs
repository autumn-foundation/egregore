//! Current-state lanes over a store that also holds a branch with newer
//! commits than the checkout HEAD (issue #779).
//!
//! An operator ingests the history of a feature branch, goes back to `main`
//! and ingests again into the same store. Every current-state lane must then
//! answer as it does over a store that only ever saw `main`.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use assert_cmd::Command as CargoCommand;

use super::history_head_view::{Fixture, LANES, fixture, git, run_on};

const DAY: &str = "2026-03-05T00:00:00Z";
const LATER: &str = "2026-03-06T00:00:00Z";

/// Lanes outside the head-view allow-list that answer at HEAD.
const OTHER_LANES: &[&[&str]] = &[
    &["blast-radius", "leaf"],
    &["panic-reach"],
    &["verification-coverage"],
    &["near-clones"],
    &["rename-slips"],
    &["undocumented", "--include-private"],
];

fn eg(args: &[&str]) {
    CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args(args)
        .assert()
        .success();
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8")
}

/// Replays the checked-out history and ingests it into `<root>/<store>`.
fn load(fx: &Fixture, store: &str, flags: &[&str]) -> PathBuf {
    let graph = fx.root.join("checkout.jsonl");
    let store = fx.root.join(store);
    let repo = fx.root.join("repo");
    eg(&[
        "scan-history",
        utf8(&repo),
        "--out",
        utf8(&graph),
        "--no-index",
    ]);
    let mut args = vec![
        "ingest",
        utf8(&graph),
        "--adapter",
        "embedded",
        "--no-index",
        "--data-dir",
        utf8(&store),
    ];
    args.extend(flags);
    eg(&args);
    store
}

/// Ingests a branch, then `trunk`, into one store, and `trunk` alone into
/// another. With `trunk_moves`, `trunk` has a commit that the branch lacks.
fn branch_then_trunk(trunk_moves: bool, flags: &[&str]) -> (Fixture, PathBuf, PathBuf) {
    let fx = fixture();
    let repo = fx.root.join("repo");
    let lib = fs::read_to_string(repo.join("src/lib.rs")).expect("lib.rs");
    if trunk_moves {
        fs::write(repo.join("src/more.rs"), "pub fn more() {}\n").expect("write");
        git(&repo, &["add", "-A"], DAY);
        git(&repo, &["commit", "-q", "-m", "trunk moves"], DAY);
        git(&repo, &["checkout", "-q", "-b", "feature", "HEAD~1"], DAY);
    } else {
        git(&repo, &["checkout", "-q", "-b", "feature"], DAY);
    }
    // Every symbol moves, `user` turns private, a file goes, another comes.
    let moved = lib.replace("pub fn user", "\n\n#[deprecated]\nfn user");
    fs::write(repo.join("src/lib.rs"), format!("//\n//\n{moved}")).expect("write");
    fs::remove_file(repo.join("src/shapes.rs")).expect("remove");
    fs::write(
        repo.join("src/only.rs"),
        "pub fn only() -> u32 {\n    crate::leaf()\n}\n",
    )
    .expect("write");
    git(&repo, &["add", "-A"], LATER);
    git(&repo, &["commit", "-q", "-m", "feature"], LATER);

    let both = load(&fx, "both", flags);
    git(&repo, &["checkout", "-q", "trunk"], LATER);
    assert_eq!(load(&fx, "both", flags), both);
    let alone = load(&fx, "alone", flags);
    (fx, both, alone)
}

/// Exit code and stdout of a lane; stderr counts what the store holds.
fn answer(fx: &Fixture, lane: &[&str], store: &Path, every: bool) -> String {
    let run = run_on(fx, lane, &["--data-dir", utf8(store)], every);
    let (answer, _) = run.split_once("--- stderr").expect("a stderr part");
    answer.to_owned()
}

fn assert_lanes_answer_trunk(trunk_moves: bool, flags: &[&str], every: bool) {
    let (fx, both, alone) = branch_then_trunk(trunk_moves, flags);
    let mut mismatches = Vec::new();
    for lane in LANES.iter().chain(OTHER_LANES) {
        // `symbols` also lists the branch's own code, as absent at HEAD.
        if lane[0] == "symbols" {
            continue;
        }
        let actual = answer(&fx, lane, &both, every);
        let expected = answer(&fx, lane, &alone, every);
        if actual != expected {
            mismatches.push(format!(
                "eg query {}\n=== both branches\n{actual}\n=== trunk alone\n{expected}",
                lane.join(" ")
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} lane(s) differ:\n{}",
        mismatches.len(),
        mismatches.join("\n\n")
    );
    let only = answer(&fx, &["symbol", "only::only"], &both, every);
    assert!(
        only.contains("\"status\":\"deleted\"") && only.contains("\"basis\":\"absent_at_head\""),
        "the branch's own code stays searchable, and is not live:\n{only}"
    );
}

#[test]
fn lanes_answer_trunk_when_the_ingested_branch_is_ahead_of_it() {
    assert_lanes_answer_trunk(false, &[], false);
}

#[test]
fn lanes_answer_trunk_when_both_branches_moved_on() {
    assert_lanes_answer_trunk(true, &[], false);
}

/// The lanes themselves pick the version at HEAD, also among every commit's.
#[test]
fn lanes_answer_trunk_from_a_full_rebuild() {
    assert_lanes_answer_trunk(true, &[], true);
}

#[test]
fn lanes_answer_trunk_from_versioned_history_behind_a_branch() {
    assert_lanes_answer_trunk(false, &["--history-versions"], false);
}

#[test]
fn lanes_answer_trunk_from_versioned_history_beside_a_branch() {
    assert_lanes_answer_trunk(true, &["--history-versions"], false);
}

/// The `(basis, removing commit, commit of the version shown)` of `name`.
fn deletion(fx: &Fixture, name: &str, source: &[&str]) -> (String, Option<String>, Option<String>) {
    let run = run_on(fx, &["symbol", name], source, false);
    let row = run
        .lines()
        .find(|line| line.contains("\"status\":\"deleted\""))
        .unwrap_or_else(|| panic!("no deleted row for {name}:\n{run}"));
    let row: serde_json::Value = serde_json::from_str(row).expect("a JSON row");
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    (
        text(&row["deletion"]["basis"]).expect("a basis"),
        text(&row["deletion"]["deleted_in_commit"]),
        text(&row["git_commit"]),
    )
}

fn commit_file(repo: &Path, file: &str, text: &str, date: &str) -> String {
    fs::write(repo.join(file), text).expect("write");
    git(repo, &["add", "-A"], date);
    git(repo, &["commit", "-q", "-m", file], date);
    head(repo)
}

fn head(repo: &Path) -> String {
    let sha = git_command(repo, &["rev-parse", "HEAD"]);
    sha.trim().to_owned()
}

fn git_command(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).expect("utf-8")
}

/// `trunk` removes `old`. `feature`, cut before that, edits `old`, removes it
/// later when `branch_removes`, and adds and removes `wip`. Returns the last
/// commit of `trunk` with `old`, and the one that removed it.
fn both_remove(fx: &Fixture, branch_removes: bool) -> (String, String) {
    let repo = fx.root.join("repo");
    let base = commit_file(&repo, "src/gone.rs", "pub fn old() {}\n", DAY);
    let removed = commit_file(&repo, "src/gone.rs", "//\n", DAY);
    git(&repo, &["checkout", "-q", "-b", "feature", &base], LATER);
    let edited = "pub fn old() { let _ = 1; }\n";
    commit_file(&repo, "src/gone.rs", edited, LATER);
    commit_file(&repo, "src/wip.rs", "pub fn wip() {}\n", LATER);
    commit_file(&repo, "src/wip.rs", "//\n", LATER);
    if branch_removes {
        commit_file(&repo, "src/gone.rs", "// gone\n", LATER);
    }
    (base, removed)
}

fn assert_removals_are_of_trunk(branch_removes: bool, flags: &[&str]) {
    let fx = fixture();
    let (base, removed) = both_remove(&fx, branch_removes);
    let store = load(&fx, "both", flags);
    let branch = fs::read_to_string(fx.root.join("checkout.jsonl")).expect("graph");
    git(&fx.root.join("repo"), &["checkout", "-q", "trunk"], LATER);
    load(&fx, "both", flags);
    let trunk = fs::read_to_string(fx.root.join("checkout.jsonl")).expect("graph");
    let appended = fx.root.join("appended.jsonl");
    fs::write(&appended, branch + &trunk).expect("write");

    for source in [["--data-dir", utf8(&store)], ["--graph", utf8(&appended)]] {
        assert_eq!(
            deletion(&fx, "gone::old", &source),
            (
                "commit".to_owned(),
                Some(removed.clone()),
                Some(base.clone())
            ),
            "{source:?}"
        );
        let (basis, commit, _) = deletion(&fx, "wip::wip", &source);
        assert_eq!((basis.as_str(), commit), ("absent_at_head", None));
    }
}

/// Issue #838: the removing commit is one that leads to `HEAD`.
#[test]
fn a_deletion_names_the_commit_of_trunk_not_the_later_one_of_a_branch() {
    assert_removals_are_of_trunk(true, &[]);
}

#[test]
fn a_deletion_names_the_commit_of_trunk_when_a_branch_still_has_the_code() {
    assert_removals_are_of_trunk(false, &[]);
}

#[test]
fn a_deletion_names_the_commit_of_trunk_from_versioned_history() {
    assert_removals_are_of_trunk(true, &["--history-versions"]);
}

/// After a merge, the removal on the branch leads to `HEAD` too.
#[test]
fn a_deletion_names_the_commit_of_a_merged_branch() {
    let fx = fixture();
    let repo = fx.root.join("repo");
    git(&repo, &["checkout", "-q", "-b", "feature"], DAY);
    commit_file(&repo, "src/wip.rs", "pub fn wip() {}\n", DAY);
    let removed = commit_file(&repo, "src/wip.rs", "//\n", DAY);
    git(&repo, &["checkout", "-q", "trunk"], LATER);
    commit_file(&repo, "src/more.rs", "pub fn more() {}\n", LATER);
    let merge = ["merge", "-q", "--no-ff", "-m", "merge", "feature"];
    git(&repo, &merge, LATER);
    let store = load(&fx, "both", &[]);
    let (basis, commit, _) = deletion(&fx, "wip::wip", &["--data-dir", utf8(&store)]);
    assert_eq!((basis.as_str(), commit), ("commit", Some(removed)));
}

/// The everyday commands. `trunk` has a commit that the branch lacks, so the
/// refresh replays nothing and the store does not know what leads to `HEAD`.
#[test]
fn a_refresh_on_another_line_names_no_commit_of_the_branch() {
    for trunk_moves in [false, true] {
        let fx = fixture();
        let repo = fx.root.join("repo");
        let store = fx.root.join("store");
        git(&repo, &["checkout", "-q", "-b", "feature"], DAY);
        commit_file(&repo, "src/wip.rs", "pub fn wip() {}\n", DAY);
        commit_file(&repo, "src/wip.rs", "//\n", DAY);
        let (repo_arg, store_arg) = (utf8(&repo), utf8(&store));
        eg(&["init", repo_arg, "--data-dir", store_arg]);
        git(&repo, &["checkout", "-q", "trunk"], LATER);
        if trunk_moves {
            commit_file(&repo, "src/more.rs", "pub fn more() {}\n", LATER);
        }
        eg(&["refresh", repo_arg, "--data-dir", store_arg]);
        let (basis, commit, _) = deletion(&fx, "wip::wip", &["--data-dir", store_arg]);
        assert_eq!(
            (basis.as_str(), commit),
            ("absent_at_head", None),
            "trunk moves: {trunk_moves}"
        );
    }
}

/// Nothing connects a window to `HEAD` across a gap, so the store cannot tell
/// it from a line that was abandoned.
#[test]
fn a_removal_before_a_gap_in_the_history_is_not_called_the_removing_commit() {
    let fx = fixture();
    let repo = fx.root.join("repo");
    commit_file(&repo, "src/gone.rs", "pub fn old() {}\n", DAY);
    commit_file(&repo, "src/gone.rs", "//\n", DAY);
    let store = load(&fx, "both", &[]);
    commit_file(&repo, "src/more.rs", "pub fn more() {}\n", LATER);
    commit_file(&repo, "src/more.rs", "pub fn most() {}\n", LATER);
    let graph = fx.root.join("window.jsonl");
    let (graph, store) = (utf8(&graph), utf8(&store));
    let window = ["--max-commits", "1", "--no-index"];
    eg(&[&["scan-history", utf8(&repo), "--out", graph], &window[..]].concat());
    let ingest = ["ingest", graph, "--adapter", "embedded", "--no-index"];
    eg(&[&ingest[..], &["--data-dir", store]].concat());
    let (basis, commit, _) = deletion(&fx, "gone::old", &["--data-dir", store]);
    assert_eq!((basis.as_str(), commit), ("absent_at_head", None));
}
