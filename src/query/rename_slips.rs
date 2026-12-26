//! `eg query rename-slips`: the one name a copy-paste forgot to rename.
//!
//! When a function is copied and its variables renamed, the classic bug is
//! the occurrence that was missed: the copy says `right` four times and
//! `left` once, where the original said `left` all five times. CP-Miner
//! (Li et al., OSDI 2004) found real Linux and FreeBSD bugs this way. This
//! lane runs that check over facts the graph already holds: every Rust
//! `Symbol` summary carries its comment-stripped body (#206).
//!
//! How a slip is found, all deterministic:
//!
//! 1. Each live Rust `function` / `method` body in scope (the same corpus as
//!    `eg query near-clones`) is re-tokenized with Tree-sitter into leaf
//!    tokens. Identifiers abstract to `$id` and literals to `$lit`, while
//!    each token keeps its verbatim text.
//! 2. Bodies whose ABSTRACT token sequences are equal form a clone group:
//!    the same code shape, different names. Token `i` of one member lines up
//!    with token `i` of every other member, with no alignment heuristic.
//! 3. For each ordered pair `(source, suspect)` in a group, every identifier
//!    `x` of the source is mapped to the suspect identifiers at its aligned
//!    positions. When one target `y` holds a strict majority of at least two
//!    positions, every position mapping to something else is a slip in the
//!    suspect: it says `found` where its own consistent renaming says `y`.
//! 4. Slips are merged per `(suspect, token)` across sources. A slip seen
//!    from every other member of a big group is the strongest lead.
//!
//! Only tokens whose text is a plain ASCII Rust identifier (optionally
//! `r#`-prefixed, at most 128 bytes) are ever mapped or emitted. No other
//! body text, and no literal, leaves this module.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use tree_sitter::{Node, Parser, TreeCursor};

use super::RepositoryIndex;
use super::near_clones::{
    ID_TOKEN, LIT_TOKEN, LiveBodies, NearCloneMember, NearClonesError, is_identifier_kind,
    is_literal_kind, live_rust_function_bodies, rust_parser,
};
use crate::ir::GraphRecord;
use crate::languages::common::for_each_child;

/// Default cap on returned slips.
pub const RENAME_SLIPS_DEFAULT_LIMIT: usize = 50;

/// Largest accepted `--limit`.
pub const RENAME_SLIPS_MAX_LIMIT: usize = 500;

/// Default token floor: shorter bodies are skipped.
pub const RENAME_SLIPS_DEFAULT_MIN_TOKENS: usize = 40;

/// Longest identifier text the lane maps or emits, in bytes.
pub const RENAME_SLIPS_MAX_IDENTIFIER_BYTES: usize = 128;

/// Marker for the well-formed empty answer.
pub const RENAME_SLIPS_EMPTY_REASON: &str = "no_rename_slips";

/// Standing disclaimer on every answer.
pub const RENAME_SLIPS_DISCLAIMER: &str = "Leads, not proof: a slip is a position where a \
     copied function's identifier breaks the renaming it follows everywhere else, measured \
     against bodies with the same token shape. It can be a missed rename (a bug) or a \
     deliberate difference. `token_index` and `found_occurrence` locate it inside the cited \
     span; read the code before changing it.";

/// Options for [`rename_slips`].
#[derive(Debug, Clone, Copy)]
pub struct RenameSlipsOptions<'a> {
    /// Keep only symbols owned by this repository.
    pub repo_scope: Option<&'a str>,
    /// Keep only symbols whose path is at or under this repo-relative prefix.
    pub under: Option<&'a str>,
    /// Skip bodies with fewer tokens than this.
    pub min_tokens: usize,
    /// Keep only slips seen from at least this many other group members.
    pub min_corroboration: usize,
    /// Maximum slips returned.
    pub limit: usize,
}

impl Default for RenameSlipsOptions<'_> {
    fn default() -> Self {
        Self {
            repo_scope: None,
            under: None,
            min_tokens: RENAME_SLIPS_DEFAULT_MIN_TOKENS,
            min_corroboration: 1,
            limit: RENAME_SLIPS_DEFAULT_LIMIT,
        }
    }
}

