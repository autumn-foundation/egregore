//! History windows and budgets for `eg query` (ADR 0016).
//!
//! Over a delta-encoded `scan-history` graph, a read that is not the head
//! view rebuilds only what it needs:
//!
//! - a lane pinned to a commit (`--at`, `--as-of`) or a `deltas` /
//!   `public-api-deltas` range rebuilds only those commits;
//! - history lanes rebuild only the record kinds they read;
//! - `--max-commits` / `--commits-since` cut any history read to a window;
//! - a read past `--history-budget` records is refused before it is built.
//!
//! The first two must not change an answer: each lane here runs twice, as
//! shipped and with `EGREGORE_HISTORY_VIEW=every` (the unbudgeted full
//! rebuild), and exit code, stdout and stderr must be byte-identical.
#![allow(missing_docs, clippy::doc_markdown)]

use std::process::Command;

use assert_cmd::Command as CargoCommand;

use super::history_head_view::{Fixture, fixture, run, run_on};

/// The fixture's commits, oldest first, as 12-digit prefixes.
fn shas(fx: &Fixture) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(fx.root.join("repo"))
        .args(["rev-list", "--reverse", "HEAD"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|sha| sha[..12].to_owned())
        .collect()
}

fn mismatches(fx: &Fixture, lanes: &[Vec<String>]) -> Vec<String> {
    let mut out = Vec::new();
    for lane in lanes {
        let args: Vec<&str> = lane.iter().map(String::as_str).collect();
        let shipped = run(fx, &args, false);
        let full = run(fx, &args, true);
        if shipped != full {
            out.push(format!(
                "eg query {}\n=== shipped\n{shipped}\n=== full rebuild\n{full}",
                lane.join(" ")
            ));
        }
    }
    out
}

fn lane(args: &[&str]) -> Vec<String> {
    args.iter().map(|&arg| arg.to_owned()).collect()
}

/// Lanes pinned to one commit, ranges, history lanes (record kinds only)
/// and `--all-history` reads, each with arguments that reach edited,
/// deleted and re-added code.
fn equivalent_lanes(fx: &Fixture) -> Vec<Vec<String>> {
    let c = shas(fx);
    let (c1, c2, c3, c4) = (&c[0], &c[1], &c[2], &c[3]);
    let mut lanes = Vec::new();
    for at in [c2, c3] {
        for args in [
            &["symbol", "user"][..],
            &["symbol", "legacy"],
            &["symbol", "gone"],
            &["file", "src/lib.rs"],
            &["transitive-callers", "leaf"],
            &["transitive-callees", "user"],
            &["deps", "user"],
            &["path", "user", "leaf"],
            &["who-constructs", "Widget"],
            &["uses", "src/lib.rs"],
            &["tests", "user"],
            &["implementors", "Area"],
            &["locate", "src/lib.rs:20"],
            &["at", "src/lib.rs:20"],
            &["unwrap-expect"],
            &["debt-markers"],
            &["risk-markers"],
            &["unsafe-sites"],
            &["suppressions"],
        ] {
            let mut pinned = lane(args);
            pinned.extend(["--at".to_owned(), at.clone()]);
            lanes.push(pinned);
        }
    }
    lanes.push(lane(&["symbol", "user", "--at", &c4[..7]]));
    lanes.push(lane(&["symbol", "user", "--at", "ffffffffffff"]));
    lanes.push(lane(&["symbol", "user", "--at", "not-a-sha"]));
    lanes.push(lane(&["symbol", "user", "--as-of", "2026-03-02T12:00:00Z"]));
    lanes.push(lane(&[
        "file",
        "src/old.rs",
        "--as-of",
        "2026-03-03T12:00:00Z",
    ]));
    lanes.push(lane(&["deps", "user", "--as-of", "2026-01-01T00:00:00Z"]));
    // A path history knows but the pinned commit lacks is absent at that
    // point, never an unknown path (Codex review on PR 625).
    lanes.push(lane(&["file", "src/old.rs", "--at", c4]));
    lanes.push(lane(&["locate", "src/old.rs:1", "--at", c4]));
    lanes.push(lane(&[
        "file",
        "src/old.rs",
        "--as-of",
        "2026-03-10T00:00:00Z",
    ]));
    for (base, head) in [(c1, c3), (c2, c4), (c1, c4), (c3, c4)] {
        lanes.push(lane(&["deltas", base, head]));
        lanes.push(lane(&["public-api-deltas", base, head]));
        lanes.push(lane(&["public-api-deltas", base, head, "--callers"]));
    }
    lanes.push(lane(&["deltas", c4, c1]));
    lanes.push(lane(&["deltas", "ffffffffffff", c4]));
    for args in [
        &["churn"][..],
        &["recency"],
        &["coupling", "src/lib.rs"],
        &["coupling", "src/lib.rs", "--base", c1, "--head", c4],
        &["coupling", "src/lib.rs", "--at", c3],
        &["lifeline", "user"],
        &["lifeline", "legacy"],
        &["lifeline", "gone"],
        &["ownership"],
        &["ownership", "src/lib.rs"],
        &["symbols", "*e*", "--all-history"],
        &["context", "user", "--all-history"],
        &["file", "src/lib.rs", "--all-history"],
        &["transitive-callers", "leaf", "--all-history"],
    ] {
        lanes.push(lane(args));
    }
    lanes
}

