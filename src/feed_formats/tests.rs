use super::*;
use crate::ir::{EdgeLabel, NodeKind};

const RUN: &str = r#"{"format":"littleguy-run/1","agent":"vesper","session":"chat-42","run":"4bf92f35","trigger":"chat","started_at":"2026-12-07T10:00:00Z","finished_at":"2026-12-07T10:01:30Z","outcome":"error","tools":[{"name":"board__post","calls":2,"errors":1},{"name":"run_code","calls":1}],"error_kinds":["tool_error","model_timeout"]}"#;

const POST: &str = r#"{"format":"board-post/1","board":"widget","thread":"t-12","post":"p-40","author":"vesper","at":"2026-12-07T10:00:00Z","text":"The parser change broke the empty-input case."}"#;

fn nodes(graph: &Graph, kind: NodeKind) -> Vec<&GraphRecord> {
    graph
        .records()
        .iter()
        .filter(|r| matches!(r, GraphRecord::Node { kind: k, .. } if *k == kind))
        .collect()
}

fn summary(record: &GraphRecord) -> &str {
    match record {
        GraphRecord::Node { summary, .. } | GraphRecord::Edge { summary, .. } => summary,
        GraphRecord::Tombstone { .. } => "",
    }
}

#[test]
fn a_run_line_becomes_a_session_a_run_a_turn_and_its_tools() {
    let graph = import_littleguy_runs(RUN).expect("valid run");
    assert_eq!(nodes(&graph, NodeKind::Agent).len(), 1);
    assert_eq!(nodes(&graph, NodeKind::AgentSession).len(), 1);
    assert_eq!(nodes(&graph, NodeKind::AgentTurn).len(), 1);
    let runs = nodes(&graph, NodeKind::AgentRun);
    assert_eq!(runs.len(), 1);
    // The sessions lane parses exactly this template.
    assert_eq!(
        summary(runs[0]),
        "AgentRun outcome=error exit_reason=model_timeout"
    );
    let tools = nodes(&graph, NodeKind::ToolCall);
    assert_eq!(tools.len(), 2);
    let statuses: BTreeSet<_> = tools
        .iter()
        .map(|t| match t {
            GraphRecord::Node {
                tool_name, status, ..
            } => (
                tool_name.clone().unwrap_or_default(),
                status.clone().unwrap_or_default(),
            ),
            _ => unreachable!(),
        })
        .collect();
    assert!(statuses.contains(&("board__post".to_owned(), "failed".to_owned())));
    assert!(statuses.contains(&("run_code".to_owned(), "succeeded".to_owned())));
    for record in graph.records() {
        if let GraphRecord::Node {
            agent_kind, domain, ..
        } = record
        {
            assert_eq!(domain.as_deref(), Some("agent_memory"));
            assert!(agent_kind.is_some());
        }
    }
}

#[test]
fn a_run_writes_no_text_of_the_run() {
    let graph = import_littleguy_runs(RUN).expect("valid run");
    let jsonl = graph.to_jsonl().expect("jsonl");
    // Only the error codes ride in the run text.
    let run = nodes(&graph, NodeKind::AgentRun)[0];
    let GraphRecord::Node { text, .. } = run else {
        unreachable!()
    };
    assert_eq!(text.as_deref(), Some("model_timeout,tool_error"));
    assert!(!jsonl.contains("prompt"));
}

#[test]
fn the_same_batch_writes_the_same_records_whatever_its_spacing() {
    let once = import_littleguy_runs(RUN).unwrap().to_jsonl().unwrap();
    let again = import_littleguy_runs(&format!("\n{RUN}\n\n"))
        .unwrap()
        .to_jsonl()
        .unwrap();
    assert_eq!(once, again);
    let value: Value = serde_json::from_str(RUN).unwrap();
    let spaced = serde_json::to_string_pretty(&value)
        .unwrap()
        .replace('\n', " ");
    let spaced = import_littleguy_runs(&spaced).unwrap().to_jsonl().unwrap();
    assert_eq!(once, spaced);
}

