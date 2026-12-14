use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::ir::{EdgeLabel, EvidenceLink, SCHEMA_VERSION, SourceSpan, stable_id};

fn node_id(n: usize) -> String {
    stable_id(&["node", &n.to_string()])
}

/// Version `version` of node `n`. Two versions of one node share an ID and
/// a recovery key, as two revisions of one local project task do.
fn node(n: usize, version: usize) -> GraphRecord {
    GraphRecord::symbol(
        node_id(n),
        "function",
        "src/lib.rs".to_owned(),
        SourceSpan {
            start_byte: 0,
            end_byte: 1,
            start_line: 1,
            end_line: 1,
            start_column: None,
            end_column: None,
        },
        format!("f{n}"),
        format!("v{version} of f{n}"),
    )
}

fn edge(source: usize, target: usize) -> GraphRecord {
    GraphRecord::edge(
        EdgeLabel::Calls,
        node_id(source),
        node_id(target),
        None,
        format!("f{source} calls f{target}"),
    )
}

fn tombstone(n: usize) -> GraphRecord {
    GraphRecord::Tombstone {
        id: stable_id(&["tombstone", &n.to_string()]),
        schema_version: SCHEMA_VERSION,
        deleted_id: node_id(n),
        summary: "removed".to_owned(),
        producer: None,
    }
}

/// Node `n` with an evidence link that cites node `target`.
fn citing(n: usize, target: usize) -> GraphRecord {
    let mut record = node(n, 0);
    if let GraphRecord::Node { evidence_links, .. } = &mut record {
        *evidence_links = Some(vec![EvidenceLink {
            target_record_id: Some(node_id(target)),
            target_domain: "codegraph".to_owned(),
            relation: "RELATES_TO".to_owned(),
            confidence: "1.0".to_owned(),
            as_of_commit: None,
            target_repo_relative_path: None,
            target_span: None,
            target_git_commit: None,
        }]);
    }
    record
}

fn sized(records: &[GraphRecord]) -> Vec<SizedRecord> {
    records
        .iter()
        .map(|record| SizedRecord {
            bytes: serde_json::to_string(record).map_or(1, |line| line.len() + 1),
            record: record.clone(),
        })
        .collect()
}

fn summary(record: &GraphRecord) -> &str {
    match record {
        GraphRecord::Node { summary, .. }
        | GraphRecord::Edge { summary, .. }
        | GraphRecord::Tombstone { summary, .. } => summary,
    }
}

fn bytes_of(record: &GraphRecord) -> usize {
    serde_json::to_string(record).map_or(1, |line| line.len() + 1)
}

/// The request each record ID first appears in.
fn first_request(requests: &[Vec<GraphRecord>]) -> BTreeMap<String, usize> {
    let mut first = BTreeMap::new();
    for (number, request) in requests.iter().enumerate() {
        for record in request {
            first.entry(record.id().to_owned()).or_insert(number);
        }
    }
    first
}

