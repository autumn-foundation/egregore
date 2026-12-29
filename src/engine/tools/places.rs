//! The code at a place that a log or a trace names: a line of a file, or the
//! name of a function.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::rc::Rc;

use crate::engine::store::pack::Span;
use crate::engine::store::read::{Entry, EntryId};
use crate::engine::store::{ValidTime, Value as Stored};
use crate::log_resolve::{SpanOutcome, SpanTarget};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::handle::is_module;
use crate::engine::tools::questions;
use crate::engine::tools::view::{View, id_of};

/// Finds code by its place, as [`crate::log_resolve`] does.
pub struct Places<'v, 's> {
    pub view: &'v View<'s>,
    /// Many spans are in one file.
    files: RefCell<HashMap<Moment, Rc<Code>>>,
}

/// A repository, a path in the store, and a time or now.
type Moment = (EntryId, String, Option<ValidTime>);

/// A file at a moment.
#[derive(Default)]
struct Code {
    /// `None` when it was not there.
    file: Option<String>,
    symbols: Vec<(Span, String)>,
}

impl<'v, 's> Places<'v, 's> {
    pub fn new(view: &'v View<'s>) -> Self {
        Self {
            view,
            files: RefCell::default(),
        }
    }

    /// The smallest symbol around a line, or the file.
    pub fn on_line(
        &self,
        repo: &Entry,
        path: &str,
        line: u64,
        moment: Option<ValidTime>,
    ) -> Result<SpanOutcome, ToolError> {
        let code = self.code(repo, path, moment)?;
        let Some(file) = &code.file else {
            return Ok(SpanOutcome::Unresolved);
        };
        let around = code
            .symbols
            .iter()
            .filter(|(place, _)| (place.start_line..=place.end_line).contains(&line));
        let smallest = around.min_by_key(|(place, id)| {
            let lines = place.end_line - place.start_line;
            let bytes = place.end_byte - place.start_byte;
            (lines, bytes, Reverse(place.start_byte), id)
        });
        Ok(smallest.map_or_else(
            || SpanOutcome::PathOnly(target(file)),
            |(_, id)| SpanOutcome::Resolved(target(id)),
        ))
    }

    /// The symbols with a full name, in `repo` or anywhere.
    pub fn by_name(
        &self,
        repo: Option<&Entry>,
        name: &str,
        moment: Option<ValidTime>,
    ) -> Result<SpanOutcome, ToolError> {
        let with = [("name", Stored::from(name))];
        let mut found = Vec::new();
        for symbol in questions::NAMED.ask(self.view.store, &with)? {
            if let Some(symbol) = self.then(repo, &symbol, moment)? {
                found.push(target(&id_of(&symbol)));
            }
        }
        found.sort_by(|a, b| a.target_id.cmp(&b.target_id));
        Ok(match (found.pop(), found.is_empty()) {
            (None, _) => SpanOutcome::Unresolved,
            (Some(one), true) => SpanOutcome::Resolved(one),
            (Some(last), false) => {
                found.push(last);
                SpanOutcome::Ambiguous(found)
            }
        })
    }

    fn code(
        &self,
        repo: &Entry,
        path: &str,
        moment: Option<ValidTime>,
    ) -> Result<Rc<Code>, ToolError> {
        let key = (repo.id(), path.to_owned(), moment);
        if let Some(known) = self.files.borrow().get(&key) {
            return Ok(Rc::clone(known));
        }
        let mut code = Code::default();
        for known in self.view.files(path)?.iter() {
            let file = self.then(Some(repo), known, moment)?;
            code.file = code.file.or_else(|| file.as_ref().map(id_of));
        }
        if code.file.is_some() {
            let with = [("path", Stored::from(path))];
            for symbol in questions::SYMBOLS_IN.ask(self.view.store, &with)? {
                let Some(symbol) = self.then(Some(repo), &symbol, moment)? else {
                    continue;
                };
                if is_module(&symbol) {
                    continue;
                }
                let place = match moment {
                    Some(moment) => self.view.span_at(&symbol, moment, None)?,
                    None => self.view.span(&symbol)?,
                };
                code.symbols
                    .extend(place.map(|place| (place, id_of(&symbol))));
            }
        }
        let code = Rc::new(code);
        self.files.borrow_mut().insert(key, Rc::clone(&code));
        Ok(code)
    }

    /// The entry at a moment, or now, when it was there and is of `repo`.
    fn then(
        &self,
        repo: Option<&Entry>,
        entry: &Entry,
        moment: Option<ValidTime>,
    ) -> Result<Option<Entry>, ToolError> {
        if let Some(repo) = repo
            && self.view.owner(entry)?.map(Entry::key) != Some(repo.key())
        {
            return Ok(None);
        }
        let then = match moment {
            Some(moment) => self.view.store.entry_at(&entry.node(), moment, None)?,
            None => Some(entry.clone()),
        };
        Ok(then.filter(|entry| entry.live))
    }
}

fn target(id: &str) -> SpanTarget {
    SpanTarget {
        target_id: id.to_owned(),
        path: None,
        span: None,
        commit: None,
    }
}
