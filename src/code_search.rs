//! Search for code by meaning, over vectors that live only in memory.
//!
//! The server keeps one small vector for each symbol that is worth a search
//! (ADR `vectors-beside-the-store`). A static model makes them: a table of
//! token vectors with a mean over the tokens, so a symbol takes a fraction of
//! a millisecond and no network layer runs. The vectors are a cache of the
//! store. They are worked out again at each start, so there is no file that can
//! be damaged, stale or from another model.
//!
//! This module holds the parts that need no store: which code gets a vector,
//! the ranking, and the model.

use std::{collections::HashMap, sync::Arc};

use crate::ir::EmbeddingModel;

/// The model of the code vectors: 256 dimensions, 16 MB, trained on code and
/// questions about it.
pub const MODEL_NAME: &str = "minishlab/blink-code-16M-int8";

/// The best score from which an answer counts as confident.
///
/// Measured with [`MODEL_NAME`] over four repositories: 20 of the 27 labeled
/// questions of `corpus/semantic_relevance_corpus.json` reach it, and 7 of the
/// 20 questions with no answer in this code.
pub const CONFIDENT_THRESHOLD: f32 = 0.50;

/// The best score below which an answer abstains. Every labeled question
/// passes it over this repository alone.
pub const WEAK_THRESHOLD: f32 = 0.37;

/// The symbol kinds that get no vector.
///
/// A test repeats the words of the code that it tests, and tests are a third
/// of all symbols. A constant is found by its name. An `impl` block is the sum
/// of its methods, and each of those has its own vector. Without them, the
/// right symbol came first more often in the measurements of the ADR.
const LEFT_OUT: [&str; 6] = ["test", "const", "static", "variable", "impl", "import"];

/// The text that stands for a symbol, or `None` when it gets no vector.
///
/// It is the path, the name and the body. `is_test` is true for a helper of
/// tests, which has another kind than `test`.
#[must_use]
pub fn embeddable_text(
    symbol_kind: Option<&str>,
    is_test: bool,
    path: Option<&str>,
    name: Option<&str>,
    summary: &str,
) -> Option<String> {
    if is_test || symbol_kind.is_some_and(|kind| LEFT_OUT.contains(&kind)) {
        return None;
    }
    let body = summary
        .split_once("Source:\n")
        .map_or(summary, |(_, body)| body);
    let text = [path.unwrap_or_default(), name.unwrap_or_default(), body].join("\n");
    (!text.trim().is_empty()).then_some(text)
}

/// Makes a vector of a text.
pub trait Embed: Send + Sync {
    /// One vector for each of `texts`, in order.
    ///
    /// # Errors
    ///
    /// Why the model cannot make them.
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String>;

    /// Which model it is, for the provenance of an answer.
    fn identity(&self) -> EmbeddingModel;
}

/// One ranked record.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// The record ID.
    pub id: Arc<str>,
    /// The cosine similarity to the query.
    pub score: f32,
}

/// The vectors of the store, one per record ID, as one byte per dimension.
///
/// A query compares with every vector. Over 100,000 of them that takes a few
/// milliseconds, so there is no graph of neighbors to hold in memory and no
/// match that such a graph would miss.
#[derive(Debug, Default)]
pub struct VectorIndex {
    dimensions: usize,
    ids: Vec<Arc<str>>,
    /// The length of each stored vector.
    norms: Vec<f32>,
    values: Vec<i8>,
    slots: HashMap<Arc<str>, usize>,
}

/// The largest magnitude of a stored dimension.
const FULL: f32 = 127.0;

/// `vector` scaled so that its largest dimension is full scale. `None` when it
/// points nowhere.
#[allow(clippy::cast_possible_truncation)]
fn quantized(vector: &[f32]) -> Option<Vec<i8>> {
    let most = vector.iter().fold(0.0_f32, |most, v| most.max(v.abs()));
    if !most.is_finite() || most <= 0.0 || vector.iter().any(|v| v.is_nan()) {
        return None;
    }
    // In range: the scaled value is at most 127 in magnitude.
    Some(
        vector
            .iter()
            .map(|v| (v / most * FULL).round() as i8)
            .collect(),
    )
}

fn dot(left: &[i8], right: &[i8]) -> i32 {
    left.iter()
        .zip(right)
        .map(|(a, b)| i32::from(*a) * i32::from(*b))
        .sum()
}

#[allow(clippy::cast_precision_loss)]
fn norm(vector: &[i8]) -> f32 {
    (dot(vector, vector) as f32).sqrt()
}

impl VectorIndex {
    /// The number of vectors.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether there is no vector.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Sets the vector of `id`. One that points nowhere, or that has another
    /// width than the first one, removes it.
    pub fn put(&mut self, id: &Arc<str>, vector: &[f32]) {
        if self.is_empty() {
            self.dimensions = vector.len();
        }
        let Some(values) = quantized(vector).filter(|_| vector.len() == self.dimensions) else {
            self.remove(id);
            return;
        };
        let norm = norm(&values);
        if let Some(&slot) = self.slots.get(id) {
            let at = slot * self.dimensions;
            self.values[at..at + self.dimensions].copy_from_slice(&values);
            self.norms[slot] = norm;
            return;
        }
        self.slots.insert(Arc::clone(id), self.ids.len());
        self.ids.push(Arc::clone(id));
        self.norms.push(norm);
        self.values.extend_from_slice(&values);
    }

