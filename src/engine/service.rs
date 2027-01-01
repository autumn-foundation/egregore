//! The store of one `eg serve --engine`, open in the process that serves.
//!
//! The feeds write to it and the tools ask it, with no second process in
//! between. Several calls read at a time, also while a feed writes.

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thiserror::Error;

use crate::adapters::read_copy::{ReadCopyDir, copy_store_tree};
use crate::code_search::Embed;
use crate::engine::extract::feeds::{self, FeedError};
use crate::engine::extract::{ExtractError, Extractor, Replayed, Reported, Repository};
use crate::engine::store::{Receipt, Store, StoreError};
use crate::engine::tools::{
    Asked, CodeVectors, Cursors, Reach, ToolError, VectorError, generation, stamp_freshness,
};
use crate::github::import::ImportOptions;
use crate::github::state::State;
use crate::idle_release::{KEEP_IDLE, ReleaseIdle, release_when_idle};
use crate::ir::EmbeddingModel;

/// After this many new versions the indexes are saved. An open reads the log
/// after the last save again, so this limits how long an open takes after a
/// process was killed.
const SAVE_AFTER: usize = 2_000;

/// How long the vectors wait after the model or the store failed, at first and
/// at most. The wait doubles in between.
const FIRST_RETRY: Duration = Duration::from_secs(15);
const LAST_RETRY: Duration = Duration::from_mins(15);

/// Loads the model that turns code into vectors. It gets the model of the
/// vectors that the store has.
pub type Loader =
    Box<dyn Fn(Option<&EmbeddingModel>) -> Result<Arc<dyn Embed>, String> + Send + Sync>;

/// Why the store of a server does not open.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum EngineError {
    /// It is no store, it is damaged, or another process has it.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The thread that makes the vectors does not start.
    #[error("the thread of the code vectors: {0}")]
    Thread(#[from] std::io::Error),
    /// The private copy for a read cannot be made.
    #[error("the copy of the store: {0}")]
    Copy(std::io::Error),
}

/// An open store, its open queries and its code vectors.
pub struct Engine {
    store: Store,
    /// The directory of the store, when it is a copy. It goes after the store.
    _copy: Option<ReadCopyDir>,
    cursors: Cursors,
    search: Option<Search>,
    /// The versions written since the last save.
    unsaved: AtomicUsize,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let search = self.search.as_ref().map(|search| &search.vectors);
        f.debug_struct("Engine")
            .field("unsaved", &self.unsaved)
            .field("search", &search)
            .finish_non_exhaustive()
    }
}

/// The vectors of the code and the model that makes them.
struct Search {
    vectors: CodeVectors,
    loader: Loader,
    /// The model with its last use. Loaded, the default takes about 80 MB, so it
    /// goes once nothing has used it for a while.
    model: Mutex<Option<(Arc<dyn Embed>, Instant)>>,
    work: Mutex<Work>,
    wake: Condvar,
    /// Held by the question that makes the vectors, when no thread does it.
    on_demand: Option<Mutex<()>>,
}

