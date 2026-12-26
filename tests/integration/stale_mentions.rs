//! Tests for `eg query stale-mentions`: prose that still names deleted code.
//!
//! Every case is a real repository replayed by the real extractor. The table
//! test pairs one line of prose with the one verdict the lane must give it, so
//! a wrong row (noise) fails as loudly as a missed one.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

use crate::history_head_view::git;

const CARGO: &str = "[package]\nname = \"prose_fix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

const LIB_V1: &str =
    "pub mod old;\npub mod store;\n\npub fn kept() {}\n\npub fn load_everything() {}\n";
const LIB_V2: &str =
    "pub mod store;\npub mod util;\n\n// `load_everything` used to do this.\npub fn kept() {}\n";

const STORE_V1: &str = "pub struct Store<T> { pub t: T }\n\
impl<T> Store<T> {\n    pub fn open_all(&self) {}\n    pub fn close(&self) {}\n}\n\
pub fn error_rate() {}\npub fn config() {}\npub fn helper() {}\npub fn retry() {}\n\
pub struct Cursor;\npub fn cursor() {}\n";
const STORE_V2: &str = "pub mod cursor;\npub use cursor::Cursor;\n/* Callers of\n   `Store::open_all(path)` should close. */\n\
pub struct Store<T> { pub t: T, pub error_rate: u32 }\n\
impl<T> Store<T> {\n    pub fn close(&self) {}\n}\n\
pub fn text() -> &'static str {\n    \"see `retry()` // `store::helper`\"\n}\n";

/// One line of prose, and `verdict deleted-name` or `-` for no row.
const LINES: [(&str, &str); 17] = [
    ("`load_everything` reads it all.", "gone load_everything"),
    ("Call `crate::load_everything()`.", "gone load_everything"),
    ("Call `prose_fix::load_everything`.", "gone load_everything"),
    ("`old::legacy_walk` is the walker.", "gone old::legacy_walk"),
    (
        "`Store::open_all` opens.",
        "gone store::impl<T> Store<T>::open_all",
    ),
    (
        "`store.Store.open_all` opens.",
        "gone store::impl<T> Store<T>::open_all",
    ),
    ("`store::helper` helps.", "name_reused store::helper"),
    ("`src/old.rs` holds it.", "gone src/old.rs"),
    ("`./src/old.rs:12` holds it.", "gone src/old.rs"),
    // The name still means current code.
    ("`helper` helps, as does `util::helper()`.", "-"),
    ("`Store::close` and `kept()` and `src/lib.rs:3`.", "-"),
    // Re-exported from the module it left; a module now has the name.
    ("`store::Cursor` and `store::cursor`.", "-"),
    // The unqualified name is a field, or stands in a string, of the code.
    ("`error_rate` is reported.", "-"),
    ("`retry()` retries.", "-"),
    // A plain word.
    ("The `config` is a file.", "-"),
    // Never recorded: an example, another crate, a typo.
    (
        "`other::legacy_walk`, `foo::bar`, `serde::Serialize`, `src/never.rs`.",
        "-",
    ),
    // Not a code span, or not a handle.
    (
        "load_everything, `load_everything --all`, `x < load_everything`.",
        "-",
    ),
];

struct Fixture {
    dir: tempfile::TempDir,
    repo: PathBuf,
    graph: PathBuf,
}

fn eg(args: &[&str]) -> std::process::Output {
    Command::cargo_bin("egregore")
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

fn text(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

fn write(repo: &Path, files: &[(&str, &str)]) {
    for (path, body) in files {
        let full = repo.join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        std::fs::write(full, body).expect("write");
    }
}

fn commit(repo: &Path, day: u32) {
    let date = format!("2026-03-{day:02}T00:00:00Z");
    git(repo, &["add", "-A"], &date);
    git(repo, &["commit", "-q", "-m", "c"], &date);
}

/// Two commits: the second deletes code and writes the prose about it.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    write(
        &repo,
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", LIB_V1),
            ("src/old.rs", "pub fn legacy_walk() {}\n"),
            ("src/store.rs", STORE_V1),
        ],
    );
    git(
        &repo,
        &["init", "-q", "-b", "trunk"],
        "2026-03-01T00:00:00Z",
    );
    git(
        &repo,
        &["config", "commit.gpgsign", "false"],
        "2026-03-01T00:00:00Z",
    );
    commit(&repo, 1);
    std::fs::remove_file(repo.join("src/old.rs")).expect("remove");
    let guide = LINES.map(|(line, _)| line).join("\n");
    write(
        &repo,
        &[
            ("src/lib.rs", LIB_V2),
            ("src/store.rs", STORE_V2),
            ("src/util.rs", "pub fn helper() {}\n"),
            ("src/store/cursor.rs", "pub struct Cursor;\n"),
            ("docs/guide.md", &guide),
            (
                "CHANGELOG.md",
                "```\n`load_everything`\n```\n- Removed `load_everything`.\n",
            ),
        ],
    );
    commit(&repo, 2);
    let graph = dir.path().join("history.jsonl");
    eg_ok(&[
        "scan-history",
        text(&repo),
        "--out",
        text(&graph),
        "--no-index",
    ]);
    Fixture { dir, repo, graph }
}

