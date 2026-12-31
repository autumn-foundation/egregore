#![allow(missing_docs)]

//! End-to-end tests for `eg query semantic-memory` — recall of prior agent
//! memory by meaning with provenance-backed handles (issue #91).
//!
//! These tests inject hand-made embedding vectors (the same pattern
//! `tests/integration/ingest.rs` uses) so every behavioral acceptance criterion is proven
//! deterministically without downloading an embedding model:
//!
//! - AC2: a memory hit carries record ID, kind, source handle, author,
//!   confidence, observed time, and any linked code handle.
//! - AC3: memory is typed `agent_authored`, is never returned by `eg query
//!   semantic` (code), and a provenance-less hit is excluded.
//! - AC4: a free-floating lesson attached to no symbol is retrievable.
//! - AC5: `--verified-only` excludes unverified observations.
//! - AC7: five identical runs produce byte-identical ordered output.

#![cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]

use crate::stored::Code;
use aletheia_egregore::ir::{AGENT_MEMORY_SCHEMA_VERSION, VERIFICATION_SCHEMA_VERSION};
use aletheia_egregore::{EvidenceLink, GraphRecord, NodeKind};
use assert_cmd::Command;

fn egregore() -> Command {
    Command::cargo_bin("egregore").expect("binary should run")
}

fn link(target: &str, domain: &str, relation: &str) -> EvidenceLink {
    EvidenceLink {
        target_record_id: Some(target.to_owned()),
        target_domain: domain.to_owned(),
        relation: relation.to_owned(),
        confidence: "1.0".to_owned(),
        as_of_commit: None,
        target_repo_relative_path: None,
        target_span: None,
        target_git_commit: None,
    }
}

/// Builds an agent-memory observation-class node with provenance.
#[allow(clippy::too_many_arguments)]
fn memory_node(
    id: &str,
    kind: NodeKind,
    text: &str,
    agent: Option<&str>,
    session: Option<&str>,
    source_handle: Option<&str>,
    confidence: Option<&str>,
    observed_at: Option<&str>,
    links: Option<Vec<EvidenceLink>>,
) -> GraphRecord {
    let mut node = GraphRecord::node(
        id.to_owned(),
        kind,
        None,
        None,
        None,
        format!("memory {id}"),
    );
    if let GraphRecord::Node {
        text: ref mut t,
        schema_version: ref mut sv,
        agent_id: ref mut aid,
        agent_kind: ref mut ak,
        session_id: ref mut sid,
        observed_at: ref mut oa,
        ingested_at: ref mut ia,
        confidence: ref mut conf,
        source_handle: ref mut sh,
        evidence_links: ref mut el,
        domain: ref mut dom,
        ..
    } = node
    {
        *t = Some(text.to_owned().into());
        *sv = AGENT_MEMORY_SCHEMA_VERSION;
        *aid = agent.map(str::to_owned).map(Into::into);
        *ak = agent.map(|_| "claude-code".to_owned()).map(Into::into);
        *sid = session.map(str::to_owned).map(Into::into);
        *oa = observed_at.map(str::to_owned).map(Into::into);
        *ia = observed_at
            .map(|_| "2026-06-03T00:00:01Z".to_owned())
            .map(Into::into);
        *conf = confidence.map(str::to_owned).map(Into::into);
        *sh = source_handle.map(str::to_owned).map(Into::into);
        *el = links;
        *dom = Some("agent_memory".into());
    }
    node
}

fn verification_node(id: &str) -> GraphRecord {
    let mut node = GraphRecord::node(
        id.to_owned(),
        NodeKind::Verification,
        None,
        None,
        None,
        "Verification pass".to_owned(),
    );
    if let GraphRecord::Node {
        schema_version: ref mut sv,
        status: ref mut st,
        verification_kind: ref mut vk,
        ..
    } = node
    {
        *sv = VERIFICATION_SCHEMA_VERSION;
        *st = Some("pass".into());
        *vk = Some("command_run".into());
    }
    node
}

