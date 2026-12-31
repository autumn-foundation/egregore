//! `hot_paths` on the new store, next to what `eg` says about the same spans.

use std::fs;

use aletheia_egregore::engine::extract::{Dangling, Extractor, Repository, feeds, write_reports};
use aletheia_egregore::engine::store::Store;
use aletheia_egregore::engine::tools::{HotPathsArgs, hot_paths};
use aletheia_egregore::evidence_answers::{hot_paths_answer, hot_paths_options};
use aletheia_egregore::feed_formats::pick_repository_id;
use aletheia_egregore::git_command::git;
use aletheia_egregore::history::scan_repository_history_with_override;
use aletheia_egregore::ir::{GraphRecord, LogPayload};
use aletheia_egregore::query::{self, RepositoryIndex};
use serde_json::{Value, json};

use super::same;
use same::{assert_same, translate};

const NAME: &str = "acme/demo";

struct Demo {
    store: Store,
    records: Vec<GraphRecord>,
    /// The two commits.
    revisions: [String; 2],
    _dirs: [tempfile::TempDir; 2],
}

/// The answer over the records of a graph.
fn of_records(records: &[GraphRecord], asked: &HotPathsArgs) -> Value {
    let index = RepositoryIndex::build(records);
    let mut options = match hot_paths_options(asked) {
        Ok(options) => options,
        Err(answer) => return answer,
    };
    if let Some(selector) = asked.repo.as_deref() {
        match index.resolve_selector(selector) {
            Ok(id) => options.repo_scope = Some(id),
            Err(error) => {
                let error = json!({ "code": error.code(), "selector": selector });
                return json!({ "ok": false, "error": error });
            }
        }
    }
    hot_paths_answer(query::hot_paths(records, &options))
}

/// A span of one hour, with `slow` spans of about 65 ms and one of 1 ms.
fn span(name: &str, revision: Option<&str>, code: &Value, hour: &str, slow: u64) -> String {
    let mut line = json!({
        "format": "span-rollup/1", "service": "demo", "name": name, "hour": hour,
        "count": slow + 1, "errors": slow / 2, "error_kinds": ["timeout"],
        "p50_us": 1200, "p95_us": 48_000, "max_us": 91_000,
        "histogram": { "base_us": 1, "counts": [[10, 1], [16, slow]] },
        "exemplars": ["4bf92f3577b34da6a3ce929d0e0e4736"], "agents": ["scout"],
    });
    if let Some(revision) = revision {
        line["revision"] = json!(revision);
    }
    if !code.is_null() {
        line["code"] = code.clone();
    }
    line.to_string()
}

impl Demo {
    /// Two commits. The second one moves `work` down and removes `old`.
    fn new() -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let run = |time: i64, args: &[&str]| {
            let date = format!("@{time} +0000");
            let output = git()
                .arg("-C")
                .arg(dirs[0].path())
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args(args)
                .env("GIT_COMMITTER_DATE", &date)
                .env("GIT_AUTHOR_DATE", &date)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let commit = |time: i64, code: &str| {
            fs::write(dirs[0].path().join("lib.rs"), code).unwrap();
            run(time, &["add", "-A"]);
            run(time, &["commit", "-q", "-m", "change"]);
            run(time, &["rev-parse", "HEAD"])
        };
        run(100, &["init", "-q", "-b", "trunk"]);
        let first = commit(
            100,
            "pub fn work() {\n    old();\n}\n\npub fn old() {\n    let _ = 1;\n}\n",
        );
        let second = commit(
            200,
            "// One.\n// Two.\n// Three.\n// Four.\npub fn work() {\n    let _ = 2;\n}\n\n\
             mod inner {\n    // Nothing.\n}\n",
        );
        let store = Store::open(dirs[1].path()).unwrap();
        let repository = Repository::of(dirs[0].path(), Some(NAME));
        Extractor::new(&store, repository)
            .replay(dirs[0].path(), None, |_| true)
            .unwrap();
        let graph = scan_repository_history_with_override(dirs[0].path(), Some(NAME)).unwrap();
        Self {
            store,
            records: graph.records().to_vec(),
            revisions: [first, second],
            _dirs: dirs,
        }
    }

