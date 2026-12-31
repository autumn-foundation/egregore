//! `eg query effects`: which functions touch the world outside the process.
//!
//! The extractor cannot bind a call into `std` to a definition in the
//! repository, so it stores an unresolved `CALLS` edge to a marker named after
//! the callee as written (`Command::new`, `fs::write`). On its own that is
//! noise. Joined with the file's `use` declarations it is a fact: *this
//! function starts a child process*. This lane does that join and classifies
//! each such call against a closed catalog of `std` entry points (and their
//! `tokio` / `async_std` twins in `fs`, `net` and `process`).
//!
//! With `from`, it also walks the resolved call graph from one function and
//! keeps the effects that function can reach, each with a witness call chain.
//!
//! What is reported is what is proven by a written path or an import:
//!
//! - a callee whose first segment is bound by a `use` in the same file reads
//!   through that import, or through a parent module's import when the file
//!   has a `use super::*`, and on through any import that path starts with; a
//!   fully written path stands as written;
//! - a name bound to two different paths in one file is never guessed. Import
//!   facts are per file, not per module, so such a call, or one with no import
//!   at all, is counted in `unproven_call_count` when the catalog has an entry
//!   it could be. So is a bare imported name (`read(..)`) that the function
//!   may rebind with a parameter or a local, and a path whose head
//!   (`Command::new`) is a type the function declares itself.
//!
//! One row is one (function, API) pair. The marker is shared by every function
//! of a file that writes the same callee and is placed at the first call, so
//! only the function that contains that call cites it as `call_span`; the
//! others say why they cannot and cite their own span.
//!
//! Order is byte-stable: kind (catalog order), hop, path, function start,
//! function name, API, written callee, edge ID.

use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::Node;

use super::near_clones::{rust_parser, stored_body};
use super::panic_reach::{PanicWitnessStep, ReachGraph, is_test_symbol, walk, witness_chain};
use super::who_imports::{is_segment_prefix, parse_query_path};
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, NodeKind, SourceSpan, SymbolRole};
use crate::languages::cross_file::strip_use_prefix;
use crate::languages::rust::ImportBindingReader;
use crate::languages::rust_parse::parse_rust;

