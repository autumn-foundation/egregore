//! `eg embed`: the vectors of a store (ADR `vectors-in-the-store`).
//!
//! `eg serve --embed` makes them in the background. This command does it for a
//! store that no server has, and changes the model. `eg init` and `eg refresh`
//! keep the vectors of a store up to date once it has some.

#![cfg(feature = "embeddings")]

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;

use super::engine_write::open_store;
use super::{OutputFormat, PrintText, print_result, validate_existing_embedded_store};
use crate::code_search::choice::{Choice, load_for, url_from_environment};
use crate::engine::store::Store;
use crate::engine::tools::{CodeVectors, Followed, VectorError, generation};
use crate::ir::EmbeddingModel;

/// How often the command says how far it is.
const TELL_EVERY: Duration = Duration::from_secs(10);

/// The flags that name a model.
// Each field has the name of its flag.
#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct ModelArgs {
    /// The model that makes the vectors: `<owner>/<name>` of the Hugging Face
    /// Hub, which runs on this machine, or `openai:<model>`, which sends the text
    /// of the code to a server.
    ///
    /// The default is the model of the vectors that the store has, or
    /// `minishlab/blink-code-16M-int8`.
    #[arg(long)]
    embed_model: Option<String>,
    /// The address of a server with the API of `OpenAI`, such as
    /// `http://127.0.0.1:11434/v1` (default: `EGREGORE_EMBED_URL`, or `OpenAI`).
    #[arg(long, requires = "embed_model")]
    embed_url: Option<String>,
    /// How many numbers a vector has, for a model that can make shorter ones.
    #[arg(long, requires = "embed_model")]
    embed_dimensions: Option<u32>,
}

impl ModelArgs {
    /// Whether somebody chose a model.
    pub(crate) const fn is_given(&self) -> bool {
        self.embed_model.is_some()
    }

    /// The chosen model, or `None` when nobody chose one.
    pub(crate) fn choice(&self) -> Result<Option<Choice>> {
        let Some(model) = self.embed_model.as_deref() else {
            return Ok(None);
        };
        let url = self.embed_url.clone().or_else(url_from_environment);
        Choice::read(model, url.as_deref(), self.embed_dimensions)
            .map(Some)
            .map_err(|problem| anyhow!("--embed-model: {problem}"))
    }
}

/// What `eg embed` did.
#[derive(Debug, Serialize)]
struct EmbedReport {
    ok: bool,
    embedding_model: EmbeddingModel,
    /// Whether another model had made the vectors before.
    swapped: bool,
    symbols: usize,
    claims: usize,
    versions_written: usize,
    texts_embedded: usize,
}

impl PrintText for EmbedReport {
    fn as_text(&self) -> String {
        let model = &self.embedding_model;
        format!(
            "{} symbols and {} claims have vectors of {} ({}, {} dimensions): {} versions \
             written, {} texts embedded{}",
            self.symbols,
            self.claims,
            model.name,
            model.provider,
            model.dim,
            self.versions_written,
            self.texts_embedded,
            if self.swapped { ", model swapped" } else { "" }
        )
    }
}

pub(crate) fn embed_cmd(data_dir: &Path, model: &ModelArgs, format: OutputFormat) -> Result<()> {
    let choice = model.choice()?;
    validate_existing_embedded_store(data_dir)?;
    let store = open_store(data_dir)?;
    let before = generation(&store)?.map(|before| before.model);
    // Before anything is written, so that a model that does not load leaves the
    // vectors as they are.
    let model = choice
        .as_ref()
        .map_or_else(|| load_for(before.as_ref()), Choice::load);
    let model =
        model.map_err(|problem| anyhow!("failed to load the embedding model: {problem}"))?;
    if model.is_remote() {
        let name = model.identity().name;
        eprintln!("embed: the text of the code and of the claims goes to the server of {name}");
    }
    let mut told = Instant::now();
    let done = CodeVectors::default().follow(&store, model.as_ref(), |done| {
        if told.elapsed() >= TELL_EVERY {
            told = Instant::now();
            eprintln!("embed: {} texts embedded", done.embedded);
        }
        true
    });
    // Also after a failure: what it wrote stays, and the next run goes on.
    store.save().context("failed to save the indexes")?;
    let done = done.context("failed to make the vectors; the same command goes on")?;
    let now = generation(&store)?.context("the store has no vectors")?;
    let report = EmbedReport {
        ok: true,
        swapped: before.is_some_and(|before| !now.is_of(&before)),
        embedding_model: now.model,
        symbols: done.symbols,
        claims: done.claims,
        versions_written: done.changed,
        texts_embedded: done.embedded,
    };
    print_result(&report, format)
}

/// Brings the vectors of a store up to date, when it has some. Gives the
/// `embed_status` of the report of `eg refresh`.
///
/// The code is written already, so a model that does not work is a warning.
pub(super) fn keep_up(store: &Store) -> Result<&'static str> {
    let Some(made) = generation(store)? else {
        return Ok("not_requested");
    };
    let follow = || -> Result<Followed, VectorError> {
        let model = load_for(Some(&made.model)).map_err(VectorError::Model)?;
        CodeVectors::default().follow(store, model.as_ref(), |_| true)
    };
    Ok(match follow() {
        Ok(_) => "current",
        Err(problem) => {
            eprintln!(
                "warning: the vectors of the store are behind its code ({problem}); `eg embed` \
                 brings them up to date"
            );
            "failed"
        }
    })
}
