//! History lanes over a store that holds two lines of one repository
//! (issue #795): two replayed windows with a gap between them, or a history
//! from before and after a force push. The lanes must answer about HEAD's
//! line, exactly as they do over that line alone, and say how many commits
//! they left out.
#![allow(missing_docs)]

use std::{fs, path::Path, path::PathBuf};

use assert_cmd::Command as CargoCommand;
use serde_json::Value;

use super::history_head_view::git;

const LANES: [&str; 4] = ["recency", "churn", "hotspots", "clone-divergence"];
const GUARD: &str = "if input.is_empty() { return None; }";

fn eg(args: &[&str]) -> std::process::Output {
    CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args(args)
        .output()
        .expect("eg runs")
}

fn eg_ok(args: &[&str]) {
    let output = eg(args);
    assert!(
        output.status.success(),
        "eg {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8")
}

/// Two near-twin parsers, `<name>_header` and `<name>_footer`. `guard` goes
/// into the header only, `tail` into both.
fn twins(name: &str, guard: &str, tail: &str) -> String {
    let parser = |side: &str, guard: &str| {
        format!(
            "pub fn {name}_{side}(input: &[u8]) -> Option<u32> {{\n    \
             let mut total = 0u32;\n    let mut index = 0usize;\n    {guard}\n    \
             while index < input.len() {{\n        let byte = input[index];\n        \
             if byte == b',' {{ break; }}\n        \
             total = total.checked_mul(10)?.checked_add(u32::from(byte - b'0'))?;\n        \
             index += 1;\n    }}\n    {tail}\n}}\n"
        )
    };
    parser("header", guard) + &parser("footer", "")
}

struct Repo {
    temp: tempfile::TempDir,
}

impl Repo {
    /// One commit on `main`: the live twins.
    fn new() -> Self {
        let repo = Self {
            temp: tempfile::tempdir().expect("temp dir"),
        };
        fs::create_dir_all(repo.path("repo/src")).expect("repo dir");
        repo.git(&["init", "-q", "-b", "main"], 1);
        repo.git(&["config", "core.autocrlf", "false"], 1);
        repo.git(&["config", "commit.gpgsign", "false"], 1);
        repo.commit("lib.rs", &twins("live", "", "Some(total)"), 1);
        repo
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn git(&self, args: &[&str], day: u32) {
        let date = format!("2026-01-{day:02}T00:00:00Z");
        git(&self.path("repo"), args, &date);
    }

    fn commit(&self, file: &str, contents: &str, day: u32) {
        fs::write(self.path("repo/src").join(file), contents).expect("write");
        self.git(&["add", "-A"], day);
        self.git(&["commit", "-q", "-m", "change"], day);
    }

    /// Three commits that add twins in `old.rs`, split them and edit both.
    fn old_line(&self, first_day: u32) {
        self.commit("old.rs", &twins("gone", "", "Some(total)"), first_day);
        self.commit(
            "old.rs",
            &twins("gone", GUARD, "Some(total)"),
            first_day + 1,
        );
        self.commit(
            "old.rs",
            &twins("gone", GUARD, "Some(total + 0)"),
            first_day + 2,
        );
    }

    /// Two commits that split the live twins and edit both.
    fn new_line(&self, first_day: u32) {
        self.commit("lib.rs", &twins("live", GUARD, "Some(total)"), first_day);
        self.commit(
            "lib.rs",
            &twins("live", GUARD, "Some(total + 0)"),
            first_day + 1,
        );
    }

    fn replay(&self, name: &str, window: &[&str]) -> PathBuf {
        let out = self.path(name);
        let repo = self.path("repo");
        let mut args = vec!["scan-history", utf8(&repo), "--out", utf8(&out)];
        args.extend(window);
        eg_ok(&args);
        out
    }
}

/// Asserts that every lane over `source` answers as over `current` alone,
/// apart from the count of `off_line` commits, which it must disclose.
fn assert_reads_only_the_current_line(source: &[&str], current: &Path, off_line: u64) {
    for lane in LANES {
        let run = |source: &[&str]| -> Value {
            let mut args = vec!["query", lane];
            args.extend(source);
            let output = eg(&args);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{lane} {source:?}: {stdout}");
            serde_json::from_str(&stdout).expect("JSON answer")
        };
        let scope = if lane == "churn" {
            "commit_ranges"
        } else {
            "anchors"
        };
        let expected = run(&["--graph", utf8(current)]);
        let mut actual = run(source);
        let disclosed = actual["result"][scope][0]
            .as_object_mut()
            .expect("one repository scope")
            .remove("off_line_commit_count");
        assert_eq!(actual, expected, "{lane} over {source:?}");
        assert_eq!(disclosed, Some(off_line.into()), "{lane} over {source:?}");

        let mut args = vec!["query", lane, "--format", "text"];
        args.extend(source);
        let text = String::from_utf8(eg(&args).stdout).expect("utf-8");
        assert!(
            text.contains(&format!("({off_line} indexed commit(s) not on its line")),
            "{lane}: {text}"
        );
    }
}

/// Checks both sources a store can be read from: the concatenated graphs, and
/// an embedded store that ingested them in turn.
fn assert_store_of(repo: &Repo, before: &Path, current: &Path, off_line: u64) {
    let both = repo.path("both.jsonl");
    let read = |path: &Path| fs::read_to_string(path).expect("graph");
    fs::write(&both, read(before) + &read(current)).expect("write");
    assert_reads_only_the_current_line(&["--graph", utf8(&both)], current, off_line);

    #[cfg(feature = "embedded-aletheiadb")]
    {
        let store = repo.path("store");
        for graph in [before, current] {
            let mut args = vec!["ingest", utf8(graph), "--adapter", "embedded"];
            args.extend(["--no-index", "--data-dir", utf8(&store)]);
            eg_ok(&args);
        }
        assert_reads_only_the_current_line(&["--data-dir", utf8(&store)], current, off_line);
    }
}

#[test]
fn a_window_after_a_gap_is_the_current_line_though_the_older_one_is_longer() {
    let repo = Repo::new();
    repo.old_line(2);
    let before = repo.replay("before.jsonl", &["--max-commits", "3"]);
    repo.git(&["rm", "-q", "src/old.rs"], 5);
    repo.git(&["commit", "-q", "-m", "remove"], 5);
    repo.new_line(6);
    let current = repo.replay("current.jsonl", &["--max-commits", "2"]);
    assert_store_of(&repo, &before, &current, 3);
}

#[test]
fn a_line_that_a_force_push_abandoned_is_not_read() {
    let repo = Repo::new();
    repo.old_line(2);
    let before = repo.replay("before.jsonl", &[]);
    repo.git(&["reset", "-q", "--hard", "HEAD~3"], 5);
    repo.new_line(6);
    let current = repo.replay("current.jsonl", &[]);
    assert_store_of(&repo, &before, &current, 3);
}

#[test]
fn head_is_current_though_the_abandoned_line_has_newer_commits() {
    let repo = Repo::new();
    repo.old_line(10);
    let before = repo.replay("before.jsonl", &[]);
    repo.git(&["reset", "-q", "--hard", "HEAD~3"], 5);
    repo.new_line(6);
    let current = repo.replay("current.jsonl", &[]);
    assert_store_of(&repo, &before, &current, 3);
}
