//! Onramp clean-room harness: wiring an agent host to `eg mcp`.
//!
//! Follows README "7. Wire the MCP server into your agent" and
//! `docs/cli/mcp.md` verbatim against a fresh Git repository:
//!
//! 1. `eg init . --data-dir .egregore` in the repository (README step 3);
//! 2. `eg daemon start --data-dir <abs store>` (mcp.md step 2);
//! 3. each copy-paste registration config in `docs/cli/mcp.md` (Claude Code,
//!    Codex CLI, Cursor) is read **from the doc itself**, its `/abs/path/to/…`
//!    placeholders replaced, and spawned the way an agent host spawns it: from
//!    the host's own working directory, which is not the repository;
//! 4. the agent calls `store_freshness` with no arguments, as an agent that
//!    read only the tool schema would.
//!
//! The checked outcome is the trust signal every tool answer carries: a store
//! built from the current clean checkout must answer `fresh: true`. Every step
//! is logged to stderr (`onramp step …`) so a failing run names the step.
//!
//! Deviations from the docs, recorded rather than hidden: `init` passes
//! `--no-embed` (the model download needs the network and this harness runs
//! offline; freshness does not depend on embeddings), and `daemon start`
//! passes `--port 0` so parallel tests never race for the default port.
//!
//! Baseline (trunk b474492): 0 of 6 host spawns (3 configs × 2 host working
//! directories) answered `fresh: true`. With the host in a non-Git directory
//! the verdict was `unknown` ("store predates snapshot stamping or no Git
//! context exists"); with the host in another Git checkout it was
//! `stale_head` ("re-scan before citing them"), a remedy that cannot help.
//! Mechanism: the stdio server compares the store against its own working
//! directory, the configs had no way to name the repository, and agent hosts
//! spawn MCP servers from their own working directory.

#![allow(missing_docs)]
#![cfg(feature = "embedded-aletheiadb")]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use aletheia_egregore::daemon::active_metadata;
use assert_cmd::cargo::cargo_bin;
use serde_json::{Value, json};

const MCP_DOC: &str = include_str!("../../docs/cli/mcp.md");
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(30);

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-03-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-03-01T00:00:00Z")
        .stdin(Stdio::null())
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A one-commit Rust crate with a `.gitignore` for the store, as a user's
/// repository would have after following the README.
fn fresh_repository(repo: &Path, name: &str) {
    fs::create_dir_all(repo.join("src")).expect("src dir should be created");
    git(repo, &["init", "-q"]);
    for (key, value) in [
        ("user.email", "onramp@example.invalid"),
        ("user.name", "Onramp"),
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
    ] {
        git(repo, &["config", key, value]);
    }
    fs::write(
        repo.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .expect("manifest should be written");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn parse_widget(input: &str) -> usize {\n    input.len()\n}\n",
    )
    .expect("source should be written");
    fs::write(repo.join(".gitignore"), ".egregore/\n").expect("gitignore should be written");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "initial"]);
}

