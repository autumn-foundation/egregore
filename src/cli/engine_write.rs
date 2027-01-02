//! The commands that write reports, on the new store (ADR
//! `the-database-is-the-engine`, step 6).
//!
//! A command that writes makes its records from what the store has, and that
//! stays so. What changes is where it reads and writes. `docs/schema/lanes.md`
//! has the list.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Context, Result};

use aletheiadb::StorageError;

use super::engine_read::{Beside, reports};
use super::validate_existing_embedded_store;
use crate::adapters::evidence_edges::inline_link_defects;
use crate::adapters::{
    AdapterError, AdapterResult, DanglingCitationPolicy, IngestFailure, IngestReport,
    STORE_CONTENDED_CODE,
};
use crate::engine::extract::{Dangling, Reported, erase_leftovers, write_reports};
use crate::engine::local::Local;
use crate::engine::records::{self, Past};
use crate::engine::store::{Store, StoreError};
use crate::engine::tools::Sightings;
use crate::ir::{GraphRecord, LogPayload, NodeKind};
use crate::memory_rules::StoredLookup;

/// A store that this command has open, and what it holds.
pub(super) struct WriteStore {
    pub(super) store: Store,
    /// The live record of each ID, set by [`Self::records`].
    live: HashMap<String, GraphRecord>,
}

/// Whether `data_dir` is a store of the new kind.
pub(super) fn is_new(data_dir: &Path) -> bool {
    Store::is_in(data_dir)
}

/// Whether a command that makes a store makes one of the new kind here.
pub(crate) fn is_or_becomes_new(data_dir: &Path) -> bool {
    Store::is_in(data_dir) || Store::can_begin_in(data_dir)
}

impl WriteStore {
    /// Opens a store that is there.
    pub(super) fn open(data_dir: &Path) -> Result<Self> {
        validate_existing_embedded_store(data_dir)?;
        Self::open_or_make(data_dir)
    }

    /// Opens a store, or makes one in an empty directory.
    pub(super) fn open_or_make(data_dir: &Path) -> Result<Self> {
        super::check_new_or_empty(data_dir)?;
        let store = open_store(data_dir)?;
        let live = HashMap::new();
        Ok(Self { store, live })
    }

    /// Every report, the code that reports name, and what somebody forgot.
    pub(super) fn records(&mut self) -> Result<Vec<GraphRecord>> {
        let records = reports(&self.store, &Beside::Named, None)?;
        let live = records.iter();
        self.live = live.map(|r| (r.id().to_owned(), r.clone())).collect();
        Ok(records)
    }

    /// The records of [`Self::records`], and the code that `handle` names, so a
    /// refusal can say that it is code.
    pub(super) fn records_and(&mut self, handle: &str) -> Result<Vec<GraphRecord>> {
        let mut records = self.records()?;
        if !self.live.contains_key(handle) {
            let named = [crate::graph_index::Selector::ById(handle.to_owned())];
            records.extend(crate::engine::records::read(&self.store, &named)?);
        }
        Ok(records)
    }

    /// Refuses to forget one hour of a kind of span. The store has the numbers
    /// of an hour, and makes its record from them.
    pub(super) fn can_forget(&self, handle: &str) -> Result<()> {
        let is_hour = |id: &str| {
            matches!(self.live.get(id), Some(GraphRecord::Node { log: Some(log), .. })
                if matches!(**log, LogPayload::SpanBucket(_)))
        };
        let of_hour = match self.live.get(handle) {
            Some(GraphRecord::Edge { source, target, .. }) => is_hour(source) || is_hour(target),
            _ => is_hour(handle),
        };
        anyhow::ensure!(
            !of_hour,
            "{handle} is an hour of a kind of span, and this store cannot forget one alone: \
             forget the span signature that it belongs to"
        );
        Ok(())
    }

    /// Writes `records`, which are `what`, all or none. A report says all of its
    /// links each time it is written, and a copy of one from the store comes
    /// without them. So this writes only what differs from the store.
    pub(super) fn write(&self, records: &[GraphRecord], what: &str) -> Result<()> {
        self.write_new(records, what, Dangling::Refuse)
    }

