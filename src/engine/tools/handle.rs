//! What a person or an agent points at: a record ID, a path or a name.

use std::collections::BTreeSet;

use crate::engine::store::read::{Entry, EntryId, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, NodeRef, Value};
use crate::query::{MAX_NAME_SUGGESTIONS, is_bare_symbol_name};
use serde_json::json;

use crate::engine::tools::error::ToolError;
use crate::engine::tools::questions;
use crate::engine::tools::row::{clean, error, place_handle};
use crate::engine::tools::view::{Unselected, View, id_of, record_key, repo_name};

const HINT: &str = "symbol names are qualified; ask again with the `name` or `record_id` of one";

/// The code that a handle means.
pub struct Target {
    /// `symbol` or `file`.
    pub kind: &'static str,
    /// Several symbols of one repository can have one name.
    pub anchors: Vec<Entry>,
}

/// Either what was asked for, or the answer that says why there is none.
pub type Found<T> = Result<T, serde_json::Value>;

/// The repository that `selector` names, or `None` for the whole store.
pub fn scope<'v>(view: &'v View<'_>, selector: Option<&str>) -> Found<Option<&'v Entry>> {
    let Some(selector) = selector.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    view.select(selector).map(Some).map_err(|failed| {
        let mut about = json!({ "selector": clean(selector) });
        match failed {
            Unselected::Unknown => error("unknown_repository_selector", None, about),
            Unselected::Ambiguous(candidates) => {
                about["candidates"] = json!(candidates);
                error("ambiguous_repository_selector", None, about)
            }
        }
    })
}

/// The code that `handle` means, in the repository `scope`.
pub fn target(
    view: &View<'_>,
    handle: &str,
    scope: Option<&Entry>,
) -> Result<Found<Target>, ToolError> {
    let unsupported = |message: &str| {
        let about = json!({ "handle": clean(handle) });
        Ok(Err(error("unsupported_handle", Some(message), about)))
    };
    if handle.is_empty() {
        return unsupported("handle cannot be empty");
    }
    if let Some((label, key)) = handle
        .split_once(':')
        .filter(|(_, key)| !key.starts_with(':'))
        .and_then(|(label, key)| Some((NodeLabel::from_name(label)?, key)))
    {
        if !matches!(label, NodeLabel::Symbol | NodeLabel::File) {
            return unsupported(&format!(
                "handle names a {} node; use the handle of a symbol or a file",
                label.name()
            ));
        }
        return by_key(view, handle, scope, &[label], key);
    }
    if handle.starts_with("codegraph:") {
        let Some(key) = record_key(handle) else {
            return unsupported("malformed canonical codegraph ID");
        };
        return by_key(
            view,
            handle,
            scope,
            &[NodeLabel::Symbol, NodeLabel::File],
            key,
        );
    }

    let mut files: Vec<Entry> = view.files(handle)?.to_vec();
    for repo in view.repos() {
        files.extend_from_slice(&view.files(&format!("{}/{handle}", repo_name(repo)))?);
    }
    let files = distinct(files);
    let symbols = named(view, handle)?;
    let any = !files.is_empty() || !symbols.is_empty();
    for (kind, found) in [("file", files), ("symbol", symbols)] {
        let live = without_modules(in_scope(view, found, scope)?, |entry| entry);
        if live.is_empty() {
            continue;
        }
        if let Some(candidates) = across_repos(view, &live)? {
            let about = json!({ "handle": clean(handle), "candidates": candidates });
            let message = "handle matches more than one live record";
            return Ok(Err(error("ambiguous_handle", Some(message), about)));
        }
        return Ok(Ok(Target {
            kind,
            anchors: live,
        }));
    }
    nothing(view, handle, scope, any).map(Err)
}

/// The symbols with a full name, deleted or not. Leave out the ones that the
/// question does not mean, then ask [`without_modules`].
pub fn named(view: &View<'_>, name: &str) -> Result<Vec<Entry>, ToolError> {
    let with = [("name", Value::from(name))];
    Ok(questions::NAMED.ask(view.store, &with)?)
}

/// Leaves out the modules when something else is there too.
///
/// This comes after the filters for the repository and for deleted code. Before
/// them, a function of another repository would hide the module that was asked
/// for.
pub fn without_modules<T>(mut found: Vec<T>, symbol: impl Fn(&T) -> &Entry) -> Vec<T> {
    if found.iter().any(|one| !is_module(symbol(one))) {
        found.retain(|one| !is_module(symbol(one)));
    }
    found
}

pub fn is_module(entry: &Entry) -> bool {
    entry.stored.text("kind") == Some("module")
}

