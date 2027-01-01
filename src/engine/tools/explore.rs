//! `browse_nodes` and `node_neighbors`: what the index of a person holds.

use std::collections::BTreeMap;

use crate::engine::store::pack::{Span, unpack_records};
use crate::engine::store::question::Cell;
use crate::engine::store::read::{Entry, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, Store, ValidTime, Value as Stored};
use crate::explore::{
    BROWSE_DEFAULT_LIMIT, BROWSE_MAX_LIMIT, BrowseQuery, DISCLAIMER, FIELD_MAX_CHARS,
    NEIGHBORS_DEFAULT_LIMIT, NEIGHBORS_MAX_LIMIT, ROW_SUMMARY_MAX_CHARS,
};
use crate::query::is_verification_domain_record;
use serde_json::{Map, Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::handle;
use crate::engine::tools::questions;
use crate::engine::tools::row::{self, clean, cut};
use crate::engine::tools::view::{View, by_id, id_of, inside, repo_name};

/// Labels as their IDs sort. Vectors are not for a reader, and there is one for
/// each symbol.
fn labels() -> Vec<NodeLabel> {
    let mut labels = NodeLabel::ALL.to_vec();
    labels.retain(|label| domain(*label) != "semantic");
    labels.sort_by_key(|label| label.name());
    labels
}

/// The domain of the records of `eg` that stand for a label.
pub const fn domain(label: NodeLabel) -> &'static str {
    match label {
        NodeLabel::Repo
        | NodeLabel::File
        | NodeLabel::Symbol
        | NodeLabel::Candidates
        | NodeLabel::Outside
        | NodeLabel::Import
        | NodeLabel::Dependency
        | NodeLabel::Commit
        | NodeLabel::Ingest => "codegraph",
        NodeLabel::Task | NodeLabel::Criterion | NodeLabel::Review => "project",
        NodeLabel::Check => "verification",
        NodeLabel::Run
        | NodeLabel::Decision
        | NodeLabel::Failure
        | NodeLabel::Observation
        | NodeLabel::Post
        | NodeLabel::Note => "agent_memory",
        NodeLabel::ErrorSignature
        | NodeLabel::Frame
        | NodeLabel::ErrorHour
        | NodeLabel::SpanSignature
        | NodeLabel::SpanHour => "log",
        NodeLabel::EmbeddingModel | NodeLabel::Vector => "semantic",
    }
}

/// The domain of the record of `eg` that stands for a node.
///
/// A check can be a command in the transcript of an agent, or one whose exit
/// code the agent gave (#591). Only the agent vouches for those, so they are
/// agent memory and verify no claim. The record that the check keeps has an ID
/// that tells. A check without one is not trusted.
pub fn domain_of(entry: &Entry) -> &'static str {
    if entry.label != NodeLabel::Check {
        return domain(entry.label);
    }
    let kept = entry.stored.bytes("record").map(unpack_records);
    // The record of the check itself is the first one.
    match kept.as_ref().and_then(|kept| kept.as_ref().ok()?.first()) {
        Some(own) if is_verification_domain_record(own) => "verification",
        _ => "agent_memory",
    }
}

/// Whether an answer shows a node. Deleted code stays, so that a person can
/// find it. Another node that is deleted was taken back.
fn shows(entry: &Entry) -> bool {
    entry.live || domain(entry.label) == "codegraph"
}

/// The matches of a question, as the nodes go by.
struct Listing {
    limit: usize,
    /// The label and the key after which the page starts.
    after: Option<(String, String)>,
    counts: BTreeMap<NodeLabel, usize>,
    page: Vec<Entry>,
}

impl Listing {
    /// Whether the page starts before this node.
    fn is_after(&self, entry: &Entry) -> bool {
        let at = (entry.label.name(), entry.key());
        self.after
            .as_ref()
            .is_none_or(|(label, key)| at > (label.as_str(), key.as_str()))
    }

    /// Keeps `entry` when it is one of the first after the start. One more
    /// than the page says that there is another page.
    fn keep(&mut self, entry: Entry) {
        if !self.is_after(&entry) {
            return;
        }
        let at = |entry: &Entry| (entry.label.name(), entry.key().to_owned());
        let place = self.page.partition_point(|kept| at(kept) < at(&entry));
        if place <= self.limit {
            self.page.insert(place, entry);
            self.page.truncate(self.limit + 1);
        }
    }
}

