//! The two input formats that zerg feeds to an index (ADR 0008).
//!
//! - `littleguy-run/1` (`docs/schema/littleguy-run.md`): what a run of an
//!   agent did. It carries no prompt and no tool text.
//! - `board-post/1` (`docs/schema/board-post.md`): what an agent posted on
//!   a board of its owner.
//!
//! Both readers are pure. They take the text of a batch and answer the
//! graph records, or the first line that breaks a rule. A batch that
//! breaks a rule writes nothing. Every record of a line is a function of
//! that line alone, so a batch sent twice writes the same records.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    evidence::{EvidenceProvenance, ObservationRequest, build_observation_records_with_producer},
    ir::{
        AGENT_MEMORY_SCHEMA_VERSION, EvidenceLink, Graph, GraphRecord, Producer, ProducerKind,
        agent_memory_stable_id,
    },
};

/// The `format` value of a run line.
pub const RUN_FORMAT: &str = "littleguy-run/1";

/// The `format` value of a board post line.
pub const BOARD_FORMAT: &str = "board-post/1";

/// The `agent_kind` of every record that a feed writes for an agent.
pub const LITTLEGUY_AGENT_KIND: &str = "littleguy";

/// The agent id that the feed writes its own records under.
const FEED_AGENT: &str = "zerg-feed";

/// The importer id of the run reader.
pub const RUN_IMPORTER_ID: &str = "littleguy-run-importer";

/// The importer id of the board reader.
pub const BOARD_IMPORTER_ID: &str = "board-post-importer";

/// The version of both readers.
pub const IMPORTER_VERSION: &str = "1";

const MAX_TOOLS: usize = 64;
const MAX_ERROR_KINDS: usize = 16;
const MAX_POST_CHARS: usize = 8000;

/// Why a batch is refused. It names the line and the field, never a value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {field} {problem}")]
pub struct FeedLineError {
    /// The line number, from 1.
    pub line: usize,
    /// The field that breaks a rule, or `line` for the whole line.
    pub field: String,
    /// What is wrong.
    pub problem: &'static str,
}

impl FeedLineError {
    /// An error of the whole batch, with no one line to name: line 0.
    #[must_use]
    pub fn batch(field: impl Into<String>, problem: &'static str) -> Self {
        Self::new(0, field, problem)
    }

    fn new(line: usize, field: impl Into<String>, problem: &'static str) -> Self {
        Self {
            line,
            field: field.into(),
            problem,
        }
    }
}

// ── Field rules ───────────────────────────────────────────────────────────────

