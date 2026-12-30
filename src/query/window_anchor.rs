//! The commit that stands for "current" when a `scan-history` window leaves
//! the checkout HEAD out (issue #616).
//!
//! A replay stamps the `Repository` node with the checkout HEAD, which
//! freshness needs. A window such as `--to v1.3.0` never replays that commit,
//! so no history version can match it, and a lane anchored there would call
//! every symbol deleted. For such a repository the current state is the state
//! at its newest indexed commit.
//!
//! The history lanes (`recency`, `churn`, `hotspots`, `clone-divergence`)
//! and the deletion marker of `eg query symbol` read [`HistoryLine`]s: the
//! same current commit, and the commits that lead to it. A store can hold another line of the same repository, from before a
//! force push or from a window with a gap after it (issue #795).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, FixedOffset};

use super::RepositoryIndex;
use super::as_of::collect_repo_heads;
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
            let indexed = indexed.iter().map(|commit| {
                let sha = commit.git_commit.as_str();
                (sha, CommitFacts::from(*commit))
            });
            newest_commit(&indexed.collect()).map(|sha| (repo, sha))
        })
        .collect()
}

/// What the anchor rule needs of one indexed commit. A commit node with no
/// temporal metadata has neither fact.
#[derive(Clone, Default)]
pub struct CommitFacts<'r> {
    /// Committer date, RFC 3339.
    pub valid_time: Option<&'r str>,
    /// Parent SHAs; `None` when they are not recorded.
    pub parents: Option<Vec<&'r str>>,
}

impl<'r> From<&'r TemporalMetadata> for CommitFacts<'r> {
    fn from(temporal: &'r TemporalMetadata) -> Self {
        Self {
            valid_time: Some(&temporal.valid_time),
            parents: Some(
                temporal
                    .git_parent_commits
                    .iter()
                    .map(String::as_str)
                    .collect(),
            ),
        }
    }
}

/// The indexed commits of one repository, by SHA.
pub type IndexedCommits<'r> = BTreeMap<&'r str, CommitFacts<'r>>;

/// The newest of `commits`: one no other commit descends from, latest
/// committer date first, then smallest SHA.
///
/// Topology decides before dates because committer dates can run backwards
/// along a branch. Dates decide between disjoint windows, which share no
/// topology; the length of a line says nothing there (issue #795).
pub fn newest_commit<'r>(commits: &IndexedCommits<'r>) -> Option<&'r str> {
    let parents: HashSet<&str> = commits
        .values()
        .flat_map(|facts| facts.parents.iter().flatten().copied())
        .collect();
    commits
        .iter()
        .filter(|(sha, _)| !parents.contains(*sha))
        .max_by_key(|(sha, facts)| {
            let committed: Option<DateTime<FixedOffset>> = facts
                .valid_time
                .and_then(|date| DateTime::parse_from_rfc3339(date).ok());
            (committed, Reverse(**sha))
        })
        .map(|(sha, _)| *sha)
}

/// The line of history a history lane reads for one repository scope.
pub struct HistoryLine<'r> {
    /// The current commit: the stamped HEAD when it is indexed, else the
    /// newest indexed commit.
    pub anchor: &'r str,
    /// The anchor and its indexed ancestors.
    commits: HashSet<&'r str>,
    /// Indexed commits of the scope that are not on the line.
    pub off_line_commit_count: usize,
}

impl<'r> HistoryLine<'r> {
    /// The anchor and its indexed ancestors, in no particular order.
    pub fn commits(&self) -> impl Iterator<Item = &'r str> + '_ {
        self.commits.iter().copied()
    }

    /// Whether `sha` is the anchor or one of its indexed ancestors.
    pub fn contains(&self, sha: &str) -> bool {
        self.commits.contains(sha)
    }
}

/// The [`HistoryLine`] of each repository scope of `commits_by_owner`.
///
/// Only commits that the store can show to lead to the anchor are on the
/// line. A line that a force push abandoned is not, and neither is a window
/// before a gap: the store cannot tell the two apart. A commit whose parents
/// are not recorded stays on the line, because nothing says that it left it.
pub fn history_lines<'r>(
    records: &'r [GraphRecord],
    commits_by_owner: &BTreeMap<Option<&'r str>, IndexedCommits<'r>>,
) -> BTreeMap<Option<&'r str>, HistoryLine<'r>> {
    let heads = collect_repo_heads(records);
    commits_by_owner
        .iter()
        .filter_map(|(owner, commits)| {
            let anchor = owner
                .and_then(|repo| heads.get(repo))
                .and_then(|head| commits.get_key_value(head))
                .map(|(sha, _)| *sha)
                .or_else(|| newest_commit(commits))?;
            let mut line: HashSet<&str> = commits
                .iter()
                .filter(|(_, facts)| facts.parents.is_none())
                .map(|(sha, _)| *sha)
                .collect();
            line.remove(anchor);
            let mut queue = vec![anchor];
            while let Some(sha) = queue.pop() {
                if let Some(facts) = commits.get(sha)
                    && line.insert(sha)
                {
                    queue.extend(facts.parents.iter().flatten());
                }
            }
            Some((
                *owner,
                HistoryLine {
                    anchor,
                    off_line_commit_count: commits.len() - line.len(),
                    commits: line,
                },
            ))
        })
        .collect()
}

