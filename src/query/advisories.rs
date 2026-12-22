//! `eg query advisories` — which locked dependencies carry a known advisory,
//! and how close the code comes to the affected functions.
//!
//! # SPEC
//!
//! Join three facts Egregore already holds or can read locally:
//!
//! 1. **Locked versions.** Every live `DependencyDeclaration` node (issue
//!    #180) whose `resolution` is `locked` names a crate and the version its
//!    `Cargo.lock` resolved.
//! 2. **Advisories.** A local checkout of the `RustSec` advisory database (the
//!    caller names its directory; nothing is fetched). Each advisory's TOML
//!    front matter is parsed with `toml_edit` and its `patched` / `unaffected`
//!    ranges and per-function ranges are matched with `semver`, the same
//!    requirement grammar `cargo` and the `rustsec` crate use.
//! 3. **Code references.** Import nodes (`who-imports`, issue #444) and
//!    unresolved external call sites (`dep-usage`, issue #258) attribute every
//!    `use` and call that names the dependency's crate.
//!
//! A version is affected iff it matches no `patched` and no `unaffected`
//! requirement (an advisory with neither list affects every version). A
//! withdrawn advisory never produces a row.
//!
//! Each affected (declaration, advisory) pair becomes one row with an
//! **exposure** lead, the closest code reference found, from a closed,
//! ranked vocabulary:
//!
//! | Exposure | Meaning |
//! | --- | --- |
//! | `affected_function_called` | an alias-resolved call site names an affected function |
//! | `affected_path_imported` | a `use` names an affected function, its type or its module |
//! | `crate_referenced` | the crate is imported or called, but no affected path was seen |
//! | `no_reference_seen` | no import or call names the crate |
//!
//! References count only inside the declaring manifest's directory, so a
//! workspace member's advisory is not exposed by a sibling's imports.
//!
//! ## Honest limits
//!
//! Direct dependencies only: transitive packages in `Cargo.lock` are not graph
//! facts. Method calls on a value (`decoder.with_context()`) and macro
//! expansions are not call-path sites, so `affected_path_imported` is the
//! strongest lead for them. `crate_referenced` and `no_reference_seen` are
//! leads, never proof of safety: features, `arch` / `os` gates and dynamic use
//! are not modeled.

use std::collections::{BTreeMap, BTreeSet};

use semver::{Version, VersionReq};

use super::RepositoryIndex;
use super::dep_usage::dep_usage;
use super::liveness::Liveness;
use super::who_imports::{is_segment_prefix, who_imports};
use crate::ir::{GraphRecord, NodeKind, SourceSpan};
use crate::languages::cross_file::strip_use_prefix;

/// Standing disclaimer on every `query advisories` response.
pub const ADVISORIES_DISCLAIMER: &str = "Joins the locked versions of directly-declared Cargo dependencies with a local RustSec advisory database and the graph's import and call sites. Exposure is a lead from parsed sites, never proof that a vulnerability is reachable or exploitable; transitive dependencies are not covered.";

/// How many crate-level reference sites a `crate_referenced` row cites. The
/// full count is always reported beside the sample.
pub const CRATE_SITE_SAMPLE: usize = 5;

/// Largest advisory file the reader accepts, in bytes. Real advisories are a
/// few KiB; a larger file is skipped with a diagnostic, never parsed.
pub const MAX_ADVISORY_BYTES: u64 = 256 * 1024;

/// Advisory class, from the front matter's `informational` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AdvisoryKind {
    /// No `informational` key: a security vulnerability.
    Vulnerability,
    /// `informational = "unsound"`.
    Unsound,
    /// `informational = "unmaintained"`.
    Unmaintained,
    /// `informational = "notice"`.
    Notice,
    /// Any other `informational` value.
    Other,
}

impl AdvisoryKind {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vulnerability => "vulnerability",
            Self::Unsound => "unsound",
            Self::Unmaintained => "unmaintained",
            Self::Notice => "notice",
            Self::Other => "other",
        }
    }

    fn from_informational(value: Option<&str>) -> Self {
        match value {
            None => Self::Vulnerability,
            Some("unsound") => Self::Unsound,
            Some("unmaintained") => Self::Unmaintained,
            Some("notice") => Self::Notice,
            Some(_) => Self::Other,
        }
    }
}

/// How close the code comes to an advisory's affected surface (ranked: the
/// first variant is the strongest lead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Exposure {
    /// An alias-resolved call site names an affected function.
    AffectedFunctionCalled,
    /// A `use` names an affected function, its type, or its module.
    AffectedPathImported,
    /// The crate is imported or called, but no affected path was seen.
    CrateReferenced,
    /// No import or call site names the crate.
    NoReferenceSeen,
}

impl Exposure {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AffectedFunctionCalled => "affected_function_called",
            Self::AffectedPathImported => "affected_path_imported",
            Self::CrateReferenced => "crate_referenced",
            Self::NoReferenceSeen => "no_reference_seen",
        }
    }

    /// Every variant, strongest first.
    pub const ALL: [Self; 4] = [
        Self::AffectedFunctionCalled,
        Self::AffectedPathImported,
        Self::CrateReferenced,
        Self::NoReferenceSeen,
    ];
}

/// Why an advisory file was not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvisoryParseError {
    /// No fenced ```` ```toml ```` front matter block.
    MissingFrontMatter,
    /// The front matter is not valid TOML.
    InvalidToml,
    /// `[advisory] id` or `package` is missing, or a value has the wrong type.
    MissingField,
    /// A field is present but malformed (an id or package with forbidden
    /// characters, or a version requirement `semver` rejects).
    InvalidField,
    /// `[advisory] package` differs from the `crates/<name>/` directory.
    PackageMismatch,
    /// The file could not be read, or is not UTF-8.
    Unreadable,
    /// The file exceeds [`MAX_ADVISORY_BYTES`].
    TooLarge,
    /// The entry is a symlink or not a regular file.
    NotRegularFile,
}

