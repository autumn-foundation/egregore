use serde_json::Value;

use super::{BROWSE_MAX_LIMIT, BrowseQuery, Explorer, FIELD_MAX_CHARS, ROW_SUMMARY_MAX_CHARS};
use crate::history_delta::DeltaEncoder;
use crate::ir::{
    EdgeLabel, GraphRecord, IdentitySource, NodeKind, RepositoryIdentityPayload, SCHEMA_VERSION,
    SnapshotHead, SourceSnapshotPayload, SourceSpan, TemporalMetadata,
};

const REPO_A: &str = "codegraph:v1:repo-a";
const REPO_B: &str = "codegraph:v1:repo-b";
const FILE_A: &str = "codegraph:v1:file-a";
const FILE_B: &str = "codegraph:v1:file-b";
const SYM_A: &str = "codegraph:v1:sym-a";
const OBS: &str = "agent_memory:v1:obs-1";

fn browse_nodes(records: &[GraphRecord], query: &BrowseQuery<'_>) -> Value {
    Explorer::new(records.to_vec()).browse(query)
}

fn node_neighbors(records: &[GraphRecord], id: &str, limit: Option<u64>) -> Value {
    Explorer::new(records.to_vec()).neighbors(id, limit)
}

fn repo(id: &str, basename: &str) -> GraphRecord {
    GraphRecord::node(
        id.to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some(basename.to_owned()),
        format!("repository {basename}"),
    )
    .with_repository_identity(RepositoryIdentityPayload {
        identity_source: IdentitySource::OperatorOverride,
        remote_url: None,
        root_commit_sha: None,
        canonical_path: None,
        basename: basename.to_owned(),
    })
}

fn node(id: &str, kind: NodeKind, path: Option<&str>, name: &str) -> GraphRecord {
    GraphRecord::node(
        id.to_owned(),
        kind,
        path.map(str::to_owned),
        None,
        Some(name.to_owned()),
        format!("{kind:?} {name}"),
    )
}

fn edge(label: EdgeLabel, source: &str, target: &str) -> GraphRecord {
    GraphRecord::edge(
        label,
        source.to_owned(),
        target.to_owned(),
        None,
        format!("{source} -> {target}"),
    )
}

fn tombstone(deleted_id: &str) -> GraphRecord {
    GraphRecord::Tombstone {
        id: format!("codegraph:v1:tomb-{deleted_id}"),
        schema_version: SCHEMA_VERSION,
        deleted_id: deleted_id.to_owned(),
        summary: "removed".to_owned(),
        producer: None,
    }
}

/// Two repositories, two files, one symbol and one agent observation.
fn fixture() -> Vec<GraphRecord> {
    vec![
        repo(REPO_A, "alpha"),
        repo(REPO_B, "beta"),
        node(FILE_A, NodeKind::File, Some("src/lib.rs"), "lib.rs"),
        node(FILE_B, NodeKind::File, Some("src/main.rs"), "main.rs"),
        node(SYM_A, NodeKind::Symbol, Some("src/lib.rs"), "parse_config"),
        node(
            OBS,
            NodeKind::Observation,
            None,
            "parser fails on empty input",
        ),
        edge(EdgeLabel::Contains, REPO_A, FILE_A),
        edge(EdgeLabel::Contains, REPO_B, FILE_B),
        edge(EdgeLabel::Defines, FILE_A, SYM_A),
        edge(EdgeLabel::Observes, OBS, SYM_A),
    ]
}

fn ids(answer: &Value) -> Vec<&str> {
    answer["nodes"]
        .as_array()
        .map(|rows| rows.iter().filter_map(|row| row["id"].as_str()).collect())
        .unwrap_or_default()
}

#[test]
fn browse_lists_every_live_node_sorted_by_id_with_facets() {
    let answer = browse_nodes(&fixture(), &BrowseQuery::default());
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["outcome"], "matched");
    assert_eq!(answer["total"], 6);
    let mut sorted = ids(&answer);
    sorted.sort_unstable();
    assert_eq!(ids(&answer), sorted, "rows sort by id");
    assert_eq!(answer["kinds"]["File"], 2);
    assert_eq!(answer["kinds"]["Observation"], 1);
    assert_eq!(answer["domains"]["codegraph"], 5);
    assert_eq!(answer["domains"]["agent_memory"], 1);
    assert_eq!(answer["repositories"].as_array().map(Vec::len), Some(2));
    assert!(answer["next_after"].is_null(), "one page holds everything");
}

