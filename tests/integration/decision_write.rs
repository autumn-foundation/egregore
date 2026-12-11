//! Tests for live-authored `Decision` records (ADR 0008): the
//! `eg write decision` CLI, the shared builder, and the MCP
//! `record_decision` / `record_failure` argument builders.

#![allow(missing_docs)]

use std::fs;
use std::path::Path;

use aletheia_egregore::evidence::{
    DecisionRequest, EvidenceProvenance, ObservationRequest, build_decision_records,
    build_observation_records,
};
use aletheia_egregore::ir::{Domain, EdgeLabel, EvidenceLink, GraphRecord, NodeKind};
use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

const SYMBOL_TARGET: &str =
    "codegraph:v9:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn provenance() -> EvidenceProvenance {
    EvidenceProvenance {
        agent_id: "agent-dec-001".to_owned(),
        agent_kind: "other".to_owned(),
        session_id: "session-dec-001".to_owned(),
        observed_at: "2026-12-07T10:00:00Z".to_owned(),
        source_handle: Some("src/lib.rs:sha256:abc123".to_owned()),
    }
}

fn link() -> EvidenceLink {
    EvidenceLink {
        target_record_id: Some(SYMBOL_TARGET.to_owned()),
        target_domain: Domain::CodeGraph.as_str().to_owned(),
        relation: EdgeLabel::Observes.as_str().to_owned(),
        confidence: "0.9".to_owned(),
        as_of_commit: None,
        target_repo_relative_path: None,
        target_span: None,
        target_git_commit: None,
    }
}

fn request() -> DecisionRequest {
    DecisionRequest {
        provenance: provenance(),
        decision_text: "Keep the parser single pass".to_owned(),
        rationale_summary: "A second pass doubles the scan time on large repos".to_owned(),
        scope: "src/parser".to_owned(),
        confidence: 0.9,
        evidence_links: vec![link()],
    }
}

fn node_of(records: &[GraphRecord], wanted: NodeKind) -> Option<&GraphRecord> {
    records
        .iter()
        .find(|r| matches!(r, GraphRecord::Node { kind, .. } if *kind == wanted))
}

#[test]
fn builder_emits_one_decision_node_and_no_observation() {
    let outcome = build_decision_records(&request()).expect("valid decision");
    let Some(GraphRecord::Node {
        id,
        decision_text,
        rationale_summary,
        ..
    }) = node_of(&outcome.records, NodeKind::Decision)
    else {
        panic!("a Decision node must be present");
    };
    assert_eq!(id, &outcome.record_id, "record_id names the decision");
    assert!(id.starts_with("agent_memory:v1:"), "{id}");
    assert_eq!(
        decision_text.as_deref(),
        Some("Keep the parser single pass")
    );
    assert!(rationale_summary.is_some());
    assert!(
        node_of(&outcome.records, NodeKind::Observation).is_none(),
        "the observation node is rewritten, never written alongside"
    );
    let authored = outcome.records.iter().any(|r| {
        matches!(r, GraphRecord::Edge { label, source, .. }
            if *label == EdgeLabel::AuthoredBy && source == &outcome.record_id)
    });
    assert!(authored, "the decision carries its AUTHORED_BY edge");
}

#[test]
fn builder_rejects_each_missing_decision_field() {
    for (field, req) in [
        (
            "decision_text",
            DecisionRequest {
                decision_text: " ".to_owned(),
                ..request()
            },
        ),
        (
            "rationale_summary",
            DecisionRequest {
                rationale_summary: String::new(),
                ..request()
            },
        ),
        (
            "scope",
            DecisionRequest {
                scope: String::new(),
                ..request()
            },
        ),
    ] {
        let err = build_decision_records(&req).expect_err("must be rejected");
        assert_eq!(err.field, field);
        assert!(!err.to_string().contains("single pass"), "no text echo");
    }
}

