//! `eg query panic-reach`: which public entry points can reach a panic.
//!
//! Two inventories already know where this code can panic: `unwrap-expect`
//! (#223, `.unwrap()` / `.expect()` call sites) and `risk-markers` (#210,
//! `panic!` / `todo!` / `unimplemented!` / `unreachable!`). The public API lane
//! (#213) knows what a caller outside the crate can name, and the call graph
//! knows who calls whom. None of them answers the question a library user or
//! reviewer asks: **"if I call this public function, can it panic, and how?"**
//!
//! This lane joins them. For every public entry point it walks the outbound
//! `CALLS` closure (resolved edges by default) up to `max_depth` hops and
//! reports the production panic sites the entry point can reach, the nearest
//! one, and one deterministic witness call chain to it.
//!
//! Entry points (closed set):
//!
//! Test-role symbols (`#[cfg(test)] pub mod` helpers) are never entry points,
//! and methods are read from the library crate only (not `src/bin/**`).
//!
//! - `public_fn`: a `function` item on the public API surface, declared;
//! - `reexported_fn`: a `function` reached only through a `pub use`;
//! - `public_method`: a `method` whose visibility is exactly `pub`, whose
//!   owner (its qualified name minus the last segment) is a `struct` / `enum` /
//!   `trait` on the public API surface.
//!
//! Panic sites (closed set, production only):
//!
//! - `unwrap` / `expect`: `PanicRiskSite` records in `production` context;
//! - `panic` / `stub`: classified macro markers whose enclosing symbol is not
//!   test code.
//!
//! A site without an enclosing symbol (module top level) cannot be reached by
//! a call and is counted in `unattributed_site_count`, never dropped silently.
//!
//! Ordering is byte-stable: `reachable_site_count` descending, then
//! `nearest_hop` ascending, then `repo_relative_path`, `symbol_name` and
//! `record_id` ascending. The witness path is chosen by a level-synchronized
//! BFS that visits the frontier and each node's edges in record-ID order, so
//! every hop takes the smallest `(parent, edge)` pointer at its depth.
//!
//! Over a `scan-history` store the lane is HEAD-anchored per record: only the
//! version written at its repository's stamped HEAD is read, so a panic-site ID
//! that moved between functions is attributed where it sits at HEAD.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::liveness::Liveness;
use super::{RepositoryIndex, public_api_surface, risk_markers, unwrap_expect_sites};
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, NodeKind, SourceSpan, SymbolRole};

/// Default `--max-depth` for `eg query panic-reach`.
pub const PANIC_REACH_DEFAULT_MAX_DEPTH: usize = 6;

/// Maximum accepted `--max-depth` for `eg query panic-reach`.
pub const PANIC_REACH_MAX_DEPTH: usize = 32;

/// Default `--limit` for `eg query panic-reach`.
pub const PANIC_REACH_DEFAULT_LIMIT: usize = 50;

/// Maximum accepted `--limit` for `eg query panic-reach`.
pub const PANIC_REACH_MAX_LIMIT: usize = 1000;

/// The lane's standing disclaimer, carried on every answer.
pub const PANIC_REACH_DISCLAIMER: &str = "Leads, not proof: a row says a call path exists in \
     the parsed call graph from a public entry point to a production unwrap/expect/panic!/stub \
     site. It does not say the panic is reachable at runtime (a guard may rule it out), and a \
     clean entry point is not proven panic-free: indexing, arithmetic overflow, assert! and \
     calls the resolver could not bind are outside this lane.";

const RANKING_BASIS: &str = "reachable_site_count desc";
const TIE_BREAK: &str = "nearest_hop asc, repo_relative_path asc, symbol_name asc, record_id asc";
const SITE_BASIS: &str = "production .unwrap()/.expect() call sites (#223) and \
     panic!/todo!/unimplemented!/unreachable! markers outside test code (#210)";

/// Options for [`panic_reach`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanicReachOptions<'a> {
    /// Restrict entry points and sites to one repository record ID.
    pub repo: Option<&'a str>,
    /// Hop bound of the outbound walk; hop 0 is the entry point's own body.
    pub max_depth: usize,
    /// Also walk `ambiguous` `CALLS` edges (every same-named candidate).
    pub include_ambiguous: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for PanicReachOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            max_depth: PANIC_REACH_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            limit: PANIC_REACH_DEFAULT_LIMIT,
        }
    }
}

