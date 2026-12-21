use super::*;

// ---------------------------------------------------------------------------
// advisory exposure query: locked deps x local RustSec DB x code references
// ---------------------------------------------------------------------------

/// Reads the advisories for every crate the graph declares from a local
/// `RustSec` advisory-database checkout. Only `crates/<name>/*.md` for declared
/// names is read; nothing is fetched. A crate name is validated with Cargo's
/// package-name rule before it becomes a path component, so a crafted graph
/// name cannot walk out of the database directory.
pub(super) fn read_advisory_catalog<'n>(
    db: &Path,
    crate_names: impl Iterator<Item = &'n str>,
) -> Result<query::AdvisoryCatalog> {
    let crates_dir = db.join("crates");
    if !db.is_dir() {
        anyhow::bail!("advisory_db_unreadable: --advisory-db is not a readable directory");
    }
    if !crates_dir.is_dir() {
        anyhow::bail!(
            "advisory_db_unrecognized: --advisory-db has no crates/ directory (expected a RustSec advisory-db checkout)"
        );
    }
    let mut catalog = query::AdvisoryCatalog::new();
    let names: std::collections::BTreeSet<&str> = crate_names.collect();
    for name in names {
        if !crate::manifest_deps::package_name_is_valid(name) {
            continue;
        }
        let dir = crates_dir.join(name);
        let dir_handle = format!("crates/{name}/");
        // Only a missing directory means "no advisories for this crate".
        // Any other failure to enumerate it is a coverage hole and is
        // reported, never read as a clean answer.
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                catalog.skip(&dir_handle, query::AdvisoryParseError::Unreadable);
                continue;
            }
        };
        let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
        let mut entry_failed = false;
        for entry in entries {
            let Ok(entry) = entry else {
                entry_failed = true;
                continue;
            };
            // A non-UTF-8 name cannot be a RustSec `<id>.md` file.
            let Ok(file_name) = entry.file_name().into_string() else {
                continue;
            };
            if std::path::Path::new(&file_name)
                .extension()
                .is_some_and(|ext| ext == "md")
            {
                files.push((file_name, entry.path()));
            }
        }
        if entry_failed {
            catalog.skip(&dir_handle, query::AdvisoryParseError::Unreadable);
        }
        files.sort();
        for (file_name, path) in files {
            let relative = format!("crates/{name}/{file_name}");
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => {
                    catalog.skip(&relative, query::AdvisoryParseError::NotRegularFile);
                    continue;
                }
                Err(_) => {
                    catalog.skip(&relative, query::AdvisoryParseError::Unreadable);
                    continue;
                }
            };
            if meta.len() > query::MAX_ADVISORY_BYTES {
                catalog.skip(&relative, query::AdvisoryParseError::TooLarge);
                continue;
            }
            match std::fs::read_to_string(&path) {
                Ok(text) => catalog.add_file(name, &relative, &text),
                Err(_) => catalog.skip(&relative, query::AdvisoryParseError::Unreadable),
            }
        }
    }
    Ok(catalog)
}

/// The checkout's commit, when the database is a Git work tree root. Read
/// only (`rev-parse`), and only from a `.git` in the database directory
/// itself, so an enclosing repository's HEAD is never reported.
pub(super) fn advisory_db_revision(db: &Path) -> Option<String> {
    if !db.join(".git").exists() {
        return None;
    }
    let output = crate::git_command::git()
        .arg("-C")
        .arg(db)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let revision = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit())).then_some(revision)
}

#[derive(serde::Serialize)]
struct AdvisorySiteJson<'a> {
    record_id: &'a str,
    site_kind: &'a str,
    repo_relative_path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    written: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct AdvisoryDeclarationJson<'a> {
    record_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<&'a str>,
    declaring_package: &'a str,
    dependency_kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    declared_as: Option<&'a str>,
    manifest_path: &'a str,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if signature
const fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(serde::Serialize)]
struct AdvisoryFindingJson<'a> {
    advisory_id: &'a str,
    kind: &'a str,
    #[serde(rename = "crate")]
    crate_name: &'a str,
    resolved_version: &'a str,
    patched: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<&'a str>,
    aliases: &'a [String],
    affected_functions: &'a [&'a str],
    #[serde(skip_serializing_if = "is_zero")]
    unclassified_function_count: usize,
    exposure: &'a str,
    crate_reference_count: usize,
    sites: Vec<AdvisorySiteJson<'a>>,
    declaration: AdvisoryDeclarationJson<'a>,
}

#[derive(serde::Serialize)]
struct AdvisoryDiagnosticJson<'a> {
    code: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_id: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct AdvisorySummaryJson {
    declarations_checked: usize,
    crates_checked: usize,
    advisories_read: usize,
    withdrawn_ignored: usize,
    findings: usize,
    by_exposure: std::collections::BTreeMap<&'static str, usize>,
}

#[derive(serde::Serialize)]
struct AdvisoriesResponse<'a> {
    ok: bool,
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    advisory_db_revision: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_scope: Option<&'a str>,
    disclaimer: &'a str,
    summary: AdvisorySummaryJson,
    findings: Vec<AdvisoryFindingJson<'a>>,
    diagnostics: Vec<AdvisoryDiagnosticJson<'a>>,
}

