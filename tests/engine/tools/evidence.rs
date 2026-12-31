//! What the tools say about attempts and tasks, next to what `eg` says about
//! the same records.

use std::fs;

use aletheia_egregore::engine::extract::{Dangling, Extractor, Repository, write_reports};
use aletheia_egregore::engine::store::{Store, ValidTime};
use aletheia_egregore::engine::tools::{
    Author, Evidence, Observation, failure_history, record_observation, task_evidence,
};
use aletheia_egregore::evidence::{
    CommandEvidenceRequest, DecisionRequest, EvidenceProvenance, EvidenceWriteOutcome,
    FailureRequest, ObservationRequest, VerificationRequest, build_command_evidence_records,
    build_decision_records, build_failure_records, build_observation_records,
    build_verification_records,
};
use aletheia_egregore::evidence_answers::{
    tool_failure_history_from_records, tool_task_evidence_from_records,
};
use aletheia_egregore::ir::{
    EdgeLabel as Relation, EvidenceLink, GraphRecord, NodeKind, agent_memory_stable_id,
    verification_stable_id,
};
use aletheia_egregore::local_project::{ImportOptions, import_local_tasks};
use aletheia_egregore::redaction::redact_code_graph_nodes;
use serde_json::{Value, json};

use super::same;
use same::{assert_same, translate};

const TASKS: &str = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"fix","title":"Fix the loop","body":"It never ends.","status":"open","priority":"high","assignees":["ann"],"labels":["bug"],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"other","title":"Something else","body":"No.","status":"open","priority":"low","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}
{"kind":"acceptance_criterion","local_id":"fix-1","parent_task_local_id":"fix","ordinal":1,"text":"It ends.","status":"unverified","updated_at":"2026-09-16T05:30:00Z"}"#;
const TASK: &str = ".egregore/tasks/demo.jsonl:fix";

/// A store and the records of `eg` with the same content.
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
        fs::write(
            demo.dir.path().join("lib.rs"),
            "pub fn hello() {}\npub fn bye() {}\npub fn quiet() {}\n",
        )
        .unwrap();
        Extractor::new(&demo.store, Repository::of(demo.dir.path(), Some("demo")))
            .scan(demo.dir.path(), ValidTime::from_seconds(10))
            .unwrap();
        let graph = aletheia_egregore::scan_repository_with_override(demo.dir.path(), Some("demo"))
            .unwrap();
        demo.records = graph.records().to_vec();
        redact_code_graph_nodes(&mut demo.records);

        let file = demo.dir.path().join(".egregore/tasks/demo.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, TASKS).unwrap();
        let read = import_local_tasks(&file, demo.dir.path(), &ImportOptions::default()).unwrap();
        demo.add(read.graph.records().to_vec());
        demo
    }

    /// Gives the records to both.
    fn add(&mut self, records: Vec<GraphRecord>) {
        write_reports(&self.store, &records, None, Dangling::Refuse).unwrap();
        self.records.extend(records);
    }

    /// The record ID of the one node of a kind with a name.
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
        ids.next().unwrap_or_else(|| panic!("no {named}"))
    }

    fn fail(&mut self, time: &str, failed_on: &[String], tasks: &[String]) -> String {
        let request = FailureRequest {
            provenance: by(time),
            failure_kind: "command_failure".to_owned(),
            text: format!("The build stopped at {time}."),
            exit_code: Some(101),
            failed_on: failed_on.to_vec(),
            references_task: tasks.to_vec(),
        };
        let made = build_failure_records(&request).unwrap();
        self.add(made.records);
        made.record_id
    }

    /// Adds a command that ended with `exit_code` and is about `targets`.
    fn check(&mut self, time: &str, exit_code: i64, targets: &[(&str, &str)]) -> String {
        let request = CommandEvidenceRequest {
            provenance: EvidenceProvenance {
                // The store keeps one source of a check, its artifact.
                source_handle: None,
                ..by(time)
            },
            executed_at: time.to_owned(),
            exit_code,
            stdout: Some("done".to_owned()),
            stderr: None,
            evidence_quality: "verbatim".to_owned(),
            source_artifact_path: "logs/ci.txt".to_owned(),
            source_artifact_hash: "ab".repeat(32),
        };
        let mut made = build_command_evidence_records(&request).unwrap();
        cite(&mut made, targets);
        self.add(made.records);
        made.record_id
    }

    /// Adds a verification of `task`.
    fn verify(&mut self, time: &str, task: &str) -> String {
        let request = VerificationRequest {
            provenance: by(time),
            executed_at: time.to_owned(),
            status: "pass".to_owned(),
            verification_kind: "test_run".to_owned(),
            stdout: None,
            evidence_quality: "high".to_owned(),
            source_artifact_path: "logs/ci.txt".to_owned(),
            source_artifact_hash: "cd".repeat(32),
            linked_command_evidence_id: None,
        };
        let mut made = build_verification_records(&request).unwrap();
        cite(&mut made, &[("REFERENCES_TASK", task)]);
        self.add(made.records);
        made.record_id
    }

    /// Asks both, and fails when they do not say the same.
    fn same(&self, tool: Tool, handle: &str) -> Value {
        let (new, old) = match tool {
            Tool::Failures => (
                failure_history(&self.store, handle).unwrap(),
                tool_failure_history_from_records(&self.records, handle),
            ),
            Tool::Task => (
                task_evidence(&self.store, handle).unwrap(),
                tool_task_evidence_from_records(&self.records, handle),
            ),
        };
        let mut old = old;
        translate(&self.store, &mut old);
        let mut said = new.clone();
        for answer in [&mut old, &mut said] {
            tidy(answer);
        }
        assert_same(handle, &said, &old);
        new
    }
}

