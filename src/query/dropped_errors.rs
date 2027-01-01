//! `eg query dropped-errors`: where a function throws an error away, and
//! which file, process or socket operation had failed.
//!
//! `text.parse().ok()` and `save(&state).ok()` look alike. The first drops
//! nothing worth knowing. If `save` writes a file three calls down, the second
//! loses data and says nothing. The call site cannot tell them apart; the call
//! graph can. This lane reads the shapes that drop an error off each stored
//! body ([`shapes`]), finds the call that produced the error, and joins it with
//! [`effects`](super::effects): only an operation that touches a file, a
//! process or a socket, itself or through the functions it calls, is a row.
//! Every other drop is counted.
//!
//! With `from`, only functions that one function reaches are kept: *this
//! command said it worked and did nothing; what could it have swallowed?*
//!
//! Order is byte-stable: effect, loss, hop, path, function start, function
//! name, record ID, site ordinal.

mod shapes;

use std::borrow::Cow;
use std::collections::BTreeMap;

use tree_sitter::{Node, Parser};

pub use self::shapes::ErrorLoss;
use self::shapes::{Drop, Needs, carried_call, drops};
pub(super) use self::shapes::{Spellings, TokenCall, callee, method_call, text, token_calls};
use super::effects::{
    EFFECTS_DEFAULT_MAX_DEPTH, EFFECTS_MAX_DEPTH, EffectAnchor, EffectKind, EffectReach, EffectRow,
    EffectsError, EffectsOptions, Function, compact_path, effects, find_function,
};
use super::near_clones::rust_parser;
use super::panic_reach::{OutEdge, PanicWitnessStep, ReachGraph, Walk, walk, witness_chain};
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, GraphRecord, SourceSpan};
use crate::languages::rust_parse::parse_rust;