impl Fixture {
    /// The graph with its records in the opposite order.
    fn reversed_graph(&self) -> PathBuf {
        let reversed = self.dir.path().join("reversed.jsonl");
        let graph = std::fs::read_to_string(&self.graph).expect("graph");
        let lines: Vec<&str> = graph.lines().rev().collect();
        std::fs::write(&reversed, lines.join("\n")).expect("write");
        reversed
    }

    fn ask(&self, extra: &[&str]) -> (Option<i32>, Value) {
        let (code, out) = self.raw(&["--graph", text(&self.graph)], extra);
        (code, serde_json::from_str(&out).expect("JSON"))
    }

    fn raw(&self, source: &[&str], extra: &[&str]) -> (Option<i32>, String) {
        let mut args = vec!["query", "stale-mentions", "--repo-path", text(&self.repo)];
        args.extend(source);
        args.extend(extra);
        let output = eg(&args);
        let out = String::from_utf8(output.stdout).expect("utf-8");
        (output.status.code(), out)
    }
}

/// `path:line verdict deleted-name` per row.
fn rows(answer: &Value) -> Vec<String> {
    answer["result"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("no rows: {answer}"))
        .iter()
        .map(|row| {
            format!(
                "{}:{} {} {}",
                row["repo_relative_path"].as_str().expect("path"),
                row["line"],
                row["verdict"].as_str().expect("verdict"),
                row["deleted"]["name"].as_str().expect("name")
            )
        })
        .collect()
}

