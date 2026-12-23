//! `eg query unsafe-reach`: which public entry points can reach `unsafe` code.
//!
//! `unsafe-sites` (#222) inventories where a crate writes `unsafe`, the public
//! API lane (#213) knows what a caller outside the crate can name, and the call
//! graph knows who calls whom. None of them answers the question a soundness
//! reviewer asks first: **"which safe public functions stand between a caller
//! and `unsafe` code, and how far down is it?"** Those safe wrappers are the
//! crate's encapsulation claims: each one promises that no input can make the
//! `unsafe` underneath misbehave, so each one is a review obligation.
//!
//! This lane joins them with the same walk as `panic-reach` (#618): for every
//! public entry point it follows the outbound `CALLS` closure (resolved edges
//! by default) up to `max_depth` hops and reports the `unsafe` sites the entry
//! point reaches, the nearest one, and one deterministic witness call chain.
//!
//! Each row carries an `entry_safety` verdict (closed set):
//!
//! - `safe_wrapper`: the entry point is a safe function; the encapsulation
//!   claim is the crate's to uphold, so these rank first;
//! - `unsafe_api`: the entry point is itself an `unsafe fn`; the caller
//!   discharges the safety contract.
//!
//! Unsafe sites (closed set): `block` (`unsafe { .. }`) and `fn` (`unsafe fn`
//! declarations). An `unsafe impl` is not executed by a call, so it is counted
//! in `impl_site_count` and never walked. A site without an enclosing symbol
//! is counted in `unattributed_site_count`, never dropped silently.
//!
//! Ordering is byte-stable: `entry_safety` (`safe_wrapper` first), then
//! `reachable_site_count` descending, `nearest_hop` ascending, then
//! `repo_relative_path`, `symbol_name` and `record_id` ascending. Over a
//! `scan-history` store the lane is HEAD-anchored per record, exactly like
//! `panic-reach`.

use std::collections::{BTreeMap, BTreeSet};

use super::RepositoryIndex;
use super::panic_reach::{
    PanicSiteRef, PanicWitnessStep, ReachGraph, entry_points, group_sites_by_symbol,
    is_test_symbol, record_site, site_ref, symbol_facts, walk, witness_chain,
};
use super::unsafe_sites;
use crate::ir::{CallResolution, GraphRecord, SourceSpan};

/// Default `--max-depth` for `eg query unsafe-reach`.
pub const UNSAFE_REACH_DEFAULT_MAX_DEPTH: usize = 6;

/// Maximum accepted `--max-depth` for `eg query unsafe-reach`.
pub const UNSAFE_REACH_MAX_DEPTH: usize = 32;

/// Default `--limit` for `eg query unsafe-reach`.
pub const UNSAFE_REACH_DEFAULT_LIMIT: usize = 50;

/// Maximum accepted `--limit` for `eg query unsafe-reach`.
pub const UNSAFE_REACH_MAX_LIMIT: usize = 1000;

/// The lane's standing disclaimer, carried on every answer.
pub const UNSAFE_REACH_DISCLAIMER: &str = "Leads, not proof: a row says a call path exists in \
     the parsed call graph from a public entry point to an `unsafe` block or `unsafe fn`. It \
     does not say the unsafe code is unsound or reachable at runtime, and a clean entry point \
     is not proven free of unsafe: dependencies, macros, trait-object and generic dispatch, \
     and calls the resolver could not bind are outside this lane.";

const RANKING_BASIS: &str = "entry_safety (safe_wrapper first), reachable_site_count desc";
const TIE_BREAK: &str = "nearest_hop asc, repo_relative_path asc, symbol_name asc, record_id asc";
const SITE_BASIS: &str = "unsafe blocks and unsafe fn declarations (#222) outside test code; \
     unsafe impl sites are counted, never walked";

/// A site reference cited by an unsafe-reach row (same shape as panic-reach).
pub type UnsafeSiteRef = PanicSiteRef;

/// One hop of an unsafe-reach witness chain (same shape as panic-reach).
pub type UnsafeWitnessStep = PanicWitnessStep;

/// Options for [`unsafe_reach`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsafeReachOptions<'a> {
    /// Restrict entry points and sites to one repository record ID.
    pub repo: Option<&'a str>,
    /// Hop bound of the outbound walk; hop 0 is the entry point's own body.
    pub max_depth: usize,
    /// Also walk `ambiguous` `CALLS` edges (every same-named candidate).
    pub include_ambiguous: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for UnsafeReachOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            max_depth: UNSAFE_REACH_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            limit: UNSAFE_REACH_DEFAULT_LIMIT,
        }
    }
}

