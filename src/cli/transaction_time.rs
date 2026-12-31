use super::*;

// ---------------------------------------------------------------------------
// query symbol --tx-as-of <instant> (issue #66)
// ---------------------------------------------------------------------------

/// A single transaction-time query result row.
///
/// Carries only redaction-safe handles (AC8): record ID, schema version, trust
/// and domain class, valid-time fields, the transaction-time handle, and a
/// citable source handle (`repo_relative_path` + `span`). No summaries, bodies,
/// or raw payloads are emitted.
#[derive(Serialize)]
pub(crate) struct TxSymbolRow<'a> {
    record_id: &'a str,
    schema_version: u32,
    name: &'a str,
    kind: &'static str,
    domain: &'a str,
    trust_class: &'static str,
    repo_relative_path: Option<&'a str>,
    span: Option<SourceSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_commit: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_time: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_time_source: Option<&'a str>,
    transaction_time: &'a str,
    /// Stable `Repository` record ID owning this row; absent when the store
    /// carries no repository topology for the record (legacy graphs).
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_id: Option<&'a str>,
    /// Human-usable repository identity handle (e.g. `owner/name`).
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<&'a str>,
    extraction_completeness: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostics: Option<Vec<DiagnosticRef<'a>>>,
    /// Test-vs-production role of the row's record (issue #238). Omitted for
    /// records that predate issue #238 (role unknown, never fabricated).
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'a crate::ir::SymbolRole>,
    /// Conditional-compilation gate chain (issue #190): the normalized
    /// `#[cfg(...)]` / `#[cfg_attr(...)]` predicates lexically gating the
    /// row's record, outermost gate first. Omitted for records that predate
    /// issue #190 or are ungated (unknown-or-absent, never fabricated).
    #[serde(skip_serializing_if = "Option::is_none")]
    cfg: Option<&'a Vec<String>>,
}

/// Response envelope for `eg query symbol --tx-as-of`.
#[derive(Serialize)]
pub(crate) struct TxSymbolEnvelope<'a> {
    ok: bool,
    verb: &'static str,
    name: &'a str,
    tx_as_of: &'a str,
    // Always serialized (as `null` when no valid-time axis) so the JSON schema
    // matches the write path path and the documented envelope.
    as_of: Option<&'a str>,
    snapshot: &'a str,
    records: Vec<TxSymbolRow<'a>>,
    diagnostics: Vec<query::TxDiagnostic>,
    page: TxPage,
}

#[derive(Serialize)]
pub(crate) struct TxPage {
    cursor: Option<()>,
    has_more: bool,
    returned: usize,
}

/// Builds a redaction-safe result row from a selected Symbol record.
pub(crate) fn tx_symbol_row<'a>(
    record: &'a GraphRecord,
    index: &'a query::RepositoryIndex,
    diagnostics: &FileDiagnostics<'_, '_>,
) -> Option<TxSymbolRow<'a>> {
    let GraphRecord::Node {
        id,
        kind: NodeKind::Symbol,
        schema_version,
        name,
        repo_relative_path,
        span,
        temporal,
        valid_time,
        valid_time_source,
        domain,
        ..
    } = record
    else {
        return None;
    };
    // Prefer the explicit node `domain` field; otherwise fall back to the
    // kind-derived domain (a `'static str`).
    let domain_str = domain
        .as_deref()
        .unwrap_or_else(|| crate::schema_version::domain_for_node_kind("Symbol"));
    let repository_id = index.owner_of(id);
    Some(TxSymbolRow {
        record_id: id,
        schema_version: *schema_version,
        name: name.as_deref().unwrap_or(""),
        kind: "Symbol",
        domain: domain_str,
        trust_class: trust_class_for(record),
        repo_relative_path: repo_relative_path.as_deref(),
        span: *span,
        git_commit: temporal.as_ref().map(|t| t.git_commit.as_str()),
        valid_time: temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref()),
        valid_time_source: temporal
            .as_ref()
            .and_then(|t| t.valid_time_source.as_deref())
            .or(valid_time_source.as_deref()),
        transaction_time: query::record_transaction_time(record).unwrap_or(""),
        repository_id,
        repository: repository_id.and_then(|repo| index.display_of(repo)),
        extraction_completeness: diagnostics
            .completeness(repo_relative_path.as_deref(), repository_id),
        diagnostics: None,
        role: record.role(),
        // Conditional-compilation gates (issue #190): the row IS the
        // symbol's record, so its gate chain rides along like every other
        // `eg query symbol` field. Absent for ungated symbols and for
        // records that predate issue #190 — never fabricated.
        cfg: record.cfg(),
    })
}

