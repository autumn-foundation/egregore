//! `eg query stability`: Robert C. Martin's package metrics per file, and the
//! dependencies that point the wrong way.
//!
//! `eg query load-bearing` counts how much rests on a file. It cannot say
//! whether that is a problem: a file everything depends on is fine when it is
//! abstract (traits, interfaces), and painful when it is concrete, because
//! every change to it ripples. Martin's metrics name that difference, and the
//! code graph already holds every input:
//!
//! - `fan_in_files` (Ca, afferent coupling): distinct other files of the same
//!   repository holding the source of a counted dependency edge into the file;
//! - `fan_out_files` (Ce, efferent coupling): distinct other files the file's
//!   counted edges point into;
//! - **instability** `I = Ce / (Ca + Ce)`: 0 is maximally stable (only
//!   depended upon), 1 maximally unstable (only depends). A file with neither
//!   is `isolated` and has no instability;
//! - **abstractness** `A = abstract types / all types` defined in the file,
//!   from each live `Symbol`'s `symbol_kind`: `trait` and `interface` are
//!   abstract; `struct`, `enum`, `union` and `class` are concrete. A file
//!   that defines no type has `A = 0` (free functions are concrete code) and
//!   says so in `abstractness_basis: "no_types"`;
//! - **distance** from the main sequence `D = |A + I - 1|`, and a **zone**:
//!   `pain` (D at or past the threshold with `A + I < 1`: stable and concrete,
//!   hard to change), `uselessness` (D at or past it with `A + I > 1`:
//!   abstract and depended on by nobody), else `main_sequence`.
//!
//! The **Stable Dependencies Principle** says a file should depend only on
//! files at least as stable as itself. Every pair `from -> to` of counted,
//! resolved, cross-file dependencies where `I(to) > I(from)` is listed in
//! `sdp_violations`, largest instability gap first: a stable file leaning on
//! a volatile one inherits its churn.
//!
//! Ratios are integer per-mille, rounded half up, so the answer never carries
//! a float and is byte-identical across runs and record orders. Edges reuse
//! `load-bearing`'s counted labels and resolution rule (a guessed target is
//! tallied in `skipped_unresolved_edges`, never counted). Test code (a
//! test-role `File`, or a test-role node as an edge source or type) is left
//! out unless `include_tests` is set: a unit test calling a module must not
//! make that module look stable.

use std::collections::BTreeMap;

use super::RepositoryIndex;
use super::load_bearing::LiveVersions;
use super::load_bearing::{
    FileKey, counted_edge_labels, counts_toward_fan_in, latest_live_versions, resolution_counts,
};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind, SymbolRole};
use crate::languages::cross_file::parse_import_segments;

/// Default `--limit`.
pub const STABILITY_DEFAULT_LIMIT: usize = 20;
/// Largest accepted `--limit`.
pub const STABILITY_MAX_LIMIT: usize = 500;
/// Default `--violations-limit`.
pub const STABILITY_DEFAULT_VIOLATIONS_LIMIT: usize = 20;
/// Largest accepted `--violations-limit` (0 lists none, still counts them).
pub const STABILITY_MAX_VIOLATIONS_LIMIT: usize = 500;
/// Default `--zone-distance` in per-mille.
pub const STABILITY_DEFAULT_ZONE_DISTANCE: u32 = 500;
/// Largest accepted `--zone-distance` in per-mille.
pub const STABILITY_MAX_ZONE_DISTANCE: u32 = 1000;

/// `symbol_kind` values counted as abstract types, sorted.
pub const STABILITY_ABSTRACT_KINDS: &[&str] = &["interface", "trait"];
/// `symbol_kind` values counted as concrete types, sorted.
pub const STABILITY_CONCRETE_KINDS: &[&str] = &["class", "enum", "struct", "union"];

/// The lane's standing disclaimer, carried on every answer.
pub const STABILITY_DISCLAIMER: &str = "Leads, not proof: Martin's instability, abstractness \
     and distance from the main sequence, computed per file from extracted, resolved code \
     edges and symbol kinds. A file in the zone of pain or an SDP violation is a place to \
     look before a change, not a defect.";