impl AdvisoryParseError {
    /// Stable code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::MissingFrontMatter => "missing_front_matter",
            Self::InvalidToml => "invalid_toml",
            Self::MissingField => "missing_field",
            Self::InvalidField => "invalid_field",
            Self::PackageMismatch => "package_mismatch",
            Self::Unreadable => "unreadable",
            Self::TooLarge => "too_large",
            Self::NotRegularFile => "not_regular_file",
        }
    }
}

/// One parsed advisory.
#[derive(Debug, Clone)]
pub struct Advisory {
    /// Advisory id (`RUSTSEC-2026-0391`).
    pub id: String,
    /// Affected crate (the real package name).
    pub package: String,
    /// Advisory class.
    pub kind: AdvisoryKind,
    /// `YYYY-MM-DD` publication date, when well-formed.
    pub date: Option<String>,
    /// First Markdown heading after the front matter, control-sanitized and
    /// length-capped.
    pub title: Option<String>,
    /// Well-formed aliases (`CVE-…`, `GHSA-…`), sorted.
    pub aliases: Vec<String>,
    /// `true` when the advisory carries a `withdrawn` date.
    pub withdrawn: bool,
    /// `[affected.functions]` entries whose path or ranges could not be
    /// classified; they are left out of the function tiers, never guessed.
    pub unclassified_functions: usize,
    patched: Vec<AdvisoryRange>,
    unaffected: Vec<AdvisoryRange>,
    functions: Vec<(String, Vec<AdvisoryRange>)>,
}

/// One end of an [`AdvisoryRange`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Bound {
    Unbounded,
    Exclusive(Version),
    Inclusive(Version),
}

/// One advisory version requirement as an ordered range over semver
/// precedence, the way `RustSec` matches advisories (its OSV conversion), not
/// the way Cargo selects dependencies. The difference is prereleases:
/// `VersionReq::matches(">= 1.0.0", 2.0.0-beta.1)` is `false` (Cargo never
/// picks a prerelease for a release requirement) but `2.0.0-beta.1` is above
/// `1.0.0` in precedence, so `RustSec` counts it as patched. `^` and `~` end
/// just below the next breaking version's lowest prerelease (`-0`), so
/// `^1.0.0` does not cover `2.0.0-alpha`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdvisoryRange {
    req: VersionReq,
    start: Bound,
    end: Bound,
}

impl AdvisoryRange {
    /// Converts a requirement with at most one lower and one upper bound;
    /// `=`, `^` and `~` must stand alone. Any other shape (a wildcard, two
    /// lower bounds, a bound pair with `^`) is `None`, which `RustSec` also
    /// rejects.
    fn new(req: VersionReq) -> Option<Self> {
        if req.comparators.len() > 2 {
            return None;
        }
        let alone = req.comparators.len() == 1;
        let mut start = Bound::Unbounded;
        let mut end = Bound::Unbounded;
        for c in &req.comparators {
            let at = Version {
                major: c.major,
                minor: c.minor.unwrap_or(0),
                patch: c.patch.unwrap_or(0),
                pre: c.pre.clone(),
                build: semver::BuildMetadata::EMPTY,
            };
            let set = |slot: &mut Bound, value: Bound| -> Option<()> {
                (*slot == Bound::Unbounded).then(|| *slot = value)
            };
            match c.op {
                semver::Op::Greater => set(&mut start, Bound::Exclusive(at))?,
                semver::Op::GreaterEq => set(&mut start, Bound::Inclusive(at))?,
                semver::Op::Less => set(&mut end, Bound::Exclusive(at))?,
                semver::Op::LessEq => set(&mut end, Bound::Inclusive(at))?,
                semver::Op::Exact if alone => {
                    start = Bound::Inclusive(at.clone());
                    end = Bound::Inclusive(at);
                }
                semver::Op::Caret if alone => {
                    let mut upper = if c.major > 0 {
                        Version::new(c.major + 1, 0, 0)
                    } else {
                        match (c.minor, c.patch) {
                            (Some(0), Some(patch)) => Version::new(0, 0, patch + 1),
                            (Some(minor), _) => Version::new(0, minor + 1, 0),
                            (None, _) => Version::new(1, 0, 0),
                        }
                    };
                    upper.pre = semver::Prerelease::new("0").ok()?;
                    start = Bound::Inclusive(at);
                    end = Bound::Exclusive(upper);
                }
                semver::Op::Tilde if alone => {
                    let mut upper = c.minor.map_or_else(
                        || Version::new(c.major + 1, 0, 0),
                        |minor| Version::new(c.major, minor + 1, 0),
                    );
                    upper.pre = semver::Prerelease::new("0").ok()?;
                    start = Bound::Inclusive(at);
                    end = Bound::Exclusive(upper);
                }
                // Wildcards, `=`/`^`/`~` paired with another bound, and any
                // operator a future `semver` adds (the enum is non-exhaustive).
                _ => return None,
            }
        }
        Some(Self { req, start, end })
    }

    /// Whether `version` lies in the range by semver precedence (build
    /// metadata ignored, prereleases ordered below their release).
    fn contains(&self, version: &Version) -> bool {
        let above = match &self.start {
            Bound::Unbounded => true,
            Bound::Exclusive(v) => version.cmp_precedence(v).is_gt(),
            Bound::Inclusive(v) => version.cmp_precedence(v).is_ge(),
        };
        let below = match &self.end {
            Bound::Unbounded => true,
            Bound::Exclusive(v) => version.cmp_precedence(v).is_lt(),
            Bound::Inclusive(v) => version.cmp_precedence(v).is_le(),
        };
        above && below
    }
}

impl Advisory {
    /// Whether `version` is affected: it matches no `patched` and no
    /// `unaffected` requirement.
    #[must_use]
    pub fn affects(&self, version: &Version) -> bool {
        !self
            .patched
            .iter()
            .chain(&self.unaffected)
            .any(|range| range.contains(version))
    }

