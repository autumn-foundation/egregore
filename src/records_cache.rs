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
//! [`SlimRecords`] copy instead. One slot holds the last read of either form,
//! so the server never keeps both: with the full records at hand, the explorer
//! reads those, and a full read replaces a slim copy. Over a delta-encoded
//! history the full records are the state at `HEAD`, and the explorer counts
//! every stored version, so there it always takes its own copy.

use std::sync::{Arc, Mutex, PoisonError, TryLockError};

use crate::GraphRecord;
use crate::daemon::StoreGeneration;
use crate::slim_records::SlimRecords;

/// The records of the last read, and the generation they belong to.
#[derive(Debug, Default)]
pub struct RecordsCache {
    last: Mutex<Option<(StoreGeneration, ReadRecords)>>,
}

/// The records of one read, in the form that it asked for.
#[derive(Debug, Clone)]
pub enum ReadRecords {
    /// Every record whole.
    Full(Arc<Vec<GraphRecord>>),
    /// What the explorer reads of each record.
    Slim(Arc<SlimRecords>),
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
        self.reuse_or_read(
            generation,
            |kept| match kept {
                ReadRecords::Full(records) => Some(Arc::clone(records)),
                ReadRecords::Slim(_) => None,
            },
            || {
                let records = Arc::new(read()?);
                Ok((ReadRecords::Full(Arc::clone(&records)), records))
            },
        )
    }

    /// The records of the store at `generation` for the explorer: the kept
    /// ones in either form when they belong to it, else the slim answer of
    /// `read`, which is then kept.
    ///
    /// # Errors
    ///
    /// Returns the error of `read`. A failed read keeps nothing.
    pub fn get_or_read_slim<E>(
        &self,
        generation: Option<StoreGeneration>,
        read: impl FnOnce() -> Result<SlimRecords, E>,
    ) -> Result<ReadRecords, E> {
        self.reuse_or_read(
            generation,
            |kept| match kept {
                ReadRecords::Full(records) if is_delta_encoded(records) => None,
                ReadRecords::Full(_) | ReadRecords::Slim(_) => Some(kept.clone()),
            },
            || {
                let records = ReadRecords::Slim(Arc::new(read()?));
                Ok((records.clone(), records))
            },
        )
    }

    /// What `reuse` makes of the kept records when they belong to
    /// `generation`, else what `read` answers. `read` gives the records to
    /// keep, then the answer.
    fn reuse_or_read<T, E>(
        &self,
        generation: Option<StoreGeneration>,
        reuse: impl FnOnce(&ReadRecords) -> Option<T>,
        read: impl FnOnce() -> Result<(ReadRecords, T), E>,
    ) -> Result<T, E> {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let (Some(wanted), Some((kept, records))) = (&generation, last.as_ref())
            && wanted == kept
            && let Some(answer) = reuse(records)
        {
            return Ok(answer);
        }
        // Let go of the old copy before the new one arrives, so the server
        // holds at most one copy that no call uses.
        *last = None;
        let (records, answer) = read()?;
        *last = generation.map(|generation| (generation, records));
        // The lock is held through the read on purpose: a call that comes
        // meanwhile waits for this read instead of making its own.
        drop(last);
        Ok(answer)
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

fn is_delta_encoded(records: &[GraphRecord]) -> bool {
    records
        .iter()
        .any(|record| record.history_delta().is_some())
}

#[cfg(test)]
mod tests;
