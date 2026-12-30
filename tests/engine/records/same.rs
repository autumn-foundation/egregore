//! Compares the records of a store with those of a scan.
//!
//! The differences that `docs/schema/lanes.md` lists are in [`said`] and
//! [`differences`], and nowhere else.

use std::collections::BTreeMap;

use aletheia_egregore::ir::GraphRecord;
use aletheia_egregore::redaction::redact_code_graph_nodes;
use serde_json::Value;

type Records = BTreeMap<String, Value>;

/// What a record says, less what differs in every record.
fn said(record: &GraphRecord) -> (String, Value) {
    let mut value = serde_json::to_value(record).unwrap();
    let fields = value.as_object_mut().unwrap();
    // The store does not keep who wrote a record. It says from when the code
    // is as it is, and a scan says when it ran.
    for name in ["producer", "valid_time", "valid_time_source"] {
        fields.remove(name);
    }
    if fields["record_type"] == "edge" {
        // The words of an edge are made again.
        fields.remove("summary");
    }
    match fields.get("kind").and_then(Value::as_str) {
        Some("Repository") => {
            fields["source_snapshot"]
                .as_object_mut()
                .unwrap()
                .remove("scanned_at");
        }
        Some("File") => {
            // The store has the source of each symbol, not of the file.
            let summary = fields["summary"].as_str().unwrap();
            let first = summary.split('\n').next().unwrap().to_owned();
            fields["summary"] = first.into();
        }
        _ => {}
    }
    (record.id().to_owned(), value)
}

fn all(records: &[GraphRecord]) -> Records {
    // `eg scan` can hide a part of a name in the words of a record, but not in
    // its `name`. The store makes these words again from the name.
    let mut records = records.to_vec();
    redact_code_graph_nodes(&mut records);
    records.iter().map(said).collect()
}

/// Whether two records differ only as `docs/schema/lanes.md` says.
fn agree(scan: &Value, read: &Value) -> bool {
    let mut scan = scan.clone();
    let first = |record: &Value| record["span"]["start_byte"].as_u64();
    // A module of a file that only tests use is a test.
    if scan["kind"] == "Module" && read["role"] == "test" {
        scan["role"] = "test".into();
    }
    // The place of an unknown name is where the file has it first.
    if scan["kind"] == "Diagnostic" && first(read) < first(&scan) {
        scan["span"] = read["span"].clone();
    }
    scan == *read
}

/// Whether a scan alone has a record: what the run itself found.
fn only_a_scan_has(record: &Value) -> bool {
    let is = |field: &str, value: &str| record[field] == value;
    is("kind", "ScanCoverage") || is("name", "redaction_evidence") || is("name", "syntax_error")
}

/// A record with the names of what an edge joins.
fn shown(records: &Records, record: &Value) -> String {
    let name = |end: &str| {
        let node = record[end].as_str().and_then(|id| records.get(id));
        node.map(|node| format!(" {end}={} {}", node["kind"], node["name"]))
    };
    let ends: Vec<String> = ["source", "target"].into_iter().filter_map(name).collect();
    format!("{record}{}", ends.concat())
}

/// The fields that differ, with where the record is.
fn changed(scan: &Value, read: &Value) -> String {
    let empty = serde_json::Map::new();
    let fields = |value: &Value| value.as_object().unwrap_or(&empty).clone();
    let (scan, read) = (fields(scan), fields(read));
    let names: std::collections::BTreeSet<_> = scan.keys().chain(read.keys()).collect();
    let differ: Vec<String> = names
        .into_iter()
        .filter(|name| scan.get(*name) != read.get(*name))
        .map(|name| {
            let said = |side: &serde_json::Map<String, Value>| {
                side.get(name)
                    .map_or_else(|| "nothing".to_owned(), Value::to_string)
            };
            format!("{name}: scan {}, store {}", said(&scan), said(&read))
        })
        .collect();
    let about = |name: &str| scan.get(name).map(Value::to_string).unwrap_or_default();
    let place = ["kind", "label", "name", "repo_relative_path", "id"].map(about);
    format!("{} | {}", place.join(" "), differ.join("; "))
}

/// The records that only one side has, or that differ.
pub fn differences(scan: &[GraphRecord], read: &[GraphRecord]) -> Vec<String> {
    let (scan, read) = (&all(scan), &all(read));
    let gone = |id: &Value| {
        id.as_str()
            .and_then(|id| scan.get(id))
            .is_some_and(only_a_scan_has)
    };
    let path = |id: &Value| {
        let node = scan.get(id.as_str().unwrap_or_default());
        node.map(|node| node["repo_relative_path"].clone())
    };
    let mut found = Vec::new();
    for (id, record) in scan {
        if only_a_scan_has(record) || gone(&record["target"]) || gone(&record["source"]) {
            continue;
        }
        match read.get(id) {
            None => found.push(format!("- {}", shown(scan, record))),
            Some(other) if !agree(record, other) => {
                found.push(changed(record, other));
            }
            Some(_) => {}
        }
    }
    for (id, record) in read {
        // A scan overlooks some calls inside a file.
        let beyond =
            record["label"] == "CALLS" && path(&record["source"]) == path(&record["target"]);
        if !scan.contains_key(id) && !beyond {
            found.push(format!("+ {}", shown(read, record)));
        }
    }
    found
}
