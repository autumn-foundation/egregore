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
//! Both are pure functions of the records, so a test needs no daemon. They
//! read any record form ([`RecordShape`]). The daemon answers both from the
//! part of the store that the answer shows (ADR 0024): `ListedPage` counts the
//! matches without a copy of the store.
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

#[cfg(feature = "embedded-aletheiadb")]
use crate::adapters::{AdapterResult, EmbeddedAletheiaSink};
use crate::ir::{GraphRecord, NodeKind};
use crate::query::RepositoryIndex;
use crate::query::liveness::Liveness;
use crate::record_shape::{EdgeShape, NodeShape, RecordShape, Shape};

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
    fn new<R: RecordShape>(records: &'a [R], liveness: &Liveness<'a, R>) -> Self {
        let mut nodes: BTreeMap<&'a str, (usize, usize)> = BTreeMap::new();
        for (index, record) in records.iter().enumerate() {
            if let Shape::Node(node) = record.shape() {
                let entry = nodes.entry(node.id).or_insert((index, 0));
                entry.0 = index;
                entry.1 += 1;
            }
        }
        nodes.retain(|id, _| !liveness.deleted(id));
        Self { nodes }
    }

    /// The current version of `id`: its position, its fields and the number
    /// of its versions.
    fn get<R: RecordShape>(
        &self,
        records: &'a [R],
        id: &str,
    ) -> Option<(usize, NodeShape<'a>, usize)> {
        let (index, versions) = *self.nodes.get(id)?;
        Some((index, node_at(records, index)?, versions))
    }
}

/// The node at `index` of `records`.
fn node_at<R: RecordShape>(records: &[R], index: usize) -> Option<NodeShape<'_>> {
    match records.get(index)?.shape() {
        Shape::Node(node) => Some(node),
        _ => None,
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
pub fn browse_nodes<R: RecordShape>(records: &[R], query: &BrowseQuery<'_>) -> Value {
    let index = RepositoryIndex::build_from(records);
    let scope = match scope_of(query, &index) {
        Ok(scope) => scope,
        Err(refusal) => return refusal,
    };
    let liveness = Liveness::new(records);
    let current = Current::new(records, &liveness);
    let mut listing = Listing::new(query);
    for (position, versions) in current.nodes.values() {
        let Some(node) = node_at(records, *position) else {
            continue;
        };
        if in_scope(&node, scope.as_deref(), &index) {
            listing.add(&node, || (node, *versions));
        }
    }
    let rows: Vec<Value> = listing
        .page
        .iter()
        .map(|(node, versions)| node_row(node, *versions, &index))
        .collect();
    listing.answer(&rows, query, scope.as_deref(), &index)
}

/// The repository that `query` asks for: `None` for the whole store.
///
/// # Errors
///
/// The error envelope of a selector that names no repository, or several.
fn scope_of(query: &BrowseQuery<'_>, index: &RepositoryIndex) -> Result<Option<String>, Value> {
    let Some(selector) = query.repo.filter(|repo| !repo.is_empty()) else {
        return Ok(None);
    };
    index
        .resolve_selector(selector)
        .map(|id| Some(id.to_owned()))
        .map_err(|error| {
            json!({
                "ok": false,
                "error": { "code": error.code(), "selector": selector },
            })
        })
}

fn in_scope(node: &NodeShape<'_>, scope: Option<&str>, index: &RepositoryIndex) -> bool {
    scope.is_none_or(|scope| repo_of(node, index) == Some(scope))
}

/// The matches of a [`BrowseQuery`], counted as the nodes go by.
///
/// It keeps the nodes of the page only, so a store of any size takes a page of
/// memory. A `T` stands for a node of the page.
struct Listing<'q, T> {
    /// The text to find, in lowercase.
    needle: Option<String>,
    kind: Option<&'q str>,
    domain: Option<&'q str>,
    after: Option<&'q str>,
    limit: usize,
    /// The nodes of each kind that match the text and the repository.
    kinds: BTreeMap<&'static str, usize>,
    domains: BTreeMap<String, usize>,
    total: usize,
    page: Vec<T>,
    /// Whether a match comes after the page.
    more: bool,
}

