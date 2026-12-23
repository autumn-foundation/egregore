use super::*;

/// `--by` values for `eg query stability`.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum StabilityBy {
    /// Distance from the main sequence, largest first (default).
    #[default]
    Distance,
    /// Instability, most stable first.
    Instability,
    /// Distinct dependent files.
    FanIn,
    /// Distinct depended-on files.
    FanOut,
    /// Distinct less-stable files depended on.
    SdpViolations,
}

impl From<StabilityBy> for query::StabilitySort {
    fn from(by: StabilityBy) -> Self {
        match by {
            StabilityBy::Distance => Self::Distance,
            StabilityBy::Instability => Self::Instability,
            StabilityBy::FanIn => Self::FanIn,
            StabilityBy::FanOut => Self::FanOut,
            StabilityBy::SdpViolations => Self::SdpViolations,
        }
    }
}

/// `eg query stability`: Martin's instability, abstractness and distance
/// from the main sequence per file, plus Stable Dependencies violations.
///
/// Current-state lane: HEAD-anchored by default over a scan-history store,
/// `--all-history` reads the union.
///
/// Exit codes: `0` on an answer; `1` on an out-of-range bound or conflicting
/// corpus flags; `2` when no live `File` node is in scope.
pub(crate) fn query_stability_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::StabilityOptions<'_>,
    at_head: bool,
    all_history: bool,
    format: OutputFormat,
) -> Result<()> {
    check_bound("--limit", options.limit, 1, query::STABILITY_MAX_LIMIT);
    check_bound(
        "--violations-limit",
        options.violations_limit,
        0,
        query::STABILITY_MAX_VIOLATIONS_LIMIT,
    );
    check_bound(
        "--zone-distance",
        options.zone_distance_permille as usize,
        1,
        query::STABILITY_MAX_ZONE_DISTANCE as usize,
    );
    let (corpus_mode, corpus_mode_source, head_view) =
        resolve_current_state_corpus(records, index, false, at_head, all_history)?;
    let walk: &[GraphRecord] = head_view.as_deref().unwrap_or(records);

    match query::stability_files(walk, index, options) {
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
                        answer: &'a query::Stability,
                    }
                    let output = history_window::to_json(&Resp {
                        ok: true,
                        corpus_mode: corpus_mode.as_str(),
                        corpus_mode_source: corpus_mode_source.as_str(),
                        corpus_disclaimer: corpus_mode.disclaimer(),
                        answer: &answer,
                    })
                    .context("failed to serialize stability answer")?;
                    println!("{output}");
                }
                OutputFormat::Text => print_stability_text(&answer, corpus_mode.as_str()),
            }
            Ok(())
        }
        Err(err) => {
            let envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            println!("{}", history_window::to_json(&envelope)?);
            std::process::exit(err.exit_code());
        }
    }
}

/// Renders an optional per-mille ratio as `0.333`, or `-` when absent.
fn ratio(permille: Option<u32>) -> String {
    permille.map_or_else(
        || "-".to_owned(),
        |p| format!("{}.{:03}", p / 1000, p % 1000),
    )
}

/// Human-readable form: one line per file, then the SDP violations.
fn print_stability_text(answer: &query::Stability, corpus_mode: &str) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    let zones = answer.zone_counts;
    println!(
        "stability: {} of {} file(s){} by {} ({}); zones pain={} uselessness={} \
         main_sequence={} isolated={}; corpus={}",
        answer.returned_file_count,
        answer.total_file_count,
        truncated,
        answer.ranking_basis,
        answer.ranking_order,
        zones.pain,
        zones.uselessness,
        zones.main_sequence,
        zones.isolated,
        corpus_mode
    );
    println!("note: {}", answer.disclaimer);
    for row in &answer.files {
        println!(
            "#{} {} zone={} D={} I={} A={} ca={} ce={} types={}a/{}c sdp={} ({})",
            row.rank,
            crate::embeddings::sanitized_handle(&row.repo_relative_path),
            row.zone,
            ratio(row.distance_permille),
            ratio(row.instability_permille),
            ratio(Some(row.abstractness_permille)),
            row.fan_in_files,
            row.fan_out_files,
            row.abstract_types,
            row.concrete_types,
            row.sdp_violation_count,
            crate::embeddings::sanitized_handle(&row.file_record_id),
        );
    }
    let cut = if answer.sdp_violations_truncated {
        " (truncated)"
    } else {
        ""
    };
    println!(
        "sdp violations: {} of {}{}",
        answer.sdp_violations.len(),
        answer.sdp_violation_total,
        cut
    );
    for v in &answer.sdp_violations {
        println!(
            "  {} (I={}) -> {} (I={}) gap={} edges={}",
            crate::embeddings::sanitized_handle(&v.from_path),
            ratio(Some(v.from_instability_permille)),
            crate::embeddings::sanitized_handle(&v.to_path),
            ratio(Some(v.to_instability_permille)),
            ratio(Some(v.gap_permille)),
            v.edges
        );
    }
}
