// ── Marker-inventory scope rejection (issue #196) ─────────────────────────────

use std::collections::BTreeSet;

use super::liveness::Liveness;
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{GraphRecord, NodeKind};

/// Why a marker-inventory lane rejected its scope selectors.
///
/// One vocabulary for the five lanes that share the "Empty vs not-found
/// honesty (issue #196)" contract documented in `docs/cli/debt-markers.md`,
/// `unwrap-expect.md`, `unsafe-sites.md`, `suppressions.md` and
/// `risk-markers.md`: `debt-markers`, `unwrap-expect`, `unsafe-sites`,
/// `suppressions` and `risk-markers`. Every variant carries a stable
/// machine-readable code so an out-of-store path, unknown commit, or malformed
/// prefix is a documented diagnostic and never a silent empty result.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum InventoryScopeError {
    /// The path prefix is empty after stripping trailing slashes.
    MalformedPrefix {
        /// The prefix as supplied by the caller.
        prefix: String,
    },
    /// The path prefix matches no file in the selected store slice.
    ScopeNotFound {
        /// The normalized prefix that matched nothing.
        prefix: String,
    },
    /// No record in the selected store slice carries this commit.
    UnknownCommit {
        /// The commit selector as supplied by the caller.
        commit: String,
    },
    /// The commit prefix matches more than one commit.
    AmbiguousCommit {
        /// The commit selector as supplied by the caller.
        commit: String,
        /// Number of distinct commits matching the prefix.
        count: usize,
    },
}

impl InventoryScopeError {
    /// Stable machine-readable diagnostic code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MalformedPrefix { .. } => "malformed_prefix",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::UnknownCommit { .. } => "unknown_commit",
            Self::AmbiguousCommit { .. } => "ambiguous_commit",
        }
    }
}

/// The scope a marker-inventory lane reads, resolved once from its selectors.
///
/// One implementation of the stage the four contained-marker lanes
/// (`debt-markers`, `unwrap-expect`, `unsafe-sites`, `suppressions`) run before
/// collecting rows, and that `risk-markers` runs up to its scope check:
///
/// 1. **Prefix validation** (mirrors the subsystem lane): trailing slashes are
///    stripped, and a prefix left empty is `malformed_prefix`.
/// 2. **Commit resolution** (mirrors `eg query symbol --at` prefix handling),
///    over the records the selected repository owns, so a prefix that collides
///    only across the repository boundary stays unambiguous within it.
/// 3. **The selected valid-time view**: a node pinned to the resolved commit,
///    or, without `--at`, a history-backed node or a live current-tree node
///    under latest-write-wins liveness (issues #421/#432, `super::liveness`).
///
/// [`Self::require_scope`] is the scope-existence check (issue #196) for lanes
/// whose markers are owned through `CONTAINS` edges. `risk-markers` keeps its
/// own check because the scanner wires no `CONTAINS` edge to a `Diagnostic`
/// node, so it attributes markers to a repository through their file.
#[derive(Debug)]
pub struct InventoryView<'v> {
    /// The normalized path prefix, when one was supplied.
    pub prefix: Option<&'v str>,
    /// The full commit SHA `--at` resolved to.
    pub at_commit: Option<String>,
    index: &'v RepositoryIndex,
    repo: Option<&'v str>,
    tombstoned: BTreeSet<&'v str>,
}

