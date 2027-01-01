//! Compares the tools that say what one symbol is, and what there is.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use aletheia_egregore::GraphRecord;
use aletheia_egregore::code_search::{Embed, embeddable_text};
use aletheia_egregore::engine::store::Store;
use aletheia_egregore::engine::tools::{
    AtQuestion, BrowseQuery, CodeVectors, RangeQuestion, browse_nodes, node_neighbors,
    range_radius, symbol_at, symbol_context,
};
use aletheia_egregore::ir::{EmbeddingModel, NodeKind};
use aletheia_egregore::query;
use serde_json::{Value, json};

use super::{Outcome, key, list, text};

/// What both answers say of a symbol or a file.
fn facts(row: &Value, id: &str) -> Value {
    let span = &row["span"];
    json!({
        "id": key(row[id].as_str().unwrap_or_default()),
        "name": row["name"],
        "path": row["repo_relative_path"],
        "symbol_kind": row["symbol_kind"],
        "span": [span["start_line"], span["end_line"], span["start_byte"], span["end_byte"]],
    })
}

/// Each group of symbols with one full name, by the name.
fn named(records: &[GraphRecord]) -> BTreeMap<&str, Vec<&GraphRecord>> {
    let mut named: BTreeMap<&str, Vec<&GraphRecord>> = BTreeMap::new();
    for record in records {
        if let GraphRecord::Node {
            kind: NodeKind::Symbol,
            name: Some(name),
            ..
        } = record
        {
            named.entry(name).or_default().push(record);
        }
    }
    named
}

/// `symbol_context`, and `symbol_at` for the present, for every `step`th name.
pub fn symbols(records: &[GraphRecord], store: &Store, count: usize) -> Outcome<Vec<String>> {
    let named = named(records);
    let step = named.len().div_ceil(count).max(1);
    let mut wrong = Vec::new();
    for (name, nodes) in named.iter().step_by(step) {
        let old = query::symbol_context(records, name);
        let new = symbol_context(store, name, None)?;
        let at = symbol_at(
            store,
            &AtQuestion {
                name,
                as_of: Some("2200-01-01T00:00:00Z"),
                ..AtQuestion::default()
            },
        )?;
        if nodes.len() > 1 {
            let old: BTreeSet<String> = nodes.iter().map(|node| key(node.id())).collect();
            for (tool, answer) in [("symbol_context", &new), ("symbol_at", &at)] {
                let candidates = list(&answer["error"]["candidates"]);
                let found: BTreeSet<String> =
                    candidates.map(|row| text(row, "record_id")).collect();
                if old != found {
                    wrong.push(format!("{tool} {name}\n  old {old:?}\n  new {found:?}"));
                }
            }
            continue;
        }
        let mut of_old = Vec::new();
        for record in &old.source_facts {
            of_old.push(facts(&serde_json::to_value(record)?, "id"));
        }
        let mut of_new: Vec<Value> = list(&new["source_facts"])
            .map(|row| facts(row, "record_id"))
            .collect();
        of_old.sort_by_key(ToString::to_string);
        of_new.sort_by_key(ToString::to_string);
        if of_old != of_new {
            wrong.push(format!(
                "symbol_context {name}\n  old {}\n  new {}",
                json!(of_old),
                json!(of_new)
            ));
        }
        let mut symbol = facts(&serde_json::to_value(nodes[0])?, "id");
        // The row of `symbol_at` never had it.
        symbol["symbol_kind"] = Value::Null;
        let at = facts(&at["symbol"], "record_id");
        if symbol != at {
            wrong.push(format!("symbol_at {name}\n  old {symbol}\n  new {at}"));
        }
    }
    Ok(wrong)
}

/// The IDs of every page of a kind, and how many the answer counted.
fn pages(
    mut browse: impl FnMut(Option<&str>) -> Outcome<Value>,
) -> Outcome<(BTreeSet<String>, u64)> {
    let mut found = BTreeSet::new();
    let mut after: Option<String> = None;
    loop {
        let page = browse(after.as_deref())?;
        found.extend(list(&page["nodes"]).map(|row| text(row, "id")));
        match page["next_after"].as_str() {
            Some(next) => after = Some(next.to_owned()),
            None => return Ok((found, page["total"].as_u64().unwrap_or_default())),
        }
    }
}

/// The nodes of some kinds with a text in their ID, name or path.
fn holding(records: &[GraphRecord], kinds: &[&str], text: &str) -> BTreeSet<String> {
    let text = text.to_lowercase();
    let mut found = BTreeSet::new();
    for record in records {
        if let GraphRecord::Node {
            id,
            kind,
            name,
            repo_relative_path: path,
            ..
        } = record
            && kinds.contains(&kind.as_str())
            && [Some(id), name.as_ref(), path.as_ref()]
                .into_iter()
                .flatten()
                .any(|field| field.to_lowercase().contains(&text))
        {
            found.insert(super::key(id));
        }
    }
    found
}

