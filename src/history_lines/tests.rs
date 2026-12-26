//! Checks the specification of the module against a model that keeps every
//! commit's whole state, over random histories.

use std::collections::BTreeMap;

use rand::{Rng as _, SeedableRng as _, rngs::StdRng};

use super::*;

type State = BTreeMap<RecordNo, Content>;

const fn one(hash: u64) -> Content {
    Content { members: 1, hash }
}

/// One commit of a random history.
struct Step {
    parents: Vec<usize>,
    state: State,
}

/// A random history: branches, merges that take code from either side,
/// deletions, code that comes back, several roots.
fn random_history(rng: &mut StdRng, commits: usize) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let mut heads: Vec<usize> = Vec::new();
    for commit in 0..commits {
        let mut parents: Vec<usize> = Vec::new();
        if !steps.is_empty() && !rng.gen_bool(0.03) {
            let first = if rng.gen_bool(0.8) {
                heads[rng.gen_range(0..heads.len())]
            } else {
                rng.gen_range(0..steps.len())
            };
            parents.push(first);
            for _ in 0..rng.gen_range(0..3) {
                let other = heads[rng.gen_range(0..heads.len())];
                if rng.gen_bool(0.5) && !parents.contains(&other) {
                    parents.push(other);
                }
            }
        }
        let mut state = parents
            .first()
            .map(|&parent| steps[parent].state.clone())
            .unwrap_or_default();
        for &parent in parents.iter().skip(1) {
            for record in 0..24 {
                if rng.gen_bool(0.6) {
                    match steps[parent].state.get(&record) {
                        Some(&content) => state.insert(record, content),
                        None => state.remove(&record),
                    };
                }
            }
        }
        for _ in 0..rng.gen_range(0..5) {
            let record = rng.gen_range(0..24);
            if rng.gen_bool(0.3) {
                state.remove(&record);
            } else {
                state.insert(record, one(rng.gen_range(1..6)));
            }
        }
        heads.retain(|head| !parents.contains(head));
        heads.push(commit);
        steps.push(Step { parents, state });
    }
    steps
}

fn delta_between(from: Option<(CommitNo, &State)>, to: &State) -> Delta {
    let empty = State::new();
    let (number, old) = from.map_or((None, &empty), |(number, state)| (Some(number), state));
    Delta {
        from: number,
        changed: to
            .iter()
            .filter(|(record, content)| old.get(record) != Some(content))
            .map(|(&record, &content)| (record, content))
            .collect(),
        retired: old
            .keys()
            .filter(|record| !to.contains_key(record))
            .copied()
            .collect(),
    }
}

/// Writes `steps` in batches of random size, as repeated ingests do.
fn write(rng: &mut StdRng, steps: &[Step]) -> (HistoryLines, usize) {
    let names: Vec<String> = (0..steps.len()).map(|step| step.to_string()).collect();
    let mut lines = HistoryLines::default();
    let mut writes = 0;
    let mut start = 0;
    while start < steps.len() {
        let end = (start + rng.gen_range(1..12)).min(steps.len());
        let batch: Vec<(&str, Option<&str>)> = (start..end)
            .map(|step| {
                let parent = steps[step].parents.first();
                (
                    names[step].as_str(),
                    parent.map(|&parent| names[parent].as_str()),
                )
            })
            .collect();
        let of = |name: &str| name.parse::<CommitNo>().expect("a number");
        let stored = lines.len();
        let starts = assign_lines(&batch, |name| {
            ((of(name) as usize) < stored).then(|| lines.is_tip(of(name)))
        });
        for (step, name) in (start..end).zip(&names[start..end]) {
            let place = match starts[name.as_str()] {
                LineStart::Continues(parent) => Place::After(of(parent)),
                LineStart::Branches(parent) => Place::NewLine(Some(of(parent))),
                LineStart::Starts => Place::NewLine(None),
            };
            let from = step
                .checked_sub(1)
                .map(|before| (number(before), &steps[before].state));
            let delta = delta_between(from, &steps[step].state);
            let merged: Vec<CommitNo> = steps[step].parents[..]
                .iter()
                .skip(1)
                .map(|&parent| number(parent))
                .collect();
            let plan = lines.plan(place, &merged, &delta);
            writes += plan.writes.len();
            assert_eq!(lines.push(plan.place, plan.base, plan.writes), number(step));
        }
        start = end;
    }
    (lines, writes)
}

#[test]
fn every_commit_reads_back_whole_and_replays_exactly() {
    for seed in 0..300 {
        let mut rng = StdRng::seed_from_u64(seed);
        let steps = random_history(&mut rng, 40);
        let (lines, _) = write(&mut rng, &steps);
        for (commit, step) in (0..).zip(&steps) {
            for record in 0..24 {
                assert_eq!(
                    lines.at(commit, record).map(|(_, content)| content),
                    step.state.get(&record).copied(),
                    "seed {seed}, commit {commit}, record {record}"
                );
            }
            assert!(
                lines.base(commit).is_none_or(|base| base < commit),
                "seed {seed}: the base of {commit} is not earlier"
            );
            let before = commit.checked_sub(1);
            let expected = delta_between(
                before.map(|before| (before, &steps[before as usize].state)),
                &step.state,
            );
            let replayed = lines.delta(before, commit);
            assert_eq!(replayed.changed, expected.changed, "seed {seed}");
            assert_eq!(replayed.retired, expected.retired, "seed {seed}");
        }
    }
}

