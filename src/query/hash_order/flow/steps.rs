//! What one step of an iteration leaves behind for the next step or the
//! caller.
//!
//! The verdict is an allow-list: a step is settled when every part of it is
//! known not to show the order, and [`LOOP_EFFECT`] when a part is not known.
//! A call whose value the step uses is taken for a computation, unless it can
//! write through its receiver or an argument.

use tree_sitter::Node;

use super::super::types::Class;
use super::{
    APPENDED, Binding, Body, Judged, LOOP_EFFECT, PASSED_ON, SETTLED, Stated, Verdict,
    commuting_family, each_node, enclosing_callable, last_segment, method_call, root_name, worse,
};

const WRITTEN: Judged = (Verdict::Exposed, "written");
const EXPOSED_SUM: Judged = (Verdict::Exposed, "float_sum");
/// A sum of values whose type nothing states.
pub(super) const UNKNOWN_SUM: Judged = (Verdict::Unclear, "float_sum");
/// Two ways out of one loop: the item that comes first picks one.
const FIRST_EXIT: Judged = (Verdict::Unclear, "first_match");

/// What the steps of one iteration do.
#[derive(Clone, Copy)]
pub(super) struct Effects {
    /// What the steps show when every one of them runs.
    pub(super) judged: Judged,
    /// They add to something that outlives the iteration, in a way that shows
    /// the order only when some of them do not run.
    pub(super) accumulates: bool,
    /// The iteration can end before its last item.
    pub(super) stops: bool,
}

impl Effects {
    pub(super) const NONE: Self = Self {
        judged: SETTLED,
        accumulates: false,
        stops: false,
    };

    pub(super) fn and(self, other: Self) -> Self {
        Self {
            judged: worse(self.judged, other.judged),
            accumulates: self.accumulates || other.accumulates,
            stops: self.stops || other.stops,
        }
    }

    /// Which items were added before the iteration stopped depends on the
    /// order.
    pub(super) fn verdict(self) -> Judged {
        if self.accumulates && self.stops {
            worse(self.judged, LOOP_EFFECT)
        } else {
            self.judged
        }
    }
}

/// How control leaves the iteration.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// To the code after a loop.
    Loop,
    /// Out of the function or closure around the loop.
    Callable,
}

/// Iterator methods that call their closure once per item.
const RUNS_CLOSURE: [&str; 10] = [
    "all",
    "any",
    "filter",
    "filter_map",
    "find",
    "find_map",
    "flat_map",
    "inspect",
    "map",
    "retain",
];

/// Macros that neither write nor leave anything behind. A panic ends the
/// program's answer altogether.
const PURE_MACROS: [&str; 18] = [
    "anyhow",
    "assert",
    "assert_eq",
    "assert_ne",
    "bail",
    "concat",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "ensure",
    "format",
    "format_args",
    "json",
    "matches",
    "panic",
    "todo",
    "unreachable",
    "vec",
];

/// Methods that pass on the value they are called on.
const UNWRAPS: [&str; 4] = ["expect", "ok", "unwrap", "unwrap_or_default"];

/// Methods that answer from a value they do not change.
const READS: [&str; 24] = [
    "binary_search",
    "bytes",
    "chars",
    "clone",
    "cmp",
    "contains",
    "contains_key",
    "copied",
    "cloned",
    "ends_with",
    "eq",
    "first",
    "get",
    "iter",
    "keys",
    "last",
    "len",
    "lines",
    "map_or",
    "range",
    "split",
    "starts_with",
    "trim",
    "values",
];

fn only_reads(method: &str) -> bool {
    READS.contains(&method)
        || method.starts_with("is_")
        || method.starts_with("to_")
        || (method.starts_with("as_") && !method.ends_with("_mut"))
}

/// Methods that write through a shared reference.
fn writes_through_shared(method: &str) -> bool {
    method.starts_with("fetch_")
        || matches!(
            method,
            "replace" | "send" | "set" | "store" | "swap" | "try_send"
        )
}

/// Methods that lend a part of what they are called on, to be written to.
fn lends(method: &str) -> bool {
    method.ends_with("_mut") || lends_shared(method) || lends_entry(method)
}

