//! The code of a store as an index of records, made on demand.
//!
//! An offset is the number of a record that this index made. The closure walk
//! of [`crate::graph_index`] asks for the records of an ID, a name, a path or a
//! kind, and for the edges of a node.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::engine::store::pack::{Span, unpack_marks, unpack_records, unpack_sites};
use crate::engine::store::read::{Arrow, Entry, EntryId, Stored, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, NodeRef, Store, ValidTime, Value};
use crate::engine::tools::ToolError;
use crate::engine::tools::gone::{Gone, before, gone};
use crate::engine::tools::questions::{self, Question};
use crate::engine::tools::view::{View, inside, is_clean, record_key, repo_name};
use crate::graph_index::{IndexView, Table};
use crate::ir::{
    CallResolution, EdgeLabel as Said, GraphRecord, ImportScope, NodeKind, SymbolRole,
    TemporalMetadata, VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME,
};

use crate::shared_value::Shared;

use super::history;
use super::make::{self, Home, Unknown};

pub type Outcome<T> = Result<T, ToolError>;

/// What a file holds that has no node of its own in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Part {
    /// Its imports.
    Imports,
    /// The names that it uses and the repository does not define.
    Unknown,
    /// Its marks.
    Marks,
}

impl Part {
    const ALL: [Self; 3] = [Self::Imports, Self::Unknown, Self::Marks];
}

/// The links between two nodes that a scan has too.
const LINKS: [EdgeLabel; 7] = [
    EdgeLabel::Contains,
    EdgeLabel::Calls,
    EdgeLabel::References,
    EdgeLabel::Imports,
    EdgeLabel::Implements,
    EdgeLabel::Constructs,
    EdgeLabel::RegistersRoute,
];

/// The labels of the nodes that a scan has too.
const NODES: [NodeLabel; 4] = [
    NodeLabel::Symbol,
    NodeLabel::File,
    NodeLabel::Repo,
    NodeLabel::Dependency,
];

/// The numbers of some records.
type Offsets = Rc<[u64]>;
/// The first place of a name, and who uses it.
type Used = (Span, Vec<Rc<str>>);

/// The code of a store.
pub struct Code<'s> {
    store: &'s Store,
    view: View<'s>,
    records: RefCell<Vec<Rc<GraphRecord>>>,
    /// The number of each record, by its ID.
    offsets: RefCell<HashMap<String, u64>>,
    /// The node of each record that has one.
    nodes: RefCell<HashMap<Rc<str>, EntryId>>,
    ids: RefCell<HashMap<EntryId, Rc<str>>>,
    homes: RefCell<HashMap<EntryId, Rc<Home>>>,
    parts: RefCell<HashMap<(EntryId, Part), Offsets>>,
    /// The edges to the parts, by the ID of each end.
    part_edges: RefCell<HashMap<String, Vec<u64>>>,
    edges: RefCell<HashMap<EntryId, Offsets>>,
    sets: RefCell<HashMap<EntryId, Rc<[EntryId]>>>,
    /// The commit at a time, by the time and the key of the repository.
    commits: RefCell<HashMap<(ValidTime, String), Option<String>>>,
    has_all: Cell<bool>,
    /// The commit that the records of a repository name, by its key.
    stamps: HashMap<String, Shared<TemporalMetadata>>,
    /// The first error. The walk cannot return one, so [`Code::take`] does.
    failed: RefCell<Option<ToolError>>,
}

impl IndexView for Code<'_> {
    fn postings(&self, table: Table, key: &str) -> Vec<u64> {
        let found = match table {
            Table::ById => self.by_id(key),
            // Deleted code is not in this index: see `super::deleted`.
            Table::DeletedId => Ok(Vec::new()),
            Table::Name => self.by_name(key),
            Table::Path => self.by_path(key),
            Table::Kind => self.by_kind(key),
            Table::Adjacency => self.adjacency(key),
        };
        self.or_none(found)
    }

    fn record_at(&self, offset: u64) -> Option<Rc<GraphRecord>> {
        let place = usize::try_from(offset).ok()?;
        self.records.borrow().get(place).cloned()
    }
}

impl<'s> Code<'s> {
    pub fn new(store: &'s Store) -> Outcome<Self> {
        Ok(Self::of(store, View::new(store)?))
    }

    /// The code of now. Each record names the commit of the code, where the
    /// store has it, as a scan of the history does. Code that nobody has
    /// committed names none.
    pub fn of_head(store: &'s Store) -> Outcome<Self> {
        let mut code = Self::new(store)?;
        let mut stamps = HashMap::new();
        for repo in code.view.repos() {
            let Some(head) = repo.stored.text("head") else {
                continue;
            };
            // No hexadecimal digit sorts after `f`.
            let with = [
                ("from", Value::from(head)),
                ("to", Value::from(format!("{head}g"))),
            ];
            for commit in questions::COMMITS_FROM.ask(store, &with)? {
                if commit.live && commit.stored.text("repo") == Some(repo.key()) {
                    let own = history::stamp(&commit);
                    stamps.insert(repo.key().to_owned(), Shared::from(own));
                }
            }
        }
        code.stamps = stamps;
        Ok(code)
    }

    /// `records`, with each file that is stamped with the commit of `HEAD` as
    /// that commit has it. An edit can have changed the file since, or made it.
    pub fn without_edits(&self, records: Vec<GraphRecord>) -> Outcome<Vec<GraphRecord>> {
        let mut edited = HashMap::new();
        for file in self.live(questions::every(NodeLabel::File), &[])? {
            if !self.view.is_edited(&file)? {
                continue;
            }
            let head = self.view.owner(&file)?.and_then(|r| r.stored.text("head"));
            let then = match self.view.in_head(&file)? {
                Some(then) => Some(self.record(&then, self.view.span(&then)?)?),
                None => None,
            };
            let head = head.unwrap_or_default().to_owned();
            edited.insert(self.id(&file)?, (head, then));
        }
        let committed = |record: GraphRecord| {
            let GraphRecord::Node {
                id,
                temporal: Some(temporal),
                ..
            } = &record
            else {
                return Some(record);
            };
            match edited.get(id.as_str()) {
                Some((head, then)) if temporal.git_commit == *head => {
                    Some(then.clone()?.with_temporal(temporal.clone()))
                }
                _ => Some(record),
            }
        };
        Ok(records.into_iter().filter_map(committed).collect())
    }

