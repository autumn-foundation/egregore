use super::*;

// ---------------------------------------------------------------------------
// advisory-paths query: transitive lock packages x local RustSec DB x heads
// ---------------------------------------------------------------------------

/// Largest `Cargo.lock` the lane reads (this repository's is ~100 KiB).
const MAX_LOCKFILE_BYTES: u64 = 32 * 1024 * 1024;

/// Reads and parses `--lockfile`. Only a regular file under the size cap is
/// read; its host path is never echoed.
fn read_lock_graph(path: &Path) -> Result<query::LockGraph> {
    let unreadable =
        || anyhow::anyhow!("lockfile_unreadable: --lockfile is not a readable Cargo.lock");
    let meta = std::fs::metadata(path).map_err(|_| unreadable())?;
    if !meta.is_file() || meta.len() > MAX_LOCKFILE_BYTES {
        return Err(unreadable());
    }
    let text = std::fs::read_to_string(path).map_err(|_| unreadable())?;
    query::LockGraph::parse(&text).ok_or_else(|| {
        anyhow::anyhow!(
            "lockfile_unrecognized: --lockfile is not a Cargo.lock (no [[package]] tables)"
        )
    })
}

#[derive(serde::Serialize)]
struct LockPackageJson<'a> {
    name: &'a str,
    version: &'a str,
}

impl<'a> From<&'a query::LockPackage> for LockPackageJson<'a> {
    fn from(p: &'a query::LockPackage) -> Self {
        Self {
            name: &p.name,
            version: &p.version,
        }
    }
}

#[derive(serde::Serialize)]
struct PathSiteJson<'a> {
    record_id: &'a str,
    site_kind: &'a str,
    repo_relative_path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    written: &'a str,
}

#[derive(serde::Serialize)]
struct PathDeclarationJson<'a> {
    record_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<&'a str>,
    dependency_kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    declared_as: Option<&'a str>,
    manifest_path: &'a str,
}

#[derive(serde::Serialize)]
struct PathHeadJson<'a> {
    root: LockPackageJson<'a>,
    chain: Vec<LockPackageJson<'a>>,
    head_exposure: &'a str,
    crate_reference_count: usize,
    sites: Vec<PathSiteJson<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    declaration: Option<PathDeclarationJson<'a>>,
}

#[derive(serde::Serialize)]
struct TransitiveFindingJson<'a> {
    advisory_id: &'a str,
    kind: &'a str,
    package: &'a str,
    version: &'a str,
    patched: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<&'a str>,
    aliases: &'a [String],
    affected_functions: &'a [&'a str],
    exposure: &'a str,
    hops: usize,
    heads: Vec<PathHeadJson<'a>>,
}

#[derive(serde::Serialize)]
struct PathDiagnosticJson<'a> {
    code: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_id: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct AdvisoryPathsSummaryJson {
    lock_packages: usize,
    roots: usize,
    transitive_checked: usize,
    advisories_read: usize,
    withdrawn_ignored: usize,
    findings: usize,
    by_exposure: std::collections::BTreeMap<&'static str, usize>,
}

#[derive(serde::Serialize)]
struct AdvisoryPathsResponse<'a> {
    ok: bool,
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    advisory_db_revision: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_scope: Option<&'a str>,
    disclaimer: &'a str,
    summary: AdvisoryPathsSummaryJson,
    findings: Vec<TransitiveFindingJson<'a>>,
    diagnostics: Vec<PathDiagnosticJson<'a>>,
}

/// The shortest chain over all heads, in hops from the root's direct
/// dependency (a head-of-head package is 1 hop).
fn min_hops(finding: &query::TransitiveFinding<'_>) -> usize {
    finding
        .heads
        .iter()
        .map(|h| h.chain.len().saturating_sub(1))
        .min()
        .unwrap_or(0)
}

