use super::*;

#[cfg(feature = "embedded-aletheiadb")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn query_symbol_via_daemon(
    name: &str,
    data_dir: &Path,
    at: Option<&str>,
    as_of: Option<&str>,
    candidate: Option<&str>,
    repo: Option<&str>,
    corpus: DaemonCorpus,
    format: OutputFormat,
    role: RoleFilter,
) -> Result<()> {
    let client = DaemonClient::from_data_dir(data_dir)
        .with_context(|| format!("failed to connect to daemon at {}", data_dir.display()))?;
    let (verb, mut params) = at.map_or_else(
        || ("symbol_by_name", serde_json::json!({ "name": name })),
        |commit| {
            (
                "symbol_at_commit",
                serde_json::json!({ "name": name, "commit": commit }),
            )
        },
    );
    if let Some(repo) = repo {
        params["repo"] = serde_json::json!(repo);
    }
    if corpus == DaemonCorpus::AllHistory {
        params["all_history"] = serde_json::json!(true);
    }
    let mut result = client
        .query_verb_raw(verb, &params, as_of)
        .map_err(|e| surface_daemon_selector_rejection(e, repo))?;
    let pinned = at.is_some() || as_of.is_some();
    if !pinned {
        corpus.check_and_stamp(&mut result, false)?;
    }
    let records = match result["records"].take() {
        serde_json::Value::Array(records) => records,
        _ => Vec::new(),
    };
    if repo.is_none() && pinned {
        fail_on_unscoped_daemon_repo_collision(&records);
    }
    // Role scope (issue #238) applies client-side: the daemon verbs return
    // every matching record with its `role`, and the CLI narrows to the
    // requested one. A record without a `role` field (store predates
    // issue #238) matches only `RoleFilter::All`.
    let records: Vec<serde_json::Value> = if pinned {
        // `--at` / `--as-of` answer with ONE symbol: the daemon returns every
        // same-named identity's version in view, and the CLI applies the
        // same single-identity rule as the local lanes (ADR 0007) — two or
        // more distinct symbols are `ambiguous_symbol`, never the first row.
        if records.is_empty() {
            eprintln!("error: no match found for symbol `{name}`");
            std::process::exit(2);
        }
        match query::select_single_identity(records, candidate) {
            query::SingleIdentity::One(rec) => vec![rec],
            query::SingleIdentity::NoCandidate => {
                exit_candidate_no_match(name, candidate.unwrap_or_default())
            }
            query::SingleIdentity::Ambiguous(rows) => {
                let in_role: Vec<serde_json::Value> = rows
                    .into_iter()
                    .filter(|rec| role.matches(daemon_record_role(rec)))
                    .collect();
                if in_role.len() > 1 {
                    exit_ambiguous_symbol(name, &in_role);
                }
                in_role
            }
        }
    } else {
        records
    };
    let records: Vec<&serde_json::Value> = records
        .iter()
        .filter(|rec| role.matches(daemon_record_role(rec)))
        .collect();
    if records.is_empty() {
        eprintln!("error: no match found for symbol `{name}`");
        std::process::exit(2);
    }
    for rec in records {
        print_daemon_symbol_record(rec, format)?;
    }
    Ok(())
}

/// Reads the test-vs-production role from a daemon-returned record
/// (`serde_json::Value`). `None` when the record carries no `role` field —
/// the daemon's store predates issue #238 — or the value is unrecognized.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn daemon_record_role(rec: &serde_json::Value) -> Option<crate::ir::SymbolRole> {
    match rec.get("role").and_then(|v| v.as_str()) {
        Some("test") => Some(crate::ir::SymbolRole::Test),
        Some("production") => Some(crate::ir::SymbolRole::Production),
        _ => None,
    }
}

