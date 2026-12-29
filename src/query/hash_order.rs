//! `eg query hash-order`: where the random order of a `HashMap` or `HashSet`
//! can reach a result.
//!
//! Rust seeds the default hasher afresh, so two runs over the same content
//! walk a map in different orders. That is harmless when the function counts,
//! or fills a `BTreeMap`, or sorts afterwards. It is a bug that no unit test
//! holds still for when the function pushes into a `Vec`, takes the first
//! match or breaks a tie. This lane tells the two apart.
//!
//! It joins four things the graph already stores: each function's body, the
//! file's `use` declarations (is this `HashMap` the one in `std`?), struct
//! fields (`self.items` is a map) and resolved `CALLS` (what does `build()`
//! return?). [`types`] reads types from those, [`flow`] follows the items.
//!
//! With `from`, only functions that one function reaches are kept, each with a
//! witness call chain: can the output of *this* entry point vary?
//!
//! Order is byte-stable: verdict, hop, path, function start, function name,
//! record ID, site ordinal.

pub(super) mod flow;
pub(super) mod types;

use std::collections::BTreeMap;

use self::flow::{Body, BodySites, Verdict};
use self::types::{Ty, TypeDecl, TypeDecls, TypeReader};
use super::effects::{
    EffectAnchor, EffectReach, EffectsError, Function, declares_type, find_function, read_imports,
};
use super::near_clones::{rust_parser, stored_body};
use super::panic_reach::{OutEdge, ReachGraph, walk, witness_chain};
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, GraphRecord, NodeKind, SourceSpan};

