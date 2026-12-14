//! End-to-end tests for `eg query hot-paths` (ADR spans-in-the-index).

use std::{fs, path::Path, process::Command};

use assert_cmd::Command as CargoCommand;
use serde_json::{Value, json};

fn eg() -> CargoCommand {
    CargoCommand::cargo_bin("eg").expect("eg binary builds")
}

fn git<const N: usize>(repo: &Path, args: [&str; N]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-12-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-12-01T00:00:00Z")
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git failed");
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn span(revision: &str, line: u32, histogram: &Value) -> String {
    json!({
        "format": "span-rollup/1",
        "service": "app",
        "revision": revision,
        "name": "work",
        "code": {"path": "src/lib.rs", "line": line},
        "hour": "2026-12-13T22:00:00Z",
        "count": 10,
        "p50_us": 1,
        "p95_us": 1,
        "max_us": 70_000,
        "histogram": {"base_us": 1, "counts": histogram},
    })
    .to_string()
}

/// A repository whose `work` function moves down two lines in its second
/// commit, and spans of both releases. Answers the graph and the commits.
fn store(dir: &Path) -> (std::path::PathBuf, String, String) {
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    git(&repo, ["init", "-q"]);
    git(&repo, ["config", "user.email", "hot@example.invalid"]);
    git(&repo, ["config", "user.name", "Hot Test"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn work() {\n    let _ = 1;\n}\n",
    )
    .expect("write");
    git(&repo, ["add", "."]);
    git(&repo, ["commit", "-q", "-m", "one"]);
    let base = git(&repo, ["rev-parse", "HEAD"]);
    fs::write(
        repo.join("src/lib.rs"),
        "// moved\n\npub fn work() {\n    let _ = 1;\n}\n",
    )
    .expect("write");
    git(&repo, ["commit", "-q", "-am", "two"]);
    let head = git(&repo, ["rev-parse", "HEAD"]);

    let code = dir.join("code.jsonl");
    eg().args([
        "scan-history",
        repo.to_str().expect("utf-8"),
        "--repo-id-override",
        "acme/app",
        "--out",
        code.to_str().expect("utf-8"),
        "--no-index",
    ])
    .assert()
    .success();

    // The same function ran at line 2 of BASE and line 4 of HEAD, and got
    // slower: from index 6 (under 128 us) to index 16 (under 131072 us).
    let batch = dir.join("spans.jsonl");
    let lines = [
        span(&base, 2, &json!([[6, 10]])),
        span(&head, 4, &json!([[16, 10]])),
    ];
    fs::write(&batch, lines.join("\n") + "\n").expect("write batch");
    let spans = dir.join("spans.graph.jsonl");
    eg().args([
        "import",
        "span-rollups",
        batch.to_str().expect("utf-8"),
        "--repo",
        "acme/app",
        "--out",
        spans.to_str().expect("utf-8"),
    ])
    .assert()
    .success();

    let graph = dir.join("graph.jsonl");
    let joined =
        fs::read_to_string(&code).expect("code") + &fs::read_to_string(&spans).expect("spans");
    fs::write(&graph, joined).expect("write graph");
    (graph, base, head)
}

fn run(args: &[&str]) -> (Value, Option<i32>, Vec<u8>) {
    let output = eg().args(args).output().expect("eg runs");
    let payload: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is one JSON value ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (payload, output.status.code(), output.stdout)
}

#[test]
fn a_range_shows_the_path_that_got_slower_and_the_symbol_it_ran() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (graph, base, head) = store(dir.path());
    let range = format!("{base}..{head}");
    let args = [
        "query",
        "hot-paths",
        "--graph",
        graph.to_str().expect("utf-8"),
        "--range",
        &range,
    ];
    // The lines differ between releases, but both spans ran `work`, so
    // the two signatures meet by their symbol.
    let (payload, code, first) = run(&args);
    assert_eq!(code, Some(0), "{payload}");
    assert_eq!(payload["mode"], "range");
    let rows = payload["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{payload}");
    let row = &rows[0];
    assert_eq!(row["revision"], head.as_str());
    assert_eq!(row["stats"]["p95_us_at_most"], 131_072);
    assert_eq!(row["target"]["resolution"], "resolved");
    assert_eq!(row["target"]["basis"], "pinned");
    assert_eq!(row["trust_class"], "runtime_observation");
    assert_eq!(row["base"]["p95_us_at_most"], 128);
    assert!(row["base_signature_id"].is_string());
    assert_eq!(payload["only_in_base"].as_array().map(Vec::len), Some(0));

    let (_, _, second) = run(&args);
    assert_eq!(first, second, "byte-identical across runs");
}

#[test]
fn both_releases_resolve_to_the_same_symbol_at_their_own_revision() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (graph, _, _) = store(dir.path());
    let (payload, code, _) = run(&[
        "query",
        "hot-paths",
        "--graph",
        graph.to_str().expect("utf-8"),
        "--repo",
        "acme/app",
    ]);
    assert_eq!(code, Some(0), "{payload}");
    let rows = payload["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 2);
    // Slowest first: the HEAD span.
    assert_eq!(rows[0]["stats"]["p95_us_at_most"], 131_072);
    let targets: Vec<&Value> = rows
        .iter()
        .map(|row| &row["target"]["target_record_ids"])
        .collect();
    assert_eq!(
        targets[0], targets[1],
        "line 2 of BASE and line 4 of HEAD are one symbol"
    );
    assert!(rows.iter().all(|row| row["target"]["basis"] == "pinned"));
}

#[test]
fn text_format_prints_one_line_per_row() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (graph, _, _) = store(dir.path());
    let output = eg()
        .args([
            "query",
            "hot-paths",
            "--graph",
            graph.to_str().expect("utf-8"),
            "--format",
            "text",
        ])
        .output()
        .expect("eg runs");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("utf-8");
    assert!(
        text.starts_with("hot-paths: 2 row(s), 168 h ending 2026-12-13T22:00:00Z"),
        "{text}"
    );
    assert!(
        text.contains("app work @ src/lib.rs:4 [resolved pinned]"),
        "{text}"
    );
}

