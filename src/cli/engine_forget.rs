//! `eg forget-repo` of a new store (ADR `the-database-is-the-engine`, step 6).
//!
//! The plan is that of [`crate::repo_evict`], from the records of the store.
//! The code and the logs go from the store itself, and not by a tombstone for
//! each record.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Context, Result};

use super::engine_read::{Beside, open_to_read, reports};
use super::engine_write::WriteStore;
use crate::adapters::evidence_edges::missing_inline_evidence_edges;
use crate::engine::extract::{Dangling, remove_repository};
use crate::engine::records;
use crate::engine::store::Store;
use crate::ir::{GraphRecord, NodeKind};
use crate::repo_evict::{
    EvictionPlan, EvictionRequest, eviction_event_id, eviction_records, plan_eviction,
};

pub(super) fn forget_repo(req: &EvictionRequest, data_dir: &Path, confirm: bool) -> Result<()> {
    let action = if confirm {
        let store = WriteStore::open(data_dir)?;
        let plan = plan(&store.store, req)?;
        let action = match (plan.already_evicted, plan.repair) {
            (true, _) => "already_evicted",
            (_, true) => "repaired",
            _ => "evicted",
        };
        if plan.already_evicted {
            // An older `eg` kept the content of the code.
            remove_repository(&store.store, &plan.repository_id)?;
        } else {
            evict(&store, &plan)?;
        }
        store.finish_forgetting()?;
        plan.to_envelope(action)
    } else {
        let plan = plan(&*open_to_read(data_dir)?, req)?;
        plan.to_envelope(match (plan.already_evicted, plan.repair) {
            (true, _) => "already_evicted",
            (_, true) => "repair_needed",
            _ => "dry_run",
        })
    };
    println!("{action}");
    Ok(())
}

/// What goes. A request that names no one repository ends the command.
fn plan(store: &Store, req: &EvictionRequest) -> Result<EvictionPlan> {
    let mut records = reports(store, &Beside::Whole, None)?;
    show_owners(&mut records);
    let mut known = records.clone();
    for record in &records {
        if let GraphRecord::Node {
            kind: NodeKind::Retraction,
            source_handle: Some(gone),
            id,
            ..
        } = record
            && *id == eviction_event_id(gone)
            && !records.iter().any(|record| record.id() == gone.as_str())
        {
            known.extend(records::repository(store, gone)?);
        }
    }
    match plan_eviction(&records, &known, req) {
        Ok(plan) => Ok(plan),
        Err(error) => {
            eprintln!("{}", error.to_json());
            std::process::exit(error.exit_code());
        }
    }
}

/// Brings `records` of the store to the form in which a plan finds what belongs
/// to a repository.
fn show_owners(records: &mut Vec<GraphRecord>) {
    for record in &mut *records {
        // A commit goes with its repository. No snapshot of it stays.
        if let GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } = record {
            *temporal = None;
        }
    }
    name_code_in_full(records);
    // The store keeps these links as fields of the report.
    let links = missing_inline_evidence_edges(records, &|_| false);
    records.extend(links);
}

/// Gives the links of a claim that a tool wrote the record IDs of this store.
///
/// A tool names a node by its key, and the claim keeps the ID that the tool
/// makes from it (`engine::tools::records::record_id`): the domain, `v1` and
/// the key twice. No record has that ID, so a plan would not find what the
/// claim is about.
fn name_code_in_full(records: &mut [GraphRecord]) {
    let whole: HashMap<String, String> = records
        .iter()
        .filter(|record| matches!(record, GraphRecord::Node { .. }))
        .filter_map(|record| {
            let (domain, key) = domain_and_hash(record.id())?;
            Some((
                format!("{domain}:{}", key.get(..32)?),
                record.id().to_owned(),
            ))
        })
        .collect();
    let in_full = |id: &str| {
        let (domain, key) = domain_and_hash(id)?;
        let (start, again) = key.split_at_checked(32)?;
        (start == again)
            .then(|| whole.get(&format!("{domain}:{start}")).cloned())
            .flatten()
    };
    for record in records {
        match record {
            GraphRecord::Node {
                evidence_links: Some(links),
                ..
            } => {
                for link in links {
                    let full = link.target_record_id.as_deref().and_then(in_full);
                    if full.is_some() {
                        link.target_record_id = full;
                    }
                }
            }
            GraphRecord::Edge { source, target, .. } => {
                for end in [source, target] {
                    if let Some(full) = in_full(end) {
                        *end = full;
                    }
                }
            }
            _ => {}
        }
    }
}

/// The two ends of a record ID, `<domain>:v<n>:<hash>`.
fn domain_and_hash(id: &str) -> Option<(&str, &str)> {
    let (domain, rest) = id.split_once(':')?;
    Some((domain, rest.split_once(':')?.1))
}

/// The IDs that `eg forget` and `eg forget-repo` hid, also those that a later
/// write brought back.
///
/// The store keeps one event for a repository, and no list of what went with
/// it. So a report that comes back without its repository is not found.
pub(super) fn forgotten_ids(records: &[GraphRecord]) -> Result<BTreeSet<String>> {
    let mut forgotten = BTreeSet::new();
    let mut returned = Vec::new();
    for record in records {
        if let GraphRecord::Node {
            kind: NodeKind::Retraction,
            source_handle: Some(target),
            id,
            ..
        } = record
        {
            forgotten.insert(target.to_string());
            if *id == eviction_event_id(target)
                && records.iter().any(|record| record.id() == target.as_str())
            {
                returned.push(target.to_string());
            }
        }
    }
    if returned.is_empty() {
        return Ok(forgotten);
    }
    let mut records = records.to_vec();
    show_owners(&mut records);
    for selector in returned {
        let request = EvictionRequest {
            selector,
            reason: "export".to_owned(),
            evicted_by: "export".to_owned(),
            transaction_time: None,
        };
        let plan = plan_eviction(&records, &records, &request)
            .map_err(|error| anyhow::anyhow!("{}", error.to_json()))
            .context("failed to find the records of a forgotten repository")?;
        for gone in eviction_records(&plan) {
            if let GraphRecord::Tombstone { deleted_id, .. } = gone {
                forgotten.insert(deleted_id);
            }
        }
    }
    Ok(forgotten)
}

/// Writes the event first, so that a second run can finish one that stopped.
fn evict(store: &WriteStore, plan: &EvictionPlan) -> Result<()> {
    let is_code = |record: &GraphRecord| {
        matches!(record, GraphRecord::Tombstone { deleted_id, .. }
            if deleted_id.starts_with("codegraph:") || deleted_id.starts_with("log:"))
    };
    let mut gone = eviction_records(plan);
    gone.retain(|record| !is_code(record));
    let (events, gone): (Vec<_>, Vec<_>) = gone
        .into_iter()
        .partition(|record| matches!(record, GraphRecord::Node { .. }));
    store
        .write_all(&events, Dangling::LeaveOut)
        .context("failed to write the eviction event")?;
    remove_repository(&store.store, &plan.repository_id)?;
    store
        .write_all(&gone, Dangling::LeaveOut)
        .context("failed to remove the reports of the repository")?;
    Ok(())
}
