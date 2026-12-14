use super::*;

/// `eg query hot-paths`: span signatures by p95, error rate or count.
///
/// Exit codes: `0` on an answer, `1` on a bad option or a malformed range,
/// `2` when the scope holds no span bucket or a range names a revision that
/// no span carries.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per CLI flag of the lane"
)]
pub(crate) fn query_hot_paths_cmd(
    records: &[GraphRecord],
    repo_scope: Option<&str>,
    under: Option<&str>,
    hours: u32,
    sort: query::HotPathsSort,
    range: Option<&str>,
    limit: usize,
    format: OutputFormat,
) -> Result<()> {
    let range = match range.map(|text| text.split_once("..")) {
        None => None,
        Some(Some(pair)) => Some(pair),
        Some(None) => fail(&query::HotPathsError::MalformedRange)?,
    };
    let options = query::HotPathsOptions {
        repo_scope,
        under,
        hours,
        sort,
        limit,
        range,
    };
    match query::hot_paths(records, &options) {
        Ok(answer) => {
            match format {
                OutputFormat::Json => {
                    #[derive(serde::Serialize)]
                    struct Resp<'a> {
                        ok: bool,
                        #[serde(flatten)]
                        answer: &'a query::HotPaths,
                    }
                    let output = serde_json::to_string(&Resp {
                        ok: true,
                        answer: &answer,
                    })
                    .context("failed to serialize hot-paths answer")?;
                    println!("{output}");
                }
                OutputFormat::Text => print_hot_paths_text(&answer),
            }
            Ok(())
        }
        Err(error) => fail(&error),
    }
}

/// Prints the error envelope and exits with its code.
fn fail<T>(error: &query::HotPathsError) -> Result<T> {
    let exit_code = match error {
        query::HotPathsError::NoSpans | query::HotPathsError::UnknownRevision { .. } => 2,
        query::HotPathsError::InvalidLimit
        | query::HotPathsError::InvalidHours
        | query::HotPathsError::MalformedRange => 1,
    };
    let envelope = serde_json::json!({
        "ok": false,
        "error": error,
        "message": error.to_string(),
    });
    println!("{}", serde_json::to_string(&envelope)?);
    std::process::exit(exit_code);
}

fn stats_text(stats: &query::HotPathStats) -> String {
    format!(
        "count={} errors={} rate={} p95<={} max={}",
        stats.count,
        stats.errors,
        stats.error_rate.as_deref().unwrap_or("-"),
        stats
            .p95_us_at_most
            .map_or_else(|| "-".to_owned(), |us| format!("{us}us")),
        stats.max_us
    )
}

/// Human-readable form: one line per row, the base beside it in a range.
fn print_hot_paths_text(answer: &query::HotPaths) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    match (&answer.window_end_hour, answer.window_hours) {
        (Some(end), Some(hours)) => println!(
            "hot-paths: {} row(s){truncated}, {hours} h ending {end}",
            answer.total_rows
        ),
        _ => println!(
            "hot-paths: {} row(s){truncated}, {}..{}",
            answer.total_rows,
            answer.base_revision.as_deref().unwrap_or("?"),
            answer.head_revision.as_deref().unwrap_or("?")
        ),
    }
    println!("note: {}", answer.disclaimer);
    for row in &answer.rows {
        let location = match (&row.code_path, row.code_line, &row.code_function) {
            (Some(path), Some(line), _) => {
                format!("{}:{line}", crate::embeddings::sanitized_handle(path))
            }
            (_, _, Some(function)) => crate::embeddings::sanitized_handle(function),
            _ => "-".to_owned(),
        };
        println!(
            "{} {} @ {location} [{} {}] {}",
            crate::embeddings::sanitized_handle(&row.service),
            crate::embeddings::sanitized_handle(&row.name),
            row.target.resolution,
            row.target.basis.as_str(),
            stats_text(&row.stats)
        );
        if let Some(base) = &row.base {
            println!("  base {}", stats_text(base));
        }
    }
    for diagnostic in &answer.diagnostics {
        println!("diagnostic: {diagnostic}");
    }
}