/// One panic site cited by a row.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct PanicSiteRef {
    /// Stable record ID of the `PanicRiskSite` / `Diagnostic` record.
    pub record_id: String,
    /// Closed category: `unwrap`, `expect`, `panic` or `stub`.
    pub category: &'static str,
    /// Repository-relative file of the site.
    pub repo_relative_path: String,
    /// Source span of the site.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
}

/// One hop of a witness call chain.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct PanicWitnessStep {
    /// Stable record ID of the symbol at this hop.
    pub record_id: String,
    /// Qualified name of the symbol.
    pub symbol_name: String,
    /// Repository-relative file of the symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_relative_path: Option<String>,
    /// Source span of the symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// The `CALLS` edge that reached this hop; absent on the entry point.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_edge_record_id: Option<String>,
    /// Resolution of that edge: `resolved` or `ambiguous`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_resolution: Option<&'static str>,
}

/// One ranked public entry point that reaches at least one panic site.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct PanicReachRow {
    /// 1-based rank after the documented ordering.
    pub rank: usize,
    /// Stable record ID of the entry-point `Symbol`.
    pub record_id: String,
    /// Qualified name of the entry point.
    pub symbol_name: String,
    /// `function` or `method`.
    pub symbol_kind: String,
    /// Externally visible path (functions only; methods carry their owner's).
    pub api_path: String,
    /// Why this symbol is an entry point: `public_fn`, `reexported_fn` or
    /// `public_method`.
    pub entry_basis: &'static str,
    /// Repository-relative file of the entry point.
    pub repo_relative_path: String,
    /// Source span of the entry point.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Distinct panic sites reachable within `max_depth` hops.
    pub reachable_site_count: usize,
    /// Panic sites in the entry point's own body (hop 0).
    pub direct_site_count: usize,
    /// Distinct reachable symbols that contain at least one site.
    pub panicking_symbol_count: usize,
    /// Reachable sites per category, keys sorted.
    pub categories: BTreeMap<&'static str, usize>,
    /// Hop distance of the nearest panicking symbol (0 = own body).
    pub nearest_hop: usize,
    /// The first site (path, byte order) in the nearest panicking symbol.
    pub nearest_site: PanicSiteRef,
    /// Witness call chain from the entry point to the nearest panicking
    /// symbol, entry point first.
    pub witness: Vec<PanicWitnessStep>,
    /// `resolved` when every witness edge is resolved, else `ambiguous`.
    pub path_resolution: &'static str,
    /// Whether the walk stopped at `max_depth` with unvisited callees left:
    /// the counts are then lower bounds.
    pub depth_capped: bool,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Deterministic panic-reach report.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct PanicReachReport {
    /// Documented ranking basis.
    pub ranking_basis: &'static str,
    /// Documented stable tie-break chain.
    pub tie_break: &'static str,
    /// What counts as a panic site.
    pub site_basis: &'static str,
    /// Edge labels and resolutions the walk follows.
    pub traversal: &'static str,
    /// Hop bound of the walk.
    pub max_depth: usize,
    /// Whether ambiguous `CALLS` edges were walked.
    pub include_ambiguous: bool,
    /// The limit the ranking was truncated to.
    pub limit: usize,
    /// Public entry points considered.
    pub entry_point_count: usize,
    /// Entry points that reach at least one site.
    pub exposed_entry_point_count: usize,
    /// Entry points that reach no site within the bound.
    pub clean_entry_point_count: usize,
    /// Production panic sites in scope with an enclosing symbol.
    pub site_count: usize,
    /// Of those, sites no entry point reaches within the bound.
    pub unreached_site_count: usize,
    /// Production sites with no enclosing symbol (unreachable by a call).
    pub unattributed_site_count: usize,
    /// Rows returned after truncation.
    pub returned_row_count: usize,
    /// Whether `rows` was truncated by `limit`.
    pub truncated: bool,
    /// Ranked rows, most exposed first.
    pub rows: Vec<PanicReachRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the panic-reach lane.
#[derive(thiserror::Error, Debug, Clone, Eq, PartialEq)]
pub enum PanicReachError {
    /// No public Rust function or method in scope.
    #[error(
        "no public Rust function or method in scope (the lane reads a library crate under src/)"
    )]
    NoEntryPoints,
    /// No production panic site in scope.
    #[error("no production unwrap/expect/panic!/stub site in scope")]
    NoPanicSites,
    /// Entry points and sites exist, but no entry point reaches a site.
    #[error("no public entry point reaches a production panic site within {max_depth} hops")]
    NoMatch {
        /// The hop bound that was searched.
        max_depth: usize,
    },
}