/// Default `--limit` for `eg query effects`.
pub const EFFECTS_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query effects`.
pub const EFFECTS_MAX_LIMIT: usize = 5000;

/// Default `--max-depth` of the `--from` walk.
pub const EFFECTS_DEFAULT_MAX_DEPTH: usize = 12;

/// Maximum accepted `--max-depth` of the `--from` walk.
pub const EFFECTS_MAX_DEPTH: usize = 32;

/// The lane's standing disclaimer, carried on every answer.
pub const EFFECTS_DISCLAIMER: &str = "Leads, not proof: a row says a Rust function's source \
     calls a cataloged API, not that the call runs. A function without a row is not proven free \
     of effects: method calls on existing handles (`file.write_all`), macros, function values \
     (`map(fs::read)`), trait-object dispatch, FFI and dependencies are outside this lane; name \
     a dependency's entry points with --also.";

const ORDER: &str = "kind (process, network, fs_write, fs_read, env, clock, exit), hop asc, \
     repo_relative_path asc, function start asc, symbol_name asc, api asc, written_callee asc, \
     call_edge_record_id asc";

/// What a call does to, or learns from, the world outside the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EffectKind {
    /// Starts a child process.
    Process,
    /// Opens or listens on a socket.
    Network,
    /// Creates, changes or removes a file or directory, or opens one with
    /// `OpenOptions` (whose mode is set by later calls).
    FsWrite,
    /// Reads a file, a directory or its metadata.
    FsRead,
    /// Reads or changes the environment or the working directory.
    Env,
    /// Reads a clock.
    Clock,
    /// Ends the process.
    Exit,
}

impl EffectKind {
    /// Every kind, in answer order.
    pub const ALL: [Self; 7] = [
        Self::Process,
        Self::Network,
        Self::FsWrite,
        Self::FsRead,
        Self::Env,
        Self::Clock,
        Self::Exit,
    ];

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Network => "network",
            Self::FsWrite => "fs_write",
            Self::FsRead => "fs_read",
            Self::Env => "env",
            Self::Clock => "clock",
            Self::Exit => "exit",
        }
    }

    /// The catalog kind of a full API path (`std::fs::read`), or `None`.
    pub(super) fn of_path(path: &str) -> Option<Self> {
        catalog_kind(path)
    }

    /// The `std` entry points of this kind, as paths below the crate name.
    const fn catalog(self) -> &'static [&'static str] {
        match self {
            Self::Process => &["process::Command::new"],
            Self::Network => &[
                "net::TcpListener::bind",
                "net::TcpStream::connect",
                "net::TcpStream::connect_timeout",
                "net::UdpSocket::bind",
                "net::UnixDatagram::bind",
                "net::UnixDatagram::unbound",
                "net::UnixListener::bind",
                "net::UnixStream::connect",
                "os::unix::net::UnixDatagram::bind",
                "os::unix::net::UnixDatagram::unbound",
                "os::unix::net::UnixListener::bind",
                "os::unix::net::UnixStream::connect",
            ],
            Self::FsWrite => &[
                "fs::DirBuilder::new",
                "fs::File::create",
                "fs::File::create_new",
                "fs::File::options",
                "fs::OpenOptions::new",
                "fs::copy",
                "fs::create_dir",
                "fs::create_dir_all",
                "fs::hard_link",
                "fs::remove_dir",
                "fs::remove_dir_all",
                "fs::remove_file",
                "fs::rename",
                "fs::set_permissions",
                "fs::soft_link",
                "fs::symlink",
                "fs::symlink_dir",
                "fs::symlink_file",
                "fs::write",
                "os::unix::fs::chown",
                "os::unix::fs::chroot",
                "os::unix::fs::fchown",
                "os::unix::fs::lchown",
                "os::unix::fs::symlink",
                "os::windows::fs::symlink_dir",
                "os::windows::fs::symlink_file",
            ],
            Self::FsRead => &[
                "fs::File::open",
                "fs::canonicalize",
                "fs::exists",
                "fs::metadata",
                "fs::read",
                "fs::read_dir",
                "fs::read_link",
                "fs::read_to_string",
                "fs::symlink_metadata",
                "fs::try_exists",
            ],
            Self::Env => &[
                "env::current_dir",
                "env::home_dir",
                "env::remove_var",
                "env::set_current_dir",
                "env::set_var",
                "env::temp_dir",
                "env::var",
                "env::var_os",
                "env::vars",
                "env::vars_os",
            ],
            Self::Clock => &["time::Instant::now", "time::SystemTime::now"],
            Self::Exit => &["process::abort", "process::exit"],
        }
    }
}

/// Crates whose `fs`, `net` and `process` modules mirror `std`'s.
const ASYNC_TWINS: [&str; 2] = ["async_std", "tokio"];

/// The catalog kind of a full path, or `None`.
fn catalog_kind(path: &str) -> Option<EffectKind> {
    let (krate, tail) = path.split_once("::")?;
    let known = krate == "std"
        || (ASYNC_TWINS.contains(&krate)
            && ["fs::", "net::", "process::Command::"]
                .iter()
                .any(|module| tail.starts_with(module)));
    if !known {
        return None;
    }
    EffectKind::ALL
        .into_iter()
        .find(|kind| kind.catalog().contains(&tail))
}

/// Whether some catalog entry could be `written` if an import supplied the
/// missing leading segments (`fs::read` could be `std::fs::read`). One bare
/// segment (`read`, `new`) says nothing, so it never counts.
fn could_be_cataloged(written: &str) -> bool {
    written.contains("::")
        && EffectKind::ALL.into_iter().any(|kind| {
            kind.catalog().iter().any(|entry| {
                entry == &written
                    || entry
                        .strip_suffix(written)
                        .is_some_and(|head| head.ends_with("::"))
            })
        })
}

/// A caller-supplied `KIND=PATH` rule: every call at or below `PATH` has
/// effect `KIND`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectRule {
    kind: EffectKind,
    segments: Vec<String>,
}

impl EffectRule {
    /// Parses `network=ureq` or `clock=chrono::Utc::now`.
    ///
    /// # Errors
    ///
    /// A message naming the accepted shape, for a missing `=`, an unknown kind
    /// or a malformed path.
    pub fn parse(text: &str) -> Result<Self, String> {
        let shape = || {
            let kinds: Vec<&str> = EffectKind::ALL.iter().map(|k| k.as_str()).collect();
            format!(
                "expected KIND=PATH with KIND one of {} and PATH like ureq or chrono::Utc::now",
                kinds.join(", ")
            )
        };
        let (kind, path) = text.split_once('=').ok_or_else(shape)?;
        let kind = EffectKind::ALL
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

/// Options for [`effects`].
#[derive(Debug, Clone, Copy)]
pub struct EffectsOptions<'a> {
    /// Restrict functions to one repository record ID.
    pub repo: Option<&'a str>,
    /// Kinds to report; empty means all.
    pub kinds: &'a [EffectKind],
    /// Extra entry points, tried after the catalog.
    pub also: &'a [EffectRule],
    /// Keep only functions under this repo-relative path prefix.
    pub under: Option<&'a str>,
    /// Keep only effects this function (exact name or record ID) reaches.
    pub from: Option<&'a str>,
    /// Hop bound of the `from` walk.
    pub max_depth: usize,
    /// Let the `from` walk follow `ambiguous` `CALLS` edges too.
    pub include_ambiguous: bool,
    /// Report test-role functions as well.
    pub include_tests: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for EffectsOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            kinds: &[],
            also: &[],
            under: None,
            from: None,
            max_depth: EFFECTS_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            include_tests: false,
            limit: EFFECTS_DEFAULT_LIMIT,
        }
    }
}

/// How the `from` function reaches a row's function.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct EffectReach {
    /// Calls between them; 0 when the function is the `from` function.
    pub hop: usize,
    /// `resolved` when every witness edge is resolved, else `ambiguous`.
    pub path_resolution: &'static str,
    /// Shortest call chain, `from` first.
    pub witness: Vec<PanicWitnessStep>,
}

impl EffectReach {
    pub(super) fn of_witness(hop: usize, witness: Vec<PanicWitnessStep>) -> Self {
        let ambiguous = Some(CallResolution::Ambiguous.as_str());
        let path_resolution = if witness.iter().any(|s| s.via_resolution == ambiguous) {
            "ambiguous"
        } else {
            "resolved"
        };
        Self {
            hop,
            path_resolution,
            witness,
        }
    }
}

/// One function calling one outside-world API.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct EffectRow {
    /// Effect kind (see [`EffectKind`]).
    pub kind: &'static str,
    /// Full path of the API, after reading through the file's imports.
    pub api: String,
    /// `std_catalog`, or `also` for a caller-supplied rule.
    pub matched_by: &'static str,
    /// How the API's path is known: `full_path` (written out at the call),
    /// `file_import` (one or more `use`s in the same file) or `super_glob` (at
    /// least one `use` in a parent module, seen through `use super::*`).
    pub path_basis: &'static str,
    /// Record ID of the calling function.
    pub record_id: String,
    /// Qualified name of the calling function.
    pub symbol_name: String,
    /// `production` or `test`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the calling function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// The callee as written at the call.
    pub written_callee: String,
    /// Record ID of the `CALLS` edge behind the row.
    pub call_edge_record_id: String,
    /// Record ID of the callee marker.
    pub callee_record_id: String,
    /// The first call with this written callee in the file, when it is this
    /// function that makes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_span: Option<SourceSpan>,
    /// Why `call_span` is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_span_absent_reason: Option<&'static str>,
    /// Present with `from`: how it reaches this function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reach: Option<EffectReach>,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// The function a `from` walk started at.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct EffectAnchor {
    /// Record ID.
    pub record_id: String,
    /// Qualified name.
    pub symbol_name: String,
    /// Functions reached, itself included.
    pub reached_function_count: usize,
    /// Hop bound of the walk.
    pub max_depth: usize,
    /// Whether the bound cut callees off: absent rows then prove nothing.
    pub depth_capped: bool,
    /// Edges the walk followed.
    pub traversal: &'static str,
}

impl EffectAnchor {
    /// The [`Self::traversal`] of a walk.
    pub(super) const fn traversal(include_ambiguous: bool) -> &'static str {
        if include_ambiguous {
            "outbound CALLS, resolved and ambiguous"
        } else {
            "outbound CALLS, resolved only"
        }
    }
}

/// Deterministic effects report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct EffectsReport {
    /// Documented row order.
    pub order: &'static str,
    /// Rows per kind before truncation; kinds without a row are left out.
    pub kind_counts: BTreeMap<&'static str, usize>,
    /// Functions with at least one row before truncation.
    pub function_count: usize,
    /// Rows before truncation.
    pub total_row_count: usize,
    /// Rows left out because their function is test code.
    pub test_row_count: usize,
    /// Calls in scope that could be a cataloged API but whose import does not
    /// prove it: no `use` binds the name, two bind it differently, or the
    /// function may shadow it with a local name or type.
    pub unproven_call_count: usize,
    /// The limit applied.
    pub limit: usize,
    /// Whether `rows` was cut at `limit`.
    pub truncated: bool,
    /// The resolved `from` function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<EffectAnchor>,
    /// The rows.
    pub rows: Vec<EffectRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the effects lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum EffectsError {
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
    /// Functions are in scope and none has a matching effect.
    #[error(
        "no matching effect in scope ({unproven_call_count} unproven and {test_row_count} test-code \
         calls left out{})",
        if *.depth_capped { "; the walk stopped at --max-depth" } else { "" }
    )]
    NoEffects {
        /// See [`EffectsReport::unproven_call_count`].
        unproven_call_count: usize,
        /// See [`EffectsReport::test_row_count`].
        test_row_count: usize,
        /// Whether a `from` walk was cut off.
        depth_capped: bool,
    },
}

impl EffectsError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoRustFunctions => "no_rust_functions",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::SymbolNotFound { .. } => "no_match",
            Self::AmbiguousSymbol { .. } => "ambiguous_symbol",
            Self::NoEffects { .. } => "no_effects",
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
            | Self::NoEffects { .. } => 2,
        }
    }
}

/// `(repository, file)`: two repositories in one store can share a path.
pub(super) type FileKey<'a> = (Option<&'a str>, &'a str);

/// What one file's `use` declarations bind.
#[derive(Default)]
pub(super) struct FileImports {
    /// Each bound name with every distinct path it is bound to.
    names: BTreeMap<String, BTreeSet<String>>,
    /// The file's own module has a `use super::*`. One inside an inline
    /// `mod` opens this file, not the module above it.
    super_glob: bool,
}

pub(super) type Imports<'a> = BTreeMap<FileKey<'a>, FileImports>;

pub(super) fn read_imports<'a>(
    records: &'a [GraphRecord],
    graph: &ReachGraph<'a, '_>,
    index: &'a RepositoryIndex,
) -> Imports<'a> {
    let mut imports: Imports<'a> = BTreeMap::new();
    let Some(mut reader) = ImportBindingReader::new() else {
        return imports;
    };
    for (id, record) in &graph.nodes {
        if let GraphRecord::Node {
            kind: NodeKind::Import,
            name: Some(name),
            repo_relative_path: Some(path),
            language: Some(language),
            ..
        } = record
            && language == "rust"
        {
            let file = imports.entry((index.owner_of(id), path)).or_default();
            for (bound, target) in reader.bindings(name) {
                file.names
                    .entry(bound)
                    .or_default()
                    .insert(compact_path(&target));
            }
        }
    }
    for (position, record) in records.iter().enumerate() {
        if let GraphRecord::Edge {
            label: EdgeLabel::Imports,
            source,
            target,
            ..
        } = record
            && let Some(GraphRecord::Node {
                kind: NodeKind::File,
                ..
            }) = graph.nodes.get(source.as_str())
            && let Some(GraphRecord::Node {
                kind: NodeKind::Import,
                name: Some(name),
                repo_relative_path: Some(path),
                ..
            }) = graph.nodes.get(target.as_str())
            && compact_path(strip_use_prefix(name)) == "super::*"
            && graph.current_edge(record, position)
            && let Some(file) = imports.get_mut(&(index.owner_of(target), path.as_str()))
        {
            file.super_glob = true;
        }
    }
    imports
}

/// The files that can declare the parent of the module `path` holds. A crate
/// root has none; both roots of a `lib.rs` + `main.rs` package are candidates.
fn parent_module_files(path: &str) -> Vec<String> {
    let (directory, file) = path.rsplit_once('/').unwrap_or(("", path));
    let parent = match file {
        "lib.rs" | "main.rs" => "",
        "mod.rs" => directory.rsplit_once('/').map_or("", |(parent, _)| parent),
        _ => directory,
    };
    if parent.is_empty() {
        return Vec::new();
    }
    [".rs", "/lib.rs", "/main.rs", "/mod.rs"]
        .iter()
        .map(|tail| format!("{parent}{tail}"))
        .collect()
}

/// One `use` binding: the file that holds it, the name, the path it stands for.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Binding {
    file: String,
    name: String,
    path: String,
}

/// Every binding of `name` in `file`, without those already `followed`. When
/// the file has none left but has a `use super::*`, the module above it is read
/// instead: a private `use` is visible to child modules. The flag says the glob
/// was needed.
fn bindings_of(
    imports: &Imports<'_>,
    (repo, path): FileKey<'_>,
    name: &str,
    followed: &[Binding],
) -> (BTreeSet<Binding>, bool) {
    let mut files = vec![path.to_owned()];
    let mut through_glob = false;
    while !files.is_empty() {
        let mut found = BTreeSet::new();
        let mut above = Vec::new();
        for file in &files {
            let Some(bound) = imports.get(&(repo, file.as_str())) else {
                continue;
            };
            found.extend(
                bound
                    .names
                    .get(name)
                    .into_iter()
                    .flatten()
                    .map(|path| Binding {
                        file: file.clone(),
                        name: name.to_owned(),
                        path: path.clone(),
                    })
                    .filter(|binding| !followed.contains(binding)),
            );
            if bound.super_glob {
                above.extend(parent_module_files(file));
            }
        }
        if !found.is_empty() {
            return (found, through_glob);
        }
        // Each step goes up the module tree, so the climb ends.
        files = above;
        through_glob = true;
    }
    (BTreeSet::new(), false)
}

/// A callee after reading through imports.
pub(super) enum Callee {
    /// The full path an import gives it, and which import.
    Imported(String, &'static str),
    /// Nothing binds the first segment: the path stands as written.
    Unbound,
    /// Imports disagree about a first segment: every full path it could be.
    Conflicting(BTreeSet<String>),
    /// Imports disagree so often that not every path was read.
    Unreadable,
}

/// Import bindings followed for one callee before it is [`Callee::Unreadable`].
/// Each conflict in a chain multiplies the paths, so a file could ask for
/// exponentially many.
const MAX_BINDINGS_FOLLOWED: usize = 256;

/// A path without the whitespace Rust allows around `::` (`std :: fs`).
pub(super) fn compact_path(path: &str) -> String {
    path.split("::")
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("::")
}

/// Reads the first segment of `written` through imports until it names none.
///
/// The path an import gives can itself start with an imported name (`use
/// std::fs as disk; use disk::read;`), which is read in the file that holds
/// that import. No binding is followed twice on one path, so a cycle ends, and
/// `use fs::read as fs` does not read its own `fs`. A leading `::` starts at a
/// crate, which no import renames.
pub(super) fn resolve_callee(written: &str, imports: &Imports<'_>, file: FileKey<'_>) -> Callee {
    let (repo, path) = file;
    let mut full = BTreeSet::new();
    let mut through_glob = false;
    let mut followed_count = 0;
    let mut pending = vec![(written.to_owned(), path.to_owned(), Vec::<Binding>::new())];
    while let Some((path, file, followed)) = pending.pop() {
        let (head, tail) = path.split_at(path.find("::").unwrap_or(path.len()));
        let (bindings, glob) = bindings_of(imports, (repo, &file), head, &followed);
        if bindings.is_empty() {
            if followed.is_empty() {
                return Callee::Unbound;
            }
            full.insert(path.trim_start_matches("::").to_owned());
            continue;
        }
        through_glob |= glob;
        followed_count += bindings.len();
        if followed_count > MAX_BINDINGS_FOLLOWED {
            return Callee::Unreadable;
        }
        for binding in bindings {
            let next = format!("{}{tail}", binding.path);
            let mut followed = followed.clone();
            let file = binding.file.clone();
            followed.push(binding);
            pending.push((next, file, followed));
        }
    }
    if full.len() > 1 {
        return Callee::Conflicting(full);
    }
    let basis = if through_glob {
        "super_glob"
    } else {
        "file_import"
    };
    full.pop_first()
        .map_or(Callee::Unbound, |path| Callee::Imported(path, basis))
}

