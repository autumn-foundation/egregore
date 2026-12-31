//! `eg query async-blocking`: which async functions stop their executor
//! thread, and through which calls.
//!
//! An async runtime polls many tasks on a few threads. A task that sleeps,
//! waits for a child process or reads a socket the synchronous way holds its
//! thread, and every other task on it waits too. The compiler accepts this,
//! and the line that blocks is often not in the async function but some calls
//! below it, in synchronous code that is fine everywhere else.
//!
//! This lane reads each stored body and says which thread every call in it
//! runs on ([`regions`]): an async worker, the thread of the caller, a thread
//! that may block (`spawn_blocking(..)`), or not known. From each call on an
//! async worker it follows the call graph through synchronous functions to the
//! nearest API that blocks. Such a call is one row: it is the one to move to
//! `spawn_blocking`, or to replace with its async twin.
//!
//! The walk stops at async functions. What they do wrong is a row of their
//! own, so one blocking call is not repeated for everything that awaits it.
//!
//! Order is byte-stable: kind, hop, path, function start, function name,
//! context, operation, record ID, edge ID.

mod lazy;
pub(super) mod regions;

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::Node;

use self::regions::{
    AsyncContext, Call, Class, ClosureUse, Shape, Site, function_item, last_name, parameters, read,
};
use super::dropped_errors::{callee, method_call, spaced, text};
use super::effects::{
    Callee, EffectKind, EffectsError, FileKey, Function, Imports, compact_path, declared_types,
    find_function, is_in_impl_header, may_be_rebound, read_imports, resolve_callee,
};
use super::near_clones::rust_parser;
use super::panic_reach::{OutEdge, PanicWitnessStep, ReachGraph, walk, witness_chain};
use super::who_imports::{is_segment_prefix, parse_query_path};
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, GraphRecord, SourceSpan};
use crate::languages::cross_file::split_crate_prefix;
use crate::languages::rust::file_module_path;
use crate::languages::rust_parse::parse_rust;

