//! Where the items of one iteration go inside one function body.
//!
//! The walk starts at each iteration over a random-order collection and climbs
//! outward: through the adapters that keep the order (`map`, `filter`), to the
//! call, loop or binding that consumes it. A consumer either cannot show the
//! order (`count`, a `BTreeMap`, a list that is sorted afterwards), or shows
//! it, or is one this module does not judge.

mod steps;

use std::cell::OnceCell;

use tree_sitter::{Node, Tree};

use self::steps::{Effects, UNKNOWN_SUM};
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
/// A `BinaryHeap` read other than from its greatest item down.
const HEAP_ORDER: Judged = (Verdict::Unclear, "heap_order");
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

/// Methods that iterate over a map or a set.
const ITERATES: [&str; 15] = [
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
    "retain",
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
    /// Settled for integers only.
    Adds,
    /// Depends on the collection built.
    Collects,
    /// Depends on what the closure does.
    Loops,
}

/// One name bound inside the function.
struct Binding<'t> {
    name: &'t str,
    /// Where the name stands in its pattern.
    at: usize,
    /// Bytes where the name is visible.
    from: usize,
    to: usize,
    /// Declared `mut`.
    mutable: bool,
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

/// Reads the lock expression off an expression that yields its guard.
pub(in crate::query) type GuardedBy = for<'n> fn(Node<'n>, &str) -> Option<Node<'n>>;

