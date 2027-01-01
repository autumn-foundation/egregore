//! Any model of the Hugging Face Hub that `AletheiaDB` can run on this machine.

use std::path::PathBuf;

use super::Embed;
use crate::embeddings::aletheia_embeddings::{Embedder, EmbedderBuilder};
use crate::ir::EmbeddingModel;
use crate::runtime_bridge::BlockingRuntime;

/// The texts of one run of the model. Its memory grows with them.
const TEXTS_PER_RUN: usize = 16;

/// A model with a network, such as `BERT`. It is much slower than the static
/// model of [`super::CodeModel`].
pub(super) struct LocalModel {
    model: Embedder,
    runtime: BlockingRuntime,
    identity: EmbeddingModel,
}

impl LocalModel {
    /// Loads the model from the local cache, or downloads it there.
    pub(super) fn load(name: &str) -> Result<Self, String> {
        let revision = crate::model_cache::cached_hub_revision(name);
        let model = EmbedderBuilder::new()
            .model_id(Some(name))
            .revision(revision.as_deref())
            .from_pretrained_hf()
            .map_err(|error| format!("{name}: {error:#}"))?;
        let mut loaded = Self {
            model,
            runtime: BlockingRuntime::new().map_err(|error| error.to_string())?,
            identity: EmbeddingModel {
                provider: super::choice::LOCAL_PROVIDER.to_owned(),
                name: name.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                dim: 0,
                content_hash: weights_hash(name),
            },
        };
        let width = loaded.embed(&["probe"])?.first().map_or(0, Vec::len);
        loaded.identity.dim = u32::try_from(width).map_err(|error| error.to_string())?;
        Ok(loaded)
    }
}

impl Embed for LocalModel {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        let mut made = Vec::with_capacity(texts.len());
        for part in texts.chunks(TEXTS_PER_RUN) {
            let run = self.model.embed(part, None, None);
            let run = self.runtime.block_on(run);
            for vector in run.map_err(|error| format!("{error:#}"))? {
                made.push(vector.to_dense().map_err(|error| {
                    format!(
                        "{}: one vector for each text is needed: {error:#}",
                        self.identity.name
                    )
                })?);
            }
        }
        Ok(made)
    }

    fn identity(&self) -> EmbeddingModel {
        self.identity.clone()
    }
}

/// The BLAKE3 hash of the cached weights of a model, or `unknown`.
pub(super) fn weights_hash(name: &str) -> String {
    let repository = format!("models--{}", name.replace('/', "--"));
    let snapshots = crate::model_cache::hf_hub_cache_dir()
        .join(repository)
        .join("snapshots");
    let hash = weights_in(&snapshots, crate::model_cache::cached_hub_revision(name))
        .and_then(|weights| std::fs::File::open(weights).ok())
        .and_then(|weights| {
            let mut hasher = blake3::Hasher::new();
            hasher.update_reader(weights).ok()?;
            Some(hasher.finalize())
        });
    hash.map_or_else(|| "unknown".to_owned(), |hash| hash.to_hex().to_string())
}

/// The weights of `revision`, or those of the only snapshot.
///
/// The Hub client empties `refs/main` and writes it again after each file
/// that it downloads. Another process that reads the reference at that moment
/// sees no revision, but the snapshot is there.
pub(super) fn weights_in(snapshots: &std::path::Path, revision: Option<String>) -> Option<PathBuf> {
    let snapshot = if let Some(revision) = revision {
        snapshots.join(revision)
    } else {
        let mut all = std::fs::read_dir(snapshots).ok()?.flatten();
        let only = all.next()?.path();
        all.next().is_none().then_some(only)?
    };
    Some(snapshot.join("model.safetensors"))
}