impl PanicReachError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoEntryPoints => "no_entry_points",
            Self::NoPanicSites => "no_panic_sites",
            Self::NoMatch { .. } => "no_match",
        }
    }
}

/// One public entry point: the symbol, why it is one, and its API path.
pub(super) struct Entry<'a> {
    pub(super) record: &'a GraphRecord,
    pub(super) basis: &'static str,
    pub(super) api_path: String,
}

pub(super) type OutEdge<'a> = (&'a str, &'a str, CallResolution);

/// Ranks public entry points by the production panic sites they can reach.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`PanicReachError`] for each typed absence: no entry points, no panic
/// sites, or no entry point reaching a site.
pub fn panic_reach(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &PanicReachOptions<'_>,
) -> Result<PanicReachReport, PanicReachError> {
    let graph = ReachGraph::new(records, index);
    let current = |record: &GraphRecord| graph.current(record);
    let nodes = &graph.nodes;

    // ── panic sites, keyed by enclosing symbol ───────────────────────────────
    let mut sites: BTreeMap<&str, PanicSiteRef> = BTreeMap::new();
    let mut owner_of_site: BTreeMap<&str, &str> = BTreeMap::new();
    let mut unattributed: BTreeSet<&str> = BTreeSet::new();

    if let Ok(inventory) = unwrap_expect_sites(records, None, None, index, options.repo) {
        for site in inventory.sites {
            let id = site.record.id();
            if site.context != "production" || !current(site.record) {
                continue;
            }
            let Some(category) = unwrap_category(site.category) else {
                continue;
            };
            let site_ref = site_ref(site.record, category);
            record_site(
                &mut sites,
                &mut owner_of_site,
                &mut unattributed,
                nodes,
                id,
                site.enclosing_symbol,
                site_ref,
            );
        }
    }
    if let Ok(inventory) = risk_markers(records, None, None, index, options.repo) {
        for marker in inventory.markers {
            let id = marker.record.id();
            if !current(marker.record) || marker.enclosing_symbol.is_some_and(is_test_symbol) {
                continue;
            }
            let site_ref = site_ref(marker.record, marker.category.as_str());
            record_site(
                &mut sites,
                &mut owner_of_site,
                &mut unattributed,
                nodes,
                id,
                marker.enclosing_symbol,
                site_ref,
            );
        }
    }
    let sites_by_symbol = group_sites_by_symbol(&sites, &owner_of_site);
    // ── entry points ─────────────────────────────────────────────────────────
    let entries = entry_points(records, index, options.repo, nodes);
    if entries.is_empty() {
        return Err(PanicReachError::NoEntryPoints);
    }
    if owner_of_site.is_empty() {
        return Err(PanicReachError::NoPanicSites);
    }

    let outbound = graph.outbound(records, options.include_ambiguous);

    // ── per-entry bounded BFS ────────────────────────────────────────────────
    let mut reached_sites: BTreeSet<&str> = BTreeSet::new();
    let mut rows: Vec<PanicReachRow> = Vec::new();
    for entry in &entries {
        let walk = walk(entry.record.id(), &outbound, options.max_depth);
        let mut nearest: Option<(usize, &str)> = None;
        let mut categories: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut reachable = 0usize;
        let mut panicking = 0usize;
        for (symbol, (hop, _)) in &walk.visited {
            let Some(list) = sites_by_symbol.get(symbol) else {
                continue;
            };
            panicking += 1;
            reachable += list.len();
            for site in list {
                *categories.entry(site.category).or_default() += 1;
                reached_sites.insert(site.record_id.as_str());
            }
            if nearest.is_none_or(|(h, s)| (*hop, *symbol) < (h, s)) {
                nearest = Some((*hop, symbol));
            }
        }
        let Some((nearest_hop, nearest_symbol)) = nearest else {
            continue;
        };
        let direct = sites_by_symbol.get(entry.record.id()).map_or(0, Vec::len);
        let witness = witness_chain(nearest_symbol, &walk.visited, nodes);
        let path_resolution = if witness
            .iter()
            .any(|s| s.via_resolution == Some(CallResolution::Ambiguous.as_str()))
        {
            "ambiguous"
        } else {
            "resolved"
        };
        let nearest_site = sites_by_symbol
            .get(nearest_symbol)
            .and_then(|list| list.first())
            .map(|s| (*s).clone());
        let Some(nearest_site) = nearest_site else {
            continue;
        };
        let (symbol_name, symbol_kind, path, span) = symbol_facts(entry.record);
        rows.push(PanicReachRow {
            rank: 0,
            record_id: entry.record.id().to_owned(),
            symbol_name,
            symbol_kind,
            api_path: entry.api_path.clone(),
            entry_basis: entry.basis,
            repo_relative_path: path.unwrap_or_default(),
            span,
            reachable_site_count: reachable,
            direct_site_count: direct,
            panicking_symbol_count: panicking,
            categories,
            nearest_hop,
            nearest_site,
            witness,
            path_resolution,
            depth_capped: walk.depth_capped,
            repository_id: index.owner_of(entry.record.id()).map(str::to_owned),
        });
    }

    if rows.is_empty() {
        return Err(PanicReachError::NoMatch {
            max_depth: options.max_depth,
        });
    }
    rows.sort_by(|a, b| {
        b.reachable_site_count
            .cmp(&a.reachable_site_count)
            .then(a.nearest_hop.cmp(&b.nearest_hop))
            .then_with(|| a.repo_relative_path.cmp(&b.repo_relative_path))
            .then_with(|| a.symbol_name.cmp(&b.symbol_name))
            .then_with(|| a.record_id.cmp(&b.record_id))
    });
    let exposed = rows.len();
    let truncated = rows.len() > options.limit;
    rows.truncate(options.limit);
    for (position, row) in rows.iter_mut().enumerate() {
        row.rank = position + 1;
    }
    Ok(PanicReachReport {
        ranking_basis: RANKING_BASIS,
        tie_break: TIE_BREAK,
        site_basis: SITE_BASIS,
        traversal: if options.include_ambiguous {
            "outbound CALLS, resolved and ambiguous"
        } else {
            "outbound CALLS, resolved only"
        },
        max_depth: options.max_depth,
        include_ambiguous: options.include_ambiguous,
        limit: options.limit,
        entry_point_count: entries.len(),
        exposed_entry_point_count: exposed,
        clean_entry_point_count: entries.len() - exposed,
        site_count: owner_of_site.len(),
        unreached_site_count: owner_of_site.len() - reached_sites.len(),
        unattributed_site_count: unattributed.len(),
        returned_row_count: rows.len(),
        truncated,
        rows,
        corpus_mode: "head_anchored",
        disclaimer: PANIC_REACH_DISCLAIMER,
    })
}

