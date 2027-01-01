//! `query`: a question that an agent writes, in Cypher or AQL.
//!
//! The rows come a page at a time from an open query. The next page goes on
//! where the last one ended. An open query takes memory, so few can be open, and
//! each one ends after some minutes.
//!
//! A query is not pinned to one moment. No property index serves `AS OF`, so a
//! pinned query reads all nodes of its label. An answer says instead whether the
//! store changed since the query started.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::engine::store::question::{Cell, Language, Row, Rows};
use crate::engine::store::schema::{Index, KEY, Kind, LIVE, SINCE};
use crate::engine::store::{EdgeLabel, NodeLabel, Store, StoreError, Value as Stored};
use serde_json::{Map, Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::explore::field;
use crate::engine::tools::row::{self, clean};
use crate::engine::tools::view::{View, id_of};

/// The rows of a page, when the question does not say.
pub const QUERY_DEFAULT_LIMIT: usize = 100;
/// The most rows of a page.
pub const QUERY_MAX_LIMIT: usize = 1_000;
/// The most characters of a page. A row that goes past it is on the next page.
const MOST_CHARACTERS: usize = 200_000;
/// The most open queries. The one that nobody used for the longest time ends
/// when another one needs its place.
const MOST_OPEN: usize = 8;
/// An open query ends after this time. The database stops it then too.
const MOST_AGE: Duration = Duration::from_mins(5);

/// A question that an agent wrote.
#[derive(Debug, Clone, Copy, Default)]
pub struct Asked<'a> {
    /// The query. Without it and `cursor`, the answer lists what the store
    /// holds.
    pub text: Option<&'a str>,
    /// `cypher`, which is the default, or `aql`.
    pub language: Option<&'a str>,
    /// Values for the parameters of a Cypher query: an object of texts, whole
    /// numbers, and yes or no.
    pub parameters: Option<&'a Value>,
    /// The cursor of the page before.
    pub cursor: Option<&'a str>,
    /// The rows of a page.
    pub limit: Option<u64>,
}

struct Open {
    rows: Rows,
    /// The row after the last page: it did not fit, or it proved that there is
    /// one more.
    next: Option<Value>,
    /// [`Store::changes`] from before the query.
    changes: u64,
    started: Instant,
    used: Instant,
}

/// The number of the last cursor. All stores of the process share it, because
/// `eg mcp` opens a new copy after a change. A cursor of the old copy must
/// never be a cursor of the new one, which reads other rows.
static LAST: AtomicU64 = AtomicU64::new(0);

/// The open queries of a store. Each server keeps one of these.
#[derive(Default)]
pub struct Cursors {
    open: Mutex<Opened>,
}

#[derive(Default)]
struct Opened {
    queries: BTreeMap<u64, Open>,
}

impl std::fmt::Debug for Cursors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cursors({} open)", self.opened().queries.len())
    }
}

impl Cursors {
    /// Answers `query`.
    ///
    /// # Errors
    ///
    /// When the store cannot be read. A question that is wrong is an answer.
    pub fn query(&self, store: &Store, asked: &Asked<'_>) -> Result<Value, ToolError> {
        let limit = asked.limit.map_or(QUERY_DEFAULT_LIMIT, |limit| {
            usize::try_from(limit).map_or(QUERY_MAX_LIMIT, |limit| limit.clamp(1, QUERY_MAX_LIMIT))
        });
        let given = |text: Option<&'_ str>| {
            text.map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let (id, open) = match (given(asked.text), given(asked.cursor)) {
            (None, None) => return Ok(schema()),
            (Some(_), Some(_)) => {
                let message =
                    "pass `text` for a new question or `cursor` for the next page, not both";
                return Ok(row::error(
                    "unsupported_combination",
                    Some(message),
                    json!({}),
                ));
            }
            (None, Some(cursor)) => match self.take(&cursor) {
                Some(found) => found,
                None => return Ok(gone(&cursor)),
            },
            (Some(text), None) => {
                let changes = store.changes();
                let started = match start(store, &text, asked) {
                    Ok(started) => started,
                    Err(answer) => return Ok(answer),
                };
                let now = Instant::now();
                let open = Open {
                    rows: started,
                    next: None,
                    changes,
                    started: now,
                    used: now,
                };
                (LAST.fetch_add(1, Ordering::Relaxed) + 1, open)
            }
        };
        self.page(store, id, open, limit)
    }

