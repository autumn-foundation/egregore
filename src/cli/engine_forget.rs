//! `eg forget-repo` of a new store (ADR `the-database-is-the-engine`, step 6).
//!
//! The plan is that of [`crate::repo_evict`], from the records of the store.
//! The code and the logs go from the store itself, and not by a tombstone for
//! each record.

use std::path::Path;

use anyhow::{Context, Result};

use super::engine_read::{Beside, open_to_read, reports};
use super::engine_write::NewStore;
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
        let store = NewStore::open(data_dir)?;
        let plan = plan(&store.store, req)?;
        let action = match (plan.already_evicted, plan.repair) {
            (true, _) => "already_evicted",
            (_, true) => "repaired",
            _ => "evicted",
        };
        if !plan.already_evicted {
            evict(&store, &plan)?;
        }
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
    for record in &mut records {
        // A commit goes with its repository. No snapshot of it stays.
        if let GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } = record {
            *temporal = None;
        }
    }
    // The store keeps these links as fields of the report.
    let links = missing_inline_evidence_edges(&records, &|_| false);
    records.extend(links);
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

/// Writes the event first, so that a second run can finish one that stopped.
fn evict(store: &NewStore, plan: &EvictionPlan) -> Result<()> {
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
        .write(&events, Dangling::LeaveOut)
        .context("failed to write the eviction event")?;
    remove_repository(&store.store, &plan.repository_id)?;
    store
        .write(&gone, Dangling::LeaveOut)
        .context("failed to remove the reports of the repository")?;
    Ok(())
}
