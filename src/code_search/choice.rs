//! Which model makes the vectors, and how to load it.
//!
//! A person names a model with one text:
//!
//! - `minishlab/blink-code-16M-int8`, or any other `owner/name` of the
//!   Hugging Face Hub, runs on this machine.
//! - `openai:text-embedding-3-small` runs at `OpenAI`, or at another server
//!   with the same API when an address is given.

use std::sync::Arc;

use super::api::{ApiModel, OPENAI_URL};
use super::{CodeModel, Embed, MODEL_NAME};
use crate::ir::EmbeddingModel;

/// What stands before the name of a model behind an API.
const API: &str = "openai:";

/// The provider of a model that runs on this machine.
pub(super) const LOCAL_PROVIDER: &str = "huggingface";
/// The provider of a model at `OpenAI`.
pub(super) const OPENAI_PROVIDER: &str = "openai";
/// The provider of a model at another server with the same API.
pub(super) const COMPATIBLE_PROVIDER: &str = "openai_compatible";

/// The address of an API with the form of `OpenAI`'s, such as
/// `http://127.0.0.1:11434/v1`.
pub const URL_VARIABLE: &str = "EGREGORE_EMBED_URL";
/// The key for the server at [`URL_VARIABLE`].
pub const KEY_VARIABLE: &str = "EGREGORE_EMBED_API_KEY";
/// The key for `OpenAI`. No other server gets it.
pub const OPENAI_KEY_VARIABLE: &str = "OPENAI_API_KEY";

/// The model that somebody chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    place: Place,
    name: String,
    /// The width to ask for. `None` for the width of the model.
    dimensions: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    /// This machine, with files from the Hugging Face Hub.
    Local,
    /// A server.
    Api { url: String },
}

impl Default for Choice {
    fn default() -> Self {
        Self {
            place: Place::Local,
            name: MODEL_NAME.to_owned(),
            dimensions: None,
        }
    }
}

impl Choice {
    /// Reads the text that names a model. `url` is the address of the API, when
    /// it is not `OpenAI`'s.
    ///
    /// # Errors
    ///
    /// What is wrong with it.
    pub fn read(model: &str, url: Option<&str>, dimensions: Option<u32>) -> Result<Self, String> {
        if dimensions == Some(0) {
            return Err("a vector needs at least one dimension".to_owned());
        }
        if let Some(name) = model.strip_prefix(API) {
            if name.is_empty() || name.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(format!("{API} needs the name of a model after it"));
            }
            let url = url.unwrap_or(OPENAI_URL).trim_end_matches('/').to_owned();
            super::api::check_url(&url)?;
            return Ok(Self {
                place: Place::Api { url },
                name: name.to_owned(),
                dimensions,
            });
        }
        if dimensions.is_some() {
            return Err(format!(
                "only a model behind an API ({API}<model>) can make vectors of another width"
            ));
        }
        if !is_hub_name(model) {
            return Err(format!(
                "a model is <owner>/<name> on the Hugging Face Hub, or {API}<model>"
            ));
        }
        Ok(Self {
            place: Place::Local,
            name: model.to_owned(),
            dimensions: None,
        })
    }

    /// The model that made the vectors of a store, to embed a question.
    ///
    /// # Errors
    ///
    /// When this `eg` cannot tell where the model is.
    pub fn of_store(model: &EmbeddingModel, url: Option<&str>) -> Result<Self, String> {
        let api = format!("{API}{}", model.name);
        match model.provider.as_str() {
            LOCAL_PROVIDER => Self::read(&model.name, None, None),
            OPENAI_PROVIDER => Self::read(&api, None, Some(model.dim)),
            COMPATIBLE_PROVIDER if url.is_none() => Err(format!(
                "the vectors of this store come from {} at a server of your own: set {URL_VARIABLE} \
                 to its address",
                model.name
            )),
            COMPATIBLE_PROVIDER => Self::read(&api, url, Some(model.dim)),
            other => Err(format!("this eg knows no model of {other:?}")),
        }
    }

    /// Whether the text of the code leaves this process for a server.
    #[must_use]
    pub const fn is_api(&self) -> bool {
        matches!(self.place, Place::Api { .. })
    }

    /// Whether `model` is the chosen one. It loads nothing, so it cannot see
    /// that the files of a model changed.
    #[must_use]
    pub fn names(&self, model: &EmbeddingModel) -> bool {
        model.name == self.name
            && model.provider == self.provider()
            && self.dimensions.is_none_or(|asked| asked == model.dim)
    }

    fn provider(&self) -> &'static str {
        match &self.place {
            Place::Local => LOCAL_PROVIDER,
            Place::Api { url } if url == OPENAI_URL => OPENAI_PROVIDER,
            Place::Api { .. } => COMPATIBLE_PROVIDER,
        }
    }

    /// Loads the model. One that runs here comes from the local cache of the
    /// Hugging Face Hub, and is downloaded the first time.
    ///
    /// # Errors
    ///
    /// Why it cannot load.
    pub fn load(&self) -> Result<Arc<dyn Embed>, String> {
        match &self.place {
            Place::Local if self.name == MODEL_NAME => Ok(Arc::new(CodeModel::load()?)),
            Place::Local => Ok(Arc::new(super::local::LocalModel::load(&self.name)?)),
            Place::Api { url } => {
                let provider = self.provider();
                let variable = if provider == OPENAI_PROVIDER {
                    OPENAI_KEY_VARIABLE
                } else {
                    KEY_VARIABLE
                };
                let key = std::env::var(variable).ok().filter(|key| !key.is_empty());
                if key.is_none() && provider == OPENAI_PROVIDER {
                    return Err(format!("set {variable} to a key of OpenAI"));
                }
                let model = ApiModel::new(provider, url, &self.name, self.dimensions, key)?;
                Ok(Arc::new(model))
            }
        }
    }
}