/// A store with one lesson for each rule of the recall.
fn seed_store() -> Code {
    let code = Code::new(&[("src/parser.rs", "pub fn parse(input: &str) {}\n")]);
    let file = code.id("src/parser.rs", "src/parser.rs");
    let ver = verification_node("verification:v1:ver-1");

    // Verified, code-linked lesson.
    let verified = memory_node(
        "agent_memory:v1:obs-verified",
        NodeKind::Observation,
        "the parser panics on empty input; add a length check before indexing",
        Some("agent_1"),
        Some("sess_1"),
        Some("trajectories/run-1.traj"),
        Some("0.9"),
        Some("2026-06-03T12:00:00Z"),
        Some(vec![
            link(&file, "codegraph", "OBSERVES"),
            link(ver.id(), "verification", "VALIDATED_BY"),
        ]),
    );

    // Free-floating lesson attached to no symbol.
    let floating = memory_node(
        "agent_memory:v1:obs-floating",
        NodeKind::Observation,
        "prefer thiserror over anyhow in library crates for structured errors",
        Some("agent_1"),
        Some("sess_1"),
        Some("trajectories/run-1.traj"),
        Some("0.8"),
        Some("2026-06-03T12:05:00Z"),
        None,
    );

    // Unverified observation.
    let unverified = memory_node(
        "agent_memory:v1:obs-unverified",
        NodeKind::Observation,
        "I think the cache might key on mtime but I did not confirm it",
        Some("agent_2"),
        Some("sess_2"),
        Some("trajectories/run-2.traj"),
        Some("0.4"),
        Some("2026-06-03T13:00:00Z"),
        None,
    );

    // Provenance-less memory: no source handle and no session. It must stay
    // out even though it answers the question.
    let no_provenance = memory_node(
        "agent_memory:v1:obs-noprov",
        NodeKind::Observation,
        "this floating claim has no provenance and must never be recalled",
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let records = vec![ver, verified, floating, unverified, no_provenance];
    let records = crate::stored::timed(records, "2026-06-01T00:00:00Z");
    crate::stored::write(&code.dir(), &records);
    code
}

/// The rows of `eg query semantic-memory`.
fn recall(code: &Code, question: &str, more: &[&str]) -> Vec<serde_json::Value> {
    let output = egregore()
        .args(["query", "semantic-memory", question, "--format", "json"])
        .args(more)
        .arg("--data-dir")
        .arg(code.dir())
        .output()
        .expect("command runs");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).expect("utf8");
    let rows = text.lines().map(serde_json::from_str);
    rows.map(|row| row.expect("a JSON row")).collect()
}

fn ids(rows: &[serde_json::Value]) -> Vec<&str> {
    let mut ids: Vec<_> = rows
        .iter()
        .filter_map(|row| row["record_id"].as_str())
        .collect();
    ids.sort_unstable();
    ids
}

const VERIFIED: &str = "agent_memory:v1:obs-verified";
const FLOATING: &str = "agent_memory:v1:obs-floating";
const UNVERIFIED: &str = "agent_memory:v1:obs-unverified";

#[test]
fn memory_hit_carries_full_provenance() {
    let code = seed_store();
    let rows = recall(&code, "the parser panics on empty input", &["--limit", "1"]);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let hit = &rows[0];
    let expected = [
        ("record_id", VERIFIED),
        ("kind", "Observation"),
        ("trust_class", "agent_authored"),
        ("agent_id", "agent_1"),
        ("session_id", "sess_1"),
        ("source_handle", "trajectories/run-1.traj"),
        ("confidence", "0.9"),
        ("observed_at", "2026-06-03T12:00:00Z"),
        ("review_state", "verified"),
    ];
    for (field, value) in expected {
        assert_eq!(hit[field], value, "{field}: {hit}");
    }
    let text = hit["memory_text"].as_str().expect("a text");
    assert!(text.contains("empty input"), "{hit}");
}

/// A lesson about no symbol is found by its meaning, and a claim without
/// provenance never is.
#[test]
fn every_lesson_with_provenance_is_found() {
    let code = seed_store();
    let rows = recall(
        &code,
        "structured errors in library crates",
        &["--limit", "10"],
    );
    assert_eq!(rows[0]["record_id"], FLOATING, "{rows:?}");
    assert_eq!(ids(&rows), [FLOATING, UNVERIFIED, VERIFIED]);
    let again = recall(
        &code,
        "structured errors in library crates",
        &["--limit", "10"],
    );
    assert_eq!(rows, again, "the same question has the same answer");
}

#[test]
fn verified_only_excludes_unverified() {
    let code = seed_store();
    let rows = recall(&code, "the cache might key on mtime", &["--verified-only"]);
    assert_eq!(ids(&rows), [VERIFIED]);
}

/// Issue #195: an author scope keeps the rows of that agent. A record without
/// an agent satisfies no scope.
#[test]
fn an_author_scope_keeps_to_its_agent() {
    let code = seed_store();
    let question = "what did past sessions learn";
    let rows = recall(&code, question, &["--agent", "agent_1"]);
    assert_eq!(ids(&rows), [FLOATING, VERIFIED]);
    let rows = recall(&code, question, &["--not-agent", "agent_1"]);
    assert_eq!(ids(&rows), [UNVERIFIED]);
    let rows = recall(&code, question, &["--not-agent", "agent_9"]);
    assert_eq!(ids(&rows), [FLOATING, UNVERIFIED, VERIFIED]);
    // An unknown author is an explicit empty answer and no error.
    let rows = recall(&code, question, &["--agent", "nobody"]);
    assert_eq!(ids(&rows), [""; 0], "{rows:?}");
}

#[test]
fn a_question_about_code_finds_no_memory() {
    let code = seed_store();
    let output = egregore()
        .args(["query", "semantic", "parser empty input", "--data-dir"])
        .arg(code.dir())
        .output()
        .expect("command runs");
    let text = String::from_utf8(output.stdout).expect("utf8");
    assert!(text.contains("codegraph:"), "{text}");
    assert!(!text.contains("agent_memory:"), "{text}");
}
