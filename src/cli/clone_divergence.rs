use super::*;

/// `eg query clone-divergence`: near-clone pairs at the current commit,
/// ranked by the commits that edited one twin and not the other.
///
/// History lane: reads every commit of a `scan-history` store (narrowed by the
/// global window flags, ADR 0016).
///
/// Exit codes: `0` on an answer (an empty pair list included); `1` on an
/// out-of-range bound; `2` on `no_history` or `no_match`.
pub(crate) fn query_clone_divergence_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::CloneDivergenceOptions<'_>,
    format: OutputFormat,
) -> Result<()> {
    check_bound(
        "--limit",
        options.limit,
        1,
        query::CLONE_DIVERGENCE_MAX_LIMIT,
    );
    check_bound(
        "--min-similarity",
        options.min_similarity_percent as usize,
        query::NEAR_CLONES_MIN_SIMILARITY_FLOOR as usize,
        100,
    );
    check_bound(
        "--min-tokens",
        options.min_tokens,
        query::NEAR_CLONES_MIN_TOKENS_FLOOR,
        query::NEAR_CLONES_MIN_TOKENS_CEILING,
    );
    match query::clone_divergence_held(records, &held_snapshots(), index, options) {
        Ok(answer) => {
            match format {
                OutputFormat::Json => {
                    let envelope = serde_json::json!({ "ok": true, "result": answer });
                    println!("{}", history_window::to_json(&envelope)?);
                }
                OutputFormat::Text => {
                    print_clone_divergence_text(&answer);
                    history_window::print_text();
                }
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

/// `NN.NN%` from basis points.
fn percent(bp: u32) -> String {
    format!("{}.{:02}%", bp / 100, bp % 100)
}

/// Human-readable form: one line per pair, one indented line per lone edit.
fn print_clone_divergence_text(answer: &query::CloneDivergence) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    println!(
        "clone-divergence: {} of {} pair(s){} with lone edits among {} near-clone pair(s) at \
         >= {}% ({}); {} lockstep, {} untouched, {} exact excluded; compared {} symbol(s); \
         corpus={}",
        answer.returned_pair_count,
        answer.total_pair_count,
        truncated,
        answer.head_pair_count,
        answer.min_similarity_percent,
        answer.token_mode,
        answer.lockstep_pair_count,
        answer.untouched_pair_count,
        answer.exact_pairs_excluded,
        answer.compared_symbol_count,
        history_window::corpus_label(answer.corpus_mode)
    );
    for anchor in &answer.anchors {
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
    println!("note: {}", answer.disclaimer);
    for pair in &answer.pairs {
        println!(
            "#{} {}  ~  {}",
            pair.rank,
            member_handle(&pair.a),
            member_handle(&pair.b)
        );
        println!(
            "    head {} peak {} at {} (-{}), twins since {}; {} lone edit(s), {} diverging, {} \
             twin split(s), {} co-edit(s)",
            percent(pair.head_similarity_basis_points),
            percent(pair.peak_similarity_basis_points),
            crate::embeddings::sanitized_handle(&pair.peak_commit),
            percent(pair.divergence_basis_points),
            crate::embeddings::sanitized_handle(&pair.twin_since_commit),
            pair.lone_edit_count,
            pair.diverging_lone_edit_count,
            pair.twin_split_count,
            pair.co_edit_count
        );
        for edit in &pair.lone_edits {
            let side = match edit.edited {
                query::Twin::A => "a",
                query::Twin::B => "b",
            };
            let split = if edit.twin_split { " twin split" } else { "" };
            let merged = match &edit.merged_in {
                Some(query::MergedIn {
                    introduced_by_commit: Some(sha),
                    ..
                }) => format!(" merged in from {sha}"),
                Some(query::MergedIn { parent_commit, .. }) => {
                    format!(" merged in from {parent_commit} (or earlier)")
                }
                None => String::new(),
            };
            let line = format!(
                "    {} {} edited {} only: {} -> {}{}{}",
                edit.commit,
                edit.valid_time,
                side,
                percent(edit.similarity_before_basis_points),
                percent(edit.similarity_after_basis_points),
                split,
                merged
            );
            println!("{}", crate::embeddings::sanitized_handle(&line));
        }
    }
    if answer.truncated {
        println!(
            "truncated: showing {} of {} pairs (raise --limit, max {})",
            answer.returned_pair_count,
            answer.total_pair_count,
            query::CLONE_DIVERGENCE_MAX_LIMIT
        );
    }
}
