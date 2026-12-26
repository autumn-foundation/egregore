//! `eg query call-habits`: functions that skip a call their peers always make.
//!
//! When nine of the ten functions that call `open_store` also call
//! `check_store`, the tenth is worth a look. Nobody wrote that rule down, but
//! the code states it, so this lane reads it out of the call graph and names
//! the functions that break it ("bugs as deviant behavior", Engler et al.,
//! SOSP 2001).
//!
//! A **habit** is a pair (anchor, companion): of the production functions that
//! call the anchor, at least `min_support`, and at least
//! `min_confidence_percent` of all of them, also call the companion. Every
//! other caller of the anchor breaks it. A break is explained, counted and
//! left out when the graph shows another way to the companion:
//!
//! - `delegated`: a function it calls makes the call;
//! - `named`: its body names the companion without a proven call (an ambiguous
//!   call, a function passed as a value, a macro argument);
//! - `covered_by_callers`: every known production caller makes the call.
//!
//! The rest are rows, strongest habit first. Strength is Laplace's rule of
//! succession, `(keepers + 1) / (callers + 2)`, so 19 of 20 outranks 5 of 6 and
//! two habits of equal share rank by their evidence. It is compared exactly in
//! integers; no float decides an order.
//!
//! Over a `scan-history` store the lane is HEAD-anchored per record, through
//! the same gate as `panic-reach`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use super::load_bearing::resolution_counts;
use super::near_clones::stored_body;
use super::panic_reach::{ReachGraph, is_test_symbol};
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, NodeKind, SourceSpan};

/// Default `--min-support`: functions that must keep a habit.
pub const CALL_HABITS_DEFAULT_MIN_SUPPORT: usize = 5;

/// Smallest accepted `--min-support`; one function is no habit.
pub const CALL_HABITS_LOWEST_MIN_SUPPORT: usize = 2;

/// Largest accepted `--min-support`.
pub const CALL_HABITS_HIGHEST_MIN_SUPPORT: usize = 100_000;

/// Default `--min-confidence`, in percent.
pub const CALL_HABITS_DEFAULT_MIN_CONFIDENCE: usize = 80;

/// Smallest accepted `--min-confidence`: a habit is what most callers do.
pub const CALL_HABITS_LOWEST_MIN_CONFIDENCE: usize = 50;

/// Largest accepted `--min-confidence`; at 100 nothing could break a habit.
pub const CALL_HABITS_HIGHEST_MIN_CONFIDENCE: usize = 99;

/// Default `--limit` for `eg query call-habits`.
pub const CALL_HABITS_DEFAULT_LIMIT: usize = 50;

/// Maximum accepted `--limit` for `eg query call-habits`.
pub const CALL_HABITS_MAX_LIMIT: usize = 1000;

/// Functions cited per row as keeping the habit.
const EXAMPLE_LIMIT: usize = 3;

/// The lane's standing disclaimer, carried on every answer.
pub const CALL_HABITS_DISCLAIMER: &str = "Leads, not proof: a row says most callers of one \
     function also call another and this one does not, not that it should. The difference may be \
     the whole point of the function. A function without a row is not proven right: calls the \
     resolver could not bind, calls into dependencies, and the order, arguments and conditions of \
     a call are outside this lane.";

const RANKING_BASIS: &str = "(keeper_count + 1) / (caller_count + 2) desc";
const TIE_BREAK: &str = "repo_relative_path asc, function start asc, symbol_name asc, record_id \
     asc, missing symbol_name asc, missing record_id asc";

/// Options for [`call_habits`].
#[derive(Debug, Clone, Copy)]
pub struct CallHabitsOptions<'a> {
    /// Restrict functions to one repository record ID.
    pub repo: Option<&'a str>,
    /// Report only functions under this repo-relative path prefix. Habits are
    /// still learned from every function.
    pub under: Option<&'a str>,
    /// Functions that must keep a habit.
    pub min_support: usize,
    /// Share of the anchor's callers that must keep a habit, in percent.
    pub min_confidence_percent: usize,
    /// Maximum rows returned.
    pub limit: usize,
}