/// Loads the model that made the vectors of a store, or the default one when it
/// has none.
///
/// # Errors
///
/// Why it cannot load.
pub fn load_for(made: Option<&EmbeddingModel>) -> Result<Arc<dyn Embed>, String> {
    let url = url_from_environment();
    let choice = made.map_or_else(
        || Ok(Choice::default()),
        |made| Choice::of_store(made, url.as_deref()),
    );
    choice?.load()
}

/// The address that [`URL_VARIABLE`] gives.
#[must_use]
pub fn url_from_environment() -> Option<String> {
    let url = std::env::var(URL_VARIABLE).ok()?;
    (!url.trim().is_empty()).then(|| url.trim().to_owned())
}

/// Whether `name` is an `owner/name` of the Hub. It becomes a part of a path
/// and of an address, so it holds only what the Hub allows.
fn is_hub_name(name: &str) -> bool {
    let is_part = |part: &str| {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        !part.is_empty() && !part.starts_with('.') && part.chars().all(allowed)
    };
    name.split_once('/')
        .is_some_and(|(owner, name)| is_part(owner) && is_part(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(provider: &str, name: &str, dim: u32) -> EmbeddingModel {
        EmbeddingModel {
            provider: provider.to_owned(),
            name: name.to_owned(),
            version: String::new(),
            dim,
            content_hash: "unknown".to_owned(),
        }
    }

    #[test]
    fn a_text_names_a_model_here_or_behind_an_api() {
        let here = Choice::read("owner/some.model-v2", None, None).expect("a Hub model");
        assert!(!here.is_api());
        assert!(here.names(&identity("huggingface", "owner/some.model-v2", 99)));

        let openai = Choice::read("openai:text-embedding-3-small", None, None).expect("OpenAI");
        assert!(openai.is_api());
        assert!(openai.names(&identity("openai", "text-embedding-3-small", 1536)));
        assert!(!openai.names(&identity("openai", "text-embedding-3-large", 1536)));

        let own = Choice::read("openai:nomic", Some("http://127.0.0.1:1/v1/"), Some(64));
        let own = own.expect("a server of our own");
        assert!(own.names(&identity("openai_compatible", "nomic", 64)));
        assert!(!own.names(&identity("openai_compatible", "nomic", 32)));
        assert!(!own.names(&identity("openai", "nomic", 64)));
    }

    #[test]
    fn a_text_that_names_no_model_is_refused() {
        for wrong in [
            "",
            "openai:",
            "openai:a b",
            "blink",
            "../etc",
            "a/../b",
            "a/b/c",
            "/a",
            "a/",
            "a/.b",
        ] {
            assert!(Choice::read(wrong, None, None).is_err(), "{wrong:?}");
        }
        assert!(
            Choice::read("a/b", None, Some(8)).is_err(),
            "a Hub model has one width"
        );
        assert!(Choice::read("openai:a", None, Some(0)).is_err());
        assert!(Choice::read("openai:a", Some("file:///etc/passwd"), None).is_err());
    }

    #[test]
    fn the_model_of_a_store_is_found_again() {
        let default = Choice::default();
        let blink = identity("huggingface", MODEL_NAME, 256);
        assert_eq!(Choice::of_store(&blink, None), Ok(default));

        let openai = identity("openai", "text-embedding-3-small", 512);
        let choice = Choice::of_store(&openai, Some("http://127.0.0.1:1")).expect("OpenAI");
        assert!(choice.names(&openai), "the address is for the other kind");

        let own = identity("openai_compatible", "nomic", 64);
        assert!(
            Choice::of_store(&own, None)
                .unwrap_err()
                .contains(URL_VARIABLE)
        );
        assert!(
            Choice::of_store(&own, Some("http://127.0.0.1:1"))
                .expect("it")
                .names(&own)
        );
        assert!(Choice::of_store(&identity("x", "y", 1), None).is_err());
    }
}
