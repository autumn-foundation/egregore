//! Which content each record has at each commit, when a branch stores only
//! what differs from where it started (ADR 0025).
//!
//! This is the model behind `eg ingest --history-versions`, free of any
//! store: records and commits are numbers, and a record's content is a hash.
//! The embedded adapter keeps the same shape in `AletheiaDB`, where a line is
//! a namespace and a write is a version.
//!
//! # Specification
//!
//! A *line* is a path of first parents. Every commit is on exactly one line,
//! and a line's commits are written in replay order. A commit may rest on a
//! *base*, an earlier commit of another line; the commits after it on the
//! line keep that base until one names another. With `W(c)` the writes of
//! commit `c`, the content of record `r` at `c` is
//!
//! ```text
//! at(c, r) = the newest write of r at or before c on c's own line, if any
//!          | at(base(c), r)                                       otherwise
//!          | absent                                      without any base
//! ```
//!
//! and a write of "gone" reads as absent. The properties below hold for every
//! sequence of commits, and `tests.rs` checks them against a model that keeps
//! every commit's whole state:
//!
//! 1. **Round trip.** After [`HistoryLines::plan`] and
//!    [`HistoryLines::push`], `at(c, r)` is the state that the delta
//!    describes, for every `r`, and `at` of every earlier commit is unchanged.
//! 2. **Sound difference.** A record that [`HistoryLines::may_differ`] leaves
//!    out has the same content at both commits.
//! 3. **Exact replay.** [`HistoryLines::delta`] between a commit and the one
//!    replayed before it is the delta that the commit was planned from.
//! 4. **Every base is earlier.** `base(c) < c`, so each read ends.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// A commit's place in the order the commits were written.
pub type CommitNo = u32;
/// A record's number.
pub type RecordNo = u32;

/// What a stable ID holds: how many records share it, and the hash of their
/// content. No members means that the ID is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Content {
    /// The records that share the ID; nearly always one.
    pub members: u32,
    /// A hash of their content that does not depend on their order.
    pub hash: u64,
}

impl Content {
    /// The content of an ID that is no longer there.
    pub const GONE: Self = Self {
        members: 0,
        hash: 0,
    };

    /// Whether some record has the ID.
    #[must_use]
    pub const fn is_present(self) -> bool {
        self.members > 0
    }
}

/// One commit as the lines keep it.
#[derive(Debug, Clone)]
struct Commit {
    line: u32,
    /// The commit before it on its line.
    previous: Option<CommitNo>,
    /// The commit its line rests on from here.
    base: Option<CommitNo>,
    /// The records that it wrote.
    wrote: Vec<RecordNo>,
}

/// A commit's change against the commit that was replayed before it.
#[derive(Debug, Clone, Default)]
pub struct Delta {
    /// The commit that the change applies to; `None` for a whole state.
    pub from: Option<CommitNo>,
    /// The records that are new or changed.
    pub changed: BTreeMap<RecordNo, Content>,
    /// The records that are no longer there.
    pub retired: BTreeSet<RecordNo>,
}

/// Where a new commit goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The next commit of the line that ends at this commit.
    After(CommitNo),
    /// The first commit of a new line that rests on this commit, if any.
    NewLine(Option<CommitNo>),
}

/// How to write a new commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Where it goes.
    pub place: Place,
    /// The commit that its line rests on from here.
    pub base: Option<CommitNo>,
    /// The versions to write. Every other record already reads right.
    pub writes: BTreeMap<RecordNo, Content>,
}

/// The versions of a history, by record and by line.
#[derive(Debug, Default)]
pub struct HistoryLines {
    commits: Vec<Commit>,
    /// The last commit of each line.
    tips: Vec<CommitNo>,
    /// Each record's versions, in the order they were written.
    versions: Vec<Vec<(CommitNo, Content)>>,
}

