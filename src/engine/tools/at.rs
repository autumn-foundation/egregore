//! `symbol_at`: what a symbol was at a commit or at a time.
//!
//! A property index holds the current state only. The full name of a symbol
//! never changes, so the index finds it, and the store then reads it as it
//! was.

use std::collections::BTreeSet;

use crate::engine::extract::find;
use crate::engine::store::pack::Span;
use crate::engine::store::read::Entry;
use crate::engine::store::{Store, ValidTime, Value as Stored};
use chrono::DateTime;
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::view::{View, id_of, is_clean, record_key};
use crate::engine::tools::{handle, questions, row};

/// A question about the past of a symbol. It needs `commit`, `as_of` or
/// `tx_as_of`. Only the last two go together.
#[derive(Debug, Clone, Copy, Default)]
pub struct AtQuestion<'a> {
    /// The full name.
    pub name: &'a str,
    /// A commit: its SHA or the start of it.
    pub commit: Option<&'a str>,
    /// When it was true, in RFC 3339.
    pub as_of: Option<&'a str>,
    /// When the store knew it, in RFC 3339.
    pub tx_as_of: Option<&'a str>,
    /// One of several symbols with the name: its record ID, or
    /// `path:first_line-last_line`.
    pub candidate: Option<&'a str>,
}

/// The moment that a question asks for.
struct Moment {
    at: ValidTime,
    known: Option<ValidTime>,
    selector: Value,
    /// For the message when nothing matches.
    words: String,
    /// Only a commit of this repository gives the moment.
    repo: Option<String>,
}

/// A symbol at the moment.
struct Past {
    symbol: Entry,
    span: Option<Span>,
    path: Option<String>,
    repo: Option<String>,
}

/// Answers `symbol_at`.
///
/// # Errors
///
/// When the store cannot be read.
pub fn symbol_at(store: &Store, question: &AtQuestion<'_>) -> Result<Value, ToolError> {
    let given = |text: Option<&'_ str>| text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
    let name = question.name.trim();
    if name.is_empty() {
        let about = json!({ "field": "symbol_name" });
        let message = "symbol_name is required and must be non-empty";
        return Ok(row::error("missing_argument", Some(message), about));
    }
    let (commit, as_of, tx_as_of) = (
        given(question.commit),
        given(question.as_of),
        given(question.tx_as_of),
    );
    let view = View::new(store)?;
    let moment = match moment(&view, name, commit, as_of, tx_as_of)? {
        Ok(moment) => moment,
        Err(answer) => return Ok(answer),
    };
    let known = handle::named(&view, name)?;
    let mut past = Vec::new();
    let mut gone = None;
    for symbol in &known {
        let Some(then) = store.entry_at(&symbol.node(), moment.at, moment.known)? else {
            continue;
        };
        let repo = view.owner(symbol)?;
        if moment.repo.is_some() && repo.map(Entry::key) != moment.repo.as_deref() {
            continue;
        }
        if !then.live {
            gone = gone.max(Some(then.since));
            continue;
        }
        past.push(Past {
            span: view.span_at(&then, moment.at, moment.known)?,
            path: view.path(symbol)?.map(row::clean),
            repo: repo.map(id_of),
            symbol: then,
        });
    }
    let mut past = handle::without_modules(past, |past| &past.symbol);
    if past.is_empty() {
        let gone = gone.and_then(row::time);
        let mut message = format!(
            "no match found for symbol `{}` {}",
            row::clean(name),
            moment.words
        );
        if let Some(gone) = gone {
            message = format!("{message}: the code no longer had it since {gone}");
        }
        return Ok(no_match(name, &message));
    }
    let repos: BTreeSet<&Option<String>> = past.iter().map(|past| &past.repo).collect();
    if repos.len() > 1 {
        let about =
            json!({ "repositories": repos.iter().filter_map(|r| r.as_ref()).collect::<Vec<_>>() });
        let message = "multiple repositories match; the tool cannot pick one implicitly";
        return Ok(row::error("ambiguous_repository", Some(message), about));
    }
    if let Some(candidate) = given(question.candidate) {
        past.retain(|past| past.is(&candidate));
        if past.is_empty() {
            let candidate = row::clean(&candidate);
            let message = format!(
                "no symbol `{}` in view matches candidate `{candidate}`",
                row::clean(name)
            );
            let mut answer = no_match(name, &message);
            answer["error"]["candidate"] = json!(candidate);
            return Ok(answer);
        }
    }
    match &past[..] {
        [one] => {
            let mut answer = json!({
                "ok": true,
                "symbol_name": row::clean(name),
                "selector": moment.selector,
                "symbol": one.row(&view)?,
            });
            if let Some(known) = moment.known {
                let learned = store.learned(&one.symbol, Some(known))?;
                answer["symbol"]["transaction_time"] = json!(learned.and_then(row::time));
                if let Some(repo) = &one.repo {
                    answer["symbol"]["repository_id"] = json!(repo);
                }
                answer["diagnostics"] = json!([]);
            }
            Ok(answer)
        }
        _ => Ok(ambiguous(name, past)),
    }
}