fn run(step: &str, cwd: &Path, args: &[&str]) -> Output {
    let output = Command::new(cargo_bin("egregore"))
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("step should run");
    eprintln!(
        "onramp step {step}: egregore {} -> exit {}",
        args.join(" "),
        output.status.code().unwrap_or(-1)
    );
    assert!(
        output.status.success(),
        "onramp step {step} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// The first fenced block of `lang` after the `### <heading>` line.
fn fenced_block_after(heading: &str, lang: &str) -> String {
    let start = MCP_DOC
        .find(&format!("### {heading}\n"))
        .unwrap_or_else(|| panic!("docs/cli/mcp.md has no `### {heading}` section"));
    let rest = &MCP_DOC[start..];
    let fence = format!("```{lang}\n");
    let open = rest
        .find(&fence)
        .unwrap_or_else(|| panic!("`### {heading}` has no ```{lang} block"))
        + fence.len();
    let close = rest[open..].find("```").expect("fenced block should close") + open;
    rest[open..close].to_owned()
}

/// `(command, args)` from a Claude Code / Cursor `mcpServers` JSON block.
fn json_server(heading: &str) -> (String, Vec<String>) {
    let config: Value =
        serde_json::from_str(&fenced_block_after(heading, "json")).expect("config is JSON");
    let server = &config["mcpServers"]["egregore"];
    let command = server["command"].as_str().expect("command").to_owned();
    let args = server["args"]
        .as_array()
        .expect("args")
        .iter()
        .map(|arg| arg.as_str().expect("string arg").to_owned())
        .collect();
    (command, args)
}

/// `(command, args)` from the Codex CLI `[mcp_servers.egregore]` TOML block.
fn toml_server(heading: &str) -> (String, Vec<String>) {
    let config: toml_edit::Document<String> = fenced_block_after(heading, "toml")
        .parse()
        .expect("config is TOML");
    let server = &config["mcp_servers"]["egregore"];
    let command = server["command"].as_str().expect("command").to_owned();
    let args = server["args"]
        .as_array()
        .expect("args")
        .iter()
        .map(|arg| arg.as_str().expect("string arg").to_owned())
        .collect();
    (command, args)
}

/// Replaces the docs' `/abs/path/to/…` placeholders with this run's paths.
fn fill(arg: &str, repo: &Path, store: &Path) -> String {
    match arg {
        "/abs/path/to/eg" => cargo_bin("eg").display().to_string(),
        "/abs/path/to/.egregore" => store.display().to_string(),
        "/abs/path/to/repo" => repo.display().to_string(),
        other => {
            assert!(
                !other.starts_with("/abs/path/to/"),
                "the harness does not know the placeholder {other}"
            );
            other.to_owned()
        }
    }
}

/// Spawns the configured server from `host_cwd` and returns the freshness
/// object an argument-less `store_freshness` call answers with.
fn freshness_from_host(command: &str, args: &[String], host_cwd: &Path) -> Value {
    let mut child = Command::new(command)
        .args(args)
        .current_dir(host_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("mcp server should spawn");
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut send = |payload: Value| {
        let mut line = payload.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .expect("write to mcp stdin");
        stdin.flush().expect("flush mcp stdin");
    };
    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2024-11-05","capabilities":{},
        "clientInfo":{"name":"onramp","version":"0"}}}),
    );
    let init = rx
        .recv_timeout(RESPONSE_TIMEOUT)
        .expect("initialize answer");
    assert!(init.contains("\"egregore\""), "initialize: {init}");
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    send(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"store_freshness","arguments":{}}}),
    );
    let answer = rx
        .recv_timeout(RESPONSE_TIMEOUT)
        .expect("tools/call answer");
    let _ = child.kill();
    let _ = child.wait();
    let response: Value = serde_json::from_str(&answer).expect("JSON-RPC response");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content: {response}"));
    let payload: Value = serde_json::from_str(text).expect("tool payload is JSON");
    assert_eq!(payload["ok"], true, "store_freshness failed: {payload}");
    payload["freshness"].clone()
}

fn wait_for_daemon(store: &Path, up: bool) {
    let started = Instant::now();
    while started.elapsed() < DAEMON_START_TIMEOUT {
        if active_metadata(store).unwrap_or(None).is_some() == up {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !up,
        "daemon did not publish metadata within {DAEMON_START_TIMEOUT:?}"
    );
}

#[test]
fn every_documented_registration_reports_a_fresh_store_from_the_host_cwd() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("widget");
    fresh_repository(&repo, "widget");
    // The two working directories hosts start servers from: a non-Git folder
    // (a desktop app's default) and another project the user has open.
    let plain_host = temp.path().join("host-home");
    fs::create_dir_all(&plain_host).expect("host dir should be created");
    let other_project = temp.path().join("other-project");
    fresh_repository(&other_project, "other");
    let store = repo.join(".egregore");

    run(
        "1 (README §3)",
        &repo,
        &["init", ".", "--data-dir", ".egregore", "--no-embed"],
    );
    let store_arg = store.to_str().expect("utf-8 path");
    run(
        "2 (mcp.md step 2)",
        &repo,
        &["daemon", "start", "--data-dir", store_arg, "--port", "0"],
    );
    wait_for_daemon(&store, true);

    let configs = [
        ("Claude Code", json_server("Claude Code")),
        ("Codex CLI", toml_server("Codex CLI")),
        ("Cursor", json_server("Cursor")),
    ];
    let mut failures = Vec::new();
    let mut spawns = 0;
    for (host, (command, args)) in &configs {
        let command = fill(command, &repo, &store);
        let args: Vec<String> = args.iter().map(|a| fill(a, &repo, &store)).collect();
        for host_cwd in [&plain_host, &other_project] {
            spawns += 1;
            let freshness = freshness_from_host(&command, &args, host_cwd);
            let fresh = freshness["fresh"] == true;
            eprintln!(
                "onramp step 3-4 ({host}, host cwd {}): eg {} -> fresh={fresh} ({})",
                host_cwd.display(),
                args.join(" "),
                freshness["message"]
            );
            if !fresh {
                failures.push(format!("{host} from {}: {freshness}", host_cwd.display()));
            }
        }
    }

    let _ = Command::new(cargo_bin("egregore"))
        .args(["daemon", "stop", "--data-dir", store_arg])
        .output();
    wait_for_daemon(&store, false);

    eprintln!(
        "onramp result: {}/{spawns} documented host spawns answered fresh",
        spawns - failures.len()
    );
    assert!(
        failures.is_empty(),
        "a store built from the current clean checkout must answer fresh: true \
         through every documented registration; failed:\n{}",
        failures.join("\n")
    );
}
