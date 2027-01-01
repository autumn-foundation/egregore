//! What `blast_radius` and `symbol_context` say about tasks, claims, errors
//! and spans, next to what `eg` says about the same records.

use std::fs;

use aletheia_egregore::engine::extract::{Dangling, Extractor, Repository, feeds, write_reports};
use aletheia_egregore::engine::store::{Store, ValidTime};
use aletheia_egregore::engine::tools::{RadiusQuestion, blast_radius, symbol_context};
use aletheia_egregore::evidence::{
    EvidenceProvenance, FailureRequest, ObservationRequest, build_failure_records,
    build_observation_records,
};
use aletheia_egregore::evidence_answers::{failure_rows, tool_symbol_context_from_records};
use aletheia_egregore::ir::{EdgeLabel as Relation, EvidenceLink, GraphRecord, NodeKind};
use aletheia_egregore::local_project::{ImportOptions, import_local_tasks};
use aletheia_egregore::query::{self, RepositoryIndex};
use aletheia_egregore::redaction::redact_code_graph_nodes;
use serde_json::{Value, json};

use super::same;
use same::{assert_same, translate};

const CODE: &str = "pub fn start() {\n    step();\n}\n\npub fn step() {\n    let _ = 1;\n}\n\n\
                    pub fn far() {}\n";
const TASKS: &str = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"open","title":"Fix the step","body":"No.","status":"open","priority":"high","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"said","title":"An agent works on it","body":"No.","status":"in_progress","priority":"high","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"done","title":"Done","body":"No.","status":"closed_completed","priority":"low","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"far","title":"Other code","body":"No.","status":"open","priority":"low","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}"#;

struct Demo {
    dir: tempfile::TempDir,
    store: Store,
    records: Vec<GraphRecord>,
    _data: tempfile::TempDir,
}

