//! Onramp clean-room harness: first answer from a bounded-history store.
//!
//! Follows the README's manual onboarding sequence ("5. Manual alternative")
//! verbatim against a fresh Git repository, with the one documented way to
//! bound history replay on a long-lived repo: `eg scan-history --max-commits`
//! (issue #256, `docs/cli/scan-history.md`). Every step is logged to stderr
//! (`onramp step N: <command> -> exit <code>`) so a failing run names the
//! exact step that broke.
//!
//! Deviation from the README, recorded rather than hidden: the tree ingest
//! omits `--embed`, because embedding needs a one-time model download and this
//! harness must run offline. The structural answer it checks does not depend
//! on embeddings.
//!
//! Baseline (trunk c54c567): step 4, the history ingest, exited 1 with
//! `source node ... has not been written` — the windowed replay emitted a
//! `PARENT_OF` edge from the out-of-window parent of its oldest commit.

#![allow(missing_docs)]
// The journey ingests into an embedded store, which needs the embedded adapter.
#![cfg(feature = "embedded-aletheiadb")]

use std::{
    fmt::Write as _,
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

use assert_cmd::Command as CargoCommand;

fn git(repo: &Path, args: &[&str], date: Option<&str>) {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo).args(args).stdin(Stdio::null());
    if let Some(date) = date {
        command
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = command.output().expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A small but real-shaped repository: twelve commits growing one crate, so a
/// ten-commit window cuts history mid-stream like it would on a real project.
fn fresh_repository(repo: &Path) {
    fs::create_dir_all(repo.join("src")).expect("src dir should be created");
    git(repo, &["init", "-q"], None);
    for (key, value) in [
        ("user.email", "onramp@example.invalid"),
        ("user.name", "Onramp"),
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
    ] {
        git(repo, &["config", key, value], None);
    }
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"widget\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest should be written");
    let mut body =
        String::from("pub fn parse_widget(input: &str) -> usize {\n    input.len()\n}\n");
    for day in 1..=12 {
        writeln!(
            body,
            "\npub fn step_{day}(x: usize) -> usize {{\n    parse_widget(\"{day}\") + x\n}}"
        )
        .expect("writing to a String cannot fail");
        fs::write(repo.join("src/lib.rs"), &body).expect("source should be written");
        git(repo, &["add", "."], None);
        git(
            repo,
            &["commit", "-q", "-m", &format!("step {day}")],
            Some(&format!("2026-02-{day:02}T00:00:00Z")),
        );
    }
}

/// Runs one onboarding step from inside `repo` and logs it.
fn step(index: usize, repo: &Path, args: &[&str]) -> Output {
    let output = CargoCommand::cargo_bin("egregore")
        .expect("binary should run")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("step should run");
    eprintln!(
        "onramp step {index}: egregore {} -> exit {}",
        args.join(" "),
        output.status.code().unwrap_or(-1)
    );
    output
}

fn assert_step_ok(index: usize, output: &Output) {
    assert!(
        output.status.success(),
        "onramp step {index} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn manual_sequence_with_bounded_history_reaches_a_first_answer() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("widget");
    fresh_repository(&repo);
    let work = temp.path().join("work");
    fs::create_dir_all(&work).expect("work dir should be created");
    let graph = work.join("graph.jsonl");
    let history = work.join("history.graph.jsonl");
    let data_dir = work.join("store");
    let (graph, history, data_dir) = (
        graph.to_str().expect("utf-8 path"),
        history.to_str().expect("utf-8 path"),
        data_dir.to_str().expect("utf-8 path"),
    );

    let steps: [Vec<&str>; 5] = [
        vec!["scan", ".", "--out", graph],
        vec![
            "ingest",
            graph,
            "--adapter",
            "embedded",
            "--data-dir",
            data_dir,
        ],
        vec!["scan-history", ".", "--out", history, "--max-commits", "10"],
        vec![
            "ingest",
            history,
            "--adapter",
            "embedded",
            "--data-dir",
            data_dir,
        ],
        vec![
            "query",
            "symbol",
            "parse_widget",
            "--data-dir",
            data_dir,
            "--format",
            "text",
        ],
    ];
    let mut last = None;
    for (index, args) in steps.iter().enumerate() {
        let output = step(index + 1, &repo, args);
        assert_step_ok(index + 1, &output);
        last = Some(output);
    }

    let answer =
        String::from_utf8(last.expect("five steps ran").stdout).expect("answer should be utf-8");
    assert!(
        answer.contains("parse_widget") && answer.contains("src/lib.rs"),
        "the first answer must cite the symbol and its file, got:\n{answer}"
    );
}
