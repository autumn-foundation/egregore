//! What each call of a tree means, with every guess said once.
//!
//! [`super::cross_file_call_records`] gives an unresolved call one edge to
//! each symbol that it can mean. In this repository that is 65% of all
//! records. [`tree_meanings`] walks the same call sites through the same rules
//! and names a [`CandidateSet`] instead (ADR `the-database-is-the-engine`,
//! section 2). Callers with the same possible targets share one set.

use std::collections::{BTreeMap, HashMap};

use super::{
    BlockLocalDefinitionFact, CallResolution, CallSiteFact, DefinitionFact, DefinitionIndex,
    FileFacts, MacroDefinitionFact, Meaning, SourceSpan, apply_crate_root_remap, construct_links,
    crate_root_id, is_free_function, is_method, names_an_outside_function,
    reassign_aux_helper_crate_roots, route_links, walk_file_calls,
};

/// Which symbols a set holds, as a rule where there is one.
///
/// A set with a rule keeps its identity when a symbol joins or leaves it, so a
/// new method `as_str` changes one set and none of its callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Breadth {
    /// Every method with the name.
    Methods,
    /// Every free function with the name.
    Functions,
    /// Every macro with the name.
    Macros,
    /// Exactly these symbols.
    These,
}

/// The symbols that one unresolved call can mean.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CandidateSet {
    /// The name that the call uses.
    pub name: String,
    /// The rule of the set.
    pub breadth: Breadth,
    /// The record IDs of the symbols, sorted. Never empty. The caller can be
    /// one of them, because other callers share the set.
    pub targets: Vec<String>,
}

impl CandidateSet {
    /// Whether the symbol with this record ID is one of the targets.
    #[must_use]
    pub fn has_target(&self, id: &str) -> bool {
        let found = self
            .targets
            .binary_search_by(|target| target.as_str().cmp(id));
        found.is_ok()
    }
}

/// How code uses a name that the repository does not define.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutsideKind {
    /// It calls the function `name`.
    Function,
    /// It calls the trait method `name`, and no type in the repository can be
    /// proven to answer.
    TraitMethod,
    /// It invokes the macro `name`.
    Macro,
}

/// A name that the repository does not define.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OutsideName {
    /// How code uses it.
    pub kind: OutsideKind,
    /// The name as the source writes it.
    pub name: String,
}

/// Where code makes a value of a type of the repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Construction {
    /// Whether one of the sites names every field, so a new field breaks it.
    pub exhaustive: bool,
    /// The sites, in source order.
    pub sites: Vec<SourceSpan>,
}

/// What the code of one file means. Each key starts with the record ID of the
/// symbol that holds the code. The sites are in source order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileMeanings {
    /// Proven calls: caller and target.
    pub calls: BTreeMap<(String, String), Vec<SourceSpan>>,
    /// Unresolved calls: caller and the place of the set in
    /// [`TreeMeanings::sets`].
    pub guesses: BTreeMap<(String, usize), Vec<SourceSpan>>,
    /// Uses of a name from outside.
    pub outside: BTreeMap<(String, OutsideName), Vec<SourceSpan>>,
    /// Values made: maker and type.
    pub constructs: BTreeMap<(String, String), Construction>,
    /// Routes: the symbol that registers it and the handler.
    pub routes: BTreeMap<(String, String), Vec<SourceSpan>>,
}

/// What the code of a tree means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeMeanings {
    /// Each distinct set, once.
    pub sets: Vec<CandidateSet>,
    /// By path. A file with nothing to say has no entry.
    pub files: BTreeMap<String, FileMeanings>,
}

/// Works out what the code of a tree means.
///
/// The rules are those of the record passes: a call is proven here exactly
/// when it gets a `resolved` edge there. Two things are said here and not
/// there. An invocation of a macro that the repository defines more than once
/// is a guess, not a use from outside. And a guess has its sites.
#[must_use]
pub fn tree_meanings(facts_by_file: &BTreeMap<String, FileFacts>) -> TreeMeanings {
    // The record passes use the same remap (issue #475).
    let remap = reassign_aux_helper_crate_roots(facts_by_file);
    let facts_by_file = &*apply_crate_root_remap(facts_by_file, &remap);
    let index = DefinitionIndex::build(facts_by_file, remap.clone());
    let macros = macros_by_name(facts_by_file);
    let mut sets = Sets::default();
    let mut files = BTreeMap::new();
    for (path, facts) in facts_by_file {
        let crate_root = remap
            .get(path)
            .cloned()
            .unwrap_or_else(|| crate_root_id(path));
        let mut file = FileMeanings::default();
        walk_file_calls(&index, facts, &crate_root, |call, name, meaning| {
            file.call(&index, &mut sets, call, name, &meaning);
        });
        file.macros(&macros, &mut sets, facts);
        if file != FileMeanings::default() {
            files.insert(path.clone(), file);
        }
    }
    for (path, links) in construct_links(facts_by_file, &remap) {
        let file: &mut FileMeanings = files.entry(path).or_default();
        for (ends, link) in links {
            let place = file.constructs.entry(ends).or_default();
            place.exhaustive = link.exhaustive;
            place.sites = link.sites;
        }
    }
    for (path, links) in route_links(facts_by_file, &remap, &index) {
        let file: &mut FileMeanings = files.entry(path).or_default();
        for (ends, link) in links {
            file.routes.insert(ends, link.sites);
        }
    }
    TreeMeanings {
        sets: sets.all,
        files,
    }
}

type MacrosByName<'facts> = BTreeMap<&'facts str, Vec<&'facts MacroDefinitionFact>>;

