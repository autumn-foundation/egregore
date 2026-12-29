//! `blast_radius`: what a change of some code touches.
//!
//! The answer has two parts that never mix. The proven part follows links that
//! the resolver decided. The other part lists calls that the resolver could
//! not decide, such as `x.len()` on a value of an unknown type: each function
//! with that name is a guess. In a scan of this repository, guesses took about
//! 95% of the places in the old lists and pushed the proven callers out.
//!
//! A Rust call that only the text shows is no proof either. It links a function
//! to any `new` of its file. Python, TypeScript and Go have no resolver, so for
//! them the text is all there is, and the walk follows it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use crate::engine::store::pack::unpack_sites;
use crate::engine::store::read::{Arrow, Entry, EntryId, Stored, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, Store};
use crate::query::{
    BLAST_RADIUS_DEFAULT_DEPTH, BLAST_RADIUS_DISCLAIMER, BLAST_RADIUS_MAX_DEPTH,
    BLAST_RADIUS_TEST_DEPTH, CorpusMode,
};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::evidence::{Evidence, Judge};
use crate::engine::tools::handle::{self, Target, is_module};
use crate::engine::tools::known::Known;
use crate::engine::tools::row;
use crate::engine::tools::view::{View, id_of};

/// The most rows of one group.
const MOST_ROWS: usize = 200;
/// The most lines of a call that a row lists.
const MOST_LINES: usize = 20;

/// The `resolution` of a call that only the text shows.
const BY_TEXT: &str = "text_match";

/// The links that lead to the code that a change can break, and the group of
/// the rows that each one gives. The walk goes on from the symbols that it
/// finds, but not from an importing file.
const INWARD: [(EdgeLabel, Group); 5] = [
    (EdgeLabel::Calls, Group::Callers),
    (EdgeLabel::References, Group::Referencing),
    (EdgeLabel::Imports, Group::Referencing),
    (EdgeLabel::Implements, Group::Implementations),
    (EdgeLabel::Constructs, Group::Constructions),
];
/// The links that lead to the code that the changed code needs.
const OUTWARD: [(EdgeLabel, Group); 2] = [
    (EdgeLabel::Calls, Group::Callees),
    (EdgeLabel::Implements, Group::Implementations),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Callers,
    Callees,
    Referencing,
    Implementations,
    Containers,
    Constructions,
}

impl Group {
    const ALL: [Self; 6] = [
        Self::Callers,
        Self::Callees,
        Self::Referencing,
        Self::Implementations,
        Self::Containers,
        Self::Constructions,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Callers => "direct_callers",
            Self::Callees => "direct_callees",
            Self::Referencing => "referencing_files",
            Self::Implementations => "implementation_symbols",
            Self::Containers => "containing_context",
            Self::Constructions => "construction_sites",
        }
    }
}

/// One link from the walk to a node.
#[derive(Debug, Clone)]
struct Lead {
    other: EntryId,
    /// The node that the walk came from.
    from: EntryId,
    label: EdgeLabel,
    way: Way,
    hop: usize,
    stored: Option<Stored>,
}

/// A call that can mean several symbols, at one of them.
#[derive(Debug, Clone, Copy)]
struct Guess {
    /// The anchor.
    from: EntryId,
    /// How many symbols the call can mean. `None` when only the text shows the
    /// call.
    choices: Option<usize>,
    /// What speaks for it. Only the possible callers have it, because #800
    /// measured only them.
    evidence: Option<Evidence>,
}

impl Guess {
    /// The lowest comes first. With equal evidence, a guess between two symbols
    /// says more than one between hundreds.
    fn rank(self) -> (Option<Evidence>, usize) {
        (self.evidence, self.choices.unwrap_or(usize::MAX))
    }
}

/// The symbols at the other end of the undecided calls of a symbol, and how
/// many symbols each call can mean, as in [`Guess`].
type Possible = Rc<[(EntryId, Option<usize>)]>;

