//! How deleted code left the current code.
//!
//! The history of a node has all of it: when the node ended, what it was just
//! before, and the commit of that time. A deletion by a commit that the
//! current code does not come from is never blamed on that commit.

use std::collections::{HashMap, hash_map};
use std::rc::Rc;

use crate::engine::store::pack::Span;
use crate::engine::store::read::{Entry, Way};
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

/// The commits that the code of a repository comes from, the newest first, as
/// far back as an answer asked.
#[derive(Default)]
pub struct Line {
    seen: Vec<Rc<Entry>>,
    next: Option<Rc<Entry>>,
}

/// The last moment of a deleted node.
pub const fn before(entry: &Entry) -> ValidTime {
    just_before(entry.since)
}

const fn just_before(time: ValidTime) -> ValidTime {
    ValidTime::from_micros(time.micros() - 1)
}

/// What a deleted symbol or file was, and what deleted it. `None` when no
/// repository of the store had it.
pub fn gone(view: &View<'_>, entry: &Entry) -> Result<Option<Gone>, ToolError> {
    let Some(repo) = view.owner_at(entry, Some(before(entry)))? else {
        return Ok(None);
    };
    let (at, deletion) = match removal(view, repo, entry)? {
        Some((at, commit)) => {
            let sha = commit.stored.text("sha").unwrap_or_default();
            let time = row::time(ValidTime::from_micros(time_of(&commit)));
            let deletion = SymbolDeletion::by_commit(sha, &time.unwrap_or_default());
            (at, deletion)
        }
        None => (before(entry), without_commit(view, repo, entry.since)?),
    };
    let span = match entry.label {
        NodeLabel::Symbol => view.span_at(entry, at, None)?,
        _ => view.span(entry)?,
    };
    let since = placed(view, entry, at, span)?;
    Ok(Some(Gone {
        span,
        commit: view.commit_at(repo, since)?,
        deletion,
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

/// The commit on the line of `HEAD` that removed a node, and the last time that
/// the node was there on that line.
///
/// The write that ended the node can be of another line: a push replaced its
/// commit, or it was a scan of uncommitted work. Then the first commit of the
/// line after it removed the node, when its parent had it. When the node came
/// back on another line only, an earlier end of it is the one that counts.
fn removal(
    view: &View<'_>,
    repo: &Entry,
    entry: &Entry,
) -> Result<Option<(ValidTime, Rc<Entry>)>, ToolError> {
    let then = |at| view.store.entry_at(&entry.node(), at, None);
    // A newer `eg` made this write, and no change of the code.
    let corrects = |at| -> Result<bool, ToolError> {
        let write = view.written(repo, at)?;
        Ok(write.is_some_and(|write| write.stored.flag("corrects") == Some(true)))
    };
    let mut ended = entry.since;
    loop {
        // The node was there from `began` to `ended`.
        let (mut began, mut earlier) = (ended, None);
        while let Some(version) = then(just_before(began))? {
            if !version.live {
                earlier = Some(version.since);
                break;
            }
            began = version.since;
        }
        if let Some((commit, parent)) = first_from(view, repo, ended.micros())? {
            let exact = time_of(&commit) == ended.micros();
            let last = parent.map(|parent| ValidTime::from_micros(time_of(&parent)));
            let had = match last {
                Some(last) => then(last)?.is_some_and(|then| then.live),
                None => false,
            };
            if exact && (had || last.is_none() || corrects(began)?) {
                return Ok(Some((just_before(ended), commit)));
            }
            if let Some(last) = last.filter(|_| had && !exact)
                && !corrects(ended)?
            {
                return Ok(Some((last, commit)));
            }
        }
        let Some(earlier) = earlier else {
            return Ok(None);
        };
        // A commit of the line had it since then, so the earlier end is over.
        let next = first_from(view, repo, began.micros())?;
        if next.is_some_and(|(commit, _)| time_of(&commit) < ended.micros()) {
            return Ok(None);
        }
        ended = earlier;
    }
}

/// What to say about a node that no commit on the line of `HEAD` removed.
fn without_commit(
    view: &View<'_>,
    repo: &Entry,
    at: ValidTime,
) -> Result<SymbolDeletion, ToolError> {
    // The repository says what tree the write came from.
    let then = view.store.entry_at(&repo.node(), at, None)?;
    let tree = then.as_ref().map(|then| &then.stored);
    let head = tree.and_then(|tree| tree.text("head"));
    let clean = tree.is_some_and(|tree| tree.flag("dirty") == Some(false));
    Ok(if clean && head.is_some() {
        SymbolDeletion::absent_at_head()
    } else {
        SymbolDeletion::by_scan(head.map(str::to_owned))
    })
}

fn time_of(commit: &Entry) -> i64 {
    commit.stored.integer("time").unwrap_or_default()
}

/// A commit and the one before it.
type Step = (Rc<Entry>, Option<Rc<Entry>>);

/// The first commit at or after a time, of those that the code of now comes
/// from. A push can replace commits, and the store keeps the old ones.
fn first_from(view: &View<'_>, repo: &Entry, time: i64) -> Result<Option<Step>, ToolError> {
    let mut lines = view.lines.borrow_mut();
    let line = match lines.entry(repo.key().to_owned()) {
        hash_map::Entry::Occupied(known) => known.into_mut(),
        hash_map::Entry::Vacant(place) => {
            let head = repo.stored.text("head").unwrap_or_default();
            let mut heads = commits(view.store, head)?.into_iter();
            let own = |head: &Entry| head.live && head.stored.text("repo") == Some(repo.key());
            place.insert(Line {
                seen: Vec::new(),
                next: heads.find(own).map(Rc::new),
            })
        }
    };
    // The times of a chain go forward, so nothing before the time leads to it.
    while let Some(next) = line.next.take_if(|next| time_of(next) >= time) {
        let parent = view.store.arrows(next.id(), Way::In, EdgeLabel::ParentOf)?;
        if let Some(parent) = parent.first() {
            line.next = Some(view.entry(parent.other)?);
        }
        line.seen.push(next);
    }
    let count = line.seen.partition_point(|commit| time_of(commit) >= time);
    let Some(first) = count.checked_sub(1) else {
        return Ok(None);
    };
    let parent = line.seen.get(count).or(line.next.as_ref());
    Ok(Some((Rc::clone(&line.seen[first]), parent.cloned())))
}

/// The lines that an answer knows, by the key of the repository.
pub type Lines = HashMap<String, Line>;
