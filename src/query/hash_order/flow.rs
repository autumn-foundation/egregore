//! Where the items of one iteration go inside one function body.
//!
//! The walk starts at each iteration over a random-order collection and climbs
//! outward: through the adapters that keep the order (`map`, `filter`), to the
//! call, loop or binding that consumes it. A consumer either cannot show the
//! order (`count`, a `BTreeMap`, a list that is sorted afterwards), or shows
//! it, or is one this module does not judge.

use std::cell::OnceCell;

use tree_sitter::{Node, Tree};

use super::super::effects::FileKey;
use super::types::{Class, Ty, TypeReader, function_node, text};

/// How far a chain of `let` copies and field reads is followed for a type.
const MAX_TYPE_STEPS: usize = 48;

/// What the function does with the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Verdict {
    /// The order can reach a result.
    Exposed,
    /// The items go somewhere this lane does not judge.
    Unclear,
    /// Nothing here can show the order.
    Settled,
}

/// A verdict and what decides it.
type Judged = (Verdict, &'static str);

const SETTLED: Judged = (Verdict::Settled, "settled");
const PASSED_ON: Judged = (Verdict::Unclear, "passed_on");
const LOOP_EFFECT: Judged = (Verdict::Unclear, "loop_effect");
/// The function sorts the list on some paths only.
const MAYBE_SORTED: Judged = (Verdict::Unclear, "maybe_sorted");
const APPENDED: Judged = (Verdict::Exposed, "appended");

/// The worse of two verdicts, the first one on a tie.
fn worse(a: Judged, b: Judged) -> Judged {
    if b.0 < a.0 { b } else { a }
}

/// One iteration over a random-order collection.
pub(super) struct Site {
    pub(super) verdict: Verdict,
    pub(super) order_use: &'static str,
    /// The collection as a plain place (`self.items`), when it is one.
    pub(super) collection: Option<String>,
    pub(super) collection_type: String,
    pub(super) type_basis: &'static str,
    /// `for`, `extend`, or the method that starts the iteration.
    pub(super) iterated_by: &'static str,
}

/// What one body holds.
#[derive(Default)]
pub(super) struct BodySites {
    /// In source order.
    pub(super) sites: Vec<Site>,
    /// Iterations over a type named like a random-order collection that no
    /// import proves to be one.
    pub(super) unproven: usize,
}

/// Methods that start an iteration over a map or a set.
const ITERATES: [&str; 14] = [
    "difference",
    "drain",
    "extract_if",
    "intersection",
    "into_iter",
    "into_keys",
    "into_values",
    "iter",
    "iter_mut",
    "keys",
    "symmetric_difference",
    "union",
    "values",
    "values_mut",
];

/// What an iterator method does to the order of its items.
fn iterator_method(name: &str) -> Step {
    match name {
        "map" | "filter" | "filter_map" | "flat_map" | "flatten" | "cloned" | "copied"
        | "inspect" | "chain" | "by_ref" | "iter" | "iter_mut" | "into_iter" | "fuse"
        | "peekable" | "rev" => Step::Keeps,
        "count" | "len" | "is_empty" | "any" | "all" | "min" | "max" | "contains"
        | "is_disjoint" | "is_subset" | "is_superset" => Step::Ends(SETTLED),
        "next" | "last" | "nth" | "find" | "find_map" | "take" | "take_while" | "skip"
        | "skip_while" | "map_while" | "step_by" => Step::Picks,
        "enumerate" | "position" => Step::Ends((Verdict::Exposed, "position")),
        "min_by" | "min_by_key" | "max_by" | "max_by_key" => Step::BreaksTies,
        "sum" | "product" => Step::Adds,
        "collect" => Step::Collects,
        "for_each" => Step::Loops,
        "join" => Step::Ends((Verdict::Exposed, "collected")),
        // itertools: `sorted`, `sorted_by_key`, `sorted_unstable`, ...
        _ if name.starts_with("sorted") => Step::Ends(SETTLED),
        _ => Step::Ends(PASSED_ON),
    }
}

enum Step {
    /// The result yields the items in the same order.
    Keeps,
    /// The answer is known.
    Ends(Judged),
    /// Which item comes out depends on the order.
    Picks,
    /// Which of two equal items comes out depends on the order.
    BreaksTies,
    /// Settled for integers, not for floats.
    Adds,
    /// Depends on the collection built.
    Collects,
    /// Depends on what the closure does.
    Loops,
}

/// One name bound inside the function.
struct Binding<'t> {
    name: &'t str,
    /// Bytes where the name is visible.
    from: usize,
    to: usize,
    stated: Stated<'t>,
}