const fn unwrap_category(category: &str) -> Option<&'static str> {
    match category.as_bytes() {
        b"unwrap" => Some("unwrap"),
        b"expect" => Some("expect"),
        _ => None,
    }
}

pub(super) const fn is_test_symbol(record: &GraphRecord) -> bool {
    matches!(
        record,
        GraphRecord::Node {
            role: Some(SymbolRole::Test),
            ..
        }
    )
}

pub(super) fn site_ref(record: &GraphRecord, category: &'static str) -> PanicSiteRef {
    let (path, span) = match record {
        GraphRecord::Node {
            repo_relative_path,
            span,
            ..
        } => (repo_relative_path.clone().unwrap_or_default(), *span),
        _ => (String::new(), None),
    };
    PanicSiteRef {
        record_id: record.id().to_owned(),
        category,
        repo_relative_path: path,
        span,
    }
}

pub(super) fn record_site<'a>(
    sites: &mut BTreeMap<&'a str, PanicSiteRef>,
    owner_of_site: &mut BTreeMap<&'a str, &'a str>,
    unattributed: &mut BTreeSet<&'a str>,
    nodes: &BTreeMap<&'a str, &'a GraphRecord>,
    site_id: &'a str,
    enclosing: Option<&'a GraphRecord>,
    site: PanicSiteRef,
) {
    // History views repeat a site id per commit; the HEAD version wins and a
    // site attributed once stays attributed.
    match enclosing
        .map(GraphRecord::id)
        .filter(|id| nodes.contains_key(id))
    {
        Some(owner) => {
            unattributed.remove(site_id);
            owner_of_site.insert(site_id, owner);
            sites.insert(site_id, site);
        }
        None if !owner_of_site.contains_key(site_id) => {
            unattributed.insert(site_id);
        }
        None => {}
    }
}

