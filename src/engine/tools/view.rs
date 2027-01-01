//! What one answer reads, kept until it is done.
//!
//! An answer shows the same file and the same symbol in many rows. The view
//! reads each one once.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::engine::extract::find;
use crate::engine::store::pack::{Span, find_line};
use crate::engine::store::read::{Arrow, Entry, EntryId, Parameters, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, Store, ValidTime, Value};

use crate::engine::tools::at;
use crate::engine::tools::error::ToolError;
use crate::engine::tools::gone::Lines;
use crate::engine::tools::questions;

/// The links of a node at a time, each with its label.
type Links = Rc<[(EdgeLabel, Arrow)]>;

/// What a file or a dependency says that an edit changes. A hash covers all of
/// a source file.
const CONTENT: [&str; 5] = [
    "content_hash",
    "declared_as",
    "requirement",
    "resolved",
    "resolution",
];

/// The store as one answer sees it.
pub struct View<'s> {
    pub store: &'s Store,
    /// The time that the answer is about. `None` for now.
    at: Option<ValidTime>,
    /// The links at that time. No index has the labels of the past, so the
    /// view reads all links of a node together.
    links: RefCell<HashMap<(EntryId, Way), Links>>,
    /// The live repositories, by name.
    repos: Vec<Entry>,
    /// The repositories that somebody removed, or that have another identity
    /// now. Their deleted code can have the name of a live one.
    removed: Vec<Entry>,
    entries: RefCell<HashMap<EntryId, Rc<Entry>>>,
    files: RefCell<HashMap<String, Rc<[Entry]>>>,
    commits: RefCell<HashMap<(ValidTime, String), Option<String>>>,
    /// When `HEAD` of a repository was committed, by the key of the repository.
    heads: RefCell<HashMap<String, Option<ValidTime>>>,
    /// Whether nobody has committed a file or a dependency as it is now.
    edited: RefCell<HashMap<EntryId, bool>>,
    pub(super) lines: RefCell<Lines>,
}

/// A failed choice of a repository.
pub enum Unselected {
    /// No repository has this name.
    Unknown,
    /// Several have it: their IDs.
    Ambiguous(Vec<String>),
}

/// The ID of a node in an answer.
pub fn id_of(entry: &Entry) -> String {
    format!("{}:{}", entry.label.name(), entry.key())
}

pub fn repo_name(repo: &Entry) -> &str {
    repo.stored.text("name").unwrap_or_default()
}

impl<'s> View<'s> {
    pub fn new(store: &'s Store) -> Result<Self, ToolError> {
        let repos = questions::REPOS.ask(store, &[])?;
        let (mut repos, removed): (Vec<_>, Vec<_>) = repos.into_iter().partition(|repo| repo.live);
        repos.sort_by(|a, b| (repo_name(a), a.key()).cmp(&(repo_name(b), b.key())));
        Ok(Self {
            store,
            at: None,
            links: RefCell::default(),
            repos,
            removed,
            entries: RefCell::default(),
            files: RefCell::default(),
            commits: RefCell::default(),
            heads: RefCell::default(),
            edited: RefCell::default(),
            lines: RefCell::default(),
        })
    }

    /// One repository as it was `at` a time, or as it is now. The repository
    /// itself is as it is now.
    pub fn of_past(store: &'s Store, repo: &str, at: Option<ValidTime>) -> Result<Self, ToolError> {
        let mut view = Self::new(store)?;
        view.repos.retain(|own| own.key() == repo);
        view.at = at;
        Ok(view)
    }

    /// A node as it was at the time of the view. `None` when it was not there
    /// yet.
    pub fn then(&self, entry: Entry) -> Result<Option<Entry>, ToolError> {
        match self.at {
            Some(at) if entry.label != NodeLabel::Repo => {
                // A version that began before that time is the one of that time.
                if entry.since <= at {
                    return Ok(Some(entry));
                }
                Ok(self.store.entry_at(&entry.node(), at, None)?)
            }
            _ => Ok(Some(entry)),
        }
    }

    /// The nodes that answer a question. It must not ask for something that
    /// changes with time: an index has the nodes of now.
    pub fn ask(
        &self,
        question: &questions::Question,
        with: Parameters<'_>,
    ) -> Result<Vec<Entry>, ToolError> {
        let mut found = Vec::new();
        for entry in question.ask(self.store, with)? {
            found.extend(self.then(entry)?);
        }
        Ok(found)
    }

