//! `eg query lock-order`: which locks are taken while another one is held, and
//! which of those orders can deadlock.
//!
//! Two threads that take the same two locks in opposite orders can wait for
//! each other forever. Each function looks right on its own: the second lock is
//! often taken some calls below the one that holds the first, and nothing but a
//! comment says which order the program wants.
//!
//! This lane reads the guards that are alive at each call of each stored body
//! ([`guards`]), and says for every function which locks it takes, itself or
//! through the functions and closures it calls. A lock is known by where it is
//! declared: a struct field, a `static`, or a function that returns it. One row
//! is one order, `first` held while `then` is taken, with the nearest chain of
//! calls between the two. Orders that lead back to their first lock are a cycle.
//!
//! Every answer is the least fixpoint of one rule over the call graph, with the
//! shortest and then first chain by record ID, so record order plays no part.

pub(super) mod guards;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use self::guards::{
    Argument, Call, Declared, EVERYWHERE, Event, Lock, LockRef, Locking, Mode, Names, Source,
    Walker, lock_behind, may_lock, with_macros_as_calls,
};
use super::async_blocking::regions::{last_name, parameters};
use super::dropped_errors::{spaced, text};
use super::effects::{FileKey, Function, read_imports};
use super::hash_order::flow::Body;
use super::hash_order::types::{LockKind, Ty, TypeReader, function_node, owner_name};
use super::hash_order::{read_type_decls, returned_by_callee};
use super::near_clones::{rust_parser, stored_body};
use super::panic_reach::{OutEdge, ReachGraph};
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, GraphRecord, NodeKind, SourceSpan};

