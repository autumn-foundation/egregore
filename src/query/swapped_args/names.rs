//! Which parameter an argument is named like.
//!
//! A name is a set of words: `src_path` is `src` and `path`. How well an
//! argument fits a parameter is the share of the words of both that they have
//! in common, compared exactly in integers.

use std::cmp::Ordering;
use std::collections::BTreeSet;

/// How well the names of a swap fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SwapStrength {
    /// Each argument has exactly the name of the other's parameter.
    Exact,
    /// Each argument shares more words with the other's parameter than with
    /// its own.
    Partial,
    /// All they share is single letters, such as `a` and `b`.
    Letters,
}

impl SwapStrength {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Partial => "partial",
            Self::Letters => "letters",
        }
    }
}

/// What the names of two arguments say about their order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PairVerdict {
    /// Both fit the other's parameter better than their own.
    Swapped(SwapStrength),
    /// They pull in different directions, or say nothing.
    Unclear,
    /// Neither fits the other's parameter better, and one fits its own better.
    InOrder,
}

/// Words that say a function turns something around.
const REVERSALS: &[&str] = &[
    "backward",
    "backwards",
    "commutative",
    "commutes",
    "flip",
    "flipped",
    "inverse",
    "invert",
    "inverted",
    "mirror",
    "mirrored",
    "opposite",
    "rev",
    "reverse",
    "reversed",
    "swap",
    "swapped",
    "symmetric",
    "symmetrical",
    "symmetry",
    "transpose",
    "transposed",
    "undo",
];

/// The words of a `snake_case` name, in lower case.
fn words(name: &str) -> BTreeSet<String> {
    name.split('_')
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether the name of a function says that it turns something around.
pub(super) fn reverses_by_name(name: &str) -> bool {
    words(name)
        .iter()
        .any(|word| REVERSALS.contains(&word.as_str()))
}

/// How well an argument fits a parameter: `shared` of `all` words.
struct Fit {
    shared: usize,
    all: usize,
    /// Whether a shared word is longer than one letter.
    has_word: bool,
}

impl Fit {
    fn of(argument: Option<&str>, parameter: &str) -> Self {
        let (argument, parameter) = (words(argument.unwrap_or_default()), words(parameter));
        let shared: Vec<&String> = argument.intersection(&parameter).collect();
        Self {
            shared: shared.len(),
            // At least one, so that two empty names fit no better than others.
            all: argument.union(&parameter).count().max(1),
            has_word: shared.iter().any(|word| word.chars().nth(1).is_some()),
        }
    }

    fn cmp(&self, other: &Self) -> Ordering {
        (self.shared * other.all).cmp(&(other.shared * self.all))
    }

    const fn is_exact(&self) -> bool {
        self.shared == self.all
    }
}

/// Compares two arguments with the two parameters they are passed to.
pub(super) fn judge_pair(arguments: [Option<&str>; 2], parameters: [&str; 2]) -> PairVerdict {
    let own = [0, 1].map(|at| Fit::of(arguments[at], parameters[at]));
    let other = [0, 1].map(|at| Fit::of(arguments[at], parameters[1 - at]));
    match [0, 1].map(|at| other[at].cmp(&own[at])) {
        [Ordering::Greater, Ordering::Greater] => {
            PairVerdict::Swapped(if !other.iter().any(|fit| fit.has_word) {
                SwapStrength::Letters
            } else if other.iter().all(Fit::is_exact) {
                SwapStrength::Exact
            } else {
                SwapStrength::Partial
            })
        }
        [Ordering::Equal, Ordering::Equal] | [Ordering::Greater, _] | [_, Ordering::Greater] => {
            PairVerdict::Unclear
        }
        _ => PairVerdict::InOrder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SWAPPED: fn(SwapStrength) -> PairVerdict = PairVerdict::Swapped;

    #[test]
    fn both_arguments_must_fit_the_other_parameter_better() {
        for (arguments, parameters, expected) in [
            (["dst", "src"], ["src", "dst"], SWAPPED(SwapStrength::Exact)),
            (
                ["DST", "_src"],
                ["src", "dst"],
                SWAPPED(SwapStrength::Exact),
            ),
            (
                ["contiguity", "file_contiguity"],
                ["file_contiguity", "contiguity"],
                SWAPPED(SwapStrength::Exact),
            ),
            (
                ["head_commit", "base_commit"],
                ["base", "head"],
                SWAPPED(SwapStrength::Partial),
            ),
            (["b", "a"], ["a", "b"], SWAPPED(SwapStrength::Letters)),
            (["src", "dst"], ["src", "dst"], PairVerdict::InOrder),
            (["src", "other"], ["src", "dst"], PairVerdict::InOrder),
            // One name alone is no swap: `b, c` for `a, b` is a shift.
            (["b", "c"], ["a", "b"], PairVerdict::Unclear),
            (["dst", "dst"], ["src", "dst"], PairVerdict::Unclear),
            (["left", "right"], ["src", "dst"], PairVerdict::Unclear),
            // The next two of a row: 2 and 3 for 1 and 2.
            (
                ["shard_2", "shard_3"],
                ["shard_1", "shard_2"],
                PairVerdict::Unclear,
            ),
        ] {
            let found = judge_pair(arguments.map(Some), parameters);
            assert_eq!(found, expected, "{arguments:?} for {parameters:?}");
        }
    }

    #[test]
    fn an_argument_without_a_name_fits_nothing() {
        let parameters = ["src", "dst"];
        for (arguments, expected) in [
            ([None, None], PairVerdict::Unclear),
            ([Some("src"), None], PairVerdict::InOrder),
            ([None, Some("src")], PairVerdict::Unclear),
        ] {
            assert_eq!(judge_pair(arguments, parameters), expected);
        }
    }

    /// Exchanging the arguments exchanges the verdicts.
    #[test]
    fn a_swap_is_in_order_the_other_way_round() {
        let names = ["src", "dst", "src_path", "dst_path", "path", "a", "b", "_"];
        let every = || {
            names
                .iter()
                .flat_map(|a| names.iter().map(move |b| [*a, *b]))
        };
        let mut swaps = 0;
        for arguments in every() {
            for parameters in every() {
                let there = judge_pair(arguments.map(Some), parameters);
                let back = judge_pair([arguments[1], arguments[0]].map(Some), parameters);
                if matches!(there, PairVerdict::Swapped(_)) {
                    swaps += 1;
                    assert_eq!(back, PairVerdict::InOrder, "{arguments:?} {parameters:?}");
                }
            }
        }
        assert!(swaps > 0);
    }

    #[test]
    fn a_reversal_is_a_whole_word() {
        assert!(reverses_by_name("test_dot_product_symmetry"));
        assert!(!reverses_by_name("review_previous"));
    }
}