/// Prints a daemon symbol/file record (`serde_json::Value`) in the requested format.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn print_daemon_symbol_record(
    rec: &serde_json::Value,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", history_window::to_json(rec)?),
        OutputFormat::Text => {
            let name = rec["name"].as_str().unwrap_or("(unknown)");
            let kind = rec["kind"].as_str().unwrap_or("Symbol");
            let path = rec["repo_relative_path"].as_str().unwrap_or("(unknown)");
            let line = rec["span"]["start_line"].as_u64().unwrap_or(0);
            let commit = rec["git_commit"]
                .as_str()
                .map_or(String::new(), |c| format!(" [{c}]"));
            // Test-vs-production role (issue #238); absent on records from a
            // store that predates it, and then printed as nothing — never a
            // fabricated value.
            let role_suffix =
                daemon_record_role(rec).map_or(String::new(), |r| format!(" [{}]", r.as_str()));
            // Conditional-compilation gates (issue #190); absent on records
            // from a store that predates it or on ungated items, and then
            // printed as nothing — never a fabricated gate. The ` && ` join
            // mirrors the conjunction semantics; the JSON array is
            // authoritative.
            let cfg_suffix =
                rec.get("cfg")
                    .and_then(|value| value.as_array())
                    .map_or(String::new(), |gates| {
                        let joined = gates
                            .iter()
                            .filter_map(|gate| gate.as_str())
                            .collect::<Vec<_>>()
                            .join(" && ");
                        if joined.is_empty() {
                            String::new()
                        } else {
                            format!(" [cfg: {joined}]")
                        }
                    });
            // Daemon-read values are store content: sanitize the line.
            text_line!("{name} ({kind}) @ {path}:{line}{commit}{role_suffix}{cfg_suffix}");
            for line in daemon_deletion_lines(rec) {
                text_line!("  {line}");
            }
        }
    }
    Ok(())
}

/// The text marker of a `status: "deleted"` daemon row, in the wording of the
/// local lane (`SymbolResult::as_text`); empty for a live row.
#[cfg(feature = "embedded-aletheiadb")]
fn daemon_deletion_lines(rec: &serde_json::Value) -> Vec<String> {
    if rec["status"].as_str() != Some("deleted") {
        return Vec::new();
    }
    let deletion = &rec["deletion"];
    let basis = deletion["basis"].as_str().unwrap_or("unknown");
    let mut lines = vec![format!("status: DELETED ({basis})")];
    if let Some(sha) = deletion["deleted_in_commit"].as_str() {
        let at = deletion["deleted_at"]
            .as_str()
            .map_or_else(String::new, |at| format!(" at {at}"));
        lines.push(format!("deleted in commit: {sha}{at}"));
    }
    if let Some(sha) = deletion["scanned_head_commit"].as_str() {
        lines.push(format!("retired by refresh of the tree on: {sha}"));
    }
    if let Some(tombstone) = deletion["tombstone_record_id"].as_str() {
        lines.push(format!("tombstone: {tombstone}"));
    }
    lines
}

// ---------------------------------------------------------------------------
// query symbol (all matching)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) fn query_symbol_all<'a>(
    records: &'a [GraphRecord],
    all_records: &'a [GraphRecord],
    retired: &'a RetiredCode,
    name: &str,
    format: OutputFormat,
    index: &'a query::RepositoryIndex,
    selected_repo: Option<&str>,
    package: Option<&str>,
    freshness_code: Option<&(String, &'static str)>,
    corpus_mode: query::CorpusMode,
    corpus_mode_source: query::CorpusModeSource,
    role: RoleFilter,
) -> Result<()> {
    let deleted = current_deleted_ids(records);
    let diagnostics = FileDiagnostics::build(records, index, &deleted);
    // Issue #472: targets of ACTIVE repository-eviction tombstones are suppressed
    // from this current-state lane, including their temporal snapshots. Ordinary
    // `forget` tombstones keep the issue #231 temporal exemption — only eviction
    // tombstones suppress history.
    let evicted = crate::repo_evict::active_eviction_tombstoned_ids(records);
    // HEAD-anchor keep-last coalescing (issue #456): the ID-level HEAD-anchor
    // pre-filter (`non_head_current_record_ids`, applied by the CLI dispatch)
    // drops symbol IDs whose EVERY version is off-HEAD (`gone`), but retains a
    // multi-version ID whose HEAD version is current (`keeper` at both c1 and
    // HEAD c2). Mirroring the deps pure fn's own keep-last, emit only the latest
    // version per record ID when head-anchored so `keeper` is one HEAD row, not
    // one row per commit; the `union` corpus keeps every version.
    let latest_by_id: std::collections::HashMap<&str, usize> =
        if matches!(corpus_mode, query::CorpusMode::HeadAnchored) {
            latest_symbol_version_by_id(records, name)
        } else {
            std::collections::HashMap::new()
        };
    let head_anchored = matches!(corpus_mode, query::CorpusMode::HeadAnchored);
    let mut results: Vec<SymbolResult<'_>> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            // Issue #472: suppress temporal snapshots with active eviction tombstones.
            if let GraphRecord::Node {
                id,
                temporal: Some(_),
                ..
            } = r
                && evicted.contains(id.as_str())
            {
                return false;
            }
            if let GraphRecord::Node {
                id, temporal: None, ..
            } = r
            {
                !deleted.contains(id.as_str())
            } else {
                true
            }
        })
        .filter(|(i, r)| {
            // Keep only the latest version per id under the head-anchored corpus.
            !head_anchored || latest_by_id.get(r.id()).is_none_or(|latest| latest == i)
        })
        .filter_map(|(_, r)| symbol_result(r, name, index, &diagnostics))
        .collect();
    push_deleted_symbol_rows(&mut results, all_records, retired, name, index, corpus_mode);
    if let Some(repo) = selected_repo {
        results.retain(|r| r.repository_id == Some(repo));
    }
    retain_package_scope(&mut results, package);
    // Role scope (issue #238) narrows AFTER row projection like the package
    // scope above, and is likewise order-preserving. A row whose record
    // predates issue #238 (role unknown) survives only `RoleFilter::All`.
    results.retain(|r| role.matches(r.role.copied()));

    if results.is_empty() {
        eprintln!("error: no match found for symbol `{name}`");
        std::process::exit(2);
    }

    // Live rows first, in their established order; deleted rows after them.
    results.sort_by_key(|r| {
        (
            r.status.is_some(),
            r.span.map(|s| s.start_line),
            r.record_id,
        )
    });
    stamp_freshness(&mut results, freshness_code);
    // Corpus disclosure (issue #456): the caller resolved the effective corpus
    // (HEAD-anchored by default over a scan-history store, `union` under
    // `--all-history`, `single_snapshot` over a plain scan) and pre-filtered the
    // record slice accordingly; stamp that resolution on each row.
    stamp_symbol_corpus(&mut results, corpus_mode, corpus_mode_source);
    for result in &results {
        print_result(result, format)?;
    }
    print_linked_design_docs(records, &results, format)?;
    Ok(())
}