    fn add(&mut self, repo: Option<&str>, lines: &[String]) {
        let lines = lines.join("\n");
        feeds::spans(&self.store, repo, &lines).unwrap();
        let id = repo.map(pick_repository_id).unwrap_or_default();
        let graph = aletheia_egregore::feed_formats::import_span_rollups(&lines, &id).unwrap();
        self.records.extend_from_slice(graph.records());
    }

    /// Deletes a kind of span in both. Its hours stay.
    fn delete(&mut self, name: &str) {
        let gone = |record: &&GraphRecord| match record.log_payload() {
            Some(LogPayload::SpanSignature(span)) => span.name == name,
            _ => false,
        };
        let id = self.records.iter().find(gone).unwrap().id().to_owned();
        let line = json!({
            "record_type": "tombstone", "id": format!("log:v1:gone-{name}"),
            "schema_version": 1, "deleted_id": id, "summary": "removed",
        });
        let line = GraphRecord::from_json_str(&line.to_string()).unwrap();
        write_reports(
            &self.store,
            std::slice::from_ref(&line),
            None,
            Dangling::Refuse,
        )
        .unwrap();
        self.records.push(line);
    }

    /// Asks both, and fails when they do not say the same.
    fn same(&self, asked: &HotPathsArgs) -> Value {
        let mut new = hot_paths(&self.store, asked).unwrap();
        let mut old = of_records(&self.records, asked);
        translate(&self.store, &mut old);
        for answer in [&mut new, &mut old] {
            // Equal rows sort by their ID, and the two have other ones.
            if let Some(rows) = answer["rows"].as_array_mut() {
                rows.sort_by_cached_key(ToString::to_string);
            }
        }
        assert_same(&format!("{asked:?}"), &new, &old);
        new
    }
}

fn line(line: u32) -> Value {
    json!({ "path": "lib.rs", "line": line })
}

fn demo() -> Demo {
    let mut demo = Demo::new();
    let [first, second] = demo.revisions.clone();
    let (first, second) = (Some(first.as_str()), Some(second.as_str()));
    let hour = "2026-12-13T22:00:00Z";
    demo.add(
        Some(NAME),
        &[
            // Line 6 is `old` at the first commit and `work` at the second.
            span("six", first, &line(6), hour, 9),
            span("six", second, &line(6), hour, 40),
            span("work", first, &line(2), hour, 5),
            span("work", second, &line(7), hour, 3),
            span("work", second, &line(7), "2026-12-13T20:00:00Z", 30),
            span("unpinned", None, &line(6), hour, 1),
            span("module", second, &line(10), hour, 1),
            span("past the end", second, &line(900), hour, 1),
            span(
                "no file",
                second,
                &json!({"path": "gone.rs", "line": 1}),
                hour,
                1,
            ),
            span(
                "by name",
                second,
                &json!({"function": "demo::work"}),
                hour,
                1,
            ),
            span(
                "gone name",
                second,
                &json!({"function": "demo::old"}),
                hour,
                1,
            ),
            span(
                "std",
                second,
                &json!({"function": "std::fs::read"}),
                hour,
                1,
            ),
            span("nowhere", None, &Value::Null, "2026-11-01T00:00:00Z", 1),
        ],
    );
    demo.add(None, &[span("other", None, &line(6), hour, 2)]);
    demo
}

fn asked() -> HotPathsArgs {
    HotPathsArgs::default()
}

#[test]
fn a_window_has_the_spans_and_their_code() {
    let demo = demo();
    let answer = demo.same(&asked());
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["total_rows"], 12);
    assert_eq!(answer["window_end_hour"], "2026-12-13T22:00:00Z");
    let rows = answer["rows"].as_array().unwrap();
    let six = rows.iter().filter(|row| row["name"] == "six");
    let targets: Vec<&Value> = six.map(|row| &row["target"]["target_record_ids"]).collect();
    assert_ne!(targets[0], targets[1], "the line was other code");
    for sort in ["error_rate", "count"] {
        demo.same(&HotPathsArgs {
            sort: Some(sort.to_owned()),
            limit: Some(200),
            ..asked()
        });
    }
}