    /// Whether the store has the commit of the code of some repository.
    pub fn has_stamps(&self) -> bool {
        !self.stamps.is_empty()
    }

    /// The code of the repository with this record ID, as it was `at` a
    /// time, or as it is now.
    pub fn of_past(store: &'s Store, repository: &str, at: Option<ValidTime>) -> Outcome<Self> {
        let key = record_key(repository).ok_or_else(|| unnamed(repository))?;
        Ok(Self::of(store, View::of_past(store, key, at)?))
    }

    fn of(store: &'s Store, view: View<'s>) -> Self {
        Self {
            store,
            view,
            records: RefCell::default(),
            offsets: RefCell::default(),
            nodes: RefCell::default(),
            ids: RefCell::default(),
            homes: RefCell::default(),
            parts: RefCell::default(),
            part_edges: RefCell::default(),
            edges: RefCell::default(),
            sets: RefCell::default(),
            commits: RefCell::default(),
            has_all: Cell::default(),
            stamps: HashMap::new(),
            failed: RefCell::default(),
        }
    }

    /// The records with these numbers.
    pub fn take(self, offsets: &BTreeSet<u64>) -> Outcome<Vec<GraphRecord>> {
        if let Some(error) = self.failed.into_inner() {
            return Err(error);
        }
        let numbered = (0_u64..).zip(self.records.into_inner());
        Ok(numbered
            .filter(|(offset, _)| offsets.contains(offset))
            .map(|(_, record)| Rc::unwrap_or_clone(record))
            .collect())
    }

    /// Every record.
    pub fn everything(&self) -> Vec<u64> {
        let made = self.make_all();
        self.or_none(made.map(|()| Vec::new()));
        (0..self.records.borrow().len() as u64).collect()
    }

    fn or_none(&self, found: Outcome<Vec<u64>>) -> Vec<u64> {
        found.unwrap_or_else(|error| {
            self.failed.borrow_mut().get_or_insert(error);
            Vec::new()
        })
    }

    /// The number of a record. The first record with an ID stays.
    fn number(&self, record: GraphRecord) -> u64 {
        let mut records = self.records.borrow_mut();
        let next = records.len() as u64;
        let mut offsets = self.offsets.borrow_mut();
        let offset = *offsets.entry(record.id().to_owned()).or_insert(next);
        if offset == next {
            records.push(Rc::new(record));
        }
        offset
    }

    fn make_all(&self) -> Outcome<()> {
        if self.has_all.replace(true) {
            return Ok(());
        }
        for repo in self.view.repos() {
            self.node(repo)?;
            self.edges_out(repo.id())?;
        }
        for file in self.live(questions::every(NodeLabel::File), &[])? {
            self.node(&file)?;
            for part in Part::ALL {
                self.part(&file, part)?;
            }
            for node in self.held(&file)? {
                self.node(&node)?;
                self.edges_out(node.id())?;
            }
            self.edges_out(file.id())?;
        }
        // A manifest holds its dependencies, and a file is no `held` node.
        for dependency in self.live(questions::every(NodeLabel::Dependency), &[])? {
            self.node(&dependency)?;
        }
        Ok(())
    }

    /// The live nodes of a question that belong to a live repository.
    fn live(&self, question: Question, with: &[(&str, Value)]) -> Outcome<Vec<Entry>> {
        let mut found = self.view.ask(&question, with)?;
        found.retain(|entry| entry.live);
        self.owned(found)
    }

    fn owned(&self, entries: Vec<Entry>) -> Outcome<Vec<Entry>> {
        let mut owned = Vec::with_capacity(entries.len());
        for entry in entries {
            if self.view.owner(&entry)?.is_some() {
                owned.push(entry);
            }
        }
        Ok(owned)
    }

    /// The live symbols of a file.
    fn held(&self, file: &Entry) -> Outcome<Vec<Entry>> {
        let path = file.stored.text("path").unwrap_or_default();
        let found = self.live(questions::SYMBOLS_IN, &[("path", Value::from(path))])?;
        let owner = self.repository_of(file)?;
        let mut held = Vec::with_capacity(found.len());
        for symbol in found {
            if self.repository_of(&symbol)? == owner {
                held.push(symbol);
            }
        }
        Ok(held)
    }

    fn repository_of(&self, entry: &Entry) -> Outcome<Option<EntryId>> {
        Ok(self.view.owner(entry)?.map(Entry::id))
    }

    // Record IDs.

    fn repository_id(repo: &Entry) -> Outcome<Rc<str>> {
        let id = repo.stored.text("record").filter(|id| {
            // The record comes from this repository, and from this `eg`.
            record_key(id) == Some(repo.key()) && is_current(id)
        });
        id.map(Rc::from).ok_or_else(|| unnamed(repo_name(repo)))
    }

    /// The file that has a node, with what its records share.
    fn home(&self, entry: &Entry) -> Outcome<Rc<Home>> {
        let path = entry.stored.text("path").unwrap_or_default();
        let repo = self.view.owner(entry)?.ok_or_else(|| unnamed(path))?;
        let file = if entry.label == NodeLabel::File {
            entry.clone()
        } else {
            let files = self.view.files(path)?;
            let mut own = None;
            for file in files.iter() {
                let is_own = self.repository_of(file)? == Some(repo.id());
                if is_own && own.is_none_or(|own: &Entry| !own.live) {
                    own = Some(file);
                }
            }
            own.cloned().ok_or_else(|| unnamed(path))?
        };
        if let Some(home) = self.homes.borrow().get(&file.id()) {
            return Ok(Rc::clone(home));
        }
        let home = Rc::new(Home {
            repository: Self::repository_id(repo)?,
            path: inside(repo, path).unwrap_or(path).to_owned(),
            language: file.stored.text("language").unwrap_or_default().to_owned(),
            package: make::package(&file),
            producer: make::producer(&file),
        });
        self.homes.borrow_mut().insert(file.id(), Rc::clone(&home));
        Ok(home)
    }

