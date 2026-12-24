//! The records a tool call read last, kept while the store takes no write.
//!
//! Every read tool of `eg mcp` and `eg serve` needs the whole store, and
//! the daemon sends it whole: over a store of 185,000 records on a Sprite,
//! one read took 18 seconds. Agents and the zerg index explorer call in
//! bursts, between feeds that write every few minutes. So the server keeps
//! the records of its last read, under the [`StoreGeneration`] that the
//! daemon reported just before it. A later call that sees the same
//! generation saw no write land in between, and it reuses them.
//!
//! The daemon moves its generation only after a write is visible, so the
//! records kept under a generation hold at least every write it counts. A
//! daemon that reports no generation (an older release) gets a fresh read
//! for every call, as before.
//!
//! One read runs at a time. A call that finds a read under way waits for
//! it, so a burst of calls after a write costs one read, and one copy of
//! the store in memory, not one per call.
//!
//! The explorer reads a few fields of each record, so it takes a
//! [`SlimRecords`] copy instead. The cache keeps the slim copy only while it
//! holds no full one: with the full records at hand, the explorer reads those.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use crate::GraphRecord;
use crate::daemon::StoreGeneration;
use crate::slim_records::SlimRecords;

/// The records of the last read, and the generation they belong to.
#[derive(Debug, Default)]
pub struct RecordsCache {
    last: LastRead<Vec<GraphRecord>>,
    /// The slim copy that the explorer reads.
    slim: LastRead<SlimRecords>,
}

impl RecordsCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The records of the store at `generation`: the kept ones when they
    /// belong to it, else the answer of `read`, which is then kept.
    ///
    /// With no `generation`, `read` runs every time and nothing is kept.
    ///
    /// # Errors
    ///
    /// Returns the error of `read`. A failed read keeps nothing.
    pub fn get_or_read<E>(
        &self,
        generation: Option<StoreGeneration>,
        read: impl FnOnce() -> Result<Vec<GraphRecord>, E>,
    ) -> Result<Arc<Vec<GraphRecord>>, E> {
        let records = self.last.get_or_read(generation, read)?;
        // The explorer reads these from here on.
        self.slim.forget();
        Ok(records)
    }

    /// The kept records, when they belong to `generation`. It never waits: a
    /// read under way answers `None`.
    #[must_use]
    pub fn kept(&self, generation: &StoreGeneration) -> Option<Arc<Vec<GraphRecord>>> {
        self.last.kept(generation)
    }

    /// [`Self::get_or_read`] for the slim copy. Ask [`Self::kept`] first: a
    /// slim read lets go of the full records.
    ///
    /// # Errors
    ///
    /// Returns the error of `read`. A failed read keeps nothing.
    pub fn get_or_read_slim<E>(
        &self,
        generation: Option<StoreGeneration>,
        read: impl FnOnce() -> Result<SlimRecords, E>,
    ) -> Result<Arc<SlimRecords>, E> {
        self.slim.get_or_read(generation, || {
            // Kept records of an older generation serve no later call.
            self.last.forget();
            read()
        })
    }

    /// Lets go of the kept records, for work that needs the memory or makes
    /// them out of date. A call that uses them keeps its share until it ends,
    /// and a read under way is left alone.
    pub fn forget(&self) {
        self.last.forget();
        self.slim.forget();
    }
}

/// The answer of the last read of one kind, and its generation.
#[derive(Debug)]
struct LastRead<T>(Mutex<Option<Kept<T>>>);

type Kept<T> = (StoreGeneration, Arc<T>);

impl<T> Default for LastRead<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> LastRead<T> {
    fn get_or_read<E>(
        &self,
        generation: Option<StoreGeneration>,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<Arc<T>, E> {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let (Some(wanted), Some((kept, records))) = (&generation, last.as_ref())
            && wanted == kept
        {
            return Ok(Arc::clone(records));
        }
        // Let go of the old copy before the new one arrives, so the server
        // holds at most one copy that no call uses.
        *last = None;
        let records = Arc::new(read()?);
        if let Some(generation) = generation {
            *last = Some((generation, Arc::clone(&records)));
        }
        // The lock is held through the read on purpose: a call that comes
        // meanwhile waits for this read instead of making its own.
        drop(last);
        Ok(records)
    }

    /// The kept answer, unless a read is under way.
    fn free(&self) -> Option<MutexGuard<'_, Option<Kept<T>>>> {
        match self.0.try_lock() {
            Ok(last) => Some(last),
            Err(TryLockError::Poisoned(last)) => Some(last.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn kept(&self, generation: &StoreGeneration) -> Option<Arc<T>> {
        self.free()?
            .as_ref()
            .filter(|(kept, _)| kept == generation)
            .map(|(_, records)| Arc::clone(records))
    }

    fn forget(&self) {
        let kept = self.free().and_then(|mut last| last.take());
        // Dropped with the lock free.
        drop(kept);
    }
}

#[cfg(test)]
mod tests;
