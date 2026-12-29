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