    /// The affected functions whose own ranges include `version` (a function
    /// with no ranges applies to every affected version), sorted.
    #[must_use]
    pub fn affected_functions(&self, version: &Version) -> Vec<&str> {
        self.functions
            .iter()
            .filter(|(_, ranges)| {
                ranges.is_empty() || ranges.iter().any(|range| range.contains(version))
            })
            .map(|(path, _)| path.as_str())
            .collect()
    }

    /// The `patched` requirements in `semver`'s normalized spelling.
    #[must_use]
    pub fn patched(&self) -> Vec<String> {
        self.patched
            .iter()
            .map(|range| range.req.to_string())
            .collect()
    }
}

/// `true` for an advisory id or alias: ASCII letters, digits, `-`, `_`, `.`,
/// `:`, at most 64 characters.
fn is_identifier_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Normalizes an affected-function path to the `::`-separated identifiers a
/// call or `use` site can name. `RustSec` paths may carry generic arguments
/// (`foo::Bar<Baz>::quux`); a site never writes them on a type path, so they
/// are dropped (`foo::Bar::quux`). `None` for anything else (unbalanced
/// brackets, empty segments, non-identifier characters, over 256 bytes):
/// that function cannot be classified, but the advisory still counts.
fn normalize_function_path(value: &str) -> Option<String> {
    if value.len() > 256 {
        return None;
    }
    let mut stripped = String::with_capacity(value.len());
    let mut depth = 0_usize;
    for c in value.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.checked_sub(1)?,
            _ if depth == 0 => stripped.push(c),
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    let valid = stripped.split("::").count() >= 2
        && stripped.split("::").all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
    valid.then_some(stripped)
}

fn is_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

fn parse_requirements(
    item: Option<&toml_edit::Item>,
) -> Result<Vec<AdvisoryRange>, AdvisoryParseError> {
    let Some(item) = item else {
        return Ok(Vec::new());
    };
    let array = item.as_array().ok_or(AdvisoryParseError::MissingField)?;
    array
        .iter()
        .map(|value| {
            let text = value.as_str().ok_or(AdvisoryParseError::MissingField)?;
            VersionReq::parse(text)
                .ok()
                .and_then(AdvisoryRange::new)
                .ok_or(AdvisoryParseError::InvalidField)
        })
        .collect()
}

/// Parses one `RustSec` advisory file (Markdown with a fenced TOML front
/// matter block).
///
/// # Errors
///
/// Returns the [`AdvisoryParseError`] naming why the file cannot be used.
pub fn parse_advisory(text: &str) -> Result<Advisory, AdvisoryParseError> {
    let start = text
        .find("```toml")
        .ok_or(AdvisoryParseError::MissingFrontMatter)?;
    let body = &text[start + "```toml".len()..];
    let end = body
        .find("```")
        .ok_or(AdvisoryParseError::MissingFrontMatter)?;
    let front = &body[..end];
    let rest = &body[end + 3..];
    let doc = front
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| AdvisoryParseError::InvalidToml)?;

    let advisory = doc
        .get("advisory")
        .and_then(toml_edit::Item::as_table_like)
        .ok_or(AdvisoryParseError::MissingField)?;
    let field = |key: &str| advisory.get(key).and_then(toml_edit::Item::as_str);
    let id = field("id").ok_or(AdvisoryParseError::MissingField)?;
    let package = field("package").ok_or(AdvisoryParseError::MissingField)?;
    if !is_identifier_token(id) || !crate::manifest_deps::package_name_is_valid(package) {
        return Err(AdvisoryParseError::InvalidField);
    }
    let informational = match advisory.get("informational") {
        None => None,
        Some(item) => Some(item.as_str().ok_or(AdvisoryParseError::MissingField)?),
    };
    let date = field("date").filter(|d| is_date(d)).map(str::to_owned);
    let withdrawn = advisory.get("withdrawn").is_some();
    let mut aliases: Vec<String> = advisory
        .get("aliases")
        .and_then(toml_edit::Item::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(toml_edit::Value::as_str)
                .filter(|alias| is_identifier_token(alias))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    aliases.sort();
    aliases.dedup();

    let versions = doc.get("versions").and_then(toml_edit::Item::as_table_like);
    let patched = parse_requirements(versions.and_then(|v| v.get("patched")))?;
    let unaffected = parse_requirements(versions.and_then(|v| v.get("unaffected")))?;

    let mut functions: Vec<(String, Vec<AdvisoryRange>)> = Vec::new();
    let mut unclassified_functions = 0_usize;
    if let Some(table) = doc
        .get("affected")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|affected| affected.get("functions"))
        .and_then(toml_edit::Item::as_table_like)
    {
        for (path, ranges) in table.iter() {
            match (
                normalize_function_path(path),
                parse_requirements(Some(ranges)),
            ) {
                (Some(path), Ok(ranges)) => functions.push((path, ranges)),
                _ => unclassified_functions += 1,
            }
        }
    }
    functions.sort_by(|a, b| a.0.cmp(&b.0));
    // Two generic instantiations can normalize to one path: keep one entry
    // whose ranges are the union.
    functions.dedup_by(|later, earlier| {
        if later.0 == earlier.0 {
            // An empty list means every affected version, so it absorbs.
            if earlier.1.is_empty() || later.1.is_empty() {
                earlier.1.clear();
            } else {
                earlier.1.append(&mut later.1);
            }
            true
        } else {
            false
        }
    });

    let title = rest
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
        .filter(|line| !line.is_empty())
        .map(crate::embeddings::bounded_identity_field);

    Ok(Advisory {
        id: id.to_owned(),
        package: package.to_owned(),
        kind: AdvisoryKind::from_informational(informational),
        date,
        title,
        aliases,
        withdrawn,
        unclassified_functions,
        patched,
        unaffected,
        functions,
    })
}

/// One advisory file that was not used, by database-relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedAdvisory {
    /// Database-relative path (`crates/<name>/<file>`).
    pub path: String,
    /// Why it was skipped.
    pub reason: AdvisoryParseError,
}

/// The advisories read for the crates a graph declares.
#[derive(Debug, Clone, Default)]
pub struct AdvisoryCatalog {
    by_crate: BTreeMap<String, Vec<Advisory>>,
    skipped: Vec<SkippedAdvisory>,
    withdrawn: usize,
    read: usize,
}