impl Default for CallHabitsOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            under: None,
            min_support: CALL_HABITS_DEFAULT_MIN_SUPPORT,
            min_confidence_percent: CALL_HABITS_DEFAULT_MIN_CONFIDENCE,
            limit: CALL_HABITS_DEFAULT_LIMIT,
        }
    }
}

/// One cited function.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct CallHabitFunction {
    /// Stable record ID of the `Symbol`.
    pub record_id: String,
    /// Qualified name.
    pub symbol_name: String,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Source span.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
}

/// One function that breaks a habit.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct CallHabitRow {
    /// 1-based rank after the documented ordering.
    pub rank: usize,
    /// The function that breaks the habit.
    #[serde(flatten)]
    pub function: CallHabitFunction,
    /// The companion it does not call.
    pub missing: CallHabitFunction,
    /// The function it calls, whose other callers call `missing` too.
    pub anchor: CallHabitFunction,
    /// The `CALLS` edge from the function to the anchor.
    pub anchor_edge_record_id: String,
    /// Callers of the anchor that also call `missing`.
    pub keeper_count: usize,
    /// All production callers of the anchor.
    pub caller_count: usize,
    /// `keeper_count / caller_count` in per mille, rounded down.
    pub confidence_permille: usize,
    /// `(keeper_count + 1) / (caller_count + 2)` in per mille, rounded down.
    pub strength_permille: usize,
    /// Weaker habits, with other anchors, that miss the same call here.
    pub other_habit_count: usize,
    /// Up to three functions that keep the habit, same file first.
    pub keeper_examples: Vec<CallHabitFunction>,
    /// Whether the graph stores the body, so that the `named` check ran.
    pub body_read: bool,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Breaks left out because the graph shows another way to the companion.
#[derive(serde::Serialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExplainedBreaks {
    /// A function it calls makes the call.
    pub delegated: usize,
    /// Its body names the companion without a proven call.
    pub named: usize,
    /// Every known production caller makes the call.
    pub covered_by_callers: usize,
}

/// Deterministic call-habits report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct CallHabitsReport {
    /// Documented ranking basis.
    pub ranking_basis: &'static str,
    /// Documented stable tie-break chain.
    pub tie_break: &'static str,
    /// Functions that must keep a habit.
    pub min_support: usize,
    /// Share of the anchor's callers that must keep a habit, in percent.
    pub min_confidence_percent: usize,
    /// Production functions the habits were learned from.
    pub function_count: usize,
    /// Habits found, whatever `under` says.
    pub habit_count: usize,
    /// Of those, habits every caller of the anchor keeps.
    pub unbroken_habit_count: usize,
    /// Breaks in scope that another path to the companion explains.
    pub explained: ExplainedBreaks,
    /// Rows before truncation.
    pub total_row_count: usize,
    /// The limit applied.
    pub limit: usize,
    /// Whether `rows` was cut at `limit`.
    pub truncated: bool,
    /// The rows, strongest habit first.
    pub rows: Vec<CallHabitRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the call-habits lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum CallHabitsError {
    /// The graph holds no production function in scope.
    #[error("no production function or method in scope")]
    NoFunctions,
    /// `under` matches no production function's file.
    #[error("no production function under '{prefix}'")]
    ScopeNotFound {
        /// The prefix searched.
        prefix: String,
    },
    /// No pair of calls is common enough to be a habit.
    #[error(
        "no two functions are called together by at least {min_support} functions and \
         {min_confidence_percent}% of one's callers"
    )]
    NoHabits {
        /// See [`CallHabitsOptions::min_support`].
        min_support: usize,
        /// See [`CallHabitsOptions::min_confidence_percent`].
        min_confidence_percent: usize,
    },
    /// Habits exist, and no function in scope breaks one unexplained.
    #[error(
        "no function in scope breaks a call habit unexplained ({habit_count} habits, \
         {unbroken_habit_count} kept by every caller)"
    )]
    NoBrokenHabits {
        /// See [`CallHabitsReport::habit_count`].
        habit_count: usize,
        /// See [`CallHabitsReport::unbroken_habit_count`].
        unbroken_habit_count: usize,
        /// See [`CallHabitsReport::explained`].
        explained: ExplainedBreaks,
    },
}

