//! The code at a place that a log or a trace names: a line of a file, or the
//! name of a function.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::rc::Rc;

use crate::engine::store::pack::Span;
use crate::engine::store::read::{Entry, EntryId};
use crate::engine::store::{ValidTime, Value as Stored};
use crate::log_resolve::definition::{self, Definition, Named, Place, Type};
use crate::log_resolve::frame_name::FrameName;
use crate::log_resolve::{SpanOutcome, SpanTarget};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::handle::is_module;
use crate::engine::tools::questions;
use crate::engine::tools::view::{View, id_of, inside};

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
    /// The crate that it is compiled into, when a manifest says it.
    krate: Option<String>,
    symbols: Vec<(Span, String)>,
    /// The content of the same symbols.
    held: Vec<Entry>,
}

/// What the name of a symbol means depends on these.
fn named(symbol: &Entry) -> Named<'_> {
    Named {
        name: symbol.stored.text("name").unwrap_or_default(),
        kind: symbol.stored.text("kind"),
        signature: symbol.stored.text("signature"),
    }
}

impl Code {
    /// The symbols around the one with `id`, the outermost first.
    fn around(&self, id: &str) -> Vec<Named<'_>> {
        let size = |place: &Span| place.end_byte.saturating_sub(place.start_byte);
        let Some((inner, _)) = self.symbols.iter().find(|(_, other)| other == id) else {
            return Vec::new();
        };
        let mut found: Vec<(u64, Named<'_>)> = self
            .symbols
            .iter()
            .zip(&self.held)
            .filter(|((outer, _), _)| {
                let encloses =
                    outer.start_byte <= inner.start_byte && inner.end_byte <= outer.end_byte;
                encloses && size(outer) > size(inner)
            })
            .map(|((outer, _), symbol)| (size(outer), named(symbol)))
            .collect();
        found.sort_by_key(|(size, _)| Reverse(*size));
        found.into_iter().map(|(_, named)| named).collect()
    }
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

    /// The functions that the name of a frame can mean, in `repo` or anywhere.
    pub fn by_name(
        &self,
        repo: Option<&Entry>,
        name: &str,
        moment: Option<ValidTime>,
    ) -> Result<SpanOutcome, ToolError> {
        let mut found = match FrameName::parse(name) {
            None => Vec::new(),
            Some(FrameName::Bare(name)) => {
                let with = [("name", Stored::from(name.as_str()))];
                let mut found = Vec::new();
                for symbol in questions::NAMED.ask(self.view.store, &with)? {
                    let symbol = self.then(repo, &symbol, moment)?;
                    found.extend(symbol.map(|symbol| target(&id_of(&symbol))));
                }
                found
            }
            Some(name) => self.by_path(repo, &name, moment)?,
        };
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

    /// The functions that a path can mean, as [`definition::choose`] says.
    fn by_path(
        &self,
        repo: Option<&Entry>,
        name: &FrameName,
        moment: Option<ValidTime>,
    ) -> Result<Vec<SpanTarget>, ToolError> {
        let mut ids = Vec::new();
        let mut definitions = Vec::new();
        for (symbol, code, place) in self.last_named(repo, name.function(), moment)? {
            let other = place
                .krate
                .as_deref()
                .is_some_and(|krate| !name.is_in_crate(krate));
            if other || !definition::is_code(symbol.stored.text("kind")) {
                continue;
            }
            let id = id_of(&symbol);
            let around = code.around(&id);
            if let Some(found) = Definition::of(named(&symbol), &around, place) {
                ids.push(target(&id));
                definitions.push(found);
            }
        }
        if ids.is_empty() && !name.has_trait() {
            return Ok(ids);
        }
        let mut types = Vec::new();
        for last in definition::type_names(name) {
            for (symbol, _, place) in self.last_named(repo, &last, moment)? {
                if definition::is_type(symbol.stored.text("kind")) {
                    let path = definition::path_of(named(&symbol).name);
                    types.push(Type { place, path });
                }
            }
        }
        let chosen = definition::choose(name, &definitions, &types);
        Ok(chosen.into_iter().map(|index| ids[index].clone()).collect())
    }

    /// The Rust symbols whose names end with `last`, with their files.
    fn last_named(
        &self,
        repo: Option<&Entry>,
        last: &str,
        moment: Option<ValidTime>,
    ) -> Result<Vec<(Entry, Rc<Code>, Place)>, ToolError> {
        // The store keeps the mark of a raw identifier.
        let mut symbols = Vec::new();
        for name in [last.to_owned(), format!("r#{last}")] {
            let with = [("name", Stored::from(name.as_str()))];
            symbols.extend(questions::ENDS_WITH.ask(self.view.store, &with)?);
        }
        let mut found = Vec::new();
        for symbol in symbols {
            let Some(symbol) = self.then(repo, &symbol, moment)? else {
                continue;
            };
            let path = symbol.stored.text("path").unwrap_or_default();
            let Some(owner) = self.view.owner(&symbol)?.filter(|_| {
                std::path::Path::new(path)
                    .extension()
                    .is_some_and(|kind| kind == "rs")
            }) else {
                continue;
            };
            let code = self.code(owner, path, moment)?;
            let place = Place {
                repo: owner.key().to_owned(),
                krate: code.krate.clone(),
            };
            found.push((symbol, code, place));
        }
        Ok(found)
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
            if let Some(file) = file.filter(|_| code.file.is_none()) {
                code.file = Some(id_of(&file));
                let package = file
                    .stored
                    .text("package")
                    .zip(file.stored.text("manifest"));
                code.krate = package.map(|(package, manifest)| {
                    definition::crate_of(inside(repo, path).unwrap_or(path), package, manifest)
                });
            }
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
                if let Some(place) = place {
                    code.symbols.push((place, id_of(&symbol)));
                    code.held.push(symbol);
                }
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