/// The key `eg query stability` ranks by.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum StabilitySort {
    /// Distance from the main sequence, largest first (the default).
    #[default]
    Distance,
    /// Instability, most stable first.
    Instability,
    /// Distinct dependent files, most first.
    FanIn,
    /// Distinct depended-on files, most first.
    FanOut,
    /// Distinct less-stable files this file depends on, most first.
    SdpViolations,
}

impl StabilitySort {
    /// Stable wire name, echoed as `ranking_basis`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Distance => "distance",
            Self::Instability => "instability",
            Self::FanIn => "fan_in",
            Self::FanOut => "fan_out",
            Self::SdpViolations => "sdp_violations",
        }
    }

    /// `ascending` for instability (most stable first), else `descending`.
    #[must_use]
    pub const fn order(self) -> &'static str {
        match self {
            Self::Instability => "ascending",
            Self::Distance | Self::FanIn | Self::FanOut | Self::SdpViolations => "descending",
        }
    }

    /// The sort key, oriented so that larger sorts first. `None` (an
    /// isolated file has no instability or distance) always sorts last.
    fn key(self, row: &StabilityRow) -> Option<u64> {
        match self {
            Self::Distance => row.distance_permille.map(u64::from),
            Self::Instability => row.instability_permille.map(|i| u64::from(PERMILLE - i)),
            Self::FanIn => Some(row.fan_in_files as u64),
            Self::FanOut => Some(row.fan_out_files as u64),
            Self::SdpViolations => Some(row.sdp_violation_count as u64),
        }
    }
}

/// Options for [`stability_files`].
#[derive(Debug, Clone, Copy)]
pub struct StabilityOptions<'a> {
    /// Restrict files to one repository record ID.
    pub repo_scope: Option<&'a str>,
    /// The ranking key.
    pub by: StabilitySort,
    /// Maximum rows returned after ordering.
    pub limit: usize,
    /// Maximum SDP violations listed after ordering.
    pub violations_limit: usize,
    /// Distance (per-mille) at or past which a file is in a zone.
    pub zone_distance_permille: u32,
    /// Count test code as files, edge sources and types.
    pub include_tests: bool,
}

/// One file's metrics.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct StabilityRow {
    /// 1-based rank after ordering.
    pub rank: usize,
    /// Repository-relative file handle.
    pub repo_relative_path: String,
    /// Stable record ID of the cited `File` node.
    pub file_record_id: String,
    /// Record schema version of the cited `File` node.
    pub schema_version: u32,
    /// `production` / `test`, when the extractor stamped a role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// Ca: distinct other files with a counted edge into this file.
    pub fan_in_files: usize,
    /// Ce: distinct other files this file's counted edges point into.
    pub fan_out_files: usize,
    /// `Ce / (Ca + Ce)` in per-mille; absent when the file is isolated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instability_permille: Option<u32>,
    /// Live abstract types defined in the file.
    pub abstract_types: usize,
    /// Live concrete types defined in the file.
    pub concrete_types: usize,
    /// `abstract / (abstract + concrete)` in per-mille; 0 with no types.
    pub abstractness_permille: u32,
    /// `types`, or `no_types` when the file defines no type.
    pub abstractness_basis: &'static str,
    /// `|A + I - 1|` in per-mille; absent when the file is isolated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_permille: Option<u32>,
    /// `pain`, `uselessness`, `main_sequence` or `isolated`.
    pub zone: &'static str,
    /// Distinct files this file depends on that are less stable than it.
    pub sdp_violation_count: usize,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Human-usable repository handle, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// One dependency that points from a more stable file to a less stable one.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct SdpViolation {
    /// The depending (more stable) file.
    pub from_path: String,
    /// Its instability, per-mille.
    pub from_instability_permille: u32,
    /// The depended-on (less stable) file.
    pub to_path: String,
    /// Its instability, per-mille.
    pub to_instability_permille: u32,
    /// `I(to) - I(from)`, per-mille.
    pub gap_permille: u32,
    /// Counted edges from `from_path` into `to_path`.
    pub edges: usize,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Files per zone, keyed by zone name.
