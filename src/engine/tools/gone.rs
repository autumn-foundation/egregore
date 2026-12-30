//! How deleted code left the current code.
//!
//! The history of a node has all of it: when the node ended, what it was just
//! before, and the commit of that time. A deletion by a commit that the
//! current code does not come from is never blamed on that commit.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use crate::engine::store::pack::Span;
use crate::engine::store::read::{Entry, EntryId, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, ValidTime};
use crate::query::SymbolDeletion;

use crate::engine::tools::at::commits;
use crate::engine::tools::error::ToolError;
use crate::engine::tools::row;
use crate::engine::tools::view::{View, place};

/// A deleted symbol or file, as it was just before.
pub struct Gone {
    pub span: Option<Span>,
    /// The commit that gave it the content and the place that it had last.
    pub commit: Option<String>,
    pub deletion: SymbolDeletion,
}

/// The commits that the code of a repository comes from, as far back as an
/// answer asked.
#[derive(Default)]
pub struct Line {
    seen: BTreeSet<EntryId>,
    next: Option<Rc<Entry>>,
}

/// The last moment of a deleted node.
pub const fn before(entry: &Entry) -> ValidTime {
    ValidTime::from_micros(entry.since.micros() - 1)
}

/// What a deleted symbol or file was, and what deleted it. `None` when no
/// repository of the store had it.
pub fn gone(view: &View<'_>, entry: &Entry) -> Result<Option<Gone>, ToolError> {
    let at = before(entry);
    let Some(repo) = view.owner_at(entry, Some(at))? else {
        return Ok(None);
    };
    let span = match entry.label {
        NodeLabel::Symbol => view.span_at(entry, at, None)?,
        _ => view.span(entry)?,
    };
    let since = placed(view, entry, at, span)?;
    Ok(Some(Gone {
        span,
        commit: view.commit_at(repo, since)?,
        deletion: deletion(view, repo, entry.since)?,
    }))
}

/// Since when a node had the content and the place that it had `at` a time.
/// The place of a symbol is in its file, so a symbol can move and stay as it
/// is.
fn placed(
    view: &View<'_>,
    entry: &Entry,
    at: ValidTime,
    span: Option<Span>,
) -> Result<ValidTime, ToolError> {
    let store = view.store;
    let last = store.entry_at(&entry.node(), at, None)?;
    let content = last.map_or(entry.since, |last| last.since);
    if entry.label != NodeLabel::Symbol || span.is_none() {
        return Ok(content);
    }
    for file in view
        .files(entry.stored.text("path").unwrap_or_default())?
        .iter()
    {
        let mut moved = None;
        let mut at = at;
        while let Some(then) = store.entry_at(&file.node(), at, None)? {
            if !then.live || place(std::slice::from_ref(&then), entry.key())? != span {
                break;
            }
            if then.since <= content {
                return Ok(content);
            }
            moved = Some(then.since);
            at = before(&then);
        }
        if let Some(moved) = moved {
            return Ok(moved);
        }
    }
    Ok(content)
}

/// What ended a node of `repo` at a time.
fn deletion(view: &View<'_>, repo: &Entry, at: ValidTime) -> Result<SymbolDeletion, ToolError> {
    if let Some(commit) = view.committed(repo, at)?
        && let Some(sha) = commit.stored.text("sha")
        && on_line(view, repo, &commit)?
    {
        return Ok(SymbolDeletion::by_commit(
            sha,
            &row::time(at).unwrap_or_default(),
        ));
    }
    // The repository says what tree the write came from.
    let then = view.store.entry_at(&repo.node(), at, None)?;
    let tree = then.as_ref().map(|then| &then.stored);
    let clean =
        tree.is_some_and(|tree| tree.flag("dirty") == Some(false) && tree.text("head").is_some());
    Ok(if clean {
        SymbolDeletion::absent_at_head()
    } else {
        let head = tree.and_then(|tree| tree.text("head"));
        SymbolDeletion::by_scan(head.map(str::to_owned))
    })
}

/// Whether the code of now comes from this commit. A push can replace commits,
/// and the store keeps the old ones.
fn on_line(view: &View<'_>, repo: &Entry, commit: &Entry) -> Result<bool, ToolError> {
    let time = |commit: &Entry| commit.stored.integer("time").unwrap_or_default();
    let mut lines = view.lines.borrow_mut();
    if !lines.contains_key(repo.key()) {
        let head = repo.stored.text("head").unwrap_or_default();
        let head = commits(view.store, head)?
            .into_iter()
            .find(|head| head.live && head.stored.text("repo") == Some(repo.key()));
        let line = Line {
            seen: BTreeSet::new(),
            next: head.map(Rc::new),
        };
        lines.insert(repo.key().to_owned(), line);
    }
    let Some(line) = lines.get_mut(repo.key()) else {
        return Ok(false);
    };
    // The times of a chain go forward, so nothing before the commit leads to it.
    while let Some(next) = line.next.take_if(|next| time(next) >= time(commit)) {
        line.seen.insert(next.id());
        let parent = view.store.arrows(next.id(), Way::In, EdgeLabel::ParentOf)?;
        if let Some(parent) = parent.first() {
            line.next = Some(view.entry(parent.other)?);
        }
    }
    Ok(line.seen.contains(&commit.id()))
}

/// The lines that an answer knows, by the key of the repository.
pub type Lines = HashMap<String, Line>;
