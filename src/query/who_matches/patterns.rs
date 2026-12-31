//! What one more variant of an enum would do at each place that tells its
//! values apart.
//!
//! A `match` is read as the compiler reads it: a pattern is a tree, a place
//! inside the matched value is a path into that tree, and a value nobody has
//! named yet goes to the first arm that accepts anything at that path. No
//! types are needed for that, only the patterns of one site.

use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::{Node, Tree};

use super::super::async_blocking::regions::last_name;
use super::super::dropped_errors::text;
use super::super::hash_order::flow::bare;
use super::constants::{BlockItem, Value, ValueOf};

/// What a path in the source names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Name {
    /// The variant of the enum with this index.
    Variant(usize),
    /// Written like one, and the source does not say of which enum.
    Unproven,
    /// Nothing known has this name: a binding, or an item the graph lacks.
    Unknown,
    /// Anything else.
    Other,
}

/// What a new variant does at a site. Ordered as answers are: what nobody
/// notices comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchOutcome {
    /// A catch-all arm takes it and carries on.
    Absorbed,
    /// It depends on more than the variant: only arms that also look at
    /// something else could take it, or such an arm does something else than
    /// the catch-all behind it. Or the pattern is not read.
    Unclear,
    /// A catch-all arm turns it into an `Err`.
    ReturnsError,
    /// A catch-all arm panics.
    Panics,
    /// A test for named variants (`if let`, `matches!`, `==`) says no.
    Unmatched,
    /// No arm takes it: rustc reports E0004 or E0005.
    StopsCompiling,
}

impl MatchOutcome {
    /// Every outcome, in answer order.
    pub const ALL: [Self; 6] = [
        Self::Absorbed,
        Self::Unclear,
        Self::ReturnsError,
        Self::Panics,
        Self::Unmatched,
        Self::StopsCompiling,
    ];

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Absorbed => "absorbed",
            Self::Unclear => "unclear",
            Self::ReturnsError => "returns_error",
            Self::Panics => "panics",
            Self::Unmatched => "unmatched",
            Self::StopsCompiling => "stops_compiling",
        }
    }
}

/// One place that tells values of the enum apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Site {
    /// `match`, `matches_macro`, `if_let`, `while_let`, `let_else`, `let` or
    /// `comparison`.
    pub(super) form: &'static str,
    /// Where in the matched value the enum sits; empty for the value itself.
    pub(super) position: String,
    pub(super) outcome: MatchOutcome,
    /// Variants that the site names there.
    pub(super) named: BTreeSet<usize>,
}

/// The sites of one body, and what was not read.
#[derive(Debug, Default)]
pub(super) struct BodySites {
    pub(super) sites: Vec<Site>,
    /// Patterns and comparisons with a [`Name::Unproven`].
    pub(super) unproven: usize,
    /// Macro input and slice patterns that mention the enum and were not read.
    pub(super) unread: usize,
}

/// Macros that take a value and a pattern.
const MATCHES_MACROS: [&str; 3] = ["matches", "assert_matches", "debug_assert_matches"];

/// One step into a value: the constructor, and its field.
type Step = (String, String);

#[derive(Debug)]
enum Pattern {
    /// `_`, a binding, `..`.
    Any,
    /// A literal, a range, a constant: takes some values, none of them new.
    Other,
    /// Not modelled: may take anything.
    Unread,
    /// A constructor with the fields it looks at. A tuple has no name.
    Parts {
        constructor: String,
        variant: Option<usize>,
        fields: Vec<(String, Self)>,
    },
    /// `a | b`.
    Either(Vec<Self>),
}

/// Whether a pattern takes a value with a new variant at some place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Takes {
    Never,
    /// It also looks at something else in the value.
    Sometimes,
    Always,
}

impl Pattern {
    /// Whether some value of the right type does not fit. An `Either` whose
    /// alternatives cover a type together still counts as refutable.
    fn is_refutable(&self) -> bool {
        match self {
            Self::Any => false,
            Self::Other | Self::Unread => true,
            Self::Parts {
                constructor,
                fields,
                ..
            } => !constructor.is_empty() || fields.iter().any(|(_, part)| part.is_refutable()),
            Self::Either(parts) => parts.iter().all(Self::is_refutable),
        }
    }

