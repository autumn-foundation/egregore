//! `eg query advisory-paths` — which **transitive** locked packages carry a
//! known advisory, which direct dependency drags each one in, and whether the
//! code touches that direct dependency.
//!
//! # SPEC
//!
//! `eg query advisories` (#635) answers for directly-declared dependencies
//! only, because transitive packages are not graph facts. Most advisories in
//! a real lock sit on transitive packages (`rustls-webpki` behind `ureq`), and
//! triaging them by hand means walking `Cargo.lock` from the vulnerable
//! package back to a dependency the code actually names. This lane joins:
//!
//! 1. **The lock graph.** A `Cargo.lock` the caller names with `--lockfile`,
//!    parsed with `toml_edit` into packages and `dependencies` edges. Nothing
//!    runs `cargo`, nothing is fetched.
//! 2. **Advisories.** The same local `RustSec` checkout and matching rules as
//!    `query advisories` ([`AdvisoryCatalog`]).
//! 3. **Code references to the head.** The graph's live dependency
//!    declarations and the import and call sites behind them, classified the
//!    way `query advisories` classifies a direct dependency.
//!
//! Definitions:
//!
//! - A **root** is a lock package with no `source` (a workspace member or an
//!   in-tree path package).
//! - A **head** is a non-root package some root depends on directly.
//! - A package is **transitive** iff it is neither a root nor a head. Heads
//!   carrying an advisory are `query advisories`' rows, never this lane's.
//!
//! For every transitive package an advisory affects, and every (root, head)
//! pair from which it is reachable without passing through a root, the row
//! carries the **shortest chain** `head → … → package`. Ties break on the
//! lexicographically smallest chain of (name, version) keys, so the chain is
//! a function of the lock graph alone, never of file order.
//!
//! Exposure is ranked, strongest first:
//!
//! | Exposure | Meaning |
//! | --- | --- |
//! | `via_referenced_dependency` | some head is imported or called by its root's code |
//! | `via_unreferenced_dependency` | every head is declared in the graph, none is named by code |
//! | `via_undeclared_dependency` | no head has a matching graph declaration (stale graph or another workspace) |
//!
//! ## Invariants (pinned by the unit tests below)
//!
//! - I1: every chain starts at a head of its root, ends at the affected
//!   package, and each consecutive pair is a lock edge.
//! - I2: no chain is longer than the BFS distance from its head.
//! - I3: a head or root package never gets a row.
//! - I4: the report is identical for any permutation of the lock's packages
//!   and dependency lists.
//!
//! ## Honest limits
//!
//! A lockfile lists every target's and every feature's packages and does not
//! record dependency kinds, so a chain is a lead that the package *can* be
//! built, never proof it is compiled for your target or reachable at run
//! time. The code side only says whether the head is named, never whether
//! the vulnerable function is reached through it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use semver::Version;

use super::RepositoryIndex;
use super::advisories::{
    Advisory, AdvisoryCatalog, AdvisoryDiagnostic, CodeSite, CrateReferences, DeclarationRef,
    Exposure, SiteOwners, classify, crate_references, live_declarations,
};
use crate::ir::GraphRecord;

/// Standing disclaimer on every `query advisory-paths` response.
pub const ADVISORY_PATHS_DISCLAIMER: &str = "Walks a local Cargo.lock from each transitive package a local RustSec advisory database flags back to the direct dependencies that pull it in, and says whether the code names those dependencies. A lockfile lists every target's and feature's packages, so a chain is a lead that the package can be built, never proof that it is compiled for your target or that the vulnerable code is reached.";

/// One `[[package]]` of a `Cargo.lock`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LockPackage {
    /// Package name.
    pub name: String,
    /// Locked version, as written.
    pub version: String,
    /// `source` (registry or git URL); `None` for workspace and path packages.
    pub source: Option<String>,
}

impl LockPackage {
    /// `true` for a workspace member or in-tree path package.
    #[must_use]
    pub const fn is_root(&self) -> bool {
        self.source.is_none()
    }