impl HistoryLines {
    /// The number of commits.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.commits.len()
    }

    /// Whether there is no commit.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.commits.is_empty()
    }

    /// The line of a commit.
    #[must_use]
    pub fn line(&self, commit: CommitNo) -> u32 {
        self.commit(commit).line
    }

    /// The commit that `commit` rests on.
    #[must_use]
    pub fn base(&self, commit: CommitNo) -> Option<CommitNo> {
        self.commit(commit).base
    }

    /// Whether `commit` is the last one of its line.
    #[must_use]
    pub fn is_tip(&self, commit: CommitNo) -> bool {
        self.tips[index(self.line(commit))] == commit
    }

    /// The records that have a version.
    pub fn records(&self) -> impl Iterator<Item = RecordNo> + '_ {
        (0..number(self.versions.len())).filter(|&r| !self.versions[index(r)].is_empty())
    }

    /// The commits that wrote a version of `record`, in write order.
    #[must_use]
    pub fn versions_of(
        &self,
        record: RecordNo,
    ) -> impl DoubleEndedIterator<Item = (CommitNo, Content)> + '_ {
        self.versions
            .get(index(record))
            .into_iter()
            .flatten()
            .copied()
    }

    fn commit(&self, commit: CommitNo) -> &Commit {
        &self.commits[index(commit)]
    }

    /// The newest write of `record` at or before `commit` on its own line.
    fn own(&self, commit: CommitNo, record: RecordNo) -> Option<(CommitNo, Content)> {
        let line = self.line(commit);
        self.versions
            .get(index(record))?
            .iter()
            .rev()
            .find(|(at, _)| *at <= commit && self.line(*at) == line)
            .copied()
    }

    /// The version that `record` reads as at `commit`, with the commit that
    /// wrote it; `None` when the record is absent there.
    #[must_use]
    pub fn at(&self, commit: CommitNo, record: RecordNo) -> Option<(CommitNo, Content)> {
        let mut at = Some(commit);
        while let Some(commit) = at {
            if let Some(version) = self.own(commit, record) {
                return version.1.is_present().then_some(version);
            }
            at = self.base(commit);
        }
        None
    }

    /// The version that `record` reads as on a line that rests on `base`,
    /// before the commit at `place` writes anything.
    #[must_use]
    pub fn before(
        &self,
        place: Place,
        base: Option<CommitNo>,
        record: RecordNo,
    ) -> Option<(CommitNo, Content)> {
        let own = match place {
            Place::After(previous) => self.own(previous, record),
            Place::NewLine(_) => None,
        };
        match own {
            Some(version) => version.1.is_present().then_some(version),
            None => self.at(base?, record),
        }
    }

    fn content(&self, commit: Option<CommitNo>, record: RecordNo) -> Content {
        commit
            .and_then(|commit| self.at(commit, record))
            .map_or(Content::GONE, |(_, content)| content)
    }

    /// `commit` and every commit before it on its line, newest first.
    fn own_line(&self, commit: CommitNo) -> impl Iterator<Item = CommitNo> + '_ {
        std::iter::successors(Some(commit), |&commit| self.commit(commit).previous)
    }

    /// `commit`, its base, the base of that, and so on.
    fn bases(&self, commit: Option<CommitNo>) -> Vec<CommitNo> {
        std::iter::successors(commit, |&commit| self.base(commit)).collect()
    }

    fn add_own(&self, commit: CommitNo, records: &mut HashSet<RecordNo>) {
        for commit in self.own_line(commit) {
            records.extend(&self.commit(commit).wrote);
        }
    }

    /// Every record that may read differently at the two commits, `None`
    /// being the empty state.
    #[must_use]
    pub fn may_differ(&self, a: Option<CommitNo>, b: Option<CommitNo>) -> HashSet<RecordNo> {
        let mut records = HashSet::new();
        let mut done = HashSet::new();
        let mut pairs = vec![(a, b)];
        while let Some((a, b)) = pairs.pop() {
            if a == b || !done.insert((a, b)) {
                continue;
            }
            // Take off each side's own writes down to a line that both rest
            // on. Which shared line does not matter for the answer.
            let (left, right) = (self.bases(a), self.bases(b));
            let lines: HashMap<u32, usize> = right
                .iter()
                .enumerate()
                .rev()
                .map(|(place, &commit)| (self.line(commit), place))
                .collect();
            let shared = left
                .iter()
                .enumerate()
                .find_map(|(place, &commit)| Some((place, *lines.get(&self.line(commit))?)));
            let (above_left, above_right) = shared.unwrap_or((left.len(), right.len()));
            for &commit in left[..above_left].iter().chain(&right[..above_right]) {
                self.add_own(commit, &mut records);
            }
            let Some((left, right)) = shared.map(|(l, r)| (left[l], right[r])) else {
                continue;
            };
            // On one line, only the writes in between and the bases that
            // changed in between count.
            let (older, newer) = (left.min(right), left.max(right));
            for commit in self.own_line(newer).take_while(|&commit| commit > older) {
                records.extend(&self.commit(commit).wrote);
                let previous = self.commit(commit).previous;
                let before = previous.and_then(|previous| self.base(previous));
                pairs.push((self.base(commit), before));
            }
        }
        records
    }

    /// What changed from `from` to `to`.
    #[must_use]
    pub fn delta(&self, from: Option<CommitNo>, to: CommitNo) -> Delta {
        let mut delta = Delta {
            from,
            ..Delta::default()
        };
        for record in self.may_differ(from, Some(to)) {
            let (old, new) = (self.content(from, record), self.content(Some(to), record));
            if old == new {
                continue;
            }
            if new.is_present() {
                delta.changed.insert(record, new);
            } else {
                delta.retired.insert(record);
            }
        }
        delta
    }

    /// Plans the versions to write for a commit at `place` with this change.
    ///
    /// A commit on a line that rests on another may merge newer code in.
    /// `merged` names the commits it merges: the line rests on one of them
    /// from here when that takes fewer writes.
    #[must_use]
    pub fn plan(&self, place: Place, merged: &[CommitNo], delta: &Delta) -> Plan {
        let (previous, base) = match place {
            Place::After(previous) => (Some(previous), self.base(previous)),
            Place::NewLine(base) => (None, base),
        };
        let target = |record: RecordNo| {
            if delta.retired.contains(&record) {
                Content::GONE
            } else {
                delta
                    .changed
                    .get(&record)
                    .copied()
                    .unwrap_or_else(|| self.content(delta.from, record))
            }
        };
        let writes = |base: Option<CommitNo>, mut records: HashSet<RecordNo>| {
            records.extend(delta.changed.keys().chain(&delta.retired));
            records
                .into_iter()
                .filter_map(|record| {
                    let reads = self
                        .before(place, base, record)
                        .map_or(Content::GONE, |(_, content)| content);
                    let target = target(record);
                    (target != reads).then_some((record, target))
                })
                .collect::<BTreeMap<_, _>>()
        };
        let mut plan = Plan {
            place,
            base,
            writes: writes(base, self.may_differ(delta.from, previous.or(base))),
        };
        let (Some(previous), Some(_)) = (previous, base) else {
            return plan;
        };
        for &merged in merged {
            if self.line(merged) == self.line(previous) || Some(merged) == plan.base {
                continue;
            }
            let mut records = self.may_differ(delta.from, Some(merged));
            self.add_own(previous, &mut records);
            let writes = writes(Some(merged), records);
            if writes.len() < plan.writes.len() {
                plan.base = Some(merged);
                plan.writes = writes;
            }
        }
        plan
    }

    /// Adds a commit with its writes; answers its number.
    pub fn push(
        &mut self,
        place: Place,
        base: Option<CommitNo>,
        writes: impl IntoIterator<Item = (RecordNo, Content)>,
    ) -> CommitNo {
        let commit = number(self.commits.len());
        let (line, previous) = match place {
            Place::After(previous) => {
                let line = self.line(previous);
                self.tips[index(line)] = commit;
                (line, Some(previous))
            }
            Place::NewLine(_) => {
                self.tips.push(commit);
                (number(self.tips.len() - 1), None)
            }
        };
        let mut wrote = Vec::new();
        for (record, content) in writes {
            let slot = index(record);
            if self.versions.len() <= slot {
                self.versions.resize_with(slot + 1, Vec::new);
            }
            self.versions[slot].push((commit, content));
            wrote.push(record);
        }
        self.commits.push(Commit {
            line,
            previous,
            base,
            wrote,
        });
        commit
    }
}

