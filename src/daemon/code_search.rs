//! Search by meaning over a store that the feeds write (ADR
//! `vectors-beside-the-store`).
//!
//! One thread gives each symbol of the store a vector, first in a pass over
//! the whole store and then for each symbol that a write touches. It holds the
//! store only to copy a few texts, so no read and no write waits for a model.
//! A question is answered from the vectors that are there, and says how many
//! symbols still wait.

use std::{
    collections::BTreeSet,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, TryLockError, Weak},
    thread,
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::{Value, json};

use super::{
    ApiError, ErrorCode, HttpResponse, QueryVerbArgs, ServerState, attach_repository_fields,
    check_query_budget, resolve_verb_repo_selector, rfc3339_now, semantic_match_to_query_json,
    semantic_search_limit, tool_answers, verb_success_result,
};
use crate::{
    adapters::{
        AdapterResult, CodeCursor, CodeText, EmbeddedAletheiaSink, Question, SemanticMatch,
    },
    code_search::{CONFIDENT_THRESHOLD, Embed, Hit, VectorIndex, WEAK_THRESHOLD},
    current_view::current_view,
    embeddings::embedding_provenance,
    idle_release::ReleaseIdle,
    ir::{GraphRecord, NodeKind},
    query::{RepositoryIndex, head_anchored_view, liveness::Liveness},
    semantic_confidence::{
        SEMANTIC_SELECTION_BASIS, SemanticConfidence, SemanticConfidenceVerdict,
    },
};

/// How many node records one hold of the store looks at. It takes about a
/// millisecond.
const RECORDS_PER_READ: usize = 512;

/// How long the thread waits after the model failed, at first and at most. The
/// wait doubles in between.
const FIRST_RETRY: Duration = Duration::from_secs(15);
const LAST_RETRY: Duration = Duration::from_mins(15);

/// How long a stop waits for the thread. A download of the model can take
/// longer; the thread holds nothing of the store meanwhile.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// The most matches that one question reads from the store. The best ones can
/// all be deleted code, or code of another repository than the one asked.
const MOST_READ: usize = 4096;

/// Loads the model.
pub(super) type Loader = Box<dyn Fn() -> Result<Arc<dyn Embed>, String> + Send + Sync>;

/// How far the vectors are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Progress {
    /// `building` during the first pass over the store, then `ready`;
    /// `unavailable` while the model does not work.
    pub(super) state: &'static str,
    /// The symbols with a vector.
    pub(super) symbols: usize,
    /// The written records that wait for the thread. The first pass does not
    /// count the ones that it has not met.
    pub(super) waiting: usize,
    /// Why the model does not work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) problem: Option<String>,
}

#[derive(Default)]
struct Vectors {
    index: VectorIndex,
    /// The symbols that a write touched since the thread last looked.
    touched: BTreeSet<Arc<str>>,
    /// How many of them the thread works on now.
    taken: usize,
    /// The first pass is over.
    complete: bool,
    problem: Option<String>,
    stopped: bool,
}

/// The vectors of the store and the model that makes them.
pub(super) struct CodeSearch {
    vectors: Mutex<Vectors>,
    changed: Condvar,
    loader: Loader,
    /// The model with its last use. Loaded, it takes about 80 MB, so it goes
    /// once nothing has used it for a while.
    model: Mutex<Option<(Arc<dyn Embed>, Instant)>>,
}

impl CodeSearch {
    pub(super) fn new(loader: Loader) -> Self {
        Self {
            vectors: Mutex::default(),
            changed: Condvar::new(),
            loader,
            model: Mutex::new(None),
        }
    }

    fn vectors(&self) -> MutexGuard<'_, Vectors> {
        self.vectors.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The model, loaded unless something used it a moment ago.
    fn model(&self) -> Result<Arc<dyn Embed>, String> {
        let mut kept = self.model.lock().unwrap_or_else(PoisonError::into_inner);
        let model = match kept.take() {
            Some((model, _)) => model,
            None => (self.loader)()?,
        };
        *kept = Some((Arc::clone(&model), Instant::now()));
        drop(kept);
        Ok(model)
    }