/// One suspected missed rename.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct RenameSlip {
    /// 1-based rank in the ordered answer.
    pub rank: usize,
    /// The member whose identifier breaks its own renaming.
    pub suspect: NearCloneMember,
    /// 0-based index of the slipped token among the body's Tree-sitter leaf
    /// tokens.
    pub token_index: usize,
    /// The identifier the suspect has at `token_index`.
    pub found_identifier: String,
    /// Which occurrence of that entity in the suspect body this is (1-based,
    /// in token order).
    pub found_occurrence: usize,
    /// How many times `found_identifier` occurs in the suspect body as the
    /// same entity: same role (local, field, type, declared name, macro, path
    /// segment) and, for a local, the same binding.
    pub found_occurrence_count: usize,
    /// The identifier the suspect's renaming predicts here.
    pub expected_identifier: String,
    /// Aligned positions where the suspect follows that renaming (the
    /// majority that makes this position the odd one out), from the source
    /// with the strongest majority.
    pub expected_occurrences: usize,
    /// All aligned positions of the source identifier, majority and slips.
    pub aligned_occurrences: usize,
    /// Other group members whose renaming flags this position.
    pub corroborating_member_count: usize,
    /// Record IDs of those members, ascending.
    pub corroborating_record_ids: Vec<String>,
    /// Members in the suspect's clone group, the suspect included.
    pub group_size: usize,
    /// Token index of another position in the same suspect that exchanges
    /// the two names (`found` and `expected` swapped): the pair reads as a
    /// deliberate argument swap more often than a missed rename. The other
    /// position may itself fall short of a strict majority and so not be
    /// listed. Absent when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reciprocal_token_index: Option<usize>,
}

/// The answer of `eg query rename-slips`.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct RenameSlips {
    /// Standing disclaimer: rows are leads, never proof.
    pub disclaimer: &'static str,
    /// Token floor applied.
    pub min_tokens: usize,
    /// Corroboration floor applied.
    pub min_corroboration: usize,
    /// Live Rust function/method symbols in scope that were tokenized.
    pub compared_symbol_count: usize,
    /// In-scope symbols skipped for having fewer than `min_tokens` tokens.
    pub skipped_small_symbol_count: usize,
    /// In-scope symbols skipped because the summary carries no usable body.
    pub skipped_without_body_count: usize,
    /// Groups of at least two bodies with equal abstract token sequences
    /// whose verbatim text differs somewhere.
    pub clone_group_count: usize,
    /// Symbols in those groups.
    pub grouped_symbol_count: usize,
    /// Slips before truncation.
    pub total_slip_count: usize,
    /// Slips returned.
    pub returned_slip_count: usize,
    /// Whether `limit` cut the slip list. Never silent.
    pub truncated: bool,
    /// `"no_rename_slips"` when nothing qualified: a well-formed empty
    /// answer, never an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_reason: Option<&'static str>,
    /// Slips ordered by corroboration desc, slips without a reciprocal
    /// first, expected occurrences desc, group size desc, then suspect record
    /// ID and token index asc.
    pub slips: Vec<RenameSlip>,
}

/// The syntactic role of an identifier token.
///
/// A name is only ever mapped to a name of the same role: a local `output`
/// and a method `.output()` share text, not identity, and conflating them
/// would invent slips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdentifierRole {
    /// A local, parameter, or other plain value name.
    Local,
    /// A field or method name (`field_identifier`).
    Field,
    /// A type name (`type_identifier`).
    Type,
    /// The name an item declares (`fn name`, `struct Name`, ...).
    Declared,
    /// A macro name (`format!`).
    Macro,
    /// A segment of a `a::b` path.
    PathSegment,
}

/// One leaf token with its abstract form and verbatim text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlignedToken<'b> {
    /// `$id`, `$lit`, or the token text itself.
    pub abstract_form: &'b str,
    /// The verbatim token text (a whole literal for `$lit`).
    pub text: &'b str,
    /// The role of an identifier token; `None` for every other token.
    pub role: Option<IdentifierRole>,
    /// Which binding of a local name this token refers to: 0 for a name
    /// from outside the body (and for every non-local token), then 1, 2, ...
    /// for each `let`/parameter/pattern that (re)binds it.
    pub binding: u32,
}

impl AlignedToken<'_> {
    /// The entity key (role, verbatim text, binding) when this token is a
    /// mappable identifier.
    fn identifier(&self) -> Option<(IdentifierRole, &str, u32)> {
        let role = self.role?;
        is_plain_identifier(self.text).then_some((role, self.text, self.binding))
    }
}

/// The kinds of the siblings right before and right after a node.
type SiblingKinds = (Option<&'static str>, Option<&'static str>);

/// The role of an identifier leaf, from its kind, its parent and, inside a
/// macro's token tree, its `siblings`.
fn identifier_role(
    node: Node<'_>,
    kind: &str,
    parent: Option<Node<'_>>,
    siblings: impl FnOnce() -> SiblingKinds,
) -> IdentifierRole {
    match kind {
        "field_identifier" => return IdentifierRole::Field,
        "type_identifier" => return IdentifierRole::Type,
        _ => {}
    }
    let Some(parent) = parent else {
        return IdentifierRole::Local;
    };
    let is_field = |field: &str| {
        parent
            .child_by_field_name(field)
            .is_some_and(|child| child.id() == node.id())
    };
    // Inside a macro's token tree every name is a bare `identifier`; the
    // neighbouring tokens still tell a field (`.x`), a path segment (`::x`,
    // `x::`) and a macro name (`x!`) from a value name.
    if parent.kind() == "token_tree" {
        return match siblings() {
            (Some("."), _) => IdentifierRole::Field,
            (Some("::"), _) | (_, Some("::")) => IdentifierRole::PathSegment,
            (_, Some("!")) => IdentifierRole::Macro,
            _ => IdentifierRole::Local,
        };
    }
    match parent.kind() {
        "scoped_identifier" | "scoped_type_identifier" | "scoped_use_list" => {
            IdentifierRole::PathSegment
        }
        "macro_invocation" if is_field("macro") => IdentifierRole::Macro,
        // `Foo { x }` in a pattern binds the local `x`.
        "field_pattern" => IdentifierRole::Local,
        "macro_definition" => IdentifierRole::Declared,
        _ if is_field("name") => IdentifierRole::Declared,
        _ => IdentifierRole::Local,
    }
}

