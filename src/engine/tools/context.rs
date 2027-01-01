//! `symbol_context`: what the store knows about one symbol.

use crate::engine::records;
use crate::engine::store::read::{Entry, Way};
use crate::engine::store::{EdgeLabel, Store, Value as Stored};
use crate::evidence_answers::{
    drift_rows, tell_deleted_code, tool_symbol_context_from_records_with_candidate,
};
use crate::ir::{EdgeLabel as Relation, GraphRecord};
use crate::query::{DRIFT_THRESHOLD, HandleScope};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::gone::{before, gone};
use crate::engine::tools::records::{Records, record_id};
use crate::engine::tools::view::{View, by_id, id_of, repo_name};
use crate::engine::tools::{handle, questions, reports, row};

/// The most characters of a doc comment or a signature.
const MOST_TEXT: usize = 2_000;

/// Answers `symbol_context` for the symbol with this full name. `candidate`
/// picks one of several with the name: a record ID, or
/// `path:first_line-last_line`.
///
/// # Errors
///
/// When the store cannot be read.
pub fn symbol_context(
    store: &Store,
    name: &str,
    candidate: Option<&str>,
) -> Result<Value, ToolError> {
    let name = name.trim();
    let candidate = candidate.map(str::trim).filter(|text| !text.is_empty());
    if name.is_empty() && candidate.is_none() {
        let about = json!({ "field": "symbol_name" });
        let message = "symbol_name is required and must be non-empty";
        return Ok(row::error("missing_argument", Some(message), about));
    }
    let view = View::new(store)?;
    if let Some(candidate) = candidate {
        let found = picked(&view, candidate)?;
        // Two repositories can have the same code at one place. That names none.
        let mut live = found.iter().filter(|symbol| symbol.live);
        if let (Some(symbol), None) = (live.next(), live.next()) {
            return context(&view, symbol);
        }
        let about = json!({ "candidate": row::clean(candidate) });
        let mut answer = row::error("no_match", None, about);
        tell_deleted(&view, &found, &mut answer)?;
        return Ok(answer);
    }
    let found = handle::named(&view, name)?;
    let live = found.iter().filter(|symbol| symbol.live).collect();
    let live: Vec<&Entry> = handle::without_modules(live, |symbol| symbol);
    match live[..] {
        [symbol] => context(&view, symbol),
        [] => {
            let about = json!({ "symbol_name": row::clean(name) });
            let deleted = found.iter().map(|symbol| symbol.since).max();
            let message = deleted.and_then(row::time).map(|time| {
                format!("the code no longer has this symbol since {time}; symbol_at reads it")
            });
            let mut answer = row::error("no_match", message.as_deref(), about);
            tell_deleted(&view, &found, &mut answer)?;
            handle::suggest(&view, name, None, &mut answer)?;
            Ok(answer)
        }
        _ => ambiguous(&view, name, &live),
    }
}

/// Adds the symbols of `found` that are gone to a refusal, with what deleted
/// each one.
fn tell_deleted(view: &View<'_>, found: &[Entry], answer: &mut Value) -> Result<(), ToolError> {
    let gone = found.iter().filter(|symbol| !symbol.live).collect();
    let mut gone: Vec<&Entry> = handle::without_modules(gone, |symbol| symbol);
    gone.sort_by_key(|symbol| symbol.key());
    let records = Records::around(view, gone.iter().map(|symbol| symbol.id()), 0, 0)?;
    let mut rows = Vec::new();
    for symbol in gone {
        // The rule for one record ID gives the row of one symbol.
        let mut told = json!({ "error": {} });
        let id = record_id(symbol);
        tell_deleted_code(&mut told, &records.list, &[], &id, HandleScope::Symbols);
        if let Some(Value::Array(told)) = told["error"].get_mut("deleted").map(Value::take) {
            rows.extend(told);
        }
    }
    if !rows.is_empty() {
        answer["error"]["deleted"] = json!(records.shown(rows));
    }
    Ok(())
}

