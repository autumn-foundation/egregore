//! Search by meaning (ADR `the-database-is-the-engine`, step 6).
//!
//! The store has no vectors (ADR `vectors-beside-the-store`): the model of the code
//! vectors is a table of token vectors, so this command makes the vectors that
//! it needs itself. It takes well under a millisecond for each symbol.

#![cfg(feature = "embeddings")]

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};

use super::engine_read::{Beside, EngineRead, open_to_read};
use super::validate_existing_embedded_store;
use crate::code_search::{
    CONFIDENT_THRESHOLD, CodeModel, Embed as _, VectorIndex, WEAK_THRESHOLD, embeddable_text,
};
use crate::embeddings::embedding_candidates;
use crate::engine::records;
use crate::engine::store::ValidTime;
use crate::ir::{EmbeddingModel, GraphRecord, NodeKind, SourceSpan, SymbolRole};

/// What a question is about. The store gives only that.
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

/// One hit of a search by meaning.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SemanticMatch {
    /// The ID of the record.
    pub(crate) record_id: String,
    /// Its kind, such as `Symbol`.
    pub(crate) kind: Option<String>,
    /// Its name.
    pub(crate) name: Option<String>,
    /// Its file.
    pub(crate) repo_relative_path: Option<String>,
    /// How near it is to the question: a cosine.
    pub(crate) score: f32,
    /// Its place in the file.
    pub(crate) span: Option<SourceSpan>,
}

/// The order of an answer: the best score first, and then by ID, so two runs
/// give the same rows (issue #199).
pub(crate) fn compare_semantic_matches(a: &SemanticMatch, b: &SemanticMatch) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.record_id.cmp(&b.record_id))
}

/// The vectors of a store, which this command makes.
pub(crate) struct Vectors {
    data_dir: PathBuf,
    topic: Topic,
    model: OnceCell<CodeModel>,
    index: OnceCell<VectorIndex>,
}

impl Vectors {
    pub(super) fn open(data_dir: &Path, topic: Topic) -> Result<Self> {
        validate_existing_embedded_store(data_dir)?;
        Ok(Self {
            data_dir: data_dir.to_owned(),
            topic,
            model: OnceCell::new(),
            index: OnceCell::new(),
        })
    }

    /// The live records of the topic.
    pub(super) fn records(&self) -> Result<Vec<GraphRecord>> {
        let store = open_to_read(&self.data_dir)?;
        let read = match self.topic {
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

    /// The model that makes the vectors, also that of a question.
    pub(super) fn identity(&self) -> Result<EmbeddingModel> {
        Ok(self.model()?.identity())
    }

    fn model(&self) -> Result<&CodeModel> {
        if self.model.get().is_none() {
            let loaded = CodeModel::load()
                .map_err(|problem| anyhow!("failed to load embedding model: {problem}"))?;
            self.model.set(loaded).ok();
        }
        self.model.get().context("failed to load embedding model")
    }

    /// The vector of a question.
    pub(super) fn embed(&self, question: &str) -> Result<Vec<f32>> {
        let made = self.model()?.embed(&[question]);
        let made = made.map_err(|problem| anyhow!("failed to embed query: {problem}"))?;
        made.into_iter()
            .next()
            .context("no embedding returned for query")
    }

    /// The `count` best matches, in the canonical order.
    pub(super) fn search(
        &self,
        records: &[GraphRecord],
        question: &[f32],
        count: usize,
    ) -> Result<Vec<SemanticMatch>> {
        if self.index.get().is_none() {
            let index = indexed(self.model()?, records, self.topic)?;
            self.index.set(index).ok();
        }
        let hits = self.index.get().map(|index| index.rank(question, count));
        let hits = hits.unwrap_or_default();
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

    /// The vector of one record, or `None` when it has no text.
    pub(super) fn vector_of(&self, record: &GraphRecord) -> Result<Option<Vec<f32>>> {
        let text = code_text(record, false).or_else(|| {
            let mut own = embedding_candidates(std::slice::from_ref(record));
            own.pop().map(|own| own.text)
        });
        text.map(|text| self.embed(&text)).transpose()
    }
}

/// The scores from which a match is confident, or weak.
pub(super) const FLOORS: Floors = Floors {
    confident: CONFIDENT_THRESHOLD,
    weak: WEAK_THRESHOLD,
};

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