/// `browse_nodes` for the kinds of code, for all of it and for some texts.
pub fn browsing(records: &[GraphRecord], store: &Store) -> Outcome<Vec<String>> {
    let named = named(records);
    let step = named.len().div_ceil(4).max(1);
    let mut wrong = Vec::new();
    let some = named.keys().step_by(step).map(|name| {
        // The end of a name, in capitals. A text with `::` is never in an ID.
        let from = name.rfind("::").unwrap_or_default();
        Some(name[from..].to_uppercase()).filter(|text| text.len() > 4)
    });
    let texts: Vec<Option<String>> = some.flatten().map(Some).chain([None]).collect();
    for text in &texts {
        for (new_kind, old_kinds) in [("File", &["File"][..]), ("Symbol", &["Symbol", "Module"])] {
            // A page of the old answer costs a pass over the records.
            if text.is_none() {
                let old: usize = records
                    .iter()
                    .filter(|record| {
                        matches!(record, GraphRecord::Node { kind, .. }
                            if old_kinds.contains(&kind.as_str()))
                    })
                    .map(GraphRecord::id)
                    .collect::<BTreeSet<_>>()
                    .len();
                let query = BrowseQuery {
                    kind: Some(new_kind),
                    ..BrowseQuery::default()
                };
                let new = browse_nodes(store, &query)?["total"].as_u64();
                if new != Some(old as u64) {
                    wrong.push(format!("browse_nodes {new_kind}: old {old}, new {new:?}"));
                }
                continue;
            }
            let query = |kind| BrowseQuery {
                text: text.as_deref(),
                kind: Some(kind),
                limit: Some(200),
                ..BrowseQuery::default()
            };
            let old = holding(records, old_kinds, text.as_deref().unwrap_or_default());
            let (new, total) = pages(|after| {
                Ok(browse_nodes(
                    store,
                    &BrowseQuery {
                        after,
                        ..query(new_kind)
                    },
                )?)
            })?;
            if old != new || total != new.len() as u64 {
                let (less, more) = (old.difference(&new), new.difference(&old));
                let less: Vec<_> = less.take(5).collect();
                let more: Vec<_> = more.take(5).collect();
                wrong.push(format!(
                    "browse_nodes {new_kind} {text:?}\n  old {less:?}\n  new {more:?}, {total}"
                ));
            }
        }
    }
    Ok(wrong)
}

/// The most links that an answer has for each way.
const MOST_LINKS: u64 = 500;

/// How many links of each label a node has, by the names of the store. Calls
/// are left to `blast_radius`, which takes the guesses apart. `None` when the
/// answer does not have them all.
fn links(answer: &Value) -> Option<BTreeMap<String, u64>> {
    let mut links = BTreeMap::new();
    for way in ["incoming", "outgoing"] {
        if answer["counts"][way].as_u64()? > MOST_LINKS {
            return None;
        }
        for link in list(&answer[way]) {
            let label = match link["label"].as_str()? {
                "DEFINES" => "CONTAINS",
                label @ ("REFERENCES" | "IMPLEMENTS" | "CONSTRUCTS" | "CONTAINS") => label,
                _ => continue,
            };
            // The store has the marks in the file, with no node of their own.
            let node = &link["node"];
            if !matches!(node["kind"].as_str()?, "File" | "Module" | "Symbol") {
                continue;
            }
            *links.entry(format!("{way} {label}")).or_default() += 1;
        }
    }
    Some(links)
}

/// The edges of one node in the records, in the shape of `node_neighbors`.
fn edges_at<'a>(
    kinds: &BTreeMap<&str, NodeKind>,
    edges: impl Iterator<Item = &'a GraphRecord>,
    handle: &str,
) -> Value {
    let (mut incoming, mut outgoing) = (Vec::new(), Vec::new());
    for edge in edges {
        let GraphRecord::Edge {
            label,
            source,
            target,
            ..
        } = edge
        else {
            continue;
        };
        for (end, other, way) in [
            (target, source, &mut incoming),
            (source, target, &mut outgoing),
        ] {
            if end == handle
                && let Some(kind) = kinds.get(other.as_str())
            {
                way.push(json!({ "label": label.as_str(), "node": { "kind": kind.as_str() } }));
            }
        }
    }
    let counts = json!({ "incoming": incoming.len(), "outgoing": outgoing.len() });
    json!({ "incoming": incoming, "outgoing": outgoing, "counts": counts })
}

