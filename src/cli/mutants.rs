//! `eg mutants`: which small breaks of a change would no test notice?
//!
//! [`crate::mutants::plan`] answers. This module maps errors to codes, writes
//! the patch and prints.

use super::*;
use crate::mutants::{MutantsError, Plan, Selection, plan};
use crate::risk::{Request, RiskError, short};
use crate::worktree_diff::{DiffError, check_repo_root};

/// Runs `eg mutants`.
pub(crate) fn mutants_cmd(
    repo_path: &Path,
    range: Option<&str>,
    under: Option<&str>,
    patch: Option<&Path>,
    skip: Vec<usize>,
    format: OutputFormat,
) -> Result<()> {
    let selection = match (under, range.map(blast_radius::parse_range)) {
        (Some(place), _) => Selection::Under(place),
        (None, None) => Selection::Change(Request::WorkingTree),
        (None, Some(Some((base, head)))) => Selection::Change(Request::Range { base, head }),
        (None, Some(None)) => refuse(1, "malformed_range", "write the range as BASE..HEAD"),
    };
    match check_repo_root(repo_path) {
        Ok(()) => {}
        Err(error @ DiffError::NotAGitRepo { .. }) => {
            refuse(2, "not_a_git_repo", &error.to_string())
        }
        Err(error @ DiffError::UnbornHead) => refuse(2, "unborn_head", &error.to_string()),
        Err(error @ DiffError::GitFailed { .. }) => return Err(error.into()),
    }
    let answer = match plan(repo_path, selection, &skip.into_iter().collect()) {
        Ok(answer) => answer,
        Err(error) => {
            let (exit, code) = match &error {
                MutantsError::UnknownMutant(_) => (1, "unknown_mutant"),
                MutantsError::NoRustFiles(_) => (2, "no_rust_files"),
                MutantsError::Change(RiskError::MissingCommit(_)) => (2, "missing_commit"),
                MutantsError::Change(RiskError::NoMergeBase) => (2, "no_merge_base"),
                MutantsError::Change(RiskError::Patch(_) | RiskError::Scan(_)) => {
                    return Err(error.into());
                }
            };
            refuse(exit, code, &error.to_string())
        }
    };
    if let Some(path) = patch {
        // Also when there is no mutant: a patch of an earlier run must not stay.
        std::fs::write(path, &answer.patch)
            .with_context(|| format!("could not write the patch to {}", path.display()))?;
    }
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": answer });
            println!("{}", serde_json::to_string(&envelope)?);
        }
        OutputFormat::Text => print_text(&answer, patch),
    }
    Ok(())
}

fn print_text(answer: &Plan, patch: Option<&Path>) {
    text_line!(
        "{} mutants in {} functions",
        answer.total,
        answer.functions.len()
    );
    for function in &answer.functions {
        text_line!("{}:{}  {}", function.path, function.line, function.name);
        match function.tests.rows.first() {
            Some(nearest) => text_line!(
                "  tests that reach it: {}, the nearest is {} ({})",
                function.tests.total,
                nearest.name,
                nearest.path
            ),
            None => text_line!("  no test reaches it by resolved calls"),
        }
        for mutant in &function.mutants {
            text_line!(
                "  {:>4}  {}:{}  {}",
                mutant.id,
                mutant.line,
                mutant.column,
                mutant.kind.meaning()
            );
        }
    }
    for (why, count) in &answer.skipped {
        text_line!("left alone: {count} {}", why.meaning());
    }
    for file in &answer.not_read {
        text_line!("not read: {} ({})", file.path, file.reason);
    }
    if let (Some(path), true) = (patch, answer.total > 0) {
        let tree = answer.head.as_deref().map_or_else(
            || "the working tree".to_owned(),
            |head| format!("a checkout of {}", short(head)),
        );
        text_line!("patch for {tree}: {}", path.display());
        text_line!(
            "apply it with git apply, then run the tests with EG_MUTANT set to a number; docs/cli/mutants.md has the loop"
        );
    }
    text_line!("{}", answer.disclaimer);
}
