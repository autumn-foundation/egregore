//! The traversal edge behind each inline evidence link (issue #550).
//!
//! `docs/schema/agent-memory.md` §5 stores every evidence link twice: inline
//! as an entry in the citing node's `evidence_links` array, and as a graph
//! edge for traversal lanes (`evidence-path`, `sessions`, `blind-spots`,
//! `load-bearing`, `track-record`). Both representations must agree at write
//! time, whatever the transport. The daemon applier, `eg decide` and every
//! ingest (embedded, chunked, dry-run) build that edge here, so a record
//! written by `eg write … --out` + `eg ingest` and the same record written
//! through MCP store the same graph.

use std::collections::BTreeSet;

use crate::ir::{EdgeLabel, EvidenceLink, GraphRecord, TemporalMetadata};

/// Placeholder `valid_time` / `observed_at` on the routing-only temporal
/// metadata of an evidence edge. Only `git_commit` routes the write; the
/// times carry no meaning.
const EVIDENCE_EDGE_ROUTING_TIMESTAMP: &str = "1970-01-01T00:00:00Z";

/// Builds the traversal edge for one evidence link.
///
/// `routing_commit`, when set, is attached as routing-only temporal metadata
/// so the sink links the edge to the target's observation at that commit
/// when the target has several. It never changes the edge ID.
#[must_use]
pub fn evidence_link_edge(
    label: EdgeLabel,
    source: String,
    target: String,
    confidence: Option<String>,
    routing_commit: Option<String>,
) -> GraphRecord {
    let summary = format!("{source} {} (from evidence link)", label.as_str());
    let edge = GraphRecord::agent_memory_edge(label, source, target, confidence, summary);
    match routing_commit {
        Some(git_commit) => edge.with_temporal(TemporalMetadata {
            git_commit,
            git_parent_commits: Vec::new(),
            valid_time: EVIDENCE_EDGE_ROUTING_TIMESTAMP.to_owned(),
            observed_at: EVIDENCE_EDGE_ROUTING_TIMESTAMP.to_owned(),
            author_time: None,
            valid_time_source: None,
        }),
        None => edge,
    }
}

/// True when an inline evidence link with this relation is materialized as an
/// agent-memory edge. The project-only relations are refused inline by the
/// daemon and are written as project edges by their importers instead, so
/// they never get an agent-memory twin here.
const fn synthesizes_edge(label: EdgeLabel) -> bool {
    label.is_evidence_link_label()
        && !matches!(
            label,
            EdgeLabel::ClosesAcceptanceCriterion
                | EdgeLabel::OwnedByTask
                | EdgeLabel::ExternalHandle
                | EdgeLabel::TouchesFile
                | EdgeLabel::MergedAs
                | EdgeLabel::ReviewsCommit
                | EdgeLabel::ReviewedBy
                | EdgeLabel::RequestedReviewFrom
                | EdgeLabel::TransitionsReview
        )
}

/// The edge for one inline link of `source`, or `None` when the link has no
/// edge twin: an unknown or non-evidence relation, or a triple-only link
/// (no `target_record_id`). A triple-only link names no record, so only the
/// daemon, which resolves the triple against the store, can link it.
fn inline_link_edge(source: &str, link: &EvidenceLink) -> Option<GraphRecord> {
    let label = EdgeLabel::from_relation(&link.relation).filter(|l| synthesizes_edge(*l))?;
    let target = link
        .target_record_id
        .as_deref()
        .filter(|target| !target.is_empty())?;
    Some(evidence_link_edge(
        label,
        source.to_owned(),
        target.to_owned(),
        Some(link.confidence.clone()),
        link.as_of_commit.clone(),
    ))
}