#[test]
fn browse_filters_by_text_kind_domain_and_repo() {
    let records = fixture();
    let by_text = browse_nodes(
        &records,
        &BrowseQuery {
            text: Some("PARSE"),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(ids(&by_text), vec![OBS, SYM_A], "text is case-insensitive");

    let by_kind = browse_nodes(
        &records,
        &BrowseQuery {
            kind: Some("File"),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(ids(&by_kind), vec![FILE_A, FILE_B]);
    assert_eq!(
        by_kind["kinds"]["Symbol"], 1,
        "facets ignore the kind filter"
    );

    let by_domain = browse_nodes(
        &records,
        &BrowseQuery {
            domain: Some("agent_memory"),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(ids(&by_domain), vec![OBS]);

    let by_repo = browse_nodes(
        &records,
        &BrowseQuery {
            repo: Some("alpha"),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(ids(&by_repo), vec![FILE_A, REPO_A, SYM_A]);
    assert_eq!(by_repo["query"]["repo"], REPO_A);
    assert_eq!(by_repo["nodes"][0]["repo_display"], "alpha");
}

#[test]
fn browse_pages_with_after() {
    let records = fixture();
    let first = browse_nodes(
        &records,
        &BrowseQuery {
            limit: Some(4),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(ids(&first).len(), 4);
    let after = first["next_after"].as_str().map(str::to_owned);
    assert_eq!(after.as_deref(), ids(&first).last().copied());
    let second = browse_nodes(
        &records,
        &BrowseQuery {
            limit: Some(4),
            after: after.as_deref(),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(ids(&second).len(), 2);
    assert!(second["next_after"].is_null());
    assert_eq!(second["total"], 6, "total counts every match, not the page");
}

#[test]
fn browse_clamps_the_page_size() {
    let answer = browse_nodes(
        &fixture(),
        &BrowseQuery {
            limit: Some(u64::MAX),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(answer["query"]["limit"], BROWSE_MAX_LIMIT);
    let zero = browse_nodes(
        &fixture(),
        &BrowseQuery {
            limit: Some(0),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(zero["query"]["limit"], 1);
}

#[test]
fn browse_with_no_match_is_a_typed_outcome() {
    let answer = browse_nodes(
        &fixture(),
        &BrowseQuery {
            text: Some("nothing-like-this"),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["outcome"], "no_match");
    assert_eq!(answer["total"], 0);
}

#[test]
fn browse_refuses_an_unknown_repository() {
    let answer = browse_nodes(
        &fixture(),
        &BrowseQuery {
            repo: Some("gamma"),
            ..BrowseQuery::default()
        },
    );
    assert_eq!(answer["ok"], false);
    assert!(answer["error"]["code"].is_string());
}

#[test]
fn browse_hides_a_tombstoned_node_and_keeps_one_row_per_id() {
    let mut records = fixture();
    records.push(tombstone(FILE_B));
    records.push(node(
        SYM_A,
        NodeKind::Symbol,
        Some("src/lib.rs"),
        "parse_config_v2",
    ));
    let answer = browse_nodes(&records, &BrowseQuery::default());
    assert!(!ids(&answer).contains(&FILE_B), "a tombstone hides its id");
    let sym: Vec<&Value> = answer["nodes"]
        .as_array()
        .map(|rows| rows.iter().filter(|row| row["id"] == SYM_A).collect())
        .unwrap_or_default();
    assert_eq!(sym.len(), 1, "one row per id");
    assert_eq!(sym[0]["name"], "parse_config_v2", "the latest write wins");
    assert_eq!(sym[0]["versions"], 2);
}

#[test]
fn neighbors_list_edges_in_and_out() {
    let answer = node_neighbors(&fixture(), SYM_A, None);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["node"]["kind"], "Symbol");
    assert_eq!(answer["node"]["blast_radius"], true);
    assert_eq!(answer["counts"]["incoming"], 2);
    assert_eq!(answer["counts"]["outgoing"], 0);
    assert_eq!(answer["incoming"][0]["label"], "DEFINES");
    assert_eq!(answer["incoming"][0]["node"]["id"], FILE_A);
    assert_eq!(answer["incoming"][1]["label"], "OBSERVES");
    assert_eq!(answer["incoming"][1]["node"]["domain"], "agent_memory");
    assert_eq!(answer["labels"]["incoming"]["DEFINES"], 1);
    assert_eq!(answer["fields"]["id"], SYM_A);
}

#[test]
fn neighbors_mark_an_edge_to_a_missing_node() {
    let mut records = fixture();
    records.push(tombstone(SYM_A));
    let answer = node_neighbors(&records, FILE_A, None);
    let defines: Vec<&Value> = answer["outgoing"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|row| row["label"] == "DEFINES")
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(defines.len(), 1);
    assert_eq!(defines[0]["node"]["missing"], true);
    assert_eq!(defines[0]["node"]["id"], SYM_A);
}

#[test]
fn neighbors_cap_each_direction_but_count_every_edge() {
    let mut records = fixture();
    for n in 0..5 {
        let id = format!("codegraph:v1:caller-{n}");
        records.push(node(&id, NodeKind::Symbol, Some("src/lib.rs"), "caller"));
        records.push(edge(EdgeLabel::Calls, &id, SYM_A));
    }
    let answer = node_neighbors(&records, SYM_A, Some(3));
    assert_eq!(answer["incoming"].as_array().map(Vec::len), Some(3));
    assert_eq!(answer["counts"]["incoming"], 7);
    assert_eq!(answer["labels"]["incoming"]["CALLS"], 5);
}

#[test]
fn neighbors_answer_no_match_and_missing_argument() {
    let records = fixture();
    assert_eq!(
        node_neighbors(&records, "codegraph:v1:nope", None)["error"]["code"],
        "no_match"
    );
    assert_eq!(
        node_neighbors(&records, FILE_B, None)["ok"],
        true,
        "a live node answers"
    );
    assert_eq!(
        node_neighbors(&records, "  ", None)["error"]["code"],
        "missing_argument"
    );
}

#[test]
fn store_text_is_sanitized_and_bounded() {
    let long = "x".repeat(FIELD_MAX_CHARS + 10);
    let mut obs = node(OBS, NodeKind::Observation, None, "evil\u{1b}[31mname");
    if let GraphRecord::Node { text, summary, .. } = &mut obs {
        *text = Some(long.into());
        *summary = "s".repeat(ROW_SUMMARY_MAX_CHARS + 10);
    }
    let records = vec![obs];
    let answer = node_neighbors(&records, OBS, None);
    let name = answer["node"]["name"].as_str().unwrap_or_default();
    assert!(
        !name.contains('\u{1b}'),
        "control characters are neutralized"
    );
    let summary = answer["node"]["summary"].as_str().unwrap_or_default();
    assert_eq!(summary.chars().count(), ROW_SUMMARY_MAX_CHARS + 1);
    assert!(summary.ends_with('…'));
    let text = answer["fields"]["text"].as_str().unwrap_or_default();
    assert_eq!(text.chars().count(), FIELD_MAX_CHARS + 1);
    assert_eq!(answer["fields"]["id"], OBS, "an id is never cut");
}

/// Two commits of one file, as `eg scan-history` stores them. `f` moves from
/// line 2 to line 3 and calls `new` in place of `old`, and `gone` is deleted.
/// The lines of the second commit come first, as they can in a graph file.
fn history() -> Vec<GraphRecord> {
    let names = ["f", "gone", "new", "old"];
    let commit = |number: usize, has: &[(&str, usize)], calls: &str| {
        let temporal = TemporalMetadata {
            valid_time: format!("2026-01-0{number}T00:00:00Z"),
            observed_at: format!("2026-01-0{number}T00:00:00Z"),
            git_commit: format!("{number:040}"),
            git_parent_commits: (1..number).map(|n| format!("{n:040}")).collect(),
            author_time: None,
            valid_time_source: None,
        };
        let commit = format!("codegraph:v1:commit-{number}");
        let mut records = vec![
            node(&commit, NodeKind::Commit, None, &temporal.git_commit),
            node(FILE_A, NodeKind::File, Some("lib.rs"), "lib.rs"),
            edge(EdgeLabel::Contains, REPO_A, FILE_A),
            edge(
                EdgeLabel::Calls,
                "codegraph:v1:f",
                &format!("codegraph:v1:{calls}"),
            ),
            edge(EdgeLabel::ChangedIn, "codegraph:v1:f", &commit),
        ];
        for (name, line) in has {
            assert!(names.contains(name));
            let id = format!("codegraph:v1:{name}");
            let mut symbol = node(&id, NodeKind::Symbol, Some("lib.rs"), name);
            if let GraphRecord::Node { span, .. } = &mut symbol {
                *span = Some(SourceSpan {
                    start_byte: 0,
                    end_byte: 1,
                    start_line: *line,
                    end_line: *line,
                    start_column: None,
                    end_column: None,
                });
            }
            records.push(symbol);
            records.push(edge(EdgeLabel::Defines, FILE_A, &id));
        }
        let records = records
            .into_iter()
            .map(|record| record.with_temporal(temporal.clone()))
            .collect();
        (temporal.git_commit, records)
    };
    let mut encoder = DeltaEncoder::new();
    let (first, records) = commit(1, &[("f", 2), ("old", 3), ("new", 4), ("gone", 5)], "old");
    let first = encoder.encode_commit(&first, records);
    let (head, records) = commit(2, &[("f", 3), ("old", 4), ("new", 5)], "new");
    let second = encoder.encode_commit(&head, records);

    let mut stored = vec![repo(REPO_A, "alpha")];
    if let GraphRecord::Node {
        source_snapshot, ..
    } = &mut stored[0]
    {
        *source_snapshot = Some(Box::new(SourceSnapshotPayload {
            head: SnapshotHead::Commit { sha: head },
            dirty: false,
            repository_id: REPO_A.to_owned(),
            scanned_at: "2026-01-09T00:00:00Z".to_owned(),
        }));
    }
    for number in 1..=2 {
        let commit = format!("codegraph:v1:commit-{number}");
        stored.push(edge(EdgeLabel::Contains, REPO_A, &commit));
    }
    stored.extend(second);
    stored.extend(first);
    stored
}

fn row<'a>(answer: &'a Value, name: &str) -> &'a Value {
    let rows = answer["nodes"].as_array().expect("rows");
    let mut named = rows.iter().filter(|row| row["name"] == name);
    let row = named.next().expect("a row");
    assert!(named.next().is_none(), "one row for {name}");
    row
}

#[test]
fn browse_shows_the_version_at_head_and_marks_deleted_code() {
    let answer = browse_nodes(&history(), &BrowseQuery::default());
    let f = row(&answer, "f");
    assert_eq!(f["span"]["start_line"], 3);
    assert_eq!(f["versions"], 2, "each stored version counts");
    assert_eq!(f["status"], "live");
    assert_eq!(f["blast_radius"], true);
    let gone = row(&answer, "gone");
    assert_eq!(gone["span"]["start_line"], 5, "its last version");
    assert_eq!(gone["status"], "deleted");
    assert_eq!(gone["blast_radius"], false, "`blast_radius` refuses it");
    assert_eq!(answer["kinds"]["Symbol"], 4, "the counts hold deleted code");
    // An older commit is a part of the history, and nothing deleted it.
    for number in 1..=2 {
        assert_eq!(row(&answer, &format!("{number:040}"))["status"], "live");
    }
    let still_there = answer["nodes"].as_array().expect("rows");
    let deleted = still_there.iter().filter(|row| row["status"] == "deleted");
    assert_eq!(deleted.count(), 1);
}

/// The other end, the label and the status of each edge row.
fn links<'a>(answer: &'a Value, way: &str) -> Vec<(&'a str, &'a str, &'a str)> {
    let rows = answer[way].as_array().expect("rows").iter();
    rows.map(|row| {
        let text = |value: &'a Value| value.as_str().expect("text");
        (
            text(&row["node"]["name"]),
            text(&row["label"]),
            text(&row["status"]),
        )
    })
    .collect()
}

#[test]
fn neighbors_mark_the_edges_that_head_no_longer_has() {
    let records = history();
    let f = node_neighbors(&records, "codegraph:v1:f", None);
    assert_eq!(f["node"]["span"]["start_line"], 3);
    assert_eq!(f["fields"]["span"]["start_line"], 3);
    assert_eq!(f["fields"]["temporal"]["git_commit"], format!("{:040}", 2));
    let (first, second) = (format!("{:040}", 1), format!("{:040}", 2));
    assert_eq!(
        links(&f, "outgoing"),
        [
            ("new", "CALLS", "live"),
            (first.as_str(), "CHANGED_IN", "live"),
            (second.as_str(), "CHANGED_IN", "live"),
            ("old", "CALLS", "deleted"),
        ]
    );
    assert_eq!(f["counts"]["outgoing"], 4);
    assert_eq!(f["deleted_counts"]["outgoing"], 1);
    assert_eq!(f["deleted_counts"]["incoming"], 0);

    let gone = node_neighbors(&records, "codegraph:v1:gone", None);
    assert_eq!(gone["node"]["status"], "deleted");
    assert_eq!(links(&gone, "incoming"), [("lib.rs", "DEFINES", "deleted")]);
}

#[test]
fn a_refresh_that_removes_a_symbol_marks_it_and_its_edges() {
    let mut records = history();
    records.push(tombstone("codegraph:v1:new"));
    let answer = browse_nodes(&records, &BrowseQuery::default());
    assert_eq!(row(&answer, "new")["status"], "deleted");
    let f = node_neighbors(&records, "codegraph:v1:f", None);
    assert!(links(&f, "outgoing").contains(&("new", "CALLS", "deleted")));
}
