//! What call resolution says about the call pairs of one file (issue #134).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{BlockLocalDefinitionFact, CallResolution, CallSiteFact, DefinitionFact, SourceSpan};

/// The status of every same-file `(caller, target)` call pair, and the spans
/// of the `Resolved` call sites (issue #462).
///
/// An ambiguous call links to every method of its name, so N such calls and N
/// such methods make N × N pairs (issue #748). The per-file pass emits an edge
/// for few of them, so the pairs are not listed: a set of candidates is held
/// once, and each caller names the sets that it can mean.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SameFileCallResolutions {
    /// `(caller, target)` → the deduplicated spans of the `Resolved` sites.
    resolved: BTreeMap<(String, String), Vec<SourceSpan>>,
    /// Target → the candidate sets that hold it, ascending.
    sets_of: BTreeMap<String, Vec<usize>>,
    /// `(caller, candidate set)` of every ambiguous call. A set can hold the
    /// caller itself; [`Self::get`] knows that this is no pair.
    ambiguous: BTreeSet<(String, usize)>,
    /// How many candidate sets there are.
    sets: usize,
}

impl SameFileCallResolutions {
    /// Whether no call was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resolved.is_empty() && self.ambiguous.is_empty()
    }

    /// The strongest status of the pair and the spans of its `Resolved` sites,
    /// or `None` when no call site backs the pair.
    #[must_use]
    pub fn get(&self, caller: &str, target: &str) -> Option<(CallResolution, &[SourceSpan])> {
        if caller == target {
            return None;
        }
        let pair = (caller.to_owned(), target.to_owned());
        if let Some(spans) = self.resolved.get(&pair) {
            return Some((CallResolution::Resolved, spans));
        }
        let mut key = (pair.0, 0);
        self.sets_of
            .get(target)?
            .iter()
            .any(|set| {
                key.1 = *set;
                self.ambiguous.contains(&key)
            })
            .then_some((CallResolution::Ambiguous, &[]))
    }

    /// The callers of every recorded call.
    pub(super) fn callers(&self) -> impl Iterator<Item = &String> {
        self.resolved
            .keys()
            .map(|(caller, _)| caller)
            .chain(self.ambiguous.iter().map(|(caller, _)| caller))
    }

    /// Adds what `later`, a file after every file already merged, says.
    pub(super) fn merge(&mut self, later: Self) {
        for (pair, spans) in later.resolved {
            super::append_new_spans(self.resolved.entry(pair).or_default(), &spans);
        }
        let first = self.sets;
        for (target, sets) in later.sets_of {
            self.sets_of
                .entry(target)
                .or_default()
                .extend(sets.into_iter().map(|set| first + set));
        }
        self.ambiguous.extend(
            later
                .ambiguous
                .into_iter()
                .map(|(caller, set)| (caller, first + set)),
        );
        self.sets += later.sets;
    }

    /// Every pair with its status.
    #[cfg(test)]
    pub(super) fn pairs(&self) -> BTreeMap<(String, String), CallResolution> {
        let ambiguous = self.ambiguous.iter().flat_map(|(caller, set)| {
            self.sets_of
                .iter()
                .filter(move |(target, sets)| *target != caller && sets.contains(set))
                .map(|(target, _)| (caller.clone(), target.clone()))
        });
        ambiguous
            .map(|pair| (pair, CallResolution::Ambiguous))
            .chain(
                self.resolved
                    .keys()
                    .map(|pair| (pair.clone(), CallResolution::Resolved)),
            )
            .collect()
    }
}

/// A definition that a call can mean, of either kind.
pub(super) trait Target {
    fn id(&self) -> &str;
    fn path(&self) -> &str;
}

impl Target for DefinitionFact {
    fn id(&self) -> &str {
        &self.id
    }
    fn path(&self) -> &str {
        &self.repo_relative_path
    }
}

impl Target for BlockLocalDefinitionFact {
    fn id(&self) -> &str {
        &self.id
    }
    fn path(&self) -> &str {
        &self.repo_relative_path
    }
}

/// Collects the [`SameFileCallResolutions`] of one file.
#[derive(Debug)]
pub(super) struct SameFileRecorder<'a> {
    path: &'a str,
    /// Candidate set → its number. A definition is known by its address: the
    /// facts do not move during the walk, and the numbers follow the order of
    /// the calls, so no address reaches a result.
    numbers: HashMap<Vec<usize>, usize>,
    found: SameFileCallResolutions,
}

impl<'a> SameFileRecorder<'a> {
    pub(super) fn new(path: &'a str) -> Self {
        Self {
            path,
            numbers: HashMap::new(),
            found: SameFileCallResolutions::default(),
        }
    }

    /// Records the candidates of `call` that are in the caller's file.
    pub(super) fn record<T: Target>(
        &mut self,
        call: &CallSiteFact,
        candidates: &[&T],
        status: CallResolution,
    ) {
        let here = candidates
            .iter()
            .copied()
            .filter(|candidate| candidate.path() == self.path);
        if status == CallResolution::Resolved {
            for target in here.filter(|target| target.id() != call.caller_id) {
                let pair = (call.caller_id.clone(), target.id().to_owned());
                super::append_new_spans(self.found.resolved.entry(pair).or_default(), &[call.span]);
            }
            return;
        }
        let key: Vec<usize> = here
            .clone()
            .map(|target| std::ptr::from_ref(target) as usize)
            .collect();
        if key.is_empty() {
            return;
        }
        let set = *self.numbers.entry(key).or_insert_with(|| {
            let number = self.found.sets;
            self.found.sets += 1;
            for target in here {
                let sets = self
                    .found
                    .sets_of
                    .entry(target.id().to_owned())
                    .or_default();
                // Two facts can share an ID.
                if sets.last() != Some(&number) {
                    sets.push(number);
                }
            }
            number
        });
        self.found.ambiguous.insert((call.caller_id.clone(), set));
    }

    pub(super) fn finish(self) -> SameFileCallResolutions {
        self.found
    }
}

#[cfg(test)]
mod tests;