/// Whether `value` is an agent name: 1 to 64 of `a-z`, `0-9`, `-`, `_`, `.`.
#[must_use]
pub fn agent_name_ok(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

fn token_ok(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

fn code_ok(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

fn instant(
    line: usize,
    field: &str,
    value: &str,
) -> Result<chrono::DateTime<chrono::FixedOffset>, FeedLineError> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map_err(|_| FeedLineError::new(line, field, "is not an RFC 3339 time"))
}

fn check(ok: bool, line: usize, field: &str, problem: &'static str) -> Result<(), FeedLineError> {
    if ok {
        Ok(())
    } else {
        Err(FeedLineError::new(line, field, problem))
    }
}

/// The lines of a batch that hold a record, with their numbers. A line is
/// read as JSON, then as `T`, so an unknown key is refused by name.
fn parse_lines<T: for<'de> Deserialize<'de>>(
    text: &str,
) -> Result<Vec<(usize, T, String)>, FeedLineError> {
    let mut out = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(raw)
            .map_err(|_| FeedLineError::new(number, "line", "is not a JSON object"))?;
        // The canonical form keys the source hash, so the spacing of a
        // writer never moves a record id.
        let canonical = value.to_string();
        let parsed = serde_json::from_value::<T>(value).map_err(|error| {
            let message = error.to_string();
            let field = message
                .split('`')
                .nth(1)
                .filter(|_| {
                    message.starts_with("unknown field") || message.starts_with("missing field")
                })
                .unwrap_or("line")
                .to_owned();
            let problem = if message.starts_with("unknown field") {
                "is not a field of this format"
            } else if message.starts_with("missing field") {
                "is required"
            } else {
                "has the wrong type"
            };
            FeedLineError::new(number, field, problem)
        })?;
        out.push((number, parsed, canonical));
    }
    Ok(out)
}

fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn record(value: Value) -> GraphRecord {
    // Each value below is built from a fixed shape of known fields, so it
    // always reads back as a record. A shape error is a bug in this file,
    // and the tests read every shape.
    serde_json::from_value(value).unwrap_or_else(|error| {
        unreachable!("feed record shape: {error}");
    })
}

fn edge(label: &str, source: &str, target: &str, summary: &str) -> GraphRecord {
    record(json!({
        "record_type": "edge",
        "id": agent_memory_stable_id(&["edge", label, source, target]),
        "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
        "label": label,
        "source": source,
        "target": target,
        "summary": summary,
    }))
}

// ── littleguy-run/1 ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunLine {
    format: String,
    agent: String,
    session: String,
    run: String,
    #[serde(default)]
    trigger: Option<String>,
    started_at: String,
    finished_at: String,
    outcome: String,
    #[serde(default)]
    tools: Vec<ToolLine>,
    #[serde(default)]
    error_kinds: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolLine {
    name: String,
    calls: u64,
    #[serde(default)]
    errors: u64,
}

fn check_run(line: usize, run: &RunLine) -> Result<(), FeedLineError> {
    check(
        run.format == RUN_FORMAT,
        line,
        "format",
        "is not littleguy-run/1",
    )?;
    check(
        agent_name_ok(&run.agent),
        line,
        "agent",
        "is not an agent name",
    )?;
    check(
        token_ok(&run.session, 128),
        line,
        "session",
        "is not 1 to 128 printable characters",
    )?;
    check(
        token_ok(&run.run, 128),
        line,
        "run",
        "is not 1 to 128 printable characters",
    )?;
    check(
        run.trigger
            .as_deref()
            .is_none_or(|t| matches!(t, "chat" | "tick" | "wake" | "other")),
        line,
        "trigger",
        "is not chat, tick, wake or other",
    )?;
    let started = instant(line, "started_at", &run.started_at)?;
    let finished = instant(line, "finished_at", &run.finished_at)?;
    check(
        finished >= started,
        line,
        "finished_at",
        "is before started_at",
    )?;
    check(
        matches!(run.outcome.as_str(), "ok" | "error" | "cancelled"),
        line,
        "outcome",
        "is not ok, error or cancelled",
    )?;
    check(
        run.tools.len() <= MAX_TOOLS,
        line,
        "tools",
        "has more than 64 entries",
    )?;
    let mut names = BTreeSet::new();
    for tool in &run.tools {
        check(
            token_ok(&tool.name, 64),
            line,
            "tools.name",
            "is not 1 to 64 printable characters",
        )?;
        check(
            names.insert(tool.name.as_str()),
            line,
            "tools.name",
            "appears twice",
        )?;
        check(tool.calls >= 1, line, "tools.calls", "is not 1 or more")?;
        check(
            tool.errors <= tool.calls,
            line,
            "tools.errors",
            "is more than calls",
        )?;
    }
    check(
        run.error_kinds.len() <= MAX_ERROR_KINDS,
        line,
        "error_kinds",
        "has more than 16 entries",
    )?;
    for kind in &run.error_kinds {
        check(
            code_ok(kind),
            line,
            "error_kinds",
            "holds a code that is not a-z, 0-9, _, . or -",
        )?;
    }
    Ok(())
}

/// What every node of one run line shares.
struct RunCtx<'a> {
    run: &'a RunLine,
    session_id: String,
    source_path: String,
    source_hash: String,
}

