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

use std::sync::{Arc, Mutex, PoisonError, TryLockError};

use crate::GraphRecord;
use crate::daemon::StoreGeneration;

/// The records of the last read, and the generation they belong to.
#[derive(Debug, Default)]
pub struct RecordsCache {
    last: Mutex<Option<(StoreGeneration, Arc<Vec<GraphRecord>>)>>,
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
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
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

    /// Lets go of the kept records, for work that needs the memory or makes
    /// them out of date. A call that uses them keeps its share until it ends,
    /// and a read under way is left alone.
    pub fn forget(&self) {
        let kept = match self.last.try_lock() {
            Ok(mut last) => last.take(),
            Err(TryLockError::Poisoned(last)) => last.into_inner().take(),
            Err(TryLockError::WouldBlock) => None,
        };
        // Dropped with the lock free.
        drop(kept);
    }
}

#[cfg(test)]
mod tests;