    /// `true` when a dependency entry's `source` names this package's source.
    /// Cargo writes a git entry without the `#<commit>` the package carries.
    fn has_entry_source(&self, entry: &str) -> bool {
        self.source
            .as_deref()
            .is_some_and(|s| s == entry || s.split_once('#').is_some_and(|(url, _)| url == entry))
    }
}

/// A parsed `Cargo.lock`: packages sorted by (name, version, source) and
/// resolved, sorted, de-duplicated dependency edges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockGraph {
    packages: Vec<LockPackage>,
    edges: Vec<Vec<usize>>,
    unresolved: Vec<String>,
}

/// Splits a lock `dependencies` entry (`name`, `name version` or
/// `name version (source)`) into its parts.
fn split_dependency_entry(entry: &str) -> (&str, Option<&str>, Option<&str>) {
    let (head, source) = match entry.split_once(" (") {
        Some((head, rest)) => (head, rest.strip_suffix(')')),
        None => (entry, None),
    };
    let mut parts = head.split_whitespace();
    let name = parts.next().unwrap_or("");
    (name, parts.next(), source)
}

impl LockGraph {
    /// Parses a `Cargo.lock` body. `None` when the text is not TOML or holds
    /// no `[[package]]` array of tables; a package without a string `name`
    /// and `version` is skipped.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
        let tables = doc.get("package")?.as_array_of_tables()?;
        let mut raw: Vec<(LockPackage, Vec<String>)> = Vec::new();
        for table in tables {
            let (Some(name), Some(version)) = (
                table.get("name").and_then(|v| v.as_str()),
                table.get("version").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            let dependencies = table
                .get("dependencies")
                .and_then(|v| v.as_array())
                .map(|array| {
                    array
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            raw.push((
                LockPackage {
                    name: name.to_owned(),
                    version: version.to_owned(),
                    source: table
                        .get("source")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                },
                dependencies,
            ));
        }
        raw.sort();
        raw.dedup_by(|a, b| a.0 == b.0);
        let packages: Vec<LockPackage> = raw.iter().map(|(p, _)| p.clone()).collect();
        let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (i, package) in packages.iter().enumerate() {
            by_name.entry(package.name.as_str()).or_default().push(i);
        }
        let mut unresolved: BTreeSet<String> = BTreeSet::new();
        let mut edges: Vec<Vec<usize>> = Vec::with_capacity(packages.len());
        for (package, dependencies) in &raw {
            let mut targets: Vec<usize> = Vec::new();
            for entry in dependencies {
                let (name, version, source) = split_dependency_entry(entry);
                let mut candidates: Vec<usize> = by_name
                    .get(name)
                    .map(|c| {
                        c.iter()
                            .copied()
                            .filter(|&i| version.is_none_or(|v| packages[i].version == v))
                            .filter(|&i| source.is_none_or(|s| packages[i].has_entry_source(s)))
                            .collect()
                    })
                    .unwrap_or_default();
                // Cargo omits the source of a same-version twin only for a path package.
                if candidates.len() > 1 && version.is_some() && source.is_none() {
                    candidates.retain(|&i| packages[i].is_root());
                }
                if let [only] = candidates.as_slice() {
                    targets.push(*only);
                } else {
                    unresolved.insert(format!("{} {} -> {entry}", package.name, package.version));
                }
            }
            targets.sort_unstable();
            targets.dedup();
            edges.push(targets);
        }
        Some(Self {
            packages,
            edges,
            unresolved: unresolved.into_iter().collect(),
        })
    }

    /// Every package, sorted by (name, version, source).
    #[must_use]
    pub fn packages(&self) -> &[LockPackage] {
        &self.packages
    }

    /// Dependency entries that named no single package (`<pkg> <ver> -> <entry>`).
    #[must_use]
    pub fn unresolved(&self) -> &[String] {
        &self.unresolved
    }

    fn roots(&self) -> Vec<usize> {
        (0..self.packages.len())
            .filter(|&i| self.packages[i].is_root())
            .collect()
    }

    /// Indices of transitive packages: neither a root nor a head.
    #[must_use]
    pub fn transitive(&self) -> Vec<usize> {
        let heads: BTreeSet<usize> = self
            .roots()
            .into_iter()
            .flat_map(|r| self.edges[r].iter().copied())
            .collect();
        (0..self.packages.len())
            .filter(|i| !self.packages[*i].is_root() && !heads.contains(i))
            .collect()
    }

    /// Shortest chains `head → … → target` from `head`, never entering a
    /// root. BFS visits successors in sorted index order (= sorted
    /// (name, version, source)), so the first parent found yields the
    /// lexicographically smallest shortest chain.
    fn chains_from(&self, head: usize) -> BTreeMap<usize, Vec<usize>> {
        let mut parent: BTreeMap<usize, Option<usize>> = BTreeMap::new();
        parent.insert(head, None);
        let mut queue = VecDeque::from([head]);
        while let Some(node) = queue.pop_front() {
            for &next in &self.edges[node] {
                if self.packages[next].is_root() || parent.contains_key(&next) {
                    continue;
                }
                parent.insert(next, Some(node));
                queue.push_back(next);
            }
        }
        parent
            .keys()
            .map(|&target| {
                let mut chain = vec![target];
                let mut cursor = target;
                while let Some(Some(up)) = parent.get(&cursor) {
                    chain.push(*up);
                    cursor = *up;
                }
                chain.reverse();
                (target, chain)
            })
            .collect()
    }
}

/// Ranked exposure of a transitive finding (strongest first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathExposure {
    /// Some head is imported or called by its root's code.
    ViaReferencedDependency,
    /// Every head is declared in the graph; none is named by code.
    ViaUnreferencedDependency,
    /// No head has a matching graph declaration.
    ViaUndeclaredDependency,
}

impl PathExposure {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ViaReferencedDependency => "via_referenced_dependency",
            Self::ViaUnreferencedDependency => "via_unreferenced_dependency",
            Self::ViaUndeclaredDependency => "via_undeclared_dependency",
        }
    }

    /// Every variant, strongest first.
    pub const ALL: [Self; 3] = [
        Self::ViaReferencedDependency,
        Self::ViaUnreferencedDependency,
        Self::ViaUndeclaredDependency,
    ];
}