impl AdvisoryCatalog {
    /// An empty catalog.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one advisory file found under `crates/<crate_dir>/`. A file that
    /// fails to parse, names another package, or is withdrawn is recorded
    /// (skipped or counted), never used.
    pub fn add_file(&mut self, crate_dir: &str, path: &str, text: &str) {
        match parse_advisory(text) {
            Ok(advisory) if advisory.package != crate_dir => {
                self.skip(path, AdvisoryParseError::PackageMismatch);
            }
            Ok(advisory) if advisory.withdrawn => self.withdrawn += 1,
            Ok(advisory) => {
                self.read += 1;
                let list = self.by_crate.entry(advisory.package.clone()).or_default();
                list.push(advisory);
                list.sort_by(|a, b| a.id.cmp(&b.id));
            }
            Err(reason) => self.skip(path, reason),
        }
    }

    /// Records a file that could not be read at all.
    pub fn skip(&mut self, path: &str, reason: AdvisoryParseError) {
        self.skipped.push(SkippedAdvisory {
            path: path.to_owned(),
            reason,
        });
        self.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    }

    /// Advisories in force for `package`, sorted by id.
    #[must_use]
    pub fn for_crate(&self, package: &str) -> &[Advisory] {
        self.by_crate.get(package).map_or(&[], Vec::as_slice)
    }

    /// Skipped files, sorted by path.
    #[must_use]
    pub fn skipped(&self) -> &[SkippedAdvisory] {
        &self.skipped
    }

    /// Count of withdrawn advisories that were read and ignored.
    #[must_use]
    pub const fn withdrawn(&self) -> usize {
        self.withdrawn
    }

    /// Count of advisories in force that were read.
    #[must_use]
    pub const fn read(&self) -> usize {
        self.read
    }
}

/// One live dependency declaration in scope.
#[derive(Debug, Clone, Copy)]
pub struct DeclarationRef<'a> {
    /// `DependencyDeclaration` record id.
    pub record_id: &'a str,
    /// Owning repository id, when attributed.
    pub repository: Option<&'a str>,
    /// Real crate name.
    pub name: &'a str,
    /// Manifest key under a `package = "…"` rename.
    pub declared_as: Option<&'a str>,
    /// `normal`, `dev` or `build`.
    pub dependency_kind: &'a str,
    /// Lockfile resolution marker.
    pub resolution: &'a str,
    /// Locked version, when resolved.
    pub resolved_version: Option<&'a str>,
    /// Declaring package name.
    pub declaring_package: &'a str,
    /// Repo-relative manifest handle.
    pub manifest_path: &'a str,
}

/// Lists the live, in-scope dependency declarations, latest write per id,
/// sorted by (repository, manifest, package, name, record id).
#[must_use]
pub fn live_declarations<'a>(
    records: &'a [GraphRecord],
    index: &'a RepositoryIndex,
    repo_scope: Option<&str>,
    name_filter: Option<&str>,
) -> Vec<DeclarationRef<'a>> {
    let liveness = Liveness::new(records);
    let mut latest: BTreeMap<&'a str, DeclarationRef<'a>> = BTreeMap::new();
    for record in records {
        let GraphRecord::Node {
            id,
            kind: NodeKind::DependencyDeclaration,
            repo_relative_path: Some(manifest_path),
            name: Some(name),
            dependency: Some(payload),
            ..
        } = record
        else {
            continue;
        };
        latest.insert(
            id.as_str(),
            DeclarationRef {
                record_id: id,
                repository: index.owner_of(id),
                name,
                declared_as: payload.declared_as.as_deref(),
                dependency_kind: &payload.dependency_kind,
                resolution: &payload.resolution,
                resolved_version: payload.resolved_version.as_deref(),
                declaring_package: &payload.declaring_package,
                manifest_path,
            },
        );
    }
    let mut rows: Vec<DeclarationRef<'a>> = latest
        .into_values()
        .filter(|decl| !liveness.deleted(decl.record_id))
        .filter(|decl| repo_scope.is_none_or(|scope| decl.repository == Some(scope)))
        .filter(|decl| name_filter.is_none_or(|name| decl.name == name))
        .collect();
    rows.sort_by(|a, b| {
        (
            a.repository.unwrap_or(""),
            a.manifest_path,
            a.declaring_package,
            a.name,
            a.record_id,
        )
            .cmp(&(
                b.repository.unwrap_or(""),
                b.manifest_path,
                b.declaring_package,
                b.name,
                b.record_id,
            ))
    });
    rows
}

/// One cited code site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeSite<'a> {
    /// Backing record id (an `Import` node or an unresolved-call
    /// `Diagnostic` node).
    pub record_id: &'a str,
    /// `import` or `call`.
    pub site_kind: &'static str,
    /// Repo-relative file handle.
    pub repo_relative_path: &'a str,
    /// 1-based start line, when recorded.
    pub line: Option<usize>,
    /// The path as written (`use` text or callee).
    pub written: &'a str,
    /// The alias-resolved path for a call site.
    pub resolved: Option<String>,
}

/// One affected (declaration, advisory) pair.
#[derive(Debug, Clone)]
pub struct AdvisoryFinding<'a> {
    /// The advisory.
    pub advisory: &'a Advisory,
    /// The declaration whose locked version it affects.
    pub declaration: DeclarationRef<'a>,
    /// The locked version.
    pub resolved_version: &'a str,
    /// Affected functions applicable at the locked version.
    pub affected_functions: Vec<&'a str>,
    /// The closest reference found.
    pub exposure: Exposure,
    /// Sites behind the exposure: every matching site for the two
    /// affected-path tiers, the first [`CRATE_SITE_SAMPLE`] crate sites for
    /// `crate_referenced`, none for `no_reference_seen`.
    pub sites: Vec<CodeSite<'a>>,
    /// Every import and call site in scope that names the crate.
    pub crate_reference_count: usize,
}