/// Nodes that several walks read.
type Nodes = Rc<[EntryId]>;

/// Rows of a group, cut, with the count of all of them.
struct Rows {
    rows: Vec<Value>,
    total: usize,
}

/// A question about the radius of a change.
#[derive(Debug, Clone, Copy)]
pub struct RadiusQuestion<'a> {
    /// The record ID, the full name or the path of the code that changes.
    pub handle: &'a str,
    /// How many links to follow. The answer clamps it to 1..=5.
    pub depth: Option<usize>,
    /// The repository, when the handle could be in several.
    pub repo: Option<&'a str>,
}

/// Answers `blast_radius`.
///
/// # Errors
///
/// When the store cannot be read.
pub fn blast_radius(store: &Store, question: &RadiusQuestion<'_>) -> Result<Value, ToolError> {
    let view = View::new(store)?;
    let scope = match handle::scope(&view, question.repo) {
        Ok(scope) => scope,
        Err(answer) => return Ok(answer),
    };
    let target = match handle::target(&view, question.handle.trim(), scope)? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let depth = question
        .depth
        .unwrap_or(BLAST_RADIUS_DEFAULT_DEPTH)
        .clamp(1, BLAST_RADIUS_MAX_DEPTH);
    let mut answer = Radius::new(&view, &target)?.answer(depth)?;
    answer["query"] = json!({ "handle": row::clean(question.handle) });
    answer["target_type"] = json!(target.kind);
    Ok(answer)
}

pub struct Radius<'v, 's> {
    view: &'v View<'s>,
    anchors: &'v [Entry],
    anchor_ids: BTreeSet<EntryId>,
    /// The anchors and the symbols inside a file or a module among them.
    seeds: BTreeSet<EntryId>,
    /// The proven callers of a symbol. The walks to the tests of a file cross
    /// the same symbols many times.
    callers: RefCell<HashMap<EntryId, Nodes>>,
    /// The possible callers of a symbol, for the same walks.
    possible_callers: RefCell<HashMap<EntryId, Possible>>,
    /// The symbols on the far side of a set of candidates. Many symbols of a
    /// file are in one set or call it.
    sets: RefCell<HashMap<(EntryId, Way), Nodes>>,
}

impl<'v, 's> Radius<'v, 's> {
    pub fn new(view: &'v View<'s>, target: &'v Target) -> Result<Self, ToolError> {
        let anchor_ids: BTreeSet<EntryId> = target.anchors.iter().map(Entry::id).collect();
        let mut seeds = anchor_ids.clone();
        for anchor in &target.anchors {
            if anchor.label == NodeLabel::File || is_module(anchor) {
                seeds.extend(handle::inside_of(view, anchor.id())?);
            }
        }
        Ok(Self {
            view,
            anchors: &target.anchors,
            anchor_ids,
            seeds,
            callers: RefCell::default(),
            possible_callers: RefCell::default(),
            sets: RefCell::default(),
        })
    }