impl Past {
    fn place(&self) -> String {
        row::place_handle(self.path.as_deref().unwrap_or_default(), self.span)
    }

    fn is(&self, candidate: &str) -> bool {
        id_of(&self.symbol) == candidate
            || record_key(candidate) == Some(self.symbol.key())
            || self.place() == candidate
    }

    fn row(&self, view: &View<'_>) -> Result<Value, ToolError> {
        Ok(json!({
            "record_id": id_of(&self.symbol),
            "name": self.symbol.stored.text("name").map(row::clean),
            "kind": self.symbol.label.name(),
            "repo_relative_path": self.path,
            "span": self.span.as_ref().map(row::span),
            "git_commit": view.commit(&self.symbol)?,
            "valid_time": row::time(self.symbol.since),
        }))
    }
}

fn no_match(name: &str, message: &str) -> Value {
    let about = json!({ "symbol_name": row::clean(name) });
    row::error("no_match", Some(message), about)
}

fn ambiguous(name: &str, mut past: Vec<Past>) -> Value {
    past.sort_by_cached_key(|past| {
        let line = past.span.map(|span| span.start_line);
        (past.path.clone(), line, id_of(&past.symbol))
    });
    let candidates: Vec<Value> = past
        .iter()
        .map(|past| {
            json!({
                "record_id": id_of(&past.symbol),
                "symbol_name": row::clean(name),
                "repo_relative_path": past.path,
                "span": past.span.as_ref().map(row::lines),
                "valid_time": row::time(past.symbol.since),
                "file_span_handle": past.place(),
            })
        })
        .collect();
    let message = "the name matches more than one distinct symbol; re-run with `candidate` set \
                   to a candidate's `record_id` or `file_span_handle`";
    let about = json!({ "symbol_name": row::clean(name), "candidates": candidates });
    row::error("ambiguous_symbol", Some(message), about)
}

/// The moment that the arguments ask for, or the answer that says what is
/// wrong with them.
fn moment(
    view: &View<'_>,
    name: &str,
    commit: Option<String>,
    as_of: Option<String>,
    tx_as_of: Option<String>,
) -> Result<handle::Found<Moment>, ToolError> {
    let refuse = |code: &str, message: &str| Ok(Err(row::error(code, Some(message), json!({}))));
    let parsed = |field: &str, text: &str| {
        DateTime::parse_from_rfc3339(text)
            .map(|time| ValidTime::from_micros(time.timestamp_micros()))
            .map_err(|error| {
                let message = format!("invalid timestamp '{}': {error}", row::cut(text, 64));
                let about = json!({ "field": field });
                row::error("invalid_timestamp", Some(&message), about)
            })
    };
    match (commit, as_of, tx_as_of) {
        (Some(_), _, Some(_)) => refuse(
            "unsupported_combination",
            "`commit` cannot be combined with `tx_as_of`; use `as_of` for the valid-time axis \
             alongside `tx_as_of`",
        ),
        (_, as_of, Some(tx)) => {
            let known = match parsed("tx_as_of", &tx) {
                Ok(known) => known,
                Err(answer) => return Ok(Err(answer)),
            };
            let at = match as_of.as_deref().map(|text| parsed("as_of", text)) {
                Some(Ok(at)) => at,
                Some(Err(answer)) => return Ok(Err(answer)),
                None => ValidTime::now(),
            };
            let selector = json!({ "kind": "tx_as_of", "value": tx, "valid_time": as_of });
            Ok(Ok(Moment {
                at,
                known: Some(known),
                selector,
                words: format!("as the store knew it at `{tx}`"),
                repo: None,
            }))
        }
        (None, Some(instant), None) => Ok(parsed("as_of", &instant).map(|at| Moment {
            at,
            known: None,
            selector: json!({ "kind": "as_of", "value": instant }),
            words: format!("at or before `{instant}`"),
            repo: None,
        })),
        (Some(prefix), None, None) => commit_moment(view, name, &prefix),
        (Some(_), Some(_), None) => refuse(
            "bad_request",
            "exactly one temporal selector is required: pass `commit` or `as_of`, not both",
        ),
        (None, None, None) => refuse(
            "bad_request",
            "exactly one temporal selector is required: pass `commit` (full SHA or unique \
             prefix), `as_of` (RFC 3339 instant), or `tx_as_of` (RFC 3339 instant)",
        ),
    }
}