impl<'q, T> Listing<'q, T> {
    fn new(query: &BrowseQuery<'q>) -> Self {
        Self {
            needle: query
                .text
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_lowercase),
            kind: query.kind,
            domain: query.domain,
            after: query.after,
            limit: query.limit.map_or(BROWSE_DEFAULT_LIMIT, |limit| {
                usize::try_from(limit)
                    .map_or(BROWSE_MAX_LIMIT, |limit| limit.clamp(1, BROWSE_MAX_LIMIT))
            }),
            kinds: BTreeMap::new(),
            domains: BTreeMap::new(),
            total: 0,
            page: Vec::new(),
            more: false,
        }
    }

    /// Counts `node`, the current version of a live node in the repository
    /// that the query asks for. Nodes come in the order of their IDs. `row`
    /// makes what stands for the node when it is on the page.
    fn add(&mut self, node: &NodeShape<'_>, row: impl FnOnce() -> T) {
        if self
            .needle
            .as_deref()
            .is_some_and(|needle| !text_matches(node, needle))
        {
            return;
        }
        let kind = node.kind.as_str();
        let domain = node.domain();
        *self.kinds.entry(kind).or_default() += 1;
        if let Some(count) = self.domains.get_mut(domain) {
            *count += 1;
        } else {
            self.domains.insert(domain.to_owned(), 1);
        }
        if self.kind.is_some_and(|wanted| wanted != kind)
            || self.domain.is_some_and(|wanted| wanted != domain)
        {
            return;
        }
        self.total += 1;
        if self.after.is_some_and(|after| node.id <= after) {
            return;
        }
        if self.page.len() < self.limit {
            self.page.push(row());
        } else {
            self.more = true;
        }
    }

    /// The answer, with `rows` for the nodes of the page.
    fn answer(
        &self,
        rows: &[Value],
        query: &BrowseQuery<'_>,
        scope: Option<&str>,
        index: &RepositoryIndex,
    ) -> Value {
        let next_after = rows
            .last()
            .filter(|_| self.more)
            .map_or(Value::Null, |row| row["id"].clone());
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
            "outcome": if self.total == 0 { "no_match" } else { "matched" },
            "query": {
                "text": query.text.map(sanitized),
                "kind": query.kind.map(sanitized),
                "domain": query.domain.map(sanitized),
                "repo": scope,
                "after": query.after.map(sanitized),
                "limit": self.limit,
            },
            "total": self.total,
            "nodes": rows,
            "next_after": next_after,
            "kinds": self.kinds,
            "domains": self.domains,
            "repositories": repositories,
            "disclaimer": DISCLAIMER,
        })
    }
}

/// What [`browse_nodes`] answers over a whole store, before the rows of its
/// page are read.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) struct ListedPage<'q> {
    query: &'q BrowseQuery<'q>,
    scope: Option<String>,
    listing: Listing<'q, String>,
}