#[test]
fn builder_rejects_a_decision_without_evidence() {
    let req = DecisionRequest {
        evidence_links: vec![],
        ..request()
    };
    assert!(build_decision_records(&req).is_err());
}

#[test]
fn decision_ids_are_stable_and_distinct_from_observations() {
    let a = build_decision_records(&request()).expect("valid");
    let b = build_decision_records(&request()).expect("valid");
    assert_eq!(a.record_id, b.record_id, "same inputs, same id");
    let other_scope = build_decision_records(&DecisionRequest {
        scope: "src/lexer".to_owned(),
        ..request()
    })
    .expect("valid");
    assert_ne!(a.record_id, other_scope.record_id, "scope is identity");
    let observation = build_observation_records(&ObservationRequest {
        provenance: provenance(),
        text: "Keep the parser single pass".to_owned(),
        confidence: 0.9,
        evidence_links: vec![link()],
        supersession: None,
    })
    .expect("valid observation");
    assert_ne!(a.record_id, observation.record_id);
}

/// The MCP argument builders exist only with the embedded store.
#[cfg(feature = "embedded-aletheiadb")]
mod mcp_args {
    use super::{NodeKind, SYMBOL_TARGET, node_of};
    use aletheia_egregore::ir::GraphRecord;
    use aletheia_egregore::mcp::{
        RecordDecisionArgs, RecordFailureArgs, record_decision_outcome_from_args,
        record_failure_outcome_from_args,
    };
    use serde_json::{Value, json};

    fn decision_args(extra: &Value) -> RecordDecisionArgs {
        let mut base = json!({
            "agent_id": "vesper",
            "session_id": "run-42",
            "observed_at": "2026-12-07T10:00:00Z",
            "source_handle": "src/lib.rs:sha256:abc",
            "decision_text": "Keep the parser single pass",
            "rationale_summary": "Scan time",
            "scope": "src/parser",
            "confidence": 0.8,
            "evidence": [{ "target_record_id": SYMBOL_TARGET, "target_domain": "codegraph" }]
        });
        if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
        }
        serde_json::from_value(base).expect("args deserialize")
    }

    fn transport_of(records: &[GraphRecord]) -> Vec<Option<String>> {
        records
            .iter()
            .map(|r| match r {
                GraphRecord::Node { producer, .. }
                | GraphRecord::Edge { producer, .. }
                | GraphRecord::Tombstone { producer, .. } => producer
                    .as_ref()
                    .and_then(|p| p.producer_components.get("transport").cloned()),
            })
            .collect()
    }

    #[test]
    fn mcp_decision_args_build_a_decision_stamped_mcp() {
        let outcome = record_decision_outcome_from_args(&decision_args(&json!({}))).expect("valid");
        assert!(node_of(&outcome.records, NodeKind::Decision).is_some());
        assert!(
            transport_of(&outcome.records)
                .iter()
                .all(|t| t.as_deref() == Some("mcp")),
            "every record carries the MCP producer"
        );
    }

    #[test]
    fn mcp_decision_args_name_the_missing_field() {
        for (field, patch) in [
            ("confidence", json!({ "confidence": null })),
            ("evidence", json!({ "evidence": [] })),
            ("scope", json!({ "scope": "" })),
            ("decision_text", json!({ "decision_text": null })),
            ("agent_id", json!({ "agent_id": "" })),
        ] {
            let err = record_decision_outcome_from_args(&decision_args(&patch))
                .expect_err("must be rejected");
            assert_eq!(err.field, field, "{patch}");
        }
    }

    #[test]
    fn mcp_failure_args_build_a_failure_stamped_mcp() {
        let args: RecordFailureArgs = serde_json::from_value(json!({
            "agent_id": "vesper",
            "session_id": "run-42",
            "observed_at": "2026-12-07T10:00:00Z",
            "source_handle": "ci/log.txt",
            "failure_kind": "command_failure",
            "text": "cargo test failed",
            "exit_code": 101,
            "failed_on": [SYMBOL_TARGET]
        }))
        .expect("args deserialize");
        let outcome = record_failure_outcome_from_args(&args).expect("valid");
        assert!(node_of(&outcome.records, NodeKind::Failure).is_some());
        assert!(
            transport_of(&outcome.records)
                .iter()
                .all(|t| t.as_deref() == Some("mcp"))
        );
        let missing: RecordFailureArgs = serde_json::from_value(json!({
            "agent_id": "vesper",
            "session_id": "run-42",
            "source_handle": "ci/log.txt",
            "text": "cargo test failed",
            "failed_on": [SYMBOL_TARGET]
        }))
        .expect("args deserialize");
        let err = record_failure_outcome_from_args(&missing).expect_err("no failure_kind");
        assert_eq!(err.field, "failure_kind");
    }
}

