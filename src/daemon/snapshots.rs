//! The full store reads the daemon keeps between writes.
//!
//! The daemon keeps the records as they are *stored*, plus the HEAD view of
//! them, and rebuilds anything else from the stored records on demand. Over a
//! `scan-history` ingest the stored records are deltas; the state at every
//! commit is one copy of the tree per commit, which cost most of every read
//! and stayed resident (issue #638). No reader needs all of it:
//!
//! - a current-state verb answers from the HEAD view ([`CurrentState`]);
//! - a verb about one name, path or record ID at past commits rebuilds only
//!   the records it names ([`StoredRecords::at_every_commit`]);
//! - a verb pinned to a commit rebuilds that commit
//!   ([`StoredRecords::under`]).

use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{
        Arc, Mutex, OnceLock, PoisonError, RwLockReadGuard, TryLockError,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use super::{ApiError, Deadline, ToolAnswer, packed_records::PackedRecords};
use crate::{
    adapters::{AdapterResult, EmbeddedAletheiaSink},
    history_delta::{CommitFilter, HistoryView, HistoryWindow, StoreHistory},
    idle_release::ReleaseIdle,
    ir::GraphRecord,
    query::{self as graph_query, CorpusMode, RepositoryIndex},
};

/// The records of the store as they are stored: a delta-encoded history is
/// not rebuilt.
#[derive(Debug)]
pub(super) struct StoredRecords {
    records: Vec<GraphRecord>,
    /// The last version of each code node that `eg refresh` retired, which
    /// `records` leaves out.
    retired_nodes: Vec<GraphRecord>,
    /// The containment parents of tombstoned records, to attribute a retired
    /// node to its repository. Empty when no code node is retired.
    retired_parents: BTreeMap<String, String>,
    history: OnceLock<Option<StoreHistory>>,
    index: OnceLock<RepositoryIndex>,
}

impl StoredRecords {
    /// Reads the store. The caller holds the store lock; everything derived
    /// from the read is worked out later, without the lock.
    pub(super) fn read(sink: &EmbeddedAletheiaSink) -> AdapterResult<Self> {
        let records = sink.read_all_records_physical()?;
        let retired_nodes = sink.read_retired_code_nodes()?;
        let retired_parents = if retired_nodes.is_empty() {
            BTreeMap::new()
        } else {
            sink.tombstoned_record_parents()?
        };
        Ok(Self {
            records,
            retired_nodes,
            retired_parents,
            history: OnceLock::new(),
            index: OnceLock::new(),
        })
    }

    /// Some records of the store, for [`Self::at_every_commit`].
    pub(super) const fn part(records: Vec<GraphRecord>) -> Self {
        Self {
            records,
            retired_nodes: Vec::new(),
            retired_parents: BTreeMap::new(),
            history: OnceLock::new(),
            index: OnceLock::new(),
        }
    }

    /// The stored records. A record that did not change between two commits
    /// is here once, stamped with the commit that wrote it.
    pub(super) fn records(&self) -> &[GraphRecord] {
        &self.records
    }

    pub(super) fn retired_nodes(&self) -> &[GraphRecord] {
        &self.retired_nodes
    }

    pub(super) const fn retired_parents(&self) -> &BTreeMap<String, String> {
        &self.retired_parents
    }

    /// The repository index of the store.
    ///
    /// The stored records give the same index as the rebuilt ones: a rebuilt
    /// copy adds no ID, no edge and no endpoint, and the store read puts
    /// every tombstone after all nodes and before all edges, so no copy moves
    /// across one.
    pub(super) fn index(&self) -> &RepositoryIndex {
        self.index
            .get_or_init(|| RepositoryIndex::build(&self.records))
    }

    fn history(&self) -> Option<&StoreHistory> {
        self.history
            .get_or_init(|| StoreHistory::of(&self.records))
            .as_ref()
    }

    /// The `wanted` records at every commit they are live at: what
    /// `EmbeddedAletheiaSink::read_all_records` holds of them, in the same
    /// order. `wanted` must not look at `temporal`.
    pub(super) fn at_every_commit(
        &self,
        wanted: impl Fn(&GraphRecord) -> bool,
    ) -> Vec<GraphRecord> {
        // Test hook, compiled out of release binaries: makes the rebuild slow
        // so a test can prove that each verb checks its deadline after it
        // (`a_rebuild_that_outlasts_the_budget_is_a_query_timeout`).
        #[cfg(debug_assertions)]
        if let Some(delay) = std::env::var("EGREGORE_TEST_PARTIAL_REBUILD_DELAY_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
        {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        self.history().map_or_else(
            || self.records.iter().filter(|r| wanted(r)).cloned().collect(),
            |history| history.rebuild(&self.records, &HistoryView::EveryCommit, &wanted),
        )
    }

    /// Every record at the commits `commits` selects, plus every commit's
    /// topology (ADR 0016). Borrowed when the store holds no delta-encoded
    /// history.
    pub(super) fn under(&self, commits: CommitFilter) -> Cow<'_, [GraphRecord]> {
        self.history().map_or_else(
            || Cow::Borrowed(self.records.as_slice()),
            |history| {
                let view = HistoryView::Window(HistoryWindow {
                    commits,
                    classes: None,
                });
                Cow::Owned(history.rebuild(&self.records, &view, |_| true))
            },
        )
    }
}

/// The store at HEAD, for the current-state verbs.
#[derive(Debug)]
pub(super) struct CurrentState {
    stored: Arc<StoredRecords>,
    /// The head view (ADR 0015); `None` when the store holds no
    /// delta-encoded history, so the stored records are it.
    head: Option<Vec<GraphRecord>>,
}

impl CurrentState {
    pub(super) fn of(stored: Arc<StoredRecords>) -> Self {
        let head = stored
            .history()
            .map(|history| history.rebuild(&stored.records, &HistoryView::Head, |_| true));
        // Worked out here, before the first query needs it.
        stored.index();
        Self { stored, head }
    }

    /// The state at HEAD plus the last version of everything deleted before
    /// it. Use [`Self::anchored`] for the state at HEAD alone.
    pub(super) fn records(&self) -> &[GraphRecord] {
        self.head.as_deref().unwrap_or(&self.stored.records)
    }

    pub(super) fn stored(&self) -> &StoredRecords {
        &self.stored
    }

    pub(super) fn index(&self) -> &RepositoryIndex {
        self.stored.index()
    }

    /// The corpus a current-state verb answers from, as `eg query` picks it:
    /// one HEAD version per live ID when the store knows its HEAD, else every
    /// stored record.
    pub(super) fn anchored(&self) -> (CorpusMode, Cow<'_, [GraphRecord]>) {
        let records = self.records();
        if graph_query::store_has_source_snapshot(records) {
            let anchored = graph_query::head_anchored_view(records, self.index());
            (
                CorpusMode::HeadAnchored,
                Cow::Owned(anchored.into_iter().cloned().collect()),
            )
        } else {
            (CorpusMode::SingleSnapshot, Cow::Borrowed(records))
        }
    }
}

/// A kept read and the write count it was read at.
type Kept<T> = Option<(u64, Arc<T>)>;

/// The write count of the store and the full reads kept under it.
///
/// A full read of the store walks every node under the store read lock,
/// and the one write worker waits for that lock. A read of 140,000 records
/// takes seconds, so readers that each read the store, and writes that each
/// read it to check their evidence links, kept the writer waiting and
/// filled the write queue (`queue_full`). A snapshot here is read once per
/// write and shared, so the lock is held for a full read at most once
/// between two writes, by whoever asks first.
///
/// The generation moves after each write is visible and before its writer
/// hears back (`spawn_write_worker`). A snapshot read under the lock at
/// generation `g` holds every write that `g` counts, and a client that saw
/// its write succeed asks at a later generation, so it never gets a
/// snapshot without that write.
///
/// Lock order: the `head` slot, then another snapshot slot, then the store
/// lock. Never take a slot while holding the store lock: a reader that holds
/// a slot waits for the store lock.
#[derive(Default)]
pub(super) struct StoreSnapshots {
    generation: AtomicU64,
    stored: Mutex<Kept<StoredRecords>>,
    /// Built from `stored`; a write that only checks its evidence never
    /// builds it.
    head: Mutex<Kept<CurrentState>>,
    /// The answer of `GET /v1/records`.
    current: Mutex<Kept<PackedRecords>>,
    /// The answer of the `inspect_store` verb.
    summary: Mutex<Kept<ToolAnswer>>,
    /// The answer of the `freshness_basis` verb.
    freshness: Mutex<Kept<ToolAnswer>>,
    /// When a reader last took a snapshot, of any kind.
    used: Mutex<Option<Instant>>,
}

/// Empties `slot` unless a reader holds it or a snapshot from it.
fn release_unused<T>(slot: &Mutex<Kept<T>>) {
    let kept = slot
        .try_lock()
        .ok()
        .and_then(|mut slot| slot.take_if(|(_, snapshot)| Arc::strong_count(snapshot) == 1));
    // Dropped with the slot free.
    drop(kept);
}

impl ReleaseIdle for StoreSnapshots {
    fn release_idle(&self, cutoff: Instant) {
        let used = *self.used.lock().unwrap_or_else(PoisonError::into_inner);
        if used.is_none_or(|used| used >= cutoff) {
            return;
        }
        // The head view holds the stored records, so it goes first.
        release_unused(&self.head);
        release_unused(&self.stored);
        release_unused(&self.current);
        release_unused(&self.summary);
        release_unused(&self.freshness);
    }
}

/// Empties `slot` unless a reader holds it.
fn release<T>(slot: &Mutex<Kept<T>>) {
    let kept = match slot.try_lock() {
        Ok(mut slot) => slot.take(),
        Err(TryLockError::Poisoned(slot)) => slot.into_inner().take(),
        Err(TryLockError::WouldBlock) => None,
    };
    // Dropped with the slot free.
    drop(kept);
}

impl StoreSnapshots {
    /// Notes that a reader takes a snapshot now.
    fn note_use(&self) {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    /// The writes the write worker has finished since the daemon started.
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// The generation of the kept stored records, if any.
    #[cfg(test)]
    pub(super) fn kept_stored_at(&self) -> Option<u64> {
        self.hold_stored().as_ref().map(|(at, _)| *at)
    }

    /// Whether a head view is kept, at any generation.
    #[cfg(test)]
    pub(super) fn keeps_head(&self) -> bool {
        self.head
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Holds the stored-records slot, as a read in progress does.
    #[cfg(test)]
    pub(super) fn hold_stored(&self) -> std::sync::MutexGuard<'_, Kept<StoredRecords>> {
        self.stored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Counts one finished write. The write worker calls it once the write
    /// is visible.
    ///
    /// Every kept snapshot is out of date from here on, so they all go. One
    /// that stayed held gigabytes until the next read of its kind, if any
    /// came. A slot that a reader holds is left to it: the write worker must
    /// not wait for a reader.
    pub(super) fn wrote(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        release(&self.head);
        release(&self.stored);
        release(&self.current);
        release(&self.summary);
        release(&self.freshness);
    }

    /// The stored records, read with `read` under the store lock from `lock`
    /// unless they are kept, and the generation they were read at.
    pub(super) fn stored<'a>(
        &self,
        deadline: Deadline,
        lock: impl FnOnce() -> Result<RwLockReadGuard<'a, EmbeddedAletheiaSink>, ApiError>,
        read: impl FnOnce(&EmbeddedAletheiaSink) -> Result<StoredRecords, ApiError>,
    ) -> Result<(u64, Arc<StoredRecords>), ApiError> {
        self.snapshot(&self.stored, deadline, lock, read)
    }

    /// The stored records if they are kept and no write landed since. Never
    /// reads the store or waits for a reader.
    pub(super) fn stored_if_kept(&self) -> Option<Arc<StoredRecords>> {
        let kept = self.stored.try_lock().ok()?;
        let (at, stored) = kept.as_ref()?;
        (*at == self.generation()).then(|| Arc::clone(stored))
    }

    /// The store at HEAD, from [`Self::stored`].
    ///
    /// Building the head view is pure work over the stored records, so it
    /// runs after the store lock is released: the write worker does not wait
    /// for it.
    pub(super) fn head<'a>(
        &self,
        deadline: Deadline,
        lock: impl FnOnce() -> Result<RwLockReadGuard<'a, EmbeddedAletheiaSink>, ApiError>,
        read: impl FnOnce(&EmbeddedAletheiaSink) -> Result<StoredRecords, ApiError>,
    ) -> Result<Arc<CurrentState>, ApiError> {
        self.head_built_by(deadline, lock, read, CurrentState::of)
    }

    /// [`Self::head`] with the build step supplied by the caller, so a test
    /// can observe the store lock while it runs.
    pub(super) fn head_built_by<'a>(
        &self,
        deadline: Deadline,
        lock: impl FnOnce() -> Result<RwLockReadGuard<'a, EmbeddedAletheiaSink>, ApiError>,
        read: impl FnOnce(&EmbeddedAletheiaSink) -> Result<StoredRecords, ApiError>,
        build: impl FnOnce(Arc<StoredRecords>) -> CurrentState,
    ) -> Result<Arc<CurrentState>, ApiError> {
        let mut kept = deadline.lock(&self.head)?;
        self.note_use();
        if let Some((at, state)) = kept.as_ref()
            && *at == self.generation()
        {
            return Ok(Arc::clone(state));
        }
        // Let go of the old view (and the stored records it holds) before
        // the store is read again.
        *kept = None;
        let (at, stored) = self.stored(deadline, lock, read)?;
        let state = Arc::new(build(stored));
        *kept = Some((at, Arc::clone(&state)));
        self.note_use();
        drop(kept);
        Ok(state)
    }

    /// The current view of the store, packed for `GET /v1/records`.
    pub(super) fn current_records<'a>(
        &self,
        deadline: Deadline,
        lock: impl FnOnce() -> Result<RwLockReadGuard<'a, EmbeddedAletheiaSink>, ApiError>,
        read: impl FnOnce(&EmbeddedAletheiaSink) -> Result<PackedRecords, ApiError>,
    ) -> Result<Arc<PackedRecords>, ApiError> {
        self.snapshot(&self.current, deadline, lock, read)
            .map(|(_, report)| report)
    }

    /// The counts of the store, for the `inspect_store` verb.
    pub(super) fn summary<'a>(
        &self,
        deadline: Deadline,
        lock: impl FnOnce() -> Result<RwLockReadGuard<'a, EmbeddedAletheiaSink>, ApiError>,
        read: impl FnOnce(&EmbeddedAletheiaSink) -> Result<ToolAnswer, ApiError>,
    ) -> Result<Arc<ToolAnswer>, ApiError> {
        self.snapshot(&self.summary, deadline, lock, read)
            .map(|(_, answer)| answer)
    }

    /// What a client judges the freshness of the store by, for the
    /// `freshness_basis` verb: the kept answer when no write landed since it
    /// was read, else a new one from `read`.
    ///
    /// `read` takes and releases the store lock itself, so the write worker
    /// does not wait while the answer is built. The writes are therefore
    /// counted before the read: an answer can hold a later write than its
    /// count says, which costs one more read, but it never lacks one.
    pub(super) fn freshness(
        &self,
        deadline: Deadline,
        read: impl FnOnce() -> Result<ToolAnswer, ApiError>,
    ) -> Result<Arc<ToolAnswer>, ApiError> {
        let mut kept = deadline.lock(&self.freshness)?;
        self.note_use();
        if let Some((at, answer)) = kept.as_ref()
            && *at == self.generation()
        {
            return Ok(Arc::clone(answer));
        }
        *kept = None;
        let at = self.generation();
        let answer = Arc::new(read()?);
        *kept = Some((at, Arc::clone(&answer)));
        self.note_use();
        // Held through the read, as in `Self::snapshot`.
        drop(kept);
        Ok(answer)
    }

    /// The kept snapshot of `slot` when no write landed since it was read,
    /// else a new one read with `read` under the store lock from `lock`.
    /// Callers that come during a read wait for it and share it, until
    /// their `deadline`.
    fn snapshot<'a, T>(
        &self,
        slot: &Mutex<Kept<T>>,
        deadline: Deadline,
        lock: impl FnOnce() -> Result<RwLockReadGuard<'a, EmbeddedAletheiaSink>, ApiError>,
        read: impl FnOnce(&EmbeddedAletheiaSink) -> Result<T, ApiError>,
    ) -> Result<(u64, Arc<T>), ApiError> {
        let mut kept = deadline.lock(slot)?;
        self.note_use();
        if let Some((at, snapshot)) = kept.as_ref()
            && *at == self.generation()
        {
            return Ok((*at, Arc::clone(snapshot)));
        }
        // Let go of the old snapshot before the new one is read.
        *kept = None;
        let sink = lock()?;
        // Read under the lock: every write this count names is visible.
        let at = self.generation();
        let snapshot = Arc::new(read(&sink)?);
        drop(sink);
        *kept = Some((at, Arc::clone(&snapshot)));
        self.note_use();
        // The slot is held through the read on purpose: a caller that comes
        // meanwhile waits for this read instead of making its own.
        drop(kept);
        Ok((at, snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Asks for the freshness basis. A read gives `payload`, after `during`.
    fn ask(
        snapshots: &StoreSnapshots,
        payload: u64,
        during: impl FnOnce(),
    ) -> Result<u64, ApiError> {
        snapshots
            .freshness(Deadline::none(), || {
                during();
                Ok(ToolAnswer {
                    payload: payload.into(),
                    repositories: Vec::new(),
                    cited_files: crate::cli::CitedFiles::default(),
                })
            })
            .map(|answer| answer.payload.as_u64().unwrap_or_default())
    }

    #[test]
    fn the_freshness_basis_is_read_once_per_write() {
        let snapshots = StoreSnapshots::default();
        assert_eq!(ask(&snapshots, 1, || ()).ok(), Some(1));
        assert_eq!(ask(&snapshots, 2, || ()).ok(), Some(1), "kept");
        snapshots.wrote();
        assert_eq!(ask(&snapshots, 3, || ()).ok(), Some(3), "read again");
        assert_eq!(ask(&snapshots, 4, || ()).ok(), Some(3), "kept");
    }

    /// The read may have missed a write that landed while it ran.
    #[test]
    fn a_write_during_the_freshness_read_is_not_missed() {
        let snapshots = StoreSnapshots::default();
        assert_eq!(ask(&snapshots, 1, || snapshots.wrote()).ok(), Some(1));
        assert_eq!(ask(&snapshots, 2, || ()).ok(), Some(2), "read again");
    }

    #[test]
    fn a_failed_freshness_read_is_not_kept() {
        let snapshots = StoreSnapshots::default();
        let failed = snapshots.freshness(Deadline::none(), || Err(ApiError::internal("no store")));
        assert!(failed.is_err());
        assert_eq!(ask(&snapshots, 1, || ()).ok(), Some(1));
    }

    #[test]
    fn a_kept_freshness_basis_goes_when_idle_or_out_of_date() {
        let snapshots = StoreSnapshots::default();
        let keeps = || {
            snapshots
                .freshness
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some()
        };
        assert_eq!(ask(&snapshots, 1, || ()).ok(), Some(1));
        snapshots.release_idle(Instant::now());
        assert!(!keeps(), "nobody used it");
        assert_eq!(ask(&snapshots, 1, || ()).ok(), Some(1));
        snapshots.wrote();
        assert!(!keeps(), "a write came");
    }
}
