use super::*;
use crate::explore::{BrowseQuery, browse_nodes, node_neighbors};
use crate::ir::{
    EmbeddingModel, LogPayload, LogSourcePayload, MetricKind, SelectionBasis, SemanticDriftMetadata,
};
use crate::query::RepositoryIndex;

const REPO: &str = "codegraph:v1:repo";
const FILE: &str = "codegraph:v1:file";
const DRIFT: &str = "semantic:v1:drift";
const LOG: &str = "log:v3:signature";

/// One of each record that a whole-store pass reads a field of.
fn lines() -> Vec<String> {
    vec![
        format!(
            r#"{{"record_type":"node","id":"{REPO}","kind":"Repository","schema_version":1,"name":"acme/widget","repository_identity":{{"identity_source":"remote","remote_url":"https://example.com/acme/widget","basename":"acme/widget"}},"source_snapshot":{{"head":{{"state":"commit","sha":"abc"}},"dirty":false,"repository_id":"{REPO}","scanned_at":"2026-01-01T00:00:00Z"}},"ingested_at":"2026-01-02T00:00:00Z","summary":"repository"}}"#
        ),
        format!(
            r#"{{"record_type":"node","id":"{FILE}","kind":"File","schema_version":1,"repo_relative_path":"src/lib.rs","name":"lib.rs","summary":"{}"}}"#,
            "é".repeat(ROW_SUMMARY_MAX_CHARS + 50)
        ),
        format!(
            r#"{{"record_type":"edge","id":"codegraph:v1:e1","schema_version":1,"label":"CONTAINS","source":"{REPO}","target":"{FILE}","summary":"contains"}}"#
        ),
        r#"{"record_type":"node","id":"codegraph:v1:gone","kind":"File","schema_version":1,"summary":"gone"}"#.to_owned(),
        r#"{"record_type":"tombstone","id":"codegraph:v1:t1","schema_version":1,"deleted_id":"codegraph:v1:gone","summary":"removed"}"#.to_owned(),
    ]
}

fn parse(lines: &[String]) -> (Vec<GraphRecord>, SlimRecords) {
    let json = format!("[{}]", lines.join(","));
    (
        serde_json::from_str(&json).expect("full records"),
        serde_json::from_str(&json).expect("slim records"),
    )
}

#[test]
fn slim_records_answer_as_the_full_ones() {
    let (full, slim) = parse(&lines());
    assert_eq!(slim.records().len(), full.len());
    let query = BrowseQuery::default();
    let answer = browse_nodes(&full, &query);
    assert_eq!(answer["total"], 2, "the deleted file is gone");
    assert_eq!(browse_nodes(slim.records(), &query), answer);
    for id in [REPO, FILE, "codegraph:v1:gone", "no-such-id"] {
        assert_eq!(
            slim.node_neighbors(id, None),
            node_neighbors(&full, id, None),
            "{id}"
        );
    }
    let fields = &slim.node_neighbors(FILE, None)["fields"];
    assert_eq!(
        fields["summary"].as_str().map(|text| text.chars().count()),
        Some(ROW_SUMMARY_MAX_CHARS + 50),
        "the opened node is whole"
    );
}

#[test]
fn slim_records_keep_the_repository_and_its_snapshot() {
    let (full, slim) = parse(&lines());
    let index = RepositoryIndex::build_from(slim.records());
    assert_eq!(index.owner_of(FILE), Some(REPO));
    assert_eq!(index.resolve_selector("widget"), Ok(REPO));
    assert_eq!(index.catalog(), RepositoryIndex::build(&full).catalog());
    assert_eq!(
        crate::freshness::stored_snapshot(slim.records(), REPO),
        crate::freshness::stored_snapshot(&full, REPO),
    );
    assert!(crate::freshness::stored_snapshot(slim.records(), REPO).is_some());
}

/// A drift node belongs to the repository of its target, and a log node to
/// the one that it names. Neither hangs off the containment edges.
#[test]
fn slim_records_keep_the_owner_of_drift_and_log_nodes() {
    let node = |id: &str, kind| {
        GraphRecord::node(id.to_owned(), kind, None, None, None, "summary".to_owned())
    };
    let (mut full, _) = parse(&lines());
    full.push(
        node(DRIFT, NodeKind::SemanticDrift).with_semantic_drift(SemanticDriftMetadata {
            embedding_model: EmbeddingModel {
                provider: "p".to_owned(),
                name: "n".to_owned(),
                version: "v".to_owned(),
                dim: 2,
                content_hash: "unknown".to_owned(),
            },
            target_record_id: FILE.to_owned(),
            prior_record_id: "codegraph:v1:gone".to_owned(),
            before_git_commit: "a".to_owned(),
            after_git_commit: "b".to_owned(),
            before_valid_time: "2026-01-01T00:00:00Z".to_owned(),
            after_valid_time: "2026-01-02T00:00:00Z".to_owned(),
            metric_kind: MetricKind::CosineDistance,
            score: 0.5,
            selection_threshold: 0.1,
            selection_basis: SelectionBasis::ThresholdOnly,
        }),
    );
    full.push(
        node(LOG, NodeKind::LogSource).with_log(LogPayload::LogSource(LogSourcePayload {
            source_relative_path: "app.log".to_owned(),
            source_format_version: "1".to_owned(),
            source_artifact_hash: "hash".to_owned(),
            line_count: 1,
            repository_id: REPO.to_owned(),
        })),
    );
    let json = serde_json::to_string(&full).expect("encodes");
    let slim: SlimRecords = serde_json::from_str(&json).expect("slim records");
    let index = RepositoryIndex::build_from(slim.records());
    assert_eq!(index.owner_of(DRIFT), Some(REPO));
    assert_eq!(index.owner_of(LOG), Some(REPO));
    for id in [DRIFT, LOG] {
        assert_eq!(
            slim.node_neighbors(id, None),
            node_neighbors(&full, id, None)
        );
    }
}

/// The nodes of a large store spread over several blocks. Each one reads
/// back as it was.
#[test]
fn every_block_gives_its_whole_nodes_back() {
    let text = "x".repeat(4_000);
    let lines: Vec<String> = (0..200)
        .map(|n| {
            format!(
                r#"{{"record_type":"node","id":"codegraph:v1:n{n}","kind":"Symbol","schema_version":1,"name":"n{n}","summary":"{text}{n}"}}"#
            )
        })
        .collect();
    let (full, slim) = parse(&lines);
    assert!(slim.blocks.len() > 2, "{} blocks", slim.blocks.len());
    for (position, record) in full.iter().enumerate() {
        assert_eq!(slim.whole(position), serde_json::to_value(record).ok());
    }
}

/// The point of the slim form: ids are shared, and a record is a few words.
#[test]
fn slim_records_are_small() {
    assert!(size_of::<SlimRecord>() <= 64);
    assert!(size_of::<SlimNode>() <= 224);
    let (_, slim) = parse(&lines());
    let (SlimRecord(Slim::Node(file)), SlimRecord(Slim::Edge { target, .. })) =
        (&slim.records()[1], &slim.records()[2])
    else {
        panic!("a file, then the edge to it");
    };
    assert!(Arc::ptr_eq(&file.id, target));
}

#[test]
fn a_broken_record_fails_the_read() {
    let broken = r#"[{"record_type":"node","id":"x"}]"#;
    assert!(serde_json::from_str::<SlimRecords>(broken).is_err());
}