/// The append index of the latest version (by valid time, then write order)
/// of each `Symbol` record named `name` — the head-anchored keep-last.
fn latest_symbol_version_by_id<'a>(
    records: &'a [GraphRecord],
    name: &str,
) -> std::collections::HashMap<&'a str, usize> {
    let mut best: std::collections::HashMap<
        &str,
        (usize, Option<chrono::DateTime<chrono::FixedOffset>>),
    > = std::collections::HashMap::new();
    for (i, r) in records.iter().enumerate() {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            id,
            name: node_name,
            temporal,
            valid_time,
            ..
        } = r
        else {
            continue;
        };
        if node_name.as_deref() != Some(name) {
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
    best.into_iter().map(|(k, (i, _))| (k, i)).collect()
}

/// Appends one `status: "deleted"` row per symbol named `name` that the
/// current code no longer has, so deleted code stays searchable from the
/// current-state lane instead of vanishing (see [`query::deleted_symbols_named`]).
///
/// A union corpus already returns every historical version, so it gets no
/// marker rows; a HEAD-anchored corpus reports committed and working-tree
/// deletions; a snapshot store (no commits) reports working-tree deletions.
/// `all_records` is the whole store: the corpus slice is exactly what drops
/// a deleted symbol. Rows go through the same `--repo`/`--package`/`--role`
/// scoping as live rows afterwards.
fn push_deleted_symbol_rows<'a>(
    results: &mut Vec<SymbolResult<'a>>,
    all_records: &'a [GraphRecord],
    retired: &'a RetiredCode,
    name: &str,
    index: &'a query::RepositoryIndex,
    corpus_mode: query::CorpusMode,
) {
    push_deleted_symbol_rows_matching(
        results,
        all_records,
        retired,
        |n| n == name,
        index,
        corpus_mode,
    );
}

/// The predicate form of [`push_deleted_symbol_rows`], shared with the
/// partial-name `eg query symbols` lane (issue #585).
fn push_deleted_symbol_rows_matching<'a>(
    results: &mut Vec<SymbolResult<'a>>,
    all_records: &'a [GraphRecord],
    retired: &'a RetiredCode,
    matches: impl Fn(&str) -> bool,
    index: &'a query::RepositoryIndex,
    corpus_mode: query::CorpusMode,
) {
    if matches!(
        corpus_mode,
        query::CorpusMode::Union | query::CorpusMode::WindowedUnion
    ) {
        return;
    }
    let committed = matches!(corpus_mode, query::CorpusMode::HeadAnchored);
    let live: std::collections::HashSet<&str> = results.iter().map(|r| r.record_id).collect();
    let diagnostics = FileDiagnostics::build(all_records, index, &current_deleted_ids(all_records));
    let parents = retired_attribution_parents(all_records, &retired.parents);
    for deleted in
        query::deleted_symbols_matching(all_records, &retired.nodes, &matches, index, committed)
    {
        if live.contains(deleted.record.id()) {
            continue;
        }
        if let Some(mut row) = symbol_row(deleted.record, index, &diagnostics) {
            if row.repository_id.is_none() {
                // A refresh tombstones the containment edges along with the
                // symbol, so the live index no longer owns it; chase its
                // recorded parents to the repository instead (issue #585), so
                // `--repo` scoping keeps a deleted match it really owns.
                row.repository_id = owner_through_parents(index, row.record_id, &parents);
                row.repository = row.repository_id.and_then(|repo| index.display_of(repo));
                row.extraction_completeness =
                    diagnostics.completeness(row.repo_relative_path, row.repository_id);
            }
            row.status = Some("deleted");
            row.deletion = Some(match retired.commits.get(row.record_id) {
                Some((commit, at)) => query::SymbolDeletion::by_commit(commit, at),
                None => deleted.deletion,
            });
            results.push(row);
        }
    }
}