impl RunCtx<'_> {
    fn node(&self, id: &str, kind: &str, summary: &str, extra: Value) -> GraphRecord {
        let mut value = json!({
            "record_type": "node",
            "id": id,
            "kind": kind,
            "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
            "agent_id": self.run.agent,
            "agent_kind": LITTLEGUY_AGENT_KIND,
            "session_id": self.session_id,
            "observed_at": self.run.started_at,
            "ingested_at": self.run.finished_at,
            "source_handle": format!("{}:{}", self.source_path, self.source_hash),
            "summary": summary,
            "domain": "agent_memory",
            "importer_id": RUN_IMPORTER_ID,
            "importer_version": IMPORTER_VERSION,
            "source_artifact_path": self.source_path,
            "source_artifact_hash": self.source_hash,
        });
        if let (Some(target), Value::Object(fields)) = (value.as_object_mut(), extra) {
            target.extend(fields);
        }
        record(value)
    }
}

/// Reads a `littleguy-run/1` batch into agent-memory records.
///
/// # Errors
///
/// Returns the first line that breaks a rule of the format.
pub fn import_littleguy_runs(text: &str) -> Result<Graph, FeedLineError> {
    let lines = parse_lines::<RunLine>(text)?;
    let mut seen = BTreeSet::new();
    // A session spans the runs of the batch: its first start and its last
    // end. So each run writes the same session node.
    let mut spans: BTreeMap<(&str, &str), (Bound<'_>, Bound<'_>)> = BTreeMap::new();
    for (number, run, _) in &lines {
        check_run(*number, run)?;
        check(
            seen.insert((run.agent.clone(), run.run.clone())),
            *number,
            "run",
            "appears twice for this agent",
        )?;
        let start = (
            instant(*number, "started_at", &run.started_at)?,
            run.started_at.as_str(),
        );
        let end = (
            instant(*number, "finished_at", &run.finished_at)?,
            run.finished_at.as_str(),
        );
        spans
            .entry((run.agent.as_str(), run.session.as_str()))
            .and_modify(|(first, last)| {
                if start.0 < first.0 {
                    *first = start;
                }
                if end.0 > last.0 {
                    *last = end;
                }
            })
            .or_insert((start, end));
    }
    let mut graph = Graph::new();
    for (_, run, canonical) in &lines {
        let span = spans
            .get(&(run.agent.as_str(), run.session.as_str()))
            .map_or(
                (run.started_at.as_str(), run.finished_at.as_str()),
                |(first, last)| (first.1, last.1),
            );
        push_run(&mut graph, run, canonical, span);
    }
    Ok(unique(&graph))
}

/// A parsed time with the text it came from.
type Bound<'a> = (chrono::DateTime<chrono::FixedOffset>, &'a str);

/// `graph` with each record once. Two lines of one batch share records,
/// such as the agent of two runs or the author of two posts. Each copy is
/// the same record, and the write path refuses a batch that repeats an ID.
fn unique(graph: &Graph) -> Graph {
    let mut seen = BTreeSet::new();
    let mut out = Graph::new();
    for record in graph.records() {
        if seen.insert(record.id().to_owned()) {
            out.push(record.clone());
        }
    }
    out
}

