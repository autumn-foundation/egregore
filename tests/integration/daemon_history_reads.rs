//! Daemon reads of a `scan-history` store (issue #638, ADR 0020).
//!
//! The daemon answers current-state verbs from the store's HEAD view and
//! past-commit verbs from a rebuild of only the records or commits they name.
//! These tests serve the head-view fixture history (code that is edited,
//! deleted, re-added, and later retired by a refresh) and compare each verb
//! with the local lane that reads the same store.
#![allow(missing_docs, clippy::doc_markdown)]

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use aletheia_egregore::daemon::{DaemonClient, DaemonQueryRejection};
use assert_cmd::Command;
use serde_json::{Value, json};

use crate::{
    daemon::{http_json, read_metadata},
    history_head_view::{Fixture, fixture, git},
    mcp_symbol_at::{RunningDaemon, start_daemon, start_daemon_with_env},
};

struct Served {
    fx: Fixture,
    data_dir: PathBuf,
    client: DaemonClient,
    _daemon: RunningDaemon,
}

fn eg(args: &[&str]) -> std::process::Output {
    Command::cargo_bin("egregore")
        .expect("binary builds")
        .args(args)
        .env_remove("EGREGORE_HISTORY_VIEW")
        .output()
        .expect("eg runs")
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

/// Ingests the fixture history, runs `prepare` on the store, then serves it.
fn serve(prepare: impl FnOnce(&Fixture, &Path)) -> Served {
    serve_with_env(&[], prepare)
}

fn serve_with_env(envs: &[(&str, &str)], prepare: impl FnOnce(&Fixture, &Path)) -> Served {
    let fx = fixture();
    let data_dir = fx.root.join("store");
    let ingest = eg(&[
        "ingest",
        utf8(&fx.graph),
        "--adapter",
        "embedded",
        "--data-dir",
        utf8(&data_dir),
        "--no-index",
    ]);
    assert!(ingest.status.success(), "ingest failed: {ingest:?}");
    prepare(&fx, &data_dir);
    let daemon = start_daemon_with_env(&data_dir, envs);
    let client = DaemonClient::from_data_dir(&data_dir).expect("daemon client");
    Served {
        fx,
        data_dir,
        client,
        _daemon: daemon,
    }
}

impl Served {
    fn verb(&self, verb: &str, params: &Value) -> Value {
        self.client
            .query_verb_raw(verb, params, None)
            .unwrap_or_else(|e| panic!("{verb} {params}: {e:#}"))
    }

    /// [`Self::verb`] with a row limit.
    fn limited(&self, verb: &str, params: &Value, max_results: usize) -> Value {
        let response = http_json(
            &read_metadata(&self.data_dir),
            "POST",
            "/v1/query",
            &json!({
                "request_id": "limited",
                "agent_id": "test",
                "verb": verb,
                "params": params,
                "budget": { "max_results": max_results },
            }),
        );
        let (_, body) = response.split_once("\r\n\r\n").expect("an HTTP body");
        serde_json::from_str::<Value>(body).expect("JSON body")["result"].clone()
    }

    /// `eg query <args>` against the store, through the daemon or locally.
    fn query(&self, args: &[&str], daemon: bool) -> (Option<i32>, String) {
        let mut full = vec!["query"];
        full.extend(args);
        full.extend(["--data-dir", utf8(&self.data_dir)]);
        if daemon {
            full.push("--daemon");
        }
        let output = eg(&full);
        (
            output.status.code(),
            String::from_utf8(output.stdout).expect("utf-8 output"),
        )
    }

    /// Commit SHAs of the fixture, oldest first.
    fn commits(&self) -> Vec<String> {
        let output = std::process::Command::new("git")
            .args(["-C", utf8(&self.fx.root.join("repo"))])
            .args(["rev-list", "--reverse", "HEAD"])
            .output()
            .expect("git runs");
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// What a symbol row says, without the fields only one transport carries.
fn row_facts(row: &Value) -> String {
    json!({
        "record_id": row["record_id"],
        "commit": row["git_commit"],
        "path": row["repo_relative_path"],
        "span": row["span"],
        "status": row["status"],
        "deletion": row["deletion"],
        "role": row["role"],
        "cfg": row["cfg"],
    })
    .to_string()
}

fn facts_of_lines(stdout: &str) -> BTreeSet<String> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row.get("record_id").is_some())
        .map(|row| row_facts(&row))
        .collect()
}

fn facts_of_records(result: &Value) -> Vec<String> {
    result["records"]
        .as_array()
        .expect("records array")
        .iter()
        .map(row_facts)
        .collect()
}

/// An answer, value by value, without what only one transport prints: the
/// local lanes disclose their corpus, the local `resolve` repeats the current
/// coordinates of a `valid` record, a refusal is worded differently, and an
/// absent field may print as `null`.
fn answer((code, stdout): (Option<i32>, String)) -> (Option<i32>, Vec<Value>) {
    let values = serde_json::Deserializer::from_str(&stdout)
        .into_iter::<Value>()
        .map(|value| {
            let mut value = value.expect("JSON output");
            if let Some(error) = value.get("error") {
                return error["code"].clone();
            }
            let valid = value["verdict"] == "valid";
            if let Some(fields) = value.as_object_mut() {
                fields.retain(|key, field| {
                    let local_only =
                        key.starts_with("corpus_") || (valid && key.starts_with("current_"));
                    !(field.is_null() || local_only)
                });
            }
            value
        })
        .collect();
    (code, values)
}

const SYMBOLS: &[&str] = &[
    "user",
    "leaf",
    "gone",
    "old::legacy",
    "shapes::Widget",
    "shapes::total",
    "no::such",
];

#[test]
fn a_plain_lookup_returns_head_once_and_marks_deleted_symbols() {
    let served = serve(|_, _| {});
    for name in SYMBOLS {
        let result = served.verb("symbol_by_name", &json!({ "name": name }));
        assert_eq!(result["corpus_mode"], "head_anchored", "{name}");
        let rows = facts_of_records(&result);
        let local = facts_of_lines(&served.query(&["symbol", name], false).1);
        assert_eq!(rows.len(), local.len(), "{name}: one row per symbol");
        assert_eq!(rows.into_iter().collect::<BTreeSet<_>>(), local, "{name}");
    }

    let user = served.verb("symbol_by_name", &json!({ "name": "user" }));
    let rows = user["records"].as_array().expect("records");
    assert_eq!(rows.len(), 1, "one row, not one per commit: {user}");
    assert_eq!(rows[0].get("status"), None, "a live row has no status");

    let legacy = served.verb("symbol_by_name", &json!({ "name": "old::legacy" }));
    let rows = legacy["records"].as_array().expect("records");
    assert_eq!(rows.len(), 1, "{legacy}");
    let head = served.commits().pop().expect("a head commit");
    assert_eq!(rows[0]["status"], "deleted");
    assert_eq!(rows[0]["deletion"]["basis"], "commit");
    assert_eq!(rows[0]["deletion"]["deleted_in_commit"], json!(head));

    let (code, text) = served.query(&["symbol", "old::legacy", "--format", "text"], true);
    assert_eq!(code, Some(0));
    assert!(
        text.contains("\n  status: DELETED (commit)\n")
            && text.contains(&format!("\n  deleted in commit: {head} at ")),
        "the text row marks the deletion: {text}"
    );
}

#[test]
fn all_history_returns_every_commit_and_rejects_bad_requests() {
    let served = serve(|_, _| {});
    for name in SYMBOLS {
        let result = served.verb(
            "symbol_by_name",
            &json!({ "name": name, "all_history": true }),
        );
        assert_eq!(result["corpus_mode"], "union", "{name}");
        let rows = facts_of_records(&result);
        let local = facts_of_lines(&served.query(&["symbol", name, "--all-history"], false).1);
        assert_eq!(rows.into_iter().collect::<BTreeSet<_>>(), local, "{name}");
    }
    let user = served.verb(
        "symbol_by_name",
        &json!({ "name": "user", "all_history": true }),
    );
    assert_eq!(
        user["records"].as_array().map(Vec::len),
        Some(served.commits().len()),
        "`user` lives at every commit"
    );

    let not_a_bool = served
        .client
        .query_verb_raw(
            "symbol_by_name",
            &json!({ "name": "user", "all_history": "yes" }),
            None,
        )
        .expect_err("a string is not a flag");
    assert!(
        format!("{not_a_bool:#}").contains("all_history"),
        "{not_a_bool:#}"
    );
    let pinned = served
        .client
        .query_verb_raw(
            "symbol_by_name",
            &json!({ "name": "user", "all_history": true }),
            Some("2026-03-02T00:00:00Z"),
        )
        .expect_err("every commit and one instant contradict");
    assert!(format!("{pinned:#}").contains("as_of"), "{pinned:#}");
}

/// Rows of an NDJSON answer in print order: which version each one is, and
/// the corpus it says it came from.
fn disclosed_rows(stdout: &str) -> Vec<(String, Value, Value)> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row.get("record_id").is_some())
        .map(|row| {
            (
                row_facts(&row),
                row["corpus_mode"].clone(),
                row["corpus_mode_source"].clone(),
            )
        })
        .collect()
}

