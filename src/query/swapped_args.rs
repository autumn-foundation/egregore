//! `eg query swapped-args`: calls that hand two arguments of one type over in
//! the wrong order.
//!
//! `copy(dst, src)` for `fn copy(src: &Path, dst: &Path)` compiles. The type
//! checker has nothing to say, and the names say it all: each argument is named
//! like the *other* parameter. This lane compares the names at each call of a
//! Rust function that the graph proves, for every two parameters of the same
//! type ("Detecting argument selection defects", Rice et al., OOPSLA 2017).
//!
//! With `callee`, the lane lists every call of one function with a verdict:
//! what to check after two of its parameters changed places, which breaks no
//! build.
//!
//! [`names`] compares names, [`calls`] reads a body, and this module decides
//! which call belongs to which function.
//!
//! Order is byte-stable; see [`SwappedArgsReport::order`].

mod calls;
mod names;

use std::cell::RefCell;
use std::collections::BTreeMap;

use tree_sitter::Tree;

use self::calls::{BodyCalls, Signature, WrittenCall, readable};
pub use self::names::SwapStrength;
use self::names::{PairVerdict, judge_pair, reverses_by_name};
use super::async_blocking::regions::last_name;
use super::effects::{Function, declares_type, may_be_shadowed};
use super::hash_order::types::owner_name;
use super::near_clones::rust_parser;
use super::panic_reach::ReachGraph;
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, SourceSpan};
use crate::languages::rust_parse::parse_rust;