    /// As [`Self::write`], for a receipt that can name evidence that is gone:
    /// that is what `eg retire --reason drifted` says.
    pub(super) fn write_receipt(&self, records: &[GraphRecord], what: &str) -> Result<()> {
        self.write_new(records, what, Dangling::LeaveOut)
    }

    fn write_new(&self, records: &[GraphRecord], what: &str, dangling: Dangling) -> Result<()> {
        let is_new = |r: &&GraphRecord| self.live.get(r.id()) != Some(*r);
        let new: Vec<GraphRecord> = records.iter().filter(is_new).cloned().collect();
        self.write_all(&new, dangling)
            .with_context(|| format!("failed to write {what} to store"))?;
        Ok(())
    }

    /// Finishes a command that forgets: erases what is left of the content that
    /// went, and saves the indexes.
    pub(super) fn finish_forgetting(&self) -> Result<()> {
        erase_leftovers(&self.store).context("failed to erase what was forgotten")?;
        self.store.save().context("failed to save the indexes")
    }

    /// Writes reports and saves the indexes.
    pub(super) fn write_all(
        &self,
        records: &[GraphRecord],
        dangling: Dangling,
    ) -> Result<Reported> {
        let done = write_reports(&self.store, records, None, dangling)?;
        for link in &done.unlinked {
            eprintln!(
                "left out: {}:{} {} {}, which the store does not have",
                link.from.label.name(),
                link.from.key,
                link.relation,
                link.to
            );
        }
        self.store.save().context("failed to save the indexes")?;
        Ok(done)
    }
}

/// What the checks of a decision ask. The records that they get have every
/// report already.
impl StoredLookup for WriteStore {
    fn read_back(&self, id: &str) -> AdapterResult<Option<GraphRecord>> {
        Ok(self.live.get(id).cloned())
    }

    fn has_commit_observation(&self, id: &str) -> bool {
        id.starts_with("codegraph:")
    }

    fn read_with_commits(&self, ids: &BTreeSet<String>) -> AdapterResult<Vec<GraphRecord>> {
        let read = records::past(&self.store, &Past::Named(ids.clone()), None);
        let (records, _) = read.map_err(|error| AdapterError::Rejected {
            record_id: ids.iter().next().cloned().unwrap_or_default(),
            message: error.to_string(),
        })?;
        Ok(records)
    }

    fn read_all_records_physical(&self) -> AdapterResult<Vec<GraphRecord>> {
        Ok(self.live.values().cloned().collect())
    }
}

/// Opens a new store to write to it.
pub(super) fn open_store(data_dir: &Path) -> Result<Store> {
    Store::open(data_dir).map_err(|error| open_error(data_dir, error))
}

/// Writes reports of `eg watch`. `eg serve` can have the store open for a
/// while, so this waits as a tool of `eg mcp` does.
pub(crate) fn write_new(data_dir: &Path, records: &[GraphRecord]) -> Result<()> {
    let written = Local::write(data_dir, |store| {
        write_reports(store, records, None, Dangling::LeaveOut)
    });
    written.map_err(|error| open_error(data_dir, error))??;
    Ok(())
}