/// Default `--limit` for `eg query hash-order`.
pub const HASH_ORDER_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query hash-order`.
pub const HASH_ORDER_MAX_LIMIT: usize = 5000;

/// Default `--max-depth` of the `--from` walk.
pub const HASH_ORDER_DEFAULT_MAX_DEPTH: usize = 12;

/// Maximum accepted `--max-depth` of the `--from` walk.
pub const HASH_ORDER_MAX_DEPTH: usize = 32;

/// The lane's standing disclaimer, carried on every answer.
pub const HASH_ORDER_DISCLAIMER: &str = "Leads, not proof: a row says a Rust function lets the \
     iteration order of a randomly seeded map or set into what it builds, not that a caller \
     notices. The caller may sort, or the collection may hold one item. A function without a row \
     is not proven deterministic: types that no annotation, constructor, field or return type \
     states, iteration written in a macro's arguments, `{:?}` and serialization of a map, `?` in \
     a loop and dependencies are outside this lane.";

const ORDER: &str = "verdict (exposed, unclear), hop asc, repo_relative_path asc, function start \
     asc, symbol_name asc, record_id asc, site_ordinal asc";

/// Options for [`hash_order`].
#[derive(Debug, Clone, Copy)]
pub struct HashOrderOptions<'a> {
    /// Restrict functions to one repository record ID.
    pub repo: Option<&'a str>,
    /// Keep only functions under this repo-relative path prefix.
    pub under: Option<&'a str>,
    /// Keep only functions this one (exact name or record ID) reaches.
    pub from: Option<&'a str>,
    /// Hop bound of the `from` walk.
    pub max_depth: usize,
    /// Let the `from` walk follow `ambiguous` `CALLS` edges too.
    pub include_ambiguous: bool,
    /// Report test-role functions as well.
    pub include_tests: bool,
    /// Report iterations whose use the lane cannot judge as well.
    pub include_unclear: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for HashOrderOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            under: None,
            from: None,
            max_depth: HASH_ORDER_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            include_tests: false,
            include_unclear: false,
            limit: HASH_ORDER_DEFAULT_LIMIT,
        }
    }
}

/// One iteration over a randomly ordered collection.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct HashOrderRow {
    /// `exposed` or `unclear`.
    pub verdict: &'static str,
    /// What the items reach: `collected`, `appended`, `written`,
    /// `first_match`, `tie_break`, `position`, `float_sum`; for `unclear` also
    /// `passed_on`, `loop_effect`, `heap_order` and `maybe_sorted`.
    pub order_use: &'static str,
    /// The collection as a variable or field path, when it is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// Full path of its type.
    pub collection_type: String,
    /// What states the type: `annotation`, `constructor`, `field` or
    /// `function_return`.
    pub type_basis: &'static str,
    /// `for`, `extend`, or the method that starts the iteration.
    pub iterated_by: &'static str,
    /// Record ID of the function.
    pub record_id: String,
    /// Qualified name of the function.
    pub symbol_name: String,
    /// `production` or `test`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Which such iteration of the function this is, from 0 in source order.
    pub site_ordinal: usize,
    /// Why the iteration has no span of its own.
    pub site_span_absent_reason: &'static str,
    /// Present with `from`: how it reaches this function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reach: Option<EffectReach>,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Deterministic hash-order report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct HashOrderReport {
    /// Documented row order.
    pub order: &'static str,
    /// Iterations whose order can reach a result, before truncation.
    pub exposed_count: usize,
    /// Iterations the lane cannot judge; rows only with `include_unclear`.
    pub unclear_count: usize,
    /// Iterations that cannot show the order.
    pub settled_count: usize,
    /// Exposed iterations by `order_use`.
    pub order_use_counts: BTreeMap<&'static str, usize>,
    /// Iterations left out because their function is test code.
    pub test_site_count: usize,
    /// Iterations over a type named like a random-order collection that no
    /// import proves to be one.
    pub unproven_site_count: usize,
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
    pub rows: Vec<HashOrderRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the hash-order lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum HashOrderError {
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
        "no iteration in scope is seen to expose hash order ({settled_count} settled, \
         {unclear_count} unclear, {unproven_site_count} unproven and {test_site_count} test-code \
         iterations left out{})",
        if *.depth_capped { "; the walk stopped at --max-depth" } else { "" }
    )]
    NoHashOrder {
        /// See [`HashOrderReport::settled_count`].
        settled_count: usize,
        /// See [`HashOrderReport::unclear_count`].
        unclear_count: usize,
        /// See [`HashOrderReport::test_site_count`].
        test_site_count: usize,
        /// See [`HashOrderReport::unproven_site_count`].
        unproven_site_count: usize,
        /// Whether a `from` walk was cut off.
        depth_capped: bool,
    },
}

impl HashOrderError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoRustFunctions => "no_rust_functions",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::SymbolNotFound { .. } => "no_match",
            Self::AmbiguousSymbol { .. } => "ambiguous_symbol",
            Self::NoHashOrder { .. } => "no_hash_order",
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
            | Self::NoHashOrder { .. } => 2,
        }
    }
}

/// The `Err` of a `from` lookup, as this lane's own.
fn lookup_error(error: EffectsError, handle: &str) -> HashOrderError {
    match error {
        EffectsError::AmbiguousSymbol { handle, candidates } => {
            HashOrderError::AmbiguousSymbol { handle, candidates }
        }
        _ => HashOrderError::SymbolNotFound {
            handle: handle.to_owned(),
        },
    }
}

/// Every live Rust struct and type alias with a stored body, by repository and last name.
pub(super) fn read_type_decls<'a>(
    graph: &ReachGraph<'a, '_>,
    index: &'a RepositoryIndex,
) -> TypeDecls<'a> {
    let mut decls: TypeDecls<'a> = BTreeMap::new();
    for (id, record) in &graph.nodes {
        if let GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(symbol_kind),
            name: Some(name),
            repo_relative_path: Some(path),
            language: Some(language),
            summary,
            ..
        } = record
            && language == "rust"
            && matches!(symbol_kind.as_str(), "struct" | "type_alias")
            && let Some(body) = stored_body(summary)
        {
            let last = name.rsplit("::").next().unwrap_or(name);
            decls
                .entry((index.owner_of(id), last))
                .or_default()
                .push(TypeDecl {
                    path,
                    body,
                    is_alias: symbol_kind == "type_alias",
                });
        }
    }
    decls
}

/// The type the function `caller` gets back from a call written with the last
/// segment `callee`: what every resolved target of that name declares, when
/// they agree on the kind of type.
pub(super) fn returned_by_callee<'a>(
    callee: &str,
    targets: &[OutEdge<'a>],
    functions: &BTreeMap<&'a str, Function<'a>>,
    index: &'a RepositoryIndex,
    types: &TypeReader<'a, '_>,
) -> Option<Ty<'a>> {
    let mut agreed: Option<Ty<'a>> = None;
    for (target, _, _) in targets
        .iter()
        .filter(|(_, _, resolution)| *resolution == CallResolution::Resolved)
    {
        let Some(function) = functions.get(target) else {
            continue;
        };
        if function.name.rsplit("::").next() != Some(callee) {
            continue;
        }
        let file = (index.owner_of(target), function.path);
        let ty = types.returned(target, function.name, function.body?, file)?;
        if agreed.as_ref().is_some_and(|known| known.class != ty.class) {
            return None;
        }
        agreed = Some(ty);
    }
    agreed
}

/// Lists where hash iteration order can reach a result.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`HashOrderError`] for each typed absence, and for a `from` name that
/// several functions share.
pub fn hash_order(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &HashOrderOptions<'_>,
) -> Result<HashOrderReport, HashOrderError> {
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
        return Err(HashOrderError::NoRustFunctions);
    };
    let under = |function: &Function<'_>| {
        options
            .under
            .is_none_or(|prefix| path_is_under_prefix(function.path, prefix))
    };
    if let Some(prefix) = options.under
        && !functions.values().any(under)
    {
        return Err(HashOrderError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }

    let anchor = options
        .from
        .map(|handle| find_function(&functions, handle).map_err(|e| lookup_error(e, handle)))
        .transpose()?;
    let outbound = graph.outbound(records, options.include_ambiguous);
    let reached = anchor.map(|start| walk(start, &outbound, options.max_depth));
    let depth_capped = reached.as_ref().is_some_and(|walk| walk.depth_capped);

    let imports = read_imports(records, &graph, index);
    let types = TypeReader::new(&imports, read_type_decls(&graph, index), parser);

    let mut report = HashOrderReport {
        order: ORDER,
        exposed_count: 0,
        unclear_count: 0,
        settled_count: 0,
        order_use_counts: BTreeMap::new(),
        test_site_count: 0,
        unproven_site_count: 0,
        unreadable_function_count: 0,
        total_row_count: 0,
        limit: options.limit,
        truncated: false,
        from: None,
        rows: Vec::new(),
        corpus_mode: "head_anchored",
        disclaimer: HASH_ORDER_DISCLAIMER,
    };
    let mut rows: Vec<(Verdict, HashOrderRow)> = Vec::new();
    for (id, function) in &functions {
        let hop = reached.as_ref().map(|walk| walk.visited.get(id));
        if !under(function) || hop == Some(None) {
            continue;
        }
        let targets = outbound.get(id).map_or(&[][..], Vec::as_slice);
        let Some(found) = sites_of(id, function, targets, &functions, index, &types) else {
            report.unreadable_function_count += 1;
            continue;
        };
        if function.is_test && !options.include_tests {
            report.test_site_count += found.sites.len() + found.unproven;
            continue;
        }
        report.unproven_site_count += found.unproven;
        let reach = reached.as_ref().zip(hop.flatten()).map(|(walk, (hop, _))| {
            EffectReach::of_witness(*hop, witness_chain(id, &walk.visited, &graph.nodes))
        });
        for (site_ordinal, site) in found.sites.into_iter().enumerate() {
            let verdict = match site.verdict {
                Verdict::Settled => {
                    report.settled_count += 1;
                    continue;
                }
                Verdict::Unclear => {
                    report.unclear_count += 1;
                    if !options.include_unclear {
                        continue;
                    }
                    "unclear"
                }
                Verdict::Exposed => {
                    report.exposed_count += 1;
                    *report.order_use_counts.entry(site.order_use).or_default() += 1;
                    "exposed"
                }
            };
            rows.push((
                site.verdict,
                HashOrderRow {
                    verdict,
                    order_use: site.order_use,
                    collection: site.collection,
                    collection_type: site.collection_type,
                    type_basis: site.type_basis,
                    iterated_by: site.iterated_by,
                    record_id: (*id).to_owned(),
                    symbol_name: function.name.to_owned(),
                    role: function.role,
                    repo_relative_path: function.path.to_owned(),
                    span: function.span,
                    site_ordinal,
                    site_span_absent_reason: "stored_body_has_no_line_numbers",
                    reach: reach.clone(),
                    repository_id: index.owner_of(id).map(str::to_owned),
                },
            ));
        }
    }
    if rows.is_empty() {
        return Err(HashOrderError::NoHashOrder {
            settled_count: report.settled_count,
            unclear_count: report.unclear_count,
            test_site_count: report.test_site_count,
            unproven_site_count: report.unproven_site_count,
            depth_capped,
        });
    }
    rows.sort_by(|(a_verdict, a), (b_verdict, b)| {
        (a_verdict, row_key(a)).cmp(&(b_verdict, row_key(b)))
    });
    report.total_row_count = rows.len();
    report.truncated = rows.len() > options.limit;
    rows.truncate(options.limit);
    report.rows = rows.into_iter().map(|(_, row)| row).collect();
    report.from = anchor.zip(reached.as_ref()).map(|(id, walk)| EffectAnchor {
        record_id: id.to_owned(),
        symbol_name: functions
            .get(id)
            .map_or_else(String::new, |f| f.name.to_owned()),
        reached_function_count: walk.visited.len(),
        max_depth: options.max_depth,
        depth_capped,
        traversal: EffectAnchor::traversal(options.include_ambiguous),
    });
    Ok(report)
}

/// The iterations of one function, or `None` when its body is unreadable.
fn sites_of<'a>(
    id: &'a str,
    function: &Function<'a>,
    targets: &[OutEdge<'a>],
    functions: &BTreeMap<&'a str, Function<'a>>,
    index: &'a RepositoryIndex,
    types: &TypeReader<'a, '_>,
) -> Option<BodySites> {
    let source = function.body?;
    let tree = types.parse(source)?;
    let returned = |callee: &str| returned_by_callee(callee, targets, functions, index, types);
    let file = (index.owner_of(id), function.path);
    let mut found = Body::new(&tree, source, file, function.name, types, &returned)?.sites();
    // A type the function declares itself is not the imported one.
    if !found.sites.is_empty()
        && ["HashMap", "HashSet"]
            .iter()
            .any(|name| declares_type(function, name))
    {
        found.unproven += found.sites.len();
        found.sites.clear();
    }
    Some(found)
}

type RowKey<'a> = (usize, &'a str, Option<usize>, &'a str, &'a str, usize);

fn row_key(row: &HashOrderRow) -> RowKey<'_> {
    (
        row.reach.as_ref().map_or(0, |reach| reach.hop),
        &row.repo_relative_path,
        row.span.map(|span| span.start_byte),
        &row.symbol_name,
        &row.record_id,
        row.site_ordinal,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_and_exit_codes_are_stable() {
        let handle = || "x".to_owned();
        for (error, code, exit) in [
            (HashOrderError::NoRustFunctions, "no_rust_functions", 2),
            (
                HashOrderError::ScopeNotFound { prefix: handle() },
                "scope_not_found",
                2,
            ),
            (
                HashOrderError::SymbolNotFound { handle: handle() },
                "no_match",
                2,
            ),
            (
                HashOrderError::AmbiguousSymbol {
                    handle: handle(),
                    candidates: Vec::new(),
                },
                "ambiguous_symbol",
                1,
            ),
            (
                HashOrderError::NoHashOrder {
                    settled_count: 0,
                    unclear_count: 0,
                    test_site_count: 0,
                    unproven_site_count: 0,
                    depth_capped: false,
                },
                "no_hash_order",
                2,
            ),
        ] {
            assert_eq!((error.code(), error.exit_code()), (code, exit));
        }
    }
}