/// `node_neighbors` of some symbols.
pub fn neighbors<'a>(
    records: &[GraphRecord],
    store: &Store,
    handles: impl IntoIterator<Item = &'a str>,
) -> Outcome<Vec<String>> {
    let mut kinds: BTreeMap<&str, NodeKind> = BTreeMap::new();
    let mut edges: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
    for record in records {
        match record {
            GraphRecord::Node { id, kind, .. } => {
                kinds.insert(id, *kind);
            }
            GraphRecord::Edge { id, .. } => {
                edges.insert(id, record);
            }
            GraphRecord::Tombstone { .. } => {}
        }
    }
    let mut wrong = Vec::new();
    for handle in handles {
        let old = links(&edges_at(&kinds, edges.values().copied(), handle));
        let new = links(&node_neighbors(store, handle, Some(MOST_LINKS))?);
        if old.is_some() && new.is_some() && old != new {
            wrong.push(format!(
                "node_neighbors {handle}\n  old {old:?}\n  new {new:?}"
            ));
        }
    }
    Ok(wrong)
}

/// Keeps the texts and makes no real vectors.
#[derive(Default)]
struct Texts(Mutex<Vec<String>>);

impl Embed for Texts {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        let mut seen = self.0.lock().map_err(|error| error.to_string())?;
        seen.extend(texts.iter().map(|text| (*text).to_owned()));
        drop(seen);
        Ok(vec![vec![1.0; 256]; texts.len()])
    }

    fn identity(&self) -> EmbeddingModel {
        EmbeddingModel {
            provider: "test".to_owned(),
            name: "texts".to_owned(),
            version: "1".to_owned(),
            dim: 256,
            content_hash: "none".to_owned(),
        }
    }
}

/// `search_code`: the same texts give the same vectors, so the texts are what
/// can differ.
pub fn searched_texts(records: &[GraphRecord], store: &Store) -> Outcome<Vec<String>> {
    let mut old: Vec<String> = records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                kind: NodeKind::Symbol,
                symbol_kind,
                role,
                repo_relative_path,
                name,
                summary,
                ..
            } => embeddable_text(
                symbol_kind.as_deref(),
                role.is_some_and(|role| role.as_str() == "test"),
                repo_relative_path.as_deref(),
                name.as_deref(),
                summary,
            ),
            _ => None,
        })
        .collect();
    let texts = Texts::default();
    CodeVectors::default().follow(store, &texts, |_| true)?;
    let mut new = texts.0.into_inner()?;
    // The first text only asks whether the model works.
    new.retain(|text| text != "probe");
    old.sort_unstable();
    new.sort_unstable();
    if old == new {
        return Ok(Vec::new());
    }
    let first = old.iter().zip(&new).find(|(old, new)| old != new);
    Ok(vec![format!(
        "search_code: {} old texts, {} new, first difference\n  {first:?}",
        old.len(),
        new.len()
    )])
}

/// `blast_radius` of a range: the code that differs between two commits.
pub fn ranges(
    records: &[GraphRecord],
    store: &Store,
    ranges: &[(String, String)],
) -> Outcome<Vec<String>> {
    let mut wrong = Vec::new();
    for (base, head) in ranges {
        let old = query::range_deltas(records, base, head, None)
            .map_err(|error| format!("{base}..{head}: {error:?}"))?;
        let range = format!("{base}..{head}");
        let new = range_radius(
            store,
            &RangeQuestion {
                range: &range,
                depth: Some(1),
                repo: None,
            },
        )?;
        for (name, items) in [
            ("added_symbols", &old.added_symbols),
            ("modified_symbols", &old.modified_symbols),
            ("removed_symbols", &old.removed_symbols),
            ("added_files", &old.added_files),
            ("modified_files", &old.modified_files),
            ("removed_files", &old.removed_files),
        ] {
            let old: BTreeSet<String> = items.iter().map(|item| key(item.record_id)).collect();
            let ids = list(&new["range"][name]).filter_map(Value::as_str);
            let new: BTreeSet<String> = ids.map(key).collect();
            if old != new {
                let less: Vec<_> = old.difference(&new).take(5).collect();
                let more: Vec<_> = new.difference(&old).take(5).collect();
                wrong.push(format!("{range} {name}\n  old {less:?}\n  new {more:?}"));
            }
        }
        // The old count also has the second parent of each merge.
        let count = new["range"]["commit_count"].as_u64().unwrap_or_default();
        if count == 0 || count > old.range_commit_count as u64 {
            wrong.push(format!(
                "{range}: {} commits, {count}",
                old.range_commit_count
            ));
        }
    }
    Ok(wrong)
}
