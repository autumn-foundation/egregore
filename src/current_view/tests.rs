use serde_json::json;

use super::*;

fn record(value: &serde_json::Value) -> GraphRecord {
    serde_json::from_value(value.clone()).expect("the record parses")
}

fn symbol(id: &str, commit: Option<&str>) -> GraphRecord {
    let mut value = json!({
        "record_type": "node",
        "id": id,
        "kind": "Symbol",
        "schema_version": 1,
        "name": id,
        "repo_relative_path": "src/lib.rs",
        "summary": id,
    });
    if let Some(commit) = commit {
        value["temporal"] = json!({
            "git_commit": commit,
            "git_parent_commits": [],
            "observed_at": "2026-03-01T00:00:00Z",
            "valid_time": "2026-03-01T00:00:00Z",
        });
    }
    record(&value)
}

fn commits_of(records: &[GraphRecord]) -> Vec<Option<&str>> {
    records
        .iter()
        .map(|record| temporal_of(record).map(|temporal| temporal.git_commit.as_str()))
        .collect()
}

#[test]
fn snapshots_stand_in_front_and_no_version_comes_twice() {
    let head = vec![symbol("a", Some("c2")), symbol("b", None)];
    let snapshots = vec![
        symbol("a", Some("c1")),
        symbol("a", Some("c2")),
        symbol("a", Some("c1")),
        symbol("b", None),
    ];
    let joined = join_snapshots(head, snapshots);
    assert_eq!(commits_of(&joined), [Some("c1"), Some("c2"), None]);
}

#[test]
fn a_store_without_history_keeps_its_records_and_order() {
    let stored = vec![symbol("b", None), symbol("a", None)];
    assert_eq!(current_view(stored.clone()), stored);
    assert_eq!(
        range_view(stored.clone(), "c1", "c2", 0),
        Ok(stored.clone()),
        "nothing is rebuilt, so nothing is over the budget"
    );
    assert_eq!(symbol_view(stored.clone(), "a", CommitFilter::All), stored);
}

#[test]
fn a_store_without_spans_has_no_pins() {
    assert_eq!(SpanPins::of(&[symbol("a", Some("c1"))]), None);
}
