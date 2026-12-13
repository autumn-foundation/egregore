use super::*;

/// Mode flags of `eg query near-clones`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NearClonesCorpusFlags {
    /// Force the HEAD-anchored view.
    pub(crate) at_head: bool,
    /// Read the union of every commit snapshot.
    pub(crate) all_history: bool,
    /// Group pairs into families.
    pub(crate) families: bool,
}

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
    flags: NearClonesCorpusFlags,
    format: OutputFormat,
) -> Result<()> {
    let NearClonesCorpusFlags {
        at_head,
        all_history,
        families,
    } = flags;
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

    if families {
        return match query::near_clone_families(corpus, index, options) {
            Ok(answer) => {
                match format {
                    OutputFormat::Json => print_corpus_json(
                        &answer,
                        corpus_mode.as_str(),
                        corpus_mode_source.as_str(),
                        corpus_mode.disclaimer(),
                    )?,
                    OutputFormat::Text => {
                        print_near_clone_families_text(&answer, corpus_mode.as_str());
                    }
                }
                Ok(())
            }
            Err(err) => exit_with(err),
        };
    }

    match query::near_clone_pairs(corpus, index, options) {
        Ok(answer) => {
            match format {
                OutputFormat::Json => print_corpus_json(
                    &answer,
                    corpus_mode.as_str(),
                    corpus_mode_source.as_str(),
                    corpus_mode.disclaimer(),
                )?,
                OutputFormat::Text => print_near_clones_text(&answer, corpus_mode.as_str()),
            }
            Ok(())
        }
        Err(err) => exit_with(err),
    }
}

/// Prints one JSON line: the corpus disclosure, then the flattened answer.
pub(super) fn print_corpus_json<T: serde::Serialize>(
    answer: &T,
    corpus_mode: &str,
    corpus_mode_source: &str,
    corpus_disclaimer: &str,
) -> Result<()> {
    #[derive(serde::Serialize)]
    struct Resp<'a, T> {
        ok: bool,
        corpus_mode: &'a str,
        corpus_mode_source: &'a str,
        corpus_disclaimer: &'a str,
        #[serde(flatten)]
        answer: &'a T,
    }
    let output = serde_json::to_string(&Resp {
        ok: true,
        corpus_mode,
        corpus_mode_source,
        corpus_disclaimer,
        answer,
    })
    .context("failed to serialize clone-lane answer")?;
    println!("{output}");
    Ok(())
}

/// Prints the typed error envelope and exits with its code.
pub(super) fn exit_with(err: query::NearClonesError) -> Result<()> {
    let envelope = serde_json::json!({
        "ok": false,
        "error": { "code": err.code(), "message": err.to_string() },
    });
    println!("{}", serde_json::to_string(&envelope)?);
    std::process::exit(err.exit_code());
}

/// Cites one member as `name @ path:start-end (N tokens)`, sanitized.
pub(super) fn member_handle(m: &query::NearCloneMember) -> String {
    format!(
        "{} @ {}:{}-{} ({} tokens)",
        crate::embeddings::sanitized_handle(&m.qualified_name),
        crate::embeddings::sanitized_handle(&m.repo_relative_path),
        m.span.start_line,
        m.span.end_line,
        m.token_count
    )
}

/// Human-readable families: one header line per family, one line per member.
fn print_near_clone_families_text(answer: &query::NearCloneFamilies, corpus_mode: &str) {
    let truncated = if answer.truncated { " (truncated)" } else { "" };
    println!(
        "near-clone families: {} of {} famil{}{} at >= {}% ({}, {}-token shingles); {} linked \
         pair(s) ({} exact) over {} of {} compared symbol(s), {} below {} tokens, {} without \
         body; corpus={}",
        answer.returned_family_count,
        answer.total_family_count,
        if answer.total_family_count == 1 {
            "y"
        } else {
            "ies"
        },
        truncated,
        answer.min_similarity_percent,
        answer.token_mode,
        answer.shingle_width,
        answer.linked_pair_count,
        answer.exact_pair_count,
        answer.family_member_count,
        answer.compared_symbol_count,
        answer.skipped_small_symbol_count,
        answer.min_tokens,
        answer.skipped_without_body_count,
        corpus_mode
    );
    println!("note: {}", answer.disclaimer);
    let percent = |bp: u32| format!("{}.{:02}%", bp / 100, bp % 100);
    for family in &answer.families {
        println!(
            "#{} {} members in {} file(s), {} distinct bod{}, {} duplicate tokens, similarity {}..{}",
            family.rank,
            family.member_count,
            family.file_count,
            family.distinct_body_count,
            if family.distinct_body_count == 1 {
                "y"
            } else {
                "ies"
            },
            family.duplicate_tokens,
            percent(family.min_similarity_basis_points),
            percent(family.max_similarity_basis_points)
        );
        for m in &family.members {
            let divergent = if family.most_divergent_record_id.as_deref()
                == Some(m.member.record_id.as_str())
            {
                " (most divergent)"
            } else {
                ""
            };
            println!(
                "    {} mean {}{}",
                member_handle(&m.member),
                percent(m.mean_similarity_basis_points),
                divergent
            );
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
    for pair in &answer.pairs {
        println!(
            "#{} {}.{:02}% ({}/{} shingles) {}  ~  {}",
            pair.rank,
            pair.similarity_basis_points / 100,
            pair.similarity_basis_points % 100,
            pair.shared_shingles,
            pair.union_shingles,
            member_handle(&pair.a),
            member_handle(&pair.b)
        );
    }
}