/// Default `--limit` for `eg query swapped-args`.
pub const SWAPPED_ARGS_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query swapped-args`.
pub const SWAPPED_ARGS_MAX_LIMIT: usize = 5000;

/// The lane's standing disclaimer, carried on every answer.
pub const SWAPPED_ARGS_DISCLAIMER: &str = "Leads, not proof: a row says that two arguments are \
     named like each other's parameter, not that the call is wrong; some calls swap on purpose. A \
     missing row proves nothing: arguments without a telling name, parameters whose types differ, \
     calls the graph cannot bind to one function and languages other than Rust are outside this \
     lane.";

const ORDER: &str = "verdict (swapped, unclear, in_order), unexplained first, strength (exact, \
     partial, letters), repo_relative_path asc, function start asc, symbol_name asc, record_id \
     asc, call_ordinal asc";

/// Options for [`swapped_args`].
#[derive(Debug, Clone, Copy)]
pub struct SwappedArgsOptions<'a> {
    /// List every call of this function, with its verdict, instead of the
    /// swapped calls of all functions: a record ID, a qualified name, or the
    /// end of one.
    pub callee: Option<&'a str>,
    /// Restrict functions to one repository record ID.
    pub repo: Option<&'a str>,
    /// Read only calls in functions under this repo-relative path prefix.
    pub under: Option<&'a str>,
    /// Report swaps that the code itself explains as well.
    pub include_explained: bool,
    /// Read calls that the graph links to several candidates as well, when all
    /// candidates take the same parameters.
    pub include_ambiguous: bool,
    /// Report calls in test code as well.
    pub include_tests: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for SwappedArgsOptions<'_> {
    fn default() -> Self {
        Self {
            callee: None,
            repo: None,
            under: None,
            include_explained: false,
            include_ambiguous: false,
            include_tests: false,
            limit: SWAPPED_ARGS_DEFAULT_LIMIT,
        }
    }
}

/// What the names at one call say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    Swapped,
    Unclear,
    InOrder,
}

impl Verdict {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Swapped => "swapped",
            Self::Unclear => "unclear",
            Self::InOrder => "in_order",
        }
    }
}

/// Why a swap looks deliberate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Explanation {
    BothOrders,
    ReversingClosure,
    NamedReversal,
}

impl Explanation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::BothOrders => "both_orders",
            Self::ReversingClosure => "reversing_closure",
            Self::NamedReversal => "named_reversal",
        }
    }
}

/// One argument and the parameter it goes to.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct PassedArgument {
    /// Position among the parameters, from 0, `self` not counted.
    pub position: usize,
    /// Name of the parameter.
    pub parameter: String,
    /// The name the argument goes by, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument: Option<String>,
}

/// The function called.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct SwappedArgsCallee {
    /// Its record ID.
    pub record_id: String,
    /// Its qualified name.
    pub symbol_name: String,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
}

/// One call.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct SwappedArgsRow {
    /// `swapped`, `unclear` or `in_order`.
    pub verdict: &'static str,
    /// How well the names of a swap fit: `exact`, `partial` or `letters`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strength: Option<&'static str>,
    /// Why the swap looks deliberate: `both_orders`, `reversing_closure` or
    /// `named_reversal`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explained_by: Option<&'static str>,
    /// The two swapped arguments; for another verdict, every argument whose
    /// parameter shares its type with another.
    pub arguments: Vec<PassedArgument>,
    /// The type both swapped arguments have, without lifetimes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter_type: Option<String>,
    /// The function called.
    pub callee: SwappedArgsCallee,
    /// The `CALLS` edge.
    pub call_edge_record_id: String,
    /// `resolved`, or `ambiguous` when `callee` is one of several candidates.
    pub resolution: &'static str,
    /// Span of the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_span: Option<SourceSpan>,
    /// Why the call has no span.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_span_absent_reason: Option<&'static str>,
    /// Which call of the function this is, from 0 in source order.
    pub call_ordinal: usize,
    /// Record ID of the function that makes the call.
    pub record_id: String,
    /// Its qualified name.
    pub symbol_name: String,
    /// `production` or `test`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// What the lane read, and what it left out.
#[derive(serde::Serialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwappedArgsCoverage {
    /// Calls judged: the function called has two parameters of one type.
    pub judged_call_count: usize,
    /// Of those, calls whose names do not say which order they are in.
    pub unclear_call_count: usize,
    /// Swaps left out because the code explains them.
    pub explained_swap_count: usize,
    /// Rows left out because the call is in test code.
    pub test_row_count: usize,
    /// Calls by a name the graph resolved, though not for this very call, and
    /// calls of a function whose stored signature is missing or does not parse.
    pub unproven_call_count: usize,
    /// Calls that the graph links to several candidates and that were not read.
    pub ambiguous_call_count: usize,
    /// Functions whose stored body does not parse.
    pub unreadable_function_count: usize,
}

/// Deterministic swapped-args report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct SwappedArgsReport {
    /// Documented row order.
    pub order: &'static str,
    /// The function asked about, when the question names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callee: Option<SwappedArgsCallee>,
    /// Rows by verdict, before truncation.
    pub verdict_counts: BTreeMap<&'static str, usize>,
    /// Rows before truncation.
    pub total_row_count: usize,
    /// The limit applied.
    pub limit: usize,
    /// Whether `rows` was cut at `limit`.
    pub truncated: bool,
    /// What was read and what was left out.
    pub coverage: SwappedArgsCoverage,
    /// The rows.
    pub rows: Vec<SwappedArgsRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the swapped-args lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum SwappedArgsError {
    /// The graph holds no Rust function in scope.
    #[error("no Rust function or method in scope")]
    NoRustFunctions,
    /// `under` matches no Rust function's file.
    #[error("no Rust function under '{prefix}'")]
    ScopeNotFound {
        /// The prefix searched.
        prefix: String,
    },
    /// `callee` names no live Rust function.
    #[error("no live Rust function named '{handle}'")]
    FunctionNotFound {
        /// The handle searched.
        handle: String,
    },
    /// `callee` names several live functions.
    #[error("'{handle}' names {} functions; pass a longer name or a record ID", candidates.len())]
    AmbiguousFunction {
        /// The handle searched.
        handle: String,
        /// Name and record ID of every match, sorted.
        candidates: Vec<(String, String)>,
    },
    /// No two parameters of `callee` have the same type.
    #[error("no two parameters of '{name}' have the same type, so a swap does not compile")]
    NoSwappableParameters {
        /// Its qualified name.
        name: String,
    },
    /// No call of `callee` to list.
    #[error("no call of '{name}' to list")]
    NoCalls {
        /// Its qualified name.
        name: String,
        /// See [`SwappedArgsReport::coverage`].
        coverage: SwappedArgsCoverage,
    },
    /// No call in scope looks swapped.
    #[error("no call in scope passes two arguments in each other's place")]
    NoSwappedArguments {
        /// See [`SwappedArgsReport::coverage`].
        coverage: SwappedArgsCoverage,
    },
}

impl SwappedArgsError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoRustFunctions => "no_rust_functions",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::FunctionNotFound { .. } => "no_match",
            Self::AmbiguousFunction { .. } => "ambiguous_symbol",
            Self::NoSwappableParameters { .. } => "no_swappable_parameters",
            Self::NoCalls { .. } => "no_calls",
            Self::NoSwappedArguments { .. } => "no_swapped_arguments",
        }
    }

    /// Process exit code: 1 when the caller must ask differently, 2 for an
    /// absence.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::AmbiguousFunction { .. } => 1,
            Self::NoRustFunctions
            | Self::ScopeNotFound { .. }
            | Self::FunctionNotFound { .. }
            | Self::NoSwappableParameters { .. }
            | Self::NoCalls { .. }
            | Self::NoSwappedArguments { .. } => 2,
        }
    }
}

type Functions<'a> = BTreeMap<&'a str, Function<'a>>;

/// One `CALLS` edge of a function.
#[derive(Clone, Copy)]
struct CallEdge<'a> {
    id: &'a str,
    target: &'a str,
    /// Where the calls are, for a resolved edge.
    spans: &'a [SourceSpan],
}

/// The calls of one function by the last name of the function called.
#[derive(Default)]
struct NamedEdges<'a> {
    resolved: Vec<CallEdge<'a>>,
    ambiguous: Vec<CallEdge<'a>>,
}

type Outbound<'a> = BTreeMap<&'a str, BTreeMap<&'a str, NamedEdges<'a>>>;

fn read_edges<'a>(
    records: &'a [GraphRecord],
    graph: &ReachGraph<'a, '_>,
    functions: &Functions<'a>,
) -> Outbound<'a> {
    let mut outbound: Outbound<'a> = BTreeMap::new();
    for (position, record) in records.iter().enumerate() {
        let GraphRecord::Edge {
            id,
            label: EdgeLabel::Calls,
            source,
            target,
            resolution: Some(resolution),
            call_site_spans,
            ..
        } = record
        else {
            continue;
        };
        let Some(callee) = functions.get(target.as_str()) else {
            continue;
        };
        if !functions.contains_key(source.as_str()) || !graph.current_edge(record, position) {
            continue;
        }
        let named = outbound
            .entry(source)
            .or_default()
            .entry(last_name(callee.name))
            .or_default();
        let list = match resolution {
            CallResolution::Resolved => &mut named.resolved,
            CallResolution::Ambiguous => &mut named.ambiguous,
            CallResolution::Unresolved | CallResolution::UnresolvedDispatch => continue,
        };
        list.push(CallEdge {
            id,
            target,
            spans: call_site_spans.as_deref().unwrap_or_default(),
        });
    }
    for named in outbound.values_mut().flat_map(BTreeMap::values_mut) {
        for list in [&mut named.resolved, &mut named.ambiguous] {
            list.sort_unstable_by_key(|edge| (edge.target, edge.id));
            list.dedup_by_key(|edge| edge.target);
        }
    }
    outbound
}

/// The function one call goes to.
#[derive(Clone, Copy)]
struct Bound<'a> {
    edge: CallEdge<'a>,
    resolution: CallResolution,
    span: Option<SourceSpan>,
}

enum Binding<'a> {
    To(Bound<'a>),
    /// The graph resolved the name, but not provably for this call.
    Unproven,
    /// Only guesses, which nobody asked for.
    Ambiguous,
}

impl<'a> Binding<'a> {
    const fn resolved(edge: CallEdge<'a>, span: Option<SourceSpan>) -> Self {
        Self::To(Bound {
            edge,
            resolution: CallResolution::Resolved,
            span,
        })
    }
}

/// What the lane reads.
struct Lane<'a> {
    functions: Functions<'a>,
    /// Only the signatures that could be read: a function may have none here.
    signatures: BTreeMap<&'a str, Signature>,
    include_ambiguous: bool,
    /// The one function whose calls are asked for.
    callee: Option<&'a str>,
}

impl<'a> Lane<'a> {
    /// Whether two parameters of the function have one type.
    fn can_swap(&self, id: &str) -> bool {
        self.signatures
            .get(id)
            .is_some_and(|signature| !signature.swappable_pairs().is_empty())
    }

    /// The function that each call of one name goes to. `calls` says where in
    /// `body` they are.
    ///
    /// An edge keeps the place of each call it stands for. When the graph has
    /// as many places for a name as the body has calls, they pair up in source
    /// order. Otherwise the calls of that name go to several functions, one of
    /// them unknown to the graph, and only the way they are written can tell.
    fn bind(
        &self,
        caller: &str,
        body: &BodyCalls,
        name: &str,
        calls: &[usize],
        named: &NamedEdges<'a>,
    ) -> Vec<Binding<'a>> {
        let mut places: Vec<(SourceSpan, CallEdge<'a>)> = named
            .resolved
            .iter()
            .flat_map(|edge| edge.spans.iter().map(|span| (*span, *edge)))
            .collect();
        if places.len() == calls.len() && !body.spellings.in_macros(name) {
            places.sort_by_key(|(span, edge)| (span.start_byte, span.end_byte, edge.target));
            return places
                .into_iter()
                .map(|(span, edge)| Binding::resolved(edge, Some(span)))
                .collect();
        }
        let is_written_alike =
            body.spellings.one_path(name) && calls.iter().all(|at| body.calls[*at].path.is_some());
        let mut is_local: BTreeMap<&str, bool> = BTreeMap::new();
        calls
            .iter()
            .map(|at| {
                let call = &body.calls[*at];
                if let Some(path) = &call.path
                    && *is_local
                        .entry(path)
                        .or_insert_with(|| self.may_be_local(caller, path))
                {
                    return Binding::Unproven;
                }
                match (named.resolved.as_slice(), &call.path) {
                    ([], _) => self.guess(call, &named.ambiguous),
                    ([only], Some(_)) if is_written_alike => Binding::resolved(*only, None),
                    (edges, Some(path)) => self.bind_path(caller, path, edges),
                    (_, None) => Binding::Unproven,
                }
            })
            .collect()
    }

    /// Whether `caller` may declare what `path` starts with, as in
    /// `let copy = |a, b| ..; copy(x, y)`. The graph has no edge for such a call.
    fn may_be_local(&self, caller: &str, path: &str) -> bool {
        let function = &self.functions[caller];
        match path.split_once("::") {
            Some((head, _)) => declares_type(function, head),
            None => may_be_shadowed(function.body.map(readable).as_deref(), path),
        }
    }

    /// The one function that `path` names by its type or module.
    fn bind_path(&self, caller: &str, path: &str, edges: &[CallEdge<'a>]) -> Binding<'a> {
        let mut exact = edges
            .iter()
            .filter(|edge| self.is_written(edge.target, path, caller));
        match (exact.next(), exact.next()) {
            (Some(edge), None) => Binding::resolved(*edge, None),
            _ => Binding::Unproven,
        }
    }

    /// One of several candidates, when all that can take the call take the
    /// same: the one asked for if it is among them, else the first.
    fn guess(&self, call: &WrittenCall, candidates: &[CallEdge<'a>]) -> Binding<'a> {
        if !self.include_ambiguous {
            return Binding::Ambiguous;
        }
        // A candidate that cannot be read may take the call in another order.
        if candidates
            .iter()
            .any(|edge| !self.signatures.contains_key(edge.target))
        {
            return Binding::Unproven;
        }
        let mut fitting = candidates.iter().filter_map(|edge| {
            let signature = self.signatures.get(edge.target)?;
            signature.arguments(call).map(|_| (edge, signature))
        });
        let Some((mut chosen, signature)) = fitting.next() else {
            return Binding::Unproven;
        };
        for (edge, other) in fitting {
            if other != signature {
                return Binding::Unproven;
            }
            if self.callee == Some(edge.target) {
                chosen = edge;
            }
        }
        Binding::To(Bound {
            edge: *chosen,
            resolution: CallResolution::Ambiguous,
            span: None,
        })
    }

    /// Whether `path`, as `caller` writes it, names the type or the module in
    /// front of the last name of `target`.
    fn is_written(&self, target: &str, path: &str, caller: &str) -> bool {
        let owner = |id: &str| {
            self.functions
                .get(id)
                .map_or_else(String::new, |function| owner_name(function.name))
        };
        let Some((head, _)) = path.rsplit_once("::") else {
            return false;
        };
        let head = last_name(head);
        let wanted = if head == "Self" {
            owner(caller)
        } else {
            head.to_owned()
        };
        !wanted.is_empty() && owner(target) == wanted
    }
}

/// What the names at a call say, with the arguments that say it.
struct Judged {
    verdict: Verdict,
    strength: Option<SwapStrength>,
    explained_by: Option<Explanation>,
    arguments: Vec<PassedArgument>,
    parameter_type: Option<String>,
}

/// Compares the arguments of the call at `at` with the parameters of
/// `signature`; `siblings` are the calls of the same function. `None` when no
/// two parameters have one type, or when the call does not have as many
/// arguments.
fn judge(body: &BodyCalls, at: usize, siblings: &[usize], signature: &Signature) -> Option<Judged> {
    let pairs = signature.swappable_pairs();
    let call = &body.calls[at];
    let arguments = signature.arguments(call)?;
    if pairs.is_empty() {
        return None;
    }
    let mut verdict = Verdict::InOrder;
    let mut swap: Option<(SwapStrength, usize, usize)> = None;
    for &(i, j) in &pairs {
        let parameters = [&signature.parameters[i], &signature.parameters[j]];
        let found = judge_pair(
            [arguments[i].as_deref(), arguments[j].as_deref()],
            parameters.map(|parameter| parameter.name.as_str()),
        );
        match found {
            PairVerdict::Swapped(strength) => {
                verdict = Verdict::Swapped;
                let found = (strength, i, j);
                swap = Some(swap.map_or(found, |best| best.min(found)));
            }
            PairVerdict::Unclear => verdict = verdict.min(Verdict::Unclear),
            PairVerdict::InOrder => {}
        }
    }
    let passed = |position: usize| PassedArgument {
        position,
        parameter: signature.parameters[position].name.clone(),
        argument: arguments[position].clone(),
    };
    let Some((strength, i, j)) = swap else {
        let mut positions: Vec<usize> = pairs
            .iter()
            .flat_map(|&pair| <[usize; 2]>::from(pair))
            .collect();
        positions.sort_unstable();
        positions.dedup();
        return Some(Judged {
            verdict,
            strength: None,
            explained_by: None,
            arguments: positions.into_iter().map(passed).collect(),
            parameter_type: None,
        });
    };
    let in_other_order = |other: &usize| {
        signature
            .arguments(&body.calls[*other])
            .is_some_and(|other| other[i] == arguments[j] && other[j] == arguments[i])
    };
    let explained_by = if siblings.iter().any(in_other_order) {
        Some(Explanation::BothOrders)
    } else if call.closure.as_deref().is_some_and(|parameters| {
        let [first, second] = parameters else {
            return false;
        };
        arguments[i].as_ref() == Some(second) && arguments[j].as_ref() == Some(first)
    }) {
        Some(Explanation::ReversingClosure)
    } else {
        None
    };
    Some(Judged {
        verdict,
        strength: Some(strength),
        explained_by,
        arguments: vec![passed(i), passed(j)],
        parameter_type: Some(signature.parameters[i].ty.clone()),
    })
}

/// The one function `handle` names.
fn find_callee<'a>(functions: &Functions<'a>, handle: &str) -> Result<&'a str, SwappedArgsError> {
    let handle = handle.trim();
    if let Some((id, _)) = functions.get_key_value(handle) {
        return Ok(id);
    }
    let ending = format!("::{handle}");
    let named = |matches: &dyn Fn(&str) -> bool| -> Vec<&'a str> {
        functions
            .iter()
            .filter(|(_, function)| !handle.is_empty() && matches(function.name))
            .map(|(id, _)| *id)
            .collect()
    };
    let mut found = named(&|name| name == handle);
    if found.is_empty() {
        found = named(&|name| name.ends_with(&ending));
    }
    match found.as_slice() {
        [] => Err(SwappedArgsError::FunctionNotFound {
            handle: handle.to_owned(),
        }),
        [only] => Ok(only),
        _ => {
            let mut candidates: Vec<(String, String)> = found
                .into_iter()
                .map(|id| (functions[id].name.to_owned(), id.to_owned()))
                .collect();
            candidates.sort();
            Err(SwappedArgsError::AmbiguousFunction {
                handle: handle.to_owned(),
                candidates,
            })
        }
    }
}

type Rank = (Verdict, Option<Explanation>, Option<SwapStrength>);

/// Collects the rows, function by function.
struct Reader<'r, 'a> {
    lane: &'r Lane<'a>,
    index: &'r RepositoryIndex,
    options: &'r SwappedArgsOptions<'r>,
    coverage: SwappedArgsCoverage,
    rows: Vec<(Rank, SwappedArgsRow)>,
}

impl<'a> Reader<'_, 'a> {
    /// Whether an edge of these can give a row.
    fn is_relevant(&self, named: &NamedEdges<'a>) -> bool {
        named.resolved.iter().chain(&named.ambiguous).any(|edge| {
            self.lane.can_swap(edge.target) && self.lane.callee.is_none_or(|it| it == edge.target)
        })
    }

    fn read_function(
        &mut self,
        id: &'a str,
        edges: &BTreeMap<&'a str, NamedEdges<'a>>,
        parse: &dyn Fn(&str) -> Option<Tree>,
    ) {
        if !edges.values().any(|named| self.is_relevant(named)) {
            return;
        }
        let stored = self.lane.functions[id].body;
        let Some(body) = stored.and_then(|body| BodyCalls::read(body, parse)) else {
            self.coverage.unreadable_function_count += 1;
            return;
        };
        for (name, calls) in body.names() {
            let Some(named) = edges.get(name).filter(|named| self.is_relevant(named)) else {
                continue;
            };
            let bindings = self.lane.bind(id, &body, name, calls, named);
            let mut calls_to: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for (at, binding) in calls.iter().zip(&bindings) {
                if let Binding::To(bound) = binding {
                    calls_to.entry(bound.edge.target).or_default().push(*at);
                }
            }
            for (at, binding) in calls.iter().zip(bindings) {
                match binding {
                    Binding::To(bound) => {
                        let siblings = &calls_to[bound.edge.target];
                        self.read_call(id, &body, (*at, siblings), bound);
                    }
                    Binding::Unproven => self.coverage.unproven_call_count += 1,
                    Binding::Ambiguous => self.coverage.ambiguous_call_count += 1,
                }
            }
        }
    }

    /// Judges the call at `at`, one of the `siblings` that go to the same
    /// function, and adds its row, or counts why it has none.
    fn read_call(
        &mut self,
        id: &'a str,
        body: &BodyCalls,
        (at, siblings): (usize, &[usize]),
        bound: Bound<'a>,
    ) {
        let target = bound.edge.target;
        if self.lane.callee.is_some_and(|it| it != target) {
            return;
        }
        let Some(signature) = self.lane.signatures.get(target) else {
            self.coverage.unproven_call_count += 1;
            return;
        };
        let Some(mut judged) = judge(body, at, siblings, signature) else {
            return;
        };
        let function = &self.lane.functions[id];
        let callee = &self.lane.functions[target];
        let is_swap = judged.verdict == Verdict::Swapped;
        if is_swap
            && judged.explained_by.is_none()
            && [function.name, callee.name]
                .iter()
                .any(|name| reverses_by_name(last_name(name)))
        {
            judged.explained_by = Some(Explanation::NamedReversal);
        }
        self.coverage.judged_call_count += 1;
        self.coverage.unclear_call_count += usize::from(judged.verdict == Verdict::Unclear);
        if self.lane.callee.is_none() {
            if !is_swap {
                return;
            }
            if judged.explained_by.is_some() && !self.options.include_explained {
                self.coverage.explained_swap_count += 1;
                return;
            }
        }
        if function.is_test && !self.options.include_tests {
            self.coverage.test_row_count += 1;
            return;
        }
        self.rows.push((
            (judged.verdict, judged.explained_by, judged.strength),
            SwappedArgsRow {
                verdict: judged.verdict.as_str(),
                strength: judged.strength.map(SwapStrength::as_str),
                explained_by: judged.explained_by.map(Explanation::as_str),
                arguments: judged.arguments,
                parameter_type: judged.parameter_type,
                callee: cite(target, callee),
                call_edge_record_id: bound.edge.id.to_owned(),
                resolution: bound.resolution.as_str(),
                call_span: bound.span,
                call_span_absent_reason: bound
                    .span
                    .is_none()
                    .then_some("graph_has_no_place_for_this_call"),
                call_ordinal: at,
                record_id: id.to_owned(),
                symbol_name: function.name.to_owned(),
                role: function.role,
                repo_relative_path: function.path.to_owned(),
                span: function.span,
                repository_id: self.index.owner_of(id).map(str::to_owned),
            },
        ));
    }
}

fn cite(id: &str, function: &Function<'_>) -> SwappedArgsCallee {
    SwappedArgsCallee {
        record_id: id.to_owned(),
        symbol_name: function.name.to_owned(),
        repo_relative_path: function.path.to_owned(),
        span: function.span,
    }
}

/// Lists calls whose arguments are named like each other's parameter, or with
/// `callee` every call of one function.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`SwappedArgsError`] for each typed absence, and for a `callee` that
/// several functions share.
pub fn swapped_args(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &SwappedArgsOptions<'_>,
) -> Result<SwappedArgsReport, SwappedArgsError> {
    let graph = ReachGraph::new(records, index);
    let functions: Functions<'_> = graph
        .nodes
        .iter()
        .filter(|(id, _)| {
            options
                .repo
                .is_none_or(|repo| index.owner_of(id) == Some(repo))
        })
        .filter_map(|(id, record)| Function::read(record).map(|function| (*id, function)))
        .collect();
    if functions.is_empty() {
        return Err(SwappedArgsError::NoRustFunctions);
    }
    let under = |function: &Function<'_>| {
        options
            .under
            .is_none_or(|prefix| path_is_under_prefix(function.path, prefix))
    };
    if let Some(prefix) = options.under
        && !functions.values().any(under)
    {
        return Err(SwappedArgsError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }
    // The grammar is compiled in, so it loads; without it nothing is readable.
    let parser = RefCell::new(rust_parser());
    let parse = |source: &str| -> Option<Tree> {
        let syntax = parse_rust(parser.borrow_mut().as_mut()?, source)?;
        (!syntax.tree.root_node().has_error()).then_some(syntax.tree)
    };
    let callee = options
        .callee
        .map(|handle| find_callee(&functions, handle))
        .transpose()?;
    let outbound = read_edges(records, &graph, &functions);
    let signatures = functions
        .keys()
        .filter_map(|id| Some((*id, Signature::read(graph.nodes.get(id)?, &parse)?)))
        .collect();
    let lane = Lane {
        functions,
        signatures,
        include_ambiguous: options.include_ambiguous,
        callee,
    };
    if let Some(id) = callee
        && !lane.can_swap(id)
    {
        return Err(SwappedArgsError::NoSwappableParameters {
            name: lane.functions[id].name.to_owned(),
        });
    }

    let mut reader = Reader {
        lane: &lane,
        index,
        options,
        coverage: SwappedArgsCoverage::default(),
        rows: Vec::new(),
    };
    for (id, edges) in &outbound {
        if under(&lane.functions[id]) {
            reader.read_function(id, edges, &parse);
        }
    }
    let Reader {
        coverage, mut rows, ..
    } = reader;
    if rows.is_empty() {
        return Err(
            callee.map_or(SwappedArgsError::NoSwappedArguments { coverage }, |id| {
                SwappedArgsError::NoCalls {
                    name: lane.functions[id].name.to_owned(),
                    coverage,
                }
            }),
        );
    }
    rows.sort_by(|(a_rank, a), (b_rank, b)| (a_rank, row_key(a)).cmp(&(b_rank, row_key(b))));
    let mut verdict_counts = BTreeMap::new();
    for (_, row) in &rows {
        *verdict_counts.entry(row.verdict).or_default() += 1;
    }
    let total_row_count = rows.len();
    rows.truncate(options.limit);
    Ok(SwappedArgsReport {
        order: ORDER,
        callee: callee.map(|id| cite(id, &lane.functions[id])),
        verdict_counts,
        total_row_count,
        limit: options.limit,
        truncated: total_row_count > options.limit,
        coverage,
        rows: rows.into_iter().map(|(_, row)| row).collect(),
        corpus_mode: "head_anchored",
        disclaimer: SWAPPED_ARGS_DISCLAIMER,
    })
}

type RowKey<'a> = (&'a str, Option<usize>, &'a str, &'a str, usize);

fn row_key(row: &SwappedArgsRow) -> RowKey<'_> {
    (
        &row.repo_relative_path,
        row.span.map(|span| span.start_byte),
        &row.symbol_name,
        &row.record_id,
        row.call_ordinal,
    )
}
