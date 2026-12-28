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

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write as _;

use super::{
    DefinitionIndex, FileCallMaps, FileFacts, GraphRecord, apply_crate_root_remap,
    apply_same_file_call_resolutions, call_records_from_maps, crate_root_id,
    cross_file_construct_records, cross_file_route_records, emit_call_edge_records,
    emit_unresolved_records, reassign_aux_helper_crate_roots, resolve_file_calls,
};

thread_local! {
    /// The calling thread's read log: every [`ReadKey`] a tracking
    /// [`DefinitionIndex`] looked up since the last [`take_read_log`].
    static READ_LOG: RefCell<BTreeSet<ReadKey>> = const { RefCell::new(BTreeSet::new()) };
}

/// Records `key` in the calling thread's read log.
pub(super) fn note_read(key: ReadKey) {
    READ_LOG.with(|log| {
        log.borrow_mut().insert(key);
    });
}

/// Takes (and clears) the calling thread's read log.
fn take_read_log() -> BTreeSet<ReadKey> {
    READ_LOG.with(|log| std::mem::take(&mut *log.borrow_mut()))
}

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
    /// `imports_by_name[name]` (issue #667).
    Import(String),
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
        ReadKey::Import(name) => write!(hasher, "{:?}", index.imports_by_name.get(name.as_str())),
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
    /// The caller IDs its map keys name (see [`IncrementalCallResolver::callers_disjoint`]).
    callers: BTreeSet<String>,
}

/// The caller IDs `maps`' caller-keyed entries name.
fn map_callers(maps: &FileCallMaps) -> BTreeSet<String> {
    maps.edges
        .keys()
        .map(|(caller, _)| caller)
        .chain(maps.same_file.keys().map(|(caller, _)| caller))
        .chain(maps.diagnostic_edges.keys().map(|(_, _, caller)| caller))
        .chain(
            maps.dispatch_diagnostic_edges
                .keys()
                .map(|(_, _, _, caller)| caller),
        )
        .cloned()
        .collect()
}