    /// Notes the symbols among `records`, which a write just stored.
    pub(super) fn wrote(&self, records: &[GraphRecord]) {
        let mut symbols = records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    id,
                    kind: NodeKind::Symbol,
                    ..
                } => Some(Arc::from(id.as_str())),
                _ => None,
            })
            .peekable();
        if symbols.peek().is_some() {
            self.vectors().touched.extend(symbols);
            self.changed.notify_all();
        }
    }

    pub(super) fn progress(&self) -> Progress {
        let vectors = self.vectors();
        Progress {
            state: match (&vectors.problem, vectors.complete) {
                (Some(_), _) => "unavailable",
                (None, false) => "building",
                (None, true) => "ready",
            },
            symbols: vectors.index.len(),
            waiting: vectors.touched.len() + vectors.taken,
            problem: vectors.problem.clone(),
        }
    }
}

impl ReleaseIdle for CodeSearch {
    fn release_idle(&self, cutoff: Instant) {
        let mut kept = match self.model.try_lock() {
            Ok(kept) => kept,
            Err(TryLockError::Poisoned(kept)) => kept.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let idle = kept.take_if(|(_, used)| *used < cutoff);
        drop(kept);
        drop(idle);
    }
}

/// The records that the thread looks at next.
enum Batch {
    Touched(Vec<Arc<str>>),
    /// The next part of the first pass.
    Pass,
}

/// The thread that makes the vectors.
struct Worker {
    search: Arc<CodeSearch>,
    /// Weak, so that a slow model never keeps a stopped store open.
    sink: Weak<RwLock<EmbeddedAletheiaSink>>,
    /// Where the first pass goes on.
    cursor: Option<CodeCursor>,
}

/// A running [`Worker`].
pub(super) struct Running {
    search: Arc<CodeSearch>,
    thread: thread::JoinHandle<()>,
}

impl Running {
    /// Starts the thread over the store in `sink`.
    pub(super) fn start(
        search: &Arc<CodeSearch>,
        sink: &Arc<RwLock<EmbeddedAletheiaSink>>,
    ) -> std::io::Result<Self> {
        let worker = Worker {
            search: Arc::clone(search),
            sink: Arc::downgrade(sink),
            cursor: None,
        };
        let thread = thread::Builder::new()
            .name("code-search".to_owned())
            .spawn(move || worker.run())?;
        Ok(Self {
            search: Arc::clone(search),
            thread,
        })
    }

