//! `inspect_store` and `store_freshness`: what the store has, and whether the
//! code in it is that of a working tree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, NodeRef, Store, ValidTime};
use crate::evidence_answers::domain_category;
use crate::freshness::{Freshness, classify, probe};
use crate::identity::{compute_repository_identity, index_hidden_absent_source_inputs};
use crate::ir::{SnapshotHead, SourceSnapshotPayload};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::explore::domain;
use crate::engine::tools::view::{View, id_of, record_key, repo_name};
use crate::engine::tools::{questions, row};

/// The version of the layout of the nodes. This store has no older one.
const LAYOUT: u32 = 1;

/// The most code of an answer that is read to find its repositories.
const MOST_CITED: usize = 50;

/// Answers `inspect_store`: how much of each kind the store has.
///
/// # Errors
///
/// When the store cannot be read.
pub fn inspect_store(store: &Store) -> Result<Value, ToolError> {
    let view = View::new(store)?;
    let mut domains: BTreeMap<&str, BTreeMap<String, usize>> = BTreeMap::new();
    let mut versions: BTreeMap<String, usize> = BTreeMap::new();
    let mut live = 0;
    for label in NodeLabel::ALL {
        let count = store.count(questions::count(label).text, &[])?;
        if count == 0 {
            continue;
        }
        live += count;
        let (name, domain) = (label.name(), domain(label));
        let kinds = domains.entry(domain_category(domain)).or_default();
        kinds.insert(format!("{name} v{LAYOUT}"), count);
        versions.insert(format!("{domain}:{name}:{LAYOUT}"), count);
    }
    let totals = store.totals();
    let repositories: Vec<Value> = view
        .repos()
        .iter()
        .map(|repo| json!({ "id": id_of(repo), "identity_summary": identity(repo) }))
        .collect();
    Ok(json!({
        "ok": true,
        "snapshot_timestamp": row::time(ValidTime::now()),
        // A deleted node keeps its place, so that its past can be read.
        "records": totals.nodes + totals.edges,
        "nodes": live,
        "edges": totals.edges,
        "tombstones": totals.nodes.saturating_sub(live),
        "diagnostics": 0,
        "domain_counts": domains,
        "schema_versions": versions,
        "unknown_schema_versions": {},
        "repositories": repositories,
    }))
}

fn identity(repo: &Entry) -> String {
    let said = |name| repo.stored.text(name).map(row::clean);
    let source = said("identity").unwrap_or_else(|| "unknown".to_owned());
    let canonical = said("remote")
        .or_else(|| said("root_commit"))
        .unwrap_or_else(|| row::clean(repo_name(repo)));
    format!("{source}: {canonical}")
}

/// Answers `store_freshness`: whether the code in the store is that of the
/// working tree at `repo_path`.
///
/// # Errors
///
/// When the store cannot be read.
pub fn store_freshness(store: &Store, repo_path: &Path) -> Result<Value, ToolError> {
    let mut answer = json!({ "ok": true });
    stamp_freshness(store, &mut answer, repo_path)?;
    Ok(answer)
}

/// Adds the `freshness` object to an answer. An error has none.
///
/// # Errors
///
/// When the store cannot be read.
pub fn stamp_freshness(
    store: &Store,
    answer: &mut Value,
    repo_path: &Path,
) -> Result<(), ToolError> {
    if answer["ok"] == true {
        let view = View::new(store)?;
        let read = scans(&view, answer)?;
        let mut freshness = freshness(&view, repo_path)?;
        if freshness["verdict"] == Freshness::Unknown.code() && !read.is_empty() {
            freshness["message"] = json!(NO_TREE);
        }
        freshness["repositories"] = json!(read);
        answer["freshness"] = freshness;
    }
    Ok(())
}

/// The message when no working tree can be compared, which is always so for a
/// served store of several repositories.
const NO_TREE: &str = "no working tree to compare with; `repositories` names the commit of each \
                       repository that the store has read, and when";

