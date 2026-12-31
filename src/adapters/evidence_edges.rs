//! The traversal edge behind each inline evidence link (issue #550).
//!
//! `docs/schema/agent-memory.md` §5 stores every evidence link twice: inline
//! as an entry in the citing node's `evidence_links` array, and as a graph
//! edge for traversal lanes (`evidence-path`, `sessions`, `blind-spots`,
//! `load-bearing`, `track-record`). Both representations must agree at write
//! time, whatever the transport. The write path, `eg decide` and every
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
        Some(git_commit) => edge.with_temporal(routing_temporal(git_commit)),
        None => edge,
    }
}

/// The commit of the current observation among `observations`: the newest
/// by `(valid_time, observed_at, git_commit)`, times compared as UTC instants
/// (scan-history keeps each commit's offset, so text order can lie). An
/// unparseable time sorts lowest. This is the one rule the write path
/// (issue #560) and ingest (issue #550) use to route an evidence edge that
/// names no commit to a target held at several commits.
#[must_use]
pub fn newest_observation_commit<'a>(
    observations: impl Iterator<Item = &'a TemporalMetadata>,
) -> Option<&'a str> {
    let instant = |raw: &str| {
        chrono::DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|t| t.with_timezone(&chrono::Utc))
    };
    observations
        .max_by_key(|t| {
            (
                instant(&t.valid_time),
                instant(&t.observed_at),
                t.git_commit.as_str(),
            )
        })
        .map(|t| t.git_commit.as_str())
}

/// Routing-only temporal metadata for an evidence edge: only `git_commit`
/// means anything.
#[must_use]
pub fn routing_temporal(git_commit: String) -> TemporalMetadata {
    TemporalMetadata {
        git_commit,
        git_parent_commits: Vec::new(),
        valid_time: EVIDENCE_EDGE_ROUTING_TIMESTAMP.to_owned(),
        observed_at: EVIDENCE_EDGE_ROUTING_TIMESTAMP.to_owned(),
        author_time: None,
        valid_time_source: None,
    }
}

/// True when an inline evidence link with this relation is materialized as an
/// agent-memory edge. The project-only relations are refused inline by the
/// write path and are written as project edges by their importers instead, so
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

/// The commit an inline link routes its edge to: its `as_of_commit`, else
/// the `target_git_commit` of a triple the write path canonicalized (it fills
/// `target_record_id` and keeps the triple's commit as the route).
fn routing_commit(link: &EvidenceLink) -> Option<&str> {
    link.as_of_commit
        .as_deref()
        .or(link.target_git_commit.as_deref())
}

/// The edge for one inline link of `source`, or `None` when the link has no
/// edge twin: an unknown or non-evidence relation, or a triple-only link
/// (no `target_record_id`). A triple-only link names no record, so only the
/// write path, which resolves the triple against the store, can link it.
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
        routing_commit(link).map(str::to_owned),
    ))
}

/// The §5 traversal edges the batch's inline evidence links require and the
/// batch does not already carry.
///
/// Only agent-memory and verification nodes carry evidence links (the write path
/// refuses them anywhere else). A node whose ID `skip` accepts is left out:
/// the ingest passes its quarantined records, whose edges must not be
/// written either. An edge whose ID is already in the batch is left out, so
/// a batch that carries its edges (an `eg decide` write, or a re-ingested export)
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

/// Stable code of the ingest diagnostic for two inline links of one record
/// that map to the same traversal edge but disagree on confidence or
/// `as_of_commit` (issue #550). The write path refuses the same pair.
pub const CONFLICTING_EVIDENCE_LINKS_CODE: &str = "conflicting_evidence_links";

/// Stable code of the ingest diagnostic for an inline link whose
/// `as_of_commit` names no observation of its target in the batch or the
/// store (issue #550). The write path refuses the same link.
pub const UNRESOLVED_EVIDENCE_COMMIT_CODE: &str = "unresolved_evidence_commit";