/// Answers `browse_nodes`: the nodes that match, a page at a time, with the
/// count of each kind and domain. Deleted code is there with its last content.
///
/// # Errors
///
/// When the store cannot be read.
pub fn browse_nodes(store: &Store, query: &BrowseQuery<'_>) -> Result<Value, ToolError> {
    let view = View::new(store)?;
    let scope = match handle::scope(&view, query.repo) {
        Ok(scope) => scope,
        Err(answer) => return Ok(answer),
    };
    let limit = query.limit.map_or(BROWSE_DEFAULT_LIMIT, |limit| {
        usize::try_from(limit).map_or(BROWSE_MAX_LIMIT, |limit| limit.clamp(1, BROWSE_MAX_LIMIT))
    });
    let after = query.after.map(|id| {
        let (label, key) = id.split_once(':').unwrap_or((id, ""));
        (label.to_owned(), key.to_owned())
    });
    let mut listing = Listing {
        limit,
        after,
        counts: BTreeMap::new(),
        page: Vec::new(),
    };
    let wanted = |label: NodeLabel| {
        query.kind.is_none_or(|kind| kind == label.name())
            && query.domain.is_none_or(|wanted| wanted == domain(label))
    };
    let needle = query
        .text
        .map(|text| text.trim().to_lowercase())
        .filter(|text| !text.is_empty());
    if needle.is_none() && scope.is_none() {
        for label in labels() {
            let question = if domain(label) == "codegraph" {
                questions::count_all(label)
            } else {
                questions::count(label)
            };
            let count = store.count(question.text, &[])?;
            listing.counts.insert(label, count);
            if wanted(label) {
                pages(store, label, &mut listing)?;
            }
        }
    } else {
        for label in labels() {
            let mut failed = None;
            store.visit(questions::every(label).text, &[], |entry| {
                let matches =
                    shows(&entry) && needle.as_deref().is_none_or(|text| has(&entry, text));
                let inside = || match scope {
                    None => Ok(true),
                    Some(repo) => {
                        let owner = view.owner_at(&entry, last_time(&entry))?;
                        Ok(owner.map(Entry::key) == Some(repo.key()))
                    }
                };
                match matches.then(inside) {
                    Some(Ok(true)) => {
                        *listing.counts.entry(label).or_default() += 1;
                        if wanted(label) {
                            listing.keep(entry);
                        }
                    }
                    Some(Err(error)) => failed = Some(error),
                    Some(Ok(false)) | None => {}
                }
            })?;
            if let Some(error) = failed {
                return Err(error);
            }
        }
    }
    answer(&view, query, scope, listing, wanted)
}

/// Fills the page of a listing with no filter, from the index of the keys.
fn pages(store: &Store, label: NodeLabel, listing: &mut Listing) -> Result<(), ToolError> {
    let mut from = match &listing.after {
        Some((after, _)) if after.as_str() > label.name() => return Ok(()),
        Some((after, key)) if after == label.name() => key.clone(),
        _ => String::new(),
    };
    while listing.page.len() <= listing.limit {
        let with = [("after", Stored::from(from.as_str()))];
        let found = questions::page(label).ask(store, &with)?;
        let Some(last) = found.last() else {
            return Ok(());
        };
        last.key().clone_into(&mut from);
        for entry in found.into_iter().filter(shows) {
            listing.keep(entry);
        }
    }
    Ok(())
}