/// The [`HistoryLine`] of each repository scope of `records`.
pub fn repository_lines<'r>(
    records: &'r [GraphRecord],
    index: &'r RepositoryIndex,
) -> BTreeMap<Option<&'r str>, HistoryLine<'r>> {
    let mut commits: BTreeMap<Option<&str>, IndexedCommits<'_>> = BTreeMap::new();
    for record in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::Commit,
            name: Some(sha),
            temporal,
            ..
        } = record
        {
            let facts = temporal.as_deref().map(CommitFacts::from);
            commits
                .entry(index.owner_of(id))
                .or_default()
                .insert(sha, facts.unwrap_or_default());
        }
    }
    history_lines(records, &commits)
}

/// Serde helper: a count of zero is left out of the answer.
#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
pub const fn is_zero(count: &usize) -> bool {
    *count == 0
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

    /// `(anchor, on the line, off the line)` of `codegraph:r`.
    fn line(records: &[GraphRecord]) -> (String, Vec<String>, usize) {
        let index = RepositoryIndex::build(records);
        let lines = repository_lines(records, &index);
        let line = &lines[&Some("codegraph:r")];
        let mut on_line: Vec<String> = line.commits().map(str::to_owned).collect();
        on_line.sort_unstable();
        (line.anchor.to_owned(), on_line, line.off_line_commit_count)
    }

    #[test]
    fn a_short_line_at_head_wins_over_a_longer_abandoned_one() {
        let mut records = repository("codegraph:r", false);
        records.extend(commit("codegraph:r", "aaaa", &[], "2026-01-01T00:00:00Z"));
        // The abandoned line is longer and also newer than HEAD.
        records.extend(commit(
            "codegraph:r",
            "bbbb",
            &["aaaa"],
            "2026-01-07T00:00:00Z",
        ));
        records.extend(commit(
            "codegraph:r",
            "cccc",
            &["bbbb"],
            "2026-01-08T00:00:00Z",
        ));
        records.extend(commit(
            "codegraph:r",
            HEAD,
            &["aaaa"],
            "2026-01-06T00:00:00Z",
        ));
        let expected = (HEAD.to_owned(), vec!["aaaa".to_owned(), HEAD.to_owned()], 2);
        assert_eq!(line(&records), expected);
        records.reverse();
        assert_eq!(line(&records), expected);
    }

    #[test]
    fn without_an_indexed_head_the_newest_line_wins_and_a_gap_is_not_crossed() {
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
        assert_eq!(
            line(&records),
            ("cccc".to_owned(), vec!["cccc".to_owned()], 2)
        );
    }

    #[test]
    fn a_merge_keeps_both_sides_on_the_line() {
        let mut records = repository("codegraph:r", false);
        for (sha, parents) in [
            ("aaaa", &[][..]),
            ("bbbb", &["aaaa"]),
            ("cccc", &["aaaa"]),
            (HEAD, &["bbbb", "cccc"]),
        ] {
            records.extend(commit("codegraph:r", sha, parents, "2026-01-01T00:00:00Z"));
        }
        let (anchor, on_line, off_line) = line(&records);
        assert_eq!((anchor.as_str(), on_line.len(), off_line), (HEAD, 4, 0));
    }

    #[test]
    fn a_commit_with_no_recorded_parents_is_not_called_off_the_line() {
        let mut records = repository("codegraph:r", false);
        records.extend(commit("codegraph:r", HEAD, &[], "2026-01-01T00:00:00Z"));
        records.push(GraphRecord::node(
            "codegraph:legacy".to_owned(),
            NodeKind::Commit,
            None,
            None,
            Some("aaaa".to_owned()),
            "commit".to_owned(),
        ));
        records.push(contains("codegraph:r", "codegraph:legacy"));
        assert_eq!(line(&records).2, 0);
    }
}