/// Whether `text` is a plain ASCII Rust identifier (`r#` allowed), at most
/// [`RENAME_SLIPS_MAX_IDENTIFIER_BYTES`] long: the only text this lane emits.
#[must_use]
pub fn is_plain_identifier(text: &str) -> bool {
    if text.is_empty() || text.len() > RENAME_SLIPS_MAX_IDENTIFIER_BYTES {
        return false;
    }
    let core = text.strip_prefix("r#").unwrap_or(text);
    let mut chars = core.chars();
    // A bare `_` (or `__`) is a wildcard, not a name.
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && core.bytes().any(|b| b != b'_')
}

/// Tree-sitter leaf tokens of a Rust body, each with its abstract form.
///
/// The abstract forms equal `body_tokens(parser, body, true)` exactly; a
/// literal is one token in both views. Returns `None` when the parser cannot
/// produce a tree.
#[must_use]
pub fn aligned_tokens<'b>(parser: &mut Parser, body: &'b str) -> Option<Vec<AlignedToken<'b>>> {
    let tree = parser.parse(body, None)?;
    let mut walker = Walker {
        body,
        out: Vec::new(),
        minted: HashMap::new(),
        active: HashMap::new(),
        pending: Vec::new(),
    };
    walker.walk(&mut tree.walk(), None, &mut Vec::new());
    Some(walker.out)
}

/// When a new local binding starts to shadow the name.
#[derive(Debug, Clone, Copy)]
enum Activation {
    /// At once (parameters, closure and `match` patterns).
    Now,
    /// After this byte: the end of a `let` statement (`let x = f(x);` reads
    /// the OLD `x` on its right-hand side), of a `for` iterator, or of an
    /// `if let` / `while let` scrutinee.
    After(usize),
}

/// Whether this identifier leaf introduces a local binding, and when the
/// binding takes effect. Walks up through nested patterns; `ancestors` runs
/// from the root of the body down to the leaf's parent.
fn binding_site(node: Node<'_>, ancestors: &[Node<'_>]) -> Option<Activation> {
    let mut child = node;
    for &parent in ancestors.iter().rev() {
        let in_field = |field: &str| {
            parent
                .child_by_field_name(field)
                .is_some_and(|n| n.id() == child.id())
        };
        match parent.kind() {
            "let_declaration" => {
                return in_field("pattern").then(|| Activation::After(parent.end_byte()));
            }
            "parameter" => return in_field("pattern").then_some(Activation::Now),
            // `for x in x` and `if let Some(x) = x` read the OLD `x` in the
            // iterator / scrutinee, which comes after the pattern in token order.
            "for_expression" | "let_condition" => {
                if !in_field("pattern") {
                    return None;
                }
                return Some(
                    parent
                        .child_by_field_name("value")
                        .map_or(Activation::Now, |value| Activation::After(value.end_byte())),
                );
            }
            "closure_parameters" | "match_pattern" => return Some(Activation::Now),
            "tuple_struct_pattern" | "struct_pattern" if in_field("type") => return None,
            "tuple_pattern"
            | "struct_pattern"
            | "tuple_struct_pattern"
            | "ref_pattern"
            | "mut_pattern"
            | "reference_pattern"
            | "field_pattern"
            | "slice_pattern"
            | "captured_pattern"
            | "or_pattern" => {}
            _ => return None,
        }
        child = parent;
    }
    None
}

/// Depth-first leaf walk that also tracks local binding generations, so a
/// shadowed name (`let io = PollEvented::new(io)?;`) is two entities, not
/// one. Both members of a group have the same tree shape, so any
/// approximation here (block scopes are not closed) splits them alike.
struct Walker<'b> {
    body: &'b str,
    out: Vec<AlignedToken<'b>>,
    /// Bindings minted so far per name.
    minted: HashMap<&'b str, u32>,
    /// The binding a use of the name refers to now (0: from outside).
    active: HashMap<&'b str, u32>,
    /// `let` bindings waiting for their statement to end.
    pending: Vec<(usize, &'b str, u32)>,
}

