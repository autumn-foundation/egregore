//! The review level and the size score: the pure core of `eg risk`.
//!
//! # Specification
//!
//! Let `P` be the production line counts of past changes and `n` the count of
//! this change. [`size_score`] is `floor(100 * |{p in P : p < n}| / |P|)`, so:
//!
//! * S1: it is in `0..=100`, and undefined for fewer than
//!   [`MIN_PAST_CHANGES`] past changes;
//! * S2: it never falls when `n` grows and `P` is fixed;
//! * S3: it does not depend on the order of `P`;
//! * S4: `n = 0` scores 0.
//!
//! [`review_level`] is the first match of high, unknown, elevated, low, so:
//!
//! * L1: a high rule is always `High`, whatever else is missing;
//! * L2: a missing input is never `Low` or `Elevated`;
//! * L3: adding a reason or raising the score never lowers the severity among
//!   the known levels (`Low < Elevated < High`).
//!
//! The input space of `review_level` is finite, so the tests check L1 to L3
//! for every input rather than for samples.

/// Past changes needed before a rank means anything (one step is 5 points).
pub const MIN_PAST_CHANGES: usize = 20;

/// The score at which size alone makes a change `High`.
pub const HIGH_SCORE: u8 = 90;

/// The score at which size alone makes a change `Elevated`.
pub const ELEVATED_SCORE: u8 = 70;

/// How closely to review a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewLevel {
    /// Nothing singled the change out.
    Low,
    /// Worth checking the listed reasons.
    Elevated,
    /// Split it or get a second reviewer.
    High,
    /// An input was missing, so no lower level can be claimed.
    Unknown,
}

impl ReviewLevel {
    /// Stable lowercase name used in the output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Elevated => "elevated",
            Self::High => "high",
            Self::Unknown => "unknown",
        }
    }

    /// The one next step the level asks for.
    #[must_use]
    pub const fn action(self) -> &'static str {
        match self {
            Self::Low => "Review as usual.",
            Self::Elevated => "Check the listed reasons and run the listed tests.",
            Self::High => "Split the change or get a second reviewer, and run the listed tests.",
            Self::Unknown => "Resolve the unknowns below, or review this as high.",
        }
    }
}

/// What [`review_level`] decides from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelInputs {
    /// The size score, or `None` when the history is too short to rank.
    pub score: Option<u8>,
    /// A repository rule marked `high` matched.
    pub high_rule: bool,
    /// An input needed for the answer could not be read.
    pub missing_input: bool,
    /// A reason other than size asks for a closer look.
    pub elevated_reason: bool,
}

/// Ranks `lines` against `past`: the whole percentage of past changes that
/// added fewer production lines. `None` below [`MIN_PAST_CHANGES`].
#[must_use]
pub fn size_score(lines: u64, past: &[u64]) -> Option<u8> {
    if past.len() < MIN_PAST_CHANGES {
        return None;
    }
    let smaller = past.iter().filter(|&&other| other < lines).count();
    u8::try_from(smaller * 100 / past.len()).ok()
}

/// The review level for `inputs`; the first matching rule wins.
#[must_use]
pub const fn review_level(inputs: LevelInputs) -> ReviewLevel {
    let (large, largish) = match inputs.score {
        Some(score) => (score >= HIGH_SCORE, score >= ELEVATED_SCORE),
        None => (false, false),
    };
    if inputs.high_rule || large {
        ReviewLevel::High
    } else if inputs.missing_input || inputs.score.is_none() {
        ReviewLevel::Unknown
    } else if largish || inputs.elevated_reason {
        ReviewLevel::Elevated
    } else {
        ReviewLevel::Low
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_input() -> Vec<LevelInputs> {
        let mut all = Vec::new();
        for score in std::iter::once(None).chain((0..=100).map(Some)) {
            for bits in 0..8u8 {
                all.push(LevelInputs {
                    score,
                    high_rule: bits & 1 != 0,
                    missing_input: bits & 2 != 0,
                    elevated_reason: bits & 4 != 0,
                });
            }
        }
        all
    }

    const fn severity(level: ReviewLevel) -> Option<u8> {
        match level {
            ReviewLevel::Low => Some(0),
            ReviewLevel::Elevated => Some(1),
            ReviewLevel::High => Some(2),
            ReviewLevel::Unknown => None,
        }
    }

    #[test]
    fn a_high_rule_is_always_high() {
        for inputs in every_input().into_iter().filter(|i| i.high_rule) {
            assert_eq!(review_level(inputs), ReviewLevel::High, "{inputs:?}");
        }
    }

    #[test]
    fn a_missing_input_never_reads_as_low_or_elevated() {
        for inputs in every_input() {
            if inputs.missing_input || inputs.score.is_none() {
                let level = review_level(inputs);
                assert!(
                    matches!(level, ReviewLevel::High | ReviewLevel::Unknown),
                    "{inputs:?} gave {level:?}"
                );
            }
        }
    }

    #[test]
    fn more_reasons_or_a_higher_score_never_lower_the_level() {
        for a in every_input() {
            for b in every_input() {
                let grows = a.score <= b.score
                    && a.high_rule <= b.high_rule
                    && a.elevated_reason <= b.elevated_reason;
                if let (true, Some(low), Some(high)) =
                    (grows, severity(review_level(a)), severity(review_level(b)))
                {
                    assert!(low <= high, "{a:?} -> {b:?}");
                }
            }
        }
    }

    #[test]
    fn the_cut_offs_are_inclusive() {
        let at = |score| {
            review_level(LevelInputs {
                score: Some(score),
                high_rule: false,
                missing_input: false,
                elevated_reason: false,
            })
        };
        assert_eq!(at(69), ReviewLevel::Low);
        assert_eq!(at(70), ReviewLevel::Elevated);
        assert_eq!(at(89), ReviewLevel::Elevated);
        assert_eq!(at(90), ReviewLevel::High);
    }

    /// A small deterministic generator (xorshift), so the properties run over
    /// many shapes of history without a new dependency.
    fn histories() -> Vec<Vec<u64>> {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        (0..200)
            .map(|round| {
                let len = MIN_PAST_CHANGES + usize::try_from(next() % 60).expect("small");
                // Few distinct values in half the rounds, so ties are common.
                let span = if round % 2 == 0 { 5 } else { 5_000 };
                (0..len).map(|_| next() % span).collect()
            })
            .collect()
    }

    #[test]
    fn the_score_is_bounded_monotone_and_order_free() {
        for past in histories() {
            let mut reversed = past.clone();
            reversed.reverse();
            let mut last = 0;
            for lines in (0..12).chain([100, 1_000, 4_999, 5_000, u64::MAX]) {
                let score = size_score(lines, &past).expect("long enough history");
                assert!(score <= 100 && score >= last);
                assert_eq!(Some(score), size_score(lines, &reversed));
                last = score;
            }
            assert_eq!(size_score(0, &past), Some(0));
            assert_eq!(last, 100, "larger than every past change");
        }
    }

    #[test]
    fn a_short_history_has_no_score() {
        let mut past = vec![1; MIN_PAST_CHANGES - 1];
        assert_eq!(size_score(10, &past), None);
        past.push(1);
        assert_eq!(size_score(10, &past), Some(100));
        assert_eq!(size_score(1, &past), Some(0), "a tie is not smaller");
    }
}
