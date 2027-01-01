//! `search_code`: the code that comes closest to the meaning of a text.
//!
//! The vectors are in the store ([`crate::engine::tools::vectors`]), and its
//! vector index finds those that are near.

use std::sync::{Mutex, PoisonError, RwLock};

use crate::code_search::{Embed, Floors};
use crate::embeddings::embedding_provenance;
use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, Store, Vector};
use crate::semantic_confidence::{
    ConfidenceBand, SEMANTIC_SELECTION_BASIS, SemanticConfidenceVerdict,
    UNCALIBRATED_SELECTION_BASIS,
};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::vectors::{
    self, Checked, Followed, Generation, Reach, VectorError, generation, similarity,
};
use crate::engine::tools::view::{View, id_of, repo_name};
use crate::engine::tools::{handle, row};

/// The matches of an answer, when the question does not say.
const DEFAULT_LIMIT: usize = 10;
/// The most matches of an answer.
const MOST_MATCHES: usize = 100;
/// The fewest vectors that one answer looks up. The index can miss one that is
/// near, and the order of its answer is not exact.
const FEWEST_READ: usize = 64;
/// The most vectors that one answer looks up. The best ones can all be code of
/// another repository than the one asked, or claims.
const MOST_READ: usize = 4_096;

/// Keeps the vectors of a store up to date, and answers from them.
#[derive(Debug, Default)]
pub struct CodeVectors {
    reach: Reach,
    state: RwLock<State>,
    checked: Mutex<Checked>,
}

#[derive(Debug, Default)]
struct State {
    /// The live symbols with a vector, as the last pass counted them.
    symbols: usize,
    /// A pass saw everything.
    complete: bool,
    problem: Option<String>,
}

impl CodeVectors {
    /// Vectors with a history, or only those of now.
    #[must_use]
    pub fn reaching(reach: Reach) -> Self {
        Self {
            reach,
            ..Self::default()
        }
    }

    fn read<T>(&self, read: impl FnOnce(&State) -> T) -> T {
        read(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        change(&mut self.state.write().unwrap_or_else(PoisonError::into_inner))
    }

    /// Makes the vectors of what changed since the last call. It reads a page
    /// of nodes at a time and stops after one when `go_on` says no; the next
    /// call then does the rest. A question can come in between.
    ///
    /// # Errors
    ///
    /// When the store or the model does not work. Call it again later.
    pub fn follow(
        &self,
        store: &Store,
        model: &dyn Embed,
        mut go_on: impl FnMut(&Followed) -> bool,
    ) -> Result<Followed, VectorError> {
        // One pass at a time: two would make the same vectors.
        let mut checked = self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        let done = vectors::follow(store, model, self.reach, &mut checked, |done| {
            self.change(|state| state.symbols = state.symbols.max(done.symbols));
            go_on(done)
        });
        drop(checked);
        self.change(|state| match &done {
            Ok(done) => {
                if done.complete {
                    state.symbols = done.symbols;
                    state.complete = true;
                }
                state.problem = None;
            }
            Err(problem) => state.problem = Some(problem.to_string()),
        });
        done
    }

    /// Makes the vectors of new claims only. The code did not change.
    ///
    /// # Errors
    ///
    /// As [`CodeVectors::follow`].
    pub fn follow_claims(&self, store: &Store, model: &dyn Embed) -> Result<Followed, VectorError> {
        let mut checked = self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        vectors::follow_claims(store, model, self.reach, &mut checked)
    }

    /// Takes the vectors of the store as they are. For a model that costs
    /// something, in a process that does not write to the store.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn accept(&self, store: &Store) -> Result<(), ToolError> {
        if self.read(|state| state.complete) {
            return Ok(());
        }
        let mut symbols = 0;
        let generation = generation(store)?;
        if let Some(generation) = &generation {
            generation.visit(store, |of, _| {
                symbols += usize::from(of.label == NodeLabel::Symbol);
            })?;
        }
        self.change(|state| {
            state.symbols = symbols;
            state.complete = generation.is_some_and(|generation| generation.complete);
        });
        Ok(())
    }

