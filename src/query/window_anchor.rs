//! The commit that stands for "current" when a `scan-history` window leaves
//! the checkout HEAD out (issue #616).
//!
//! A replay stamps the `Repository` node with the checkout HEAD, which
//! freshness needs. A window such as `--to v1.3.0` never replays that commit,
//! so no history version can match it, and a lane anchored there would call
//! every symbol deleted. For such a repository the current state is the state
//! at its newest indexed commit.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, FixedOffset};

use super::RepositoryIndex;
use crate::ir::{GraphRecord, NodeKind, SnapshotHead, TemporalMetadata};

/// Repository record ID → the newest indexed commit, for each repository
/// whose stamped HEAD is outside its replayed window and whose current state
/// therefore has to be read at that commit.
///
/// A repository that also has working-tree records (`eg scan`, `eg init`,
/// `eg refresh`) is left out: those describe the checkout, so the window tip
/// must not speak for it.
pub fn window_anchors<'r>(
    records: &'r [GraphRecord],
    index: &RepositoryIndex,
) -> BTreeMap<&'r str, &'r str> {
    let mut tips = window_lineage_tips(records, index);
    if tips.is_empty() {
        return tips;
    }
    for record in records {
        // Every scan and refresh writes a coverage summary, even over a tree
        // with no indexed file. History replay writes none.
        if let GraphRecord::Node {
            id,
            kind: NodeKind::File | NodeKind::ScanCoverage,
            temporal: None,
            ..
        } = record
            && let Some(repo) = index.owner_of(id)
        {
            tips.remove(repo);
        }
    }
    tips
}

/// [`window_anchors`] without the working-tree exception: the commit an
/// ancestry walk (`--as-of`) starts from when the stamped HEAD is not indexed.
/// Those walks read commit history only, whatever the working tree holds.
pub fn window_lineage_tips<'r>(
    records: &'r [GraphRecord],
    index: &RepositoryIndex,
) -> BTreeMap<&'r str, &'r str> {
    let mut stamped: BTreeMap<&str, &str> = BTreeMap::new();
    let mut windowed: BTreeSet<&str> = BTreeSet::new();
    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            source_snapshot,
            ..
        } = record
        else {
            continue;
        };
        match kind {
            NodeKind::Repository => {
                if let Some(snapshot) = source_snapshot
                    && let SnapshotHead::Commit { sha } = &snapshot.head
                {
                    stamped.insert(id, sha);
                }
            }
            NodeKind::HistoryReplayWindow => windowed.extend(index.owner_of(id)),
            _ => {}
        }
    }
    stamped.retain(|repo, _| windowed.contains(repo));
    if stamped.is_empty() {
        return BTreeMap::new();
    }

    let mut commits: BTreeMap<&str, Vec<&TemporalMetadata>> = BTreeMap::new();
    for record in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::Commit,
            temporal: Some(temporal),
            ..
        } = record
            && let Some(repo) = index.owner_of(id)
        {
            commits.entry(repo).or_default().push(temporal);
        }
    }
    stamped
        .into_iter()
        .filter_map(|(repo, head)| {
            let indexed = commits.get(repo)?;
            if indexed.iter().any(|commit| commit.git_commit == head) {
                return None;
            }
            newest_commit(indexed).map(|sha| (repo, sha))
        })
        .collect()
}

