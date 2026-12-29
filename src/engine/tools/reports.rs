//! `failure_history` and `task_evidence`: what is known about an attempt.
//!
//! A tool finds the nodes that a handle can mean with an index each, and
//! gives them and the reports around them to the rules of `eg query`. Those
//! rules decide which one the handle means.

use crate::engine::store::read::{Entry, EntryId};
use crate::engine::store::{NodeLabel, Store, Value as Stored};
use crate::evidence_answers::{tool_failure_history_from_records, tool_task_evidence_from_records};
use crate::ir::GraphRecord;
use crate::local_project::percent_encode;
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::questions;
use crate::engine::tools::records::{Records, record_id};
use crate::engine::tools::row::{clean, error};
use crate::engine::tools::view::{View, by_id, repo_name};

/// How many links from what the handle means a report can be. A failure is one
/// away from its code, what else it is about is two away, and a later check of
/// that is three away.
pub const HOPS: usize = 3;
/// An attempt of a source is on code, and a later check of that code counts.
pub const CODE_HOPS: usize = 1;

/// Answers `failure_history`: the failed attempts on a symbol, a file or a
/// task, or those of a session or a source.
///
/// # Errors
///
/// When the store cannot be read.
pub fn failure_history(store: &Store, handle: &str) -> Result<Value, ToolError> {
    let view = View::new(store)?;
    let mut found = tasks(&view, handle)?;
    if !handle.is_empty() {
        let text = [("name", Stored::from(handle))];
        found.extend(questions::NAMED.ask(store, &text)?);
        for repo in view.repos() {
            let path = format!("{}/{handle}", repo_name(repo));
            found.extend_from_slice(&view.files(&path)?);
        }
        let from = [("from", Stored::from(handle))];
        for question in questions::ATTEMPTS_OF {
            found.extend(question.ask(store, &from)?);
        }
    }
    answer(&view, handle, &found, tool_failure_history_from_records)
}

/// Answers `task_evidence`: the claims, checks and code of a task.
///
/// # Errors
///
/// When the store cannot be read.
pub fn task_evidence(store: &Store, id_or_handle: &str) -> Result<Value, ToolError> {
    let view = View::new(store)?;
    let found = tasks(&view, id_or_handle)?;
    answer(&view, id_or_handle, &found, tool_task_evidence_from_records)
}

/// The tasks that a handle can mean: an address, `owner/repo#12`, `#12` or
/// `path.jsonl:id`.
fn tasks(view: &View<'_>, handle: &str) -> Result<Vec<Entry>, ToolError> {
    let store = view.store;
    let url = [("url", Stored::from(handle))];
    let mut found = questions::TASK_WITH_URL.ask(store, &url)?;
    if let Some(number) = handle
        .split_once('#')
        .and_then(|(_, number)| number.parse::<i64>().ok())
    {
        // GitHub reads the name of a repository in any case, so the number is
        // what an index can find.
        let number = [("number", Stored::from(number))];
        found.extend(questions::TASKS_NUMBERED.ask(store, &number)?);
    }
    if let Some((path, id)) = handle.rsplit_once(':') {
        let encoded = format!("{}:{}", percent_encode(path), percent_encode(id));
        for handle in [handle, &encoded] {
            let at = [("handle", Stored::from(handle))];
            found.extend(questions::TASK_AT.ask(store, &at)?);
        }
    }
    Ok(found)
}

/// The answer that `rules` give over what is around the node that `handle`
/// names and those in `found`.
fn answer(
    view: &View<'_>,
    handle: &str,
    found: &[Entry],
    rules: impl Fn(&[GraphRecord], &str) -> Value,
) -> Result<Value, ToolError> {
    let named = by_id(view.store, handle)?;
    let is_id = handle
        .split_once(':')
        .is_some_and(|(label, _)| NodeLabel::from_name(label).is_some());
    if named.is_none() && is_id && found.is_empty() {
        let about = json!({ "handle": clean(handle) });
        return Ok(error("no_match", None, about));
    }
    let seeds = named.iter().chain(found).map(Entry::id);
    let seeds: Vec<EntryId> = seeds.collect();
    let records = Records::around(view, seeds, HOPS, CODE_HOPS)?;
    // The rules read record IDs, and an answer repeats what it was asked.
    let asked = named.as_ref().map(record_id);
    let mut answer = rules(&records.list, asked.as_deref().unwrap_or(handle));
    records.show(&mut answer);
    if answer.get("store_coverage").is_some() {
        answer["store_coverage"] = coverage(view.store)?;
    }
    if asked.is_some() {
        for at in ["/handle", "/error/handle"] {
            if let Some(shown) = answer.pointer_mut(at) {
                *shown = json!(clean(handle));
            }
        }
    }
    Ok(answer)
}

/// Whether the store has a node of a label.
pub fn any(store: &Store, label: NodeLabel) -> Result<bool, ToolError> {
    let after = [("after", Stored::from(""))];
    Ok(!questions::any(label).ask(store, &after)?.is_empty())
}

/// Which kinds of facts the store has at all. An empty section of an answer
/// then says that nothing is known here, and not that nobody sent any.
pub fn coverage(store: &Store) -> Result<Value, ToolError> {
    let claims = any(store, NodeLabel::Observation)?
        || any(store, NodeLabel::Decision)?
        || any(store, NodeLabel::Failure)?;
    Ok(json!({
        "code_graph": any(store, NodeLabel::File)?,
        "agent_memory": claims,
        "project": any(store, NodeLabel::Task)?,
        // The store has no patches.
        "artifact": false,
        "verification": any(store, NodeLabel::Check)?,
    }))
}