    /// Answers `search_code` for the text `query`, in the repository `repo`
    /// when there is one.
    ///
    /// # Errors
    ///
    /// When the store cannot be read. A model that does not work is an answer.
    pub fn search(
        &self,
        store: &Store,
        model: &dyn Embed,
        query: &str,
        limit: Option<u64>,
        repo: Option<&str>,
    ) -> Result<Value, ToolError> {
        let query = query.trim();
        if query.is_empty() {
            let about = json!({ "field": "query" });
            let message = "query is required and must be non-empty";
            return Ok(row::error("missing_argument", Some(message), about));
        }
        let floors = Floors::of(&model.identity());
        let limit = limit.map_or(DEFAULT_LIMIT, |limit| {
            usize::try_from(limit).map_or(MOST_MATCHES, |limit| limit.clamp(1, MOST_MATCHES))
        });
        let view = View::new(store)?;
        let scope = match handle::scope(&view, repo) {
            Ok(scope) => scope,
            Err(answer) => return Ok(answer),
        };
        let (symbols, complete, problem) =
            self.read(|state| (state.symbols, state.complete, state.problem.clone()));
        let generation = generation(store)?.filter(|own| own.is_of(&model.identity()));
        // A store that an earlier process filled answers at once.
        let has_all = generation.as_ref().is_some_and(|own| own.complete);
        if symbols == 0 && problem.is_none() && !complete && !has_all {
            let message =
                "the first vectors of this store are not ready; ask again in a few seconds";
            let about = json!({ "retry_after_ms": 2_000 });
            return Ok(row::error("semantic_index_building", Some(message), about));
        }
        let made = model
            .embed(&[query])
            .and_then(|mut made| made.pop().ok_or_else(|| "it gave no vector".to_owned()));
        let vector = match made {
            Ok(vector) => vector,
            Err(problem) => {
                let message = format!(
                    "the embedding model does not work: {}",
                    row::clean(&problem)
                );
                let code = "embedding_model_unavailable";
                return Ok(row::error(code, Some(&message), json!({})));
            }
        };
        let vector = Vector::new(&vector);
        let mut wanted = limit.saturating_mul(4).max(FEWEST_READ);
        let (matches, best, ranked) = loop {
            let (hits, all) = match (&generation, &vector) {
                (Some(generation), Some(vector)) => near(store, generation, vector, wanted)?,
                _ => (Vec::new(), true),
            };
            let mut rows = Vec::new();
            let mut best = None;
            for (score, symbol) in &hits {
                if rows.len() == limit {
                    break;
                }
                let owner = view.owner(symbol)?;
                if scope.is_some() && scope.map(Entry::key) != owner.map(Entry::key) {
                    continue;
                }
                best.get_or_insert(*score);
                rows.push(found(&view, symbol, owner, *score, floors)?);
            }
            if rows.len() == limit || all || wanted >= MOST_READ {
                break (rows, best, hits.len());
            }
            wanted = wanted.saturating_mul(8).min(MOST_READ);
        };
        let identity = model.identity();
        let provenance = embedding_provenance(&identity, std::slice::from_ref(&identity));
        let state = match (problem, complete) {
            (Some(_), _) => "unavailable",
            (None, true) => "ready",
            (None, false) => "building",
        };
        let mut answer = json!({
            "ok": true,
            "query": query,
            "limit": limit,
            "matches": matches,
            "embedding_provenance": provenance,
            "confidence": best.map(|best| {
                SemanticConfidenceVerdict::of_floors(best, symbols, floors)
            }),
            "compatibility_note": "the query was embedded with the model that made the vectors, \
                                   so the two always match",
            "coverage": { "state": state, "symbols": symbols, "ranked": ranked },
        });
        if best.is_none() {
            answer["message"] = json!(
                "no_semantic_matches: no records in the semantic index cleared the relevance floor"
            );
        }
        Ok(answer)
    }
}

/// The symbols whose vectors are nearest to `vector`, the best first, and
/// whether the index has no others. Equal scores come in the order of the keys.
fn near(
    store: &Store,
    generation: &Generation,
    vector: &Vector,
    count: usize,
) -> Result<(Vec<(f32, Entry)>, bool), ToolError> {
    let found = generation.near(store, vector, count)?;
    let all = found.len() < count;
    let mut hits = Vec::new();
    for own in &found {
        let of = generation
            .of(own)
            .filter(|of| of.label == NodeLabel::Symbol);
        let (Some(of), Some(numbers)) = (of, generation.numbers(own)) else {
            continue;
        };
        // The store decides what is live now, not the vectors.
        let Some(symbol) = store.entry(&of)?.filter(|symbol| symbol.live) else {
            continue;
        };
        #[allow(clippy::cast_possible_truncation)]
        let score = similarity(vector.numbers(), numbers) as f32;
        hits.push((score, symbol));
    }
    hits.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.key().cmp(b.1.key())));
    Ok((hits, all))
}

fn found(
    view: &View<'_>,
    symbol: &Entry,
    owner: Option<&Entry>,
    score: f32,
    floors: Option<Floors>,
) -> Result<Value, ToolError> {
    let mut found = row::handle(view, symbol)?;
    found["score"] = json!(score);
    if let Some(repo) = owner {
        found["repository_id"] = json!(id_of(repo));
        found["repository"] = json!(row::clean(repo_name(repo)));
    }
    found["confidence_band"] = json!(ConfidenceBand::of_floors(score, floors).as_str());
    found["selection_threshold"] = json!(floors.map(|floors| floors.confident));
    found["selection_basis"] = json!(if floors.is_some() {
        SEMANTIC_SELECTION_BASIS
    } else {
        UNCALIBRATED_SELECTION_BASIS
    });
    Ok(found)
}