/// The §5 traversal edges the batch's inline evidence links require and the
/// batch does not already carry.
///
/// Only agent-memory and verification nodes carry evidence links (the daemon
/// refuses them anywhere else). A node whose ID `skip` accepts is left out:
/// the ingest passes its quarantined records, whose edges must not be
/// written either. An edge whose ID is already in the batch is left out, so
/// a batch that carries its edges (a daemon write, or a re-ingested export)
/// is unchanged. Output is in batch order, each edge once.
#[must_use]
pub fn missing_inline_evidence_edges(
    records: &[GraphRecord],
    skip: &dyn Fn(&str) -> bool,
) -> Vec<GraphRecord> {
    let seen: BTreeSet<&str> = records.iter().map(GraphRecord::id).collect();
    let mut synthesized_ids: BTreeSet<String> = BTreeSet::new();
    let mut edges = Vec::new();
    for record in records {
        let GraphRecord::Node {
            id,
            evidence_links: Some(links),
            ..
        } = record
        else {
            continue;
        };
        if !(id.starts_with("agent_memory:v1:") || id.starts_with("verification:v1:")) || skip(id) {
            continue;
        }
        for link in links {
            let Some(edge) = inline_link_edge(id, link) else {
                continue;
            };
            if seen.contains(edge.id()) || !synthesized_ids.insert(edge.id().to_owned()) {
                continue;
            }
            edges.push(edge);
        }
    }
    edges
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{AGENT_MEMORY_SCHEMA_VERSION, NodeKind};

    fn link(target: Option<&str>, relation: &str, as_of: Option<&str>) -> EvidenceLink {
        EvidenceLink {
            target_record_id: target.map(str::to_owned),
            target_domain: "codegraph".to_owned(),
            relation: relation.to_owned(),
            confidence: "0.9".to_owned(),
            as_of_commit: as_of.map(str::to_owned),
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        }
    }

    fn node(id: &str, links: Vec<EvidenceLink>) -> GraphRecord {
        let mut node = GraphRecord::node(
            id.to_owned(),
            NodeKind::Observation,
            None,
            None,
            None,
            "observation".to_owned(),
        );
        if let GraphRecord::Node {
            evidence_links,
            schema_version,
            ..
        } = &mut node
        {
            *evidence_links = Some(links);
            *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
        }
        node
    }

    #[test]
    fn an_observation_link_gets_its_observes_edge() {
        let obs = node(
            "agent_memory:v1:obs",
            vec![link(Some("codegraph:v1:a"), "OBSERVES", None)],
        );
        let edges = missing_inline_evidence_edges(std::slice::from_ref(&obs), &|_| false);
        assert_eq!(edges.len(), 1);
        let GraphRecord::Edge {
            label,
            source,
            target,
            confidence,
            temporal,
            ..
        } = &edges[0]
        else {
            panic!("expected an edge");
        };
        assert_eq!(*label, EdgeLabel::Observes);
        assert_eq!(source, "agent_memory:v1:obs");
        assert_eq!(target, "codegraph:v1:a");
        assert_eq!(confidence.as_deref(), Some("0.9"));
        assert!(temporal.is_none());
    }

    #[test]
    fn as_of_commit_routes_without_changing_the_edge_id() {
        let plain = evidence_link_edge(
            EdgeLabel::Observes,
            "agent_memory:v1:o".into(),
            "codegraph:v1:a".into(),
            None,
            None,
        );
        let routed = evidence_link_edge(
            EdgeLabel::Observes,
            "agent_memory:v1:o".into(),
            "codegraph:v1:a".into(),
            None,
            Some("abc".into()),
        );
        assert_eq!(plain.id(), routed.id());
        let GraphRecord::Edge { temporal, .. } = routed else {
            panic!("expected an edge");
        };
        assert_eq!(temporal.map(|t| t.git_commit).as_deref(), Some("abc"));
    }

    #[test]
    fn an_edge_already_in_the_batch_is_not_duplicated() {
        let obs = node(
            "agent_memory:v1:obs",
            vec![link(Some("codegraph:v1:a"), "OBSERVES", None)],
        );
        let existing = missing_inline_evidence_edges(std::slice::from_ref(&obs), &|_| false);
        let batch = vec![obs, existing[0].clone()];
        assert!(missing_inline_evidence_edges(&batch, &|_| false).is_empty());
    }

    #[test]
    fn skipped_triple_only_codegraph_and_project_only_links_get_no_edge() {
        let quarantined = node(
            "agent_memory:v1:q",
            vec![link(Some("codegraph:v1:a"), "OBSERVES", None)],
        );
        let triple = node("agent_memory:v1:t", vec![link(None, "OBSERVES", None)]);
        let project_only = node(
            "agent_memory:v1:p",
            vec![link(Some("project:v1:x"), "OWNED_BY_TASK", None)],
        );
        let unknown = node(
            "agent_memory:v1:u",
            vec![link(Some("codegraph:v1:a"), "CALLS", None)],
        );
        let codegraph = node(
            "codegraph:v1:c",
            vec![link(Some("codegraph:v1:a"), "OBSERVES", None)],
        );
        let batch = vec![quarantined, triple, project_only, unknown, codegraph];
        let edges = missing_inline_evidence_edges(&batch, &|id| id == "agent_memory:v1:q");
        assert!(edges.is_empty(), "{edges:?}");
    }

    #[test]
    fn duplicate_links_to_one_target_yield_one_edge() {
        let obs = node(
            "agent_memory:v1:obs",
            vec![
                link(Some("codegraph:v1:a"), "OBSERVES", Some("c1")),
                link(Some("codegraph:v1:a"), "OBSERVES", Some("c2")),
            ],
        );
        let edges = missing_inline_evidence_edges(std::slice::from_ref(&obs), &|_| false);
        assert_eq!(edges.len(), 1);
    }
}
