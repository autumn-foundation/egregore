#![allow(missing_docs)]
#![cfg(feature = "embedded-aletheiadb")]

//! `--history-versions` (ADR 0025) from the command line: a store that keeps
//! history as versions answers every lane like one that keeps copies, after
//! `eg init`, `eg refresh`, `eg ingest`, `eg export` and `eg repair`.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command as Process, Output, Stdio},
};

use assert_cmd::Command;

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            dir: tempfile::tempdir().expect("temp dir"),
        };
        fs::create_dir_all(fixture.repo()).expect("repo dir");
        fixture.git(&["init", "-q", "-b", "main"], 1);
        fixture.git(&["config", "user.email", "test@example.invalid"], 1);
        fixture.git(&["config", "user.name", "Test"], 1);
        fixture.git(&["config", "commit.gpgsign", "false"], 1);
        fixture.commit(
            &[("a.rs", "pub fn alpha() {}\npub fn beta() { alpha(); }\n")],
            1,
        );
        fixture.git(&["checkout", "-q", "-b", "side"], 1);
        fixture.commit(&[("side.rs", "pub fn side() { alpha(); }\n")], 2);
        fixture.git(&["checkout", "-q", "main"], 1);
        fixture.commit(
            &[("a.rs", "\npub fn alpha() {}\npub fn gamma() { alpha(); }\n")],
            3,
        );
        fixture.git(&["merge", "-q", "--no-ff", "-m", "merge", "side"], 4);
        fixture
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn git(&self, args: &[&str], day: u32) {
        let date = format!("2026-04-{day:02}T00:00:00Z");
        let output = Process::new("git")
            .arg("-C")
            .arg(self.repo())
            .args(args)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .stdin(Stdio::null())
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn commit(&self, files: &[(&str, &str)], day: u32) {
        for (name, text) in files {
            fs::write(self.repo().join(name), text).expect("write");
        }
        self.git(&["add", "-A"], day);
        self.git(&["commit", "-q", "-m", "change"], day);
    }

    fn init(&self, store: &str, more: &[&str]) {
        let mut command = eg();
        command
            .arg("init")
            .arg(self.repo())
            .arg("--data-dir")
            .arg(self.at(store))
            .args(more);
        if cfg!(feature = "embeddings") {
            command.arg("--no-embed");
        }
        succeeds(&mut command);
    }

    fn scan(&self, name: &str) -> PathBuf {
        let out = self.at(name);
        succeeds(
            eg().arg("scan-history")
                .arg(self.repo())
                .arg("--out")
                .arg(&out),
        );
        out
    }

    fn ingest(&self, graph: &Path, store: &str, more: &[&str]) -> Command {
        let mut command = eg();
        command
            .arg("ingest")
            .arg(graph)
            .args(["--adapter", "embedded", "--no-index", "--data-dir"])
            .arg(self.at(store))
            .args(more);
        command
    }

    /// Every lane gives the same answer and exit code from both stores.
    fn assert_same_answers(&self) {
        let head = self.sha("HEAD");
        let first = self.sha("HEAD~1");
        let lanes: Vec<Vec<&str>> = vec![
            vec!["query", "symbol", "alpha"],
            vec!["query", "symbol", "beta"],
            vec!["query", "symbol", "side"],
            vec!["query", "symbol", "nowhere"],
            vec!["query", "symbol", "alpha", "--at", &first],
            vec!["query", "symbols", "*a*", "--all-history"],
            vec!["query", "context", "alpha"],
            vec!["query", "deps", "alpha"],
            vec!["query", "file", "a.rs"],
            vec!["query", "transitive-callers", "alpha"],
            vec!["query", "deltas", &first, &head],
            vec!["query", "lifeline", "alpha"],
            vec!["query", "lifeline", "beta"],
            vec!["query", "churn"],
            vec!["query", "coupling", "a.rs"],
            vec!["query", "recency"],
            vec!["query", "ownership"],
            vec!["query", "blast-radius", "alpha"],
        ];
        for lane in &lanes {
            let answer = |store: &str| {
                let output = eg()
                    .args(lane)
                    .arg("--data-dir")
                    .arg(self.at(store))
                    .output()
                    .expect("the lane runs");
                let path = self.at(store).display().to_string();
                let text = |bytes: &[u8]| -> Vec<String> {
                    String::from_utf8_lossy(bytes)
                        .replace(&path, "STORE")
                        .lines()
                        // The engine counts what it loads, which differs.
                        .filter(|line| {
                            !line.contains("restor") && !line.contains("adjacency index")
                        })
                        .map(without_scan_times)
                        .collect()
                };
                let errors = text(&output.stderr);
                assert!(
                    !errors.iter().any(|line| line.contains("Usage:")),
                    "{errors:?}"
                );
                (output.status.code(), text(&output.stdout), errors)
            };
            assert_eq!(answer("copies"), answer("versions"), "{lane:?}");
        }
    }

    fn sha(&self, revision: &str) -> String {
        let output = Process::new("git")
            .arg("-C")
            .arg(self.repo())
            .args(["rev-parse", revision])
            .output()
            .expect("git runs");
        String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .to_owned()
    }
}