    pub fn answer(&self, depth: usize) -> Result<Value, ToolError> {
        let walked = self.walk(depth)?;
        let mut radius: BTreeSet<EntryId> = self.seeds.clone();
        let mut code = json!({});
        let mut truncations = Vec::new();
        let mut shown = 0;
        let mut cut = |group: &str, rows: &Rows, depth: usize| {
            if rows.total > rows.rows.len() {
                truncations.push(json!({
                    "group": group,
                    "returned": rows.rows.len(),
                    "total": rows.total,
                    "depth": depth,
                }));
            }
        };
        for group in Group::ALL {
            let leads = walked.get(&group).map_or(&[][..], Vec::as_slice);
            let rows = self.leads(leads, &mut radius)?;
            shown += rows.rows.len();
            cut(group.name(), &rows, depth);
            code[group.name()] = json!(rows.rows);
        }
        let mut counts = json!({ "radius": radius.len(), "code": shown });
        for (name, way) in [
            ("possible_callers", Way::In),
            ("possible_callees", Way::Out),
        ] {
            let guesses = self.guesses(way)?;
            let rows = self.guess_rows(&guesses, way)?;
            cut(name, &rows, 1);
            counts[name] = json!(rows.total);
            code[name] = json!(rows.rows);
        }
        let outside = self.outside()?;
        cut("outside_names", &outside, 1);
        counts["outside_names"] = json!(outside.total);
        code["outside_names"] = json!(outside.rows);

        let (covering, untested) = self.tests()?;
        cut("covering_tests", &covering, BLAST_RADIUS_TEST_DEPTH);
        counts["tests"] = json!(covering.total);
        cut("untested_symbols", &untested, BLAST_RADIUS_TEST_DEPTH);
        counts["untested_symbols"] = json!(untested.total);
        let known = Known::about(self.view, &self.seeds, &radius)?;
        let mut few = |name: &str, rows: Vec<Value>| {
            let total = rows.len();
            let rows = rows.into_iter().take(MOST_ROWS).collect();
            let rows = Rows { rows, total };
            cut(name, &rows, 1);
            counts[name] = json!(total);
            rows.rows
        };
        let tasks = few("tasks", known.tasks);
        let runtime_failures = few("runtime_failures", known.attempts.runtime);
        let agent_failures = few("agent_failures", known.attempts.agent);
        let seen = known.errors.len() + known.spans.len();
        let mut runtime = few("runtime_errors", known.errors);
        runtime.extend(few("runtime_spans", known.spans));
        counts["runtime"] = json!(seen);
        let mut diagnostics = known.attempts.diagnostics;
        diagnostics.extend(truncations.iter().map(truncated));
        diagnostics.sort_by_key(Value::to_string);
        diagnostics.dedup();
        code["truncations"] = json!(truncations);

        let mut anchors = Vec::new();
        for anchor in self.anchors {
            anchors.push(row::handle(self.view, anchor)?);
        }
        Ok(json!({
            "ok": true,
            "anchors": anchors,
            "depth": depth,
            "disclaimer": BLAST_RADIUS_DISCLAIMER,
            "counts": counts,
            "code": code,
            "tests": { "covering": covering.rows, "untested_symbols": untested.rows },
            "project": { "status": known.project, "tasks": tasks },
            "history": {
                "runtime_failures": runtime_failures,
                "agent_failures": agent_failures,
            },
            "runtime": runtime,
            "diagnostics": diagnostics,
            "corpus_mode": CorpusMode::HeadAnchored.as_str(),
            "corpus_mode_source": "default",
            "corpus_disclaimer": CorpusMode::HeadAnchored.disclaimer(),
        }))
    }

    /// The nodes within `depth` proven links of the seeds, both ways, each
    /// link once at its smallest distance.
    fn walk(&self, depth: usize) -> Result<BTreeMap<Group, Vec<Lead>>, ToolError> {
        let store = self.view.store;
        let mut found: BTreeMap<Group, Vec<Lead>> = BTreeMap::new();
        let mut seen: BTreeSet<EntryId> = self.seeds.clone();
        let mut open: Vec<EntryId> = self.seeds.iter().copied().collect();
        for hop in 1..=depth {
            let mut next = Vec::new();
            for &from in &open {
                let inward = INWARD.iter().map(|link| (Way::In, *link));
                let outward = OUTWARD.iter().map(|link| (Way::Out, *link));
                for (way, (label, group)) in inward.chain(outward) {
                    for arrow in store.arrows(from, way, label)? {
                        if label == EdgeLabel::Calls && !self.is_call(from, &arrow)? {
                            continue;
                        }
                        if self.anchor_ids.contains(&arrow.other) {
                            continue;
                        }
                        found.entry(group).or_default().push(Lead {
                            other: arrow.other,
                            from,
                            label,
                            way,
                            hop,
                            stored: Some(arrow.stored),
                        });
                        let goes_on = label != EdgeLabel::Imports
                            && self.view.entry(arrow.other)?.label == NodeLabel::Symbol;
                        if goes_on && seen.insert(arrow.other) {
                            next.push(arrow.other);
                        }
                    }
                }
            }
            open = next;
        }
        found
            .entry(Group::Referencing)
            .or_default()
            .extend(self.importers()?);
        found.insert(Group::Containers, self.containers()?);
        Ok(found)
    }