const fn head_exposure_str(head: &query::PathHead<'_>) -> &'static str {
    match head.head_exposure {
        Some(exposure) => exposure.as_str(),
        None => "undeclared",
    }
}

fn chain_text(head: &query::PathHead<'_>) -> String {
    std::iter::once(head.root)
        .chain(head.chain.iter().copied())
        .map(|p| format!("{} {}", p.name, p.version))
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// `--format text` rendering of a `query advisory-paths` answer.
fn render_advisory_paths_text(report: &query::AdvisoryPathReport<'_>, revision: Option<&str>) {
    text_line!(
        "{} transitive advisory finding(s) across {} transitive package(s) of {}; advisory db {}",
        report.findings.len(),
        report.transitive_checked,
        report.lock_packages,
        revision.unwrap_or("(revision unknown)")
    );
    for f in &report.findings {
        text_line!(
            "{exposure} {id} [{kind}] {name} {version} (patched: {patched})",
            exposure = f.exposure.as_str(),
            id = f.advisory.id,
            kind = f.advisory.kind.as_str(),
            name = f.package.name,
            version = f.package.version,
            patched = if f.advisory.patched().is_empty() {
                "none".to_owned()
            } else {
                f.advisory.patched().join(" | ")
            },
        );
        if let Some(title) = &f.advisory.title {
            text_line!("  {title}");
        }
        let mut previous: Option<(String, Vec<&str>)> = None;
        for head in &f.heads {
            // A normal and a dev declaration of one head share their sites:
            // print them once per chain. A build declaration owns other
            // sites (build.rs only), so only an identical list is skipped.
            let chain = chain_text(head);
            let site_ids: Vec<&str> = head.sites.iter().map(|s| s.record_id).collect();
            let repeat = previous
                .as_ref()
                .is_some_and(|(c, ids)| *c == chain && *ids == site_ids);
            let cite = head
                .declaration
                .map(|d| format!(" ({} {})", d.dependency_kind, d.record_id))
                .unwrap_or_default();
            text_line!(
                "  via {chain} [{exposure}, {count} site(s)]{cite}",
                exposure = head_exposure_str(head),
                count = head.crate_reference_count,
            );
            if repeat {
                continue;
            }
            for site in &head.sites {
                let line = site.line.map(|l| format!(":{l}")).unwrap_or_default();
                let written = site
                    .written
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                text_line!(
                    "    {kind} {path}{line} {written} ({record_id})",
                    kind = site.site_kind,
                    path = site.repo_relative_path,
                    record_id = site.record_id,
                );
            }
            previous = Some((chain, site_ids));
        }
    }
    for d in &report.diagnostics {
        match &d.detail {
            Some(detail) => text_line!("diagnostic: {} ({detail})", d.code),
            None => text_line!("diagnostic: {}", d.code),
        }
    }
}

/// `eg query advisory-paths`: which transitive `Cargo.lock` packages a local
/// `RustSec` advisory database flags, the shortest chain from each direct
/// dependency that pulls one in, and whether the code names that direct
/// dependency. Deterministic for a fixed graph, lockfile and database
/// checkout; a clean answer is a success with a diagnostic.
pub(crate) fn query_advisory_paths_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    lockfile: &Path,
    advisory_db: &Path,
    repo_scope: Option<&str>,
    name_filter: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let lock = read_lock_graph(lockfile)?;
    let names = query::transitive_package_names(&lock);
    let catalog = read_advisory_catalog(advisory_db, names.iter().copied())?;
    let revision = advisory_db_revision(advisory_db);
    let report = query::advisory_paths(records, index, &lock, &catalog, repo_scope, name_filter);

    match format {
        OutputFormat::Json => {
            let mut by_exposure: std::collections::BTreeMap<&'static str, usize> =
                query::PathExposure::ALL
                    .iter()
                    .map(|e| (e.as_str(), 0))
                    .collect();
            for finding in &report.findings {
                *by_exposure.entry(finding.exposure.as_str()).or_default() += 1;
            }
            let findings = report
                .findings
                .iter()
                .map(|f| TransitiveFindingJson {
                    advisory_id: &f.advisory.id,
                    kind: f.advisory.kind.as_str(),
                    package: &f.package.name,
                    version: &f.package.version,
                    patched: f.advisory.patched(),
                    title: f.advisory.title.as_deref(),
                    date: f.advisory.date.as_deref(),
                    aliases: &f.advisory.aliases,
                    affected_functions: &f.affected_functions,
                    exposure: f.exposure.as_str(),
                    hops: min_hops(f),
                    heads: f
                        .heads
                        .iter()
                        .map(|h| PathHeadJson {
                            root: h.root.into(),
                            chain: h.chain.iter().map(|p| (*p).into()).collect(),
                            head_exposure: head_exposure_str(h),
                            crate_reference_count: h.crate_reference_count,
                            sites: h
                                .sites
                                .iter()
                                .map(|s| PathSiteJson {
                                    record_id: s.record_id,
                                    site_kind: s.site_kind,
                                    repo_relative_path: s.repo_relative_path,
                                    line: s.line,
                                    written: s.written,
                                })
                                .collect(),
                            declaration: h.declaration.map(|d| PathDeclarationJson {
                                record_id: d.record_id,
                                repository: d.repository.and_then(|repo| index.display_of(repo)),
                                dependency_kind: d.dependency_kind,
                                declared_as: d.declared_as,
                                manifest_path: d.manifest_path,
                            }),
                        })
                        .collect(),
                })
                .collect();
            let response = AdvisoryPathsResponse {
                ok: true,
                query: "advisory-paths",
                advisory_db_revision: revision.as_deref(),
                name: name_filter,
                repo_scope: repo_scope.and_then(|repo| index.display_of(repo)),
                disclaimer: query::ADVISORY_PATHS_DISCLAIMER,
                summary: AdvisoryPathsSummaryJson {
                    lock_packages: report.lock_packages,
                    roots: report.roots,
                    transitive_checked: report.transitive_checked,
                    advisories_read: report.advisories_read,
                    withdrawn_ignored: report.withdrawn_ignored,
                    findings: report.findings.len(),
                    by_exposure,
                },
                findings,
                diagnostics: report
                    .diagnostics
                    .iter()
                    .map(|d| PathDiagnosticJson {
                        code: d.code,
                        detail: d.detail.as_deref(),
                        record_id: d.record_id,
                    })
                    .collect(),
            };
            let output = serde_json::to_string_pretty(&response)
                .context("failed to serialize advisory-path findings")?;
            println!("{output}");
        }
        OutputFormat::Text => render_advisory_paths_text(&report, revision.as_deref()),
    }
    Ok(())
}
