//! Which repository an extractor `Diagnostic` marker belongs to (issue #783).
//!
//! A macro, unresolved-call or unresolved-dispatch marker has no containment
//! edge. Its path is not enough either: two repositories in one store can both
//! have `src/lib.rs`. The marker's stable ID is made from the ID of the
//! repository that produced it, so [`attribute_markers`] recomputes that ID.
//! [`RepositoryIndex::owner_of`] gives the result.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::RepositoryIndex;
use crate::ir::{GraphRecord, NodeKind, SourceSpan, stable_id};

/// The markers of one (path, name) pair, still to be attributed.
#[derive(Default)]
struct MarkerGroup<'a> {
    /// Marker records of the pair, repeated versions included. A macro marker's
    /// ordinal counts the invocations of one name in one file, so it is always
    /// below this.
    ordinal_bound: u64,
    /// Distinct marker IDs no repository has claimed yet.
    pending: BTreeSet<&'a str>,
}

/// Maps each `(id, path, name)` extractor marker to the repository that
/// produced it, by recomputing the IDs that repository's extractor would mint.
///
/// A marker missing from the result has an ID scheme this lane does not know.
///
/// The markers of one (path, name) pair are looked up together: every ID is
/// hashed once per pair, not once per marker. A file with 600 `assert_eq!`
/// markers would otherwise cost 600 x 600 hashes per repository.
pub fn attribute_markers<'a, 'r>(
    markers: impl Iterator<Item = (&'a str, &'a str, &'a str)>,
    repository_ids: &[&'r str],
) -> BTreeMap<&'a str, &'r str> {
    let mut groups: BTreeMap<(&str, &str), MarkerGroup<'a>> = BTreeMap::new();
    for (id, path, name) in markers {
        let group = groups.entry((path, name)).or_default();
        group.ordinal_bound += 1;
        group.pending.insert(id);
    }

    let mut attributions = BTreeMap::new();
    for ((path, name), mut group) in groups {
        let mut claim = |pending: &mut BTreeSet<&'a str>, minted: &str, repo: &'r str| {
            if let Some(id) = pending.take(minted) {
                attributions.insert(id, repo);
            }
        };
        for &repo in repository_ids {
            let minted = stable_id(&["node", "diagnostic", repo, path, "unresolved-call", name]);
            claim(&mut group.pending, &minted, repo);
        }
        // `unresolved_dispatch: Trait::method` (issue #267): the ID holds the
        // trait path and the method as two parts.
        if let Some((trait_path, method)) = name
            .strip_prefix("unresolved_dispatch: ")
            .and_then(|display| display.rsplit_once("::"))
        {
            for &repo in repository_ids {
                let minted = stable_id(&[
                    "node",
                    "diagnostic",
                    repo,
                    path,
                    "unresolved-dispatch",
                    trait_path,
                    method,
                ]);
                claim(&mut group.pending, &minted, repo);
            }
        }
        for ordinal in 0..group.ordinal_bound {
            if group.pending.is_empty() {
                break;
            }
            let ordinal = ordinal.to_string();
            for &repo in repository_ids {
                let minted = stable_id(&["node", "diagnostic", repo, path, name, &ordinal]);
                claim(&mut group.pending, &minted, repo);
            }
        }
    }
    attributions
}

/// A citable `Diagnostic` marker, as `eg query file` prints it.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct DiagnosticRef<'a> {
    record_id: &'a str,
    repo_relative_path: &'a str,
    span: SourceSpan,
}

/// The active markers of a store by file, for `extraction_completeness` (issue
/// #87).
pub struct FileDiagnostics<'a, 'i> {
    /// Each path's markers in `(start_line, record_id)` order, with the
    /// repository that produced each one.
    by_path: BTreeMap<&'a str, Vec<(Option<&'i str>, DiagnosticRef<'a>)>>,
}

impl<'a, 'i> FileDiagnostics<'a, 'i> {
    /// Collects the markers that have a path and a span and are not `deleted`.
    pub fn build(
        records: &'a [GraphRecord],
        index: &'i RepositoryIndex,
        deleted: &BTreeSet<&str>,
    ) -> Self {
        let mut by_path: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for record in records {
            if let GraphRecord::Node {
                id,
                kind: NodeKind::Diagnostic,
                repo_relative_path: Some(path),
                span: Some(span),
                ..
            } = record
                && !deleted.contains(id.as_str())
            {
                by_path.entry(path.as_str()).or_default().push((
                    index.owner_of(id),
                    DiagnosticRef {
                        record_id: id,
                        repo_relative_path: path,
                        span: *span,
                    },
                ));
            }
        }
        for markers in by_path.values_mut() {
            markers.sort_by_key(|(_, marker)| (marker.span.start_line, marker.record_id));
        }
        Self { by_path }
    }

    /// The markers in the file at `path` of `repository`. A marker of another
    /// repository is left out only when both owners are known.
    fn markers(
        &self,
        path: Option<&str>,
        repository: Option<&str>,
    ) -> impl Iterator<Item = &DiagnosticRef<'a>> {
        path.and_then(|path| self.by_path.get(path))
            .into_iter()
            .flatten()
            .filter(move |(owner, _)| {
                owner
                    .zip(repository)
                    .is_none_or(|(owner, repository)| owner == repository)
            })
            .map(|(_, marker)| marker)
    }

    /// `partial` when the file at `path` of `repository` has a marker,
    /// otherwise `complete`.
    pub fn completeness(&self, path: Option<&str>, repository: Option<&str>) -> &'static str {
        if self.markers(path, repository).next().is_some() {
            "partial"
        } else {
            "complete"
        }
    }

    /// The markers in the file at `path` of `repository`, or `None` when it has
    /// none.
    pub fn listed(&self, path: &str, repository: Option<&str>) -> Option<Vec<DiagnosticRef<'a>>> {
        let markers: Vec<_> = self.markers(Some(path), repository).cloned().collect();
        (!markers.is_empty()).then_some(markers)
    }
}