    /// The code that imports a seed by its name. No rule says which symbol an
    /// import means when several have the name, so this is by name.
    fn importers(&self) -> Result<Vec<Lead>, ToolError> {
        let store = self.view.store;
        let mut found: BTreeMap<(EntryId, EntryId), Lead> = BTreeMap::new();
        for &seed in &self.seeds {
            for text in store.arrows(seed, Way::In, EdgeLabel::Mentions)? {
                if self.view.entry(text.other)?.label != NodeLabel::Import {
                    continue;
                }
                for arrow in store.arrows(text.other, Way::In, EdgeLabel::Imports)? {
                    if self.anchor_ids.contains(&arrow.other) {
                        continue;
                    }
                    // One import text can name several seeds.
                    found.entry((arrow.other, text.other)).or_insert(Lead {
                        other: arrow.other,
                        from: seed,
                        label: EdgeLabel::Imports,
                        way: Way::In,
                        hop: 1,
                        stored: Some(arrow.stored),
                    });
                }
            }
        }
        Ok(found.into_values().collect())
    }

    /// The file or module around each seed.
    fn containers(&self) -> Result<Vec<Lead>, ToolError> {
        let store = self.view.store;
        let mut found: BTreeMap<EntryId, Lead> = BTreeMap::new();
        for &seed in &self.seeds {
            let mut at = seed;
            // An owner such as an `impl` is not the answer: go on to its file.
            while let Some(above) = store.arrows(at, Way::In, EdgeLabel::Contains)?.pop() {
                let entry = self.view.entry(above.other)?;
                if entry.label == NodeLabel::File || is_module(&entry) {
                    found.entry(above.other).or_insert(Lead {
                        other: above.other,
                        from: seed,
                        label: EdgeLabel::Contains,
                        way: Way::In,
                        hop: 1,
                        stored: Some(above.stored),
                    });
                    break;
                }
                if entry.label != NodeLabel::Symbol {
                    break;
                }
                at = above.other;
            }
        }
        Ok(found.into_values().collect())
    }

    /// The best guess for each symbol at the other end of the calls of the
    /// seeds that nothing decided.
    fn guesses(&self, way: Way) -> Result<BTreeMap<EntryId, Guess>, ToolError> {
        let mut best: BTreeMap<EntryId, Guess> = BTreeMap::new();
        let mut judge = match way {
            Way::In => Some(Judge::new(self.view, &self.seeds)?),
            Way::Out => None,
        };
        for &from in &self.seeds {
            for &(other, choices) in self.possible(from, way)?.iter() {
                if self.seeds.contains(&other) {
                    continue;
                }
                let evidence = match &mut judge {
                    Some(judge) => Some(judge.evidence(other, from)?),
                    None => None,
                };
                let guess = Guess {
                    from,
                    choices,
                    evidence,
                };
                best.entry(other)
                    .and_modify(|best| {
                        if guess.rank() < best.rank() {
                            *best = guess;
                        }
                    })
                    .or_insert(guess);
            }
        }
        Ok(best)
    }