/// Whether something inside a function may rebind `name`, so that `name(..)`
/// there need not be the imported function.
///
/// Conservative: any mention of the name other than as the called function (a
/// parameter, a `let` or `match` pattern, a nested `fn`, a value) counts, and
/// so does a body that is missing or does not parse.
pub(super) fn may_be_shadowed(body: Option<&str>, name: &str) -> bool {
    let Some(body) = body else { return true };
    let Some(syntax) = rust_parser().and_then(|mut parser| parse_rust(&mut parser, body)) else {
        return true;
    };
    let root = syntax.tree.root_node();
    root.has_error() || may_be_rebound(root, body, name)
}

/// [`may_be_shadowed`] for a `body` that is parsed already: `root` is the root
/// of its tree, which has no error.
pub(super) fn may_be_rebound(root: Node<'_>, body: &str, name: &str) -> bool {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match node.kind() {
            // A macro's tokens bind nothing outside it; a path segment is
            // not a local.
            "token_tree" | "scoped_identifier" => continue,
            "identifier" | "shorthand_field_identifier"
                if node.utf8_text(body.as_bytes()) == Ok(name) =>
            {
                let role = node.parent().and_then(|parent| {
                    let outermost = parent.parent().is_none_or(|above| above == root);
                    match parent.kind() {
                        "call_expression" | "generic_function" => Some("function"),
                        // A method's own name is not in scope as a bare name.
                        "function_item" if outermost => Some("name"),
                        _ => None,
                    }
                    .and_then(|field| parent.child_by_field_name(field))
                });
                if role != Some(node) {
                    return true;
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    false
}

/// Whether a function declares its own type or module `name`, so that
/// `name::..` there is not the imported one: a type parameter of the function
/// or of its `impl` (whose header is part of a method's name), or an item in
/// the body.
pub(super) fn declares_type(function: &Function<'_>, name: &str) -> bool {
    if is_in_impl_header(function, name) {
        return true;
    }
    let Some(body) = function.body else {
        return false;
    };
    rust_parser()
        .and_then(|mut parser| parse_rust(&mut parser, body))
        .is_some_and(|syntax| declared_types(syntax.tree.root_node(), body).contains(name))
}

/// Whether the header of the `impl` that holds `function` mentions `name`. Any
/// mention counts: a miss is counted, a guess is not.
pub(super) fn is_in_impl_header(function: &Function<'_>, name: &str) -> bool {
    let owner = function
        .name
        .rsplit_once("::")
        .map_or("", |(owner, _)| owner);
    owner.split_once("impl<").is_some_and(|(_, header)| {
        header
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|word| word == name)
    })
}

/// The name of every type parameter, type and module declared at or below
/// `root`, a node of the tree of `source`. The tokens of a macro declare none.
pub(super) fn declared_types<'s>(root: Node<'_>, source: &'s str) -> BTreeSet<&'s str> {
    let mut names = BTreeSet::new();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let declared = match node.kind() {
            "type_parameter"
            | "constrained_type_parameter"
            | "optional_type_parameter"
            | "struct_item"
            | "enum_item"
            | "union_item"
            | "trait_item"
            | "type_item"
            | "mod_item" => node
                .child_by_field_name("name")
                .or_else(|| node.child_by_field_name("left")),
            _ => None,
        };
        names.extend(declared.and_then(|name| name.utf8_text(source.as_bytes()).ok()));
        if node.kind() != "token_tree" && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return names;
            }
        }
    }
}