    /// Drops the vector of `id`. The last vector takes its place.
    pub fn remove(&mut self, id: &str) {
        let Some(slot) = self.slots.remove(id) else {
            return;
        };
        let last = self.ids.len() - 1;
        self.ids.swap_remove(slot);
        self.norms.swap_remove(slot);
        let width = self.dimensions;
        self.values
            .copy_within(last * width..(last + 1) * width, slot * width);
        self.values.truncate(last * width);
        if let Some(moved) = self.ids.get(slot) {
            self.slots.insert(Arc::clone(moved), slot);
        }
    }

    /// The `count` best matches of `query`, best first. Equal scores come in
    /// the order of the record IDs, so the answer does not depend on the order
    /// in which the vectors came in.
    #[must_use]
    pub fn rank(&self, query: &[f32], count: usize) -> Vec<Hit> {
        let Some(query) = quantized(query).filter(|query| query.len() == self.dimensions) else {
            return Vec::new();
        };
        let length = norm(&query);
        #[allow(clippy::cast_precision_loss)]
        let mut scored: Vec<(f32, usize)> = self
            .values
            .chunks_exact(self.dimensions)
            .zip(&self.norms)
            .enumerate()
            .map(|(slot, (vector, norm))| (dot(vector, &query) as f32 / (norm * length), slot))
            .collect();
        let better = |a: &(f32, usize), b: &(f32, usize)| {
            b.0.total_cmp(&a.0)
                .then_with(|| self.ids[a.1].cmp(&self.ids[b.1]))
        };
        if count < scored.len() {
            scored.select_nth_unstable_by(count, better);
            scored.truncate(count);
        }
        scored.sort_unstable_by(better);
        scored
            .into_iter()
            .map(|(score, slot)| Hit {
                id: Arc::clone(&self.ids[slot]),
                score,
            })
            .collect()
    }
}

/// The static model of [`MODEL_NAME`].
#[cfg(feature = "embeddings")]
pub struct CodeModel {
    model: crate::embeddings::embed_anything::embeddings::local::model2vec::Model2VecEmbedder,
    identity: EmbeddingModel,
}

#[cfg(feature = "embeddings")]
impl CodeModel {
    /// Loads the model from the local Hugging Face cache, or downloads its
    /// three files (18 MB) there the first time. A cached model loads with no
    /// network traffic.
    ///
    /// # Errors
    ///
    /// Why the model cannot load.
    pub fn load() -> Result<Self, String> {
        let model =
            crate::embeddings::embed_anything::embeddings::local::model2vec::Model2VecEmbedder::new(
                MODEL_NAME, None, None,
            )
            .map_err(|error| format!("{error:#}"))?;
        let mut loaded = Self {
            model,
            identity: EmbeddingModel {
                provider: "huggingface".to_owned(),
                name: MODEL_NAME.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                dim: 0,
                content_hash: weights_hash(),
            },
        };
        let width = loaded.embed(&["probe"])?.first().map_or(0, Vec::len);
        loaded.identity.dim = u32::try_from(width).map_err(|error| error.to_string())?;
        Ok(loaded)
    }
}

/// The BLAKE3 hash of the cached weights, or `unknown`.
#[cfg(feature = "embeddings")]
fn weights_hash() -> String {
    let repository = format!("models--{}", MODEL_NAME.replace('/', "--"));
    let snapshots = crate::model_cache::hf_hub_cache_dir()
        .join(repository)
        .join("snapshots");
    weights_in(
        &snapshots,
        crate::model_cache::cached_hub_revision(MODEL_NAME),
    )
    .and_then(|weights| std::fs::read(weights).ok())
    .map_or_else(
        || "unknown".to_owned(),
        |bytes| blake3::hash(&bytes).to_hex().to_string(),
    )
}

/// The weights of `revision`, or those of the only snapshot.
///
/// The Hub client empties `refs/main` and writes it again after each file
/// that it downloads. Another process that reads the reference at that moment
/// sees no revision, but the snapshot is there.
#[cfg(feature = "embeddings")]
fn weights_in(snapshots: &std::path::Path, revision: Option<String>) -> Option<std::path::PathBuf> {
    let snapshot = if let Some(revision) = revision {
        snapshots.join(revision)
    } else {
        let mut all = std::fs::read_dir(snapshots).ok()?.flatten();
        let only = all.next()?.path();
        all.next().is_none().then_some(only)?
    };
    Some(snapshot.join("model.safetensors"))
}

#[cfg(feature = "embeddings")]
impl Embed for CodeModel {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        // One text at a time: a batch takes every core, and this work runs
        // beside the calls of agents.
        texts
            .iter()
            .map(|text| {
                let mut made = self
                    .model
                    .embed(&[text], None)
                    .map_err(|error| format!("{error:#}"))?;
                made.pop()
                    .ok_or_else(|| "the model gave no vector".to_owned())?
                    .to_dense()
                    .map_err(|error| format!("{error:#}"))
            })
            .collect()
    }

    fn identity(&self) -> EmbeddingModel {
        self.identity.clone()
    }
}

#[cfg(test)]
mod tests;
