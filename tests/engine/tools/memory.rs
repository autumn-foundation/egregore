//! What an agent records, and what the tools then say about it.

use std::fs;

use aletheia_egregore::engine::extract::{Extractor, Repository, feeds};
use aletheia_egregore::engine::store::{
    EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Store, ValidTime, Value as Stored,
};
use aletheia_egregore::engine::tools::{
    Author, BrowseQuery, Decision, Evidence, Failure, Observation, browse_nodes, record_decision,
    record_failure, record_observation,
};
use aletheia_egregore::ir::{NodeKind, ProducerKind};
use serde_json::{Value, json};

const TASKS: &str = r#"{"kind":"header","schema_version":1,"project_slug":"demo","created_at":"2026-09-16T05:30:00Z"}
{"kind":"task","local_id":"fix","title":"Fix the loop","body":"It never ends.","status":"open","priority":"high","assignees":[],"labels":[],"created_at":"2026-09-16T05:30:00Z","updated_at":"2026-09-16T05:30:00Z"}"#;

struct Demo {
    dir: tempfile::TempDir,
    store: Store,
    _data: tempfile::TempDir,
}

impl Demo {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let demo = Self {
            dir: tempfile::tempdir().unwrap(),
            store: Store::open(data.path()).unwrap(),
            _data: data,
        };
        demo.scan("pub fn hello() {}\npub fn bye() {}\n", 10);
        feeds::project(&demo.store, TASKS).unwrap();
        demo
    }

    fn scan(&self, code: &str, seconds: i64) {
        fs::write(self.dir.path().join("lib.rs"), code).unwrap();
        Extractor::new(&self.store, Repository::of(self.dir.path(), Some("demo")))
            .scan(self.dir.path(), ValidTime::from_seconds(seconds))
            .unwrap();
    }

    fn one(&self, label: NodeLabel, property: &'static str, value: &str) -> NodeRef {
        let mut found = self
            .store
            .with(label, property, &Stored::from(value))
            .unwrap();
        assert_eq!(found.len(), 1, "{value}: {found:?}");
        found.remove(0)
    }

    fn hello(&self) -> String {
        id(&self.one(NodeLabel::Symbol, "short_name", "hello"))
    }

    fn node(&self, answer: &Value) -> NodeRef {
        let id = answer["record_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"));
        aletheia_egregore::engine::extract::find(&self.store, id)
            .unwrap()
            .unwrap()
    }
}

fn id(node: &NodeRef) -> String {
    format!("{}:{}", node.label.name(), node.key)
}

const AUTHOR: Author<'_> = Author {
    agent: "vesper",
    kind: "littleguy",
    session: "chat-42",
    observed_at: "2026-12-07T10:00:00Z",
    source: "run:4bf9",
};

const fn about(id: &str) -> [Evidence<'_>; 1] {
    [Evidence {
        id,
        domain: "codegraph",
        commit: None,
    }]
}

fn error(answer: &Value) -> (&str, &str) {
    let part = |name: &str| answer["error"][name].as_str().unwrap_or_default();
    (part("code"), part("field"))
}

#[test]
fn an_observation_is_a_claim_about_code() {
    let demo = Demo::new();
    let hello = demo.hello();
    let evidence = about(&hello);
    // In parts, so that no scan of this repository takes it for a real one.
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let words = format!("It greets nobody. The key is {secret}");
    let claim = Observation {
        author: AUTHOR,
        text: &words,
        confidence: Some(0.9),
        evidence: &evidence,
    };
    let answer = record_observation(&demo.store, &claim).unwrap();
    assert_eq!(answer["ok"], json!(true), "{answer}");
    let node = demo.node(&answer);
    assert_eq!(node.label, NodeLabel::Observation);
    let said = demo
        .store
        .get(&node)
        .unwrap()
        .and_then(Found::live)
        .unwrap();
    assert_eq!(said.properties.get("author"), Some(&"vesper".into()));
    assert_eq!(said.properties.get("session"), Some(&"chat-42".into()));
    let Some(Stored::Text(text)) = said.properties.get("text") else {
        panic!("no text");
    };
    assert!(
        text.contains("REDACTED") && !text.contains(&secret),
        "{text}"
    );
    let code = aletheia_egregore::engine::extract::find(&demo.store, &hello)
        .unwrap()
        .unwrap();
    let edge = EdgeRef::new(node.clone(), EdgeLabel::About, code);
    let edge = demo.store.edge(&edge).unwrap().unwrap();
    assert_eq!(edge.get("relation"), Some(&"OBSERVES".into()));
    assert_eq!(edge.get("confidence"), Some(&"0.9".into()));

    // The same claim again, also with the record ID of `eg`, is the same node.
    let key = hello.strip_prefix("Symbol:").unwrap();
    let old = format!("codegraph:v12:{key}{}", "0".repeat(32));
    let evidence = about(&old);
    let again = Observation {
        evidence: &evidence,
        ..claim
    };
    assert_eq!(record_observation(&demo.store, &again).unwrap(), answer);
    assert_eq!(demo.store.history(&node).unwrap().len(), 1);

    // It stays when the code goes.
    demo.scan("pub fn bye() {}\n", 20);
    assert_eq!(demo.node(&answer), node);
}

