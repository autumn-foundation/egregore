//! Where the Hugging Face cache keeps the model files.

use std::path::PathBuf;

/// The Hugging Face cache root, mirroring `hf-hub` 1.x's resolution order.
///
/// `$HF_HUB_CACHE`, then `$HUGGINGFACE_HUB_CACHE`, then `$HF_HOME/hub`, then
/// `$XDG_CACHE_HOME/huggingface/hub`, otherwise `~/.cache/huggingface/hub`.
///
/// The lookup MUST agree with the loader's own resolution, or it misses a model
/// that the loader finds.
#[must_use]
pub fn hf_hub_cache_dir() -> PathBuf {
    for var in ["HF_HUB_CACHE", "HUGGINGFACE_HUB_CACHE"] {
        if let Ok(cache) = std::env::var(var) {
            return PathBuf::from(cache);
        }
    }
    if let Ok(home) = std::env::var("HF_HOME") {
        return PathBuf::from(home).join("hub");
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(xdg).join("huggingface").join("hub");
    }
    let mut path = dirs_home_fallback();
    path.push(".cache");
    path.push("huggingface");
    path.push("hub");
    path
}

/// Whether `revision` is a full Git commit hash (40 hex characters) — the only
/// revision shape `hf-hub` resolves from a cached snapshot WITHOUT a network
/// request.
fn is_commit_revision(revision: &str) -> bool {
    revision.len() == 40 && revision.chars().all(|c| c.is_ascii_hexdigit())
}

/// The cached commit revision a model id should load at, when the model is
/// fully present in the local Hugging Face cache.
///
/// `hf-hub` 1.x goes to the network first for a symbolic revision such as
/// `main`, and falls back to the cache only on a transient failure. A Hub that
/// answers 401 or 404 is fatal, and even a good answer is a network round trip
/// at query time. A full commit hash whose snapshot exists comes straight from
/// the cache. So every load passes this revision: a cached model loads with no
/// network traffic, and an uncached one (`None`) keeps the ordinary behavior
/// of the loader.
#[must_use]
pub fn cached_hub_revision(model_id: &str) -> Option<String> {
    let (owner, name) = model_id.split_once('/')?;
    let repo_dir = hf_hub_cache_dir().join(format!("models--{owner}--{name}"));
    let revision = std::fs::read_to_string(repo_dir.join("refs").join("main")).ok()?;
    let revision = revision.trim();
    (is_commit_revision(revision) && repo_dir.join("snapshots").join(revision).is_dir())
        .then(|| revision.to_owned())
}

fn dirs_home_fallback() -> PathBuf {
    std::env::var("HOME").map_or_else(|_| PathBuf::from("/root"), PathBuf::from)
}
