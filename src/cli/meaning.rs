//! Search by meaning (ADR `the-database-is-the-engine`, step 6).
//!
//! A store can have its vectors already (ADR `vectors-in-the-store`), and then
//! the model of those embeds the question. A store without any gets them here,
//! for this one answer: the default model is a table of token vectors, and
//! takes well under a millisecond for each symbol.

#![cfg(feature = "embeddings")]

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};

use super::engine_read::{Beside, EngineRead, ReadStore, open_to_read};
use super::validate_existing_embedded_store;
use crate::code_search::choice::{Choice, LOCAL_PROVIDER, load_for, url_from_environment};
use crate::code_search::{Embed, Floors, MODEL_NAME, VectorIndex, embeddable_text};
use crate::embeddings::embedding_candidates;
use crate::engine::records;
use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, ValidTime};
use crate::engine::tools::{Generation, generation};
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

/// The vectors of a store, or those that this command makes for it.
pub(crate) struct Vectors {
    store: ReadStore,
    topic: Topic,
    /// What the store has.
    made: Option<Generation>,
    model: OnceCell<Arc<dyn Embed>>,
    index: OnceCell<VectorIndex>,
    /// The stored vectors of the claims of agents, by the hash of the text.
    claims: OnceCell<HashMap<String, Vec<f32>>>,
}

impl Vectors {
    pub(super) fn open(data_dir: &Path, topic: Topic) -> Result<Self> {
        validate_existing_embedded_store(data_dir)?;
        let store = open_to_read(data_dir)?;
        let made = generation(&store)?;
        if let Some(made) = made.as_ref().filter(|made| !made.complete) {
            eprintln!(
                "the vectors of {} in this store are not complete, so this answer does without \
                 them: run `eg embed`",
                made.model.name
            );
        }
        Ok(Self {
            store,
            topic,
            made: made.filter(|made| made.complete),
            model: OnceCell::new(),
            index: OnceCell::new(),
            claims: OnceCell::new(),
        })
    }

    /// The live records of the topic.
    pub(super) fn records(&self) -> Result<Vec<GraphRecord>> {
        let store = &*self.store;
        let read = match self.topic {
            Topic::CodeKnownAt(at) => {
                let at = ValidTime::from_micros(at.timestamp_micros());
                return Ok(records::known(store, at)?);
            }
            Topic::Code => EngineRead::Whole,
            Topic::CodeAndReports => EngineRead::Reports(Beside::Code),
            Topic::Memory => EngineRead::Reports(Beside::Named),
        };
        read.records(store)
    }

    /// The model that makes the vectors, also that of a question.
    pub(super) fn identity(&self) -> Result<EmbeddingModel> {
        match &self.made {
            Some(made) => Ok(made.model.clone()),
            None => Ok(self.model()?.identity()),
        }
    }

    /// The scores that are good for the model, when somebody measured them.
    pub(super) fn floors(&self) -> Result<Option<Floors>> {
        Ok(Floors::of(&self.identity()?))
    }

    /// Why `asked` is not the model of the vectors, when it is another one. Two
    /// models do not share a space, so no ranking compares them.
    pub(super) fn refuses(&self, asked: &str) -> Option<String> {
        let Some(made) = &self.made else {
            return (asked != MODEL_NAME).then(|| {
                format!(
                    "this store has no vectors of its own, and a search makes them only with \
                     {MODEL_NAME}: run `eg embed --embed-model <model>` first"
                )
            });
        };
        let url = url_from_environment();
        let is_it =
            Choice::read(asked, url.as_deref(), None).is_ok_and(|choice| choice.names(&made.model));
        (!is_it).then(|| {
            format!(
                "{} ({}) made the vectors of this store: `eg embed --embed-model <model>` makes \
                 others",
                made.model.name, made.model.provider
            )
        })
    }

    fn model(&self) -> Result<&dyn Embed> {
        if self.model.get().is_none() {
            let loaded = load_for(self.made.as_ref().map(|made| &made.model))
                .map_err(|problem| anyhow!("failed to load embedding model: {problem}"))?;
            if let Some(made) = &self.made {
                check_same(made, &loaded.identity())?;
            }
            self.model.set(loaded).ok();
        }
        let model = self.model.get();
        Ok(model.context("failed to load embedding model")?.as_ref())
    }

