//! A windowed answer says it is windowed, and never dates a fact to the
//! window's first commit as if it happened there (issue #628, ADR 0016).
#![allow(missing_docs, clippy::doc_markdown)]

use std::{fs, path::Path};

use assert_cmd::Command as CargoCommand;
use serde_json::Value;

use super::history_head_view::git;

struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::create_dir_all(dir.path().join("repo/src")).expect("src dir");
        let repo = Self { dir };
        repo.git(&["init", "-q", "-b", "trunk"], 1);
        repo.git(&["config", "commit.gpgsign", "false"], 1);
        repo
    }

    fn git(&self, args: &[&str], day: u32) {
        git(
            &self.dir.path().join("repo"),
            args,
            &format!("2026-03-{day:02}T00:00:00Z"),
        );
    }

    fn commit(&self, files: &[(&str, &str)], day: u32) {
        for (path, text) in files {
            fs::write(self.dir.path().join("repo").join(path), text).expect("write");
        }
        self.git(&["add", "-A"], day);
        self.git(&["commit", "-q", "-m", "c"], day);
    }

    fn head(&self) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(self.dir.path().join("repo"))
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// `eg <command> <repo> --out <graph> --no-index <extra>`; the graph.
    fn scan(&self, command: &str, extra: &[&str]) -> String {
        let graph = self.dir.path().join(format!("{command}{}", extra.len()));
        let graph = graph.to_str().expect("utf-8").to_owned();
        let repo = self.dir.path().join("repo");
        eg(&[
            &[command, repo.to_str().expect("utf-8"), "--out", &graph][..],
            &["--no-index"],
            extra,
        ]
        .concat());
        graph
    }
}

fn eg(args: &[&str]) -> (Option<i32>, String) {
    let output = CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args(args)
        .env_remove("EGREGORE_HISTORY_VIEW")
        .output()
        .expect("eg runs");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// `eg query <args> --graph <graph>`: exit code and the JSON answers.
fn query(graph: &str, args: &[&str]) -> (Option<i32>, Vec<Value>) {
    let (code, stdout) = eg(&[&["query"], args, &["--graph", graph]].concat());
    let answers = serde_json::Deserializer::from_str(&stdout)
        .into_iter::<Value>()
        .map(|value| value.unwrap_or_else(|e| panic!("{args:?}: {e}: {stdout}")))
        .collect();
    (code, answers)
}

const ONE: &str = "pub fn alpha() -> u32 {\n    1\n}\n";
const BETA_1: &str = "pub fn beta() -> u32 {\n    1\n}\n";
const BETA_2: &str = "pub fn beta() -> u32 {\n    2\n}\n";

/// The issue's fixture: c1 adds `alpha` and `beta`, c2 changes only `beta`.
/// Returns the repository with both SHAs.
fn two_commits() -> (Repo, String, String) {
    let repo = Repo::new();
    repo.commit(&[("src/a.rs", ONE), ("src/b.rs", BETA_1)], 1);
    let c1 = repo.head();
    repo.commit(&[("src/b.rs", BETA_2)], 2);
    let c2 = repo.head();
    (repo, c1, c2)
}

fn recency_row<'a>(answer: &'a Value, name: &str) -> &'a Value {
    answer["result"]["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .find(|row| row["symbol_name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {answer}"))
}