    /// Ends the thread, and waits a moment until it is done with the store.
    pub(super) fn stop(self) {
        self.search.vectors().stopped = true;
        self.search.changed.notify_all();
        let deadline = Instant::now() + STOP_WAIT;
        while !self.thread.is_finished() {
            if Instant::now() >= deadline {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = self.thread.join();
    }
}

impl Worker {
    fn run(mut self) {
        let mut busy = None;
        let mut retry = FIRST_RETRY;
        loop {
            let Some(batch) = self.next(&mut busy) else {
                return;
            };
            // Work that no request waits for holds the Sprite, or the Sprite
            // would pause in the middle.
            busy.get_or_insert_with(crate::sprite_task::busy);
            match self.embed(&batch) {
                Ok(true) => retry = FIRST_RETRY,
                Ok(false) => return,
                Err(problem) => {
                    eprintln!("egregored: search by meaning waits for its model: {problem}");
                    busy = None;
                    self.give_back(batch, problem);
                    if !self.pause(retry) {
                        return;
                    }
                    retry = (retry * 2).min(LAST_RETRY);
                }
            }
        }
    }

    /// The next batch. Waits for one, without `busy`; `None` at a stop.
    fn next(&self, busy: &mut Option<crate::sprite_task::Busy>) -> Option<Batch> {
        let mut vectors = self.search.vectors();
        loop {
            if vectors.stopped {
                return None;
            }
            // What an agent just wrote goes before the first pass.
            if !vectors.touched.is_empty() {
                let mut batch = Vec::new();
                while batch.len() < RECORDS_PER_READ
                    && let Some(id) = vectors.touched.pop_first()
                {
                    batch.push(id);
                }
                vectors.taken = batch.len();
                return Some(Batch::Touched(batch));
            }
            if !vectors.complete {
                return Some(Batch::Pass);
            }
            *busy = None;
            vectors = self
                .search
                .changed
                .wait(vectors)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Reads and embeds one batch. `false` when the store is gone.
    fn embed(&mut self, batch: &Batch) -> Result<bool, String> {
        let read = match batch {
            Batch::Touched(ids) => self.read(|sink| Ok((sink.code_texts(ids)?, None))),
            Batch::Pass => {
                self.read(|sink| sink.code_texts_after(self.cursor.as_ref(), RECORDS_PER_READ))
            }
        };
        let Some(read) = read else {
            return Ok(false);
        };
        let (texts, last) = read.map_err(|error| format!("cannot read the store: {error}"))?;
        let some: Vec<&str> = texts
            .iter()
            .filter_map(|(_, text)| text.as_deref())
            .collect();
        let made = if some.is_empty() {
            Vec::new()
        } else {
            self.search.model()?.embed(&some)?
        };
        if made.len() != some.len() {
            return Err("the model gave another number of vectors than of texts".to_owned());
        }
        let mut made = made.into_iter();
        let mut vectors = self.search.vectors();
        for (id, text) in &texts {
            match text.as_ref().and_then(|_| made.next()) {
                Some(vector) => vectors.index.put(id, &vector),
                None => vectors.index.remove(id),
            }
        }
        vectors.problem = None;
        vectors.taken = 0;
        if matches!(batch, Batch::Pass) {
            vectors.complete = last.is_none();
            self.cursor = last;
        }
        drop(vectors);
        Ok(true)
    }

    /// `read` over the store; `None` when it is gone.
    fn read<T>(
        &self,
        read: impl FnOnce(&EmbeddedAletheiaSink) -> AdapterResult<(Vec<CodeText>, T)>,
    ) -> Option<AdapterResult<(Vec<CodeText>, T)>> {
        let sink = self.sink.upgrade()?;
        let held = sink.read().ok()?;
        Some(read(&held))
    }

    fn give_back(&self, batch: Batch, problem: String) {
        let mut vectors = self.search.vectors();
        vectors.problem = Some(problem);
        vectors.taken = 0;
        if let Batch::Touched(ids) = batch {
            vectors.touched.extend(ids);
        }
    }

    /// Waits for `time`; `false` at a stop.
    fn pause(&self, time: Duration) -> bool {
        let (vectors, _) = self
            .search
            .changed
            .wait_timeout_while(self.search.vectors(), time, |vectors| !vectors.stopped)
            .unwrap_or_else(PoisonError::into_inner);
        !vectors.stopped
    }
}

/// The verb `code_search`: the code that comes closest to the meaning of
/// `params.query`.
///
/// It answers at `HEAD`. A deleted symbol is never a row: the store decides
/// what is live at the time of the question, not the vectors.
pub(super) fn verb(args: &QueryVerbArgs<'_>, state: &ServerState) -> HttpResponse {
    match answer(args, state) {
        Ok(result) => HttpResponse::success(Some(args.request_id), 200, result),
        Err(error) => HttpResponse::error_with_id(args.request_id, error),
    }
}

fn answer(args: &QueryVerbArgs<'_>, state: &ServerState) -> Result<Value, ApiError> {
    tool_answers::refuse_as_of(args)?;
    let query = tool_answers::required(args, "query")?.trim();
    if query.is_empty() {
        return Err(ApiError::missing_field("params.query"));
    }
    let limit = semantic_search_limit(args.params, args.limit)?;
    let Some(search) = &state.code_search else {
        return Err(ApiError::missing_semantic_index());
    };
    let progress = search.progress();
    if progress.symbols == 0 {
        match progress.state {
            "unavailable" => return Err(unavailable(progress.problem.as_deref())),
            "building" => return Err(building()),
            _ => {}
        }
    }
    let model = search
        .model()
        .map_err(|problem| unavailable(Some(&problem)))?;
    let vector = model
        .embed(&[query])
        .and_then(|mut made| made.pop().ok_or_else(|| "it gave no vector".to_owned()))
        .map_err(|problem| unavailable(Some(&problem)))?;
    check_query_budget(args.started, args.budget)?;

    let mut wanted = limit.saturating_mul(4).clamp(1, MOST_READ);
    let (rows, ranked) = loop {
        let hits = search.vectors().index.rank(&vector, wanted);
        let rows = live_rows(&hits, limit, args, state)?;
        if rows.len() >= limit || hits.len() < wanted || wanted == MOST_READ {
            break (rows, hits.len());
        }
        wanted = wanted.saturating_mul(8).min(MOST_READ);
    };

    let identity = model.identity();
    let mut result = verb_success_result("code_search", &rfc3339_now(), &rows);
    result["embedding_provenance"] = json!(embedding_provenance(
        &identity,
        std::slice::from_ref(&identity)
    ));
    if let Some(best) = rows.first().and_then(|row| row["score"].as_f64()) {
        result["confidence"] = json!(verdict(best, progress.symbols));
    }
    result["coverage"] = json!(progress);
    result["coverage"]["ranked"] = json!(ranked);
    Ok(result)
}

/// The rows of the `hits` that are live at `HEAD`, best first, `limit` at
/// most. `params.repo` leaves out the code of other repositories.
fn live_rows(
    hits: &[Hit],
    limit: usize,
    args: &QueryVerbArgs<'_>,
    state: &ServerState,
) -> Result<Vec<Value>, ApiError> {
    let ids: Vec<String> = hits.iter().map(|hit| hit.id.to_string()).collect();
    tool_answers::over(Question::Nodes { ids: &ids }, args, state, |stored, _| {
        let records = current_view(stored);
        let index = RepositoryIndex::build(&records);
        let repo = resolve_verb_repo_selector(args.params, &index)?;
        let liveness = Liveness::new(&records);
        let live: std::collections::HashMap<&str, &GraphRecord> =
            head_anchored_view(&records, &index)
                .into_iter()
                .filter(|record| {
                    matches!(record, GraphRecord::Node { .. }) && !liveness.deleted(record.id())
                })
                .map(|record| (record.id(), record))
                .collect();
        let mut rows: Vec<Value> = hits
            .iter()
            .filter(|hit| {
                repo.as_deref()
                    .is_none_or(|repo| index.owner_of(&hit.id) == Some(repo))
            })
            .filter_map(|hit| row(live.get(&*hit.id)?, hit.score))
            .take(limit)
            .collect();
        attach_repository_fields(&mut rows, &index);
        Ok(rows)
    })?
}

fn row(record: &GraphRecord, score: f32) -> Option<Value> {
    let GraphRecord::Node {
        id,
        name,
        repo_relative_path,
        span,
        ..
    } = record
    else {
        return None;
    };
    Some(semantic_match_to_query_json(&SemanticMatch {
        record_id: id.clone(),
        kind: Some(NodeKind::Symbol.as_str().to_owned()),
        name: name.clone(),
        repo_relative_path: repo_relative_path.clone(),
        span: *span,
        score,
    }))
}

/// The confidence of an answer, over the thresholds of the code model.
#[allow(clippy::cast_possible_truncation)] // The score was an `f32`.
fn verdict(best: f64, candidates: usize) -> SemanticConfidenceVerdict {
    let best = best as f32;
    SemanticConfidenceVerdict {
        verdict: if best >= CONFIDENT_THRESHOLD {
            SemanticConfidence::Confident
        } else if best >= WEAK_THRESHOLD {
            SemanticConfidence::Weak
        } else {
            SemanticConfidence::Abstain
        },
        best_score: best,
        total_candidates: candidates,
        confident_threshold: CONFIDENT_THRESHOLD,
        weak_threshold: WEAK_THRESHOLD,
        selection_basis: SEMANTIC_SELECTION_BASIS.to_owned(),
    }
}

fn building() -> ApiError {
    let mut error = ApiError::new(
        ErrorCode::SemanticIndexBuilding,
        "the daemon still makes the first vectors of this store; ask again in a few seconds",
    );
    error.retry_after_ms = Some(2_000);
    error
}

fn unavailable(problem: Option<&str>) -> ApiError {
    ApiError::new(
        ErrorCode::EmbeddingModelUnavailable,
        format!(
            "the daemon cannot use its embedding model: {}",
            problem.unwrap_or("unknown")
        ),
    )
}

#[cfg(test)]
mod tests;