/// The newest of `commits`: one no other commit descends from, latest
/// committer date first, then smallest SHA.
///
/// Topology decides before dates because committer dates can run backwards
/// along a branch. Dates decide between disjoint windows, which share no
/// topology.
fn newest_commit<'r>(commits: &[&'r TemporalMetadata]) -> Option<&'r str> {
    let parents: HashSet<&str> = commits
        .iter()
        .flat_map(|commit| commit.git_parent_commits.iter().map(String::as_str))
        .collect();
    commits
        .iter()
        .filter(|commit| !parents.contains(commit.git_commit.as_str()))
        .max_by_key(|commit| {
            let committed: Option<DateTime<FixedOffset>> =
                DateTime::parse_from_rfc3339(&commit.valid_time).ok();
            (committed, Reverse(commit.git_commit.as_str()))
        })
        .map(|commit| commit.git_commit.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{EdgeLabel, HistoryReplayWindowPayload, SourceSnapshotPayload};

    const HEAD: &str = "ffff";

    fn commit(repo: &str, sha: &str, parents: &[&str], date: &str) -> Vec<GraphRecord> {
        let id = format!("codegraph:{repo}:{sha}");
        let node = GraphRecord::node(
            id.clone(),
            NodeKind::Commit,
            None,
            None,
            Some(sha.to_owned()),
            "commit".to_owned(),
        )
        .with_temporal(TemporalMetadata {
            git_commit: sha.to_owned(),
            git_parent_commits: parents.iter().map(|&p| p.to_owned()).collect(),
            valid_time: date.to_owned(),
            author_time: None,
            observed_at: date.to_owned(),
            valid_time_source: None,
        });
        vec![node, contains(repo, &id)]
    }

    fn contains(repo: &str, target: &str) -> GraphRecord {
        GraphRecord::edge(
            EdgeLabel::Contains,
            repo.to_owned(),
            target.to_owned(),
            None,
            "contains".to_owned(),
        )
    }

    /// A repository stamped at [`HEAD`], with a replay window when `windowed`.
    fn repository(repo: &str, windowed: bool) -> Vec<GraphRecord> {
        let node = |id: &str, kind| {
            GraphRecord::node(id.to_owned(), kind, None, None, None, String::new())
        };
        let mut records =
            vec![
                node(repo, NodeKind::Repository).with_source_snapshot(SourceSnapshotPayload {
                    head: SnapshotHead::Commit {
                        sha: HEAD.to_owned(),
                    },
                    dirty: false,
                    repository_id: repo.to_owned(),
                    scanned_at: "2026-01-09T00:00:00Z".to_owned(),
                }),
            ];
        if windowed {
            let id = format!("codegraph:{repo}:window");
            records.push(
                node(&id, NodeKind::HistoryReplayWindow).with_history_replay_window(
                    HistoryReplayWindowPayload {
                        window: "range".to_owned(),
                        selected_commit_count: 1,
                        max_commits: None,
                        since_instant: None,
                        from_rev: None,
                        to_rev: None,
                        from_sha: None,
                        to_sha: None,
                        oldest_commit_sha: String::new(),
                        newest_commit_sha: String::new(),
                        first_parent: false,
                    },
                ),
            );
            records.push(contains(repo, &id));
        }
        records
    }

    fn anchors(records: &[GraphRecord]) -> Vec<(&str, &str)> {
        window_anchors(records, &RepositoryIndex::build(records))
            .into_iter()
            .collect()
    }

    #[test]
    fn a_window_without_head_anchors_at_its_tip_in_any_record_order() {
        let mut records = repository("codegraph:r", true);
        // The child's committer clock runs behind its parent's.
        records.extend(commit("codegraph:r", "aaaa", &[], "2026-01-03T00:00:00Z"));
        records.extend(commit(
            "codegraph:r",
            "bbbb",
            &["aaaa"],
            "2026-01-02T00:00:00Z",
        ));
        assert_eq!(anchors(&records), [("codegraph:r", "bbbb")]);
        records.reverse();
        assert_eq!(anchors(&records), [("codegraph:r", "bbbb")]);
    }

    #[test]
    fn the_later_of_two_disjoint_windows_wins_however_short_it_is() {
        let mut records = repository("codegraph:r", true);
        records.extend(commit("codegraph:r", "aaaa", &[], "2026-01-01T00:00:00Z"));
        records.extend(commit(
            "codegraph:r",
            "bbbb",
            &["aaaa"],
            "2026-01-02T00:00:00Z",
        ));
        records.extend(commit(
            "codegraph:r",
            "cccc",
            &["not-indexed"],
            "2026-01-05T00:00:00Z",
        ));
        assert_eq!(anchors(&records), [("codegraph:r", "cccc")]);
    }

    #[test]
    fn an_indexed_head_or_a_store_without_a_window_keeps_the_stamped_head() {
        let mut indexed = repository("codegraph:r", true);
        indexed.extend(commit("codegraph:r", HEAD, &[], "2026-01-01T00:00:00Z"));
        assert!(anchors(&indexed).is_empty());

        let mut unwindowed = repository("codegraph:r", false);
        unwindowed.extend(commit("codegraph:r", "aaaa", &[], "2026-01-01T00:00:00Z"));
        assert!(anchors(&unwindowed).is_empty());
    }

    #[test]
    fn repositories_are_anchored_independently_even_when_they_share_commits() {
        let mut records = repository("codegraph:a", true);
        records.extend(commit("codegraph:a", "aaaa", &[], "2026-01-01T00:00:00Z"));
        records.extend(repository("codegraph:b", true));
        records.extend(commit("codegraph:b", HEAD, &[], "2026-01-02T00:00:00Z"));
        assert_eq!(anchors(&records), [("codegraph:a", "aaaa")]);
    }

    #[test]
    fn working_tree_files_keep_the_checkout_as_current_but_not_for_ancestry() {
        let mut records = repository("codegraph:r", true);
        records.extend(commit("codegraph:r", "aaaa", &[], "2026-01-01T00:00:00Z"));
        records.push(GraphRecord::node(
            "codegraph:file".to_owned(),
            NodeKind::File,
            Some("src/lib.rs".to_owned()),
            None,
            None,
            "file".to_owned(),
        ));
        records.push(contains("codegraph:r", "codegraph:file"));
        assert!(anchors(&records).is_empty());
        let index = RepositoryIndex::build(&records);
        assert_eq!(
            window_lineage_tips(&records, &index).get("codegraph:r"),
            Some(&"aaaa")
        );
    }
}