impl CallHabitsError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoFunctions => "no_functions",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::NoHabits { .. } => "no_habits",
            Self::NoBrokenHabits { .. } => "no_broken_habits",
        }
    }
}

/// A production function, read from its `Symbol`.
struct Function<'a> {
    name: &'a str,
    path: &'a str,
    span: Option<SourceSpan>,
    body: Option<&'a str>,
}

impl<'a> Function<'a> {
    fn read(record: &'a GraphRecord) -> Option<Self> {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(symbol_kind),
            name: Some(name),
            repo_relative_path: Some(path),
            span,
            summary,
            ..
        } = record
        else {
            return None;
        };
        (matches!(symbol_kind.as_str(), "function" | "method") && !is_test_symbol(record)).then(
            || Self {
                name,
                path,
                span: *span,
                body: stored_body(summary),
            },
        )
    }

    fn cite(&self, id: &str) -> CallHabitFunction {
        CallHabitFunction {
            record_id: id.to_owned(),
            symbol_name: self.name.to_owned(),
            repo_relative_path: self.path.to_owned(),
            span: self.span,
        }
    }

    /// The last word of the qualified name, whatever joins the segments:
    /// `::` in Rust, `.` in Python, TypeScript and Go.
    fn leaf(&self) -> &'a str {
        words(self.name).next_back().unwrap_or(self.name)
    }

    /// Whether the body holds the companion's last name segment as a word.
    /// The stored body starts with the function's own signature, so its own
    /// name does not count once.
    fn names(&self, companion: &Self) -> bool {
        let word = companion.leaf();
        let own = usize::from(self.leaf() == word);
        self.body
            .is_some_and(|body| words(body).filter(|found| *found == word).count() > own)
    }
}

/// The identifier-like words of `text`, in order.
fn words(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

type Functions<'a> = BTreeMap<&'a str, Function<'a>>;

/// Proven calls between functions: caller -> callee -> smallest edge ID.
type Calls<'a> = BTreeMap<&'a str, BTreeMap<&'a str, &'a str>>;

/// Callers of each function.
type Callers<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

/// The current calls between `functions`, proven and possible. A function
/// that calls itself says nothing about a habit.
fn read_calls<'a>(
    records: &'a [GraphRecord],
    graph: &ReachGraph<'a, '_>,
    functions: &Functions<'a>,
) -> (Calls<'a>, BTreeSet<(&'a str, &'a str)>) {
    let mut calls: Calls<'a> = BTreeMap::new();
    let mut possible = BTreeSet::new();
    for (position, record) in records.iter().enumerate() {
        let GraphRecord::Edge {
            id,
            label: EdgeLabel::Calls,
            source,
            target,
            resolution,
            ..
        } = record
        else {
            continue;
        };
        let (id, source, target) = (id.as_str(), source.as_str(), target.as_str());
        let proven = resolution_counts(*resolution);
        if source == target
            || !(proven || *resolution == Some(CallResolution::Ambiguous))
            || !functions.contains_key(source)
            || !functions.contains_key(target)
            || !graph.current_edge(record, position)
        {
            continue;
        }
        if proven {
            calls
                .entry(source)
                .or_default()
                .entry(target)
                .and_modify(|edge| *edge = id.min(edge))
                .or_insert(id);
        } else {
            possible.insert((source, target));
        }
    }
    (calls, possible)
}

fn read_callers<'a>(calls: &Calls<'a>) -> Callers<'a> {
    let mut callers: Callers<'a> = BTreeMap::new();
    for (caller, callees) in calls {
        for callee in callees.keys() {
            callers.entry(callee).or_default().insert(caller);
        }
    }
    callers
}

fn makes_call(calls: &Calls<'_>, source: &str, target: &str) -> bool {
    calls
        .get(source)
        .is_some_and(|targets| targets.contains_key(target))
}

/// `keepers` of the `callers` functions that call `anchor` call `companion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Habit<'a> {
    anchor: &'a str,
    companion: &'a str,
    keepers: usize,
    callers: usize,
}