fn eg() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

fn write_decision(out: &Path, decision: &str) -> assert_cmd::assert::Assert {
    eg().args([
        "write",
        "decision",
        "--agent-id",
        "a1",
        "--session-id",
        "s1",
        "--observed-at",
        "2026-12-07T10:00:00Z",
        "--source-handle",
        "src/lib.rs:sha256:abc",
        "--decision",
        decision,
        "--rationale",
        "Scan time doubles",
        "--scope",
        "src/parser",
        "--evidence-target",
        SYMBOL_TARGET,
        "--out",
    ])
    .arg(out)
    .assert()
}

#[test]
fn cli_write_decision_writes_a_typed_decision() {
    let temp = tempfile::tempdir().expect("temp dir");
    let out = temp.path().join("decision.jsonl");
    write_decision(&out, "Keep the parser single pass")
        .success()
        .stdout(predicate::str::contains(r#""ok":true"#));
    let jsonl = fs::read_to_string(&out).expect("out exists");
    let line = jsonl
        .lines()
        .find(|l| l.contains(r#""kind":"Decision""#))
        .expect("a Decision line");
    let v: Value = serde_json::from_str(line).expect("json");
    assert_eq!(v["decision_text"], "Keep the parser single pass");
    assert_eq!(v["rationale_summary"], "Scan time doubles");
    assert!(!jsonl.contains(r#""kind":"Observation""#));
}

#[test]
fn cli_write_decision_is_byte_identical_on_rerun() {
    let temp = tempfile::tempdir().expect("temp dir");
    let first = temp.path().join("a.jsonl");
    let second = temp.path().join("b.jsonl");
    write_decision(&first, "Keep the parser single pass").success();
    write_decision(&second, "Keep the parser single pass").success();
    // `producer_started_at` is the process start, to the second. Two runs
    // can straddle a second boundary, so the check masks that one field
    // (same convention as `supersede_write::mask_started_at`).
    assert_eq!(
        mask_started_at(&fs::read_to_string(&first).expect("first")),
        mask_started_at(&fs::read_to_string(&second).expect("second")),
        "identical re-runs must be byte-identical apart from the process start"
    );
}

/// Replaces each `producer_started_at` value with a fixed marker.
fn mask_started_at(batch: &str) -> String {
    const KEY: &str = "\"producer_started_at\":\"";
    let mut out = String::with_capacity(batch.len());
    let mut rest = batch;
    while let Some(start) = rest.find(KEY) {
        let value_start = start + KEY.len();
        out.push_str(&rest[..value_start]);
        out.push_str("<start>");
        let value_end = rest[value_start..]
            .find('"')
            .map_or(rest.len(), |end| value_start + end);
        rest = &rest[value_end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn cli_write_decision_without_a_decision_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir");
    let out = temp.path().join("decision.jsonl");
    write_decision(&out, "")
        .failure()
        .stderr(predicate::str::contains(r#""field":"decision_text""#));
    assert!(!out.exists(), "a rejected write creates no file");
}
