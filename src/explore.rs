//! Browse the records of a store: the read side of an index explorer.
//!
//! `eg serve` holds the index of one owner (ADR 0008). The other read tools
//! answer one question each: the context of a symbol, the blast radius of a
//! change. A person who looks at the index first needs to see what it
//! holds. This module answers two plain questions over the current records:
//!
//! - [`Explorer::browse`]: which nodes match a text, a kind, a domain and a
//!   repository, a page at a time, with the counts of each kind and domain.
//! - [`Explorer::neighbors`]: one node, its fields, and the edges in and out
//!   of it with a short row for the node at the other end.
//!
//! Both are pure functions of the records, so a test needs no daemon. The
//! daemon answers both from the part of the store that the answer shows
//! (ADR 0024): `ListedPage` counts the matches without a copy of the store.
//!
//! Each id appears once, and a row counts its stored versions. Over a history
//! store the row shows the version at `HEAD`. Code that `HEAD` no longer has
//! stays in the answer, with its last version and `status: "deleted"`. A node
//! without a history whose latest write is a tombstone is gone (the shared
//! [`Liveness`] gate).
//!
//! Values come from the store, so a person or an agent controls them. Every
//! string is control-sanitized. A free-text field is capped with a visible
//! `…` marker. A record id is never capped, because a cut id stops being a
//! citation.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};

#[cfg(feature = "embedded-aletheiadb")]
use crate::adapters::{AdapterResult, EmbeddedAletheiaSink};
use crate::current_view::current_view;
use crate::history_delta::{is_code_edge, is_code_node};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind};
use crate::query::liveness::Liveness;
use crate::query::{RepositoryIndex, head_anchored_view};
use crate::record_shape::{NodeShape, RecordShape, Shape};

/// The default page size of [`Explorer::browse`].
pub const BROWSE_DEFAULT_LIMIT: usize = 50;

/// The largest page size of [`Explorer::browse`].
pub const BROWSE_MAX_LIMIT: usize = 200;

/// The default number of edges per direction of [`Explorer::neighbors`].
pub const NEIGHBORS_DEFAULT_LIMIT: usize = 100;

/// The largest number of edges per direction of [`Explorer::neighbors`].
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

/// Whether code is there at `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Live,
    Deleted,
}

impl Status {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Deleted => "deleted",
        }
    }
}

/// The records of a store, ready for the questions of the explorer.
#[derive(Debug)]
pub struct Explorer {
    /// The state at `HEAD`, with the last version of deleted code
    /// ([`current_view`]).
    records: Vec<GraphRecord>,
    /// Who owns each record, by the edges of every version.
    index: RepositoryIndex,
    /// How many versions of each node the store holds.
    versions: HashMap<String, usize>,
    /// Each edge of the history. The state at `HEAD` leaves out most of the
    /// edges that a commit removed.
    history: BTreeMap<String, HistoryEdge>,
}

#[derive(Debug)]
struct HistoryEdge {
    label: EdgeLabel,
    source: String,
    target: String,
}

/// The version of a node that a row shows.
#[derive(Clone, Copy)]
struct Shown<'a> {
    record: &'a GraphRecord,
    node: NodeShape<'a>,
    status: Status,
}

/// One edge at the node that a person opened.
struct Link<'a> {
    status: Status,
    label: &'static str,
    /// The node at the other end.
    other: &'a str,
    edge_id: &'a str,
}

/// What a row shows of each node and edge.
struct Current<'a> {
    nodes: BTreeMap<&'a str, Shown<'a>>,
    /// The edges that are there at `HEAD`.
    edges: HashSet<&'a str>,
}

