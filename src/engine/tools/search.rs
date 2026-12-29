//! `search_code`: the code that comes closest to the meaning of a text.
//!
//! The vectors stay in memory, as ADR `vectors-beside-the-store` decided. What
//! is new is how they follow the store: each symbol says since when its
//! version is true, so a pass over the index of the keys finds what changed.
//! No write has to report what it wrote.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use crate::code_search::{
    CONFIDENT_THRESHOLD, Embed, VectorIndex, WEAK_THRESHOLD, embeddable_text,
};
use crate::embeddings::embedding_provenance;
use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, NodeRef, Store, ValidTime, Value as Stored};
use crate::semantic_confidence::{
    SEMANTIC_SELECTION_BASIS, SemanticConfidence, SemanticConfidenceVerdict,
};
use serde_json::{Value, json};
use thiserror::Error;

use crate::engine::tools::error::ToolError;
use crate::engine::tools::view::{View, id_of, repo_name};
use crate::engine::tools::{handle, questions, row};

/// The matches of an answer, when the question does not say.
const DEFAULT_LIMIT: usize = 10;
/// The most matches of an answer.
const MOST_MATCHES: usize = 100;
/// The most vectors that one answer looks up. The best ones can all be code of
/// another repository than the one asked.
const MOST_READ: usize = 4_096;

/// Why the vectors could not follow the store.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum VectorError {
    /// The store cannot be read.
    #[error(transparent)]
    Tool(#[from] ToolError),
    /// The model does not work.
    #[error("the model of the code vectors does not work: {0}")]
    Model(String),
}

/// A vector for each symbol that is worth a search.
#[derive(Debug, Default)]
pub struct CodeVectors {
    state: RwLock<State>,
}

#[derive(Debug, Default)]
struct State {
    /// By the key of the symbol.
    index: VectorIndex,
    /// The version of each live symbol that was looked at.
    seen: HashMap<Arc<str>, ValidTime>,
    /// The key after which the pass goes on.
    next: String,
    /// The first pass is over.
    complete: bool,
    problem: Option<String>,
}