/// Default `--limit` for `eg query lock-order`.
pub const LOCK_ORDER_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query lock-order`.
pub const LOCK_ORDER_MAX_LIMIT: usize = 5000;

/// Default `--max-depth`: calls between the two locks of an order.
pub const LOCK_ORDER_DEFAULT_MAX_DEPTH: usize = 12;

/// Maximum accepted `--max-depth`.
pub const LOCK_ORDER_MAX_DEPTH: usize = 32;

/// The lane's standing disclaimer, carried on every answer.
pub const LOCK_ORDER_DISCLAIMER: &str = "Leads, not proof: a row says that the source takes one \
     lock while a guard of another is alive, not that two threads ever do so at once. Locks are \
     told apart by where they are declared, so two instances of one struct share a name, and a \
     cycle whose orders all happen under one more lock cannot deadlock. A missing row or cycle is \
     no proof of safety: local locks, guards kept in structs, condition variables, channels, \
     trait-object dispatch, unresolved calls and dependencies are outside this lane.";

const ORDER: &str = "verdict (cycle, relock, same_declaration, consistent), first.name asc, \
     then.name asc, first.record_id asc, then.record_id asc";

/// What an order of two locks means for the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockVerdict {
    /// Other orders lead from `then` back to `first`.
    Cycle,
    /// `then` is the very lock that is already held.
    Relock,
    /// `then` has the declaration of `first`, and the source does not say
    /// whether it is the same one.
    SameDeclaration,
    /// No order leads back.
    Consistent,
}

impl LockVerdict {
    /// Every verdict, in answer order.
    pub const ALL: [Self; 4] = [
        Self::Cycle,
        Self::Relock,
        Self::SameDeclaration,
        Self::Consistent,
    ];

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cycle => "cycle",
            Self::Relock => "relock",
            Self::SameDeclaration => "same_declaration",
            Self::Consistent => "consistent",
        }
    }
}

/// Options for [`lock_order`].
#[derive(Debug, Clone, Copy)]
pub struct LockOrderOptions<'a> {
    /// Restrict functions to one repository record ID.
    pub repo: Option<&'a str>,
    /// Keep only orders whose first lock is held by a function under this
    /// repo-relative path prefix. Cycles are still found over all of them.
    pub under: Option<&'a str>,
    /// Keep only orders with this lock on either side: its record ID, its
    /// name, or the end of its name.
    pub lock: Option<&'a str>,
    /// Verdicts to report; empty means all.
    pub verdicts: &'a [LockVerdict],
    /// Calls allowed between the two locks; 0 keeps the orders that one
    /// function makes itself.
    pub max_depth: usize,
    /// Follow every candidate of an ambiguous call, not only one that the
    /// source tells apart.
    pub include_ambiguous: bool,
    /// Count orders that only test code makes.
    pub include_tests: bool,
    /// Read `if let` as before edition 2024: what it looks at stays locked in
    /// the `else`.
    pub if_let_holds_in_else: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for LockOrderOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            under: None,
            lock: None,
            verdicts: &[],
            max_depth: LOCK_ORDER_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            include_tests: false,
            if_let_holds_in_else: false,
            limit: LOCK_ORDER_DEFAULT_LIMIT,
        }
    }
}

/// One declared lock.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct LockFact {
    /// `Type.field`, the name of the `static`, or the function that returns
    /// the lock followed by `()`.
    pub name: String,
    /// `mutex`, `rw_lock` or `reentrant`.
    pub kind: &'static str,
    /// What `record_id` is: `field` (the struct), `static` or `function`.
    pub declared_as: &'static str,
    /// Record ID of the declaration.
    pub record_id: String,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the declaration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
}

/// One function on the way from the first lock to the second.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct LockStep {
    /// Record ID of the function.
    pub record_id: String,
    /// Its qualified name.
    pub symbol_name: String,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
}

/// One order: a lock taken while another is held.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct LockOrderRow {
    /// See [`LockVerdict`].
    pub verdict: &'static str,
    /// The lock that is held.
    pub first: LockFact,
    /// `exclusive` or `shared` (a reader of an `RwLock`).
    pub first_mode: &'static str,
    /// The lock taken meanwhile.
    pub then: LockFact,
    /// As `first_mode`.
    pub then_mode: &'static str,
    /// Calls between the two.
    pub hop: usize,
    /// The weakest call on the way: `resolved` in the graph; `stated`, one of
    /// several candidates there, and the source states the receiver's type or
    /// the module; or `ambiguous`.
    pub path_resolution: &'static str,
    /// From the function that holds `first` to the one that takes `then`. A
    /// function comes back when a closure of it is called.
    pub witness: Vec<LockStep>,
    /// The function that passes the locks in, when the first function of
    /// `witness` takes them as parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named_by: Option<LockStep>,
    /// Functions that hold `first` while `then` is taken, in or below them.
    pub function_count: usize,
    /// Why the row has no span of the calls themselves.
    pub site_span_absent_reason: &'static str,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Locks whose orders lead from each of them to every other one.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct LockCycle {
    /// Their names, sorted.
    pub locks: Vec<String>,
    /// Their record IDs, in the same order.
    pub record_ids: Vec<String>,
}

/// What the lane read, and what it left out.
#[derive(serde::Serialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LockOrderCoverage {
    /// Declared locks that some function takes.
    pub lock_count: usize,
    /// Calls that take one of them.
    pub named_acquisition_count: usize,
    /// Calls of a lock method on something the source does not tie to a
    /// declaration: a local lock, an element of a list.
    pub unnamed_acquisition_count: usize,
    /// Calls made while a guard is alive whose callee is one of several, and
    /// the source does not say which.
    pub unproven_call_count: usize,
    /// Macros that take a lock among their tokens and were not read.
    pub unread_macro_count: usize,
    /// Functions that may take a lock and whose stored body does not parse.
    pub unreadable_function_count: usize,
    /// Orders left out because only test code makes them.
    pub test_order_count: usize,
    /// Whether some chain of calls was cut at `max_depth`.
    pub depth_capped: bool,
}

/// Deterministic lock-order report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct LockOrderReport {
    /// Documented row order.
    pub order: &'static str,
    /// Rows per verdict before truncation; verdicts without a row are left
    /// out.
    pub verdict_counts: BTreeMap<&'static str, usize>,
    /// Every cycle, whatever `verdicts`, `under` and `lock` keep.
    pub cycles: Vec<LockCycle>,
    /// Rows before truncation.
    pub total_row_count: usize,
    /// What was read and left out.
    #[serde(flatten)]
    pub coverage: LockOrderCoverage,
    /// Calls that were followed.
    pub traversal: &'static str,
    /// How `if let .. else` was read: `2024` or `2021`.
    pub if_let_edition: &'static str,
    /// Bound on the calls between two locks.
    pub max_depth: usize,
    /// The limit applied.
    pub limit: usize,
    /// Whether `rows` was cut at `limit`.
    pub truncated: bool,
    /// The rows.
    pub rows: Vec<LockOrderRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the lock-order lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum LockOrderError {
    /// The graph holds no Rust function in scope.
    #[error("no Rust function or method in scope")]
    NoRustFunctions,
    /// `under` matches no Rust function's file.
    #[error("no Rust function under '{prefix}'")]
    ScopeNotFound {
        /// The prefix searched.
        prefix: String,
    },
    /// `lock` names no lock that some function takes.
    #[error("no lock named '{handle}' is taken in scope")]
    LockNotFound {
        /// The handle searched.
        handle: String,
        /// Names of the locks that are, sorted.
        known: Vec<String>,
    },
    /// `lock` names several.
    #[error("'{handle}' names {} locks; pass a longer name or one record ID", candidates.len())]
    AmbiguousLock {
        /// The handle searched.
        handle: String,
        /// Name of every match, sorted.
        candidates: Vec<String>,
    },
    /// No function in scope takes a declared lock.
    #[error("no function in scope takes a lock whose declaration is known")]
    NoLocks {
        /// What was read and left out.
        coverage: LockOrderCoverage,
    },
    /// Locks are taken, and never one while another is held.
    #[error("{} lock(s) are taken, and no matching order of two", coverage.lock_count)]
    NoLockOrders {
        /// What was read and left out.
        coverage: LockOrderCoverage,
    },
}

impl LockOrderError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoRustFunctions => "no_rust_functions",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::LockNotFound { .. } => "no_match",
            Self::AmbiguousLock { .. } => "ambiguous_lock",
            Self::NoLocks { .. } => "no_locks",
            Self::NoLockOrders { .. } => "no_lock_orders",
        }
    }

    /// Process exit code: 1 when the caller must choose, 2 for an absence.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::AmbiguousLock { .. } => 1,
            Self::NoRustFunctions
            | Self::ScopeNotFound { .. }
            | Self::LockNotFound { .. }
            | Self::NoLocks { .. }
            | Self::NoLockOrders { .. } => 2,
        }
    }
}

// ── the locks ───────────────────────────────────────────────────────────────

/// Every declared lock met so far, numbered in the order they are met.
#[derive(Default)]
struct LockTable {
    numbers: BTreeMap<(String, String), usize>,
    facts: Vec<(LockFact, LockKind)>,
}

impl LockTable {
    fn number(&mut self, fact: LockFact, kind: LockKind) -> usize {
        let key = (fact.record_id.clone(), fact.name.clone());
        if let Some(known) = self.numbers.get(&key) {
            return *known;
        }
        let number = self.facts.len();
        self.numbers.insert(key, number);
        self.facts.push((fact, kind));
        number
    }
}

const fn kind_name(kind: LockKind) -> &'static str {
    match kind {
        LockKind::Mutex => "mutex",
        LockKind::RwLock => "rw_lock",
        LockKind::Reentrant => "reentrant",
    }
}

/// A `static` or struct: record ID, qualified name, file, span and body.
#[derive(Clone, Copy)]
struct Declaration<'a> {
    id: &'a str,
    name: &'a str,
    path: &'a str,
    span: Option<SourceSpan>,
    body: &'a str,
}

impl Declaration<'_> {
    fn lock(&self, name: String, kind: LockKind, declared_as: &'static str) -> LockFact {
        LockFact {
            name,
            kind: kind_name(kind),
            declared_as,
            record_id: self.id.to_owned(),
            repo_relative_path: self.path.to_owned(),
            span: self.span,
        }
    }
}

/// Live Rust declarations of one symbol kind, by repository and last name.
type Declarations<'a> = BTreeMap<(Option<&'a str>, &'a str), Vec<Declaration<'a>>>;

fn declarations<'a>(
    graph: &ReachGraph<'a, '_>,
    index: &'a RepositoryIndex,
    wanted: &str,
) -> Declarations<'a> {
    let mut found: Declarations<'a> = BTreeMap::new();
    for (id, record) in &graph.nodes {
        if let GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(symbol_kind),
            name: Some(name),
            repo_relative_path: Some(path),
            language: Some(language),
            span,
            summary,
            ..
        } = record
            && language == "rust"
            && symbol_kind == wanted
            && let Some(body) = stored_body(summary)
        {
            found
                .entry((index.owner_of(id), last_name(name)))
                .or_default()
                .push(Declaration {
                    id,
                    name,
                    path,
                    span: *span,
                    body,
                });
        }
    }
    found
}

/// A function that the graph links a caller to.
struct Candidate<'a, 'w> {
    edge: OutEdge<'a>,
    function: &'w Function<'a>,
    is_method: bool,
}

impl Candidate<'_, '_> {
    fn is_resolved(&self) -> bool {
        self.edge.2 == CallResolution::Resolved
    }
}

/// The candidates of one caller by their last name, in the order of its edges.
type Called<'a, 'w> = BTreeMap<&'a str, Vec<Candidate<'a, 'w>>>;

/// Everything about the repository that reading one body needs.
struct World<'a, 'g> {
    index: &'a RepositoryIndex,
    functions: BTreeMap<&'a str, Function<'a>>,
    outbound: BTreeMap<&'a str, Vec<OutEdge<'a>>>,
    methods: BTreeSet<&'a str>,
    /// Whether every candidate of an ambiguous call is followed.
    follows_guesses: bool,
    types: TypeReader<'a, 'g>,
    structs: Declarations<'a>,
    statics: Declarations<'a>,
    locks: RefCell<LockTable>,
}

impl<'a> World<'a, '_> {
    fn file_of(&self, id: &str, function: &Function<'a>) -> FileKey<'a> {
        (self.index.owner_of(id), function.path)
    }

    /// Every function that an edge of `caller` names, by its last name.
    fn called<'w>(&'w self, caller: &str) -> Called<'a, 'w> {
        let mut by_name: Called<'a, 'w> = BTreeMap::new();
        for edge in self.outbound.get(caller).into_iter().flatten() {
            if let Some(function) = self.functions.get(edge.0) {
                by_name
                    .entry(last_name(function.name))
                    .or_default()
                    .push(Candidate {
                        edge: *edge,
                        function,
                        is_method: self.methods.contains(edge.0),
                    });
            }
        }
        by_name
    }

    /// The functions that a call in `from` may be of, out of the ones `called`
    /// there: `path` as written, or for a method the type of its `receiver`,
    /// when the source states it.
    ///
    /// The graph links a call whose receiver it cannot type to every function
    /// of that name. Often the source does say which one it is.
    fn callees(
        &self,
        from: &Function<'a>,
        called: &Called<'a, '_>,
        name: &str,
        path: Option<&str>,
        receiver: Option<&str>,
    ) -> Vec<(&'a str, Basis)> {
        let own_type = owner_name(from.name);
        let named: Vec<&Candidate<'a, '_>> = called
            .get(name)
            .into_iter()
            .flatten()
            .filter(|it| path.map_or(it.is_method, |path| !it.is_method || path.contains("::")))
            .collect();
        let is_stated = |target: &Function<'_>| match (path, receiver) {
            (Some(path), _) if path.contains("::") => is_path_of(path, target.name, &own_type),
            // A bare name is a function of the module around the caller.
            (Some(_), _) => {
                target.path == from.path
                    && target
                        .name
                        .strip_suffix(name)
                        .is_some_and(|module| from.name.starts_with(module))
            }
            (None, Some(receiver)) => owner_name(target.name) == receiver,
            (None, None) => false,
        };
        let stated: Vec<_> = named
            .iter()
            .copied()
            .filter(|it| is_stated(it.function))
            .collect();
        let with = |basis: Basis| {
            move |it: &Candidate<'a, '_>| {
                let basis = if it.is_resolved() {
                    Basis::Resolved
                } else {
                    basis
                };
                (it.edge.0, basis)
            }
        };
        if let [only] = stated.as_slice() {
            return vec![with(Basis::Stated)(only)];
        }
        let several = if stated.is_empty() { named } else { stated };
        several
            .into_iter()
            .filter(|it| self.follows_guesses || it.is_resolved())
            .map(with(Basis::Ambiguous))
            .collect()
    }
}

/// Why a call is taken to be one of a function. Less is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Basis {
    /// The graph resolved it.
    Resolved,
    /// The graph has several candidates, and the source states the type or the
    /// module of one of them.
    Stated,
    /// One of several candidates.
    Ambiguous,
}

impl Basis {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Stated => "stated",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// Whether the signature of `body` returns a guard of a lock.
fn gives_guard(body: &str) -> bool {
    body.split('{')
        .next()
        .and_then(|signature| signature.rsplit_once("->"))
        .is_some_and(|(_, returned)| {
            returned.contains("MutexGuard")
                || (returned.contains("RwLock") && returned.contains("Guard"))
        })
}

/// The names one body can use.
struct BodyNames<'w, 'a, 'g> {
    world: &'w World<'a, 'g>,
    function: &'w Function<'a>,
    called: &'w Called<'a, 'w>,
    file: FileKey<'a>,
}

impl<'a> BodyNames<'_, 'a, '_> {
    fn callees(
        &self,
        name: &str,
        path: Option<&str>,
        receiver: Option<&str>,
    ) -> Vec<(&'a str, Basis)> {
        self.world
            .callees(self.function, self.called, name, path, receiver)
    }
}

impl<'a> Names<'a> for BodyNames<'_, 'a, '_> {
    fn field(&self, owner: &Ty<'a>, field: &str) -> Option<Declared> {
        let world = self.world;
        let (repo, _) = self.file;
        let ty = world.types.field(owner, field, repo)?;
        let (kind, _) = ty.lock()?;
        let declared = world.types.declared(owner, repo)?;
        let owner = world
            .structs
            .get(&(repo, owner.name.as_str()))?
            .iter()
            .find(|known| known.path == declared.path)?;
        let fact = owner.lock(format!("{}.{field}", owner.name), kind, "field");
        Some(Declared {
            number: world.locks.borrow_mut().number(fact, kind),
            is_async: ty.is_async_lock(),
        })
    }

    fn global(&self, path: &str) -> Option<Declared> {
        let world = self.world;
        let (repo, file) = self.file;
        let named = world.statics.get(&(repo, last_name(path)))?;
        let mut inner = path;
        while let Some((_, rest)) = inner
            .split_once("::")
            .filter(|(head, _)| matches!(*head, "crate" | "self" | "super"))
        {
            inner = rest;
        }
        let is_named = |known: &&Declaration<'a>| {
            known
                .name
                .strip_suffix(inner)
                .is_some_and(|head| head.is_empty() || head.ends_with("::"))
        };
        let here: Vec<_> = named.iter().filter(|known| known.path == file).collect();
        let full: Vec<_> = named.iter().filter(is_named).collect();
        let found = match (path.contains("::"), here.as_slice(), full.as_slice()) {
            (false, [only], _) | (_, _, [only]) => *only,
            _ => return None,
        };
        let tree = world.types.parse(found.body)?;
        let root = tree.root_node();
        let mut cursor = root.walk();
        let ty = root
            .named_children(&mut cursor)
            .find(|node| node.kind() == "static_item")?
            .child_by_field_name("type")?;
        let ty = world.types.read(ty, found.body, (repo, found.path));
        let (kind, _) = ty.lock()?;
        let fact = found.lock(found.name.to_owned(), kind, "static");
        Some(Declared {
            number: world.locks.borrow_mut().number(fact, kind),
            is_async: ty.is_async_lock(),
        })
    }

    fn returned(&self, name: &str) -> Option<Declared> {
        let world = self.world;
        let callees = self.callees(name, Some(name), None);
        let [(id, _)] = callees.as_slice() else {
            return None;
        };
        let (id, function) = world.functions.get_key_value(id)?;
        let file = world.file_of(id, function);
        let ty = world
            .types
            .returned(id, function.name, function.body?, file)?;
        let (kind, _) = ty.lock()?;
        let fact = LockFact {
            name: format!("{}()", function.name),
            kind: kind_name(kind),
            declared_as: "function",
            record_id: (*id).to_owned(),
            repo_relative_path: function.path.to_owned(),
            span: function.span,
        };
        Some(Declared {
            number: world.locks.borrow_mut().number(fact, kind),
            is_async: ty.is_async_lock(),
        })
    }

    fn callee(&self, name: &str, path: Option<&str>, receiver: Option<&str>) -> Option<bool> {
        let callees = self.callees(name, path, receiver);
        let body = |id: &str| self.world.functions.get(id).and_then(|f| f.body);
        (!callees.is_empty()).then(|| {
            callees
                .iter()
                .any(|(id, _)| body(id).is_some_and(gives_guard))
        })
    }
}

// ── one function ────────────────────────────────────────────────────────────

/// A function whose body was read.
struct Read<'a> {
    locking: Locking,
    /// Names of the parameters, `self` not counted.
    parameters: Vec<String>,
    has_self: bool,
    is_async: bool,
    gives_guard: bool,
    /// The functions each call may be of.
    targets: Vec<Vec<(&'a str, Basis)>>,
    /// Per call, whether its callee is one of several unknown ones.
    unproven: Vec<bool>,
}

/// Whether the function called by `path` can be the one called `name`.
fn is_path_of(path: &str, name: &str, owner: &str) -> bool {
    let path = path
        .strip_prefix("Self::")
        .map_or_else(|| path.to_owned(), |rest| format!("{owner}::{rest}"));
    let mut inner = path.as_str();
    while let Some((_, rest)) = inner
        .split_once("::")
        .filter(|(head, _)| matches!(*head, "crate" | "self" | "super"))
    {
        inner = rest;
    }
    // `Store<'_>::save` and `impl Store::save` name one owner.
    let ends_with_owner = inner
        .rsplit_once("::")
        .is_some_and(|(head, last)| last_name(head) == owner_name(name) && last == last_name(name));
    ends_with_owner
        || name
            .strip_suffix(inner)
            .is_some_and(|head| head.is_empty() || head.ends_with("::"))
}

