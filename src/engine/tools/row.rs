//! How nodes and links look in an answer.

use crate::embeddings::sanitized_handle;
use crate::engine::store::pack::Span;
use crate::engine::store::read::Entry;
use crate::engine::store::{EdgeLabel, ValidTime};
use chrono::{DateTime, SecondsFormat};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::view::{View, id_of};

/// A text from the store or from a caller, with no control characters. An
/// agent or a person wrote it.
pub fn clean(text: &str) -> String {
    sanitized_handle(text)
}

/// [`clean`], and cut at `most` characters with a mark.
pub fn cut(text: &str, most: usize) -> String {
    let mut text = clean(text);
    if let Some((end, _)) = text.char_indices().nth(most) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// The answer to a question that has none.
pub fn error(code: &str, message: Option<&str>, about: Value) -> Value {
    let mut error = json!({ "code": code });
    if let Some(message) = message {
        error["message"] = json!(message);
    }
    if let (Some(error), Value::Object(about)) = (error.as_object_mut(), about) {
        error.extend(about);
    }
    json!({ "ok": false, "error": error })
}

/// A time as RFC 3339 in UTC.
pub fn time(at: ValidTime) -> Option<String> {
    let time = DateTime::from_timestamp_micros(at.micros())?;
    Some(time.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

pub fn span(place: &Span) -> Value {
    let mut span = json!({
        "start_byte": place.start_byte,
        "end_byte": place.end_byte,
        "start_line": place.start_line,
        "end_line": place.end_line,
    });
    if let Some((start, end)) = place.columns {
        span["start_column"] = json!(start);
        span["end_column"] = json!(end);
    }
    span
}

/// The lines of a place, and nothing else.
pub fn lines(place: &Span) -> Value {
    json!({ "start_line": place.start_line, "end_line": place.end_line })
}

/// `path:first-last`, or the path alone.
pub fn place_handle(path: &str, span: Option<Span>) -> String {
    let path = clean(path);
    span.map_or_else(
        || path.clone(),
        |span| format!("{path}:{}-{}", span.start_line, span.end_line),
    )
}

/// The ID of a link: its source, label and target have one live link.
pub fn link_id(source: &Entry, label: EdgeLabel, target: &Entry) -> String {
    format!("{}:{}:{}", label.name(), source.key(), target.key())
}

/// What an agent needs to find a node.
pub fn handle(view: &View<'_>, entry: &Entry) -> Result<Value, ToolError> {
    let mut row = json!({ "record_id": id_of(entry), "kind": entry.label.name() });
    if let Some(name) = entry.stored.text("name") {
        row["name"] = json!(clean(name));
    }
    if let Some(path) = view.path(entry)? {
        row["repo_relative_path"] = json!(clean(path));
    }
    if let Some(place) = view.span(entry)? {
        row["span"] = span(&place);
    }
    Ok(row)
}

/// The language of a node: that of its file.
pub fn language(view: &View<'_>, entry: &Entry) -> Result<Option<String>, ToolError> {
    let Some(path) = entry.stored.text("path") else {
        return Ok(None);
    };
    let files = view.files(path)?;
    let language = files.iter().find_map(|file| file.stored.text("language"));
    Ok(language.map(str::to_owned))
}
