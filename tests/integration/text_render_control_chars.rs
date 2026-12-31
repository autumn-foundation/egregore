//! Hostile repository content never reaches a terminal raw through a
//! `--format text` render.
//!
//! Threat model: an attacker who controls the CONTENT of a repository — a
//! tracked filename, or the text of a `// TODO` comment — can make an operator
//! who runs `eg scan` and then any of these query lanes with `--format text`
//! receive raw ANSI escape sequences (clear the screen, retitle the window,
//! recolour or overwrite earlier lines) or forged output lines. Both values are
//! ordinary Unix bytes the scan records faithfully, so the scan is right to
//! keep them; the render is where they must be neutralized. The JSON output is
//! not affected (`serde_json` escapes control characters), and the lanes that
//! already route store-read values through `embeddings::sanitized_handle`
//! (`resolve`, `origin`, `diagnostics`) are the precedent this pins.
//!
//! Every lane below is driven through the real `egregore` binary over a graph
//! the real `eg scan` / `eg scan-history` produced from a crafted Git fixture.
#![cfg(unix)]

use std::{
    path::Path,
    process::{Command, Stdio},
};

const ESC: char = '\u{1b}';

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A two-commit repository whose content carries terminal control sequences:
/// a tracked filename with an SGR escape, and a TODO note with a clear-screen,
/// an OSC window-title escape and a carriage return.
fn hostile_repo(root: &Path) -> (String, String) {
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("mkdir");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "warden@example.invalid"]);
    git(&repo, &["config", "user.name", "Warden"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    // A remote URL in the shipped `.git/config` becomes the repository's
    // identity summary and human selector (`o/r<ESC>[31mURL`).
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://example.invalid/o/r{ESC}[31mURL.git"),
        ],
    );
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"hostile\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write manifest");
    std::fs::write(
        repo.join("src/lib.rs"),
        format!(
            "pub fn helper() -> u32 {{ 1 }}\n\
             // TODO: harmless{ESC}[2J{ESC}]0;PWNED{ESC}\\\rFORGED\n\
             mod x;\n"
        ),
    )
    .expect("write lib");
    let evil = repo.join(format!("src/evil{ESC}[31mRED.rs"));
    std::fs::write(
        &evil,
        "// FIXME note\n\
         pub fn evil() -> u32 { crate::helper().unwrap() }\n\
         pub unsafe fn raw() {}\n\
         pub fn lose() { let _ = std::fs::write(\"x\", \"\"); }\n\
         pub async fn stall() { std::thread::sleep(WAIT) }\n\
         pub struct L { a: std::sync::Mutex<u8>, b: std::sync::Mutex<u8> }\n\
         pub fn hold(l: &L) { let _g = l.a.lock(); l.b.lock().unwrap(); }\n\
         pub enum Shade { Dark, Light }\npub fn dim(s: Shade) -> bool { s == Shade::Dark }\n\
         pub fn cp(src: u8, dst: u8) {}\npub fn pc(src: u8, dst: u8) { cp(dst, src) }\n\
         pub fn stop() { std::process::exit(1) }\n\
         pub fn order(s: std::collections::HashSet<u8>) -> Vec<u8> { s.into_iter().collect() }\n\
         pub fn open() {}\npub fn check() {}\n\
         pub fn a() { open(); check(); }\npub fn b() { open(); check(); }\n\
         pub fn d() { open(); check(); }\npub fn e() { open(); check(); }\n\
         pub fn c() { open(); }\n\
         #[test]\nfn ticks() { std::time::Instant::now(); }\n",
    )
    .expect("write evil");
    // An unindexed file whose extension carries a clear-screen: scan
    // coverage counts it under that extension.
    std::fs::write(repo.join(format!("notes.x{ESC}[2J")), "skipped\n").expect("write notes");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("src/other.rs"), "pub fn other() -> u32 { 2 }\n")
        .expect("write other");
    std::fs::write(
        &evil,
        "// FIXME note\n\
         pub fn evil() -> u32 { crate::helper().unwrap() + 1 }\n\
         pub unsafe fn raw() {}\n\
         pub fn lose() { let _ = std::fs::write(\"x\", \"\"); }\n\
         pub async fn stall() { std::thread::sleep(WAIT) }\n\
         pub struct L { a: std::sync::Mutex<u8>, b: std::sync::Mutex<u8> }\n\
         pub fn hold(l: &L) { let _g = l.a.lock(); l.b.lock().unwrap(); }\n\
         pub enum Shade { Dark, Light }\npub fn dim(s: Shade) -> bool { s == Shade::Dark }\n\
         pub fn cp(src: u8, dst: u8) {}\npub fn pc(src: u8, dst: u8) { cp(dst, src) }\n\
         pub fn stop() { std::process::exit(1) }\n\
         pub fn order(s: std::collections::HashSet<u8>) -> Vec<u8> { s.into_iter().collect() }\n\
         pub fn open() {}\npub fn check() {}\n\
         pub fn a() { open(); check(); }\npub fn b() { open(); check(); }\n\
         pub fn d() { open(); check(); }\npub fn e() { open(); check(); }\n\
         pub fn c() { open(); }\n\
         #[test]\nfn ticks() { std::time::Instant::now(); }\n\
         pub fn added() {}\n",
    )
    .expect("rewrite evil");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "two"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    (base, head)
}