impl CodeVectors {
    fn read<T>(&self, read: impl FnOnce(&State) -> T) -> T {
        read(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        change(&mut self.state.write().unwrap_or_else(PoisonError::into_inner))
    }

    /// Makes the vectors of the symbols that changed since the last call, and
    /// returns how many symbols changed. It reads a page of symbols at a time
    /// and stops after one when `go_on` says no; the next call then does the
    /// rest. A question can come in between.
    ///
    /// # Errors
    ///
    /// When the store or the model does not work. Call it again later.
    pub fn follow(
        &self,
        store: &Store,
        model: &dyn Embed,
        mut go_on: impl FnMut() -> bool,
    ) -> Result<usize, VectorError> {
        let mut after = self.read(|state| state.next.clone());
        let mut changed = 0;
        let view = View::new(store)?;
        loop {
            let with = [("after", Stored::from(after.as_str()))];
            let page = questions::page(NodeLabel::Symbol)
                .ask(store, &with)
                .map_err(ToolError::from)?;
            let Some(last) = page.last() else {
                self.change(|state| {
                    state.next.clear();
                    state.complete = true;
                    state.problem = None;
                });
                return Ok(changed);
            };
            last.key().clone_into(&mut after);
            changed += self.follow_page(&view, model, &page)?;
            // Only now, so a page that fails is read again.
            self.change(|state| state.next.clone_from(&after));
            if !go_on() {
                return Ok(changed);
            }
        }
    }

    fn follow_page(
        &self,
        view: &View<'_>,
        model: &dyn Embed,
        page: &[Entry],
    ) -> Result<usize, VectorError> {
        let new: Vec<&Entry> = self.read(|state| {
            page.iter()
                .filter(|symbol| {
                    let seen = state.seen.get(symbol.key());
                    seen != symbol.live.then_some(&symbol.since)
                })
                .collect()
        });
        let mut texts = Vec::new();
        for symbol in &new {
            texts.push(
                symbol
                    .live
                    .then(|| text(view, symbol))
                    .transpose()?
                    .flatten(),
            );
        }
        let wanted: Vec<&str> = texts.iter().flatten().map(String::as_str).collect();
        let made = if wanted.is_empty() {
            Vec::new()
        } else {
            model.embed(&wanted).map_err(|problem| {
                self.change(|state| state.problem = Some(problem.clone()));
                VectorError::Model(problem)
            })?
        };
        let mut made = made.into_iter();
        self.change(|state| {
            for (symbol, text) in new.iter().zip(&texts) {
                let key: Arc<str> = Arc::from(symbol.key());
                match text.as_ref().and_then(|_| made.next()) {
                    Some(vector) => state.index.put(&key, &vector),
                    None => state.index.remove(&key),
                }
                if symbol.live {
                    state.seen.insert(key, symbol.since);
                } else {
                    state.seen.remove(&key);
                }
            }
        });
        Ok(new.len())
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
        let limit = limit.map_or(DEFAULT_LIMIT, |limit| {
            usize::try_from(limit).map_or(MOST_MATCHES, |limit| limit.clamp(1, MOST_MATCHES))
        });
        let view = View::new(store)?;
        let scope = match handle::scope(&view, repo) {
            Ok(scope) => scope,
            Err(answer) => return Ok(answer),
        };
        let (symbols, complete, problem) =
            self.read(|state| (state.index.len(), state.complete, state.problem.clone()));
        if symbols == 0 && problem.is_none() && !complete {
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
        let mut wanted = limit.saturating_mul(4);
        let (matches, best, ranked) = loop {
            let hits = self.read(|state| state.index.rank(&vector, wanted));
            let mut rows = Vec::new();
            let mut best = None;
            for hit in &hits {
                if rows.len() == limit {
                    break;
                }
                // The store decides what is live now, not the vectors.
                let node = NodeRef::new(NodeLabel::Symbol, &*hit.id);
                let Some(symbol) = store.entry(&node)?.filter(|symbol| symbol.live) else {
                    continue;
                };
                let owner = view.owner(&symbol)?;
                if scope.is_some() && scope.map(Entry::key) != owner.map(Entry::key) {
                    continue;
                }
                best.get_or_insert(hit.score);
                rows.push(found(&view, &symbol, owner, hit.score)?);
            }
            if rows.len() == limit || hits.len() < wanted || wanted >= MOST_READ {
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
            "confidence": best.map(|best| verdict(best, symbols)),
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

/// The text that stands for a symbol, or `None` when it gets no vector.
fn text(view: &View<'_>, symbol: &Entry) -> Result<Option<String>, ToolError> {
    let stored = &symbol.stored;
    // Its text is that of everything in it, and each part has its own vector.
    if handle::is_module(symbol) {
        return Ok(None);
    }
    // The function also takes a summary of the old store, where this line
    // starts the source.
    let source = format!("Source:\n{}", stored.text("source").unwrap_or_default());
    Ok(embeddable_text(
        stored.text("kind"),
        stored.text("role") == Some("test"),
        view.path(symbol)?,
        stored.text("name"),
        &source,
    ))
}

fn found(
    view: &View<'_>,
    symbol: &Entry,
    owner: Option<&Entry>,
    score: f32,
) -> Result<Value, ToolError> {
    let mut found = row::handle(view, symbol)?;
    found["score"] = json!(score);
    if let Some(repo) = owner {
        found["repository_id"] = json!(id_of(repo));
        found["repository"] = json!(row::clean(repo_name(repo)));
    }
    let strong = score >= CONFIDENT_THRESHOLD;
    found["confidence_band"] = json!(if strong { "strong" } else { "weak" });
    found["selection_threshold"] = json!(CONFIDENT_THRESHOLD);
    found["selection_basis"] = json!(SEMANTIC_SELECTION_BASIS);
    Ok(found)
}

fn verdict(best: f32, candidates: usize) -> SemanticConfidenceVerdict {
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
