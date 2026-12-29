//! Unit-cached history replay (ADR 0014).
//!
//! The full pipeline ([`super::replay_commit`] followed by redaction and
//! [`DeltaEncoder`]) rebuilds, stamps, redacts and fingerprints every record of
//! the tree at every commit, then writes the few percent that changed. This
//! replay keeps each *unit*'s final content (its records after every
//! per-commit pass, serialized without `temporal` and `producer`) from one
//! commit to the next, rebuilds only units whose inputs changed, and derives
//! the commit's delta from the rebuilt units. The written records are exactly
//! the full pipeline's (ADR 0014, invariant I1); `tests` replays fixture
//! histories both ways and compares the bytes.
//!
//! A unit's content is a pure function of its raw records and a context: the
//! same-file resolution of each of its unlabeled `CALLS` edges, and the crate
//! attribution and out-of-line test membership of every path its nodes carry.
//! Those are the only values the per-commit passes (same-file labeling, test
//! scope and roles, crate attribution) read for a record; redaction reads the
//! record alone. A unit is rebuilt when its raw stamp or its context digest
//! changes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::path::Path;

use crate::crate_attribution::CrateAttributionIndex;
use crate::error::Result;
use crate::history_delta::{DeltaEncoder, DeltaState, Fingerprint};
use crate::ir::{EdgeLabel, Graph, GraphRecord, HistoryDeltaPayload, NodeKind};
use crate::languages::cross_file::incremental::MergeScope;
use crate::redaction::{RedactionMemo, RedactionTally};

use super::{
    BlobExtraction, GitCommit, ReplayMemo, advance_source_memo, commit_crate_attribution_index,
    is_temporal_change_target, list_commit_tree, record_temporal, replay_commit,
    replay_commit_changes, replay_commit_deleted_paths, replay_commit_node,
    replay_non_utf8_diagnostic, replay_skip_diagnostic, replay_unparseable_diagnostic,
};

/// A replayed commit, already redacted and delta-encoded.
pub struct EncodedCommit {
    /// The records the commit writes (stamped with the commit).
    pub own: Vec<GraphRecord>,
    /// Records the commit produced that are not stamped with it; the writer
    /// redacts and writes them once with the run's residual records.
    pub foreign: Vec<GraphRecord>,
    /// Language tags seen in the records built for this commit.
    pub language_tags: BTreeSet<&'static str>,
}

/// One cached unit of replay output (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum UnitKey {
    /// A source path's extraction records.
    File(String),
    /// A source path's cross-file CALLS edges and unresolved-call markers.
    Calls(String),
    /// Repo-wide IMPLEMENTS records.
    Implements,
    /// Repo-wide macro-invocation records.
    Macros,
    /// Repo-wide CONSTRUCTS and route records.
    ConstructsRoutes,
    /// Repo-wide IMPORTS-target edges.
    ImportTargets,
    /// The commit's own records (Commit, Change, `ChangedIn`, parent edges,
    /// skip and redaction diagnostics), rebuilt at every commit.
    Commit,
}

/// What a unit was built from, apart from its context.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RawStamp {
    /// A file unit: the blob OID its extraction came from.
    Blob(String),
    /// Calls and repo-wide units: rebuilt whenever their producer recomputed.
    Derived,
}

/// The cached state of one unit.
#[derive(Debug)]
struct Unit {
    raw: RawStamp,
    /// Digest of the context values its passes read.
    context: Fingerprint,
    /// `(record ID, content line)` per record, sorted, so one ID's lines are
    /// a contiguous run ([`Unit::lines_for`]).
    lines: Vec<(String, String)>,
    /// Paths its nodes carry (the context's attribution/test inputs, and the
    /// known-path set the test and import passes read).
    paths: BTreeSet<String>,
    /// `(source, target)` of its raw `CALLS` edges with no resolution: the
    /// pairs same-file labeling looks up.
    unlabeled_calls: Vec<(String, String)>,
    /// Redaction evidence of its nodes.
    tally: RedactionTally,
}

/// The per-commit inputs every unit's passes share.
/// A unit's raw input: its stamp and its records before the per-commit passes.
type RawInput = (RawStamp, Vec<GraphRecord>);

struct CommitContext<'a> {
    same_file: &'a crate::languages::cross_file::SameFileCallResolutions,
    test_files: &'a BTreeSet<String>,
    attribution: &'a CrateAttributionIndex,
    raw_literals: bool,
}

