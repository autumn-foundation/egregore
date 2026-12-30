//! Search by meaning, over either kind of store (ADR
//! `the-database-is-the-engine`, step 6).
//!
//! A store of the old layout has the vectors that `--embed` wrote. The new
//! store has none (ADR `vectors-beside-the-store`): the model of the code
//! vectors is a table of token vectors, so this command makes the vectors that
//! it needs itself. It takes well under a millisecond for each symbol.

#![cfg(feature = "embeddings")]

use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};

use super::engine_read::{Beside, EngineRead, open_to_read};
use super::engine_write::is_new;
use super::validate_existing_embedded_store;
use crate::adapters::{
    EmbeddedAletheiaSink, SemanticMatch, StoreReadSnapshot, compare_semantic_matches,
};
use crate::code_search::{
    CONFIDENT_THRESHOLD, CodeModel, Embed as _, MODEL_NAME, VectorIndex, WEAK_THRESHOLD,
    embeddable_text,
};
use crate::embeddings::aletheia_embeddings::{self, Embedder, EmbedderBuilder};
use crate::embeddings::{
    DEFAULT_EMBEDDING_MODEL_ARCHITECTURE, DEFAULT_EMBEDDING_MODEL_DIMENSIONS,
    DEFAULT_EMBEDDING_MODEL_NAME, VectorIndexState, default_embedding_model_identity,
    embedding_candidates, indexed_identities,
};
use crate::engine::records;
use crate::engine::store::ValidTime;
use crate::ir::{EmbeddingModel, GraphRecord, NodeKind, SymbolRole};
use crate::runtime_bridge::BlockingRuntime;
use crate::semantic_confidence::{SEMANTIC_CONFIDENT_THRESHOLD, SEMANTIC_WEAK_THRESHOLD};

/// What a question is about. The new store gives only that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Topic {
    /// The code.
    Code,
    /// The code as the store had it at a time.
    CodeKnownAt(DateTime<Utc>),
    /// The code, and an answer that also has the reports about it.
    CodeAndReports,
    /// What agents wrote.
    Memory,
}

/// The scores from which a match is confident, or weak.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Floors {
    pub(super) confident: f32,
    pub(super) weak: f32,
}

/// The vectors of a store.
pub(crate) enum Vectors {
    /// Those in the store.
    Old {
        sink: Box<StoreReadSnapshot>,
        model: OnceCell<Embedder>,
    },
    /// Those that this command makes.
    New {
        data_dir: PathBuf,
        topic: Topic,
        model: Box<OnceCell<CodeModel>>,
        index: Box<OnceCell<VectorIndex>>,
    },
}

impl Vectors {
    pub(super) fn open(data_dir: &Path, topic: Topic) -> Result<Self> {
        if is_new(data_dir) {
            return Ok(Self::New {
                data_dir: data_dir.to_owned(),
                topic,
                model: Box::default(),
                index: Box::default(),
            });
        }
        validate_existing_embedded_store(data_dir)?;
        let sink = EmbeddedAletheiaSink::open_read_snapshot(data_dir)
            .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
        Ok(Self::Old {
            sink: Box::new(sink),
            model: OnceCell::new(),
        })
    }

    /// The live records of the topic, or all of them in the old layout.
    pub(super) fn records(&self) -> Result<Vec<GraphRecord>> {
        match self {
            Self::Old { sink, .. } => sink
                .read_all_records()
                .map_err(|e| anyhow!("failed to read from embedded store: {e}")),
            Self::New {
                data_dir, topic, ..
            } => {
                let store = open_to_read(data_dir)?;
                let read = match topic {
                    Topic::CodeKnownAt(at) => {
                        let at = ValidTime::from_micros(at.timestamp_micros());
                        return Ok(records::known(&store, at)?);
                    }
                    Topic::Code => EngineRead::Whole,
                    Topic::CodeAndReports => EngineRead::Reports(Beside::Code),
                    Topic::Memory => EngineRead::Reports(Beside::Named),
                };
                read.records(&store)
            }
        }
    }

