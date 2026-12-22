//! Current-state lanes over a `scan-history` window that ends before the
//! checkout HEAD (issue #616).
//!
//! `scan-history --to <rev>` stamps the checkout HEAD but never replays it.
//! The current state of such a graph is the state at the window's newest
//! commit, so every current-state lane must answer exactly as it does over the
//! same window replayed while that commit was checked out.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{fs, path::Path};

use assert_cmd::Command as CargoCommand;

use super::history_head_view::{Fixture, LANES, fixture, git, run_on};

const DAY: &str = "2026-03-05T00:00:00Z";

/// Current-state lanes outside the head-view allow-list.
const OTHER_LANES: &[&[&str]] = &[
    &["change-impact", "leaf"],
    &["blast-radius", "leaf"],
    &["evidence-path", "user", "leaf"],
    &["panic-reach"],
    &["unsafe-reach"],
    &["undocumented", "--include-private"],
    &["who", "user"],
    &["who", "old::legacy"],
    &["symbol", "user", "--as-of", "2026-03-03T12:00:00Z"],
    &["who", "user", "--as-of", "2026-03-03T12:00:00Z"],
    &["ownership"],
    &["recency"],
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

/// Replays `window` of the fixture repository into `<root>/<name>`.
fn replay(fx: &Fixture, name: &str, window: &[&str]) -> std::path::PathBuf {
    let out = fx.root.join(name);
    let repo = fx.root.join("repo");
    let mut args = vec!["scan-history", utf8(&repo), "--out", utf8(&out)];
    args.extend(window);
    eg(&args);
    out
}

/// The window ending at `trunk~1`, replayed from trunk and then from a
/// checkout of that commit.
fn window_and_oracle(fx: &Fixture) -> (std::path::PathBuf, std::path::PathBuf) {
    let window = replay(fx, "window.jsonl", &["--to", "trunk~1"]);
    git(
        &fx.root.join("repo"),
        &["checkout", "-q", "--detach", "trunk~1"],
        DAY,
    );
    let oracle = replay(fx, "oracle.jsonl", &["--to", "trunk~1"]);
    (window, oracle)
}

fn assert_lanes_agree(fx: &Fixture, window: &[&str], oracle: &[&str]) {
    let mut mismatches = Vec::new();
    for lane in LANES.iter().chain(OTHER_LANES) {
        for every in [false, true] {
            let actual = run_on(fx, lane, window, every);
            let expected = run_on(fx, lane, oracle, every);
            if actual != expected {
                mismatches.push(format!(
                    "eg query {} (every={every})\n=== window\n{actual}\n=== oracle\n{expected}",
                    lane.join(" ")
                ));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} lane(s) differ:\n{}",
        mismatches.len(),
        mismatches.join("\n\n")
    );
}

#[test]
fn lanes_over_a_window_behind_head_answer_as_at_the_window_tip() {
    let fx = fixture();
    let (window, oracle) = window_and_oracle(&fx);
    assert_lanes_agree(
        &fx,
        &["--graph", utf8(&window)],
        &["--graph", utf8(&oracle)],
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn a_store_ingested_from_a_window_behind_head_reads_the_window_tip() {
    let fx = fixture();
    let window = replay(&fx, "window.jsonl", &["--to", "trunk~1"]);
    let store = fx.root.join("store");
    eg(&[
        "ingest",
        utf8(&window),
        "--adapter",
        "embedded",
        "--data-dir",
        utf8(&store),
    ]);
    let source = ["--data-dir", utf8(&store)];
    let live = run_on(&fx, &["symbol", "old::legacy"], &source, false);
    assert!(
        live.starts_with("exit: Some(0)") && !live.contains("\"deleted\""),
        "old::legacy is live at the window tip:\n{live}"
    );
    let file = run_on(&fx, &["file", "src/old.rs"], &source, false);
    assert!(file.starts_with("exit: Some(0)"), "{file}");
}

/// The issue's reproduction: a symbol unchanged at every commit, and a window
/// that ends one empty commit before HEAD.
#[test]
fn an_untouched_symbol_is_live_when_the_window_stops_before_an_empty_commit() {
    let fx = fixture();
    git(
        &fx.root.join("repo"),
        &["commit", "-q", "--allow-empty", "-m", "c5"],
        DAY,
    );
    let window = replay(&fx, "window.jsonl", &["--to", "HEAD~1"]);
    let source = ["--graph", utf8(&window)];

    let leaf = run_on(&fx, &["symbol", "leaf"], &source, false);
    assert!(
        leaf.starts_with("exit: Some(0)") && !leaf.contains("\"deleted\""),
        "leaf is live:\n{leaf}"
    );
    // Code removed inside the window is still marked deleted, by its commit.
    let legacy = run_on(&fx, &["symbol", "old::legacy"], &source, false);
    assert!(
        legacy.contains("\"status\":\"deleted\"") && legacy.contains("\"basis\":\"commit\""),
        "old::legacy is deleted at the window tip:\n{legacy}"
    );
}

/// A working-tree scan describes the checkout, so an older window beside it
/// must not bring back code the checkout no longer has.
#[test]
fn a_working_tree_scan_beside_a_window_still_speaks_for_the_checkout() {
    let fx = fixture();
    let window = replay(&fx, "window.jsonl", &["--to", "HEAD~1"]);
    let tree = fx.root.join("tree.jsonl");
    eg(&["scan", utf8(&fx.root.join("repo")), "--out", utf8(&tree)]);
    let both = fx.root.join("both.jsonl");
    fs::write(
        &both,
        fs::read_to_string(&window).expect("window") + &fs::read_to_string(&tree).expect("tree"),
    )
    .expect("write");
    let source = ["--graph", utf8(&both)];

    let legacy = run_on(&fx, &["symbol", "old::legacy"], &source, false);
    assert!(
        legacy.contains("\"status\":\"deleted\""),
        "the checkout has no old::legacy:\n{legacy}"
    );
    let gone = run_on(&fx, &["symbol", "gone"], &source, false);
    assert!(
        gone.starts_with("exit: Some(0)") && !gone.contains("\"deleted\""),
        "the checkout has gone() again:\n{gone}"
    );
}

/// A checkout with no source file left still speaks for itself: its scan holds
/// no `File`, and the older window must not make the deleted code live again.
#[test]
fn a_scan_of_an_emptied_checkout_keeps_the_window_code_deleted() {
    let fx = fixture();
    let repo = fx.root.join("repo");
    git(&repo, &["rm", "-q", "-r", "."], DAY);
    git(&repo, &["commit", "-q", "-m", "c5"], DAY);
    let window = replay(&fx, "window.jsonl", &["--to", "HEAD~1"]);
    let tree = fx.root.join("tree.jsonl");
    eg(&["scan", utf8(&repo), "--out", utf8(&tree)]);
    let tree = fs::read_to_string(&tree).expect("tree");
    assert!(!tree.contains("\"kind\":\"File\""), "{tree}");
    let both = fx.root.join("both.jsonl");
    fs::write(&both, fs::read_to_string(&window).expect("window") + &tree).expect("write");

    let leaf = run_on(&fx, &["symbol", "leaf"], &["--graph", utf8(&both)], false);
    assert!(
        leaf.contains("\"status\":\"deleted\""),
        "the checkout has no leaf:\n{leaf}"
    );
}