/// Methods that lend a part for writing out of a shared reference.
fn lends_shared(method: &str) -> bool {
    matches!(method, "borrow_mut" | "lock" | "write")
}

/// Methods of a map that lead to the value under one key.
fn lends_entry(method: &str) -> bool {
    matches!(
        method,
        "and_modify"
            | "entry"
            | "or_default"
            | "or_insert"
            | "or_insert_with"
            | "or_insert_with_key"
    )
}

/// Methods that change only the list, set or map they are called on.
fn changes_only_itself(method: &str) -> bool {
    method.starts_with("sort")
        || method.starts_with("dedup")
        || matches!(
            method,
            "append"
                | "clear"
                | "drain"
                | "extend"
                | "extend_from_slice"
                | "insert"
                | "pop"
                | "push"
                | "push_back"
                | "push_front"
                | "push_str"
                | "remove"
                | "reserve"
                | "resize"
                | "retain"
                | "reverse"
                | "truncate"
        )
}

fn is_loop(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "for_expression" | "while_expression" | "loop_expression"
    )
}

/// The first direct child of a kind.
fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

impl<'t> Body<'t, '_, '_> {
    /// What the closures given to an iterator method do for each item.
    pub(super) fn judge_closures(&self, call: Node<'t>) -> Effects {
        let Some(arguments) = call.child_by_field_name("arguments") else {
            return Effects::NONE;
        };
        let runs_closure =
            method_call(call).is_some_and(|(_, m)| RUNS_CLOSURE.contains(&self.text(m)));
        let mut cursor = arguments.walk();
        arguments
            .named_children(&mut cursor)
            .map(|argument| {
                if argument.kind() == "closure_expression" {
                    return argument
                        .child_by_field_name("body")
                        .map_or(Effects::NONE, |body| self.judge_body(body));
                }
                // A closure under a name may write to what it captured.
                let judged = if runs_closure && self.can_change(argument) {
                    PASSED_ON
                } else {
                    SETTLED
                };
                Effects {
                    judged,
                    ..Effects::NONE
                }
            })
            .fold(Effects::NONE, Effects::and)
    }

    pub(super) fn judge_loop(&self, node: Node<'t>) -> Effects {
        node.child_by_field_name("body").map_or(
            Effects {
                judged: PASSED_ON,
                ..Effects::NONE
            },
            |body| self.judge_body(body),
        )
    }