    /// The record ID of a node. It is computed again from its parts, and must
    /// start with the key of the node.
    pub fn id(&self, entry: &Entry) -> Outcome<Rc<str>> {
        if let Some(id) = self.ids.borrow().get(&entry.id()) {
            return Ok(Rc::clone(id));
        }
        let id: Rc<str> = if entry.label == NodeLabel::Repo {
            Self::repository_id(entry)?
        } else {
            let home = self.home(entry)?;
            let (repository, path) = (&home.repository, home.path.as_str());
            match entry.label {
                NodeLabel::File => crate::ir::stable_id(&["node", "file", repository, path]),
                NodeLabel::Dependency => make::dependency_id(repository, path, entry),
                _ => make::symbol_id(repository, path, entry),
            }
            .into()
        };
        if record_key(&id) != Some(entry.key()) {
            return Err(unnamed(entry.stored.text("path").unwrap_or_default()));
        }
        self.ids.borrow_mut().insert(entry.id(), Rc::clone(&id));
        self.nodes.borrow_mut().insert(Rc::clone(&id), entry.id());
        Ok(id)
    }

    // Nodes.

    fn node(&self, entry: &Entry) -> Outcome<u64> {
        let id = self.id(entry)?;
        if let Some(offset) = self.offsets.borrow().get(&*id) {
            return Ok(*offset);
        }
        let span = self.view.span(entry)?;
        let record = self.record(entry, span)?;
        Ok(self.number(record))
    }

    /// The record of a node, with its place in the file.
    pub fn record(&self, entry: &Entry, span: Option<Span>) -> Outcome<GraphRecord> {
        let id = self.id(entry)?;
        let record = match entry.label {
            NodeLabel::Repo => make::repository(entry, &id),
            NodeLabel::File => make::file(&*self.home(entry)?, entry, &id, span),
            NodeLabel::Dependency => make::dependency(&*self.home(entry)?, entry, &id),
            _ => make::symbol(&*self.home(entry)?, entry, &id, span),
        };
        self.since(record, entry)
    }

    /// Says from when a record is true: from the commit that brought it, where
    /// the store has the commit.
    fn since(&self, record: GraphRecord, entry: &Entry) -> Outcome<GraphRecord> {
        let source = if self.commit(entry)?.is_some() {
            "git_commit_committer_date"
        } else {
            VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME
        };
        let record = make::since(record, entry.since, source);
        if self.stamps.is_empty() || entry.label == NodeLabel::Repo || self.view.is_edited(entry)? {
            return Ok(record);
        }
        let owner = self.view.owner(entry)?.map(Entry::key).unwrap_or_default();
        Ok(match self.stamps.get(owner) {
            Some(stamp) => record.with_temporal(stamp.clone()),
            None => record,
        })
    }

    /// The commit that made the last change of a node, a deletion included,
    /// where the store has the commit.
    pub fn commit(&self, entry: &Entry) -> Outcome<Option<String>> {
        let owner = self.view.owner(entry)?.map(Entry::key).unwrap_or_default();
        let at = (entry.since, owner.to_owned());
        if let Some(commit) = self.commits.borrow().get(&at) {
            return Ok(commit.clone());
        }
        let time = [("time", Value::from(entry.since.micros()))];
        let found = questions::COMMITTED_AT.ask(self.store, &time)?;
        let mut own = found
            .iter()
            .filter(|commit| commit.live && commit.stored.text("repo") == Some(owner));
        let sha = own.find_map(|commit| commit.stored.text("sha").map(str::to_owned));
        self.commits.borrow_mut().insert(at, sha.clone());
        Ok(sha)
    }

    // Edges between nodes.

    fn edge(&self, label: Said, source: &str, target: &str, sure: bool, verb: &str) -> GraphRecord {
        let name = |id: &str| {
            let offset = self.offsets.borrow().get(id).copied();
            let record = offset.and_then(|offset| self.record_at(offset));
            match record.as_deref() {
                Some(GraphRecord::Node {
                    name: Some(name), ..
                }) => name.clone(),
                _ => id.to_owned(),
            }
        };
        let summary = format!("{} {verb} {}", name(source), name(target));
        let confidence = sure.then(|| "1.0".to_owned());
        let edge = GraphRecord::edge(
            label,
            source.to_owned(),
            target.to_owned(),
            confidence,
            summary,
        );
        if self.stamps.is_empty() {
            return edge;
        }
        // A commit has a link when it has both ends. A repository names none.
        let stamp = |id: &str| {
            let offset = self.offsets.borrow().get(id).copied();
            match self.record_at(offset?).as_deref()? {
                GraphRecord::Node { kind, temporal, .. } => Some((*kind, temporal.clone())),
                _ => None,
            }
        };
        if let Some((kind, None)) = stamp(source)
            && kind != NodeKind::Repository
        {
            return edge;
        }
        match stamp(target) {
            Some((_, Some(temporal))) => edge.with_temporal(temporal),
            _ => edge,
        }
    }

    /// The edge for a link of the store.
    fn link(
        &self,
        label: EdgeLabel,
        source: &Entry,
        target: &Entry,
        stored: &Stored,
    ) -> Outcome<u64> {
        self.node(source)?;
        self.node(target)?;
        let (from, to) = (self.id(source)?, self.id(target)?);
        let edge = |label, verb| self.edge(label, &from, &to, true, verb);
        let sites = || -> Outcome<Option<Vec<crate::ir::SourceSpan>>> {
            let Some(sites) = stored.bytes("sites") else {
                return Ok(None);
            };
            let start = self.start(source)?;
            let sites = unpack_sites(start, sites)?;
            Ok(Some(sites.into_iter().map(make::place).collect()))
        };
        let record = match label {
            EdgeLabel::Calls => {
                let call = edge(Said::Calls, "calls");
                match sites()? {
                    Some(sites) => call
                        .with_resolution(CallResolution::Resolved)
                        .with_call_site_spans(sites),
                    None => call,
                }
            }
            EdgeLabel::References => edge(Said::References, "references"),
            EdgeLabel::Imports => {
                let import = edge(Said::Imports, "imports");
                match stored.text("scope").and_then(ImportScope::from_wire) {
                    Some(scope) => import.with_import_scope(scope),
                    None => import,
                }
            }
            EdgeLabel::Implements => edge(Said::Implements, "implements"),
            EdgeLabel::Constructs => edge(Said::Constructs, "constructs")
                .with_construct_exhaustive(stored.flag("exhaustive").unwrap_or_default()),
            EdgeLabel::RegistersRoute => edge(Said::RegistersRoute, "registers route")
                .with_resolution(CallResolution::Resolved),
            _ if target.label == NodeLabel::Symbol
                && target.stored.text("kind") != Some("module") =>
            {
                edge(Said::Defines, "defines")
            }
            _ => edge(Said::Contains, "contains"),
        };
        Ok(self.number(record))
    }