/// A diagnostic qualifying the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisoryDiagnostic<'a> {
    /// Stable code.
    pub code: &'static str,
    /// Detail (crate name, database-relative path, reason).
    pub detail: Option<String>,
    /// Citing record id.
    pub record_id: Option<&'a str>,
}

/// The full `query advisories` answer.
#[derive(Debug, Clone)]
pub struct AdvisoryReport<'a> {
    /// Findings, strongest exposure first.
    pub findings: Vec<AdvisoryFinding<'a>>,
    /// Live declarations examined.
    pub declarations_checked: usize,
    /// Distinct crates examined.
    pub crates_checked: usize,
    /// Advisories in force read for those crates.
    pub advisories_read: usize,
    /// Withdrawn advisories ignored.
    pub withdrawn_ignored: usize,
    /// Diagnostics, in a stable order.
    pub diagnostics: Vec<AdvisoryDiagnostic<'a>>,
}

/// Expands one import's text into the full paths it names: a group
/// `a::b::{C, D as E}` names `a::b::C` and `a::b::D`; a glob `a::b::*` names
/// `a::b`; ` as ` renames are dropped. Nested groups reduce to their outer
/// prefix (still a path the import names).
fn import_paths(text: &str) -> Vec<Vec<String>> {
    let text = strip_use_prefix(text)
        .trim()
        .trim_end_matches(';')
        .trim()
        .trim_start_matches("::");
    let split = |path: &str| -> Vec<String> {
        let path = path.find(" as ").map_or(path, |idx| &path[..idx]);
        path.split("::")
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "*" && *s != "self")
            .map(str::to_owned)
            .collect()
    };
    let Some(brace) = text.find('{') else {
        return vec![split(text)];
    };
    let prefix = split(&text[..brace]);
    let inner = text[brace + 1..].trim_end_matches('}');
    if inner.contains('{') {
        return vec![prefix];
    }
    inner
        .split(',')
        .map(str::trim)
        .filter(|leaf| !leaf.is_empty())
        .map(|leaf| {
            let mut path = prefix.clone();
            path.extend(split(leaf));
            path
        })
        .collect()
}

/// Crate-level references (imports and external calls) for one crate ident,
/// computed once per (ident, repository).
pub(super) struct CrateReferences<'a> {
    imports: Vec<(CodeSite<'a>, Vec<Vec<String>>)>,
    calls: Vec<(CodeSite<'a>, Vec<String>)>,
}

pub(super) fn crate_references<'a>(
    records: &'a [GraphRecord],
    index: &RepositoryIndex,
    ident: &str,
    repository: Option<&str>,
) -> CrateReferences<'a> {
    let imports = who_imports(records, ident, None, index, repository)
        .map(|result| result.rows)
        .unwrap_or_default()
        .into_iter()
        .map(|row| {
            let paths = import_paths(row.import_path);
            (
                CodeSite {
                    record_id: row.record_id,
                    site_kind: "import",
                    repo_relative_path: row.repo_relative_path,
                    line: row.span.map(|s: SourceSpan| s.start_line),
                    written: row.import_path,
                    resolved: None,
                },
                paths,
            )
        })
        .collect();
    let calls = dep_usage(records, ident, index, repository)
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.external)
        .map(|row| {
            let segments: Vec<String> = row.import_path.split("::").map(str::to_owned).collect();
            (
                CodeSite {
                    record_id: row.record_id,
                    site_kind: "call",
                    repo_relative_path: row.repo_relative_path,
                    line: row.span.map(|s| s.start_line),
                    written: row.callee,
                    resolved: Some(row.import_path),
                },
                segments,
            )
        })
        .collect();
    CrateReferences { imports, calls }
}

/// Which package owns each site: the record's validated crate attribution
/// (the manifest the scan's ancestor walk resolved), else the deepest known
/// manifest directory enclosing the file. Directory containment alone is not
/// enough: a root package's directory also holds every nested member.
pub(super) struct SiteOwners<'a> {
    attributed: BTreeMap<&'a str, &'a str>,
    manifests: Vec<&'a str>,
}

impl<'a> SiteOwners<'a> {
    pub(super) fn build(records: &'a [GraphRecord], declarations: &[DeclarationRef<'a>]) -> Self {
        let mut attributed: BTreeMap<&'a str, &'a str> = BTreeMap::new();
        for record in records {
            let GraphRecord::Node {
                id,
                kind: NodeKind::Import | NodeKind::Diagnostic,
                repo_relative_path: Some(path),
                crate_attribution,
                ..
            } = record
            else {
                continue;
            };
            // Latest write wins, like the liveness view.
            match crate_attribution
                .as_ref()
                .and_then(|a| a.owning_package_for(path))
            {
                Some((_, manifest)) => attributed.insert(id.as_str(), manifest),
                None => attributed.remove(id.as_str()),
            };
        }
        let mut manifests: Vec<&'a str> = declarations.iter().map(|d| d.manifest_path).collect();
        manifests.sort_unstable();
        manifests.dedup();
        Self {
            attributed,
            manifests,
        }
    }

    /// The owning manifest of `site`, when one is known.
    fn owner(&self, site: &CodeSite<'_>) -> Option<&'a str> {
        if let Some(manifest) = self.attributed.get(site.record_id) {
            return Some(manifest);
        }
        self.manifests
            .iter()
            .filter(|manifest| in_package_dir(manifest, site.repo_relative_path))
            .max_by_key(|manifest| manifest.len())
            .copied()
    }
}

/// Whether a site in `path` can use a dependency declared under
/// `dependency_kind`. Cargo builds the build script (`build.rs` beside the
/// manifest) against `[build-dependencies]` only, and every other target
/// against `[dependencies]` plus, for tests, benches, examples and
/// `#[cfg(test)]` code, `[dev-dependencies]`. So a `build.rs` site belongs to
/// a `build` declaration and to nothing else, and a `build` declaration owns
/// only `build.rs` sites. Normal and dev declarations both admit every other
/// site: `#[cfg(test)]` code in `src/` is not distinguishable by path.
fn kind_admits(dependency_kind: &str, manifest_path: &str, path: &str) -> bool {
    let dir = manifest_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let build_script = if dir.is_empty() {
        "build.rs".to_owned()
    } else {
        format!("{dir}/build.rs")
    };
    (path == build_script) == (dependency_kind == "build")
}