impl<'a> World<'a, '_> {
    /// Reads the body of `id`, or `None` when it does not parse.
    fn read(&self, id: &'a str, if_let_ends_before_else: bool) -> Option<Read<'a>> {
        let function = self.functions.get(id)?;
        let stored = function.body?;
        let (source, tree) = with_macros_as_calls(&spaced(stored), |body| self.types.parse(body))?;
        let edges = self.outbound.get(id).map_or(&[][..], Vec::as_slice);
        let returned = |callee: &str| {
            returned_by_callee(callee, edges, &self.functions, self.index, &self.types)
        };
        let file = self.file_of(id, function);
        let mut body = Body::new(&tree, &source, file, function.name, &self.types, &returned)?;
        body.guarded = Some(lock_behind);
        let called = self.called(id);
        let names = BodyNames {
            world: self,
            function,
            called: &called,
            file,
        };
        let locking = Walker::read(&body, &names, if_let_ends_before_else);
        let item = function_node(&tree)?;
        let mut cursor = item.walk();
        let header = item
            .children(&mut cursor)
            .find(|child| child.kind() == "function_modifiers");
        let has_self = item.child_by_field_name("parameters").is_some_and(|list| {
            let mut cursor = list.walk();
            list.named_children(&mut cursor)
                .any(|parameter| parameter.kind() == "self_parameter")
        });
        let mut read = Read {
            locking,
            parameters: parameters(item)
                .iter()
                .map(|(name, _)| text(*name, &source).trim_start_matches("mut ").to_owned())
                .collect(),
            has_self,
            is_async: header.is_some_and(|header| text(header, &source).contains("async")),
            gives_guard: gives_guard(stored),
            targets: Vec::new(),
            unproven: Vec::new(),
        };
        for call in &read.locking.calls {
            let (targets, unproven) = self.targets(function, &called, call, &read.locking.calls);
            read.targets.push(targets);
            read.unproven.push(unproven);
        }
        Some(read)
    }

    /// The functions that `call` may be of, or `true` when that is open. The
    /// graph keeps one edge per callee, not per call, so calls of one name that
    /// are written differently need a path or a receiver type that tells them
    /// apart.
    fn targets(
        &self,
        from: &Function<'a>,
        called: &Called<'a, '_>,
        call: &Call,
        calls: &[Call],
    ) -> (Vec<(&'a str, Basis)>, bool) {
        let path = call.path.as_deref();
        let receiver = call.receiver_type.as_deref();
        let targets = self.callees(from, called, &call.name, path, receiver);
        let is_stated = path.map_or_else(
            || {
                targets.iter().all(|(id, _)| {
                    self.functions
                        .get(id)
                        .is_some_and(|target| Some(owner_name(target.name).as_str()) == receiver)
                })
            },
            |path| path.contains("::"),
        );
        let is_told_apart = calls.iter().any(|other| {
            other.name == call.name
                && other.path.is_none() == path.is_none()
                && other.spelling != call.spelling
        });
        if is_told_apart && !is_stated {
            return (Vec::new(), true);
        }
        (targets, false)
    }
}

// ── over the call graph ─────────────────────────────────────────────────────

/// A chain of functions. Less is better: resolved, then shorter, then first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Chain<'a> {
    basis: Basis,
    hop: usize,
    functions: Vec<&'a str>,
}