/// One unresolved call: the calling function, the edge, the callee marker.
struct Call<'a> {
    caller: &'a str,
    edge: &'a str,
    marker: &'a str,
}

/// Lists functions that call into the outside world.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`EffectsError`] for each typed absence, and for a `from` name that several
/// functions share.
pub fn effects(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &EffectsOptions<'_>,
) -> Result<EffectsReport, EffectsError> {
    let graph = ReachGraph::new(records, index);

    // ── functions in scope ───────────────────────────────────────────────────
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
        return Err(EffectsError::NoRustFunctions);
    }
    let under = |function: &Function<'_>| {
        options
            .under
            .is_none_or(|prefix| path_is_under_prefix(function.path, prefix))
    };
    if let Some(prefix) = options.under
        && !functions.values().any(under)
    {
        return Err(EffectsError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }

    // ── what `from` reaches ──────────────────────────────────────────────────
    let anchor = options
        .from
        .map(|handle| find_function(&functions, handle))
        .transpose()?;
    let outbound = anchor.map(|_| graph.outbound(records, options.include_ambiguous));
    let reached = anchor
        .zip(outbound.as_ref())
        .map(|(start, outbound)| walk(start, outbound, options.max_depth));

    // ── unresolved calls of functions in scope ───────────────────────────────
    let calls = unresolved_calls(records, &graph, &functions);
    let first_callers = first_call_owners(&calls, &graph, &functions);
    let imports = read_imports(records, &graph, index);

    let mut tests_skipped = 0;
    let mut unproven = 0;
    let mut rows: Vec<(EffectKind, EffectRow)> = Vec::new();
    for call in &calls {
        let (Some(function), Some((written, marker_span))) = (
            functions.get(call.caller),
            graph.nodes.get(call.marker).copied().and_then(marker_facts),
        ) else {
            continue;
        };
        let hop = reached.as_ref().map(|walk| walk.visited.get(call.caller));
        if !under(function) || hop == Some(None) {
            continue;
        }
        let file = (index.owner_of(call.caller), function.path);
        let callee = compact_path(written);
        let (api, path_basis) = match resolve_callee(&callee, &imports, file) {
            Callee::Imported(api, basis) => (api, basis),
            Callee::Unbound => (callee.trim_start_matches("::").to_owned(), "full_path"),
            Callee::Conflicting(paths) => {
                let effect = |path: &String| classify(path, options.also).is_some();
                unproven += usize::from(paths.iter().any(effect));
                continue;
            }
            Callee::Unreadable => {
                unproven += 1;
                continue;
            }
        };
        let Some((kind, matched_by)) = classify(&api, options.also) else {
            // A name bound to one other path (`use crate::fs`) is settled and
            // is no effect; an unbound one might come from anywhere.
            unproven += usize::from(path_basis == "full_path" && could_be_cataloged(&callee));
            continue;
        };
        // A bare name can be a local variable, the head of a path a local type.
        let shadowed = match callee.split_once("::") {
            None => may_be_shadowed(function.body, &callee),
            Some((head, _)) => declares_type(function, head),
        };
        if shadowed {
            unproven += 1;
            continue;
        }
        if !options.kinds.is_empty() && !options.kinds.contains(&kind) {
            continue;
        }
        if function.is_test && !options.include_tests {
            tests_skipped += 1;
            continue;
        }
        let call_span = marker_span
            .filter(|_| first_callers.get(call.marker).copied().flatten() == Some(call.caller));
        rows.push((
            kind,
            EffectRow {
                kind: kind.as_str(),
                api,
                matched_by,
                path_basis,
                record_id: call.caller.to_owned(),
                symbol_name: function.name.to_owned(),
                role: function.role,
                repo_relative_path: function.path.to_owned(),
                span: function.span,
                written_callee: written.to_owned(),
                call_edge_record_id: call.edge.to_owned(),
                callee_record_id: call.marker.to_owned(),
                call_span,
                call_span_absent_reason: call_span
                    .is_none()
                    .then_some("first_call_site_is_in_another_function"),
                reach: reached.as_ref().zip(hop.flatten()).map(|(walk, (hop, _))| {
                    EffectReach::of_witness(
                        *hop,
                        witness_chain(call.caller, &walk.visited, &graph.nodes),
                    )
                }),
                repository_id: index.owner_of(call.caller).map(str::to_owned),
            },
        ));
    }

    let depth_capped = reached.as_ref().is_some_and(|walk| walk.depth_capped);
    if rows.is_empty() {
        return Err(EffectsError::NoEffects {
            unproven_call_count: unproven,
            test_row_count: tests_skipped,
            depth_capped,
        });
    }
    rows.sort_by(|(a_kind, a), (b_kind, b)| (a_kind, row_key(a)).cmp(&(b_kind, row_key(b))));
    let mut kind_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut callers: BTreeSet<&str> = BTreeSet::new();
    for (_, row) in &rows {
        *kind_counts.entry(row.kind).or_default() += 1;
        callers.insert(row.record_id.as_str());
    }
    let function_count = callers.len();
    let total_row_count = rows.len();
    rows.truncate(options.limit);
    Ok(EffectsReport {
        order: ORDER,
        kind_counts,
        function_count,
        total_row_count,
        test_row_count: tests_skipped,
        unproven_call_count: unproven,
        limit: options.limit,
        truncated: total_row_count > rows.len(),
        from: anchor.zip(reached.as_ref()).map(|(id, walk)| EffectAnchor {
            record_id: id.to_owned(),
            symbol_name: functions
                .get(id)
                .map_or_else(String::new, |f| f.name.to_owned()),
            reached_function_count: walk.visited.len(),
            max_depth: options.max_depth,
            depth_capped,
            traversal: EffectAnchor::traversal(options.include_ambiguous),
        }),
        rows: rows.into_iter().map(|(_, row)| row).collect(),
        corpus_mode: "head_anchored",
        disclaimer: EFFECTS_DISCLAIMER,
    })
}

