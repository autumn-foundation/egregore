use super::*;

/// `--by` values for `eg query load-bearing`.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum LoadBearingBy {
    /// `lines x fan_in_files` (default).
    #[default]
    Load,
    /// The file's last line.
    Lines,
    /// The file's end byte.
    Bytes,
    /// Live symbols defined in the file.
    Symbols,
    /// Distinct dependent files.
    FanIn,
}

impl From<LoadBearingBy> for query::LoadBearingSort {
    fn from(by: LoadBearingBy) -> Self {
        match by {
            LoadBearingBy::Load => Self::Load,
            LoadBearingBy::Lines => Self::Lines,
            LoadBearingBy::Bytes => Self::Bytes,
            LoadBearingBy::Symbols => Self::Symbols,
            LoadBearingBy::FanIn => Self::FanIn,
        }
    }
}

/// Prints the `invalid_limit` diagnostic on stdout and exits 1 when a bound
/// is out of range.
pub(super) fn check_bound(flag: &str, value: usize, min: usize, max: usize) {
    if (min..=max).contains(&value) {
        return;
    }
    let envelope = serde_json::json!({
        "ok": false,
        "error": {
            "code": "invalid_limit",
            "flag": flag,
            "value": value,
            "min": min,
            "max": max,
            "message": format!("{flag} must be between {min} and {max}"),
        },
    });
    println!("{envelope}");
    std::process::exit(1);
}

/// `eg query load-bearing`: rank files by lines x distinct dependent files.
///
/// Current-state lane: HEAD-anchored by default over a scan-history store
/// (issue #427), `--all-history` reads the union.
///
/// Exit codes: `0` on an answer; `1` on an out-of-range bound or conflicting
/// corpus flags; `2` when no live `File` node is in scope.
pub(crate) fn query_load_bearing_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::LoadBearingOptions<'_>,
    at_head: bool,
    all_history: bool,
    format: OutputFormat,
) -> Result<()> {
    check_bound("--limit", options.limit, 1, query::LOAD_BEARING_MAX_LIMIT);
    check_bound(
        "--dependents-per-row",
        options.dependents_per_row,
        0,
        query::LOAD_BEARING_MAX_DEPENDENTS_PER_ROW,
    );
    let (corpus_mode, corpus_mode_source, head_view) =
        resolve_current_state_corpus(records, index, false, at_head, all_history)?;
    // `head_view` keeps every version of an ID that has a HEAD version; the
    // lane keeps the last version per ID, so collapse to the HEAD-stamped
    // versions themselves (same reasoning as drift-reach).
    let head_versions: Option<Vec<GraphRecord>> = head_view.as_deref().map(|view| {
        query::head_current_versions(view, index)
            .into_iter()
            .cloned()
            .collect()
    });
    let walk: &[GraphRecord] = head_versions.as_deref().unwrap_or(records);

    match query::load_bearing_files(walk, index, options) {
        Ok(answer) => {
            match format {
                OutputFormat::Json => {
                    #[derive(serde::Serialize)]
                    struct Resp<'a> {
                        ok: bool,
                        corpus_mode: &'a str,
                        corpus_mode_source: &'a str,
                        corpus_disclaimer: &'a str,
                        #[serde(flatten)]
                        answer: &'a query::LoadBearing,
                    }
                    let output = serde_json::to_string(&Resp {
                        ok: true,
                        corpus_mode: corpus_mode.as_str(),
                        corpus_mode_source: corpus_mode_source.as_str(),
                        corpus_disclaimer: corpus_mode.disclaimer(),
                        answer: &answer,
                    })
                    .context("failed to serialize load-bearing answer")?;
                    println!("{output}");
                }
                OutputFormat::Text => print_load_bearing_text(&answer, corpus_mode.as_str()),
            }
            Ok(())
        }
        Err(err) => {
            let envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            println!("{}", serde_json::to_string(&envelope)?);
            std::process::exit(err.exit_code());
        }
    }
}

/// Human-readable form: one line per ranked file plus its top dependents.
fn print_load_bearing_text(answer: &query::LoadBearing, corpus_mode: &str) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    println!(
        "load-bearing: {} of {} file(s){} by {}; {} without span; corpus={}",
        answer.returned_file_count,
        answer.total_file_count,
        truncated,
        answer.ranking_basis,
        answer.files_without_span,
        corpus_mode
    );
    println!("note: {}", answer.disclaimer);
    for row in &answer.files {
        let dependents: Vec<String> = row
            .top_dependents
            .iter()
            .map(|d| {
                format!(
                    "{}({})",
                    crate::embeddings::sanitized_handle(&d.repo_relative_path),
                    d.edges
                )
            })
            .collect();
        println!(
            "#{} {} load={} lines={} bytes={} symbols={} fan_in_files={} fan_in_edges={} ({}){}",
            row.rank,
            crate::embeddings::sanitized_handle(&row.repo_relative_path),
            row.load,
            row.lines,
            row.bytes,
            row.symbol_count,
            row.fan_in_files,
            row.fan_in_edges,
            crate::embeddings::sanitized_handle(&row.file_record_id),
            if dependents.is_empty() {
                String::new()
            } else {
                format!(" <- {}", dependents.join(", "))
            }
        );
    }
}