#[derive(serde::Serialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ZoneCounts {
    /// Stable and concrete.
    pub pain: usize,
    /// Abstract and unused.
    pub uselessness: usize,
    /// Within the threshold of the main sequence.
    pub main_sequence: usize,
    /// No counted cross-file edge in or out.
    pub isolated: usize,
}

/// The ranked answer.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct Stability {
    /// The key rows are ordered by (see [`StabilitySort::as_str`]).
    pub ranking_basis: &'static str,
    /// `ascending` or `descending`.
    pub ranking_order: &'static str,
    /// The documented tie-break key.
    pub tie_break: &'static str,
    /// The limit applied after ordering.
    pub limit: usize,
    /// Files measured before truncation.
    pub total_file_count: usize,
    /// Rows returned.
    pub returned_file_count: usize,
    /// Whether `limit` cut rows.
    pub truncated: bool,
    /// The zone threshold, per-mille.
    pub zone_distance_permille: u32,
    /// Files per zone, over every measured file (not only returned rows).
    pub zone_counts: ZoneCounts,
    /// Whether test code was counted.
    pub include_tests: bool,
    /// Live in-scope test-role `File` nodes left out.
    pub excluded_test_files: usize,
    /// File-level `IMPORTS` edges left out because only test-scoped `use`
    /// declarations of the source file name the target module (see
    /// [`file_import_is_test_only`]). Always 0 under `include_tests`.
    pub test_only_import_edges: usize,
    /// Counted-label cross-file edges left out because their resolution is
    /// `ambiguous`, `unresolved` or `unresolved_dispatch`.
    pub skipped_unresolved_edges: usize,
    /// The edge labels that count as a dependency, sorted.
    pub counted_edge_labels: Vec<&'static str>,
    /// `symbol_kind` values counted as abstract types.
    pub abstract_symbol_kinds: &'static [&'static str],
    /// `symbol_kind` values counted as concrete types.
    pub concrete_symbol_kinds: &'static [&'static str],
    /// Standing disclaimer.
    pub disclaimer: &'static str,
    /// Ranked rows.
    pub files: Vec<StabilityRow>,
    /// SDP violations before truncation.
    pub sdp_violation_total: usize,
    /// Whether `violations_limit` cut violations.
    pub sdp_violations_truncated: bool,
    /// Violations, largest gap first, then most edges, then the two paths.
    pub sdp_violations: Vec<SdpViolation>,
}

/// Typed failure of [`stability_files`].
#[derive(thiserror::Error, Debug, Clone, Copy, Eq, PartialEq)]
pub enum StabilityError {
    /// No live, counted `File` node in scope.
    #[error("no live File node in scope")]
    NoMatch,
}

impl StabilityError {
    /// Stable machine-readable outcome code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoMatch => "no_match",
        }
    }

    /// Process exit code for the typed outcome.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::NoMatch => 2,
        }
    }
}

const PERMILLE: u32 = 1000;

/// `numerator / denominator` in per-mille, rounded half up. `None` when the
/// denominator is zero.
fn permille(numerator: usize, denominator: usize) -> Option<u32> {
    if denominator == 0 {
        return None;
    }
    let scaled =
        (numerator as u128 * u128::from(PERMILLE) + denominator as u128 / 2) / denominator as u128;
    Some(u32::try_from(scaled).unwrap_or(u32::MAX))
}

/// Whether a `symbol_kind` names an abstract type, a concrete type, or no type.
fn type_class(symbol_kind: &str) -> Option<bool> {
    if STABILITY_ABSTRACT_KINDS.contains(&symbol_kind) {
        Some(true)
    } else if STABILITY_CONCRETE_KINDS.contains(&symbol_kind) {
        Some(false)
    } else {
        None
    }
}

/// Classifies a file on Martin's plane.
const fn zone(
    abstractness: u32,
    instability: Option<u32>,
    threshold: u32,
) -> (Option<u32>, &'static str) {
    let Some(instability) = instability else {
        return (None, "isolated");
    };
    let sum = abstractness + instability;
    let distance = sum.abs_diff(PERMILLE);
    let zone = if distance < threshold {
        "main_sequence"
    } else if sum < PERMILLE {
        "pain"
    } else {
        "uselessness"
    };
    (Some(distance), zone)
}