/// Records whose inline links cannot become their traversal edges as
/// written, each with the machine-readable diagnostic for its first defect
/// in link order, sorted by record ID.
///
/// Two defects are checked, both over the links that get an edge (see
/// [`missing_inline_evidence_edges`]): two links to one edge whose confidence
/// or effective routing commit differ, and an `as_of_commit` for which
/// `has_commit` finds no observation of the target. A link that names no
/// commit routes to `current_commit(target)`, the target's current
/// observation when it has several, as the edge itself is routed; so a
/// no-commit link and one pinned to the current commit agree (issue #580).
/// Diagnostics carry only IDs, the relation and the commit, never record
/// text.
#[must_use]
pub fn inline_link_defects<'a>(
    records: &'a [GraphRecord],
    has_commit: &dyn Fn(&str, &str) -> bool,
    current_commit: &dyn Fn(&str) -> Option<String>,
) -> Vec<(&'a str, String)> {
    let effective_commit = |link: &EvidenceLink, target: &str| -> Option<String> {
        routing_commit(link).map_or_else(|| current_commit(target), |c| Some(c.to_owned()))
    };
    let mut defects: std::collections::BTreeMap<&'a str, String> =
        std::collections::BTreeMap::new();
    for record in records {
        let GraphRecord::Node {
            id,
            evidence_links: Some(links),
            ..
        } = record
        else {
            continue;
        };
        if !(id.starts_with("agent_memory:v1:") || id.starts_with("verification:v1:"))
            || defects.contains_key(id.as_str())
        {
            continue;
        }
        let mut seen: std::collections::BTreeMap<String, &EvidenceLink> =
            std::collections::BTreeMap::new();
        for link in links {
            let Some(edge) = inline_link_edge(id, link) else {
                continue;
            };
            let target = link.target_record_id.as_deref().unwrap_or_default();
            if let Some(first) = seen.get(edge.id()) {
                if first.confidence != link.confidence
                    || effective_commit(first, target) != effective_commit(link, target)
                {
                    defects.insert(
                        id.as_str(),
                        serde_json::json!({
                            "code": CONFLICTING_EVIDENCE_LINKS_CODE,
                            "citing_record_id": id,
                            "edge_id": edge.id(),
                            "relation": link.relation,
                            "target_record_id": target,
                        })
                        .to_string(),
                    );
                    break;
                }
                continue;
            }
            if let Some(commit) = routing_commit(link)
                && !has_commit(target, commit)
            {
                defects.insert(
                    id.as_str(),
                    serde_json::json!({
                        "code": UNRESOLVED_EVIDENCE_COMMIT_CODE,
                        "citing_record_id": id,
                        "target_record_id": target,
                        "relation": link.relation,
                        "as_of_commit": commit,
                    })
                    .to_string(),
                );
                break;
            }
            seen.insert(edge.id().to_owned(), link);
        }
    }
    defects.into_iter().collect()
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
        assert_eq!(
            temporal.map(|t| t.git_commit.clone()).as_deref(),
            Some("abc")
        );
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
    fn identical_links_to_one_target_yield_one_edge() {
        let obs = node(
            "agent_memory:v1:obs",
            vec![
                link(Some("codegraph:v1:a"), "OBSERVES", Some("c1")),
                link(Some("codegraph:v1:a"), "OBSERVES", Some("c1")),
            ],
        );
        let edges = missing_inline_evidence_edges(std::slice::from_ref(&obs), &|_| false);
        assert_eq!(edges.len(), 1);
    }

    #[test]
    fn links_that_disagree_on_one_edge_are_a_defect() {
        let conf_a = link(Some("codegraph:v1:a"), "OBSERVES", None);
        let mut conf_b = conf_a.clone();
        conf_b.confidence = "0.5".to_owned();
        let obs = node("agent_memory:v1:obs", vec![conf_a.clone(), conf_b]);
        let same = node("agent_memory:v1:same", vec![conf_a.clone(), conf_a]);
        let batch = vec![obs, same];
        let defects = inline_link_defects(&batch, &|_, _| true, &|_| None);
        assert_eq!(defects.len(), 1, "{defects:?}");
        assert_eq!(defects[0].0, "agent_memory:v1:obs");
        assert!(defects[0].1.contains(CONFLICTING_EVIDENCE_LINKS_CODE));
    }

    #[test]
    fn an_as_of_commit_with_no_observation_is_a_defect() {
        let obs = node(
            "agent_memory:v1:obs",
            vec![link(Some("codegraph:v1:a"), "OBSERVES", Some("c2"))],
        );
        let batch = std::slice::from_ref(&obs);
        let defects = inline_link_defects(
            batch,
            &|id, commit| id == "codegraph:v1:a" && commit == "c1",
            &|_| None,
        );
        assert_eq!(defects.len(), 1);
        assert!(defects[0].1.contains(UNRESOLVED_EVIDENCE_COMMIT_CODE));
        assert!(defects[0].1.contains("\"as_of_commit\":\"c2\""));
        assert!(inline_link_defects(batch, &|_, commit| commit == "c2", &|_| None).is_empty());
    }

    // Issue #580: a no-commit link routes to the target's current commit, so
    // it agrees with a link pinned there and disagrees with an older pin. A
    // target with one observation (no current routing commit) keeps the
    // write path's rule: unpinned and pinned differ.
    #[test]
    fn an_unpinned_link_agrees_with_a_pin_at_the_current_commit() {
        let unpinned = link(Some("codegraph:v1:a"), "OBSERVES", None);
        let at = |commit: &str| link(Some("codegraph:v1:a"), "OBSERVES", Some(commit));
        let current_c2 = |_: &str| Some("c2".to_owned());
        for links in [
            vec![unpinned.clone(), at("c2")],
            vec![at("c2"), unpinned.clone()],
        ] {
            let obs = node("agent_memory:v1:obs", links);
            let batch = std::slice::from_ref(&obs);
            assert!(inline_link_defects(batch, &|_, _| true, &current_c2).is_empty());
        }
        let obs = node("agent_memory:v1:obs", vec![unpinned.clone(), at("c1")]);
        let batch = std::slice::from_ref(&obs);
        let defects = inline_link_defects(batch, &|_, _| true, &current_c2);
        assert_eq!(defects.len(), 1, "{defects:?}");
        assert!(defects[0].1.contains(CONFLICTING_EVIDENCE_LINKS_CODE));

        let obs = node("agent_memory:v1:obs", vec![unpinned, at("c1")]);
        let batch = std::slice::from_ref(&obs);
        assert_eq!(inline_link_defects(batch, &|_, _| true, &|_| None).len(), 1);
    }

    // Codex round 5: a canonicalized triple link (record ID + triple commit C)
    // and a record-ID link with as_of_commit C route to one edge at C.
    #[test]
    fn a_canonicalized_triple_and_an_as_of_link_at_one_commit_agree() {
        let as_of = link(Some("codegraph:v1:a"), "OBSERVES", Some("c1"));
        let mut triple = link(Some("codegraph:v1:a"), "OBSERVES", None);
        triple.target_git_commit = Some("c1".to_owned());
        let obs = node("agent_memory:v1:obs", vec![triple, as_of]);
        let batch = std::slice::from_ref(&obs);
        assert!(inline_link_defects(batch, &|_, c| c == "c1", &|_| None).is_empty());
        let edges = missing_inline_evidence_edges(batch, &|_| false);
        assert_eq!(edges.len(), 1);
        let GraphRecord::Edge { temporal, .. } = &edges[0] else {
            panic!("expected an edge");
        };
        assert_eq!(temporal.as_ref().map(|t| t.git_commit.as_str()), Some("c1"));
    }
}