impl<'a> Chain<'a> {
    fn of(function: &'a str) -> Self {
        Self {
            basis: Basis::Resolved,
            hop: 0,
            functions: vec![function],
        }
    }

    /// This chain and then `next`.
    fn and(&self, next: &Self) -> Self {
        Self {
            basis: self.basis.max(next.basis),
            hop: self.hop + next.hop + 1,
            functions: [self.functions.as_slice(), &next.functions].concat(),
        }
    }

    fn at_best(mut self, basis: Basis) -> Self {
        self.basis = self.basis.max(basis);
        self
    }
}

type Held = (LockRef, Mode);

/// What one unit of a function does on the thread that runs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Unit<'a> {
    /// Locks taken, with the way to the function that takes each.
    takes: BTreeMap<Held, Chain<'a>>,
    /// Closure parameters called: each once with nothing, and once with every
    /// lock held at that time, with the way from the holder to the call.
    calls: BTreeMap<(usize, Option<Held>), Chain<'a>>,
}

/// What one function does, as its callers see it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Summary<'a> {
    units: Vec<Unit<'a>>,
    /// Orders of two locks, with the way between them and the function that
    /// passes the locks in, if one does.
    orders: BTreeMap<(Held, Held), (Chain<'a>, Option<&'a str>)>,
}

