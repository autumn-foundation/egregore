use super::*;
use serde_json::{Value, json};

const REVISION: &str = "0c039b0e5a1f4b8f0d6a2c9e7b1d3f5a8c0e2d4b";
const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

fn line() -> Value {
    json!({
        "format": "span-rollup/1",
        "service": "littleguy",
        "revision": REVISION,
        "name": "execute_tool {name}",
        "code": {"path": "crates/littleguy/src/tools/run.rs", "line": 88},
        "hour": "2026-12-13T22:00:00Z",
        "count": 41,
        "errors": 3,
        "error_kinds": ["timeout"],
        "p50_us": 1200,
        "p95_us": 48000,
        "max_us": 91000,
        "histogram": {"base_us": 1, "counts": [[0, 2], [10, 28], [16, 8], [17, 3]]},
        "exemplars": [TRACE],
        "agents": ["scout", "vesper"],
    })
}

fn batch(lines: &[Value]) -> String {
    lines.iter().fold(String::new(), |mut text, line| {
        text.push_str(&line.to_string());
        text.push('\n');
        text
    })
}

fn with(field: &str, value: Value) -> Value {
    let mut out = line();
    out[field] = value;
    out
}

fn refused(value: Value) -> FeedLineError {
    import_span_rollups(&batch(&[value]), "repo").unwrap_err()
}

#[test]
fn a_line_becomes_a_signature_a_bucket_and_its_edge() {
    let graph = import_span_rollups(&batch(&[line()]), "codegraph:v1:repo").unwrap();
    let records = graph.records();
    assert_eq!(records.len(), 3);
    let signature = records[0].log_payload().unwrap();
    let LogPayload::SpanSignature(signature) = signature else {
        panic!("{signature:?}");
    };
    assert_eq!(signature.repository_id, "codegraph:v1:repo");
    assert_eq!(signature.revision.as_deref(), Some(REVISION));
    assert_eq!(
        signature.code,
        Some(SpanCode::Line {
            path: String::from("crates/littleguy/src/tools/run.rs"),
            line: 88
        })
    );
    let LogPayload::SpanBucket(bucket) = records[1].log_payload().unwrap() else {
        panic!("not a bucket");
    };
    assert_eq!(bucket.signature_id, records[0].id());
    assert_eq!(bucket.count, 41);
    assert_eq!(bucket.histogram, [(0, 2), (10, 28), (16, 8), (17, 3)]);
    assert_eq!(bucket.agents, ["scout", "vesper"]);
    let GraphRecord::Edge {
        label,
        source,
        target,
        ..
    } = &records[2]
    else {
        panic!("not an edge");
    };
    assert_eq!(*label, EdgeLabel::Aggregates);
    assert_eq!(source, records[1].id());
    assert_eq!(target, records[0].id());
    assert!(records.iter().all(|r| r.id().starts_with("log:v3:")));
}

#[test]
fn a_batch_sent_twice_writes_the_same_records() {
    let once = import_span_rollups(&batch(&[line()]), "repo").unwrap();
    let again = import_span_rollups(&batch(&[line()]), "repo").unwrap();
    assert_eq!(once.to_jsonl().unwrap(), again.to_jsonl().unwrap());
}

#[test]
fn two_hours_of_one_signature_share_it_and_a_new_revision_does_not() {
    let later = with("hour", json!("2026-12-13T23:00:00Z"));
    let graph = import_span_rollups(&batch(&[line(), later]), "repo").unwrap();
    let signatures = graph
        .records()
        .iter()
        .filter(|r| r.node_kind_ref() == Some(NodeKind::SpanSignature))
        .count();
    assert_eq!(signatures, 1);
    let other = with("revision", json!("1".repeat(40)));
    let graph = import_span_rollups(&batch(&[line(), other]), "repo").unwrap();
    let signatures = graph
        .records()
        .iter()
        .filter(|r| r.node_kind_ref() == Some(NodeKind::SpanSignature))
        .count();
    assert_eq!(signatures, 2);
}

#[test]
fn a_repository_changes_the_ids() {
    let one = import_span_rollups(&batch(&[line()]), "a").unwrap();
    let two = import_span_rollups(&batch(&[line()]), "").unwrap();
    assert_ne!(one.records()[0].id(), two.records()[0].id());
}

