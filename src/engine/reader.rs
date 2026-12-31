//! Which `eg` read a file.
//!
//! A commit makes the extractor read the files that it changed, and not the
//! others. So after a new `eg` the store has files that an older one read. Each
//! file says which, and `eg query producer-drift` compares that with the `eg`
//! that runs.

use std::collections::BTreeMap;

use crate::incremental::CACHE_SCHEMA_VERSION;
use crate::ir::{Producer, ProducerKind};
use crate::languages::Language;

/// The name of `eg` itself in a stamp.
const EG: &str = "egregore";

/// What reads a file of a language in this `eg`: a name and a version in each
/// line. `None` is for a manifest.
pub fn stamp(language: Option<Language>) -> String {
    let format = CACHE_SCHEMA_VERSION.to_string();
    let mut parts = vec![
        (EG, env!("CARGO_PKG_VERSION")),
        // It changes when the same file gives other facts.
        ("cache_format_version", &format),
    ];
    if let Some(language) = language {
        parts.push(("tree_sitter", env!("TREE_SITTER_VERSION")));
        parts.push(language.tree_sitter_component());
    }
    let lines = parts
        .iter()
        .map(|(name, version)| format!("{name} {version}"));
    lines.collect::<Vec<_>>().join("\n")
}

/// What a stamp says, as a record has it. `at` is when the file was read.
pub fn producer(stamp: &str, at: String) -> Producer {
    let parts = stamp.lines().filter_map(|line| line.split_once(' '));
    let mut parts: BTreeMap<String, String> = parts
        .map(|(name, version)| (name.to_owned(), version.to_owned()))
        .collect();
    Producer {
        egregore_version: parts.remove(EG).unwrap_or_default(),
        egregore_git: None,
        producer_kind: ProducerKind::CodeGraphExtractor,
        producer_components: parts,
        producer_started_at: at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::CurrentProducerIdentity;

    #[test]
    fn a_stamp_says_what_this_eg_is() {
        let current = CurrentProducerIdentity::of_running_binary();
        for language in [None, Some(Language::Rust), Some(Language::Go)] {
            let read = producer(&stamp(language), String::new());
            assert_eq!(read.egregore_version, current.egregore_version);
            assert!(!read.producer_components.is_empty());
            for (name, version) in &read.producer_components {
                assert_eq!(current.producer_components.get(name), Some(version));
            }
        }
    }
}