    pub(super) fn state(&self) -> VectorIndexState {
        match self {
            Self::Old { sink, .. } => sink.embedding_index_state(),
            // This model has one width.
            Self::New { .. } => VectorIndexState::Loaded { dimensions: 256 },
        }
    }

    /// The models that made the vectors.
    pub(super) fn identities(&self, records: &[GraphRecord]) -> Result<Vec<EmbeddingModel>> {
        Ok(match self {
            Self::Old { .. } => indexed_identities(records),
            Self::New { model, .. } => vec![code_model(model)?.identity()],
        })
    }

    /// The model of a question when the caller names none.
    pub(super) fn query_identity(&self, dimensions: Option<usize>) -> Result<EmbeddingModel> {
        Ok(match self {
            Self::Old { .. } => default_embedding_model_identity(
                dimensions.unwrap_or(DEFAULT_EMBEDDING_MODEL_DIMENSIONS),
            ),
            Self::New { model, .. } => code_model(model)?.identity(),
        })
    }

    /// Whether `--embed-model` names the model that made these vectors.
    pub(super) fn is_own_model(&self, name: &str) -> bool {
        matches!(self, Self::New { .. }) && name == MODEL_NAME
    }

    /// The vector of a question.
    pub(super) fn embed(&self, question: &str) -> Result<Vec<f32>> {
        match self {
            Self::Old { model, .. } => {
                if model.get().is_none() {
                    let revision =
                        crate::reembed::cached_hub_revision(DEFAULT_EMBEDDING_MODEL_NAME);
                    let loaded = EmbedderBuilder::new()
                        .model_architecture(DEFAULT_EMBEDDING_MODEL_ARCHITECTURE)
                        .model_id(Some(DEFAULT_EMBEDDING_MODEL_NAME))
                        .revision(revision.as_deref())
                        .from_pretrained_hf()
                        .context("failed to load embedding model")?;
                    model.set(loaded).ok();
                }
                let model = model.get().context("failed to load embedding model")?;
                embed_with(model, question)
            }
            Self::New { model, .. } => {
                let made = code_model(model)?.embed(&[question]);
                let made = made.map_err(|problem| anyhow!("failed to embed query: {problem}"))?;
                made.into_iter()
                    .next()
                    .context("no embedding returned for query")
            }
        }
    }

    /// The `count` best matches, in the canonical order.
    pub(super) fn search(
        &self,
        records: &[GraphRecord],
        question: &[f32],
        count: usize,
    ) -> Result<Vec<SemanticMatch>> {
        match self {
            Self::Old { sink, .. } => sink
                .semantic_search(question, count)
                .context("semantic search failed — was the store ingested with --embed?"),
            Self::New {
                topic,
                model,
                index,
                ..
            } => {
                if index.get().is_none() {
                    index
                        .set(indexed(code_model(model)?, records, *topic)?)
                        .ok();
                }
                let hits = index
                    .get()
                    .map(|index| index.rank(question, count))
                    .unwrap_or_default();
                let by_id: HashMap<&str, &GraphRecord> =
                    records.iter().map(|record| (record.id(), record)).collect();
                let found = hits.iter().filter_map(|hit| {
                    let record = by_id.get(&*hit.id)?;
                    matched(record, hit.score)
                });
                let mut found: Vec<SemanticMatch> = found.collect();
                found.sort_by(compare_semantic_matches);
                Ok(found)
            }
        }
    }

    /// The vector of one record, or `None` when it has none.
    pub(super) fn vector_of(&self, record: &GraphRecord) -> Result<Option<Vec<f32>>> {
        match self {
            Self::Old { sink, .. } => Ok(sink.stored_embedding_vector(record)),
            Self::New { .. } => {
                let text = code_text(record, false).or_else(|| {
                    let mut own = embedding_candidates(std::slice::from_ref(record));
                    own.pop().map(|own| own.text)
                });
                text.map(|text| self.embed(&text)).transpose()
            }
        }
    }

    pub(super) const fn floors(&self) -> Floors {
        match self {
            Self::Old { .. } => Floors {
                confident: SEMANTIC_CONFIDENT_THRESHOLD,
                weak: SEMANTIC_WEAK_THRESHOLD,
            },
            Self::New { .. } => Floors {
                confident: CONFIDENT_THRESHOLD,
                weak: WEAK_THRESHOLD,
            },
        }
    }
}