/// One way a transitive package is pulled in: root → head → … → package.
#[derive(Debug, Clone)]
pub struct PathHead<'a> {
    /// The root (workspace or path package) that depends on the head.
    pub root: &'a LockPackage,
    /// Shortest chain from the head (first) to the affected package (last).
    pub chain: Vec<&'a LockPackage>,
    /// The graph declaration of the head by the root, when one matches.
    pub declaration: Option<DeclarationRef<'a>>,
    /// `crate_referenced` or `no_reference_seen` for a declared head;
    /// `None` when undeclared.
    pub head_exposure: Option<Exposure>,
    /// Up to five code sites naming the head.
    pub sites: Vec<CodeSite<'a>>,
    /// Every code site naming the head.
    pub crate_reference_count: usize,
}

/// One affected (transitive package, advisory) pair.
#[derive(Debug, Clone)]
pub struct TransitiveFinding<'a> {
    /// The advisory.
    pub advisory: &'a Advisory,
    /// The affected lock package.
    pub package: &'a LockPackage,
    /// Affected functions applicable at the locked version.
    pub affected_functions: Vec<&'a str>,
    /// Strongest exposure over the heads.
    pub exposure: PathExposure,
    /// Every (root, head) the package is reachable from, sorted.
    pub heads: Vec<PathHead<'a>>,
}

/// The full `query advisory-paths` answer.
#[derive(Debug, Clone)]
pub struct AdvisoryPathReport<'a> {
    /// Findings, strongest exposure first.
    pub findings: Vec<TransitiveFinding<'a>>,
    /// Packages in the lockfile.
    pub lock_packages: usize,
    /// Root packages (no `source`).
    pub roots: usize,
    /// Transitive packages checked (after `--name`).
    pub transitive_checked: usize,
    /// Advisories in force read for those packages.
    pub advisories_read: usize,
    /// Withdrawn advisories ignored.
    pub withdrawn_ignored: usize,
    /// Diagnostics, in a stable order.
    pub diagnostics: Vec<AdvisoryDiagnostic<'a>>,
}