/// Keeps the least value for `key`.
fn keep_least<K: Ord, V: Ord>(map: &mut BTreeMap<K, V>, key: K, value: V) {
    match map.entry(key) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(value);
        }
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            if value < *entry.get() {
                entry.insert(value);
            }
        }
    }
}

/// Longest path of fields kept as a place, so that a function that calls
/// itself on a part of its argument comes to an end.
const MAX_PLACE_PARTS: usize = 5;

/// `lock` of the function `target`, as the one that makes `call` sees it.
fn seen_by_caller(lock: &LockRef, target: &Read<'_>, call: &Call) -> Option<LockRef> {
    // `Store::save(&store)` passes `self` first.
    let shift = usize::from(target.has_self && call.path.is_some());
    let argument = |parameter: usize| call.arguments.get(parameter + shift);
    if let Lock::Parameter(parameter) = lock.lock {
        return argument(parameter)?.lock.clone();
    }
    let place = lock.place.as_deref().and_then(|place| {
        if place == EVERYWHERE {
            return Some(place.to_owned());
        }
        let (root, rest) = place.split_once('.').unwrap_or((place, ""));
        let base = if root == "self" {
            if shift == 1 {
                call.arguments.first()?.place.clone()?
            } else {
                call.receiver_place.clone()?
            }
        } else {
            let parameter = target.parameters.iter().position(|name| name == root)?;
            argument(parameter)?.place.clone()?
        };
        let place = if rest.is_empty() {
            base
        } else {
            format!("{base}.{rest}")
        };
        (place.split('.').count() <= MAX_PLACE_PARTS).then_some(place)
    });
    Some(LockRef {
        lock: lock.lock,
        place,
    })
}

struct Flow<'a, 'w> {
    read: &'w BTreeMap<&'a str, Read<'a>>,
    /// The lock whose guard a function returns.
    guards: BTreeMap<&'a str, Held>,
    max_depth: usize,
    depth_capped: bool,
}