/// Checks every rule of the module docs against one plan.
fn check_plan(input: &[GraphRecord], requests: &[Vec<GraphRecord>], bounds: (usize, usize)) {
    let (max_records, max_bytes) = bounds;
    // Every record is sent exactly once.
    let mut sent: Vec<String> = requests
        .iter()
        .flatten()
        .map(|record| serde_json::to_string(record).unwrap_or_default())
        .collect();
    let mut given: Vec<String> = input
        .iter()
        .map(|record| serde_json::to_string(record).unwrap_or_default())
        .collect();
    sent.sort();
    given.sort();
    assert_eq!(sent, given, "a record was lost or sent twice");
    let first = first_request(requests);
    let mut key_requests: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    for (number, request) in requests.iter().enumerate() {
        assert!(!request.is_empty(), "request {number} is empty");
        let bytes: usize = request.iter().map(bytes_of).sum();
        assert!(
            request.len() == 1 || (request.len() <= max_records && bytes <= max_bytes),
            "request {number} passes its bounds: {} records, {bytes} bytes",
            request.len()
        );
        let mut keys = BTreeSet::new();
        for record in request {
            let key = recovery_key(record);
            assert!(keys.insert(key.clone()), "request {number} repeats a key");
            key_requests
                .entry(key)
                .or_default()
                .push((number, summary(record).to_owned()));
            let named: Vec<&str> = match record {
                GraphRecord::Edge { source, target, .. } => vec![source, target],
                GraphRecord::Node { evidence_links, .. } => evidence_links
                    .iter()
                    .flatten()
                    .filter_map(|link| link.target_record_id.as_deref())
                    .collect(),
                GraphRecord::Tombstone { .. } => Vec::new(),
            };
            for name in named {
                if let Some(&target) = first.get(name) {
                    assert!(
                        target <= number,
                        "{name} comes after a record that names it"
                    );
                }
            }
            if let GraphRecord::Tombstone { deleted_id, .. } = record {
                for (later, other) in requests.iter().enumerate() {
                    if other.iter().any(|write| write.id() == deleted_id) {
                        assert!(
                            later <= number,
                            "a write of {deleted_id} follows its tombstone"
                        );
                    }
                }
            }
        }
    }
    // The writes of one key go in input order, each in a later request.
    for (key, writes) in key_requests {
        let given: Vec<String> = input
            .iter()
            .filter(|record| recovery_key(record) == key)
            .map(|record| summary(record).to_owned())
            .collect();
        let summaries: Vec<String> = writes.iter().map(|(_, s)| s.clone()).collect();
        assert_eq!(summaries, given, "revisions of {key} changed order");
        assert!(writes.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }
}

const WIDE: (usize, usize) = (REQUEST_MAX_RECORDS, REQUEST_MAX_BYTES);

#[test]
fn a_small_group_goes_in_one_request() {
    let input = vec![node(0, 0), node(1, 0), edge(0, 1), tombstone(1)];
    let requests = plan_requests(sized(&input), WIDE);
    assert_eq!(requests.len(), 1);
    check_plan(&input, &requests, WIDE);
}

#[test]
fn requests_stay_within_their_bounds() {
    // Two-digit names, so every line has one length.
    let input: Vec<GraphRecord> = (10..60).map(|n| node(n, 0)).collect();
    let line = bytes_of(&input[0]);
    let bounds = (1000, line * 7);
    let requests = plan_requests(sized(&input), bounds);
    assert_eq!(requests.len(), 8, "50 records of 7 per request");
    check_plan(&input, &requests, bounds);
    let bounds = (5, usize::MAX);
    let requests = plan_requests(sized(&input), bounds);
    assert_eq!(requests.len(), 10);
    check_plan(&input, &requests, bounds);
}

#[test]
fn a_record_over_the_byte_bound_goes_alone() {
    let input = vec![node(0, 0), node(1, 0), node(2, 0)];
    let bounds = (100, 10);
    let requests = plan_requests(sized(&input), bounds);
    assert_eq!(requests.len(), 3);
    check_plan(&input, &requests, bounds);
}

#[test]
fn edges_follow_their_endpoints() {
    // The edges come first in the input; one record per request.
    let input = vec![edge(2, 0), edge(0, 1), node(1, 0), node(0, 0), node(2, 0)];
    let bounds = (1, usize::MAX);
    let requests = plan_requests(sized(&input), bounds);
    assert_eq!(requests.len(), 5);
    check_plan(&input, &requests, bounds);
}

#[test]
fn a_cited_record_goes_first() {
    // Node 0 cites node 2, which cites node 1; one record per request.
    let input = vec![citing(0, 2), node(1, 0), citing(2, 1)];
    let bounds = (1, usize::MAX);
    let requests = plan_requests(sized(&input), bounds);
    let order: Vec<&str> = requests.iter().flatten().map(GraphRecord::id).collect();
    assert_eq!(order, [node_id(1), node_id(2), node_id(0)]);
    check_plan(&input, &requests, bounds);
}

#[test]
fn revisions_go_in_order_in_separate_requests() {
    // Two revisions of node 0 in one batch (issue #515, part 2), and an
    // edge that names it.
    let input = vec![node(0, 0), node(1, 0), edge(1, 0), node(0, 1)];
    let requests = plan_requests(sized(&input), WIDE);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0].len(), 3);
    assert_eq!(requests[1], vec![node(0, 1)]);
    check_plan(&input, &requests, WIDE);
}