fn eg(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_egregore"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute")
}

/// Any control character other than the line separator the renderer itself
/// writes. A `\n` inside a VALUE would forge a line, but the fixture's values
/// carry `\r`/ESC, which this catches directly.
fn raw_controls(text: &str) -> Vec<char> {
    text.chars()
        .filter(|c| c.is_control() && *c != '\n')
        .collect()
}

/// Runs each `eg query` lane with `--format text` (unless the lane names its
/// own `--format`), requires it to render a hostile row, and fails listing
/// every lane whose stdout carries a raw control character.
fn assert_query_lanes_neutralize(lanes: &[Vec<&str>]) {
    let mut leaks = Vec::new();
    for lane in lanes {
        let mut args = vec!["query"];
        args.extend(lane.iter().copied());
        if !lane.contains(&"--format") {
            args.extend(["--format", "text"]);
        }
        let output = eg(&args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        // The lane must actually render the hostile row, or the check below
        // would pass vacuously.
        assert!(
            stdout.contains("[31mRED") || stdout.contains("PWNED"),
            "{} rendered no hostile row (exit {:?}): {stdout}\n{}",
            lane[0],
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let controls = raw_controls(&stdout);
        if !controls.is_empty() {
            leaks.push(format!("{}: {controls:?}", lane[0]));
        }
    }
    assert!(
        leaks.is_empty(),
        "raw control characters reached --format text output:\n{}",
        leaks.join("\n")
    );
}

#[test]
fn text_renders_neutralize_control_characters_from_repository_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (base, head) = hostile_repo(dir.path());
    let repo = dir.path().join("repo");
    let graph = dir.path().join("g.jsonl");
    let history = dir.path().join("h.jsonl");
    let repo_s = repo.to_str().expect("utf-8 path");
    let graph_s = graph.to_str().expect("utf-8 path");
    let history_s = history.to_str().expect("utf-8 path");
    for (cmd, out) in [("scan", graph_s), ("scan-history", history_s)] {
        let output = eg(&[cmd, repo_s, "--out", out, "--no-index"]);
        assert!(
            output.status.success(),
            "{cmd} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Lanes that take a handle name the hostile symbol or file. The handle is
    // what an operator copies from an earlier answer, and every line these
    // lanes print — header and rows — carries store-read values too.
    let evil_symbol = format!("evil{ESC}[31mRED::evil");
    let evil_file = format!("src/evil{ESC}[31mRED.rs");
    let evil_line = format!("{evil_file}:2");
    let lanes: Vec<Vec<&str>> = vec![
        vec!["transitive-callees", &evil_symbol, "--graph", graph_s],
        vec!["deps", &evil_symbol, "--graph", graph_s],
        vec!["path", &evil_symbol, "helper", "--graph", graph_s],
        vec!["symbol", &evil_symbol, "--graph", graph_s],
        vec!["locate", &evil_line, "--graph", graph_s],
        vec!["lifeline", &evil_symbol, "--graph", history_s],
        vec![
            "coupling",
            &evil_file,
            "--min-support",
            "1",
            "--graph",
            history_s,
        ],
        vec!["file", &evil_file, "--at", &head, "--graph", history_s],
        vec!["debt-markers", "--graph", graph_s],
        vec!["unsafe-sites", "--graph", graph_s],
        vec!["async-blocking", "--graph", graph_s],
        vec!["lock-order", "--graph", graph_s],
        vec!["who-matches", "Shade", "--graph", graph_s],
        vec!["swapped-args", "--graph", graph_s],
        vec!["dropped-errors", "--graph", graph_s],
        vec!["effects", "--graph", graph_s],
        vec!["call-habits", "--min-support=2", "--graph", graph_s],
        vec!["hash-order", "--graph", graph_s],
        vec!["test-hazards", "--graph", graph_s],
        vec!["unwrap-expect", "--graph", graph_s],
        vec!["undocumented", "--graph", graph_s],
        vec!["transitive-callers", "helper", "--graph", graph_s],
        vec!["complexity", "--graph", graph_s],
        vec!["dead-code", "--graph", graph_s],
        vec!["blind-spots", "--graph", graph_s],
        vec!["churn", "--graph", history_s],
        vec!["recency", "--graph", history_s],
        vec!["hotspots", "--graph", history_s],
        vec!["ownership", "--graph", history_s],
        vec!["orient", "--graph", graph_s],
        vec![
            "since",
            "--tx-after",
            "1970-01-01T00:00:00Z",
            "--graph",
            graph_s,
        ],
        vec![
            "symbol",
            &evil_symbol,
            "--tx-as-of",
            "2099-01-01T00:00:00Z",
            "--graph",
            graph_s,
        ],
        vec!["belief-timeline", &evil_symbol, "--graph", graph_s],
        vec!["diagram", &evil_symbol, "--graph", graph_s],
        // The diagram lane's default renderers print to the terminal too.
        vec![
            "diagram",
            &evil_symbol,
            "--format",
            "mermaid",
            "--graph",
            graph_s,
        ],
        vec![
            "diagram",
            &evil_symbol,
            "--format",
            "dot",
            "--graph",
            graph_s,
        ],
        vec![
            "public-api-deltas",
            &base,
            &head,
            "--include-internal",
            "--graph",
            history_s,
        ],
    ];

    assert_query_lanes_neutralize(&lanes);
}

/// `eg brief --format text` prints the working-tree diff's changed paths and
/// the stored File/Symbol paths they resolve to. A hostile tracked filename
/// with an uncommitted edit reaches both rows.
#[test]
fn brief_text_render_neutralizes_control_characters_from_repository_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    hostile_repo(dir.path());
    let repo = dir.path().join("repo");
    let graph = dir.path().join("g.jsonl");
    let repo_s = repo.to_str().expect("utf-8 path");
    let graph_s = graph.to_str().expect("utf-8 path");
    let output = eg(&["scan", repo_s, "--out", graph_s, "--no-index"]);
    assert!(
        output.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::write(
        repo.join(format!("src/evil{ESC}[31mRED.rs")),
        "// FIXME note\npub fn evil() -> u32 { 3 }\n",
    )
    .expect("dirty the hostile file");

    let output = eg(&["brief", repo_s, "--graph", graph_s, "--format", "text"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("[31mRED"),
        "brief rendered no hostile row (exit {:?}): {stdout}\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let controls = raw_controls(&stdout);
    assert!(
        controls.is_empty(),
        "raw control characters reached brief --format text output: {controls:?}"
    );
}

/// `eg repos` and `eg inspect` print the repository identity (the remote URL
/// from the repository's own `.git/config`), its human selector, and the
/// scan coverage's skipped-extension labels (from tracked filenames).
#[test]
fn store_summary_text_renders_neutralize_control_characters_from_repository_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    hostile_repo(dir.path());
    let repo = dir.path().join("repo");
    let graph = dir.path().join("g.jsonl");
    let repo_s = repo.to_str().expect("utf-8 path");
    let graph_s = graph.to_str().expect("utf-8 path");
    let output = eg(&["scan", repo_s, "--out", graph_s, "--no-index"]);
    assert!(
        output.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut leaks = Vec::new();
    for (command, marker) in [("repos", "[31mURL"), ("inspect", "[31mURL")] {
        let output = eg(&[command, graph_s, "--format", "text"]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(marker),
            "{command} rendered no hostile row (exit {:?}): {stdout}\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        if command == "inspect" {
            assert!(
                stdout.contains("[2j"),
                "inspect rendered no hostile skipped extension: {stdout}"
            );
        }
        let controls = raw_controls(&stdout);
        if !controls.is_empty() {
            leaks.push(format!("{command}: {controls:?}"));
        }
    }
    assert!(
        leaks.is_empty(),
        "raw control characters reached --format text output:\n{}",
        leaks.join("\n")
    );
}