    /// Whether this takes a value whose part at `place` is a new variant.
    fn takes_new(&self, place: &[Step]) -> Takes {
        match self {
            Self::Any => Takes::Always,
            Self::Unread => Takes::Sometimes,
            Self::Other => Takes::Never,
            Self::Either(parts) => parts
                .iter()
                .map(|part| part.takes_new(place))
                .max()
                .unwrap_or(Takes::Never),
            Self::Parts {
                constructor,
                fields,
                ..
            } => {
                let Some(((wanted, field), rest)) = place.split_first() else {
                    return Takes::Never;
                };
                if wanted != constructor {
                    return Takes::Never;
                }
                let inner = fields
                    .iter()
                    .find(|(name, _)| name == field)
                    .map_or(Takes::Always, |(_, part)| part.takes_new(rest));
                let looks_elsewhere = fields
                    .iter()
                    .any(|(name, part)| name != field && part.is_refutable());
                if looks_elsewhere {
                    inner.min(Takes::Sometimes)
                } else {
                    inner
                }
            }
        }
    }

    /// Adds every place that names a variant, with the variants named there.
    fn places(&self, at: &mut Vec<Step>, found: &mut BTreeMap<Vec<Step>, BTreeSet<usize>>) {
        match self {
            Self::Any | Self::Other | Self::Unread => {}
            Self::Either(parts) => parts.iter().for_each(|part| part.places(at, found)),
            Self::Parts {
                constructor,
                variant,
                fields,
            } => {
                if let Some(variant) = variant {
                    found.entry(at.clone()).or_default().insert(*variant);
                }
                for (field, part) in fields {
                    at.push((constructor.clone(), field.clone()));
                    part.places(at, found);
                    at.pop();
                }
            }
        }
    }
}

/// One arm: its pattern, whether an `if` guards it, and what it evaluates to.
struct Arm<'t> {
    pattern: Pattern,
    is_guarded: bool,
    value: Option<Node<'t>>,
}

/// Reads the sites of bodies for one enum.
pub(super) struct SiteReader<'r> {
    /// What a path written in the body names.
    pub(super) names: &'r dyn Fn(&str) -> Name,
    /// The declared name of a constructor, without its path: `Some` for a
    /// `Present` that an import renamed.
    pub(super) constructors: &'r dyn Fn(&str) -> String,
    /// The value that has a lowercase name, given the items of the blocks around
    /// it.
    pub(super) value_of: &'r ValueOf<'r>,
    /// The items of each block around the place that is read, the nearest last.
    pub(super) nearby: Vec<Vec<BlockItem>>,
    /// The last segment of the enum's own name.
    pub(super) enum_name: &'r str,
    pub(super) parse: &'r dyn Fn(&str) -> Option<Tree>,
    pub(super) found: BodySites,
}