fn commit_moment(
    view: &View<'_>,
    name: &str,
    prefix: &str,
) -> Result<handle::Found<Moment>, ToolError> {
    let prefix = row::cut(&prefix.to_ascii_lowercase(), 64);
    let words = format!("at commit `{prefix}`");
    let found = commits(view.store, &prefix)?;
    match &found[..] {
        [commit] => Ok(Ok(Moment {
            at: ValidTime::from_micros(commit.stored.integer("time").unwrap_or_default()),
            known: None,
            selector: json!({ "kind": "commit", "value": prefix }),
            words,
            repo: commit.stored.text("repo").map(str::to_owned),
        })),
        [] => {
            let message = format!("no match found for symbol `{}` {words}", row::clean(name));
            Ok(Err(no_match(name, &message)))
        }
        several => {
            let message = format!("ambiguous commit prefix `{prefix}`");
            let about = json!({ "commit_prefix": prefix, "matching_commits": several.len() });
            Ok(Err(row::error(
                "ambiguous_commit_prefix",
                Some(&message),
                about,
            )))
        }
    }
}

/// The commits whose SHA starts with `prefix`, in any repository.
pub fn commits(store: &Store, prefix: &str) -> Result<Vec<Entry>, ToolError> {
    let prefix = prefix.to_ascii_lowercase();
    if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(Vec::new());
    }
    // No SHA has a `g`, so this is the end of the range.
    let end = Stored::from(format!("{prefix}g"));
    let with = [("from", Stored::from(prefix)), ("to", end)];
    Ok(questions::COMMITS_FROM.ask(store, &with)?)
}

/// The whole SHA of each commit that starts with `prefix` and at which the
/// code was there.
pub fn commits_with(view: &View<'_>, code: &Entry, prefix: &str) -> Result<Vec<String>, ToolError> {
    let owner = view.owner(code)?;
    let mut found = Vec::new();
    let commits = commits(view.store, prefix)?;
    // A store without the history of the repository knows its last scan. One
    // with the commit knows it without the edits of the working tree.
    let head = owner.and_then(|repo| Some((is_clean(repo), repo.stored.text("head")?)));
    if let Some((is_clean, head)) = head
        && code.live
        && head.starts_with(prefix)
        && (is_clean || commits.iter().all(|c| c.stored.text("sha") != Some(head)))
    {
        found.push(head.to_owned());
    }
    for commit in commits {
        let time = ValidTime::from_micros(commit.stored.integer("time").unwrap_or_default());
        let then = view.store.entry_at(&code.node(), time, None)?;
        if commit.stored.text("repo") == owner.map(Entry::key) && then.is_some_and(|then| then.live)
        {
            found.extend(commit.stored.text("sha").map(str::to_owned));
        }
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// The commits at which the store has the code that a report names.
pub struct Sightings<'s>(View<'s>);

impl<'s> Sightings<'s> {
    /// Reads them from a store.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn new(store: &'s Store) -> Result<Self, ToolError> {
        View::new(store).map(Self)
    }

    /// Whether the store has the node with this record ID at the commit with
    /// this SHA. `None` when it has no such node at all.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn at(&self, id: &str, sha: &str) -> Result<Option<bool>, ToolError> {
        let Some(entry) = self.entry(id)? else {
            return Ok(None);
        };
        let found = commits_with(&self.0, &entry, sha)?;
        Ok(Some(found.iter().any(|found| found == sha)))
    }

    /// The commit at which the store has the node now.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn now(&self, id: &str) -> Result<Option<String>, ToolError> {
        let Some(entry) = self.entry(id)?.filter(|entry| entry.live) else {
            return Ok(None);
        };
        let owner = self.0.owner(&entry)?;
        let Some(head) = owner.and_then(|repo| repo.stored.text("head")) else {
            return Ok(None);
        };
        // Code that nobody has committed is at no commit.
        let found = commits_with(&self.0, &entry, head)?;
        Ok(found.into_iter().find(|found| found == head))
    }

    fn entry(&self, id: &str) -> Result<Option<Entry>, ToolError> {
        let Some(node) = find(self.0.store, id)? else {
            return Ok(None);
        };
        Ok(self.0.store.entry(&node)?)
    }
}