impl Habit<'_> {
    /// Compares `(keepers + 1) / (callers + 2)` exactly.
    fn cmp_strength(&self, other: &Self) -> Ordering {
        ((self.keepers + 1) * (other.callers + 2)).cmp(&((other.keepers + 1) * (self.callers + 2)))
    }

    const fn strength_permille(&self) -> usize {
        (self.keepers + 1) * 1000 / (self.callers + 2)
    }
}

/// Every habit in `calls`, in (anchor, companion) order.
///
/// An anchor that calls the companion itself makes no habit: its callers get
/// the companion either way.
fn learn_habits<'a>(
    calls: &Calls<'a>,
    callers: &Callers<'a>,
    min_support: usize,
    min_confidence_percent: usize,
) -> Vec<Habit<'a>> {
    let mut habits = Vec::new();
    for (anchor, anchor_callers) in callers {
        if anchor_callers.len() < min_support {
            continue;
        }
        let mut together: BTreeMap<&str, usize> = BTreeMap::new();
        for callee in anchor_callers
            .iter()
            .filter_map(|caller| calls.get(caller))
            .flat_map(BTreeMap::keys)
        {
            *together.entry(callee).or_default() += 1;
        }
        for (companion, keepers) in together {
            if companion != *anchor
                && keepers >= min_support
                && keepers * 100 >= min_confidence_percent * anchor_callers.len()
                && !makes_call(calls, anchor, companion)
            {
                habits.push(Habit {
                    anchor,
                    companion,
                    keepers,
                    callers: anchor_callers.len(),
                });
            }
        }
    }
    habits
}

/// The strongest habit behind one (function, missing companion) pair.
struct Break<'a> {
    habit: Habit<'a>,
    others: usize,
}

/// One break per (function, missing companion), under its strongest habit; an
/// equal one with a smaller anchor ID wins.
fn find_breaks<'a>(
    habits: &[Habit<'a>],
    calls: &Calls<'a>,
    callers: &Callers<'a>,
) -> BTreeMap<(&'a str, &'a str), Break<'a>> {
    let mut breaks: BTreeMap<(&str, &str), Break<'_>> = BTreeMap::new();
    for habit in habits.iter().filter(|habit| habit.keepers < habit.callers) {
        for function in callers.get(habit.anchor).into_iter().flatten() {
            if *function == habit.companion || makes_call(calls, function, habit.companion) {
                continue;
            }
            breaks
                .entry((function, habit.companion))
                .and_modify(|known| {
                    known.others += 1;
                    if habit.cmp_strength(&known.habit).is_gt() {
                        known.habit = *habit;
                    }
                })
                .or_insert(Break {
                    habit: *habit,
                    others: 0,
                });
        }
    }
    breaks
}

