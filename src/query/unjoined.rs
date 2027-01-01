//! Claims that no answer about code can show, because the code that they cite
//! is not there.

use std::collections::{BTreeMap, BTreeSet};

use super::is_cross_domain_label;
use super::liveness::Liveness;
use crate::ir::{GraphRecord, NodeKind};

/// The most claims that [`UnjoinedClaims`] names.
const MOST_NAMED: usize = 5;

/// How many claims cite code, but none that is here.
///
/// Such a claim is in no section of any symbol. Without this, an answer about
/// a symbol that was renamed is empty in the same way as one about a symbol
/// that nobody wrote about.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnjoinedClaims {
    /// All of them.
    pub count: usize,
    /// The first ones, by record ID.
    pub record_ids: Vec<String>,
    /// What this means, for the reader of the answer.
    pub note: &'static str,
}

/// The kinds of record that are claims about code.
pub const CLAIM_KINDS: [NodeKind; 3] =
    [NodeKind::Observation, NodeKind::Decision, NodeKind::Failure];

/// The code that the claims of `records` cite by record ID.
#[must_use]
pub fn cited_code(records: &[GraphRecord]) -> BTreeSet<&str> {
    records.iter().flat_map(cited).collect()
}

fn cited(record: &GraphRecord) -> impl Iterator<Item = &str> {
    let links = match record {
        GraphRecord::Node {
            kind,
            evidence_links: Some(links),
            ..
        } if CLAIM_KINDS.contains(kind) => links.as_slice(),
        _ => &[],
    };
    let targets = links.iter().filter_map(|l| l.target_record_id.as_deref());
    targets.filter(|id| id.starts_with("codegraph:"))
}

/// The live claims of `records` that cite code, and none that `records` have
/// live. `None` when there is no such claim.
///
/// `records` must be a whole store: a part of one lacks code that is there.
#[must_use]
pub fn unjoined_claims(records: &[GraphRecord]) -> Option<UnjoinedClaims> {
    let lost = unjoined_ids(records);
    let first = lost.iter().take(MOST_NAMED);
    (!lost.is_empty()).then(|| UnjoinedClaims {
        count: lost.len(),
        record_ids: first.map(|id| (*id).to_owned()).collect(),
        note: "claims in this store that cite only code that is not here, such as a symbol that \
               was renamed, moved or deleted; one of them can be about this code. \
               `eg audit evidence-links` lists what each one cites",
    })
}

/// The record IDs of the claims that [`unjoined_claims`] counts.
#[must_use]
pub fn unjoined_ids(records: &[GraphRecord]) -> BTreeSet<&str> {
    let wanted = cited_code(records);
    if wanted.is_empty() {
        return BTreeSet::new();
    }
    let liveness = Liveness::new(records);
    let here: BTreeSet<&str> = records
        .iter()
        .filter(|record| matches!(record, GraphRecord::Node { .. }))
        .map(GraphRecord::id)
        .filter(|id| wanted.contains(id) && !liveness.deleted(id))
        .collect();
    let mut lost: BTreeMap<&str, bool> = BTreeMap::new();
    for record in records {
        let mut targets = cited(record).peekable();
        if targets.peek().is_some() && !liveness.deleted(record.id()) {
            let joined = targets.any(|id| here.contains(id));
            *lost.entry(record.id()).or_default() |= joined;
        }
    }
    lost.retain(|_, joined| !*joined);
    if lost.is_empty() {
        return BTreeSet::new();
    }
    // `eg link-evidence` joins a claim with an edge of its own.
    let code: BTreeSet<&str> = records
        .iter()
        .filter(|record| matches!(record, GraphRecord::Node { .. }))
        .map(GraphRecord::id)
        .filter(|id| id.starts_with("codegraph:") && !liveness.deleted(id))
        .collect();
    for record in records {
        if let GraphRecord::Edge {
            id,
            label,
            source,
            target,
            ..
        } = record
            && is_cross_domain_label(*label)
            && code.contains(target.as_str())
            && !liveness.deleted(id)
        {
            lost.remove(source.as_str());
        }
    }
    lost.into_keys().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{EdgeLabel, EvidenceLink};

    fn node(id: &str, kind: NodeKind, cites: &[&str]) -> GraphRecord {
        let mut node = GraphRecord::node(id.to_owned(), kind, None, None, None, String::new());
        if let GraphRecord::Node { evidence_links, .. } = &mut node {
            let links = cites.iter().map(|target| EvidenceLink {
                target_record_id: Some((*target).to_owned()),
                target_domain: "codegraph".to_owned(),
                relation: "OBSERVES".to_owned(),
                confidence: "0.9".to_owned(),
                as_of_commit: None,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            });
            *evidence_links = Some(links.collect());
        }
        node
    }

    fn deleted(id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("tombstone:{id}"),
            schema_version: 1,
            deleted_id: id.to_owned(),
            summary: String::new(),
            producer: None,
        }
    }

    fn names(records: &[GraphRecord]) -> Vec<String> {
        unjoined_claims(records).map_or_else(Vec::new, |found| found.record_ids)
    }

    #[test]
    fn a_claim_is_unjoined_when_none_of_its_code_is_live() {
        let claim = NodeKind::Observation;
        let mut records = vec![
            node("codegraph:v1:here", NodeKind::Symbol, &[]),
            node("codegraph:v1:old", NodeKind::Symbol, &[]),
            node("m:joined", claim, &["codegraph:v1:here", "codegraph:v1:no"]),
            node("m:deleted", NodeKind::Failure, &["codegraph:v1:old"]),
            node("m:absent", NodeKind::Decision, &["codegraph:v1:no"]),
            node("m:post", claim, &["artifact:v1:post"]),
            node("m:forgotten", claim, &["codegraph:v1:no"]),
            deleted("codegraph:v1:old"),
            deleted("m:forgotten"),
        ];
        assert_eq!(names(&records), ["m:absent", "m:deleted"]);

        records.push(GraphRecord::project_edge(
            EdgeLabel::MentionsSymbol,
            "m:absent".to_owned(),
            "codegraph:v1:here".to_owned(),
            None,
            String::new(),
        ));
        assert_eq!(names(&records), ["m:deleted"]);
    }

    #[test]
    fn the_count_is_of_all_and_the_names_are_few() {
        let claim = |n| node(&format!("m:{n}"), NodeKind::Failure, &["codegraph:v1:no"]);
        let records: Vec<_> = (0..9).rev().map(claim).collect();
        let found = unjoined_claims(&records).unwrap();
        assert_eq!(found.count, 9);
        assert_eq!(found.record_ids, ["m:0", "m:1", "m:2", "m:3", "m:4"]);
        assert_eq!(unjoined_claims(&[]), None);
    }
}