#[test]
fn a_record_left_out_of_the_difference_is_the_same_on_both_sides() {
    for seed in 0..60 {
        let mut rng = StdRng::seed_from_u64(seed);
        let steps = random_history(&mut rng, 30);
        let (lines, _) = write(&mut rng, &steps);
        for a in 0..steps.len() {
            for b in 0..steps.len() {
                let differ = lines.may_differ(Some(number(a)), Some(number(b)));
                for record in (0..24).filter(|record| !differ.contains(record)) {
                    assert_eq!(
                        steps[a].state.get(&record),
                        steps[b].state.get(&record),
                        "seed {seed}, commits {a} and {b}, record {record}"
                    );
                }
            }
        }
    }
}

/// Two branches that a replay visits in turn: the per-commit deltas write
/// each side's code again at every turn, the lines write each change once.
#[test]
fn branches_that_take_turns_write_each_change_once() {
    let mut steps = vec![Step {
        parents: Vec::new(),
        state: (0..100).map(|record| (record, one(1))).collect(),
    }];
    for turn in 1..=20_usize {
        let parent = turn.saturating_sub(2);
        let mut state = steps[parent].state.clone();
        state.insert(number(turn), one(2));
        steps.push(Step {
            parents: vec![parent],
            state,
        });
    }
    let (lines, writes) = write(&mut StdRng::seed_from_u64(1), &steps);
    assert_eq!(writes, 100 + 20);
    let deltas: usize = (1..=20)
        .map(|commit| {
            let delta = lines.delta(Some(commit - 1), commit);
            delta.changed.len() + delta.retired.len()
        })
        .sum();
    assert!(deltas > 200, "the deltas write {deltas}");
}

/// A branch that merges the main line writes only its own code: it rests on
/// the merged commit from there.
#[test]
fn a_branch_that_merges_newer_code_moves_its_base() {
    let mut lines = HistoryLines::default();
    let whole = |hash| {
        (0..100)
            .map(|record| (record, one(hash)))
            .collect::<State>()
    };
    let step = |lines: &mut HistoryLines, place, merged: &[CommitNo], from, to: &State| {
        let delta = delta_between(from, to);
        let plan = lines.plan(place, merged, &delta);
        let writes = plan.writes.len();
        lines.push(plan.place, plan.base, plan.writes);
        writes
    };
    let old = whole(1);
    assert_eq!(step(&mut lines, Place::NewLine(None), &[], None, &old), 100);
    let mut branch = old.clone();
    branch.insert(7, one(9));
    let from = Some((0, &old));
    assert_eq!(
        step(&mut lines, Place::NewLine(Some(0)), &[], from, &branch),
        1
    );
    let new = whole(2);
    let from = Some((1, &branch));
    assert_eq!(step(&mut lines, Place::After(0), &[], from, &new), 100);
    let mut merge = new.clone();
    merge.insert(7, one(9));
    let from = Some((2, &new));
    assert_eq!(step(&mut lines, Place::After(1), &[2], from, &merge), 0);
    assert_eq!(lines.base(3), Some(2));
    // What the branch read before the merge has not moved.
    assert_eq!(lines.at(1, 3).map(|(_, content)| content), Some(one(1)));
    assert_eq!(lines.at(3, 3).map(|(_, content)| content), Some(one(2)));
}

#[test]
fn a_deleted_record_that_comes_back_keeps_one_timeline() {
    let mut lines = HistoryLines::default();
    let first = lines.push(Place::NewLine(None), None, [(0, one(1))]);
    let second = lines.push(Place::After(first), None, [(0, Content::GONE)]);
    let third = lines.push(Place::After(second), None, [(0, one(1))]);
    assert_eq!(lines.at(first, 0), Some((first, one(1))));
    assert_eq!(lines.at(second, 0), None);
    assert_eq!(lines.at(third, 0), Some((third, one(1))));
    assert_eq!(lines.versions_of(0).count(), 3);
}

#[test]
fn the_path_down_from_the_newest_commit_is_one_line() {
    // main: a c e, with b merged into c and d merged into e.
    let batch = [
        ("a", None),
        ("b", Some("a")),
        ("c", Some("a")),
        ("d", Some("c")),
        ("e", Some("c")),
    ];
    let starts = assign_lines(&batch, |_| None);
    assert_eq!(starts["a"], LineStart::Starts);
    assert_eq!(starts["b"], LineStart::Branches("a"));
    assert_eq!(starts["c"], LineStart::Continues("a"));
    assert_eq!(starts["d"], LineStart::Branches("c"));
    assert_eq!(starts["e"], LineStart::Continues("c"));
}

#[test]
fn a_later_batch_continues_a_stored_line_only_from_its_last_commit() {
    let tip = |name: &str| match name {
        "tip" => Some(true),
        "older" => Some(false),
        _ => None,
    };
    let batch = [
        ("x", Some("older")),
        ("y", Some("tip")),
        ("z", Some("lost")),
    ];
    let starts = assign_lines(&batch, tip);
    assert_eq!(starts["x"], LineStart::Branches("older"));
    assert_eq!(starts["y"], LineStart::Continues("tip"));
    assert_eq!(starts["z"], LineStart::Starts);
}