/// What the thread of the vectors has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    /// Nothing until the code changes.
    None,
    /// The claims changed.
    Claims,
    /// The code changed, and claims perhaps too.
    Follow,
    /// The server stops.
    Stop,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Search {
    fn new(loader: Loader, on_demand: Option<Mutex<()>>) -> Self {
        Self {
            // A copy goes after a few answers, so its history stays as it is.
            vectors: CodeVectors::reaching(if on_demand.is_some() {
                Reach::Now
            } else {
                Reach::Ever
            }),
            loader,
            model: Mutex::new(None),
            work: Mutex::new(Work::Follow),
            wake: Condvar::new(),
            on_demand,
        }
    }

    fn model(&self, store: &Store) -> Result<Arc<dyn Embed>, String> {
        let mut kept = lock(&self.model);
        let model = match kept.take() {
            Some((model, _)) => model,
            None => {
                let made = generation(store).map_err(|error| error.to_string())?;
                (self.loader)(made.as_ref().map(|made| &made.model))?
            }
        };
        *kept = Some((Arc::clone(&model), Instant::now()));
        drop(kept);
        Ok(model)
    }

    fn set(&self, work: Work) {
        let mut now = lock(&self.work);
        let goes_on = *now == Work::Stop || (*now == Work::Follow && work == Work::Claims);
        if !goes_on {
            *now = work;
        }
        drop(now);
        self.wake.notify_all();
    }

    fn stopped(&self) -> bool {
        *lock(&self.work) == Work::Stop
    }

    /// Waits for work, and takes it. No answer is a stop.
    fn next(&self) -> Option<Work> {
        let mut work = lock(&self.work);
        loop {
            match *work {
                Work::Stop => return None,
                Work::Claims | Work::Follow => {
                    return Some(std::mem::replace(&mut *work, Work::None));
                }
                Work::None => {
                    work = self.wake.wait(work).unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    /// Waits after a failure, or until the server stops.
    fn pause(&self, wait: Duration) {
        let work = lock(&self.work);
        let going_on = |work: &mut Work| *work != Work::Stop;
        drop(self.wake.wait_timeout_while(work, wait, going_on));
    }

    /// Does the work, and answers how many versions of vectors are new.
    fn follow(&self, store: &Store, work: Work) -> Result<usize, VectorError> {
        let model = self.model(store).map_err(VectorError::Model)?;
        let done = if work == Work::Claims {
            self.vectors.follow_claims(store, model.as_ref())
        } else {
            self.vectors
                .follow(store, model.as_ref(), |_| !self.stopped())
        };
        done.map(|done| done.changed)
    }

    /// Brings the vectors of a copy up to date. What a server would make is paid
    /// for and then thrown away, so there the vectors stay as they are.
    fn catch_up(&self, store: &Store) -> Result<(), VectorError> {
        let model = self.model(store).map_err(VectorError::Model)?;
        if model.is_remote() {
            return Ok(self.vectors.accept(store)?);
        }
        self.follow(store, Work::Follow).map(drop)
    }
}

impl Engine {
    /// Opens the store in `dir`, or makes one. With `loader`, a thread makes a
    /// vector for each symbol, now and after each change of the code.
    ///
    /// # Errors
    ///
    /// When `dir` holds something else, or another process has it open.
    pub fn open(dir: &Path, loader: Option<Loader>) -> Result<Arc<Self>, EngineError> {
        let engine = Arc::new(Self {
            store: Store::open(dir)?,
            _copy: None,
            cursors: Cursors::default(),
            search: loader.map(|loader| Search::new(loader, None)),
            unsaved: AtomicUsize::new(0),
        });
        if engine.search.is_some() {
            let engine = Arc::clone(&engine);
            std::thread::Builder::new()
                .name("code-vectors".to_owned())
                .spawn(move || engine.make_vectors())?;
        }
        release_when_idle(&engine, KEEP_IDLE);
        Ok(engine)
    }

    /// Opens a private copy of the store in `dir`, to read from it. The store
    /// stays free for other processes. The first search by meaning makes the
    /// vectors, and waits for them.
    ///
    /// # Errors
    ///
    /// When there is no store in `dir`, or the copy fails.
    pub fn open_copy(dir: &Path, loader: Option<Loader>) -> Result<Arc<Self>, EngineError> {
        let copy = ReadCopyDir::claim(dir).map_err(EngineError::Copy)?;
        let root = copy.path().join("store");
        copy_store_tree(dir, &root).map_err(EngineError::Copy)?;
        Ok(Arc::new(Self {
            store: Store::open_copy(&root)?,
            _copy: Some(copy),
            cursors: Cursors::default(),
            search: loader.map(|loader| Search::new(loader, Some(Mutex::default()))),
            unsaved: AtomicUsize::new(0),
        }))
    }

    fn make_vectors(&self) {
        let Some(search) = &self.search else {
            return;
        };
        let mut retry = FIRST_RETRY;
        while let Some(work) = search.next() {
            // Work that no request waits for holds the Sprite, or the Sprite
            // would pause in the middle.
            let busy = crate::sprite_task::busy();
            let done = search.follow(&self.store, work);
            drop(busy);
            match done {
                Ok(new) => {
                    retry = FIRST_RETRY;
                    self.wrote(new);
                }
                Err(problem) => {
                    eprintln!("eg serve: search by meaning waits: {problem}");
                    search.pause(retry);
                    retry = (retry * 2).min(LAST_RETRY);
                    search.set(work);
                }
            }
        }
    }

    /// The answer of a tool, as text. A good one says how fresh it is against
    /// the working tree in `repo_path`.
    pub fn answer(
        &self,
        repo_path: &Path,
        ask: impl FnOnce(&Store) -> Result<Value, ToolError>,
    ) -> String {
        let answer = ask(&self.store).and_then(|mut answer| {
            stamp_freshness(&self.store, &mut answer, repo_path)?;
            Ok(answer)
        });
        said(answer)
    }

    /// Writes what an agent says, and answers it as text.
    pub fn record(&self, write: impl FnOnce(&Store) -> Result<Value, ToolError>) -> String {
        let answer = write(&self.store);
        if answer.as_ref().is_ok_and(|answer| answer["ok"] == true) {
            self.wrote(1);
            if let Some(search) = &self.search {
                search.set(Work::Claims);
            }
        }
        said(answer)
    }

    /// Answers the `query` tool.
    pub fn query(&self, asked: &Asked<'_>) -> String {
        said(self.cursors.query(&self.store, asked))
    }

    /// Answers `search_code`.
    pub fn search_code(
        &self,
        repo_path: &Path,
        query: &str,
        limit: Option<u64>,
        repo: Option<&str>,
    ) -> String {
        let off = |message: &str| {
            let error = json!({ "code": "embeddings_unavailable", "message": message });
            json!({ "ok": false, "error": error }).to_string()
        };
        let Some(search) = &self.search else {
            return off("this server runs without --embed, so it has no vectors");
        };
        if let Some(one_at_a_time) = &search.on_demand {
            let made = lock(one_at_a_time);
            let done = search.catch_up(&self.store);
            drop(made);
            if let Err(problem) = done {
                return off(&format!("the vectors of the code: {problem}"));
            }
        }
        match search.model(&self.store) {
            Ok(model) => self.answer(repo_path, |store| {
                let vectors = &search.vectors;
                vectors.search(store, model.as_ref(), query, limit, repo)
            }),
            Err(problem) => off(&format!("the model does not load: {problem}")),
        }
    }

    /// Writes the commits of the clone in `root` that the store does not have
    /// ([`Extractor::replay`]). `name` is its `owner/name`.
    ///
    /// # Errors
    ///
    /// When Git or the store refuses. The commits before that stay.
    pub fn code(
        &self,
        root: &Path,
        name: &str,
        newest: Option<usize>,
        go_on: impl FnMut(usize) -> bool,
    ) -> Result<Replayed, ExtractError> {
        let repository = Repository::of(root, Some(name));
        let done = Extractor::new(&self.store, repository).replay(root, newest, go_on);
        if let Some(search) = &self.search {
            search.set(Work::Follow);
        }
        // Also after a failure, because the commits before it stay.
        self.save();
        done
    }

    /// Writes what changed on GitHub since `state` ([`feeds::github`]).
    ///
    /// # Errors
    ///
    /// When GitHub or the store refuses.
    pub fn github(
        &self,
        options: &ImportOptions<'_>,
        state: State,
    ) -> Result<(Reported, State), FeedError> {
        let done = feeds::github(&self.store, options, state)?;
        self.wrote(versions(&done.0.receipt));
        Ok(done)
    }

    /// Writes a batch with one of the [`feeds`], and answers how many versions
    /// of nodes and links are new.
    ///
    /// # Errors
    ///
    /// When a line breaks the format, or the store refuses.
    pub fn feed(
        &self,
        write: impl FnOnce(&Store) -> Result<Reported, FeedError>,
    ) -> Result<usize, FeedError> {
        let new = versions(&write(&self.store)?.receipt);
        self.wrote(new);
        Ok(new)
    }

    /// Counts new versions, and saves the indexes when there are many.
    fn wrote(&self, new: usize) {
        if self.unsaved.fetch_add(new, Ordering::Relaxed) + new >= SAVE_AFTER {
            self.save();
        }
    }

    /// Saves the indexes. Without this, no write is lost and the next open
    /// takes longer, so a failure is only told.
    fn save(&self) {
        self.unsaved.store(0, Ordering::Relaxed);
        if let Err(error) = self.store.save() {
            eprintln!("eg serve: the indexes are not saved: {error}");
        }
    }

    /// Ends the thread of the vectors and saves the indexes.
    pub fn stop(&self) {
        if let Some(search) = &self.search {
            search.set(Work::Stop);
        }
        if self.unsaved.load(Ordering::Relaxed) > 0 {
            self.save();
        }
    }
}

impl ReleaseIdle for Engine {
    fn release_idle(&self, cutoff: Instant) {
        // An open query holds a part of the store in memory.
        self.cursors.end_old();
        let Some(search) = &self.search else {
            return;
        };
        // A call that uses the model now is no reason to wait.
        if let Ok(mut kept) = search.model.try_lock() {
            let idle = kept.take_if(|(_, used)| *used < cutoff);
            drop(kept);
            drop(idle);
        }
    }
}

/// The new versions of nodes and links in a receipt.
#[must_use]
pub const fn versions(receipt: &Receipt) -> usize {
    receipt.nodes.versions() + receipt.edges.versions()
}

/// An answer as text. A store that cannot be read is an answer too.
pub(crate) fn said(answer: Result<Value, ToolError>) -> String {
    let answer = answer.unwrap_or_else(|error| {
        let error = json!({ "code": "store_failed", "message": error.to_string() });
        json!({ "ok": false, "error": error })
    });
    answer.to_string()
}