impl CommitContext<'_> {
    /// Digest of the context values a unit with these inputs reads.
    fn digest(
        &self,
        paths: &BTreeSet<String>,
        unlabeled_calls: &[(String, String)],
    ) -> Fingerprint {
        let mut hasher = blake3::Hasher::new();
        // Writing into a hasher cannot fail.
        for path in paths {
            let _ = writeln!(
                hasher,
                "{path:?}\u{0}{:?}\u{0}{}",
                self.attribution.attribution_for(path),
                self.test_files.contains(path)
            );
        }
        for pair in unlabeled_calls {
            let _ = writeln!(
                hasher,
                "{pair:?}\u{0}{:?}",
                self.same_file.get(&pair.0, &pair.1)
            );
        }
        *hasher.finalize().as_bytes()
    }

    /// Runs the per-commit passes over a unit's raw records and caches the
    /// result.
    fn build(
        &self,
        raw: RawStamp,
        mut records: Vec<GraphRecord>,
        language_tags: &mut BTreeSet<&'static str>,
    ) -> Unit {
        let paths = node_paths(&records);
        let unlabeled_calls = unlabeled_calls(&records);
        crate::languages::cross_file::apply_same_file_call_resolutions(
            &mut records,
            self.same_file,
        );
        crate::languages::cross_file::apply_test_scope_for(&mut records, self.test_files);
        crate::languages::cross_file::apply_test_roles_for(&mut records, self.test_files);
        crate::crate_attribution::apply_crate_attribution(&mut records, self.attribution);
        let tally = if self.raw_literals {
            RedactionTally::default()
        } else {
            crate::redaction::redact_code_graph_nodes(&mut records)
        };
        crate::collect_language_tags(&records, language_tags);
        let mut lines: Vec<(String, String)> = records
            .iter()
            .map(|record| (record.id().to_owned(), content_line(record)))
            .collect();
        lines.sort_unstable();
        Unit {
            raw,
            context: self.digest(&paths, &unlabeled_calls),
            lines,
            paths,
            unlabeled_calls,
            tally,
        }
    }
}

impl Unit {
    /// The content lines of the records with ID `id`.
    fn lines_for<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a str> + 'a {
        let start = self
            .lines
            .partition_point(|(line_id, _)| line_id.as_str() < id);
        let id = id.to_owned();
        self.lines[start..]
            .iter()
            .take_while(move |(line_id, _)| *line_id == id)
            .map(|(_, line)| line.as_str())
    }
}

/// A record's content: its JSON without `temporal` and `producer`, exactly
/// the line [`crate::history_delta`] fingerprints.
fn content_line(record: &GraphRecord) -> String {
    let mut stripped = record.clone();
    if let GraphRecord::Node {
        temporal, producer, ..
    }
    | GraphRecord::Edge {
        temporal, producer, ..
    } = &mut stripped
    {
        *temporal = None;
        *producer = None;
    }
    // Serializing a `GraphRecord` cannot fail (see `history_delta`).
    serde_json::to_string(&stripped).unwrap_or_default()
}

/// Every path a node of `records` carries.
fn node_paths(records: &[GraphRecord]) -> BTreeSet<String> {
    records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                repo_relative_path: Some(path),
                ..
            } => Some(path.clone()),
            _ => None,
        })
        .collect()
}

/// `(source, target)` of every `CALLS` edge with no resolution yet.
fn unlabeled_calls(records: &[GraphRecord]) -> Vec<(String, String)> {
    records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Edge {
                label: EdgeLabel::Calls,
                source,
                target,
                resolution: None,
                ..
            } => Some((source.clone(), target.clone())),
            _ => None,
        })
        .collect()
}