/// The last scan of each repository that `answer` cites code of. An answer
/// that cites no code is about each repository.
///
/// The verdict compares one working tree. A store that a server holds has
/// several repositories and no working tree of any. A caller can then only
/// compare the commits.
fn scans(view: &View<'_>, answer: &Value) -> Result<Vec<Value>, ToolError> {
    let mut ids = BTreeSet::new();
    cited(answer, &mut ids);
    let mut repos = BTreeSet::new();
    for (label, key) in ids {
        if let Some(entry) = view.store.entry(&NodeRef::new(label, key))?
            && let Some(repo) = view.owner(&entry)?
        {
            repos.insert(repo.id());
        }
    }
    Ok(view
        .repos()
        .iter()
        .filter(|repo| repos.is_empty() || repos.contains(&repo.id()))
        .filter_map(|repo| {
            let mut scan = json!(stored(repo)?);
            scan["name"] = json!(row::clean(repo_name(repo)));
            Some(scan)
        })
        .collect())
}

/// Collects the first code that the rows of `answer` name.
fn cited<'a>(answer: &'a Value, found: &mut BTreeSet<(NodeLabel, &'a str)>) {
    match answer {
        Value::Array(rows) => rows.iter().for_each(|row| cited(row, found)),
        Value::Object(fields) => {
            for (name, value) in fields {
                if found.len() >= MOST_CITED {
                    return;
                }
                if matches!(name.as_str(), "record_id" | "id")
                    && let Some((label, key)) = value.as_str().and_then(|id| id.split_once(':'))
                    && let Some(label @ (NodeLabel::Symbol | NodeLabel::File | NodeLabel::Repo)) =
                        NodeLabel::from_name(label)
                {
                    found.insert((label, key));
                } else {
                    cited(value, found);
                }
            }
        }
        _ => {}
    }
}

fn freshness(view: &View<'_>, repo_path: &Path) -> Result<Value, ToolError> {
    let here = compute_repository_identity(repo_path, None).id;
    let repos = view.repos();
    let same = repos
        .iter()
        .find(|repo| record_key(&here) == Some(repo.key()));
    // The one repository of a store is meant also when the working tree has
    // another identity, such as a clone with no remote.
    let mut scanned = repos.iter().filter(|repo| stored(repo).is_some());
    let only = scanned.next().filter(|_| scanned.next().is_none());
    let repo = same.filter(|repo| stored(repo).is_some()).or(only);
    let snapshot = repo.and_then(stored);
    let (head, dirty) = probe(repo_path);
    let mut verdict = classify(snapshot.as_ref(), &head, dirty);
    if verdict.is_fresh()
        && let Some(repo) = repo
    {
        // Git does not call a file changed that a sparse checkout leaves out.
        for path in index_hidden_absent_source_inputs(repo_path) {
            let files = view.files(&format!("{}/{path}", repo_name(repo)))?;
            if files.iter().any(|file| file.live) {
                verdict = Freshness::StaleDirty;
            }
        }
    }
    let snapshot = snapshot.map_or_else(|| json!({ "state": "pre_stamping" }), |s| json!(s));
    Ok(json!({
        "verdict": verdict.code(),
        "fresh": verdict.is_fresh(),
        "repository_id": repo.or(same).map_or(here, id_of),
        "repo_path": repo_path.display().to_string(),
        "stored_snapshot": snapshot,
        "current_head": head,
        "current_dirty": dirty,
        "message": verdict.message(),
    }))
}

/// The state of the code that the last scan of a repository read. A
/// repository that only a log names has none.
fn stored(repo: &Entry) -> Option<SourceSnapshotPayload> {
    let time = ValidTime::from_micros(repo.stored.integer("ingested")?);
    Some(SourceSnapshotPayload {
        head: repo
            .stored
            .text("head")
            .map_or(SnapshotHead::NoGit, |sha| SnapshotHead::Commit {
                sha: sha.to_owned(),
            }),
        dirty: repo.stored.flag("dirty").unwrap_or_default(),
        repository_id: id_of(repo),
        scanned_at: row::time(time)?,
    })
}
