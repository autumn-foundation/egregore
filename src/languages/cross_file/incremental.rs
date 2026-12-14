//! Incremental cross-file call resolution for history replay.
//!
//! A history replay resolves calls over the whole tree at every commit, yet
//! most commits change a handful of files. [`IncrementalCallResolver`] keeps
//! each file's call-resolution result ([`FileCallMaps`]) from the previous
//! commit together with the index entries that result read, and recomputes a
//! file only when its own facts changed or one of those entries did.
//!
//! # Exactness
//!
//! A file's [`FileCallMaps`] is a pure function of
//!
//! 1. the file's path and facts (after the aux-helper crate-root remap),
//! 2. the aux-helper remap itself (it also moves other files' definitions
//!    between crate roots), and
//! 3. the values of the [`DefinitionIndex`] entries its resolution looked up.
//!
//! Every keyed lookup [`DefinitionIndex`] makes during call resolution goes
//! through [`DefinitionIndex::note_read`], which records a [`ReadKey`]; the
//! remaining reads are pure functions of a path (`crate_root_id`) or of the
//! remap. A cached result is reused only when (1) and (2) are equal to the
//! cached ones and every recorded key's value digest is unchanged, so the
//! reused value is the value recomputation would produce. The merged maps are
//! then exactly the maps [`cross_file_call_records`] and
//! [`label_same_file_call_resolutions`] build (see [`FileCallMaps::merge`]).
//! `tests::incremental_matches_full_resolution_over_random_histories` checks
//! this against full resolution over random fact histories.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;

use super::{
    DefinitionIndex, FileCallMaps, FileFacts, GraphRecord, apply_crate_root_remap,
    apply_same_file_call_resolutions, call_records_from_maps, crate_root_id,
    reassign_aux_helper_crate_roots, resolve_file_calls,
};

/// One keyed [`DefinitionIndex`] lookup a call resolution made.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReadKey {
    /// `by_simple_name[name]`: the flat definition pool for a simple name.
    Pool(String),
    /// `block_locals_by_name[name]` (issue #422).
    BlockLocal(String),
    /// `crate_name_roots[name]` (issue #440).
    CrateName(String),
    /// `implemented[(crate_root, impl_type)]` (issue #414).
    Implemented(String, String),
    /// Every `implemented` entry of one crate root (the issue #267 dispatch
    /// implementor scan).
    ImplementedRoot(String),
    /// The impl-target index entries whose qualified name ends in this leaf
    /// (issues #267, #441).
    ImplLeaf(String),
}

/// BLAKE3 digest of one index entry's value.
type Digest = [u8; 32];

/// The digest of `key`'s value in `index`.
///
/// Values are written through `Debug`, which prints every field of the
/// (deterministically ordered) entries, so equal digests mean equal values.
fn read_digest(index: &DefinitionIndex<'_>, key: &ReadKey) -> Digest {
    let mut hasher = blake3::Hasher::new();
    // Writing into a hasher cannot fail.
    let _ = match key {
        ReadKey::Pool(name) => write!(hasher, "{:?}", index.by_simple_name.get(name.as_str())),
        ReadKey::BlockLocal(name) => write!(
            hasher,
            "{:?}",
            index.block_locals_by_name.get(name.as_str())
        ),
        ReadKey::CrateName(name) => write!(hasher, "{:?}", index.crate_name_roots.get(name)),
        ReadKey::Implemented(root, impl_type) => write!(
            hasher,
            "{:?}",
            index.implemented.get(&(root.clone(), impl_type.clone()))
        ),
        ReadKey::ImplementedRoot(root) => {
            let entries: Vec<_> = index
                .implemented
                .iter()
                .filter(|((entry_root, _), _)| entry_root == root)
                .collect();
            write!(hasher, "{entries:?}")
        }
        ReadKey::ImplLeaf(leaf) => {
            let entries: Vec<_> = index.impl_index.with_leaf(leaf).collect();
            write!(hasher, "{entries:?}")
        }
    };
    *hasher.finalize().as_bytes()
}

/// One file's cached resolution and what it depended on.
#[derive(Debug)]
struct FileState {
    /// The file's facts as given (before the aux-helper remap).
    facts: FileFacts,
    /// Every index entry the resolution read, with its value digest then.
    reads: Vec<(ReadKey, Digest)>,
    /// The resolution itself.
    maps: FileCallMaps,
}

/// Counters for one [`IncrementalCallResolver::resolve`] call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResolveStats {
    /// Files whose cached result was reused.
    pub reused: usize,
    /// Files resolved from scratch.
    pub resolved: usize,
}

