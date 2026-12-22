use super::*;

/// Runs `eg query unsafe-reach`: rank public entry points by the `unsafe`
/// sites their outbound call closure reaches, safe wrappers first.
///
/// The JSON envelope is one line, byte-identical across repeated runs on an
/// unchanged graph.
pub(crate) fn query_unsafe_reach_cmd(
    records: &[GraphRecord],
    repo_id: Option<&str>,
    max_depth: usize,
    include_ambiguous: bool,
    limit: usize,
    format: OutputFormat,
) -> Result<()> {
    let index = query::RepositoryIndex::build(records);
    let options = query::UnsafeReachOptions {
        repo: repo_id,
        max_depth,
        include_ambiguous,
        limit,
    };
    let report = match query::unsafe_reach(records, &index, &options) {
        Ok(report) => report,
        Err(err) => unsafe_reach_error_exit(&err, format),
    };
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": report });
            println!("{}", history_window::to_json(&envelope)?);
        }
        OutputFormat::Text => print_unsafe_reach_text(&report),
    }
    Ok(())
}

fn print_unsafe_reach_text(report: &query::UnsafeReachReport) {
    println!(
        "Unsafe reach: public entry points by reachable unsafe sites, safe wrappers first \
         ({}, max depth {})",
        report.traversal, report.max_depth
    );
    println!(
        "entry points: {} ({} safe wrappers, {} unsafe APIs, {} clean within the bound); \
         sites: {} ({} unreached, {} at top level, {} unsafe impl not walked)",
        report.entry_point_count,
        report.safe_wrapper_count,
        report.unsafe_api_count,
        report.clean_entry_point_count,
        report.site_count,
        report.unreached_site_count,
        report.unattributed_site_count,
        report.impl_site_count
    );
    for row in &report.rows {
        let span = row
            .span
            .map_or_else(|| "no-span".to_owned(), |s| s.start_line.to_string());
        let kinds = row
            .site_kinds
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        let capped = if row.depth_capped {
            " (depth capped)"
        } else {
            ""
        };
        // Paths and names carry repository content: neutralize control
        // characters before they reach the terminal.
        let line = format!(
            "{}. {} [{} {}] {}:{} sites={} direct={} nearest_hop={} {} {}{} ({})",
            row.rank,
            row.api_path,
            row.entry_safety,
            row.entry_basis,
            row.repo_relative_path,
            span,
            row.reachable_site_count,
            row.direct_site_count,
            row.nearest_hop,
            kinds,
            row.path_resolution,
            capped,
            row.record_id
        );
        println!("{}", crate::embeddings::sanitized_handle(&line));
        let chain = row
            .witness
            .iter()
            .map(|step| step.symbol_name.as_str())
            .collect::<Vec<_>>()
            .join(" -> ");
        let site_line = row
            .nearest_site
            .span
            .map_or_else(|| "no-span".to_owned(), |s| s.start_line.to_string());
        let witness = format!(
            "   via {chain} => unsafe {} at {}:{}",
            row.nearest_site.category, row.nearest_site.repo_relative_path, site_line
        );
        println!("{}", crate::embeddings::sanitized_handle(&witness));
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} entry points (raise --limit, max {})",
            report.returned_row_count,
            report.exposed_entry_point_count,
            query::UNSAFE_REACH_MAX_LIMIT
        );
    }
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}

/// Prints the stable unsafe-reach error envelope and exits 2 (typed absence).
fn unsafe_reach_error_exit(err: &query::UnsafeReachError, format: OutputFormat) -> ! {
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() }
            });
            println!("{envelope}");
        }
        OutputFormat::Text => eprintln!("Error: {err}"),
    }
    std::process::exit(2);
}