/// The symbols that a candidate of an earlier answer names, deleted or not.
fn picked(view: &View<'_>, candidate: &str) -> Result<Vec<Entry>, ToolError> {
    if let Some(entry) = by_id(view.store, candidate)? {
        let is_symbol = entry.label == crate::engine::store::NodeLabel::Symbol;
        return Ok(is_symbol.then_some(entry).into_iter().collect());
    }
    let Some((path, _)) = candidate.rsplit_once(':') else {
        return Ok(Vec::new());
    };
    let mut symbols = Vec::new();
    for repo in view.repos() {
        let path = format!("{}/{path}", repo_name(repo));
        let with = [("path", Stored::from(path))];
        symbols.extend(questions::SYMBOLS_IN.ask(view.store, &with)?);
    }
    symbols.sort_by_key(Entry::id);
    symbols.dedup_by_key(|symbol| symbol.id());
    // The place of deleted code is in the past, which costs more to read.
    for live in [true, false] {
        let mut found = Vec::new();
        for symbol in symbols.iter().filter(|symbol| symbol.live == live) {
            if place(view, symbol)? == candidate {
                found.push(symbol.clone());
            }
        }
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Ok(Vec::new())
}

fn place(view: &View<'_>, symbol: &Entry) -> Result<String, ToolError> {
    if symbol.live {
        let path = view.path(symbol)?.unwrap_or_default();
        return Ok(row::place_handle(path, view.span(symbol)?));
    }
    let at = before(symbol);
    let path = view.path_at(symbol, Some(at))?.unwrap_or_default();
    let span = gone(view, symbol)?.and_then(|gone| gone.span);
    Ok(row::place_handle(path, span))
}

/// Several symbols have the name. The answer lists them and picks none
/// (ADR 0007).
fn ambiguous(view: &View<'_>, name: &str, symbols: &[&Entry]) -> Result<Value, ToolError> {
    let mut candidates = Vec::new();
    for symbol in symbols {
        candidates.push((
            place(view, symbol)?,
            json!({
                "record_id": id_of(symbol),
                "symbol_name": row::clean(name),
                "repo_relative_path": view.path(symbol)?.map(row::clean),
                "span": view.span(symbol)?.as_ref().map(row::span),
                "file_span_handle": place(view, symbol)?,
            }),
        ));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    let candidates: Vec<Value> = candidates.into_iter().map(|(_, row)| row).collect();
    let message = "the name matches more than one distinct symbol; pass one candidate's \
                   record_id or file:span handle as `candidate`";
    let about = json!({ "symbol_name": row::clean(name), "candidates": candidates });
    Ok(row::error("ambiguous_symbol", Some(message), about))
}

fn context(view: &View<'_>, symbol: &Entry) -> Result<Value, ToolError> {
    let mut facts = vec![fact(view, symbol)?];
    let mut links = Vec::new();
    let mut holders = Vec::new();
    let path = symbol.stored.text("path").unwrap_or_default();
    let files = view.files(path)?;
    for file in files.iter().filter(|file| file.live) {
        // Of two repositories with one name, only one has the symbol.
        let owner = |entry| Ok::<_, ToolError>(view.owner(entry)?.map(Entry::key));
        if owner(file)? != owner(symbol)? {
            continue;
        }
        facts.push(fact(view, file)?);
        holders.push(file);
        for arrow in view
            .store
            .arrows(symbol.id(), Way::In, EdgeLabel::Contains)?
        {
            if arrow.other == file.id() {
                links.push(json!({
                    "record_id": row::link_id(file, EdgeLabel::Contains, symbol),
                    "trust": "source_derived",
                    "label": EdgeLabel::Contains.name(),
                    "source_id": id_of(file),
                    "target_id": id_of(symbol),
                    "summary": null,
                    "git_commit": null,
                    "valid_time": null,
                }));
            }
        }
    }
    let reported = reports(view, symbol, &holders)?;
    let name = symbol.stored.text("name").unwrap_or_default();
    Ok(json!({
        "ok": true,
        "symbol_name": row::clean(name),
        "source_facts": facts,
        "topology_edges": links,
        "observations": reported["observations"],
        "decisions": reported["decisions"],
        "project_state": reported["project_state"],
        "artifacts": reported["artifacts"],
        "verification_evidence": reported["verification_evidence"],
        "drift_history": drift_history(view, symbol)?,
        "unresolved": reported["unresolved"],
        // The store has no approved rules.
        "policy": [],
        "store_coverage": reports::coverage(view.store)?,
    }))
}

/// How the meaning of a symbol changed, from the vectors of its texts. Empty
/// also when the store has no vectors.
fn drift_history(view: &View<'_>, symbol: &Entry) -> Result<Vec<Value>, ToolError> {
    let Some(id) = records::id_of(view.store, &id_of(symbol))? else {
        return Ok(Vec::new());
    };
    let found = records::drifts(view.store, DRIFT_THRESHOLD, Some(&[id]))?;
    let found = found.unwrap_or_default();
    Ok(drift_rows(&[found.records, found.targets].concat()))
}

/// What people and agents report about a symbol and its file, by the rules of
/// `eg query context`.
fn reports(view: &View<'_>, symbol: &Entry, files: &[&Entry]) -> Result<Value, ToolError> {
    let seeds = files.iter().copied().chain([symbol]).map(Entry::id);
    let mut records = Records::around(view, seeds, reports::HOPS, 0)?;
    let anchor = record_id(symbol);
    for file in files {
        // The rules find the file of a symbol through this.
        records.list.push(GraphRecord::edge(
            Relation::Contains,
            record_id(file),
            anchor.clone(),
            None,
            "contains".to_owned(),
        ));
    }
    let list = &records.list;
    let mut answer = tool_symbol_context_from_records_with_candidate(list, "", Some(&anchor));
    records.show(&mut answer);
    Ok(answer)
}

fn fact(view: &View<'_>, entry: &Entry) -> Result<Value, ToolError> {
    let path = view.path(entry)?.map(row::clean);
    // The name of a file is its path.
    let name = entry.stored.text("name").map(row::clean);
    let mut fact = json!({
        "record_id": id_of(entry),
        "kind": entry.label.name(),
        "trust": "source_derived",
        "name": name.or_else(|| path.clone()),
        "repo_relative_path": path,
        "span": view.span(entry)?.as_ref().map(row::span),
        "git_commit": view.commit_now(entry)?,
        "valid_time": row::time(entry.since),
        "language": row::language(view, entry)?,
        "symbol_kind": entry.stored.text("kind"),
    });
    for name in ["visibility", "signature", "doc"] {
        if let Some(text) = entry.stored.text(name) {
            fact[name] = json!(row::cut(text, MOST_TEXT));
        }
    }
    Ok(fact)
}