#[test]
fn a_function_alone_and_no_code_are_locations_too() {
    let function = with("code", json!({"function": "lg::tools::run"}));
    let none = {
        let mut value = line();
        value.as_object_mut().unwrap().remove("code");
        value
    };
    let graph = import_span_rollups(&batch(&[function, none]), "").unwrap();
    assert_eq!(graph.records().len(), 6);
}

#[test]
fn each_broken_rule_names_its_field() {
    let cases = [
        (with("format", json!("span-rollup/2")), "format"),
        (with("service", json!("Little Guy")), "service"),
        (with("revision", json!("0c039b0")), "revision"),
        (with("name", json!("")), "name"),
        (
            with("code", json!({"path": "../etc/passwd", "line": 1})),
            "code.path",
        ),
        (
            with("code", json!({"path": "/abs.rs", "line": 1})),
            "code.path",
        ),
        (
            with("code", json!({"path": "C:/Users/bob/a.rs", "line": 1})),
            "code.path",
        ),
        (
            with("code", json!({"path": "~bob/a.rs", "line": 1})),
            "code.path",
        ),
        (
            with("code", json!({"path": "a.rs", "line": 0})),
            "code.line",
        ),
        (with("code", json!({"path": "a.rs"})), "code"),
        (
            with("code", json!({"path": "a.rs", "line": 1, "function": "f"})),
            "code",
        ),
        (with("hour", json!("2026-12-13T22:30:00Z")), "hour"),
        (with("hour", json!("2026-12-13T22:00:00+01:00")), "hour"),
        (with("hour", json!("2026-12-13T22:00:00+00:00")), "hour"),
        (with("hour", json!("2026-12-13T22:00:00.000Z")), "hour"),
        (with("hour", json!("2026-12-13t22:00:00z")), "hour"),
        (with("count", json!(0)), "count"),
        (with("errors", json!(42)), "errors"),
        (with("error_kinds", json!(["Bad Kind"])), "error_kinds"),
        (with("p50_us", json!(50_000)), "p50_us"),
        (with("exemplars", json!(["short"])), "exemplars"),
        (with("agents", json!(["vesper", "scout"])), "agents"),
        (with("prompt", json!("secret")), "prompt"),
    ];
    for (value, field) in cases {
        let error = refused(value);
        assert_eq!(error.field, field, "{error}");
        assert_eq!(error.line, 1);
    }
}

#[test]
fn the_histogram_must_add_up_and_stay_in_range() {
    let cases = [
        json!({"base_us": 2, "counts": [[0, 41]]}),
        json!({"base_us": 1, "counts": [[0, 40]]}),
        json!({"base_us": 1, "counts": [[41, 41]]}),
        json!({"base_us": 1, "counts": [[3, 20], [2, 21]]}),
        json!({"base_us": 1, "counts": [[3, 20], [3, 21]]}),
        json!({"base_us": 1, "counts": [[3, 41], [4, 0]]}),
        json!({"base_us": 1, "counts": []}),
    ];
    for histogram in cases {
        let error = refused(with("histogram", histogram.clone()));
        assert!(error.field.starts_with("histogram"), "{histogram}: {error}");
    }
    // Index 0 holds every span under 2 us, zero included.
    let fast = with("histogram", json!({"base_us": 1, "counts": [[0, 41]]}));
    let fast = {
        let mut value = fast;
        value["p50_us"] = json!(0);
        value["p95_us"] = json!(0);
        value["max_us"] = json!(1);
        value
    };
    assert!(import_span_rollups(&batch(&[fast]), "").is_ok());
}

#[test]
fn a_signature_hour_twice_in_one_batch_fails_the_batch() {
    let error = import_span_rollups(&batch(&[line(), line()]), "").unwrap_err();
    assert_eq!((error.line, error.field.as_str()), (2, "hour"));
}

#[test]
fn a_bad_second_line_writes_nothing() {
    let error = import_span_rollups(&batch(&[line(), with("count", json!(0))]), "").unwrap_err();
    assert_eq!(error.line, 2);
}

#[test]
fn the_records_pass_validation() {
    let graph = import_span_rollups(&batch(&[line()]), "").unwrap();
    let report = crate::validate::validate_records(graph.records());
    assert_eq!(report.diagnostics, Vec::new(), "{report:?}");
}