impl<'b> Walker<'b> {
    fn activate_pending(&mut self, before: usize) {
        let active = &mut self.active;
        self.pending.retain(|&(end, name, binding)| {
            if end <= before {
                active.insert(name, binding);
                false
            } else {
                true
            }
        });
    }

    fn push(&mut self, abstract_form: &'b str, text: &'b str, role: Option<IdentifierRole>) {
        self.out.push(AlignedToken {
            abstract_form,
            text,
            role,
            binding: 0,
        });
    }

    /// Reads the tokens under the node `cursor` is on, which `before`
    /// directly precedes among its siblings.
    ///
    /// Tree-sitter nodes hold no link to their parent or siblings: asking a
    /// node for one descends again from the root. The walk came that way, so
    /// it keeps the answers instead: `ancestors` runs from the root to the
    /// node's parent.
    fn walk<'t>(
        &mut self,
        cursor: &mut TreeCursor<'t>,
        before: Option<Node<'t>>,
        ancestors: &mut Vec<Node<'t>>,
    ) {
        let node = cursor.node();
        if self.token(node, ancestors, || {
            let mut ahead = cursor.clone();
            let after = ahead.goto_next_sibling().then(|| ahead.node().kind());
            (before.map(|n| n.kind()), after)
        }) {
            return;
        }
        ancestors.push(node);
        let mut before = None;
        for_each_child(cursor, false, |cursor| {
            self.walk(cursor, before, ancestors);
            before = Some(cursor.node());
        });
        ancestors.pop();
    }

    /// Pushes `node` when it is one token (a leaf or a whole literal).
    /// `false` means its children hold the tokens.
    fn token(
        &mut self,
        node: Node<'_>,
        ancestors: &[Node<'_>],
        siblings: impl FnOnce() -> SiblingKinds,
    ) -> bool {
        let kind = node.kind();
        let text = self.body.get(node.byte_range()).unwrap_or("");
        if is_literal_kind(kind) {
            self.push(LIT_TOKEN, text, None);
            return true;
        }
        if node.child_count() != 0 {
            return false;
        }
        self.activate_pending(node.start_byte());
        if is_identifier_kind(kind) {
            let role = identifier_role(node, kind, ancestors.last().copied(), siblings);
            let binding = if role == IdentifierRole::Local {
                self.local_binding(text, binding_site(node, ancestors))
            } else {
                0
            };
            self.out.push(AlignedToken {
                abstract_form: ID_TOKEN,
                text,
                role: Some(role),
                binding,
            });
        } else if !text.is_empty() {
            self.push(text, text, None);
        }
        true
    }

    /// The binding a local `name` refers to, minting one at a binding `site`.
    fn local_binding(&mut self, name: &'b str, site: Option<Activation>) -> u32 {
        let Some(activation) = site else {
            return self.active.get(name).copied().unwrap_or(0);
        };
        let minted = self.minted.entry(name).or_insert(0);
        *minted += 1;
        let binding = *minted;
        match activation {
            Activation::Now => {
                self.active.insert(name, binding);
            }
            Activation::After(end) => self.pending.push((end, name, binding)),
        }
        binding
    }
}

/// A slip seen from one source: the suspect position and its evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairSlip {
    /// Token index in the suspect.
    pub token_index: usize,
    /// The identifier the suspect's renaming predicts there.
    pub expected: String,
    /// Positions following that renaming.
    pub expected_occurrences: usize,
    /// All aligned positions of the source identifier.
    pub aligned_occurrences: usize,
    /// Whether the renaming holds a strict majority of the aligned
    /// positions. Only majority slips are reported; plurality ones are kept
    /// internally so a swap can still be recognized from either side.
    pub majority: bool,
}

/// Slips in `suspect` measured against `source`. Both must have equal
/// abstract token sequences (the caller guarantees it).
///
/// For each source identifier, the suspect identifiers at its positions are
/// counted. A target with a strict majority of at least two positions is the
/// renaming; every other target position is a slip. Ties and single
/// occurrences say nothing.
#[must_use]
pub fn pair_slips(source: &[AlignedToken<'_>], suspect: &[AlignedToken<'_>]) -> Vec<PairSlip> {
    let mut slips = pair_slip_candidates(source, suspect);
    slips.retain(|slip| slip.majority);
    slips
}

