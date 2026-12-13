//! Browse the records of a store: the read side of an index explorer.
//!
//! `eg serve` holds the index of one owner (ADR 0008). The other read tools
//! answer one question each: the context of a symbol, the blast radius of a
//! change. A person who looks at the index first needs to see what it
//! holds. This module answers two plain questions over the current records:
//!
//! - [`browse_nodes`]: which nodes match a text, a kind, a domain and a
//!   repository, a page at a time, with the counts of each kind and domain.
//! - [`node_neighbors`]: one node, its fields, and the edges in and out of
//!   it with a short row for the node at the other end.
//!
//! Both are pure functions of the record slice, so a test needs no daemon.
//! Each id appears once: the latest write of a node wins, and a node whose
//! latest write is a tombstone is gone (the shared [`Liveness`] gate). A
//! history store keeps several versions of one id, and a row counts them.
//!
//! Values come from the store, so a person or an agent controls them. Every
//! string is control-sanitized. A free-text field is capped with a visible
//! `…` marker. A record id is never capped, because a cut id stops being a
//! citation.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::ir::{GraphRecord, NodeKind};
use crate::query::RepositoryIndex;
use crate::query::liveness::Liveness;
use crate::schema_version::record_version;

/// The default page size of [`browse_nodes`].
pub const BROWSE_DEFAULT_LIMIT: usize = 50;

/// The largest page size of [`browse_nodes`].
pub const BROWSE_MAX_LIMIT: usize = 200;

/// The default number of edges per direction of [`node_neighbors`].
pub const NEIGHBORS_DEFAULT_LIMIT: usize = 100;

/// The largest number of edges per direction of [`node_neighbors`].
pub const NEIGHBORS_MAX_LIMIT: usize = 500;

/// The longest summary in a node row, in characters.
pub const ROW_SUMMARY_MAX_CHARS: usize = 240;

/// The longest string in the fields of a node, in characters. A record id
/// is far shorter, so the cap only ever cuts free text.
pub const FIELD_MAX_CHARS: usize = 4000;

/// The disclaimer of both tools.
pub const DISCLAIMER: &str = "Rows are records of the store, with the domain that says how \
     far to trust each one. An agent claim is never evidence for itself. Absence from the \
     store is not proof of absence from the code.";

/// One browse request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowseQuery<'a> {
    /// A case-insensitive substring of the id, name, path or title.
    pub text: Option<&'a str>,
    /// The node kind, as the store spells it (`Symbol`, `File`, ...).
    pub kind: Option<&'a str>,
    /// The domain (`codegraph`, `agent_memory`, `project`, `log`, ...).
    pub domain: Option<&'a str>,
    /// A repository selector, as `blast_radius` takes it.
    pub repo: Option<&'a str>,
    /// The id after which the page starts. Rows sort by id.
    pub after: Option<&'a str>,
    /// The page size.
    pub limit: Option<u64>,
}

/// The current version of each node: its index in `records` and the
/// number of versions of its id.
struct Current<'a> {
    nodes: BTreeMap<&'a str, (usize, usize)>,
}

impl<'a> Current<'a> {
    fn new(records: &'a [GraphRecord], liveness: &Liveness<'a>) -> Self {
        let mut nodes: BTreeMap<&'a str, (usize, usize)> = BTreeMap::new();
        for (index, record) in records.iter().enumerate() {
            if let GraphRecord::Node { id, .. } = record {
                let entry = nodes.entry(id.as_str()).or_insert((index, 0));
                entry.0 = index;
                entry.1 += 1;
            }
        }
        nodes.retain(|id, _| !liveness.deleted(id));
        Self { nodes }
    }

    fn get(&self, records: &'a [GraphRecord], id: &str) -> Option<(&'a GraphRecord, usize)> {
        self.nodes
            .get(id)
            .and_then(|(index, versions)| records.get(*index).map(|record| (record, *versions)))
    }
}