#[test]
fn a_question_can_be_narrower() {
    let demo = demo();
    let ask = |change: fn(&mut HotPathsArgs)| {
        let mut asked = asked();
        change(&mut asked);
        demo.same(&asked)
    };
    assert_eq!(
        ask(|a| a.repo = Some("acme/demo".to_owned()))["total_rows"],
        11
    );
    assert_eq!(ask(|a| a.hours = Some(1))["total_rows"], 12);
    assert_eq!(ask(|a| a.hours = Some(2160))["total_rows"], 13);
    assert_eq!(ask(|a| a.under = Some("lib".to_owned()))["total_rows"], 8);
    ask(|a| a.under = Some("src/".to_owned()));
    ask(|a| a.hours = Some(0));
    ask(|a| a.limit = Some(0));
    ask(|a| a.sort = Some("name".to_owned()));
    ask(|a| a.range = Some("a".to_owned()));
    ask(|a| a.range = Some("a..b".to_owned()));
    let unknown = ask(|a| a.repo = Some("nobody".to_owned()));
    assert_eq!(unknown["error"]["code"], "unknown_repository_selector");
}

#[test]
fn a_range_compares_two_releases() {
    let demo = demo();
    let [first, second] = &demo.revisions;
    let range = |base: &str, head: &str| {
        demo.same(&HotPathsArgs {
            range: Some(format!("{base}..{head}")),
            ..asked()
        })
    };
    let answer = range(first, second);
    let rows = answer["rows"].as_array().unwrap();
    let work = rows.iter().find(|row| row["name"] == "work").unwrap();
    // It moved, and it is the same function.
    assert_eq!(work["base"]["count"], 6, "{work}");
    assert_eq!(work["stats"]["count"], 35);
    assert_eq!(answer["only_in_base"].as_array().unwrap().len(), 1);
    range(second, first);
    let nobody = "0".repeat(40);
    let answer = range(first, &nobody);
    assert_eq!(answer["error"]["code"], "unknown_revision");
}

#[test]
fn a_store_with_no_or_old_spans_says_so() {
    let mut demo = Demo::new();
    assert_eq!(demo.same(&asked())["error"]["code"], "no_spans");
    let old = span("old", None, &line(1), "2026-01-01T00:00:00Z", 1);
    demo.add(Some(NAME), &[old]);
    let new = span("new", None, &line(1), "2026-12-01T00:00:00Z", 1);
    demo.add(None, &[new]);
    let answer = demo.same(&HotPathsArgs {
        repo: Some(NAME.to_owned()),
        ..asked()
    });
    assert_eq!(answer["diagnostics"], json!(["no_rows_in_window"]));
}

#[test]
fn a_deleted_kind_of_span_has_no_row() {
    let mut demo = Demo::new();
    let hour = "2026-12-13T22:00:00Z";
    demo.add(
        Some(NAME),
        &["gone", "stays"].map(|name| span(name, None, &line(1), hour, 1)),
    );
    demo.delete("gone");
    let answer = demo.same(&asked());
    assert_eq!(answer["rows"][0]["name"], "stays", "{answer}");
    assert_eq!(answer["total_rows"], 1);
    demo.delete("stays");
    demo.same(&asked());
}

#[test]
fn old_spans_with_no_code_here_are_found() {
    let mut demo = Demo::new();
    let code = json!({ "path": "src/main.rs", "line": 1 });
    let old = span("old", None, &code, "2026-01-01T00:00:00Z", 1);
    demo.add(Some("acme/unscanned"), &[old]);
    let elsewhere = json!({ "path": "docs/guide.md", "line": 1 });
    let new = span("new", None, &elsewhere, "2026-12-01T00:00:00Z", 1);
    demo.add(None, &[new]);
    let asked = |under: &str| HotPathsArgs {
        under: Some(under.to_owned()),
        ..asked()
    };
    let answer = hot_paths(&demo.store, &asked("src/")).unwrap();
    assert_eq!(
        answer["diagnostics"],
        json!(["no_rows_in_window"]),
        "{answer}"
    );
    let answer = hot_paths(&demo.store, &asked("nowhere/")).unwrap();
    assert_eq!(answer["error"]["code"], "no_spans", "{answer}");
}