#[test]
fn a_tombstone_follows_every_write_of_its_record() {
    let input = vec![tombstone(0), node(0, 0), node(0, 1), node(0, 2)];
    let requests = plan_requests(sized(&input), WIDE);
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2], vec![node(0, 2), tombstone(0)]);
    check_plan(&input, &requests, WIDE);
}

#[test]
fn a_cycle_of_citations_still_sends_every_record() {
    let input = vec![citing(0, 1), citing(1, 0)];
    let requests = plan_requests(sized(&input), WIDE);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].len(), 2);
}

#[test]
fn an_empty_group_has_no_requests() {
    assert!(plan_requests(Vec::new(), WIDE).is_empty());
}

/// A sweep of seeded graphs: revisions, edges, citations and tombstones in
/// shuffled order, under bounds from one record to wide. Every plan keeps
/// every rule, and the same input gives the same plan.
#[test]
fn every_seeded_graph_keeps_every_rule() {
    let mut state: u64 = 0x5eed_0515;
    let mut next = |below: usize| -> usize {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).unwrap_or(0) % below.max(1)
    };
    for _ in 0..200 {
        let nodes = 1 + next(12);
        let mut input = Vec::new();
        let mut versions = vec![0_usize; nodes];
        for _ in 0..nodes + next(10) {
            let n = next(nodes);
            input.push(if versions[n] == 0 && next(3) == 0 {
                citing(n, next(nodes))
            } else {
                node(n, versions[n])
            });
            versions[n] += 1;
        }
        for _ in 0..next(10) {
            input.push(edge(next(nodes), next(nodes)));
        }
        if next(2) == 0 {
            input.push(tombstone(next(nodes)));
        }
        // Shuffle; the plan must keep whatever revision order results.
        for index in (1..input.len()).rev() {
            let other = next(index + 1);
            let same_key = recovery_key(&input[index]) == recovery_key(&input[other]);
            if !same_key {
                input.swap(index, other);
            }
        }
        let line = input.iter().map(bytes_of).max().unwrap_or(1);
        let bounds = match next(4) {
            0 => (1, usize::MAX),
            1 => (1 + next(5), usize::MAX),
            2 => (usize::MAX, line * (1 + next(4))),
            _ => WIDE,
        };
        let requests = plan_requests(sized(&input), bounds);
        // A cycle of citations is cut where it closes, and the daemon then
        // judges it whole; the sweep skips the order rule for those graphs.
        let has_cycle = input.iter().any(|record| {
            matches!(record, GraphRecord::Node { evidence_links: Some(links), .. }
                if links.iter().any(|link| link.target_record_id.as_deref() == Some(record.id())))
        });
        if !has_cycle && !cites_in_a_cycle(&input) {
            check_plan(&input, &requests, bounds);
        }
        assert_eq!(requests, plan_requests(sized(&input), bounds));
    }
}

/// Whether two or more nodes of `input` cite each other in a cycle.
fn cites_in_a_cycle(input: &[GraphRecord]) -> bool {
    let mut cites: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for record in input {
        if let GraphRecord::Node {
            id,
            evidence_links: Some(links),
            ..
        } = record
        {
            for link in links {
                if let Some(target) = link.target_record_id.as_deref() {
                    cites.entry(id.as_str()).or_default().insert(target);
                }
            }
        }
    }
    cites.keys().any(|&start| {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&str> = cites[start].iter().copied().collect();
        while let Some(at) = stack.pop() {
            if at == start {
                return true;
            }
            if seen.insert(at) {
                stack.extend(cites.get(at).into_iter().flatten().copied());
            }
        }
        false
    })
}