impl<'v> InventoryView<'v> {
    /// Validates the prefix, resolves `at`, and builds the liveness view.
    ///
    /// # Errors
    ///
    /// [`InventoryScopeError::MalformedPrefix`] for a prefix that is empty
    /// after stripping trailing slashes, [`InventoryScopeError::UnknownCommit`]
    /// or [`InventoryScopeError::AmbiguousCommit`] for a commit selector that
    /// matches no or several commits in the selected repository.
    pub fn resolve(
        records: &'v [GraphRecord],
        path_prefix: Option<&'v str>,
        at: Option<&str>,
        index: &'v RepositoryIndex,
        repo: Option<&'v str>,
    ) -> Result<Self, InventoryScopeError> {
        let prefix = match path_prefix {
            Some(raw) => {
                let normalized = raw.trim_end_matches('/');
                if normalized.is_empty() {
                    return Err(InventoryScopeError::MalformedPrefix {
                        prefix: raw.to_owned(),
                    });
                }
                Some(normalized)
            }
            None => None,
        };
        let mut view = Self {
            prefix,
            at_commit: None,
            index,
            repo,
            tombstoned: BTreeSet::new(),
        };

        if let Some(selector) = at {
            let matching: BTreeSet<&str> = records
                .iter()
                .filter(|r| view.owned_by_repo(r))
                .filter_map(|r| match r {
                    GraphRecord::Node {
                        temporal: Some(t), ..
                    }
                    | GraphRecord::Edge {
                        temporal: Some(t), ..
                    } if t.git_commit.starts_with(selector) => Some(t.git_commit.as_str()),
                    _ => None,
                })
                .collect();
            view.at_commit = match matching.len() {
                0 => {
                    return Err(InventoryScopeError::UnknownCommit {
                        commit: selector.to_owned(),
                    });
                }
                1 => matching.first().map(|c| (*c).to_owned()),
                count => {
                    return Err(InventoryScopeError::AmbiguousCommit {
                        commit: selector.to_owned(),
                        count,
                    });
                }
            };
        }

        // Latest-write-wins liveness (issues #421/#432): over an append-only
        // `--graph` a node re-ingested AFTER its own tombstone is live again,
        // matching the embedded `--data-dir` current-state read. The shared
        // gate reports a tombstone active only when it is the id's most recent
        // write and preserves the history/temporal exemption.
        let liveness = Liveness::new(records);
        view.tombstoned = records
            .iter()
            .filter_map(|r| match r {
                GraphRecord::Tombstone { deleted_id, .. } => Some(deleted_id.as_str()),
                _ => None,
            })
            .filter(|&id| liveness.deleted(id))
            .collect();
        Ok(view)
    }

    /// Whether the selected repository owns `record` (every record when no
    /// repository is selected): a node by its owner, an edge by either
    /// endpoint's owner, a tombstone never.
    #[must_use]
    pub fn owned_by_repo(&self, record: &GraphRecord) -> bool {
        let Some(repo_id) = self.repo else {
            return true;
        };
        match record {
            GraphRecord::Node { id, .. } => self.index.owner_of(id) == Some(repo_id),
            GraphRecord::Edge { source, target, .. } => {
                self.index.owner_of(source) == Some(repo_id)
                    || self.index.owner_of(target) == Some(repo_id)
            }
            GraphRecord::Tombstone { .. } => false,
        }
    }

    /// Whether `record` is a node in the selected valid-time view: pinned to
    /// the resolved commit under `--at`; otherwise history-backed, or a
    /// current-tree node whose id is not tombstoned.
    #[must_use]
    pub fn in_selected_view(&self, record: &GraphRecord) -> bool {
        let GraphRecord::Node { id, temporal, .. } = record else {
            return false;
        };
        match (&self.at_commit, temporal) {
            (Some(commit), Some(t)) => t.git_commit == *commit,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (None, None) => !self.is_tombstoned(id),
        }
    }

    /// Whether `id`'s latest write is an active tombstone.
    #[must_use]
    pub fn is_tombstoned(&self, id: &str) -> bool {
        self.tombstoned.contains(id)
    }

