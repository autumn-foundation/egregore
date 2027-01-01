//! `eg risk`: how closely to review a change (ADR 0021).
//!
//! Gathers nothing itself: [`crate::risk::assess`] answers, and this module
//! maps errors to codes and prints. The exit code says whether there is an
//! answer, never what the level is, because the command is advisory.

use super::*;
use crate::history_delta::HistoryView;
use crate::risk::{Assessment, Request, RiskError, assess, short};
use crate::worktree_diff::{DiffError, check_repo_root};

/// Runs `eg risk`.
pub(crate) fn risk_cmd(
    repo_path: &Path,
    range: Option<&str>,
    graph: Option<&Path>,
    format: OutputFormat,
) -> Result<()> {
    let request = match range.map(blast_radius::parse_range) {
        None => Request::WorkingTree,
        Some(Some((base, head))) => Request::Range { base, head },
        Some(None) => refuse(1, "malformed_range", "write the range as BASE..HEAD"),
    };
    match check_repo_root(repo_path) {
        Ok(()) => {}
        Err(error @ DiffError::NotAGitRepo { .. }) => {
            refuse(2, "not_a_git_repo", &error.to_string())
        }
        Err(error @ DiffError::UnbornHead) => refuse(2, "unborn_head", &error.to_string()),
        Err(error @ DiffError::GitFailed { .. }) => return Err(error.into()),
    }
    let records = graph.map(load_base_graph).transpose()?;
    match assess(repo_path, request, records.as_deref()) {
        Ok(assessment) => print_assessment(&assessment, format),
        Err(error @ RiskError::MissingCommit(_)) => refuse(2, "missing_commit", &error.to_string()),
        Err(error @ RiskError::NoMergeBase) => refuse(2, "no_merge_base", &error.to_string()),
        Err(error @ (RiskError::Patch(_) | RiskError::Scan(_))) => Err(error.into()),
    }
}

/// Reads the head view of a supplied graph. Unlike [`load_query_records`], it
/// never looks for a config in the working tree, which the change may have
/// edited.
fn load_base_graph(path: &Path) -> Result<Vec<GraphRecord>> {
    select_history_read(HistoryRead {
        view: HistoryView::Head,
        names_commits: false,
        budget: usize::MAX,
        window: None,
        over_budget_advice: "",
        pins: None,
    });
    load_records_from_jsonl(path)
}

/// Prints the refusal envelope and exits.
pub(crate) fn refuse(exit: i32, code: &str, message: &str) -> ! {
    let envelope = serde_json::json!({
        "ok": false,
        "error": { "code": code, "message": message },
    });
    println!("{envelope}");
    std::process::exit(exit)
}

fn print_assessment(answer: &Assessment, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": answer });
            println!("{}", serde_json::to_string(&envelope)?);
        }
        OutputFormat::Text => print_text(answer),
    }
    Ok(())
}

/// `path:line`, or the path alone.
fn place(path: &str, line: Option<impl std::fmt::Display>) -> String {
    line.map_or_else(|| path.to_owned(), |line| format!("{path}:{line}"))
}

fn print_more(shown: usize, total: usize, what: &str) {
    if total > shown {
        text_line!("  … and {} more {what}", total - shown);
    }
}

fn print_text(answer: &Assessment) {
    let score = answer
        .score
        .map_or_else(|| "no score".to_owned(), |score| format!("score {score}"));
    text_line!("{}  {score}", answer.level.to_uppercase());
    text_line!("{}", answer.action);
    text_line!(
        "size: {} production lines added, {} test lines, {} other lines, in {} files",
        answer.size.production_lines_added,
        answer.size.test_lines_added,
        answer.size.other_lines_added,
        answer.size.files_changed,
    );
    if let Some(score) = answer.score {
        text_line!(
            "larger than {score}% of the {} changes before {}{}",
            answer.history.changes,
            short(&answer.base),
            if answer.history.shallow_clone {
                " (this clone is shallow, so older ones are missing)"
            } else {
                ""
            },
        );
    }
    if !answer.unknowns.is_empty() {
        text_line!("unknown:");
        for unknown in &answer.unknowns {
            text_line!("  {}: {}", unknown.code, unknown.detail);
            for path in &unknown.paths.rows {
                text_line!("    {path}");
            }
            print_more(unknown.paths.rows.len(), unknown.paths.total, "files");
        }
    }
    if !answer.rules_matched.is_empty() {
        text_line!("rules matched:");
        for rule in &answer.rules_matched {
            text_line!("  {} ({})", rule.name, rule.level);
            for site in &rule.sites.rows {
                let removed = if site.side == "base" {
                    " (removed)"
                } else {
                    ""
                };
                text_line!("    {}{removed}", place(&site.path, site.line));
            }
            print_more(rule.sites.rows.len(), rule.sites.total, "places");
        }
    }
    if answer.reasons.total > 0 {
        text_line!("reasons:");
        for reason in &answer.reasons.rows {
            let at = reason.path.as_deref().map(|path| place(path, reason.line));
            text_line!("  {}  {}", reason.detail, at.unwrap_or_default());
        }
        print_more(answer.reasons.rows.len(), answer.reasons.total, "reasons");
    }
    if answer.tests_to_run.total > 0 {
        text_line!("tests that reach the changed functions:");
        for test in &answer.tests_to_run.rows {
            text_line!("  {}  {}", test.name, place(&test.path, test.line));
        }
        print_more(
            answer.tests_to_run.rows.len(),
            answer.tests_to_run.total,
            "tests",
        );
    }
    if !answer.usually_changed_together.is_empty() {
        text_line!("usually changed together, but not here:");
        for partner in &answer.usually_changed_together {
            text_line!(
                "  {}  (in {} of the last {} changes to {})",
                partner.path,
                partner.together,
                partner.of,
                partner.changed_path,
            );
        }
    }
    if answer.not_scored.total > 0 {
        text_line!(
            "not scored: {} files that are not code or are out of scope",
            answer.not_scored.total
        );
    }
    text_line!("{}", answer.disclaimer);
}