impl SiteReader<'_> {
    /// Reads a whole body: one item, as the graph stores it.
    pub(super) fn read(&mut self, tree: &Tree, source: &str) {
        for item in children(tree.root_node()) {
            for part in children(item) {
                self.walk(part, source);
            }
        }
    }

    fn walk(&mut self, node: Node<'_>, source: &str) {
        match node.kind() {
            // Symbols of their own.
            "function_item" | "impl_item" | "trait_item" | "const_item" | "static_item" => return,
            "match_expression" => self.read_match(node, source, "match"),
            "let_condition" => {
                let form = if is_loop_condition(node) {
                    "while_let"
                } else {
                    "if_let"
                };
                self.read_let(node, source, form);
            }
            "let_declaration" if node.child_by_field_name("alternative").is_some() => {
                self.read_let(node, source, "let_else");
            }
            "let_declaration" => self.read_let(node, source, "let"),
            "binary_expression" => self.read_comparison(node, source),
            "macro_invocation" => {
                self.read_macro(node, source);
                return;
            }
            _ => {}
        }
        let outside = self.nearby.len();
        if node.kind() == "block" {
            let mut items = Vec::new();
            for item in children(node) {
                match (item.kind(), item.child_by_field_name("name")) {
                    ("const_item", Some(name)) => {
                        let name = text(name, source).to_owned();
                        items.push(BlockItem::Constant(name));
                    }
                    ("function_item", Some(name)) => {
                        items.push(BlockItem::Function(text(name, source).to_owned()));
                    }
                    ("use_declaration", _) => {
                        let written = text(item, source).trim_end_matches(';').to_owned();
                        items.push(BlockItem::Use(written));
                    }
                    _ => {}
                }
            }
            self.nearby.push(items);
        }
        for child in children(node) {
            self.walk(child, source);
        }
        self.nearby.truncate(outside);
    }

    fn read_match(&mut self, node: Node<'_>, source: &str, form: &'static str) {
        let Some(block) = node.child_by_field_name("body") else {
            return;
        };
        let arms: Vec<Arm<'_>> = children(block)
            .into_iter()
            .filter(|child| child.kind() == "match_arm")
            .filter_map(|arm| {
                let whole = arm.child_by_field_name("pattern")?;
                Some(Arm {
                    pattern: self.pattern(sub_patterns(whole).first().copied()?, source),
                    is_guarded: whole.child_by_field_name("condition").is_some(),
                    value: arm.child_by_field_name("value"),
                })
            })
            .collect();
        self.record(form, &arms, source);
    }

    fn read_let(&mut self, node: Node<'_>, source: &str, form: &'static str) {
        if let Some(pattern) = node.child_by_field_name("pattern") {
            let arm = Arm {
                pattern: self.pattern(pattern, source),
                is_guarded: false,
                value: None,
            };
            self.record(form, &[arm], source);
        }
    }

    fn read_comparison(&mut self, node: Node<'_>, source: &str) {
        let is_equality = node
            .child_by_field_name("operator")
            .is_some_and(|operator| matches!(operator.kind(), "==" | "!="));
        if !is_equality {
            return;
        }
        for side in ["left", "right"] {
            let Some(path) = node.child_by_field_name(side).and_then(constructor_path) else {
                continue;
            };
            match (self.names)(text(path, source)) {
                Name::Variant(variant) => {
                    self.found.sites.push(Site {
                        form: "comparison",
                        position: String::new(),
                        outcome: MatchOutcome::Unmatched,
                        named: BTreeSet::from([variant]),
                    });
                    return;
                }
                Name::Unproven => self.found.unproven += 1,
                Name::Unknown | Name::Other => {}
            }
        }
    }

    /// `matches!(value, pattern)` is read as the `match` it expands to.
    fn read_macro(&mut self, node: Node<'_>, source: &str) {
        let name = node
            .child_by_field_name("macro")
            .map_or("", |name| last_name(text(name, source)));
        let Some(tokens) = children(node)
            .into_iter()
            .find(|child| child.kind() == "token_tree")
        else {
            return;
        };
        if !(MATCHES_MACROS.contains(&name) && self.read_matches(tokens, source)) {
            self.read_tokens(tokens, source);
        }
    }

    /// The input of a `matches!`, or `false` when it does not parse.
    fn read_matches(&mut self, tokens: Node<'_>, source: &str) -> bool {
        let Some((expanded, tree)) = expand_matches(tokens, source, self.parse) else {
            return false;
        };
        let Some(node) = first_match(tree.root_node()) else {
            return false;
        };
        self.read_match(node, &expanded, "matches_macro");
        for child in children(node) {
            self.walk(child, &expanded);
        }
        true
    }

    /// The input of any other macro: every `match` and `matches!` among its
    /// tokens is read. Counted when the rest may tell the enum apart as well.
    fn read_tokens(&mut self, tokens: Node<'_>, source: &str) {
        let mut cursor = tokens.walk();
        let parts: Vec<Node<'_>> = tokens.children(&mut cursor).collect();
        let mut at = 0;
        let mut rest = String::new();
        while let Some(part) = parts.get(at) {
            let word = text(*part, source);
            let after = parts.get(at + 2).filter(|_| {
                MATCHES_MACROS.contains(&word)
                    && parts
                        .get(at + 1)
                        .is_some_and(|sign| text(*sign, source) == "!")
            });
            let arms = parts[at + 1..]
                .iter()
                .position(|part| text(*part, source).starts_with('{'))
                .filter(|_| word == "match");
            if let Some(input) = after
                && self.read_matches(*input, source)
            {
                at += 3;
                continue;
            }
            if let Some(arms) = arms.map(|offset| at + 1 + offset)
                && let Some(expression) = source.get(part.start_byte()..parts[arms].end_byte())
                && let Some(tree) = (self.parse)(&format!("fn f(){{{expression}}}"))
            {
                self.read(&tree, &format!("fn f(){{{expression}}}"));
                at = arms + 1;
                continue;
            }
            if part.kind() == "token_tree" {
                self.read_tokens(*part, source);
            } else {
                rest.push_str(word);
                rest.push(' ');
            }
            at += 1;
        }
        if rest.contains(self.enum_name)
            && ["match", "=>", "==", "!=", "let "]
                .iter()
                .any(|sign| rest.contains(sign))
        {
            self.found.unread += 1;
        }
    }

    /// One site for each place in the matched value that names a variant.
    fn record(&mut self, form: &'static str, arms: &[Arm<'_>], source: &str) {
        let mut places = BTreeMap::new();
        for arm in arms {
            arm.pattern.places(&mut Vec::new(), &mut places);
        }
        for (place, named) in places {
            self.found.sites.push(Site {
                form,
                position: written_place(&place),
                outcome: outcome_at(&place, form, arms, source),
                named,
            });
        }
    }

    fn pattern(&mut self, node: Node<'_>, source: &str) -> Pattern {
        let parts = sub_patterns(node);
        match node.kind() {
            "_" | "remaining_field_pattern" => Pattern::Any,
            "identifier" => {
                let name = text(node, source);
                match self.constructor(name) {
                    (_, None) if !name.starts_with(char::is_uppercase) => self.lowercase(name),
                    (_, None) if (self.names)(name) == Name::Unknown => Pattern::Unread,
                    (_, None) => Pattern::Other,
                    (constructor, variant) => Pattern::Parts {
                        constructor,
                        variant,
                        fields: Vec::new(),
                    },
                }
            }
            "scoped_identifier" => match self.constructor(text(node, source)) {
                (_, None) => Pattern::Other,
                (constructor, variant) => Pattern::Parts {
                    constructor,
                    variant,
                    fields: Vec::new(),
                },
            },
            "ref_pattern" | "reference_pattern" | "mut_pattern" | "captured_pattern"
            | "match_pattern" => parts
                .last()
                .map_or(Pattern::Unread, |inner| self.pattern(*inner, source)),
            "or_pattern" => Pattern::Either(
                parts
                    .into_iter()
                    .map(|part| self.pattern(part, source))
                    .collect(),
            ),
            "tuple_pattern" => {
                let is_group = parts.len() == 1
                    && !node
                        .children(&mut node.walk())
                        .any(|child| child.kind() == ",");
                match parts.first() {
                    Some(inner) if is_group && inner.kind() != "remaining_field_pattern" => {
                        self.pattern(*inner, source)
                    }
                    _ => self.fields_in_order(String::new(), None, &parts, node, source),
                }
            }
            "tuple_struct_pattern" => {
                let written = node
                    .child_by_field_name("type")
                    .map_or("", |path| text(path, source));
                let (constructor, variant) = self.constructor(written);
                self.fields_in_order(constructor, variant, &parts, node, source)
            }
            "struct_pattern" => {
                let written = node
                    .child_by_field_name("type")
                    .map_or("", |path| text(path, source));
                let (constructor, variant) = self.constructor(written);
                let fields = parts
                    .into_iter()
                    .filter(|part| part.kind() == "field_pattern")
                    .filter_map(|part| {
                        let name = part.child_by_field_name("name")?;
                        let pattern = match part.child_by_field_name("pattern") {
                            Some(inner) => self.pattern(inner, source),
                            None => self.lowercase(text(name, source)),
                        };
                        Some((text(name, source).to_owned(), pattern))
                    })
                    .collect();
                Pattern::Parts {
                    constructor,
                    variant,
                    fields,
                }
            }
            "slice_pattern" | "macro_invocation" | "generic_pattern" => self.unread(node, source),
            _ => Pattern::Other,
        }
    }

    /// A lowercase name alone: a binding, unless a constant has that name.
    fn lowercase(&self, name: &str) -> Pattern {
        match (self.value_of)(name, &self.nearby) {
            Some(Value::Constant) => Pattern::Other,
            Some(Value::Unclear) => Pattern::Unread,
            Some(Value::Shadowed | Value::Unfollowed) | None => Pattern::Any,
        }
    }

    /// The fields of a tuple by index. After a `..` that is not the last one,
    /// the source does not say which index a pattern has.
    fn fields_in_order(
        &mut self,
        constructor: String,
        variant: Option<usize>,
        parts: &[Node<'_>],
        node: Node<'_>,
        source: &str,
    ) -> Pattern {
        let rest = parts
            .iter()
            .position(|part| part.kind() == "remaining_field_pattern");
        if rest.is_some_and(|at| at + 1 < parts.len()) {
            return self.unread(node, source);
        }
        let fields = parts[..rest.unwrap_or(parts.len())]
            .iter()
            .enumerate()
            .map(|(at, part)| (at.to_string(), self.pattern(*part, source)))
            .collect();
        Pattern::Parts {
            constructor,
            variant,
            fields,
        }
    }

    /// Counts a pattern that is not modelled, when it mentions the enum.
    fn unread(&mut self, node: Node<'_>, source: &str) -> Pattern {
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            if matches!(node.kind(), "identifier" | "scoped_identifier")
                && matches!((self.names)(text(node, source)), Name::Variant(_))
            {
                self.found.unread += 1;
                break;
            }
            pending.extend(children(node));
        }
        Pattern::Unread
    }

    /// The last segment of a constructor's path, and the variant it is.
    fn constructor(&mut self, written: &str) -> (String, Option<usize>) {
        let variant = match (self.names)(written) {
            Name::Variant(variant) => Some(variant),
            Name::Unproven => {
                self.found.unproven += 1;
                None
            }
            Name::Unknown | Name::Other => None,
        };
        ((self.constructors)(written), variant)
    }
}