/// [`pair_slips`] plus the plurality candidates (a unique top target of at
/// least two positions without a strict majority), flagged `majority: false`.
fn pair_slip_candidates(
    source: &[AlignedToken<'_>],
    suspect: &[AlignedToken<'_>],
) -> Vec<PairSlip> {
    // source entity -> (suspect (name, binding) -> positions)
    type Entity<'t> = (IdentifierRole, &'t str, u32);
    debug_assert_eq!(source.len(), suspect.len());
    let mut mapping: BTreeMap<Entity<'_>, BTreeMap<(&str, u32), Vec<usize>>> = BTreeMap::new();
    for (index, (from, to)) in source.iter().zip(suspect).enumerate() {
        let (Some(from), Some((to_role, to_name, to_binding))) =
            (from.identifier(), to.identifier())
        else {
            continue;
        };
        if from.0 != to_role {
            continue;
        }
        let to = (to_name, to_binding);
        mapping
            .entry(from)
            .or_default()
            .entry(to)
            .or_default()
            .push(index);
    }
    let mut slips = Vec::new();
    for targets in mapping.values() {
        if targets.len() < 2 {
            continue;
        }
        let aligned: usize = targets.values().map(Vec::len).sum();
        let mut counts: Vec<(usize, (&str, u32))> = targets
            .iter()
            .map(|(target, positions)| (positions.len(), *target))
            .collect();
        counts.sort_unstable_by(|x, y| y.0.cmp(&x.0).then_with(|| x.1.cmp(&y.1)));
        let (top, expected) = counts[0];
        // A unique top target of at least two positions is a candidate; only
        // a strict majority of the aligned positions predicts a rename (a
        // plurality over scattered names says nothing on its own).
        if top < 2 || counts[1].0 == top {
            continue;
        }
        let majority = top * 2 > aligned;
        for (target, positions) in targets {
            // Same text, another binding: a shadowing difference, not a
            // rename anyone could have missed.
            if *target == expected || target.0 == expected.0 {
                continue;
            }
            for &token_index in positions {
                slips.push(PairSlip {
                    token_index,
                    expected: expected.0.to_owned(),
                    expected_occurrences: top,
                    aligned_occurrences: aligned,
                    majority,
                });
            }
        }
    }
    slips.sort_unstable_by_key(|slip| slip.token_index);
    slips
}

/// A tokenized member of the corpus.
struct Member<'r> {
    member: NearCloneMember,
    tokens: Vec<AlignedToken<'r>>,
}

/// Evidence for one `(suspect, token)` merged across sources.
struct Merged {
    /// Source member indexes (into the group) whose strict-majority renaming
    /// flags the position.
    sources: BTreeSet<usize>,
    /// Best evidence: (expected occurrences, aligned, expected name), from
    /// majority sources when there are any, else from plurality candidates.
    best: (usize, usize, String),
    /// Whether `best` comes from a majority source.
    best_is_majority: bool,
}