fn push_run(graph: &mut Graph, run: &RunLine, canonical: &str, session_span: (&str, &str)) {
    let agent_id = agent_memory_stable_id(&["node", "agent", &run.agent, LITTLEGUY_AGENT_KIND]);
    let session_id = agent_memory_stable_id(&[
        "node",
        "agent_session",
        RUN_IMPORTER_ID,
        &run.agent,
        &run.session,
    ]);
    let run_id =
        agent_memory_stable_id(&["node", "agent_run", RUN_IMPORTER_ID, &run.agent, &run.run]);
    let turn_id = agent_memory_stable_id(&["node", "agent_turn", &run_id, "0"]);
    let ctx = RunCtx {
        run,
        session_id: session_id.clone(),
        source_path: format!("littleguy-run:{}/{}", run.agent, run.run),
        source_hash: blake3_hex(canonical.as_bytes()),
    };

    // The agent node keeps the shape of `eg write observation`, so a run
    // and a write of the same agent meet on one node.
    graph.push(record(json!({
        "record_type": "node",
        "id": agent_id,
        "kind": "Agent",
        "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
        "name": run.agent,
        "agent_id": run.agent,
        "agent_kind": LITTLEGUY_AGENT_KIND,
        "summary": format!("Agent {} ({LITTLEGUY_AGENT_KIND})", run.agent),
        "domain": "agent_memory",
    })));

    // A session spans many runs, so its payload names no run.
    graph.push(record(json!({
        "record_type": "node",
        "id": session_id,
        "kind": "AgentSession",
        "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
        "name": format!("{} session {}", run.agent, run.session),
        "agent_id": run.agent,
        "agent_kind": LITTLEGUY_AGENT_KIND,
        "session_id": run.session,
        // A later batch of the session writes a newer version of the node.
        "observed_at": session_span.0,
        "ingested_at": session_span.1,
        "summary": format!("AgentSession {} of {}", run.session, run.agent),
        "domain": "agent_memory",
        "importer_id": RUN_IMPORTER_ID,
        "importer_version": IMPORTER_VERSION,
    })));
    graph.push(edge(
        "SESSION_OF",
        &session_id,
        &agent_id,
        "AgentSession belongs to Agent",
    ));

    let mut kinds: Vec<&str> = run.error_kinds.iter().map(String::as_str).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let exit_reason = kinds.first().copied().unwrap_or("none");
    let trigger = run.trigger.as_deref().unwrap_or("other");
    graph.push(ctx.node(
        &run_id,
        "AgentRun",
        &format!("AgentRun outcome={} exit_reason={exit_reason}", run.outcome),
        json!({
            "name": format!("{} run {} ({trigger})", run.agent, run.run),
            "text": kinds.join(","),
            "agent_kind": LITTLEGUY_AGENT_KIND,
            "started_at": run.started_at,
            "finished_at": run.finished_at,
        }),
    ));
    graph.push(edge(
        "SESSION_OF",
        &run_id,
        &session_id,
        "AgentRun belongs to AgentSession",
    ));

    graph.push(ctx.node(
        &turn_id,
        "AgentTurn",
        "AgentTurn 0",
        json!({ "turn_index": 0 }),
    ));
    graph.push(edge(
        "AUTHORED_BY",
        &turn_id,
        &run_id,
        "AgentTurn 0 belongs to AgentRun",
    ));

    push_tools(graph, &ctx, &turn_id);
}

/// One `ToolCall` per tool name of the run, each `AUTHORED_BY` the turn.
fn push_tools(graph: &mut Graph, ctx: &RunCtx<'_>, turn_id: &str) {
    for tool in &ctx.run.tools {
        let tool_id = agent_memory_stable_id(&["node", "tool_call", turn_id, &tool.name]);
        let summary = format!("{} calls, {} errors", tool.calls, tool.errors);
        let status = if tool.errors > 0 {
            "failed"
        } else {
            "succeeded"
        };
        graph.push(ctx.node(
            &tool_id,
            "ToolCall",
            &format!("ToolCall {} x{}", tool.name, tool.calls),
            json!({
                "linked_turn_id": turn_id,
                "tool_name": tool.name,
                "tool_kind": "other",
                "arguments_summary": summary,
                "arguments_handle": {
                    "inline": summary,
                    "hash": blake3_hex(summary.as_bytes()),
                    "bytes": summary.len(),
                },
                "started_at": ctx.run.started_at,
                "finished_at": ctx.run.finished_at,
                "status": status,
            }),
        ));
        graph.push(edge(
            "AUTHORED_BY",
            &tool_id,
            turn_id,
            "ToolCall belongs to AgentTurn",
        ));
    }
}

// ── board-post/1 ──────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PostLine {
    format: String,
    board: String,
    thread: String,
    post: String,
    author: String,
    at: String,
    text: String,
}

fn part_ok(value: &str) -> bool {
    token_ok(value, 128) && !value.contains('/')
}

fn check_post(line: usize, post: &PostLine) -> Result<(), FeedLineError> {
    check(
        post.format == BOARD_FORMAT,
        line,
        "format",
        "is not board-post/1",
    )?;
    for (field, value) in [
        ("board", &post.board),
        ("thread", &post.thread),
        ("post", &post.post),
    ] {
        check(
            part_ok(value),
            line,
            field,
            "is not 1 to 128 printable characters without /",
        )?;
    }
    check(
        agent_name_ok(&post.author),
        line,
        "author",
        "is not an agent name",
    )?;
    instant(line, "at", &post.at)?;
    let chars = post.text.chars().count();
    check(
        (1..=MAX_POST_CHARS).contains(&chars) && !post.text.trim().is_empty(),
        line,
        "text",
        "is not 1 to 8000 characters",
    )?;
    Ok(())
}

