//! Warden regression: a backtrace frame's host path must not enter the graph.
//!
//! Threat model: whoever produced a log (a production host, a CI runner, a
//! hostile or merely careless service) controls the `at <file>:<line>` lines
//! of its backtraces. An operator who runs `eg scan-logs` on that log promises
//! readers of the graph, through `docs/cli/scan-logs.md` and
//! `docs/schema/log-graph.md`, that frame file paths are normalized "so no
//! absolute host path or username enters the graph". Before this fix a frame
//! path that was neither under the scan's repository root nor under a known
//! toolchain anchor (`/rustc/`, `/registry/`, …) was stored verbatim, so
//! `/home/<user>/…`, `C:/Users/<user>/…` and `../../home/<user>/…` landed in
//! `ErrorSignature.frames[].file_path`, and from there in every export,
//! bundle, MCP answer and `eg serve` feed that reads the store.
//!
//! The sibling importer, `eg import span-rollups`, already refuses any code
//! path that is not repository-relative (`feed_formats::spans::path_ok`). This
//! test holds both entry points to the same rule through the real binary.

#![allow(missing_docs)]

use std::fs;
use std::path::Path;
use std::process::Command;

use assert_cmd::cargo::cargo_bin;
use serde_json::Value;

/// Host user names planted in frame paths. None may reach the graph.
const SENTINELS: &[&str] = &[
    "wardenalice",
    "wardenbob",
    "wardencarol",
    "wardendave",
    "wardenerin",
];

fn log_text() -> String {
    [
        "2026-12-01T10:00:00Z ERROR request failed: boom",
        "stack backtrace:",
        "   0: myapp::handler::run",
        "             at /home/wardenalice/work/myapp/src/handler.rs:42:5",
        "   1: myapp::main",
        "             at C:/Users/wardenbob/myapp/src/main.rs:7",
        "   2: myapp::util::helper",
        "             at ../../home/wardencarol/myapp/src/util.rs:3",
        "   3: myapp::config::load",
        "             at C:\\Users\\wardendave\\myapp\\src\\config.rs:9",
        "   4: myapp::sibling::run",
        "             at ~wardenerin/myapp/src/sibling.rs:11",
        "   5: myapp::local::run",
        "             at src/local.rs:5",
        "   6: std::rt::lang_start",
        "             at /rustc/abc123/library/std/src/rt.rs:1",
        "",
    ]
    .join("\n")
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.email=w@example.invalid", "-c", "user.name=w"])
        .args(args)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn frames_of(jsonl: &str) -> Vec<Value> {
    jsonl
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|record| {
            record
                .pointer("/log/frames")
                .and_then(Value::as_array)
                .cloned()
        })
        .flatten()
        .collect()
}

#[test]
fn scan_logs_never_stores_a_host_path_from_a_backtrace_frame() {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("repo dir");
    fs::write(repo.join("src/local.rs"), "pub fn run() {}\n").expect("source");
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let log = dir.path().join("app.log");
    let out = dir.path().join("log.graph.jsonl");
    fs::write(&log, log_text()).expect("log");

    let output = Command::new(cargo_bin("egregore"))
        .arg("scan-logs")
        .arg(&log)
        .arg("--repo-path")
        .arg(&repo)
        .arg("--out")
        .arg(&out)
        .args(["--repo-id-override", "warden-frame-fixture"])
        .output()
        .expect("egregore runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let jsonl = fs::read_to_string(&out).expect("scan-logs wrote its graph");

    for sentinel in SENTINELS {
        assert!(
            !jsonl.contains(sentinel),
            "host user name {sentinel} leaked into the scan-logs graph:\n{}",
            jsonl
                .lines()
                .filter(|line| line.contains(sentinel))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    let frames = frames_of(&jsonl);
    assert_eq!(frames.len(), 7, "every frame is still captured: {frames:?}");
    let paths: Vec<Option<&str>> = frames
        .iter()
        .map(|frame| frame.get("file_path").and_then(Value::as_str))
        .collect();
    // A host path keeps its frame, line and module, under the template-v1
    // `<PATH>` token, so it still answers `unresolved` rather than guessing.
    for (index, path) in paths.iter().enumerate().take(5) {
        assert_eq!(*path, Some("<PATH>"), "frame {index}: {frames:?}");
        assert!(frames[index].get("line").is_some_and(Value::is_u64));
    }
    // Repo-relative and toolchain-anchored paths are unchanged.
    assert_eq!(paths[5], Some("src/local.rs"));
    assert_eq!(paths[6], Some("rustc/abc123/library/std/src/rt.rs"));
}

#[test]
fn span_rollups_refuse_a_drive_letter_code_path() {
    let dir = tempfile::tempdir().expect("temp dir");
    let input = dir.path().join("spans.jsonl");
    let out = dir.path().join("out.jsonl");
    let span = r#"{"format":"span-rollup/1","service":"littleguy","name":"run","code":{"path":"C:/Users/wardenbob/src/run.rs","line":8},"hour":"2026-12-13T22:00:00Z","count":1,"errors":0,"p50_us":1,"p95_us":1,"max_us":1,"histogram":{"base_us":1,"counts":[[1,1]]}}"#;
    fs::write(&input, span).expect("write");
    let output = Command::new(cargo_bin("eg"))
        .args(["import", "span-rollups"])
        .arg(&input)
        .args(["--repo", "autumn-foundation/littleguy", "--out"])
        .arg(&out)
        .output()
        .expect("eg runs");
    let written = fs::read_to_string(&out).unwrap_or_default();
    assert!(
        !written.contains("wardenbob"),
        "a drive-letter host path entered the span graph:\n{written}"
    );
    assert!(
        !output.status.success(),
        "a drive-letter path is not repository-relative"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("code.path"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