/// Finds missed renames among live Rust functions with the same token shape.
///
/// `records` is the corpus to read (the CLI passes the HEAD-anchored view by
/// default); one version speaks for each record ID, as in `near-clones`.
///
/// # Errors
///
/// [`NearClonesError::NoMatch`] when no live Rust function or method symbol
/// is in scope.
pub fn rename_slips(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &RenameSlipsOptions<'_>,
) -> Result<RenameSlips, NearClonesError> {
    let LiveBodies {
        bodies,
        mut skipped_without_body,
    } = live_rust_function_bodies(records, index, options.repo_scope, options.under)?;
    let mut parser = rust_parser();
    let mut skipped_small = 0usize;
    let mut members: Vec<Member<'_>> = Vec::new();
    for live in &bodies {
        let Some(tokens) = parser
            .as_mut()
            .and_then(|parser| aligned_tokens(parser, live.body))
        else {
            skipped_without_body += 1;
            continue;
        };
        if tokens.len() < options.min_tokens {
            skipped_small += 1;
            continue;
        }
        members.push(Member {
            member: live.member(tokens.len()),
            tokens,
        });
    }

    // Group by the exact abstract sequence (the map key IS the sequence, so
    // no hash collision can merge two shapes). Members stay in record-ID order.
    let mut groups: HashMap<Vec<&str>, Vec<usize>> = HashMap::new();
    for (at, member) in members.iter().enumerate() {
        let shape: Vec<&str> = member.tokens.iter().map(|t| t.abstract_form).collect();
        groups.entry(shape).or_default().push(at);
    }
    let mut groups: Vec<Vec<usize>> = groups
        .into_values()
        .filter(|group| {
            group.len() >= 2
                && group
                    .iter()
                    .any(|&m| members[m].tokens != members[group[0]].tokens)
        })
        .collect();
    groups.sort_unstable();

    let mut slips: Vec<RenameSlip> = Vec::new();
    // Parallel to `slips`: whether the row is reported.
    let mut keep: Vec<bool> = Vec::new();
    for group in &groups {
        for (suspect_at, &suspect) in group.iter().enumerate() {
            let mut merged: BTreeMap<usize, Merged> = BTreeMap::new();
            for (source_at, &source) in group.iter().enumerate() {
                if source_at == suspect_at {
                    continue;
                }
                for slip in pair_slip_candidates(&members[source].tokens, &members[suspect].tokens)
                {
                    let evidence = (
                        slip.expected_occurrences,
                        slip.aligned_occurrences,
                        slip.expected,
                    );
                    let entry = merged.entry(slip.token_index).or_insert_with(|| Merged {
                        sources: BTreeSet::new(),
                        best: evidence.clone(),
                        best_is_majority: slip.majority,
                    });
                    if slip.majority {
                        entry.sources.insert(source);
                    }
                    // Majority evidence beats plurality evidence; then the
                    // strongest majority wins; ties go to the smaller name.
                    if (slip.majority, evidence.0, std::cmp::Reverse(&evidence.2))
                        > (
                            entry.best_is_majority,
                            entry.best.0,
                            std::cmp::Reverse(&entry.best.2),
                        )
                    {
                        entry.best = evidence;
                        entry.best_is_majority = slip.majority;
                    }
                }
            }
            let tokens = &members[suspect].tokens;
            for (token_index, evidence) in merged {
                let Some(found) = tokens[token_index].identifier() else {
                    continue;
                };
                let found_name = found.1;
                let occurrences: Vec<usize> = tokens
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.identifier() == Some(found))
                    .map(|(i, _)| i)
                    .collect();
                let found_occurrence = occurrences
                    .iter()
                    .position(|&i| i == token_index)
                    .map_or(0, |p| p + 1);
                let (expected_occurrences, aligned_occurrences, expected) = evidence.best;
                let mut corroborating: Vec<String> = evidence
                    .sources
                    .iter()
                    .map(|&m| members[m].member.record_id.clone())
                    .collect();
                corroborating.sort_unstable();
                slips.push(RenameSlip {
                    rank: 0,
                    suspect: members[suspect].member.clone(),
                    token_index,
                    found_identifier: found_name.to_owned(),
                    found_occurrence,
                    found_occurrence_count: occurrences.len(),
                    expected_identifier: expected,
                    expected_occurrences,
                    aligned_occurrences,
                    corroborating_member_count: corroborating.len(),
                    corroborating_record_ids: corroborating,
                    group_size: group.len(),
                    reciprocal_token_index: None,
                });
                keep.push(
                    !evidence.sources.is_empty()
                        && evidence.sources.len() >= options.min_corroboration,
                );
            }
        }
    }
    // Swaps are recognized against every candidate, including plurality
    // ones, before the reported set is cut to majority slips.
    mark_reciprocal_slips(&mut slips);
    let mut kept = keep.into_iter();
    slips.retain(|_| kept.next().unwrap_or(false));
    slips.sort_by(|p, q| {
        q.corroborating_member_count
            .cmp(&p.corroborating_member_count)
            .then_with(|| {
                p.reciprocal_token_index
                    .is_some()
                    .cmp(&q.reciprocal_token_index.is_some())
            })
            .then_with(|| q.expected_occurrences.cmp(&p.expected_occurrences))
            .then_with(|| q.group_size.cmp(&p.group_size))
            .then_with(|| p.suspect.record_id.cmp(&q.suspect.record_id))
            .then_with(|| p.token_index.cmp(&q.token_index))
    });
    let total_slip_count = slips.len();
    let truncated = total_slip_count > options.limit;
    slips.truncate(options.limit);
    for (i, slip) in slips.iter_mut().enumerate() {
        slip.rank = i + 1;
    }

    Ok(RenameSlips {
        disclaimer: RENAME_SLIPS_DISCLAIMER,
        min_tokens: options.min_tokens,
        min_corroboration: options.min_corroboration,
        compared_symbol_count: members.len(),
        skipped_small_symbol_count: skipped_small,
        skipped_without_body_count: skipped_without_body,
        clone_group_count: groups.len(),
        grouped_symbol_count: groups.iter().map(Vec::len).sum(),
        total_slip_count,
        returned_slip_count: slips.len(),
        truncated,
        empty_reason: (total_slip_count == 0).then_some(RENAME_SLIPS_EMPTY_REASON),
        slips,
    })
}

/// Links each slip to the nearest other slip in the same suspect whose
/// found and expected names are exchanged (ties: the lower token index).
fn mark_reciprocal_slips(slips: &mut [RenameSlip]) {
    let mut by_names: BTreeMap<(&str, &str, &str), Vec<usize>> = BTreeMap::new();
    for slip in slips.iter() {
        by_names
            .entry((
                slip.suspect.record_id.as_str(),
                slip.found_identifier.as_str(),
                slip.expected_identifier.as_str(),
            ))
            .or_default()
            .push(slip.token_index);
    }
    let reciprocal: Vec<Option<usize>> = slips
        .iter()
        .map(|slip| {
            by_names
                .get(&(
                    slip.suspect.record_id.as_str(),
                    slip.expected_identifier.as_str(),
                    slip.found_identifier.as_str(),
                ))
                .and_then(|tokens| {
                    tokens
                        .iter()
                        .copied()
                        .min_by_key(|&t| (t.abs_diff(slip.token_index), t))
                })
        })
        .collect();
    for (slip, other) in slips.iter_mut().zip(reciprocal) {
        slip.reciprocal_token_index = other;
    }
}