#[test]
fn windowed_recency_bounds_a_change_it_cannot_date() {
    let (repo, c1, c2) = two_commits();
    let graph = repo.scan("scan-history", &[]);

    let (_, full) = query(&graph, &["recency"]);
    let alpha = recency_row(&full[0], "a::alpha");
    assert_eq!(alpha["last_change_commit"], c1.as_str());
    assert_eq!(alpha["dormancy_days"], 1);
    assert!(alpha.get("last_change_basis").is_none(), "{alpha}");
    assert!(full[0]["result"].get("history_window").is_none());
    assert_eq!(full[0]["result"]["corpus_mode"], "union");

    for window in [
        ["--max-commits", "1"],
        ["--commits-since", "2026-03-02T00:00:00Z"],
    ] {
        let (code, answers) = query(&graph, &[&["recency"][..], &window].concat());
        assert_eq!(code, Some(0));
        let result = &answers[0]["result"];
        for name in ["a::alpha", "b::beta"] {
            let row = recency_row(&answers[0], name);
            assert!(row.get("last_change_commit").is_none(), "{row}");
            assert!(row.get("last_change_valid_time").is_none(), "{row}");
            assert_eq!(row["last_change_basis"], "at_or_before_window_start");
            assert_eq!(row["last_change_at_or_before_commit"], c2.as_str());
        }
        assert_eq!(result["corpus_mode"], "windowed_union");
        let disclaimer = result["corpus_disclaimer"].as_str().expect("disclaimer");
        assert!(!disclaimer.contains("all commit snapshots"), "{disclaimer}");
        let disclosed = &result["history_window"];
        assert_eq!(
            disclosed["selector"],
            if window[0] == "--max-commits" {
                "latest"
            } else {
                "since"
            }
        );
        assert_eq!(disclosed["value"], window[1]);
        assert_eq!(disclosed["applied"], true);
        assert_eq!(disclosed["commit_count"], 1);
        assert_eq!(disclosed["total_commit_count"], 2);
        assert_eq!(disclosed["repositories"][0]["oldest_commit"], c2.as_str());
        assert_eq!(disclosed["repositories"][0]["newest_commit"], c2.as_str());
    }

    let (_, text) = eg(&[
        "query",
        "recency",
        "--max-commits",
        "1",
        "--format",
        "text",
        "--graph",
        &graph,
    ]);
    assert!(
        text.contains(&format!("a::alpha dormant>=0d last_change<={c2}")),
        "{text}"
    );
    assert!(
        text.contains("history window: --max-commits 1 kept 1 of 2 commit(s)"),
        "{text}"
    );
}

#[test]
fn windowed_lifeline_does_not_introduce_an_older_symbol() {
    let (repo, _, c2) = two_commits();
    let graph = repo.scan("scan-history", &[]);
    let (code, events) = query(&graph, &["lifeline", "a::alpha", "--max-commits", "1"]);
    assert_eq!(code, Some(0));
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["event_type"], "in_window_at_start");
    assert_eq!(events[0]["commit"], c2.as_str());
    assert_eq!(events[0]["corpus_mode"], "windowed_union");
    assert_eq!(events[0]["history_window"]["commit_count"], 1);

    // A graph that was only replayed from c2 on has the same blind spot.
    let windowed_scan = repo.scan("scan-history", &["--max-commits", "1"]);
    let (_, events) = query(&windowed_scan, &["lifeline", "a::alpha"]);
    assert_eq!(events[0]["event_type"], "in_window_at_start");
}

#[test]
fn windowed_origin_refuses_instead_of_naming_the_window_start() {
    let (repo, c1, c2) = two_commits();
    let graph = repo.scan("scan-history", &[]);
    let (code, full) = query(&graph, &["origin", "a::alpha"]);
    assert_eq!(code, Some(0));
    assert_eq!(full[0]["code"]["introducing_commit"], c1.as_str());

    let (code, refused) = query(&graph, &["origin", "a::alpha", "--max-commits", "1"]);
    assert_eq!(code, Some(2));
    let error = &refused[0]["error"];
    assert_eq!(error["code"], "introduced_before_history");
    assert_eq!(error["introduced_at_or_before_commit"], c2.as_str());
    assert_eq!(error["history_window"]["commit_count"], 1);
}

