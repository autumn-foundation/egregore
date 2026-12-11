use super::*;

/// `eg query near-clones`: pairs of Rust functions whose bodies are almost
/// the same (renamed or lightly edited copies).
///
/// Current-state lane: HEAD-anchored by default over a scan-history store
/// (issue #427), `--all-history` reads the union.
///
/// Exit codes: `0` on an answer (an empty pair list included); `1` on an
/// out-of-range bound or conflicting corpus flags; `2` when no live Rust
/// function or method symbol is in scope.
pub(crate) fn query_near_clones_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::NearClonesOptions<'_>,
    at_head: bool,
    all_history: bool,
    format: OutputFormat,
) -> Result<()> {
    check_bound("--limit", options.limit, 1, query::NEAR_CLONES_MAX_LIMIT);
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
    let (corpus_mode, corpus_mode_source, head_view) =
        resolve_current_state_corpus(records, index, false, at_head, all_history)?;
    // `head_view` keeps every version of an ID that has a HEAD version;
    // collapse to the HEAD-stamped versions themselves (as load-bearing does).
    let head_versions: Option<Vec<GraphRecord>> = head_view.as_deref().map(|view| {
        query::head_current_versions(view, index)
            .into_iter()
            .cloned()
            .collect()
    });
    let corpus: &[GraphRecord] = head_versions.as_deref().unwrap_or(records);

    match query::near_clone_pairs(corpus, index, options) {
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
                        answer: &'a query::NearClones,
                    }
                    let output = serde_json::to_string(&Resp {
                        ok: true,
                        corpus_mode: corpus_mode.as_str(),
                        corpus_mode_source: corpus_mode_source.as_str(),
                        corpus_disclaimer: corpus_mode.disclaimer(),
                        answer: &answer,
                    })
                    .context("failed to serialize near-clones answer")?;
                    println!("{output}");
                }
                OutputFormat::Text => print_near_clones_text(&answer, corpus_mode.as_str()),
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

/// Human-readable form: one line per pair, both sides cited by path:span.
fn print_near_clones_text(answer: &query::NearClones, corpus_mode: &str) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    println!(
        "near-clones: {} of {} pair(s){} at >= {}% ({}, {}-token shingles); compared {} \
         symbol(s), {} below {} tokens, {} without body, {} exact pair(s) left to `eg query \
         clones`; corpus={}",
        answer.returned_pair_count,
        answer.total_pair_count,
        truncated,
        answer.min_similarity_percent,
        answer.token_mode,
        answer.shingle_width,
        answer.compared_symbol_count,
        answer.skipped_small_symbol_count,
        answer.min_tokens,
        answer.skipped_without_body_count,
        answer.exact_pairs_excluded,
        corpus_mode
    );
    println!("note: {}", answer.disclaimer);
    let side = |m: &query::NearCloneMember| {
        format!(
            "{} @ {}:{}-{} ({} tokens)",
            crate::embeddings::sanitized_handle(&m.qualified_name),
            crate::embeddings::sanitized_handle(&m.repo_relative_path),
            m.span.start_line,
            m.span.end_line,
            m.token_count
        )
    };
    for pair in &answer.pairs {
        println!(
            "#{} {}.{:02}% ({}/{} shingles) {}  ~  {}",
            pair.rank,
            pair.similarity_basis_points / 100,
            pair.similarity_basis_points % 100,
            pair.shared_shingles,
            pair.union_shingles,
            side(&pair.a),
            side(&pair.b)
        );
    }
}