/// Where the value of a name comes from.
#[derive(Debug, Clone, Copy)]
pub(in crate::query) enum Origin<'t> {
    /// A parameter of the function: its pattern.
    Parameter(Node<'t>),
    /// A `let`: the value it is given.
    Value(Node<'t>),
    /// Bound another way, such as by a pattern.
    Other,
    /// Not bound in the function.
    Free,
}

/// One function body under analysis.
pub(in crate::query) struct Body<'t, 'a, 'g> {
    pub(in crate::query) source: &'t str,
    pub(in crate::query) function: Node<'t>,
    pub(in crate::query) file: FileKey<'a>,
    /// The method's qualified name, for `self`.
    pub(in crate::query) name: &'a str,
    pub(in crate::query) types: &'t TypeReader<'a, 'g>,
    /// The return type of a repository function this one calls, by the last
    /// segment of the callee.
    pub(in crate::query) returned: &'t dyn Fn(&str) -> Option<Ty<'a>>,
    /// Every name the function binds. Read on the first lookup: most
    /// functions iterate over nothing and never ask.
    bindings: OnceCell<Vec<Binding<'t>>>,
    /// Every place that is sorted, and the call that sorts it. Read when the
    /// first list in random order needs it.
    sorts: OnceCell<Vec<(Place, Node<'t>)>>,
    /// The lock that an expression guards, when it is a lock guard. Set, types
    /// are read through guards; [`Self::new`] leaves it out.
    pub(in crate::query) guarded: Option<GuardedBy>,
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
pub(in crate::query) fn bare(mut node: Node<'_>) -> Node<'_> {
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
    pub(in crate::query) fn new(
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
            guarded: None,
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
                        let is_mut = |holder: Node<'t>| {
                            let mut cursor = holder.walk();
                            holder
                                .children(&mut cursor)
                                .any(|child| child.kind() == "mutable_specifier")
                        };
                        found.push(Binding {
                            name: text(part, self.source),
                            at: part.start_byte(),
                            from,
                            to,
                            mutable: is_mut(node)
                                || part
                                    .parent()
                                    .is_some_and(|p| p.kind() == "mut_pattern" || is_mut(p)),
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

    /// Which variable the name at `node` is: where the pattern that binds it
    /// has the name. `None` when the function does not bind it.
    pub(in crate::query) fn bound_at(&self, node: Node<'t>) -> Option<usize> {
        let binding = self.lookup(self.text(node), node.start_byte())?;
        Some(binding.at)
    }

    /// Where the value of the name at `node` comes from.
    pub(in crate::query) fn origin(&self, node: Node<'t>) -> Origin<'t> {
        let Some(binding) = self.lookup(self.text(node), node.start_byte()) else {
            return Origin::Free;
        };
        match binding.stated {
            Stated::Value(value) => Origin::Value(value),
            Stated::Type(ty) => match ty.parent() {
                Some(parent) if parent.kind() == "let_declaration" => parent
                    .child_by_field_name("value")
                    .map_or(Origin::Other, Origin::Value),
                Some(parent)
                    if parent.kind() == "parameter"
                        && enclosing_callable(parent) == Some(self.function) =>
                {
                    parent
                        .child_by_field_name("pattern")
                        .map_or(Origin::Other, Origin::Parameter)
                }
                _ => Origin::Other,
            },
            _ => Origin::Other,
        }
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

    pub(in crate::query) fn type_of(&self, node: Node<'t>) -> Option<Ty<'a>> {
        self.type_within(node, MAX_TYPE_STEPS)
    }

    fn type_within(&self, node: Node<'t>, steps: usize) -> Option<Ty<'a>> {
        let steps = steps.checked_sub(1)?;
        let node = bare(node);
        if let Some(lock) = self.lock_behind(node)
            && let Some((_, guarded)) = self.type_within(lock, steps).as_ref().and_then(Ty::lock)
        {
            return guarded.cloned();
        }
        match node.kind() {
            "self" => Some(self.types.owner_of(self.name, self.file)),
            "identifier" => {
                let read = |ty| self.read_type(ty);
                match self.lookup(self.text(node), node.start_byte())?.stated {
                    Stated::Type(ty) => Some(read(ty)),
                    Stated::Value(value) => self.type_within(value, steps),
                    Stated::TypePart(ty, at) => read(ty).part(at),
                    Stated::ValuePart(value, at) => self.type_within(value, steps)?.part(at),
                    // `Ok(guard)` of a lock: the guard is read through already.
                    Stated::Inside(value, _) if self.lock_behind(value).is_some() => {
                        self.type_within(value, steps)
                    }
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
            "integer_literal" => Some(TypeReader::literal(Class::Integer, self.file)),
            "float_literal" => Some(TypeReader::literal(Class::Float, self.file)),
            "array_expression" => Some(TypeReader::literal(Class::Sequence, self.file)),
            "call_expression" => self.type_of_call(node, steps),
            "struct_expression" => {
                let name = node.child_by_field_name("name")?;
                Some(
                    self.types
                        .constructed(name, self.source, self.file)
                        .owned_by(&self.types.owner_of(self.name, self.file)),
                )
            }
            _ => None,
        }
    }

    /// The lock whose guard `node` is, when guards are read through.
    fn lock_behind(&self, node: Node<'t>) -> Option<Node<'t>> {
        self.guarded?(node, self.source)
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
                        "for" => self.judge_loop(node).verdict(),
                        "extend" => self.judge_extend(node),
                        "retain" => self.judge_closures(node).verdict(),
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
                | Class::Heap
                | Class::Integer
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
        // `extract_if` takes a closure itself, and removes only the items it
        // gets to.
        let mut effects = self.judge_closures(node);
        effects.accumulates |= method_call(node).is_some_and(|(_, m)| self.text(m) == "extract_if");
        let consumed = self.judge_consumer(node, &mut effects);
        worse(consumed, effects.verdict())
    }

    fn judge_consumer(&self, node: Node<'t>, effects: &mut Effects) -> Judged {
        let mut node = node;
        loop {
            if let Some(call) = call_on(node) {
                let Some((_, method)) = method_call(call) else {
                    return PASSED_ON;
                };
                *effects = effects.and(self.judge_closures(call));
                let method = self.text(method);
                let step = iterator_method(method);
                effects.stops |= matches!(step, Step::Picks) || matches!(method, "any" | "all");
                match step {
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
                    Step::Collects => match self.judge_collect(call, effects) {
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
                "for_expression" => {
                    let steps = self.judge_loop(parent);
                    *effects = effects.and(steps);
                    return steps.judged;
                }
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

    /// `BTreeSet::from_iter(items)`.
    fn judge_built(&self, call: Node<'t>) -> Judged {
        match self.type_of(call).map(|ty| ty.class) {
            Some(Class::Sorted | Class::Hash) => SETTLED,
            Some(Class::Heap) => self.judge_built_heap(call),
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

    /// A heap built by `call`, whose inner order depends on the order of its
    /// items.
    fn judge_built_heap(&self, call: Node<'t>) -> Judged {
        let drained = call_on(call)
            .and_then(method_call)
            .is_some_and(|(_, method)| shows_heap_in_order(self.text(method)));
        if drained {
            SETTLED
        } else {
            self.judge_heap(self.destination(call).1.as_ref())
        }
    }

    /// A heap filled in random order. Settled when it is a local that is
    /// only read from its greatest item down.
    fn judge_heap(&self, place: Option<&Place>) -> Judged {
        let Some(place) = place else {
            return HEAP_ORDER;
        };
        let is_owned = place.bound_at.is_some_and(|from| {
            self.bindings
                .get_or_init(|| self.find_bindings())
                .iter()
                .any(|b| {
                    let is_value = match b.stated {
                        Stated::Value(value) => value.kind() == "call_expression",
                        Stated::Type(ty) => {
                            ty.kind() != "reference_type"
                                && ty.parent().map(|p| p.kind()) == Some("let_declaration")
                        }
                        _ => false,
                    };
                    b.from == from && b.name == place.text && is_value
                })
        });
        let mut in_order = is_owned;
        each_node(self.function, &mut |node| {
            if in_order && self.place(node).as_ref() == Some(place) {
                in_order = call_on(node)
                    .and_then(method_call)
                    .is_some_and(|(_, method)| shows_heap_in_order(self.text(method)))
                    || node
                        .parent()
                        .and_then(|arguments| arguments.parent())
                        .and_then(|call| call.child_by_field_name("function"))
                        .is_some_and(|callee| self.text(callee) == "drop");
            }
            in_order
        });
        if in_order { SETTLED } else { HEAP_ORDER }
    }

    /// `Err` when the built list is iterated or measured on the spot.
    fn judge_collect(&self, call: Node<'t>, effects: &mut Effects) -> Result<Judged, Node<'t>> {
        let (stated, place) = self.destination(call);
        let built = turbofish(call)
            .map(|ty| self.types.read(ty, self.source, self.file))
            .or(stated);
        // A `Result` or an `Option` stops at the first item without a value.
        effects.stops |= built.as_ref().is_some_and(|ty| ty.class == Class::Wrapper);
        let class = built.map(|ty| ty.unwrapped().class);
        let sorted = place.and_then(|p| self.sorted_after(&p, call.start_byte()));
        match (class, sorted) {
            (Some(Class::Sorted | Class::Hash), _) => Ok(SETTLED),
            (Some(Class::Heap), _) => Ok(self.judge_built_heap(call)),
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
        match ty.map(|ty| ty.unwrapped().class) {
            Some(Class::Float) => (Verdict::Exposed, "float_sum"),
            Some(Class::Integer) => SETTLED,
            _ => UNKNOWN_SUM,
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
        if class == Some(Class::Heap) {
            return self.judge_heap(place.as_ref());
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
}

/// Whether a method of a `BinaryHeap` shows its items only from the greatest
/// down, or none of them.
fn shows_heap_in_order(method: &str) -> bool {
    matches!(
        method,
        "append"
            | "clear"
            | "extend"
            | "into_sorted_vec"
            | "is_empty"
            | "len"
            | "peek"
            | "pop"
            | "push"
            | "reserve"
    )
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