#[cfg(feature = "embedded-aletheiadb")]
impl<'q> ListedPage<'q> {
    /// Counts the matches of `query` over every node of `sink`, and picks the
    /// page. It decodes no record: the engine lends the few fields that a
    /// match reads. `keep_on` runs now and then, and its error ends the pass.
    ///
    /// The inner error is the answer to a repository selector that names no
    /// repository, or several.
    pub(crate) fn of(
        sink: &EmbeddedAletheiaSink,
        query: &'q BrowseQuery<'q>,
        mut keep_on: impl FnMut() -> AdapterResult<()>,
    ) -> AdapterResult<Result<Self, Value>> {
        // Who owns a node takes the containment edges of the whole store, so
        // only a query that asks for a repository pays for them.
        let index = match query.repo.filter(|repo| !repo.is_empty()) {
            Some(_) => RepositoryIndex::build_from(&sink.ownership_records(&mut keep_on)?),
            None => RepositoryIndex::default(),
        };
        let scope = match scope_of(query, &index) {
            Ok(scope) => scope,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let mut listing = Listing::new(query);
        sink.visit_node_shapes(&mut keep_on, |node| {
            if in_scope(node, scope.as_deref(), &index) {
                listing.add(node, || node.id.to_owned());
            }
        })?;
        Ok(Ok(Self {
            query,
            scope,
            listing,
        }))
    }

    /// The record IDs of the page, in order.
    pub(crate) fn ids(&self) -> &[String] {
        &self.listing.page
    }

    /// The answer. `records` holds the stored versions of the nodes of the
    /// page, with what says which repository owns them.
    pub(crate) fn answer<R: RecordShape>(&self, records: &[R]) -> Value {
        let index = RepositoryIndex::build_from(records);
        let liveness = Liveness::new(records);
        let current = Current::new(records, &liveness);
        let rows: Vec<Value> = self
            .ids()
            .iter()
            .filter_map(|id| current.get(records, id))
            .map(|(_, node, versions)| node_row(&node, versions, &index))
            .collect();
        self.listing
            .answer(&rows, self.query, self.scope.as_deref(), &index)
    }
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
    neighbors_of(records, id, limit, |position| {
        records
            .get(position)
            .and_then(|record| serde_json::to_value(record).ok())
    })
}

/// [`node_neighbors`] over any record form. `whole` gives the JSON of the
/// whole record at a position of `records`.
pub(crate) fn neighbors_of<R: RecordShape>(
    records: &[R],
    id: &str,
    limit: Option<u64>,
    whole: impl FnOnce(usize) -> Option<Value>,
) -> Value {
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
    let index = RepositoryIndex::build_from(records);
    let liveness = Liveness::new(records);
    let current = Current::new(records, &liveness);
    let Some((position, node, versions)) = current.get(records, id) else {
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
    for (edge_position, edge) in records.iter().enumerate().rev() {
        let Shape::Edge(EdgeShape {
            id: edge_id,
            label,
            source,
            target,
            ..
        }) = edge.shape()
        else {
            continue;
        };
        if !liveness.is_latest_edge_version(edge_id, edge_position)
            || liveness.deleted(edge_id)
            || !seen.insert(edge_id)
        {
            continue;
        }
        if source == id {
            outgoing.push((label.as_str(), target, edge_id));
        }
        if target == id {
            incoming.push((label.as_str(), source, edge_id));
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
                    |(_, node, versions)| node_row(&node, versions, &index),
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
        "node": node_row(&node, versions, &index),
        "fields": bounded_value(whole(position).unwrap_or(Value::Null)),
        "outgoing": rows(&outgoing),
        "incoming": rows(&incoming),
        "counts": { "outgoing": outgoing.len(), "incoming": incoming.len() },
        "labels": { "outgoing": labels(&outgoing), "incoming": labels(&incoming) },
        "limit": limit,
        "disclaimer": DISCLAIMER,
    })
}

/// Whether `node` holds `needle` (lowercase) in its id, name, path or title.
fn text_matches(node: &NodeShape<'_>, needle: &str) -> bool {
    [Some(node.id), node.name, node.path, node.title]
        .into_iter()
        .flatten()
        .any(|value| value.to_lowercase().contains(needle))
}

/// The short row of one node: its id, kind, domain, name, path, span,
/// repository and summary, and the number of versions of its id.
fn node_row(node: &NodeShape<'_>, versions: usize, index: &RepositoryIndex) -> Value {
    let repo = repo_of(node, index);
    json!({
        "id": sanitized(node.id),
        "kind": node.kind.as_str(),
        "domain": node.domain(),
        "name": node.name.or(node.title).map(|name| bounded(name, ROW_SUMMARY_MAX_CHARS)),
        "symbol_kind": node.symbol_kind.map(sanitized),
        "path": node.path.map(sanitized),
        "span": node.lines.map(|(start_line, end_line)| json!({
            "start_line": start_line,
            "end_line": end_line,
        })),
        "repo": repo.map(sanitized),
        "repo_display": repo.and_then(|repo| index.display_of(repo)).map(sanitized),
        "summary": bounded(node.summary, ROW_SUMMARY_MAX_CHARS),
        "versions": versions,
        "blast_radius": matches!(node.kind, NodeKind::File | NodeKind::Symbol),
    })
}

/// The repository of `node`: its owner, or itself for a repository.
fn repo_of<'a>(node: &NodeShape<'a>, index: &'a RepositoryIndex) -> Option<&'a str> {
    index
        .owner_of(node.id)
        .or_else(|| (node.kind == NodeKind::Repository).then_some(node.id))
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