    /// The symbols at the other end of the calls of `from` that nothing
    /// decided. A proven call of the same two symbols is not here.
    fn possible(&self, from: EntryId, way: Way) -> Result<Possible, ToolError> {
        let store = self.view.store;
        let (to_set, from_set) = match way {
            Way::In => (EdgeLabel::Candidate, EdgeLabel::MayCall),
            Way::Out => (EdgeLabel::MayCall, EdgeLabel::Candidate),
        };
        let mut proven = BTreeSet::from([from]);
        let mut found = Vec::new();
        for arrow in store.arrows(from, way, EdgeLabel::Calls)? {
            if self.is_call(from, &arrow)? {
                proven.insert(arrow.other);
            } else {
                found.push((arrow.other, None));
            }
        }
        for set in store.arrows(from, way, to_set)? {
            let choices = store.degree(set.other, Way::Out, EdgeLabel::Candidate);
            let key = (set.other, way);
            let known = self.sets.borrow().get(&key).map(Rc::clone);
            let others = if let Some(others) = known {
                others
            } else {
                let others = store.arrows(set.other, way, from_set)?;
                let others: Rc<[_]> = others.into_iter().map(|arrow| arrow.other).collect();
                self.sets.borrow_mut().insert(key, Rc::clone(&others));
                others
            };
            found.extend(others.iter().map(|&other| (other, Some(choices))));
        }
        found.retain(|(other, _)| !proven.contains(other));
        Ok(found.into())
    }

    fn possible_callers(&self, of: EntryId) -> Result<Possible, ToolError> {
        if let Some(known) = self.possible_callers.borrow().get(&of) {
            return Ok(Rc::clone(known));
        }
        let found = self.possible(of, Way::In)?;
        self.possible_callers
            .borrow_mut()
            .insert(of, Rc::clone(&found));
        Ok(found)
    }

    /// The names with no definition in the repository that the seeds use.
    fn outside(&self) -> Result<Rows, ToolError> {
        let mut found: BTreeMap<EntryId, EntryId> = BTreeMap::new();
        for &seed in &self.seeds {
            for arrow in self
                .view
                .store
                .arrows(seed, Way::Out, EdgeLabel::UsesOutside)?
            {
                found.entry(arrow.other).or_insert(seed);
            }
        }
        let mut rows = Vec::new();
        for (&name, &seed) in &found {
            let entry = self.view.entry(name)?;
            let text = |property| entry.stored.text(property).map(row::clean);
            rows.push((text("name"), text("kind"), seed));
        }
        rows.sort();
        let total = rows.len();
        rows.truncate(MOST_ROWS);
        let mut shown = Vec::new();
        for (name, kind, seed) in rows {
            let anchor = id_of(&*self.view.entry(seed)?);
            shown.push(json!({ "name": name, "kind": kind, "anchor_id": anchor }));
        }
        Ok(Rows { rows: shown, total })
    }

    /// The rows of one group, nearest first, and their nodes added to
    /// `radius`.
    fn leads(&self, leads: &[Lead], radius: &mut BTreeSet<EntryId>) -> Result<Rows, ToolError> {
        let mut sorted = Vec::new();
        for lead in leads {
            let entry = self.view.entry(lead.other)?;
            let from = self.view.entry(lead.from)?;
            sorted.push((lead.hop, place_of(&entry), from.key().to_owned(), lead));
        }
        sorted.sort_by(|a, b| (a.0, &a.1, &a.2).cmp(&(b.0, &b.1, &b.2)));
        let total = sorted.len();
        let mut rows = Vec::new();
        for (.., lead) in sorted.into_iter().take(MOST_ROWS) {
            radius.insert(lead.other);
            rows.push(self.lead(lead)?);
        }
        Ok(Rows { rows, total })
    }

    fn guess_rows(&self, guesses: &BTreeMap<EntryId, Guess>, way: Way) -> Result<Rows, ToolError> {
        let mut sorted = Vec::new();
        for (&other, guess) in guesses {
            let entry = self.view.entry(other)?;
            sorted.push((guess.rank(), place_of(&entry), other, guess));
        }
        sorted.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let total = sorted.len();
        let mut rows = Vec::new();
        for (_, _, other, guess) in sorted.into_iter().take(MOST_ROWS) {
            let label = match guess.choices {
                Some(_) => EdgeLabel::MayCall,
                None => EdgeLabel::Calls,
            };
            let mut row = self.lead(&Lead {
                other,
                from: guess.from,
                label,
                way,
                hop: 1,
                stored: None,
            })?;
            if let Some(choices) = guess.choices {
                row["resolution"] = json!("ambiguous");
                row["choices"] = json!(choices);
            } else {
                row["resolution"] = json!(BY_TEXT);
            }
            if let Some(evidence) = guess.evidence {
                row["evidence"] = json!(evidence.name());
            }
            rows.push(row);
        }
        Ok(Rows { rows, total })
    }