    /// The scope-existence check (issue #196): a prefix that matches no
    /// `File`, `Symbol` or `marker_kind` node the selected repository owns in
    /// the selected view is `scope_not_found`, never a silent empty result.
    ///
    /// # Errors
    ///
    /// [`InventoryScopeError::ScopeNotFound`] when the prefix matches nothing.
    pub fn require_scope(
        &self,
        records: &[GraphRecord],
        marker_kind: NodeKind,
    ) -> Result<(), InventoryScopeError> {
        let Some(prefix) = self.prefix else {
            return Ok(());
        };
        let scope_exists = records.iter().any(|r| {
            let GraphRecord::Node {
                kind,
                repo_relative_path: Some(path),
                ..
            } = r
            else {
                return false;
            };
            (matches!(kind, NodeKind::File | NodeKind::Symbol) || *kind == marker_kind)
                && self.owned_by_repo(r)
                && self.in_selected_view(r)
                && path_is_under_prefix(path.as_str(), prefix)
        });
        if scope_exists {
            Ok(())
        } else {
            Err(InventoryScopeError::ScopeNotFound {
                prefix: prefix.to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod characterization_tests {
    //! Characterization of the scope-resolution stage the five marker-inventory
    //! lanes share (issue #196): prefix validation, repository-scoped `--at`
    //! resolution, the selected valid-time view and the scope-existence check.
    //! Every scenario runs all five lanes over one fixture and pins the exact
    //! outcome, so the copies (or their shared core) cannot drift apart.
    //! `risk-markers` attributes its uncontained `Diagnostic` nodes through
    //! their file (a documented divergence), so its fixture wires no
    //! `CONTAINS` edge to the marker, exactly as a real scan does.
    use super::InventoryScopeError;
    use crate::ir::{
        EdgeLabel, GraphRecord, LintSuppressionFacts, LintSuppressionScope, NodeKind,
        SCHEMA_VERSION, SourceSpan, TemporalMetadata,
    };
    use crate::query::{
        RepositoryIndex, debt_markers, lint_suppressions, risk_markers, unsafe_sites,
        unwrap_expect_sites,
    };

    #[derive(Clone, Copy, Debug)]
    pub(super) enum Lane {
        Debt,
        Unwrap,
        Unsafe,
        Lint,
        Risk,
    }

    pub(super) const LANES: [Lane; 5] = [
        Lane::Debt,
        Lane::Unwrap,
        Lane::Unsafe,
        Lane::Lint,
        Lane::Risk,
    ];

    type Outcome = Result<(Vec<String>, Option<String>), InventoryScopeError>;

    fn span(start: usize) -> SourceSpan {
        SourceSpan {
            start_byte: start,
            end_byte: start + 10,
            start_line: 1,
            end_line: 1,
            start_column: None,
            end_column: None,
        }
    }

    fn temporal(commit: &str) -> TemporalMetadata {
        TemporalMetadata {
            git_commit: commit.to_owned(),
            git_parent_commits: Vec::new(),
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: Some("git_commit_committer_date".to_owned()),
        }
    }

    pub(super) fn with_commit(record: GraphRecord, commit: Option<&str>) -> GraphRecord {
        match commit {
            Some(sha) => record.with_temporal(temporal(sha)),
            None => record,
        }
    }

    pub(super) fn contains(source: &str, target: &str) -> GraphRecord {
        GraphRecord::edge(
            EdgeLabel::Contains,
            source.to_owned(),
            target.to_owned(),
            None,
            "contains".to_owned(),
        )
    }

    pub(super) fn repository(id: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some(id.to_owned()),
            "repository".to_owned(),
        )
    }

    /// A `File` node owned by `repo` through a `CONTAINS` edge.
    pub(super) fn file(repo: &str, id: &str, path: &str, commit: Option<&str>) -> Vec<GraphRecord> {
        let node = GraphRecord::node(
            id.to_owned(),
            NodeKind::File,
            Some(path.to_owned()),
            None,
            Some(path.to_owned()),
            "file".to_owned(),
        );
        vec![with_commit(node, commit), contains(repo, id)]
    }

    /// The lane's own marker kind at `path`, contained by `file_id` the way the
    /// scanner wires it (no edge for `risk-markers`' `Diagnostic`).
    pub(super) fn marker(
        lane: Lane,
        file_id: &str,
        id: &str,
        path: &str,
        start: usize,
        commit: Option<&str>,
    ) -> Vec<GraphRecord> {
        let node = |kind: NodeKind, name: &str| {
            GraphRecord::node(
                id.to_owned(),
                kind,
                Some(path.to_owned()),
                Some(span(start)),
                Some(name.to_owned()),
                "marker".to_owned(),
            )
        };
        let record = match lane {
            Lane::Debt => node(NodeKind::DebtMarker, "todo").with_note("later"),
            Lane::Unwrap => node(NodeKind::PanicRiskSite, "unwrap").with_call_context("production"),
            Lane::Unsafe => node(NodeKind::UnsafeSite, "unsafe_block"),
            Lane::Lint => node(NodeKind::LintSuppression, "item").with_lint_suppression(
                LintSuppressionFacts {
                    lints: vec!["dead_code".to_owned()],
                    scope: LintSuppressionScope::Item,
                    has_justification: false,
                    is_inner: false,
                },
            ),
            Lane::Risk => GraphRecord::syntax_node(
                id.to_owned(),
                NodeKind::Diagnostic,
                path.to_owned(),
                span(start),
                "todo!".to_owned(),
                "rust",
                "unsupported macro invocation todo!".to_owned(),
            ),
        };
        let mut out = vec![with_commit(record, commit)];
        if !matches!(lane, Lane::Risk) {
            out.push(contains(file_id, id));
        }
        out
    }

    pub(super) fn tomb(deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("tomb_{deleted_id}"),
            schema_version: SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: "removed".to_owned(),
            producer: None,
        }
    }

    /// Two repositories. `repo-a` holds `src/a.rs` (current, plus history at
    /// `aaaa1111`) and a tombstoned `src/gone.rs`; `repo-b` holds `src/b.rs`
    /// (current, plus history at `aaaa2222`). `aaaa` is therefore ambiguous
    /// store-wide but unique within either repository.
    fn fixture(lane: Lane) -> Vec<GraphRecord> {
        let mut records = vec![repository("repo-a"), repository("repo-b")];
        records.extend(file("repo-a", "file-a", "src/a.rs", None));
        records.extend(file("repo-a", "file-a@1", "src/a.rs", Some("aaaa1111")));
        records.extend(file("repo-a", "file-gone", "src/gone.rs", None));
        records.extend(file("repo-b", "file-b", "src/b.rs", None));
        records.extend(file("repo-b", "file-b@2", "src/b.rs", Some("aaaa2222")));
        records.extend(marker(lane, "file-a", "m-a-live", "src/a.rs", 10, None));
        records.extend(marker(lane, "file-a", "m-a-dead", "src/a.rs", 30, None));
        records.extend(marker(
            lane,
            "file-a@1",
            "m-a-hist",
            "src/a.rs",
            20,
            Some("aaaa1111"),
        ));
        records.extend(marker(lane, "file-gone", "m-gone", "src/gone.rs", 10, None));
        records.extend(marker(lane, "file-b", "m-b-live", "src/b.rs", 10, None));
        records.extend(marker(
            lane,
            "file-b@2",
            "m-b-hist",
            "src/b.rs",
            20,
            Some("aaaa2222"),
        ));
        records.push(tomb("m-a-dead"));
        records.push(tomb("m-gone"));
        records.push(tomb("file-gone"));
        records
    }

    fn ids(
        rows: impl Iterator<Item = String>,
        at: Option<String>,
    ) -> (Vec<String>, Option<String>) {
        (rows.collect(), at)
    }

    fn run(lane: Lane, prefix: Option<&str>, at: Option<&str>, repo: Option<&str>) -> Outcome {
        let records = fixture(lane);
        let index = RepositoryIndex::build(&records);
        let id = |r: &GraphRecord| r.id().to_owned();
        match lane {
            Lane::Debt => debt_markers(&records, prefix, at, &index, repo)
                .map(|i| ids(i.markers.iter().map(|m| id(m.record)), i.at_commit)),
            Lane::Unwrap => unwrap_expect_sites(&records, prefix, at, &index, repo)
                .map(|i| ids(i.sites.iter().map(|m| id(m.record)), i.at_commit)),
            Lane::Unsafe => unsafe_sites(&records, prefix, at, &index, repo)
                .map(|i| ids(i.sites.iter().map(|m| id(m.record)), i.at_commit)),
            Lane::Lint => lint_suppressions(&records, prefix, at, &index, repo)
                .map(|i| ids(i.suppressions.iter().map(|m| id(m.record)), i.at_commit)),
            Lane::Risk => risk_markers(&records, prefix, at, &index, repo)
                .map(|i| ids(i.markers.iter().map(|m| id(m.record)), i.at_commit)),
        }
    }

    fn rows(ids: &[&str], at: Option<&str>) -> (Vec<String>, Option<String>) {
        (
            ids.iter().map(|s| (*s).to_owned()).collect(),
            at.map(str::to_owned),
        )
    }

    fn assert_every_lane(
        prefix: Option<&str>,
        at: Option<&str>,
        repo: Option<&str>,
        want: &Outcome,
    ) {
        for lane in LANES {
            assert_eq!(
                &run(lane, prefix, at, repo),
                want,
                "{lane:?} prefix={prefix:?} at={at:?} repo={repo:?}"
            );
        }
    }

    #[test]
    fn current_view_keeps_live_and_history_rows_and_drops_tombstoned_ones() {
        assert_every_lane(
            None,
            None,
            None,
            &Ok(rows(
                &["m-a-live", "m-a-hist", "m-b-live", "m-b-hist"],
                None,
            )),
        );
    }

    #[test]
    fn a_trailing_slash_prefix_is_normalized_and_segment_aware() {
        assert_every_lane(
            Some("src/a.rs/"),
            None,
            None,
            &Ok(rows(&["m-a-live", "m-a-hist"], None)),
        );
        assert_every_lane(
            Some("src/a"),
            None,
            None,
            &Err(InventoryScopeError::ScopeNotFound {
                prefix: "src/a".to_owned(),
            }),
        );
        assert_every_lane(
            Some("//"),
            None,
            None,
            &Err(InventoryScopeError::MalformedPrefix {
                prefix: "//".to_owned(),
            }),
        );
    }

    #[test]
    fn a_commit_prefix_resolves_within_the_selected_repository_only() {
        assert_every_lane(
            None,
            Some("aaaa"),
            None,
            &Err(InventoryScopeError::AmbiguousCommit {
                commit: "aaaa".to_owned(),
                count: 2,
            }),
        );
        assert_every_lane(
            None,
            Some("aaaa"),
            Some("repo-a"),
            &Ok(rows(&["m-a-hist"], Some("aaaa1111"))),
        );
        assert_every_lane(
            None,
            Some("aaaa"),
            Some("repo-b"),
            &Ok(rows(&["m-b-hist"], Some("aaaa2222"))),
        );
        assert_every_lane(
            None,
            Some("aaaa2222"),
            Some("repo-a"),
            &Err(InventoryScopeError::UnknownCommit {
                commit: "aaaa2222".to_owned(),
            }),
        );
    }

    #[test]
    fn the_scope_check_reads_the_selected_view_and_repository() {
        // Only tombstoned records lie under `src/gone.rs`.
        assert_every_lane(
            Some("src/gone.rs"),
            None,
            None,
            &Err(InventoryScopeError::ScopeNotFound {
                prefix: "src/gone.rs".to_owned(),
            }),
        );
        // `src/b.rs` exists, but not in `repo-a`.
        assert_every_lane(
            Some("src/b.rs"),
            None,
            Some("repo-a"),
            &Err(InventoryScopeError::ScopeNotFound {
                prefix: "src/b.rs".to_owned(),
            }),
        );
        // `src/b.rs` exists at no commit of `repo-a`'s pinned view.
        assert_every_lane(
            Some("src/b.rs"),
            Some("aaaa1111"),
            None,
            &Err(InventoryScopeError::ScopeNotFound {
                prefix: "src/b.rs".to_owned(),
            }),
        );
        assert_every_lane(
            Some("src/b.rs"),
            None,
            Some("repo-b"),
            &Ok(rows(&["m-b-live", "m-b-hist"], None)),
        );
    }

    #[test]
    fn a_marker_alone_proves_its_path_is_in_scope() {
        // No `File` node at `src/only.rs`: the lane's own marker kind counts.
        for lane in LANES {
            let mut records = fixture(lane);
            records.extend(marker(lane, "file-a", "m-only", "src/only.rs", 10, None));
            let index = RepositoryIndex::build(&records);
            let got: Vec<&str> = match lane {
                Lane::Debt => debt_markers(&records, Some("src/only.rs"), None, &index, None)
                    .map(|i| i.markers.iter().map(|m| m.record.id()).collect()),
                Lane::Unwrap => {
                    unwrap_expect_sites(&records, Some("src/only.rs"), None, &index, None)
                        .map(|i| i.sites.iter().map(|m| m.record.id()).collect())
                }
                Lane::Unsafe => unsafe_sites(&records, Some("src/only.rs"), None, &index, None)
                    .map(|i| i.sites.iter().map(|m| m.record.id()).collect()),
                Lane::Lint => lint_suppressions(&records, Some("src/only.rs"), None, &index, None)
                    .map(|i| i.suppressions.iter().map(|m| m.record.id()).collect()),
                Lane::Risk => risk_markers(&records, Some("src/only.rs"), None, &index, None)
                    .map(|i| i.markers.iter().map(|m| m.record.id()).collect()),
            }
            .expect("a marker-only path is in scope");
            assert_eq!(got, vec!["m-only"], "{lane:?}");
        }
    }
}

#[cfg(test)]
mod row_tests;
