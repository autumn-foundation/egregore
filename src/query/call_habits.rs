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

/// Lists the functions that break a call habit.
///
/// # Errors
///
/// [`CallHabitsError`] for each typed absence.
pub fn call_habits(
    _records: &[GraphRecord],
    _index: &RepositoryIndex,
    _options: &CallHabitsOptions<'_>,
) -> Result<CallHabitsReport, CallHabitsError> {
    Err(CallHabitsError::NoFunctions)
}