    /// The place that the sites of a node count from.
    fn start(&self, entry: &Entry) -> Outcome<Span> {
        let path = entry.stored.text("path").unwrap_or_default();
        self.view.span(entry)?.ok_or_else(|| unnamed(path))
    }

    fn guess(&self, caller: EntryId, target: EntryId) -> Outcome<u64> {
        let (caller, target) = (self.view.entry(caller)?, self.view.entry(target)?);
        self.node(&caller)?;
        self.node(&target)?;
        let (from, to) = (self.id(&caller)?, self.id(&target)?);
        let edge = self.edge(Said::Calls, &from, &to, false, "may call");
        Ok(self.number(edge.with_resolution(CallResolution::Ambiguous)))
    }

    /// The symbols of a candidate set. A macro has none: a scan names it as
    /// unknown.
    fn candidates(&self, set: EntryId) -> Outcome<Rc<[EntryId]>> {
        if let Some(found) = self.sets.borrow().get(&set) {
            return Ok(Rc::clone(found));
        }
        let found: Rc<[EntryId]> = if is_macros(&*self.view.entry(set)?) {
            Rc::default()
        } else {
            let arrows = self.view.arrows(set, Way::Out, EdgeLabel::Candidate)?;
            arrows.into_iter().map(|arrow| arrow.other).collect()
        };
        self.sets.borrow_mut().insert(set, Rc::clone(&found));
        Ok(found)
    }

    fn others(&self, id: EntryId, way: Way, label: EdgeLabel) -> Outcome<Vec<EntryId>> {
        let arrows = self.view.arrows(id, way, label)?;
        Ok(arrows.into_iter().map(|arrow| arrow.other).collect())
    }

    /// The links of a node in one direction, guesses included.
    fn edges_to(&self, id: EntryId, way: Way) -> Outcome<Vec<u64>> {
        let own = self.view.entry(id)?;
        let mut found = Vec::new();
        let mut proven = HashSet::new();
        for label in LINKS {
            for Arrow { other, stored } in self.view.arrows(id, way, label)? {
                let far = self.view.entry(other)?;
                if !NODES.contains(&far.label) || self.view.owner(&far)?.is_none() {
                    continue;
                }
                if label == EdgeLabel::Calls {
                    proven.insert(other);
                }
                found.push(match way {
                    Way::Out => self.link(label, &own, &far, &stored)?,
                    Way::In => self.link(label, &far, &own, &stored)?,
                });
            }
        }
        let mut guessed = BTreeSet::new();
        match way {
            Way::Out => {
                for set in self.others(id, Way::Out, EdgeLabel::MayCall)? {
                    guessed.extend(self.candidates(set)?.iter().copied());
                }
            }
            Way::In => {
                for set in self.others(id, Way::In, EdgeLabel::Candidate)? {
                    if !is_macros(&*self.view.entry(set)?) {
                        guessed.extend(self.others(set, Way::In, EdgeLabel::MayCall)?);
                    }
                }
            }
        }
        for other in guessed {
            if other != id && !proven.contains(&other) {
                found.push(match way {
                    Way::Out => self.guess(id, other)?,
                    Way::In => self.guess(other, id)?,
                });
            }
        }
        Ok(found)
    }

    fn edges_out(&self, id: EntryId) -> Outcome<Vec<u64>> {
        self.edges_to(id, Way::Out)
    }

    fn edges_of(&self, entry: &Entry) -> Outcome<Rc<[u64]>> {
        if let Some(edges) = self.edges.borrow().get(&entry.id()) {
            return Ok(Rc::clone(edges));
        }
        let mut found = self.edges_to(entry.id(), Way::In)?;
        found.extend(self.edges_out(entry.id())?);
        // A name calls itself in one edge that both directions give.
        found.sort_unstable();
        found.dedup();
        let found: Rc<[u64]> = found.into();
        self.edges
            .borrow_mut()
            .insert(entry.id(), Rc::clone(&found));
        Ok(found)
    }

    // What a file holds with no node of its own.

    fn part(&self, file: &Entry, part: Part) -> Outcome<Rc<[u64]>> {
        if let Some(found) = self.parts.borrow().get(&(file.id(), part)) {
            return Ok(Rc::clone(found));
        }
        self.node(file)?;
        let found = match part {
            Part::Imports => self.imports(file)?,
            Part::Unknown => self.unknown(file)?,
            Part::Marks => self.marks(file)?,
        };
        let found: Rc<[u64]> = found.into();
        self.parts
            .borrow_mut()
            .insert((file.id(), part), Rc::clone(&found));
        Ok(found)
    }

    fn part_edge(&self, record: GraphRecord) -> u64 {
        let ends = match &record {
            GraphRecord::Edge { source, target, .. } => vec![source.clone(), target.clone()],
            _ => Vec::new(),
        };
        let offset = self.number(record);
        for end in ends {
            self.part_edges
                .borrow_mut()
                .entry(end)
                .or_default()
                .push(offset);
        }
        offset
    }

    fn part_node(&self, record: GraphRecord, file: &Entry) -> Outcome<(String, u64)> {
        let id = record.id().to_owned();
        let record = self.since(record, file)?;
        Ok((id, self.number(record)))
    }

    /// The file and the symbols in it. Each of them can hold an import: an
    /// `impl` block and a Python function do.
    fn users(&self, file: &Entry) -> Outcome<Vec<Entry>> {
        let mut users = self.held(file)?;
        users.push(file.clone());
        Ok(users)
    }

