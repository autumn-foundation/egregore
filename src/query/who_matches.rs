//! `eg query who-matches <Enum>`: what happens to the code when the enum gets
//! one more variant.
//!
//! The compiler answers half of that question: a `match` with no catch-all arm
//! stops compiling. The other half is silent. A `_ =>` arm takes the new
//! variant, `matches!` says no, `==` is false, and nothing tells the author
//! that somebody should have decided. This lane lists both halves, the silent
//! one first.
//!
//! It is the enum side of [`super::who_constructs()`], which asks the same of a
//! struct that gets one more field. It reads the stored body of each function,
//! `const` and `static`; [`patterns`] says what a value nobody has named does
//! at each site, and this module says which paths name the enum.
//!
//! Order is byte-stable: outcome, unnamed variants, path, item start, name,
//! record ID, site ordinal.

mod constants;
mod paths;
mod patterns;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::Tree;

use self::constants::{BlockItem, Constants};
use self::paths::{EnumPaths, Item, TypeName, read_declared, read_words, rust_symbols};
pub use self::patterns::MatchOutcome;
use self::patterns::{BodySites, Name, Site, SiteReader};
use super::async_blocking::regions::last_name;
use super::dropped_errors::{spaced, text};
use super::effects::{Function, read_imports};
use super::lock_order::guards::with_macros_as_calls;
use super::near_clones::rust_parser;
use super::panic_reach::ReachGraph;
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{GraphRecord, SourceSpan};
use crate::languages::rust_parse::parse_rust;
use crate::redaction::REDACTION_MARKER;