/// Attribution parents of records the live repository index no longer owns:
/// each containment edge's (`CONTAINS`/`DEFINES`/`IMPORTS`) target maps to
/// its source. A `--graph` file keeps its tombstoned containment edges on
/// their own lines; an embedded store's serving read drops them, so
/// `store_parents` (`EmbeddedAletheiaSink::tombstoned_record_parents`)
/// supplies those. Every version of a stable edge ID shares its endpoints,
/// so the map is the same whichever version is read.
pub(crate) fn retired_attribution_parents<'a>(
    all_records: &'a [GraphRecord],
    store_parents: &'a std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<&'a str, &'a str> {
    let mut parents: std::collections::BTreeMap<&str, &str> = store_parents
        .iter()
        .map(|(id, parent)| (id.as_str(), parent.as_str()))
        .collect();
    for record in all_records {
        if let GraphRecord::Edge {
            label: EdgeLabel::Contains | EdgeLabel::Defines | EdgeLabel::Imports,
            source,
            target,
            ..
        } = record
        {
            parents.entry(target.as_str()).or_insert(source.as_str());
        }
    }
    parents
}

/// The repository owning `record_id`, found by chasing `parents` until a
/// record the live index owns. Containment chains are short (symbol, file,
/// module, repository); the hop bound only guards a malformed store's cycle.
pub(crate) fn owner_through_parents<'a>(
    index: &'a query::RepositoryIndex,
    record_id: &str,
    parents: &std::collections::BTreeMap<&str, &str>,
) -> Option<&'a str> {
    const MAX_PARENT_HOPS: usize = 64;
    let mut anchor = record_id;
    for _ in 0..=MAX_PARENT_HOPS {
        if let Some(owner) = index.owner_of(anchor) {
            return Some(owner);
        }
        anchor = parents.get(anchor)?;
    }
    None
}

// ---------------------------------------------------------------------------
// linked design docs (issue #149)
// ---------------------------------------------------------------------------

/// One explicitly-linked design doc (ADR/PRD/Plan) surfaced by `query symbol`.
///
/// Carries the artifact record id, kind, repo-relative path, and BLAKE3
/// content hash — never body text.
#[derive(Serialize)]
pub(crate) struct DesignDocRow<'a> {
    record_id: &'a str,
    doc_kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    repo_relative_path: &'a str,
    content_hash: &'a str,
    relation: &'static str,
}

impl PrintText for DesignDocRow<'_> {
    fn as_text(&self) -> String {
        let title = self
            .title
            .map_or_else(|| "(untitled)".to_owned(), |t| format!("\"{t}\""));
        format!(
            "design-doc: {} ({}) @ {} [{}] blake3:{} {}",
            self.record_id,
            self.doc_kind,
            self.repo_relative_path,
            self.relation,
            self.content_hash,
            title
        )
    }
}

