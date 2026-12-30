//! Head-view reads of a `scan-history` graph (ADR 0015).
//!
//! A current-state lane with no `--at` / `--as-of` / `--all-history` reads
//! the head view of a delta-encoded history graph: the full state at `HEAD`
//! plus the last live version of every deleted ID, instead of every commit's
//! full state. These tests replay a fixture history that edits, renames,
//! deletes and re-adds code, then run every lane on the head-view allow-list
//! (`head_view_eligible` in `src/cli/mod.rs`) twice: once as shipped and once
//! with `EGREGORE_HISTORY_VIEW=every`, which forces the full rebuild. Exit
//! code, stdout and stderr must be byte-identical.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use assert_cmd::Command as CargoCommand;
use serde_json::Value;

pub fn git(repo: &Path, args: &[&str], date: &str) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .env("GIT_AUTHOR_NAME", "Head Fixture")
        .env("GIT_AUTHOR_EMAIL", "head@example.invalid")
        .env("GIT_COMMITTER_NAME", "Head Fixture")
        .env("GIT_COMMITTER_EMAIL", "head@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", repo)
        .stdin(Stdio::null())
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const MANIFEST_V1: &str = "[package]\nname = \"head_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde = \"1\"\n";
const MANIFEST_V2: &str = "[package]\nname = \"head_fixture\"\nversion = \"0.2.0\"\nedition = \"2021\"\n\n[dependencies]\nserde = \"1.0.200\"\nonce_cell = \"1\"\n";

const LIB_V1: &str = "//! Fixture crate.\n\
pub mod shapes;\n\
pub mod old;\n\
\n\
pub struct Widget {\n    pub n: u32,\n}\n\
\n\
pub trait Area {\n    fn area(&self) -> u32;\n}\n\
\n\
impl Area for Widget {\n    fn area(&self) -> u32 {\n        self.n\n    }\n}\n\
\n\
pub fn leaf() -> u32 {\n    1\n}\n\
\n\
pub fn gone() -> u32 {\n    leaf()\n}\n\
\n\
pub fn user() -> u32 {\n    let w = Widget { n: gone() };\n    w.area() + leaf()\n}\n\
\n\
#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn user_is_two() {\n        assert_eq!(user(), 2);\n    }\n}\n";

const LIB_V2: &str = "//! Fixture crate.\n\
pub mod shapes;\n\
pub mod old;\n\
\n\
pub struct Widget {\n    pub n: u32,\n}\n\
\n\
pub trait Area {\n    fn area(&self) -> u32;\n}\n\
\n\
impl Area for Widget {\n    fn area(&self) -> u32 {\n        self.n * 2\n    }\n}\n\
\n\
pub fn leaf() -> u32 {\n    // TODO: make this configurable\n    2\n}\n\
\n\
pub fn user() -> u32 {\n    let w = Widget { n: leaf() };\n    w.area() + leaf()\n}\n\
\n\
#[allow(dead_code)]\nfn helper(v: Option<u32>) -> u32 {\n    v.unwrap()\n}\n\
\n\
#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn user_is_six() {\n        assert_eq!(user(), 6);\n    }\n}\n";

const LIB_V3: &str = "//! Fixture crate.\n\
pub mod shapes;\n\
\n\
pub struct Widget {\n    pub n: u32,\n}\n\
\n\
pub trait Area {\n    fn area(&self) -> u32;\n}\n\
\n\
impl Area for Widget {\n    fn area(&self) -> u32 {\n        self.n * 2\n    }\n}\n\
\n\
pub fn leaf() -> u32 {\n    // TODO: make this configurable\n    2\n}\n\
\n\
/// Doubles the leaf.\n#[deprecated(note = \"use leaf\")]\npub fn gone() -> u32 {\n    leaf() * 2\n}\n\
\n\
pub fn user() -> u32 {\n    let w = Widget { n: leaf() };\n    w.area() + leaf()\n}\n\
\n\
#[allow(dead_code)]\nfn helper(v: Option<u32>) -> u32 {\n    let raw = &v as *const Option<u32>;\n    unsafe { (*raw).expect(\"set\") }\n}\n\
\n\
#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn user_is_six() {\n        assert_eq!(user(), 6);\n    }\n}\n";

const SHAPES_V1: &str = "use crate::{Area, Widget};\n\
\n\
pub enum Kind {\n    Round,\n    Flat,\n}\n\
\n\
pub fn is_round(k: &Kind) -> bool {\n    match k {\n        Kind::Round => true,\n        _ => false,\n    }\n}\n\
\n\
pub struct Square {\n    pub side: u32,\n}\n\
\n\
impl Area for Square {\n    fn area(&self) -> u32 {\n        self.side * self.side\n    }\n}\n\
\n\
pub fn total(w: &Widget, s: &Square) -> u32 {\n    w.area() + s.area()\n}\n";