/// Default `--limit` for `eg query who-matches`.
pub const WHO_MATCHES_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query who-matches`.
pub const WHO_MATCHES_MAX_LIMIT: usize = 5000;

/// The lane's standing disclaimer, carried on every answer.
pub const WHO_MATCHES_DISCLAIMER: &str = "Leads, not proof: a row says what the source does with a \
     variant it does not name, not that this is wrong; many catch-all arms are meant. Only rustc \
     proves that a match stops compiling. A missing row is no proof either: sites are read from \
     stored bodies, so macro-generated code, most macro input, type aliases of the enum, derives, \
     `as` casts, strings that name a variant and other repositories are outside this lane.";

const ORDER: &str = "outcome (absorbed, unclear, returns_error, panics, unmatched, \
     stops_compiling), number of unnamed_variants asc, repo_relative_path asc, item start asc, \
     symbol_name asc, record_id asc, site_ordinal asc";

/// Options for [`who_matches`].
#[derive(Debug, Clone, Copy)]
pub struct WhoMatchesOptions<'a> {
    /// The enum: a record ID, its qualified name, or the end of that name.
    pub handle: &'a str,
    /// Restrict the enum to one repository record ID.
    pub repo: Option<&'a str>,
    /// Keep only sites under this repo-relative path prefix.
    pub under: Option<&'a str>,
    /// Outcomes to report; empty means all.
    pub outcomes: &'a [MatchOutcome],
    /// Keep only sites that name this variant: the places a variant like it
    /// has to visit.
    pub names: Option<&'a str>,
    /// Report sites in test code as well.
    pub include_tests: bool,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for WhoMatchesOptions<'_> {
    fn default() -> Self {
        Self {
            handle: "",
            repo: None,
            under: None,
            outcomes: &[],
            names: None,
            include_tests: false,
            limit: WHO_MATCHES_DEFAULT_LIMIT,
        }
    }
}

/// The enum asked about.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct MatchedEnum {
    /// Its record ID.
    pub record_id: String,
    /// Its qualified name.
    pub symbol_name: String,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the declaration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Its variants, in declaration order.
    pub variants: Vec<String>,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// One place that tells values of the enum apart.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct WhoMatchesRow {
    /// What one more variant does here; see [`MatchOutcome`].
    pub outcome: &'static str,
    /// `match`, `matches_macro`, `if_let`, `while_let`, `let_else`, `let` or
    /// `comparison`.
    pub form: &'static str,
    /// Where in the matched value the enum sits, such as `Some.0`, or `1` for
    /// the second part of a tuple. Absent for the value itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    /// Variants the site names, in declaration order.
    pub named_variants: Vec<String>,
    /// The other variants of today: they already go where a new one would.
    pub unnamed_variants: Vec<String>,
    /// Record ID of the function, `const` or `static`.
    pub record_id: String,
    /// Its qualified name.
    pub symbol_name: String,
    /// `production` or `test`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Which site of the item this is, from 0 in source order.
    pub site_ordinal: usize,
    /// Why the site has no span of its own.
    pub site_span_absent_reason: &'static str,
}

/// What the lane left out.
#[derive(serde::Serialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WhoMatchesCoverage {
    /// Sites left out because they are in test code.
    pub test_site_count: usize,
    /// Variants written in a way that several enums of that name could own.
    pub unproven_site_count: usize,
    /// Macros and slice patterns that mention the enum and were not read.
    pub unread_site_count: usize,
    /// Items that mention the enum and whose stored body does not parse.
    pub unreadable_item_count: usize,
}

/// Deterministic who-matches report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct WhoMatchesReport {
    /// Documented row order.
    pub order: &'static str,
    /// The enum.
    pub target: MatchedEnum,
    /// Sites by outcome, over every site that the filters keep.
    pub outcome_counts: BTreeMap<&'static str, usize>,
    /// Rows before truncation.
    pub total_row_count: usize,
    /// The limit applied.
    pub limit: usize,
    /// Whether `rows` was cut at `limit`.
    pub truncated: bool,
    /// What was left out.
    pub coverage: WhoMatchesCoverage,
    /// The rows.
    pub rows: Vec<WhoMatchesRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the who-matches lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum WhoMatchesError {
    /// The handle names no live Rust type.
    #[error("no live Rust enum named '{handle}'")]
    EnumNotFound {
        /// The handle searched.
        handle: String,
    },
    /// The handle names something that has no variants.
    #[error("'{handle}' is a Rust {kind}, not an enum")]
    NotAnEnum {
        /// The handle searched.
        handle: String,
        /// Its symbol kind.
        kind: String,
    },
    /// The handle names several live enums.
    #[error("'{handle}' names {} enums; pass a longer name or a record ID", candidates.len())]
    AmbiguousEnum {
        /// The handle searched.
        handle: String,
        /// Name and record ID of every match, sorted.
        candidates: Vec<(String, String)>,
    },
    /// The enum's own declaration has no readable stored body.
    #[error("the stored declaration of '{name}' lists no variants")]
    NoVariants {
        /// Its qualified name.
        name: String,
    },
    /// `names` is no variant of the enum.
    #[error("'{name}' has no variant '{variant}'")]
    UnknownVariant {
        /// Its qualified name.
        name: String,
        /// The variant searched.
        variant: String,
        /// The variants it has, in declaration order.
        known: Vec<String>,
    },
    /// `under` matches no Rust item's file.
    #[error("no Rust function, const or static under '{prefix}'")]
    ScopeNotFound {
        /// The prefix searched.
        prefix: String,
    },
    /// Nothing that the filters keep tells its values apart.
    #[error("no matching place tells the values of '{name}' apart")]
    NoSites {
        /// Its qualified name.
        name: String,
        /// What was left out.
        coverage: WhoMatchesCoverage,
    },
}

impl WhoMatchesError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EnumNotFound { .. } => "no_match",
            Self::NotAnEnum { .. } => "not_an_enum",
            Self::AmbiguousEnum { .. } => "ambiguous_symbol",
            Self::NoVariants { .. } => "no_variants",
            Self::UnknownVariant { .. } => "unknown_variant",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::NoSites { .. } => "no_match_sites",
        }
    }

    /// Process exit code: 1 when the caller must ask differently, 2 for an
    /// absence.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::NotAnEnum { .. } | Self::AmbiguousEnum { .. } | Self::UnknownVariant { .. } => 1,
            Self::EnumNotFound { .. }
            | Self::NoVariants { .. }
            | Self::ScopeNotFound { .. }
            | Self::NoSites { .. } => 2,
        }
    }
}

/// The one live enum `handle` names.
fn find_enum<'a>(
    graph: &ReachGraph<'a, '_>,
    index: &RepositoryIndex,
    options: &WhoMatchesOptions<'_>,
) -> Result<(&'a GraphRecord, TypeName<'a>), WhoMatchesError> {
    let handle = options.handle.trim();
    let ending = format!("::{handle}");
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    let mut others = BTreeSet::new();
    for (record, kind, symbol) in rust_symbols(graph) {
        let id = symbol.id;
        let is_exact = id == handle || symbol.name == handle;
        if handle.is_empty()
            || !(is_exact || symbol.name.ends_with(&ending))
            || options
                .repo
                .is_some_and(|repo| index.owner_of(id) != Some(repo))
        {
            continue;
        }
        if kind != "enum" {
            others.insert(kind);
        } else if is_exact {
            exact.push((record, symbol));
        } else {
            partial.push((record, symbol));
        }
    }
    let mut found = if exact.is_empty() { partial } else { exact };
    found.sort_by_key(|(_, symbol)| (symbol.name, symbol.id));
    match (found.as_slice(), others.first()) {
        ([only], _) => Ok(*only),
        ([], Some(kind)) => Err(WhoMatchesError::NotAnEnum {
            handle: handle.to_owned(),
            kind: (*kind).to_owned(),
        }),
        ([], None) => Err(WhoMatchesError::EnumNotFound {
            handle: handle.to_owned(),
        }),
        _ => Err(WhoMatchesError::AmbiguousEnum {
            handle: handle.to_owned(),
            candidates: found
                .into_iter()
                .map(|(_, symbol)| (symbol.name.to_owned(), symbol.id.to_owned()))
                .collect(),
        }),
    }
}

/// The variants a stored enum declaration lists, in order.
fn read_variants(tree: &Tree, source: &str) -> Vec<String> {
    let mut variants = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        if node.kind() == "enum_variant_list" {
            variants.extend(
                node.named_children(&mut cursor)
                    .filter(|child| child.kind() == "enum_variant")
                    .filter_map(|child| child.child_by_field_name("name"))
                    .map(|name| text(name, source).to_owned()),
            );
            break;
        }
        pending.extend(node.named_children(&mut cursor));
    }
    variants
}

/// The names of `named` and those of the other variants, in declaration order.
fn split_variants(variants: &[String], named: &BTreeSet<usize>) -> (Vec<String>, Vec<String>) {
    let (mut inside, mut outside) = (Vec::new(), Vec::new());
    for (at, variant) in variants.iter().enumerate() {
        let side = if named.contains(&at) {
            &mut inside
        } else {
            &mut outside
        };
        side.push(variant.clone());
    }
    (inside, outside)
}

/// The places in one body, or `None` when it does not parse.
fn sites_of(
    body: &str,
    enum_name: &str,
    names: &dyn Fn(&str) -> Name,
    constructors: &dyn Fn(&str) -> String,
    is_constant: &dyn Fn(&str, &[Vec<BlockItem>]) -> bool,
    parse: &dyn Fn(&str) -> Option<Tree>,
) -> Option<BodySites> {
    // A masked secret may be part of a name, which then no longer parses.
    let body = body.replace(REDACTION_MARKER, "_masked");
    let source = with_macros_as_calls(&spaced(&body), parse);
    let tree = parse(&source)?;
    let mut reader = SiteReader {
        names,
        constructors,
        is_constant,
        nearby: Vec::new(),
        enum_name,
        parse,
        found: BodySites::default(),
    };
    reader.read(&tree, &source);
    Some(reader.found)
}

/// Lists every place that tells the values of one enum apart, and what one
/// more variant would do there.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`WhoMatchesError`] for each typed absence, and for a handle that several
/// enums share.
pub fn who_matches(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &WhoMatchesOptions<'_>,
) -> Result<WhoMatchesReport, WhoMatchesError> {
    let graph = ReachGraph::new(records, index);
    let (record, target) = find_enum(&graph, index, options)?;
    let repo = index.owner_of(target.id);
    let in_repo = |id: &str| index.owner_of(id) == repo;
    let enum_name = last_name(target.name);
    // The grammar is compiled in, so it loads; without it nothing is readable.
    let parser = RefCell::new(rust_parser());
    let parse = |source: &str| {
        let syntax = parse_rust(parser.borrow_mut().as_mut()?, source)?;
        (!syntax.tree.root_node().has_error()).then_some(syntax.tree)
    };
    let declaration = Function::read_kinds(record, &["enum"]);
    let source = declaration.as_ref().and_then(|it| it.body).map(spaced);
    let variants = source
        .and_then(|source| Some(read_variants(&parse(&source)?, &source)))
        .unwrap_or_default();
    if variants.is_empty() {
        return Err(WhoMatchesError::NoVariants {
            name: target.name.to_owned(),
        });
    }
    let wanted = options
        .names
        .map(|name| wanted_variant(name, target.name, &variants))
        .transpose()?;

    let words = read_words(&graph, enum_name, &variants, in_repo);
    let declared = read_declared(&graph, enum_name, &words, in_repo);
    let under = |item: &Item<'_>| {
        options
            .under
            .is_none_or(|prefix| path_is_under_prefix(item.function.path, prefix))
    };
    if let Some(prefix) = options.under
        && !declared.items.values().any(under)
    {
        return Err(WhoMatchesError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }
    let paths = EnumPaths::new(
        &target,
        &variants,
        &declared,
        read_imports(records, &graph, index),
        &words,
        repo,
    );
    let constants = Constants::new(&graph, &declared.packages, in_repo);

    let mut coverage = WhoMatchesCoverage::default();
    let mut rows: Vec<(MatchOutcome, WhoMatchesRow)> = Vec::new();
    for (id, item) in declared.items.iter().filter(|(_, item)| under(item)) {
        let function = &item.function;
        let Some(body) = function
            .body
            .filter(|body| paths.is_mentioned(body, function, &words))
        else {
            continue;
        };
        let names = |written: &str| paths.name(written, item);
        let constructors = |written: &str| paths.constructor(written, item);
        let is_constant =
            |name: &str, nearby: &[Vec<BlockItem>]| constants.is_in_scope(name, nearby, item);
        let Some(found) = sites_of(body, enum_name, &names, &constructors, &is_constant, &parse)
        else {
            coverage.unreadable_item_count += 1;
            continue;
        };
        coverage.unproven_site_count += found.unproven;
        coverage.unread_site_count += found.unread;
        let kept = found.sites.into_iter().enumerate().filter(|(_, site)| {
            wanted.is_none_or(|variant| site.named.contains(&variant))
                && (options.outcomes.is_empty() || options.outcomes.contains(&site.outcome))
        });
        if function.is_test && !options.include_tests {
            coverage.test_site_count += kept.count();
        } else {
            rows.extend(kept.map(|(site_ordinal, site)| {
                (
                    site.outcome,
                    row_of(id, function, site_ordinal, site, &variants),
                )
            }));
        }
    }
    if rows.is_empty() {
        return Err(WhoMatchesError::NoSites {
            name: target.name.to_owned(),
            coverage,
        });
    }
    rows.sort_by(|(a_outcome, a), (b_outcome, b)| {
        (a_outcome, row_key(a)).cmp(&(b_outcome, row_key(b)))
    });
    let mut outcome_counts = BTreeMap::new();
    for (_, row) in &rows {
        *outcome_counts.entry(row.outcome).or_default() += 1;
    }
    let total_row_count = rows.len();
    rows.truncate(options.limit);
    Ok(WhoMatchesReport {
        order: ORDER,
        target: MatchedEnum {
            record_id: target.id.to_owned(),
            symbol_name: target.name.to_owned(),
            repo_relative_path: target.path.to_owned(),
            span: declaration.and_then(|it| it.span),
            variants,
            repository_id: repo.map(str::to_owned),
        },
        outcome_counts,
        total_row_count,
        limit: options.limit,
        truncated: total_row_count > options.limit,
        coverage,
        rows: rows.into_iter().map(|(_, row)| row).collect(),
        corpus_mode: "head_anchored",
        disclaimer: WHO_MATCHES_DISCLAIMER,
    })
}

/// The index of the variant `--names` asks for.
fn wanted_variant(
    wanted: &str,
    enum_name: &str,
    variants: &[String],
) -> Result<usize, WhoMatchesError> {
    variants
        .iter()
        .position(|variant| variant == wanted)
        .ok_or_else(|| WhoMatchesError::UnknownVariant {
            name: enum_name.to_owned(),
            variant: wanted.to_owned(),
            known: variants.to_vec(),
        })
}

fn row_of(
    id: &str,
    function: &Function<'_>,
    site_ordinal: usize,
    site: Site,
    variants: &[String],
) -> WhoMatchesRow {
    let (named_variants, unnamed_variants) = split_variants(variants, &site.named);
    WhoMatchesRow {
        outcome: site.outcome.as_str(),
        form: site.form,
        position: Some(site.position).filter(|at| !at.is_empty()),
        named_variants,
        unnamed_variants,
        record_id: id.to_owned(),
        symbol_name: function.name.to_owned(),
        role: function.role,
        repo_relative_path: function.path.to_owned(),
        span: function.span,
        site_ordinal,
        site_span_absent_reason: "stored_body_has_no_line_numbers",
    }
}

type RowKey<'a> = (usize, &'a str, Option<usize>, &'a str, &'a str, usize);

fn row_key(row: &WhoMatchesRow) -> RowKey<'_> {
    (
        row.unnamed_variants.len(),
        &row.repo_relative_path,
        row.span.map(|span| span.start_byte),
        &row.symbol_name,
        &row.record_id,
        row.site_ordinal,
    )
}