const PATHS: &[&str] = &["src/lib.rs", "src/shapes.rs", "src/old.rs", "src/none.rs"];

/// Issue #712: `--daemon` dropped `--all-history` and `--at-head`, so a caller
/// who asked for every version got HEAD, or "no match" for a deleted file.
#[test]
fn the_corpus_flags_answer_the_same_through_the_daemon() {
    let served = serve(|_, _| {});
    let lanes = SYMBOLS
        .iter()
        .map(|name| ["symbol", name])
        .chain(PATHS.iter().map(|path| ["file", path]));
    for [lane, handle] in lanes {
        for (flag, role) in [None, Some("--at-head"), Some("--all-history")]
            .into_iter()
            .flat_map(|flag| ["all", "production", "test"].map(|role| (flag, role)))
        {
            let mut args = vec![lane, handle, "--role", role];
            args.extend(flag);
            let (code, local) = served.query(&args, false);
            let (daemon_code, daemon) = served.query(&args, true);
            assert_eq!(daemon_code, code, "{args:?}");
            assert_eq!(disclosed_rows(&daemon), disclosed_rows(&local), "{args:?}");
        }
    }

    let (code, old) = served.query(&["file", "src/old.rs", "--all-history"], true);
    assert_eq!(code, Some(0), "history holds the deleted file");
    let rows = disclosed_rows(&old);
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|(_, mode, _)| mode == "union"), "{old}");
}