impl<'a> Current<'a> {
    fn new(records: &'a [GraphRecord], index: &RepositoryIndex) -> Self {
        let liveness = Liveness::new(records);
        let mut nodes = BTreeMap::new();
        let mut edges = HashSet::new();
        for record in head_anchored_view(records, index) {
            match record.shape() {
                Shape::Node(node) if !liveness.deleted(node.id) => {
                    let status = Status::Live;
                    nodes.insert(
                        node.id,
                        Shown {
                            record,
                            node,
                            status,
                        },
                    );
                }
                Shape::Edge(edge) if !liveness.deleted(edge.id) => {
                    edges.insert(edge.id);
                }
                Shape::Node(_) | Shape::Edge(_) | Shape::Tombstone { .. } => {}
            }
        }
        // What is left has no version at HEAD.
        let mut left: BTreeMap<&str, (Option<DateTime<FixedOffset>>, Shown<'a>)> = BTreeMap::new();
        for record in records {
            let Shape::Node(node) = record.shape() else {
                continue;
            };
            if nodes.contains_key(node.id) || liveness.deleted(node.id) {
                continue;
            }
            let status = if is_code_node(node.kind, node.stored_domain) {
                Status::Deleted
            } else {
                Status::Live
            };
            // A graph file is in the order of its text, so time decides first.
            let written = record
                .temporal()
                .and_then(|temporal| DateTime::parse_from_rfc3339(&temporal.valid_time).ok());
            if left
                .get(node.id)
                .is_none_or(|(before, _)| written >= *before)
            {
                let shown = Shown {
                    record,
                    node,
                    status,
                };
                left.insert(node.id, (written, shown));
            }
        }
        nodes.extend(left.into_iter().map(|(id, (_, shown))| (id, shown)));
        Self { nodes, edges }
    }

    /// Whether the edge `id` is there at `HEAD`.
    ///
    /// An edge that ends at a commit, a task or a log tells of something that
    /// happened, and no commit removes that.
    fn edge_status(&self, id: &str, label: EdgeLabel, ends: [&str; 2]) -> Status {
        let ends = ends.map(|end| self.nodes.get(end));
        let of_code = is_code_edge(label)
            && ends.iter().flatten().all(|end| {
                end.node.kind == NodeKind::Repository
                    || is_code_node(end.node.kind, end.node.stored_domain)
            });
        let lost_an_end = ends
            .iter()
            .flatten()
            .any(|end| end.status == Status::Deleted);
        if of_code && (lost_an_end || !self.edges.contains(id)) {
            Status::Deleted
        } else {
            Status::Live
        }
    }
}

impl Explorer {
    /// The explorer of `stored`, the records of a store in store order.
    #[must_use]
    pub fn new(stored: Vec<GraphRecord>) -> Self {
        let mut versions: HashMap<String, usize> = HashMap::new();
        let mut history = BTreeMap::new();
        for record in &stored {
            match record {
                GraphRecord::Node { id, .. } => {
                    if let Some(count) = versions.get_mut(id) {
                        *count += 1;
                    } else {
                        versions.insert(id.clone(), 1);
                    }
                }
                GraphRecord::Edge {
                    id,
                    label,
                    source,
                    target,
                    temporal: Some(_),
                    ..
                } if !history.contains_key(id) => {
                    let edge = HistoryEdge {
                        label: *label,
                        source: source.clone(),
                        target: target.clone(),
                    };
                    history.insert(id.clone(), edge);
                }
                GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => {}
            }
        }
        Self {
            index: RepositoryIndex::build(&stored),
            records: current_view(stored),
            versions,
            history,
        }
    }

    /// The state at `HEAD`, for the freshness stamp.
    #[must_use]
    pub fn into_records(self) -> Vec<GraphRecord> {
        self.records
    }

    /// Lists the nodes of the store that match `query`, a page at a time.
    ///
    /// The answer carries the page (`nodes`), the id to pass as `after` for
    /// the next page (`next_after`, `null` on the last page), the number of
    /// matches (`total`), and the counts of each kind and domain among the
    /// nodes that match the text and the repository (`kinds`, `domains`), so
    /// a caller can offer each filter with its count. The counts hold deleted
    /// code too. `repositories` lists every repository of the store with its
    /// display handle.
    ///
    /// No match is `ok: true` with `total: 0` and `outcome: "no_match"`. A
    /// repository selector that resolves to none or to several is the stable
    /// error envelope of `blast_radius`.
    #[must_use]
    pub fn browse(&self, query: &BrowseQuery<'_>) -> Value {
        let index = &self.index;
        let scope = match scope_of(query, index) {
            Ok(scope) => scope,
            Err(refusal) => return refusal,
        };
        let current = Current::new(&self.records, index);
        let mut listing = Listing::new(query);
        for shown in current.nodes.values() {
            if in_scope(&shown.node, scope.as_deref(), index) {
                listing.add(&shown.node, || *shown);
            }
        }
        let rows: Vec<Value> = listing.page.iter().map(|shown| self.row(shown)).collect();
        listing.answer(&rows, query, scope.as_deref(), index)
    }

