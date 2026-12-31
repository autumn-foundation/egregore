//! Snapshots that stand for several commits.
//!
//! The history of a scan has a record of each symbol for each commit. The new
//! store has a version of it for each change. A lane that asks how every symbol
//! changed reads one record for each version, and [`Held`] says for which
//! commits it stands (ADR `the-database-is-the-engine`, step 6).

use std::collections::{BTreeMap, HashMap, HashSet};

/// The commits of one repository, the oldest first. Each one is the only parent
/// of the next.
#[derive(Debug, Default)]
struct Line {
    shas: Vec<String>,
    places: HashMap<String, usize>,
}

/// The line of a record, and the first and the last commit of each of its
/// snapshots, in order.
type Runs = (usize, Vec<(usize, usize)>);

/// For which commits each snapshot stands. The default says: only for its own,
/// as in the history of a scan.
#[derive(Debug, Default)]
pub struct Held {
    lines: Vec<Line>,
    runs: HashMap<String, Runs>,
    guessed: HashSet<String>,
}

/// The basis of a last change that is the last commit of a merge that changed
/// the file, where several of them did.
pub const BASIS_LAST_IN_MERGE: &str = "last_in_merge";

impl Held {
    /// Says that a commit stands for all commits of a merge that changed a
    /// file.
    pub fn guess(&mut self, sha: String) {
        self.guessed.insert(sha);
    }

    /// Why a commit can be another one than the last change, or `None`.
    #[must_use]
    pub fn basis(&self, sha: &str) -> Option<&'static str> {
        self.guessed.contains(sha).then_some(BASIS_LAST_IN_MERGE)
    }

    /// Adds the commits of a repository, the oldest first, and gives their
    /// number.
    pub fn add_line(&mut self, shas: Vec<String>) -> usize {
        let places = shas.iter().cloned().zip(0..).collect();
        self.lines.push(Line { shas, places });
        self.lines.len() - 1
    }

    /// Says for which commits of a line the snapshots of a record stand: the
    /// place of the first and of the last one, for each snapshot, in order. A
    /// snapshot has the SHA of its first commit.
    pub fn hold(&mut self, id: String, line: usize, runs: Vec<(usize, usize)>) {
        self.runs.insert(id, (line, runs));
    }
}

/// The snapshots of one record, by the SHA of their first commit.
#[derive(Debug)]
pub(super) struct Snaps<'r, T> {
    at: BTreeMap<&'r str, T>,
    held: Option<(&'r Line, &'r [(usize, usize)])>,
}

impl<'r, T> Snaps<'r, T> {
    pub(super) fn new(held: &'r Held, id: &str) -> Self {
        let runs = held.runs.get(id);
        let held = runs.and_then(|(line, runs)| Some((held.lines.get(*line)?, runs.as_slice())));
        Self {
            at: BTreeMap::new(),
            held,
        }
    }

    pub(super) fn insert(&mut self, sha: &'r str, snap: T) {
        self.at.insert(sha, snap);
    }

    /// The snapshot that stands for a commit.
    pub(super) fn get(&self, sha: &str) -> Option<&T> {
        self.at.get(sha).or_else(|| {
            let (line, runs) = self.held?;
            let place = *line.places.get(sha)?;
            let after = runs.partition_point(|(first, _)| *first <= place);
            let (first, last) = runs.get(after.checked_sub(1)?)?;
            let first = line.shas.get(*first).filter(|_| place <= *last)?;
            self.at.get(first.as_str())
        })
    }

    /// Each snapshot with its first commit. The commits after it, for which it
    /// stands too, changed nothing.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&'r str, &T)> {
        self.at.iter().map(|(sha, snap)| (*sha, snap))
    }

    /// Keeps the snapshots of some commits.
    pub(super) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.at.retain(|sha, _| keep(sha));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_stands_for_the_commits_of_its_run() {
        let mut held = Held::default();
        let shas = ["a", "b", "c", "d", "e", "f"].map(str::to_owned).to_vec();
        let line = held.add_line(shas);
        held.hold("id".to_owned(), line, vec![(1, 2), (4, 5)]);
        let mut snaps = Snaps::new(&held, "id");
        snaps.insert("b", 1);
        snaps.insert("e", 2);
        let at = ["a", "b", "c", "d", "e", "f", "other"].map(|sha| snaps.get(sha).copied());
        assert_eq!(
            at,
            [None, Some(1), Some(1), None, Some(2), Some(2), None],
            "the record is not there at a and at d"
        );
        assert_eq!(
            snaps.iter().map(|(sha, _)| sha).collect::<Vec<_>>(),
            ["b", "e"]
        );
    }

    #[test]
    fn a_snapshot_of_a_scan_stands_for_its_commit_only() {
        let held = Held::default();
        let mut snaps = Snaps::new(&held, "id");
        snaps.insert("a", 1);
        assert_eq!((snaps.get("a"), snaps.get("b")), (Some(&1), None));
    }
}
