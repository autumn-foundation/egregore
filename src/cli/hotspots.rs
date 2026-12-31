use super::*;

/// Runs `eg query hotspots`: rank live callables by body changes x structural
/// complexity over a `scan-history` temporal store.
///
/// The JSON envelope is one line, and the ranking is byte-identical across
/// repeated runs on unchanged history.
pub(crate) fn query_hotspots_cmd(
    records: &[GraphRecord],
    repo_id: Option<&str>,
    limit: usize,
    format: OutputFormat,
) -> Result<()> {
    let report = match query::symbol_hotspots_held(records, &held_snapshots(), repo_id, limit) {
        Ok(report) => report,
        Err(err) => {
            let code = match err {
                query::HotspotError::NoHistory => "no_history",
                query::HotspotError::NoMatch => "no_match",
            };
            hotspots_error_exit(&err, code, format);
        }
    };
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": report });
            println!("{}", history_window::to_json(&envelope)?);
        }
        OutputFormat::Text => {
            println!(
                "Hotspots: body changes x structural complexity, hottest first \
                 (measured at the current commit, never wall-clock)"
            );
            for anchor in &report.anchors {
                let scope = anchor
                    .repository
                    .as_deref()
                    .or(anchor.repository_id.as_deref())
                    .unwrap_or("(unattributed)");
                let line = format!(
                    "anchor {} [{scope}]{}",
                    anchor.commit_sha,
                    history_window::off_line_note(anchor.off_line_commit_count)
                );
                println!("{}", crate::embeddings::sanitized_handle(&line));
            }
            for row in &report.symbols {
                let span = row.span.map_or_else(
                    || "no-span".to_owned(),
                    |s| format!("{}-{}", s.start_line, s.end_line),
                );
                // Paths and qualified names carry repository content:
                // neutralize control characters.
                let line = format!(
                    "{}. {}:{} {} score={} changes={} complexity={} ({:+}) last_change={} ({})",
                    row.rank,
                    row.repo_relative_path,
                    span,
                    row.symbol_name,
                    row.hotspot_score,
                    row.change_count,
                    row.complexity,
                    row.complexity_growth,
                    row.last_change_commit,
                    row.record_id
                );
                println!("{}", crate::embeddings::sanitized_handle(&line));
            }
            if report.truncated {
                println!(
                    "truncated: showing {} of {} symbols (raise --limit, max {})",
                    report.returned_symbol_count,
                    report.total_symbol_count,
                    query::HOTSPOTS_MAX_LIMIT
                );
            }
            println!(
                "corpus: {}",
                history_window::corpus_label(report.corpus_mode)
            );
            history_window::print_text();
            println!("{}", report.disclaimer);
        }
    }
    Ok(())
}

/// Prints the stable hotspots error envelope and exits 2 (nothing to rank).
fn hotspots_error_exit(err: &query::HotspotError, code: &str, format: OutputFormat) -> ! {
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({
                "ok": false,
                "error": { "code": code, "message": err.to_string() }
            });
            println!(
                "{}",
                history_window::to_json(&envelope).expect("error envelope must serialize")
            );
        }
        OutputFormat::Text => {
            eprintln!("Error: {err}");
            history_window::eprint_text();
        }
    }
    std::process::exit(2);
}