#[test]
fn windowed_who_is_stable_and_marks_a_commit_that_is_only_a_bound() {
    let (repo, _, c2) = two_commits();
    let graph = repo.scan("scan-history", &[]);
    let (_, full) = query(&graph, &["who", "b::beta"]);
    assert!(full[0].get("last_change_basis").is_none(), "{full:?}");
    // The left-out parent used to tie with the window's only commit, so the
    // answer changed with the hash seed of the run.
    for _ in 0..8 {
        let (code, answers) = query(&graph, &["who", "b::beta", "--max-commits", "1"]);
        assert_eq!(code, Some(0));
        assert_eq!(answers[0]["commit_sha"], c2.as_str());
        assert_eq!(answers[0]["last_change_basis"], "at_or_before_window_start");
    }
}

#[test]
fn windowed_coupling_echoes_the_window_as_its_scope() {
    let (repo, ..) = two_commits();
    let graph = repo.scan("scan-history", &[]);
    for (window, selector) in [
        (&[][..], "full_history"),
        (&["--max-commits", "1"], "window_latest"),
        (&["--max-commits", "2"], "full_history"),
        (&["--commits-since", "2026-03-02T00:00:00Z"], "window_since"),
        (&["--max-commits", "1", "--at", "HEAD"], ""),
    ] {
        let (_, answers) = query(&graph, &[&["coupling", "src/a.rs"], window].concat());
        let answer = &answers[0];
        if selector.is_empty() {
            // A refused selector still says which window it was refused in.
            assert_eq!(answer["error"]["error_type"], "missing_commit", "{answer}");
            assert_eq!(answer["error"]["history_window"]["commit_count"], 1);
            continue;
        }
        assert_eq!(answer["scope"]["selector"], selector, "{answer}");
        assert_eq!(
            answer.get("history_window").is_some(),
            !window.is_empty(),
            "{answer}"
        );
    }
}

/// Every lane that reads a window discloses it, in its first JSON answer.
#[test]
fn every_windowed_lane_discloses_the_window() {
    let (repo, _, c2) = two_commits();
    let graph = repo.scan("scan-history", &[]);
    let mut silent = Vec::new();
    for lane in [
        &["churn"][..],
        &["recency"],
        &["lifeline", "b::beta"],
        &["coupling", "src/b.rs"],
        &["hidden-coupling"],
        &["ownership"],
        &["hotspots"],
        &["clone-divergence"],
        &["complexity"],
        &["origin", "b::beta"],
        &["who", "b::beta"],
        &["changes", &c2, &c2],
        &["symbol", "b::beta", "--all-history"],
        &["symbols", "*beta*", "--all-history"],
        &["file", "src/b.rs", "--all-history"],
        &["context", "b::beta", "--all-history"],
        &["subsystem", "src", "--all-history"],
        &["transitive-callers", "b::beta", "--all-history"],
        &["transitive-callees", "b::beta", "--all-history"],
        &["deps", "b::beta", "--all-history"],
        &["path", "b::beta", "a::alpha", "--all-history"],
        &["who-constructs", "b::beta", "--all-history"],
        &["who-imports", "crate", "--all-history"],
        &["uses", "src/b.rs", "--all-history"],
        &["load-bearing", "--all-history"],
        &["stability", "--all-history"],
        &["cycles", "--all-history"],
        &["diagnostics", "--all-history"],
        &["unwrap-expect", "--all-history"],
        &["debt-markers", "--all-history"],
        &["risk-markers", "--all-history"],
        &["unsafe-sites", "--all-history"],
        &["suppressions", "--all-history"],
        &["near-clones", "--all-history"],
        &["rename-slips", "--all-history"],
        &["change-impact", "b::beta", "--all-history"],
        &["blast-radius", "b::beta", "--all-history"],
    ] {
        let (_, answers) = query(&graph, &[lane, &["--max-commits", "1"]].concat());
        let disclosed = answers.first().is_some_and(|answer| {
            [answer, &answer["result"], &answer["error"]]
                .iter()
                .any(|at| at["history_window"]["total_commit_count"] == 2)
        });
        let claims_every_commit = answers.iter().any(|answer| {
            answer["corpus_mode"] == "union" || answer["result"]["corpus_mode"] == "union"
        });
        if !disclosed || claims_every_commit {
            silent.push(format!("{lane:?}: {answers:?}"));
        }
    }
    assert!(silent.is_empty(), "{}", silent.join("\n\n"));
}