/// What the arms, in source order, do with a value whose part at `place` is a
/// new variant.
fn outcome_at(place: &[Step], form: &str, arms: &[Arm<'_>], source: &str) -> MatchOutcome {
    let fate_of = |arm: &Arm<'_>| {
        arm.value
            .map_or(MatchOutcome::Unclear, |value| fate(value, source))
    };
    // The fates of arms that take such a value only under a condition.
    let mut earlier = BTreeSet::new();
    let mut is_partial = false;
    for arm in arms {
        match arm.pattern.takes_new(place) {
            Takes::Never => {}
            Takes::Always if !arm.is_guarded => {
                let last = fate_of(arm);
                return if earlier.iter().all(|fate| *fate == last) {
                    last
                } else {
                    MatchOutcome::Unclear
                };
            }
            Takes::Always | Takes::Sometimes => {
                // rustc does not count a guarded arm.
                is_partial |= !arm.is_guarded;
                earlier.insert(fate_of(arm));
            }
        }
    }
    if is_partial {
        MatchOutcome::Unclear
    } else if matches!(form, "match" | "let") {
        MatchOutcome::StopsCompiling
    } else {
        MatchOutcome::Unmatched
    }
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !child.is_extra())
        .collect()
}

/// The patterns directly inside a pattern. `_` is a token without a name.
fn sub_patterns(node: Node<'_>) -> Vec<Node<'_>> {
    let skipped = [
        node.child_by_field_name("type"),
        node.child_by_field_name("condition"),
    ];
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|child| child.is_named() || child.kind() == "_")
        .filter(|child| !child.is_extra() && !skipped.contains(&Some(*child)))
        .filter(|child| !matches!(child.kind(), "mutable_specifier" | "attribute_item"))
        .collect()
}