const SHAPES_V2: &str = "use crate::{leaf, Area, Widget};\n\
\n\
pub enum Kind {\n    Round,\n    Flat,\n    Tall,\n}\n\
\n\
pub fn is_round(k: &Kind) -> bool {\n    match k {\n        Kind::Round => true,\n        Kind::Flat | Kind::Tall => false,\n    }\n}\n\
\n\
pub struct Square {\n    pub side: u32,\n}\n\
\n\
impl Area for Square {\n    fn area(&self) -> u32 {\n        self.side * self.side + leaf()\n    }\n}\n\
\n\
pub fn total(w: &Widget, s: &Square) -> u32 {\n    w.area() + s.area()\n}\n\
\n\
pub fn make() -> Square {\n    Square { side: leaf() }\n}\n";

const OLD: &str = "pub fn legacy() -> u32 {\n    crate::leaf()\n}\n";

pub struct Fixture {
    pub _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub graph: PathBuf,
}

/// Four commits: edits that supersede versions, a deleted function that
/// comes back, a deleted file, a new module edge, manifest changes.
pub fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    let commit = |files: &[(&str, Option<&str>)], date: &str, message: &str| {
        for (path, content) in files {
            let full = repo.join(path);
            match content {
                Some(text) => fs::write(&full, text).expect("write"),
                None => fs::remove_file(&full).expect("remove"),
            }
        }
        git(&repo, &["add", "-A"], date);
        git(&repo, &["commit", "-q", "-m", message], date);
    };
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
    commit(
        &[
            ("Cargo.toml", Some(MANIFEST_V1)),
            ("src/lib.rs", Some(LIB_V1)),
            ("src/shapes.rs", Some(SHAPES_V1)),
            ("src/old.rs", Some(OLD)),
        ],
        "2026-03-01T00:00:00Z",
        "c1",
    );
    commit(
        &[("src/lib.rs", Some(LIB_V2))],
        "2026-03-02T00:00:00Z",
        "c2",
    );
    commit(
        &[
            ("src/shapes.rs", Some(SHAPES_V2)),
            ("Cargo.toml", Some(MANIFEST_V2)),
        ],
        "2026-03-03T00:00:00Z",
        "c3",
    );
    commit(
        &[("src/lib.rs", Some(LIB_V3)), ("src/old.rs", None)],
        "2026-03-04T00:00:00Z",
        "c4",
    );

    let graph = root.join("history.jsonl");
    CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args([
            "scan-history",
            repo.to_str().expect("utf-8"),
            "--out",
            graph.to_str().expect("utf-8"),
            "--no-index",
        ])
        .assert()
        .success();
    Fixture {
        _dir: dir,
        root,
        graph,
    }
}

/// One run of `eg query <args> --graph <graph>`, as exit code, stdout and
/// stderr, under the given history view override.
pub fn run(fx: &Fixture, args: &[&str], every: bool) -> String {
    run_on(
        fx,
        args,
        &["--graph", fx.graph.to_str().expect("utf-8")],
        every,
    )
}

/// [`run`] against an explicit source (`--graph <path>` or `--data-dir <dir>`).
pub fn run_on(fx: &Fixture, args: &[&str], source: &[&str], every: bool) -> String {
    let mut command = CargoCommand::cargo_bin("egregore").expect("binary builds");
    command
        .arg("query")
        .args(args)
        .args(source)
        .env_remove("EGREGORE_HISTORY_VIEW");
    if every {
        command.env("EGREGORE_HISTORY_VIEW", "every");
    }
    let output = command.output().expect("eg runs");
    let root = fx.root.to_str().expect("utf-8");
    format!(
        "exit: {:?}\n--- stdout\n{}--- stderr\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).replace(root, "<ROOT>"),
        String::from_utf8_lossy(&output.stderr).replace(root, "<ROOT>"),
    )
}