    /// What one step of a loop leaves behind for the next step or the caller.
    fn judge_body(&self, body: Node<'t>) -> Effects {
        let mut worst = SETTLED;
        let mut note = |judged: Judged| {
            // The first finding of the worst kind names the row.
            if judged.0 < worst.0 {
                worst = judged;
            }
        };
        // What the steps add to, and whether through a call.
        let mut added: Vec<(Node<'t>, bool)> = Vec::new();
        let mut stops_loop = false;
        let mut stops_callable = false;
        let mut outcomes: Vec<String> = Vec::new();
        each_node(body, &mut |node| {
            match node.kind() {
                "function_item" => return false,
                "macro_invocation" => note(self.judge_macro(node, body)),
                "yield_expression" => note(PASSED_ON),
                "return_expression"
                | "break_expression"
                | "continue_expression"
                | "try_expression" => {
                    if let Some(exit) = self.exit(node, body) {
                        stops_loop |= exit == Exit::Loop;
                        stops_callable |= exit == Exit::Callable;
                        // Which of several errors `?` returns is not judged.
                        if node.kind() != "try_expression" {
                            if node.kind() != "continue_expression"
                                && self.mentions_bound_in(node, body)
                            {
                                note((Verdict::Exposed, "first_match"));
                            }
                            let outcome = self.outcome(node);
                            if !outcomes.contains(&outcome) {
                                outcomes.push(outcome);
                            }
                        }
                    }
                }
                "assignment_expression" => {
                    if let (Some(left), Some(right)) = (
                        node.child_by_field_name("left"),
                        node.child_by_field_name("right"),
                    ) && !self.is_local_to(left, body)
                    {
                        let same_value = right.kind().ends_with("_literal")
                            && self.place(left).is_some_and(|place| {
                                self.only_ever_set_to(&place, self.text(right), body)
                            });
                        if self.is_slot_of_item(left, body)
                            || (same_value && !self.is_followed_by_exit(node, body))
                        {
                            added.push((left, false));
                        } else if !same_value {
                            note(LOOP_EFFECT);
                        }
                    }
                }
                "compound_assignment_expr" => {
                    if let Some(left) = node
                        .child_by_field_name("left")
                        .filter(|left| !self.is_local_to(*left, body))
                    {
                        match self.judge_update(node, left, body) {
                            SETTLED => added.push((left, false)),
                            judged => note(judged),
                        }
                    }
                }
                "call_expression" => match self.judge_step_call(node, body) {
                    Step::Known(judged) => note(judged),
                    Step::AddsTo(target) => added.push((target, true)),
                },
                _ => {}
            }
            true
        });
        if outcomes.len() > 1 {
            note(FIRST_EXIT);
        }
        // A size or a copy taken between two steps shows what came before.
        if added
            .iter()
            .any(|(target, by_call)| *by_call && self.is_read_between_steps(*target, body))
        {
            note(LOOP_EFFECT);
        }
        let outlives = |(target, _): &(Node<'t>, bool)| !self.dies_with_callable(*target, body);
        Effects {
            judged: worst,
            accumulates: !added.is_empty(),
            stops: stops_loop || (stops_callable && added.iter().any(outlives)),
        }
    }

    // ── leaving early ───────────────────────────────────────────────────────

    /// How `node` ends the iteration that `body` is one step of. `None` when
    /// it ends one step, an inner loop or a closure inside the step.
    fn exit(&self, node: Node<'t>, body: Node<'t>) -> Option<Exit> {
        let iteration = body.parent()?;
        // A `return` in a closure ends one step, not the iteration.
        if iteration.kind() == "closure_expression"
            || enclosing_callable(node) != enclosing_callable(body)
        {
            return None;
        }
        if matches!(node.kind(), "return_expression" | "try_expression") {
            return Some(Exit::Callable);
        }
        let label = child_of_kind(node, "label").map(|label| self.text(label));
        let mut above = node.parent();
        while let Some(target) = above {
            let is_target = label.map_or_else(
                || is_loop(target),
                |label| child_of_kind(target, "label").is_some_and(|l| self.text(l) == label),
            );
            if is_target {
                let leaves = if target == iteration {
                    node.kind() == "break_expression"
                } else {
                    target.start_byte() < iteration.start_byte()
                };
                return leaves.then_some(Exit::Loop);
            }
            above = target.parent();
        }
        // The label is outside the stored body: not possible in clean source.
        Some(Exit::Loop)
    }

    /// What an exit leaves behind: its own text and the flags set right
    /// before it. Two exits with one outcome are one.
    fn outcome(&self, exit: Node<'t>) -> String {
        let mut outcome = self.text(exit).to_owned();
        let mut statement = exit
            .parent()
            .filter(|parent| parent.kind() == "expression_statement")
            .unwrap_or(exit);
        while let Some(before) = statement.prev_named_sibling().filter(|before| {
            before
                .named_child(0)
                .is_some_and(|inner| inner.kind() == "assignment_expression")
        }) {
            outcome.insert_str(0, self.text(before));
            statement = before;
        }
        outcome
    }

    /// Whether the statements after the assignment `node` are assignments up
    /// to one that ends the iteration (`found = true; break;`).
    fn is_followed_by_exit(&self, node: Node<'t>, body: Node<'t>) -> bool {
        let mut statement = node.parent();
        while let Some(next) = statement.and_then(|s| s.next_named_sibling()) {
            let inner = if next.kind() == "expression_statement" {
                next.named_child(0).unwrap_or(next)
            } else {
                next
            };
            match inner.kind() {
                "assignment_expression" => statement = Some(next),
                "return_expression" | "break_expression" | "continue_expression" => {
                    return self.exit(inner, body).is_some();
                }
                _ => return false,
            }
        }
        false
    }

    /// Whether nobody sees `target` after a `return` from inside the loop: it
    /// is a value, not a borrow, that a `let` of the same callable owns.
    fn dies_with_callable(&self, target: Node<'t>, body: Node<'t>) -> bool {
        let callable = enclosing_callable(body).unwrap_or(self.function);
        let Some(binding) = root_name(target).and_then(|root| self.binding_of(root)) else {
            return false;
        };
        if binding.from <= callable.start_byte() {
            return false;
        }
        match binding.stated {
            Stated::Type(ty) => {
                ty.parent().map(|p| p.kind()) == Some("let_declaration")
                    && !self.text(ty).contains('&')
            }
            Stated::Value(value) => {
                value.kind().ends_with("_literal")
                    || matches!(value.kind(), "macro_invocation" | "struct_expression")
                    || (value.kind() == "call_expression"
                        && self
                            .type_of(value)
                            .is_some_and(|ty| ty.basis == "constructor"))
            }
            Stated::TypePart(..) | Stated::ValuePart(..) | Stated::Inside(..) | Stated::Nothing => {
                false
            }
        }
    }

    // ── names ───────────────────────────────────────────────────────────────

    fn binding_of(&self, name: Node<'t>) -> Option<&Binding<'t>> {
        self.lookup(self.text(name), name.start_byte())
    }

    /// The value a name borrows for writing (`out.entry(k).or_default()`,
    /// `&mut out`), when what states it says so.
    fn borrows(&self, binding: &Binding<'t>) -> Option<Node<'t>> {
        let (Stated::Value(value) | Stated::Inside(value, _) | Stated::ValuePart(value, _)) =
            binding.stated
        else {
            return None;
        };
        let mut node = value;
        loop {
            node = match node.kind() {
                "reference_expression" => {
                    if child_of_kind(node, "mutable_specifier").is_some() {
                        return Some(value);
                    }
                    node.child_by_field_name("value")?
                }
                "parenthesized_expression" | "try_expression" => node.named_child(0)?,
                "call_expression" => {
                    let (receiver, method) = method_call(node)?;
                    if lends(self.text(method)) {
                        return Some(value);
                    }
                    receiver
                }
                _ => return None,
            };
        }
    }

    /// Whether what `node` names lives inside `scope` only: bound there, and
    /// not a borrow of something outside.
    fn is_local_to(&self, node: Node<'t>, scope: Node<'t>) -> bool {
        root_name(node)
            .and_then(|root| self.binding_of(root))
            .is_some_and(|binding| {
                binding.from >= scope.start_byte()
                    && self
                        .borrows(binding)
                        .is_none_or(|value| self.is_local_to(value, scope))
            })
    }

    /// Whether `node` reads a name bound inside the loop.
    fn mentions_bound_in(&self, node: Node<'t>, body: Node<'t>) -> bool {
        let mut mentioned = false;
        each_node(node, &mut |part| {
            mentioned |= part.kind() == "identifier"
                && self
                    .binding_of(part)
                    .is_some_and(|binding| binding.from >= body.start_byte());
            true
        });
        mentioned
    }

    /// Whether `target` is one slot per item, like an insert under its key:
    /// `out[k]`, `*out.entry(k).or_default()`, or a name for one of these.
    /// Only the index or the key counts, not a value such as `or_insert(k)`.
    fn is_slot_of_item(&self, target: Node<'t>, body: Node<'t>) -> bool {
        let mut node = target;
        loop {
            let (inner, key) = match node.kind() {
                "index_expression" => (node.named_child(0), node.named_child(1)),
                "field_expression" | "reference_expression" => {
                    (node.child_by_field_name("value"), None)
                }
                "parenthesized_expression" | "unary_expression" | "try_expression" => {
                    (node.named_child(0), None)
                }
                "call_expression" => {
                    let Some((receiver, method)) = method_call(node) else {
                        return false;
                    };
                    let key = matches!(self.text(method), "entry" | "get_mut" | "index_mut")
                        .then(|| node.child_by_field_name("arguments")?.named_child(0))
                        .flatten();
                    (Some(receiver), key)
                }
                "identifier" => {
                    return self
                        .binding_of(node)
                        .filter(|binding| binding.from >= body.start_byte())
                        .and_then(|binding| self.borrows(binding))
                        .is_some_and(|value| self.is_slot_of_item(value, body));
                }
                _ => return false,
            };
            if key.is_some_and(|key| self.mentions_bound_in(key, body)) {
                return true;
            }
            let Some(inner) = inner else {
                return false;
            };
            node = inner;
        }
    }

    /// Whether a method called on `receiver`, or a function given it, can
    /// write through it. A fresh value cannot be seen elsewhere.
    fn can_change(&self, receiver: Node<'t>) -> bool {
        let mut node = receiver;
        loop {
            node = match node.kind() {
                "reference_expression" => {
                    if child_of_kind(node, "mutable_specifier").is_some() {
                        return true;
                    }
                    let Some(value) = node.child_by_field_name("value") else {
                        return true;
                    };
                    value
                }
                "call_expression" => {
                    let Some((receiver, method)) = method_call(node) else {
                        return false;
                    };
                    let method = self.text(method);
                    if lends_shared(method) {
                        return true;
                    }
                    if !lends(method) && !UNWRAPS.contains(&method) {
                        return false;
                    }
                    receiver
                }
                "parenthesized_expression"
                | "unary_expression"
                | "try_expression"
                | "index_expression" => match node.named_child(0) {
                    Some(inner) => inner,
                    None => return true,
                },
                "field_expression" => match node.child_by_field_name("value") {
                    Some(value) => value,
                    None => return true,
                },
                "self" => {
                    return self
                        .function
                        .child_by_field_name("parameters")
                        .and_then(|parameters| child_of_kind(parameters, "self_parameter"))
                        .is_some_and(|own| child_of_kind(own, "mutable_specifier").is_some());
                }
                "identifier" => {
                    return self
                        .binding_of(node)
                        .is_some_and(|binding| self.is_exclusive(binding));
                }
                // A literal, a range, a constant.
                _ => return false,
            };
        }
    }

    /// Whether a name owns its value mutably or borrows it for writing. Also
    /// when nothing states what it is.
    fn is_exclusive(&self, binding: &Binding<'t>) -> bool {
        binding.mutable
            || match binding.stated {
                Stated::Type(ty) | Stated::TypePart(ty, _) => {
                    let ty = self.text(ty);
                    ty.contains("mut ") || ty.contains("FnMut")
                }
                Stated::Value(value) | Stated::Inside(value, _) | Stated::ValuePart(value, _) => {
                    self.borrows(binding).is_some()
                        || (value.kind() == "identifier" && self.can_change(value))
                }
                Stated::Nothing => true,
            }
    }

    /// Whether a function gets `argument` in a form it can write through.
    fn is_lent_for_writing(&self, argument: Node<'t>, body: Node<'t>) -> bool {
        let exclusive = match argument.kind() {
            "reference_expression" => child_of_kind(argument, "mutable_specifier").is_some(),
            // `add(out)`, where `out` is a `&mut` already.
            "identifier" => self.binding_of(argument).is_some_and(|binding| {
                self.borrows(binding).is_some()
                    || matches!(binding.stated, Stated::Type(ty)
                        if ty.kind() == "reference_type"
                            && child_of_kind(ty, "mutable_specifier").is_some())
            }),
            _ => false,
        };
        exclusive && !self.is_local_to(argument, body)
    }

    // ── updates ─────────────────────────────────────────────────────────────

    /// `left += right` and the like. [`SETTLED`] when the steps commute.
    fn judge_update(&self, update: Node<'t>, left: Node<'t>, body: Node<'t>) -> Judged {
        let class = self.type_of(left).map(|ty| ty.class);
        match class {
            Some(Class::Sequence) => return APPENDED,
            Some(Class::Float) => return EXPOSED_SUM,
            _ => {}
        }
        if !self.steps_commute(left, body) {
            return LOOP_EFFECT;
        }
        // The bit operators have no float form.
        let is_bitwise = update
            .child_by_field_name("operator")
            .is_some_and(|op| self.text(op).starts_with(['&', '|', '^', '<', '>']));
        let right = update.child_by_field_name("right");
        if is_bitwise
            || class == Some(Class::Integer)
            || self.element_is_integer(left)
            || right.is_some_and(|right| self.is_integer(right))
        {
            return SETTLED;
        }
        match right.and_then(|right| self.type_of(right)) {
            Some(ty) if ty.class == Class::Float => EXPOSED_SUM,
            _ => UNKNOWN_SUM,
        }
    }

    /// Whether `node` is an element of a list of integers, or a map's value
    /// that starts at an integer (`*n.entry(k).or_insert(0)`).
    fn element_is_integer(&self, node: Node<'t>) -> bool {
        let node = super::bare(node);
        match node.kind() {
            "index_expression" => node
                .named_child(0)
                .and_then(|list| self.type_of(list))
                .is_some_and(|list| {
                    list.class == Class::Sequence
                        && list.args.first().map(|item| item.class) == Some(Class::Integer)
                }),
            "call_expression" => {
                method_call(node).is_some_and(|(_, m)| self.text(m) == "or_insert")
                    && node
                        .child_by_field_name("arguments")
                        .and_then(|arguments| arguments.named_child(0))
                        .is_some_and(|start| self.is_integer(start))
            }
            "identifier" => self
                .binding_of(node)
                .and_then(|binding| self.borrows(binding))
                .is_some_and(|value| self.element_is_integer(value)),
            _ => false,
        }
    }

    /// Whether an expression is an integer by how it is written.
    fn is_integer(&self, node: Node<'t>) -> bool {
        let part = |name| {
            node.child_by_field_name(name)
                .is_some_and(|part| self.is_integer(part))
        };
        match node.kind() {
            "parenthesized_expression" => node
                .named_child(0)
                .is_some_and(|inner| self.is_integer(inner)),
            // Both sides of an operator have one type.
            "binary_expression" => part("left") || part("right"),
            "type_cast_expression" => node.child_by_field_name("type").is_some_and(|ty| {
                self.types.read(ty, self.source, self.file).class == Class::Integer
            }),
            "call_expression" => {
                let method = method_call(node).map(|(_, method)| self.text(method));
                let from = node
                    .child_by_field_name("function")
                    .filter(|callee| callee.kind() == "scoped_identifier")
                    .and_then(|callee| callee.child_by_field_name("path"))
                    .is_some_and(|path| {
                        self.types.read(path, self.source, self.file).class == Class::Integer
                    });
                from || matches!(method, Some("len" | "count"))
                    || self.type_of(node).map(|ty| ty.class) == Some(Class::Integer)
            }
            _ => self.type_of(node).map(|ty| ty.class) == Some(Class::Integer),
        }
    }

    /// Whether the running value `target` ends the same in every order: each
    /// mention of it in `body` updates it, with operators that commute.
    fn steps_commute(&self, target: Node<'t>, body: Node<'t>) -> bool {
        let place = self.place(target);
        let text = self.text(super::bare(target));
        let mut family = None;
        let mut commute = true;
        each_node(body, &mut |node| {
            let same = match (&place, self.place(node)) {
                (Some(place), Some(other)) => *place == other,
                // `S { n }` reads `n`; an indexed target has only its text.
                (Some(_), None) => {
                    node.kind() == "shorthand_field_identifier" && self.text(node) == text
                }
                (None, None) => self.text(super::bare(node)) == text,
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

    /// Whether a step reads `target`, which the steps add to, other than
    /// under one key.
    fn is_read_between_steps(&self, target: Node<'t>, body: Node<'t>) -> bool {
        let Some(place) = self.place(target) else {
            return false;
        };
        let mut read = false;
        each_node(body, &mut |node| {
            if self.place(node).as_ref() != Some(&place) {
                return true;
            }
            read |= !super::call_on(node)
                .and_then(method_call)
                .is_some_and(|(_, method)| {
                    matches!(
                        self.text(method),
                        "append"
                            | "contains"
                            | "contains_key"
                            | "entry"
                            | "extend"
                            | "get"
                            | "get_mut"
                            | "insert"
                            | "push"
                            | "remove"
                            | "reserve"
                            | "retain"
                    )
                });
            false
        });
        read
    }

    // ── calls ───────────────────────────────────────────────────────────────

    /// Whether `body` is the closure of `for_each` or `inspect`, whose value
    /// goes nowhere.
    fn is_run_for_effect(&self, body: Node<'t>) -> bool {
        body.parent()
            .and_then(|closure| closure.parent())
            .and_then(|arguments| arguments.parent())
            .and_then(method_call)
            .is_some_and(|(_, method)| matches!(self.text(method), "for_each" | "inspect"))
    }

    /// Whether nothing reads the value of `call`, so that it is made for what
    /// it does.
    fn is_discarded(&self, call: Node<'t>, body: Node<'t>) -> bool {
        let mut node = call;
        loop {
            if node == body {
                return body.parent().is_some_and(is_loop) || self.is_run_for_effect(body);
            }
            let Some(parent) = node.parent() else {
                return false;
            };
            let field = |name| parent.child_by_field_name(name) == Some(node);
            node = match parent.kind() {
                "expression_statement" if self.text(parent).ends_with(';') => return true,
                "for_expression" | "while_expression" | "loop_expression" => return field("body"),
                "let_declaration" => {
                    return parent
                        .child_by_field_name("pattern")
                        .is_some_and(|pattern| self.text(pattern) == "_");
                }
                "expression_statement"
                | "try_expression"
                | "await_expression"
                | "parenthesized_expression"
                | "else_clause"
                | "unsafe_block"
                | "match_block" => parent,
                "block" if super::is_tail(node, parent) => parent,
                "if_expression" if field("consequence") || field("alternative") => parent,
                "match_arm" if field("value") => parent,
                "match_expression" if field("body") => parent,
                // `send(x).unwrap()` looks at the outcome only.
                "field_expression" => match super::call_on(node) {
                    Some(outer)
                        if method_call(outer)
                            .is_some_and(|(_, m)| UNWRAPS.contains(&self.text(m))) =>
                    {
                        outer
                    }
                    _ => return false,
                },
                _ => return false,
            };
        }
    }

    /// A call made in one step of a loop.
    fn judge_step_call(&self, call: Node<'t>, body: Node<'t>) -> Step<'t> {
        const HARMLESS: Step<'static> = Step::Known(SETTLED);
        const EFFECT: Step<'static> = Step::Known(LOOP_EFFECT);
        let lends_argument = call
            .child_by_field_name("arguments")
            .is_some_and(|arguments| {
                let mut cursor = arguments.walk();
                arguments
                    .named_children(&mut cursor)
                    .any(|argument| self.is_lent_for_writing(argument, body))
            });
        if lends_argument {
            return EFFECT;
        }
        let Some((receiver, method)) = method_call(call) else {
            let Some(callee) = call.child_by_field_name("function") else {
                return EFFECT;
            };
            // A closure under a name may write to what it captured.
            let writes = callee.kind() == "identifier"
                && !self.is_local_to(callee, body)
                && self.can_change(callee);
            let drops = matches!(last_segment(self.text(callee)), "drop" | "Ok" | "Some");
            return if writes || (!drops && self.is_discarded(call, body)) {
                EFFECT
            } else {
                HARMLESS
            };
        };
        let method = self.text(method);
        if UNWRAPS.contains(&method) || method == "reserve" {
            return HARMLESS;
        }
        if self.is_local_to(receiver, body) {
            // `job.run()`: the item itself is asked to do something.
            return if changes_only_itself(method)
                || lends(method)
                || self.is_built_in(receiver, body)
                || !self.is_discarded(call, body)
            {
                HARMLESS
            } else {
                EFFECT
            };
        }
        self.judge_outer_call(call, receiver, method, body)
    }

    /// Whether `node` names a value that one step builds for itself.
    fn is_built_in(&self, node: Node<'t>, body: Node<'t>) -> bool {
        root_name(node)
            .and_then(|root| self.binding_of(root))
            .is_some_and(|binding| {
                binding.from > body.start_byte()
                    && match binding.stated {
                        Stated::Value(value) => self
                            .type_of(value)
                            .is_some_and(|ty| ty.basis == "constructor"),
                        _ => false,
                    }
            })
    }

    /// A method called on something that outlives the step.
    fn judge_outer_call(
        &self,
        call: Node<'t>,
        receiver: Node<'t>,
        method: &str,
        body: Node<'t>,
    ) -> Step<'t> {
        let at = call.start_byte();
        let class = self.type_of(receiver).map(|ty| ty.class);
        let is_keyed = matches!(class, Some(Class::Sorted | Class::Hash));
        let append = |is_list| match self.judge_append(receiver, at, is_list) {
            SETTLED if is_keyed || class == Some(Class::Heap) => Step::AddsTo(receiver),
            judged => Step::Known(judged),
        };
        match method {
            "write_all" | "write_fmt" | "write_str" => Step::Known(WRITTEN),
            "push" | "push_str" | "push_back" | "push_front" | "extend_from_slice" => {
                append(!self.is_lent_part(receiver))
            }
            "append" | "extend" => append(false),
            // A map that remembers the order of its inserts.
            "insert" | "entry" if class == Some(Class::Sequence) => append(true),
            // One key for every item: the last one stays.
            "insert" if self.has_fixed_key(call, body) => Step::Known(LOOP_EFFECT),
            "insert" | "remove" if is_keyed || self.is_lent_part(receiver) => {
                Step::AddsTo(receiver)
            }
            "entry" | "retain" => Step::AddsTo(receiver),
            // One key for every item: the first one stays.
            "or_insert" | "or_insert_with"
                if !self.is_slot_of_item(receiver, body)
                    && call
                        .child_by_field_name("arguments")
                        .is_some_and(|value| self.mentions_bound_in(value, body)) =>
            {
                Step::Known(LOOP_EFFECT)
            }
            _ if lends(method) => Step::Known(SETTLED),
            _ if writes_through_shared(method)
                || (!only_reads(method) && self.can_change(receiver))
                || self.is_discarded(call, body) =>
            {
                Step::Known(LOOP_EFFECT)
            }
            _ => Step::Known(SETTLED),
        }
    }

    /// Whether a call `insert(key, value)` has a key that no name bound inside
    /// the step is part of.
    fn has_fixed_key(&self, insert: Node<'t>, body: Node<'t>) -> bool {
        insert
            .child_by_field_name("arguments")
            .filter(|arguments| arguments.named_child_count() == 2)
            .and_then(|arguments| arguments.named_child(0))
            .is_some_and(|key| !self.mentions_bound_in(key, body))
    }

    /// Whether `node` is a part that a map or another owner lends:
    /// `groups.entry(k).or_default()`, or a name for it.
    fn is_lent_part(&self, node: Node<'t>) -> bool {
        match node.kind() {
            "call_expression" => method_call(node).is_some_and(|(receiver, method)| {
                let method = self.text(method);
                lends(method) || (UNWRAPS.contains(&method) && self.is_lent_part(receiver))
            }),
            "field_expression" => node
                .child_by_field_name("value")
                .is_some_and(|owner| self.is_lent_part(owner)),
            "identifier" => self
                .binding_of(node)
                .and_then(|binding| self.borrows(binding))
                .is_some_and(|value| value.kind() != "reference_expression"),
            _ => false,
        }
    }

    /// `write!(out, ..)` and `println!(..)` in a loop.
    fn judge_macro(&self, node: Node<'t>, body: Node<'t>) -> Judged {
        let name = node
            .child_by_field_name("macro")
            .map_or("", |name| last_segment(self.text(name)));
        match name {
            "dbg" | "print" | "println" | "eprint" | "eprintln" => WRITTEN,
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
                    WRITTEN
                }
            }
            _ if PURE_MACROS.contains(&name) => SETTLED,
            _ => LOOP_EFFECT,
        }
    }
}

/// What a call in one step does.
enum Step<'t> {
    Known(Judged),
    /// It adds to something that outlives the step, without keeping the order.
    AddsTo(Node<'t>),
}