#[derive(Clone, Copy)]
enum Tool {
    Failures,
    Task,
}

/// Rows of one time sort by their ID, and the two have other ones. The store
/// does not keep the output of a command, nor a hash of it.
fn tidy(answer: &mut Value) {
    match answer {
        Value::Array(rows) => {
            rows.iter_mut().for_each(tidy);
            rows.sort_by_cached_key(|row| (row["record_id"].to_string(), row.to_string()));
        }
        Value::Object(row) => {
            row.retain(|name, _| !matches!(name.as_str(), "stdout_hash" | "protected"));
            match row.get("kind").and_then(Value::as_str) {
                // `eg scan` has the time of the scan.
                Some("Symbol" | "File") => row.remove("valid_time"),
                // The store keeps the number of a criterion, not its name.
                Some("AcceptanceCriterion") => row.remove("name"),
                // It is a part of its task.
                Some("ExternalLink") => row.remove("record_id"),
                _ => None,
            };
            row.values_mut().for_each(tidy);
        }
        _ => {}
    }
}

fn by(time: &str) -> EvidenceProvenance {
    EvidenceProvenance {
        agent_id: "vesper".to_owned(),
        agent_kind: "littleguy".to_owned(),
        session_id: "chat-42".to_owned(),
        observed_at: time.to_owned(),
        source_handle: Some("run:4bf9".to_owned()),
    }
}

/// Links what a builder made to `targets`.
fn cite(made: &mut EvidenceWriteOutcome, targets: &[(&str, &str)]) {
    for record in &mut made.records {
        if let GraphRecord::Node {
            id, evidence_links, ..
        } = record
            && *id == made.record_id
        {
            let links = targets.iter().map(|(relation, id)| link(relation, id));
            *evidence_links = Some(links.collect());
        }
    }
}

fn link(relation: &str, id: &str) -> EvidenceLink {
    EvidenceLink {
        target_record_id: Some(id.to_owned()),
        target_domain: id.split(':').next().unwrap().to_owned(),
        relation: relation.to_owned(),
        confidence: "1.0".to_owned(),
        as_of_commit: None,
        target_repo_relative_path: None,
        target_span: None,
        target_git_commit: None,
    }
}

fn count(answer: &Value, section: &str) -> usize {
    let rows = answer[section].as_array();
    rows.unwrap_or_else(|| panic!("{answer}")).len()
}

fn code(answer: &Value) -> &str {
    answer["error"]["code"].as_str().unwrap_or_default()
}

/// Two failures of `hello`, a later check of it, and one of `bye` for a task.
fn attempts() -> Demo {
    let mut demo = Demo::new();
    let hello = demo.id(NodeKind::Symbol, "hello");
    let bye = demo.id(NodeKind::Symbol, "bye");
    let task = demo.id(NodeKind::Task, "Fix the loop");
    demo.fail("2026-12-07T10:00:00Z", std::slice::from_ref(&hello), &[]);
    demo.fail(
        "2026-12-07T12:00:00Z",
        std::slice::from_ref(&hello),
        std::slice::from_ref(&task),
    );
    demo.check("2026-12-07T11:00:00Z", 0, &[("VALIDATED_BY", &hello)]);
    demo.check("2026-12-07T09:00:00Z", 1, &[("VALIDATED_BY", &hello)]);
    demo.fail("2026-12-07T13:00:00Z", &[bye], &[]);
    demo
}