impl<'a> Flow<'a, '_> {
    /// Finds which lock each function that returns a guard returns it of.
    /// One that takes several does not say which it is.
    fn find_guards(&mut self) {
        let givers: Vec<&'a str> = self
            .read
            .iter()
            .filter(|(_, read)| read.gives_guard)
            .map(|(id, _)| *id)
            .collect();
        // A giver through a giver takes another round.
        for _ in 0..=self.max_depth {
            let mut found: BTreeMap<&'a str, Held> = BTreeMap::new();
            for id in &givers {
                let Some(read) = self.read.get(id) else {
                    continue;
                };
                let locks: BTreeSet<Option<Held>> = (0..read.locking.guards.len())
                    .map(|guard| self.held(read, guard))
                    .collect();
                if let [Some(only)] = locks.into_iter().collect::<Vec<_>>().as_slice() {
                    found.insert(id, only.clone());
                }
            }
            if found == self.guards {
                break;
            }
            self.guards = found;
        }
    }

    /// The lock of the guard numbered `guard`.
    fn held(&self, read: &Read<'a>, guard: usize) -> Option<Held> {
        let guard = read.locking.guards.get(guard)?;
        match &guard.source {
            Source::Lock(lock) => Some((lock.clone(), guard.mode)),
            Source::Call(call) => {
                let [(target, _)] = read.targets.get(*call)?.as_slice() else {
                    return None;
                };
                let call = read.locking.calls.get(*call)?;
                let callee = self.read.get(target)?;
                // Without `.await` there is a future, and no guard yet.
                if callee.is_async && !call.is_awaited {
                    return None;
                }
                let (lock, mode) = self.guards.get(target)?;
                let lock = seen_by_caller(lock, callee, call)?;
                Some((lock, *mode))
            }
        }
    }

    fn within_depth(&mut self, chain: Chain<'a>) -> Option<Chain<'a>> {
        let fits = chain.hop <= self.max_depth;
        self.depth_capped |= !fits;
        fits.then_some(chain)
    }

    /// One application of the rule to `id`, over the summaries so far.
    fn summarize(
        &mut self,
        id: &'a str,
        summaries: &BTreeMap<&'a str, Summary<'a>>,
    ) -> Summary<'a> {
        let mut out = summaries.get(id).cloned().unwrap_or_default();
        let all_read = self.read;
        let Some(read) = all_read.get(id) else {
            return out;
        };
        out.units
            .resize_with(read.locking.unit_count, Unit::default);
        for step in &read.locking.steps {
            let held: Vec<Held> = step
                .held
                .iter()
                .filter_map(|guard| self.held(read, *guard))
                .collect();
            match step.event {
                Event::Take(guard) => {
                    let waits = read.locking.guards.get(guard).is_some_and(|g| g.waits);
                    if let (true, Some(taken)) = (waits, self.held(read, guard)) {
                        self.record_take(&mut out, step.unit, &held, taken, &Chain::of(id));
                    }
                }
                Event::Parameter(parameter) => {
                    let calls = &mut out.units[step.unit].calls;
                    keep_least(calls, (parameter, None), Chain::of(id));
                    for lock in held {
                        keep_least(calls, (parameter, Some(lock)), Chain::of(id));
                    }
                }
                Event::Call(number) => {
                    let (Some(call), Some(targets)) =
                        (read.locking.calls.get(number), read.targets.get(number))
                    else {
                        continue;
                    };
                    for (target, basis) in targets {
                        let Some(callee) = all_read.get(target) else {
                            continue;
                        };
                        // Without `.await` the call only makes a future.
                        if callee.is_async && !call.is_awaited {
                            continue;
                        }
                        let Some(summary) = summaries.get(target) else {
                            continue;
                        };
                        let here = Chain::of(id).at_best(*basis);
                        let site = Site {
                            unit: step.unit,
                            held: &held,
                            here,
                            call,
                            callee,
                        };
                        self.enter(&mut out, &site, summary);
                    }
                }
            }
        }
        out
    }

    fn record_take(
        &mut self,
        out: &mut Summary<'a>,
        unit: usize,
        held: &[Held],
        taken: Held,
        chain: &Chain<'a>,
    ) {
        let Some(chain) = self.within_depth(chain.clone()) else {
            return;
        };
        for first in held {
            let order = (first.clone(), taken.clone());
            keep_least(&mut out.orders, order, (chain.clone(), None));
        }
        keep_least(&mut out.units[unit].takes, taken, chain);
    }

    /// Adds what the function called at `site` does.
    fn enter(&mut self, out: &mut Summary<'a>, site: &Site<'_, 'a>, summary: &Summary<'a>) {
        let seen = |(lock, mode): &Held| {
            seen_by_caller(lock, site.callee, site.call).map(|lock| (lock, *mode))
        };
        let Some(body) = summary.units.first() else {
            return;
        };
        for (taken, chain) in &body.takes {
            if let Some(taken) = seen(taken) {
                let chain = site.here.and(chain);
                self.record_take(out, site.unit, site.held, taken, &chain);
            }
        }
        let shift = usize::from(site.callee.has_self && site.call.path.is_some());
        for ((parameter, holding), chain) in &body.calls {
            let Some(argument) = site.call.arguments.get(parameter + shift) else {
                continue;
            };
            // Held in the callee; a lock it does not name here is dropped.
            let below = match holding {
                None => None,
                Some(holding) => match seen(holding) {
                    Some(holding) => Some(holding),
                    None => continue,
                },
            };
            self.run_closure(out, site, argument, below.as_ref(), chain);
        }
        for ((first, then), (chain, named_by)) in &summary.orders {
            let is_open = |(lock, _): &Held| matches!(lock.lock, Lock::Parameter(_));
            if named_by.is_some() || !(is_open(first) || is_open(then)) {
                continue;
            }
            if let (Some(first), Some(then)) = (seen(first), seen(then)) {
                let is_named = !(is_open(&first) || is_open(&then));
                let chain = chain.clone().at_best(site.here.basis);
                let named_by = is_named.then(|| site.here.functions[0]);
                keep_least(&mut out.orders, (first, then), (chain, named_by));
            }
        }
    }

    /// The callee of `site` calls the closure it gets as `argument`, holding
    /// `below` or, for `None`, with nothing said about what it holds.
    fn run_closure(
        &mut self,
        out: &mut Summary<'a>,
        site: &Site<'_, 'a>,
        argument: &Argument,
        below: Option<&Held>,
        chain: &Chain<'a>,
    ) {
        // From the holder: this function, or the one below that holds `below`.
        let from_holder = if below.is_some() {
            chain.clone().at_best(site.here.basis)
        } else {
            site.here.and(chain)
        };
        if let Some(unit) = argument.closure {
            let Some(closure) = out.units.get(unit).cloned() else {
                return;
            };
            for (taken, inner) in closure.takes {
                let chain = from_holder.and(&inner);
                if let Some(below) = below {
                    if let Some(chain) = self.within_depth(chain) {
                        let order = (below.clone(), taken);
                        keep_least(&mut out.orders, order, (chain, None));
                    }
                } else {
                    self.record_take(out, site.unit, site.held, taken, &chain);
                }
            }
        }
        if let Some(parameter) = argument.parameter
            && let Some(chain) = self.within_depth(from_holder)
        {
            let calls = &mut out.units[site.unit].calls;
            if below.is_none() {
                for lock in site.held {
                    keep_least(calls, (parameter, Some(lock.clone())), chain.clone());
                }
            }
            keep_least(calls, (parameter, below.cloned()), chain);
        }
    }

    /// Applies the rule until nothing changes.
    fn run(&mut self) -> BTreeMap<&'a str, Summary<'a>> {
        let mut callers: BTreeMap<&str, BTreeSet<&'a str>> = BTreeMap::new();
        for (id, read) in self.read {
            for (target, _) in read.targets.iter().flatten() {
                callers.entry(target).or_default().insert(id);
            }
        }
        let mut summaries: BTreeMap<&'a str, Summary<'a>> = BTreeMap::new();
        let mut pending: BTreeSet<&'a str> = self.read.keys().copied().collect();
        while !pending.is_empty() {
            let mut changed: Vec<(&'a str, Summary<'a>)> = Vec::new();
            for id in &pending {
                let next = self.summarize(id, &summaries);
                if summaries.get(id) != Some(&next) {
                    changed.push((id, next));
                }
            }
            pending = changed
                .iter()
                .flat_map(|(id, _)| callers.get(id).into_iter().flatten().chain([id]))
                .copied()
                .collect();
            summaries.extend(changed);
        }
        summaries
    }
}

/// One call being followed.
struct Site<'s, 'a> {
    unit: usize,
    held: &'s [Held],
    here: Chain<'a>,
    call: &'s Call,
    callee: &'s Read<'a>,
}

// ── the answer ──────────────────────────────────────────────────────────────

/// One order of two declared locks, over all functions that make it.
struct Found<'a> {
    chain: Chain<'a>,
    named_by: Option<&'a str>,
    modes: (Mode, Mode),
    holders: BTreeSet<&'a str>,
}

/// The locks that orders lead to from `start`.
fn reachable(start: usize, next: &BTreeMap<usize, BTreeSet<usize>>) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![start];
    while let Some(lock) = pending.pop() {
        for to in next.get(&lock).into_iter().flatten() {
            if seen.insert(*to) {
                pending.push(*to);
            }
        }
    }
    seen
}

/// The one lock `handle` names.
fn find_lock(facts: &[(LockFact, LockKind)], handle: &str) -> Result<usize, LockOrderError> {
    let ends_with = |name: &str| {
        name.strip_suffix(handle)
            .is_some_and(|head| head.is_empty() || head.ends_with("::") || head.ends_with('.'))
    };
    let pick = |matches: &dyn Fn(&LockFact) -> bool| -> Vec<usize> {
        (0..facts.len())
            .filter(|at| matches(&facts[*at].0))
            .collect()
    };
    let mut found = pick(&|fact| fact.record_id == handle || fact.name == handle);
    if found.is_empty() {
        found = pick(&|fact| ends_with(&fact.name));
    }
    let names = |of: &[usize]| {
        let mut names: Vec<String> = of.iter().map(|at| facts[*at].0.name.clone()).collect();
        names.sort();
        names
    };
    match found.as_slice() {
        [only] => Ok(*only),
        [] => Err(LockOrderError::LockNotFound {
            handle: handle.to_owned(),
            known: names(&(0..facts.len()).collect::<Vec<_>>()),
        }),
        several => Err(LockOrderError::AmbiguousLock {
            handle: handle.to_owned(),
            candidates: names(several),
        }),
    }
}