fn answer(
    view: &View<'_>,
    query: &BrowseQuery<'_>,
    scope: Option<&Entry>,
    mut listing: Listing,
    wanted: impl Fn(NodeLabel) -> bool,
) -> Result<Value, ToolError> {
    listing.counts.retain(|_, count| *count > 0);
    let total: usize = listing
        .counts
        .iter()
        .filter(|(label, _)| wanted(**label))
        .map(|(_, count)| count)
        .sum();
    let more = listing.page.len() > listing.limit;
    listing.page.truncate(listing.limit);
    let next = listing.page.last().filter(|_| more).map(id_of);
    let mut rows = Vec::new();
    for entry in &listing.page {
        rows.push(node_row(view, entry)?);
    }
    let kinds: BTreeMap<&str, usize> = listing
        .counts
        .iter()
        .map(|(label, count)| (label.name(), *count))
        .collect();
    let mut domains: BTreeMap<&str, usize> = BTreeMap::new();
    for (label, count) in &listing.counts {
        *domains.entry(domain(*label)).or_default() += count;
    }
    let repositories: Vec<Value> = view
        .repos()
        .iter()
        .map(|repo| json!({ "id": id_of(repo), "display": clean(repo_name(repo)) }))
        .collect();
    Ok(json!({
        "ok": true,
        "outcome": if total == 0 { "no_match" } else { "matched" },
        "query": {
            "text": query.text.map(clean),
            "kind": query.kind.map(clean),
            "domain": query.domain.map(clean),
            "repo": scope.map(id_of),
            "after": query.after.map(clean),
            "limit": listing.limit,
        },
        "total": total,
        "nodes": rows,
        "next_after": next,
        "kinds": kinds,
        "domains": domains,
        "repositories": repositories,
        "disclaimer": DISCLAIMER,
    }))
}

/// What a person calls a node.
fn title(entry: &Entry) -> Option<&str> {
    let stored = &entry.stored;
    match entry.label {
        NodeLabel::Commit => stored.text("summary").or_else(|| stored.text("sha")),
        NodeLabel::Ingest => stored.text("tool"),
        // An issue, a pull request or a local task has a title.
        NodeLabel::Task => stored.text("title"),
        _ => stored.text("name"),
    }
}

/// Whether a node has `text`, in lowercase, in its ID, name or path.
fn has(entry: &Entry, text: &str) -> bool {
    let id = id_of(entry);
    let sha = entry.stored.text("sha");
    [
        Some(id.as_str()),
        title(entry),
        entry.stored.text("path"),
        sha,
    ]
    .into_iter()
    .flatten()
    .any(|value| value.to_lowercase().contains(text))
}

fn node_row(view: &View<'_>, entry: &Entry) -> Result<Value, ToolError> {
    let stored = &entry.stored;
    let last = last_time(entry);
    let repo = view.owner_at(entry, last)?;
    let about = ["signature", "text", "summary", "doc"];
    let about = about.into_iter().find_map(|name| stored.text(name));
    let short = |text: &str| cut(text, ROW_SUMMARY_MAX_CHARS);
    let path = stored
        .text("path")
        .map(|path| repo.and_then(|repo| inside(repo, path)).unwrap_or(path));
    let span = match last {
        Some(last) if entry.label == NodeLabel::Symbol => view.span_at(entry, last, None)?,
        _ => view.span(entry)?,
    };
    // The name of a file is its path.
    let name = title(entry).or_else(|| path.filter(|_| entry.label == NodeLabel::File));
    Ok(json!({
        "id": id_of(entry),
        "kind": entry.label.name(),
        "domain": domain(entry.label),
        "name": name.map(short),
        "symbol_kind": (entry.label == NodeLabel::Symbol).then(|| stored.text("kind").map(clean)).flatten(),
        "path": path.map(clean),
        "span": span.as_ref().map(row::lines),
        "repo": repo.map(id_of),
        "repo_display": repo.map(|repo| clean(repo_name(repo))),
        "summary": about.map(short).unwrap_or_default(),
        "versions": view.store.versions(entry.id())?,
        "status": status(entry),
        "blast_radius": entry.live && matches!(entry.label, NodeLabel::File | NodeLabel::Symbol),
    }))
}

const fn status(entry: &Entry) -> &'static str {
    if entry.live { "live" } else { "deleted" }
}

/// The last moment of a deleted node. Its links and its place ended with it, so
/// they are read as they were then. `None` for a live one.
fn last_time(entry: &Entry) -> Option<ValidTime> {
    (!entry.live).then(|| ValidTime::from_micros(entry.since.micros() - 1))
}