/// Up to [`EXAMPLE_LIMIT`] functions that keep `habit`, same file first.
fn keeper_examples(
    habit: &Habit<'_>,
    near: &str,
    functions: &Functions<'_>,
    calls: &Calls<'_>,
    callers: &Callers<'_>,
) -> Vec<CallHabitFunction> {
    let mut keepers: Vec<(&str, &Function<'_>)> = callers
        .get(habit.anchor)
        .into_iter()
        .flatten()
        .filter(|caller| makes_call(calls, caller, habit.companion))
        .filter_map(|caller| Some((*caller, functions.get(caller)?)))
        .collect();
    keepers.sort_by_key(|(id, function)| {
        let start = function.span.map(|span| span.start_byte);
        (function.path != near, function.path, start, *id)
    });
    keepers
        .into_iter()
        .take(EXAMPLE_LIMIT)
        .map(|(id, function)| function.cite(id))
        .collect()
}

/// Lists the functions that break a call habit.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`CallHabitsError`] for each typed absence.
pub fn call_habits(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &CallHabitsOptions<'_>,
) -> Result<CallHabitsReport, CallHabitsError> {
    let graph = ReachGraph::new(records, index);
    let functions: Functions<'_> = graph
        .nodes
        .iter()
        .filter(|(id, _)| {
            options
                .repo
                .is_none_or(|repo| index.owner_of(id) == Some(repo))
        })
        .filter_map(|(id, record)| Function::read(record).map(|function| (*id, function)))
        .collect();
    if functions.is_empty() {
        return Err(CallHabitsError::NoFunctions);
    }
    let in_scope = |path: &str| {
        options
            .under
            .is_none_or(|prefix| path_is_under_prefix(path, prefix))
    };
    if let Some(prefix) = options.under
        && !functions.values().any(|function| in_scope(function.path))
    {
        return Err(CallHabitsError::ScopeNotFound {
            prefix: prefix.to_owned(),
        });
    }

    let (calls, possible) = read_calls(records, &graph, &functions);
    let callers = read_callers(&calls);
    let habits = learn_habits(
        &calls,
        &callers,
        options.min_support,
        options.min_confidence_percent,
    );
    if habits.is_empty() {
        return Err(CallHabitsError::NoHabits {
            min_support: options.min_support,
            min_confidence_percent: options.min_confidence_percent,
        });
    }
    let unbroken_habit_count = habits
        .iter()
        .filter(|habit| habit.keepers == habit.callers)
        .count();

    let mut explained = ExplainedBreaks::default();
    let mut found: Vec<(Habit<'_>, CallHabitRow)> = Vec::new();
    for ((id, companion), broken) in find_breaks(&habits, &calls, &callers) {
        let habit = broken.habit;
        let (Some(function), Some(missing), Some(anchor), Some(own_calls)) = (
            functions.get(id),
            functions.get(companion),
            functions.get(habit.anchor),
            calls.get(id),
        ) else {
            continue;
        };
        if !in_scope(function.path) {
            continue;
        }
        if own_calls
            .keys()
            .any(|callee| makes_call(&calls, callee, companion))
        {
            explained.delegated += 1;
        } else if possible.contains(&(id, companion)) || function.names(missing) {
            explained.named += 1;
        } else if callers
            .get(id)
            .is_some_and(|known| known.iter().all(|c| makes_call(&calls, c, companion)))
        {
            explained.covered_by_callers += 1;
        } else {
            let row = CallHabitRow {
                rank: 0,
                function: function.cite(id),
                missing: missing.cite(companion),
                anchor: anchor.cite(habit.anchor),
                anchor_edge_record_id: own_calls
                    .get(habit.anchor)
                    .copied()
                    .unwrap_or_default()
                    .to_owned(),
                keeper_count: habit.keepers,
                caller_count: habit.callers,
                confidence_permille: habit.keepers * 1000 / habit.callers,
                strength_permille: habit.strength_permille(),
                other_habit_count: broken.others,
                keeper_examples: Vec::new(),
                body_read: function.body.is_some(),
                repository_id: index.owner_of(id).map(str::to_owned),
            };
            found.push((habit, row));
        }
    }
    if found.is_empty() {
        return Err(CallHabitsError::NoBrokenHabits {
            habit_count: habits.len(),
            unbroken_habit_count,
            explained,
        });
    }

    found.sort_by(|(a_habit, a), (b_habit, b)| {
        b_habit
            .cmp_strength(a_habit)
            .then_with(|| order_key(a).cmp(&order_key(b)))
    });
    let total_row_count = found.len();
    found.truncate(options.limit);
    let rows: Vec<CallHabitRow> = found
        .into_iter()
        .enumerate()
        .map(|(position, (habit, mut row))| {
            row.rank = position + 1;
            let near = &row.function.repo_relative_path;
            row.keeper_examples = keeper_examples(&habit, near, &functions, &calls, &callers);
            row
        })
        .collect();
    Ok(CallHabitsReport {
        ranking_basis: RANKING_BASIS,
        tie_break: TIE_BREAK,
        min_support: options.min_support,
        min_confidence_percent: options.min_confidence_percent,
        function_count: functions.len(),
        habit_count: habits.len(),
        unbroken_habit_count,
        explained,
        total_row_count,
        limit: options.limit,
        truncated: total_row_count > rows.len(),
        rows,
        corpus_mode: "head_anchored",
        disclaimer: CALL_HABITS_DISCLAIMER,
    })
}

/// [`TIE_BREAK`], as a key.
fn order_key(row: &CallHabitRow) -> (&str, Option<usize>, &str, &str, &str, &str) {
    (
        &row.function.repo_relative_path,
        row.function.span.map(|span| span.start_byte),
        &row.function.symbol_name,
        &row.function.record_id,
        &row.missing.symbol_name,
        &row.missing.record_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 9] = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];

    /// Call graphs from a fixed xorshift stream, dense enough to form habits.
    fn random_calls(seed: u64) -> Calls<'static> {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut calls: Calls<'static> = BTreeMap::new();
        for caller in NAMES {
            for callee in NAMES {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                if caller != callee && state % 10 < 6 {
                    calls.entry(caller).or_default().insert(callee, "edge");
                }
            }
        }
        calls
    }

    /// The definition, read off directly: no early exit, no shared counting.
    fn habits_by_definition(
        calls: &Calls<'static>,
        support: usize,
        percent: usize,
    ) -> Vec<Habit<'static>> {
        let mut habits = Vec::new();
        for anchor in NAMES {
            for companion in NAMES {
                let callers: Vec<_> = NAMES
                    .into_iter()
                    .filter(|f| makes_call(calls, f, anchor))
                    .collect();
                let keepers = callers
                    .iter()
                    .filter(|f| makes_call(calls, f, companion))
                    .count();
                if anchor != companion
                    && !makes_call(calls, anchor, companion)
                    && keepers >= support
                    && keepers * 100 >= percent * callers.len()
                {
                    habits.push(Habit {
                        anchor,
                        companion,
                        keepers,
                        callers: callers.len(),
                    });
                }
            }
        }
        habits
    }

    #[test]
    fn habits_and_breaks_match_their_definition_on_random_graphs() {
        let (mut habit_total, mut break_total) = (0, 0);
        for seed in 1..400 {
            let calls = random_calls(seed);
            let callers = read_callers(&calls);
            for (support, percent) in [(2, 50), (3, 60), (4, 80)] {
                let habits = learn_habits(&calls, &callers, support, percent);
                assert_eq!(habits, habits_by_definition(&calls, support, percent));
                habit_total += habits.len();
                let breaks = find_breaks(&habits, &calls, &callers);
                break_total += breaks.len();
                for function in NAMES {
                    for companion in NAMES {
                        let broken: Vec<_> = habits
                            .iter()
                            .filter(|h| {
                                h.companion == companion
                                    && function != companion
                                    && makes_call(&calls, function, h.anchor)
                                    && !makes_call(&calls, function, companion)
                            })
                            .collect();
                        let found = breaks.get(&(function, companion));
                        assert_eq!(
                            found.map(|b| b.others + 1),
                            (!broken.is_empty()).then_some(broken.len())
                        );
                        if let Some(found) = found {
                            assert!(broken.contains(&&found.habit));
                            assert!(broken.iter().all(|h| h.cmp_strength(&found.habit).is_le()));
                        }
                    }
                }
            }
        }
        assert!(
            habit_total > 1000 && break_total > 1000,
            "{habit_total} {break_total}"
        );
    }

    #[test]
    fn more_evidence_is_stronger_at_an_equal_share() {
        let habit = |keepers, callers| Habit {
            anchor: "a",
            companion: "b",
            keepers,
            callers,
        };
        assert!(habit(50, 60).cmp_strength(&habit(5, 6)).is_gt());
        assert!(habit(19, 20).cmp_strength(&habit(5, 6)).is_gt());
        assert!(habit(5, 6).cmp_strength(&habit(5, 6)).is_eq());
        assert_eq!(habit(5, 6).strength_permille(), 750);
    }

    #[test]
    fn a_name_counts_as_a_word_and_not_as_the_functions_own() {
        let function = |name, body| Function {
            name,
            path: "src/lib.rs",
            span: None,
            body: Some(body),
        };
        let check = function("store::check", "");
        assert!(function("odd", "fn odd(){run(check)}").names(&check));
        assert!(!function("odd", "fn odd(){recheck();check_all()}").names(&check));
        assert!(!function("odd::check", "fn check(){run()}").names(&check));
        assert!(function("odd::check", "fn check(){run(super::check)}").names(&check));
    }
}