    fn page(
        &self,
        store: &Store,
        id: u64,
        mut open: Open,
        limit: usize,
    ) -> Result<Value, ToolError> {
        let view = View::new(store)?;
        let mut rows = Vec::new();
        let mut characters = 0;
        // It reads one row ahead, so that the last page has no cursor.
        loop {
            let row = match open.next.take() {
                Some(row) => row,
                None => match open.rows.next() {
                    None => break,
                    Some(Ok(cells)) => shown(&view, cells)?,
                    Some(Err(error)) => return Ok(refused(&error)),
                },
            };
            let size = row.to_string().chars().count();
            // The rows before it go out first.
            if rows.is_empty() && size > MOST_CHARACTERS {
                return Ok(too_large(size));
            }
            if rows.len() == limit || characters + size > MOST_CHARACTERS {
                open.next = Some(row);
                break;
            }
            characters += size;
            rows.push(row);
        }
        let cursor = open.next.is_some().then(|| id.to_string());
        let answer = json!({
            "ok": true,
            "rows": rows,
            "cursor": cursor,
            "store_changed": store.changes() != open.changes,
            "disclaimer": "Rows are what the store holds, deleted nodes too: filter on \
                           `live = true`. A row is a lead, not proof.",
        });
        if cursor.is_some() {
            self.put(id, open);
        }
        Ok(answer)
    }

    fn opened(&self) -> MutexGuard<'_, Opened> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes an open query out, so that two callers never read one.
    fn take(&self, cursor: &str) -> Option<(u64, Open)> {
        let id = cursor.parse().ok()?;
        self.end_old();
        let open = self.opened().queries.remove(&id)?;
        Some((id, open))
    }

    fn put(&self, id: u64, mut open: Open) {
        self.end_old();
        open.used = Instant::now();
        let mut opened = self.opened();
        opened.queries.insert(id, open);
        if opened.queries.len() > MOST_OPEN {
            let oldest = opened.queries.iter().min_by_key(|(_, open)| open.used);
            if let Some(id) = oldest.map(|(id, _)| *id) {
                opened.queries.remove(&id);
            }
        }
    }

    /// Ends the queries that are too old. A server calls it now and then, so
    /// that a query that nobody goes on with gives its memory back.
    pub fn end_old(&self) {
        self.opened()
            .queries
            .retain(|_, open| open.started.elapsed() < MOST_AGE);
    }
}

fn start(store: &Store, text: &str, asked: &Asked<'_>) -> Result<Rows, Value> {
    let language = match asked.language.map(str::to_ascii_lowercase).as_deref() {
        None | Some("" | "cypher") => Language::Cypher,
        Some("aql") => Language::Aql,
        Some(other) => {
            let message = format!(
                "`{}` is no language here; use `cypher` or `aql`",
                clean(other)
            );
            return Err(row::error(
                "bad_request",
                Some(&message),
                json!({ "field": "language" }),
            ));
        }
    };
    let parameters = parameters(asked.parameters)?;
    if language == Language::Aql && !parameters.is_empty() {
        let message = "AQL takes no parameters; write the values into the query, or use cypher";
        return Err(row::error(
            "bad_request",
            Some(message),
            json!({ "field": "parameters" }),
        ));
    }
    let with: Vec<(&str, Stored)> = parameters
        .iter()
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect();
    store
        .question(language, text, &with)
        .map_err(|error| refused(&error))
}

fn parameters(given: Option<&Value>) -> Result<Vec<(String, Stored)>, Value> {
    let wrong = || {
        let message = "`parameters` is an object of texts, whole numbers, and true or false";
        row::error(
            "bad_request",
            Some(message),
            json!({ "field": "parameters" }),
        )
    };
    let given = match given {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(given)) => given,
        Some(_) => return Err(wrong()),
    };
    given
        .iter()
        .map(|(name, value)| {
            let value = match value {
                Value::String(text) => Stored::from(text.as_str()),
                Value::Bool(flag) => Stored::from(*flag),
                Value::Number(number) => Stored::from(number.as_i64().ok_or_else(wrong)?),
                _ => return Err(wrong()),
            };
            Ok((name.clone(), value))
        })
        .collect()
}

