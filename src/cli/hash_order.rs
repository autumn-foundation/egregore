use super::*;

/// `eg query hash-order`: where hash iteration order can reach a result.
///
/// Exit codes: `0` on an answer, `1` when `--from` is ambiguous, `2` on a
/// typed absence.
pub(crate) fn query_hash_order_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::HashOrderOptions<'_>,
    format: OutputFormat,
) -> Result<()> {
    let report = match query::hash_order(records, index, options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::HashOrderError::AmbiguousSymbol { candidates, .. } => {
                    envelope["error"]["candidates"] = serde_json::json!(candidates);
                }
                query::HashOrderError::SymbolNotFound { handle } => {
                    add_name_suggestions(&mut envelope, records, handle, index, options.repo);
                }
                query::HashOrderError::NoHashOrder {
                    settled_count,
                    unclear_count,
                    test_site_count,
                    unproven_site_count,
                    depth_capped,
                } => {
                    envelope["error"]["settled_count"] = (*settled_count).into();
                    envelope["error"]["unclear_count"] = (*unclear_count).into();
                    envelope["error"]["test_site_count"] = (*test_site_count).into();
                    envelope["error"]["unproven_site_count"] = (*unproven_site_count).into();
                    envelope["error"]["depth_capped"] = (*depth_capped).into();
                }
                query::HashOrderError::NoRustFunctions
                | query::HashOrderError::ScopeNotFound { .. } => {}
            }
            println!("{envelope}");
            std::process::exit(err.exit_code());
        }
    };
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": report });
            println!(
                "{}",
                serde_json::to_string(&envelope)
                    .context("failed to serialize hash-order answer")?
            );
        }
        OutputFormat::Text => print_hash_order_text(&report),
    }
    Ok(())
}

/// Human-readable form: one line per row, plus its call chain under `--from`.
fn print_hash_order_text(report: &query::HashOrderReport) {
    println!(
        "hash-order: {} iteration(s) can expose hash order, {} unclear, {} settled",
        report.exposed_count, report.unclear_count, report.settled_count
    );
    if let Some(from) = &report.from {
        let capped = if from.depth_capped {
            " (stopped at --max-depth: more may be reachable)"
        } else {
            ""
        };
        text_line!(
            "reached from {} ({}): {} function(s) within {} hops{capped}; {}",
            from.symbol_name,
            from.record_id,
            from.reached_function_count,
            from.max_depth,
            from.traversal
        );
    }
    for row in &report.rows {
        let collection = row.collection.as_deref().unwrap_or("(expression)");
        let iteration = match row.iterated_by {
            "for" => format!("for .. in {collection}"),
            "extend" => format!("extend({collection})"),
            method => format!("{collection}.{method}()"),
        };
        let line = row
            .span
            .map_or_else(|| "no-span".to_owned(), |span| span.start_line.to_string());
        let test = if row.role == Some("test") {
            " [test]"
        } else {
            ""
        };
        text_line!(
            "{} {}: {iteration} [{}, by {}] in {}{test} {}:{line} (function start) #{} ({})",
            row.verdict,
            row.order_use,
            row.collection_type,
            row.type_basis,
            row.symbol_name,
            row.repo_relative_path,
            row.site_ordinal,
            row.record_id
        );
        if let Some(reach) = &row.reach {
            let chain = reach
                .witness
                .iter()
                .map(|step| step.symbol_name.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            text_line!("   hop {} {}: {chain}", reach.hop, reach.path_resolution);
        }
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::HASH_ORDER_MAX_LIMIT
        );
    }
    println!(
        "left out: {} iteration(s) in test code, {} whose type no import proves, {} unreadable \
         function(s)",
        report.test_site_count, report.unproven_site_count, report.unreadable_function_count
    );
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}
