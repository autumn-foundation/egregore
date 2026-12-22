use super::*;

/// `eg query hidden-coupling`: file pairs that co-change in history while no
/// code edge links them at HEAD.
///
/// History lane: `history` is the commit corpus (every commit, only the
/// change record kinds, narrowed by the global window flags, ADR 0016) and
/// `structure` the head view the code edges are read from (ADR 0015).
///
/// Exit codes: `0` on an answer (an empty pair list included); `1` on an
/// out-of-range bound or unknown/ambiguous `--repo`; `2` on `no_history` or
/// `no_match`.
pub(crate) fn query_hidden_coupling_cmd(
    history: &[GraphRecord],
    structure: &[GraphRecord],
    options: &query::HiddenCouplingOptions<'_>,
    format: OutputFormat,
) -> Result<()> {
    check_bound(
        "--min-support",
        options.min_support,
        1,
        query::HIDDEN_COUPLING_MAX_MIN_SUPPORT,
    );
    check_bound(
        "--max-commit-files",
        options.max_commit_files,
        query::HIDDEN_COUPLING_MIN_MAX_COMMIT_FILES,
        query::HIDDEN_COUPLING_MAX_MAX_COMMIT_FILES,
    );
    check_bound(
        "--limit",
        options.limit,
        1,
        query::HIDDEN_COUPLING_MAX_LIMIT,
    );
    let index = query::RepositoryIndex::build(history);
    let structure_index = query::RepositoryIndex::build(structure);
    match query::hidden_coupling(history, &index, structure, &structure_index, options) {
        Ok(answer) => {
            match format {
                OutputFormat::Json => {
                    let envelope = serde_json::json!({ "ok": true, "result": answer });
                    println!("{}", history_window::to_json(&envelope)?);
                }
                OutputFormat::Text => {
                    print!("{}", render_hidden_coupling_text(&answer));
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

/// Deterministic human-readable rendering: a summary line, one line per pair.
/// Every store-read value is control-sanitized before it is rendered.
pub(crate) fn render_hidden_coupling_text(answer: &query::HiddenCoupling) -> String {
    use std::fmt::Write as _;

    use crate::embeddings::sanitized_handle as safe;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "hidden-coupling: {} of {} pair(s){}; {} co-changing pair(s) at >= {} shared commit(s): \
         {} hidden, {} linked, {} retired",
        answer.returned_pair_count,
        answer.total_pair_count,
        if answer.truncated { " (truncated)" } else { "" },
        answer.co_changing_pair_count,
        answer.min_support,
        answer.hidden_pair_count,
        answer.linked_pair_count,
        answer.retired_pair_count,
    );
    let _ = writeln!(
        out,
        "commits: {} counted of {} ({} merge, {} boundary, {} over {} files skipped); corpus={}, \
         structure={}",
        answer.counted_commit_count,
        answer.commit_count,
        answer.merge_commits_skipped,
        answer.boundary_commits_skipped,
        answer.large_commits_skipped,
        answer.max_commit_files,
        history_window::corpus_label(answer.corpus_mode),
        answer.structure_corpus_mode,
    );
    for pair in &answer.pairs {
        let short = &pair.last_co_change_commit[..pair.last_co_change_commit.len().min(12)];
        let structural = if pair.link_labels.is_empty() {
            pair.structural_link.to_owned()
        } else {
            format!("{} ({})", pair.structural_link, pair.link_labels.join(","))
        };
        let line = format!(
            "#{} {}  <->  {}  co_changes={} ({}/{})  coupling={}  last={}  link={}",
            pair.rank,
            pair.a.repo_relative_path,
            pair.b.repo_relative_path,
            pair.co_change_count,
            pair.a.change_count,
            pair.b.change_count,
            percent(pair.coupling_basis_points),
            short,
            structural,
        );
        let _ = writeln!(out, "{}", safe(&line));
    }
    for diagnostic in &answer.diagnostics {
        let _ = writeln!(out, "[{}] {}", diagnostic.code, safe(&diagnostic.detail));
    }
    let _ = writeln!(out, "note: {}", answer.disclaimer);
    out
}