/// A read of only the commits it names ignores the window (issue #627), so it
/// neither discloses one nor changes its answer.
#[test]
fn a_read_of_named_commits_has_no_window_to_disclose() {
    let (repo, _, c2) = two_commits();
    let graph = repo.scan("scan-history", &[]);
    for lane in [
        &["deltas", &c2, &c2][..],
        &["public-api-deltas", &c2, &c2],
        &["symbol", "b::beta", "--at", &c2],
    ] {
        let windowed = query(&graph, &[lane, &["--max-commits", "1"]].concat());
        assert_eq!(windowed, query(&graph, lane), "{lane:?}");
    }
}

#[test]
fn a_window_that_does_not_apply_says_so() {
    let (repo, ..) = two_commits();
    let snapshot = repo.scan("scan", &[]);
    let (_, answers) = query(&snapshot, &["churn", "--max-commits", "1"]);
    assert_eq!(answers[0]["error"]["history_window"]["applied"], false);
}

/// Over a history with a merged side branch, every window's dated answers
/// are the full history's, and every bound contains the true date.
#[test]
fn windows_never_contradict_the_full_history() {
    let repo = Repo::new();
    let gamma = "pub fn gamma() -> u32 {\n    7\n}\n";
    repo.commit(&[("src/a.rs", ONE), ("src/b.rs", BETA_1)], 1);
    repo.git(&["checkout", "-q", "-b", "side"], 1);
    repo.commit(&[("src/c.rs", gamma)], 3);
    repo.commit(&[("src/c.rs", &gamma.replace('7', "8"))], 5);
    repo.git(&["checkout", "-q", "trunk"], 5);
    repo.commit(&[("src/b.rs", BETA_2)], 2);
    repo.commit(&[("src/a.rs", &ONE.replace('1', "9"))], 4);
    repo.git(&["merge", "-q", "--no-ff", "-m", "m", "side"], 6);
    repo.commit(&[("src/d.rs", "pub fn delta() {}\n")], 7);
    let graph = repo.scan("scan-history", &[]);

    let (_, full) = query(&graph, &["recency"]);
    let names = ["a::alpha", "b::beta", "c::gamma", "d::delta"];
    let mut bounded = 0;
    for count in 1..=7 {
        let count = count.to_string();
        let window = ["--max-commits", count.as_str()];
        let (_, answers) = query(&graph, &[&["recency"][..], &window].concat());
        for name in names {
            let (row, truth) = (recency_row(&answers[0], name), recency_row(&full[0], name));
            let (dormancy, true_dormancy) = (
                row["dormancy_seconds"].as_i64().expect("dormancy"),
                truth["dormancy_seconds"].as_i64().expect("dormancy"),
            );
            if row.get("last_change_basis").is_some() {
                bounded += 1;
                assert!(
                    dormancy <= true_dormancy,
                    "window {count}: {row} vs {truth}"
                );
            } else {
                assert_eq!(
                    row["last_change_commit"], truth["last_change_commit"],
                    "window {count}: {name}"
                );
            }
            let introduced = |events: &[Value]| -> Vec<Value> {
                events
                    .iter()
                    .filter(|event| event["event_type"] == "introduced")
                    .map(|event| event["commit"].clone())
                    .collect()
            };
            let (_, events) = query(&graph, &[&["lifeline", name][..], &window].concat());
            let (_, all) = query(&graph, &["lifeline", name]);
            for commit in introduced(&events) {
                assert!(introduced(&all).contains(&commit), "window {count}: {name}");
            }
            let at_start = events
                .iter()
                .filter(|event| event["event_type"] == "in_window_at_start")
                .count();
            assert!(at_start <= 1, "window {count}: {events:?}");
        }
    }
    assert!(bounded > 0, "some window bounds a change");
}

