use super::*;

/// Runs `eg query clones` (issue #216): group exact-duplicate Rust symbol
/// bodies into citable clone classes.
///
/// The JSON envelope is emitted as a single line so machine consumers keep the
/// one-JSON-object-per-line contract from `docs/cli/query.md`, and classes are
/// byte-identical across repeated runs on an unchanged store.
pub(crate) fn query_clones_cmd(
    records: &[GraphRecord],
    repo_id: Option<&str>,
    min_size: usize,
    limit: usize,
    format: OutputFormat,
) -> Result<()> {
    let report = query::clone_classes(records, repo_id, min_size, limit);
    print_clone_classes_report(&report, format)
}

/// Prints a [`query::CloneClassReport`] in the requested format.
pub(crate) fn print_clone_classes_report(
    report: &query::CloneClassReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({
                "ok": true,
                "result": report,
            });
            println!("{}", serde_json::to_string(&envelope)?);
        }
        OutputFormat::Text => {
            if report.classes.is_empty() {
                text_line!(
                    "No clone classes ({}).",
                    report.empty_reason.as_deref().unwrap_or("empty")
                );
            }
            for class in &report.classes {
                text_line!("clone class {}: {} members", class.content_hash, class.size);
                for member in &class.members {
                    text_line!(
                        "  {} {} @ {}:{}-{}",
                        member.record_id,
                        member.qualified_name,
                        member.repo_relative_path,
                        member.span.start_line,
                        member.span.end_line
                    );
                }
            }
            if report.truncated {
                text_line!(
                    "truncated: showing {} of {} classes (raise --limit, max {})",
                    report.returned_class_count,
                    report.total_class_count,
                    query::CLONES_MAX_LIMIT
                );
            }
        }
    }
    Ok(())
}