/// Prints a `{ "ok": false, "error": { code, message } }` envelope to stdout.
pub(crate) fn print_tx_error(code: &str, message: &str) -> Result<()> {
    let envelope = serde_json::json!({
        "ok": false,
        "error": { "code": code, "message": message }
    });
    println!("{}", serde_json::to_string(&envelope)?);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn query_symbol_tx_as_of(
    records: &[GraphRecord],
    name: &str,
    tx_as_of: &str,
    as_of: Option<&str>,
    format: OutputFormat,
    index: &query::RepositoryIndex,
    selected_repo: Option<&str>,
    role: RoleFilter,
) -> Result<()> {
    // Repository scope applies to the record set BEFORE temporal resolution,
    // not to the row list afterwards: a forked repository's descendant commits
    // must not drive this repository's removal or supersession logic
    // (issue #67). Store-wide transaction bounds stay global so out-of-range
    // diagnostics keep reflecting the whole store.
    let scoped_records: Vec<GraphRecord> = selected_repo
        .map(|repo| {
            records
                .iter()
                .filter(|r| {
                    matches!(r, GraphRecord::Node { .. }) && index.owner_of(r.id()) == Some(repo)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // The CLI loads the entire `--graph` file, so the unscoped store-wide
    // range is just the full record set: pass `None` to let the resolver
    // derive it.
    let (effective_records, store_bounds) = if selected_repo.is_some() {
        (
            scoped_records.as_slice(),
            query::store_transaction_bounds(records),
        )
    } else {
        (records, None)
    };
    match query::symbol_as_of_transaction_time(
        effective_records,
        name,
        tx_as_of,
        as_of,
        store_bounds,
    ) {
        Err(err) => {
            print_tx_error(&err.code, &err.message)?;
            std::process::exit(1);
        }
        Ok(result) => {
            let diagnostics = FileDiagnostics::build(records, index, &current_deleted_ids(records));
            // Role scope (issue #238) narrows the projected rows, order
            // preserved; unknown roles survive only `RoleFilter::All`. A
            // filter that empties the answer is the lane's no-match, reported
            // through the same error envelope the resolver uses (exit 1).
            let projected: Vec<TxSymbolRow<'_>> = result
                .records
                .iter()
                .filter_map(|r| tx_symbol_row(r, index, &diagnostics))
                .collect();
            let projected_count = projected.len();
            let rows: Vec<TxSymbolRow<'_>> = projected
                .into_iter()
                .filter(|row| role.matches(row.role.copied()))
                .collect();
            // Only a role filter that EMPTIES a non-empty answer is the
            // no-match; an answer that was already empty (e.g. an instant
            // before the first transaction) keeps its structured envelope and
            // diagnostics.
            if rows.is_empty() && projected_count > 0 {
                print_tx_error(
                    "no_named_symbol",
                    &format!(
                        "no match found for symbol `{name}` with role `{}`",
                        role.as_str()
                    ),
                )?;
                std::process::exit(1);
            }
            let envelope = TxSymbolEnvelope {
                ok: true,
                verb: "symbol",
                name,
                tx_as_of,
                as_of,
                // The view's transaction-time handle is the requested instant.
                snapshot: tx_as_of,
                page: TxPage {
                    cursor: None,
                    has_more: false,
                    returned: rows.len(),
                },
                records: rows,
                diagnostics: result.diagnostics,
            };
            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string(&envelope)?);
                }
                OutputFormat::Text => {
                    for row in &envelope.records {
                        let path = row.repo_relative_path.unwrap_or("(unknown)");
                        let line = row.span.map_or(0, |s| s.start_line);
                        let role_suffix = row
                            .role
                            .map_or(String::new(), |r| format!(" [{}]", r.as_str()));
                        text_line!(
                            "{} (Symbol) @ {path}:{line} tx={}{role_suffix}",
                            row.name,
                            row.transaction_time
                        );
                    }
                    for diag in &envelope.diagnostics {
                        text_line!("# {}: {}", diag.code, diag.message);
                    }
                }
            }
        }
    }
    Ok(())
}