#[test]
fn all_history_never_shows_an_evicted_repository() {
    let served = serve(|_, data_dir| {
        let scan = eg(&["query", "symbol", "user", "--data-dir", utf8(data_dir)]);
        let row: Value = serde_json::from_slice(&scan.stdout).expect("one row");
        let repository = row["repository_id"].as_str().expect("an owner");
        let evict = eg(&[
            "forget-repo",
            repository,
            "--data-dir",
            utf8(data_dir),
            "--reason",
            "test eviction",
            "--transaction-time",
            "2027-01-01T00:00:00Z",
            "--confirm",
        ]);
        assert!(evict.status.success(), "forget-repo failed: {evict:?}");
    });
    for lane in [["symbol", "user"], ["file", "src/lib.rs"]] {
        let args = [lane[0], lane[1], "--all-history"];
        for daemon in [false, true] {
            let (code, stdout) = served.query(&args, daemon);
            assert_eq!(code, Some(2), "{args:?} daemon={daemon}: {stdout}");
        }
    }
}

#[test]
fn contradicting_corpus_flags_are_refused_through_the_daemon() {
    let served = serve(|_, _| {});
    let head = served.commits().pop().expect("a head commit");
    let combinations: &[&[&str]] = &[
        &["--at-head", "--all-history"],
        &["--all-history", "--at", &head],
        &["--at-head", "--as-of", "2027-01-01T00:00:00Z"],
    ];
    for lane in [["symbol", "user"], ["file", "src/lib.rs"]] {
        for flags in combinations {
            let mut args = lane.to_vec();
            args.extend(*flags);
            let refused = answer(served.query(&args, true));
            assert_eq!(
                refused,
                (Some(1), vec![json!("unsupported_combination")]),
                "{args:?}"
            );
            assert_eq!(refused, answer(served.query(&args, false)), "{args:?}");
        }
    }
}

