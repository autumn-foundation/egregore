use serde_json::{Value, json};

use super::*;
use crate::{
    GraphRecord,
    adapters::{InspectStoreReport, ingest_records},
};

const AT: &str = "2026-12-24T09:00:00Z";

const EDGE: &str = r#"{"record_type":"edge","id":"codegraph:v12:e","schema_version":12,"label":"CALLS","source":"codegraph:v12:a","target":"codegraph:v12:b","resolution":"ambiguous","summary":"a calls b"}"#;

fn node(id: &str) -> GraphRecord {
    let line = json!({
        "record_type": "node",
        "id": id,
        "kind": "Symbol",
        "schema_version": 12,
        "repo_relative_path": "src/lib.rs",
        "name": "caf\u{e9} \"quoted\"",
        "summary": "a symbol\nof two lines",
    });
    serde_json::from_value(line).expect("a node parses")
}

fn body_of(packed: &PackedRecords) -> Vec<u8> {
    let envelope = packed.envelope(AT).expect("an envelope");
    let mut body = Vec::new();
    envelope.write_to(&mut body).expect("writes");
    assert_eq!(
        envelope.len(),
        u64::try_from(body.len()).expect("fits"),
        "Content-Length names the bytes that follow"
    );
    body
}

/// The envelope that the daemon built as one JSON tree before.
fn as_a_tree(report: &InspectStoreReport) -> Value {
    json!({
        "ok": true,
        "request_id": null,
        "result": {
            "records": report.records,
            "unknown_schema_versions": report.unknown_schema_versions,
            "snapshot_timestamp": AT,
        },
    })
}

#[test]
fn the_answer_is_the_one_a_json_tree_gave() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut sink = EmbeddedAletheiaSink::open(dir.path()).expect("opens");
    let records = vec![
        node("codegraph:v12:a"),
        node("codegraph:v12:b"),
        serde_json::from_str(EDGE).expect("an edge parses"),
    ];
    assert!(ingest_records(&records, &mut sink).is_success());

    let packed = PackedRecords::read(&sink).expect("reads");
    let body: Value = serde_json::from_slice(&body_of(&packed)).expect("JSON");
    let report = sink.inspect_current_records().expect("reads");
    assert_eq!(report.records.len(), 3);
    assert_eq!(body, as_a_tree(&report));
}

#[test]
fn an_empty_store_answers_an_empty_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sink = EmbeddedAletheiaSink::open(dir.path()).expect("opens");
    let packed = PackedRecords::read(&sink).expect("reads");
    let body: Value = serde_json::from_slice(&body_of(&packed)).expect("JSON");
    assert_eq!(body, as_a_tree(&InspectStoreReport::default()));
}
