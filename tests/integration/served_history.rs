//! The served tools over a store that `scan-history` filled.
//!
//! The daemon sends a delta-encoded history as it is stored: a file that the
//! newest commit left alone is there once, stamped with an older commit. The
//! tools must rebuild the state at `HEAD` first, or that file looks absent.
//! Each answer here is compared with the one of the command line, which reads
//! the store itself.

#![allow(missing_docs)]
#![cfg(feature = "embedded-aletheiadb")]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use aletheia_egregore::mcp::EgregoreMcpServer;
use assert_cmd::Command as CargoCommand;
use rmcp::handler::server::wrapper::Parameters;
use serde_json::{Value, json};

use crate::history_head_view::{Fixture, fixture};

/// The arguments of a tool call.
fn tool_args<T: serde::de::DeserializeOwned>(args: Value) -> Parameters<T> {
    Parameters(serde_json::from_value(args).expect("the arguments parse"))
}

struct Daemon {
    child: Child,
    data_dir: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = CargoCommand::cargo_bin("egregore")
            .expect("binary builds")
            .args(["daemon", "stop", "--data-dir"])
            .arg(&self.data_dir)
            .output();
    }
}

fn start_daemon(data_dir: &Path) -> Daemon {
    let child = Command::new(assert_cmd::cargo::cargo_bin("egregore"))
        .args(["daemon", "run", "--port", "0", "--data-dir"])
        .arg(data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the daemon spawns");
    let daemon = Daemon {
        child,
        data_dir: data_dir.to_path_buf(),
    };
    let state =
        aletheia_egregore::daemon::runtime_dir_for_data_dir(data_dir).join("egregored.json");
    let start = Instant::now();
    loop {
        let running = fs::read_to_string(&state)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|value| value["state"] == "running");
        if running {
            return daemon;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the daemon reaches running"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn eg(args: &[&str]) {
    CargoCommand::cargo_bin("egregore")
        .expect("binary builds")
        .args(args)
        .assert()
        .success();
}

/// A history store with span signatures of an old build, its daemon, and a
/// tool server over it.
struct Served {
    _fixture: Fixture,
    store: PathBuf,
    graph: PathBuf,
    /// The four commits, oldest first.
    commits: Vec<String>,
    server: EgregoreMcpServer,
    _daemon: Daemon,
}

fn text(path: &Path) -> &str {
    path.to_str().expect("utf-8")
}

/// The commits of `repo`, oldest first.
fn commits_of(repo: &Path) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["log", "--reverse", "--format=%H"])
        .output()
        .expect("git runs");
    let commits: Vec<String> = String::from_utf8(output.stdout)
        .expect("utf-8")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(commits.len(), 4);
    commits
}

/// Writes the history graph of the fixture, with spans of three builds.
fn write_graph(fx: &Fixture, commits: &[String]) -> PathBuf {
    let repo = fx.root.join("repo");
    let code = fx.root.join("code.jsonl");
    eg(&[
        "scan-history",
        text(&repo),
        "--repo-id-override",
        "acme/app",
        "--out",
        text(&code),
        "--no-index",
    ]);
    // Spans of the first and the second commit, by line and by name, and a
    // span of an unknown build.
    let span = |name: &str, revision: &str, code: &Value| {
        json!({
            "format": "span-rollup/1",
            "service": "app",
            "revision": revision,
            "name": name,
            "code": code,
            "hour": "2026-03-05T00:00:00Z",
            "count": 10,
            "errors": 1,
            "p50_us": 4,
            "p95_us": 40,
            "max_us": 900,
            "histogram": {"base_us": 1, "counts": [[2, 10]]},
        })
        .to_string()
    };
    let line_of = |path: &str, needle: &str| {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["show", &format!("{}:{path}", commits[0])])
            .output()
            .expect("git runs");
        let source = String::from_utf8(output.stdout).expect("utf-8");
        source
            .lines()
            .position(|line| line.contains(needle))
            .expect("the line is there")
            + 1
    };
    let lines = [
        span(
            "old leaf",
            &commits[0],
            &json!({"path": "src/lib.rs", "line": line_of("src/lib.rs", "fn leaf")}),
        ),
        span(
            "old user",
            &commits[1],
            &json!({"function": "head_fixture::user"}),
        ),
        span(
            "old total",
            &commits[0],
            &json!({"path": "src/shapes.rs", "line": line_of("src/shapes.rs", "fn total")}),
        ),
        span(
            "unknown build",
            "0123456789012345678901234567890123456789",
            &json!({"function": "head_fixture::user"}),
        ),
    ];
    let batch = fx.root.join("spans.jsonl");
    fs::write(&batch, lines.join("\n") + "\n").expect("write batch");
    let spans = fx.root.join("spans.graph.jsonl");
    eg(&[
        "import",
        "span-rollups",
        text(&batch),
        "--repo",
        "acme/app",
        "--out",
        text(&spans),
    ]);
    let graph = fx.root.join("graph.jsonl");
    let joined =
        fs::read_to_string(&code).expect("code") + &fs::read_to_string(&spans).expect("spans");
    fs::write(&graph, joined).expect("write graph");
    graph
}

