use super::*;

#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn query_file_via_daemon(
    path: &str,
    data_dir: &Path,
    repo: Option<&str>,
    corpus: DaemonCorpus,
    format: OutputFormat,
    role: RoleFilter,
) -> Result<()> {
    let client = DaemonClient::from_data_dir(data_dir)
        .with_context(|| format!("failed to connect to daemon at {}", data_dir.display()))?;
    let mut params = serde_json::json!({ "repo_relative_path": path });
    if let Some(repo) = repo {
        params["repo"] = serde_json::json!(repo);
    }
    if corpus == DaemonCorpus::AllHistory {
        params["all_history"] = serde_json::json!(true);
    }
    let mut result = client
        .query_verb_raw("file_defines", &params, None)
        .map_err(|e| surface_daemon_selector_rejection(e, repo))?;
    corpus.check_and_stamp(&mut result, true)?;
    // Forward the daemon's repository-scope diagnostics (e.g.
    // `excluded_other_repositories`) to stderr so the daemon-routed CLI keeps
    // the same machine-readable contract as the local path (issue #67).
    if let Some(diagnostics) = result.get("diagnostics").and_then(|v| v.as_array()) {
        for diagnostic in diagnostics {
            eprintln!("{}", history_window::to_json(diagnostic)?);
        }
    }
    let records = result
        .get("records")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    // Role scope (issue #238) applies client-side, like the symbol daemon
    // path: the daemon verb predates the selector.
    let records: Vec<serde_json::Value> = records
        .into_iter()
        .filter(|rec| role.matches(daemon_record_role(rec)))
        .collect();
    if records.is_empty() {
        eprintln!("error: no match found for file `{path}`");
        std::process::exit(2);
    }
    for rec in &records {
        print_daemon_symbol_record(rec, format)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// query file
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(crate) fn query_file(
    records: &[GraphRecord],
    path: &str,
    format: OutputFormat,
    index: &query::RepositoryIndex,
    selected_repo: Option<&str>,
    freshness_code: Option<&(String, &'static str)>,
    role: RoleFilter,
    corpus: (query::CorpusMode, query::CorpusModeSource),
) -> Result<()> {
    let deleted = current_deleted_ids(records);
    // Issue #519: over a `scan-history` store the current-state listing is
    // HEAD-anchored (the caller already dropped symbols not current at HEAD)
    // and shows ONE row per symbol: the latest version of each record ID,
    // by the same valid-time-then-write-order rule `eg query symbol` uses.
    // Before, every commit snapshot of every symbol was listed, so a
    // first-time user saw each function once per commit. `--all-history`
    // restores that union listing.
    let (corpus_mode, corpus_mode_source) = corpus;
    let head_anchored = matches!(corpus_mode, query::CorpusMode::HeadAnchored);
    let latest_by_id = if head_anchored {
        latest_symbol_version_by_id(records, path)
    } else {
        std::collections::HashMap::new()
    };

    let file_exists = records.iter().any(|r| {
        let GraphRecord::Node {
            id,
            kind: NodeKind::File,
            repo_relative_path,
            temporal,
            ..
        } = r
        else {
            return false;
        };
        // As for the rows below, a tombstone retires the current tree only:
        // the union keeps the versions that history recorded.
        let in_union = !head_anchored && temporal.is_some();
        repo_relative_path.as_deref() == Some(path)
            && (in_union || !deleted.contains(id.as_str()))
            && selected_repo.is_none_or(|repo| index.owner_of(id) == Some(repo))
    });

    let diagnostics = FileDiagnostics::build(records, index, &deleted);
    let mut results: Vec<SymbolResult<'_>> = Vec::new();
    // Same-path rows excluded by the repository scope: counted and surfaced
    // through a diagnostic only — never mixed into the result set (issue #67).
    let mut excluded_rows: usize = 0;
    let mut excluded_repos: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();

    for (index_in_records, r) in records.iter().enumerate() {
        if head_anchored
            && latest_by_id
                .get(r.id())
                .is_some_and(|latest| *latest != index_in_records)
        {
            continue;
        }
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            schema_version,
            name,
            repo_relative_path,
            span,
            temporal,
            ..
        } = r
        else {
            continue;
        };
        if repo_relative_path.as_deref() != Some(path) {
            continue;
        }
        if temporal.is_none() && deleted.contains(id.as_str()) {
            continue;
        }
        let repository_id = index.owner_of(id);
        if let Some(repo) = selected_repo
            && repository_id != Some(repo)
        {
            excluded_rows += 1;
            if let Some(other) = repository_id {
                excluded_repos.insert(other);
            }
            continue;
        }
        results.push(SymbolResult {
            record_id: id,
            schema_version: *schema_version,
            name: name.as_deref().unwrap_or(""),
            kind: "Symbol",
            repo_relative_path: repo_relative_path.as_deref(),
            span: *span,
            // Declaration-surface fields are a symbol-contract lane: they are
            // returned by `eg query symbol`, not repeated on every row of the
            // per-file listing (which would re-serialize much of the file and
            // regress the `eg audit token-cost` savings gate).
            visibility: None,
            signature: None,
            doc: None,
            // Crate attribution IS carried here, unlike the declaration-surface
            // fields above (issue #117). Those differ per row, so omitting them
            // only trims duplication a caller can recover with `eg query
            // symbol`; omitting attribution would drop the owning-package fact
            // from the ENTIRE answer, since this lane has no envelope — and
            // `docs/cli/query.md` promises these rows carry every `eg query
            // symbol` field but those three.
            //
            // Every row takes its OWN record's attribution; duplicates are
            // blanked after the sort below, so whatever survives is always a
            // fact about the row it rides on.
            // Read through the ONE record-level boundary, so this lane cannot
            // drift from the package catalog's gate (issue #117).
            crate_attribution: r.presentable_crate_attribution().map(|(a, _)| a),
            crate_attribution_disclaimer: None,
            git_commit: temporal.as_ref().map(|t| t.git_commit.as_str()),
            // `valid_time` is a temporal-lane field (issue #181): the
            // file-at-point listing is a current-state view and does not
            // carry it.
            valid_time: None,
            repository_id,
            repository: repository_id.and_then(|repo| index.display_of(repo)),
            freshness: None,
            extraction_completeness: diagnostics.completeness(Some(path), repository_id),
            // Listed below, once the rows are in their printed order.
            diagnostics: None,
            corpus_mode: None,
            corpus_mode_source: None,
            corpus_disclaimer: None,
            // The row IS the symbol's record, so its role rides along like
            // every other `eg query symbol` field (issue #238).
            role: r.role(),
            // Likewise the conditional-compilation gate chain (issue #190):
            // `docs/cli/query.md` promises these rows carry every `eg query
            // symbol` field but visibility/signature/doc.
            cfg: r.cfg(),
            // Likewise the structural complexity score (issue #162).
            complexity: r.complexity(),
            // Answer completeness (issue #121): the DEFINES listing is
            // exhaustive — every symbol the file defines is printed.
            completeness: RowCompleteness::exhaustive(),
            status: None,
            deletion: None,
        });
    }

    if excluded_rows > 0 {
        let diag = serde_json::json!({
            "code": "excluded_other_repositories",
            "repo_relative_path": path,
            "excluded_repository_count": excluded_repos.len(),
            "excluded_row_count": excluded_rows,
        });
        eprintln!("{diag}");
    }

    if !file_exists || results.is_empty() {
        eprintln!("error: no match found for file `{path}`");
        std::process::exit(2);
    }

    // Role scope (issue #238) narrows the per-file symbol listing AFTER row
    // projection, order preserved — a scoped answer is a subsequence of the
    // unscoped one. Unknown roles survive only `RoleFilter::All`.
    results.retain(|r| role.matches(r.role.copied()));
    if results.is_empty() {
        eprintln!(
            "error: no match found for file `{path}` with role `{}`",
            role.as_str()
        );
        std::process::exit(2);
    }

    results.sort_by_key(|r| (r.span.map(|s| s.start_line), r.record_id));
    // `crate_attribution` is a file-level fact (issue #117), but "the file" is
    // not globally unique: a repo-relative path can exist in several
    // repositories, and over a `scan-history` graph its owning package can
    // change between commits. So rather than pick one attribution for the whole
    // answer, keep the FIRST occurrence of each DISTINCT one and blank the
    // repeats. Every surviving value is then a fact about the row it rides on,
    // every distinct package in the answer appears at least once, and the common
    // single-package case still emits exactly one — repeating it on every row
    // measurably regresses the `eg audit token-cost` savings gate.
    let mut seen: std::collections::BTreeSet<(Option<&str>, &crate::ir::CrateAttribution)> =
        std::collections::BTreeSet::new();
    for result in &mut results {
        let Some(attribution) = result.crate_attribution else {
            continue;
        };
        if !seen.insert((result.repository_id, attribution)) {
            result.crate_attribution = None;
        }
    }
    // The markers of a file ride the first printed row of its repository. An
    // unscoped answer can hold the same path from several (issue #783).
    let mut listed: std::collections::BTreeSet<Option<&str>> = std::collections::BTreeSet::new();
    for result in &mut results {
        if listed.insert(result.repository_id) {
            result.diagnostics = diagnostics.listed(path, result.repository_id);
        }
    }
    stamp_freshness(&mut results, freshness_code);
    // Corpus disclosure (issue #427) rides each row, as in `eg query symbol`.
    // A plain current-tree scan has only one corpus (head == union), so its
    // rows stay unstamped and byte-identical to before; only a store carrying
    // commit history discloses which corpus answered.
    let has_history = records.iter().any(|r| {
        matches!(
            r,
            GraphRecord::Node {
                temporal: Some(_),
                ..
            } | GraphRecord::Edge {
                temporal: Some(_),
                ..
            }
        )
    });
    if has_history {
        stamp_symbol_corpus(&mut results, corpus_mode, corpus_mode_source);
    }
    for result in &results {
        print_result(result, format)?;
    }
    Ok(())
}

/// Index of the latest version of each `Symbol` record defined at `path`:
/// greatest valid time (temporal `valid_time`, else the node's own), ties and
/// time-less versions broken by write order — the `eg query symbol` rule.
fn latest_symbol_version_by_id<'a>(
    records: &'a [GraphRecord],
    path: &str,
) -> std::collections::HashMap<&'a str, usize> {
    let mut best: std::collections::HashMap<
        &str,
        (usize, Option<chrono::DateTime<chrono::FixedOffset>>),
    > = std::collections::HashMap::new();
    for (i, r) in records.iter().enumerate() {
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            repo_relative_path,
            temporal,
            valid_time,
            ..
        } = r
        else {
            continue;
        };
        if repo_relative_path.as_deref() != Some(path) {
            continue;
        }
        let vt = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        let better = best
            .get(id.as_str())
            .is_none_or(|(prev_i, prev_vt)| match (vt, *prev_vt) {
                (Some(a), Some(b)) => a > b || (a == b && i > *prev_i),
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => i > *prev_i,
            });
        if better {
            best.insert(id.as_str(), (i, vt));
        }
    }
    best.into_iter().map(|(id, (i, _))| (id, i)).collect()
}