/// `eg ingest` of reports.
pub(super) fn ingest(
    records: &[GraphRecord],
    data_dir: &Path,
    policy: DanglingCitationPolicy,
) -> Result<IngestReport> {
    // The store keeps code as the extractor reads it, with facts that a scan
    // file does not have. An importer can name the repository or a file that
    // its reports are about: that is no code, and `write_all` leaves it out.
    let is_code = |record: &GraphRecord| match record {
        GraphRecord::Node { kind, .. } => {
            *kind == NodeKind::DependencyDeclaration
                || crate::redaction::is_code_graph_kind(*kind)
                    && !matches!(
                        kind,
                        NodeKind::Repository | NodeKind::File | NodeKind::Diagnostic
                    )
        }
        GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => false,
    };
    anyhow::ensure!(
        !records.iter().any(is_code),
        "this file has code, and {} reads code from its repository: \
         run `eg refresh <repository> --data-dir {}`",
        data_dir.display(),
        data_dir.display()
    );
    let dangling = match policy {
        DanglingCitationPolicy::Quarantine => Dangling::LeaveOut,
        DanglingCitationPolicy::RejectBatch => Dangling::Refuse,
    };
    let store = WriteStore::open_or_make(data_dir)?;
    let mut report = IngestReport {
        attempted: records.len(),
        ..IngestReport::default()
    };
    let wrong = wrong_links(&store.store, records)?;
    let refused = |record: &GraphRecord| match record {
        GraphRecord::Edge { source, target, .. } => {
            wrong.contains_key(source.as_str()) || wrong.contains_key(target.as_str())
        }
        _ => wrong.contains_key(record.id()),
    };
    let nothing = policy == DanglingCitationPolicy::RejectBatch && !wrong.is_empty();
    for record in records.iter().filter(|record| nothing || refused(record)) {
        let why = wrong.get(record.id()).cloned();
        let why = why.unwrap_or_else(|| "it goes with a refused report".to_owned());
        report.failures.push(IngestFailure {
            record_id: record.id().to_owned(),
            message: why,
        });
    }
    report.failed = report.failures.len();
    if nothing {
        return Ok(report);
    }
    let good: Vec<GraphRecord>;
    let records = if wrong.is_empty() {
        records
    } else {
        let taken = records.iter().filter(|record| !refused(record));
        good = taken.cloned().collect();
        &good
    };
    let done = store.write_all(records, dangling)?;
    for (kind, count) in &done.no_place {
        eprintln!("left out: {count} {kind} records, which this store does not keep");
    }
    let left_out: usize = done.no_place.values().sum();
    let inserted = crate::engine::service::versions(&done.receipt);
    // A record can be several nodes and links, or a part of one.
    let kept = records.len() - left_out;
    let inserted = inserted.min(kept);
    Ok(IngestReport {
        succeeded: kept,
        inserted,
        unchanged: kept - inserted,
        ..report
    })
}

/// The reports with a link that says something wrong, and what: it names a
/// commit at which the store does not have the target, or two links to one
/// target disagree. A link to nothing is not one of these.
fn wrong_links(store: &Store, records: &[GraphRecord]) -> Result<BTreeMap<String, String>> {
    let seen = Sightings::new(store)?;
    let mut here: BTreeSet<(&str, &str)> = BTreeSet::new();
    for record in records {
        if let GraphRecord::Node {
            id,
            temporal: Some(then),
            ..
        } = record
        {
            here.insert((id, &then.git_commit));
        }
    }
    let failed = RefCell::new(None);
    let has_commit = |id: &str, sha: &str| {
        here.contains(&(id, sha))
            || seen.at(id, sha).map_or_else(
                |error| {
                    failed.replace(Some(error));
                    false
                },
                |seen| seen.unwrap_or(true),
            )
    };
    let current = |id: &str| {
        seen.now(id).unwrap_or_else(|error| {
            failed.replace(Some(error));
            None
        })
    };
    let wrong = inline_link_defects(records, &has_commit, &current);
    let wrong = wrong.into_iter().map(|(id, why)| (id.to_owned(), why));
    let wrong = wrong.collect();
    if let Some(error) = failed.into_inner() {
        return Err(anyhow::Error::new(error).context("failed to check the links"));
    }
    Ok(wrong)
}

/// Another process, such as `eg serve`, can have the store open, or the key of
/// an encrypted store is not there. A script finds the code on stdout.
pub(super) fn open_error(data_dir: &Path, error: StoreError) -> anyhow::Error {
    if let StoreError::Database(aletheiadb::Error::Storage(StorageError::DatabaseLocked {
        ..
    })) = &error
    {
        let envelope = serde_json::json!({
            "ok": false,
            "error": {
                "code": STORE_CONTENDED_CODE,
                "message": error.to_string(),
                "data_dir": data_dir.display().to_string(),
                "remedy": "send the records to the `eg serve` that has this store open, or \
                           stop it and try again",
            },
        });
        println!("{envelope}");
        return anyhow::anyhow!("{STORE_CONTENDED_CODE}: {error}");
    }
    if let StoreError::Encryption(why) = &error {
        let envelope = serde_json::json!({
            "ok": false,
            "error": {
                "code": why.code(),
                "message": why.to_string(),
                "data_dir": data_dir.display().to_string(),
            },
        });
        println!("{envelope}");
        return anyhow::anyhow!("{why}");
    }
    anyhow::Error::new(error).context(format!("failed to open store {}", data_dir.display()))
}
