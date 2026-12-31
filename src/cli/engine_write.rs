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
    AdapterError, AdapterResult, DanglingCitationPolicy, EmbeddedAletheiaSink, IngestFailure,
    IngestReport, STORE_CONTENDED_CODE, ingest_records,
};
use crate::daemon::StoredLookup;
use crate::engine::extract::{Dangling, Reported, write_reports};
use crate::engine::local::Local;
use crate::engine::records::{self, Past};
use crate::engine::store::{Store, StoreError};
use crate::engine::tools::Sightings;
use crate::forget::retraction_tombstone_id;
use crate::ir::{GraphRecord, LogPayload, NodeKind};
use crate::repo_evict::eviction_event_id;

/// The store that a command reads and then writes to, of either kind.
pub(super) enum WriteStore {
    Old(Box<EmbeddedAletheiaSink>),
    New(Box<NewStore>),
}

impl WriteStore {
    /// Opens a store that is there.
    pub(super) fn open(data_dir: &Path) -> Result<Self> {
        if is_new(data_dir) {
            return Ok(Self::New(Box::new(NewStore::open(data_dir)?)));
        }
        validate_existing_embedded_store(data_dir)?;
        Self::open_or_make(data_dir)
    }

    /// Opens a store, or makes one of the old kind.
    pub(super) fn open_or_make(data_dir: &Path) -> Result<Self> {
        if is_new(data_dir) {
            return Self::open(data_dir);
        }
        let sink = EmbeddedAletheiaSink::open(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        Ok(Self::Old(Box::new(sink)))
    }

    /// The live records.
    pub(super) fn records(&mut self) -> Result<Vec<GraphRecord>> {
        match self {
            Self::Old(sink) => sink
                .read_all_records()
                .map_err(|e| anyhow::anyhow!("failed to read from embedded store: {e}")),
            Self::New(store) => store.records(),
        }
    }

    /// What the checks of a record ask.
    pub(super) fn lookup(&self) -> &dyn StoredLookup {
        match self {
            Self::Old(sink) => &**sink,
            Self::New(store) => &**store,
        }
    }

    /// Writes `records`, which are `what`, all or none.
    pub(super) fn write(&mut self, records: &[GraphRecord], what: &str) -> Result<()> {
        match self {
            Self::Old(sink) => {
                let report = ingest_records(records, sink.as_mut());
                if !report.is_success() {
                    for failure in &report.failures {
                        eprintln!("{}: {}", failure.record_id, failure.message);
                    }
                    anyhow::bail!("failed to write {what} to store");
                }
                sink.persist_indexes()
                    .context("failed to persist the embedded store")
            }
            Self::New(store) => {
                // A report says all of its links each time it is written, and
                // a copy of one from the store comes without them.
                let is_new = |r: &&GraphRecord| store.live.get(r.id()) != Some(*r);
                let new: Vec<GraphRecord> = records.iter().filter(is_new).cloned().collect();
                let done = store.write(&new, Dangling::Refuse);
                done.with_context(|| format!("failed to write {what} to store"))?;
                Ok(())
            }
        }
    }
}

/// A new store that this command has open, and what it holds.
pub(super) struct NewStore {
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

impl NewStore {
    /// Opens the store to write to it.
    pub(super) fn open(data_dir: &Path) -> Result<Self> {
        let store = open_store(data_dir)?;
        let live = HashMap::new();
        Ok(Self { store, live })
    }

    /// Every report, the code that reports name, and what somebody forgot.
    pub(super) fn records(&mut self) -> Result<Vec<GraphRecord>> {
        let mut records = reports(&self.store, &Beside::Named, None)?;
        let live = records.iter();
        self.live = live.map(|r| (r.id().to_owned(), r.clone())).collect();
        let forgotten = records.iter().filter_map(|record| match record {
            GraphRecord::Node {
                kind: NodeKind::Retraction,
                source_handle: Some(target),
                id,
                ..
            } if *id != eviction_event_id(target) && !self.live.contains_key(target.as_str()) => {
                Some(target.to_string())
            }
            _ => None,
        });
        let forgotten: BTreeSet<String> = forgotten.collect();
        records.extend(forgotten.into_iter().map(|target| {
            let (id, schema_version) = retraction_tombstone_id(&target);
            GraphRecord::Tombstone {
                id,
                schema_version,
                summary: format!("{target} was retracted"),
                deleted_id: target,
                producer: None,
            }
        }));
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

    /// Writes reports and saves the indexes.
    pub(super) fn write(&self, records: &[GraphRecord], dangling: Dangling) -> Result<Reported> {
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
impl StoredLookup for NewStore {
    fn read_back(&self, id: &str) -> AdapterResult<Option<GraphRecord>> {
        Ok(self.live.get(id).cloned())
    }

    fn has_commit_observation(&self, id: &str) -> bool {
        id.starts_with("codegraph:")
    }

    fn repositories_share_a_commit(&self) -> AdapterResult<bool> {
        Ok(false)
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
    // file does not have.
    let is_code = |record: &GraphRecord| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::Symbol | NodeKind::Commit,
                ..
            }
        )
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
    let store = NewStore::open(data_dir)?;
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
    let done = store.write(records, dangling)?;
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

/// Another process, such as `eg serve`, can have the store open.
fn open_error(data_dir: &Path, error: StoreError) -> anyhow::Error {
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
    anyhow::Error::new(error).context(format!("failed to open store {}", data_dir.display()))
}