/// Prints the design docs explicitly linked to the matched symbols, after the
/// symbol rows. With no governing docs nothing prints: honest empty, never
/// fabricated.
fn print_linked_design_docs(
    records: &[GraphRecord],
    results: &[SymbolResult<'_>],
    format: OutputFormat,
) -> Result<()> {
    let symbol_ids: std::collections::BTreeSet<&str> =
        results.iter().map(|r| r.record_id).collect();
    let links = crate::doc_ingest::linked_design_docs(
        records,
        &symbol_ids,
        &std::collections::BTreeSet::new(),
    );
    for link in links {
        print_result(
            &DesignDocRow {
                record_id: link.record_id,
                doc_kind: link.doc_kind,
                title: link.title,
                repo_relative_path: link.repo_relative_path,
                content_hash: link.content_hash,
                relation: link.relation,
            },
            format,
        )?;
    }
    Ok(())
}

/// Narrows `results` to one owning Cargo package and stamps the containment
/// caveat on the surviving rows (issue #117).
///
/// Runs AFTER row projection and BEFORE the empty check, and never touches the
/// sort keys — so a scoped answer is an order-preserving subsequence of the
/// unscoped one. The selector was already validated against the corpus
/// catalog by `resolve_package_scope`, so reaching zero rows here means the
/// package genuinely owns no matching symbol (the lane's ordinary exit-2
/// no-match), never a typo.
pub(crate) fn retain_package_scope(results: &mut Vec<SymbolResult<'_>>, package: Option<&str>) {
    let Some(selector) = package else {
        return;
    };
    results.retain(|row| {
        // The manifest must enclose THIS row's path, so a forged pairing the
        // nearest-enclosing walk could never produce is not scopable.
        row.repo_relative_path
            .zip(row.crate_attribution)
            .and_then(|(path, attribution)| attribution.owning_package_for(path))
            .is_some_and(|(name, _)| name == selector)
    });
    for row in results {
        row.crate_attribution_disclaimer = Some(crate::cli::CRATE_ATTRIBUTION_DISCLAIMER);
    }
}

pub(crate) fn symbol_result<'a>(
    record: &'a GraphRecord,
    name: &str,
    index: &'a query::RepositoryIndex,
    diagnostics: &FileDiagnostics<'_, '_>,
) -> Option<SymbolResult<'a>> {
    if let GraphRecord::Node {
        kind: NodeKind::Symbol,
        name: node_name,
        ..
    } = record
        && node_name.as_deref() == Some(name)
    {
        symbol_row(record, index, diagnostics)
    } else {
        None
    }
}

/// Stamps the temporal `valid_time` on a `SymbolResult` from its record's
/// temporal metadata (issue #181). Called only by the temporal lanes
/// (`query symbol --at`/`--as-of`); ordinary current-state rows leave
/// `valid_time` absent.
pub(crate) fn stamp_valid_time<'a>(result: &mut SymbolResult<'a>, record: &'a GraphRecord) {
    if let GraphRecord::Node {
        temporal,
        valid_time,
        ..
    } = record
    {
        result.valid_time = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref());
    }
}

/// Builds a `SymbolResult` row for any `Symbol` node record, without a name
/// predicate. Shared by the exact-name (`query symbol`) and partial-name
/// (`query symbols`, issue #102) paths so both emit the same row shape.
pub(crate) fn symbol_row<'a>(
    record: &'a GraphRecord,
    index: &'a query::RepositoryIndex,
    diagnostics: &FileDiagnostics<'_, '_>,
) -> Option<SymbolResult<'a>> {
    let GraphRecord::Node {
        id,
        kind: NodeKind::Symbol,
        schema_version,
        name: node_name,
        repo_relative_path,
        span,
        visibility,
        signature,
        doc,
        temporal,
        ..
    } = record
    else {
        return None;
    };
    let repository_id = index.owner_of(id);
    Some(SymbolResult {
        record_id: id,
        schema_version: *schema_version,
        name: node_name.as_deref().unwrap_or(""),
        kind: "Symbol",
        repo_relative_path: repo_relative_path.as_deref(),
        span: *span,
        visibility: visibility.as_deref(),
        signature: signature.as_deref(),
        doc: doc.as_deref(),
        git_commit: temporal.as_ref().map(|t| t.git_commit.as_str()),
        // `valid_time` is stamped only by the temporal lanes (`--at`/`--as-of`,
        // issue #181): ordinary current-state rows do not carry it, keeping
        // their output and token cost unchanged.
        valid_time: None,
        // Only a claim the resolver could have produced is presentable, read
        // through the ONE record-level boundary the text render and the package
        // catalog also use, so no two surfaces can disagree about one record and
        // no future caller can inherit a weaker gate (issue #117). This row is
        // statically a `Symbol`, so the boundary's kind check is a no-op here —
        // it is the shared entry point that matters.
        crate_attribution: record.presentable_crate_attribution().map(|(a, _)| a),
        crate_attribution_disclaimer: None,
        repository_id,
        repository: repository_id.and_then(|repo| index.display_of(repo)),
        freshness: None,
        extraction_completeness: diagnostics
            .completeness(repo_relative_path.as_deref(), repository_id),
        diagnostics: None,
        corpus_mode: None,
        corpus_mode_source: None,
        corpus_disclaimer: None,
        role: record.role(),
        // Conditional-compilation gates (issue #190): the row IS the
        // symbol's record, so its gate chain rides along like every other
        // `eg query symbol` field. Absent for ungated symbols and for
        // records that predate issue #190 — never fabricated.
        cfg: record.cfg(),
        // Structural complexity (issue #162): the row IS the symbol's
        // record, so its score rides along like every other `eg query
        // symbol` field. Absent for non-callables and for records that
        // predate issue #162 — never fabricated.
        complexity: record.complexity(),
        // Answer completeness (issue #121): the shared constructor is the
        // exhaustive default — lanes that list every match keep it.
        // Selecting lanes (`--at`, `--as-of`) overwrite it after the pick.
        completeness: RowCompleteness::exhaustive(),
        status: None,
        deletion: None,
    })
}

