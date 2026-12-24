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

fn commit(id: &str, sha: &str) -> GraphRecord {
    record(&json!({
        "record_type": "node", "id": id, "kind": "Commit", "schema_version": 1,
        "summary": id,
        "temporal": {
            "git_commit": sha, "git_parent_commits": [],
            "observed_at": "2026-03-01T00:00:00Z", "valid_time": "2026-03-01T00:00:00Z",
        },
    }))
}

fn repository(id: &str, head: &str) -> GraphRecord {
    record(&json!({
        "record_type": "node", "id": id, "kind": "Repository", "schema_version": 1,
        "summary": id,
        "source_snapshot": { "repository_id": id, "head": { "state": "commit", "sha": head }, "dirty": false,
                             "scanned_at": "2026-03-05T00:00:00Z" },
    }))
}

fn span_of(repository: &str, revision: &str, function: &str) -> GraphRecord {
    record(&json!({
        "record_type": "node", "id": format!("span:v1:{repository}:{revision}:{function}"),
        "kind": "SpanSignature", "schema_version": 1, "summary": function,
        "log": {
            "log_kind": "span_signature", "repository_id": repository, "service": "app",
            "revision": revision, "name": function,
            "code": { "function": function },
        },
    }))
}

/// A commit can be the `HEAD` of a fork and an old build of its origin.
#[test]
fn the_head_of_another_repository_is_still_an_old_build_of_this_one() {
    let mut records = vec![
        repository("origin", "c2"),
        repository("fork", "c1"),
        commit("origin:c1", "c1"),
        commit("origin:c2", "c2"),
        commit("fork:c1", "c1"),
        span_of("fork", "c1", "app::unpinned"),
    ];
    assert_eq!(SpanPins::of(&records), None, "the fork runs its HEAD");
    records.push(span_of("origin", "c1", "app::total"));
    let pins = SpanPins::of(&records).expect("the origin runs an old build");
    assert_eq!(pins.commits(), CommitFilter::Pinned(vec!["c1".to_owned()]));
    assert!(pins.names.contains("total"));
    assert!(!pins.names.contains("unpinned"));
}