#[test]
fn file_defines_all_history_validates_and_reports_what_a_limit_cut() {
    let served = serve(|_, _| {});
    for params in [
        json!({ "repo_relative_path": "src/lib.rs", "all_history": true }),
        json!({ "name": "user", "all_history": true }),
    ] {
        let verb = if params.get("name").is_some() {
            "symbol_by_name"
        } else {
            "file_defines"
        };
        let whole = served.verb(verb, &params);
        let total = whole["records"].as_array().expect("records").len();
        assert_eq!(whole["page"]["total_matches"], json!(total), "{verb}");

        let cut = served.limited(verb, &params, 1);
        assert_eq!(cut["records"].as_array().map(Vec::len), Some(1), "{verb}");
        assert_eq!(cut["page"]["total_matches"], json!(total), "{verb}");
        assert_eq!(cut["page"]["applied_limit"], json!(1), "{verb}");
    }

    // A deleted match that the limit drops still counts.
    let deleted = served.limited("symbol_by_name", &json!({ "name": "old::legacy" }), 0);
    assert_eq!(deleted["page"]["returned"], json!(0), "{deleted}");
    assert_eq!(deleted["page"]["total_matches"], json!(1), "{deleted}");

    let path = "src/lib.rs";
    let not_a_bool = served
        .client
        .query_verb_raw(
            "file_defines",
            &json!({ "repo_relative_path": path, "all_history": "yes" }),
            None,
        )
        .expect_err("a string is not a flag");
    assert!(
        format!("{not_a_bool:#}").contains("all_history"),
        "{not_a_bool:#}"
    );
    let pinned = served
        .client
        .query_verb_raw(
            "file_defines",
            &json!({ "repo_relative_path": path, "all_history": true }),
            Some("2026-03-02T00:00:00Z"),
        )
        .expect_err("every commit and one instant contradict");
    assert!(format!("{pinned:#}").contains("as_of"), "{pinned:#}");
}

#[test]
fn past_commit_reads_match_the_local_lane() {
    let served = serve(|_, _| {});
    let commits = served.commits();
    let user_id =
        served.verb("symbol_by_name", &json!({ "name": "user" }))["records"][0]["record_id"]
            .as_str()
            .expect("record id")
            .to_owned();
    let mut pins: Vec<[&str; 2]> = commits.iter().map(|sha| ["--at", sha.as_str()]).collect();
    pins.extend([
        ["--as-of", "2026-02-01T00:00:00Z"],
        ["--as-of", "2026-03-02T12:00:00Z"],
        ["--as-of", "2027-01-01T00:00:00Z"],
    ]);
    for pin in &pins {
        for name in SYMBOLS {
            let args = ["symbol", name, pin[0], pin[1]];
            let (code, local) = served.query(&args, false);
            let (daemon_code, daemon) = served.query(&args, true);
            assert_eq!(daemon_code, code, "{args:?}");
            assert_eq!(facts_of_lines(&daemon), facts_of_lines(&local), "{args:?}");
        }
        for lane in [
            &["resolve", user_id.as_str()][..],
            &["locate", "src/lib.rs:29"],
        ] {
            let mut args = lane.to_vec();
            args.extend(pin);
            assert_eq!(
                answer(served.query(&args, true)),
                answer(served.query(&args, false)),
                "{args:?}"
            );
        }
    }
}

/// Every version of a deleted symbol stays in the store, so a handle to it
/// must be checked against the code at HEAD, not against its own last version.
#[test]
fn a_handle_to_deleted_code_is_not_resolved_as_valid() {
    let served = serve(|_, _| {});
    let legacy = served.verb("symbol_by_name", &json!({ "name": "old::legacy" }));
    let id = legacy["records"][0]["record_id"].as_str().expect("an id");
    let last_live = legacy["records"][0]["git_commit"]
        .as_str()
        .expect("a commit");

    let (code, gone) = answer(served.query(&["resolve", id], true));
    assert_eq!((code, gone), (Some(2), vec![json!("dangling_handle")]));

    let pinned = ["resolve", id, "--at", last_live];
    let (code, then) = answer(served.query(&pinned, true));
    assert_eq!(code, Some(0));
    assert_eq!(then[0]["verdict"], "drifted", "{then:?}");
    assert_eq!((code, then), answer(served.query(&pinned, false)));
}