impl Demo {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let mut demo = Self {
            dir: tempfile::tempdir().unwrap(),
            store: Store::open(data.path()).unwrap(),
            records: Vec::new(),
            _data: data,
        };
        let root = demo.dir.path().to_owned();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), CODE).unwrap();
        demo.scan("demo", 10);
        let graph = aletheia_egregore::scan_repository_with_override(&root, Some("demo")).unwrap();
        demo.records = graph.records().to_vec();
        redact_code_graph_nodes(&mut demo.records);
        demo
    }

    fn scan(&self, name: &str, seconds: i64) {
        Extractor::new(&self.store, Repository::of(self.dir.path(), Some(name)))
            .scan(self.dir.path(), ValidTime::from_seconds(seconds))
            .unwrap();
    }

    /// Gives the records to both.
    fn add(&mut self, records: Vec<GraphRecord>) {
        write_reports(&self.store, &records, None, Dangling::Refuse).unwrap();
        self.records.extend(records);
    }

    fn id(&self, wanted: NodeKind, named: &str) -> String {
        let mut ids = self.records.iter().filter_map(|record| match record {
            GraphRecord::Node {
                id,
                kind,
                name,
                title,
                ..
            } if *kind == wanted
                && (name.as_deref() == Some(named) || title.as_deref() == Some(named)) =>
            {
                Some(id.clone())
            }
            _ => None,
        });
        ids.next().unwrap()
    }

    fn radius(&self, handle: &str) -> Value {
        let question = RadiusQuestion {
            handle,
            depth: Some(1),
            repo: None,
        };
        blast_radius(&self.store, &question).unwrap()
    }

    /// The answer of the store, after a comparison with `eg query`.
    fn same_radius(&self, handle: &str) -> Value {
        let new = self.radius(handle);
        let index = RepositoryIndex::build(&self.records);
        let target = query::resolve_failure_handle(&self.records, handle, &index, None).unwrap();
        let old = query::blast_radius(&self.records, &target, 1, &index, None);
        let tasks = old.tasks.as_ref().map_or_else(Vec::new, |tasks| {
            let rows = tasks.iter().map(|task| {
                json!({
                    "task": task.footprint.task,
                    "shared_handles": task.shared_ids,
                    "trust": query::TASK_OVERLAP_TRUST,
                })
            });
            rows.collect()
        });
        let mut old = json!({
            "status": if old.tasks.is_some() { "available" } else { "no_project_data" },
            "tasks": tasks,
            "runtime_failures": failure_rows(&old.failures.runtime_failures),
            "agent_failures": failure_rows(&old.failures.agent_failures),
        });
        translate(&self.store, &mut old);
        let mut shown = json!({
            "status": new["project"]["status"],
            "tasks": new["project"]["tasks"],
            "runtime_failures": new["history"]["runtime_failures"],
            "agent_failures": new["history"]["agent_failures"],
        });
        for answer in [&mut shown, &mut old] {
            for name in ["tasks", "runtime_failures", "agent_failures"] {
                let rows = answer[name].as_array_mut().unwrap();
                for row in rows.iter_mut() {
                    if let Some(shared) = row["shared_handles"].as_array_mut() {
                        shared.sort_by_key(Value::to_string);
                    }
                }
                rows.sort_by_key(Value::to_string);
            }
        }
        assert_same(handle, &shown, &old);
        new
    }

    fn link(from: &str, relation: Relation, to: &str) -> GraphRecord {
        let (from, to) = (from.to_owned(), to.to_owned());
        GraphRecord::project_edge(relation, from, to, None, "link".to_owned())
    }

    /// Four tasks. One names `start`, one is of an agent that saw `start`,
    /// one is done and one names other code.
    fn tasks(&mut self) {
        let file = self.dir.path().join(".egregore/tasks/demo.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, TASKS).unwrap();
        let read = import_local_tasks(&file, self.dir.path(), &ImportOptions::default()).unwrap();
        self.records.extend(read.graph.records().to_vec());
        let task = |demo: &Self, title: &str| demo.id(NodeKind::Task, title);
        let symbol = |demo: &Self, name: &str| demo.id(NodeKind::Symbol, name);
        let links = [
            ("Fix the step", "start"),
            ("Done", "start"),
            ("Other code", "far"),
        ]
        .map(|(title, name)| {
            Self::link(
                &task(self, title),
                Relation::MentionsSymbol,
                &symbol(self, name),
            )
        });
        let mut records = read.graph.records().to_vec();
        records.extend(links.clone());
        self.records.extend(links);
        write_reports(&self.store, &records, None, Dangling::Refuse).unwrap();
        let said = task(self, "An agent works on it");
        self.observe("start", Some(&said));
    }

    fn observe(&mut self, on: &str, task: Option<&str>) {
        let symbol = self.id(NodeKind::Symbol, on);
        let link = |target: &str, domain: &str, relation: &str| EvidenceLink {
            target_record_id: Some(target.to_owned()),
            target_domain: domain.to_owned(),
            relation: relation.to_owned(),
            confidence: "1.0".to_owned(),
            as_of_commit: None,
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        };
        let mut links = vec![link(&symbol, "codegraph", "MENTIONS_SYMBOL")];
        links.extend(task.map(|task| link(task, "project", "REFERENCES_TASK")));
        let request = ObservationRequest {
            provenance: provenance("s-1", "2026-09-17T10:00:00Z"),
            text: format!("I saw {on}."),
            confidence: 0.8,
            supersession: None,
            evidence_links: links,
        };
        let records = build_observation_records(&request).unwrap().records;
        let said = records.iter().find(|record| {
            matches!(record, GraphRecord::Node { kind, .. } if *kind == NodeKind::Observation)
        });
        let said = said.unwrap().id().to_owned();
        self.add(records);
        // `eg` reads the work on a task from edges only. The store has the
        // links that an observation says itself.
        let edges = task.map(|task| {
            [
                Self::link(&said, Relation::ReferencesTask, task),
                Self::link(&said, Relation::MentionsSymbol, &symbol),
            ]
        });
        self.records.extend(edges.into_iter().flatten());
    }

    fn fail(&mut self, on: &str, second: u32) {
        let symbol = self.id(NodeKind::Symbol, on);
        let request = FailureRequest {
            provenance: provenance("s-2", &format!("2026-09-18T10:00:{second:02}Z")),
            failure_kind: "assumption_rejected".to_owned(),
            text: format!("{on} did not work."),
            exit_code: None,
            failed_on: vec![symbol],
            references_task: Vec::new(),
        };
        self.add(build_failure_records(&request).unwrap().records);
    }
}

fn provenance(session: &str, at: &str) -> EvidenceProvenance {
    EvidenceProvenance {
        agent_id: "scout".to_owned(),
        agent_kind: "other".to_owned(),
        session_id: session.to_owned(),
        observed_at: at.to_owned(),
        source_handle: Some(format!("notes/{session}.md")),
    }
}