/// `true` when `path` lies under the manifest's directory.
fn in_package_dir(manifest_path: &str, path: &str) -> bool {
    let dir = manifest_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    dir.is_empty()
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn site_order(a: &CodeSite<'_>, b: &CodeSite<'_>) -> std::cmp::Ordering {
    (a.repo_relative_path, a.line, a.site_kind, a.record_id).cmp(&(
        b.repo_relative_path,
        b.line,
        b.site_kind,
        b.record_id,
    ))
}

fn as_refs(path: &[String]) -> Vec<&str> {
    path.iter().map(String::as_str).collect()
}

/// Classifies one finding's exposure from the crate's references in scope.
pub(super) fn classify<'a>(
    refs: &CrateReferences<'a>,
    owners: &SiteOwners<'_>,
    manifest_path: &str,
    dependency_kind: &str,
    functions: &[Vec<String>],
) -> (Exposure, Vec<CodeSite<'a>>, usize) {
    let owned = |site: &CodeSite<'_>| {
        owners.owner(site) == Some(manifest_path)
            && kind_admits(dependency_kind, manifest_path, site.repo_relative_path)
    };
    let imports: Vec<&(CodeSite<'a>, Vec<Vec<String>>)> = refs
        .imports
        .iter()
        .filter(|(site, _)| owned(site))
        .collect();
    let calls: Vec<&(CodeSite<'a>, Vec<String>)> =
        refs.calls.iter().filter(|(site, _)| owned(site)).collect();
    let total = imports.len() + calls.len();

    let called: Vec<CodeSite<'a>> = calls
        .iter()
        .filter(|(_, resolved)| {
            functions
                .iter()
                .any(|f| is_segment_prefix(&as_refs(f), &as_refs(resolved)))
        })
        .map(|(site, _)| site.clone())
        .collect();
    if !called.is_empty() {
        return (Exposure::AffectedFunctionCalled, called, total);
    }
    let imported: Vec<CodeSite<'a>> = imports
        .iter()
        .filter(|(_, paths)| {
            paths.iter().any(|path| {
                path.len() >= 2
                    && functions.iter().any(|f| {
                        is_segment_prefix(&as_refs(path), &as_refs(f))
                            || is_segment_prefix(&as_refs(f), &as_refs(path))
                    })
            })
        })
        .map(|(site, _)| site.clone())
        .collect();
    if !imported.is_empty() {
        return (Exposure::AffectedPathImported, imported, total);
    }
    if total == 0 {
        return (Exposure::NoReferenceSeen, Vec::new(), 0);
    }
    let mut sample: Vec<CodeSite<'a>> = imports
        .iter()
        .map(|(site, _)| site.clone())
        .chain(calls.iter().map(|(site, _)| site.clone()))
        .collect();
    sample.sort_by(site_order);
    sample.truncate(CRATE_SITE_SAMPLE);
    (Exposure::CrateReferenced, sample, total)
}

/// Answers `eg query advisories`.
///
/// Every in-scope declaration whose locked version an advisory in `catalog`
/// affects, with its exposure lead. Deterministic: findings sort by (exposure, kind, crate, advisory id,
/// manifest, declaration id).
#[must_use]
pub fn advisory_exposure<'a>(
    records: &'a [GraphRecord],
    index: &'a RepositoryIndex,
    catalog: &'a AdvisoryCatalog,
    repo_scope: Option<&str>,
    name_filter: Option<&str>,
) -> AdvisoryReport<'a> {
    let declarations = live_declarations(records, index, repo_scope, name_filter);
    let owners = SiteOwners::build(records, &live_declarations(records, index, None, None));
    let crates: BTreeSet<&str> = declarations.iter().map(|d| d.name).collect();
    let mut diagnostics: Vec<AdvisoryDiagnostic<'a>> = Vec::new();
    let mut findings: Vec<AdvisoryFinding<'a>> = Vec::new();
    let mut reference_cache: BTreeMap<(String, Option<&'a str>), CrateReferences<'a>> =
        BTreeMap::new();

    for decl in &declarations {
        let advisories = catalog.for_crate(decl.name);
        if advisories.is_empty() {
            continue;
        }
        let version = decl
            .resolved_version
            .filter(|_| decl.resolution == "locked")
            .and_then(|v| Version::parse(v).ok().map(|parsed| (v, parsed)));
        let Some((resolved_version, version)) = version else {
            diagnostics.push(AdvisoryDiagnostic {
                code: "version_unknown",
                detail: Some(format!("{} ({})", decl.name, decl.resolution)),
                record_id: Some(decl.record_id),
            });
            continue;
        };
        let package_ident = decl.name.replace('-', "_");
        let alias = decl.declared_as.map(|alias| alias.replace('-', "_"));
        for advisory in advisories.iter().filter(|a| a.affects(&version)) {
            let affected_functions = advisory.affected_functions(&version);
            // An advisory path is rooted at the dependency's LIBRARY crate
            // name, which a `[lib] name` override can make differ from the
            // package name (`engine-core` → `engine`). The root is taken as
            // the advisory states it; a `package = "…"` rename replaces it
            // with the alias the code writes.
            let functions: Vec<Vec<String>> = affected_functions
                .iter()
                .filter_map(|path| {
                    let mut segments = path.split("::").map(str::to_owned);
                    let root = segments.next()?;
                    let code_root = alias.clone().unwrap_or(root);
                    Some(std::iter::once(code_root).chain(segments).collect())
                })
                .collect();
            // Crate-level references: the alias when renamed, else the
            // package ident plus every library root the advisory names.
            let mut idents: BTreeSet<String> = BTreeSet::new();
            idents.insert(alias.clone().unwrap_or_else(|| package_ident.clone()));
            idents.extend(functions.iter().filter_map(|f| f.first().cloned()));
            let mut refs = CrateReferences {
                imports: Vec::new(),
                calls: Vec::new(),
            };
            for ident in &idents {
                let cached = reference_cache
                    .entry((ident.clone(), decl.repository))
                    .or_insert_with(|| crate_references(records, index, ident, decl.repository));
                refs.imports.extend(cached.imports.iter().cloned());
                refs.calls.extend(cached.calls.iter().cloned());
            }
            let refs = &refs;
            let (exposure, sites, crate_reference_count) = classify(
                refs,
                &owners,
                decl.manifest_path,
                decl.dependency_kind,
                &functions,
            );
            findings.push(AdvisoryFinding {
                advisory,
                declaration: *decl,
                resolved_version,
                affected_functions,
                exposure,
                sites,
                crate_reference_count,
            });
        }
    }

    findings.sort_by(|a, b| {
        (
            a.exposure,
            a.advisory.kind,
            a.declaration.name,
            a.advisory.id.as_str(),
            a.declaration.manifest_path,
            a.declaration.record_id,
        )
            .cmp(&(
                b.exposure,
                b.advisory.kind,
                b.declaration.name,
                b.advisory.id.as_str(),
                b.declaration.manifest_path,
                b.declaration.record_id,
            ))
    });

    if declarations.is_empty() {
        diagnostics.insert(
            0,
            AdvisoryDiagnostic {
                code: if name_filter.is_some() {
                    "no_match_for_name"
                } else {
                    "empty_dependency_surface"
                },
                detail: name_filter.map(str::to_owned),
                record_id: None,
            },
        );
    } else if findings.is_empty() {
        diagnostics.insert(
            0,
            AdvisoryDiagnostic {
                code: "no_affected_dependencies",
                detail: None,
                record_id: None,
            },
        );
    }
    for skipped in catalog.skipped() {
        diagnostics.push(AdvisoryDiagnostic {
            code: "skipped_advisory",
            detail: Some(format!("{}: {}", skipped.path, skipped.reason.code())),
            record_id: None,
        });
    }

    let advisories_read = crates.iter().map(|c| catalog.for_crate(c).len()).sum();
    AdvisoryReport {
        findings,
        declarations_checked: declarations.len(),
        crates_checked: crates.len(),
        advisories_read,
        withdrawn_ignored: catalog.withdrawn(),
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZSTD: &str = r#"```toml
[advisory]
id = "RUSTSEC-2026-0391"
package = "zstd"
date = "2026-10-16"
aliases = ["CVE-2026-1", "bad alias with spaces"]

[affected.functions]
"zstd::stream::raw::Decoder::with_context" = [">= 0.13.2, < 0.13.4"]
"zstd::stream::raw::Encoder::new" = []

[versions]
patched = [">= 0.13.4"]
unaffected = ["< 0.4.22"]
```

# Context reuse leaks memory

Body.
"#;

    #[test]
    fn parses_front_matter_and_matches_ranges() {
        let advisory = parse_advisory(ZSTD).expect("parses");
        assert_eq!(advisory.id, "RUSTSEC-2026-0391");
        assert_eq!(advisory.kind, AdvisoryKind::Vulnerability);
        assert_eq!(
            advisory.title.as_deref(),
            Some("Context reuse leaks memory")
        );
        assert_eq!(advisory.aliases, ["CVE-2026-1"]);
        let v = |s: &str| Version::parse(s).expect("version");
        assert!(advisory.affects(&v("0.13.3")));
        assert!(!advisory.affects(&v("0.13.4")), "patched");
        assert!(!advisory.affects(&v("0.4.0")), "unaffected");
        assert_eq!(
            advisory.affected_functions(&v("0.13.3")),
            [
                "zstd::stream::raw::Decoder::with_context",
                "zstd::stream::raw::Encoder::new"
            ]
        );
        // A function's own range narrows it.
        assert_eq!(
            advisory.affected_functions(&v("0.12.0")),
            ["zstd::stream::raw::Encoder::new"]
        );
        assert_eq!(advisory.patched(), [">=0.13.4"]);
    }

    #[test]
    fn rejects_malformed_advisories_with_stable_codes() {
        assert_eq!(
            parse_advisory("no front matter").unwrap_err(),
            AdvisoryParseError::MissingFrontMatter
        );
        assert_eq!(
            parse_advisory("```toml\n[advisory\n```").unwrap_err(),
            AdvisoryParseError::InvalidToml
        );
        assert_eq!(
            parse_advisory("```toml\n[advisory]\nid = \"X-1\"\n```").unwrap_err(),
            AdvisoryParseError::MissingField
        );
        assert_eq!(
            parse_advisory("```toml\n[advisory]\nid = \"X 1\"\npackage = \"a\"\n```").unwrap_err(),
            AdvisoryParseError::InvalidField
        );
        assert_eq!(
            parse_advisory(
                "```toml\n[advisory]\nid = \"X-1\"\npackage = \"a\"\n[versions]\npatched = [\"not a req\"]\n```"
            )
            .unwrap_err(),
            AdvisoryParseError::InvalidField
        );
        assert_eq!(
            parse_advisory("```toml\n[advisory]\nid = \"X-1\"\npackage = \"../etc\"\n```")
                .unwrap_err(),
            AdvisoryParseError::InvalidField
        );
    }

    #[test]
    fn no_ranges_means_every_version_is_affected() {
        let advisory = parse_advisory(
            "```toml\n[advisory]\nid = \"X-1\"\npackage = \"a\"\ninformational = \"unmaintained\"\n[versions]\npatched = []\n```",
        )
        .expect("parses");
        assert_eq!(advisory.kind, AdvisoryKind::Unmaintained);
        assert!(advisory.affects(&Version::new(9, 9, 9)));
    }

    fn advisory_with_versions(versions: &str) -> Advisory {
        parse_advisory(&format!(
            "```toml\n[advisory]\nid = \"X-1\"\npackage = \"a\"\n[versions]\n{versions}\n```"
        ))
        .expect("parses")
    }

    #[test]
    fn prereleases_follow_rustsec_precedence_not_cargo_selection() {
        let v = |s: &str| Version::parse(s).expect("version");
        // Cargo's `VersionReq` never matches a prerelease against a release
        // requirement; RustSec orders it by precedence, so it is patched.
        let patched = advisory_with_versions("patched = [\">= 1.0.0\"]");
        assert!(
            !VersionReq::parse(">= 1.0.0")
                .unwrap()
                .matches(&v("2.0.0-beta.1"))
        );
        assert!(!patched.affects(&v("2.0.0-beta.1")));
        assert!(
            patched.affects(&v("1.0.0-rc.1")),
            "below 1.0.0 in precedence"
        );
        // `^` stops below the next major's lowest prerelease.
        let caret = advisory_with_versions("patched = [\"^1.2.0\"]");
        assert!(!caret.affects(&v("1.9.0")));
        assert!(caret.affects(&v("2.0.0-alpha")));
        let tilde = advisory_with_versions("patched = [\"~1.2\"]");
        assert!(tilde.affects(&v("1.3.0-alpha")));
        // An exclusive upper bound keeps its own prereleases.
        let below = advisory_with_versions("unaffected = [\"< 1.3.0\"]");
        assert!(!below.affects(&v("1.3.0-beta")));
        assert!(below.affects(&v("1.3.0")));
        let exact = advisory_with_versions("patched = [\"=1.2.3\"]");
        assert!(
            !exact.affects(&v("1.2.3+build.5")),
            "build metadata is ignored"
        );
        // Shapes RustSec rejects are rejected, never guessed.
        for bad in ["\"1.*\"", "\">= 1.0, >= 2.0\"", "\"^1.0, < 1.5\""] {
            assert_eq!(
                parse_advisory(&format!(
                    "```toml\n[advisory]\nid = \"X-1\"\npackage = \"a\"\n[versions]\npatched = [{bad}]\n```"
                ))
                .unwrap_err(),
                AdvisoryParseError::InvalidField,
                "{bad}"
            );
        }
    }

    #[test]
    fn generic_function_paths_normalize_and_bad_paths_keep_the_advisory() {
        let advisory = parse_advisory(
            "```toml\n[advisory]\nid = \"X-1\"\npackage = \"a\"\n[affected.functions]\n\"a::Bar<Baz<u8>>::quux\" = [\">= 1.0.0\"]\n\"a::Bar<T>::quux\" = []\n\"a::bad path\" = []\n\"a::Open<\" = []\n```",
        )
        .expect("an unclassifiable path never drops the advisory");
        let v = Version::new(0, 5, 0);
        assert_eq!(
            advisory.affected_functions(&v),
            ["a::Bar::quux"],
            "instantiations merge; an empty range list absorbs the other"
        );
        assert_eq!(advisory.unclassified_functions, 2);
        assert!(advisory.affects(&v));
    }

    #[test]
    fn expands_import_groups_globs_and_renames() {
        assert_eq!(
            import_paths("zstd::stream::raw::{Decoder, Encoder as E}"),
            [
                vec!["zstd", "stream", "raw", "Decoder"],
                vec!["zstd", "stream", "raw", "Encoder"]
            ]
        );
        assert_eq!(
            import_paths("pub use zstd::stream::*;"),
            [vec!["zstd", "stream"]]
        );
        assert_eq!(import_paths("zstd as z"), [vec!["zstd"]]);
        assert_eq!(
            import_paths("a::{b::{C, D}, E}"),
            [vec!["a"]],
            "nested groups reduce to the outer prefix"
        );
    }

    #[test]
    fn build_scripts_use_only_build_dependencies() {
        assert!(kind_admits("build", "Cargo.toml", "build.rs"));
        assert!(!kind_admits("normal", "Cargo.toml", "build.rs"));
        assert!(!kind_admits("dev", "Cargo.toml", "build.rs"));
        assert!(!kind_admits("build", "Cargo.toml", "src/lib.rs"));
        assert!(kind_admits("normal", "Cargo.toml", "src/lib.rs"));
        assert!(kind_admits("dev", "Cargo.toml", "tests/it.rs"));
        assert!(kind_admits(
            "build",
            "crates/a/Cargo.toml",
            "crates/a/build.rs"
        ));
        assert!(!kind_admits(
            "normal",
            "crates/a/Cargo.toml",
            "crates/a/build.rs"
        ));
        assert!(
            kind_admits("normal", "crates/a/Cargo.toml", "crates/a/src/build.rs"),
            "only the build script beside the manifest is special"
        );
    }

    #[test]
    fn package_directory_scoping_respects_segment_boundaries() {
        assert!(in_package_dir("Cargo.toml", "src/lib.rs"));
        assert!(in_package_dir("crates/a/Cargo.toml", "crates/a/src/lib.rs"));
        assert!(!in_package_dir(
            "crates/a/Cargo.toml",
            "crates/ab/src/lib.rs"
        ));
        assert!(!in_package_dir("crates/a/Cargo.toml", "src/lib.rs"));
    }

    #[test]
    fn catalog_skips_mismatched_and_counts_withdrawn() {
        let mut catalog = AdvisoryCatalog::new();
        catalog.add_file("other", "crates/other/RUSTSEC-2026-0391.md", ZSTD);
        let withdrawn = ZSTD.replace("date = ", "withdrawn = \"2026-11-01\"\ndate = ");
        catalog.add_file("zstd", "crates/zstd/W.md", &withdrawn);
        catalog.add_file("zstd", "crates/zstd/RUSTSEC-2026-0391.md", ZSTD);
        assert_eq!(catalog.read(), 1);
        assert_eq!(catalog.withdrawn(), 1);
        assert_eq!(catalog.for_crate("zstd").len(), 1);
        assert_eq!(
            catalog.skipped(),
            [SkippedAdvisory {
                path: "crates/other/RUSTSEC-2026-0391.md".to_owned(),
                reason: AdvisoryParseError::PackageMismatch,
            }]
        );
    }
}