#[test]
fn a_store_without_spans_exits_2_and_a_bad_range_exits_1() {
    let dir = tempfile::tempdir().expect("temp dir");
    let empty = dir.path().join("empty.jsonl");
    fs::write(&empty, "").expect("write");
    let (payload, code, _) = run(&[
        "query",
        "hot-paths",
        "--graph",
        empty.to_str().expect("utf-8"),
    ]);
    assert_eq!(code, Some(2), "{payload}");
    assert_eq!(payload["error"]["code"], "no_spans");

    let (payload, code, _) = run(&[
        "query",
        "hot-paths",
        "--graph",
        empty.to_str().expect("utf-8"),
        "--range",
        "nope",
    ]);
    assert_eq!(code, Some(1), "{payload}");
    assert_eq!(payload["error"]["code"], "malformed_range");
}

/// The MCP tool reads a store as its daemon returns it: a delta-encoded
/// replay holds `work` only at the commit that added it. A span pinned to a
/// later commit that left `work` alone still resolves to it.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn the_mcp_tool_resolves_a_span_over_delta_encoded_history() {
    use aletheia_egregore::GraphRecord;
    use aletheia_egregore::mcp::{HotPathsArgs, tool_hot_paths_from_records};

    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    git(&repo, ["init", "-q"]);
    git(&repo, ["config", "user.email", "hot@example.invalid"]);
    git(&repo, ["config", "user.name", "Hot Test"]);
    git(&repo, ["config", "commit.gpgsign", "false"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn work() {\n    let _ = 1;\n}\n",
    )
    .expect("write");
    git(&repo, ["add", "."]);
    git(&repo, ["commit", "-q", "-m", "one"]);
    fs::write(repo.join("README.md"), "notes\n").expect("write");
    git(&repo, ["add", "."]);
    git(&repo, ["commit", "-q", "-m", "two"]);
    let head = git(&repo, ["rev-parse", "HEAD"]);

    let code = dir.path().join("code.jsonl");
    eg().args([
        "scan-history",
        repo.to_str().expect("utf-8"),
        "--repo-id-override",
        "acme/app",
        "--out",
        code.to_str().expect("utf-8"),
        "--no-index",
    ])
    .assert()
    .success();
    // The physical records, as stored: no rebuild of the delta chain.
    let mut records: Vec<GraphRecord> = fs::read_to_string(&code)
        .expect("code")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a graph record"))
        .collect();
    assert!(
        records
            .iter()
            .any(|record| record.history_delta().is_some()),
        "the replay is delta-encoded"
    );
    let repository = aletheia_egregore::query::RepositoryIndex::build(&records)
        .resolve_selector("acme/app")
        .expect("the repository")
        .to_owned();
    let batch = span(&head, 2, &json!([[6, 10]])) + "\n";
    let spans = aletheia_egregore::feed_formats::import_span_rollups(&batch, &repository)
        .expect("valid rollups");
    records.extend(spans.records().iter().cloned());

    let payload = tool_hot_paths_from_records(&records, &HotPathsArgs::default());
    assert_eq!(payload["ok"], true, "{payload}");
    let row = &payload["rows"][0];
    assert_eq!(row["revision"], head.as_str(), "{payload}");
    assert_eq!(row["target"]["resolution"], "resolved", "{payload}");
    assert_eq!(row["target"]["basis"], "pinned", "{payload}");
}