fn macros_by_name(facts_by_file: &BTreeMap<String, FileFacts>) -> MacrosByName<'_> {
    let mut macros = MacrosByName::new();
    for definition in facts_by_file.values().flat_map(|f| &f.macro_definitions) {
        macros
            .entry(definition.simple_name.as_str())
            .or_default()
            .push(definition);
    }
    macros
}

/// Every set so far, each one once.
#[derive(Debug, Default)]
struct Sets {
    all: Vec<CandidateSet>,
    /// The place of a set with a rule.
    by_rule: HashMap<(String, Breadth), usize>,
    /// The place of a set without one.
    by_targets: HashMap<Vec<String>, usize>,
}

impl Sets {
    fn place<'a>(
        &mut self,
        name: &str,
        breadth: Breadth,
        targets: impl Iterator<Item = &'a str>,
    ) -> usize {
        // The rule says which symbols they are, so nobody has to list them.
        if breadth != Breadth::These
            && let Some(place) = self.by_rule.get(&(name.to_owned(), breadth))
        {
            return *place;
        }
        let mut targets: Vec<String> = targets.map(str::to_owned).collect();
        targets.sort_unstable();
        targets.dedup();
        let new = self.all.len();
        let place = if breadth == Breadth::These {
            *self.by_targets.entry(targets.clone()).or_insert(new)
        } else {
            self.by_rule.insert((name.to_owned(), breadth), new);
            new
        };
        if place == new {
            self.all.push(CandidateSet {
                name: name.to_owned(),
                breadth,
                targets,
            });
        }
        place
    }
}

/// The rule that gives exactly `candidates`, which all have the name `name`.
fn breadth(index: &DefinitionIndex<'_>, name: &str, candidates: &[&DefinitionFact]) -> Breadth {
    let pool = index
        .by_simple_name
        .get(name)
        .map_or(&[][..], Vec::as_slice);
    // The candidates are a part of the pool, so the counts decide.
    let all = |rule: &dyn Fn(&DefinitionFact) -> bool| {
        candidates.iter().all(|d| rule(d))
            && pool.iter().filter(|d| rule(d)).count() == candidates.len()
    };
    if all(&is_method) {
        Breadth::Methods
    } else if all(&is_free_function) {
        Breadth::Functions
    } else {
        Breadth::These
    }
}

/// Adds a site, unless it is there. One site can be read twice, once in a
/// macro.
fn add_site(sites: &mut Vec<SourceSpan>, site: SourceSpan) {
    if !sites.contains(&site) {
        sites.push(site);
    }
}

impl FileMeanings {
    fn call(
        &mut self,
        index: &DefinitionIndex<'_>,
        sets: &mut Sets,
        call: &CallSiteFact,
        name: &str,
        meaning: &Meaning<'_, '_>,
    ) {
        match meaning {
            Meaning::Outside => {
                if names_an_outside_function(call, name) {
                    self.outside(call, OutsideKind::Function, call.callee_display.clone());
                }
            }
            Meaning::OutsideDispatch(trait_path) => {
                let name = format!("{trait_path}::{name}");
                self.outside(call, OutsideKind::TraitMethod, name);
            }
            Meaning::BlockLocal(definitions, CallResolution::Resolved) => {
                for definition in *definitions {
                    self.proven(call, &definition.id);
                }
            }
            Meaning::Definitions(definitions, CallResolution::Resolved) => {
                for definition in *definitions {
                    self.proven(call, &definition.id);
                }
            }
            Meaning::BlockLocal(definitions, _) => {
                let ids = definitions
                    .iter()
                    .map(|d: &&BlockLocalDefinitionFact| d.id.as_str());
                let place = sets.place(name, Breadth::These, ids);
                self.guess(call, place);
            }
            Meaning::Definitions(definitions, _) => {
                let ids = definitions.iter().map(|d| d.id.as_str());
                let place = sets.place(name, breadth(index, name, definitions), ids);
                self.guess(call, place);
            }
        }
    }

    fn proven(&mut self, call: &CallSiteFact, target: &str) {
        // A call of itself is no edge between symbols, as in the record pass.
        if target != call.caller_id {
            let ends = (call.caller_id.clone(), target.to_owned());
            add_site(self.calls.entry(ends).or_default(), call.span);
        }
    }

    fn guess(&mut self, call: &CallSiteFact, set: usize) {
        let ends = (call.caller_id.clone(), set);
        add_site(self.guesses.entry(ends).or_default(), call.span);
    }

    fn outside(&mut self, call: &CallSiteFact, kind: OutsideKind, name: String) {
        let ends = (call.caller_id.clone(), OutsideName { kind, name });
        add_site(self.outside.entry(ends).or_default(), call.span);
    }

    fn macros(&mut self, macros: &MacrosByName<'_>, sets: &mut Sets, facts: &FileFacts) {
        for site in &facts.macro_invocations {
            let caller = || site.caller_id.clone();
            let sites = match macros.get(site.simple_name.as_str()).map(Vec::as_slice) {
                None | Some([]) => {
                    let name = OutsideName {
                        kind: OutsideKind::Macro,
                        name: site.invocation_display.clone(),
                    };
                    self.outside.entry((caller(), name)).or_default()
                }
                Some([only]) => self.calls.entry((caller(), only.id.clone())).or_default(),
                Some(several) => {
                    let ids = several.iter().map(|d| d.id.as_str());
                    let place = sets.place(&site.simple_name, Breadth::Macros, ids);
                    self.guesses.entry((caller(), place)).or_default()
                }
            };
            add_site(sites, site.span);
        }
    }
}

#[cfg(test)]
mod tests;