    fn lead(&self, lead: &Lead) -> Result<Value, ToolError> {
        let (view, label) = (self.view, lead.label);
        let other = view.entry(lead.other)?;
        let from = view.entry(lead.from)?;
        let mut row = row::handle(view, &other)?;
        row["valid_time"] = json!(row::time(other.since));
        if let Some(kind) = other.stored.text("kind") {
            row["symbol_kind"] = json!(kind);
        }
        if let Some(language) = row::language(view, &other)? {
            row["language"] = json!(language);
        }
        row["relation"] = json!(label.name());
        row["direction"] = json!(match lead.way {
            Way::In => "inbound",
            Way::Out => "outbound",
        });
        let (source, target) = match lead.way {
            Way::In => (&other, &from),
            Way::Out => (&from, &other),
        };
        row["edge_record_id"] = json!(row::link_id(source, label, target));
        row["anchor_id"] = json!(id_of(&from));
        row["hop"] = json!(lead.hop);
        if let Some(stored) = &lead.stored {
            let sites = stored.bytes("sites");
            if label == EdgeLabel::Calls {
                row["resolution"] = json!(if sites.is_some() { "resolved" } else { BY_TEXT });
            }
            if let Some(sites) = sites
                && let Some(start) = view.span(source)?
            {
                let mut lines: Vec<u64> = unpack_sites(start, sites)?
                    .iter()
                    .map(|site| site.start_line)
                    .collect();
                lines.dedup();
                lines.truncate(MOST_LINES);
                row["site_lines"] = json!(lines);
            }
            if label == EdgeLabel::Constructs {
                row["e0063_risk"] = json!(stored.flag("exhaustive").unwrap_or(true));
            }
        }
        row["trust"] = json!("impact_lead");
        Ok(row)
    }

    /// Whether the walk follows a `CALLS` link of `from`. A link with no places
    /// comes from the text. It joins two symbols of one file, so the language
    /// of one is that of both.
    fn is_call(&self, from: EntryId, arrow: &Arrow) -> Result<bool, ToolError> {
        if arrow.stored.bytes("sites").is_some() {
            return Ok(true);
        }
        let language = row::language(self.view, &*self.view.entry(from)?)?;
        Ok(language.as_deref() != Some("rust"))
    }

    fn callers(&self, of: EntryId) -> Result<Rc<[EntryId]>, ToolError> {
        if let Some(known) = self.callers.borrow().get(&of) {
            return Ok(Rc::clone(known));
        }
        let mut found = Vec::new();
        for arrow in self.view.store.arrows(of, Way::In, EdgeLabel::Calls)? {
            if self.is_call(of, &arrow)? {
                found.push(arrow.other);
            }
        }
        let found: Rc<[EntryId]> = found.into();
        self.callers.borrow_mut().insert(of, Rc::clone(&found));
        Ok(found)
    }

    /// The nodes that reach a start through proven calls, with their distance.
    /// Each start has the distance that it begins with.
    fn reach(
        &self,
        starts: &BTreeMap<EntryId, usize>,
    ) -> Result<BTreeMap<EntryId, usize>, ToolError> {
        let mut found: BTreeMap<EntryId, usize> = BTreeMap::new();
        let mut open: Vec<EntryId> = Vec::new();
        for hop in 0..=BLAST_RADIUS_TEST_DEPTH {
            let new = starts.iter().filter(|(_, at)| **at == hop);
            open.extend(new.map(|(id, _)| *id));
            let mut next = Vec::new();
            for at in open {
                if found.contains_key(&at) {
                    continue;
                }
                found.insert(at, hop);
                if hop < BLAST_RADIUS_TEST_DEPTH {
                    next.extend(self.callers(at)?.iter().copied());
                }
            }
            open = next;
        }
        Ok(found)
    }

