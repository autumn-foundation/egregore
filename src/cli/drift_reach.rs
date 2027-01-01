use super::*;

/// `eg query drift-reach`: rank drifted symbols by how many callers their
/// drift reaches.
///
/// Drift records are read from the whole corpus (they anchor to past commit
/// pairs); the caller walk runs over the HEAD-anchored view by default
/// (issue #427 corpus contract), so reach counts callers that exist now.
///
/// Exit codes: `0` on an answer; `1` on an out-of-range option or conflicting
/// corpus flags; `2` when no `SemanticDrift` record is in scope.
pub(crate) fn query_drift_reach_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::DriftReachOptions<'_>,
    at_head: bool,
    all_history: bool,
    format: OutputFormat,
) -> Result<()> {
    let (corpus_mode, corpus_mode_source, head_view) =
        resolve_current_state_corpus(records, index, false, at_head, all_history)?;
    // `head_view` already holds one HEAD observation per live id (issue #558),
    // so no non-HEAD version can speak for a symbol's span or name.
    let walk_records: &[GraphRecord] = head_view.as_deref().unwrap_or(records);
    let (mode, source, disclaimer) = (
        corpus_mode.as_str(),
        corpus_mode_source.as_str(),
        corpus_mode.disclaimer(),
    );

    match query::drift_reach(records, walk_records, index, options) {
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
                        answer: &'a query::DriftReach,
                    }
                    let output = history_window::to_json(&Resp {
                        ok: true,
                        corpus_mode: mode,
                        corpus_mode_source: source,
                        corpus_disclaimer: disclaimer,
                        answer: &answer,
                    })
                    .context("failed to serialize drift-reach answer")?;
                    println!("{output}");
                }
                OutputFormat::Text => print_drift_reach_text(&answer, mode),
            }
            Ok(())
        }
        Err(err) => {
            let err = match err {
                query::DriftReachError::NoDrift { .. } if drift::store_has_no_vectors() => {
                    query::DriftReachError::NoVectors {
                        message: query::NO_VECTORS_MESSAGE.to_owned(),
                    }
                }
                other => other,
            };
            let envelope = serde_json::json!({ "ok": false, "error": err });
            println!("{}", history_window::to_json(&envelope)?);
            std::process::exit(err.exit_code());
        }
    }
}

/// Human-readable form: one line per ranked symbol plus its re-test leads.
fn print_drift_reach_text(answer: &query::DriftReach, corpus_mode: &str) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    println!(
        "drift-reach: {} drifted symbol(s){} from {} drift record(s); max_depth={} corpus={}",
        answer.total_drifted_symbols,
        truncated,
        answer.total_drift_records,
        answer.max_depth,
        corpus_mode
    );
    println!("note: {}", answer.disclaimer);
    for row in &answer.rows {
        let name = row.name.as_deref().unwrap_or("(unnamed)");
        let path = row.repo_relative_path.as_deref().unwrap_or("(unknown)");
        let t = row.callers_by_path_resolution;
        println!(
            "#{} {} weight={:.6} score={:.6} reach={} direct={} beyond_depth={} \
             [resolved={} ambiguous={} unresolved={} unlabeled={}] @ {} ({})",
            row.rank,
            crate::embeddings::bounded_identity_field(name),
            row.reach_weight,
            row.max_drift_score,
            row.transitive_caller_count,
            row.direct_caller_count,
            row.callers_beyond_max_depth,
            t.resolved,
            t.ambiguous,
            t.unresolved,
            t.unlabeled,
            crate::embeddings::sanitized_handle(path),
            crate::embeddings::sanitized_handle(&row.target_record_id)
        );
        for lead in &row.retest_first {
            println!(
                "  retest hop={} {} @ {} ({}){}",
                lead.hop,
                crate::embeddings::bounded_identity_field(
                    lead.name.as_deref().unwrap_or("(unnamed)")
                ),
                crate::embeddings::sanitized_handle(
                    lead.repo_relative_path.as_deref().unwrap_or("(unknown)")
                ),
                crate::embeddings::sanitized_handle(&lead.record_id),
                lead.path_resolution
                    .map_or_else(String::new, |r| format!(" path_resolution={r}"))
            );
        }
    }
    for absent in &answer.absent_targets {
        println!(
            "absent target {} ({} drift record(s)): not live in the walked corpus",
            crate::embeddings::sanitized_handle(&absent.target_record_id),
            absent.drift_record_ids.len()
        );
    }
    if !answer.invalid_scores_skipped.is_empty() {
        println!(
            "invalid scores skipped: {}",
            answer.invalid_scores_skipped.len()
        );
    }
    for diagnostic in &answer.diagnostics {
        println!("diagnostic: {diagnostic}");
    }
}