/// What states a binding's type.
#[derive(Clone, Copy)]
enum Stated<'t> {
    Type(Node<'t>),
    Value(Node<'t>),
    /// One part of a tuple whose type or value is the node.
    TypePart(Node<'t>, usize),
    ValuePart(Node<'t>, usize),
    /// What is inside that many `Some`s or `Ok`s of the value.
    Inside(Node<'t>, usize),
    Nothing,
}

/// A variable, field or element, by its text and the binding it starts at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    text: String,
    /// Where the binding of the first name starts; `None` outside every
    /// binding (`self`, a `static`).
    bound_at: Option<usize>,
}

/// One function body under analysis.
pub(super) struct Body<'t, 'a, 'g> {
    pub(super) source: &'t str,
    pub(super) function: Node<'t>,
    pub(super) file: FileKey<'a>,
    /// The method's qualified name, for `self`.
    pub(super) name: &'a str,
    pub(super) types: &'t TypeReader<'a, 'g>,
    /// The return type of a repository function this one calls, by the last
    /// segment of the callee.
    pub(super) returned: &'t dyn Fn(&str) -> Option<Ty<'a>>,
    /// Every name the function binds. Read on the first lookup: most
    /// functions iterate over nothing and never ask.
    bindings: OnceCell<Vec<Binding<'t>>>,
    /// Every place that is sorted, and the call that sorts it. Read when the
    /// first list in random order needs it.
    sorts: OnceCell<Vec<(Place, Node<'t>)>>,
}

/// Calls `visit` on every node of `root` in source order, children only where
/// it answers `true`.
fn each_node<'t>(root: Node<'t>, visit: &mut impl FnMut(Node<'t>) -> bool) {
    // One cursor for the whole walk; it cannot leave `root`.
    let mut cursor = root.walk();
    let mut descend = visit(root);
    loop {
        if !(descend && cursor.goto_first_child()) {
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return;
                }
            }
        }
        let node = cursor.node();
        descend = node.is_named() && visit(node);
    }
}

/// A call `receiver.method(..)`: the receiver and the method's name node.
fn method_call(call: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    if call.kind() != "call_expression" {
        return None;
    }
    let mut callee = call.child_by_field_name("function")?;
    if callee.kind() == "generic_function" {
        callee = callee.child_by_field_name("function")?;
    }
    (callee.kind() == "field_expression")
        .then(|| {
            Some((
                callee.child_by_field_name("value")?,
                callee.child_by_field_name("field")?,
            ))
        })
        .flatten()
}

/// The call whose receiver is `node`.
fn call_on(node: Node<'_>) -> Option<Node<'_>> {
    let field = node.parent().filter(|p| p.kind() == "field_expression")?;
    let mut callee = field;
    let mut call = field.parent()?;
    if call.kind() == "generic_function" {
        callee = call;
        call = call.parent()?;
    }
    (call.kind() == "call_expression"
        && call.child_by_field_name("function") == Some(callee)
        && field.child_by_field_name("value") == Some(node))
    .then_some(call)
}

/// The turbofish argument of a call (`collect::<T>()`).
fn turbofish(call: Node<'_>) -> Option<Node<'_>> {
    call.child_by_field_name("function")?
        .child_by_field_name("type_arguments")?
        .named_child(0)
}

/// The nearest enclosing function or closure.
fn enclosing_callable(node: Node<'_>) -> Option<Node<'_>> {
    let mut above = node.parent();
    while let Some(node) = above {
        if matches!(node.kind(), "function_item" | "closure_expression") {
            return Some(node);
        }
        above = node.parent();
    }
    None
}

/// `node` without the parentheses, references and dereferences around it.
fn bare(mut node: Node<'_>) -> Node<'_> {
    loop {
        let inner = match node.kind() {
            "reference_expression" => node.child_by_field_name("value"),
            "parenthesized_expression" => node.named_child(0),
            "unary_expression" if node.child(0).is_some_and(|op| op.kind() == "*") => {
                node.named_child(0)
            }
            _ => None,
        };
        match inner {
            Some(inner) => node = inner,
            None => return node,
        }
    }
}

/// The first name an expression reads through fields, calls and indexes.
fn root_name(node: Node<'_>) -> Option<Node<'_>> {
    let mut node = bare(node);
    loop {
        node = bare(match node.kind() {
            "identifier" | "self" => return Some(node),
            "field_expression" => node.child_by_field_name("value")?,
            "call_expression" => method_call(node)?.0,
            "index_expression" | "try_expression" => node.named_child(0)?,
            _ => return None,
        });
    }
}

/// Whether control can pass `at` and go on without reaching `node`: it sits in
/// a branch, a closure, or a loop body that does not hold `at`.
fn may_be_skipped(node: Node<'_>, at: usize) -> bool {
    let mut node = node;
    while let Some(parent) = node.parent() {
        let is = |name| parent.child_by_field_name(name) == Some(node);
        let optional = match parent.kind() {
            "if_expression" => is("consequence") || is("alternative"),
            "match_arm" => is("value"),
            "for_expression" | "while_expression" | "closure_expression" => is("body"),
            "let_declaration" => is("alternative"),
            "binary_expression" => {
                is("right")
                    && parent
                        .child_by_field_name("operator")
                        .is_some_and(|op| matches!(op.kind(), "&&" | "||"))
            }
            _ => false,
        };
        if optional && !node.byte_range().contains(&at) {
            return true;
        }
        node = parent;
    }
    false
}

/// Whether `node` is the value its block yields.
fn is_tail(node: Node<'_>, block: Node<'_>) -> bool {
    let count = u32::try_from(block.named_child_count()).unwrap_or(0);
    count
        .checked_sub(1)
        .and_then(|last| block.named_child(last))
        == Some(node)
}

impl<'t, 'a, 'g> Body<'t, 'a, 'g> {
    /// Prepares the function `tree` holds, or `None` when it holds none.
    pub(super) fn new(
        tree: &'t Tree,
        source: &'t str,
        file: FileKey<'a>,
        name: &'a str,
        types: &'t TypeReader<'a, 'g>,
        returned: &'t dyn Fn(&str) -> Option<Ty<'a>>,
    ) -> Option<Self> {
        Some(Self {
            source,
            function: function_node(tree)?,
            file,
            name,
            types,
            returned,
            bindings: OnceCell::new(),
            sorts: OnceCell::new(),
        })
    }

    fn text(&self, node: Node<'_>) -> &'t str {
        text(node, self.source)
    }

    // ── names ───────────────────────────────────────────────────────────────

    fn find_bindings(&self) -> Vec<Binding<'t>> {
        let mut found: Vec<Binding<'t>> = Vec::new();
        each_node(self.function, &mut |node| {
            let field = |name| node.child_by_field_name(name);
            let bound = match node.kind() {
                "let_declaration" => {
                    let stated = field("type")
                        .map(Stated::Type)
                        .or_else(|| field("value").map(Stated::Value));
                    let end = node
                        .parent()
                        .map_or_else(|| node.end_byte(), |b| b.end_byte());
                    Some((field("pattern"), node.end_byte(), end, stated))
                }
                "parameter" => {
                    let scope = enclosing_callable(node).unwrap_or(self.function);
                    let body = scope.child_by_field_name("body").unwrap_or(scope);
                    Some((
                        field("pattern"),
                        body.start_byte(),
                        body.end_byte(),
                        field("type").map(Stated::Type),
                    ))
                }
                "closure_expression" => field("body").map(|body| {
                    (
                        field("parameters"),
                        body.start_byte(),
                        body.end_byte(),
                        None,
                    )
                }),
                "for_expression" => field("body")
                    .map(|body| (field("pattern"), body.start_byte(), body.end_byte(), None)),
                "match_arm" => {
                    let pattern = field("pattern");
                    let from = pattern.map_or_else(|| node.start_byte(), |p| p.end_byte());
                    let matched = node
                        .parent()
                        .and_then(|block| block.parent())
                        .and_then(|matching| matching.child_by_field_name("value"));
                    Some((pattern, from, node.end_byte(), matched.map(Stated::Value)))
                }
                "let_condition" => {
                    let mut scope = node;
                    while let Some(above) = scope.parent() {
                        scope = above;
                        if matches!(
                            scope.kind(),
                            "if_expression" | "while_expression" | "match_arm"
                        ) {
                            break;
                        }
                    }
                    // The `else` branch does not see the name. Treating it as
                    // rebound there can only lose a type.
                    let stated = field("value").map(Stated::Value);
                    Some((field("pattern"), node.end_byte(), scope.end_byte(), stated))
                }
                _ => None,
            };
            if let Some((Some(pattern), from, to, stated)) = bound {
                each_node(pattern, &mut |part| {
                    let named = match part.kind() {
                        "identifier" | "shorthand_field_identifier" => true,
                        // `parameter`s of a closure bind through their own arm.
                        "parameter" | "scoped_identifier" => return false,
                        _ => false,
                    };
                    let names_a_type = part
                        .parent()
                        .is_some_and(|parent| parent.child_by_field_name("type") == Some(part));
                    if named && !names_a_type {
                        found.push(Binding {
                            name: text(part, self.source),
                            from,
                            to,
                            stated: self.stated_for(part, pattern, stated),
                        });
                    }
                    true
                });
            }
            true
        });
        found
    }

    /// What states the type of the name `part`, bound by `pattern`, when
    /// `stated` states the type of the whole.
    fn stated_for(
        &self,
        part: Node<'t>,
        pattern: Node<'t>,
        stated: Option<Stated<'t>>,
    ) -> Stated<'t> {
        let Some(stated) = stated else {
            return Stated::Nothing;
        };
        let mut inside = 0;
        let mut node = part;
        while node != pattern {
            let Some(parent) = node.parent() else {
                return Stated::Nothing;
            };
            match (parent.kind(), stated) {
                ("mut_pattern" | "ref_pattern" | "reference_pattern" | "match_pattern", _) => {}
                ("tuple_struct_pattern", Stated::Value(_))
                    if parent
                        .child_by_field_name("type")
                        .is_some_and(|name| matches!(self.text(name), "Some" | "Ok")) =>
                {
                    inside += 1;
                }
                // `let (a, b) = ..`, the outermost pattern only.
                ("tuple_pattern", _) if parent == pattern && inside == 0 => {
                    let mut cursor = parent.walk();
                    let at = parent
                        .named_children(&mut cursor)
                        .position(|sibling| sibling == node);
                    return match (stated, at) {
                        (Stated::Type(ty), Some(at)) => Stated::TypePart(ty, at),
                        (Stated::Value(value), Some(at)) => Stated::ValuePart(value, at),
                        _ => Stated::Nothing,
                    };
                }
                _ => return Stated::Nothing,
            }
            node = parent;
        }
        match stated {
            Stated::Value(value) if inside > 0 => Stated::Inside(value, inside),
            _ => stated,
        }
    }

    /// The innermost binding of `name` visible at `at`.
    fn lookup(&self, name: &str, at: usize) -> Option<&Binding<'t>> {
        self.bindings
            .get_or_init(|| self.find_bindings())
            .iter()
            .filter(|b| b.name == name && b.from <= at && at < b.to)
            .max_by_key(|b| b.from)
    }

    /// The place an expression names, read at its own position.
    fn place(&self, node: Node<'t>) -> Option<Place> {
        let node = bare(node);
        match node.kind() {
            "self" => Some(Place {
                text: "self".to_owned(),
                bound_at: None,
            }),
            "identifier" => {
                let name = self.text(node);
                Some(Place {
                    text: name.to_owned(),
                    bound_at: self.lookup(name, node.start_byte()).map(|b| b.from),
                })
            }
            "field_expression" => {
                let mut place = self.place(node.child_by_field_name("value")?)?;
                place.text.push('.');
                place
                    .text
                    .push_str(self.text(node.child_by_field_name("field")?));
                Some(place)
            }
            _ => None,
        }
    }

    /// Whether what `node` names was bound inside `scope`.
    fn is_local_to(&self, node: Node<'t>, scope: Node<'t>) -> bool {
        root_name(node).is_some_and(|root| {
            self.lookup(self.text(root), root.start_byte())
                .is_some_and(|b| b.from >= scope.start_byte())
        })
    }

    fn find_sorts(&self) -> Vec<(Place, Node<'t>)> {
        let mut sorts = Vec::new();
        each_node(self.function, &mut |node| {
            if node.kind() == "call_expression" {
                if let Some((receiver, method)) = method_call(node) {
                    if self.text(method).starts_with("sort") {
                        sorts.extend(self.place(receiver).map(|p| (p, node)));
                    }
                } else if let (Some(callee), Some(arguments)) = (
                    node.child_by_field_name("function"),
                    node.child_by_field_name("arguments"),
                ) && last_segment(self.text(callee)).contains("sort")
                {
                    let mut cursor = arguments.walk();
                    sorts.extend(
                        arguments
                            .named_children(&mut cursor)
                            .filter_map(|argument| self.place(argument))
                            .map(|p| (p, node)),
                    );
                }
            }
            true
        });
        sorts
    }

    /// What sorting `place` after `at` settles: everything when each path from
    /// `at` runs the sort, less when only some do, `None` without a sort.
    fn sorted_after(&self, place: &Place, at: usize) -> Option<Judged> {
        self.sorts
            .get_or_init(|| self.find_sorts())
            .iter()
            .filter(|(sorted, sort)| sorted == place && sort.start_byte() > at)
            .map(|(_, sort)| {
                if may_be_skipped(*sort, at) || self.is_read_before(place, at, *sort) {
                    MAYBE_SORTED
                } else {
                    SETTLED
                }
            })
            .max_by_key(|judged| judged.0)
    }

    /// Whether something reads `place` between `at` and `sort`: a copy, a
    /// `return`, a call. Growing or measuring a list does not show its order.
    /// A loop around `at` alone runs its whole body again before the sort.
    fn is_read_before(&self, place: &Place, at: usize, sort: Node<'t>) -> bool {
        let sorted_at = sort.start_byte();
        let mut from = at;
        let mut mentions = Vec::new();
        each_node(self.function, &mut |node| {
            let range = node.byte_range();
            if matches!(
                node.kind(),
                "for_expression" | "while_expression" | "loop_expression"
            ) && range.contains(&at)
                && !range.contains(&sorted_at)
            {
                from = from.min(range.start);
            }
            if range.start < sorted_at && self.place(node).as_ref() == Some(place) {
                mentions.push(node);
            }
            true
        });
        mentions.into_iter().any(|node| {
            node.start_byte() >= from
                && !call_on(node).and_then(method_call).is_some_and(|(_, m)| {
                    matches!(
                        self.text(m),
                        "append"
                            | "clear"
                            | "contains"
                            | "extend"
                            | "extend_from_slice"
                            | "insert"
                            | "is_empty"
                            | "len"
                            | "push"
                            | "push_back"
                            | "push_front"
                            | "push_str"
                            | "reserve"
                            | "retain"
                    )
                })
        })
    }

    /// Whether every mention of `place` in the loop `body` writes `value` to
    /// it, so that neither the last item nor an earlier one shows.
    fn only_ever_set_to(&self, place: &Place, value: &str, body: Node<'t>) -> bool {
        let mut only = true;
        each_node(body, &mut |node| {
            if self.place(node).as_ref() == Some(place) {
                only &= node.parent().is_some_and(|write| {
                    write.kind() == "assignment_expression"
                        && write.child_by_field_name("left") == Some(node)
                        && write
                            .child_by_field_name("right")
                            .is_some_and(|right| self.text(right) == value)
                });
                return false;
            }
            true
        });
        only
    }

    // ── types ───────────────────────────────────────────────────────────────

    fn type_of(&self, node: Node<'t>) -> Option<Ty<'a>> {
        self.type_within(node, MAX_TYPE_STEPS)
    }

    fn type_within(&self, node: Node<'t>, steps: usize) -> Option<Ty<'a>> {
        let steps = steps.checked_sub(1)?;
        let node = bare(node);
        match node.kind() {
            "self" => Some(self.types.owner_of(self.name, self.file)),
            "identifier" => {
                let read = |ty| self.read_type(ty);
                match self.lookup(self.text(node), node.start_byte())?.stated {
                    Stated::Type(ty) => Some(read(ty)),
                    Stated::Value(value) => self.type_within(value, steps),
                    Stated::TypePart(ty, at) => read(ty).part(at),
                    Stated::ValuePart(value, at) => self.type_within(value, steps)?.part(at),
                    Stated::Inside(value, levels) => {
                        (0..levels).try_fold(self.type_within(value, steps)?, |ty, _| ty.inside())
                    }
                    Stated::Nothing => None,
                }
            }
            "try_expression" => self.type_within(node.named_child(0)?, steps)?.inside(),
            "field_expression" => {
                let owner = self.type_within(node.child_by_field_name("value")?, steps)?;
                let field = self.text(node.child_by_field_name("field")?);
                self.types.field(&owner, field, self.file.0)
            }
            "macro_invocation" => {
                let name = self.text(node.child_by_field_name("macro")?);
                matches!(last_segment(name), "vec" | "format")
                    .then(|| TypeReader::literal(Class::Sequence, self.file))
            }
            "float_literal" => Some(TypeReader::literal(Class::Float, self.file)),
            "array_expression" => Some(TypeReader::literal(Class::Sequence, self.file)),
            "call_expression" => self.type_of_call(node, steps),
            _ => None,
        }
    }

    fn type_of_call(&self, call: Node<'t>, steps: usize) -> Option<Ty<'a>> {
        if let Some((receiver, method)) = method_call(call) {
            let method = self.text(method);
            return match method {
                "clone" | "to_owned" | "as_ref" | "as_mut" | "borrow" | "borrow_mut" => {
                    self.type_within(receiver, steps)
                }
                "unwrap" | "expect" | "unwrap_or_default" | "unwrap_or_else" | "unwrap_or" => {
                    self.type_within(receiver, steps)?.inside()
                }
                "collect" => Some(self.types.read(turbofish(call)?, self.source, self.file)),
                _ if ITERATES.contains(&method) => None,
                _ => (self.returned)(method),
            };
        }
        let callee = call.child_by_field_name("function")?;
        if let ("scoped_identifier", Some(path), Some(name)) = (
            callee.kind(),
            callee.child_by_field_name("path"),
            callee.child_by_field_name("name"),
        ) {
            let name = self.text(name);
            if matches!(name, "take" | "replace") && last_segment(self.text(path)) == "mem" {
                let first = call.child_by_field_name("arguments")?.named_child(0)?;
                return self.type_within(first, steps);
            }
            if matches!(
                name,
                "new" | "with_capacity" | "default" | "from" | "from_iter"
            ) {
                let built = self
                    .types
                    .constructed(path, self.source, self.file)
                    .owned_by(&self.types.owner_of(self.name, self.file));
                // A repository type says itself what its constructor returns.
                if built.class == Class::Other {
                    return (self.returned)(name).or(Some(built));
                }
                return Some(built);
            }
        }
        (self.returned)(last_segment(self.text(callee)))
    }

    /// Reads a type written in this body, where `Self` is the method's owner.
    fn read_type(&self, node: Node<'t>) -> Ty<'a> {
        self.types
            .read(node, self.source, self.file)
            .owned_by(&self.types.owner_of(self.name, self.file))
    }

    fn return_type(&self) -> Option<Ty<'a>> {
        let node = self.function.child_by_field_name("return_type")?;
        Some(self.read_type(node))
    }

    /// Where a value goes: the type its destination states, and the place it
    /// is stored in.
    fn destination(&self, value: Node<'t>) -> (Option<Ty<'a>>, Option<Place>) {
        let mut node = value;
        while let Some(parent) = node.parent() {
            let field = |name| parent.child_by_field_name(name);
            match parent.kind() {
                "parenthesized_expression"
                | "reference_expression"
                | "try_expression"
                | "match_block"
                | "match_expression"
                | "if_expression"
                | "else_clause"
                | "unsafe_block" => {}
                "match_arm" if field("value") == Some(node) => {}
                // A `match` or `if` that ends a block is still its value.
                "expression_statement" if !self.text(parent).ends_with(';') => {}
                "block" if is_tail(node, parent) => {
                    if parent.parent() == Some(self.function) {
                        return (self.return_type(), None);
                    }
                }
                "return_expression" => {
                    let own = enclosing_callable(parent) == Some(self.function);
                    return (own.then(|| self.return_type()).flatten(), None);
                }
                "let_declaration" => {
                    let place = field("pattern")
                        .filter(|p| p.kind() == "identifier")
                        .map(|p| Place {
                            text: self.text(p).to_owned(),
                            bound_at: Some(parent.end_byte()),
                        });
                    let ty = field("type").map(|ty| self.types.read(ty, self.source, self.file));
                    return (ty, place);
                }
                "assignment_expression" => {
                    let left = field("left").filter(|left| *left != node);
                    return (
                        left.and_then(|left| self.type_of(left)),
                        left.and_then(|left| self.place(left)),
                    );
                }
                "field_initializer" => return (self.type_of_initialized(parent), None),
                "arguments" => {
                    let call = parent.parent();
                    let wraps = call
                        .and_then(|call| call.child_by_field_name("function"))
                        .is_some_and(|f| matches!(self.text(f), "Ok" | "Some"));
                    let Some(call) = call.filter(|_| wraps) else {
                        return (None, None);
                    };
                    node = call;
                    continue;
                }
                _ => return (None, None),
            }
            node = parent;
        }
        (None, None)
    }

    /// The declared type of the field a struct expression sets.
    fn type_of_initialized(&self, initializer: Node<'t>) -> Option<Ty<'a>> {
        let name = initializer.child_by_field_name("field")?;
        let expression = initializer.parent()?.parent()?;
        let owner = expression.child_by_field_name("name")?;
        let owner = if self.text(owner) == "Self" {
            self.types.owner_of(self.name, self.file)
        } else {
            self.types.read(owner, self.source, self.file)
        };
        self.types.field(&owner, self.text(name), self.file.0)
    }

    // ── iterations ──────────────────────────────────────────────────────────

    /// Every iteration over a random-order collection, in source order.
    pub(super) fn sites(&self) -> BodySites {
        let mut found = BodySites::default();
        each_node(self.function, &mut |node| {
            // A nested function has a body of its own and may have a symbol.
            if node.kind() == "function_item" && node != self.function {
                return false;
            }
            let Some((collection, iterated_by)) = self.iteration(node) else {
                return true;
            };
            let Some(ty) = self.type_of(collection) else {
                return true;
            };
            match ty.class {
                Class::Hash => {
                    let (verdict, order_use) = match iterated_by {
                        "for" => self.judge_loop(node),
                        "extend" => self.judge_extend(node),
                        _ => self.judge_chain(node),
                    };
                    found.sites.push(Site {
                        verdict,
                        order_use,
                        collection: self.place(collection).map(|p| p.text),
                        collection_type: ty.name,
                        type_basis: ty.basis,
                        iterated_by,
                    });
                }
                Class::UnprovenHash => found.unproven += 1,
                Class::Sequence
                | Class::Sorted
                | Class::Float
                | Class::Wrapper
                | Class::Tuple
                | Class::Other => {}
            }
            true
        });
        found
    }

    /// What `node` iterates over directly, if anything, and how.
    fn iteration(&self, node: Node<'t>) -> Option<(Node<'t>, &'static str)> {
        if node.kind() == "for_expression" {
            return Some((node.child_by_field_name("value")?, "for"));
        }
        let (receiver, method) = method_call(node)?;
        let method = self.text(method);
        if method == "extend" {
            let argument = node.child_by_field_name("arguments")?.named_child(0)?;
            return Some((argument, "extend"));
        }
        ITERATES
            .into_iter()
            .find(|known| *known == method)
            .map(|known| (receiver, known))
    }

    /// Follows the items from the iterator `node` to what consumes them. What
    /// the closures on the way do counts as well.
    fn judge_chain(&self, node: Node<'t>) -> Judged {
        let mut effects = SETTLED;
        let consumed = self.judge_consumer(node, &mut effects);
        worse(consumed, effects)
    }

    fn judge_consumer(&self, node: Node<'t>, effects: &mut Judged) -> Judged {
        let mut node = node;
        loop {
            if let Some(call) = call_on(node) {
                let Some((_, method)) = method_call(call) else {
                    return PASSED_ON;
                };
                *effects = worse(*effects, self.judge_closures(call));
                match iterator_method(self.text(method)) {
                    Step::Keeps => {
                        node = call;
                        continue;
                    }
                    Step::Ends(judged) => return judged,
                    Step::Picks => return self.judge_pick(call),
                    Step::BreaksTies => return self.judge_tie(call),
                    Step::Adds => return self.judge_sum(call),
                    Step::Loops => {
                        return call
                            .child_by_field_name("arguments")
                            .and_then(|arguments| arguments.named_child(0))
                            .filter(|closure| closure.kind() == "closure_expression")
                            .map_or(PASSED_ON, |_| SETTLED);
                    }
                    Step::Collects => match self.judge_collect(call) {
                        Ok(judged) => return judged,
                        // The new list keeps the order and is read on.
                        Err(list) => {
                            node = list;
                            continue;
                        }
                    },
                }
            }
            let Some(parent) = node.parent() else {
                return PASSED_ON;
            };
            match parent.kind() {
                "parenthesized_expression" | "reference_expression" => node = parent,
                "for_expression" => return self.judge_loop(parent),
                "arguments" => {
                    let Some(call) = parent.parent() else {
                        return PASSED_ON;
                    };
                    match method_call(call).map(|(_, method)| self.text(method)) {
                        Some("extend") => return self.judge_extend(call),
                        // The other side keeps this one's order.
                        Some("chain") => node = call,
                        _ => return self.judge_built(call),
                    }
                }
                // `outer.flat_map(|x| set.iter().map(..))`
                "closure_expression" => {
                    let flattened = parent.parent().and_then(|p| p.parent()).filter(|call| {
                        method_call(*call).is_some_and(|(_, m)| self.text(m) == "flat_map")
                    });
                    match flattened {
                        Some(call) => node = call,
                        None => return PASSED_ON,
                    }
                }
                "block"
                    if is_tail(node, parent)
                        && parent.parent().map(|p| p.kind()) == Some("closure_expression") =>
                {
                    node = parent;
                }
                _ => return PASSED_ON,
            }
        }
    }

    /// What the closures given to an iterator method do for each item.
    fn judge_closures(&self, call: Node<'t>) -> Judged {
        let Some(arguments) = call.child_by_field_name("arguments") else {
            return SETTLED;
        };
        let mut cursor = arguments.walk();
        arguments
            .named_children(&mut cursor)
            .filter(|argument| argument.kind() == "closure_expression")
            .filter_map(|closure| closure.child_by_field_name("body"))
            .map(|body| self.judge_body(body))
            .fold(SETTLED, worse)
    }

    /// `BTreeSet::from_iter(items)`.
    fn judge_built(&self, call: Node<'t>) -> Judged {
        match self.type_of(call).map(|ty| ty.class) {
            Some(Class::Sorted | Class::Hash) => SETTLED,
            Some(Class::Sequence) => self.judge_list(call),
            _ => PASSED_ON,
        }
    }

    /// A list that holds the items in iteration order.
    fn judge_list(&self, list: Node<'t>) -> Judged {
        let (_, place) = self.destination(list);
        place
            .and_then(|place| self.sorted_after(&place, list.start_byte()))
            .unwrap_or((Verdict::Exposed, "collected"))
    }

    /// `Err` when the built list is iterated or measured on the spot.
    fn judge_collect(&self, call: Node<'t>) -> Result<Judged, Node<'t>> {
        let (stated, place) = self.destination(call);
        let built = turbofish(call)
            .map(|ty| self.types.read(ty, self.source, self.file))
            .or(stated);
        let class = built.map(|ty| ty.unwrapped().class);
        let sorted = place.and_then(|p| self.sorted_after(&p, call.start_byte()));
        match (class, sorted) {
            (Some(Class::Sorted | Class::Hash), _) => Ok(SETTLED),
            (_, Some(judged)) => Ok(judged),
            (Some(Class::Sequence), None) => {
                let read_on = call_on(call)
                    .and_then(method_call)
                    .is_some_and(|(_, method)| {
                        matches!(
                            self.text(method),
                            "iter" | "into_iter" | "len" | "is_empty" | "contains"
                        )
                    });
                if read_on {
                    Err(call)
                } else {
                    Ok((Verdict::Exposed, "collected"))
                }
            }
            _ => Ok(PASSED_ON),
        }
    }

    /// One item, or a prefix, taken in iteration order. Whether there is one
    /// at all does not depend on the order.
    fn judge_pick(&self, call: Node<'t>) -> Judged {
        let only_tested = call_on(call)
            .and_then(method_call)
            .is_some_and(|(_, method)| matches!(self.text(method), "is_some" | "is_none"));
        if only_tested {
            SETTLED
        } else {
            (Verdict::Exposed, "first_match")
        }
    }

    /// Two equal items: the first or last one wins. A key with several parts
    /// may hold a unique one.
    fn judge_tie(&self, call: Node<'t>) -> Judged {
        let mut composite = false;
        if let Some(arguments) = call.child_by_field_name("arguments") {
            each_node(arguments, &mut |node| {
                composite |= node.kind() == "tuple_expression"
                    || (node.kind() == "field_identifier" && self.text(node).starts_with("then"));
                true
            });
        }
        if composite {
            (Verdict::Unclear, "tie_break")
        } else {
            (Verdict::Exposed, "tie_break")
        }
    }

    fn judge_sum(&self, call: Node<'t>) -> Judged {
        let ty = turbofish(call)
            .map(|ty| self.types.read(ty, self.source, self.file))
            .or_else(|| self.destination(call).0);
        if ty.is_some_and(|ty| ty.class == Class::Float) {
            (Verdict::Exposed, "float_sum")
        } else {
            SETTLED
        }
    }

    /// `target.extend(items)`.
    fn judge_extend(&self, call: Node<'t>) -> Judged {
        method_call(call).map_or(PASSED_ON, |(target, _)| {
            self.judge_append(target, call.start_byte(), false)
        })
    }

    /// Items appended to `target` in iteration order. `is_list` says that
    /// a target of unknown type is taken for a list.
    fn judge_append(&self, target: Node<'t>, at: usize, is_list: bool) -> Judged {
        let place = self.place(target);
        let class = self.type_of(target).map(|ty| ty.class);
        if matches!(class, Some(Class::Sorted | Class::Hash)) {
            return SETTLED;
        }
        if let Some(judged) = place.as_ref().and_then(|p| self.sorted_after(p, at)) {
            return judged;
        }
        match class {
            Some(Class::Sequence) => APPENDED,
            // `groups.entry(k).or_default().push(x)`: the list may be sorted
            // under another name.
            None if is_list && place.is_some() => APPENDED,
            _ => LOOP_EFFECT,
        }
    }

    // ── loops ───────────────────────────────────────────────────────────────

    fn judge_loop(&self, node: Node<'t>) -> Judged {
        node.child_by_field_name("body")
            .map_or(PASSED_ON, |body| self.judge_body(body))
    }

    /// What one step of a loop leaves behind for the next step or the caller.
    fn judge_body(&self, body: Node<'t>) -> Judged {
        let mut worst = SETTLED;
        let mut note = |judged: Judged| {
            // The first finding of the worst kind names the row.
            if judged.0 < worst.0 {
                worst = judged;
            }
        };
        // A `return` in a closure ends one step, not the iteration.
        let in_closure = body.parent().map(|p| p.kind()) == Some("closure_expression");
        let mut accumulates = false;
        let mut stops_early = false;
        each_node(body, &mut |node| {
            match node.kind() {
                "function_item" => return false,
                "macro_invocation" => note(self.judge_macro(node, body)),
                "return_expression" => {
                    let leaves_loop =
                        !in_closure && enclosing_callable(node) == enclosing_callable(body);
                    if leaves_loop && self.mentions_local(node, body) {
                        note((Verdict::Exposed, "first_match"));
                    }
                }
                "break_expression" => {
                    let mut above = node.parent();
                    while above.is_some_and(|a| {
                        !matches!(
                            a.kind(),
                            "for_expression" | "while_expression" | "loop_expression"
                        )
                    }) {
                        above = above.and_then(|a| a.parent());
                    }
                    stops_early |= above == body.parent();
                }
                "assignment_expression" => {
                    if let (Some(left), Some(right)) = (
                        node.child_by_field_name("left"),
                        node.child_by_field_name("right"),
                    ) && !self.is_local_to(left, body)
                        // One slot per item, like an insert under its key.
                        && !(bare(left).kind() == "index_expression"
                            && self.mentions_local(left, body))
                        && !(right.kind().ends_with("_literal")
                            && self.place(left).is_some_and(|place| {
                                self.only_ever_set_to(&place, self.text(right), body)
                            }))
                    {
                        note(LOOP_EFFECT);
                    }
                }
                "compound_assignment_expr" => {
                    if let Some(left) = node
                        .child_by_field_name("left")
                        .filter(|left| !self.is_local_to(*left, body))
                    {
                        match self.type_of(left).map(|ty| ty.class) {
                            Some(Class::Sequence) => note(APPENDED),
                            Some(Class::Float) => note((Verdict::Exposed, "float_sum")),
                            _ if self.steps_commute(left, body) => accumulates = true,
                            _ => note(LOOP_EFFECT),
                        }
                    }
                }
                "call_expression" => {
                    let judged = self.judge_step_call(node, body);
                    accumulates |= judged.is_none();
                    note(judged.unwrap_or(SETTLED));
                }
                _ => {}
            }
            true
        });
        // Which items were added before the loop stopped depends on the order.
        if accumulates && stops_early {
            note(LOOP_EFFECT);
        }
        worst
    }

    /// Whether the running value `target` ends the same in every order: each
    /// mention of it in `body` updates it, with operators that commute.
    fn steps_commute(&self, target: Node<'t>, body: Node<'t>) -> bool {
        let place = self.place(target);
        let text = self.text(bare(target));
        let mut family = None;
        let mut commute = true;
        each_node(body, &mut |node| {
            let same = match (&place, self.place(node)) {
                (Some(place), Some(other)) => *place == other,
                // `S { n }` reads `n`; an indexed target has only its text.
                (Some(_), None) => {
                    node.kind() == "shorthand_field_identifier" && self.text(node) == text
                }
                (None, None) => self.text(bare(node)) == text,
                (None, Some(_)) => false,
            };
            if same {
                let step = node
                    .parent()
                    .filter(|step| step.kind() == "compound_assignment_expr")
                    .filter(|step| step.child_by_field_name("left") == Some(node))
                    .and_then(|step| step.child_by_field_name("operator"))
                    .and_then(|operator| commuting_family(self.text(operator)));
                commute &= step.is_some() && step == *family.get_or_insert(step);
            }
            !same
        });
        commute
    }

    /// Whether `body` is the closure of `for_each` or `inspect`, whose value
    /// goes nowhere.
    fn is_run_for_effect(&self, body: Node<'t>) -> bool {
        body.parent()
            .and_then(|closure| closure.parent())
            .and_then(|arguments| arguments.parent())
            .and_then(method_call)
            .is_some_and(|(_, method)| matches!(self.text(method), "for_each" | "inspect"))
    }

    /// A call made in one step of a loop. `None` when it adds to something
    /// that outlives the step without keeping the order.
    fn judge_step_call(&self, call: Node<'t>, body: Node<'t>) -> Option<Judged> {
        let mutates_outside = call
            .child_by_field_name("arguments")
            .is_some_and(|arguments| {
                let mut cursor = arguments.walk();
                arguments.named_children(&mut cursor).any(|argument| {
                    argument.kind() == "reference_expression"
                        && argument
                            .child(1)
                            .is_some_and(|c| c.kind() == "mutable_specifier")
                        && !self.is_local_to(argument, body)
                })
            });
        if mutates_outside {
            return Some(LOOP_EFFECT);
        }
        let is_statement = {
            let mut above = call.parent();
            while above.is_some_and(|a| a.kind() == "try_expression") {
                above = above.and_then(|a| a.parent());
            }
            above.is_some_and(|a| a.kind() == "expression_statement")
                || (call == body && self.is_run_for_effect(body))
        };
        let Some((receiver, method)) = method_call(call) else {
            let callee = call.child_by_field_name("function")?;
            let harmless = !is_statement || last_segment(self.text(callee)) == "drop";
            return Some(if harmless { SETTLED } else { LOOP_EFFECT });
        };
        if self.is_local_to(receiver, body) {
            return Some(SETTLED);
        }
        let at = call.start_byte();
        match self.text(method) {
            "write_all" | "write_str" => Some((Verdict::Exposed, "written")),
            "push" | "push_str" | "push_back" | "push_front" | "extend_from_slice" => {
                Some(self.judge_append(receiver, at, true))
            }
            "append" | "extend" => Some(self.judge_append(receiver, at, false)),
            "insert" => match self.type_of(receiver).map(|ty| ty.class) {
                Some(Class::Sequence) => Some(self.judge_append(receiver, at, true)),
                _ => None,
            },
            "and_modify" | "entry" | "or_default" | "or_insert" | "or_insert_with" | "remove"
            | "retain" => None,
            "unwrap" | "expect" | "ok" | "clear" | "reserve" => Some(SETTLED),
            _ if is_statement => Some(LOOP_EFFECT),
            _ => Some(SETTLED),
        }
    }

    /// `write!(out, ..)` and `println!(..)` in a loop.
    fn judge_macro(&self, node: Node<'t>, body: Node<'t>) -> Judged {
        let name = node
            .child_by_field_name("macro")
            .map_or("", |name| last_segment(self.text(name)));
        match name {
            "print" | "println" | "eprint" | "eprintln" => (Verdict::Exposed, "written"),
            "write" | "writeln" => {
                let mut target = None;
                each_node(node, &mut |part| {
                    if target.is_none() && matches!(part.kind(), "identifier" | "self") {
                        let is_name = node.child_by_field_name("macro") != Some(part);
                        target = is_name.then_some(part);
                    }
                    true
                });
                if target.is_some_and(|target| self.is_local_to(target, body)) {
                    SETTLED
                } else {
                    (Verdict::Exposed, "written")
                }
            }
            _ => SETTLED,
        }
    }

    /// Whether `node` reads a name bound inside the loop.
    fn mentions_local(&self, node: Node<'t>, body: Node<'t>) -> bool {
        let mut mentioned = false;
        each_node(node, &mut |part| {
            mentioned |= part.kind() == "identifier" && self.is_local_to(part, body);
            true
        });
        mentioned
    }
}

/// Integer updates of one family give the same value in any order. `%=` does
/// not even commute with itself.
fn commuting_family(operator: &str) -> Option<&str> {
    match operator {
        "+=" | "-=" => Some("+="),
        "*=" | "/=" | "&=" | "|=" | "^=" | "<<=" | ">>=" => Some(operator),
        _ => None,
    }
}

/// The last segment of a path, without a turbofish.
fn last_segment(path: &str) -> &str {
    let path = path.split("::<").next().unwrap_or(path);
    path.rsplit("::").next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::super::super::effects::Imports;
    use super::super::super::near_clones::rust_parser;
    use super::super::types::TypeDecls;
    use super::*;

    /// The walk [`each_node`] must reproduce, through `named_children`.
    fn reference_walk<'t>(node: Node<'t>, visit: &mut impl FnMut(Node<'t>) -> bool) {
        if visit(node) {
            let mut cursor = node.walk();
            let children: Vec<Node<'t>> = node.named_children(&mut cursor).collect();
            for child in children {
                reference_walk(child, visit);
            }
        }
    }

    #[test]
    fn each_node_visits_named_nodes_in_source_order_and_stays_inside_its_root() {
        let tree = rust_parser()
            .expect("the Rust grammar loads")
            .parse(include_str!("flow.rs"), None)
            .expect("a tree");
        let mut roots = Vec::new();
        reference_walk(tree.root_node(), &mut |node| {
            if matches!(node.kind(), "function_item" | "match_arm" | "identifier") {
                roots.push(node);
            }
            true
        });
        roots.push(tree.root_node());
        assert!(roots.len() > 100, "the source holds roots of every shape");
        for root in roots {
            for skipped in ["", "function_item", "arguments", "closure_expression"] {
                let (mut walked, mut expected) = (Vec::new(), Vec::new());
                each_node(root, &mut |node| {
                    walked.push(node);
                    node.kind() != skipped
                });
                reference_walk(root, &mut |node| {
                    expected.push(node);
                    node.kind() != skipped
                });
                assert_eq!(walked, expected, "{root:?} without {skipped:?}");
            }
        }
    }

    /// Whether finding the sites of `source` read its bindings and its sorts.
    fn reads(source: &str) -> (usize, bool, bool) {
        let imports = Imports::new();
        let types = TypeReader::new(
            &imports,
            TypeDecls::new(),
            rust_parser().expect("the Rust grammar loads"),
        );
        let tree = types.parse(source).expect("clean source");
        let returned = |_: &str| None;
        let body =
            Body::new(&tree, source, (None, "a.rs"), "f", &types, &returned).expect("a function");
        let sites = body.sites().sites.len();
        (
            sites,
            body.bindings.get().is_some(),
            body.sorts.get().is_some(),
        )
    }

    #[test]
    fn a_body_pays_only_for_what_its_iterations_ask() {
        assert_eq!(
            reads("fn f(a: Vec<u8>) { let mut b = a.len(); b += 1; g(b); }"),
            (0, false, false),
            "no iteration: nothing asks for a type"
        );
        assert_eq!(
            reads("fn f(a: Vec<u8>) { for x in a { g(x); } }"),
            (0, true, false),
            "an iteration in a known order needs no sort"
        );
        assert_eq!(
            reads(
                "fn f(a: &std::collections::HashSet<u8>) -> Vec<u8> {\n\
                 let mut b: Vec<u8> = a.iter().copied().collect(); b.sort(); b }"
            ),
            (1, true, true),
            "a list in random order is looked up among the sorts"
        );
    }
}