    /// The links of a node with a label.
    pub fn arrows(&self, id: EntryId, way: Way, label: EdgeLabel) -> Result<Vec<Arrow>, ToolError> {
        let Some(at) = self.at else {
            return Ok(self.store.arrows(id, way, label)?);
        };
        let known = self.links.borrow().get(&(id, way)).cloned();
        let links = if let Some(links) = known {
            links
        } else {
            let links: Links = self.store.all_arrows_at(id, way, at)?.into();
            self.links.borrow_mut().insert((id, way), Rc::clone(&links));
            links
        };
        let own = links.iter().filter(|(own, _)| *own == label);
        Ok(own.map(|(_, arrow)| arrow.clone()).collect())
    }

    pub fn repos(&self) -> &[Entry] {
        &self.repos
    }

    pub fn entry(&self, id: EntryId) -> Result<Rc<Entry>, ToolError> {
        if let Some(entry) = self.entries.borrow().get(&id) {
            return Ok(Rc::clone(entry));
        }
        let mut entry = self.store.read_entry(id)?;
        match self.then(entry.clone())? {
            Some(then) => entry = then,
            None => entry.live = false,
        }
        let entry = Rc::new(entry);
        self.entries.borrow_mut().insert(id, Rc::clone(&entry));
        Ok(entry)
    }

    /// The repository that a person or an agent names: by ID, name, last part
    /// of the name, remote or first commit.
    pub fn select(&self, selector: &str) -> Result<&Entry, Unselected> {
        let matches = |repo: &&Entry| {
            let name = repo_name(repo);
            let is = |property| repo.stored.text(property) == Some(selector);
            name == selector
                || name.rsplit('/').next() == Some(selector)
                || id_of(repo) == selector
                || record_key(selector) == Some(repo.key())
                || is("remote")
                || is("root_commit")
        };
        let found: Vec<&Entry> = self.repos.iter().filter(matches).collect();
        match found[..] {
            [] => Err(Unselected::Unknown),
            [one] => Ok(one),
            _ => Err(Unselected::Ambiguous(
                found.into_iter().map(id_of).collect(),
            )),
        }
    }

    /// The repository of a node. Its path starts with the name of the
    /// repository. Where that fits several, the containment decides.
    pub fn owner(&self, entry: &Entry) -> Result<Option<&Entry>, ToolError> {
        self.owner_at(entry, None)
    }

    /// The repository of a node that was live `at` a time, or that is live now.
    /// The containment of a deleted node ended with it.
    pub fn owner_at(
        &self,
        entry: &Entry,
        at: Option<ValidTime>,
    ) -> Result<Option<&Entry>, ToolError> {
        if entry.label == NodeLabel::Repo {
            return Ok(self.repos.iter().find(|repo| repo.key() == entry.key()));
        }
        if let Some(repo) = entry.stored.text("repo") {
            return Ok(self.repos.iter().find(|found| found.key() == repo));
        }
        let Some(path) = entry.stored.text("path") else {
            return Ok(None);
        };
        let mut named = self
            .repos
            .iter()
            .filter(|repo| inside(repo, path).is_some());
        match (named.next(), named.next()) {
            (None, _) => Ok(None),
            (first, None) if !self.removed.iter().any(|repo| inside(repo, path).is_some()) => {
                Ok(first)
            }
            _ => self.container(entry.id(), at),
        }
    }

    fn container(
        &self,
        mut id: EntryId,
        at: Option<ValidTime>,
    ) -> Result<Option<&Entry>, ToolError> {
        // A symbol is a few levels deep in its file. The bound ends a loop
        // that only a damaged store can have.
        for _ in 0..64 {
            let above = match at {
                Some(at) => self.store.arrows_at(id, Way::In, EdgeLabel::Contains, at)?,
                None => self.arrows(id, Way::In, EdgeLabel::Contains)?,
            };
            let Some(above) = above.into_iter().map(|arrow| arrow.other).min() else {
                return Ok(None);
            };
            if let Some(repo) = self.repos.iter().find(|repo| repo.id() == above) {
                return Ok(Some(repo));
            }
            id = above;
        }
        Ok(None)
    }