/// The vector that a model of the old layout makes of a question.
pub(super) fn embed_with(model: &Embedder, question: &str) -> Result<Vec<f32>> {
    let runtime = BlockingRuntime::new().context("failed to create tokio runtime")?;
    let made = runtime
        .block_on(aletheia_embeddings::embed_query(&[question], model, None))
        .context("failed to embed query")?;
    aletheia_embeddings::embed_data_to_dense_iter(made, Some(1))
        .next()
        .context("no embedding returned for query")?
        .context("embedding result was not dense")
        .map(|dense| dense.embedding)
}

fn code_model(model: &OnceCell<CodeModel>) -> Result<&CodeModel> {
    if model.get().is_none() {
        let loaded = CodeModel::load()
            .map_err(|problem| anyhow!("failed to load embedding model: {problem}"))?;
        model.set(loaded).ok();
    }
    model.get().context("failed to load embedding model")
}

/// The text that stands for a symbol. With `searched`, `None` for one that
/// the search leaves out, such as a test.
fn code_text(record: &GraphRecord, searched: bool) -> Option<String> {
    let GraphRecord::Node {
        kind: NodeKind::Symbol,
        symbol_kind,
        role,
        repo_relative_path,
        name,
        summary,
        ..
    } = record
    else {
        return None;
    };
    let kind = symbol_kind.as_deref();
    // The text of a module is that of everything in it.
    if searched && kind == Some("module") {
        return None;
    }
    let is_test = *role == Some(SymbolRole::Test);
    embeddable_text(
        kind.filter(|_| searched),
        is_test && searched,
        repo_relative_path.as_deref(),
        name.as_deref(),
        summary,
    )
}

fn indexed(model: &CodeModel, records: &[GraphRecord], topic: Topic) -> Result<VectorIndex> {
    let texts: Vec<(String, String)> = if topic == Topic::Memory {
        let is_memory = |record: &&GraphRecord| record.id().starts_with("agent_memory:");
        let own: Vec<GraphRecord> = records.iter().filter(is_memory).cloned().collect();
        let own = embedding_candidates(&own).into_iter();
        own.map(|own| (own.record_id, own.text)).collect()
    } else {
        let text = |record: &GraphRecord| Some((record.id().to_owned(), code_text(record, true)?));
        records.iter().filter_map(text).collect()
    };
    let mut index = VectorIndex::default();
    if texts.is_empty() {
        return Ok(index);
    }
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    let made: Vec<Result<Vec<Vec<f32>>, String>> = std::thread::scope(|scope| {
        let parts = texts.chunks(texts.len().div_ceil(workers));
        // Each thread starts before the first one is waited for.
        let mut work = Vec::new();
        work.extend(parts.map(|part| {
            scope.spawn(move || {
                let part: Vec<&str> = part.iter().map(|(_, text)| text.as_str()).collect();
                model.embed(&part)
            })
        }));
        let done = work.into_iter().map(|part| {
            let stopped = |_| Err("a thread of the model stopped".to_owned());
            part.join().unwrap_or_else(stopped)
        });
        done.collect()
    });
    let mut ids = texts.iter().map(|(id, _)| id);
    for part in made {
        let part = part.map_err(|problem| anyhow!("failed to embed the code: {problem}"))?;
        for (vector, id) in part.iter().zip(ids.by_ref()) {
            index.put(&Arc::from(id.as_str()), vector);
        }
    }
    Ok(index)
}

fn matched(record: &GraphRecord, score: f32) -> Option<SemanticMatch> {
    let GraphRecord::Node {
        id,
        kind,
        name,
        repo_relative_path,
        span,
        ..
    } = record
    else {
        return None;
    };
    Some(SemanticMatch {
        record_id: id.clone(),
        kind: Some(kind.as_str().to_owned()),
        name: name.as_deref().map(str::to_owned),
        repo_relative_path: repo_relative_path.as_deref().map(str::to_owned),
        score,
        span: *span,
    })
}