    /// The places where `user` uses the targets of a label.
    fn uses(&self, user: &Entry, label: EdgeLabel) -> Outcome<Vec<(Arrow, Vec<Span>)>> {
        let arrows = self.view.arrows(user.id(), Way::Out, label)?;
        let mut found = Vec::with_capacity(arrows.len());
        for arrow in arrows {
            let sites = match arrow.stored.bytes("sites") {
                Some(sites) => unpack_sites(self.start(user)?, sites)?,
                None => Vec::new(),
            };
            found.push((arrow, sites));
        }
        Ok(found)
    }

    fn imports(&self, file: &Entry) -> Outcome<Vec<u64>> {
        let home = self.home(file)?;
        let mut declared = Vec::new();
        for user in self.users(file)? {
            for (arrow, sites) in self.uses(&user, EdgeLabel::Imports)? {
                let import = self.view.entry(arrow.other)?;
                if import.label != NodeLabel::Import {
                    continue;
                }
                let text = import.stored.text("name").unwrap_or_default().to_owned();
                let role = match arrow.stored.text("scope") {
                    Some("test") => Some(SymbolRole::Test),
                    Some("production") => Some(SymbolRole::Production),
                    _ => None,
                };
                let doc = arrow.stored.text("doc").map(str::to_owned);
                let owner = self.id(&user)?;
                self.node(&user)?;
                for site in sites {
                    declared.push((site, text.clone(), Rc::clone(&owner), role, doc.clone()));
                }
            }
        }
        declared.sort_by(|a, b| (a.0, &a.1, &a.2).cmp(&(b.0, &b.1, &b.2)));
        let mut counts = HashMap::new();
        let mut found = Vec::with_capacity(declared.len() * 2);
        for (site, text, owner, role, doc) in declared {
            let ordinal = next(&mut counts, &text);
            let import = make::import(&home, &text, site, ordinal, role, doc.as_deref());
            let (id, offset) = self.part_node(import, file)?;
            let edge = self.edge(Said::Imports, &owner, &id, true, "imports");
            found.extend([offset, self.part_edge(edge)]);
        }
        Ok(found)
    }

    fn unknown(&self, file: &Entry) -> Outcome<Vec<u64>> {
        let home = self.home(file)?;
        let mut macros: Vec<(Span, String)> = Vec::new();
        // The first place of each name, and who uses it.
        let mut names: BTreeMap<(Unknown, String), Used> = BTreeMap::new();
        for user in self.users(file)? {
            for (arrow, sites) in self.uses(&user, EdgeLabel::MayCall)? {
                let set = self.view.entry(arrow.other)?;
                if is_macros(&set) {
                    let name = format!("{}!", set.stored.text("name").unwrap_or_default());
                    macros.extend(sites.into_iter().map(|site| (site, name.clone())));
                }
            }
            for (arrow, sites) in self.uses(&user, EdgeLabel::UsesOutside)? {
                let outside = self.view.entry(arrow.other)?;
                let name = outside.stored.text("name").unwrap_or_default();
                let kind = match outside.stored.text("kind") {
                    Some("macro") => {
                        macros.extend(sites.into_iter().map(|site| (site, name.to_owned())));
                        continue;
                    }
                    Some("trait_method") => Unknown::TraitMethod,
                    _ => Unknown::Function,
                };
                let Some(first) = sites.into_iter().min() else {
                    continue;
                };
                self.node(&user)?;
                let user = self.id(&user)?;
                let (place, users) = names
                    .entry((kind, name.to_owned()))
                    .or_insert_with(|| (first, Vec::new()));
                *place = first.min(*place);
                users.push(user);
            }
        }
        let mut found = Vec::new();
        for ((kind, name), (place, users)) in names {
            let marker = make::unknown(&home, kind, &name, place, 0);
            let (id, offset) = self.part_node(marker, file)?;
            found.push(offset);
            let resolution = match kind {
                Unknown::TraitMethod => CallResolution::UnresolvedDispatch,
                _ => CallResolution::Unresolved,
            };
            for user in users {
                let edge = self.edge(Said::Calls, &user, &id, false, "calls");
                found.push(self.part_edge(edge.with_resolution(resolution)));
            }
        }
        macros.sort();
        macros.dedup();
        let mut counts = HashMap::new();
        for (place, name) in macros {
            let ordinal = next(&mut counts, &name);
            let marker = make::unknown(&home, Unknown::Macro, &name, place, ordinal);
            found.push(self.part_node(marker, file)?.1);
        }
        Ok(found)
    }

    fn marks(&self, file: &Entry) -> Outcome<Vec<u64>> {
        let Some(marks) = file.stored.bytes("marks") else {
            return Ok(Vec::new());
        };
        let (home, owner) = (self.home(file)?, self.id(file)?);
        let mut counts = HashMap::new();
        let mut found = Vec::new();
        let mut marks = unpack_marks(marks)?;
        // The scan numbers `a.unwrap().unwrap()` from the outside in, and both
        // calls start at `a`.
        marks.sort_by_key(|(place, _)| (place.start_byte, Reverse(place.end_byte)));
        for (place, mark) in marks {
            let (kind, name) = make::mark_name(&mark);
            let ordinal = next(&mut counts, &format!("{kind} {name}"));
            let node = make::mark(&home, &mark, place, ordinal);
            let (id, offset) = self.part_node(node, file)?;
            let edge = self.edge(Said::Contains, &owner, &id, true, "contains");
            found.extend([offset, self.part_edge(edge)]);
        }
        Ok(found)
    }

    // The tables.

