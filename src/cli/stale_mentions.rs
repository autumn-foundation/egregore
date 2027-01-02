use super::*;

/// `eg query stale-mentions`: prose of the working tree that names deleted
/// code.
///
/// Exit codes: `0` on an answer (no row included), `1` on a bad `--repo-path`
/// or a store with several repositories and no `--repo`, `2` on a typed
/// absence.
#[allow(clippy::too_many_arguments)]
pub(crate) fn query_stale_mentions_cmd(
    records: &[GraphRecord],
    retired: &RetiredCode,
    index: &query::RepositoryIndex,
    repo_path: &Path,
    options: &query::StaleMentionsOptions<'_>,
    corpus_mode: query::CorpusMode,
    format: OutputFormat,
) -> Result<()> {
    if !repo_path.is_dir() {
        let envelope = serde_json::json!({
            "ok": false,
            "error": {
                "code": "invalid_repo_path",
                "flag": "--repo-path",
                "message": "--repo-path must name the working tree's directory",
            },
        });
        println!("{envelope}");
        std::process::exit(1);
    }
    let prose = crate::prose_mentions::read_prose(repo_path)
        .with_context(|| format!("failed to read the working tree {}", repo_path.display()))?;
    let parents = retired_attribution_parents(records, &retired.parents);
    let mut answer = query::stale_mentions(
        records,
        &retired.nodes,
        index,
        |id| owner_through_parents(index, id, &parents),
        &prose,
        options,
    );
    if let Ok(report) = &mut answer {
        let deleted = report.rows.iter_mut().map(|row| &mut row.deleted);
        retired
            .correct(deleted.filter_map(|gone| Some((&*gone.record_id, gone.deletion.as_mut()?))));
    }
    let report = match answer {
        Ok(report) => report,
        Err(err) => {
            let envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            println!("{envelope}");
            std::process::exit(err.exit_code());
        }
    };
    match format {
        OutputFormat::Json => {
            let mut result = serde_json::to_value(&report)
                .context("failed to serialize stale-mentions answer")?;
            result["corpus_mode"] = corpus_mode.as_str().into();
            println!("{}", serde_json::json!({ "ok": true, "result": result }));
        }
        OutputFormat::Text => print_stale_mentions_text(&report, corpus_mode),
    }
    Ok(())
}

/// Human-readable form: one `path:line` per row, then where the code went.
fn print_stale_mentions_text(report: &query::StaleMentionsReport, corpus_mode: query::CorpusMode) {
    let at = |path: Option<&str>, span: Option<crate::ir::SourceSpan>| {
        let path = path.unwrap_or("(unknown)");
        span.map_or_else(
            || path.to_owned(),
            |span| format!("{path}:{}", span.start_line),
        )
    };
    println!(
        "stale-mentions: {} mention(s) of deleted code: gone={} name_reused={}",
        report.total_row_count, report.gone_count, report.name_reused_count
    );
    for row in &report.rows {
        text_line!(
            "{} {}:{} `{}` ({})",
            row.verdict.as_str(),
            row.repo_relative_path,
            row.line,
            row.written,
            row.source.as_str()
        );
        let deleted = &row.deleted;
        let more = match row.deleted_match_count {
            0 | 1 => String::new(),
            count => format!(" (+{} more)", count - 1),
        };
        let removed = deleted.deletion.as_ref().map_or_else(
            || {
                deleted
                    .last_recorded_commit
                    .as_ref()
                    .map_or_else(String::new, |sha| format!(", last in {sha}"))
            },
            |deletion| {
                deletion.deleted_in_commit.as_ref().map_or_else(
                    || format!(", {}", deletion.basis.as_str()),
                    |sha| format!(", deleted in {sha}"),
                )
            },
        );
        // A deleted file's name is its path; a symbol also cites its file.
        let place = if deleted.kind == "file" {
            String::new()
        } else {
            format!(
                " @ {}",
                at(deleted.repo_relative_path.as_deref(), deleted.span)
            )
        };
        text_line!(
            "   was {} {}{place}{removed}{more} ({})",
            deleted.kind,
            deleted.name,
            deleted.record_id
        );
        for lead in &row.current_leads {
            text_line!(
                "   now? {} @ {} ({})",
                lead.name,
                at(lead.repo_relative_path.as_deref(), lead.span),
                lead.record_id
            );
        }
        if row.current_lead_count > row.current_leads.len() {
            println!(
                "   now? {} more with that name",
                row.current_lead_count - row.current_leads.len()
            );
        }
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::STALE_MENTIONS_MAX_LIMIT
        );
    }
    println!(
        "left out: {} mention(s) whose name the code still uses, {} plain word(s)",
        report.still_used_name_count, report.plain_word_count
    );
    println!(
        "read: {} code name(s) in scope; {} Markdown and {} source file(s) in the tree, {} unread",
        report.mention_count,
        report.markdown_file_count,
        report.source_file_count,
        report.unread_file_count
    );
    println!("corpus: {}", corpus_mode.as_str());
    println!("{}", report.disclaimer);
}