/// Every lane on the head-view allow-list, each with arguments that reach
/// live, edited, deleted and re-added code in the fixture.
pub const LANES: &[&[&str]] = &[
    &["symbol", "user"],
    &["symbol", "gone"],
    &["symbol", "legacy"],
    &["symbol", "old::legacy"],
    &["symbol", "helper", "--format", "text"],
    &["symbols", "*e*"],
    &["file", "src/lib.rs"],
    &["file", "src/old.rs"],
    &["file", "src/shapes.rs", "--format", "text"],
    &["load-bearing"],
    &["stability"],
    &["async-blocking"],
    &["lock-order"],
    &["who-matches", "Kind"],
    &["dropped-errors"],
    &["effects"],
    &["call-habits", "--min-support", "2"],
    &["hash-order"],
    // An empty tree: the prose of a real one is in stale_mentions.rs.
    &["stale-mentions", "--repo-path", "tests/fixtures/rust_basic"],
    &["test-hazards"],
    &["context", "user"],
    &["context", "legacy"],
    &["subsystem", "src"],
    &["transitive-callers", "leaf"],
    &["transitive-callees", "user"],
    &["deps", "user"],
    &["deps", "total"],
    &["path", "user", "leaf"],
    &["who-constructs", "Widget"],
    &["who-constructs", "Square"],
    &["uses", "src/lib.rs"],
    &["unwrap-expect"],
    &["debt-markers"],
    &["risk-markers"],
    &["unsafe-sites"],
    &["suppressions"],
    &["tests", "user"],
    &["implementors", "Area"],
    &["locate", "src/lib.rs:20"],
    &["at", "src/lib.rs:20"],
    &["at", "src/old.rs:1"],
    &["cycles"],
    &["who-imports", "crate"],
    &["diagnostics"],
    &["public-api"],
    &["unreferenced"],
    &["manifest-deps"],
    &["undocumented"],
    &["dead-code"],
    &["clones"],
    &["orient"],
    &["deprecated-symbols"],
    &["blind-spots"],
];

#[test]
fn head_view_lanes_answer_exactly_as_the_full_rebuild() {
    let fx = fixture();
    let mut mismatches = Vec::new();
    for lane in LANES {
        let head = run(&fx, lane, false);
        let every = run(&fx, lane, true);
        if head != every {
            mismatches.push(format!(
                "eg query {}\n=== head view\n{head}\n=== full rebuild\n{every}",
                lane.join(" ")
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} lane(s) differ between views:\n{}",
        mismatches.len(),
        mismatches.join("\n\n")
    );
}

#[test]
fn resolve_answers_exactly_as_the_full_rebuild_for_every_record() {
    // `resolve` takes a record ID: try a live symbol's and a retired one's.
    let fx = fixture();
    let graph = fs::read_to_string(&fx.graph).expect("graph");
    let ids: Vec<String> = graph
        .lines()
        .filter(|line| line.contains("\"kind\":\"Symbol\""))
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            value["id"].as_str().map(str::to_owned)
        })
        .take(12)
        .collect();
    assert!(!ids.is_empty(), "fixture has symbols");
    for id in &ids {
        let head = run(&fx, &["resolve", id], false);
        let every = run(&fx, &["resolve", id], true);
        assert_eq!(head, every, "eg query resolve {id}");
    }
}