#[test]
fn a_symbol_has_its_failed_attempts() {
    let demo = attempts();
    let answer = demo.same(Tool::Failures, "hello");
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["target_type"], "symbol");
    assert_eq!(count(&answer, "agent_failures"), 2);
    assert_eq!(count(&answer, "runtime_failures"), 1);
    assert_eq!(count(&answer, "superseding_successes"), 1);
    let failures = answer["agent_failures"].as_array().unwrap();
    let status: Vec<&str> = failures
        .iter()
        .map(|row| row["resolution_status"].as_str().unwrap())
        .collect();
    assert_eq!(status, ["since_resolved", "still_failing"]);

    let id = answer["target_ids"][0].as_str().unwrap();
    let mut by_id = failure_history(&demo.store, id).unwrap();
    assert_eq!(by_id["handle"], id);
    by_id["handle"] = json!("hello");
    assert_eq!(by_id, answer);
    let old = demo.id(NodeKind::Symbol, "hello");
    assert_eq!(
        failure_history(&demo.store, &old).unwrap()["handle"],
        json!(old)
    );
}

#[test]
fn each_kind_of_handle_works() {
    let demo = attempts();
    let id = demo.id(NodeKind::Task, "Fix the loop");
    let found = [
        (TASK, "task", 1),
        (&id, "task", 1),
        ("chat-42", "source", 3),
        ("run:4bf9", "source", 3),
        ("logs/ci.txt", "source", 0),
        ("lib.rs", "file", 0),
        ("quiet", "symbol", 0),
    ];
    for (handle, kind, failures) in found {
        // An answer repeats the handle, and only the old one has record IDs.
        let answer = if handle == id {
            failure_history(&demo.store, handle).unwrap()
        } else {
            demo.same(Tool::Failures, handle)
        };
        assert_eq!(answer["target_type"], kind, "{answer}");
        assert_eq!(count(&answer, "agent_failures"), failures, "{handle}");
    }
    for handle in [
        "nobody",
        "",
        "codegraph:bad",
        "https://github.com/a/b/issues/1",
    ] {
        demo.same(Tool::Failures, handle);
    }
    let unknown = failure_history(&demo.store, "Symbol:0123").unwrap();
    assert_eq!(code(&unknown), "no_match");
}

#[test]
fn deleted_code_is_stale() {
    let demo = attempts();
    let id = failure_history(&demo.store, "hello").unwrap();
    let id = id["target_ids"][0].as_str().unwrap();
    fs::write(demo.dir.path().join("lib.rs"), "pub fn bye() {}\n").unwrap();
    Extractor::new(&demo.store, Repository::of(demo.dir.path(), Some("demo")))
        .scan(demo.dir.path(), ValidTime::from_seconds(20))
        .unwrap();
    for handle in ["hello", id] {
        let answer = failure_history(&demo.store, handle).unwrap();
        assert_eq!(code(&answer), "stale_handle", "{answer}");
        assert_eq!(answer["error"]["handle"], handle);
    }
}

#[test]
fn a_task_has_its_evidence() {
    let mut demo = attempts();
    let task = demo.id(NodeKind::Task, "Fix the loop");
    let bye = demo.id(NodeKind::Symbol, "bye");
    let check = demo.verify("2026-12-07T14:00:00Z", &task);
    let claim = ObservationRequest {
        provenance: by("2026-12-07T15:00:00Z"),
        text: "The loop is in `bye`.".to_owned(),
        confidence: 0.75,
        evidence_links: vec![link("OBSERVES", &bye), link("VALIDATED_BY", &check)],
        supersession: None,
    };
    demo.add(build_observation_records(&claim).unwrap().records);
    let decision = DecisionRequest {
        provenance: by("2026-12-07T16:00:00Z"),
        decision_text: "Count the steps.".to_owned(),
        rationale_summary: "It is short.".to_owned(),
        scope: "the task fix".to_owned(),
        confidence: 0.5,
        evidence_links: vec![link("OBSERVES", &bye)],
    };
    demo.add(build_decision_records(&decision).unwrap().records);
    let criterion = demo.records.iter().find_map(|record| match record {
        GraphRecord::Node {
            id,
            kind: NodeKind::AcceptanceCriterion,
            ..
        } => Some(id.clone()),
        _ => None,
    });
    let closed = GraphRecord::project_edge(
        Relation::ClosesAcceptanceCriterion,
        criterion.unwrap(),
        check,
        None,
        "closed".to_owned(),
    );
    demo.add(vec![closed]);

    let answer = demo.same(Tool::Task, TASK);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(count(&answer, "acceptance_criteria"), 1);
    assert!(count(&answer, "verification_evidence") > 0, "{answer}");
    assert!(count(&answer, "observations") > 0, "{answer}");
    let other = demo.same(Tool::Task, ".egregore/tasks/demo.jsonl:other");
    assert_eq!(count(&other, "observations"), 0);
    for handle in [
        "",
        "what",
        ".egregore/tasks/demo.jsonl:none",
        "#12",
        "project:bad",
    ] {
        demo.same(Tool::Task, handle);
    }
    let unknown = task_evidence(&demo.store, "Task:0123").unwrap();
    assert_eq!(code(&unknown), "no_match");
}