/// Lists the nodes of `records` that match `query`, a page at a time.
///
/// The answer carries the page (`nodes`), the id to pass as `after` for
/// the next page (`next_after`, `null` on the last page), the number of
/// matches (`total`), and the counts of each kind and domain among the
/// nodes that match the text and the repository (`kinds`, `domains`), so a
/// caller can offer each filter with its count. `repositories` lists every
/// repository of the store with its display handle.
///
/// No match is `ok: true` with `total: 0` and `outcome: "no_match"`. A
/// repository selector that resolves to none or to several is the stable
/// error envelope of `blast_radius`.
#[must_use]
pub fn browse_nodes(records: &[GraphRecord], query: &BrowseQuery<'_>) -> Value {
    let index = RepositoryIndex::build(records);
    let scope = match query.repo.filter(|repo| !repo.is_empty()) {
        None => None,
        Some(selector) => match index.resolve_selector(selector) {
            Ok(id) => Some(id.to_owned()),
            Err(err) => {
                return json!({
                    "ok": false,
                    "error": { "code": err.code(), "selector": selector },
                });
            }
        },
    };
    let liveness = Liveness::new(records);
    let current = Current::new(records, &liveness);
    let needle = query
        .text
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_lowercase);
    let limit = query.limit.map_or(BROWSE_DEFAULT_LIMIT, |limit| {
        usize::try_from(limit).map_or(BROWSE_MAX_LIMIT, |limit| limit.clamp(1, BROWSE_MAX_LIMIT))
    });
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    let mut domains: BTreeMap<String, usize> = BTreeMap::new();
    let mut matched: Vec<(&str, &GraphRecord, usize)> = Vec::new();
    for (id, (position, versions)) in &current.nodes {
        let Some(record) = records.get(*position) else {
            continue;
        };
        if scope
            .as_deref()
            .is_some_and(|scope| repo_of(record, &index) != Some(scope))
        {
            continue;
        }
        if needle
            .as_deref()
            .is_some_and(|needle| !text_matches(record, needle))
        {
            continue;
        }
        let kind = record.node_kind_name().unwrap_or_default();
        let domain = record_version(record).domain;
        *kinds.entry(kind).or_default() += 1;
        *domains.entry(domain.clone()).or_default() += 1;
        if query.kind.is_some_and(|wanted| wanted != kind)
            || query.domain.is_some_and(|wanted| wanted != domain)
        {
            continue;
        }
        matched.push((id, record, *versions));
    }
    let total = matched.len();
    let start = query.after.map_or(0, |after| {
        matched.partition_point(|(id, _, _)| *id <= after)
    });
    let page: Vec<Value> = matched
        .iter()
        .skip(start)
        .take(limit)
        .map(|(_, record, versions)| node_row(record, *versions, &index))
        .collect();
    let next_after = (start + page.len() < total)
        .then(|| {
            page.last()
                .and_then(|row| row["id"].as_str())
                .map(str::to_owned)
        })
        .flatten();
    let repositories: Vec<Value> = index
        .repository_ids()
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "display": index.display_of(id).map(sanitized),
            })
        })
        .collect();
    json!({
        "ok": true,
        "outcome": if total == 0 { "no_match" } else { "matched" },
        "query": {
            "text": query.text.map(sanitized),
            "kind": query.kind.map(sanitized),
            "domain": query.domain.map(sanitized),
            "repo": scope,
            "after": query.after.map(sanitized),
            "limit": limit,
        },
        "total": total,
        "nodes": page,
        "next_after": next_after,
        "kinds": kinds,
        "domains": domains,
        "repositories": repositories,
        "disclaimer": DISCLAIMER,
    })
}