#[test]
fn a_run_and_a_write_of_one_agent_meet_on_one_agent_node() {
    let graph = import_littleguy_runs(RUN).unwrap();
    let GraphRecord::Node { id, .. } = nodes(&graph, NodeKind::Agent)[0] else {
        unreachable!()
    };
    let board = import_board_posts(POST).unwrap();
    let GraphRecord::Node { id: written, .. } = nodes(&board, NodeKind::Agent)[0] else {
        unreachable!()
    };
    assert_eq!(id, written);
}

fn refused(text: &str) -> FeedLineError {
    import_littleguy_runs(text).expect_err("refused")
}

fn with(field: &str, value: &Value) -> String {
    let mut line: Value = serde_json::from_str(RUN).unwrap();
    line[field] = value.clone();
    line.to_string()
}

#[test]
fn a_run_line_that_breaks_a_rule_names_its_line_and_field() {
    let error = refused(&format!("{RUN}\n{}", with("prompt", &json!("hi"))));
    assert_eq!((error.line, error.field.as_str()), (2, "prompt"));
    assert_eq!(refused(&with("outcome", &json!("maybe"))).field, "outcome");
    assert_eq!(refused(&with("agent", &json!("Vesper"))).field, "agent");
    assert_eq!(
        refused(&with("format", &json!("littleguy-run/2"))).field,
        "format"
    );
    assert_eq!(
        refused(&with("finished_at", &json!("2026-12-07T09:00:00Z"))).field,
        "finished_at"
    );
    assert_eq!(
        refused(&with("started_at", &json!("yesterday"))).field,
        "started_at"
    );
    assert_eq!(
        refused(&with("tools", &json!([{"name":"x","calls":1,"errors":2}]))).field,
        "tools.errors"
    );
    assert_eq!(
        refused(&with("tools", &json!([{"name":"x","calls":0}]))).field,
        "tools.calls"
    );
    assert_eq!(
        refused(&with(
            "tools",
            &json!([{"name":"x","calls":1},{"name":"x","calls":1}])
        ))
        .field,
        "tools.name"
    );
    assert_eq!(
        refused(&with(
            "tools",
            &json!([{"name":"x","calls":1,"input":"secret"}])
        ))
        .field,
        "input"
    );
    assert_eq!(
        refused(&with("error_kinds", &json!(["Bad Kind"]))).field,
        "error_kinds"
    );
    assert_eq!(refused(&with("trigger", &json!("cron"))).field, "trigger");
    assert_eq!(refused("not json").field, "line");
    let missing = refused(r#"{"format":"littleguy-run/1"}"#);
    assert_eq!(missing.problem, "is required");
    assert_eq!(refused(&format!("{RUN}\n{RUN}")).field, "run");
}

#[test]
fn an_error_names_no_value() {
    let error = refused(&with("session", &json!("has space sk-live-SECRET")));
    assert!(!error.to_string().contains("SECRET"));
}

#[test]
fn an_empty_batch_writes_nothing() {
    assert!(import_littleguy_runs("").unwrap().records().is_empty());
    assert!(import_board_posts("\n\n").unwrap().records().is_empty());
}

#[test]
fn a_post_becomes_an_observation_that_relates_to_the_post() {
    let graph = import_board_posts(POST).expect("valid post");
    let artifacts = nodes(&graph, NodeKind::Artifact);
    assert_eq!(artifacts.len(), 1);
    let GraphRecord::Node {
        id: artifact_id,
        source_artifact_path,
        text: artifact_text,
        ..
    } = artifacts[0]
    else {
        unreachable!()
    };
    assert_eq!(
        source_artifact_path.as_deref(),
        Some("zerg-board:widget/t-12/p-40")
    );
    assert!(artifact_text.is_none());
    let observations = nodes(&graph, NodeKind::Observation);
    assert_eq!(observations.len(), 1);
    let GraphRecord::Node {
        text,
        evidence_links,
        agent_id,
        agent_kind,
        session_id,
        source_handle,
        ..
    } = observations[0]
    else {
        unreachable!()
    };
    assert_eq!(
        text.as_deref(),
        Some("The parser change broke the empty-input case.")
    );
    assert_eq!(agent_id.as_deref(), Some("vesper"));
    assert_eq!(agent_kind.as_deref(), Some("littleguy"));
    assert_eq!(session_id.as_deref(), Some("board:widget/t-12"));
    assert_eq!(
        source_handle.as_deref(),
        Some("zerg-board:widget/t-12/p-40")
    );
    let links = evidence_links.as_ref().expect("links");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target_record_id.as_ref(), Some(artifact_id));
    assert_eq!(links[0].relation, EdgeLabel::RelatesTo.as_str());
}