    /// Whether a server makes the vectors. It then gets questions from here, and
    /// never the text of a record: only `eg embed` sends that.
    fn is_remote(&self) -> bool {
        let provider = self.made.as_ref().map(|made| made.model.provider.as_str());
        provider.is_some_and(|provider| provider != LOCAL_PROVIDER)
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
            let index = self.indexed(records)?;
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

    /// The vector of one record, or `None` when it has no text, or when only a
    /// server could make the vector.
    pub(super) fn vector_of(&self, record: &GraphRecord) -> Result<Option<Vec<f32>>> {
        let text = code_text(record, false).or_else(|| {
            let mut own = embedding_candidates(std::slice::from_ref(record));
            own.pop().map(|own| own.text)
        });
        let Some(text) = text else {
            return Ok(None);
        };
        let stored = match self.stored(record.id(), &text)? {
            Some(stored) => Some(stored),
            None => self.stored_claim(&text)?,
        };
        if stored.is_some() || self.is_remote() {
            return Ok(stored);
        }
        self.embed(&text).map(Some)
    }

    /// The vector that the store has for a text that the code of this record
    /// had at some time.
    fn stored(&self, id: &str, text: &str) -> Result<Option<Vec<f32>>> {
        match &self.made {
            Some(made) => Ok(made.ever(&self.store, id, text)?),
            None => Ok(None),
        }
    }

    /// The vector that the store has for the text of a claim.
    fn stored_claim(&self, text: &str) -> Result<Option<Vec<f32>>> {
        let Some(made) = &self.made else {
            return Ok(None);
        };
        if self.claims.get().is_none() {
            let mut claims = HashMap::new();
            made.visit(&self.store, |of, vector| {
                let hash = vector.stored.text("text_hash");
                let numbers = made.numbers(vector);
                if let (Some(hash), Some(numbers)) = (hash, numbers)
                    && of.label != NodeLabel::Symbol
                {
                    claims.insert(hash.to_owned(), numbers.to_vec());
                }
            })?;
            self.claims.set(claims).ok();
        }
        let hash = blake3::hash(text.as_bytes()).to_hex();
        let claims = self.claims.get();
        Ok(claims.and_then(|claims| claims.get(hash.as_str()).cloned()))
    }

    /// The texts that a search ranks, each with the ID of its record.
    fn texts(&self, records: &[GraphRecord]) -> Vec<(String, String)> {
        if self.topic == Topic::Memory {
            let is_memory = |record: &&GraphRecord| record.id().starts_with("agent_memory:");
            let own: Vec<GraphRecord> = records.iter().filter(is_memory).cloned().collect();
            let own = embedding_candidates(&own).into_iter();
            return own.map(|own| (own.record_id, own.text)).collect();
        }
        let text = |record: &GraphRecord| Some((record.id().to_owned(), code_text(record, true)?));
        records.iter().filter_map(text).collect()
    }

    /// The vectors of `records`: those of the store, and for a text that has none
    /// there, one of the model.
    fn indexed(&self, records: &[GraphRecord]) -> Result<VectorIndex> {
        let texts = self.texts(records);
        let Some(made) = &self.made else {
            let mut index = VectorIndex::default();
            if !texts.is_empty() {
                put_made(self.model()?, &texts, &mut index)?;
            }
            return Ok(index);
        };
        let mut by_text: HashMap<String, Entry> = HashMap::new();
        made.visit(&self.store, |_, vector| {
            if let Some(hash) = vector.stored.text("text_hash") {
                by_text.insert(hash.to_owned(), vector.clone());
            }
        })?;
        let mut index = VectorIndex::default();
        let mut missing = Vec::new();
        for (id, text) in texts {
            let hash = blake3::hash(text.as_bytes()).to_hex();
            if let Some(vector) = by_text.get(hash.as_str()) {
                if let Some(numbers) = made.numbers(vector) {
                    index.put(&Arc::from(id.as_str()), numbers);
                }
            } else if let Some(numbers) = self.stored(&id, &text)? {
                index.put(&Arc::from(id.as_str()), &numbers);
            } else {
                missing.push((id, text));
            }
        }
        if missing.is_empty() {
            return Ok(index);
        }
        if self.is_remote() {
            eprintln!(
                "{} texts have no vector in the store yet, and this answer leaves them out: run \
                 `eg embed`",
                missing.len()
            );
        } else {
            put_made(self.model()?, &missing, &mut index)?;
        }
        Ok(index)
    }
}

/// Fails when the loaded model is not the one that made the vectors. The files
/// behind the name of a local model can be others than they were.
fn check_same(made: &Generation, loaded: &EmbeddingModel) -> Result<()> {
    if made.is_of(loaded) {
        return Ok(());
    }
    Err(anyhow!(
        "the files of {} on this machine are not those that made the vectors of this store, and \
         the two do not compare: run `eg embed` to make the vectors again",
        made.model.name
    ))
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
    // Without the source, the store has no body either.
    let summary = if summary.contains("Source:\n") {
        summary.as_str()
    } else {
        "Source:\n"
    };
    embeddable_text(
        kind.filter(|_| searched),
        is_test && searched,
        repo_relative_path.as_deref(),
        name.as_deref(),
        summary,
    )
}

/// Puts the vector of each text into `index`.
fn put_made(model: &dyn Embed, texts: &[(String, String)], index: &mut VectorIndex) -> Result<()> {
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
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn model(content_hash: &str, dim: u32) -> EmbeddingModel {
        EmbeddingModel {
            provider: LOCAL_PROVIDER.to_owned(),
            name: "owner/name".to_owned(),
            version: "0.1.0".to_owned(),
            dim,
            content_hash: content_hash.to_owned(),
        }
    }

    #[test]
    fn other_files_behind_the_name_of_a_model_are_another_model() {
        let made = Generation::for_test(model("aa", 4));
        assert!(check_same(&made, &model("aa", 4)).is_ok());
        // Nobody knows the files of a model behind an API.
        assert!(check_same(&made, &model("unknown", 4)).is_ok());
        for other in [model("bb", 4), model("aa", 8)] {
            let problem = check_same(&made, &other).unwrap_err().to_string();
            assert!(problem.contains("eg embed"), "{problem}");
        }
    }
}