#[cfg(test)]
mod marker_attribution_tests {
    use super::*;

    /// The rule `attribute_markers` answers for one marker at a time: the first
    /// repository whose extractor would mint this ID.
    fn attribute_one_by_one<'r>(
        markers: &[(String, &str, &str)],
        repository_ids: &[&'r str],
        (id, path, name): (&str, &str, &str),
    ) -> Option<&'r str> {
        let ordinal_bound = markers
            .iter()
            .filter(|(_, p, n)| *p == path && *n == name)
            .count();
        repository_ids.iter().copied().find(|repo| {
            stable_id(&["node", "diagnostic", repo, path, "unresolved-call", name]) == id
                || name
                    .strip_prefix("unresolved_dispatch: ")
                    .and_then(|display| display.rsplit_once("::"))
                    .is_some_and(|(of, method)| dispatch_marker_id(repo, path, of, method) == id)
                || (0..ordinal_bound).any(|ordinal| {
                    let ordinal = ordinal.to_string();
                    stable_id(&["node", "diagnostic", repo, path, name, &ordinal]) == id
                })
        })
    }

    fn dispatch_marker_id(repo: &str, path: &str, trait_path: &str, method: &str) -> String {
        stable_id(&[
            "node",
            "diagnostic",
            repo,
            path,
            "unresolved-dispatch",
            trait_path,
            method,
        ])
    }

    fn macro_marker<'a>(
        repo: &str,
        path: &'a str,
        name: &'a str,
        ordinal: u32,
    ) -> (String, &'a str, &'a str) {
        let ordinal = ordinal.to_string();
        (
            stable_id(&["node", "diagnostic", repo, path, name, &ordinal]),
            path,
            name,
        )
    }

    fn call_marker<'a>(repo: &str, path: &'a str, name: &'a str) -> (String, &'a str, &'a str) {
        (
            stable_id(&["node", "diagnostic", repo, path, "unresolved-call", name]),
            path,
            name,
        )
    }

    #[test]
    fn grouped_attribution_matches_one_marker_at_a_time() {
        let repos = ["repo-a", "repo-b", "repo-c"];
        let mut markers = Vec::new();
        // The same path and name in two repositories, with different counts.
        for ordinal in 0..7 {
            markers.push(macro_marker("repo-b", "src/lib.rs", "assert!", ordinal));
        }
        for ordinal in 0..3 {
            markers.push(macro_marker("repo-c", "src/lib.rs", "assert!", ordinal));
        }
        // Same name, other path; same path, other name.
        markers.push(macro_marker("repo-a", "src/a.rs", "assert!", 0));
        markers.push(macro_marker("repo-a", "src/lib.rs", "vec!", 0));
        // Both schemes under one (path, name).
        markers.push(call_marker("repo-a", "src/a.rs", "helper"));
        markers.push(macro_marker("repo-b", "src/a.rs", "helper", 0));
        // A trait path with more than one segment, under two repositories.
        for repo in ["repo-a", "repo-c"] {
            markers.push((
                dispatch_marker_id(repo, "src/lib.rs", "far::Remote", "go"),
                "src/lib.rs",
                "unresolved_dispatch: far::Remote::go",
            ));
        }
        // Repeated versions of one marker raise the bound, so a later ordinal
        // whose earlier siblings are gone is still found.
        for _ in 0..3 {
            markers.push(macro_marker("repo-a", "src/old.rs", "panic!", 2));
        }
        // An ordinal at the bound, an unindexed repository and an unknown
        // scheme stay unattributed.
        markers.push(macro_marker("repo-a", "src/gap.rs", "panic!", 1));
        markers.push(macro_marker("repo-z", "src/lib.rs", "assert!", 0));
        markers.push(("codegraph:v12:other".to_owned(), "src/lib.rs", "assert!"));

        let attributions = attribute_markers(
            markers
                .iter()
                .map(|(id, path, name)| (id.as_str(), *path, *name)),
            &repos,
        );

        for (id, path, name) in &markers {
            assert_eq!(
                attributions.get(id.as_str()).copied(),
                attribute_one_by_one(&markers, &repos, (id, path, name)),
                "{path} {name} {id}"
            );
        }
        // 7 + 3 + 2 + 2 + 2 + 1 distinct attributed IDs; the last three are not.
        assert_eq!(attributions.len(), 17);
    }
}
