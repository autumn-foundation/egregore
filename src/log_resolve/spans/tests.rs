use std::path::Path;

use serde_json::{Value, json};

use super::*;
use crate::feed_formats::{import_span_rollups, pick_repository_id};
use crate::git_command::git;
use crate::ir::{EdgeLabel, FrameResolution};
use crate::log_resolve::resolve_frames;
use crate::scan_repository_history_with_override;

const PICK: &str = "acme/app";

/// Version one has `alpha` on lines 1 to 3. Version two adds four lines on
/// top, so line 2 is `gamma` at HEAD and `alpha` at the first commit.
const FIRST: &str = "fn alpha() {\n    let _ = 1;\n}\n\nfn beta() {\n    let _ = 2;\n}\n";
const SECOND: &str = "fn gamma() {\n    let _ = 3;\n}\n\nfn alpha() {\n    let _ = 1;\n}\n\nfn beta() {\n    let _ = 2;\n}\n";

/// Runs git in `dir` at the commit date `date`.
fn run_git_at(dir: &Path, date: &str, args: &[&str]) -> String {
    let output = git()
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    run_git_at(dir, "2026-12-01T00:00:00Z", args)
}

/// A two-commit repository, scanned with its history under `pick`.
/// Answers the records and the two commit ids.
fn history(dir: &Path, pick: &str) -> (Vec<GraphRecord>, String, String) {
    std::fs::create_dir_all(dir.join("src")).expect("src dir");
    run_git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("src/lib.rs"), FIRST).expect("write");
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-q", "-m", "one"]);
    let first = run_git(dir, &["rev-parse", "HEAD"]);
    std::fs::write(dir.join("src/lib.rs"), SECOND).expect("write");
    // A later date: two commits of one second tie on time, and the tie
    // breaks on their ids, which differ between git versions.
    run_git_at(dir, "2026-12-01T01:00:00Z", &["commit", "-q", "-am", "two"]);
    let second = run_git(dir, &["rev-parse", "HEAD"]);
    let graph = scan_repository_history_with_override(dir, Some(pick)).expect("scan history");
    (graph.records().to_vec(), first, second)
}

fn line(revision: Option<&str>, code: &Value) -> String {
    let mut span = json!({
        "format": "span-rollup/1",
        "service": "app",
        "name": "work",
        "hour": "2026-12-13T22:00:00Z",
        "count": 1,
        "p50_us": 10,
        "p95_us": 10,
        "max_us": 10,
        "histogram": {"base_us": 1, "counts": [[3, 1]]},
    });
    if let Some(revision) = revision {
        span["revision"] = json!(revision);
    }
    if !code.is_null() {
        span["code"] = code.clone();
    }
    format!("{span}\n")
}

fn spans(text: &str, pick: Option<&str>) -> Vec<GraphRecord> {
    let repository = pick.map_or_else(String::new, pick_repository_id);
    import_span_rollups(text, &repository)
        .expect("valid batch")
        .records()
        .to_vec()
}

fn symbol_name<'a>(records: &'a [GraphRecord], id: &str) -> Option<&'a str> {
    records.iter().find_map(|record| match record {
        GraphRecord::Node {
            id: record_id,
            name,
            ..
        } if record_id == id => name.as_deref(),
        _ => None,
    })
}

fn only(records: &[GraphRecord]) -> SpanResolution<'_> {
    let mut all = resolve_spans(records);
    assert_eq!(all.len(), 1, "one span signature");
    all.remove(0)
}

fn resolved_name<'a>(records: &'a [GraphRecord], outcome: &SpanOutcome) -> &'a str {
    let SpanOutcome::Resolved(target) = outcome else {
        panic!("expected resolved, got {outcome:?}");
    };
    symbol_name(records, &target.target_id).expect("target is a node")
}

#[test]
fn a_pinned_span_finds_the_symbol_it_ran_at_its_revision() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, first, _) = history(dir.path(), PICK);
    let code = json!({"path": "src/lib.rs", "line": 2});
    records.extend(spans(&line(Some(&first), &code), Some(PICK)));
    let resolution = only(&records);
    assert_eq!(resolution.basis, SpanBasis::Pinned);
    assert_eq!(resolution.at_commit, Some(first.as_str()));
    assert_eq!(resolved_name(&records, &resolution.outcome), "alpha");
}

#[test]
fn a_span_without_a_held_revision_resolves_at_head_and_says_so() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, _, _) = history(dir.path(), PICK);
    let code = json!({"path": "src/lib.rs", "line": 2});
    let unknown = "0".repeat(40);
    let mut text = line(None, &code);
    text.push_str(&line(
        Some(&unknown),
        &json!({"path": "src/lib.rs", "line": 6}),
    ));
    records.extend(spans(&text, Some(PICK)));
    let resolutions = resolve_spans(&records);
    assert_eq!(resolutions.len(), 2);
    let names: Vec<(SpanBasis, &str)> = resolutions
        .iter()
        .map(|resolution| {
            assert_eq!(resolution.at_commit, None);
            (
                resolution.basis,
                resolved_name(&records, &resolution.outcome),
            )
        })
        .collect();
    assert!(
        names.contains(&(SpanBasis::RevisionUnpinned, "gamma")),
        "{names:?}"
    );
    assert!(
        names.contains(&(SpanBasis::RevisionUnpinned, "alpha")),
        "{names:?}"
    );
}