/// Cross-file call resolution that carries per-file results from one tree to
/// the next (see the module docs).
///
/// Feed it consecutive trees with [`Self::resolve`]; its memory tracks one
/// tree's results.
#[derive(Debug, Default)]
pub struct IncrementalCallResolver {
    /// Per-file results of the previous tree, by path.
    files: BTreeMap<String, FileState>,
    /// The previous tree's aux-helper remap.
    remap: Option<BTreeMap<String, String>>,
    /// The previous tree's merged maps.
    merged: FileCallMaps,
    /// The previous tree's facts with the remap applied (what the CONSTRUCTS
    /// and route passes read).
    remapped: Option<BTreeMap<String, FileFacts>>,
}

impl IncrementalCallResolver {
    /// A resolver with nothing cached.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves the calls of the tree `facts_by_file`, reusing every cached
    /// file result whose inputs are unchanged.
    pub fn resolve(&mut self, facts_by_file: &BTreeMap<String, FileFacts>) -> ResolveStats {
        let remap = reassign_aux_helper_crate_roots(facts_by_file);
        if self.remap.as_ref() != Some(&remap) {
            // The remap moves definitions between crate roots repo-wide, which
            // no per-key digest captures: start over.
            self.files.clear();
        }
        let remapped = (!remap.is_empty()).then(|| apply_crate_root_remap(facts_by_file, &remap));
        let resolved_facts = remapped.as_ref().unwrap_or(facts_by_file);
        let mut index = DefinitionIndex::build(resolved_facts, remap.clone());
        index.reads = Some(RefCell::default());

        let mut digests: HashMap<ReadKey, Digest> = HashMap::new();
        let mut digest = |index: &DefinitionIndex<'_>, key: &ReadKey| -> Digest {
            *digests
                .entry(key.clone())
                .or_insert_with(|| read_digest(index, key))
        };

        let mut counts = ResolveStats::default();
        let mut files = BTreeMap::new();
        let mut merged = FileCallMaps::default();
        for (path, facts) in facts_by_file {
            let cached = self.files.remove(path).filter(|state| {
                state.facts == *facts
                    && state
                        .reads
                        .iter()
                        .all(|(key, then)| digest(&index, key) == *then)
            });
            let state = if let Some(reused) = cached {
                counts.reused += 1;
                reused
            } else {
                counts.resolved += 1;
                let caller_crate_root = remap
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| crate_root_id(path));
                if let Some(reads) = &index.reads {
                    reads.borrow_mut().clear();
                }
                let resolved = resolved_facts.get(path).unwrap_or(facts);
                let maps = resolve_file_calls(&index, path, resolved, &caller_crate_root);
                let keys = index
                    .reads
                    .as_ref()
                    .map(|reads| std::mem::take(&mut *reads.borrow_mut()))
                    .unwrap_or_default();
                let reads = keys
                    .into_iter()
                    .map(|key| {
                        let value = digest(&index, &key);
                        (key, value)
                    })
                    .collect();
                FileState {
                    facts: facts.clone(),
                    reads,
                    maps,
                }
            };
            merged.merge(&state.maps);
            files.insert(path.clone(), state);
        }
        drop(index);
        self.files = files;
        self.remap = Some(remap);
        self.merged = merged;
        self.remapped = remapped;
        counts
    }

    /// The cross-file CALLS (+ CONSTRUCTS and route) records of the tree last
    /// passed to [`Self::resolve`]: exactly [`super::cross_file_call_records`]
    /// over that tree.
    #[must_use]
    pub fn call_records(
        &self,
        repository_id: &str,
        facts_by_file: &BTreeMap<String, FileFacts>,
    ) -> Vec<GraphRecord> {
        let resolved_facts = self.remapped.as_ref().unwrap_or(facts_by_file);
        call_records_from_maps(repository_id, self.merged.clone(), resolved_facts)
    }

    /// Same-file resolution labeling (issue #134) for the tree last passed to
    /// [`Self::resolve`]: exactly [`super::label_same_file_call_resolutions`]
    /// over that tree.
    pub fn label_same_file(&self, records: &mut [GraphRecord]) {
        apply_same_file_call_resolutions(records, &self.merged.same_file);
    }

    /// The merged same-file resolutions of the last tree (for tests).
    #[cfg(test)]
    const fn same_file(
        &self,
    ) -> &BTreeMap<(String, String), (super::CallResolution, Vec<super::SourceSpan>)> {
        &self.merged.same_file
    }
}

#[cfg(test)]
mod tests;