#[test]
fn a_post_text_is_redacted_everywhere() {
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let mut line: Value = serde_json::from_str(POST).unwrap();
    line["text"] = json!(format!("use token {secret} for the push"));
    let jsonl = import_board_posts(&line.to_string())
        .unwrap()
        .to_jsonl()
        .unwrap();
    assert!(!jsonl.contains(secret));
}

#[test]
fn the_same_posts_write_the_same_records() {
    let once = import_board_posts(POST).unwrap().to_jsonl().unwrap();
    let again = import_board_posts(POST).unwrap().to_jsonl().unwrap();
    assert_eq!(once, again);
}

#[test]
fn a_post_line_that_breaks_a_rule_names_its_field() {
    let post = |field: &str, value: Value| {
        let mut line: Value = serde_json::from_str(POST).unwrap();
        line[field] = value;
        import_board_posts(&line.to_string())
            .expect_err("refused")
            .field
    };
    assert_eq!(post("board", json!("a/b")), "board");
    assert_eq!(post("thread", json!("")), "thread");
    assert_eq!(post("author", json!("Not An Agent")), "author");
    assert_eq!(post("at", json!("now")), "at");
    assert_eq!(post("text", json!("   ")), "text");
    assert_eq!(post("text", json!("x".repeat(8001))), "text");
    assert_eq!(post("format", json!("board-post/0")), "format");
    assert_eq!(post("reply_to", json!("p-1")), "reply_to");
    let twice = import_board_posts(&format!("{POST}\n{POST}")).expect_err("twice");
    assert_eq!((twice.line, twice.field.as_str()), (2, "post"));
}

/// Each record ID appears once in `graph`, as the daemon takes a batch
/// only when no ID repeats with another payload.
fn assert_ids_unique(graph: &Graph) {
    let mut seen = BTreeSet::new();
    for record in graph.records() {
        assert!(seen.insert(record.id().to_owned()), "{} twice", record.id());
    }
}

#[test]
fn two_runs_of_one_session_write_one_agent_and_one_session_that_spans_both() {
    let second = RUN
        .replace("4bf92f35", "5c0a1b2d")
        .replace("10:00:00Z", "09:00:00Z")
        .replace("10:01:30Z", "11:00:00Z");
    let graph = import_littleguy_runs(&format!("{RUN}\n{second}")).expect("valid runs");
    assert_ids_unique(&graph);
    assert_eq!(nodes(&graph, NodeKind::AgentRun).len(), 2);
    let sessions = nodes(&graph, NodeKind::AgentSession);
    assert_eq!(sessions.len(), 1);
    let value = serde_json::to_value(sessions[0]).unwrap();
    assert_eq!(value["observed_at"], "2026-12-07T09:00:00Z");
    assert_eq!(value["ingested_at"], "2026-12-07T11:00:00Z");
}

#[test]
fn two_posts_of_one_author_write_one_agent() {
    let second = POST.replace("p-40", "p-41");
    let graph = import_board_posts(&format!("{POST}\n{second}")).expect("valid posts");
    assert_ids_unique(&graph);
    assert_eq!(nodes(&graph, NodeKind::Agent).len(), 1);
}