    /// The nodes that reach the starts of `proven` with one guess, which can be
    /// at any place on the way.
    fn reach_by_guess(
        &self,
        proven: &BTreeMap<EntryId, usize>,
    ) -> Result<BTreeMap<EntryId, usize>, ToolError> {
        let mut starts: BTreeMap<EntryId, usize> = BTreeMap::new();
        for (&at, &hop) in proven {
            if hop == BLAST_RADIUS_TEST_DEPTH {
                continue;
            }
            for &(caller, _) in self.possible_callers(at)?.iter() {
                let nearest = starts.entry(caller).or_insert(hop + 1);
                *nearest = (*nearest).min(hop + 1);
            }
        }
        self.reach(&starts)
    }

    fn is_test(&self, id: EntryId) -> Result<bool, ToolError> {
        Ok(self.view.entry(id)?.stored.text("role") == Some("test"))
    }

    /// The tests that reach each changed symbol, and the symbols that none
    /// reaches. A test that needs one guess is there too, marked, because a
    /// symbol with only such tests is not untested.
    fn tests(&self) -> Result<(Rows, Rows), ToolError> {
        // Proven first, then the nearest.
        let mut found = Vec::new();
        let mut reached: BTreeSet<EntryId> = BTreeSet::new();
        let mut symbols = Vec::new();
        for &seed in &self.seeds {
            let entry = self.view.entry(seed)?;
            if entry.label == NodeLabel::Symbol && !is_module(&entry) {
                symbols.push(entry);
            }
        }
        for symbol in &symbols {
            let symbol = symbol.id();
            let proven = self.reach(&BTreeMap::from([(symbol, 0)]))?;
            let guessed = self.reach_by_guess(&proven)?;
            let guessed = guessed.iter().filter(|(id, _)| !proven.contains_key(id));
            let ways = proven.iter().map(|way| (false, way));
            for (guess, (&id, &hop)) in ways.chain(guessed.map(|way| (true, way))) {
                if hop > 0 && self.is_test(id)? {
                    reached.insert(symbol);
                    let test = place_of(&*self.view.entry(id)?);
                    found.push((guess, hop, test, symbol, id));
                }
            }
        }
        found.sort();
        let total = found.len();
        let mut rows = Vec::new();
        for (guess, hop, _, symbol, test) in found.into_iter().take(MOST_ROWS) {
            let mut row = row::handle(self.view, &*self.view.entry(test)?)?;
            row["hop"] = json!(hop);
            row["anchor_id"] = json!(id_of(&*self.view.entry(symbol)?));
            row["path_resolution"] = json!(if guess { "ambiguous" } else { "resolved" });
            row["trust"] = json!("source_fact");
            rows.push(row);
        }
        let covering = Rows { rows, total };

        symbols.retain(|symbol| !reached.contains(&symbol.id()));
        symbols.sort_by_cached_key(|symbol| place_of(symbol));
        let total = symbols.len();
        let mut rows = Vec::new();
        for symbol in symbols.iter().take(MOST_ROWS) {
            rows.push(row::handle(self.view, symbol)?);
        }
        Ok((covering, Rows { rows, total }))
    }
}

/// The order of the rows at one distance.
fn place_of(entry: &Entry) -> (String, String, String) {
    let text = |name| entry.stored.text(name).unwrap_or_default().to_owned();
    (text("path"), text("name"), entry.key().to_owned())
}

/// The old answers name each cut in `diagnostics` too.
fn truncated(cut: &Value) -> Value {
    json!({
        "code": "neighborhood_truncated",
        "source_record_id": "",
        "target_handle": cut["group"],
        "relation": format!(
            "returned={} total={} depth={}",
            cut["returned"], cut["total"], cut["depth"]
        ),
        "target_domain": "",
    })
}