const fn is_test(record: &GraphRecord) -> bool {
    matches!(
        record,
        GraphRecord::Node {
            role: Some(SymbolRole::Test),
            ..
        }
    )
}

/// One Rust `use` declaration of a file: its `crate::`-relative path and
/// whether a test-role scope declares it.
type ScopedImport<'r> = (&'r str, bool);

/// Every Rust `Import` node, grouped by its file, with its scope.
///
/// The extractor mints a resolved file-level `IMPORTS` edge with the
/// importing **File** as its source, so a `use` inside an inline
/// `#[cfg(test)] mod tests` loses its test provenance on that edge. The
/// `Import` node keeps it: each scope that declares it (`File`, `Module` or
/// `Symbol`) is the source of an `IMPORTS` edge into it, and carries the
/// role. An import is test-scoped only when every declaring scope is test
/// code.
fn rust_imports_by_file<'r>(
    nodes: &LiveVersions<'r>,
    edges: &LiveVersions<'r>,
    key_of: &impl Fn(&str) -> Option<(FileKey<'r>, &'r GraphRecord)>,
) -> BTreeMap<FileKey<'r>, Vec<ScopedImport<'r>>> {
    // Import id -> whether every declaring scope is test code. In a graph
    // scanned before issue #623 was fixed, one id can stand for two `use`
    // lines, so a single production scope makes the import production.
    let mut test_scoped: BTreeMap<&str, bool> = BTreeMap::new();
    for edge in edges.values() {
        if let GraphRecord::Edge {
            label: EdgeLabel::Imports,
            source,
            target,
            ..
        } = edge
            && let Some(scope) = nodes.get(source.as_str())
        {
            let test = is_test(scope);
            test_scoped
                .entry(target.as_str())
                .and_modify(|all_test| *all_test &= test)
                .or_insert(test);
        }
    }
    let mut by_file: BTreeMap<FileKey<'r>, Vec<ScopedImport<'r>>> = BTreeMap::new();
    for (&id, record) in nodes {
        let GraphRecord::Node {
            kind: NodeKind::Import,
            name: Some(name),
            language,
            ..
        } = record
        else {
            continue;
        };
        if language.as_deref() != Some("rust") {
            continue;
        }
        let Some((file, _)) = key_of(id) else {
            continue;
        };
        by_file
            .entry(file)
            .or_default()
            .push((name.as_str(), test_scoped.get(id).copied().unwrap_or(false)));
    }
    by_file
}

/// Splits a path at its last `src/` crate root: (`crates/x/`, `a/b.rs`) for
/// `crates/x/src/a/b.rs`, (``, `a.rs`) for `src/a.rs`.
fn split_src_root(path: &str) -> Option<(&str, &str)> {
    path.rsplit_once("/src/")
        .or_else(|| path.strip_prefix("src/").map(|rest| ("", rest)))
}

/// The `crate::`-relative module path of a Rust source file, when its path
/// has a `src/` crate root: `src/a/b.rs` and `src/a/b/mod.rs` are `a::b`,
/// `src/lib.rs` and `src/main.rs` are the root (empty).
fn rust_module_path(path: &str) -> Option<String> {
    let (_, rest) = split_src_root(path)?;
    let stem = rest.strip_suffix(".rs")?;
    let stem = stem.strip_suffix("/mod").unwrap_or(stem);
    if stem == "lib" || stem == "main" {
        return Some(String::new());
    }
    Some(stem.replace('/', "::"))
}

/// How a `use` declaration relates to one target module.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum UseMatch {
    /// The path names the module or an item under it.
    Definite,
    /// The path may resolve to the module: a group or crate-root prefix of
    /// it (`crate::{api::Store}`, `crate::a::{b::X}`), or a `super::` /
    /// `self::` path this lane does not resolve.
    Possible,
    /// The path cannot name the module (another module, an external crate).
    No,
}

/// Classifies a `use` path against `module` (its `::` segments, empty for
/// the crate root), with the resolver's own segment reduction
/// ([`parse_import_segments`]: visibility / `use` prefix, group leaves,
/// globs and ` as ` renames stripped).
fn use_names_module(raw: &str, module: &[&str]) -> UseMatch {
    let segments = parse_import_segments(raw);
    let Some((first, rest)) = segments.split_first() else {
        return UseMatch::No;
    };
    match first.as_str() {
        "crate" => {
            let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
            if rest.starts_with(module) {
                UseMatch::Definite
            } else if module.starts_with(&rest) {
                UseMatch::Possible
            } else {
                UseMatch::No
            }
        }
        "super" | "self" => UseMatch::Possible,
        _ => UseMatch::No,
    }
}