/// Names of the transitive packages, for reading the advisory catalog.
#[must_use]
pub fn transitive_package_names(lock: &LockGraph) -> BTreeSet<&str> {
    lock.transitive()
        .into_iter()
        .map(|i| lock.packages[i].name.as_str())
        .collect()
}

fn package_key(p: &LockPackage) -> (&str, &str, &str) {
    (&p.name, &p.version, p.source.as_deref().unwrap_or(""))
}

/// Answers `eg query advisory-paths`. Deterministic: findings sort by
/// (exposure, advisory kind, package, version, advisory id); heads by
/// (root, chain).
#[must_use]
pub fn advisory_paths<'a>(
    records: &'a [GraphRecord],
    index: &'a RepositoryIndex,
    lock: &'a LockGraph,
    catalog: &'a AdvisoryCatalog,
    repo_scope: Option<&str>,
    name_filter: Option<&str>,
) -> AdvisoryPathReport<'a> {
    let declarations = live_declarations(records, index, repo_scope, None);
    let owners = SiteOwners::build(records, &live_declarations(records, index, None, None));
    let mut diagnostics: Vec<AdvisoryDiagnostic<'a>> = Vec::new();

    let roots = lock.roots();
    let root_names: BTreeSet<&str> = roots
        .iter()
        .map(|&r| lock.packages[r].name.as_str())
        .collect();
    let transitive: Vec<usize> = lock
        .transitive()
        .into_iter()
        .filter(|&i| name_filter.is_none_or(|n| lock.packages[i].name == n))
        .collect();

    // Affected (package, advisory) pairs, before any walking.
    let mut affected: Vec<(usize, &'a Advisory, Vec<&'a str>)> = Vec::new();
    let mut advisories_read = 0;
    let mut names_read: BTreeSet<&str> = BTreeSet::new();
    for &i in &transitive {
        let package = &lock.packages[i];
        let advisories = catalog.for_crate(&package.name);
        if names_read.insert(package.name.as_str()) {
            advisories_read += advisories.len();
        }
        if advisories.is_empty() {
            continue;
        }
        let Ok(version) = Version::parse(&package.version) else {
            diagnostics.push(AdvisoryDiagnostic {
                code: "version_unknown",
                detail: Some(format!("{} {}", package.name, package.version)),
                record_id: None,
            });
            continue;
        };
        for advisory in advisories.iter().filter(|a| a.affects(&version)) {
            affected.push((i, advisory, advisory.affected_functions(&version)));
        }
    }

    // Heads per root, with their declarations and exposure, computed once.
    let mut reference_cache: BTreeMap<(String, Option<&'a str>), CrateReferences<'a>> =
        BTreeMap::new();
    let mut head_facts: BTreeMap<(usize, usize), Vec<HeadEntry<'a>>> = BTreeMap::new();
    let mut chains: BTreeMap<usize, BTreeMap<usize, Vec<usize>>> = BTreeMap::new();
    if !affected.is_empty() {
        for &root in &roots {
            for &head in &lock.edges[root] {
                if lock.packages[head].is_root() {
                    continue;
                }
                chains.entry(head).or_insert_with(|| lock.chains_from(head));
                // Versions of the same-named heads of this root: a
                // declaration locked to one of the others belongs there.
                let sibling_versions: BTreeSet<&str> = lock.edges[root]
                    .iter()
                    .map(|&other| &lock.packages[other])
                    .filter(|other| other.name == lock.packages[head].name)
                    .map(|other| other.version.as_str())
                    .collect();
                let facts = head_declarations(
                    records,
                    index,
                    &owners,
                    &declarations,
                    &mut reference_cache,
                    &mut diagnostics,
                    &lock.packages[root],
                    &lock.packages[head],
                    &sibling_versions,
                );
                head_facts.insert((root, head), facts);
            }
        }
    }

    let mut findings: Vec<TransitiveFinding<'a>> = Vec::new();
    for (target, advisory, affected_functions) in affected {
        let mut heads: Vec<PathHead<'a>> = Vec::new();
        for (&(root, head), facts) in &head_facts {
            let Some(chain) = chains.get(&head).and_then(|c| c.get(&target)) else {
                continue;
            };
            let chain: Vec<&'a LockPackage> = chain.iter().map(|&i| &lock.packages[i]).collect();
            for (declaration, fact) in facts {
                heads.push(PathHead {
                    root: &lock.packages[root],
                    chain: chain.clone(),
                    declaration: *declaration,
                    head_exposure: fact.exposure,
                    sites: fact.sites.clone(),
                    crate_reference_count: fact.count,
                });
            }
        }
        if heads.is_empty() {
            // No root reaches the package without passing through another
            // root, whose own heads then carry it; an orphan lock entry
            // (no dependent at all) has no chain to report.
            continue;
        }
        heads.sort_by(|a, b| head_order(a).cmp(&head_order(b)));
        let exposure = heads
            .iter()
            .map(|h| match h.head_exposure {
                Some(Exposure::NoReferenceSeen) => PathExposure::ViaUnreferencedDependency,
                Some(_) => PathExposure::ViaReferencedDependency,
                None => PathExposure::ViaUndeclaredDependency,
            })
            .min()
            .unwrap_or(PathExposure::ViaUndeclaredDependency);
        findings.push(TransitiveFinding {
            advisory,
            package: &lock.packages[target],
            affected_functions,
            exposure,
            heads,
        });
    }
    findings.sort_by(|a, b| {
        (
            a.exposure,
            a.advisory.kind,
            package_key(a.package),
            a.advisory.id.as_str(),
        )
            .cmp(&(
                b.exposure,
                b.advisory.kind,
                package_key(b.package),
                b.advisory.id.as_str(),
            ))
    });

    let declaring: BTreeSet<&str> = declarations.iter().map(|d| d.declaring_package).collect();
    let mut leading: Vec<AdvisoryDiagnostic<'a>> = Vec::new();
    if roots.is_empty() {
        leading.push(diag("no_lockfile_roots", None));
    } else if !root_names.iter().any(|r| declaring.contains(r)) {
        leading.push(diag(
            "lockfile_roots_not_in_graph",
            Some(root_names.iter().copied().collect::<Vec<_>>().join(", ")),
        ));
    }
    if let Some(name) = name_filter.filter(|_| transitive.is_empty()) {
        leading.push(diag("no_match_for_name", Some(name.to_owned())));
    } else if findings.is_empty() {
        leading.push(diag("no_affected_transitive_packages", None));
    }
    leading.append(&mut diagnostics);
    for entry in lock.unresolved() {
        leading.push(diag("unresolved_lock_dependency", Some(entry.clone())));
    }
    for skipped in catalog.skipped() {
        leading.push(diag(
            "skipped_advisory",
            Some(format!("{}: {}", skipped.path, skipped.reason.code())),
        ));
    }

    AdvisoryPathReport {
        findings,
        lock_packages: lock.packages.len(),
        roots: roots.len(),
        transitive_checked: transitive.len(),
        advisories_read,
        withdrawn_ignored: catalog.withdrawn(),
        diagnostics: leading,
    }
}