pub(super) fn symbol_facts(
    record: &GraphRecord,
) -> (String, String, Option<String>, Option<SourceSpan>) {
    match record {
        GraphRecord::Node {
            name,
            symbol_kind,
            repo_relative_path,
            span,
            ..
        } => (
            name.clone().unwrap_or_default(),
            symbol_kind.clone().unwrap_or_default(),
            repo_relative_path.clone(),
            *span,
        ),
        _ => (String::new(), String::new(), None, None),
    }
}

pub(super) fn entry_points<'a>(
    records: &'a [GraphRecord],
    index: &RepositoryIndex,
    repo: Option<&str>,
    nodes: &BTreeMap<&'a str, &'a GraphRecord>,
) -> Vec<Entry<'a>> {
    let surface = public_api_surface(records, index, repo);
    let mut functions: BTreeMap<&str, (&'static str, String)> = BTreeMap::new();
    let mut public_types: BTreeMap<(Option<&str>, &str), String> = BTreeMap::new();
    for item in &surface.items {
        let symbol_id = if item.via_reexport {
            item.target_record_id
        } else {
            Some(item.record_id)
        };
        let Some(record) = symbol_id.and_then(|id| nodes.get(id)).copied() else {
            continue;
        };
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(kind),
            name: Some(name),
            role,
            ..
        } = record
        else {
            continue;
        };
        // A `#[cfg(test)] pub mod` helper is public in the source but never
        // part of what a library caller can name.
        if *role == Some(SymbolRole::Test) {
            continue;
        }
        match kind.as_str() {
            "function" => {
                let basis = if item.via_reexport {
                    "reexported_fn"
                } else {
                    "public_fn"
                };
                let slot = functions
                    .entry(record.id())
                    .or_insert_with(|| (basis, item.path.clone()));
                // A declared item outranks a re-export; the smaller path wins.
                if (basis, &item.path) < (slot.0, &slot.1) {
                    *slot = (basis, item.path.clone());
                }
            }
            "struct" | "enum" | "trait" => {
                let key = (index.owner_of(record.id()), name.as_str());
                let slot = public_types.entry(key).or_insert_with(|| item.path.clone());
                if item.path < *slot {
                    slot.clone_from(&item.path);
                }
            }
            _ => {}
        }
    }

    let mut entries: Vec<Entry<'a>> = Vec::new();
    for (id, (basis, api_path)) in functions {
        if let Some(record) = nodes.get(id) {
            entries.push(Entry {
                record,
                basis,
                api_path,
            });
        }
    }
    for (id, record) in nodes {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(kind),
            name: Some(name),
            visibility: Some(visibility),
            role,
            repo_relative_path: Some(path),
            ..
        } = record
        else {
            continue;
        };
        // Same library-crate scope as the public API surface: a binary crate
        // under `src/bin/**` can declare a same-named type at its own root.
        if kind != "method"
            || visibility != "public"
            || *role == Some(SymbolRole::Test)
            || !super::public_api::is_library_crate_path(path)
        {
            continue;
        }
        if repo.is_some_and(|scope| index.owner_of(id) != Some(scope)) {
            continue;
        }
        let Some((owner, method)) = name.rsplit_once("::") else {
            continue;
        };
        let owner = canonical_method_owner(owner);
        if let Some(type_path) = public_types.get(&(index.owner_of(id), owner.as_str())) {
            entries.push(Entry {
                record,
                basis: "public_method",
                api_path: format!("{type_path}::{method}"),
            });
        }
    }
    entries
}