#[test]
fn targeted_and_class_narrowed_reads_answer_exactly_as_the_full_rebuild() {
    let fx = fixture();
    let differ = mismatches(&fx, &equivalent_lanes(&fx));
    assert!(
        differ.is_empty(),
        "{} lane(s) differ from the full rebuild:\n{}",
        differ.len(),
        differ.join("\n\n")
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn targeted_and_class_narrowed_reads_answer_exactly_as_the_full_rebuild_over_a_store() {
    let fx = fixture();
    let data_dir = fx.root.join("store");
    CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args([
            "ingest",
            fx.graph.to_str().expect("utf-8"),
            "--adapter",
            "embedded",
            "--data-dir",
            data_dir.to_str().expect("utf-8"),
        ])
        .assert()
        .success();
    let source = ["--data-dir", data_dir.to_str().expect("utf-8")];
    let mut differ = Vec::new();
    for lane in equivalent_lanes(&fx) {
        let args: Vec<&str> = lane.iter().map(String::as_str).collect();
        let shipped = run_on(&fx, &args, &source, false);
        let full = run_on(&fx, &args, &source, true);
        if shipped != full {
            differ.push(format!(
                "eg query {}\n=== shipped\n{shipped}\n=== full rebuild\n{full}",
                lane.join(" ")
            ));
        }
    }
    assert!(
        differ.is_empty(),
        "{} lane(s) differ from the full rebuild over a store:\n{}",
        differ.len(),
        differ.join("\n\n")
    );
}

/// Exit code and stdout of `eg query <args> --graph <fixture>`.
fn query(fx: &Fixture, args: &[&str]) -> (Option<i32>, serde_json::Value) {
    let output = CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .arg("query")
        .args(args)
        .args(["--graph", fx.graph.to_str().expect("utf-8")])
        .env_remove("EGREGORE_HISTORY_VIEW")
        .output()
        .expect("eg runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or_default();
    (
        output.status.code(),
        serde_json::from_str(first).unwrap_or(serde_json::Value::Null),
    )
}

#[test]
fn a_window_keeps_only_its_commits() {
    let fx = fixture();
    // The newest commit, by count and by time, is the same window: only the
    // echoed flag differs.
    let churn = |args: &[&str]| {
        let (_, mut answer) = query(&fx, args);
        if let Some(window) = answer["result"]["history_window"].as_object_mut() {
            window.remove("selector");
            window.remove("value");
        }
        answer
    };
    let newest = churn(&["churn", "--max-commits", "1"]);
    assert_eq!(
        newest,
        churn(&["churn", "--commits-since", "2026-03-04T00:00:00Z"])
    );
    assert_ne!(
        newest["result"]["files"],
        churn(&["churn"])["result"]["files"],
        "a window narrows churn"
    );
    // A window that covers every commit answers as no window, and says so.
    for args in [&["churn"][..], &["recency"], &["lifeline", "user"]] {
        let mut windowed: Vec<&str> = args.to_vec();
        windowed.extend(["--max-commits", "100"]);
        let (_, mut answer) = query(&fx, &windowed);
        let (_, unwindowed) = query(&fx, args);
        let holder = if answer["result"].is_object() {
            &mut answer["result"]
        } else {
            &mut answer
        };
        let window = holder
            .as_object_mut()
            .and_then(|answer| answer.remove("history_window"))
            .expect("a windowed answer discloses its window");
        assert_eq!(window["commit_count"], window["total_commit_count"]);
        assert_eq!(answer, unwindowed, "eg query {}", args.join(" "));
    }
    // `gone` is deleted at the second commit and comes back at the third; a
    // window of the newest commit sees neither event.
    let (code, newest_only) = query(&fx, &["lifeline", "gone", "--max-commits", "1"]);
    let (_, all) = query(&fx, &["lifeline", "gone"]);
    assert_eq!(code, Some(0), "{newest_only}");
    assert_ne!(newest_only, all);
}

#[test]
fn an_over_budget_read_is_refused_before_it_is_built() {
    let fx = fixture();
    let (code, envelope) = query(&fx, &["churn", "--history-budget", "1"]);
    assert_eq!(code, Some(2));
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "history_read_over_budget");
    assert_eq!(envelope["error"]["budget"], 1);
    let emitted = envelope["error"]["emitted"]
        .as_u64()
        .expect("emitted count");
    assert!(emitted > 1, "{envelope}");
    // The same read fits once the budget covers it, and a window cuts it.
    let budget = emitted.to_string();
    let (code, _) = query(&fx, &["churn", "--history-budget", &budget]);
    assert_eq!(code, Some(0));
    let (_, narrowed) = query(
        &fx,
        &["churn", "--history-budget", "1", "--max-commits", "1"],
    );
    let narrowed_count = narrowed["error"]["emitted"].as_u64().expect("emitted");
    assert!(narrowed_count < emitted, "{narrowed}");
    // The head view is never budgeted.
    let (code, _) = query(&fx, &["symbol", "user", "--history-budget", "1"]);
    assert_eq!(code, Some(0));
}

#[test]
fn malformed_or_misplaced_window_flags_are_typed_refusals() {
    let fx = fixture();
    for (args, expected) in [
        (
            &["churn", "--max-commits", "0"][..],
            "invalid_history_window",
        ),
        (&["churn", "--max-commits", "two"], "invalid_history_window"),
        (
            &["churn", "--commits-since", "yesterday"],
            "invalid_history_window",
        ),
        (
            &["churn", "--history-budget", "0"],
            "invalid_history_window",
        ),
        (
            &[
                "churn",
                "--max-commits",
                "1",
                "--commits-since",
                "2026-03-01T00:00:00Z",
            ],
            "conflicting_history_window",
        ),
        (
            &["symbol", "user", "--max-commits", "2"],
            "history_window_not_applicable",
        ),
        (
            &["orient", "--commits-since", "2026-03-01T00:00:00Z"],
            "history_window_not_applicable",
        ),
    ] {
        let (code, envelope) = query(&fx, args);
        assert_eq!(code, Some(2), "eg query {}: {envelope}", args.join(" "));
        assert_eq!(envelope["ok"], false);
        assert_eq!(
            envelope["error"]["code"],
            expected,
            "eg query {}",
            args.join(" ")
        );
    }
    // Pinned lanes take a window too: it replaces the targeted read.
    let (code, _) = query(
        &fx,
        &["symbol", "user", "--all-history", "--max-commits", "2"],
    );
    assert_eq!(code, Some(0));
}