#[test]
fn a_radius_has_the_open_tasks_on_its_code() {
    let mut demo = Demo::new();
    assert_eq!(
        demo.same_radius("step")["project"]["status"],
        "no_project_data"
    );
    demo.tasks();
    // `start` calls `step`.
    let answer = demo.same_radius("step");
    let tasks = answer["project"]["tasks"].as_array().unwrap();
    let mut titles: Vec<&str> = tasks
        .iter()
        .map(|row| row["task"]["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["An agent works on it", "Fix the step"]);
    assert_eq!(answer["counts"]["tasks"], 2);
    assert_eq!(demo.same_radius("far")["counts"]["tasks"], 1);
}

#[test]
fn a_radius_has_the_attempts_on_what_changes() {
    let mut demo = Demo::new();
    demo.fail("step", 1);
    demo.fail("start", 2);
    let answer = demo.same_radius("step");
    assert_eq!(answer["counts"]["agent_failures"], 1, "{answer}");
    let answer = demo.same_radius("src/lib.rs");
    assert_eq!(answer["counts"]["agent_failures"], 2);
}

#[test]
fn a_symbol_has_what_is_reported_on_it() {
    let mut demo = Demo::new();
    demo.tasks();
    demo.fail("start", 1);
    let new = symbol_context(&demo.store, "start", None).unwrap();
    let mut old = tool_symbol_context_from_records(&demo.records, "start");
    translate(&demo.store, &mut old);
    assert_eq!(new["observations"].as_array().unwrap().len(), 2, "{new}");
    for name in [
        "observations",
        "decisions",
        "project_state",
        "verification_evidence",
        "artifacts",
        "unresolved",
        "store_coverage",
    ] {
        let sorted = |answer: &Value| {
            let mut rows = answer[name].clone();
            if let Some(rows) = rows.as_array_mut() {
                rows.sort_by_key(|row| row["record_id"].to_string());
            }
            rows
        };
        assert_same(name, &sorted(&new), &sorted(&old));
    }
    let far = symbol_context(&demo.store, "far", None).unwrap();
    assert_eq!(far["observations"], json!([]));
}

fn log(frames: &str) -> String {
    format!("2026-12-07T10:00:00Z ERROR could not go\nstack backtrace:\n{frames}")
}

#[test]
fn a_radius_has_the_errors_through_its_code() {
    let demo = Demo::new();
    let frames = "   0: demo::step\n             at ./src/lib.rs:6\n   \
                  1: core::ops::call\n             at /rustc/abc/library/core/src/ops.rs:9\n   \
                  2: demo::start\n             at ./src/lib.rs:2\n";
    feeds::logs(&demo.store, "vesper", &log(frames)).unwrap();
    let answer = demo.radius("step");
    let rows = answer["runtime"].as_array().unwrap();
    // `step` itself, and its caller.
    let places: Vec<(&Value, &Value)> = rows
        .iter()
        .map(|row| (&row["frame_index"], &row["frame_resolution"]))
        .collect();
    assert_eq!(places.len(), 2, "{rows:?}");
    assert!(places.contains(&(&json!(0), &json!("resolved"))));
    assert!(places.contains(&(&json!(2), &json!("resolved"))));
    assert_eq!(rows[0]["trust_class"], "runtime_observation");
    assert!(rows[0]["text"].as_str().unwrap().contains("could not go"));
    assert_eq!(answer["counts"]["runtime"], 2);
    assert_eq!(demo.radius("far")["runtime"], json!([]));

    // With two repositories, the log does not say which one it means.
    demo.scan("other", 20);
    let question = RadiusQuestion {
        handle: "step",
        depth: Some(1),
        repo: Some("demo"),
    };
    let answer = blast_radius(&demo.store, &question).unwrap();
    assert_eq!(answer["runtime"], json!([]));
}

#[test]
fn an_error_with_no_line_finds_a_name() {
    let demo = Demo::new();
    feeds::logs(&demo.store, "vesper", &log("   0: demo::far\n")).unwrap();
    let answer = demo.radius("far");
    assert_eq!(answer["counts"]["runtime"], 1, "{answer}");
    assert_eq!(answer["runtime"][0]["frame_index"], 0);
}

#[test]
fn an_error_with_no_line_finds_the_whole_path_in_its_crate() {
    let demo = Demo::new();
    let put = |path: &str, text: &str| {
        let path = demo.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    put(
        "Cargo.toml",
        "[package]\nname = \"my-demo\"\nversion = \"0.1.0\"\n\
         [[bin]]\nname = \"rg\"\npath = \"src/dump.rs\"\n",
    );
    put(
        "src/store.rs",
        "pub fn far() {}\npub struct Pool;\npub trait Job {\n    fn go(&self) {}\n    fn run(&self);\n}\n\
         impl Job for Pool {\n    fn run(&self) {}\n}\nimpl Pool {\n    pub fn open(&self) {\n        \
         fn inner() {}\n        inner();\n    }\n}\npub fn r#type() {}\n#[test]\nfn checks() {}\n",
    );
    put("src/dump.rs", "fn dumped() {}\nfn main() {}\n");
    demo.scan("demo", 20);
    let frames = [
        "my_demo::store::far",
        "my_demo::far",
        "hyper::far",
        "0x55e5 - <my_demo[75c470ab173128bd]::store::Pool>::open",
        "my_demo::store::Pool::open::inner::h172704c319572b09",
        "<my_demo::store::Pool as my_demo::store::Job>::run",
        "<my_demo::store::Pool as my_demo::store::Job>::go::{closure#0}",
        "<my_demo::Pool as my_demo::store::Job>::run",
        "my_demo::store::r#type",
        "my_demo::store::checks",
        "rg::dumped",
        "rg::dump::dumped",
        "rg::store::far",
    ];
    let lines = frames.iter().enumerate();
    let lines = lines.map(|(index, name)| format!("   {index}: {name}\n"));
    feeds::logs(&demo.store, "vesper", &log(&lines.collect::<String>())).unwrap();
    for (name, places) in [
        // The program can have the module too.
        ("store::far", vec![0, 12]),
        // The file is the first one of a program with another name.
        ("dump::dumped", vec![10]),
        ("far", vec![1]),
        // The function in it is in its radius, and it calls that function.
        ("store::Pool::open", vec![3, 4]),
        ("store::inner", vec![3, 4]),
        ("store::Job for Pool::run", vec![5]),
        ("store::go", vec![6]),
        ("store::r#type", vec![8]),
        ("store::checks", vec![9]),
    ] {
        let answer = demo.radius(name);
        let rows = answer["runtime"].as_array().unwrap();
        let mut found: Vec<u64> = rows
            .iter()
            .map(|row| row["frame_index"].as_u64().unwrap())
            .collect();
        found.sort_unstable();
        assert_eq!(found, places, "{name}: {answer}");
    }
}

#[test]
fn a_radius_has_the_spans_of_its_code() {
    let demo = Demo::new();
    let span = |name: &str, code: &Value, hour: &str, count: u64| {
        json!({
            "format": "span-rollup/1", "service": "demo", "name": name, "hour": hour,
            "count": count, "errors": 1, "error_kinds": ["timeout"],
            "p50_us": 1200, "p95_us": 48_000, "max_us": 91_000,
            "histogram": { "base_us": 1, "counts": [[10, count]] },
            "exemplars": [], "agents": ["scout"], "code": code,
        })
        .to_string()
    };
    let line = |line: u32| json!({ "path": "src/lib.rs", "line": line });
    let feed = [
        span("quiet", &line(6), "2026-12-13T22:00:00Z", 2),
        span(
            "busy",
            &json!({ "function": "demo::step" }),
            "2026-12-13T21:00:00Z",
            9,
        ),
        span(
            "busy",
            &json!({ "function": "demo::step" }),
            "2026-12-01T21:00:00Z",
            50,
        ),
        span("elsewhere", &line(9), "2026-12-13T22:00:00Z", 3),
    ];
    // The code feed of `acme/demo` gives this repository.
    demo.scan("acme/demo", 5);
    feeds::spans(&demo.store, Some("acme/demo"), &feed.join("\n")).unwrap();
    let question = RadiusQuestion {
        handle: "step",
        depth: Some(1),
        repo: Some("acme/demo"),
    };
    let answer = blast_radius(&demo.store, &question).unwrap();
    let rows = answer["runtime"].as_array().unwrap();
    let shown: Vec<(&str, u64)> = rows
        .iter()
        .map(|row| {
            assert_eq!(row["window"]["end_hour"], "2026-12-13T22:00:00Z");
            assert_eq!(row["source"], "span");
            let count = row["window"]["count"].as_u64().unwrap();
            (row["name"].as_str().unwrap(), count)
        })
        .collect();
    // The hour of 1 December is before the window.
    assert_eq!(shown, [("busy", 9), ("quiet", 2)], "{answer}");
    assert_eq!(answer["counts"]["runtime_spans"], 2);

    let busy = rows.iter().find(|row| row["name"] == "busy").unwrap();
    // The ID that a feed gives it ends with the same key.
    let id = busy["record_id"].as_str().unwrap();
    let id = id.replace("SpanSignature:", "log:v1:");
    let gone = json!({
        "record_type": "tombstone", "id": "log:v1:gone", "schema_version": 1,
        "deleted_id": id, "summary": "removed",
    });
    let gone = GraphRecord::from_json_str(&gone.to_string()).unwrap();
    write_reports(&demo.store, &[gone], None, Dangling::Refuse).unwrap();
    let answer = blast_radius(&demo.store, &question).unwrap();
    assert_eq!(answer["runtime"][0]["name"], "quiet", "{answer}");
    assert_eq!(answer["counts"]["runtime_spans"], 1);
}