/// Reduces a method's owner (its qualified name minus `::method`) to the
/// qualified name of the type it belongs to.
///
/// The extractor keeps a generic impl header in the owner, so `impl<T> Gate<T>`
/// in module `api` names its methods `api::impl<T> Gate<T>::open`. This drops
/// the `impl<...>` generics, a `Trait for` prefix and the type's own generic
/// arguments, and keeps the module prefix: `api::Gate`. A plain owner
/// (`api::Gate`) is returned unchanged.
fn canonical_method_owner(owner: &str) -> String {
    let start = owner.match_indices("impl").map(|(at, _)| at).find(|&at| {
        (at == 0 || owner[..at].ends_with("::"))
            && matches!(owner[at + 4..].chars().next(), Some('<' | ' '))
    });
    let Some(start) = start else {
        return owner.to_owned();
    };
    let (prefix, header) = owner.split_at(start);
    let mut rest = &header[4..];
    if rest.starts_with('<') {
        let mut depth = 0usize;
        let mut end = rest.len();
        for (at, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = at + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = &rest[end..];
    }
    let rest = rest.rsplit(" for ").next().unwrap_or(rest).trim();
    let base = rest.split('<').next().unwrap_or(rest).trim();
    let leaf = base.rsplit("::").next().unwrap_or(base);
    format!("{prefix}{leaf}")
}

/// The HEAD-anchored call graph a reach lane walks: the current node per ID
/// and the outbound `CALLS` adjacency between them.
///
/// Shared by `panic-reach` and `unsafe-reach`, so both lanes read the same
/// per-record head gate and the same deterministic edge order.
pub(super) struct ReachGraph<'a, 'i> {
    liveness: Liveness<'a>,
    repo_heads: HashMap<&'a str, &'a str>,
    head_commits: BTreeSet<&'a str>,
    index: &'i RepositoryIndex,
    /// Keep-last current node per ID (history: the HEAD version).
    pub(super) nodes: BTreeMap<&'a str, &'a GraphRecord>,
}

impl<'a, 'i> ReachGraph<'a, 'i> {
    pub(super) fn new(records: &'a [GraphRecord], index: &'i RepositoryIndex) -> Self {
        let repo_heads = super::as_of::collect_anchor_heads(records, index);
        let head_commits = repo_heads.values().copied().collect();
        let mut graph = Self {
            liveness: Liveness::new(records),
            repo_heads,
            head_commits,
            index,
            nodes: BTreeMap::new(),
        };
        let mut nodes = BTreeMap::new();
        for record in records {
            if let GraphRecord::Node { id, .. } = record
                && graph.current(record)
            {
                nodes.insert(id.as_str(), record);
            }
        }
        graph.nodes = nodes;
        graph
    }

    /// Per-RECORD head gate, not per stable ID: a site ID is (file, category,
    /// ordinal), so the same ID can sit in different functions at different
    /// commits. Only the version written at its repository's stamped HEAD is
    /// current. Non-temporal records, and repositories with no snapshot, keep
    /// the plain-scan view.
    pub(super) fn current(&self, record: &GraphRecord) -> bool {
        if self.liveness.deleted(record.id()) {
            return false;
        }
        let temporal = match record {
            GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
                temporal.as_ref()
            }
            GraphRecord::Tombstone { .. } => return false,
        };
        let Some(t) = temporal else { return true };
        if self.repo_heads.is_empty() {
            return true;
        }
        self.index.owner_of(record.id()).map_or_else(
            || self.head_commits.contains(t.git_commit.as_str()),
            |repo| {
                self.repo_heads
                    .get(repo)
                    .is_none_or(|head| t.git_commit == *head)
            },
        )
    }

    /// Whether the edge at `position` is current: [`Self::current`], plus
    /// latest-write-wins between non-temporal rewrites of one edge ID. History
    /// files are not in commit order, and `current` already picked the HEAD
    /// version of a temporal edge.
    pub(super) fn current_edge(&self, record: &GraphRecord, position: usize) -> bool {
        let GraphRecord::Edge { id, temporal, .. } = record else {
            return false;
        };
        self.current(record)
            && (temporal.is_some() || self.liveness.is_latest_edge_version(id, position))
    }

    /// Outbound `CALLS` adjacency between current nodes, each list sorted and
    /// deduplicated by `(target, edge)`.
    pub(super) fn outbound(
        &self,
        records: &'a [GraphRecord],
        include_ambiguous: bool,
    ) -> BTreeMap<&'a str, Vec<OutEdge<'a>>> {
        let mut outbound: BTreeMap<&str, Vec<OutEdge<'_>>> = BTreeMap::new();
        for (position, record) in records.iter().enumerate() {
            let GraphRecord::Edge {
                id,
                label: EdgeLabel::Calls,
                source,
                target,
                resolution: Some(resolution),
                ..
            } = record
            else {
                continue;
            };
            let walk = match resolution {
                CallResolution::Resolved => true,
                CallResolution::Ambiguous => include_ambiguous,
                CallResolution::Unresolved | CallResolution::UnresolvedDispatch => false,
            };
            if !walk
                || !self.current_edge(record, position)
                || !self.nodes.contains_key(source.as_str())
                || !self.nodes.contains_key(target.as_str())
            {
                continue;
            }
            outbound.entry(source.as_str()).or_default().push((
                target.as_str(),
                id.as_str(),
                *resolution,
            ));
        }
        for edges in outbound.values_mut() {
            edges.sort_unstable_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
            edges.dedup_by_key(|e| (e.0, e.1));
        }
        outbound
    }
}