// ---------------------------------------------------------------------------
// query file --at / --as-of (issue #158)
// ---------------------------------------------------------------------------

/// Prints a file's defined-symbol set reconstructed at a past commit or
/// instant, as a single deterministic JSON envelope (issue #158).
///
/// Exit codes follow the documented temporal contract: `0` for a resolved
/// point (including an explicit empty-but-found result), `2` for
/// no-match/invalid input (unknown path, path absent at the point, missing
/// commit, empty history, malformed or out-of-range instant), and `1` for an
/// ambiguous commit prefix or an ambiguous unscoped repository collision.
pub(crate) fn query_file_at_point(
    records: &[GraphRecord],
    path: &str,
    at: Option<&str>,
    as_of: Option<&str>,
    selected_repo: Option<&str>,
    format: OutputFormat,
    role: RoleFilter,
) -> Result<()> {
    let selector = match (at, as_of) {
        (Some(prefix), None) => query::FileAtPointSelector::At(prefix),
        (None, Some(instant)) => query::FileAtPointSelector::AsOf(instant),
        // clap's `conflicts_with` forbids both; the caller guards against neither.
        _ => unreachable!("exactly one of --at / --as-of must be set"),
    };
    match query::file_symbols_at_point(records, path, selector, selected_repo) {
        Ok(result) => {
            // A temporal selector is always in effect on this path, so the
            // corpus is the single-commit snapshot it pins (issue #427).
            let corpus_mode = query::CorpusMode::CommitPinned;
            // Role scope (issue #238) narrows the reconstructed symbol set
            // AFTER the point resolution, order preserved — a scoped answer
            // is a subsequence of the unscoped one. `returned` tracks the
            // narrowed set, and a filter that empties a non-empty set is
            // surfaced as a diagnostic rather than a silent empty answer.
            let mut result = result;
            let unfiltered = result.symbols.len();
            result.symbols.retain(|row| role.matches(row.role));
            result.returned = result.symbols.len();
            if result.symbols.is_empty() && unfiltered > 0 {
                result.diagnostics.push(query::FileAtPointDiagnostic {
                    code: "empty_role_set",
                    detail: format!(
                        "file {path} defined {unfiltered} symbols at commit {} but none with role `{}`",
                        result.resolved_commit,
                        role.as_str()
                    ),
                });
            }
            match format {
                OutputFormat::Json => {
                    #[derive(serde::Serialize)]
                    struct FileAtPointResponse<'a> {
                        ok: bool,
                        #[serde(flatten)]
                        result: query::FileSymbolsAtPoint<'a>,
                        /// Corpus this answer was read from (issue #427):
                        /// always `commit_pinned` on the `--at`/`--as-of` path.
                        corpus_mode: &'static str,
                        /// How the corpus mode was chosen: always `selector`.
                        corpus_mode_source: &'static str,
                        /// One-line human description of the corpus.
                        corpus_disclaimer: String,
                    }
                    let response = FileAtPointResponse {
                        ok: true,
                        result,
                        corpus_mode: corpus_mode.as_str(),
                        corpus_mode_source: query::CorpusModeSource::Selector.as_str(),
                        corpus_disclaimer: corpus_mode.disclaimer().to_owned(),
                    };
                    let output = history_window::to_json_pretty(&response)
                        .context("failed to serialize file-at-point result")?;
                    println!("{output}");
                }
                OutputFormat::Text => {
                    for row in &result.symbols {
                        let line = row.span.map_or(0, |s| s.start_line);
                        // Role rides along when known; absent on records that
                        // predate issue #238, and then printed as nothing.
                        let role_suffix = row
                            .role
                            .map_or(String::new(), |r| format!(" [{}]", r.as_str()));
                        // Conditional-compilation gates (issue #190); absent
                        // on records that predate it or are ungated, and then
                        // printed as nothing — never a fabricated gate.
                        let cfg_suffix = row.cfg.as_ref().map_or(String::new(), |gates| {
                            if gates.is_empty() {
                                String::new()
                            } else {
                                format!(" [cfg: {}]", gates.join(" && "))
                            }
                        });
                        let (name, path, commit) = (row.name, &row.repo_relative_path, row.commit);
                        text_line!(
                            "{name} (Symbol) @ {path}:{line} [{commit}]{role_suffix}{cfg_suffix}"
                        );
                    }
                    for diag in &result.diagnostics {
                        text_line!("# {}: {}", diag.code, diag.detail);
                    }
                    text_line!(
                        "# resolved_commit: {}{}",
                        result.resolved_commit,
                        result
                            .resolved_valid_time
                            .map_or(String::new(), |vt| format!(" ({vt})"))
                    );
                    text_line!("# corpus: {}", corpus_mode.as_str());
                }
            }
            Ok(())
        }
        Err(err) => {
            #[derive(serde::Serialize)]
            struct FileAtPointErrorResponse {
                ok: bool,
                error: query::FileAtPointError,
            }
            let envelope = FileAtPointErrorResponse {
                ok: false,
                error: err.clone(),
            };
            println!(
                "{}",
                history_window::to_json(&envelope)
                    .context("failed to serialize file-at-point error")?
            );
            let exit_code = match err {
                query::FileAtPointError::AmbiguousCommitPrefix { .. }
                | query::FileAtPointError::AmbiguousRepository { .. } => 1,
                _ => 2,
            };
            std::process::exit(exit_code);
        }
    }
}