fn by_key(
    view: &View<'_>,
    handle: &str,
    scope: Option<&Entry>,
    labels: &[NodeLabel],
    key: &str,
) -> Result<Found<Target>, ToolError> {
    let mut deleted = false;
    for label in labels {
        let Some(entry) = view.store.entry(&NodeRef::new(*label, key))? else {
            continue;
        };
        deleted |= !entry.live;
        let kind = if *label == NodeLabel::File {
            "file"
        } else {
            "symbol"
        };
        let anchors = in_scope(view, vec![entry], scope)?;
        if !anchors.is_empty() {
            return Ok(Ok(Target { kind, anchors }));
        }
    }
    nothing(view, handle, scope, deleted).map(Err)
}

/// Keeps the live entries of a repository.
pub fn in_scope(
    view: &View<'_>,
    mut found: Vec<Entry>,
    scope: Option<&Entry>,
) -> Result<Vec<Entry>, ToolError> {
    found.retain(|entry| entry.live);
    let Some(scope) = scope else {
        return Ok(found);
    };
    let mut kept = Vec::new();
    for entry in found {
        if view.owner(&entry)?.map(Entry::key) == Some(scope.key()) {
            kept.push(entry);
        }
    }
    Ok(kept)
}

fn distinct(mut found: Vec<Entry>) -> Vec<Entry> {
    found.sort_by_key(Entry::id);
    found.dedup_by_key(|entry| entry.id());
    found
}

/// The IDs of `found` when they are in several repositories.
fn across_repos(view: &View<'_>, found: &[Entry]) -> Result<Option<Vec<String>>, ToolError> {
    let mut owners = Vec::new();
    for entry in found {
        owners.push(view.owner(entry)?.map(Entry::key));
    }
    owners.sort_unstable();
    owners.dedup();
    let mut ids: Vec<String> = found.iter().map(id_of).collect();
    ids.sort_unstable();
    Ok((owners.len() > 1).then_some(ids))
}

/// The answer when nothing live matches.
fn nothing(
    view: &View<'_>,
    handle: &str,
    scope: Option<&Entry>,
    deleted: bool,
) -> Result<serde_json::Value, ToolError> {
    let code = if deleted { "stale_handle" } else { "no_match" };
    let message = "handle resolves to no live record";
    let mut answer = error(code, Some(message), json!({ "handle": clean(handle) }));
    if !deleted {
        suggest(view, handle, scope, &mut answer)?;
    }
    Ok(answer)
}

/// Adds the full names that end with a bare name, so that a caller can ask
/// again with one. It never picks one itself (ADR 0007).
pub fn suggest(
    view: &View<'_>,
    name: &str,
    scope: Option<&Entry>,
    answer: &mut serde_json::Value,
) -> Result<(), ToolError> {
    if !is_bare_symbol_name(name) {
        return Ok(());
    }
    let with = [("name", Value::from(name))];
    let found = questions::ENDS_WITH.ask(view.store, &with)?;
    let mut found = in_scope(view, found, scope)?;
    found.retain(|entry| !is_module(entry));
    if found.is_empty() {
        return Ok(());
    }
    let mut rows = Vec::new();
    for entry in &found {
        let path = view.path(entry)?.unwrap_or_default();
        let start = view.span(entry)?.map(|span| span.start_line);
        let name = entry.stored.text("name").unwrap_or_default();
        rows.push((name, path, start, id_of(entry), entry));
    }
    rows.sort_by(|a, b| (a.0, a.1, a.2, &a.3).cmp(&(b.0, b.1, b.2, &b.3)));
    let mut suggestions = Vec::new();
    for (name, path, _, id, entry) in rows.into_iter().take(MAX_NAME_SUGGESTIONS) {
        suggestions.push(json!({
            "record_id": id,
            "name": clean(name),
            "repo_relative_path": clean(path),
            "file_span_handle": place_handle(path, view.span(entry)?),
        }));
    }
    answer["error"]["suggestions"] = json!(suggestions);
    answer["error"]["suggestions_total"] = json!(found.len());
    answer["error"]["hint"] = json!(HINT);
    Ok(())
}

/// Every symbol inside a file or a module, at any depth.
pub fn inside_of(view: &View<'_>, container: EntryId) -> Result<BTreeSet<EntryId>, ToolError> {
    let mut found = BTreeSet::new();
    let mut open = vec![container];
    while let Some(at) = open.pop() {
        for arrow in view.store.arrows(at, Way::Out, EdgeLabel::Contains)? {
            // A manifest contains its dependencies.
            let is_symbol = view.entry(arrow.other)?.label == NodeLabel::Symbol;
            if is_symbol && found.insert(arrow.other) {
                open.push(arrow.other);
            }
        }
    }
    Ok(found)
}