/// One ranked public entry point that reaches at least one unsafe site.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct UnsafeReachRow {
    /// 1-based rank after the documented ordering.
    pub rank: usize,
    /// Stable record ID of the entry-point `Symbol`.
    pub record_id: String,
    /// Qualified name of the entry point.
    pub symbol_name: String,
    /// `function` or `method`.
    pub symbol_kind: String,
    /// Externally visible path.
    pub api_path: String,
    /// Why this symbol is an entry point: `public_fn`, `reexported_fn` or
    /// `public_method`.
    pub entry_basis: &'static str,
    /// `safe_wrapper` (safe entry point; the crate upholds the contract) or
    /// `unsafe_api` (the entry point is itself an `unsafe fn`).
    pub entry_safety: &'static str,
    /// Repository-relative file of the entry point.
    pub repo_relative_path: String,
    /// Source span of the entry point.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Distinct unsafe sites reachable within `max_depth` hops.
    pub reachable_site_count: usize,
    /// Unsafe sites in the entry point's own body (hop 0).
    pub direct_site_count: usize,
    /// Distinct reachable symbols that contain at least one site.
    pub unsafe_symbol_count: usize,
    /// Reachable sites per kind (`block`, `fn`), keys sorted.
    pub site_kinds: BTreeMap<&'static str, usize>,
    /// Hop distance of the nearest symbol with unsafe code (0 = own body).
    pub nearest_hop: usize,
    /// The first site (path, byte order) in the nearest unsafe symbol.
    pub nearest_site: UnsafeSiteRef,
    /// Witness call chain from the entry point to the nearest unsafe symbol,
    /// entry point first.
    pub witness: Vec<UnsafeWitnessStep>,
    /// `resolved` when every witness edge is resolved, else `ambiguous`.
    pub path_resolution: &'static str,
    /// Whether the walk stopped at `max_depth` with unvisited callees left:
    /// the counts are then lower bounds.
    pub depth_capped: bool,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Deterministic unsafe-reach report.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct UnsafeReachReport {
    /// Documented ranking basis.
    pub ranking_basis: &'static str,
    /// Documented stable tie-break chain.
    pub tie_break: &'static str,
    /// What counts as an unsafe site.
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
    /// Of those, safe entry points (encapsulation claims to review).
    pub safe_wrapper_count: usize,
    /// Of those, entry points that are themselves `unsafe fn`.
    pub unsafe_api_count: usize,
    /// Entry points that reach no site within the bound.
    pub clean_entry_point_count: usize,
    /// Walkable unsafe sites (`block`, `fn`) in scope with an enclosing symbol.
    pub site_count: usize,
    /// Of those, sites no entry point reaches within the bound.
    pub unreached_site_count: usize,
    /// Walkable sites with no enclosing symbol (unreachable by a call).
    pub unattributed_site_count: usize,
    /// `unsafe impl` sites in scope: counted, never walked.
    pub impl_site_count: usize,
    /// Rows returned after truncation.
    pub returned_row_count: usize,
    /// Whether `rows` was truncated by `limit`.
    pub truncated: bool,
    /// Ranked rows, safe wrappers first.
    pub rows: Vec<UnsafeReachRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the unsafe-reach lane.
#[derive(thiserror::Error, Debug, Clone, Eq, PartialEq)]
pub enum UnsafeReachError {
    /// No public Rust function or method in scope.
    #[error(
        "no public Rust function or method in scope (the lane reads a library crate under src/)"
    )]
    NoEntryPoints,
    /// No unsafe block or unsafe fn in scope.
    #[error("no unsafe block or unsafe fn in scope outside test code")]
    NoUnsafeSites,
    /// Entry points and sites exist, but no entry point reaches a site.
    #[error("no public entry point reaches an unsafe site within {max_depth} hops")]
    NoMatch {
        /// The hop bound that was searched.
        max_depth: usize,
    },
}

impl UnsafeReachError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoEntryPoints => "no_entry_points",
            Self::NoUnsafeSites => "no_unsafe_sites",
            Self::NoMatch { .. } => "no_match",
        }
    }
}