    /// The nodes that a record ID can stand for, deleted or not.
    pub fn with_id(&self, id: &str) -> Outcome<Option<Entry>> {
        let Some(key) = record_key(id) else {
            return Ok(None);
        };
        for label in NODES {
            if let Some(entry) = self.store.entry(&NodeRef::new(label, key))?
                && let Some(entry) = self.view.then(entry)?
                && self.view.owner(&entry)?.is_some()
                && *self.id(&entry)? == *id
            {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    /// The record ID of a node, deleted or not. `None` when the store does not
    /// have the node, and for a node that stands for no record.
    pub fn id_of_node(&self, node: &NodeRef) -> Outcome<Option<String>> {
        let Some(entry) = self.store.entry(node)? else {
            return Ok(None);
        };
        if NODES.contains(&entry.label) {
            return match self.view.owner(&entry)? {
                Some(_) => Ok(Some(self.id(&entry)?.to_string())),
                None => Ok(None),
            };
        }
        if entry.label == NodeLabel::Commit {
            let sha = entry.stored.text("sha").unwrap_or_default();
            let of = |owner: String| crate::ir::stable_id(&["node", "commit", &owner, sha]);
            return match self.view.owner(&entry)? {
                Some(_) => Ok(Some(of(self.owner_id(&entry)?))),
                None => Ok(None),
            };
        }
        let Some(packed) = entry.stored.bytes("record") else {
            return Ok(None);
        };
        // The first record is the report itself.
        let own = unpack_records(packed)?.into_iter().next();
        Ok(own.map(|record| record.id().to_owned()))
    }

    /// The record ID of the node with this key, deleted or not.
    pub fn id_of_key(&self, key: &str) -> Outcome<Option<Rc<str>>> {
        for label in NODES {
            if let Some(entry) = self.store.entry(&NodeRef::new(label, key))?
                && self.view.owner(&entry)?.is_some()
            {
                return Ok(Some(self.id(&entry)?));
            }
        }
        Ok(None)
    }

    fn by_id(&self, id: &str) -> Outcome<Vec<u64>> {
        if let Some(offset) = self.offsets.borrow().get(id) {
            return Ok(vec![*offset]);
        }
        if let Some(entry) = self.with_id(id)? {
            let offset = entry.live.then(|| self.node(&entry)).transpose()?;
            return Ok(offset.into_iter().collect());
        }
        if record_key(id).is_none() || self.has_all.get() {
            return Ok(Vec::new());
        }
        // The ID of an import, a mark or an unknown name. The store has no
        // node for it, so only its file can give it.
        for file in self.live(questions::every(NodeLabel::File), &[])? {
            for part in Part::ALL {
                self.part(&file, part)?;
            }
            if let Some(offset) = self.offsets.borrow().get(id) {
                return Ok(vec![*offset]);
            }
        }
        Ok(Vec::new())
    }

    /// The symbols, files and dependencies with a name, deleted or not.
    pub fn named(&self, name: &str) -> Outcome<Vec<Entry>> {
        let with = [("name", Value::from(name))];
        let mut found = self.view.ask(&questions::NAMED, &with)?;
        found.extend(self.view.ask(&questions::DEPENDENCY_NAMED, &with)?);
        let mut found = self.owned(found)?;
        found.extend(self.files_at(name)?);
        Ok(found)
    }

    /// The files at a path of a repository, deleted or not.
    fn files_at(&self, path: &str) -> Outcome<Vec<Entry>> {
        let mut found = Vec::new();
        let names: BTreeSet<&str> = self.view.repos().iter().map(repo_name).collect();
        for name in names {
            found.extend(self.view.files(&format!("{name}/{path}"))?.iter().cloned());
        }
        self.owned(found)
    }

    fn by_name(&self, name: &str) -> Outcome<Vec<u64>> {
        let mut found = Vec::new();
        for repo in self.view.repos() {
            if repo_name(repo) == name {
                found.push(self.node(repo)?);
            }
        }
        for entry in self.named(name)?.iter().filter(|entry| entry.live) {
            found.push(self.node(entry)?);
        }
        // An import and an unknown name are in the files that use them.
        let plain = name.strip_prefix("unresolved_dispatch: ").unwrap_or(name);
        for (question, label, name, part) in [
            (
                questions::IMPORT_NAMED,
                EdgeLabel::Imports,
                name,
                Part::Imports,
            ),
            (
                questions::OUTSIDE_NAMED,
                EdgeLabel::UsesOutside,
                plain,
                Part::Unknown,
            ),
        ] {
            let mut files = BTreeMap::new();
            for shared in self.live(question, &[("name", Value::from(name))])? {
                for user in self.others(shared.id(), Way::In, label)? {
                    let user = self.view.entry(user)?;
                    for file in self.files_of(&user)? {
                        files.insert(file.id(), file);
                    }
                }
            }
            for file in files.values() {
                found.extend(self.nodes_in(file, part, |node| node == name)?);
            }
        }
        Ok(found)
    }

    /// The live file that has a symbol. It is two when two repositories have
    /// one name.
    fn files_of(&self, entry: &Entry) -> Outcome<Vec<Entry>> {
        let path = entry.stored.text("path").unwrap_or_default();
        let files = self.view.files(path)?;
        Ok(files.iter().filter(|file| file.live).cloned().collect())
    }

    /// The nodes of a part whose name `wanted` takes.
    fn nodes_in(
        &self,
        file: &Entry,
        part: Part,
        wanted: impl Fn(&str) -> bool,
    ) -> Outcome<Vec<u64>> {
        let mut found = self.part(file, part)?.to_vec();
        found.retain(|offset| {
            matches!(
                self.record_at(*offset).as_deref(),
                Some(GraphRecord::Node { name: Some(name), .. }) if wanted(name)
            )
        });
        Ok(found)
    }

    /// The files at a path and the symbols in them, deleted or not.
    pub fn at_path(&self, path: &str) -> Outcome<Vec<Entry>> {
        let files = self.files_at(path)?;
        let paths: BTreeSet<&str> = files.iter().filter_map(|f| f.stored.text("path")).collect();
        let mut found = Vec::new();
        for path in paths {
            let with = [("path", Value::from(path))];
            found.extend(self.owned(self.view.ask(&questions::SYMBOLS_IN, &with)?)?);
        }
        found.extend(files);
        Ok(found)
    }

    fn by_path(&self, path: &str) -> Outcome<Vec<u64>> {
        let mut found = Vec::new();
        for entry in self.at_path(path)?.iter().filter(|entry| entry.live) {
            found.push(self.node(entry)?);
            if entry.label != NodeLabel::File {
                continue;
            }
            for part in Part::ALL {
                found.extend(self.nodes_in(entry, part, |_| true)?);
            }
            for held in self.others(entry.id(), Way::Out, EdgeLabel::Contains)? {
                let held = self.view.entry(held)?;
                if held.label == NodeLabel::Dependency {
                    found.push(self.node(&held)?);
                }
            }
        }
        Ok(found)
    }

    fn by_kind(&self, kind: &str) -> Outcome<Vec<u64>> {
        let is = |known: NodeKind| known.as_str() == kind;
        if is(NodeKind::Repository) {
            return self.view.repos().iter().map(|r| self.node(r)).collect();
        }
        let label = if is(NodeKind::File) {
            NodeLabel::File
        } else if is(NodeKind::Symbol) || is(NodeKind::Module) {
            NodeLabel::Symbol
        } else if is(NodeKind::DependencyDeclaration) {
            NodeLabel::Dependency
        } else {
            return self.parts_of_kind(kind);
        };
        let mut found = Vec::new();
        for entry in self.live(questions::every(label), &[])? {
            if label != NodeLabel::Symbol || is_module(&entry) == is(NodeKind::Module) {
                found.push(self.node(&entry)?);
            }
        }
        Ok(found)
    }

    fn parts_of_kind(&self, kind: &str) -> Outcome<Vec<u64>> {
        let parts: &[Part] = if kind == NodeKind::Import.as_str() {
            &[Part::Imports]
        } else if kind == NodeKind::Diagnostic.as_str() {
            // A syntax error is a mark.
            &[Part::Unknown, Part::Marks]
        } else {
            &[Part::Marks]
        };
        let mut found = Vec::new();
        for file in self.live(questions::every(NodeLabel::File), &[])? {
            for part in parts {
                found.extend(self.nodes_in(&file, *part, |_| true)?);
            }
        }
        found.retain(|offset| {
            matches!(
                self.record_at(*offset).as_deref(),
                Some(GraphRecord::Node { kind: own, .. }) if own.as_str() == kind
            )
        });
        Ok(found)
    }

    /// The edges of a node. Those of a repository are not here: each of its
    /// files has its own, and a walk up from one file must not read them all.
    fn adjacency(&self, id: &str) -> Outcome<Vec<u64>> {
        let entry = match self.nodes.borrow().get(id).copied() {
            Some(entry) => Some(self.view.entry(entry)?),
            None => self.with_id(id)?.map(Rc::new),
        };
        let mut found = Vec::new();
        if let Some(entry) = entry.filter(|entry| entry.live) {
            let parts = match entry.label {
                NodeLabel::Repo => return Ok(found),
                NodeLabel::File => &Part::ALL[..],
                NodeLabel::Symbol => &Part::ALL[..2],
                _ => &[],
            };
            for file in self.files_of(&entry)? {
                for part in parts {
                    self.part(&file, *part)?;
                }
            }
            found.extend(self.edges_of(&entry)?.iter());
        }
        found.extend(self.part_edges.borrow().get(id).into_iter().flatten());
        Ok(found)
    }

    // Deleted code.

    /// Every deleted file and symbol of a live repository.
    pub fn deleted(&self) -> Outcome<Vec<Entry>> {
        let mut found = Vec::new();
        for label in [NodeLabel::File, NodeLabel::Symbol] {
            let deleted = |entry: Entry| {
                if !entry.live {
                    found.push(entry);
                }
            };
            self.store
                .visit(questions::every(label).text, &[], deleted)?;
        }
        self.owned(found)
    }

    /// The repositories, each with the commit of its code.
    pub fn repositories(&self) -> Outcome<Vec<(GraphRecord, Option<String>)>> {
        let of = |repo: &Entry| {
            let head = repo.stored.text("head").map(str::to_owned);
            Ok((self.record(repo, None)?, head))
        };
        self.view.repos().iter().map(of).collect()
    }

    /// By the ID of its repository, when each write began that did not only
    /// correct the last one. The write of a commit is one of them.
    pub fn writes(&self) -> Outcome<HashMap<String, Vec<ValidTime>>> {
        let mut writes: HashMap<String, Vec<ValidTime>> = HashMap::new();
        for write in self.live(questions::every(NodeLabel::Ingest), &[])? {
            if write.stored.flag("corrects") != Some(true)
                && let Some(time) = write.stored.integer("time")
            {
                let own = writes.entry(self.owner_id(&write)?).or_default();
                own.push(ValidTime::from_micros(time));
            }
        }
        // A write that stopped half way has no node.
        for repo in self.view.repos() {
            if !is_clean(repo)
                && let Some(time) = repo.stored.integer("ingested")
            {
                let own = writes.entry(Self::repository_id(repo)?.to_string());
                own.or_default().push(ValidTime::from_micros(time));
            }
        }
        Ok(writes)
    }

    /// The repositories whose code of now is that of a commit.
    pub fn clean(&self) -> Outcome<HashSet<String>> {
        let repos = self.view.repos().iter();
        let clean = repos.filter(|repo| is_clean(repo));
        clean
            .map(|repo| Ok(Self::repository_id(repo)?.to_string()))
            .collect()
    }

    /// Every node with a label, deleted or not.
    pub fn every(&self, label: NodeLabel) -> Outcome<Vec<Entry>> {
        self.owned(questions::every(label).ask(self.store, &[])?)
    }

    /// Every source file, deleted or not.
    pub fn source_files(&self) -> Outcome<Vec<Entry>> {
        let mut files = self.every(NodeLabel::File)?;
        files.retain(|file| file.stored.text("language").is_some());
        Ok(files)
    }

    /// When the store learned what a version of a node says.
    pub fn learned(&self, version: &Entry) -> Outcome<Option<ValidTime>> {
        Ok(self.store.learned(version, None)?)
    }

    /// A node as the store had it at a time.
    pub fn known(&self, node: &Entry, at: ValidTime) -> Outcome<Option<Entry>> {
        Ok(self.store.known(node, at)?)
    }

    /// The commit that the repository of a node had at just this time.
    pub fn committed(&self, entry: &Entry, time: ValidTime) -> Outcome<Option<Entry>> {
        match self.view.owner(entry)? {
            Some(repo) => self.view.committed(repo, time),
            None => Ok(None),
        }
    }

    /// The SHA of the commit whose code the repository of a node had from a time
    /// on.
    pub fn commit_at(&self, entry: &Entry, time: ValidTime) -> Outcome<Option<String>> {
        match self.view.owner(entry)? {
            Some(repo) => self.view.commit_at(repo, time),
            None => Ok(None),
        }
    }

    /// The place of a symbol at a time.
    pub fn span_at(&self, symbol: &Entry, at: ValidTime) -> Outcome<Option<Span>> {
        self.view.span_at(symbol, at, None)
    }

    /// Each version of a node, the oldest first.
    pub fn versions(&self, id: EntryId) -> Outcome<Vec<Entry>> {
        Ok(self.store.past(id)?)
    }

    /// Each version of the file that has a symbol, the oldest first.
    pub fn file_versions(&self, symbol: &Entry) -> Outcome<Vec<Entry>> {
        let path = symbol.stored.text("path").unwrap_or_default();
        let owner = self.repository_of(symbol)?;
        let mut versions = Vec::new();
        for file in self.view.files(path)?.iter() {
            if self.repository_of(file)? == owner {
                versions.extend(self.versions(file.id())?);
            }
        }
        versions.sort_by_key(|version| version.since);
        Ok(versions)
    }

    /// The record ID of the file that has a node.
    pub fn file_id(&self, entry: &Entry) -> Outcome<String> {
        let home = self.home(entry)?;
        Ok(crate::ir::stable_id(&[
            "node",
            "file",
            &home.repository,
            &home.path,
        ]))
    }

    /// The path of a symbol or file in its repository.
    pub fn path_of(&self, entry: &Entry) -> Outcome<String> {
        Ok(self.home(entry)?.path.clone())
    }

    /// The record of a version of a file. Its summary has the hash of the code
    /// without its layout, so two versions with other code have other summaries.
    pub fn whole_file(&self, file: &Entry) -> Outcome<GraphRecord> {
        let mut record = self.record(file, self.view.span(file)?)?;
        if let (GraphRecord::Node { summary, .. }, Some(hash)) =
            (&mut record, file.stored.text("code_hash"))
        {
            summary.push('\n');
            summary.push_str(hash);
        }
        Ok(record)
    }

    /// The nodes that had a link to a node at a time.
    pub fn sources_at(
        &self,
        id: EntryId,
        label: EdgeLabel,
        at: ValidTime,
    ) -> Outcome<Vec<EntryId>> {
        let arrows = self.store.arrows_at(id, Way::In, label, at)?;
        Ok(arrows.into_iter().map(|arrow| arrow.other).collect())
    }

    /// Whether a scan guesses calls from a candidate set.
    pub fn is_guess(&self, set: EntryId) -> Outcome<bool> {
        Ok(!is_macros(&*self.view.entry(set)?))
    }

    /// The record ID of a symbol or file. `None` when it has no repository.
    pub fn id_of(&self, id: EntryId) -> Outcome<Option<Rc<str>>> {
        let entry = self.view.entry(id)?;
        match self.view.owner(&entry)? {
            Some(_) => self.id(&entry).map(Some),
            None => Ok(None),
        }
    }

    /// Every source file with the ID of its repository. A deleted one is as it
    /// was last, and the third part says since when it is gone. A manifest is no
    /// source file: the history of a scan has none.
    pub fn files(&self) -> Outcome<Vec<(String, GraphRecord, Option<ValidTime>)>> {
        let files = self.source_files()?;
        let of = |file: &Entry| {
            let record = if file.live {
                self.record(file, self.view.span(file)?)?
            } else {
                self.last_record(file)?
            };
            let gone = (!file.live).then_some(file.since);
            Ok((self.owner_id(file)?, record, gone))
        };
        files.iter().map(of).collect()
    }

    /// Every commit with the ID of its repository.
    pub fn commits(&self) -> Outcome<Vec<(String, Entry)>> {
        let commits = self.live(questions::every(NodeLabel::Commit), &[])?;
        let of = |commit: Entry| Ok((self.owner_id(&commit)?, commit));
        commits.into_iter().map(of).collect()
    }

    pub fn owner_id(&self, entry: &Entry) -> Outcome<String> {
        let owner = self.view.owner(entry)?;
        let owner = owner.ok_or_else(|| unnamed(entry.key()))?;
        Ok(Self::repository_id(owner)?.to_string())
    }

    /// What held a deleted node just before, by record ID, up to the
    /// repository.
    pub fn holders(&self, entry: &Entry, into: &mut BTreeMap<String, String>) -> Outcome<()> {
        let at = before(entry);
        let mut held = Rc::new(entry.clone());
        // As deep as `View::owner` looks.
        for _ in 0..64 {
            let above = self
                .store
                .arrows_at(held.id(), Way::In, EdgeLabel::Contains, at)?;
            let Some(above) = above.into_iter().map(|arrow| arrow.other).min() else {
                break;
            };
            let above = self.view.entry(above)?;
            into.insert(self.id(&held)?.to_string(), self.id(&above)?.to_string());
            held = above;
        }
        Ok(())
    }

    /// What a deleted node was, and what deleted it.
    pub fn gone(&self, entry: &Entry) -> Outcome<Option<Gone>> {
        gone(&self.view, entry)
    }

    /// The record of a deleted node, with the place that it had last.
    pub fn last_record(&self, entry: &Entry) -> Outcome<GraphRecord> {
        let span = match self.gone(entry)? {
            Some(gone) => gone.span,
            None => self.view.span(entry)?,
        };
        self.record(entry, span)
    }
}

fn next(counts: &mut HashMap<String, u64>, name: &str) -> u64 {
    let count = counts.entry(name.to_owned()).or_default();
    let ordinal = *count;
    *count += 1;
    ordinal
}

fn is_module(entry: &Entry) -> bool {
    entry.stored.text("kind") == Some("module")
}

fn is_macros(set: &Entry) -> bool {
    set.stored.text("breadth") == Some("macros")
}

/// Whether this `eg` would write a record ID of this kind.
fn is_current(id: &str) -> bool {
    let current = crate::ir::stable_id(&[]);
    let prefix = |id: &str| id.rsplit_once(':').map(|(prefix, _)| prefix.to_owned());
    prefix(id) == prefix(&current)
}

fn unnamed(what: &str) -> ToolError {
    ToolError::Unnamed(what.to_owned())
}