/// Whether a `let` condition is that of a `while`.
fn is_loop_condition(node: Node<'_>) -> bool {
    let mut above = node.parent();
    while let Some(parent) = above {
        match parent.kind() {
            "let_chain" => above = parent.parent(),
            kind => return kind == "while_expression",
        }
    }
    false
}

/// The path that builds a value: `E::A`, `E::B(1)`, `&E::C { x }`.
fn constructor_path(node: Node<'_>) -> Option<Node<'_>> {
    let node = bare(node);
    match node.kind() {
        "identifier" | "scoped_identifier" => Some(node),
        "call_expression" => node
            .child_by_field_name("function")
            .filter(|path| matches!(path.kind(), "identifier" | "scoped_identifier")),
        "struct_expression" => node.child_by_field_name("name"),
        _ => None,
    }
}

/// `matches!`'s input as a function with a `match`: value, pattern, and
/// anything after a further comma dropped.
///
/// The tokens do not say which commas stand inside `::<A, B>`, so the first
/// split that parses is taken.
fn expand_matches(
    tokens: Node<'_>,
    source: &str,
    parse: &dyn Fn(&str) -> Option<Tree>,
) -> Option<(String, Tree)> {
    let mut cursor = tokens.walk();
    let commas: Vec<_> = tokens
        .children(&mut cursor)
        .filter(|child| text(*child, source) == ",")
        .map(|comma| comma.byte_range())
        .collect();
    let last = tokens.end_byte().checked_sub(1)?;
    commas.iter().enumerate().find_map(|(at, split)| {
        let value = source.get(tokens.start_byte() + 1..split.start)?;
        // Without a comma of its own the value is no tuple.
        parse(&format!("fn f(){{({value});}}")).filter(|tree| !is_tuple(tree))?;
        commas[at + 1..]
            .iter()
            .map(|comma| comma.start)
            .chain([last])
            .find_map(|end| {
                let pattern = source.get(split.end..end)?;
                let expanded = format!("fn f(){{match ({value}) {{{pattern} => {{}}}}}}");
                let tree = parse(&expanded).filter(has_one_arm)?;
                Some((expanded, tree))
            })
    })
}

/// Whether the outermost `match` of `tree` has one arm: a pattern with an
/// arrow of its own (`A => 1, b`) would be read as two.
fn has_one_arm(tree: &Tree) -> bool {
    first_match(tree.root_node())
        .and_then(|node| node.child_by_field_name("body"))
        .is_some_and(|body| children(body).len() == 1)
}

/// Whether the one statement of the function in `tree` is a tuple.
fn is_tuple(tree: &Tree) -> bool {
    let mut node = tree.root_node();
    while let Some(inner) = children(node).pop() {
        node = inner;
        match node.kind() {
            "tuple_expression" => return true,
            "parenthesized_expression" => return false,
            _ => {}
        }
    }
    false
}

/// The outermost `match` of a tree, in source order.
fn first_match(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "match_expression" {
        return Some(node);
    }
    children(node).into_iter().find_map(first_match)
}

/// What a catch-all arm does with the value: its last step decides.
fn fate(value: Node<'_>, source: &str) -> MatchOutcome {
    let mut node = value;
    loop {
        node = match node.kind() {
            "block" => match children(node).pop() {
                Some(last) => last,
                None => return MatchOutcome::Absorbed,
            },
            "expression_statement"
            | "return_expression"
            | "try_expression"
            | "parenthesized_expression" => match node.named_child(0) {
                Some(inner) => inner,
                None => return MatchOutcome::Absorbed,
            },
            "macro_invocation" | "call_expression" => {
                let field = if node.kind() == "call_expression" {
                    "function"
                } else {
                    "macro"
                };
                let name = node
                    .child_by_field_name(field)
                    .map_or("", |name| text(name, source));
                return match last_name(name) {
                    "panic" | "unreachable" | "todo" | "unimplemented" => MatchOutcome::Panics,
                    "Err" | "bail" => MatchOutcome::ReturnsError,
                    _ => MatchOutcome::Absorbed,
                };
            }
            _ => return MatchOutcome::Absorbed,
        };
    }
}

/// `Some.0` for the value in `Some(..)`, `1` for the second part of a tuple.
fn written_place(place: &[Step]) -> String {
    place
        .iter()
        .flat_map(|(constructor, field)| [constructor.as_str(), field.as_str()])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}
