#![allow(missing_docs)]
//! Open-receiver method calls are never `resolved` (issue #589).
//!
//! A method call on a non-`self` receiver whose type the extractor cannot
//! prove (`s.as_bytes()` on a `String`, `v.set_len(..)` on a `Vec`) may call a
//! method of a type outside the graph, so a single in-repo method of that name
//! does not pin the callee. Measured against rust-analyzer, 97% of the false
//! `resolved` edges on real crates were this shape. Such an edge is labeled
//! `ambiguous` (no asserted confidence, no call-site spans); a receiver whose
//! type IS provable as a unique local type, and a `self` call, stay `resolved`.

use std::{fs, path::Path};

use aletheia_egregore::scan_repository_at_with_override;
use serde_json::Value;

const FIXED_TIME: &str = "2026-06-07T00:00:00Z";
const REPO_ID: &str = "open-receiver-calls-fixture";

fn scan(files: &[(&str, &str)]) -> Vec<Value> {
    let temp = tempfile::tempdir().expect("tempdir");
    write_fixture(temp.path(), files);
    scan_repository_at_with_override(temp.path(), FIXED_TIME, Some(REPO_ID))
        .expect("fixture repo should scan")
        .to_jsonl()
        .expect("graph should serialize")
        .lines()
        .map(|line| serde_json::from_str(line).expect("record should be valid JSON"))
        .collect()
}

fn write_fixture(root: &Path, files: &[(&str, &str)]) {
    for (relative, contents) in files {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, contents).expect("write");
    }
}

fn symbol_id(records: &[Value], name: &str) -> String {
    records
        .iter()
        .find(|record| {
            record["record_type"] == "node"
                && record["kind"] == "Symbol"
                && record["name"]
                    .as_str()
                    .is_some_and(|qualified| qualified.rsplit("::").next() == Some(name))
        })
        .unwrap_or_else(|| panic!("missing symbol {name}"))["id"]
        .as_str()
        .expect("id")
        .to_owned()
}

fn calls_edge<'a>(records: &'a [Value], source: &str, target: &str) -> &'a Value {
    records
        .iter()
        .find(|record| {
            record["record_type"] == "edge"
                && record["label"] == "CALLS"
                && record["source"] == source
                && record["target"] == target
        })
        .unwrap_or_else(|| panic!("missing CALLS {source} -> {target}"))
}

const HEADER: &str = "pub struct HeaderValue(Vec<u8>);\n\nimpl HeaderValue {\n    pub fn as_bytes(&self) -> &[u8] {\n        &self.0\n    }\n\n    pub fn len_of(&self) -> usize {\n        self.as_bytes().len()\n    }\n}\n";

fn assert_ambiguous(edge: &Value) {
    assert_eq!(edge["resolution"], "ambiguous", "{edge}");
    assert!(
        edge.get("confidence").is_none_or(Value::is_null),
        "an open-receiver edge must not assert confidence: {edge}"
    );
    assert!(
        edge.get("call_site_spans").is_none_or(Value::is_null),
        "an open-receiver edge must not carry resolved call-site spans: {edge}"
    );
}

#[test]
fn cross_file_unprovable_receiver_with_one_in_repo_method_is_ambiguous() {
    let records = scan(&[
        ("src/lib.rs", "pub mod header;\npub mod user;\n"),
        ("src/header.rs", HEADER),
        (
            "src/user.rs",
            "pub fn bytes_of(s: String) -> usize {\n    s.as_bytes().len()\n}\n",
        ),
    ]);
    let caller = symbol_id(&records, "bytes_of");
    let target = symbol_id(&records, "as_bytes");
    assert_ambiguous(calls_edge(&records, &caller, &target));
}

#[test]
fn same_file_unprovable_receiver_with_one_in_repo_method_is_ambiguous() {
    let source =
        format!("{HEADER}\npub fn bytes_of(s: String) -> usize {{\n    s.as_bytes().len()\n}}\n");
    let records = scan(&[("src/lib.rs", source.as_str())]);
    let caller = symbol_id(&records, "bytes_of");
    let target = symbol_id(&records, "as_bytes");
    assert_ambiguous(calls_edge(&records, &caller, &target));
}

#[test]
fn self_receiver_call_stays_resolved() {
    let records = scan(&[("src/lib.rs", HEADER)]);
    let caller = symbol_id(&records, "len_of");
    let target = symbol_id(&records, "as_bytes");
    let edge = calls_edge(&records, &caller, &target);
    assert_eq!(edge["resolution"], "resolved", "{edge}");
    assert_eq!(edge["confidence"], "1.0", "{edge}");
}

#[test]
fn provable_local_receiver_type_stays_resolved() {
    let records = scan(&[
        ("src/lib.rs", "pub mod header;\npub mod user;\n"),
        ("src/header.rs", HEADER),
        (
            "src/user.rs",
            "use crate::header::HeaderValue;\n\npub fn bytes_of(h: HeaderValue) -> usize {\n    h.as_bytes().len()\n}\n",
        ),
    ]);
    let caller = symbol_id(&records, "bytes_of");
    let target = symbol_id(&records, "as_bytes");
    let edge = calls_edge(&records, &caller, &target);
    assert_eq!(edge["resolution"], "resolved", "{edge}");
    assert_eq!(edge["confidence"], "1.0", "{edge}");
    assert!(edge["call_site_spans"].is_array(), "{edge}");
}

#[test]
fn local_trait_receiver_resolves_only_to_that_traits_own_method() {
    let records = scan(&[
        (
            "src/lib.rs",
            "pub mod device;\npub mod other;\npub mod user;\n",
        ),
        (
            "src/device.rs",
            "pub trait Device {\n    fn read(&self) -> u32;\n}\n",
        ),
        (
            "src/other.rs",
            "pub struct Other;\n\nimpl Other {\n    pub fn flush(&self) -> u32 {\n        1\n    }\n}\n",
        ),
        (
            "src/user.rs",
            "pub fn use_device(d: &crate::device::Device) -> u32 {\n    d.read() + d.flush()\n}\n",
        ),
    ]);
    let caller = symbol_id(&records, "use_device");
    let read = symbol_id(&records, "read");
    let flush = symbol_id(&records, "flush");
    assert_eq!(
        calls_edge(&records, &caller, &read)["resolution"],
        "resolved"
    );
    // `Device` declares no `flush`, so `d.flush()` reaches some other
    // implementation (a supertrait, a blanket impl); `Other::flush` is only a
    // name match.
    assert_ambiguous(calls_edge(&records, &caller, &flush));
}