/// Reads the functions that may take a lock, themselves or below, and the ones
/// that they pass a closure to. `None` stands for a body that does not parse.
/// The rest is left unread: it takes no part in any order.
fn read_what_matters<'a>(
    world: &World<'a, '_>,
    if_let_ends_before_else: bool,
) -> BTreeMap<&'a str, Option<Read<'a>>> {
    let mut callers: BTreeMap<&str, Vec<&'a str>> = BTreeMap::new();
    for (caller, edges) in &world.outbound {
        for (target, ..) in edges {
            callers.entry(target).or_default().push(caller);
        }
    }
    let mut read: BTreeMap<&'a str, Option<Read<'a>>> = BTreeMap::new();
    let mut matters: BTreeSet<&'a str> = world
        .functions
        .iter()
        .filter(|(_, function)| function.body.is_some_and(may_lock))
        .map(|(id, _)| *id)
        .collect();
    let mut pending: Vec<&'a str> = matters.iter().copied().collect();
    while let Some(id) = pending.pop() {
        read.entry(id)
            .or_insert_with(|| world.read(id, if_let_ends_before_else));
        // An edge may be one of many guesses, so the caller has to agree.
        for caller in callers.get(id).into_iter().flatten() {
            if matters.contains(caller) || !world.functions.contains_key(caller) {
                continue;
            }
            let calls_it = read
                .entry(caller)
                .or_insert_with(|| world.read(caller, if_let_ends_before_else))
                .as_ref()
                .is_some_and(|body| body.targets.iter().flatten().any(|(to, _)| *to == id));
            if calls_it {
                matters.insert(caller);
                pending.push(caller);
            }
        }
    }
    read.retain(|id, _| matters.contains(id));
    let mut pending: Vec<&'a str> = matters.into_iter().collect();
    while let Some(id) = pending.pop() {
        let Some(Some(body)) = read.get(id) else {
            continue;
        };
        let given_closures: Vec<&'a str> = body
            .locking
            .calls
            .iter()
            .zip(&body.targets)
            .filter(|(call, _)| {
                call.arguments
                    .iter()
                    .any(|argument| argument.closure.or(argument.parameter).is_some())
            })
            .flat_map(|(_, targets)| targets)
            .map(|(target, _)| *target)
            .filter(|target| !read.contains_key(target))
            .collect();
        for target in given_closures {
            read.insert(target, world.read(target, if_let_ends_before_else));
            pending.push(target);
        }
    }
    read
}

/// Lists the orders in which Rust code takes two locks.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`LockOrderError`] for each typed absence.
pub fn lock_order(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &LockOrderOptions<'_>,
) -> Result<LockOrderReport, LockOrderError> {
    let graph = ReachGraph::new(records, index);
    let functions: BTreeMap<&str, Function<'_>> = graph
        .nodes
        .iter()
        .filter(|(id, _)| {
            options
                .repo
                .is_none_or(|repo| index.owner_of(id) == Some(repo))
        })
        .filter_map(|(id, record)| Function::read(record).map(|function| (*id, function)))
        .collect();
    // No parser means the grammar cannot load; then no body is readable.
    let (false, Some(parser)) = (functions.is_empty(), rust_parser()) else {
        return Err(LockOrderError::NoRustFunctions);
    };
    if let Some(prefix) = options.under
        && !functions
            .values()
            .any(|function| path_is_under_prefix(function.path, prefix))
    {
        return Err(LockOrderError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }
    let outbound = graph.outbound(records, true);
    let imports = read_imports(records, &graph, index);
    let world = World {
        index,
        follows_guesses: options.include_ambiguous,
        methods: functions
            .keys()
            .filter(|id| {
                matches!(
                    graph.nodes.get(*id),
                    Some(GraphRecord::Node { symbol_kind: Some(kind), .. }) if kind == "method"
                )
            })
            .copied()
            .collect(),
        functions,
        outbound,
        types: TypeReader::new(&imports, read_type_decls(&graph, index), parser),
        structs: declarations(&graph, index, "struct"),
        statics: declarations(&graph, index, "static"),
        locks: RefCell::new(LockTable::default()),
    };

    let mut coverage = LockOrderCoverage::default();
    let mut read: BTreeMap<&str, Read<'_>> = BTreeMap::new();
    for (id, body) in read_what_matters(&world, !options.if_let_holds_in_else) {
        let function = world.functions.get(id);
        let counts = options.include_tests || function.is_some_and(|function| !function.is_test);
        let Some(body) = body else {
            let may = function.and_then(|f| f.body).is_some_and(may_lock);
            coverage.unreadable_function_count += usize::from(counts && may);
            continue;
        };
        if counts {
            count(&body, &mut coverage);
        }
        read.insert(id, body);
    }
    let mut flow = Flow {
        read: &read,
        guards: BTreeMap::new(),
        max_depth: options.max_depth,
        depth_capped: false,
    };
    flow.find_guards();
    let summaries = flow.run();
    coverage.depth_capped = flow.depth_capped;
    let facts = std::mem::take(&mut *world.locks.borrow_mut()).facts;
    answer(&world, &facts, &summaries, coverage, options)
}

/// Adds what one body leaves open.
fn count(read: &Read<'_>, coverage: &mut LockOrderCoverage) {
    let locking = &read.locking;
    coverage.unnamed_acquisition_count += locking.unnamed;
    coverage.unread_macro_count += locking.unread_macros;
    coverage.named_acquisition_count += locking
        .guards
        .iter()
        .filter(|guard| matches!(guard.source, Source::Lock(_)))
        .count();
    coverage.unproven_call_count += locking
        .steps
        .iter()
        .filter(|step| !step.held.is_empty())
        .filter(|step| matches!(step.event, Event::Call(call) if read.unproven[call]))
        .count();
}

/// The orders between declared locks, those of test code left out unless
/// asked for.
fn collect_orders<'a>(
    world: &World<'a, '_>,
    facts: &[(LockFact, LockKind)],
    summaries: &BTreeMap<&'a str, Summary<'a>>,
    include_tests: bool,
) -> (BTreeMap<(usize, usize, bool), Found<'a>>, usize) {
    let is_test = |id: &&str| {
        world
            .functions
            .get(*id)
            .is_some_and(|function| function.is_test)
    };
    let mut found: BTreeMap<(usize, usize, bool), Found<'a>> = BTreeMap::new();
    let mut in_tests: BTreeSet<(usize, usize, bool)> = BTreeSet::new();
    for summary in summaries.values() {
        for (((first, first_mode), (then, then_mode)), (chain, named_by)) in &summary.orders {
            let (Lock::Declared(from), Lock::Declared(to)) = (first.lock, then.lock) else {
                continue;
            };
            // The thread that holds a reentrant lock takes it again freely.
            if from == to && facts[from].1 == LockKind::Reentrant {
                continue;
            }
            let is_same = from == to && first.place.is_some() && first.place == then.place;
            let key = (from, to, is_same);
            if !include_tests && chain.functions.iter().chain(named_by).any(is_test) {
                in_tests.insert(key);
                continue;
            }
            let modes = (*first_mode, *then_mode);
            let holder = chain.functions[0];
            let entry = found.entry(key).or_insert_with(|| Found {
                chain: chain.clone(),
                named_by: *named_by,
                modes,
                holders: BTreeSet::new(),
            });
            entry.holders.insert(holder);
            if (chain, named_by, modes) < (&entry.chain, &entry.named_by, entry.modes) {
                entry.chain = chain.clone();
                entry.named_by = *named_by;
                entry.modes = modes;
            }
        }
    }
    let only_in_tests = in_tests
        .iter()
        .filter(|key| !found.contains_key(*key))
        .count();
    (found, only_in_tests)
}