fn served() -> Served {
    let fx = fixture();
    let repo = fx.root.join("repo");
    let commits = commits_of(&repo);
    let graph = write_graph(&fx, &commits);
    let store = fx.root.join("store");
    eg(&[
        "ingest",
        text(&graph),
        "--adapter",
        "embedded",
        "--data-dir",
        text(&store),
    ]);
    let daemon = start_daemon(&store);
    let server = EgregoreMcpServer::new(store.clone()).with_repo_path(repo);
    Served {
        _fixture: fx,
        store,
        graph,
        commits,
        server,
        _daemon: daemon,
    }
}

impl Served {
    fn blast_radius(&self, args: Value) -> Value {
        let answer = self.server.blast_radius(tool_args(args));
        let mut answer: Value = serde_json::from_str(&answer).expect("JSON");
        if let Some(answer) = answer.as_object_mut() {
            answer.remove("freshness");
        }
        answer
    }
}

/// The answer of `eg query blast-radius`.
fn cli(args: &[&str], source: &[&str], every: bool) -> Value {
    let mut command = CargoCommand::cargo_bin("egregore").expect("binary builds");
    command
        .args(["query", "blast-radius"])
        .args(args)
        .args(source)
        .env_remove("EGREGORE_HISTORY_VIEW");
    if every {
        command.env("EGREGORE_HISTORY_VIEW", "every");
    }
    let output = command.output().expect("eg runs");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{args:?}: {error}: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Files and symbols that the newest commit changed, left alone or deleted,
/// and names that never were.
const HANDLES: &[&str] = &[
    "src/lib.rs",
    "src/shapes.rs",
    "src/old.rs",
    "leaf",
    "user",
    "gone",
    "helper",
    "total",
    "shapes::total",
    "Widget",
    "shapes::Square",
    "legacy",
    "old::legacy",
    "src/none.rs",
    "nothing",
];

#[test]
fn blast_radius_answers_as_the_command_line_does() {
    let served = served();
    let source = ["--graph", text(&served.graph)];
    let mut found = 0;
    for handle in HANDLES {
        for depth in ["1", "2", "5"] {
            let tool =
                served.blast_radius(json!({"handle": handle, "depth": depth.parse::<u64>().ok()}));
            let args = [*handle, "--depth", depth];
            let line = cli(&args, &source, false);
            assert_eq!(
                serde_json::to_string_pretty(&tool).expect("JSON"),
                serde_json::to_string_pretty(&line).expect("JSON"),
                "{handle} at depth {depth}"
            );
            found += usize::from(tool["ok"] == true);
        }
    }
    assert!(found >= 24, "most handles resolve: {found}");
    // The newest commit left this file alone.
    let shapes = served.blast_radius(json!({"handle": "src/shapes.rs"}));
    assert_eq!(shapes["ok"], true, "{shapes}");
    assert_eq!(shapes["corpus_mode"], "head_anchored");
}

#[test]
fn a_span_of_an_old_build_still_finds_its_symbol() {
    let served = served();
    for (handle, span, commit) in [
        ("leaf", "old leaf", 0),
        ("user", "old user", 1),
        ("src/shapes.rs", "old total", 0),
    ] {
        let tool = served.blast_radius(json!({"handle": handle}));
        let rows = tool["runtime"].as_array().expect("runtime rows");
        let row = rows
            .iter()
            .find(|row| row["name"] == span)
            .unwrap_or_else(|| panic!("{span} joins {handle}: {rows:?}"));
        assert_eq!(row["basis"], "pinned");
        assert_eq!(row["at_commit"], served.commits[commit]);
        assert_eq!(row["frame_resolution"], "resolved");
    }
}

#[test]
fn a_range_answers_as_the_command_line_does() {
    let served = served();
    let source = ["--graph", text(&served.graph)];
    for (base, head) in [(0, 1), (1, 2), (0, 2), (2, 3), (0, 3), (3, 0), (1, 1)] {
        let range = format!("{}..{}", served.commits[base], &served.commits[head][..12]);
        let tool = served.blast_radius(json!({"range": range}));
        let line = cli(&["--range", &range], &source, false);
        assert_eq!(
            serde_json::to_string_pretty(&tool).expect("JSON"),
            serde_json::to_string_pretty(&line).expect("JSON"),
            "{base}..{head}"
        );
        // The range names what every commit's full state names.
        let every = cli(&["--range", &range], &source, true);
        assert_eq!(tool["range"], every["range"], "{base}..{head}");
        assert_eq!(tool["error"], every["error"], "{base}..{head}");
    }
}

#[test]
fn the_other_tools_see_code_that_the_newest_commit_left_alone() {
    let served = served();
    let context: Value = serde_json::from_str(
        &served
            .server
            .symbol_context(tool_args(json!({"symbol_name": "shapes::total"}))),
    )
    .expect("JSON");
    assert_eq!(context["ok"], true, "{context}");
    let failures: Value = serde_json::from_str(
        &served
            .server
            .failure_history(tool_args(json!({"handle": "src/shapes.rs"}))),
    )
    .expect("JSON");
    assert_eq!(failures["ok"], true, "{failures}");
}

#[test]
fn symbol_at_finds_a_symbol_at_a_commit_that_did_not_touch_it() {
    let served = served();
    // `shapes::total` changed at the third commit only.
    for (commit, date) in [
        (1, "2026-03-02T12:00:00Z"),
        (2, "2026-03-03T12:00:00Z"),
        (3, "2026-03-04T12:00:00Z"),
    ] {
        // A blank selector is absent, and spaces around one do not count.
        for (at, as_of) in [
            (Some(served.commits[commit].clone()), None),
            (None, Some(date.to_owned())),
            (
                Some(format!(" {} ", served.commits[commit])),
                Some(" ".to_owned()),
            ),
            (Some(" ".to_owned()), Some(format!(" {date} "))),
        ] {
            let answer: Value = serde_json::from_str(&served.server.symbol_at(tool_args(json!({
                "symbol_name": "shapes::total",
                "commit": at,
                "as_of": as_of,
            }))))
            .expect("JSON");
            assert_eq!(answer["ok"], true, "commit {commit}: {answer}");
            assert_eq!(
                answer["symbol"]["git_commit"], served.commits[commit],
                "{answer}"
            );
        }
    }
}

/// The store itself gives the same answer as the graph file.
#[test]
fn a_store_and_its_graph_file_answer_alike() {
    let served = served();
    let graph = ["--graph", text(&served.graph)];
    let store = ["--data-dir", text(&served.store)];
    let range = format!("{}..{}", served.commits[0], served.commits[2]);
    let mut calls: Vec<Vec<&str>> = HANDLES.iter().map(|handle| vec![*handle]).collect();
    calls.push(vec!["--range", &range]);
    for args in calls {
        assert_eq!(
            cli(&args, &graph, false),
            cli(&args, &store, false),
            "{args:?}"
        );
    }
}

/// `eg refresh` writes the edited files after the committed versions, and the
/// last write speaks for a record.
#[test]
fn blast_radius_cites_the_working_tree_after_a_refresh() {
    let fx = fixture();
    let repo = fx.root.join("repo");
    let store = fx.root.join("refreshed");
    eg(&[
        "init",
        text(&repo),
        "--no-embed",
        "--data-dir",
        text(&store),
    ]);
    let lib = repo.join("src/lib.rs");
    let edited = format!("// moved\n{}", fs::read_to_string(&lib).expect("lib.rs"));
    fs::write(&lib, edited).expect("edit lib.rs");
    eg(&["refresh", text(&repo), "--data-dir", text(&store)]);

    let handles = ["src/lib.rs", "src/shapes.rs", "leaf", "user", "total"];
    let source = ["--data-dir", text(&store)];
    let lines = handles.map(|handle| cli(&[handle], &source, false));
    let _daemon = start_daemon(&store);
    let server = EgregoreMcpServer::new(store.clone()).with_repo_path(repo);
    for (handle, line) in handles.iter().zip(lines) {
        let answer = server.blast_radius(tool_args(json!({"handle": handle})));
        let mut tool: Value = serde_json::from_str(&answer).expect("JSON");
        tool.as_object_mut().expect("an object").remove("freshness");
        assert_eq!(
            serde_json::to_string_pretty(&tool).expect("JSON"),
            serde_json::to_string_pretty(&line).expect("JSON"),
            "{handle}"
        );
    }
}
