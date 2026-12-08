//! Characterization tests for the corpus-narrowing step of the current-state
//! code lanes (the #427/#456 corpus-mode contract, `docs/cli/corpus-modes.md`).
//!
//! Nine CLI lanes narrow the record slice before they run: `deps`,
//! `transitive-callers`, `transitive-callees`, `path`, `who-constructs`,
//! `uses`, `who-imports`, `diagram`, and `tests`. Each one picks a corpus
//! mode and then keeps either the HEAD-current records or one commit's
//! snapshot. These tests pin the exact stdout, stderr, and exit code of every
//! lane under every mode it accepts, so a change to how the slice is narrowed
//! cannot change any answer by a single byte.
//!
//! The fixture is a real two-commit Git repository replayed by
//! `scan-history`, with fixed author and committer dates so commit SHAs are
//! stable. The temp-dir path is replaced by `<ROOT>` before comparison.
//!
//! The expected outputs live in `tests/fixtures/corpus_narrowing/`. To
//! regenerate them after a deliberate output change, run this module with
//! `EGREGORE_BLESS_CORPUS_NARROWING=1`.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use assert_cmd::Command as CargoCommand;

const C1_SOURCE: &str = "use std::collections::HashMap;\n\
\n\
pub struct Widget {\n    pub n: u32,\n}\n\
\n\
pub fn leaf() -> u32 {\n    1\n}\n\
\n\
pub fn gone() -> u32 {\n    leaf()\n}\n\
\n\
pub fn user() -> u32 {\n    let w = Widget { n: gone() };\n    w.n + leaf()\n}\n\
\n\
pub fn table() -> HashMap<u32, u32> {\n    HashMap::new()\n}\n\
\n\
#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn user_is_two() {\n        assert_eq!(user(), 2);\n    }\n}\n";

const C2_SOURCE: &str = "use std::fmt::Write;\n\
\n\
pub struct Widget {\n    pub n: u32,\n}\n\
\n\
pub fn leaf() -> u32 {\n    1\n}\n\
\n\
pub fn user() -> u32 {\n    let w = Widget { n: leaf() };\n    w.n + leaf()\n}\n\
\n\
pub fn render(out: &mut String) {\n    let _ = write!(out, \"{}\", user());\n}\n\
\n\
#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn user_is_two() {\n        assert_eq!(user(), 2);\n    }\n}\n";

fn git(repo: &Path, args: &[&str], date: &str) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .env("GIT_AUTHOR_NAME", "Echo Fixture")
        .env("GIT_AUTHOR_EMAIL", "echo@example.invalid")
        .env("GIT_COMMITTER_NAME", "Echo Fixture")
        .env("GIT_COMMITTER_EMAIL", "echo@example.invalid")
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
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    graph: PathBuf,
    c1: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    let d1 = "2026-03-01T00:00:00Z";
    let d2 = "2026-04-01T00:00:00Z";
    git(&repo, &["init", "-q", "-b", "trunk"], d1);
    git(&repo, &["config", "commit.gpgsign", "false"], d1);
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"echo_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write manifest");
    fs::write(repo.join("src/lib.rs"), C1_SOURCE).expect("write c1");
    git(&repo, &["add", "."], d1);
    git(&repo, &["commit", "-q", "-m", "c1"], d1);
    let c1 = git(&repo, &["rev-parse", "HEAD"], d1);
    fs::write(repo.join("src/lib.rs"), C2_SOURCE).expect("write c2");
    git(&repo, &["add", "."], d2);
    git(&repo, &["commit", "-q", "-m", "c2"], d2);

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
        c1,
    }
}

/// Runs one `eg query` invocation and renders its exit code, stdout, and
/// stderr as one block, with the temp-dir path replaced by `<ROOT>`.
fn transcript(fx: &Fixture, args: &[&str]) -> String {
    let output = CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .arg("query")
        .args(args)
        .arg("--graph")
        .arg(&fx.graph)
        .output()
        .expect("eg runs");
    let root = fx.root.to_str().expect("utf-8");
    let clean = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(root, "<ROOT>");
    format!(
        "$ eg query {}\nexit: {:?}\n--- stdout\n{}--- stderr\n{}",
        args.join(" "),
        output.status.code(),
        clean(&output.stdout),
        clean(&output.stderr),
    )
}

/// Every mode a lane accepts. `pin` lanes also take `--at`/`--as-of`;
/// `flags` lanes also take `--at-head`/`--all-history`.
fn modes(fx: &Fixture, flags: bool, pin: bool) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![vec![]];
    if flags {
        out.push(vec!["--all-history".into()]);
        out.push(vec!["--at-head".into()]);
        out.push(vec!["--at-head".into(), "--all-history".into()]);
    }
    if pin {
        out.push(vec!["--at".into(), fx.c1.clone()]);
        out.push(vec!["--as-of".into(), "2026-03-15T00:00:00Z".into()]);
        out.push(vec!["--at".into(), "ffffffffffff".into()]);
    }
    if flags && pin {
        out.push(vec!["--at".into(), fx.c1.clone(), "--all-history".into()]);
        out.push(vec![
            "--as-of".into(),
            "2026-03-15T00:00:00Z".into(),
            "--at-head".into(),
        ]);
    }
    out
}

fn lane_transcript(fx: &Fixture, base: &[&str], flags: bool, pin: bool) -> String {
    let mut text = String::new();
    for mode in modes(fx, flags, pin) {
        let mut args: Vec<&str> = base.to_vec();
        args.extend(mode.iter().map(String::as_str));
        let _ = writeln!(text, "{}", transcript(fx, &args));
    }
    text
}

fn check(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/corpus_narrowing")
        .join(format!("{name}.txt"));
    if std::env::var_os("EGREGORE_BLESS_CORPUS_NARROWING").is_some() {
        fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
        fs::write(&path, actual).expect("write golden");
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display()));
    assert_eq!(
        actual, expected,
        "{name}: output drifted from the pinned characterization"
    );
}

#[test]
fn deps_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let mut text = lane_transcript(&fx, &["deps", "user"], true, true);
    text.push_str(&lane_transcript(&fx, &["deps", "gone"], true, true));
    check("deps", &text);
}

#[test]
fn transitive_callers_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let text = lane_transcript(&fx, &["transitive-callers", "leaf"], true, true);
    check("transitive_callers", &text);
}

#[test]
fn transitive_callees_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let text = lane_transcript(&fx, &["transitive-callees", "user"], true, true);
    check("transitive_callees", &text);
}

#[test]
fn path_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let text = lane_transcript(&fx, &["path", "user", "leaf"], true, true);
    check("path", &text);
}

#[test]
fn who_constructs_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let text = lane_transcript(&fx, &["who-constructs", "Widget"], true, true);
    check("who_constructs", &text);
}

#[test]
fn uses_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let mut text = lane_transcript(&fx, &["uses", "std::collections::HashMap"], true, true);
    text.push_str(&lane_transcript(&fx, &["uses", "std::fmt"], true, true));
    check("uses", &text);
}

#[test]
fn who_imports_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let mut text = lane_transcript(&fx, &["who-imports", "std::collections"], true, false);
    text.push_str(&lane_transcript(
        &fx,
        &["who-imports", "std::fmt"],
        true,
        false,
    ));
    check("who_imports", &text);
}

#[test]
fn diagram_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let text = lane_transcript(&fx, &["diagram", "user"], false, true);
    check("diagram", &text);
}

#[test]
fn tests_output_is_pinned_under_every_corpus_mode() {
    let fx = fixture();
    let text = lane_transcript(&fx, &["tests", "leaf"], false, true);
    check("tests", &text);
}