/// `--format text` rendering of a `query advisories` answer.
fn render_advisories_text(
    report: &query::AdvisoryReport<'_>,
    revision: Option<&str>,
    skipped_manifests: &[ManifestDepsDiagnosticJson<'_>],
) {
    text_line!(
        "{} advisory finding(s) across {} declaration(s); advisory db {}",
        report.findings.len(),
        report.declarations_checked,
        revision.unwrap_or("(revision unknown)")
    );
    for f in &report.findings {
        text_line!(
            "{exposure} {id} [{kind}] {name} {version} (patched: {patched}) {manifest} ({record_id})",
            exposure = f.exposure.as_str(),
            id = f.advisory.id,
            kind = f.advisory.kind.as_str(),
            name = f.declaration.name,
            version = f.resolved_version,
            patched = if f.advisory.patched().is_empty() {
                "none".to_owned()
            } else {
                f.advisory.patched().join(" | ")
            },
            manifest = f.declaration.manifest_path,
            record_id = f.declaration.record_id,
        );
        if let Some(title) = &f.advisory.title {
            text_line!("  {title}");
        }
        if !f.affected_functions.is_empty() {
            text_line!("  affected: {}", f.affected_functions.join(", "));
        }
        for site in &f.sites {
            let line = site.line.map(|l| format!(":{l}")).unwrap_or_default();
            // A multi-line `use` group reads as one line.
            let written = site
                .written
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            text_line!(
                "  {kind} {path}{line} {written} ({record_id})",
                kind = site.site_kind,
                path = site.repo_relative_path,
                record_id = site.record_id,
            );
        }
    }
    for d in &report.diagnostics {
        match &d.detail {
            Some(detail) => text_line!("diagnostic: {} ({detail})", d.code),
            None => text_line!("diagnostic: {}", d.code),
        }
    }
    for d in skipped_manifests {
        text_line!("diagnostic: {} ({})", d.code(), d.detail().unwrap_or(""));
    }
}

/// `eg query advisories`: which directly-declared, locked dependencies a
/// local `RustSec` advisory database flags, ranked by how close the code
/// comes to the affected functions. Deterministic for a fixed graph and
/// database checkout; a clean answer is a success with a diagnostic.
pub(crate) fn query_advisories_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    advisory_db: &Path,
    repo_scope: Option<&str>,
    name_filter: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let declarations = query::live_declarations(records, index, repo_scope, name_filter);
    let catalog = read_advisory_catalog(advisory_db, declarations.iter().map(|d| d.name))?;
    let revision = advisory_db_revision(advisory_db);
    let report = query::advisory_exposure(records, index, &catalog, repo_scope, name_filter);

    // Coverage honesty, shared with manifest-deps: a skipped manifest means
    // the dependency surface has holes.
    let deleted = current_deleted_ids(records);
    let skipped_manifests =
        collect_skipped_manifest_diagnostics(records, index, repo_scope, &deleted);

    let mut by_exposure: std::collections::BTreeMap<&'static str, usize> = query::Exposure::ALL
        .iter()
        .map(|e| (e.as_str(), 0))
        .collect();
    for finding in &report.findings {
        *by_exposure.entry(finding.exposure.as_str()).or_default() += 1;
    }

    match format {
        OutputFormat::Json => {
            let findings = report
                .findings
                .iter()
                .map(|f| AdvisoryFindingJson {
                    advisory_id: &f.advisory.id,
                    kind: f.advisory.kind.as_str(),
                    crate_name: f.declaration.name,
                    resolved_version: f.resolved_version,
                    patched: f.advisory.patched(),
                    title: f.advisory.title.as_deref(),
                    date: f.advisory.date.as_deref(),
                    aliases: &f.advisory.aliases,
                    affected_functions: &f.affected_functions,
                    unclassified_function_count: f.advisory.unclassified_functions,
                    exposure: f.exposure.as_str(),
                    crate_reference_count: f.crate_reference_count,
                    sites: f
                        .sites
                        .iter()
                        .map(|s| AdvisorySiteJson {
                            record_id: s.record_id,
                            site_kind: s.site_kind,
                            repo_relative_path: s.repo_relative_path,
                            line: s.line,
                            written: s.written,
                            resolved: s.resolved.as_deref(),
                        })
                        .collect(),
                    declaration: AdvisoryDeclarationJson {
                        record_id: f.declaration.record_id,
                        repository: f
                            .declaration
                            .repository
                            .and_then(|repo| index.display_of(repo)),
                        declaring_package: f.declaration.declaring_package,
                        dependency_kind: f.declaration.dependency_kind,
                        declared_as: f.declaration.declared_as,
                        manifest_path: f.declaration.manifest_path,
                    },
                })
                .collect();
            let mut diagnostics: Vec<AdvisoryDiagnosticJson<'_>> = report
                .diagnostics
                .iter()
                .map(|d| AdvisoryDiagnosticJson {
                    code: d.code,
                    detail: d.detail.as_deref(),
                    record_id: d.record_id,
                })
                .collect();
            diagnostics.extend(skipped_manifests.iter().map(|d| AdvisoryDiagnosticJson {
                code: d.code(),
                detail: d.detail(),
                record_id: d.record_id(),
            }));
            let response = AdvisoriesResponse {
                ok: true,
                query: "advisories",
                advisory_db_revision: revision.as_deref(),
                name: name_filter,
                repo_scope: repo_scope.and_then(|repo| index.display_of(repo)),
                disclaimer: query::ADVISORIES_DISCLAIMER,
                summary: AdvisorySummaryJson {
                    declarations_checked: report.declarations_checked,
                    crates_checked: report.crates_checked,
                    advisories_read: report.advisories_read,
                    withdrawn_ignored: report.withdrawn_ignored,
                    findings: report.findings.len(),
                    by_exposure,
                },
                findings,
                diagnostics,
            };
            let output = serde_json::to_string_pretty(&response)
                .context("failed to serialize advisory findings")?;
            println!("{output}");
        }
        OutputFormat::Text => {
            render_advisories_text(&report, revision.as_deref(), &skipped_manifests);
        }
    }
    Ok(())
}