    /// The path of a node in its repository.
    pub fn path<'e>(&self, entry: &'e Entry) -> Result<Option<&'e str>, ToolError> {
        self.path_at(entry, None)
    }

    /// The path of a node that was live `at` a time, or that is live now.
    pub fn path_at<'e>(
        &self,
        entry: &'e Entry,
        at: Option<ValidTime>,
    ) -> Result<Option<&'e str>, ToolError> {
        let Some(path) = entry.stored.text("path") else {
            return Ok(None);
        };
        let owner = self.owner_at(entry, at)?;
        Ok(Some(
            owner.and_then(|repo| inside(repo, path)).unwrap_or(path),
        ))
    }

    /// The files at a path of the store, deleted or not.
    pub fn files(&self, path: &str) -> Result<Rc<[Entry]>, ToolError> {
        if let Some(files) = self.files.borrow().get(path) {
            return Ok(Rc::clone(files));
        }
        let with = [("path", Value::from(path))];
        let files: Rc<[Entry]> = self.ask(&questions::FILE_AT, &with)?.into();
        self.files
            .borrow_mut()
            .insert(path.to_owned(), Rc::clone(&files));
        Ok(files)
    }

    /// The place of a symbol in its file, or the whole of a file.
    pub fn span(&self, entry: &Entry) -> Result<Option<Span>, ToolError> {
        match entry.label {
            NodeLabel::File => Ok(whole(entry)),
            NodeLabel::Symbol => {
                let path = entry.stored.text("path").unwrap_or_default();
                place(&self.files(path)?, entry.key())
            }
            _ => Ok(None),
        }
    }

    /// The place of a symbol at a time.
    pub fn span_at(
        &self,
        symbol: &Entry,
        at: ValidTime,
        known: Option<ValidTime>,
    ) -> Result<Option<Span>, ToolError> {
        let path = symbol.stored.text("path").unwrap_or_default();
        let mut then = Vec::new();
        for file in self.files(path)?.iter() {
            then.extend(self.store.entry_at(&file.node(), at, known)?);
        }
        place(&then, symbol.key())
    }

    /// The commit whose code a version comes from, where the store knows it.
    pub fn commit(&self, entry: &Entry) -> Result<Option<String>, ToolError> {
        let Some(repo) = self.owner(entry)? else {
            return Ok(None);
        };
        self.commit_at(repo, entry.since)
    }

    /// The commit that an answer about the code of now names for it. `None` for
    /// code from a file with edits.
    pub fn commit_now(&self, entry: &Entry) -> Result<Option<String>, ToolError> {
        if self.is_edited(entry)? {
            return Ok(None);
        }
        if let Some(commit) = self.commit(entry)? {
            return Ok(Some(commit));
        }
        // An edit that somebody took back while others stayed made a version
        // that no commit wrote, and `HEAD` has its content.
        let Some(repo) = self.owner(entry)?.filter(|_| entry.live) else {
            return Ok(None);
        };
        let head = repo.stored.text("head").map(str::to_owned);
        let is_known = self.head_time(repo)?.is_some();
        Ok(head.filter(|_| is_known))
    }

    /// The commit whose code the store has from this time on.
    pub fn commit_at(&self, repo: &Entry, time: ValidTime) -> Result<Option<String>, ToolError> {
        let at = (time, repo.key().to_owned());
        if let Some(commit) = self.commits.borrow().get(&at) {
            return Ok(commit.clone());
        }
        let text = |found: Option<Entry>, property| {
            found.and_then(|found| found.stored.text(property).map(str::to_owned))
        };
        let commit = match text(self.committed(repo, time)?, "sha") {
            Some(sha) => Some(sha),
            None if self.was_clean(repo, time)? => text(self.written(repo, time)?, "commit"),
            // The write took edits of the working tree, which no commit has.
            None => None,
        };
        self.commits.borrow_mut().insert(at, commit.clone());
        Ok(commit)
    }

    fn was_clean(&self, repo: &Entry, time: ValidTime) -> Result<bool, ToolError> {
        let then = self.store.entry_at(&repo.node(), time, None)?;
        Ok(then.as_ref().is_some_and(is_clean))
    }

    /// Whether live code comes from a file with edits that nobody has
    /// committed. Every line of such a file can have another number in `HEAD`.
    /// `false` when the store does not have the commit to compare with.
    pub fn is_edited(&self, entry: &Entry) -> Result<bool, ToolError> {
        if !entry.live || entry.label == NodeLabel::Repo {
            return Ok(false);
        }
        let Some(repo) = self.owner(entry)?.filter(|repo| !is_clean(repo)) else {
            return Ok(false);
        };
        let Some(committed) = self.head_time(repo)? else {
            return Ok(false);
        };
        // The manifest of a dependency keeps no hash, so the dependency speaks
        // for itself.
        if matches!(entry.label, NodeLabel::File | NodeLabel::Dependency) {
            return self.differs(entry, committed);
        }
        let path = entry.stored.text("path").unwrap_or_default();
        for file in self.files(path)?.iter().filter(|file| file.live) {
            if self.owner(file)?.map(Entry::id) == Some(repo.id()) {
                return self.differs(file, committed);
            }
        }
        Ok(false)
    }

    /// A file or a dependency as the commit of `HEAD` has it. `None` when it is
    /// not there, or the store does not have the commit.
    pub fn in_head(&self, entry: &Entry) -> Result<Option<Entry>, ToolError> {
        let Some(repo) = self.owner(entry)? else {
            return Ok(None);
        };
        let Some(committed) = self.head_time(repo)? else {
            return Ok(None);
        };
        let then = self.store.entry_at(&entry.node(), committed, None)?;
        Ok(then.filter(|then| then.live))
    }

    /// Whether a file or a dependency says something else than at a commit.
    fn differs(&self, entry: &Entry, committed: ValidTime) -> Result<bool, ToolError> {
        if entry.since <= committed {
            return Ok(false);
        }
        if let Some(known) = self.edited.borrow().get(&entry.id()) {
            return Ok(*known);
        }
        // An edit that somebody took back is a later version too.
        let then = self.store.entry_at(&entry.node(), committed, None)?;
        let same = then.filter(|then| then.live).is_some_and(|then| {
            CONTENT
                .iter()
                .all(|name| then.stored.text(name) == entry.stored.text(name))
        });
        self.edited.borrow_mut().insert(entry.id(), !same);
        Ok(!same)
    }

    /// The time from which the store has the code of `HEAD`.
    fn head_time(&self, repo: &Entry) -> Result<Option<ValidTime>, ToolError> {
        if let Some(time) = self.heads.borrow().get(repo.key()) {
            return Ok(*time);
        }
        let head = repo.stored.text("head").unwrap_or_default();
        let found = at::commits(self.store, head)?;
        let own = |commit: &&Entry| commit.live && commit.stored.text("repo") == Some(repo.key());
        let time = found
            .iter()
            .find(own)
            .and_then(|c| c.stored.integer("time"));
        let time = time.map(ValidTime::from_micros);
        self.heads.borrow_mut().insert(repo.key().to_owned(), time);
        Ok(time)
    }

    /// The commit of a repository at this time.
    pub fn committed(&self, repo: &Entry, time: ValidTime) -> Result<Option<Entry>, ToolError> {
        self.at(questions::COMMITTED_AT, repo, time)
    }

    /// The run that wrote a repository at this time.
    pub fn written(&self, repo: &Entry, time: ValidTime) -> Result<Option<Entry>, ToolError> {
        self.at(questions::WRITTEN_AT, repo, time)
    }

    fn at(
        &self,
        question: questions::Question,
        repo: &Entry,
        time: ValidTime,
    ) -> Result<Option<Entry>, ToolError> {
        let time = [("time", Value::from(time.micros()))];
        let found = question.ask(self.store, &time)?;
        let own = |found: &Entry| found.live && found.stored.text("repo") == Some(repo.key());
        Ok(found.into_iter().find(own))
    }
}