/// Default `--limit` for `eg query async-blocking`.
pub const ASYNC_BLOCKING_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query async-blocking`.
pub const ASYNC_BLOCKING_MAX_LIMIT: usize = 5000;

/// Default `--max-depth` of the walk from an async call to a blocking API.
pub const ASYNC_BLOCKING_DEFAULT_MAX_DEPTH: usize = 12;

/// Maximum accepted `--max-depth` of that walk.
pub const ASYNC_BLOCKING_MAX_DEPTH: usize = 32;

/// The lane's standing disclaimer, carried on every answer.
pub const ASYNC_BLOCKING_DISCLAIMER: &str = "Leads, not proof: a row says async Rust code calls \
     something whose source reaches a blocking API, not how long it blocks or that the call runs. \
     A short file read at startup is harmless; the same read per request may not be. A function \
     without a row is not proven free of blocking calls: locks, channels, long computations, \
     methods on existing handles (`file.read_to_end`), closures inside macros such as `select!`, \
     trait-object dispatch and dependencies are outside this lane; name a dependency's entry \
     points with --also.";

const ORDER: &str = "kind (block_on, sleep, process, network, fs_write, fs_read), hop asc, \
     repo_relative_path asc, function start asc, symbol_name asc, context asc, operation asc, \
     record_id asc, call_edge_record_id asc";

/// What the thread waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlockingKind {
    /// Another future, polled to its end on this thread. Tokio panics here.
    BlockOn,
    /// Time.
    Sleep,
    /// A child process.
    Process,
    /// A socket or a name lookup.
    Network,
    /// A write to the file system.
    FsWrite,
    /// A read from the file system.
    FsRead,
}

impl BlockingKind {
    /// Every kind, in answer order.
    pub const ALL: [Self; 6] = [
        Self::BlockOn,
        Self::Sleep,
        Self::Process,
        Self::Network,
        Self::FsWrite,
        Self::FsRead,
    ];

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BlockOn => "block_on",
            Self::Sleep => "sleep",
            Self::Process => "process",
            Self::Network => "network",
            Self::FsWrite => "fs_write",
            Self::FsRead => "fs_read",
        }
    }

    /// Functions of this kind that the `effects` catalog does not hold.
    const fn extra_apis(self) -> &'static [&'static str] {
        match self {
            Self::BlockOn => &[
                "async_std::task::block_on",
                "futures::executor::block_on",
                "futures_executor::block_on",
                "pollster::block_on",
                "smol::block_on",
            ],
            Self::Sleep => &[
                "std::thread::park",
                "std::thread::park_timeout",
                "std::thread::sleep",
                "std::thread::sleep_until",
            ],
            Self::Process | Self::Network | Self::FsWrite | Self::FsRead => &[],
        }
    }

    /// The kind of a function by its full path, or `None` when it is not known
    /// to block.
    fn of_api(api: &str) -> Option<Self> {
        if let Some(kind) = Self::ALL
            .into_iter()
            .find(|kind| kind.extra_apis().contains(&api))
        {
            return Some(kind);
        }
        if api.starts_with("reqwest::blocking::") {
            return Some(Self::Network);
        }
        // The effects catalog holds the async twins too, which do not block.
        if !api.starts_with("std::") {
            return None;
        }
        if BUILDERS
            .iter()
            .any(|builder| builder.made_by.contains(&api))
        {
            return None;
        }
        match EffectKind::of_path(api)? {
            EffectKind::FsWrite => Some(Self::FsWrite),
            EffectKind::FsRead => Some(Self::FsRead),
            // `bind` returns at once.
            EffectKind::Network => api.contains("::connect").then_some(Self::Network),
            EffectKind::Process | EffectKind::Env | EffectKind::Clock | EffectKind::Exit => None,
        }
    }

    /// Whether some function known to block could be `written`, were its
    /// missing leading segments imported.
    fn could_be(written: &str) -> bool {
        ["std::", "std::os::unix::"]
            .into_iter()
            .any(|head| Self::of_api(&format!("{head}{written}")).is_some())
            && written.contains("::")
    }
}

/// A caller-supplied `KIND=PATH` rule: every call at or below `PATH` blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockingRule {
    kind: BlockingKind,
    segments: Vec<String>,
}

impl BlockingRule {
    /// Parses `network=postgres::Client` or `fs_read=memmap2`.
    ///
    /// # Errors
    ///
    /// A message naming the accepted shape, for a missing `=`, an unknown kind
    /// or a malformed path.
    pub fn parse(text: &str) -> Result<Self, String> {
        let shape = || {
            format!(
                "expected KIND=PATH with KIND one of {} and PATH like postgres::Client",
                BlockingKind::ALL.map(BlockingKind::as_str).join(", ")
            )
        };
        let (kind, path) = text.split_once('=').ok_or_else(shape)?;
        let kind = BlockingKind::ALL
            .into_iter()
            .find(|k| k.as_str() == kind)
            .ok_or_else(shape)?;
        let segments = parse_query_path(path).map_err(|_| shape())?;
        Ok(Self { kind, segments })
    }

    fn matches(&self, path: &str) -> bool {
        let rule: Vec<&str> = self.segments.iter().map(String::as_str).collect();
        let path: Vec<&str> = path.split("::").collect();
        is_segment_prefix(&rule, &path)
    }
}

/// Options for [`async_blocking`].
#[derive(Debug, Clone, Copy)]
pub struct AsyncBlockingOptions<'a> {
    /// Restrict functions to one repository record ID.
    pub repo: Option<&'a str>,
    /// Kinds to report; empty means all.
    pub kinds: &'a [BlockingKind],
    /// Extra entry points, tried after the catalog.
    pub also: &'a [BlockingRule],
    /// Keep only async functions under this repo-relative path prefix.
    pub under: Option<&'a str>,
    /// Read this one function (exact name or record ID) alone, and as if its
    /// body ran on an async worker thread.
    pub entry: Option<&'a str>,
    /// Hop bound of the walk to a blocking API; 0 reads the async code only.
    pub max_depth: usize,
    /// Let the walk follow `ambiguous` `CALLS` edges too.
    pub include_ambiguous: bool,
    /// Report test-role functions as well.
    pub include_tests: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for AsyncBlockingOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            kinds: &[],
            also: &[],
            under: None,
            entry: None,
            max_depth: ASYNC_BLOCKING_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            include_tests: false,
            limit: ASYNC_BLOCKING_DEFAULT_LIMIT,
        }
    }
}

/// One call in async code that blocks the thread.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct AsyncBlockingRow {
    /// What the thread waits for (see [`BlockingKind`]): the worst kind the
    /// call reaches.
    pub kind: &'static str,
    /// The async code that makes the call: `async_fn`, `async_block`,
    /// `async_closure`, `poll_fn`, or `entry` for a synchronous `entry`
    /// function.
    pub context: &'static str,
    /// Every kind the call reaches within `max_depth`, `kind` included and
    /// whatever `kinds` asked for, in answer order.
    pub reached_kinds: Vec<&'static str>,
    /// The callee as written in the async code: the call to move off the
    /// worker thread.
    pub operation: String,
    /// Calls written this way in this context.
    pub site_count: usize,
    /// The blocking API it reaches.
    pub api: String,
    /// Calls between the async code and `api`; 0 when it calls it itself.
    pub hop: usize,
    /// `resolved` when every followed edge is resolved, else `ambiguous`.
    pub path_resolution: &'static str,
    /// Shortest call chain below the async code, empty at hop 0. The last
    /// function calls `api`.
    pub witness: Vec<PanicWitnessStep>,
    /// Record ID of the `CALLS` edge to the first function of `witness`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_edge_record_id: Option<String>,
    /// Record ID of the function that holds the async code.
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
    /// Why the row has no span of the call itself.
    pub site_span_absent_reason: &'static str,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Deterministic async-blocking report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct AsyncBlockingReport {
    /// Documented row order.
    pub order: &'static str,
    /// Rows per kind before truncation; kinds without a row are left out.
    pub kind_counts: BTreeMap<&'static str, usize>,
    /// Functions with a row before truncation.
    pub function_count: usize,
    /// Rows before truncation.
    pub total_row_count: usize,
    /// What was read and left out.
    #[serde(flatten)]
    pub coverage: AsyncBlockingCoverage,
    /// Edges the walk followed.
    pub traversal: &'static str,
    /// Hop bound of the walk.
    pub max_depth: usize,
    /// The limit applied.
    pub limit: usize,
    /// Whether `rows` was cut at `limit`.
    pub truncated: bool,
    /// The rows.
    pub rows: Vec<AsyncBlockingRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// What the lane read, and what it left out. An empty answer means little when
/// the counts below the first are high.
#[derive(serde::Serialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsyncBlockingCoverage {
    /// Functions in scope that hold async code, test code left out unless
    /// asked for.
    pub async_function_count: usize,
    /// Blocking calls that async code already moves to a thread that may
    /// block.
    pub offloaded_call_count: usize,
    /// Blocking calls in a closure that something unknown calls.
    pub unjudged_call_count: usize,
    /// Calls that may block, but whose callee or thread the source does not
    /// prove.
    pub unproven_call_count: usize,
    /// Macros in async code whose calls are not read, because a closure or an
    /// `async` block among them, as `select!` often has, hides where they run.
    pub unread_macro_count: usize,
    /// Rows left out because their function is test code.
    pub test_row_count: usize,
    /// Calls whose walk stopped at `max_depth` before it found anything.
    pub depth_capped_call_count: usize,
    /// Functions in scope whose stored body is missing or does not parse.
    pub unreadable_function_count: usize,
}

/// Typed absences of the async-blocking lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum AsyncBlockingError {
    /// The graph holds no Rust function in scope.
    #[error("no Rust function or method in scope")]
    NoRustFunctions,
    /// `under` matches no Rust function's file.
    #[error("no Rust function under '{prefix}'")]
    ScopeNotFound {
        /// The prefix searched.
        prefix: String,
    },
    /// `entry` names no live function.
    #[error("no live Rust function named '{handle}'")]
    SymbolNotFound {
        /// The handle searched.
        handle: String,
    },
    /// `entry` names several live functions.
    #[error("'{handle}' names {} functions; pass one record ID", candidates.len())]
    AmbiguousSymbol {
        /// The handle searched.
        handle: String,
        /// Record IDs of every match, sorted.
        candidates: Vec<String>,
    },
    /// No function in scope holds async code.
    #[error("no async Rust code in scope ({unreadable_function_count} function(s) not readable)")]
    NoAsyncCode {
        /// See [`AsyncBlockingCoverage::unreadable_function_count`].
        unreadable_function_count: usize,
    },
    /// Async code is in scope and no call in it is known to block.
    #[error(
        "none of {} function(s) with async code makes a matching blocking call{}",
        coverage.async_function_count,
        if *.ambiguous_calls_followed {
            ""
        } else {
            "; ambiguous calls were not followed, --include-ambiguous does"
        }
    )]
    NoBlockingCalls {
        /// What was read and left out.
        coverage: AsyncBlockingCoverage,
        /// Whether the walk followed `ambiguous` edges.
        ambiguous_calls_followed: bool,
    },
}

impl AsyncBlockingError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoRustFunctions => "no_rust_functions",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::SymbolNotFound { .. } => "no_match",
            Self::AmbiguousSymbol { .. } => "ambiguous_symbol",
            Self::NoAsyncCode { .. } => "no_async_code",
            Self::NoBlockingCalls { .. } => "no_blocking_calls",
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
            | Self::NoAsyncCode { .. }
            | Self::NoBlockingCalls { .. } => 2,
        }
    }
}

/// What one call does by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fact {
    /// It calls this blocking API.
    Blocks(BlockingKind, String),
    /// It may call one: the imports do not say.
    Unproven,
    /// Nothing known.
    Quiet,
}

/// Reads the calls of one function against its file's imports.
struct CallReader<'r, 'a> {
    function: &'r Function<'a>,
    file: FileKey<'r>,
    imports: &'r Imports<'a>,
    also: &'r [BlockingRule],
    /// Last names of the functions this one calls that return a builder, with
    /// the type.
    makers: &'r BTreeSet<(&'static str, &'a str)>,
    source: &'r str,
    /// The root of the tree of `source`.
    root: Node<'r>,
    /// The function's own node.
    item: Node<'r>,
    /// The types that `source` declares, read when a path first asks.
    declared: OnceCell<BTreeSet<&'r str>>,
}

/// A type that does nothing until one of its methods is called.
struct Builder {
    /// Its path: what a function returns, or a parameter is, to be one.
    ty: &'static str,
    /// The functions that make one.
    made_by: &'static [&'static str],
    kind: BlockingKind,
    /// The methods that block, with the API they are.
    finished_by: &'static [(&'static str, &'static str)],
}

const BUILDERS: [Builder; 4] = [
    Builder {
        ty: "std::process::Command",
        made_by: &["std::process::Command::new"],
        kind: BlockingKind::Process,
        // `spawn()?` in between leaves a `Child`.
        finished_by: &[
            ("output", "std::process::Command::output"),
            ("status", "std::process::Command::status"),
            ("wait", "std::process::Child::wait"),
            ("wait_with_output", "std::process::Child::wait_with_output"),
        ],
    },
    Builder {
        ty: "std::fs::OpenOptions",
        made_by: &["std::fs::OpenOptions::new", "std::fs::File::options"],
        kind: BlockingKind::FsWrite,
        finished_by: &[("open", "std::fs::OpenOptions::open")],
    },
    Builder {
        ty: "std::fs::DirBuilder",
        made_by: &["std::fs::DirBuilder::new"],
        kind: BlockingKind::FsWrite,
        finished_by: &[("create", "std::fs::DirBuilder::create")],
    },
    Builder {
        // The type in `ureq` 2; `ureq` 3 has a generic `RequestBuilder`.
        ty: "ureq::Request",
        made_by: &[
            "ureq::delete",
            "ureq::get",
            "ureq::head",
            "ureq::patch",
            "ureq::post",
            "ureq::put",
            "ureq::request",
        ],
        kind: BlockingKind::Network,
        finished_by: &[
            ("call", "ureq::Request::call"),
            ("send", "ureq::Request::send"),
            ("send_bytes", "ureq::Request::send_bytes"),
            ("send_empty", "ureq::RequestBuilder::send_empty"),
            ("send_form", "ureq::Request::send_form"),
            ("send_json", "ureq::Request::send_json"),
            ("send_string", "ureq::Request::send_string"),
        ],
    },
];

/// How many variables are followed from a method call to the builder it is
/// made on.
const MAX_VARIABLES_FOLLOWED: usize = 4;

impl CallReader<'_, '_> {
    fn kind_of(&self, api: &str) -> Option<BlockingKind> {
        BlockingKind::of_api(api).or_else(|| {
            self.also
                .iter()
                .find(|rule| rule.matches(api))
                .map(|rule| rule.kind)
        })
    }

    fn read(&self, call: &Call<'_, '_>) -> Fact {
        match call {
            Call::Node(call) => self.read_node(*call),
            Call::Path(path) => self.read_path(path),
        }
    }

    fn read_node(&self, call: Node<'_>) -> Fact {
        if let Some((receiver, name, arguments)) = method_call(call, self.source) {
            return match name {
                "block_on" if arguments.len() == 1 => {
                    Fact::Blocks(BlockingKind::BlockOn, "block_on".to_owned())
                }
                "to_socket_addrs" if arguments.is_empty() => Fact::Blocks(
                    BlockingKind::Network,
                    "std::net::ToSocketAddrs::to_socket_addrs".to_owned(),
                ),
                _ => self.finishes(receiver, name),
            };
        }
        callee(call).map_or(Fact::Quiet, |path| {
            self.read_path(&compact_path(text(path, self.source)))
        })
    }

    /// The full path of the function written `path`, when the source proves
    /// one.
    fn full_path(&self, path: &str) -> Option<String> {
        match resolve_callee(path, self.imports, self.file) {
            Callee::Imported(full, _) if !self.is_shadowed(path) => Some(full),
            Callee::Unbound if path.contains("::") => Some(path.to_owned()),
            _ => None,
        }
    }

    /// Whether the function may give the first name of `path` a meaning of its
    /// own: a bare name can be a local variable, the head of a path a type.
    fn is_shadowed(&self, path: &str) -> bool {
        match path.split_once("::") {
            None => may_be_rebound(self.root, self.source, path),
            Some((head, _)) => {
                is_in_impl_header(self.function, head)
                    || self
                        .declared
                        .get_or_init(|| declared_types(self.root, self.source))
                        .contains(head)
            }
        }
    }

    /// What a call of the function written `path` does.
    fn read_path(&self, path: &str) -> Fact {
        let api = match resolve_callee(path, self.imports, self.file) {
            Callee::Imported(api, _) => api,
            Callee::Unbound => path.trim_start_matches("::").to_owned(),
            Callee::Conflicting(paths) => {
                return if paths.iter().any(|path| self.kind_of(path).is_some()) {
                    Fact::Unproven
                } else {
                    Fact::Quiet
                };
            }
            Callee::Unreadable => return Fact::Unproven,
        };
        let Some(kind) = self.kind_of(&api) else {
            return if api == path && BlockingKind::could_be(path) {
                Fact::Unproven
            } else {
                Fact::Quiet
            };
        };
        if self.is_shadowed(path) {
            Fact::Unproven
        } else {
            Fact::Blocks(kind, api)
        }
    }

    /// What the method `name` of `receiver` does, when that is a builder.
    fn finishes(&self, receiver: Node<'_>, name: &str) -> Fact {
        BUILDERS
            .iter()
            .find_map(|builder| {
                let (_, api) = builder
                    .finished_by
                    .iter()
                    .find(|(finisher, _)| *finisher == name)?;
                self.is_built_by(builder, receiver, MAX_VARIABLES_FOLLOWED)
                    .then(|| Fact::Blocks(builder.kind, (*api).to_owned()))
            })
            .unwrap_or(Fact::Quiet)
    }

    /// Whether `value` is a `builder` or comes from one: a method chain or
    /// variable that starts at `Command::new(..)`, at a function that returns
    /// a `Command`, or at a parameter of that type.
    fn is_built_by(&self, builder: &Builder, mut value: Node<'_>, variables: usize) -> bool {
        loop {
            let inner = match value.kind() {
                "parenthesized_expression" | "try_expression" => value.named_child(0),
                "reference_expression" => value.child_by_field_name("value"),
                "call_expression" => match method_call(value, self.source) {
                    Some((receiver, _, _)) => Some(receiver),
                    None => return callee(value).is_some_and(|path| self.makes(builder, path)),
                },
                "identifier" => {
                    let name = text(value, self.source);
                    return variables > 0 && self.is_variable_of(builder, name, variables - 1);
                }
                _ => None,
            };
            let Some(inner) = inner else { return false };
            value = inner;
        }
    }

    /// Whether the function written `path` returns a `builder`.
    fn makes(&self, builder: &Builder, path: Node<'_>) -> bool {
        let path = compact_path(text(path, self.source));
        let full = self.full_path(&path);
        let name = last_name(full.as_deref().unwrap_or(&path));
        self.makers.contains(&(builder.ty, name))
            || match resolve_callee(&path, self.imports, self.file) {
                Callee::Imported(api, _) => builder.made_by.contains(&api.as_str()),
                Callee::Unbound => builder.made_by.contains(&path.trim_start_matches("::")),
                Callee::Conflicting(_) | Callee::Unreadable => false,
            }
    }

    /// Whether everything that `name` stands for in this function is a
    /// `builder`.
    fn is_variable_of(&self, builder: &Builder, name: &str, variables: usize) -> bool {
        let mut found = false;
        for (pattern, ty) in parameters(self.item) {
            if text(pattern, self.source) == name {
                let ty = text(ty, self.source).trim_start_matches('&').trim_start();
                let ty = ty.strip_prefix("mut ").unwrap_or(ty).trim();
                if named_type(ty, self.imports, self.file).as_deref() != Some(builder.ty) {
                    return false;
                }
                found = true;
            }
        }
        let mut pending = vec![self.item];
        while let Some(node) = pending.pop() {
            if node.kind() == "let_declaration"
                && let Some(pattern) = node.child_by_field_name("pattern")
                && text(pattern, self.source) == name
            {
                if !node
                    .child_by_field_name("value")
                    .is_some_and(|value| self.is_built_by(builder, value, variables))
                {
                    return false;
                }
                found = true;
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        found
    }
}

/// The full path of the type written `ty`, when the source proves it.
fn named_type(ty: &str, imports: &Imports<'_>, file: FileKey<'_>) -> Option<String> {
    let ty = compact_path(ty);
    match resolve_callee(&ty, imports, file) {
        Callee::Imported(path, _) => Some(path),
        Callee::Unbound => Some(ty.trim_start_matches("::").to_owned()),
        Callee::Conflicting(_) | Callee::Unreadable => None,
    }
}

/// Whether a call is one of a given function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    Is,
    /// The source does not say.
    MayBe,
    IsNot,
}

/// How the call of the full path `path` fits the function `name`.
fn fit(path: &str, name: &str) -> Fit {
    let mut inner = path;
    while let Some((_, rest)) = inner
        .split_once("::")
        .filter(|(head, _)| matches!(*head, "crate" | "self" | "super"))
    {
        inner = rest;
    }
    let ends_with = |long: &str, short: &str| {
        long.strip_suffix(short)
            .is_some_and(|head| head.is_empty() || head.ends_with("::"))
    };
    if ends_with(name, inner) && (inner.contains("::") || path.starts_with("crate::")) {
        Fit::Is
    } else if inner.len() < path.len() || inner.starts_with("Self::") || ends_with(inner, name) {
        // A re-export, a relative path, or the crate's own name in front.
        Fit::MayBe
    } else {
        Fit::IsNot
    }
}

/// The module that holds `function`, by its name. `None` when the name does not
/// say, as in `store::Load for store::Page::load`.
fn module_of<'a>(function: &Function<'a>, is_method: bool) -> Option<&'a str> {
    let name = function.name;
    if name.contains([' ', '<']) {
        return None;
    }
    let parent = |name: &'a str| name.rsplit_once("::").map_or("", |(parent, _)| parent);
    let owner = parent(name);
    Some(if is_method { parent(owner) } else { owner })
}

/// The one name that a function called by `path` from `module` has, when the
/// path starts at the crate or at a module. `root` is the module path that the
/// names of the caller's crate start with.
fn spelled_out(path: &str, module: Option<&str>, root: &str) -> Option<String> {
    let (head, mut rest) = path.split_once("::")?;
    let mut module = match head {
        "crate" => root,
        "" | "Self" => return None,
        "self" => module?,
        "super" => module?.rsplit_once("::").map_or("", |(outer, _)| outer),
        _ => {
            rest = path;
            module?
        }
    };
    if head == "super" {
        while let Some(inner) = rest.strip_prefix("super::") {
            rest = inner;
            module = module.rsplit_once("::").map_or("", |(outer, _)| outer);
        }
    }
    Some(if module.is_empty() {
        rest.to_owned()
    } else {
        format!("{module}::{rest}")
    })
}

/// A function whose body was read.
struct Read {
    shape: Shape<Fact>,
    /// The full path that each site calls, when the source proves one.
    paths: Vec<Option<String>>,
    /// The thread of each region.
    classes: Vec<Class>,
}

/// One `CALLS` edge and the calls in the body that it stands for.
struct Placed<'a> {
    edge: OutEdge<'a>,
    /// The callee as written and how often, per thread that calls it.
    by_class: BTreeMap<Class, (String, usize)>,
}

/// The nearest blocking API below a function.
#[derive(Clone)]
struct Found {
    kind: BlockingKind,
    api: String,
    /// Hops below the function.
    hop: usize,
    witness: Vec<PanicWitnessStep>,
}

/// What the walk from one function found.
#[derive(Clone)]
struct Below {
    /// The worst kind asked for.
    found: Option<Found>,
    /// Every kind it reaches, asked for or not.
    kinds: BTreeSet<BlockingKind>,
    depth_capped: bool,
}

struct Lane<'a, 'i, 'o> {
    graph: ReachGraph<'a, 'i>,
    functions: BTreeMap<&'a str, Function<'a>>,
    read: BTreeMap<&'a str, Read>,
    /// Per function, its edges into functions that run on the same thread.
    placed: BTreeMap<&'a str, Vec<Placed<'a>>>,
    /// Edges that a synchronous function follows on its caller's thread.
    inline: BTreeMap<&'a str, Vec<OutEdge<'a>>>,
    /// Per directory with a `main.rs` below `src`, the module path that the
    /// names of that binary start with.
    crate_roots: BTreeMap<&'a str, String>,
    /// The name of every function outside of traits, with its package.
    items: BTreeSet<(Package<'i>, String)>,
    /// Functions that a trait declares or provides.
    in_traits: BTreeSet<&'a str>,
    index: &'i RepositoryIndex,
    options: &'o AsyncBlockingOptions<'o>,
}

/// A repository and the directory of a package in it.
type Package<'i> = (Option<&'i str>, String);

fn package_of<'i>(repo: Option<&'i str>, function: &Function<'_>) -> Package<'i> {
    (repo, split_crate_prefix(function.path).0)
}

/// See [`Lane::crate_roots`]: `src/server/main.rs` is a crate of its own, and
/// the names in it start with `server::`.
fn crate_roots<'a>(functions: &BTreeMap<&'a str, Function<'a>>) -> BTreeMap<&'a str, String> {
    functions
        .values()
        .filter_map(|function| {
            let directory = function.path.strip_suffix("/main.rs")?;
            let root = file_module_path(function.path).join("::");
            (!root.is_empty()).then_some((directory, root))
        })
        .collect()
}

fn is_method(graph: &ReachGraph<'_, '_>, id: &str) -> bool {
    matches!(
        graph.nodes.get(id),
        Some(GraphRecord::Node { symbol_kind: Some(kind), .. }) if kind == "method"
    )
}

impl<'a> Lane<'a, '_, '_> {
    /// What the names in the crate that holds the file `path` start with.
    fn crate_root(&self, path: &str) -> &str {
        let mut directory = path;
        while let Some((outer, _)) = directory.rsplit_once('/') {
            if let Some(root) = self.crate_roots.get(outer) {
                return root;
            }
            directory = outer;
        }
        ""
    }

    /// The calls of `caller` that its edge to `target` can stand for, and
    /// whether each is proven to be one.
    fn sites_of(
        &self,
        caller: &str,
        target: &str,
        edges: &[OutEdge<'a>],
    ) -> Vec<(&Site<Fact>, bool)> {
        let (Some(read), Some(function)) = (self.read.get(caller), self.functions.get(target))
        else {
            return Vec::new();
        };
        let name = last_name(function.name);
        let by_method = is_method(&self.graph, target);
        // The function that a call names from its crate or module down, if any:
        // a name that only ends the same way is another one.
        let spelled = |site: &Site<Fact>, path: &str| {
            let calling = self.functions.get(caller)?;
            // An import may stand in another module of the file.
            let is_relative = !path.starts_with("crate::");
            if is_relative && path != site.written {
                return None;
            }
            // Outside `src` a name leaves its modules out.
            let (_, file) = split_crate_prefix(calling.path);
            if file.first().is_none_or(|directory| directory != "src") {
                return None;
            }
            let module = module_of(calling, is_method(&self.graph, caller));
            let full = spelled_out(path, module, self.crate_root(calling.path))?;
            let package = package_of(self.index.owner_of(caller), calling);
            self.items
                .contains(&(package, full.clone()))
                .then_some(full)
        };
        let is_another = |path: &str| {
            edges
                .iter()
                .filter(|edge| edge.0 != target)
                .filter_map(|edge| self.functions.get(edge.0))
                .any(|other| fit(path, other.name) == Fit::Is)
        };
        let named: Vec<(&Site<Fact>, Fit)> = read
            .shape
            .sites
            .iter()
            .zip(&read.paths)
            .filter(|(site, _)| site.name == name)
            .filter(|(site, _)| site.by_method == by_method || site.written.contains("::"))
            .filter_map(|(site, path)| {
                let Some(path) = path.as_deref() else {
                    return Some((site, Fit::MayBe));
                };
                if let Some(full) = spelled(site, path) {
                    let is_target = full == function.name && !self.in_traits.contains(target);
                    return is_target.then_some((site, Fit::Is));
                }
                let fit = match fit(path, function.name) {
                    Fit::MayBe if is_another(path) => Fit::IsNot,
                    fit => fit,
                };
                Some((site, fit))
            })
            .collect();
        // One call that is the callee for sure rules out those that are not.
        let proven = named.iter().any(|(_, fit)| *fit == Fit::Is);
        named
            .into_iter()
            .filter(|(_, fit)| !proven || *fit != Fit::IsNot)
            .map(|(site, fit)| (site, fit == Fit::Is))
            .collect()
    }

    /// Finds the calls behind each edge of `caller`, and counts the edges
    /// whose thread stays open.
    ///
    /// The graph keeps one edge per callee, not per call. Calls of one name
    /// that are written differently can be calls of different functions, so
    /// they say which thread the edge is on only when they all share it, or
    /// when each is proven to be a call of the callee.
    fn place(&self, caller: &'a str, edges: &[OutEdge<'a>]) -> (Vec<Placed<'a>>, usize) {
        let Some(read) = self.read.get(caller) else {
            return (Vec::new(), 0);
        };
        let mut placed = Vec::new();
        let mut open = 0;
        for edge in edges {
            // Calling an async function runs nothing yet.
            if !self
                .read
                .get(edge.0)
                .is_some_and(|target| target.shape.runs_on_caller())
            {
                continue;
            }
            let sites = self.sites_of(caller, edge.0, edges);
            if sites.is_empty() {
                // Called by a name that nothing ties to the function.
                open += 1;
                continue;
            }
            let mut by_class: BTreeMap<Class, (String, usize)> = BTreeMap::new();
            for (site, _) in &sites {
                by_class
                    .entry(site.class(&read.classes))
                    .or_insert_with(|| (site.written.clone(), 0))
                    .1 += 1;
            }
            let spellings: BTreeSet<&str> = sites
                .iter()
                .map(|(site, _)| site.spelling.as_str())
                .collect();
            let proven = sites.iter().all(|(_, proven)| *proven);
            if !proven && spellings.len() > 1 && by_class.len() > 1 {
                open += 1;
                continue;
            }
            placed.push(Placed {
                edge: *edge,
                by_class,
            });
        }
        (placed, open)
    }

    fn wanted(&self, kind: BlockingKind) -> bool {
        self.options.kinds.is_empty() || self.options.kinds.contains(&kind)
    }

    /// Blocking calls that `id` makes on its caller's thread.
    fn blocks_itself(&self, id: &str) -> impl Iterator<Item = (BlockingKind, &str)> {
        self.read.get(id).into_iter().flat_map(|read| {
            read.shape.sites.iter().filter_map(|site| {
                match (&site.fact, site.class(&read.classes)) {
                    (Fact::Blocks(kind, api), Class::Caller) => Some((*kind, api.as_str())),
                    _ => None,
                }
            })
        })
    }

    /// The worst and then nearest blocking API that `target` reaches.
    fn below(&self, target: &'a str) -> Below {
        let Some(depth) = self.options.max_depth.checked_sub(1) else {
            return Below {
                found: None,
                kinds: BTreeSet::new(),
                depth_capped: true,
            };
        };
        let walk = walk(target, &self.inline, depth);
        let mut kinds = BTreeSet::new();
        let nearest = walk
            .visited
            .iter()
            .flat_map(|(id, (hop, _))| {
                self.blocks_itself(id)
                    .map(move |(kind, api)| (kind, *hop, *id, api))
            })
            .inspect(|(kind, ..)| {
                kinds.insert(*kind);
            })
            .filter(|(kind, ..)| self.wanted(*kind))
            .min();
        Below {
            found: nearest.map(|(kind, hop, id, api)| Found {
                kind,
                api: api.to_owned(),
                hop,
                witness: witness_chain(id, &walk.visited, &self.graph.nodes),
            }),
            kinds,
            depth_capped: walk.depth_capped,
        }
    }
}

/// The `Err` of an `entry` lookup, as this lane's own.
fn lookup_error(error: EffectsError, handle: &str) -> AsyncBlockingError {
    match error {
        EffectsError::AmbiguousSymbol { handle, candidates } => {
            AsyncBlockingError::AmbiguousSymbol { handle, candidates }
        }
        _ => AsyncBlockingError::SymbolNotFound {
            handle: handle.to_owned(),
        },
    }
}

/// Lists the calls in async Rust code that block the thread they run on.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`AsyncBlockingError`] for each typed absence.
pub fn async_blocking(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &AsyncBlockingOptions<'_>,
) -> Result<AsyncBlockingReport, AsyncBlockingError> {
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
    if functions.is_empty() {
        return Err(AsyncBlockingError::NoRustFunctions);
    }
    let under = |function: &Function<'_>| {
        options
            .under
            .is_none_or(|prefix| path_is_under_prefix(function.path, prefix))
    };
    if let Some(prefix) = options.under
        && !functions.values().any(under)
    {
        return Err(AsyncBlockingError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }
    let entry = options
        .entry
        .map(|handle| find_function(&functions, handle).map_err(|e| lookup_error(e, handle)))
        .transpose()?;
    let asked = |id: &str, function: &Function<'_>| {
        under(function) && entry.is_none_or(|entry| entry == id)
    };
    let include_tests = options.include_tests || entry.is_some();
    let outbound = graph.outbound(records, options.include_ambiguous);
    let imports = read_imports(records, &graph, index);
    let in_traits = functions_in_traits(&graph, &functions, index);
    let read = read_bodies(
        &Corpus {
            graph: &graph,
            functions: &functions,
            outbound: &outbound,
            imports: &imports,
            index,
            in_traits: &in_traits,
        },
        options.also,
        entry,
    );
    let items = functions
        .iter()
        .filter(|(id, _)| !in_traits.contains(*id))
        .map(|(id, function)| {
            (
                package_of(index.owner_of(id), function),
                function.name.to_owned(),
            )
        })
        .collect();
    let mut coverage = AsyncBlockingCoverage::default();
    let mut lane = Lane {
        graph,
        crate_roots: crate_roots(&functions),
        items,
        in_traits,
        index,
        functions,
        read,
        placed: BTreeMap::new(),
        inline: BTreeMap::new(),
        options,
    };
    let is_async = |read: &Read| read.classes.iter().any(|c| matches!(c, Class::Async(_)));
    for (caller, edges) in &outbound {
        let (placed, open) = lane.place(caller, edges);
        let counted = lane.functions.get(caller).is_some_and(|function| {
            asked(caller, function) && (include_tests || !function.is_test)
        });
        if counted && lane.read.get(caller).is_some_and(is_async) {
            coverage.unproven_call_count += open;
        }
        let inline: Vec<OutEdge<'_>> = placed
            .iter()
            .filter(|placed| placed.by_class.contains_key(&Class::Caller))
            .map(|placed| placed.edge)
            .collect();
        lane.inline.insert(caller, inline);
        lane.placed.insert(caller, placed);
    }

    let mut rows: Vec<(BlockingKind, AsyncBlockingRow)> = Vec::new();
    let mut known: BTreeMap<&str, Below> = BTreeMap::new();
    for (id, function) in lane.functions.iter().filter(|(id, f)| asked(id, f)) {
        let Some(read) = lane.read.get(id) else {
            coverage.unreadable_function_count += 1;
            continue;
        };
        if !is_async(read) {
            continue;
        }
        let mut of_function = blocking_calls(&lane, id, read, &mut known);
        if function.is_test && !include_tests {
            coverage.test_row_count += of_function.rows.len();
            continue;
        }
        coverage.async_function_count += 1;
        coverage.offloaded_call_count += of_function.offloaded;
        coverage.unjudged_call_count += of_function.unjudged;
        coverage.unproven_call_count += of_function.unproven;
        coverage.depth_capped_call_count += of_function.depth_capped;
        coverage.unread_macro_count += read.shape.unread_macro_count(&read.classes);
        for (_, row) in &mut of_function.rows {
            row.repository_id = index.owner_of(id).map(str::to_owned);
        }
        rows.append(&mut of_function.rows);
    }
    if rows.is_empty() {
        return Err(
            if coverage.async_function_count + coverage.test_row_count == 0 {
                AsyncBlockingError::NoAsyncCode {
                    unreadable_function_count: coverage.unreadable_function_count,
                }
            } else {
                AsyncBlockingError::NoBlockingCalls {
                    coverage,
                    ambiguous_calls_followed: options.include_ambiguous,
                }
            },
        );
    }
    rows.sort_by(|(a_kind, a), (b_kind, b)| (a_kind, row_key(a)).cmp(&(b_kind, row_key(b))));
    let mut kind_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (kind, _) in &rows {
        *kind_counts.entry(kind.as_str()).or_default() += 1;
    }
    let with_a_row: BTreeSet<&str> = rows.iter().map(|(_, row)| row.record_id.as_str()).collect();
    let function_count = with_a_row.len();
    let total_row_count = rows.len();
    rows.truncate(options.limit);
    Ok(AsyncBlockingReport {
        order: ORDER,
        kind_counts,
        function_count,
        total_row_count,
        coverage,
        traversal: if options.include_ambiguous {
            "outbound CALLS, resolved and ambiguous, through synchronous functions"
        } else {
            "outbound CALLS, resolved only, through synchronous functions"
        },
        max_depth: options.max_depth,
        limit: options.limit,
        truncated: total_row_count > rows.len(),
        rows: rows.into_iter().map(|(_, row)| row).collect(),
        corpus_mode: "head_anchored",
        disclaimer: ASYNC_BLOCKING_DISCLAIMER,
    })
}

/// The functions that a trait declares or provides. Their names do not say so:
/// `each` of `trait Each` is called `each`.
fn functions_in_traits<'a>(
    graph: &ReachGraph<'a, '_>,
    functions: &BTreeMap<&'a str, Function<'a>>,
    index: &RepositoryIndex,
) -> BTreeSet<&'a str> {
    let mut traits: BTreeMap<FileKey<'_>, Vec<SourceSpan>> = BTreeMap::new();
    for (id, node) in &graph.nodes {
        if let GraphRecord::Node {
            symbol_kind: Some(kind),
            repo_relative_path: Some(path),
            span: Some(span),
            ..
        } = node
            && kind == "trait"
        {
            let file = (index.owner_of(id), path.as_str());
            traits.entry(file).or_default().push(*span);
        }
    }
    functions
        .iter()
        .filter(|(id, function)| {
            traits
                .get(&(index.owner_of(id), function.path))
                .zip(function.span)
                .is_some_and(|(traits, span)| {
                    traits.iter().any(|outer| {
                        outer.start_byte <= span.start_byte && span.end_byte <= outer.end_byte
                    })
                })
        })
        .map(|(id, _)| *id)
        .collect()
}

/// What the bodies are read against.
struct Corpus<'r, 'a> {
    graph: &'r ReachGraph<'a, 'r>,
    functions: &'r BTreeMap<&'a str, Function<'a>>,
    outbound: &'r BTreeMap<&'a str, Vec<OutEdge<'a>>>,
    imports: &'r Imports<'a>,
    index: &'r RepositoryIndex,
    /// See [`functions_in_traits`].
    in_traits: &'r BTreeSet<&'a str>,
}

/// Reads every body that parses, and which thread each part of it runs on.
fn read_bodies<'a>(
    corpus: &Corpus<'_, 'a>,
    also: &[BlockingRule],
    entry: Option<&str>,
) -> BTreeMap<&'a str, Read> {
    let Corpus {
        graph,
        functions,
        outbound,
        imports,
        index,
        in_traits,
    } = *corpus;
    // No parser means the grammar cannot load; then no body is readable.
    let Some(mut parser) = rust_parser() else {
        return BTreeMap::new();
    };
    let makers: BTreeMap<&str, &'static str> = functions
        .iter()
        .filter_map(|(id, function)| {
            let signature = function.body?.split('{').next()?;
            let (_, ty) = signature.rsplit_once("->")?;
            let ty = named_type(ty.trim(), imports, (index.owner_of(id), function.path))?;
            let builder = BUILDERS.iter().find(|builder| builder.ty == ty)?;
            Some((*id, builder.ty))
        })
        .collect();
    let mut shapes: BTreeMap<&str, Shape<Fact>> = BTreeMap::new();
    let mut paths: Vec<Vec<Option<String>>> = Vec::new();
    for (id, function) in functions {
        let source = function.body.map(spaced).unwrap_or_default();
        let Some(syntax) =
            parse_rust(&mut parser, &source).filter(|syntax| !syntax.tree.root_node().has_error())
        else {
            continue;
        };
        let root = syntax.tree.root_node();
        let Some(item) = function_item(root) else {
            continue;
        };
        let called_makers: BTreeSet<(&str, &str)> = outbound
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|edge| Some((*makers.get(edge.0)?, last_name(functions.get(edge.0)?.name))))
            .collect();
        let reader = CallReader {
            function,
            file: (index.owner_of(id), function.path),
            imports,
            also,
            makers: &called_makers,
            source: &source,
            root,
            item,
            declared: OnceCell::new(),
        };
        let on_worker = entry == Some(*id);
        let mut shape = read(item, &source, on_worker, |call| reader.read(&call));
        let mut full_paths: BTreeMap<String, Option<String>> = BTreeMap::new();
        shape.resolve_names(|written| {
            full_paths
                .entry(written.to_owned())
                .or_insert_with(|| reader.full_path(written))
                .clone()
        });
        paths.push(
            shape
                .sites
                .iter()
                .map(|site| full_paths.get(&site.written).cloned().flatten())
                .collect(),
        );
        shapes.insert(id, shape);
    }
    let classes: Vec<Vec<Class>> = shapes
        .iter()
        .map(|(id, shape)| {
            shape.classes(|receiver| {
                let mut uses = outbound
                    .get(id)
                    .into_iter()
                    .flatten()
                    .filter(|edge| !receiver.by_method || is_method(graph, edge.0))
                    .filter(|edge| {
                        functions
                            .get(edge.0)
                            .is_some_and(|function| last_name(function.name) == receiver.name)
                    })
                    .map(|edge| {
                        let closure_use = shapes.get(edge.0)?.closure_use(receiver.position)?;
                        // An `impl` may replace what a trait provides.
                        let is_open =
                            closure_use == ClosureUse::Drops && in_traits.contains(edge.0);
                        (!is_open).then_some(closure_use)
                    });
                let first = uses.next()?;
                uses.all(|other| other == first).then_some(first)?
            })
        })
        .collect();
    shapes
        .into_iter()
        .zip(classes)
        .zip(paths)
        .map(|(((id, shape), classes), paths)| {
            let read = Read {
                shape,
                paths,
                classes,
            };
            (id, read)
        })
        .collect()
}

/// What the async code of one function does.
#[derive(Default)]
struct Blocking {
    rows: Vec<(BlockingKind, AsyncBlockingRow)>,
    offloaded: usize,
    unjudged: usize,
    unproven: usize,
    depth_capped: usize,
}

fn blocking_calls<'a>(
    lane: &Lane<'a, '_, '_>,
    id: &'a str,
    read: &Read,
    known: &mut BTreeMap<&'a str, Below>,
) -> Blocking {
    let mut out = Blocking::default();
    let Some(function) = lane.functions.get(id) else {
        return out;
    };
    let row = |context: AsyncContext,
               operation: &str,
               site_count,
               kinds: &BTreeSet<_>,
               found: Found,
               edge| {
        let (edge, resolution): (Option<&str>, _) = edge;
        let ambiguous = CallResolution::Ambiguous;
        let guessed = resolution == ambiguous
            || found
                .witness
                .iter()
                .any(|step| step.via_resolution == Some(ambiguous.as_str()));
        let row = AsyncBlockingRow {
            kind: found.kind.as_str(),
            context: context.as_str(),
            reached_kinds: kinds.iter().copied().map(BlockingKind::as_str).collect(),
            operation: operation.to_owned(),
            site_count,
            api: found.api,
            hop: found.hop,
            path_resolution: if guessed { "ambiguous" } else { "resolved" },
            witness: found.witness,
            call_edge_record_id: edge.map(str::to_owned),
            record_id: id.to_owned(),
            symbol_name: function.name.to_owned(),
            role: function.role,
            repo_relative_path: function.path.to_owned(),
            span: function.span,
            site_span_absent_reason: "stored_body_has_no_line_numbers",
            repository_id: None,
        };
        (found.kind, row)
    };

    // ── blocking APIs that the async code calls itself ───────────────────────
    let mut direct: BTreeMap<(AsyncContext, &str, BlockingKind, &str), usize> = BTreeMap::new();
    for site in &read.shape.sites {
        let class = site.class(&read.classes);
        match (&site.fact, class) {
            (Fact::Quiet, _)
            | (_, Class::Caller | Class::Never)
            | (Fact::Unproven, Class::Offloaded | Class::Unjudged) => {}
            (Fact::Unproven, Class::Async(_)) => out.unproven += 1,
            (Fact::Blocks(..), Class::Offloaded) => out.offloaded += 1,
            (Fact::Blocks(..), Class::Unjudged) => out.unjudged += 1,
            (Fact::Blocks(kind, api), Class::Async(context)) => {
                if lane.wanted(*kind) {
                    let key = (context, site.written.as_str(), *kind, api.as_str());
                    *direct.entry(key).or_default() += 1;
                }
            }
        }
    }
    for ((context, operation, kind, api), site_count) in direct {
        let found = Found {
            kind,
            api: api.to_owned(),
            hop: 0,
            witness: Vec::new(),
        };
        let edge = (None, CallResolution::Resolved);
        out.rows.push(row(
            context,
            operation,
            site_count,
            &BTreeSet::from([kind]),
            found,
            edge,
        ));
    }

    // ── blocking APIs below the functions it calls ───────────────────────────
    for placed in lane.placed.get(id).into_iter().flatten() {
        let (target, edge, resolution) = placed.edge;
        let below = known.entry(target).or_insert_with(|| lane.below(target));
        for (class, (operation, site_count)) in &placed.by_class {
            match class {
                Class::Caller | Class::Never => {}
                Class::Offloaded => {
                    out.offloaded += site_count * usize::from(!below.kinds.is_empty());
                }
                Class::Unjudged => {
                    out.unjudged += site_count * usize::from(!below.kinds.is_empty());
                }
                Class::Async(context) => match &below.found {
                    Some(found) => {
                        let mut found = found.clone();
                        found.hop += 1;
                        let edge = (Some(edge), resolution);
                        out.rows.push(row(
                            *context,
                            operation,
                            *site_count,
                            &below.kinds,
                            found,
                            edge,
                        ));
                    }
                    None => out.depth_capped += site_count * usize::from(below.depth_capped),
                },
            }
        }
    }
    out
}

type RowKey<'a> = (
    usize,
    &'a str,
    Option<usize>,
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    &'a str,
);

fn row_key(row: &AsyncBlockingRow) -> RowKey<'_> {
    (
        row.hop,
        &row.repo_relative_path,
        row.span.map(|span| span.start_byte),
        &row.symbol_name,
        row.context,
        &row.operation,
        &row.record_id,
        row.call_edge_record_id.as_deref(),
        &row.api,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalog_path_has_one_kind_and_an_async_twin_none() {
        let mut seen = BTreeSet::new();
        for kind in BlockingKind::ALL {
            for api in kind.extra_apis() {
                assert!(seen.insert(*api), "{api} is cataloged twice");
                assert!(EffectKind::of_path(api).is_none(), "{api} is an effect");
                assert_eq!(BlockingKind::of_api(api), Some(kind));
            }
        }
        for (api, kind) in [
            ("std::fs::read", Some(BlockingKind::FsRead)),
            ("std::fs::write", Some(BlockingKind::FsWrite)),
            ("std::net::TcpStream::connect", Some(BlockingKind::Network)),
            ("reqwest::blocking::get", Some(BlockingKind::Network)),
            ("std::net::TcpListener::bind", None),
            ("std::process::Command::new", None),
            ("std::time::Instant::now", None),
            ("std::env::var", None),
            ("std::process::exit", None),
            ("tokio::fs::read", None),
            ("tokio::time::sleep", None),
            ("tokio::net::TcpStream::connect", None),
            ("reqwest::get", None),
        ] {
            assert_eq!(BlockingKind::of_api(api), kind, "{api}");
        }
    }

    #[test]
    fn only_a_partial_catalog_path_could_block() {
        assert!(BlockingKind::could_be("fs::read"));
        assert!(BlockingKind::could_be("thread::sleep"));
        assert!(!BlockingKind::could_be("sleep"), "one segment says nothing");
        assert!(!BlockingKind::could_be("time::sleep"));
    }

    #[test]
    fn error_codes_and_exit_codes_are_stable() {
        let errors = [
            AsyncBlockingError::NoRustFunctions,
            AsyncBlockingError::ScopeNotFound {
                prefix: String::new(),
            },
            AsyncBlockingError::NoAsyncCode {
                unreadable_function_count: 0,
            },
            AsyncBlockingError::NoBlockingCalls {
                coverage: AsyncBlockingCoverage::default(),
                ambiguous_calls_followed: false,
            },
        ];
        assert_eq!(
            errors.each_ref().map(AsyncBlockingError::code),
            [
                "no_rust_functions",
                "scope_not_found",
                "no_async_code",
                "no_blocking_calls"
            ]
        );
        assert!(errors.iter().all(|error| error.exit_code() == 2));
    }
}