#[test]
fn unpinned_lanes_match_the_local_lane() {
    let served = serve(|_, _| {});
    for path in ["src/lib.rs", "src/shapes.rs", "src/old.rs", "src/none.rs"] {
        let result = served.verb("file_defines", &json!({ "repo_relative_path": path }));
        let rows = facts_of_records(&result);
        let live_local: BTreeSet<String> =
            facts_of_lines(&served.query(&["file", path, "--at-head"], false).1)
                .into_iter()
                .filter(|row| !row.contains("\"deleted\""))
                .collect();
        assert_eq!(
            rows.into_iter().collect::<BTreeSet<_>>(),
            live_local,
            "{path}"
        );
    }
    let lib = served.verb(
        "file_defines",
        &json!({ "repo_relative_path": "src/lib.rs" }),
    );
    assert_eq!(lib["corpus_mode"], "head_anchored");
    assert!(
        lib["records"].as_array().is_some_and(|r| r.len() > 1),
        "a history store has file listings: {lib}"
    );
    for args in [&["locate", "src/lib.rs:29"][..], &["tests", "leaf"]] {
        assert_eq!(
            answer(served.query(args, true)),
            answer(served.query(args, false)),
            "{args:?}"
        );
    }

    let context = served.verb("observations_for_symbol", &json!({ "name": "user" }));
    let anchors = context.to_string();
    let head = served.commits().pop().expect("a head commit");
    assert!(anchors.contains(&head), "{context}");
    for old in &served.commits()[..1] {
        assert!(
            !anchors.contains(old.as_str()),
            "a current answer cites no superseded version: {context}"
        );
    }
}

/// Renames `gone` in the working tree and refreshes the store.
fn rename_gone_and_refresh(fx: &Fixture, data_dir: &Path) {
    let repo = fx.root.join("repo");
    let lib = fs::read_to_string(repo.join("src/lib.rs")).expect("read lib");
    fs::write(
        repo.join("src/lib.rs"),
        lib.replace("pub fn gone()", "pub fn renamed()"),
    )
    .expect("edit lib");
    let refresh = eg(&["refresh", utf8(&repo), "--data-dir", utf8(data_dir)]);
    assert!(refresh.status.success(), "refresh failed: {refresh:?}");
}

#[test]
fn a_symbol_retired_by_a_refresh_stays_searchable() {
    let served = serve(rename_gone_and_refresh);
    for name in ["gone", "renamed", "user", "old::legacy"] {
        let result = served.verb("symbol_by_name", &json!({ "name": name }));
        let rows = facts_of_records(&result);
        let local = facts_of_lines(&served.query(&["symbol", name], false).1);
        assert!(!rows.is_empty(), "{name} stays searchable");
        assert_eq!(rows.into_iter().collect::<BTreeSet<_>>(), local, "{name}");
    }
}

/// The rows of the explorer, against `eg query symbol` of each name: the same
/// span, and deleted when that lane says so (issue #796).
fn assert_explorer_matches_symbol_lane(served: &Served) -> usize {
    let answer = served.verb("browse_nodes", &json!({ "kind": "Symbol", "limit": 200 }));
    let payload = &answer["payload"];
    assert!(payload["next_after"].is_null(), "one page: {payload}");
    let rows = payload["nodes"].as_array().expect("rows");
    assert!(!rows.is_empty());
    let mut deleted = 0;
    for row in rows {
        let name = row["name"].as_str().expect("a name");
        let (_, stdout) = served.query(&["symbol", name], false);
        let lane = stdout
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON"))
            .find(|found| found["record_id"] == row["id"])
            .unwrap_or_else(|| panic!("{name} is not in the symbol lane: {stdout}"));
        for line in ["start_line", "end_line"] {
            assert_eq!(row["span"][line], lane["span"][line], "{row}\n{lane}");
        }
        let gone = lane["status"] == "deleted";
        assert_eq!(row["status"] == "deleted", gone, "{row}\n{lane}");
        assert_eq!(row["blast_radius"], !gone, "{row}");
        deleted += usize::from(gone);

        let node = served.verb("node_neighbors", &json!({ "id": row["id"] }));
        assert_eq!(&node["payload"]["node"], row, "both tools show one row");
    }
    deleted
}