fn board_producer(at: &str) -> Producer {
    Producer {
        egregore_version: env!("CARGO_PKG_VERSION").to_owned(),
        egregore_git: None,
        producer_kind: ProducerKind::ObservationWriter,
        producer_components: std::collections::BTreeMap::from([
            ("transport".to_owned(), "board-feed".to_owned()),
            ("importer_id".to_owned(), BOARD_IMPORTER_ID.to_owned()),
            ("source_format_version".to_owned(), BOARD_FORMAT.to_owned()),
        ]),
        // The post time, not the wall clock: a batch sent twice must write
        // the same records.
        producer_started_at: at.to_owned(),
    }
}

/// Reads a `board-post/1` batch into agent-memory records.
///
/// # Errors
///
/// Returns the first line that breaks a rule of the format.
pub fn import_board_posts(text: &str) -> Result<Graph, FeedLineError> {
    let lines = parse_lines::<PostLine>(text)?;
    let mut graph = Graph::new();
    let mut seen = BTreeSet::new();
    for (number, post, _canonical) in &lines {
        check_post(*number, post)?;
        check(
            seen.insert((post.board.clone(), post.thread.clone(), post.post.clone())),
            *number,
            "post",
            "appears twice in this thread",
        )?;
        push_post(&mut graph, *number, post)?;
    }
    Ok(unique(&graph))
}

fn push_post(graph: &mut Graph, number: usize, post: &PostLine) -> Result<(), FeedLineError> {
    let handle = format!("zerg-board:{}/{}/{}", post.board, post.thread, post.post);
    let redacted = crate::redaction::redact_value(&post.text);
    let artifact_id = agent_memory_stable_id(&[
        "node",
        "artifact",
        "zerg-board",
        &post.board,
        &post.thread,
        &post.post,
    ]);
    graph.push(record(json!({
        "record_type": "node",
        "id": artifact_id,
        "kind": "Artifact",
        "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
        "name": format!("board post {}/{}/{}", post.board, post.thread, post.post),
        "agent_id": FEED_AGENT,
        "agent_kind": "other",
        "session_id": "board-feed",
        "observed_at": post.at,
        "ingested_at": post.at,
        "source_handle": handle,
        "summary": format!("Board post {}/{}/{} by {}", post.board, post.thread, post.post, post.author),
        "domain": "agent_memory",
        "importer_id": BOARD_IMPORTER_ID,
        "importer_version": IMPORTER_VERSION,
        "source_artifact_path": handle,
        "source_artifact_hash": blake3_hex(redacted.as_bytes()),
    })));
    let request = ObservationRequest {
        provenance: EvidenceProvenance {
            agent_id: post.author.clone(),
            agent_kind: LITTLEGUY_AGENT_KIND.to_owned(),
            session_id: format!("board:{}/{}", post.board, post.thread),
            observed_at: post.at.clone(),
            source_handle: Some(handle),
        },
        text: post.text.clone(),
        confidence: 1.0,
        evidence_links: vec![EvidenceLink {
            target_record_id: Some(artifact_id),
            target_domain: "agent_memory".to_owned(),
            relation: "RELATES_TO".to_owned(),
            confidence: "1.0".to_owned(),
            as_of_commit: None,
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        }],
        supersession: None,
    };
    let outcome = build_observation_records_with_producer(&request, &board_producer(&post.at))
        .map_err(|error| {
            FeedLineError::new(
                number,
                error.field,
                "is refused by the observation contract",
            )
        })?;
    for record in outcome.records {
        graph.push(record);
    }
    Ok(())
}

mod spans;
pub use spans::{
    MAX_HISTOGRAM_INDEX, SPAN_FORMAT, VALID_TIME_SOURCE_SPAN_HOUR, import_span_rollups,
    pick_name_ok, pick_repository_id, span_bucket_id, span_bucket_records, span_signature_id,
};

#[cfg(test)]
mod tests;