/// `path` in the repository, when it can be there.
pub fn inside<'p>(repo: &Entry, path: &'p str) -> Option<&'p str> {
    path.strip_prefix(repo_name(repo))?.strip_prefix('/')
}

/// The place of the symbol with this key, in the one of `files` that has it.
pub fn place(files: &[Entry], key: &str) -> Result<Option<Span>, ToolError> {
    for file in files {
        if let Some(lines) = file.stored.bytes("lines")
            && let Some(span) = find_line(lines, key)?
        {
            return Ok(Some(span));
        }
    }
    Ok(None)
}

fn whole(file: &Entry) -> Option<Span> {
    let number = |name| u64::try_from(file.stored.integer(name)?).ok();
    Some(Span {
        start_byte: 0,
        end_byte: number("size")?,
        start_line: 1,
        end_line: number("line_count")?,
        columns: None,
    })
}

/// The node that an ID of an answer names, or a record ID of the old store,
/// deleted or not.
pub fn by_id(store: &Store, id: &str) -> Result<Option<Entry>, ToolError> {
    match find(store, id)? {
        Some(node) => Ok(store.entry(&node)?),
        None => Ok(None),
    }
}

/// Whether the code that the store has of a repository is that of its commit,
/// without edits of the working tree.
pub fn is_clean(repo: &Entry) -> bool {
    repo.stored.flag("dirty") == Some(false) && repo.stored.flag("edited") != Some(true)
}

/// The key in a record ID of the old store, such as `codegraph:v12:<hash>`.
/// `None` when it is not one.
pub fn record_key(id: &str) -> Option<&str> {
    let (epoch, hash) = id.strip_prefix("codegraph:v")?.split_once(':')?;
    let number = !epoch.is_empty() && epoch.bytes().all(|byte| byte.is_ascii_digit());
    let hex = hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    (number && hex).then(|| &hash[..32])
}