/// Whether a file-level `IMPORTS` edge into `target_path` comes only from
/// test-scoped `use` declarations: at least one test-scoped import
/// definitely names the target module and no production import definitely
/// or possibly does. Across crate roots, or without a `src/` root, the
/// edge always counts: a
/// dependency is never dropped on a guess.
fn file_import_is_test_only(
    imports: Option<&Vec<ScopedImport<'_>>>,
    source_path: &str,
    target_path: &str,
) -> bool {
    // `crate::` names the importer's own crate, so a test import can only
    // explain an edge into the same crate root (Codex P2 on #657, round 4:
    // two workspace crates can both hold `src/api.rs`).
    let same_crate = matches!(
        (split_src_root(source_path), split_src_root(target_path)),
        (Some((a, _)), Some((b, _))) if a == b
    );
    let (true, Some(imports), Some(module)) = (same_crate, imports, rust_module_path(target_path))
    else {
        return false;
    };
    let module: Vec<&str> = module.split("::").filter(|s| !s.is_empty()).collect();
    let mut test_match = false;
    for (raw, test) in imports {
        match (use_names_module(raw, &module), test) {
            (UseMatch::Definite | UseMatch::Possible, false) => return false,
            (UseMatch::Definite, true) => test_match = true,
            (UseMatch::Possible | UseMatch::No, true) | (UseMatch::No, false) => {}
        }
    }
    test_match
}