#[test]
fn the_explorer_shows_head_and_marks_deleted_code() {
    let served = serve(|_, _| {});
    let deleted = assert_explorer_matches_symbol_lane(&served);
    assert!(deleted > 0);
    let refreshed = serve(rename_gone_and_refresh);
    assert_eq!(assert_explorer_matches_symbol_lane(&refreshed), deleted + 1);
}

/// Issue #711: the rows had no `role`, so `--role production` dropped them all.
#[test]
fn a_role_scope_keeps_live_past_and_deleted_production_symbols() {
    let served = serve(|_, _| {});
    let commits = served.commits();
    let first = commits.first().expect("a commit").as_str();
    let lanes: [&[&str]; 5] = [
        &["symbol", "user"],
        &["symbol", "old::legacy"],
        &["symbol", "user", "--at", first],
        &["symbol", "user", "--as-of", "2030-01-01T00:00:00Z"],
        &["file", "src/lib.rs"],
    ];
    for lane in lanes {
        let scoped = |role: &str, daemon: bool| {
            let (code, stdout) = served.query(&[lane, &["--role", role]].concat(), daemon);
            (code, facts_of_lines(&stdout))
        };
        let production = scoped("production", true);
        assert_eq!(production.0, Some(0), "{lane:?}");
        assert!(!production.1.is_empty(), "{lane:?}");
        assert_eq!(production, scoped("production", false), "{lane:?}");
        assert_eq!(scoped("test", true), scoped("test", false), "{lane:?}");
    }
}

/// After a refresh the store holds a symbol at its HEAD span and at its
/// working-tree span. `locate` cites the second one only.
#[test]
fn locate_cites_a_refreshed_symbol_only_where_it_is_now() {
    let served = serve(|fx, data_dir| {
        let repo = fx.root.join("repo");
        let lib = fs::read_to_string(repo.join("src/lib.rs")).expect("read lib");
        fs::write(repo.join("src/lib.rs"), format!("//\n//\n{lib}")).expect("edit lib");
        let refresh = eg(&["refresh", utf8(&repo), "--data-dir", utf8(data_dir)]);
        assert!(refresh.status.success(), "refresh failed: {refresh:?}");
    });
    let args = ["locate", "src/lib.rs:31"];
    let (code, local) = answer(served.query(&args, false));
    assert_eq!(code, Some(0), "{local:?}");
    assert_eq!(answer(served.query(&args, true)), (code, local));
}

#[test]
fn clone_classes_hold_only_the_code_at_head() {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).expect("src dir");
    let body = "pub fn compute(n: u32) -> u32 {\n    let m = n * 2;\n    m + 1\n}\n";
    let date = "2026-03-01T00:00:00Z";
    git(&repo, &["init", "-q", "-b", "trunk"], date);
    git(&repo, &["config", "commit.gpgsign", "false"], date);
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod a;\npub mod b;\npub mod c;\n",
    )
    .expect("write lib");
    for module in ["a", "b", "c"] {
        fs::write(repo.join(format!("src/{module}.rs")), body).expect("write module");
    }
    git(&repo, &["add", "-A"], date);
    git(&repo, &["commit", "-q", "-m", "three copies"], date);
    fs::write(repo.join("src/lib.rs"), "pub mod a;\npub mod b;\n").expect("write lib");
    fs::remove_file(repo.join("src/c.rs")).expect("remove module");
    let date = "2026-03-02T00:00:00Z";
    git(&repo, &["add", "-A"], date);
    git(&repo, &["commit", "-q", "-m", "drop one copy"], date);

    let graph = dir.path().join("history.jsonl");
    let store = dir.path().join("store");
    for args in [
        &[
            "scan-history",
            utf8(&repo),
            "--out",
            utf8(&graph),
            "--no-index",
        ][..],
        &[
            "ingest",
            utf8(&graph),
            "--adapter",
            "embedded",
            "--data-dir",
            utf8(&store),
            "--no-index",
        ],
    ] {
        let output = eg(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
    }
    let _daemon = start_daemon(&store);
    let local = eg(&["query", "clones", "--data-dir", utf8(&store)]);
    let served = eg(&["query", "clones", "--data-dir", utf8(&store), "--daemon"]);
    assert_eq!(local.stdout, served.stdout, "both transports agree");
    let report: Value = serde_json::from_slice(&local.stdout).expect("one JSON envelope");
    let paths: Vec<&str> = report["result"]["classes"][0]["members"]
        .as_array()
        .expect("a class")
        .iter()
        .filter_map(|member| member["repo_relative_path"].as_str())
        .collect();
    assert_eq!(
        paths.iter().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from(["src/a.rs", "src/b.rs"]),
        "{report}"
    );
    assert_eq!(paths.len(), 2, "one version per symbol: {report}");
}