/// One node of `records`, its fields, and the edges in and out of it.
///
/// Each edge row names its label and the node at the other end, as a node
/// row. An edge to an id with no live node keeps the id, with
/// `missing: true`. Rows sort by label, then by the id at the other end.
/// At most `limit` edges per direction come back; `counts` holds every
/// edge, and `labels` counts each label per direction.
///
/// An id with no live node is the stable `no_match` error envelope.
#[must_use]
pub fn node_neighbors(records: &[GraphRecord], id: &str, limit: Option<u64>) -> Value {
    let id = id.trim();
    if id.is_empty() {
        return json!({
            "ok": false,
            "error": {
                "code": "missing_argument",
                "field": "id",
                "message": "id is required and must be non-empty",
            },
        });
    }
    let index = RepositoryIndex::build(records);
    let liveness = Liveness::new(records);
    let current = Current::new(records, &liveness);
    let Some((record, versions)) = current.get(records, id) else {
        return json!({
            "ok": false,
            "error": { "code": "no_match", "id": sanitized(id) },
        });
    };
    let limit = limit.map_or(NEIGHBORS_DEFAULT_LIMIT, |limit| {
        usize::try_from(limit).map_or(NEIGHBORS_MAX_LIMIT, |limit| {
            limit.clamp(1, NEIGHBORS_MAX_LIMIT)
        })
    });
    let mut outgoing: Vec<(&str, &str, &str)> = Vec::new();
    let mut incoming: Vec<(&str, &str, &str)> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for (position, edge) in records.iter().enumerate().rev() {
        let GraphRecord::Edge {
            id: edge_id,
            label,
            source,
            target,
            ..
        } = edge
        else {
            continue;
        };
        if !liveness.is_latest_edge_version(edge_id, position)
            || liveness.deleted(edge_id)
            || !seen.insert(edge_id.as_str())
        {
            continue;
        }
        if source == id {
            outgoing.push((label.as_str(), target.as_str(), edge_id.as_str()));
        }
        if target == id {
            incoming.push((label.as_str(), source.as_str(), edge_id.as_str()));
        }
    }
    outgoing.sort_unstable();
    incoming.sort_unstable();
    let rows = |edges: &[(&str, &str, &str)]| -> Vec<Value> {
        edges
            .iter()
            .take(limit)
            .map(|(label, other, edge_id)| {
                let node = current.get(records, other).map_or_else(
                    || json!({ "id": sanitized(other), "missing": true }),
                    |(record, versions)| node_row(record, versions, &index),
                );
                json!({ "edge_id": sanitized(edge_id), "label": label, "node": node })
            })
            .collect()
    };
    let labels = |edges: &[(&str, &str, &str)]| -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for (label, _, _) in edges {
            *counts.entry((*label).to_owned()).or_default() += 1;
        }
        counts
    };
    json!({
        "ok": true,
        "node": node_row(record, versions, &index),
        "fields": bounded_value(serde_json::to_value(record).unwrap_or(Value::Null)),
        "outgoing": rows(&outgoing),
        "incoming": rows(&incoming),
        "counts": { "outgoing": outgoing.len(), "incoming": incoming.len() },
        "labels": { "outgoing": labels(&outgoing), "incoming": labels(&incoming) },
        "limit": limit,
        "disclaimer": DISCLAIMER,
    })
}

/// Whether `record` holds `needle` (lowercase) in its id, name, path or
/// title.
fn text_matches(record: &GraphRecord, needle: &str) -> bool {
    let GraphRecord::Node {
        id,
        name,
        repo_relative_path,
        title,
        ..
    } = record
    else {
        return false;
    };
    [
        Some(id.as_str()),
        name.as_deref(),
        repo_relative_path.as_deref(),
        title.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.to_lowercase().contains(needle))
}

/// The short row of one node: its id, kind, domain, name, path, span,
/// repository and summary, and the number of versions of its id.
fn node_row(record: &GraphRecord, versions: usize, index: &RepositoryIndex) -> Value {
    let GraphRecord::Node {
        id,
        kind,
        name,
        repo_relative_path,
        span,
        title,
        summary,
        symbol_kind,
        ..
    } = record
    else {
        return Value::Null;
    };
    let repo = repo_of(record, index);
    json!({
        "id": sanitized(id),
        "kind": kind.as_str(),
        "domain": record_version(record).domain,
        "name": name.as_deref().or(title.as_deref()).map(|name| bounded(name, ROW_SUMMARY_MAX_CHARS)),
        "symbol_kind": symbol_kind.as_deref().map(sanitized),
        "path": repo_relative_path.as_deref().map(sanitized),
        "span": span.as_ref().map(|span| json!({
            "start_line": span.start_line,
            "end_line": span.end_line,
        })),
        "repo": repo.map(sanitized),
        "repo_display": repo.and_then(|repo| index.display_of(repo)).map(sanitized),
        "summary": bounded(summary, ROW_SUMMARY_MAX_CHARS),
        "versions": versions,
        "blast_radius": matches!(kind, NodeKind::File | NodeKind::Symbol),
    })
}

/// The repository of `record`: its owner, or itself for a repository.
fn repo_of<'a>(record: &'a GraphRecord, index: &'a RepositoryIndex) -> Option<&'a str> {
    let GraphRecord::Node { id, kind, .. } = record else {
        return None;
    };
    index
        .owner_of(id)
        .or_else(|| (*kind == NodeKind::Repository).then_some(id.as_str()))
}

/// `value` with each control character as `.`.
fn sanitized(value: &str) -> String {
    crate::embeddings::sanitized_handle(value)
}

/// `value`, sanitized, and cut at `max` characters with a `…` marker.
fn bounded(value: &str, max: usize) -> String {
    let clean = sanitized(value);
    if clean.chars().count() <= max {
        return clean;
    }
    let mut cut: String = clean.chars().take(max).collect();
    cut.push('…');
    cut
}

/// `value` with each string bounded at [`FIELD_MAX_CHARS`].
fn bounded_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(bounded(&text, FIELD_MAX_CHARS)),
        Value::Array(items) => Value::Array(items.into_iter().map(bounded_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (sanitized(&key), bounded_value(value)))
                .collect::<Map<String, Value>>(),
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests;
