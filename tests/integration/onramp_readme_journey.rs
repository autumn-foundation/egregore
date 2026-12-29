//! Onramp clean-room harness: a developer working down the README.
//!
//! In a fresh Git repository it runs every command of every `powershell` block
//! of `README.md`, in document order, read from the README itself. The fixture
//! defines the names that the README uses (`scan_repository`, `src/lib.rs`), and
//! is otherwise an ordinary task-queue crate: a module is named
//! `task_priority_queue_store`, a test `network_request_timeout_is_reported`.
//! Every command is logged to stderr (`onramp readme / <section>: <command> ->
//! <outcome>`).
//!
//! What is checked:
//!
//! 1. every command exits 0, and a query prints something;
//! 2. the answer about a symbol shows its doc comment as the source has it.
//!
//! Deviations from the README, recorded rather than hidden:
//!
//! - `cargo run --` becomes `egregore`, the binary under test, and `init` gets
//!   `--no-embed`, because this harness runs offline;
//! - a placeholder is filled in when it stands for a name of the reader's own
//!   code, or a commit. A command that still holds one is a form, not a command;
//! - commands are skipped with a reason ([`skip_reason`]) when they need the
//!   model, the network, a process that never ends, or the reader's own file.

#![allow(missing_docs)]
#![cfg(all(unix, feature = "embeddings", feature = "embedded-aletheiadb"))]

use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
};

use assert_cmd::cargo::cargo_bin;

use crate::onramp_skill_recipes::recipes_in;

const README: &str = include_str!("../../README.md");

/// The words of the doc comment that a reader must get back.
const DOC: &str = "Scans the store that `task_priority_queue_store` fills.";

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-03-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-03-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout)
        .expect("git output should be UTF-8")
        .trim()
        .to_owned()
}

/// A task-queue crate with one commit and a GitHub remote.
fn fresh_repository(repo: &Path) {
    let lib = format!(
        "//! Task queue.\n\npub mod task_priority_queue_store;\n\n/// {DOC}\n\
         pub fn scan_repository(root: &str) -> usize {{\n    \
         task_priority_queue_store::push(root.len())\n}}\n"
    );
    for (path, text) in [
        (
            "Cargo.toml",
            "[package]\nname = \"queue\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", lib.as_str()),
        (
            "src/task_priority_queue_store.rs",
            "//! Store.\n\n/// Pushes one task.\npub fn push(size: usize) -> usize {\n    \
             size + 1\n}\n",
        ),
        (
            "tests/network.rs",
            "#[test]\nfn network_request_timeout_is_reported() {\n    \
             assert_eq!(queue::scan_repository(\"a\"), 2);\n}\n",
        ),
    ] {
        let path = repo.join(path);
        fs::create_dir_all(path.parent().expect("file has a parent"))
            .expect("source dir should be created");
        fs::write(path, text).expect("source should be written");
    }
    git(repo, &["init", "-q"]);
    for args in [
        ["config", "user.email", "onramp@example.invalid"],
        ["config", "user.name", "Onramp"],
        ["config", "commit.gpgsign", "false"],
    ] {
        git(repo, &args);
    }
    git(
        repo,
        &["remote", "add", "origin", "https://github.com/owner/name"],
    );
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "queue"]);
}

/// Why this harness does not run `command`, if it does not.
fn skip_reason(command: &str) -> Option<&'static str> {
    let has = |part: &str| command.contains(part);
    if command.starts_with("cargo ") {
        Some("builds or tests egregore itself")
    } else if command.starts_with("pip ") || command.starts_with("python ") {
        Some("downloads the model")
    } else if has(" semantic ") || has(" --embed") || has(".egregore-semantic") {
        Some("needs the model")
    } else if has("import github") {
        Some("needs the network")
    } else if has("--watch") || has("daemon start") || has("egregore mcp") {
        Some("runs until it is stopped")
    } else if has("import-codex") || has("import-traj") || has("agent-memory.jsonl") {
        Some("the reader's own file")
    } else if has("evidence-freshness") {
        Some("asks about agent notes, and a new store has none")
    } else if has("<") {
        Some("a form, not a command")
    } else {
        None
    }
}

#[test]
fn every_readme_command_answers_on_a_fresh_repository() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("name");
    fresh_repository(&repo);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let bin = cargo_bin("egregore");
    let path = format!(
        "{}:{}",
        bin.parent().expect("binary has a parent").display(),
        env::var("PATH").expect("PATH should be set")
    );

    let mut failures: Vec<String> = Vec::new();
    let mut ran = 0;
    let mut documented = 0;
    for recipe in recipes_in(&[("README.md", README)]) {
        let mut runnable = recipe
            .command
            .replace("cargo run -- ", "egregore ")
            .replace("<commit-sha>", &head)
            .replace("<module::function>", "scan_repository")
            .replace("<function>", "scan_repository")
            .replace("<name>", "scan_repository")
            .replace("<symbol>", "scan_repository")
            .replace("<path/to/file.rs>", "src/lib.rs");
        if runnable.starts_with("egregore init ") {
            runnable.push_str(" --no-embed");
        }
        let log = |outcome: &str| {
            eprintln!(
                "onramp readme / {}: {} -> {outcome}",
                recipe.section, recipe.command
            );
        };
        if let Some(why) = skip_reason(&runnable) {
            log(&format!("skipped ({why})"));
            continue;
        }
        let output = Command::new("sh")
            .args(["-c", &runnable])
            .current_dir(&repo)
            .env("PATH", &path)
            .stdin(Stdio::null())
            .output()
            .expect("sh should run");
        ran += 1;
        let stdout = String::from_utf8_lossy(&output.stdout);
        // `init` answers 3 when the store is current already, as the README says.
        let current = runnable.contains(" init ") && output.status.code() == Some(3);
        let why = if !output.status.success() && !current {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Some(format!(
                "exit {}: {}",
                output.status.code().unwrap_or(-1),
                stdout
                    .lines()
                    .chain(stderr.lines())
                    .find(|line| line.to_ascii_lowercase().contains("fail"))
                    .or_else(|| stderr.lines().last())
                    .unwrap_or("(silent)")
            ))
        } else if runnable.contains(" query ") && stdout.trim().is_empty() {
            Some("empty answer".to_owned())
        } else if runnable.contains(" query symbol ") {
            documented += 1;
            (!stdout.contains(DOC)).then(|| "the doc comment is not in the answer".to_owned())
        } else {
            None
        };
        log(why.as_deref().unwrap_or("ok"));
        if let Some(why) = why {
            failures.push(format!("{}: {} -> {why}", recipe.section, recipe.command));
        }
    }
    assert!(ran > 0 && documented > 0, "the README should hold commands");
    assert!(
        failures.is_empty(),
        "{} of {ran} README commands did not answer:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