fn refused(error: &StoreError) -> Value {
    let code = match error {
        StoreError::Writes(_) => "read_only",
        _ => "query_refused",
    };
    let hint = "ask with no `text` for the labels and their properties";
    row::error(
        code,
        Some(&clean(&error.to_string())),
        json!({ "hint": hint }),
    )
}

fn too_large(size: usize) -> Value {
    let message = format!(
        "the next row has {size} characters and a page at most {MOST_CHARACTERS}; return fewer \
         properties, or leave the row out"
    );
    row::error(
        "row_too_large",
        Some(&message),
        json!({ "characters": size }),
    )
}

fn gone(cursor: &str) -> Value {
    let message = "the query behind this cursor has ended: it was read to its end, was open for \
                   5 minutes, made place for a newer one, the server restarted, or `eg mcp` read \
                   the store again after a change; ask again";
    row::error(
        "cursor_gone",
        Some(message),
        json!({ "cursor": row::cut(cursor, 64) }),
    )
}

fn shown(view: &View<'_>, cells: Row) -> Result<Value, ToolError> {
    let mut row = Map::new();
    for (name, cell) in cells {
        let value = match cell {
            Cell::Node(node) => {
                let mut value = content(node.stored.properties());
                value.insert("id".to_owned(), json!(id_of(&node)));
                Value::Object(value)
            }
            Cell::Link(link) => {
                let mut value = content(link.stored.properties());
                let (source, target) = (view.entry(link.source)?, view.entry(link.target)?);
                value.insert("label".to_owned(), json!(link.label.name()));
                value.insert("source".to_owned(), json!(id_of(&source)));
                value.insert("target".to_owned(), json!(id_of(&target)));
                Value::Object(value)
            }
            other => field(&other).unwrap_or(Value::Null),
        };
        row.insert(clean(&name), value);
    }
    Ok(Value::Object(row))
}

fn content(properties: Vec<(String, Cell)>) -> Map<String, Value> {
    properties
        .into_iter()
        .filter_map(|(name, cell)| Some((name, field(&cell)?)))
        .collect()
}

/// What the store holds, so that an agent can write a question.
fn schema() -> Value {
    let kind = |kind: Kind| match kind {
        Kind::Text => "text",
        Kind::Integer => "integer",
        Kind::Flag => "flag",
        Kind::Bytes | Kind::Vector => "packed",
    };
    let mut nodes = Map::new();
    for label in NodeLabel::ALL {
        let mut properties = Map::new();
        properties.insert(KEY.to_owned(), json!("text, ordered index"));
        properties.insert(LIVE.to_owned(), json!("flag"));
        properties.insert(SINCE.to_owned(), json!("integer"));
        for property in label.properties() {
            let index = match property.index {
                Index::None => "",
                Index::Equal => ", index",
                Index::Ordered => ", ordered index",
            };
            let text = format!("{}{index}", kind(property.kind));
            properties.insert(property.name.to_owned(), json!(text));
        }
        nodes.insert(label.name().to_owned(), Value::Object(properties));
    }
    let mut links = Map::new();
    for label in EdgeLabel::ALL {
        let properties: Map<String, Value> = label
            .properties()
            .iter()
            .map(|property| (property.name.to_owned(), json!(kind(property.kind))))
            .collect();
        links.insert(label.name().to_owned(), Value::Object(properties));
    }
    json!({
        "ok": true,
        "nodes": nodes,
        "links": links,
        "notes": [
            "A deleted node stays, with `live = false`.",
            "`path` starts with the name of the repository, such as `owner/name/src/lib.rs`.",
            "`since` and `time` are microseconds since 1970 in UTC.",
            "CALLS is a proven call. A call that can mean several symbols goes MAY_CALL to a \
             Candidates node, and from there CANDIDATE to each symbol.",
            "Filter on an indexed property first: another filter reads the whole label.",
        ],
        "example": "MATCH (a:Symbol)-[:CALLS]->(b:Symbol) WHERE b.name = $name RETURN a.name, a.path",
    })
}