fn answer<'a>(
    world: &World<'a, '_>,
    facts: &[(LockFact, LockKind)],
    summaries: &BTreeMap<&'a str, Summary<'a>>,
    mut coverage: LockOrderCoverage,
    options: &LockOrderOptions<'_>,
) -> Result<LockOrderReport, LockOrderError> {
    let (orders, in_tests) = collect_orders(world, facts, summaries, options.include_tests);
    coverage.test_order_count = in_tests;
    coverage.lock_count = facts.len();
    if facts.is_empty() {
        return Err(LockOrderError::NoLocks { coverage });
    }
    let wanted = options
        .lock
        .map(|lock| find_lock(facts, lock))
        .transpose()?;
    let mut next: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for (first, then, _) in orders.keys().filter(|(first, then, _)| first != then) {
        next.entry(*first).or_default().insert(*then);
    }
    let reach: BTreeMap<usize, BTreeSet<usize>> = next
        .keys()
        .map(|lock| (*lock, reachable(*lock, &next)))
        .collect();
    let leads = |from: usize, to: usize| reach.get(&from).is_some_and(|locks| locks.contains(&to));

    let step = |id: &&str| {
        let function = world.functions.get(*id);
        LockStep {
            record_id: (*id).to_owned(),
            symbol_name: function.map_or_else(String::new, |f| f.name.to_owned()),
            repo_relative_path: function.map_or_else(String::new, |f| f.path.to_owned()),
            span: function.and_then(|f| f.span),
        }
    };
    let mut rows: Vec<(LockVerdict, LockOrderRow)> = Vec::new();
    for ((first, then, is_same), found) in &orders {
        let verdict = if first == then {
            if *is_same {
                LockVerdict::Relock
            } else {
                LockVerdict::SameDeclaration
            }
        } else if leads(*then, *first) {
            LockVerdict::Cycle
        } else {
            LockVerdict::Consistent
        };
        let is_under = options.under.is_none_or(|prefix| {
            found.holders.iter().any(|id| {
                world
                    .functions
                    .get(id)
                    .is_some_and(|function| path_is_under_prefix(function.path, prefix))
            })
        });
        if !is_under
            || wanted.is_some_and(|lock| lock != *first && lock != *then)
            || !(options.verdicts.is_empty() || options.verdicts.contains(&verdict))
        {
            continue;
        }
        let row = LockOrderRow {
            verdict: verdict.as_str(),
            first: facts[*first].0.clone(),
            first_mode: found.modes.0.as_str(),
            then: facts[*then].0.clone(),
            then_mode: found.modes.1.as_str(),
            hop: found.chain.hop,
            path_resolution: found.chain.basis.as_str(),
            witness: found.chain.functions.iter().map(step).collect(),
            named_by: found.named_by.as_ref().map(step),
            function_count: found.holders.len(),
            site_span_absent_reason: "stored_body_has_no_line_numbers",
            repository_id: world
                .index
                .owner_of(found.chain.functions[0])
                .map(str::to_owned),
        };
        rows.push((verdict, row));
    }
    if rows.is_empty() {
        return Err(LockOrderError::NoLockOrders { coverage });
    }
    rows.sort_by(|(a_verdict, a), (b_verdict, b)| {
        (a_verdict, row_key(a)).cmp(&(b_verdict, row_key(b)))
    });
    let mut verdict_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (verdict, _) in &rows {
        *verdict_counts.entry(verdict.as_str()).or_default() += 1;
    }
    let cycles: BTreeSet<Vec<(&str, &str)>> = reach
        .keys()
        .filter(|lock| leads(**lock, **lock))
        .map(|lock| {
            let mut members: Vec<(&str, &str)> = reach
                .keys()
                .filter(|other| leads(*lock, **other) && leads(**other, *lock))
                .map(|other| {
                    (
                        facts[*other].0.name.as_str(),
                        facts[*other].0.record_id.as_str(),
                    )
                })
                .collect();
            members.sort_unstable();
            members
        })
        .collect();
    let total_row_count = rows.len();
    rows.truncate(options.limit);
    Ok(LockOrderReport {
        order: ORDER,
        verdict_counts,
        cycles: cycles
            .into_iter()
            .map(|members| LockCycle {
                locks: members.iter().map(|(name, _)| (*name).to_owned()).collect(),
                record_ids: members.iter().map(|(_, id)| (*id).to_owned()).collect(),
            })
            .collect(),
        total_row_count,
        coverage,
        traversal: if options.include_ambiguous {
            "outbound CALLS, resolved and ambiguous"
        } else {
            "outbound CALLS, resolved or told apart by the source"
        },
        if_let_edition: if options.if_let_holds_in_else {
            "2021"
        } else {
            "2024"
        },
        max_depth: options.max_depth,
        limit: options.limit,
        truncated: total_row_count > rows.len(),
        rows: rows.into_iter().map(|(_, row)| row).collect(),
        corpus_mode: "head_anchored",
        disclaimer: LOCK_ORDER_DISCLAIMER,
    })
}

fn row_key(row: &LockOrderRow) -> (&str, &str, &str, &str) {
    (
        &row.first.name,
        &row.then.name,
        &row.first.record_id,
        &row.then.record_id,
    )
}