#[test]
fn a_claim_names_what_is_there() {
    let demo = Demo::new();
    let hello = demo.hello();
    let evidence = about(&hello);
    let good = Observation {
        author: AUTHOR,
        text: "It greets.",
        confidence: Some(1.0),
        evidence: &evidence,
    };
    let nodes = demo.store.totals().nodes;
    let ask = |claim: Observation<'_>| record_observation(&demo.store, &claim).unwrap();
    let missing = "missing_field";
    assert_eq!(
        error(&ask(Observation { text: " ", ..good })),
        (missing, "text")
    );
    assert_eq!(
        error(&ask(Observation {
            evidence: &[],
            ..good
        })),
        (missing, "evidence")
    );
    assert_eq!(
        error(&ask(Observation {
            confidence: None,
            ..good
        })),
        (missing, "confidence")
    );
    let nobody = Author {
        agent: "",
        ..AUTHOR
    };
    assert_eq!(
        error(&ask(Observation {
            author: nobody,
            ..good
        })),
        (missing, "agent_id")
    );
    let answer = ask(Observation {
        confidence: Some(2.0),
        ..good
    });
    assert_eq!(error(&answer), ("invalid_field", "confidence"));
    assert_eq!(answer["error"]["expected"], json!("a number in [0.0, 1.0]"));

    let unknown = about("Symbol:0123");
    let answer = ask(Observation {
        evidence: &unknown,
        ..good
    });
    assert_eq!(error(&answer).0, "write_rejected");
    let detail = answer["error"]["detail"].as_str().unwrap();
    assert!(detail.contains("Symbol:0123"), "{detail}");
    // A task is not code, and a claim is no evidence.
    let task = id(&demo.one(NodeLabel::Task, "status", "open"));
    let task = about(&task);
    let answer = ask(Observation {
        evidence: &task,
        ..good
    });
    assert_eq!(
        error(&answer),
        ("invalid_field", "evidence.target_record_id")
    );
    let other = [Evidence {
        domain: "agent_memory",
        ..evidence[0]
    }];
    let answer = ask(Observation {
        evidence: &other,
        ..good
    });
    assert_eq!(error(&answer), ("invalid_field", "evidence.target_domain"));
    let commit = [Evidence {
        commit: Some("abcdef"),
        ..evidence[0]
    }];
    let answer = ask(Observation {
        evidence: &commit,
        ..good
    });
    assert_eq!(error(&answer).0, "write_rejected");
    assert_eq!(demo.store.totals().nodes, nodes);
}

#[test]
fn a_decision_says_why_and_for_what() {
    let demo = Demo::new();
    let hello = demo.hello();
    let evidence = about(&hello);
    let claim = Decision {
        author: AUTHOR,
        text: "Keep hello: it is short",
        rationale: "Callers use it.",
        scope: "crate: demo",
        confidence: Some(0.5),
        evidence: &evidence,
    };
    let answer = record_decision(&demo.store, &claim).unwrap();
    let node = demo.node(&answer);
    assert_eq!(node.label, NodeLabel::Decision);
    let said = demo
        .store
        .get(&node)
        .unwrap()
        .and_then(Found::live)
        .unwrap();
    let names = ["text", "rationale", "scope", "confidence"];
    assert_eq!(
        names.map(|name| said.properties.get(name).cloned()),
        [claim.text, claim.rationale, claim.scope, "0.5"].map(|text| Some(text.into()))
    );
    let empty = Decision { scope: "", ..claim };
    let answer = record_decision(&demo.store, &empty).unwrap();
    assert_eq!(error(&answer), ("missing_field", "scope"));
}