    /// One node, its fields, and the edges in and out of it.
    ///
    /// Each edge row names its label and the node at the other end, as a node
    /// row. An edge to an id with no node keeps the id, with `missing: true`.
    /// An edge that `HEAD` no longer has is there with `status: "deleted"`,
    /// after the live ones. Then rows sort by label, and by the id at the
    /// other end. At most `limit` edges per direction come back; `counts`
    /// holds every edge, `deleted_counts` the deleted ones, and `labels`
    /// counts each label per direction.
    ///
    /// An id that the store does not hold is the stable `no_match` error
    /// envelope.
    #[must_use]
    pub fn neighbors(&self, id: &str, limit: Option<u64>) -> Value {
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
        let index = &self.index;
        let current = Current::new(&self.records, index);
        let Some(shown) = current.nodes.get(id) else {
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
        let [outgoing, incoming] = self.links(id, &current);
        let rows = |links: &[Link<'_>]| -> Vec<Value> {
            links
                .iter()
                .take(limit)
                .map(|link| {
                    let node = current.nodes.get(link.other).map_or_else(
                        || json!({ "id": sanitized(link.other), "missing": true }),
                        |shown| self.row(shown),
                    );
                    json!({
                        "edge_id": sanitized(link.edge_id),
                        "label": link.label,
                        "status": link.status.as_str(),
                        "node": node,
                    })
                })
                .collect()
        };
        let labels = |links: &[Link<'_>]| -> BTreeMap<&str, usize> {
            let mut counts = BTreeMap::new();
            for link in links {
                *counts.entry(link.label).or_default() += 1;
            }
            counts
        };
        let deleted = |links: &[Link<'_>]| {
            links
                .iter()
                .filter(|link| link.status == Status::Deleted)
                .count()
        };
        json!({
            "ok": true,
            "node": self.row(shown),
            "fields": bounded_value(serde_json::to_value(shown.record).unwrap_or(Value::Null)),
            "outgoing": rows(&outgoing),
            "incoming": rows(&incoming),
            "counts": { "outgoing": outgoing.len(), "incoming": incoming.len() },
            "deleted_counts": { "outgoing": deleted(&outgoing), "incoming": deleted(&incoming) },
            "labels": { "outgoing": labels(&outgoing), "incoming": labels(&incoming) },
            "limit": limit,
            "disclaimer": DISCLAIMER,
        })
    }

    /// The edges out of the node `id` and into it, in the order of the rows.
    fn links<'a>(&'a self, id: &str, current: &Current<'a>) -> [Vec<Link<'a>>; 2] {
        let mut met: BTreeMap<&str, (EdgeLabel, &str, &str)> = self
            .history
            .iter()
            .map(|(id, edge)| (id.as_str(), (edge.label, &*edge.source, &*edge.target)))
            .filter(|(_, (_, source, target))| *source == id || *target == id)
            .collect();
        // The last write of an edge speaks for it.
        for record in &self.records {
            if let Shape::Edge(edge) = record.shape()
                && (edge.source == id || edge.target == id)
                && current.edges.contains(edge.id)
            {
                met.insert(edge.id, (edge.label, edge.source, edge.target));
            }
        }
        let mut outgoing = Vec::new();
        let mut incoming = Vec::new();
        for (edge_id, (label, source, target)) in met {
            let status = current.edge_status(edge_id, label, [source, target]);
            let link = |other| Link {
                status,
                label: label.as_str(),
                other,
                edge_id,
            };
            if source == id {
                outgoing.push(link(target));
            }
            if target == id {
                incoming.push(link(source));
            }
        }
        for links in [&mut outgoing, &mut incoming] {
            links.sort_unstable_by_key(|link| (link.status, link.label, link.other, link.edge_id));
        }
        [outgoing, incoming]
    }

    /// The short row of one node: its id, kind, domain, name, path, span,
    /// repository and summary, the number of versions of its id, and whether
    /// `HEAD` still has it.
    fn row(&self, shown: &Shown<'_>) -> Value {
        let node = &shown.node;
        let repo = repo_of(node, &self.index);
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
            "repo_display": repo.and_then(|repo| self.index.display_of(repo)).map(sanitized),
            "summary": bounded(node.summary, ROW_SUMMARY_MAX_CHARS),
            "versions": self.versions.get(node.id).copied().unwrap_or(1),
            "status": shown.status.as_str(),
            "blast_radius": shown.status == Status::Live
                && matches!(node.kind, NodeKind::File | NodeKind::Symbol),
        })
    }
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

    /// Counts `node`, the version that a row shows of a node in the repository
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

/// What [`Explorer::browse`] answers over a whole store, before the rows of its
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

    /// The answer. `explorer` holds the stored versions of the nodes of the
    /// page, with what says which repository owns them and what `HEAD` is.
    pub(crate) fn answer(&self, explorer: &Explorer) -> Value {
        let index = &explorer.index;
        let current = Current::new(&explorer.records, index);
        let rows: Vec<Value> = self
            .ids()
            .iter()
            .filter_map(|id| current.nodes.get(id.as_str()))
            .map(|shown| explorer.row(shown))
            .collect();
        self.listing
            .answer(&rows, self.query, self.scope.as_deref(), index)
    }
}

/// Whether `node` holds `needle` (lowercase) in its id, name, path or title.
fn text_matches(node: &NodeShape<'_>, needle: &str) -> bool {
    [Some(node.id), node.name, node.path, node.title]
        .into_iter()
        .flatten()
        .any(|value| value.to_lowercase().contains(needle))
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