/// Computes per-file Martin metrics and Stable Dependencies violations.
///
/// `records` is the corpus to read (the CLI passes the HEAD-anchored view by
/// default). One version speaks for each record ID, exactly as in
/// `load-bearing`.
///
/// # Errors
///
/// [`StabilityError::NoMatch`] when no live, counted `File` node is in scope.
pub fn stability_files(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &StabilityOptions<'_>,
) -> Result<Stability, StabilityError> {
    let (nodes, edges) = latest_live_versions(records);

    let key_of = |id: &str| -> Option<(FileKey<'_>, &GraphRecord)> {
        let record = nodes.get(id)?;
        let GraphRecord::Node {
            repo_relative_path: Some(path),
            ..
        } = record
        else {
            return None;
        };
        Some(((index.owner_of(id), path.as_str()), *record))
    };

    let mut files: BTreeMap<FileKey<'_>, &GraphRecord> = BTreeMap::new();
    let mut excluded_test_files = 0usize;
    // (abstract, concrete) per file.
    let mut types: BTreeMap<FileKey<'_>, (usize, usize)> = BTreeMap::new();
    for (&id, record) in &nodes {
        let GraphRecord::Node {
            kind,
            repo_relative_path: Some(path),
            symbol_kind,
            ..
        } = record
        else {
            continue;
        };
        let owner = index.owner_of(id);
        let test = is_test(record);
        match kind {
            NodeKind::File if options.repo_scope.is_none_or(|r| owner == Some(r)) => {
                if test && !options.include_tests {
                    excluded_test_files += 1;
                } else {
                    // Two File IDs at one (repo, path) cannot happen in one
                    // scan; if a store holds both, the lower ID is kept.
                    files.entry((owner, path.as_str())).or_insert(record);
                }
            }
            NodeKind::Symbol if !test || options.include_tests => {
                if let Some(is_abstract) = symbol_kind.as_deref().and_then(type_class) {
                    let slot = types.entry((owner, path.as_str())).or_default();
                    if is_abstract {
                        slot.0 += 1;
                    } else {
                        slot.1 += 1;
                    }
                }
            }
            _ => {}
        }
    }
    if files.is_empty() {
        return Err(StabilityError::NoMatch);
    }

    let imports = if options.include_tests {
        BTreeMap::new()
    } else {
        rust_imports_by_file(&nodes, &edges, &key_of)
    };

    // from -> to -> counted edges.
    let mut test_only_import_edges = 0usize;
    let mut depends: BTreeMap<FileKey<'_>, BTreeMap<FileKey<'_>, usize>> = BTreeMap::new();
    let mut skipped_unresolved_edges = 0usize;
    for edge in edges.values() {
        let GraphRecord::Edge {
            label,
            resolution,
            source,
            target,
            ..
        } = edge
        else {
            continue;
        };
        if !counts_toward_fan_in(*label) {
            continue;
        }
        let (Some((to, _)), Some((from, source_node))) =
            (key_of(target.as_str()), key_of(source.as_str()))
        else {
            continue;
        };
        if to == from
            || to.0 != from.0
            || !files.contains_key(&to)
            || !files.contains_key(&from)
            || (is_test(source_node) && !options.include_tests)
        {
            continue;
        }
        if !resolution_counts(*resolution) {
            skipped_unresolved_edges += 1;
            continue;
        }
        if !options.include_tests
            && *label == EdgeLabel::Imports
            && matches!(
                source_node,
                GraphRecord::Node {
                    kind: NodeKind::File,
                    ..
                }
            )
            && file_import_is_test_only(imports.get(&from), from.1, to.1)
        {
            test_only_import_edges += 1;
            continue;
        }
        *depends.entry(from).or_default().entry(to).or_default() += 1;
    }
    let mut fan_in: BTreeMap<FileKey<'_>, usize> = BTreeMap::new();
    for targets in depends.values() {
        for to in targets.keys() {
            *fan_in.entry(*to).or_default() += 1;
        }
    }
    let instability: BTreeMap<FileKey<'_>, Option<u32>> = files
        .keys()
        .map(|key| {
            let ca = fan_in.get(key).copied().unwrap_or(0);
            let ce = depends.get(key).map_or(0, BTreeMap::len);
            (*key, permille(ce, ca + ce))
        })
        .collect();

    let mut violations: Vec<SdpViolation> = Vec::new();
    let mut violation_counts: BTreeMap<FileKey<'_>, usize> = BTreeMap::new();
    for (from, targets) in &depends {
        let Some(Some(from_i)) = instability.get(from).copied() else {
            continue;
        };
        for (to, edge_count) in targets {
            let Some(Some(to_i)) = instability.get(to).copied() else {
                continue;
            };
            if to_i <= from_i {
                continue;
            }
            *violation_counts.entry(*from).or_default() += 1;
            violations.push(SdpViolation {
                from_path: from.1.to_owned(),
                from_instability_permille: from_i,
                to_path: to.1.to_owned(),
                to_instability_permille: to_i,
                gap_permille: to_i - from_i,
                edges: *edge_count,
                repository_id: from.0.map(ToOwned::to_owned),
            });
        }
    }
    violations.sort_by(|a, b| {
        b.gap_permille
            .cmp(&a.gap_permille)
            .then_with(|| b.edges.cmp(&a.edges))
            .then_with(|| a.from_path.cmp(&b.from_path))
            .then_with(|| a.to_path.cmp(&b.to_path))
            .then_with(|| a.repository_id.cmp(&b.repository_id))
    });
    let sdp_violation_total = violations.len();
    violations.truncate(options.violations_limit);

    let mut zone_counts = ZoneCounts::default();
    let mut rows: Vec<StabilityRow> = files
        .iter()
        .filter_map(|(key, record)| {
            let GraphRecord::Node {
                id,
                schema_version,
                role,
                ..
            } = record
            else {
                return None;
            };
            let fan_in_files = fan_in.get(key).copied().unwrap_or(0);
            let fan_out_files = depends.get(key).map_or(0, BTreeMap::len);
            let instability_permille = instability.get(key).copied().flatten();
            let (abstract_types, concrete_types) = types.get(key).copied().unwrap_or((0, 0));
            let abstractness = permille(abstract_types, abstract_types + concrete_types);
            let abstractness_permille = abstractness.unwrap_or(0);
            let (distance_permille, zone) = zone(
                abstractness_permille,
                instability_permille,
                options.zone_distance_permille,
            );
            match zone {
                "pain" => zone_counts.pain += 1,
                "uselessness" => zone_counts.uselessness += 1,
                "main_sequence" => zone_counts.main_sequence += 1,
                _ => zone_counts.isolated += 1,
            }
            Some(StabilityRow {
                rank: 0,
                repo_relative_path: key.1.to_owned(),
                file_record_id: id.clone(),
                schema_version: *schema_version,
                role: role.map(SymbolRole::as_str),
                fan_in_files,
                fan_out_files,
                instability_permille,
                abstract_types,
                concrete_types,
                abstractness_permille,
                abstractness_basis: if abstractness.is_some() {
                    "types"
                } else {
                    "no_types"
                },
                distance_permille,
                zone,
                sdp_violation_count: violation_counts.get(key).copied().unwrap_or(0),
                repository_id: key.0.map(ToOwned::to_owned),
                repository: key
                    .0
                    .and_then(|o| index.display_of(o))
                    .map(ToOwned::to_owned),
            })
        })
        .collect();

    rows.sort_by(|a, b| {
        options
            .by
            .key(b)
            .cmp(&options.by.key(a))
            .then_with(|| b.fan_in_files.cmp(&a.fan_in_files))
            .then_with(|| a.repo_relative_path.cmp(&b.repo_relative_path))
            .then_with(|| a.file_record_id.cmp(&b.file_record_id))
    });
    for (position, row) in rows.iter_mut().enumerate() {
        row.rank = position + 1;
    }
    let total_file_count = rows.len();
    rows.truncate(options.limit);

    Ok(Stability {
        ranking_basis: options.by.as_str(),
        ranking_order: options.by.order(),
        tie_break: "fan_in_files descending, then repo_relative_path",
        limit: options.limit,
        total_file_count,
        returned_file_count: rows.len(),
        truncated: total_file_count > rows.len(),
        zone_distance_permille: options.zone_distance_permille,
        zone_counts,
        include_tests: options.include_tests,
        excluded_test_files,
        test_only_import_edges,
        skipped_unresolved_edges,
        counted_edge_labels: counted_edge_labels(),
        abstract_symbol_kinds: STABILITY_ABSTRACT_KINDS,
        concrete_symbol_kinds: STABILITY_CONCRETE_KINDS,
        disclaimer: STABILITY_DISCLAIMER,
        files: rows,
        sdp_violation_total,
        sdp_violations_truncated: sdp_violation_total > violations.len(),
        sdp_violations: violations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permille_rounds_half_up_and_refuses_zero() {
        assert_eq!(permille(1, 3), Some(333));
        assert_eq!(permille(2, 3), Some(667));
        assert_eq!(permille(1, 2), Some(500));
        assert_eq!(permille(0, 5), Some(0));
        assert_eq!(permille(5, 5), Some(1000));
        assert_eq!(permille(0, 0), None);
    }

    #[test]
    fn zones_follow_the_main_sequence() {
        // Stable and concrete: zone of pain.
        assert_eq!(zone(0, Some(0), 500), (Some(1000), "pain"));
        // Abstract and unstable: zone of uselessness.
        assert_eq!(zone(1000, Some(1000), 500), (Some(1000), "uselessness"));
        // On the sequence.
        assert_eq!(zone(0, Some(1000), 500), (Some(0), "main_sequence"));
        assert_eq!(zone(1000, Some(0), 500), (Some(0), "main_sequence"));
        // Exactly at the threshold counts as a zone.
        assert_eq!(zone(0, Some(500), 500), (Some(500), "pain"));
        assert_eq!(zone(0, Some(501), 500), (Some(499), "main_sequence"));
        // Isolated.
        assert_eq!(zone(0, None, 500), (None, "isolated"));
    }

    #[test]
    fn rust_module_paths_follow_the_crate_root() {
        assert_eq!(rust_module_path("src/api.rs").as_deref(), Some("api"));
        assert_eq!(rust_module_path("src/a/b.rs").as_deref(), Some("a::b"));
        assert_eq!(rust_module_path("src/a/mod.rs").as_deref(), Some("a"));
        assert_eq!(rust_module_path("src/lib.rs").as_deref(), Some(""));
        assert_eq!(rust_module_path("crates/x/src/q.rs").as_deref(), Some("q"));
        assert_eq!(rust_module_path("build.rs"), None);
        assert_eq!(rust_module_path("src/app.py"), None);
    }

    #[test]
    fn test_only_import_needs_a_test_match_and_no_production_match() {
        let test_only = vec![("crate::api::Store", true), ("std::fmt", false)];
        assert!(file_import_is_test_only(
            Some(&test_only),
            "src/prod.rs",
            "src/api.rs"
        ));
        let both = vec![("crate::api::Store", true), ("crate::api", false)];
        assert!(!file_import_is_test_only(
            Some(&both),
            "src/prod.rs",
            "src/api.rs"
        ));
        // Codex P2 on #657: a production re-export keeps its visibility prefix.
        for production in [
            "pub use crate::api::Store",
            "pub(crate) use crate::api::Store",
        ] {
            let reexport = vec![("crate::api::Store", true), (production, false)];
            assert!(
                !file_import_is_test_only(Some(&reexport), "src/prod.rs", "src/api.rs"),
                "{production}"
            );
        }
        let aliased = vec![("crate::api as a", false), ("crate::api::Store", true)];
        assert!(!file_import_is_test_only(
            Some(&aliased),
            "src/prod.rs",
            "src/api.rs"
        ));
        // `crate::apiary` is not under `api`.
        let near = vec![("crate::apiary::X", true)];
        assert!(!file_import_is_test_only(
            Some(&near),
            "src/prod.rs",
            "src/api.rs"
        ));
        // A test import the lane cannot resolve never drops the edge.
        let unresolved = vec![("super::api::Store", true), ("crate::{api::Store}", true)];
        assert!(!file_import_is_test_only(
            Some(&unresolved),
            "src/prod.rs",
            "src/api.rs"
        ));
        // Codex P2 on #657 (round 3): a production group, crate-root group
        // or super:: import may name the module, so the edge stays.
        for production in [
            "crate::api::{Store}",
            "crate::{api::Store}",
            "pub use crate::{api, other}",
            "super::api::Store",
        ] {
            let mixed = vec![("crate::api::Store", true), (production, false)];
            assert!(
                !file_import_is_test_only(Some(&mixed), "src/prod.rs", "src/api.rs"),
                "{production}"
            );
        }
        // A production group under another module does not.
        let elsewhere = vec![("crate::api::Store", true), ("crate::other::{X}", false)];
        assert!(file_import_is_test_only(
            Some(&elsewhere),
            "src/prod.rs",
            "src/api.rs"
        ));
        // A test group import of the module counts as a test match.
        let grouped_test = vec![("crate::api::{Store, Row}", true)];
        assert!(file_import_is_test_only(
            Some(&grouped_test),
            "src/prod.rs",
            "src/api.rs"
        ));
        assert!(!file_import_is_test_only(None, "src/prod.rs", "src/api.rs"));
    }

    #[test]
    fn type_classes_are_disjoint_and_sorted() {
        for kind in STABILITY_ABSTRACT_KINDS {
            assert_eq!(type_class(kind), Some(true));
            assert!(!STABILITY_CONCRETE_KINDS.contains(kind));
        }
        for kind in STABILITY_CONCRETE_KINDS {
            assert_eq!(type_class(kind), Some(false));
        }
        assert_eq!(type_class("function"), None);
        assert_eq!(type_class("type_alias"), None);
        assert!(STABILITY_ABSTRACT_KINDS.is_sorted());
        assert!(STABILITY_CONCRETE_KINDS.is_sorted());
    }

    #[test]
    fn sort_wire_names_and_orders_are_stable() {
        let all = [
            StabilitySort::Distance,
            StabilitySort::Instability,
            StabilitySort::FanIn,
            StabilitySort::FanOut,
            StabilitySort::SdpViolations,
        ];
        let names: Vec<&str> = all.into_iter().map(StabilitySort::as_str).collect();
        assert_eq!(
            names,
            [
                "distance",
                "instability",
                "fan_in",
                "fan_out",
                "sdp_violations"
            ]
        );
        let orders: Vec<&str> = all.into_iter().map(StabilitySort::order).collect();
        assert_eq!(
            orders,
            [
                "descending",
                "ascending",
                "descending",
                "descending",
                "descending"
            ]
        );
    }
}