/// Default `--limit` for `eg query dropped-errors`.
pub const DROPPED_ERRORS_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query dropped-errors`.
pub const DROPPED_ERRORS_MAX_LIMIT: usize = 5000;

/// Default `--max-depth` of both walks.
pub const DROPPED_ERRORS_DEFAULT_MAX_DEPTH: usize = EFFECTS_DEFAULT_MAX_DEPTH;

/// Maximum accepted `--max-depth` of both walks.
pub const DROPPED_ERRORS_MAX_DEPTH: usize = EFFECTS_MAX_DEPTH;

/// The effect kinds whose calls can fail for a reason worth hearing. A clock
/// cannot fail, and an unset variable is an answer.
const FALLIBLE_KINDS: [EffectKind; 4] = [
    EffectKind::FsWrite,
    EffectKind::Process,
    EffectKind::Network,
    EffectKind::FsRead,
];

/// What the operation whose error is dropped was doing, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DroppedEffect {
    /// Creating or changing a file or directory.
    FsWrite,
    /// Starting a child process.
    Process,
    /// Opening or listening on a socket.
    Network,
    /// Reading a file, a directory or its metadata.
    FsRead,
    /// Removing a file or directory: most often cleanup on a best-effort
    /// basis, so it comes last.
    FsRemove,
}

impl DroppedEffect {
    /// Every effect, in answer order.
    pub const ALL: [Self; 5] = [
        Self::FsWrite,
        Self::Process,
        Self::Network,
        Self::FsRead,
        Self::FsRemove,
    ];

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FsWrite => "fs_write",
            Self::Process => "process",
            Self::Network => "network",
            Self::FsRead => "fs_read",
            Self::FsRemove => "fs_remove",
        }
    }

    /// The effect of one cataloged call, or `None` for a kind that this lane
    /// does not read.
    fn of(call: &EffectRow) -> Option<Self> {
        let kind = FALLIBLE_KINDS
            .into_iter()
            .find(|kind| kind.as_str() == call.kind)?;
        Some(match kind {
            EffectKind::FsWrite if call.api.contains("::fs::remove_") => Self::FsRemove,
            EffectKind::FsWrite => Self::FsWrite,
            EffectKind::Process => Self::Process,
            EffectKind::Network => Self::Network,
            EffectKind::FsRead => Self::FsRead,
            EffectKind::Env | EffectKind::Clock | EffectKind::Exit => return None,
        })
    }
}

/// The lane's standing disclaimer, carried on every answer.
pub const DROPPED_ERRORS_DISCLAIMER: &str = "Leads, not proof: a row says a Rust function ignores \
     the error of a call that can reach a file, process or socket operation, not that ignoring it \
     is wrong. Best-effort cleanup is often meant, and comments that say so are not stored. A \
     function without a row is not proven to handle its errors: a call whose target the graph \
     does not know, a named but unused error, macros and dependencies are outside this lane.";

const ORDER: &str = "effect (fs_write, process, network, fs_read, fs_remove), loss (silent, replaced), \
     hop asc, repo_relative_path asc, function start asc, symbol_name asc, record_id asc, \
     site_ordinal asc";

/// Options for [`dropped_errors`].
#[derive(Debug, Clone, Copy)]
pub struct DroppedErrorsOptions<'a> {
    /// Restrict functions to one repository record ID.
    pub repo: Option<&'a str>,
    /// Keep only functions under this repo-relative path prefix.
    pub under: Option<&'a str>,
    /// Effects to report; empty means all.
    pub effects: &'a [DroppedEffect],
    /// Keep only drops with this loss.
    pub loss: Option<ErrorLoss>,
    /// Keep only functions this one (exact name or record ID) reaches.
    pub from: Option<&'a str>,
    /// Hop bound of the walk from `from`, and of the one from a dropped call
    /// to its effect.
    pub max_depth: usize,
    /// Let both walks follow `ambiguous` `CALLS` edges too.
    pub include_ambiguous: bool,
    /// Report test-role functions as well.
    pub include_tests: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for DroppedErrorsOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            under: None,
            effects: &[],
            loss: None,
            from: None,
            max_depth: DROPPED_ERRORS_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            include_tests: false,
            limit: DROPPED_ERRORS_DEFAULT_LIMIT,
        }
    }
}

/// One dropped error of an operation with an effect.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct DroppedErrorRow {
    /// The worst effect the operation can reach: `fs_write`, `process`,
    /// `network`, `fs_read` or `fs_remove`.
    pub effect: &'static str,
    /// `silent` or `replaced` (see [`ErrorLoss`]).
    pub loss: &'static str,
    /// The shape: `let_underscore`, `ok_ignored`, `if_let_ok`, `let_ok_else`,
    /// `err_arm`, `items_skipped`, `ok_to_none` or `fallback_value`.
    pub dropped_by: &'static str,
    /// The callee whose error is dropped, as written: `fs::write`, `.save`,
    /// `Command::new(..).output`.
    pub operation: String,
    /// Record ID of the `CALLS` edge to the operation.
    pub call_edge_record_id: String,
    /// Full path of the effect's API.
    pub api: String,
    /// Calls between the function and the one that calls the API; 0 when the
    /// operation is the API.
    pub hop: usize,
    /// `resolved` when the call and every edge of `witness` are resolved, else
    /// `ambiguous`.
    pub path_resolution: &'static str,
    /// Shortest call chain from the operation to the function that calls the
    /// API. Empty at hop 0.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub witness: Vec<PanicWitnessStep>,
    /// Record ID of the `CALLS` edge to the API.
    pub effect_edge_record_id: String,
    /// Record ID of the function that drops the error.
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
    /// Which dropped error of the function this is, from 0 in source order.
    /// Drops without a known effect count too.
    pub site_ordinal: usize,
    /// Why the drop has no span of its own.
    pub site_span_absent_reason: &'static str,
    /// Present with `from`: how it reaches this function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reach: Option<EffectReach>,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Deterministic dropped-errors report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct DroppedErrorsReport {
    /// Documented row order.
    pub order: &'static str,
    /// Rows per effect before truncation.
    pub effect_counts: BTreeMap<&'static str, usize>,
    /// Rows per loss before truncation.
    pub loss_counts: BTreeMap<&'static str, usize>,
    /// Dropped errors in scope whose operation shows no such effect: it has
    /// none, or the graph does not know its target.
    pub no_known_effect_count: usize,
    /// Ignored errors whose failure path may still report something.
    pub unjudged_count: usize,
    /// Dropped errors left out because their function is test code.
    pub test_drop_count: usize,
    /// Functions in scope whose stored body is missing or does not parse.
    pub unreadable_function_count: usize,
    /// Rows before truncation.
    pub total_row_count: usize,
    /// The limit applied.
    pub limit: usize,
    /// Whether `rows` was cut at `limit`.
    pub truncated: bool,
    /// The resolved `from` function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<EffectAnchor>,
    /// The rows.
    pub rows: Vec<DroppedErrorRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the dropped-errors lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum DroppedErrorsError {
    /// The graph holds no Rust function in scope.
    #[error("no Rust function or method in scope")]
    NoRustFunctions,
    /// `under` matches no Rust function's file.
    #[error("no Rust function under '{prefix}'")]
    ScopeNotFound {
        /// The prefix searched.
        prefix: String,
    },
    /// `from` names no live function.
    #[error("no live Rust function named '{handle}'")]
    SymbolNotFound {
        /// The handle searched.
        handle: String,
    },
    /// `from` names several live functions.
    #[error("'{handle}' names {} functions; pass one record ID", candidates.len())]
    AmbiguousSymbol {
        /// The handle searched.
        handle: String,
        /// Record IDs of every match, sorted.
        candidates: Vec<String>,
    },
    /// Functions are in scope and none has a row to report.
    #[error(
        "no dropped error of a matching operation in scope ({no_known_effect_count} without a \
         known effect, {unjudged_count} unjudged and {test_drop_count} in test code left out{})",
        if *.depth_capped { "; the walk stopped at --max-depth" } else { "" }
    )]
    NoDroppedErrors {
        /// See [`DroppedErrorsReport::no_known_effect_count`].
        no_known_effect_count: usize,
        /// See [`DroppedErrorsReport::unjudged_count`].
        unjudged_count: usize,
        /// See [`DroppedErrorsReport::test_drop_count`].
        test_drop_count: usize,
        /// Whether a `from` walk was cut off.
        depth_capped: bool,
    },
}

impl DroppedErrorsError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoRustFunctions => "no_rust_functions",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::SymbolNotFound { .. } => "no_match",
            Self::AmbiguousSymbol { .. } => "ambiguous_symbol",
            Self::NoDroppedErrors { .. } => "no_dropped_errors",
        }
    }

    /// Process exit code: 1 when the caller must choose, 2 for an absence.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::AmbiguousSymbol { .. } => 1,
            Self::NoRustFunctions
            | Self::ScopeNotFound { .. }
            | Self::SymbolNotFound { .. }
            | Self::NoDroppedErrors { .. } => 2,
        }
    }
}

/// The `Err` of a `from` lookup, as this lane's own.
fn lookup_error(error: EffectsError, handle: &str) -> DroppedErrorsError {
    match error {
        EffectsError::AmbiguousSymbol { handle, candidates } => {
            DroppedErrorsError::AmbiguousSymbol { handle, candidates }
        }
        _ => DroppedErrorsError::SymbolNotFound {
            handle: handle.to_owned(),
        },
    }
}

/// The path call a method chain starts with, and the methods from there out:
/// `Command::new`, then `arg` and `output`.
fn chain<'s>(mut node: Node<'_>, source: &'s str) -> Option<(String, Vec<&'s str>)> {
    let mut methods = Vec::new();
    loop {
        node = match node.kind() {
            "parenthesized_expression" | "await_expression" | "try_expression" => {
                node.named_child(0)?
            }
            "call_expression" => {
                let Some((receiver, name, _)) = method_call(node, source) else {
                    methods.reverse();
                    return Some((compact_path(text(callee(node)?, source)), methods));
                };
                methods.push(name);
                receiver
            }
            _ => return None,
        };
    }
}

/// Methods between `read_dir(..)` and an adapter over its entries.
const ITEM_ADAPTERS: [&str; 4] = ["by_ref", "expect", "into_iter", "unwrap"];

/// Methods of a file or socket whose `Err` is an I/O failure.
const HANDLE_METHODS: [&str; 12] = [
    "flush",
    "metadata",
    "read",
    "read_exact",
    "read_to_end",
    "read_to_string",
    "set_len",
    "set_permissions",
    "shutdown",
    "sync_all",
    "sync_data",
    "write_all",
];

/// Whether `api`, or `method` on a chain that starts with it, gives a `Result`.
fn api_returns_result(api: &str, method: Option<&str>) -> bool {
    let tail: Vec<&str> = api.rsplit("::").take(2).collect();
    let (name, owner) = (tail[0], tail.get(1).copied().unwrap_or_default());
    let builder: Option<&[&str]> = match (owner, name) {
        ("Command", "new") => Some(&["output", "spawn", "status"]),
        ("DirBuilder", "new") => Some(&["create"]),
        ("OpenOptions", "new") | ("File", "options") => Some(&["open"]),
        _ => None,
    };
    match (builder, method) {
        (Some(ends), Some(method)) => ends.contains(&method),
        (Some(_), None) => false,
        (None, Some(method)) => {
            matches!(owner, "File" | "TcpStream" | "UnixStream") && HANDLE_METHODS.contains(&method)
        }
        (None, None) => true,
    }
}

/// Whether `api`, or `method` on a chain that starts with it, gives a future:
/// nothing runs before an `.await`. For calls that [`api_returns_result`].
fn api_returns_future(api: &str, method: Option<&str>) -> bool {
    let Some((krate @ ("tokio" | "async_std"), _)) = api.split_once("::") else {
        return false;
    };
    let tail: Vec<&str> = api.rsplit("::").take(2).collect();
    let (name, owner) = (tail[0], tail.get(1).copied().unwrap_or_default());
    // The cataloged calls of these crates that run at once, as `std`'s do.
    !matches!(
        (krate, owner, name, method),
        ("tokio", "Command", "new", Some("spawn"))
            | ("tokio", "UnixDatagram", "bind" | "unbound", None)
            | ("tokio", "UnixListener", "bind", None)
            | ("async_std", "TcpStream", _, Some("shutdown"))
    )
}

/// How an operation gets to its worst effect.
struct Found<'e> {
    /// The callee whose error is dropped, as written.
    operation: String,
    /// The `CALLS` edge to it, and whether the edge is one of several guesses.
    call: (&'e str, CallResolution),
    effect: DroppedEffect,
    /// The cataloged call.
    api_call: &'e EffectRow,
    hop: usize,
    witness: Vec<PanicWitnessStep>,
}

impl Found<'_> {
    /// Worst effect first, then nearest; the rest settles ties.
    fn rank(&self) -> (DroppedEffect, usize, CallKey<'_>, &str) {
        (self.effect, self.hop, call_key(self.api_call), self.call.0)
    }
}

/// What the join reads: the graph, the functions and their effects.
struct Lane<'a, 'i> {
    graph: ReachGraph<'a, 'i>,
    functions: BTreeMap<&'a str, Function<'a>>,
    outbound: BTreeMap<&'a str, Vec<OutEdge<'a>>>,
    /// Cataloged calls of each function by the callee as written.
    effects: BTreeMap<String, BTreeMap<String, EffectRow>>,
    max_depth: usize,
}

impl<'a> Lane<'a, '_> {
    /// The function `caller` calls as `written` (a path, or the bare name of a
    /// method), or none when the graph does not say which. An `ambiguous` call,
    /// followed on request only, gives every candidate.
    fn targets(
        &self,
        caller: &str,
        written: &str,
        by_method: bool,
        spellings: &Spellings,
    ) -> Vec<OutEdge<'a>> {
        let last = written.rsplit("::").next().unwrap_or(written);
        let named: Vec<(OutEdge<'a>, &'a str)> = self
            .outbound
            .get(caller)
            .into_iter()
            .flatten()
            .filter_map(|edge| Some((*edge, self.functions.get(edge.0)?.name)))
            .filter(|(_, name)| name.rsplit("::").next() == Some(last))
            .filter(|((id, _, _), _)| written.contains("::") || self.is_method(id) == by_method)
            .collect();
        let one_spelling = if by_method {
            spellings.one_receiver(last)
        } else {
            spellings.one_path(last)
        };
        if one_spelling && let [(only, _)] = named.as_slice() {
            return vec![*only];
        }
        // An unproven receiver links every method of that name, so all such
        // calls share their candidates. Paths do so only if written alike.
        let guesses = named
            .iter()
            .all(|((_, _, resolution), _)| *resolution == CallResolution::Ambiguous);
        if guesses && (by_method || one_spelling) {
            return named.into_iter().map(|(edge, _)| edge).collect();
        }
        // Several calls share the name: only a path that says which will do.
        let path = ["crate::", "self::"]
            .iter()
            .find_map(|head| written.strip_prefix(head))
            .unwrap_or(written);
        if !path.contains("::") || path.starts_with("super::") || path.starts_with("Self::") {
            return Vec::new();
        }
        let mut exact = named.iter().filter(|(_, name)| {
            name.strip_suffix(path)
                .is_some_and(|head| head.is_empty() || head.ends_with("::"))
        });
        match (exact.next(), exact.next()) {
            (Some((edge, _)), None) => vec![*edge],
            _ => Vec::new(),
        }
    }

    fn is_method(&self, id: &str) -> bool {
        matches!(
            self.graph.nodes.get(id),
            Some(GraphRecord::Node { symbol_kind: Some(kind), .. }) if kind == "method"
        )
    }

    /// The cataloged call of `caller` that is written as `path`.
    fn direct(&self, caller: &str, path: &str) -> Option<&EffectRow> {
        self.effects.get(caller)?.get(path)
    }

    /// The worst effect the function behind `edge` reaches, nearest first
    /// within a kind.
    fn effect_below(
        &self,
        operation: &str,
        (target, edge, resolution): OutEdge<'a>,
        wanted: &[DroppedEffect],
    ) -> Option<Found<'_>> {
        let walk: Walk<'a> = walk(target, &self.outbound, self.max_depth.checked_sub(1)?);
        let (effect, hop, _, api_call) = walk
            .visited
            .iter()
            .flat_map(|(id, (hop, _))| {
                let calls = self.effects.get(*id).into_iter().flat_map(BTreeMap::values);
                calls.filter_map(move |call| {
                    Some((DroppedEffect::of(call)?, *hop, call_key(call), call))
                })
            })
            .filter(|(effect, ..)| is_wanted(*effect, wanted))
            .min_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)))?;
        Some(Found {
            operation: operation.to_owned(),
            call: (edge, resolution),
            effect,
            api_call,
            hop: hop + 1,
            witness: witness_chain(&api_call.record_id, &walk.visited, &self.graph.nodes),
        })
    }

    /// Whether `drop` in `caller` is a dropped error, and of what.
    fn judge(
        &self,
        caller: &str,
        drop: &Drop<'_>,
        source: &str,
        spellings: &Spellings,
        wanted: &[DroppedEffect],
        parser: &mut Parser,
    ) -> Judged<'_> {
        let unknown = match drop.needs {
            Needs::Nothing | Needs::Items => Judged::NoKnownEffect,
            Needs::Result | Needs::ResultItems => Judged::NotADrop,
        };
        let at_api = |operation: String, api_call| match DroppedEffect::of(api_call) {
            Some(effect) if is_wanted(effect, wanted) => Judged::Row(Found {
                operation,
                call: (&api_call.call_edge_record_id, CallResolution::Resolved),
                effect,
                api_call,
                hop: 0,
                witness: Vec::new(),
            }),
            _ => Judged::NotWanted,
        };
        if matches!(drop.needs, Needs::Items | Needs::ResultItems) {
            return match chain(drop.operation, source) {
                Some((path, methods))
                    if methods.iter().all(|name| ITEM_ADAPTERS.contains(name)) =>
                {
                    self.direct(caller, &path)
                        .filter(|effect| effect.api.ends_with("fs::read_dir"))
                        .map_or(unknown, |effect| at_api(path, effect))
                }
                _ => unknown,
            };
        }
        let Some((call, awaited)) = carried_call(drop.operation, source) else {
            return unknown;
        };
        let (written, method) = match (method_call(call, source), callee(call)) {
            (Some((_, name, _)), _) => (format!(".{name}"), Some(name)),
            (None, Some(path)) => (compact_path(text(path, source)), None),
            (None, None) => return unknown,
        };
        let root = chain(call, source).map(|(path, _)| path);
        if let Some(root) = root
            && let Some(effect) = self.direct(caller, &root)
            && api_returns_result(&effect.api, method)
        {
            if drop.needs == Needs::Result && !awaited && api_returns_future(&effect.api, method) {
                return Judged::NotADrop;
            }
            let operation =
                method.map_or_else(|| root.clone(), |name| format!("{root}(..).{name}"));
            return at_api(operation, effect);
        }
        let name = written.trim_start_matches('.');
        let mut targets = self.targets(caller, name, method.is_some(), spellings);
        if targets.is_empty() {
            return unknown;
        }
        if drop.needs == Needs::Result {
            targets.retain(|edge| self.returns_result(edge.0, awaited, parser));
            if targets.is_empty() {
                return Judged::NotADrop;
            }
        }
        let worst = |wanted| {
            targets
                .iter()
                .filter_map(|edge| self.effect_below(&written, *edge, wanted))
                .min_by(|a, b| a.rank().cmp(&b.rank()))
        };
        match worst(wanted) {
            Some(found) => Judged::Row(found),
            None if worst(&[]).is_some() => Judged::NotWanted,
            None => Judged::NoKnownEffect,
        }
    }

    /// Whether a call of `target` gives a `Result`: its signature says so, and
    /// the call is `awaited` if it is an `async fn`.
    fn returns_result(&self, target: &str, awaited: bool, parser: &mut Parser) -> bool {
        let body = self.functions.get(target).and_then(|f| f.body);
        let body = body.map(spaced);
        let body = body.as_deref();
        let Some(syntax) = body.and_then(|body| parse_rust(parser, body)) else {
            return false;
        };
        syntax
            .tree
            .root_node()
            .named_child(0)
            .filter(|item| awaited || !shapes::is_async(*item))
            .and_then(|item| item.child_by_field_name("return_type"))
            .map(|ty| ty.child_by_field_name("type").unwrap_or(ty))
            .zip(body)
            .is_some_and(|(ty, body)| {
                compact_path(text(ty, body)).rsplit("::").next() == Some("Result")
            })
    }
}

type CallKey<'e> = (&'e str, Option<usize>, &'e str, &'e str);

fn call_key(call: &EffectRow) -> CallKey<'_> {
    (
        &call.repo_relative_path,
        call.span.map(|span| span.start_byte),
        &call.api,
        &call.call_edge_record_id,
    )
}

fn is_wanted(effect: DroppedEffect, wanted: &[DroppedEffect]) -> bool {
    wanted.is_empty() || wanted.contains(&effect)
}

/// Every cataloged call of the store, by function and callee as written.
fn effects_by_function(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    repo: Option<&str>,
) -> BTreeMap<String, BTreeMap<String, EffectRow>> {
    let mut by_function: BTreeMap<String, BTreeMap<String, EffectRow>> = BTreeMap::new();
    let options = EffectsOptions {
        repo,
        kinds: &FALLIBLE_KINDS,
        include_tests: true,
        limit: usize::MAX,
        ..EffectsOptions::default()
    };
    // Every error is an absence here: then no function has an effect.
    for row in effects(records, index, &options).map_or_else(|_| Vec::new(), |found| found.rows) {
        by_function
            .entry(row.record_id.clone())
            .or_default()
            .insert(compact_path(&row.written_callee), row);
    }
    by_function
}

/// One drop, joined with what its operation does.
enum Judged<'e> {
    /// Not shown to be a dropped error at all.
    NotADrop,
    /// A dropped error without a known effect.
    NoKnownEffect,
    /// Its effects are not among the kinds asked for.
    NotWanted,
    Row(Found<'e>),
}

/// Lists where the error of a file, process or socket operation is dropped.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`DroppedErrorsError`] for each typed absence, and for a `from` name that
/// several functions share.
pub fn dropped_errors(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &DroppedErrorsOptions<'_>,
) -> Result<DroppedErrorsReport, DroppedErrorsError> {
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
    let (false, Some(mut parser)) = (functions.is_empty(), rust_parser()) else {
        return Err(DroppedErrorsError::NoRustFunctions);
    };
    let under = |function: &Function<'_>| {
        options
            .under
            .is_none_or(|prefix| path_is_under_prefix(function.path, prefix))
    };
    if let Some(prefix) = options.under
        && !functions.values().any(under)
    {
        return Err(DroppedErrorsError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }
    let anchor = options
        .from
        .map(|handle| find_function(&functions, handle).map_err(|e| lookup_error(e, handle)))
        .transpose()?;
    let lane = Lane {
        outbound: graph.outbound(records, options.include_ambiguous),
        effects: effects_by_function(records, index, options.repo),
        graph,
        functions,
        max_depth: options.max_depth,
    };
    let reached = anchor.map(|start| walk(start, &lane.outbound, options.max_depth));

    let mut report = DroppedErrorsReport {
        order: ORDER,
        effect_counts: BTreeMap::new(),
        loss_counts: BTreeMap::new(),
        no_known_effect_count: 0,
        unjudged_count: 0,
        test_drop_count: 0,
        unreadable_function_count: 0,
        total_row_count: 0,
        limit: options.limit,
        truncated: false,
        from: None,
        rows: Vec::new(),
        corpus_mode: "head_anchored",
        disclaimer: DROPPED_ERRORS_DISCLAIMER,
    };
    for (id, function) in &lane.functions {
        let hop = reached.as_ref().map(|walk| walk.visited.get(id));
        if !under(function) || hop == Some(None) {
            continue;
        }
        let reach = reached.as_ref().zip(hop.flatten()).map(|(walk, (hop, _))| {
            EffectReach::of_witness(*hop, witness_chain(id, &walk.visited, &lane.graph.nodes))
        });
        read_function(
            &lane,
            id,
            function,
            reach.as_ref(),
            options,
            &mut parser,
            &mut report,
        );
    }
    let depth_capped = reached.as_ref().is_some_and(|walk| walk.depth_capped);
    if report.rows.is_empty() {
        return Err(DroppedErrorsError::NoDroppedErrors {
            no_known_effect_count: report.no_known_effect_count,
            unjudged_count: report.unjudged_count,
            test_drop_count: report.test_drop_count,
            depth_capped,
        });
    }
    for row in &mut report.rows {
        row.repository_id = index.owner_of(&row.record_id).map(str::to_owned);
        *report.effect_counts.entry(row.effect).or_default() += 1;
        *report.loss_counts.entry(row.loss).or_default() += 1;
    }
    report.rows.sort_by(|a, b| row_key(a).cmp(&row_key(b)));
    report.total_row_count = report.rows.len();
    report.truncated = report.rows.len() > options.limit;
    report.rows.truncate(options.limit);
    report.from = anchor.zip(reached.as_ref()).map(|(id, walk)| EffectAnchor {
        record_id: id.to_owned(),
        symbol_name: lane
            .functions
            .get(id)
            .map_or_else(String::new, |f| f.name.to_owned()),
        reached_function_count: walk.visited.len(),
        max_depth: options.max_depth,
        depth_capped,
        traversal: EffectAnchor::traversal(options.include_ambiguous),
    });
    Ok(report)
}

/// A stored body that parses: storing it without spaces turns the type in
/// `id: ::krate::Id` into `id:::krate::Id`.
pub(super) fn spaced(body: &str) -> Cow<'_, str> {
    if body.contains(":::") {
        Cow::Owned(body.replace(":::", ": ::"))
    } else {
        Cow::Borrowed(body)
    }
}

/// Adds the drops of one function to `report`.
fn read_function<'a>(
    lane: &Lane<'a, '_>,
    id: &'a str,
    function: &Function<'a>,
    reach: Option<&EffectReach>,
    options: &DroppedErrorsOptions<'_>,
    parser: &mut Parser,
    report: &mut DroppedErrorsReport,
) {
    let source = function.body.map(spaced).unwrap_or_default();
    let source = source.as_ref();
    let Some(syntax) = parse_rust(parser, source)
        .filter(|syntax| !source.is_empty() && !syntax.tree.root_node().has_error())
    else {
        report.unreadable_function_count += 1;
        return;
    };
    let found = drops(syntax.tree.root_node(), source);
    let spellings = Spellings::of(syntax.tree.root_node(), source);
    let left_out = function.is_test && !options.include_tests;
    if !left_out {
        report.unjudged_count += found.unjudged;
    }
    let mut site_ordinal = 0;
    for drop in &found.drops {
        let judged = lane.judge(id, drop, source, &spellings, options.effects, parser);
        if matches!(judged, Judged::NotADrop) {
            continue;
        }
        let ordinal = site_ordinal;
        site_ordinal += 1;
        if left_out {
            report.test_drop_count += 1;
            continue;
        }
        let found = match judged {
            Judged::Row(found) => found,
            Judged::NoKnownEffect => {
                report.no_known_effect_count += 1;
                continue;
            }
            Judged::NotADrop | Judged::NotWanted => continue,
        };
        if options.loss.is_some_and(|wanted| wanted != drop.loss) {
            continue;
        }
        let ambiguous = Some(CallResolution::Ambiguous.as_str());
        let by_guess = found.call.1 == CallResolution::Ambiguous
            || found.witness.iter().any(|s| s.via_resolution == ambiguous);
        report.rows.push(DroppedErrorRow {
            effect: found.effect.as_str(),
            loss: drop.loss.as_str(),
            dropped_by: drop.dropped_by,
            operation: found.operation,
            call_edge_record_id: found.call.0.to_owned(),
            api: found.api_call.api.clone(),
            hop: found.hop,
            path_resolution: if by_guess { "ambiguous" } else { "resolved" },
            witness: found.witness,
            effect_edge_record_id: found.api_call.call_edge_record_id.clone(),
            record_id: id.to_owned(),
            symbol_name: function.name.to_owned(),
            role: function.role,
            repo_relative_path: function.path.to_owned(),
            span: function.span,
            site_ordinal: ordinal,
            site_span_absent_reason: "stored_body_has_no_line_numbers",
            reach: reach.cloned(),
            repository_id: None,
        });
    }
}

type RowKey<'a> = (
    Option<usize>,
    &'a str,
    usize,
    &'a str,
    Option<usize>,
    &'a str,
    &'a str,
    usize,
);

fn row_key(row: &DroppedErrorRow) -> RowKey<'_> {
    let severity = DroppedEffect::ALL.map(DroppedEffect::as_str);
    let severity = severity.iter().position(|name| *name == row.effect);
    // "silent" sorts after "replaced" as text, and is the worse one.
    let loss = if row.loss == ErrorLoss::Silent.as_str() {
        ""
    } else {
        row.loss
    };
    (
        severity,
        loss,
        row.hop,
        &row.repo_relative_path,
        row.span.map(|span| span.start_byte),
        &row.symbol_name,
        &row.record_id,
        row.site_ordinal,
    )
}