/// Answers `node_neighbors`: one node, its content, and its links both ways, at
/// most `limit` of each. Deleted code has the links that it had at its end.
///
/// # Errors
///
/// When the store cannot be read.
pub fn node_neighbors(store: &Store, id: &str, limit: Option<u64>) -> Result<Value, ToolError> {
    let id = id.trim();
    if id.is_empty() {
        let message = "id is required and must be non-empty";
        let about = json!({ "field": "id" });
        return Ok(row::error("missing_argument", Some(message), about));
    }
    let view = View::new(store)?;
    let Some(entry) = by_id(store, id)?.filter(shows) else {
        return Ok(row::error("no_match", None, json!({ "id": clean(id) })));
    };
    let limit = limit.map_or(NEIGHBORS_DEFAULT_LIMIT, |limit| {
        usize::try_from(limit).map_or(NEIGHBORS_MAX_LIMIT, |limit| {
            limit.clamp(1, NEIGHBORS_MAX_LIMIT)
        })
    });
    let outgoing = links(&view, &entry, Way::Out, limit)?;
    let incoming = links(&view, &entry, Way::In, limit)?;
    let place = match last_time(&entry) {
        Some(last) if entry.label == NodeLabel::Symbol => view.span_at(&entry, last, None)?,
        _ => view.span(&entry)?,
    };
    let fields: Map<String, Value> = entry
        .stored
        .properties()
        .into_iter()
        .filter_map(|(name, cell)| Some((name, field(&cell)?)))
        .collect();
    let mut fields = Value::Object(fields);
    if let Some(place) = place.filter(|_| entry.label == NodeLabel::Symbol) {
        fields["span"] = span(&place);
    }
    Ok(json!({
        "ok": true,
        "node": node_row(&view, &entry)?,
        "fields": fields,
        "outgoing": outgoing.rows,
        "incoming": incoming.rows,
        "counts": { "outgoing": outgoing.total, "incoming": incoming.total },
        // The store has a node with its links of one time, so all have its status.
        "deleted_counts": {
            "outgoing": if entry.live { 0 } else { outgoing.total },
            "incoming": if entry.live { 0 } else { incoming.total },
        },
        "labels": { "outgoing": outgoing.labels, "incoming": incoming.labels },
        "limit": limit,
        "disclaimer": DISCLAIMER,
    }))
}

fn span(place: &Span) -> Value {
    row::span(place)
}

struct Links {
    rows: Vec<Value>,
    total: usize,
    labels: BTreeMap<&'static str, usize>,
}

fn links(view: &View<'_>, entry: &Entry, way: Way, limit: usize) -> Result<Links, ToolError> {
    let mut labels = EdgeLabel::ALL;
    labels.sort_by_key(|label| label.name());
    let mut links = Links {
        rows: Vec::new(),
        total: 0,
        labels: BTreeMap::new(),
    };
    for label in labels {
        let arrows = match last_time(entry) {
            Some(last) => view.store.arrows_at(entry.id(), way, label, last)?,
            None => view.store.arrows(entry.id(), way, label)?,
        };
        if arrows.is_empty() {
            continue;
        }
        links.total += arrows.len();
        links.labels.insert(label.name(), arrows.len());
        if links.rows.len() >= limit {
            continue;
        }
        let mut others = Vec::new();
        for arrow in arrows {
            let other = view.entry(arrow.other)?;
            others.push((id_of(&other), other));
        }
        others.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, other) in others.into_iter().take(limit - links.rows.len()) {
            let (source, target) = match way {
                Way::In => (&*other, entry),
                Way::Out => (entry, &*other),
            };
            links.rows.push(json!({
                "edge_id": row::link_id(source, label, target),
                "label": label.name(),
                "status": status(entry),
                "node": node_row(view, &other)?,
            }));
        }
    }
    Ok(links)
}

/// The value of a property. `None` for packed data, which only the program
/// can read.
pub fn field(cell: &Cell) -> Option<Value> {
    Some(match cell {
        Cell::Flag(flag) => json!(flag),
        Cell::Integer(number) => json!(number),
        Cell::Number(number) => json!(number),
        Cell::Text(text) => json!(cut(text, FIELD_MAX_CHARS)),
        Cell::List(cells) => cells.iter().filter_map(field).collect(),
        Cell::Nothing => Value::Null,
        _ => return None,
    })
}