#[cfg(test)]
mod tests {
    use super::super::near_clones::body_tokens;
    use super::*;

    fn parser() -> Parser {
        rust_parser().expect("rust grammar loads")
    }

    fn tokens(body: &str) -> Vec<AlignedToken<'_>> {
        aligned_tokens(&mut parser(), body).expect("parses")
    }

    #[test]
    fn abstract_forms_equal_rename_insensitive_body_tokens() {
        let bodies = [
            "fn f(x: u32) -> u32 { x + 1 }",
            r#"fn g() { h("a b \n c", 'x', 1.5, true, r"raw") }"#,
            "fn k<T: Clone>(v: &[T]) -> Vec<T> { v.iter().cloned().collect() }",
            "fn broken( { let = ; }",
        ];
        for body in bodies {
            let aligned: Vec<&str> = tokens(body).iter().map(|t| t.abstract_form).collect();
            assert_eq!(
                aligned,
                body_tokens(&mut parser(), body, true).unwrap(),
                "{body}"
            );
        }
    }

    #[test]
    fn tracked_links_match_the_links_tree_sitter_finds() {
        /// The walk with every parent and sibling asked of the node itself.
        fn walk_by_lookup(walker: &mut Walker<'_>, node: Node<'_>) {
            let mut ancestors: Vec<Node<'_>> =
                std::iter::successors(node.parent(), Node::parent).collect();
            ancestors.reverse();
            if !walker.token(node, &ancestors, || {
                (
                    node.prev_sibling().map(|n| n.kind()),
                    node.next_sibling().map(|n| n.kind()),
                )
            }) {
                for child in node.children(&mut node.walk()) {
                    walk_by_lookup(walker, child);
                }
            }
        }
        let bodies = [
            include_str!("rename_slips.rs"),
            include_str!("near_clones.rs"),
            "macro_rules! m { ($x:ident) => { $x.y(a::b, c!(d), e) }; }",
            "fn f((a, B { c, d: Some(e) }): T) { for x in x { if let [y, ..] = x { |z| y + z; } } }",
            "fn broken(a: { let = b.; m!(c.d e::f g!) match x { Some(y @ 1..) => , } }",
        ];
        for body in bodies {
            let tree = parser().parse(body, None).unwrap();
            let mut by_lookup = Walker {
                body,
                out: Vec::new(),
                minted: HashMap::new(),
                active: HashMap::new(),
                pending: Vec::new(),
            };
            walk_by_lookup(&mut by_lookup, tree.root_node());
            assert!(!by_lookup.out.is_empty());
            assert_eq!(tokens(body), by_lookup.out);
        }
    }

    #[test]
    fn plain_identifier_allow_list() {
        for ok in ["x", "_x", "left_1", "r#type", "Foo"] {
            assert!(is_plain_identifier(ok), "{ok}");
        }
        let long = "a".repeat(RENAME_SLIPS_MAX_IDENTIFIER_BYTES + 1);
        for bad in [
            "",
            "_",
            "__",
            "1x",
            "a-b",
            "a b",
            "é",
            "r#",
            long.as_str(),
            "x\u{1b}",
        ] {
            assert!(!is_plain_identifier(bad), "{bad:?}");
        }
    }

    #[test]
    fn missed_rename_is_a_slip_in_the_suspect() {
        let source = tokens("fn f(left: u32) -> u32 { left + left * left - left }");
        let suspect = tokens("fn g(right: u32) -> u32 { right + right * left - right }");
        let slips = pair_slips(&source, &suspect);
        assert_eq!(slips.len(), 1, "{slips:?}");
        let slip = &slips[0];
        assert_eq!(suspect[slip.token_index].text, "left");
        assert_eq!(slip.expected, "right");
        assert_eq!(slip.expected_occurrences, 4);
        assert_eq!(slip.aligned_occurrences, 5);
        // Seen from the suspect's side, the source is consistent.
        assert!(pair_slips(&suspect, &source).is_empty());
    }

    #[test]
    fn consistent_renames_and_identical_bodies_have_no_slips() {
        let a = tokens("fn f(a: u32, b: u32) -> u32 { a + b * a - b }");
        let b = tokens("fn g(x: u32, y: u32) -> u32 { x + y * x - y }");
        assert!(pair_slips(&a, &b).is_empty());
        assert!(pair_slips(&a, &a).is_empty());
    }

    #[test]
    fn ties_and_single_occurrences_say_nothing() {
        // `a` maps to `x` once and `y` once: a tie, no majority.
        let source = tokens("fn f(a: u32) -> u32 { a + a }");
        let suspect = tokens("fn f(x: u32) -> u32 { x + y }");
        // positions: f->f, a->x (param), a->x, a->y: x has 2, y has 1.
        let slips = pair_slips(&source, &suspect);
        assert_eq!(slips.len(), 1);
        let tie_source = tokens("fn f(a: u32) { a }");
        let tie_suspect = tokens("fn f(x: u32) { y }");
        assert!(pair_slips(&tie_source, &tie_suspect).is_empty());
    }

    #[test]
    fn shadowed_rebinding_is_a_new_entity_not_a_slip() {
        // tokio's from_std pair: one copy shadows `listener`, the other binds
        // a fresh `io`. Both rename consistently once bindings are split.
        let source = tokens(
            "fn from_std(listener: L) -> R<T> { check(&listener)?; \
             let listener = M::from_std(listener); let io = P::new(listener)?; Ok(T { io }) }",
        );
        let suspect = tokens(
            "fn from_std(listener: L) -> R<T> { check(&listener)?; \
             let io = M::from_std(listener); let io = P::new(io)?; Ok(T { io }) }",
        );
        assert!(pair_slips(&source, &suspect).is_empty());
        assert!(pair_slips(&suspect, &source).is_empty());
    }

    #[test]
    fn same_text_in_another_role_is_not_the_same_name() {
        // `out.status` field vs a local named `status`, and a local `output`
        // vs the method `.output()`, inside a macro token tree too.
        let source = tokens(
            "fn c() { let status = cmd().output(); assert!(status.status.ok(), status.err); }",
        );
        let suspect = tokens(
            "fn c() { let output = cmd().output(); assert!(output.status.ok(), output.err); }",
        );
        assert!(pair_slips(&source, &suspect).is_empty());
    }

    #[test]
    fn swapped_arguments_are_marked_reciprocal() {
        let mut slips = vec![
            slip_row("s", 10, "a", "b"),
            slip_row("s", 12, "b", "a"),
            slip_row("s", 20, "c", "d"),
            slip_row("t", 11, "b", "a"),
        ];
        mark_reciprocal_slips(&mut slips);
        let marks: Vec<Option<usize>> = slips.iter().map(|s| s.reciprocal_token_index).collect();
        assert_eq!(marks, [Some(12), Some(10), None, None]);
    }

    fn slip_row(suspect: &str, token_index: usize, found: &str, expected: &str) -> RenameSlip {
        RenameSlip {
            rank: 0,
            suspect: NearCloneMember {
                record_id: suspect.to_owned(),
                qualified_name: suspect.to_owned(),
                repo_relative_path: "src/lib.rs".to_owned(),
                span: crate::ir::SourceSpan {
                    start_byte: 0,
                    end_byte: 10,
                    start_line: 1,
                    end_line: 2,
                    start_column: None,
                    end_column: None,
                },
                token_count: 40,
            },
            token_index,
            found_identifier: found.to_owned(),
            found_occurrence: 1,
            found_occurrence_count: 1,
            expected_identifier: expected.to_owned(),
            expected_occurrences: 2,
            aligned_occurrences: 3,
            corroborating_member_count: 1,
            corroborating_record_ids: vec!["o".to_owned()],
            group_size: 2,
            reciprocal_token_index: None,
        }
    }

    #[test]
    fn a_plurality_without_a_majority_says_nothing() {
        // `a` maps to `x` at 2 of 4 positions, `y` and `z` once each.
        let source = tokens("fn f(a: u32) { consume(a, a, a); }");
        let suspect = tokens("fn g(x: u32) { consume(x, y, z); }");
        assert!(pair_slips(&source, &suspect).is_empty());
        // 3 of 5 is a majority: the two strays are slips.
        let source = tokens("fn f(a: u32) { consume(a, a, a, a); }");
        let suspect = tokens("fn g(x: u32) { consume(x, x, y, z); }");
        assert_eq!(pair_slips(&source, &suspect).len(), 2);
    }

    #[test]
    fn loop_and_if_let_bindings_take_effect_after_their_value() {
        let source = tokens("fn f(xs: Vec<u32>) { for xs in xs { consume(xs, xs); } }");
        let suspect = tokens("fn g(ys: Vec<u32>) { for item in ys { consume(item, item); } }");
        assert!(pair_slips(&source, &suspect).is_empty());
        assert!(pair_slips(&suspect, &source).is_empty());
        let source = tokens("fn f(v: Option<u32>) { if let Some(v) = v { use_it(v, v); } }");
        let suspect = tokens("fn g(o: Option<u32>) { if let Some(n) = o { use_it(n, n); } }");
        assert!(pair_slips(&source, &suspect).is_empty());
        assert!(pair_slips(&suspect, &source).is_empty());
    }

    #[test]
    fn literals_never_count_as_identifiers() {
        let source = tokens(r#"fn f(a: &str) -> bool { a == "a" && a != "a" && a.len() > 1 }"#);
        let suspect = tokens(r#"fn f(b: &str) -> bool { b == "b" && b != "a" && b.len() > 2 }"#);
        assert!(pair_slips(&source, &suspect).is_empty());
    }
}