/// A merge that agrees with its newer parent may still differ from the older
/// one the window left out (Codex review on PR 694).
#[test]
fn a_merge_with_a_parent_outside_the_window_may_be_the_last_change() {
    let repo = Repo::new();
    repo.commit(&[("src/a.rs", ONE)], 1);
    repo.git(&["checkout", "-q", "-b", "side"], 1);
    repo.commit(&[("src/c.rs", "pub fn gamma() {}\n")], 2);
    repo.git(&["checkout", "-q", "trunk"], 2);
    repo.commit(&[("src/a.rs", &ONE.replace('1', "9"))], 4);
    repo.git(&["merge", "-q", "--no-ff", "-m", "m", "side"], 6);
    let merge = repo.head();
    repo.commit(&[("src/d.rs", "pub fn delta() {}\n")], 7);
    let graph = repo.scan("scan-history", &[]);

    let (_, full) = query(&graph, &["recency"]);
    let truth = recency_row(&full[0], "a::alpha");
    assert_eq!(truth["last_change_commit"], merge.as_str(), "{truth}");
    // The window holds the merge and its trunk parent, not its side parent.
    let (_, answers) = query(&graph, &["recency", "--max-commits", "3"]);
    let row = recency_row(&answers[0], "a::alpha");
    assert_eq!(
        row["last_change_at_or_before_commit"],
        merge.as_str(),
        "{row}"
    );
    assert_eq!(row["dormancy_days"], truth["dormancy_days"], "{row}");
}

/// The mirror case for `who`: a merge that differs from the parent the window
/// kept may have taken its version from the one it left out.
#[test]
fn who_does_not_blame_a_merge_whose_other_parent_is_outside_the_window() {
    let repo = Repo::new();
    repo.commit(&[("src/a.rs", ONE)], 1);
    repo.git(&["checkout", "-q", "-b", "side"], 1);
    repo.commit(&[("src/a.rs", &ONE.replace('1', "9"))], 2);
    let side = repo.head();
    repo.git(&["checkout", "-q", "trunk"], 2);
    repo.commit(&[("src/c.rs", "pub fn gamma() {}\n")], 4);
    repo.git(&["merge", "-q", "--no-ff", "-m", "m", "side"], 6);
    let merge = repo.head();
    repo.commit(&[("src/d.rs", "pub fn delta() {}\n")], 7);
    let graph = repo.scan("scan-history", &[]);

    let (_, full) = query(&graph, &["who", "a::alpha"]);
    assert_eq!(full[0]["commit_sha"], side.as_str(), "{full:?}");
    let (_, answers) = query(&graph, &["who", "a::alpha", "--max-commits", "3"]);
    assert_eq!(answers[0]["commit_sha"], merge.as_str(), "{answers:?}");
    assert_eq!(
        answers[0]["last_change_basis"], "at_or_before_window_start",
        "{answers:?}"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn a_store_discloses_the_window_as_a_graph_does() {
    let (repo, ..) = two_commits();
    let graph = repo.scan("scan-history", &[]);
    let store = repo.dir.path().join("store");
    let store: &Path = &store;
    let store = store.to_str().expect("utf-8");
    let (code, _) = eg(&[
        "ingest",
        &graph,
        "--adapter",
        "embedded",
        "--data-dir",
        store,
    ]);
    assert_eq!(code, Some(0));
    for lane in [
        &["recency"][..],
        &["lifeline", "a::alpha"],
        &["coupling", "src/a.rs"],
    ] {
        let lane = [lane, &["--max-commits", "1"]].concat();
        let (_, over_store) = eg(&[&["query"], &lane[..], &["--data-dir", store]].concat());
        let (_, over_graph) = eg(&[&["query"], &lane[..], &["--graph", &graph]].concat());
        assert!(over_store.contains("\"history_window\""), "{over_store}");
        assert_eq!(over_store, over_graph, "{lane:?}");
    }
}