/// The facts read off one Rust function, method or test `Symbol`.
pub(super) struct Function<'a> {
    pub(super) name: &'a str,
    pub(super) path: &'a str,
    pub(super) span: Option<SourceSpan>,
    pub(super) role: Option<&'static str>,
    pub(super) is_test: bool,
    /// The stored source body, when the scan kept one.
    pub(super) body: Option<&'a str>,
}

impl<'a> Function<'a> {
    pub(super) fn read(record: &'a GraphRecord) -> Option<Self> {
        Self::read_kinds(record, &["function", "method", "test"])
    }

    /// The same facts of a Rust `Symbol` whose kind is one of `kinds`.
    pub(super) fn read_kinds(record: &'a GraphRecord, kinds: &[&str]) -> Option<Self> {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(symbol_kind),
            name: Some(name),
            repo_relative_path: Some(path),
            language: Some(language),
            span,
            role,
            summary,
            ..
        } = record
        else {
            return None;
        };
        (language == "rust" && kinds.contains(&symbol_kind.as_str())).then_some(Self {
            name,
            path,
            span: *span,
            role: role.map(SymbolRole::as_str),
            is_test: is_test_symbol(record),
            body: stored_body(summary),
        })
    }
}

/// The one function `handle` names, by record ID or exact qualified name.
pub(super) fn find_function<'a>(
    functions: &BTreeMap<&'a str, Function<'a>>,
    handle: &str,
) -> Result<&'a str, EffectsError> {
    if let Some((id, _)) = functions.get_key_value(handle) {
        return Ok(id);
    }
    let named: Vec<&'a str> = functions
        .iter()
        .filter(|(_, function)| function.name == handle)
        .map(|(id, _)| *id)
        .collect();
    match named.as_slice() {
        [] => Err(EffectsError::SymbolNotFound {
            handle: handle.to_owned(),
        }),
        [only] => Ok(only),
        _ => Err(EffectsError::AmbiguousSymbol {
            handle: handle.to_owned(),
            candidates: named.into_iter().map(str::to_owned).collect(),
        }),
    }
}