/// `line` without the time of a tree scan, which is the time it ran.
/// Commits are all of April 2026.
fn without_scan_times(line: &str) -> String {
    let mut parts = line.split("\"valid_time\":");
    let mut kept = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let value = part.trim_start().trim_start_matches('"');
        let rest = value.split_once('"').map_or("", |(_, rest)| rest);
        kept.push_str("\"valid_time\":");
        kept.push_str(if value.starts_with("2026-04-") {
            value
        } else {
            rest
        });
    }
    kept
}

fn eg() -> Command {
    Command::cargo_bin("egregore").expect("the binary runs")
}

fn succeeds(command: &mut Command) -> String {
    let output: Output = command.output().expect("runs");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("text")
}

fn fails(command: &mut Command) -> String {
    let output = command.output().expect("runs");
    assert!(!output.status.success());
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn init_and_refresh_answer_like_a_store_of_copies() {
    let fixture = Fixture::new();
    fixture.init("copies", &[]);
    fixture.init("versions", &["--history-versions"]);
    fixture.assert_same_answers();

    // New commits, with a deletion; the refresh needs no flag.
    fs::remove_file(fixture.repo().join("side.rs")).expect("remove");
    fixture.commit(
        &[("a.rs", "pub fn alpha() { delta(); }\npub fn delta() {}\n")],
        5,
    );
    fixture.commit(&[("b.rs", "pub fn beta() { delta(); }\n")], 6);
    for store in ["copies", "versions"] {
        let report = succeeds(
            eg().arg("refresh")
                .arg(fixture.repo())
                .arg("--data-dir")
                .arg(fixture.at(store)),
        );
        assert!(report.contains("advanced"), "{report}");
    }
    fixture.assert_same_answers();
}

#[test]
fn ingest_says_what_it_wrote_and_exports_the_same_records() {
    let fixture = Fixture::new();
    let graph = fixture.scan("history.jsonl");
    let copies = succeeds(&mut fixture.ingest(&graph, "copies", &[]));
    let versions = succeeds(&mut fixture.ingest(&graph, "versions", &["--history-versions"]));
    let counts = |report: &str| -> Vec<String> {
        report
            .lines()
            .filter(|line| !line.starts_with("history_"))
            .map(str::to_owned)
            .collect()
    };
    assert!(versions.contains("history_commits: 4\n"), "{versions}");
    assert_eq!(counts(&copies), counts(&versions));
    fixture.assert_same_answers();

    // Again, without the flag: nothing is new.
    let again = succeeds(&mut fixture.ingest(&graph, "versions", &[]));
    assert!(again.contains("history_commits: 0\n"), "{again}");
    assert!(again.contains("inserted: 0\n"), "{again}");

    let export = |store: &str| {
        let out = fixture.at(&format!("{store}.export.jsonl"));
        succeeds(
            eg().arg("export")
                .arg("--data-dir")
                .arg(fixture.at(store))
                .arg("--out")
                .arg(&out),
        );
        let mut lines: Vec<String> = fs::read_to_string(out)
            .expect("export")
            .lines()
            .map(str::to_owned)
            .collect();
        lines.sort_unstable();
        lines
    };
    assert_eq!(export("copies"), export("versions"));

    // The repair scan reads every version, and finds nothing damaged.
    let report = succeeds(
        eg().args(["repair", "run", "--records", "--data-dir"])
            .arg(fixture.at("versions")),
    );
    assert!(!report.contains("undecodable_property"), "{report}");
}

#[test]
fn the_flag_is_refused_where_it_cannot_apply() {
    let fixture = Fixture::new();
    let graph = fixture.scan("history.jsonl");
    let dry = fails(eg().arg("ingest").arg(&graph).arg("--history-versions"));
    assert!(dry.contains("--adapter embedded"), "{dry}");

    succeeds(&mut fixture.ingest(&graph, "copies", &[]));
    let mixed = fails(&mut fixture.ingest(&graph, "copies", &["--history-versions"]));
    assert!(mixed.contains("history_versions_refused"), "{mixed}");
}