/// Groups attributed sites by their enclosing symbol, each list in
/// `(path, start byte, record ID)` order.
pub(super) fn group_sites_by_symbol<'s>(
    sites: &'s BTreeMap<&str, PanicSiteRef>,
    owner_of_site: &BTreeMap<&'s str, &'s str>,
) -> BTreeMap<&'s str, Vec<&'s PanicSiteRef>> {
    let mut sites_by_symbol: BTreeMap<&str, Vec<&PanicSiteRef>> = BTreeMap::new();
    for (site_id, owner) in owner_of_site {
        if let Some(site) = sites.get(site_id) {
            sites_by_symbol.entry(*owner).or_default().push(site);
        }
    }
    for list in sites_by_symbol.values_mut() {
        list.sort_by(|a, b| {
            (
                &a.repo_relative_path,
                a.span.map(|s| s.start_byte),
                &a.record_id,
            )
                .cmp(&(
                    &b.repo_relative_path,
                    b.span.map(|s| s.start_byte),
                    &b.record_id,
                ))
        });
    }
    sites_by_symbol
}

pub(super) struct Walk<'a> {
    /// symbol -> (hop, parent pointer `(parent, edge, resolution)`).
    pub(super) visited: BTreeMap<&'a str, (usize, Option<OutEdge<'a>>)>,
    pub(super) depth_capped: bool,
}

pub(super) fn walk<'a>(
    start: &'a str,
    outbound: &BTreeMap<&'a str, Vec<OutEdge<'a>>>,
    max_depth: usize,
) -> Walk<'a> {
    let mut visited: BTreeMap<&'a str, (usize, Option<OutEdge<'a>>)> = BTreeMap::new();
    visited.insert(start, (0, None));
    let mut frontier: Vec<&'a str> = vec![start];
    let mut depth = 0;
    while !frontier.is_empty() && depth < max_depth {
        depth += 1;
        let mut next: Vec<&'a str> = Vec::new();
        // The frontier is sorted, so the first discovery of a node is through
        // its smallest parent ID, and through that parent's smallest edge ID.
        for parent in &frontier {
            for (target, edge, resolution) in outbound.get(parent).into_iter().flatten() {
                if visited.contains_key(target) {
                    continue;
                }
                visited.insert(target, (depth, Some((parent, edge, *resolution))));
                next.push(target);
            }
        }
        next.sort_unstable();
        frontier = next;
    }
    let depth_capped = frontier.iter().any(|node| {
        outbound
            .get(node)
            .into_iter()
            .flatten()
            .any(|(target, _, _)| !visited.contains_key(target))
    });
    Walk {
        visited,
        depth_capped,
    }
}