#[test]
fn a_span_of_a_repository_the_store_lacks_is_unresolved() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, first, _) = history(dir.path(), PICK);
    let code = json!({"path": "src/lib.rs", "line": 2});
    records.extend(spans(&line(Some(&first), &code), Some("acme/other")));
    let resolution = only(&records);
    assert_eq!(resolution.basis, SpanBasis::RepositoryAbsent);
    assert_eq!(resolution.outcome, SpanOutcome::Unresolved);

    let mut unnamed = history(&dir.path().join("again"), PICK).0;
    unnamed.extend(spans(&line(None, &code), None));
    let resolution = only(&unnamed);
    assert_eq!(resolution.basis, SpanBasis::RepositoryAbsent);
    assert_eq!(resolution.outcome, SpanOutcome::Unresolved);
}

#[test]
fn a_function_name_resolves_inside_the_repository_of_the_span() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, _, _) = history(&dir.path().join("app"), PICK);
    // A second repository with the same function names must not make the
    // name ambiguous.
    records.extend(history(&dir.path().join("other"), "acme/other").0);
    records.extend(spans(
        &line(None, &json!({"function": "app::alpha"})),
        Some(PICK),
    ));
    let resolution = only(&records);
    assert_eq!(resolution.basis, SpanBasis::RevisionUnpinned);
    let SpanOutcome::Resolved(target) = &resolution.outcome else {
        panic!("expected resolved, got {:?}", resolution.outcome);
    };
    let index = RepositoryIndex::build(&records);
    assert_eq!(
        index.owner_of(&target.target_id),
        Some(pick_repository_id(PICK).as_str())
    );
}

#[test]
fn a_span_without_code_has_no_location() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, _, _) = history(dir.path(), PICK);
    records.extend(spans(&line(None, &Value::Null), Some(PICK)));
    let resolution = only(&records);
    assert_eq!(resolution.outcome, SpanOutcome::NoLocation);
    assert!(resolution.frame.is_none());
}

#[test]
fn resolve_frames_writes_one_frame_edge_per_span_and_a_matching_link() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, first, _) = history(dir.path(), PICK);
    let mut text = line(Some(&first), &json!({"path": "src/lib.rs", "line": 2}));
    text.push_str(&line(None, &Value::Null).replace("\"work\"", "\"idle\""));
    records.extend(spans(&text, Some(PICK)));
    let result = resolve_frames(&records, None);

    assert_eq!(result.span_totals.signatures_with_code, 1);
    assert_eq!(result.span_totals.resolved, 1);
    assert_eq!(result.span_totals.revision_unpinned, 0);
    let kinds: Vec<&str> = result.spans.iter().map(|tally| tally.resolution).collect();
    assert_eq!(kinds.len(), 2);
    assert!(kinds.contains(&"resolved") && kinds.contains(&"no_location"));

    let edges: Vec<&GraphRecord> = result
        .records
        .iter()
        .filter(|record| {
            matches!(
                record,
                GraphRecord::Edge {
                    label: EdgeLabel::FrameResolvesTo,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(edges.len(), 1);
    let GraphRecord::Edge {
        source,
        target,
        frame_index,
        frame_resolution,
        ..
    } = edges[0]
    else {
        unreachable!("filtered to edges");
    };
    assert_eq!(*frame_index, Some(0));
    assert_eq!(*frame_resolution, Some(FrameResolution::Resolved));
    assert_eq!(symbol_name(&records, target), Some("alpha"));

    let signature = result
        .records
        .iter()
        .find(|record| record.id() == source)
        .expect("signature re-emitted");
    let links = signature.evidence_links().expect("links");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target_record_id.as_deref(), Some(target.as_str()));
    assert_eq!(links[0].as_of_commit.as_deref(), Some(first.as_str()));

    // The enriched records still validate beside the code graph.
    let mut all = records.clone();
    all.extend(result.records);
    let report = crate::validate::validate_records(&all);
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
}

#[test]
fn resolution_is_byte_identical_across_runs() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, first, _) = history(dir.path(), PICK);
    let mut text = line(Some(&first), &json!({"path": "src/lib.rs", "line": 2}));
    text.push_str(
        &line(None, &json!({"path": "src/gone.rs", "line": 1})).replace("\"work\"", "\"gone\""),
    );
    records.extend(spans(&text, Some(PICK)));
    let one = crate::Graph::from_records(resolve_frames(&records, None).records)
        .to_jsonl()
        .expect("jsonl");
    records.reverse();
    let two = crate::Graph::from_records(resolve_frames(&records, None).records)
        .to_jsonl()
        .expect("jsonl");
    assert_eq!(one, two);
    assert!(one.contains("unresolved span location (src/gone.rs:1): no_in_repo_definition"));
}

#[test]
fn a_signature_written_after_its_tombstone_is_live_again() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut records, _, _) = history(dir.path(), PICK);
    let batch = spans(
        &line(None, &json!({"path": "src/lib.rs", "line": 2})),
        Some(PICK),
    );
    let signature = batch
        .iter()
        .find(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::SpanSignature,
                    ..
                }
            )
        })
        .expect("a signature")
        .clone();
    records.extend(batch);
    records.push(tombstone(signature.id().to_owned()));
    assert!(resolve_spans(&records).is_empty(), "a tombstone hides it");
    records.push(signature);
    assert_eq!(resolve_spans(&records).len(), 1, "a later write revives it");
}

fn tombstone(deleted_id: String) -> GraphRecord {
    GraphRecord::Tombstone {
        id: format!("tomb:{deleted_id}"),
        schema_version: crate::ir::LOG_SCHEMA_VERSION,
        deleted_id,
        summary: "forgotten".to_owned(),
        producer: None,
    }
}