/// The current unresolved `CALLS` edges leaving `functions`, one per edge ID.
fn unresolved_calls<'a>(
    records: &'a [GraphRecord],
    graph: &ReachGraph<'a, '_>,
    functions: &BTreeMap<&'a str, Function<'a>>,
) -> Vec<Call<'a>> {
    let mut calls: BTreeMap<&str, Call<'a>> = BTreeMap::new();
    for (position, record) in records.iter().enumerate() {
        if let GraphRecord::Edge {
            id,
            label: EdgeLabel::Calls,
            source,
            target,
            resolution: Some(CallResolution::Unresolved),
            ..
        } = record
            && functions.contains_key(source.as_str())
            && graph.current_edge(record, position)
        {
            calls.insert(
                id,
                Call {
                    caller: source,
                    edge: id,
                    marker: target,
                },
            );
        }
    }
    calls.into_values().collect()
}

/// The callee as written and the place of its first call.
fn marker_facts(marker: &GraphRecord) -> Option<(&str, Option<SourceSpan>)> {
    match marker {
        GraphRecord::Node {
            kind: NodeKind::Diagnostic,
            name: Some(name),
            span,
            ..
        } => Some((name, *span)),
        _ => None,
    }
}

/// Per marker, the innermost calling function whose span holds the marker.
fn first_call_owners<'a>(
    calls: &[Call<'a>],
    graph: &ReachGraph<'a, '_>,
    functions: &BTreeMap<&'a str, Function<'a>>,
) -> BTreeMap<&'a str, Option<&'a str>> {
    let mut best: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
    for call in calls {
        let marker = graph.nodes.get(call.marker).copied().and_then(marker_facts);
        let (Some((_, Some(site))), Some(outer)) =
            (marker, functions.get(call.caller).and_then(|f| f.span))
        else {
            continue;
        };
        if outer.start_byte <= site.start_byte && site.end_byte <= outer.end_byte {
            let candidate = (outer.end_byte - outer.start_byte, call.caller);
            best.entry(call.marker)
                .and_modify(|current| *current = (*current).min(candidate))
                .or_insert(candidate);
        }
    }
    best.into_iter()
        .map(|(marker, (_, caller))| (marker, Some(caller)))
        .collect()
}