pub(super) fn witness_chain(
    end: &str,
    visited: &BTreeMap<&str, (usize, Option<OutEdge<'_>>)>,
    nodes: &BTreeMap<&str, &GraphRecord>,
) -> Vec<PanicWitnessStep> {
    let mut steps: Vec<PanicWitnessStep> = Vec::new();
    let mut cursor = Some(end);
    while let Some(id) = cursor {
        let pointer = visited.get(id).and_then(|(_, p)| *p);
        let (symbol_name, _, path, span) = nodes.get(id).map_or_else(
            || (String::new(), String::new(), None, None),
            |r| symbol_facts(r),
        );
        steps.push(PanicWitnessStep {
            record_id: id.to_owned(),
            symbol_name,
            repo_relative_path: path,
            span,
            via_edge_record_id: pointer.map(|(_, edge, _)| edge.to_owned()),
            via_resolution: pointer.map(|(_, _, resolution)| resolution.as_str()),
        });
        cursor = pointer.map(|(parent, _, _)| parent);
    }
    steps.reverse();
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges<'a>(pairs: &[(&'a str, &'a str, &'a str)]) -> BTreeMap<&'a str, Vec<OutEdge<'a>>> {
        let mut out: BTreeMap<&str, Vec<OutEdge<'_>>> = BTreeMap::new();
        for (source, target, edge) in pairs {
            out.entry(source)
                .or_default()
                .push((target, edge, CallResolution::Resolved));
        }
        for list in out.values_mut() {
            list.sort_unstable_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        }
        out
    }

    #[test]
    fn walk_records_shortest_hop_and_smallest_parent() {
        // a -> b -> d, a -> c -> d: d is discovered at hop 2 through b (< c).
        let graph = edges(&[
            ("a", "b", "e1"),
            ("a", "c", "e2"),
            ("b", "d", "e3"),
            ("c", "d", "e4"),
        ]);
        let walk = walk("a", &graph, 6);
        assert_eq!(walk.visited["d"].0, 2);
        assert_eq!(walk.visited["d"].1.map(|p| p.0), Some("b"));
        assert!(!walk.depth_capped);
    }

    #[test]
    fn walk_terminates_on_cycles_and_reports_depth_cap() {
        let graph = edges(&[("a", "b", "e1"), ("b", "a", "e2"), ("b", "c", "e3")]);
        let full = walk("a", &graph, 6);
        assert_eq!(full.visited.len(), 3);
        assert!(!full.depth_capped);
        let capped = walk("a", &graph, 1);
        assert_eq!(capped.visited.len(), 2);
        assert!(capped.depth_capped, "c is one hop past the bound");
    }

    #[test]
    fn zero_depth_reads_only_the_entry_body() {
        let graph = edges(&[("a", "b", "e1")]);
        let walk = walk("a", &graph, 0);
        assert_eq!(walk.visited.len(), 1);
        assert!(walk.depth_capped);
    }

    #[test]
    fn method_owners_reduce_to_the_type_they_belong_to() {
        assert_eq!(canonical_method_owner("api::Gate"), "api::Gate");
        assert_eq!(canonical_method_owner("Gate"), "Gate");
        assert_eq!(canonical_method_owner("api::impl<T> Gate<T>"), "api::Gate");
        assert_eq!(
            canonical_method_owner("a::b::impl<T: x::Y<U>, U> Gate<T, U>"),
            "a::b::Gate"
        );
        assert_eq!(canonical_method_owner("impl<T> Gate<T>"), "Gate");
        assert_eq!(
            canonical_method_owner("api::impl<T: Clone> Clone for Gate<T>"),
            "api::Gate"
        );
        // A type whose name merely starts with `impl` is not an impl header.
        assert_eq!(canonical_method_owner("api::implement"), "api::implement");
    }

    #[test]
    fn error_codes_are_distinct_and_stable() {
        let codes = [
            PanicReachError::NoEntryPoints.code(),
            PanicReachError::NoPanicSites.code(),
            PanicReachError::NoMatch { max_depth: 1 }.code(),
        ];
        assert_eq!(codes, ["no_entry_points", "no_panic_sites", "no_match"]);
    }
}