#[test]
fn deleted_code_stays_searchable_in_the_head_view() {
    // `old::legacy` lived only in the deleted src/old.rs: the head view keeps its
    // last version, so `query symbol` still answers it as deleted.
    let fx = fixture();
    let out = run(&fx, &["symbol", "old::legacy"], false);
    assert!(
        out.contains("\"status\":\"deleted\"") && out.contains("\"basis\":\"commit\""),
        "old::legacy is answered as deleted:\n{out}"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn head_view_lanes_answer_exactly_as_the_full_rebuild_over_a_store() {
    let fx = fixture();
    let store = fx.root.join("store");
    CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args([
            "ingest",
            fx.graph.to_str().expect("utf-8"),
            "--adapter",
            "embedded",
        ])
        .arg("--data-dir")
        .arg(&store)
        .assert()
        .success();
    let source = ["--data-dir", store.to_str().expect("utf-8")];
    let live = run_on(&fx, &["symbol", "user"], &source, false);
    assert!(
        live.starts_with("exit: Some(0)"),
        "the store answers:\n{live}"
    );
    let mut mismatches = Vec::new();
    for lane in LANES {
        let head = run_on(&fx, lane, &source, false);
        let every = run_on(&fx, lane, &source, true);
        if head != every {
            mismatches.push(format!(
                "eg query {}\n=== head view\n{head}\n=== full rebuild\n{every}",
                lane.join(" ")
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} lane(s) differ between views over a store:\n{}",
        mismatches.len(),
        mismatches.join("\n\n")
    );
}

/// `blast-radius` names the same rows from the head view as from every
/// commit. A full rebuild cites the commit and the lines of whichever copy of
/// a record sorts last; the head view always cites `HEAD`.
#[test]
fn blast_radius_names_the_same_rows_and_cites_head() {
    fn cited(value: &mut Value, commits: &mut Vec<String>) {
        match value {
            Value::Object(fields) => {
                if let Some(Value::String(commit)) = fields.remove("edge_git_commit") {
                    commits.push(commit);
                }
                fields.remove("valid_time");
                fields.remove("span");
                fields.values_mut().for_each(|value| cited(value, commits));
            }
            Value::Array(rows) => rows.iter_mut().for_each(|value| cited(value, commits)),
            _ => {}
        }
    }
    let fx = fixture();
    let head = Command::new("git")
        .arg("-C")
        .arg(fx.root.join("repo"))
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git runs");
    let head = String::from_utf8(head.stdout).expect("utf-8");
    let answer = |args: &[&str], every: bool| {
        let run = run(&fx, args, every);
        let json = run.lines().find(|line| line.starts_with('{'));
        let mut answer: Value =
            serde_json::from_str(json.unwrap_or_else(|| panic!("{args:?}: {run}"))).expect("JSON");
        let mut commits = Vec::new();
        cited(&mut answer, &mut commits);
        (answer, commits)
    };
    for args in [
        &["blast-radius", "leaf"][..],
        &["blast-radius", "shapes::total"],
        &["blast-radius", "src/lib.rs"],
        &["blast-radius", "src/shapes.rs", "--depth", "5"],
        &["blast-radius", "src/old.rs"],
        &["blast-radius", "gone"],
        &["blast-radius", "old::legacy"],
    ] {
        let (view, commits) = answer(args, false);
        let (every, _) = answer(args, true);
        assert_eq!(view, every, "{args:?}");
        for commit in commits {
            assert_eq!(commit, head.trim(), "{args:?}");
        }
    }
}

/// Valid JSON spellings of the `history_delta` key that a byte scan for the
/// compact form misses (whitespace before the colon, an escaped character)
/// still read as delta-encoded history: the head view answers exactly as
/// over the compact graph (Codex review of PR 614).
#[test]
fn head_view_reads_delta_markers_however_the_key_is_spelled() {
    let fx = fixture();
    let compact = std::fs::read_to_string(&fx.graph).expect("graph reads");
    assert!(compact.contains("\"history_delta\":"), "fixture has deltas");
    for (name, spelled) in [
        ("spaced", "\"history_delta\" :"),
        ("escaped", "\"history\\u005fdelta\":"),
    ] {
        let rewritten = fx.root.join(format!("{name}.graph.jsonl"));
        std::fs::write(&rewritten, compact.replace("\"history_delta\":", spelled))
            .expect("graph writes");
        let source = ["--graph", rewritten.to_str().expect("utf-8")];
        for lane in [
            &["symbol", "user"][..],
            &["symbol", "old::legacy"],
            &["file", "src/lib.rs"],
            &["symbols", "*e*"],
        ] {
            assert_eq!(
                run_on(&fx, lane, &source, false),
                run(&fx, lane, false),
                "eg query {} over the {name} graph",
                lane.join(" ")
            );
        }
    }
}

/// A function trunk still has when a branch deletes it: the merge that
/// brings the deletion into trunk is where the lifeline last sees it removed
/// (it is present at trunk, one Git parent of the merge), so `query symbol`
/// names the merge as the deleting commit. Replay visits trunk's commits
/// first, then the branch's, so trunk's tip version is superseded only by
/// order, not by a retirement; the head view keeps it at that merge parent
/// and answers exactly as the full rebuild (Codex review of PR 614).
#[test]
fn head_view_names_the_same_deleting_commit_across_a_merge() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    let write = |path: &str, text: Option<&str>| {
        let full = repo.join(path);
        match text {
            Some(text) => fs::write(full, text).expect("write"),
            None => fs::remove_file(full).expect("remove"),
        }
    };
    let commit = |date: &str, message: &str| {
        git(&repo, &["add", "-A"], date);
        git(&repo, &["commit", "-q", "-m", message], date);
    };
    let day = "2026-03-01T00:00:00Z";
    git(&repo, &["init", "-q", "-b", "trunk"], day);
    git(&repo, &["config", "commit.gpgsign", "false"], day);
    write("Cargo.toml", Some(MANIFEST_V1));
    write(
        "src/lib.rs",
        Some("pub mod doomed;\npub fn keep() -> u32 {\n    1\n}\n"),
    );
    write(
        "src/doomed.rs",
        Some("pub fn doomed() -> u32 {\n    2\n}\n"),
    );
    commit(day, "a");
    git(&repo, &["checkout", "-q", "-b", "side"], day);
    write("src/side.rs", Some("pub fn side() -> u32 {\n    3\n}\n"));
    commit("2026-03-02T00:00:00Z", "b1");
    write("src/doomed.rs", None);
    write("src/lib.rs", Some("pub fn keep() -> u32 {\n    1\n}\n"));
    commit("2026-03-03T00:00:00Z", "b2");
    git(&repo, &["checkout", "-q", "trunk"], day);
    write("src/other.rs", Some("pub fn other() -> u32 {\n    4\n}\n"));
    commit("2026-03-04T00:00:00Z", "c");
    write("src/more.rs", Some("pub fn more() -> u32 {\n    5\n}\n"));
    commit("2026-03-05T00:00:00Z", "d");
    git(
        &repo,
        &["merge", "-q", "--no-ff", "-m", "e", "side"],
        "2026-03-06T00:00:00Z",
    );

    let graph = root.join("history.jsonl");
    CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args([
            "scan-history",
            repo.to_str().expect("utf-8"),
            "--out",
            graph.to_str().expect("utf-8"),
            "--no-index",
        ])
        .assert()
        .success();
    let fx = Fixture {
        _dir: dir,
        root,
        graph,
    };
    for lane in [
        &["symbol", "doomed"][..],
        &["symbol", "doomed::doomed"],
        &["symbols", "*doomed*"],
        &["file", "src/doomed.rs"],
    ] {
        assert_eq!(
            run(&fx, lane, false),
            run(&fx, lane, true),
            "eg query {} differs between views",
            lane.join(" ")
        );
    }
}

/// Every stored version of `leaf` in the fixture graph, as line indices, in
/// the order its commits replayed.
fn leaf_versions(lines: &[String]) -> Vec<usize> {
    let mut versions: Vec<(String, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            (value["kind"] == "Symbol" && value["name"] == "leaf").then(|| {
                let time = value["temporal"]["valid_time"].as_str().expect("stamped");
                (time.to_owned(), index)
            })
        })
        .collect();
    versions.sort();
    versions.into_iter().map(|(_, index)| index).collect()
}

/// The planning pass types only the fields a plan reads (ADR 0015, issue
/// #652). A mistyped field elsewhere fails the read when the answer needs the
/// line, and does not when a later version superseded it; `eg validate`
/// reports both. Syntax and schema version are checked on every line.
#[test]
fn a_superseded_line_is_checked_for_syntax_and_version_only() {
    let fx = fixture();
    let lines: Vec<String> = fs::read_to_string(&fx.graph)
        .expect("graph reads")
        .lines()
        .map(str::to_owned)
        .collect();
    let versions = leaf_versions(&lines);
    let (&superseded, &live) = (
        versions.first().expect("leaf is stored"),
        versions.last().expect("leaf is stored"),
    );
    assert_ne!(superseded, live, "leaf was edited");
    let clean = run(&fx, &["symbol", "leaf"], false);
    assert!(clean.starts_with("exit: Some(0)"), "{clean}");

    let path = fx.root.join("damaged.graph.jsonl");
    let source = ["--graph", path.to_str().expect("utf-8")];
    let damaged = |index: usize, damage: &dyn Fn(&str) -> String| {
        let mut lines = lines.clone();
        let broken = damage(&lines[index]);
        assert_ne!(broken, lines[index], "the line is damaged");
        lines[index] = broken;
        fs::write(&path, lines.join("\n") + "\n").expect("graph writes");
        run_on(&fx, &["symbol", "leaf"], &source, false)
    };
    let validate_fails = || {
        let output = CargoCommand::cargo_bin("egregore")
            .expect("binary builds")
            .arg("validate")
            .arg(&path)
            .output()
            .expect("eg runs");
        assert!(!output.status.success(), "eg validate reports the line");
    };
    let mistype = |line: &str| line.replacen("\"summary\":\"", "\"summary\":7,\"was\":\"", 1);
    let truncate = |line: &str| line[..line.len() - 1].to_owned();
    let future = |line: &str| {
        let start = line.find("\"schema_version\":").expect("versioned") + 17;
        let digits = line[start..].find([',', '}']).expect("a number");
        format!("{}999999{}", &line[..start], &line[start + digits..])
    };

    assert_eq!(damaged(superseded, &mistype), clean);
    validate_fails();

    let fails_at = |index: usize, out: &str| {
        assert!(!out.starts_with("exit: Some(0)"), "{out}");
        assert!(out.contains(&format!("line {}", index + 1)), "{out}");
    };
    fails_at(live, &damaged(live, &mistype));
    validate_fails();
    fails_at(superseded, &damaged(superseded, &truncate));
    let unknown = damaged(superseded, &future);
    assert!(unknown.starts_with("exit: Some(1)"), "{unknown}");
    assert!(unknown.contains("unknown_schema_version"), "{unknown}");
}