// ---------------------------------------------------------------------------
// query symbols (partial-name pattern, issue #102)
// ---------------------------------------------------------------------------

/// Lists `Symbol` nodes whose name matches a substring or anchored `*`-glob
/// pattern against the structural store — no embedding model required.
///
/// Only `Symbol` node names are searched, so comments, string literals, and
/// doc text can never produce a match. Output is deterministic and
/// byte-stable: live rows sorted by `(repo_relative_path, span.start_line,
/// record_id)`, then deleted rows in the same order.
///
/// Corpus (issue #585, parity with `eg query symbol`, issue #456): `records`
/// is the corpus slice the caller resolved — over a `scan-history` store the
/// HEAD-anchored view by default (one HEAD row per live symbol), the full
/// union under `--all-history`. A matching symbol the current code no longer
/// has is never listed as live: it comes back once, after the live rows, as a
/// `status: "deleted"` row with a `deletion` basis. `all_records` is the whole
/// store (the corpus slice is exactly what drops a deleted symbol) and
/// `retired` what an embedded store's serving read drops: retired code nodes
/// and their attribution parents.
#[allow(clippy::too_many_arguments)]
pub(crate) fn query_symbols_matching<'a>(
    records: &'a [GraphRecord],
    all_records: &'a [GraphRecord],
    retired: &'a RetiredCode,
    pattern: &str,
    case_insensitive: bool,
    format: OutputFormat,
    index: &'a query::RepositoryIndex,
    selected_repo: Option<&str>,
    package: Option<&str>,
    corpus_mode: query::CorpusMode,
    corpus_mode_source: query::CorpusModeSource,
) -> Result<()> {
    let deleted = current_deleted_ids(records);
    let diagnostics = FileDiagnostics::build(records, index, &deleted);
    // Issue #472: targets of ACTIVE repository-eviction tombstones are suppressed
    // from this current-state lane, including their temporal snapshots. Ordinary
    // `forget` tombstones keep the issue #231 temporal exemption (the
    // `temporal: None` gate below) — only eviction tombstones suppress history.
    let evicted = crate::repo_evict::active_eviction_tombstoned_ids(records);
    let mut results: Vec<SymbolResult<'_>> = records
        .iter()
        .filter(|r| {
            if let GraphRecord::Node {
                id,
                temporal: Some(_),
                ..
            } = r
                && evicted.contains(id.as_str())
            {
                return false;
            }
            if let GraphRecord::Node {
                id, temporal: None, ..
            } = r
            {
                !deleted.contains(id.as_str())
            } else {
                true
            }
        })
        .filter(|r| {
            matches!(
                r,
                GraphRecord::Node {
                    kind: NodeKind::Symbol,
                    name: Some(node_name),
                    ..
                } if query::symbol_name_matches(pattern, node_name, case_insensitive)
            )
        })
        .filter_map(|r| symbol_row(r, index, &diagnostics))
        .collect();
    push_deleted_symbol_rows_matching(
        &mut results,
        all_records,
        retired,
        |name| query::symbol_name_matches(pattern, name, case_insensitive),
        index,
        corpus_mode,
    );
    if let Some(repo) = selected_repo {
        results.retain(|r| r.repository_id == Some(repo));
    }
    retain_package_scope(&mut results, package);

    if results.is_empty() {
        eprintln!("error: no match found for pattern `{pattern}`");
        std::process::exit(2);
    }

    // Live rows first, in their established order; deleted rows after them.
    results.sort_by_key(|r| {
        (
            r.status.is_some(),
            r.repo_relative_path,
            r.span.map(|s| s.start_line),
            r.record_id,
        )
    });
    stamp_symbol_corpus(&mut results, corpus_mode, corpus_mode_source);
    for result in &results {
        print_result(result, format)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// query symbol --at <commit>
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) fn query_symbol_at(
    records: &[GraphRecord],
    name: &str,
    prefix: &str,
    candidate: Option<&str>,
    format: OutputFormat,
    index: &query::RepositoryIndex,
    selected_repo: Option<&str>,
    package: Option<&str>,
    freshness_code: Option<&(String, &'static str)>,
    role: RoleFilter,
) -> Result<()> {
    // The ambiguity check is repository-scoped: a prefix that collides only
    // across the repository boundary is unambiguous within the selected repo.
    let matching_commits: std::collections::BTreeSet<&str> = records
        .iter()
        .filter(|r| {
            selected_repo.is_none_or(|repo| record_belongs_to_repo_for_commit_scan(r, index, repo))
        })
        .filter_map(|r| temporal_commit_if_prefix(r, prefix))
        .collect();

    if matching_commits.len() > 1 {
        eprintln!(
            "error: ambiguous commit prefix `{prefix}` matches {} commits",
            matching_commits.len()
        );
        std::process::exit(1);
    }

    let mut matches = query::symbols_at_commit(records, name, prefix);
    // Package scope narrows the CANDIDATES, before a single winner is chosen
    // (issue #117). Applying it afterwards would report "no match" for a symbol
    // that demonstrably exists in the requested package, purely because a
    // same-named symbol in another package sorted first.
    if let Some(selector) = package {
        matches.retain(|r| r.owning_package().map(|(name, _)| name) == Some(selector));
    }
    // Role scope (issue #238) likewise narrows candidates before the winner
    // is chosen: `--role test` must be able to select the test-named symbol
    // when a production same-named symbol would otherwise sort first.
    matches.retain(|r| role.matches(r.role().copied()));
    if let Some(repo) = selected_repo {
        matches.retain(|r| index.owner_of(r.id()) == Some(repo));
    } else {
        // Two clones of one history can share a commit SHA under distinct
        // repository identities: never pick one implicitly (issue #67).
        // Unattributed legacy rows form their own candidate group.
        let groups: std::collections::BTreeSet<Option<&str>> =
            matches.iter().map(|r| index.owner_of(r.id())).collect();
        if groups.len() > 1 {
            exit_ambiguous_repository(&groups);
        }
    }

    if matches.is_empty() {
        eprintln!("error: no match found for symbol `{name}` at commit `{prefix}`");
        std::process::exit(2);
    }
    // ADR 0007: two or more distinct symbol identities at the commit are
    // ambiguous — never the first by record ID. Package / role / repo scope
    // narrowed the candidates above, so they can disambiguate; `--candidate`
    // names one identity explicitly.
    let record = match query::select_single_identity(matches.clone(), candidate) {
        query::SingleIdentity::One(record) => record,
        query::SingleIdentity::Ambiguous(rows) => exit_ambiguous_symbol(name, &rows),
        query::SingleIdentity::NoCandidate => {
            exit_candidate_no_match(name, candidate.unwrap_or_default())
        }
    };
    // Issue #121: `--at` is a single-winner selection over the chosen
    // identity's versions at the commit — bind the candidate count before the
    // pick so the printed row can report what the selection narrowed.
    let candidates = matches.iter().filter(|r| r.id() == record.id()).count();
    let diagnostics = FileDiagnostics::build(records, index, &current_deleted_ids(records));
    if let Some(result) = symbol_result(record, name, index, &diagnostics) {
        // Candidates were already narrowed above; this stamps the
        // containment caveat on the surviving row.
        let mut scoped = vec![result];
        retain_package_scope(&mut scoped, package);
        let Some(mut result) = scoped.pop() else {
            eprintln!("error: no match found for symbol `{name}` at commit `{prefix}`");
            std::process::exit(2);
        };
        stamp_freshness(std::slice::from_mut(&mut result), freshness_code);
        // `--at` is a temporal lane (issue #181): stamp the valid-time
        // axis the selector resolved.
        stamp_valid_time(&mut result, record);
        // `--at` pins a single commit: the corpus is commit-pinned,
        // chosen by the selector (issue #427).
        stamp_symbol_corpus(
            std::slice::from_mut(&mut result),
            query::CorpusMode::CommitPinned,
            query::CorpusModeSource::Selector,
        );
        // Issue #121: one row was picked from `candidates` — the
        // stamp reports the selection, not a complete listing.
        result.completeness = RowCompleteness::single_winner(candidates);
        print_result(&result, format)?;
    }
    Ok(())
}

impl PrintText for SymbolResult<'_> {
    fn as_text(&self) -> String {
        use std::fmt::Write as _;
        // A repo-relative path is a real filesystem path, and on Unix that can
        // contain a newline or an ESC. Sanitize it for the TEXT render at the
        // same boundary the manifest citation below is sanitized at, so no row
        // can forge an output line or drive the reader's terminal. Never
        // truncated — a truncated path stops being a citation — and `--format
        // json` still carries the exact bytes.
        let path = self.repo_relative_path.map_or_else(
            || "(unknown)".to_owned(),
            crate::embeddings::sanitized_handle,
        );
        let line = self.span.map_or(0, |s| s.start_line);
        let commit = self.git_commit.map_or(String::new(), |c| format!(" [{c}]"));
        let freshness = self
            .freshness
            .map_or(String::new(), |code| format!(" (freshness: {code})"));
        let completeness = format!(" (extraction: {})", self.extraction_completeness);
        let mut text = format!(
            "{} ({}) @ {path}:{line}{commit}{freshness}{completeness}",
            self.name, self.kind
        );
        if let Some(deletion) = &self.deletion {
            let _ = write!(text, "\n  status: DELETED ({})", deletion.basis.as_str());
            if let Some(sha) = &deletion.deleted_in_commit {
                let at = deletion
                    .deleted_at
                    .as_deref()
                    .map_or(String::new(), |t| format!(" at {t}"));
                let _ = write!(text, "\n  deleted in commit: {sha}{at}");
            }
            if let Some(sha) = &deletion.scanned_head_commit {
                let _ = write!(text, "\n  retired by refresh of the tree on: {sha}");
            }
            if let Some(tombstone) = &deletion.tombstone_record_id {
                let _ = write!(text, "\n  tombstone: {tombstone}");
            }
        }
        if let Some(visibility) = self.visibility {
            let _ = write!(text, "\n  visibility: {visibility}");
        }
        if let Some(signature) = self.signature {
            let _ = write!(text, "\n  signature: {signature}");
        }
        if let Some(doc) = self.doc {
            let _ = write!(text, "\n  doc: {doc}");
        }
        // Test-vs-production role (issue #238). An ABSENT field prints
        // NOTHING: the record predates issue #238, so its role is unknown,
        // and rendering "production" would fabricate a negative fact.
        if let Some(role) = self.role {
            let _ = write!(text, "\n  role: {}", role.as_str());
        }
        // Conditional-compilation gates (issue #190). An ABSENT field prints
        // NOTHING: the record predates issue #190 or the item is ungated, and
        // rendering a gate would fabricate a compilation fact. The chain
        // reads outermost gate first; the ` && ` join mirrors the conjunction
        // semantics — the JSON array is authoritative.
        if let Some(gates) = self.cfg {
            let _ = write!(text, "\n  cfg: {}", gates.join(" && "));
        }
        // Structural complexity (issue #162). An ABSENT field prints
        // NOTHING: the record predates issue #162 or the symbol is not a
        // callable, so its score is unknown/inapplicable, and rendering a
        // minimum would fabricate a code fact.
        if let Some(score) = self.complexity {
            let _ = write!(text, "\n  complexity: {score}");
        }
        // Owning Cargo package (issue #117). An ABSENT field prints NOTHING:
        // the record predates issue #117, so its attribution is unknown, and
        // rendering "unattributed" would fabricate a negative fact.
        //
        // BOTH branches read through a checked accessor rather than the raw
        // fields, because a value read back from a store or a graph is
        // operator-controlled and BOTH renders are claims. `owning_package`
        // refuses an ownership claim the resolver could not have produced;
        // `proven_unattributed_reason` refuses the negative one, which is
        // equally a fact — "provably no owner" is exactly what this feature's
        // absent-vs-unattributed contract says an absent field must NOT be read
        // as. A value failing either check prints nothing at all.
        if let Some(attribution) = self.crate_attribution {
            if let Some((name, manifest)) = self
                .repo_relative_path
                .and_then(|path| attribution.owning_package_for(path))
            {
                // The manifest path is a real filesystem path, and on Unix that
                // can contain a newline or an ESC — so the RENDER is what keeps
                // one row to one line, not a producer-side refusal to record
                // the fact. Sanitized, never truncated: a truncated handle
                // stops being a citation. The package NAME needs no such pass,
                // being charset-gated by `package_name_is_valid` at both the
                // production and read-back checks.
                let manifest = crate::embeddings::sanitized_handle(manifest);
                let _ = write!(text, "\n  package: {name} ({manifest})");
            } else if let Some(reason) = self
                .repo_relative_path
                .and_then(|path| attribution.proven_unattributed_reason_for(path))
            {
                let _ = write!(text, "\n  package: (unattributed: {})", reason.as_str());
            }
        }
        text
    }
}