#[test]
fn a_failure_is_on_code_and_for_a_task() {
    let demo = Demo::new();
    let hello = demo.hello();
    let task = demo.one(NodeLabel::Task, "status", "open");
    let task_id = id(&task);
    let claim = Failure {
        author: AUTHOR,
        kind: "command_failure",
        text: "the build stopped",
        exit_code: Some(101),
        failed_on: &[&hello],
        tasks: &[&task_id],
    };
    let answer = record_failure(&demo.store, &claim).unwrap();
    let node = demo.node(&answer);
    assert_eq!(node.label, NodeLabel::Failure);
    let said = demo
        .store
        .get(&node)
        .unwrap()
        .and_then(Found::live)
        .unwrap();
    assert_eq!(said.properties.get("exit_code"), Some(&Stored::from(101)));
    assert_eq!(said.properties.get("kind"), Some(&"command_failure".into()));
    let edge = EdgeRef::new(node, EdgeLabel::About, task);
    let edge = demo.store.edge(&edge).unwrap().unwrap();
    assert_eq!(edge.get("relation"), Some(&"REFERENCES_TASK".into()));

    let ask = |claim: Failure<'_>| record_failure(&demo.store, &claim).unwrap();
    let nothing = Failure {
        failed_on: &[],
        tasks: &[],
        ..claim
    };
    assert_eq!(error(&ask(nothing)), ("missing_field", "failed_on"));
    let swapped = Failure {
        failed_on: &[&task_id],
        ..claim
    };
    assert_eq!(error(&ask(swapped)), ("invalid_field", "failed_on"));
    let kind = Failure {
        kind: "bad",
        ..claim
    };
    assert_eq!(error(&ask(kind)), ("invalid_field", "failure_kind"));
}

/// An audit can tell a claim of a tool from one of `eg write` (issue 908).
#[test]
fn a_claim_of_a_tool_says_that_it_came_over_mcp() {
    let demo = Demo::new();
    let hello = demo.hello();
    let evidence = about(&hello);
    let observation = Observation {
        author: AUTHOR,
        text: "hello is hot",
        confidence: Some(0.9),
        evidence: &evidence,
    };
    let decision = Decision {
        author: AUTHOR,
        text: "Keep hello",
        rationale: "Callers use it.",
        scope: "crate: demo",
        confidence: Some(0.5),
        evidence: &evidence,
    };
    let failure = Failure {
        author: AUTHOR,
        kind: "assumption_rejected",
        text: "hello is not pure",
        failed_on: &[&hello],
        ..Failure::default()
    };
    for answer in [
        record_observation(&demo.store, &observation).unwrap(),
        record_decision(&demo.store, &decision).unwrap(),
        record_failure(&demo.store, &failure).unwrap(),
    ] {
        assert_eq!(answer["ok"], json!(true), "{answer}");
    }

    let kept = aletheia_egregore::engine::records::reports(&demo.store).unwrap();
    for kind in [
        NodeKind::Observation,
        NodeKind::Decision,
        NodeKind::Failure,
        NodeKind::AgentSession,
    ] {
        let mut of_kind = kept
            .records
            .iter()
            .filter(|record| record.node_kind_ref() == Some(kind))
            .peekable();
        assert!(of_kind.peek().is_some(), "no {kind:?}");
        for record in of_kind {
            let producer = record.producer().unwrap();
            assert_eq!(producer.producer_kind, ProducerKind::ObservationWriter);
            assert_eq!(
                json!(producer.producer_components),
                json!({ "transport": "mcp" }),
                "{kind:?}"
            );
        }
    }
}

#[test]
fn browse_finds_a_task_by_its_title() {
    let demo = Demo::new();
    let query = BrowseQuery {
        text: Some("fix the LOOP"),
        ..BrowseQuery::default()
    };
    let answer = browse_nodes(&demo.store, &query).unwrap();
    assert_eq!(answer["total"], 1, "{answer}");
    assert_eq!(answer["nodes"][0]["kind"], "Task");
    assert_eq!(answer["nodes"][0]["name"], "Fix the loop");
}