const fn diag<'a>(code: &'static str, detail: Option<String>) -> AdvisoryDiagnostic<'a> {
    AdvisoryDiagnostic {
        code,
        detail,
        record_id: None,
    }
}

fn head_order<'a>(h: &PathHead<'a>) -> (Vec<(&'a str, &'a str, &'a str)>, &'a str) {
    let mut key = vec![package_key(h.root)];
    key.extend(h.chain.iter().map(|p| package_key(p)));
    (key, h.declaration.map_or("", |d| d.record_id))
}

/// One declaration of a head (or `None`) with its code facts.
type HeadEntry<'a> = (Option<DeclarationRef<'a>>, HeadFacts<'a>);

#[derive(Debug, Clone)]
struct HeadFacts<'a> {
    exposure: Option<Exposure>,
    sites: Vec<CodeSite<'a>>,
    count: usize,
}

/// The graph declarations of `head` by `root` (a `normal` and a `dev`
/// declaration of one crate are two entries), each with whether the root's
/// code names the head. One `None` entry when nothing matches.
#[allow(clippy::too_many_arguments)]
fn head_declarations<'a>(
    records: &'a [GraphRecord],
    index: &'a RepositoryIndex,
    owners: &SiteOwners<'_>,
    declarations: &[DeclarationRef<'a>],
    cache: &mut BTreeMap<(String, Option<&'a str>), CrateReferences<'a>>,
    diagnostics: &mut Vec<AdvisoryDiagnostic<'a>>,
    root: &LockPackage,
    head: &LockPackage,
    sibling_versions: &BTreeSet<&str>,
) -> Vec<HeadEntry<'a>> {
    let mut out = Vec::new();
    for decl in declarations
        .iter()
        .filter(|d| (d.declaring_package, d.name) == (root.name.as_str(), head.name.as_str()))
    {
        let graph_version = decl
            .resolved_version
            .filter(|_| decl.resolution == "locked");
        // A declaration locked to another same-named head of this root
        // belongs to that head (aliases of two versions of one crate).
        if let Some(version) = graph_version
            && version != head.version
            && sibling_versions.contains(version)
        {
            continue;
        }
        // Drift is reported once per declaration: at its root's first
        // same-named head.
        if let Some(graph_version) = graph_version
            && graph_version != head.version
            && sibling_versions.first() == Some(&head.version.as_str())
        {
            diagnostics.push(AdvisoryDiagnostic {
                code: "lockfile_version_drift",
                detail: Some(format!(
                    "{}: graph {graph_version}, lockfile {}",
                    head.name, head.version
                )),
                record_id: Some(decl.record_id),
            });
        }
        let ident = decl.declared_as.unwrap_or(decl.name).replace('-', "_");
        let refs = cache
            .entry((ident.clone(), decl.repository))
            .or_insert_with(|| crate_references(records, index, &ident, decl.repository));
        let (exposure, sites, count) =
            classify(refs, owners, decl.manifest_path, decl.dependency_kind, &[]);
        out.push((
            Some(*decl),
            HeadFacts {
                exposure: Some(exposure),
                sites,
                count,
            },
        ));
    }
    if out.is_empty() {
        out.push((
            None,
            HeadFacts {
                exposure: None,
                sites: Vec::new(),
                count: 0,
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn lock_text(packages: &[(&str, &str, bool, &[&str])]) -> String {
        let mut text = String::from("version = 3\n");
        for (name, version, registry, deps) in packages {
            let _ = write!(
                text,
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"
            );
            if *registry {
                text.push_str(
                    "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                );
            }
            if !deps.is_empty() {
                let list: Vec<String> = deps.iter().map(|d| format!("\"{d}\"")).collect();
                let _ = writeln!(text, "dependencies = [{}]", list.join(", "));
            }
        }
        text
    }

    fn sample() -> Vec<(&'static str, &'static str, bool, &'static [&'static str])> {
        vec![
            ("app", "0.1.0", false, &["ureq", "quiet", "inner"]),
            ("inner", "0.1.0", false, &["deep"]),
            (
                "ureq",
                "2.0.0",
                true,
                &["inner", "rustls", "vuln 2.0.0", "zeta"],
            ),
            ("quiet", "1.0.0", true, &["vuln 1.0.0"]),
            ("rustls", "0.23.0", true, &["webpki", "aaa"]),
            ("aaa", "1.0.0", true, &["webpki"]),
            ("zeta", "1.0.0", true, &["webpki"]),
            ("webpki", "0.103.0", true, &[]),
            ("vuln", "1.0.0", true, &[]),
            ("vuln", "2.0.0", true, &[]),
            ("deep", "1.0.0", true, &[]),
        ]
    }

    fn names(lock: &LockGraph, chain: &[usize]) -> Vec<String> {
        chain
            .iter()
            .map(|&i| {
                let p = &lock.packages[i];
                format!("{} {}", p.name, p.version)
            })
            .collect()
    }

    fn find(lock: &LockGraph, name: &str, version: &str) -> usize {
        lock.packages
            .iter()
            .position(|p| p.name == name && p.version == version)
            .expect("package")
    }

    #[test]
    fn dependency_entries_resolve_by_name_version_and_source() {
        assert_eq!(split_dependency_entry("a"), ("a", None, None));
        assert_eq!(
            split_dependency_entry("a 1.0.0"),
            ("a", Some("1.0.0"), None)
        );
        assert_eq!(
            split_dependency_entry("a 1.0.0 (registry+x)"),
            ("a", Some("1.0.0"), Some("registry+x"))
        );
        let lock = LockGraph::parse(&lock_text(&sample())).expect("parse");
        assert!(lock.unresolved().is_empty(), "{:?}", lock.unresolved());
        let quiet = find(&lock, "quiet", "1.0.0");
        assert_eq!(lock.edges[quiet], vec![find(&lock, "vuln", "1.0.0")]);
        // A bare name with two locked versions names no single package.
        let ambiguous = LockGraph::parse(&lock_text(&[
            ("app", "0.1.0", false, &["v"]),
            ("v", "1.0.0", true, &[]),
            ("v", "2.0.0", true, &[]),
        ]))
        .expect("parse");
        assert_eq!(ambiguous.unresolved(), ["app 0.1.0 -> v"]);
    }

    #[test]
    fn transitive_excludes_roots_and_heads() {
        // I3: `ureq`, `quiet` (heads of app) and `deep` (head of the path
        // package `inner`) never count as transitive.
        let lock = LockGraph::parse(&lock_text(&sample())).expect("parse");
        let transitive: Vec<String> = lock
            .transitive()
            .iter()
            .map(|&i| lock.packages[i].name.clone())
            .collect();
        assert_eq!(
            transitive,
            ["aaa", "rustls", "vuln", "vuln", "webpki", "zeta"]
        );
    }

    #[test]
    fn chains_are_shortest_valid_and_tie_break_lexicographically() {
        let lock = LockGraph::parse(&lock_text(&sample())).expect("parse");
        let ureq = find(&lock, "ureq", "2.0.0");
        let chains = lock.chains_from(ureq);
        // webpki is 2 hops via rustls or zeta; rustls < zeta wins.
        let webpki = find(&lock, "webpki", "0.103.0");
        assert_eq!(
            names(&lock, &chains[&webpki]),
            ["ureq 2.0.0", "rustls 0.23.0", "webpki 0.103.0"]
        );
        // I1/I2 for every reached target.
        for (target, chain) in &chains {
            assert_eq!(chain.first(), Some(&ureq));
            assert_eq!(chain.last(), Some(target));
            for pair in chain.windows(2) {
                assert!(lock.edges[pair[0]].contains(&pair[1]));
            }
        }
        assert!(!chains.contains_key(&find(&lock, "vuln", "1.0.0")));
        // A chain never passes through a root (`inner` is a path package).
        assert!(!chains.contains_key(&find(&lock, "inner", "0.1.0")));
        assert!(!chains.contains_key(&find(&lock, "deep", "1.0.0")));
    }

    #[test]
    fn parse_is_order_independent() {
        // I4: reversing packages and dependency lists changes nothing.
        let forward = sample();
        let reversed: Vec<(String, String, bool, Vec<String>)> = forward
            .iter()
            .rev()
            .map(|(n, v, r, d)| {
                (
                    (*n).to_owned(),
                    (*v).to_owned(),
                    *r,
                    d.iter().rev().map(|s| (*s).to_owned()).collect(),
                )
            })
            .collect();
        let reversed_refs: Vec<(&str, &str, bool, Vec<&str>)> = reversed
            .iter()
            .map(|(n, v, r, d)| {
                (
                    n.as_str(),
                    v.as_str(),
                    *r,
                    d.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        let reversed_slices: Vec<(&str, &str, bool, &[&str])> = reversed_refs
            .iter()
            .map(|(n, v, r, d)| (*n, *v, *r, d.as_slice()))
            .collect();
        assert_eq!(
            LockGraph::parse(&lock_text(&forward)),
            LockGraph::parse(&lock_text(&reversed_slices))
        );
    }

    #[test]
    fn malformed_lockfiles_are_rejected() {
        assert!(LockGraph::parse("not = [toml").is_none());
        assert!(LockGraph::parse("version = 3\n").is_none());
    }
}
