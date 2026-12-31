//! The store of `eg mcp`, which is one of several processes that use it.
//!
//! One process at a time can have a store open. So a read opens a private
//! copy, and keeps it until the store changes. A write opens the store itself
//! for as long as the write takes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io, thread};

use aletheiadb::StorageError;

use crate::engine::service::{Engine, EngineError, Loader};
use crate::engine::store::{Store, StoreError};
use crate::idle_release::{KEEP_IDLE, ReleaseIdle, release_when_idle};

/// How long a write waits for another process that has the store open.
const LONGEST_WAIT: Duration = Duration::from_secs(10);
/// The pause between two tries.
const PAUSE: Duration = Duration::from_millis(200);

/// Each file of a store, with its size and the time of its last write.
type Files = Vec<(PathBuf, u64, Option<SystemTime>)>;

/// The copy of the last read.
struct Kept {
    dir: PathBuf,
    files: Files,
    engine: Arc<Engine>,
    used: Instant,
}

/// Stores that other processes use too.
pub struct Local {
    kept: Mutex<Option<Kept>>,
    loader: fn() -> Option<Loader>,
}

impl std::fmt::Debug for Local {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Local").finish_non_exhaustive()
    }
}

impl Local {
    /// Keeps no copy yet. `loader` gives the model of the search by meaning.
    #[must_use]
    pub fn new(loader: fn() -> Option<Loader>) -> Arc<Self> {
        let local = Arc::new(Self {
            kept: Mutex::default(),
            loader,
        });
        release_when_idle(&local, KEEP_IDLE);
        local
    }

    /// The store in `dir` as it is now, to read from it.
    ///
    /// # Errors
    ///
    /// When the copy cannot be made or opened.
    pub fn read(&self, dir: &Path) -> Result<Arc<Engine>, EngineError> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        // Listed before the copy, so a write during the copy makes another one.
        let files = files_of(dir).map_err(EngineError::Copy)?;
        if let Some(kept) = &mut *kept
            && kept.dir == dir
            && kept.files == files
        {
            kept.used = Instant::now();
            return Ok(Arc::clone(&kept.engine));
        }
        // The old copy goes first, so that two are never in memory for this.
        *kept = None;
        let engine = Engine::open_copy(dir, (self.loader)())?;
        *kept = Some(Kept {
            dir: dir.to_owned(),
            files,
            engine: Arc::clone(&engine),
            used: Instant::now(),
        });
        drop(kept);
        Ok(engine)
    }

    /// The copy of the last read, which has its open queries.
    #[must_use]
    pub fn last(&self, dir: &Path) -> Option<Arc<Engine>> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let ours = kept.as_ref().filter(|kept| kept.dir == dir);
        let engine = ours.map(|kept| Arc::clone(&kept.engine));
        drop(kept);
        engine
    }

    /// Opens the store in `dir`, gives it to `write`, and closes it.
    ///
    /// # Errors
    ///
    /// When it does not open, or another process keeps it open for ten seconds.
    pub fn write<T>(dir: &Path, write: impl FnOnce(&Store) -> T) -> Result<T, StoreError> {
        let since = Instant::now();
        let store = loop {
            match Store::open(dir) {
                Err(error) if is_taken(&error) && since.elapsed() < LONGEST_WAIT => {
                    thread::sleep(PAUSE);
                }
                opened => break opened?,
            }
        };
        let done = write(&store);
        store.save()?;
        Ok(done)
    }
}

impl ReleaseIdle for Local {
    fn release_idle(&self, cutoff: Instant) {
        // A read that makes a copy now is no reason to wait.
        if let Ok(mut kept) = self.kept.try_lock() {
            let idle = kept.take_if(|kept| kept.used < cutoff);
            drop(kept);
            drop(idle);
        }
    }
}

/// Whether another process has the store open.
#[must_use]
pub const fn is_taken(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Database(aletheiadb::Error::Storage(
            StorageError::DatabaseLocked { .. }
        ))
    )
}

fn files_of(dir: &Path) -> io::Result<Files> {
    let mut files = Files::new();
    let mut open = vec![dir.to_owned()];
    while let Some(dir) = open.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            // A file that goes in between is no longer a part of the store.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                open.push(entry.path());
            } else {
                files.push((entry.path(), meta.len(), meta.modified().ok()));
            }
        }
    }
    files.sort();
    Ok(files)
}