/// What [`IncrementalCallResolver::resolve_with`] merges across files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeScope {
    /// Every map: what [`IncrementalCallResolver::call_records`] emits from.
    All,
    /// Only the same-file labeling map; per-file records come from
    /// [`IncrementalCallResolver::file_call_records`].
    SameFileOnly,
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
    /// and route passes read), when the remap changed any.
    remapped: Option<BTreeMap<String, FileFacts>>,
    /// Paths resolved from scratch (not reused) by the last call.
    recomputed: BTreeSet<String>,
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
        self.resolve_with(facts_by_file, MergeScope::All)
    }

    /// [`Self::resolve`], merging only what `scope` names.
    pub fn resolve_with(
        &mut self,
        facts_by_file: &BTreeMap<String, FileFacts>,
        scope: MergeScope,
    ) -> ResolveStats {
        let remap = reassign_aux_helper_crate_roots(facts_by_file);
        if self.remap.as_ref() != Some(&remap) {
            // The remap moves definitions between crate roots repo-wide, which
            // no per-key digest captures: start over.
            self.files.clear();
        }
        let remapped = match apply_crate_root_remap(facts_by_file, &remap) {
            Cow::Owned(facts) => Some(facts),
            Cow::Borrowed(_) => None,
        };
        let resolved_facts = remapped.as_ref().unwrap_or(facts_by_file);
        let mut index = DefinitionIndex::build(resolved_facts, remap.clone());
        index.track_reads = true;
        let index = &index;

        // Each file is checked (and, when stale, resolved) on its own against
        // the shared read-only index; the read log and the digest cache are
        // per worker thread. Results come back in path order, so the merge
        // below is the same sequential fold whatever the thread count.
        let work: Vec<(&String, &FileFacts, Option<FileState>)> = facts_by_file
            .iter()
            .map(|(path, facts)| {
                let cached = self
                    .files
                    .remove(path)
                    .filter(|state| state.facts == *facts);
                (path, facts, cached)
            })
            .collect();
        let remap_ref = &remap;
        let outcomes = crate::parallel::parallel_map_with(
            work,
            HashMap::new,
            |digests, (path, facts, cached)| {
                let mut digest = |key: &ReadKey| -> Digest {
                    *digests
                        .entry(key.clone())
                        .or_insert_with(|| read_digest(index, key))
                };
                if let Some(state) = cached
                    && state.reads.iter().all(|(key, then)| digest(key) == *then)
                {
                    return (state, false);
                }
                let caller_crate_root = remap_ref
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| crate_root_id(path));
                drop(take_read_log());
                let resolved = resolved_facts.get(path).unwrap_or(facts);
                let maps = resolve_file_calls(index, path, resolved, &caller_crate_root);
                let reads = take_read_log()
                    .into_iter()
                    .map(|key| {
                        let value = digest(&key);
                        (key, value)
                    })
                    .collect();
                let state = FileState {
                    facts: facts.clone(),
                    reads,
                    callers: map_callers(&maps),
                    maps,
                };
                (state, true)
            },
        );

        let mut counts = ResolveStats::default();
        let mut files = BTreeMap::new();
        let mut merged = FileCallMaps::default();
        let mut recomputed = BTreeSet::new();
        for ((path, _), (state, resolved)) in facts_by_file.iter().zip(outcomes) {
            if resolved {
                counts.resolved += 1;
                recomputed.insert(path.clone());
            } else {
                counts.reused += 1;
            }
            match scope {
                MergeScope::All => merged.merge(&state.maps),
                MergeScope::SameFileOnly => merged.merge(&FileCallMaps {
                    same_file: state.maps.same_file.clone(),
                    ..FileCallMaps::default()
                }),
            }
            files.insert(path.clone(), state);
        }
        self.files = files;
        self.remap = Some(remap);
        self.merged = merged;
        self.remapped = remapped;
        self.recomputed = recomputed;
        counts
    }

    /// Paths the last resolve computed from scratch; every other path's
    /// result (and so its [`Self::file_call_records`]) equals the previous
    /// tree's.
    #[must_use]
    pub const fn recomputed(&self) -> &BTreeSet<String> {
        &self.recomputed
    }

    /// Whether no two files' results name the same caller ID.
    ///
    /// Every caller-keyed map entry is keyed by its caller (the other entries
    /// by their file), so when this holds no key occurs in two files and the
    /// merged maps are the disjoint union of the per-file maps: emitting each
    /// file's records alone ([`Self::file_call_records`]) gives exactly the
    /// merged records. Symbol IDs carry their path (ADR 0004), so a collision
    /// is not expected; a replay that relies on per-file emission checks this
    /// and falls back to merged emission when it fails.
    #[must_use]
    pub fn callers_disjoint(&self) -> bool {
        let mut seen: HashSet<&str> = HashSet::new();
        self.files
            .values()
            .flat_map(|state| state.callers.iter())
            .all(|caller| seen.insert(caller.as_str()))
    }

    /// The cross-file CALLS edges and unresolved-call markers of one file of
    /// the last tree, as [`super::cross_file_call_records`] emits them when no
    /// other file shares their keys (see [`Self::callers_disjoint`]).
    #[must_use]
    pub fn file_call_records(&self, repository_id: &str, path: &str) -> Vec<GraphRecord> {
        let Some(state) = self.files.get(path) else {
            return Vec::new();
        };
        let maps = state.maps.clone();
        let mut records = Vec::new();
        emit_call_edge_records(&mut records, maps.edges);
        emit_unresolved_records(
            repository_id,
            &mut records,
            &maps.diagnostics,
            &maps.dispatch_diagnostics,
            maps.diagnostic_edges,
            maps.dispatch_diagnostic_edges,
        );
        records
    }

    /// The CONSTRUCTS (issue #443) and route (issue #445) records of the last
    /// tree: the tail [`super::cross_file_call_records`] appends.
    #[must_use]
    pub fn construct_and_route_records(
        &self,
        repository_id: &str,
        facts_by_file: &BTreeMap<String, FileFacts>,
    ) -> Vec<GraphRecord> {
        let resolved_facts = self.remapped.as_ref().unwrap_or(facts_by_file);
        let mut records = cross_file_construct_records(repository_id, resolved_facts);
        records.extend(cross_file_route_records(repository_id, resolved_facts));
        records
    }

    /// The merged same-file resolutions of the last tree (issue #134).
    #[must_use]
    pub const fn same_file_resolutions(
        &self,
    ) -> &BTreeMap<(String, String), (super::CallResolution, Vec<super::SourceSpan>)> {
        &self.merged.same_file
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
pub(super) mod tests;