/// How the lane treats one `UnsafeSite` kind.
enum SiteKind {
    /// Executed by calling its enclosing symbol.
    Walkable(&'static str),
    /// An `unsafe impl`: a promise about a type, never executed by a call.
    Impl,
}

const fn site_kind(name: &str) -> Option<SiteKind> {
    match name.as_bytes() {
        b"block" => Some(SiteKind::Walkable("block")),
        b"fn" => Some(SiteKind::Walkable("fn")),
        b"impl" => Some(SiteKind::Impl),
        _ => None,
    }
}

/// Ranks public entry points by the `unsafe` sites they can reach, safe
/// wrappers first.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`UnsafeReachError`] for each typed absence: no entry points, no unsafe
/// sites, or no entry point reaching a site.
pub fn unsafe_reach(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &UnsafeReachOptions<'_>,
) -> Result<UnsafeReachReport, UnsafeReachError> {
    let graph = ReachGraph::new(records, index);
    let nodes = &graph.nodes;

    // ── unsafe sites, keyed by enclosing symbol ──────────────────────────────
    let mut sites: BTreeMap<&str, PanicSiteRef> = BTreeMap::new();
    let mut owner_of_site: BTreeMap<&str, &str> = BTreeMap::new();
    let mut unattributed: BTreeSet<&str> = BTreeSet::new();
    let mut impl_sites: BTreeSet<&str> = BTreeSet::new();
    // `unsafe fn` sites keyed by the symbol they declare: the entry-safety
    // verdict reads the declaration, not a reachable callee.
    let mut unsafe_fns: BTreeSet<&str> = BTreeSet::new();

    if let Ok(inventory) = unsafe_sites(records, None, None, index, options.repo) {
        for site in inventory.sites {
            let id = site.record.id();
            if !graph.current(site.record) || site.enclosing_symbol.is_some_and(is_test_symbol) {
                continue;
            }
            match site_kind(site.site_kind) {
                Some(SiteKind::Walkable(kind)) => {
                    // Only the owner's own declaration makes it `unsafe_api`. A
                    // foreign `unsafe fn` declared inside a safe body has no
                    // Symbol of its own, so containment attributes it to the
                    // wrapper; its contract is not the wrapper's.
                    if kind == "fn"
                        && let Some(owner) = site.enclosing_symbol
                        && declares(site.record, owner)
                    {
                        unsafe_fns.insert(owner.id());
                    }
                    record_site(
                        &mut sites,
                        &mut owner_of_site,
                        &mut unattributed,
                        nodes,
                        id,
                        site.enclosing_symbol,
                        site_ref(site.record, kind),
                    );
                }
                Some(SiteKind::Impl) => {
                    impl_sites.insert(id);
                }
                None => {}
            }
        }
    }
    let sites_by_symbol = group_sites_by_symbol(&sites, &owner_of_site);

    // ── entry points ─────────────────────────────────────────────────────────
    let entries = entry_points(records, index, options.repo, &graph);
    if entries.is_empty() {
        return Err(UnsafeReachError::NoEntryPoints);
    }
    if owner_of_site.is_empty() {
        return Err(UnsafeReachError::NoUnsafeSites);
    }

    let outbound = graph.outbound(records, options.include_ambiguous);

    // ── per-entry bounded BFS ────────────────────────────────────────────────
    let mut reached_sites: BTreeSet<&str> = BTreeSet::new();
    let mut rows: Vec<UnsafeReachRow> = Vec::new();
    for entry in &entries {
        let walk = walk(entry.record.id(), &outbound, options.max_depth);
        let mut nearest: Option<(usize, &str)> = None;
        let mut site_kinds: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut reachable = 0usize;
        let mut unsafe_symbols = 0usize;
        for (symbol, (hop, _)) in &walk.visited {
            let Some(list) = sites_by_symbol.get(symbol) else {
                continue;
            };
            unsafe_symbols += 1;
            reachable += list.len();
            for site in list {
                *site_kinds.entry(site.category).or_default() += 1;
                reached_sites.insert(site.record_id.as_str());
            }
            if nearest.is_none_or(|(h, s)| (*hop, *symbol) < (h, s)) {
                nearest = Some((*hop, symbol));
            }
        }
        let Some((nearest_hop, nearest_symbol)) = nearest else {
            continue;
        };
        let Some(nearest_site) = sites_by_symbol
            .get(nearest_symbol)
            .and_then(|list| list.first())
            .map(|s| (*s).clone())
        else {
            continue;
        };
        let witness = witness_chain(nearest_symbol, &walk.visited, nodes);
        let path_resolution = if witness
            .iter()
            .any(|s| s.via_resolution == Some(CallResolution::Ambiguous.as_str()))
        {
            "ambiguous"
        } else {
            "resolved"
        };
        let (symbol_name, symbol_kind, path, span) = symbol_facts(entry.record);
        rows.push(UnsafeReachRow {
            rank: 0,
            record_id: entry.record.id().to_owned(),
            symbol_name,
            symbol_kind,
            api_path: entry.api_path.clone(),
            entry_basis: entry.basis,
            entry_safety: if unsafe_fns.contains(entry.record.id()) {
                "unsafe_api"
            } else {
                "safe_wrapper"
            },
            repo_relative_path: path.unwrap_or_default(),
            span,
            reachable_site_count: reachable,
            direct_site_count: sites_by_symbol.get(entry.record.id()).map_or(0, Vec::len),
            unsafe_symbol_count: unsafe_symbols,
            site_kinds,
            nearest_hop,
            nearest_site,
            witness,
            path_resolution,
            depth_capped: walk.depth_capped,
            repository_id: index.owner_of(entry.record.id()).map(str::to_owned),
        });
    }

    if rows.is_empty() {
        return Err(UnsafeReachError::NoMatch {
            max_depth: options.max_depth,
        });
    }
    rows.sort_by(|a, b| {
        safety_rank(a.entry_safety)
            .cmp(&safety_rank(b.entry_safety))
            .then(b.reachable_site_count.cmp(&a.reachable_site_count))
            .then(a.nearest_hop.cmp(&b.nearest_hop))
            .then_with(|| a.repo_relative_path.cmp(&b.repo_relative_path))
            .then_with(|| a.symbol_name.cmp(&b.symbol_name))
            .then_with(|| a.record_id.cmp(&b.record_id))
    });
    let exposed = rows.len();
    let safe_wrappers = rows
        .iter()
        .filter(|r| r.entry_safety == "safe_wrapper")
        .count();
    let truncated = rows.len() > options.limit;
    rows.truncate(options.limit);
    for (position, row) in rows.iter_mut().enumerate() {
        row.rank = position + 1;
    }
    Ok(UnsafeReachReport {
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
        safe_wrapper_count: safe_wrappers,
        unsafe_api_count: exposed - safe_wrappers,
        clean_entry_point_count: entries.len() - exposed,
        site_count: owner_of_site.len(),
        unreached_site_count: owner_of_site.len() - reached_sites.len(),
        unattributed_site_count: unattributed.len(),
        impl_site_count: impl_sites.len(),
        returned_row_count: rows.len(),
        truncated,
        rows,
        corpus_mode: "head_anchored",
        disclaimer: UNSAFE_REACH_DISCLAIMER,
    })
}

/// Whether an `fn` unsafe site is `owner`'s own declaration: both spans start
/// at the same byte of the same file.
fn declares(site: &GraphRecord, owner: &GraphRecord) -> bool {
    let start = |record: &GraphRecord| match record {
        GraphRecord::Node {
            repo_relative_path: Some(path),
            span: Some(span),
            ..
        } => Some((path.clone(), span.start_byte)),
        _ => None,
    };
    start(site).is_some_and(|site_start| start(owner) == Some(site_start))
}

/// Sort rank of an `entry_safety` verdict: safe wrappers are the review
/// queue, so they come first.
fn safety_rank(safety: &str) -> u8 {
    u8::from(safety != "safe_wrapper")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_distinct_and_stable() {
        let codes = [
            UnsafeReachError::NoEntryPoints.code(),
            UnsafeReachError::NoUnsafeSites.code(),
            UnsafeReachError::NoMatch { max_depth: 1 }.code(),
        ];
        assert_eq!(codes, ["no_entry_points", "no_unsafe_sites", "no_match"]);
    }

    #[test]
    fn site_kinds_are_a_closed_set() {
        assert!(matches!(
            site_kind("block"),
            Some(SiteKind::Walkable("block"))
        ));
        assert!(matches!(site_kind("fn"), Some(SiteKind::Walkable("fn"))));
        assert!(matches!(site_kind("impl"), Some(SiteKind::Impl)));
        assert!(site_kind("trait").is_none());
    }

    #[test]
    fn safe_wrappers_sort_before_unsafe_apis() {
        assert!(safety_rank("safe_wrapper") < safety_rank("unsafe_api"));
    }
}