/// How a commit of a batch joins a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStart<'a> {
    /// It continues the line of its first parent.
    Continues(&'a str),
    /// It starts a line that rests on its first parent.
    Branches(&'a str),
    /// It starts a line, and its first parent is not known.
    Starts,
}

/// Assigns the commits of a batch to lines: the path of first parents down
/// from the newest commit is one line, and so is the path down from each
/// older commit that is not on a line yet.
///
/// `batch` holds the commits that are not stored, in replay order, each with
/// its first parent. `is_tip` answers for a stored commit whether it is the
/// last one of its line, and `None` for a commit that is not stored.
#[must_use]
pub fn assign_lines<'a>(
    batch: &[(&'a str, Option<&'a str>)],
    is_tip: impl Fn(&str) -> Option<bool>,
) -> HashMap<&'a str, LineStart<'a>> {
    let parents: HashMap<&str, Option<&'a str>> = batch.iter().copied().collect();
    let mut starts: HashMap<&'a str, LineStart<'a>> = HashMap::new();
    let mut continued: HashSet<&str> = HashSet::new();
    for &(newest, _) in batch.iter().rev() {
        let mut next = Some(newest);
        while let Some(commit) = next.take() {
            if starts.contains_key(commit) {
                break;
            }
            let start = match parents.get(commit).copied().flatten() {
                Some(parent) if parents.contains_key(parent) || is_tip(parent).is_some() => {
                    if is_tip(parent) != Some(false) && continued.insert(parent) {
                        next = parents.contains_key(parent).then_some(parent);
                        LineStart::Continues(parent)
                    } else {
                        LineStart::Branches(parent)
                    }
                }
                Some(_) | None => LineStart::Starts,
            };
            starts.insert(commit, start);
        }
    }
    starts
}

/// A position in one of the vectors above.
const fn index(number: u32) -> usize {
    number as usize
}

/// The number of a position. The adapter refuses a history before it holds
/// 2^32 records or commits ([`MAX_NUMBER`]).
fn number(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// The most records or commits that one history can hold.
pub const MAX_NUMBER: usize = u32::MAX as usize;

#[cfg(test)]
mod tests;
