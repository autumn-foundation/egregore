use super::*;

/// `eg query rename-slips`: identifiers a copy-paste forgot to rename.
///
/// Current-state lane: HEAD-anchored by default over a scan-history store
/// (issue #427), `--all-history` reads the union.
///
/// Exit codes: `0` on an answer (an empty slip list included); `1` on an
/// out-of-range bound or conflicting corpus flags; `2` when no live Rust
/// function or method symbol is in scope.
pub(crate) fn query_rename_slips_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::RenameSlipsOptions<'_>,
    at_head: bool,
    all_history: bool,
    format: OutputFormat,
) -> Result<()> {
    check_bound("--limit", options.limit, 1, query::RENAME_SLIPS_MAX_LIMIT);
    check_bound(
        "--min-tokens",
        options.min_tokens,
        query::NEAR_CLONES_MIN_TOKENS_FLOOR,
        query::NEAR_CLONES_MIN_TOKENS_CEILING,
    );
    check_bound(
        "--min-corroboration",
        options.min_corroboration,
        1,
        query::RENAME_SLIPS_MAX_LIMIT,
    );
    let (corpus_mode, corpus_mode_source, head_view) =
        resolve_current_state_corpus(records, index, false, at_head, all_history)?;
    // Collapse the HEAD view to the HEAD-stamped versions (as near-clones does).
    let head_versions: Option<Vec<GraphRecord>> = head_view.as_deref().map(|view| {
        query::head_current_versions(view, index)
            .into_iter()
            .cloned()
            .collect()
    });
    let corpus: &[GraphRecord] = head_versions.as_deref().unwrap_or(records);
    match query::rename_slips(corpus, index, options) {
        Ok(answer) => {
            match format {
                OutputFormat::Json => print_corpus_json(
                    &answer,
                    corpus_mode.as_str(),
                    corpus_mode_source.as_str(),
                    corpus_mode.disclaimer(),
                )?,
                OutputFormat::Text => print_rename_slips_text(&answer, corpus_mode.as_str()),
            }
            Ok(())
        }
        Err(err) => exit_with(err),
    }
}

/// Human-readable form: one line per slip, the suspect cited by path:span.
fn print_rename_slips_text(answer: &query::RenameSlips, corpus_mode: &str) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    println!(
        "rename-slips: {} of {} slip(s){} in {} clone group(s) ({} symbols); compared {} \
         symbol(s), {} below {} tokens, {} without body; corpus={}",
        answer.returned_slip_count,
        answer.total_slip_count,
        truncated,
        answer.clone_group_count,
        answer.grouped_symbol_count,
        answer.compared_symbol_count,
        answer.skipped_small_symbol_count,
        answer.min_tokens,
        answer.skipped_without_body_count,
        corpus_mode
    );
    println!("note: {}", answer.disclaimer);
    for slip in &answer.slips {
        let swap = slip
            .reciprocal_token_index
            .map(|t| format!("; swaps with token {t}"))
            .unwrap_or_default();
        println!(
            "#{} {}: `{}` (occurrence {} of {}, token {}) where its renaming says `{}` \
             ({} of {} aligned); seen from {} of {} other member(s){}",
            slip.rank,
            member_handle(&slip.suspect),
            slip.found_identifier,
            slip.found_occurrence,
            slip.found_occurrence_count,
            slip.token_index,
            slip.expected_identifier,
            slip.expected_occurrences,
            slip.aligned_occurrences,
            slip.corroborating_member_count,
            slip.group_size - 1,
            swap
        );
    }
}