#[test]
fn a_rebuild_that_outlasts_the_budget_is_a_query_timeout() {
    const DELAY_MS: u64 = 900;
    const BUDGET_MS: u64 = 600;
    let served = serve_with_env(
        &[(
            "EGREGORE_TEST_PARTIAL_REBUILD_DELAY_MS",
            &DELAY_MS.to_string(),
        )],
        |_, _| {},
    );
    // Fills the kept read, so the timed requests below only rebuild.
    let user = served.verb("symbol_by_name", &json!({ "name": "user" }));
    let head = served.commits().pop().expect("a head commit");
    let instant = json!({ "valid_time": "2027-01-01T00:00:00Z" });
    for (verb, params, as_of) in [
        (
            "symbol_at_commit",
            json!({ "name": "user", "commit": head }),
            None,
        ),
        (
            "resolve_record",
            json!({ "record_id": user["records"][0]["record_id"], "at": head }),
            None,
        ),
        (
            "symbol_by_name",
            json!({ "name": "user", "all_history": true }),
            None,
        ),
        (
            "file_defines",
            json!({ "repo_relative_path": "src/lib.rs", "all_history": true }),
            None,
        ),
        ("symbol_by_name", json!({ "name": "user" }), Some(&instant)),
        (
            "file_defines",
            json!({ "repo_relative_path": "src/lib.rs" }),
            Some(&instant),
        ),
    ] {
        let start = Instant::now();
        let error = served
            .client
            .query_verb_raw_with_budget(verb, &params, as_of, Some(BUDGET_MS))
            .expect_err("the rebuild outlasts the budget");
        // A timeout before the rebuild would come back sooner than its delay.
        assert!(
            start.elapsed() >= Duration::from_millis(DELAY_MS),
            "{verb} {params} never reached the rebuild"
        );
        let rejection = error
            .downcast_ref::<DaemonQueryRejection>()
            .unwrap_or_else(|| panic!("{verb} {params}: {error:#}"));
        assert_eq!(rejection.code, "query_timeout", "{verb} {params}");
    }
}

/// Issue #779: the store holds a line of commits newer than the checkout
/// HEAD, and the daemon still answers the code of HEAD.
#[test]
fn the_daemon_answers_head_when_the_store_holds_newer_commits() {
    let served = serve(|fx, store| {
        let repo = fx.root.join("repo");
        git(
            &repo,
            &["checkout", "-q", "--detach", "trunk~2"],
            "2026-03-05T00:00:00Z",
        );
        let graph = fx.root.join("older.jsonl");
        for args in [
            vec!["scan-history", utf8(&repo), "--out", utf8(&graph)],
            vec![
                "ingest",
                utf8(&graph),
                "--adapter",
                "embedded",
                "--data-dir",
                utf8(store),
            ],
        ] {
            let output = eg(&args);
            assert!(output.status.success(), "{args:?}: {output:?}");
        }
    });
    let head = served.commits().pop().expect("a head commit");
    for name in ["user", "old::legacy"] {
        let result = served.verb("symbol_by_name", &json!({ "name": name }));
        let rows = result["records"].as_array().expect("records");
        assert_eq!(rows.len(), 1, "{result}");
        assert_eq!(rows[0]["git_commit"], json!(head), "{result}");
        assert_eq!(rows[0].get("status"), None, "{name} is live: {result}");
    }
    for args in [["symbol", "user"], ["file", "src/lib.rs"]] {
        let (code, local) = served.query(&args, false);
        assert_eq!(code, Some(0), "{args:?}");
        let (daemon_code, daemon) = served.query(&args, true);
        assert_eq!(daemon_code, code, "{args:?}");
        assert_eq!(disclosed_rows(&daemon), disclosed_rows(&local), "{args:?}");
    }
}
