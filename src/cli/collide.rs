//! `eg collide`: what breaks when two branches that each work are merged?
//!
//! [`crate::collide::collide`] answers. This module maps errors to codes and
//! prints.

use super::*;
use crate::collide::{Answer, CollideError, Relation, collide};
use crate::worktree_diff::{DiffError, check_repo_root};

/// Runs `eg collide`.
pub(crate) fn collide_cmd(
    repo_path: &Path,
    revisions: &[String],
    format: OutputFormat,
) -> Result<()> {
    match check_repo_root(repo_path) {
        Ok(()) | Err(DiffError::UnbornHead) => {}
        Err(error @ DiffError::NotAGitRepo { .. }) => {
            refuse(2, "not_a_git_repo", &error.to_string())
        }
        Err(error @ DiffError::GitFailed { .. }) => return Err(error.into()),
    }
    let answer = match collide(repo_path, revisions) {
        Ok(answer) => answer,
        Err(error) => {
            let code = match &error {
                CollideError::MissingCommit(_) => "missing_commit",
                CollideError::NoMergeBase(..) => "no_merge_base",
                CollideError::GitTooOld(_) => "git_too_old",
                CollideError::Read(_) => return Err(error.into()),
            };
            refuse(2, code, &error.to_string())
        }
    };
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": answer });
            println!("{}", serde_json::to_string(&envelope)?);
        }
        OutputFormat::Text => print_text(&answer),
    }
    Ok(())
}

fn print_text(answer: &Answer) {
    for pair in &answer.pairs {
        if pair.relation == Relation::Contained {
            text_line!(
                "{} + {}: nothing to merge, one contains the other",
                pair.left,
                pair.right
            );
            continue;
        }
        text_line!(
            "{} + {}: {}, {}",
            pair.left,
            pair.right,
            counted(pair.breaks.total, "break"),
            counted(pair.conflicts.total, "conflict")
        );
        for row in &pair.breaks.rows {
            text_line!("  {}: {}", row.code.as_str(), row.detail);
            if let Some(changed) = &row.changed {
                text_line!("    changed: {}", cited(changed));
            }
            for place in &row.places.rows {
                text_line!("    {}", cited(place));
            }
            more(row.places.total, row.places.rows.len(), "    ");
        }
        more(pair.breaks.total, pair.breaks.rows.len(), "  ");
        for path in &pair.conflicts.rows {
            text_line!("  conflict, not judged: {path}");
        }
        more(pair.conflicts.total, pair.conflicts.rows.len(), "  ");
        for gap in &pair.not_read.rows {
            text_line!("  not read: {} ({})", gap.path, gap.reason);
        }
        more(pair.not_read.total, pair.not_read.rows.len(), "  ");
    }
    text_line!("{}", answer.disclaimer);
}

fn cited(place: &crate::collide::breaks::Cited) -> String {
    let name = place
        .name
        .as_ref()
        .map_or_else(String::new, |name| format!(" {name}"));
    format!("{}:{}{name} ({})", place.path, place.line, place.revision)
}

fn counted(count: usize, what: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {what}{plural}")
}

fn more(total: usize, shown: usize, indent: &str) {
    if total > shown {
        text_line!("{indent}and {} more", total - shown);
    }
}