/// Warden: `eg write command-evidence` takes the exit code from the agent, so a
/// claim that cites one stays unverified.
#[test]
fn a_check_that_an_agent_wrote_verifies_no_claim() {
    let at = "2026-12-07T11:00:00Z";
    for (own, trust) in [(true, "agent_unverified"), (false, "agent_verified")] {
        let mut demo = Demo::new();
        let hello = demo.id(NodeKind::Symbol, "hello");
        let task = demo.id(NodeKind::Task, "Fix the loop");
        let check = if own {
            demo.check(at, 0, &[])
        } else {
            demo.verify(at, &task)
        };
        let request = ObservationRequest {
            provenance: by(at),
            text: "hello is correct".to_owned(),
            confidence: 1.0,
            evidence_links: vec![link("OBSERVES", &hello)],
            supersession: None,
        };
        let mut made = build_observation_records(&request).unwrap();
        let cited = [
            ("OBSERVES", &*hello),
            ("VALIDATED_BY", &*check),
            ("REFERENCES_TASK", &*task),
        ];
        cite(&mut made, &cited);
        demo.add(made.records);
        let new = task_evidence(&demo.store, TASK).unwrap();
        let old = tool_task_evidence_from_records(&demo.records, TASK);
        for answer in [new, old] {
            assert_eq!(count(&answer, "observations"), 1, "{answer}");
            assert_eq!(answer["observations"][0]["trust"], trust, "{answer}");
        }
    }
}

/// Warden: an importer gives what a transcript says an ID of agent memory, also
/// when it has the kind of a check. `failure_history` still shows a command
/// that failed, and no claim can cite it as verification.
#[test]
fn what_an_agent_ran_fails_but_verifies_nothing() {
    let kinds = [
        NodeKind::Verification,
        NodeKind::TestRun,
        NodeKind::CommandRun,
        NodeKind::CIStatus,
        NodeKind::BenchmarkRun,
        NodeKind::CoverageReport,
        NodeKind::ProofResult,
    ];
    for kind in kinds {
        let mut demo = Demo::new();
        let hello = demo.id(NodeKind::Symbol, "hello");
        let ran = |id: String, code: i64| {
            let summary = format!("{} exit={code}", kind.as_str());
            let mut record = GraphRecord::node(id, kind, None, None, None, summary);
            if let GraphRecord::Node {
                observed_at,
                executed_at,
                exit_code,
                evidence_links,
                ..
            } = &mut record
            {
                *observed_at = Some("2026-12-07T10:00:00Z".into());
                *executed_at = Some("2026-12-07T10:00:00Z".into());
                *exit_code = Some(code);
                *evidence_links = Some(vec![link("FAILED_ON", &hello)]);
            }
            record
        };
        let said = agent_memory_stable_id(&["node", "ran"]);
        let checked = verification_stable_id(&["node", "checked"]);
        demo.add(vec![ran(said.clone(), 101)]);
        let answer = demo.same(Tool::Failures, "hello");
        assert_eq!(count(&answer, "runtime_failures"), 1, "{kind:?}: {answer}");
        assert_eq!(answer["runtime_failures"][0]["exit_code"], 101, "{answer}");

        demo.add(vec![ran(checked.clone(), 0)]);
        for (check, ok) in [(&said, false), (&checked, true)] {
            let evidence = [(&*hello, "codegraph"), (&**check, "verification")];
            let evidence = evidence.map(|(id, domain)| Evidence {
                id,
                domain,
                commit: None,
            });
            let claim = Observation {
                author: Author {
                    agent: "vesper",
                    session: "chat-42",
                    source: "run:4bf9",
                    ..Author::default()
                },
                text: "hello is correct",
                confidence: Some(1.0),
                evidence: &evidence,
            };
            let answer = record_observation(&demo.store, &claim).unwrap();
            assert_eq!(answer["ok"] == true, ok, "{kind:?}: {answer}");
            let refused = if ok { "" } else { "invalid_field" };
            assert_eq!(code(&answer), refused, "{kind:?}");
        }
    }
}