fn classify(api: &str, also: &[EffectRule]) -> Option<(EffectKind, &'static str)> {
    catalog_kind(api)
        .map(|kind| (kind, "std_catalog"))
        .or_else(|| {
            also.iter()
                .find(|rule| rule.matches(api))
                .map(|rule| (rule.kind, "also"))
        })
}

type RowKey<'a> = (
    usize,
    &'a str,
    Option<usize>,
    &'a str,
    &'a str,
    &'a str,
    &'a str,
);

fn row_key(row: &EffectRow) -> RowKey<'_> {
    (
        row.reach.as_ref().map_or(0, |reach| reach.hop),
        &row.repo_relative_path,
        row.span.map(|span| span.start_byte),
        &row.symbol_name,
        &row.api,
        &row.written_callee,
        &row.call_edge_record_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_api_has_two_kinds() {
        let mut seen = BTreeSet::new();
        for kind in EffectKind::ALL {
            for entry in kind.catalog() {
                assert!(seen.insert(*entry), "{entry} is cataloged twice");
                assert_eq!(catalog_kind(&format!("std::{entry}")), Some(kind));
            }
        }
    }

    #[test]
    fn async_twins_mirror_only_the_io_modules() {
        assert_eq!(catalog_kind("tokio::fs::write"), Some(EffectKind::FsWrite));
        assert_eq!(
            catalog_kind("tokio::process::Command::new"),
            Some(EffectKind::Process)
        );
        assert_eq!(catalog_kind("tokio::process::exit"), None);
        assert_eq!(catalog_kind("tokio::env::var"), None);
        assert_eq!(catalog_kind("clap::Command::new"), None);
        assert_eq!(catalog_kind("fs::write"), None);
    }

    /// Issue #680: such a body used to count as one that does not parse.
    #[test]
    fn a_struct_pattern_field_attribute_does_not_hide_the_calls() {
        let body = "fn f(s: S) { let S { #[cfg(x)] a } = s; spawn(a) }";
        assert!(!may_be_shadowed(Some(body), "spawn"));
        assert!(may_be_shadowed(Some(body), "a"));
    }

    /// The names that a function can declare, and those it only mentions.
    #[test]
    fn declared_types_are_the_names_that_items_and_parameters_introduce() {
        let body = "fn f<A, B: Bound, const N: usize>(x: Used) -> Out {\n\
             struct S<T = Fallback>(T); enum E { Variant } union U { a: u8 }\n\
             trait Tr { type Assoc; } type Alias = Target; mod m { struct Deep; }\n\
             let c = || { struct InClosure; }; mac!(struct InMacro;); Path::call(x) }";
        let names = |body: &str| -> Vec<String> {
            let syntax = parse_rust(&mut rust_parser().expect("grammar"), body).expect("tree");
            declared_types(syntax.tree.root_node(), body)
                .into_iter()
                .map(str::to_owned)
                .collect()
        };
        let declared = [
            "A",
            "Alias",
            "B",
            "Deep",
            "E",
            "InClosure",
            "S",
            "T",
            "Tr",
            "U",
            "m",
        ];
        assert_eq!(names(body), declared);
        assert!(names("fn f() {}").is_empty());

        let function = |name, body| Function {
            name,
            path: "src/lib.rs",
            span: None,
            role: None,
            is_test: false,
            body,
        };
        for name in declared {
            assert!(declares_type(&function("f", Some(body)), name), "{name}");
        }
        for name in [
            "Used", "Bound", "Out", "Target", "Variant", "InMacro", "Path",
        ] {
            assert!(!declares_type(&function("f", Some(body)), name), "{name}");
        }
        assert!(declares_type(
            &function("Holder<P> for impl<P>::f", None),
            "P"
        ));
        assert!(!declares_type(&function("f", None), "P"));
    }

    #[test]
    fn parent_module_files_follow_the_module_tree() {
        let parents = |path: &str| parent_module_files(path).join(" ");
        assert_eq!(
            parents("src/cli/scan.rs"),
            "src/cli.rs src/cli/lib.rs src/cli/main.rs src/cli/mod.rs"
        );
        assert_eq!(
            parents("src/cli/mod.rs"),
            "src.rs src/lib.rs src/main.rs src/mod.rs"
        );
        assert_eq!(parents("src/lib.rs"), "");
        assert_eq!(parents("build.rs"), "");
    }

    #[test]
    fn only_a_partial_catalog_path_is_unproven() {
        assert!(could_be_cataloged("fs::read"));
        assert!(could_be_cataloged("Command::new"));
        assert!(!could_be_cataloged("new"), "one segment says nothing");
        assert!(!could_be_cataloged("s::read"), "segments match whole");
        assert!(!could_be_cataloged("clap::Command::new"));
    }

    #[test]
    fn error_codes_and_exit_codes_are_stable() {
        let no_effects = EffectsError::NoEffects {
            unproven_call_count: 0,
            test_row_count: 0,
            depth_capped: false,
        };
        assert_eq!(
            (no_effects.code(), no_effects.exit_code()),
            ("no_effects", 2)
        );
        let ambiguous = EffectsError::AmbiguousSymbol {
            handle: "x".to_owned(),
            candidates: Vec::new(),
        };
        assert_eq!(
            (ambiguous.code(), ambiguous.exit_code()),
            ("ambiguous_symbol", 1)
        );
    }
}