#[test]
fn each_line_of_prose_gets_the_verdict_its_name_deserves() {
    let fx = fixture();
    let (code, answer) = fx.ask(&["--under", "docs"]);
    assert_eq!(code, Some(0), "{answer}");
    let got = rows(&answer);
    let mut wrong = Vec::new();
    for (index, (line, expected)) in LINES.iter().enumerate() {
        let at = format!("docs/guide.md:{} ", index + 1);
        let found: Vec<&str> = got.iter().filter_map(|row| row.strip_prefix(&at)).collect();
        let expected = if *expected == "-" {
            vec![]
        } else {
            vec![*expected]
        };
        if found != expected {
            wrong.push(format!("{line}\n  expected {expected:?}, got {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // `error_rate` and `retry()`; then `config`.
    assert_eq!(answer["result"]["still_used_name_count"], 2);
    assert_eq!(answer["result"]["plain_word_count"], 1);
}

#[test]
fn comments_and_markdown_are_read_and_code_and_fences_are_not() {
    let fx = fixture();
    let (_, answer) = fx.ask(&["--exclude", "docs"]);
    assert_eq!(
        rows(&answer),
        [
            "src/lib.rs:4 gone load_everything",
            "src/store.rs:4 gone store::impl<T> Store<T>::open_all",
            "CHANGELOG.md:4 gone load_everything",
        ]
    );
    let (_, answer) = fx.ask(&["--exclude", "docs/", "--exclude", "CHANGELOG.md"]);
    assert_eq!(rows(&answer).len(), 2);
    let (_, answer) = fx.ask(&["--exclude", "docs", "--limit", "1"]);
    assert_eq!(rows(&answer), ["src/lib.rs:4 gone load_everything"]);
    assert_eq!(answer["result"]["total_row_count"], 3);
    assert_eq!(answer["result"]["truncated"], true);
}

#[test]
fn a_row_cites_the_deletion_and_the_current_code_of_that_name() {
    let fx = fixture();
    let head = std::process::Command::new("git")
        .args(["-C", text(&fx.repo), "rev-parse", "HEAD", "HEAD~1"])
        .output()
        .expect("git");
    let commits = String::from_utf8(head.stdout).expect("utf-8");
    let (removing, before) = commits.trim().split_once('\n').expect("two commits");
    let (_, answer) = fx.ask(&["--under", "docs"]);
    let all = answer["result"]["rows"].as_array().expect("rows");
    let row = |written: &str| {
        all.iter()
            .find(|row| row["written"] == written)
            .unwrap_or_else(|| panic!("{written}: {answer}"))
    };

    let helper = row("store::helper");
    assert_eq!(helper["deleted"]["deletion"]["basis"], "commit");
    assert_eq!(helper["deleted"]["deletion"]["deleted_in_commit"], removing);
    assert_eq!(helper["deleted"]["last_recorded_commit"], before);
    assert_eq!(helper["deleted"]["repo_relative_path"], "src/store.rs");
    assert_eq!(helper["deleted"]["span"]["start_line"], 8);
    assert_eq!(helper["current_lead_count"], 1);
    assert_eq!(helper["current_leads"][0]["name"], "util::helper");
    assert_eq!(
        helper["current_leads"][0]["repo_relative_path"],
        "src/util.rs"
    );

    let file = row("src/old.rs");
    assert_eq!(file["deleted"]["kind"], "file");
    assert_eq!(file["deleted"]["last_recorded_commit"], before);
    assert!(file["deleted"].get("deletion").is_none());

    // A call's arguments are prose and never leave the lane.
    let (_, comment) = fx.ask(&["--under", "src/store.rs"]);
    assert_eq!(comment["result"]["rows"][0]["written"], "Store::open_all()");
}

#[test]
fn a_file_that_moved_leads_to_the_file_of_that_name() {
    let fx = fixture();
    write(
        &fx.repo,
        &[
            ("src/walk/old.rs", "pub fn legacy_walk() {}\n"),
            // Written from the nested directory: names a live file.
            ("src/walk/README.md", "`old.rs` and `src/old.rs`\n"),
            // Written from another directory: names the deleted one.
            ("src/NOTES.md", "`old.rs`\n"),
            ("crates/x/src/old.rs", "pub fn x() {}\n"),
            ("crates/x/README.md", "`src/old.rs`\n"),
        ],
    );
    commit(&fx.repo, 3);
    eg_ok(&[
        "scan-history",
        text(&fx.repo),
        "--out",
        text(&fx.graph),
        "--no-index",
    ]);
    let (_, answer) = fx.ask(&["--under", "src/walk"]);
    assert_eq!(rows(&answer), ["src/walk/README.md:1 gone src/old.rs"]);
    let row = &answer["result"]["rows"][0];
    assert_eq!(row["current_lead_count"], 2);
    assert_eq!(row["current_leads"][1]["name"], "src/walk/old.rs");
    let (_, answer) = fx.ask(&["--under", "src/NOTES.md"]);
    assert_eq!(rows(&answer), ["src/NOTES.md:1 gone src/old.rs"]);
    let (_, answer) = fx.ask(&["--under", "crates"]);
    assert_eq!(rows(&answer), Vec::<String>::new());

    // The tree has the file back before the graph does.
    write(&fx.repo, &[("src/old.rs", "pub fn back() {}\n")]);
    git(&fx.repo, &["add", "-A"], "2026-03-04T00:00:00Z");
    let (_, answer) = fx.ask(&["--under", "src/NOTES.md"]);
    assert_eq!(rows(&answer), Vec::<String>::new());
}

#[test]
fn absences_are_typed() {
    let fx = fixture();
    let (code, answer) = fx.ask(&["--under", "nowhere"]);
    assert_eq!(code, Some(2));
    assert_eq!(answer["error"]["code"], "scope_not_found");

    let plain = fx.dir.path().join("plain.jsonl");
    eg_ok(&["scan", text(&fx.repo), "--out", text(&plain), "--no-index"]);
    let (code, out) = fx.raw(&["--graph", text(&plain)], &[]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("\"no_deletions_on_record\""), "{out}");

    // History with nothing stale in scope is an answer, not an absence.
    let (code, answer) = fx.ask(&["--under", "src/util.rs"]);
    assert_eq!(code, Some(0));
    assert_eq!(answer["result"]["total_row_count"], 0);

    let output = eg(&[
        "query",
        "stale-mentions",
        "--graph",
        text(&fx.graph),
        "--repo-path",
        "no/such/dir",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"invalid_repo_path\""));
}

#[test]
fn a_store_with_two_repositories_needs_the_tree_named() {
    let fx = fixture();
    let other = fx.dir.path().join("other");
    // The other repository still has the name, which must not vouch for it here.
    write(
        &other,
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub fn load_everything() {}\n"),
        ],
    );
    let second = fx.dir.path().join("other.jsonl");
    eg_ok(&[
        "scan",
        text(&other),
        "--out",
        text(&second),
        "--no-index",
        "--repo-id-override",
        "other",
    ]);
    let both = fx.dir.path().join("both.jsonl");
    let joined = [&fx.graph, &second].map(|path| std::fs::read_to_string(path).expect("graph"));
    std::fs::write(&both, joined.concat()).expect("write");
    let source = ["--graph", text(&both)];
    let (code, out) = fx.raw(&source, &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("\"repository_required\""), "{out}");
    let repo_id = graph_repository_id(&fx.graph);
    let (code, out) = fx.raw(&source, &["--repo", &repo_id, "--exclude", "docs"]);
    assert_eq!(code, Some(0), "{out}");
    let answer: Value = serde_json::from_str(&out).expect("JSON");
    assert_eq!(rows(&answer).len(), 3, "{out}");
}

fn graph_repository_id(graph: &Path) -> String {
    std::fs::read_to_string(graph)
        .expect("graph")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON"))
        .find(|record| record["kind"] == "Repository")
        .and_then(|record| record["id"].as_str().map(str::to_owned))
        .expect("a repository node")
}

/// The answer is the same from every read of the same history: twice, from
/// shuffled lines, from the full rebuild, and as text.
#[test]
fn answers_are_byte_identical_across_runs_orders_and_views() {
    let fx = fixture();
    let source = ["--graph", text(&fx.graph)];
    let first = fx.raw(&source, &[]);
    assert_eq!(first, fx.raw(&source, &[]));

    let reversed = fx.reversed_graph();
    assert_eq!(first, fx.raw(&["--graph", text(&reversed)], &[]));

    assert_same_in_both_views(&fx);
}

/// The head view (ADR 0015) answers as the full rebuild does.
fn assert_same_in_both_views(fx: &Fixture) {
    for format in ["json", "text"] {
        let run = |every: bool| {
            let mut command = Command::cargo_bin("egregore").expect("binary builds");
            command.args(["query", "stale-mentions", "--format", format]);
            command.args(["--repo-path", text(&fx.repo), "--graph", text(&fx.graph)]);
            if every {
                command.env("EGREGORE_HISTORY_VIEW", "every");
            }
            command.output().expect("eg runs").stdout
        };
        assert_eq!(
            String::from_utf8(run(false)),
            String::from_utf8(run(true)),
            "{format}"
        );
    }
}

#[test]
fn text_gives_the_line_to_fix_and_where_the_code_went() {
    let fx = fixture();
    let source = ["--graph", text(&fx.graph)];
    let (_, out) = fx.raw(&source, &["--under", "docs", "--format", "text"]);
    for expected in [
        "stale-mentions: 9 mention(s) of deleted code: gone=8 name_reused=1\n",
        "name_reused docs/guide.md:7 `store::helper` (markdown)\n   was symbol store::helper @ src/store.rs:8, deleted in ",
        "   now? util::helper @ src/util.rs:1 (codegraph:",
        "   was file src/old.rs, last in ",
        "left out: 2 mention(s) whose name the code still uses, 1 plain word(s)\n",
        "corpus: head_anchored\n",
    ] {
        assert!(out.contains(expected), "missing {expected:?} in\n{out}");
    }
}

/// A store answers as its graph does, and a refresh's deletion counts too.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn a_store_answers_like_the_graph_and_knows_refresh_deletions() {
    let fx = fixture();
    let store = fx.dir.path().join("store");
    let source = ["--data-dir", text(&store)];
    eg_ok(&[
        "ingest",
        text(&fx.graph),
        "--adapter",
        "embedded",
        "--data-dir",
        text(&store),
    ]);
    assert_eq!(
        fx.raw(&["--graph", text(&fx.graph)], &[]),
        fx.raw(&source, &[])
    );

    // Uncommitted: `util::helper` goes, so `helper` in the guide goes stale.
    write(&fx.repo, &[("src/util.rs", "pub fn other() {}\n")]);
    eg_ok(&["refresh", text(&fx.repo), "--data-dir", text(&store)]);
    let (code, out) = fx.raw(&source, &["--under", "docs"]);
    assert_eq!(code, Some(0), "{out}");
    let answer: Value = serde_json::from_str(&out).expect("JSON");
    let row = answer["result"]["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["written"] == "util::helper()"))
        .unwrap_or_else(|| panic!("no util::helper row: {out}"));
    // `helper` still stands in a string.
    assert_eq!(row["verdict"], "name_reused");
    assert_eq!(row["current_lead_count"], 0);
    assert_eq!(row["deleted"]["deletion"]["basis"], "refresh");
}

/// An evicted repository's names are private: they show in no answer.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn an_evicted_repository_is_not_on_record() {
    let fx = fixture();
    let store = fx.dir.path().join("store");
    let data_dir = ["--data-dir", text(&store)];
    let ingest = ["ingest", text(&fx.graph), "--adapter", "embedded"];
    eg_ok(&[&ingest[..], &data_dir].concat());
    let repo_id = graph_repository_id(&fx.graph);
    let evict = [
        "forget-repo",
        &repo_id,
        "--reason",
        "test eviction",
        "--transaction-time",
        "2027-01-01T00:00:00Z",
        "--confirm",
    ];
    eg_ok(&[&evict[..], &data_dir].concat());
    let (code, out) = fx.raw(&data_dir, &[]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("\"no_deletions_on_record\""), "{out}");
    assert!(!out.contains("legacy_walk"), "{out}");
}

/// Two functions of one name, deleted at different times: the later deletion
/// is cited, at its last recorded lines. Commits made in the same second are
/// told apart by their ancestry, in any order of the records.
#[test]
fn the_latest_deletion_and_its_last_version_are_cited() {
    for days in [[1, 2, 3, 4], [1; 4]] {
        the_latest_deletion_is_cited(days);
    }
}

fn the_latest_deletion_is_cited(days: [u32; 4]) {
    const NAMES: [&str; 4] = ["alpha", "beta", "gamma", "delta"];
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let start = "2026-03-01T00:00:00Z";
    let body = |head: &str| {
        let functions = NAMES.map(|name| format!("pub fn {name}() {{}}\n"));
        format!("{head}{}", functions.concat())
    };
    let prose = NAMES.map(|name| format!("`{name}()`\n")).concat();
    write(
        &repo,
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("src/a.rs", &body("")),
            ("src/b.rs", &body("")),
            ("README.md", &prose),
        ],
    );
    git(&repo, &["init", "-q", "-b", "trunk"], start);
    git(&repo, &["config", "commit.gpgsign", "false"], start);
    commit(&repo, days[0]);
    write(&repo, &[("src/b.rs", &body("\n\n"))]);
    commit(&repo, days[1]);
    write(&repo, &[("src/a.rs", "\n")]);
    commit(&repo, days[2]);
    write(&repo, &[("src/b.rs", "\n")]);
    commit(&repo, days[3]);
    let graph = dir.path().join("history.jsonl");
    eg_ok(&[
        "scan-history",
        text(&repo),
        "--out",
        text(&graph),
        "--no-index",
    ]);
    let fx = Fixture { dir, repo, graph };
    let (_, answer) = fx.ask(&[]);
    for (index, name) in NAMES.iter().enumerate() {
        let row = &answer["result"]["rows"][index];
        let line = row["line"].as_u64().expect("line");
        assert_eq!(row["written"], format!("{name}()"));
        assert_eq!(row["deleted"]["name"], format!("b::{name}"));
        assert_eq!(row["deleted"]["span"]["start_line"], line + 2);
        assert_eq!(row["deleted_match_count"], 2);
    }
    assert_same_in_both_views(&fx);
    let reversed = Fixture {
        graph: fx.reversed_graph(),
        ..fx
    };
    assert_eq!(answer, reversed.ask(&[]).1);
    assert_same_in_both_views(&reversed);
}

/// A tree outside Git has no commits: only a refresh can delete there, and an
/// exported graph keeps the retired nodes on their own lines.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn a_refresh_outside_git_is_a_deletion_on_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let store = dir.path().join("store");
    let graph = dir.path().join("graph.jsonl");
    write(
        &repo,
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub fn old_name() {}\n"),
            ("README.md", "`old_name`\n"),
        ],
    );
    let data_dir = ["--data-dir", text(&store)];
    eg_ok(&["scan", text(&repo), "--out", text(&graph), "--no-index"]);
    let ingest = ["ingest", text(&graph), "--adapter", "embedded"];
    eg_ok(&[&ingest[..], &data_dir].concat());
    write(&repo, &[("src/lib.rs", "pub fn new_name() {}\n")]);
    eg_ok(&[&["refresh", text(&repo)][..], &data_dir].concat());
    eg_ok(&[&["export", "--out", text(&graph)][..], &data_dir].concat());
    let fx = Fixture { dir, repo, graph };
    let (code, answer) = fx.ask(&[]);
    assert_eq!(code, Some(0), "{answer}");
    assert_eq!(rows(&answer), ["README.md:1 gone old_name"]);
    assert_eq!(answer["result"]["corpus_mode"], "single_snapshot");
}