/// The group fingerprint of ADR 0009 over content lines.
fn lines_fingerprint(lines: &mut [&str]) -> Fingerprint {
    lines.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for line in lines.iter() {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    *hasher.finalize().as_bytes()
}

/// The fallback once unit caching cannot be exact (see
/// [`NativeReplay::replay_commit`]): the full pipeline, resumed from the
/// unit replay's fingerprint state.
struct Fallback {
    encoder: DeltaEncoder,
    redaction: RedactionMemo,
}

/// Unit-cached replay state carried from commit to commit.
pub struct NativeReplay {
    repository_id: String,
    raw_literals: bool,
    units: HashMap<UnitKey, Unit>,
    /// Record ID → the units holding lines with that ID.
    id_units: HashMap<String, BTreeSet<UnitKey>>,
    /// Record ID → group fingerprint at the previous commit (the
    /// [`DeltaEncoder`] state).
    fingerprints: DeltaState,
    previous_sha: Option<String>,
    fallback: Option<Fallback>,
}

impl NativeReplay {
    pub(crate) fn new(repository_id: &str, raw_literals: bool) -> Self {
        Self {
            repository_id: repository_id.to_owned(),
            raw_literals,
            units: HashMap::new(),
            id_units: HashMap::new(),
            fingerprints: DeltaState::new(),
            previous_sha: None,
            fallback: None,
        }
    }

    /// Replays one commit and returns its encoded records.
    ///
    /// # Errors
    ///
    /// Returns an error when a Git command fails or a reachable blob cannot be
    /// read (see [`super::replay_commit`]).
    pub(crate) fn replay_commit(
        &mut self,
        repo_root: &Path,
        commit: &GitCommit,
        replayed_shas: Option<&BTreeSet<String>>,
        memo: &mut ReplayMemo,
    ) -> Result<EncodedCommit> {
        if self.fallback.is_none() {
            if let Some(encoded) = self.replay_cached(repo_root, commit, replayed_shas, memo)? {
                return Ok(encoded);
            }
            // Unit caching cannot be exact for this tree: hand the fingerprint
            // state to the full pipeline for the rest of the replay. The memo
            // already advanced to this commit's tree; `replay_commit` below
            // advances it again, which is a no-op for an unchanged tree.
            let encoder = self
                .previous_sha
                .take()
                .map_or_else(DeltaEncoder::new, |sha| {
                    DeltaEncoder::resume(sha, std::mem::take(&mut self.fingerprints))
                });
            self.units.clear();
            self.id_units.clear();
            self.fallback = Some(Fallback {
                encoder,
                redaction: RedactionMemo::default(),
            });
        }
        self.replay_full(repo_root, commit, replayed_shas, memo)
    }

    /// The full pipeline for one commit (the fallback path).
    fn replay_full(
        &mut self,
        repo_root: &Path,
        commit: &GitCommit,
        replayed_shas: Option<&BTreeSet<String>>,
        memo: &mut ReplayMemo,
    ) -> Result<EncodedCommit> {
        let mut graph = Graph::new();
        replay_commit(
            repo_root,
            &self.repository_id,
            commit,
            replayed_shas,
            memo,
            &mut graph,
        )?;
        let temporal = commit.temporal();
        let mut language_tags = BTreeSet::new();
        crate::collect_language_tags(graph.records(), &mut language_tags);
        let mut own = graph.into_records();
        let foreign: Vec<GraphRecord> = own
            .extract_if(.., |record| record_temporal(record) != Some(&temporal))
            .collect();
        let Some(fallback) = self.fallback.as_mut() else {
            unreachable!("replay_full runs only once the fallback is set");
        };
        crate::redaction::redact_code_graph_memoized(
            &mut own,
            self.raw_literals,
            &self.repository_id,
            &mut fallback.redaction,
        );
        let own = fallback.encoder.encode_commit(&temporal.git_commit, own);
        Ok(EncodedCommit {
            own,
            foreign,
            language_tags,
        })
    }

    /// The unit-cached replay of one commit, or `None` when it cannot be
    /// exact for this tree (two files' call results share a caller ID, so
    /// per-file emission would differ from merged emission — ADR 0014, I4).
    #[allow(clippy::too_many_lines)]
    fn replay_cached(
        &mut self,
        repo_root: &Path,
        commit: &GitCommit,
        replayed_shas: Option<&BTreeSet<String>>,
        memo: &mut ReplayMemo,
    ) -> Result<Option<EncodedCommit>> {
        let repository_id = self.repository_id.clone();
        let temporal = commit.temporal();

        // The commit's own records, built exactly as the full pipeline builds
        // them, in a graph of their own.
        let mut commit_graph = Graph::new();
        let commit_id =
            replay_commit_node(&repository_id, commit, replayed_shas, &mut commit_graph);
        let attribution_start = commit_graph.records().len();
        let (change_ids_by_path, deleted_paths) = replay_commit_changes(
            repo_root,
            &repository_id,
            commit,
            &commit_id,
            &mut commit_graph,
        )?;
        let commit_tree = list_commit_tree(repo_root, &commit.sha)?;
        let attribution = commit_crate_attribution_index(
            repo_root,
            &commit.sha,
            &commit_tree.manifests,
            &mut memo.manifests,
        );
        let records_start = commit_graph.records().len();
        let sources_unchanged =
            advance_source_memo(repo_root, &repository_id, commit, &commit_tree, memo)?;

        // The tree's non-empty cross-file facts by path, kept current by
        // `advance_source_memo`.
        let facts_by_file = &memo.facts;
        // Paths of the slice's skip diagnostics (part of the known paths).
        let mut skip_paths: BTreeSet<String> = BTreeSet::new();
        for (path, _) in &commit_tree.sources {
            let Some((_, extraction)) = memo.sources.get(path) else {
                continue;
            };
            let records = match extraction {
                BlobExtraction::Extracted(records) => records,
                BlobExtraction::NonUtf8 => {
                    replay_non_utf8_diagnostic(&repository_id, commit, path, &mut commit_graph);
                    skip_paths.insert(path.clone());
                    continue;
                }
                BlobExtraction::Unparseable => {
                    replay_unparseable_diagnostic(&repository_id, commit, path, &mut commit_graph);
                    skip_paths.insert(path.clone());
                    continue;
                }
                BlobExtraction::SyntaxTooDeep => {
                    replay_skip_diagnostic(
                        &repository_id,
                        commit,
                        path,
                        &mut commit_graph,
                        "syntax_too_deep",
                        crate::SYNTAX_TOO_DEEP_SUMMARY,
                    );
                    skip_paths.insert(path.clone());
                    continue;
                }
                BlobExtraction::NameTooLong => {
                    replay_skip_diagnostic(
                        &repository_id,
                        commit,
                        path,
                        &mut commit_graph,
                        "name_too_long",
                        crate::NAME_TOO_LONG_SUMMARY,
                    );
                    skip_paths.insert(path.clone());
                    continue;
                }
            };
            if let Some(change_id) = change_ids_by_path.get(path) {
                for record in records
                    .iter()
                    .filter(|record| is_temporal_change_target(record))
                {
                    let source_id = record.id().to_owned();
                    commit_graph.push(
                        GraphRecord::edge(
                            EdgeLabel::ChangedIn,
                            source_id.clone(),
                            commit_id.clone(),
                            Some("1.0".to_owned()),
                            format!("{path} changed in commit {}", commit.short_sha()),
                        )
                        .with_temporal(temporal.clone()),
                    );
                    commit_graph.push(
                        GraphRecord::edge(
                            EdgeLabel::ChangedIn,
                            source_id,
                            change_id.clone(),
                            Some("1.0".to_owned()),
                            format!("{path} changed in change {}", commit.short_sha()),
                        )
                        .with_temporal(temporal.clone()),
                    );
                }
            }
        }

        // Cross-file call resolution, per file.
        let first_commit = self.units.is_empty();
        let recomputed_calls: BTreeSet<String> = if sources_unchanged && !first_commit {
            BTreeSet::new()
        } else {
            memo.calls
                .resolve_with(facts_by_file, MergeScope::SameFileOnly);
            memo.calls.recomputed().clone()
        };
        if !memo.calls.callers_disjoint() {
            return Ok(None);
        }
        let derived_dirty = !sources_unchanged || first_commit;

        // Raw records of every unit that must be rebuilt for raw reasons.
        let mut raw_dirty: BTreeMap<UnitKey, RawInput> = BTreeMap::new();
        let mut present: BTreeSet<UnitKey> = BTreeSet::new();
        for (path, oid) in &commit_tree.sources {
            let Some((_, BlobExtraction::Extracted(records))) = memo.sources.get(path) else {
                continue;
            };
            let key = UnitKey::File(path.clone());
            let stamp = RawStamp::Blob(oid.clone());
            if self.units.get(&key).is_none_or(|unit| unit.raw != stamp) {
                raw_dirty.insert(key.clone(), (stamp, records.clone()));
            }
            present.insert(key);
        }
        // The whole-tree derived passes are independent of each other and of
        // the per-file call records, so they run side by side.
        let calls = &memo.calls;
        let facts = facts_by_file;
        let repository = repository_id.as_str();
        let (call_units, derived) = std::thread::scope(|scope| {
            let derived = derived_dirty.then(|| {
                (
                    scope.spawn(|| {
                        crate::languages::cross_file::cross_file_implements_records(
                            repository, facts,
                        )
                    }),
                    scope.spawn(|| {
                        crate::languages::cross_file::cross_file_macro_records(repository, facts)
                    }),
                    scope.spawn(|| calls.construct_and_route_records(repository, facts)),
                )
            });
            let call_units: Vec<(String, Vec<GraphRecord>)> = facts
                .keys()
                .filter(|path| {
                    recomputed_calls.contains(*path)
                        || !self.units.contains_key(&UnitKey::Calls((*path).clone()))
                })
                .map(|path| (path.clone(), calls.file_call_records(repository, path)))
                .collect();
            let join = |handle: std::thread::ScopedJoinHandle<'_, Vec<GraphRecord>>| {
                handle
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            };
            let derived = derived
                .map(|(implements, macros, routes)| (join(implements), join(macros), join(routes)));
            (call_units, derived)
        });
        for (path, records) in call_units {
            raw_dirty.insert(UnitKey::Calls(path), (RawStamp::Derived, records));
        }
        for path in facts_by_file.keys() {
            present.insert(UnitKey::Calls(path.clone()));
        }
        if let Some((implements, macros, routes)) = derived {
            raw_dirty.insert(UnitKey::Implements, (RawStamp::Derived, implements));
            raw_dirty.insert(UnitKey::Macros, (RawStamp::Derived, macros));
            raw_dirty.insert(UnitKey::ConstructsRoutes, (RawStamp::Derived, routes));
        }
        present.insert(UnitKey::Implements);
        present.insert(UnitKey::Macros);
        present.insert(UnitKey::ConstructsRoutes);

        // The slice's known paths before the IMPORTS-target pass: the facts'
        // paths and every node path of the source, skip-diagnostic and
        // cross-file records.
        let mut known_paths: BTreeSet<String> = facts_by_file.keys().cloned().collect();
        known_paths.extend(skip_paths.iter().cloned());
        for key in &present {
            if let Some((_, records)) = raw_dirty.get(key) {
                known_paths.extend(node_paths(records));
            } else if let Some(unit) = self.units.get(key) {
                known_paths.extend(unit.paths.iter().cloned());
            }
        }
        // IMPORTS-target edges (issue #444) read the slice's Module and Import
        // nodes (in slice order: files in tree order) and its known paths.
        let mut skeleton: Vec<GraphRecord> = Vec::new();
        for (path, _) in &commit_tree.sources {
            if let Some((_, BlobExtraction::Extracted(records))) = memo.sources.get(path) {
                skeleton.extend(
                    records
                        .iter()
                        .filter(|record| {
                            matches!(
                                record,
                                GraphRecord::Node {
                                    kind: NodeKind::Module | NodeKind::Import,
                                    ..
                                }
                            )
                        })
                        .cloned(),
                );
            }
        }
        for path in &known_paths {
            skeleton.push(GraphRecord::node(
                String::new(),
                NodeKind::File,
                Some(path.clone()),
                None,
                None,
                String::new(),
            ));
        }
        let test_files =
            crate::languages::cross_file::out_of_line_test_files(facts_by_file, &known_paths);
        raw_dirty.insert(
            UnitKey::ImportTargets,
            (
                RawStamp::Derived,
                crate::languages::cross_file::cross_file_import_target_edges_for(
                    &repository_id,
                    &skeleton,
                    facts_by_file,
                    &attribution,
                    &test_files,
                ),
            ),
        );
        present.insert(UnitKey::ImportTargets);
        drop(skeleton);
        let context = CommitContext {
            same_file: memo.calls.same_file_resolutions(),
            test_files: &test_files,
            attribution: &attribution,
            raw_literals: self.raw_literals,
        };

        // Rebuild every unit whose raw input or context changed. Units are
        // independent of each other, so they are rebuilt in parallel; the
        // results come back in key order.
        let work: Vec<(UnitKey, Option<RawInput>)> = present
            .iter()
            .map(|key| (key.clone(), raw_dirty.remove(key)))
            .collect();
        let units = &self.units;
        let sources = &memo.sources;
        let calls = &memo.calls;
        let facts = facts_by_file;
        let context_ref = &context;
        let repository = repository_id.as_str();
        let outcomes = crate::parallel::parallel_map_with(
            work,
            || (),
            |(), (key, raw)| -> Option<(UnitKey, Unit, BTreeSet<&'static str>)> {
                let mut tags = BTreeSet::new();
                let unit = if let Some((stamp, records)) = raw {
                    context_ref.build(stamp, records, &mut tags)
                } else {
                    let unit = units.get(&key)?;
                    if context_ref.digest(&unit.paths, &unit.unlabeled_calls) == unit.context {
                        return None;
                    }
                    let records = match &key {
                        UnitKey::File(path) => match sources.get(path) {
                            Some((_, BlobExtraction::Extracted(records))) => records.clone(),
                            _ => Vec::new(),
                        },
                        UnitKey::Calls(path) => calls.file_call_records(repository, path),
                        // Derived units are rebuilt above whenever their
                        // inputs changed; a context change alone re-runs the
                        // passes over their raw form: recompute it.
                        UnitKey::Implements => {
                            crate::languages::cross_file::cross_file_implements_records(
                                repository, facts,
                            )
                        }
                        UnitKey::Macros => crate::languages::cross_file::cross_file_macro_records(
                            repository, facts,
                        ),
                        UnitKey::ConstructsRoutes => {
                            calls.construct_and_route_records(repository, facts)
                        }
                        UnitKey::ImportTargets | UnitKey::Commit => Vec::new(),
                    };
                    context_ref.build(unit.raw.clone(), records, &mut tags)
                };
                Some((key, unit, tags))
            },
        );
        let mut language_tags = BTreeSet::new();
        let mut dirty_ids: BTreeSet<String> = BTreeSet::new();
        let mut rebuilt: Vec<(UnitKey, Unit)> = Vec::new();
        for (key, unit, tags) in outcomes.into_iter().flatten() {
            language_tags.extend(tags);
            rebuilt.push((key, unit));
        }
        let removed: Vec<UnitKey> = self
            .units
            .keys()
            .filter(|key| !present.contains(*key))
            .cloned()
            .collect();

        // The commit unit: the same passes over the same slice boundaries as
        // the full pipeline, then the deletion re-attribution.
        {
            let records = commit_graph.records_mut();
            crate::languages::cross_file::apply_same_file_call_resolutions(
                &mut records[records_start..],
                context.same_file,
            );
            crate::languages::cross_file::apply_test_scope_for(
                &mut records[records_start..],
                &test_files,
            );
            crate::languages::cross_file::apply_test_roles_for(
                &mut records[records_start..],
                &test_files,
            );
            crate::crate_attribution::apply_crate_attribution(
                &mut records[attribution_start..],
                &attribution,
            );
        }
        replay_commit_deleted_paths(
            repo_root,
            commit,
            &deleted_paths,
            attribution_start,
            records_start,
            &mut memo.manifests,
            &mut commit_graph,
        )?;
        crate::collect_language_tags(commit_graph.records(), &mut language_tags);
        let mut commit_own = commit_graph.into_records();
        let foreign: Vec<GraphRecord> = commit_own
            .extract_if(.., |record| record_temporal(record) != Some(&temporal))
            .collect();
        let commit_tally = if self.raw_literals {
            RedactionTally::default()
        } else {
            crate::redaction::redact_code_graph_nodes(&mut commit_own)
        };

        // Install the rebuilt units and note every ID they touched.
        for key in removed {
            if let Some(old) = self.units.remove(&key) {
                self.forget_unit(&key, &old, &mut dirty_ids);
            }
        }
        for (key, unit) in rebuilt {
            match self.units.remove(&key) {
                Some(old) => self.replace_unit(&key, &old, &unit, &mut dirty_ids),
                None => {
                    for (id, _) in &unit.lines {
                        dirty_ids.insert(id.clone());
                        self.id_units
                            .entry(id.clone())
                            .or_default()
                            .insert(key.clone());
                    }
                }
            }
            self.units.insert(key, unit);
        }

        // The redaction evidence of the whole commit, as one diagnostic.
        let mut tally = commit_tally;
        for unit in self.units.values() {
            tally.add(&unit.tally);
        }
        if !self.raw_literals && !tally.counts.is_empty() {
            commit_own.push(crate::redaction::redaction_evidence_diagnostic(
                &repository_id,
                Some(temporal.clone()),
                &tally,
                (&None, &None),
                None,
            ));
        }
        // The commit unit is rebuilt every commit: its record IDs name the
        // commit, so the previous commit's are retired here.
        let mut commit_lines: Vec<(String, String)> = commit_own
            .iter()
            .map(|record| (record.id().to_owned(), content_line(record)))
            .collect();
        commit_lines.sort_unstable();
        let commit_unit = Unit {
            raw: RawStamp::Derived,
            context: [0; 32],
            lines: commit_lines,
            paths: BTreeSet::new(),
            unlabeled_calls: Vec::new(),
            tally: RedactionTally::default(),
        };
        if let Some(old) = self.units.remove(&UnitKey::Commit) {
            self.forget_unit(&UnitKey::Commit, &old, &mut dirty_ids);
        }
        for (id, _) in &commit_unit.lines {
            dirty_ids.insert(id.clone());
            self.id_units
                .entry(id.clone())
                .or_default()
                .insert(UnitKey::Commit);
        }
        self.units.insert(UnitKey::Commit, commit_unit);

        // The delta: every dirty ID's group, fingerprinted over all its lines.
        let base_commit = self.previous_sha.replace(commit.sha.clone());
        let mut retired: Vec<String> = Vec::new();
        let mut own: Vec<GraphRecord> = Vec::new();
        for id in dirty_ids {
            let mut lines: Vec<&str> = Vec::new();
            if let Some(keys) = self.id_units.get(&id) {
                for key in keys {
                    if let Some(unit) = self.units.get(key) {
                        lines.extend(unit.lines_for(&id));
                    }
                }
            }
            if lines.is_empty() {
                self.id_units.remove(&id);
                if self.fingerprints.remove(&id).is_some() {
                    retired.push(id);
                }
                continue;
            }
            let fingerprint = lines_fingerprint(&mut lines);
            if self.fingerprints.get(&id) == Some(&fingerprint) {
                continue;
            }
            for line in &lines {
                let mut record: GraphRecord = serde_json::from_str(line)?;
                record.set_temporal(temporal.clone());
                own.push(record);
            }
            self.fingerprints.insert(id, fingerprint);
        }
        retired.sort_unstable();
        let payload = HistoryDeltaPayload {
            base_commit,
            retired,
        };
        for record in &mut own {
            if let GraphRecord::Node {
                kind: NodeKind::Commit,
                history_delta,
                temporal: Some(stamp),
                ..
            } = record
                && stamp.git_commit == commit.sha
            {
                *history_delta = Some(Box::new(payload.clone()));
            }
        }
        Ok(Some(EncodedCommit {
            own,
            foreign,
            language_tags,
        }))
    }

    /// Moves the ID index from `old`'s lines to `new`'s, noting as dirty only
    /// the IDs whose lines in this unit changed: an ID with the same lines in
    /// both keeps its group, so its fingerprint cannot change through this
    /// unit. Both line lists are sorted, so one merge walk finds them.
    fn replace_unit(
        &mut self,
        key: &UnitKey,
        old: &Unit,
        new: &Unit,
        dirty_ids: &mut BTreeSet<String>,
    ) {
        let (mut i, mut j) = (0, 0);
        while i < old.lines.len() || j < new.lines.len() {
            let id = match (old.lines.get(i), new.lines.get(j)) {
                (Some((old_id, _)), Some((new_id, _))) => old_id.min(new_id).clone(),
                (Some((old_id, _)), None) => old_id.clone(),
                (None, Some((new_id, _))) => new_id.clone(),
                (None, None) => break,
            };
            let old_end = i + old.lines[i..]
                .iter()
                .take_while(|(line_id, _)| *line_id == id)
                .count();
            let new_end = j + new.lines[j..]
                .iter()
                .take_while(|(line_id, _)| *line_id == id)
                .count();
            if old.lines[i..old_end] != new.lines[j..new_end] {
                dirty_ids.insert(id.clone());
                if new_end == j {
                    if let Some(keys) = self.id_units.get_mut(&id) {
                        keys.remove(key);
                    }
                } else {
                    self.id_units.entry(id).or_default().insert(key.clone());
                }
            }
            i = old_end;
            j = new_end;
        }
    }

    /// Drops `old`'s lines from the ID index, noting their IDs as dirty.
    fn forget_unit(&mut self, key: &UnitKey, old: &Unit, dirty_ids: &mut BTreeSet<String>) {
        for (id, _) in &old.lines {
            dirty_ids.insert(id.clone());
            if let Some(keys) = self.id_units.get_mut(id) {
                keys.remove(key);
            }
        }
    }
}
