//! Which lock guards are alive at each call of a Rust body.
//!
//! The body is walked in the order it runs. A guard bound by a `let` lives to
//! the end of its block, one in the middle of an expression to the end of the
//! statement, and one that a `match`, `if let`, `while let` or `for` looks at
//! to the end of that whole expression. `drop(guard)` and handing the guard on
//! end it early. Where branches meet, a guard counts as held only when every
//! branch that goes on still holds it.
//!
//! A closure that is known to run at once is part of the body. Every other
//! closure, and each `async` block, is a unit of its own that starts with
//! nothing held.

use tree_sitter::{Node, Tree};

use crate::query::async_blocking::regions::{last_name, parameters, runs_closure_here};
use crate::query::dropped_errors::{callee, method_call, text};
use crate::query::effects::compact_path;
use crate::query::hash_order::flow::{Body, Origin, bare};
use crate::query::hash_order::types::Ty;

/// How a guard is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Mode {
    /// By one holder.
    Exclusive,
    /// Next to other readers.
    Shared,
}

impl Mode {
    /// Stable wire name.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Shared => "shared",
        }
    }
}

/// Which lock an expression names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Lock {
    /// One declared as a field, a `static` or by a function that returns it:
    /// its number in the lane's table.
    Declared(usize),
    /// What the caller passes as this parameter, `self` not counted.
    Parameter(usize),
}

/// A lock as one function sees it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct LockRef {
    pub(super) lock: Lock,
    /// The path to it from a name of the function (`self.jobs`), or
    /// [`EVERYWHERE`]. `None` when it is not that simple. Two equal places in
    /// one function are the same lock; two others may be.
    pub(super) place: Option<String>,
}

/// The place of a lock that exists once.
pub(super) const EVERYWHERE: &str = "static";

/// One argument of a call, as far as locks go.
#[derive(Debug, Default)]
pub(super) struct Argument {
    pub(super) lock: Option<LockRef>,
    pub(super) place: Option<String>,
    /// The unit of a closure written there.
    pub(super) closure: Option<usize>,
    /// The parameter of the function that is handed on.
    pub(super) parameter: Option<usize>,
}

/// One call.
#[derive(Debug)]
pub(super) struct Call {
    /// Last name of the callee.
    pub(super) name: String,
    /// The path of the callee, for a call that is not by method.
    pub(super) path: Option<String>,
    /// Last name of the receiver's type, when the source states it and the
    /// repository declares it.
    pub(super) receiver_type: Option<String>,
    pub(super) receiver_place: Option<String>,
    /// What tells two calls of one name apart: the path, or the receiver.
    pub(super) spelling: String,
    pub(super) arguments: Vec<Argument>,
    pub(super) is_awaited: bool,
}

/// Where a guard comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// A lock method on this lock.
    Lock(LockRef),
    /// The function called, which returns a guard.
    Call(usize),
}

/// One guard taken.
#[derive(Debug)]
pub(super) struct Guard {
    pub(super) source: Source,
    pub(super) mode: Mode,
    /// Whether taking it waits: `try_lock` does not.
    pub(super) waits: bool,
}

/// What happens at a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Event {
    /// The guard is taken from a lock.
    Take(usize),
    /// The call is made.
    Call(usize),
    /// The closure passed as this parameter is called.
    Parameter(usize),
}

/// One step of a unit, with the guards alive before it.
#[derive(Debug)]
pub(super) struct Step {
    pub(super) unit: usize,
    pub(super) held: Vec<usize>,
    pub(super) event: Event,
}

/// Everything a body does with locks.
#[derive(Debug, Default)]
pub(super) struct Locking {
    pub(super) guards: Vec<Guard>,
    pub(super) calls: Vec<Call>,
    pub(super) steps: Vec<Step>,
    /// Unit 0 is the body itself.
    pub(super) unit_count: usize,
    /// Lock method calls whose lock the source does not name.
    pub(super) unnamed: usize,
    /// Macros that take a lock among their tokens and were not read.
    pub(super) unread_macros: usize,
}

/// A declared lock.
#[derive(Debug, Clone, Copy)]
pub(super) struct Declared {
    /// Its number in the lane's table.
    pub(super) number: usize,
    /// Whether it is taken with `.await`.
    pub(super) is_async: bool,
}

/// What the lane knows and one body does not.
pub(super) trait Names<'a> {
    /// The number of the lock that `field` of the type `owner` is.
    fn field(&self, owner: &Ty<'a>, field: &str) -> Option<Declared>;
    /// The number of the lock in the `static` written `path`.
    fn global(&self, path: &str) -> Option<Declared>;
    /// The number of the lock that the repository function called `name`,
    /// which takes no argument, returns.
    fn returned(&self, name: &str) -> Option<Declared>;
    /// Whether a call is one of a function of the repository, and whether that
    /// one returns a lock guard. `None` when it is not.
    fn callee(&self, name: &str, path: Option<&str>, receiver: Option<&str>) -> Option<bool>;
}

/// A method that takes a lock: name, mode and whether it waits.
type LockMethod = (&'static str, Mode, bool);

const LOCK_METHODS: [LockMethod; 10] = [
    ("lock", Mode::Exclusive, true),
    ("blocking_lock", Mode::Exclusive, true),
    ("lock_owned", Mode::Exclusive, true),
    ("try_lock", Mode::Exclusive, false),
    ("read", Mode::Shared, true),
    ("blocking_read", Mode::Shared, true),
    ("try_read", Mode::Shared, false),
    ("write", Mode::Exclusive, true),
    ("blocking_write", Mode::Exclusive, true),
    ("try_write", Mode::Exclusive, false),
];

/// Of these, the ones that only make a future on an async lock.
const RETURN_FUTURE: [&str; 4] = ["lock", "lock_owned", "read", "write"];

/// Methods whose result still holds the guard that their receiver holds.
const HAND_ON: [&str; 8] = [
    "expect",
    "into_inner",
    "map_err",
    "ok",
    "or_else",
    "unwrap",
    "unwrap_or_else",
    "with_context",
];

/// Functions that take a guard by value and give one back.
const GIVE_BACK: [&str; 11] = [
    "Ok",
    "Some",
    "dbg",
    "downgrade",
    "map",
    "try_map",
    "wait",
    "wait_timeout",
    "wait_timeout_while",
    "wait_while",
    "wait_timeout_ms",
];

/// Calls that never return.
const NEVER_RETURN: [&str; 7] = [
    "abort",
    "bail",
    "exit",
    "panic",
    "todo",
    "unimplemented",
    "unreachable",
];

/// Longest path of fields followed, and most variables followed to a value.
const MAX_STEPS: usize = 4;

/// Whether `body` may take a lock itself, by its text.
pub(super) fn may_lock(body: &str) -> bool {
    LOCK_METHODS.iter().any(|(name, ..)| {
        body.match_indices(name)
            .any(|(at, _)| body[..at].ends_with('.') && body[at + name.len()..].starts_with("()"))
    })
}

/// Macros whose input is a list of expressions, run where the macro is.
const EXPRESSION_MACROS: [&str; 26] = [
    "anyhow",
    "assert",
    "assert_eq",
    "assert_ne",
    "bail",
    "dbg",
    "debug",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "ensure",
    "eprint",
    "eprintln",
    "error",
    "format",
    "info",
    "panic",
    "print",
    "println",
    "todo",
    "trace",
    "unimplemented",
    "unreachable",
    "warn",
    "write",
    "writeln",
];

/// Whether the call `node` was a macro that borrows its arguments, before
/// [`with_macros_as_calls`] put a space where its `!` was.
fn is_borrowing_macro(node: Node<'_>, name: &str) -> bool {
    let has_gap = callee(node)
        .zip(node.child_by_field_name("arguments"))
        .is_some_and(|(path, arguments)| path.end_byte() < arguments.start_byte());
    has_gap && name != "dbg" && EXPRESSION_MACROS.contains(&name)
}

/// `source` with the macros of [`EXPRESSION_MACROS`] written as calls, of the
/// same length: `assert!(a.lock())` becomes `assert (a.lock())`. The syntax
/// tree then holds what they run. `parse` reads a body, if it can. Gives the
/// tree with the text, or `None` when `source` does not parse.
pub(in crate::query) fn with_macros_as_calls(
    source: &str,
    parse: impl Fn(&str) -> Option<Tree>,
) -> Option<(String, Tree)> {
    let mut best = source.to_owned();
    let mut tree = parse(source)?;
    if !source.contains("!(") {
        return Some((best, tree));
    }
    // Each round uncovers the macros inside those of the round before.
    for _ in 0..MAX_STEPS {
        let mut next = best.clone().into_bytes();
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.kind() == "macro_invocation"
                && let Some(name) = node.child_by_field_name("macro")
                && EXPRESSION_MACROS.contains(&last_name(text(name, &best)))
                && best[name.end_byte()..].starts_with("!(")
            {
                next[name.end_byte()] = b' ';
            }
            pending.extend(children(node));
        }
        let Ok(next) = String::from_utf8(next) else {
            break;
        };
        if next == best {
            break;
        }
        let Some(uncovered) = parse(&next) else {
            break;
        };
        best = next;
        tree = uncovered;
    }
    Some((best, tree))
}

/// The call of a lock method that `node` is: receiver and method.
fn lock_call<'t>(node: Node<'t>, source: &str) -> Option<(Node<'t>, &'static LockMethod)> {
    let (receiver, name, arguments) = method_call(node, source)?;
    let method = LOCK_METHODS.iter().find(|(known, ..)| *known == name)?;
    arguments.is_empty().then_some((receiver, method))
}

/// `node` without what keeps a guard whole around it: `?`, `.await`,
/// `.unwrap()` and the like.
fn peel<'t>(mut node: Node<'t>, source: &str) -> Node<'t> {
    loop {
        let inner = match node.kind() {
            "parenthesized_expression" | "try_expression" | "await_expression" => {
                node.named_child(0)
            }
            "call_expression" => method_call(node, source)
                .filter(|(_, name, _)| HAND_ON.contains(name))
                .map(|(receiver, ..)| receiver),
            _ => None,
        };
        let Some(inner) = inner else { return node };
        node = inner;
    }
}

/// The lock whose guard `node` yields, by syntax alone.
pub(super) fn lock_behind<'t>(node: Node<'t>, source: &str) -> Option<Node<'t>> {
    lock_call(peel(node, source), source).map(|(receiver, _)| receiver)
}

/// The names a pattern binds, in order.
fn bound_names<'t>(pattern: Node<'t>, found: &mut Vec<Node<'t>>) {
    match pattern.kind() {
        "identifier" | "shorthand_field_identifier" => found.push(pattern),
        "scoped_identifier" => {}
        _ => {
            let ty = pattern.child_by_field_name("type");
            let condition = pattern.child_by_field_name("condition");
            let mut cursor = pattern.walk();
            for part in pattern.named_children(&mut cursor) {
                if Some(part) != ty && Some(part) != condition {
                    bound_names(part, found);
                }
            }
        }
    }
}

/// A guard that may be alive.
#[derive(Debug, Clone)]
struct Live<'t> {
    guard: usize,
    /// The expression that yields it.
    node: Node<'t>,
    /// The variable that holds it, by [`Body::bound_at`].
    variable: Option<usize>,
    /// Whether the variable is what `wait_timeout` returns: the guard is its
    /// first part.
    in_pair: bool,
    released: bool,
}

/// An expression whose guard a value keeps alive.
#[derive(Debug, Clone, Copy)]
struct GuardSource<'t> {
    node: Node<'t>,
    /// The value only refers to the guard, as `&*lock.lock()` does. The guard
    /// then ends with its block, whatever happens to the value.
    is_borrowed: bool,
}

/// A guard variable that an expression hands on.
struct GivenBack {
    from: usize,
    /// See [`Live::in_pair`].
    in_pair: bool,
}

/// Walks one body.
pub(super) struct Walker<'t, 'a, 'g, 'n> {
    body: &'n Body<'t, 'a, 'g>,
    names: &'n dyn Names<'a>,
    /// Edition 2024 ends the temporaries of an `if let` before its `else`.
    if_let_ends_before_else: bool,
    live: Vec<Live<'t>>,
    unit: usize,
    found: Locking,
}

impl<'t, 'a, 'g, 'n> Walker<'t, 'a, 'g, 'n> {
    /// Reads `body`.
    pub(super) fn read(
        body: &'n Body<'t, 'a, 'g>,
        names: &'n dyn Names<'a>,
        if_let_ends_before_else: bool,
    ) -> Locking {
        let mut walker = Self {
            body,
            names,
            if_let_ends_before_else,
            live: Vec::new(),
            unit: 0,
            found: Locking {
                unit_count: 1,
                ..Locking::default()
            },
        };
        if let Some(code) = body.function.child_by_field_name("body") {
            walker.scoped(code);
        }
        walker.found
    }

    fn text(&self, node: Node<'_>) -> &'t str {
        text(node, self.body.source)
    }

    // ── what is alive ───────────────────────────────────────────────────────

    fn step(&mut self, event: Event) {
        let held = self
            .live
            .iter()
            .filter(|live| !live.released)
            .map(|live| live.guard)
            .collect();
        self.found.steps.push(Step {
            unit: self.unit,
            held,
            event,
        });
    }

    fn take(&mut self, node: Node<'t>, guard: Guard) {
        self.found.guards.push(guard);
        self.live.push(Live {
            guard: self.found.guards.len() - 1,
            node,
            variable: None,
            in_pair: false,
            released: false,
        });
    }

    /// Reads `node` and ends the guards it leaves behind.
    fn scoped(&mut self, node: Node<'t>) {
        let base = self.live.len();
        self.visit(node);
        self.live.truncate(base);
    }

    /// Reads what may or may not run after the code so far, each from the
    /// same start. A guard stays held only when every branch that goes on
    /// still holds it.
    fn branches(&mut self, branches: Vec<Branch<'t>>) {
        let start = self.live.clone();
        let mut ends: Vec<Vec<Live<'t>>> = Vec::new();
        for branch in branches {
            self.live.clone_from(&start);
            let goes_on = match branch {
                Branch::Skip => true,
                Branch::Code(code) => {
                    self.scoped(code);
                    !self.never_ends(code)
                }
                Branch::Arm(arm, sources) => {
                    let pattern = arm.child_by_field_name("pattern");
                    if let Some(pattern) = pattern {
                        self.name_guards(&sources, pattern);
                        if let Some(condition) = pattern.child_by_field_name("condition") {
                            self.scoped(condition);
                        }
                    }
                    let value = arm.child_by_field_name("value");
                    if let Some(value) = value {
                        self.scoped(value);
                    }
                    !value.is_some_and(|value| self.never_ends(value))
                }
            };
            if goes_on {
                ends.push(std::mem::take(&mut self.live));
            }
        }
        self.live = start;
        for end in ends {
            for (live, after) in self.live.iter_mut().zip(end) {
                live.released |= after.released;
                if live.variable.is_none() {
                    // An arm's own name for the guard is gone with the arm.
                    continue;
                }
                live.variable = after.variable;
            }
        }
    }

    /// Whether control never goes past the end of `code`.
    fn never_ends(&self, code: Node<'t>) -> bool {
        match code.kind() {
            "return_expression" | "break_expression" | "continue_expression" => true,
            "macro_invocation" => code
                .child_by_field_name("macro")
                .is_some_and(|name| NEVER_RETURN.contains(&last_name(self.text(name)))),
            "call_expression" => callee(code)
                .is_some_and(|path| NEVER_RETURN.contains(&last_name(self.text(path)).trim())),
            "block" | "expression_statement" | "else_clause" => {
                last_child(code).is_some_and(|last| self.never_ends(last))
            }
            _ => false,
        }
    }

    // ── guards and their names ──────────────────────────────────────────────

    /// The expressions in `value` whose guards the value holds or refers to.
    fn guard_sources(&self, value: Node<'t>) -> Vec<GuardSource<'t>> {
        let mut found = Vec::new();
        self.add_guard_sources(value, false, &mut found);
        found
    }

    fn add_guard_sources(
        &self,
        value: Node<'t>,
        is_borrowed: bool,
        found: &mut Vec<GuardSource<'t>>,
    ) {
        let source = self.body.source;
        let value = peel(value, source);
        match value.kind() {
            "call_expression" => {
                let wraps =
                    callee(value).is_some_and(|path| matches!(self.text(path), "Ok" | "Some"));
                match value.child_by_field_name("arguments") {
                    Some(arguments) if wraps => {
                        for argument in children(arguments) {
                            self.add_guard_sources(argument, is_borrowed, found);
                        }
                    }
                    _ => found.push(GuardSource {
                        node: value,
                        is_borrowed,
                    }),
                }
            }
            "identifier" => found.push(GuardSource {
                node: value,
                is_borrowed,
            }),
            "block" => {
                if let Some(tail) = self.tail(value) {
                    self.add_guard_sources(tail, is_borrowed, found);
                }
            }
            "tuple_expression" | "array_expression" | "unsafe_block" | "expression_statement" => {
                for part in children(value) {
                    self.add_guard_sources(part, is_borrowed, found);
                }
            }
            "struct_expression" => {
                for field in value
                    .child_by_field_name("body")
                    .map(children)
                    .unwrap_or_default()
                {
                    if let Some(value) = field.child_by_field_name("value") {
                        self.add_guard_sources(value, is_borrowed, found);
                    }
                }
            }
            // `&*lock.lock()`: a `let` keeps what it borrows from alive.
            "reference_expression" => {
                if let Some(mut borrowed) = value.child_by_field_name("value") {
                    while matches!(
                        borrowed.kind(),
                        "unary_expression"
                            | "parenthesized_expression"
                            | "field_expression"
                            | "index_expression"
                    ) {
                        let Some(inner) = borrowed.named_child(0) else {
                            return;
                        };
                        borrowed = inner;
                    }
                    self.add_guard_sources(borrowed, true, found);
                }
            }
            "match_expression" => {
                let Some(matched) = value.child_by_field_name("value") else {
                    return;
                };
                let arms = value.child_by_field_name("body").map(children);
                let hands_on = arms.unwrap_or_default().into_iter().any(|arm| {
                    match (
                        arm.child_by_field_name("pattern"),
                        arm.child_by_field_name("value"),
                    ) {
                        (Some(pattern), Some(value)) => self.yields_bound(pattern, value),
                        _ => false,
                    }
                });
                if hands_on {
                    self.add_guard_sources(matched, is_borrowed, found);
                }
            }
            "if_expression" => {
                if let Some(condition) = value
                    .child_by_field_name("condition")
                    .filter(|condition| condition.kind() == "let_condition")
                    && let (Some(pattern), Some(matched), Some(then)) = (
                        condition.child_by_field_name("pattern"),
                        condition.child_by_field_name("value"),
                        value.child_by_field_name("consequence"),
                    )
                    && self.yields_bound(pattern, then)
                {
                    self.add_guard_sources(matched, is_borrowed, found);
                }
            }
            _ => {}
        }
    }

    /// Whether `value` is a name that `pattern` binds.
    fn yields_bound(&self, pattern: Node<'t>, value: Node<'t>) -> bool {
        let mut value = value;
        while value.kind() == "block" {
            let Some(last) = last_child(value) else {
                return false;
            };
            value = last;
        }
        let value = peel(value, self.body.source);
        let mut names = Vec::new();
        bound_names(pattern, &mut names);
        value.kind() == "identifier"
            && names
                .iter()
                .any(|name| self.text(*name) == self.text(value))
    }

    /// Gives the guards from `sources` the names that `pattern` binds. The name
    /// of a reference into a guard is not the guard's.
    fn name_guards(&mut self, sources: &[GuardSource<'t>], pattern: Node<'t>) {
        let mut names = Vec::new();
        bound_names(pattern, &mut names);
        for (at, source) in sources.iter().enumerate() {
            let name = names.get(at).or_else(|| names.first());
            let name = name.filter(|_| !source.is_borrowed).map(Node::start_byte);
            for live in self.live.iter_mut().filter(|live| live.node == source.node) {
                live.variable = name;
            }
        }
    }

    /// The guards that `variable` holds.
    fn held_by(&mut self, variable: usize) -> impl Iterator<Item = &mut Live<'t>> {
        self.live
            .iter_mut()
            .filter(move |live| live.variable == Some(variable))
    }

    /// The guard variable that `value` hands on, itself (`guard`, or `pair.0`)
    /// or through a function that gives it back: `condvar.wait(guard)`.
    fn given_back(&self, value: Node<'t>) -> Option<GivenBack> {
        let value = peel(value, self.body.source);
        let known = |name: usize| {
            self.live
                .iter()
                .rev()
                .find(|live| live.variable == Some(name))
        };
        let plain = |from| GivenBack {
            from,
            in_pair: false,
        };
        match value.kind() {
            "identifier" => {
                let name = self.body.bound_at(value)?;
                known(name).map(|live| GivenBack {
                    from: name,
                    in_pair: live.in_pair,
                })
            }
            "field_expression" => {
                let name = self.body.bound_at(value.child_by_field_name("value")?)?;
                let is_guard = self.text(value.child_by_field_name("field")?) == "0";
                (is_guard && known(name)?.in_pair).then(|| plain(name))
            }
            _ => {
                let path = callee(value)?;
                let name = path.child_by_field_name("field").unwrap_or(path);
                let name = last_name(self.text(name));
                if !GIVE_BACK.contains(&name) {
                    return None;
                }
                children(value.child_by_field_name("arguments")?)
                    .into_iter()
                    .filter(|argument| argument.kind() == "identifier")
                    .filter_map(|argument| self.body.bound_at(argument))
                    .find(|argument| known(*argument).is_some())
                    .map(|from| GivenBack {
                        from,
                        in_pair: name.starts_with("wait_timeout"),
                    })
            }
        }
    }

    /// Lets the guard variable `given.from` go on as `to`.
    fn hand_over(&mut self, given: &GivenBack, to: Option<usize>, in_pair: bool) {
        for live in self.held_by(given.from) {
            live.released = false;
            live.variable = to;
            live.in_pair = in_pair;
        }
    }

    // ── the walk ────────────────────────────────────────────────────────────

    fn visit(&mut self, node: Node<'t>) {
        let field = |name| node.child_by_field_name(name);
        match node.kind() {
            "function_item"
            | "function_signature_item"
            | "attribute_item"
            | "inner_attribute_item"
            | "line_comment"
            | "block_comment" => {}
            "macro_invocation" => {
                self.found.unread_macros += usize::from(may_lock(self.text(node)));
            }
            "block" => self.visit_block(node),
            "if_expression" => self.visit_if(node),
            "while_expression" | "for_expression" => {
                let base = self.live.len();
                if let Some(condition) = field("condition") {
                    self.visit_condition(condition);
                }
                if let Some(value) = field("value") {
                    self.visit(value);
                }
                let body = field("body").map(Branch::Code);
                self.branches(std::iter::once(Branch::Skip).chain(body).collect());
                self.live.truncate(base);
            }
            "match_expression" => {
                let sources = field("value").map_or_else(Vec::new, |value| {
                    self.visit(value);
                    self.guard_sources(value)
                });
                let arms = field("body").map(children).unwrap_or_default();
                let arms = arms
                    .into_iter()
                    .filter(|arm| arm.kind() == "match_arm")
                    .map(|arm| Branch::Arm(arm, sources.clone()))
                    .collect();
                // What it looked at lives on to the end of the statement.
                self.branches(arms);
            }
            "closure_expression" => {
                if let Some(code) = field("body") {
                    self.visit_unit(code);
                }
            }
            "async_block" => {
                if let Some(code) = last_child(node) {
                    self.visit_unit(code);
                }
            }
            "binary_expression"
                if field("operator").is_some_and(|op| matches!(op.kind(), "&&" | "||")) =>
            {
                for side in [field("left"), field("right")].into_iter().flatten() {
                    self.scoped(side);
                }
            }
            "assignment_expression" => self.visit_assignment(node),
            // On numbers as an assignment. For another type `+=` is a method
            // call, which works out its left side first.
            "compound_assignment_expr"
                if field("left")
                    .zip(field("right"))
                    .is_some_and(|(left, right)| self.adds_numbers(left, right)) =>
            {
                for side in [field("right"), field("left")].into_iter().flatten() {
                    self.visit(side);
                }
            }
            "call_expression" => self.visit_call(node),
            _ => {
                for child in children(node) {
                    self.visit(child);
                }
            }
        }
    }

    /// Whether `left += right` is the operator of the language and no method of
    /// a trait: both are numbers. A reference, a constructor or a stated other
    /// type on the right makes it a method; an unknown type does not, because
    /// few traits add something else to a number.
    fn adds_numbers(&self, left: Node<'t>, right: Node<'t>) -> bool {
        let builds = callee(right).is_some_and(|path| {
            last_name(self.text(path)).starts_with(|first: char| first.is_ascii_uppercase())
        });
        self.body.type_of(left).is_some_and(|ty| ty.is_number())
            && right.kind() != "reference_expression"
            && !builds
            && self.body.type_of(right).is_none_or(|ty| ty.is_number())
    }

    /// Of the guards after the first `base`, keeps those from `sources`.
    fn keep(&mut self, base: usize, sources: &[GuardSource<'t>]) {
        let mut at = 0;
        self.live.retain(|live| {
            at += 1;
            at <= base || sources.iter().any(|source| source.node == live.node)
        });
    }

    /// Reads a block. What its last expression yields goes on after it; all
    /// other guards of the block end with it.
    fn visit_block(&mut self, node: Node<'t>) {
        let base = self.live.len();
        let tail = self.tail(node);
        for child in children(node) {
            if child.kind() == "let_declaration" {
                self.visit_let(child);
            } else if Some(child) == tail {
                self.visit(child);
            } else {
                self.scoped(child);
            }
        }
        let sources = tail.map_or_else(Vec::new, |tail| self.guard_sources(tail));
        for source in sources.iter().filter(|source| !source.is_borrowed) {
            let Some(variable) = self.body.bound_at(source.node) else {
                continue;
            };
            for live in self.held_by(variable) {
                live.node = source.node;
                live.variable = None;
            }
        }
        self.keep(base, &sources);
        // `{ let own = guard; }` took one from outside with it.
        for live in &mut self.live {
            live.released |= live
                .variable
                .is_some_and(|variable| node.byte_range().contains(&variable));
        }
    }

    /// The expression whose value is that of `block`.
    fn tail(&self, block: Node<'t>) -> Option<Node<'t>> {
        last_child(block)
            .filter(|last| last.kind() != "let_declaration" && !self.text(*last).ends_with(';'))
    }

    fn visit_let(&mut self, node: Node<'t>) {
        let (Some(pattern), Some(value)) = (
            node.child_by_field_name("pattern"),
            node.child_by_field_name("value"),
        ) else {
            return;
        };
        let base = self.live.len();
        let given_back = self.given_back(value);
        self.visit(value);
        if let Some(otherwise) = node.child_by_field_name("alternative") {
            let after = self.live.clone();
            self.live.truncate(base);
            self.scoped(otherwise);
            self.live = after;
        }
        // `let _ = guard` drops it on the spot, and a guard that is given back
        // is no new one.
        let sources = if self.text(pattern) != "_" && given_back.is_none() {
            self.guard_sources(value)
        } else {
            Vec::new()
        };
        self.keep(base, &sources);
        self.name_guards(&sources, pattern);
        if let Some(given) = given_back {
            let mut names = Vec::new();
            bound_names(pattern, &mut names);
            let to = names.first().map(Node::start_byte);
            // `let (guard, timeout) = ..` takes the pair apart.
            let in_pair = given.in_pair && pattern.kind() != "tuple_pattern";
            self.hand_over(&given, to, in_pair);
        }
    }

    fn visit_assignment(&mut self, node: Node<'t>) {
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        let given_back = self.given_back(right);
        let base = self.live.len();
        // Rust works out the right side first. Only a variable is given the new
        // guards below, and reading one takes none of its own.
        self.visit(right);
        self.visit(left);
        let name = (left.kind() == "identifier")
            .then(|| self.body.bound_at(left))
            .flatten();
        if let Some(given) = given_back {
            // What the variable held until now ends here.
            if let Some(name) = name.filter(|name| *name != given.from) {
                for old in self.held_by(name) {
                    old.released = true;
                    old.variable = None;
                }
            }
            self.hand_over(&given, name, given.in_pair);
            return;
        }
        let sources = self.guard_sources(right);
        // What the variable held ends when the new value is there: a new guard
        // takes the place of an old one, and `g = None` leaves none.
        let Some(name) = name else { return };
        let mut new = self.live[base..]
            .iter()
            .filter(|live| sources.iter().any(|source| source.node == live.node))
            .map(|live| live.guard)
            .collect::<Vec<_>>()
            .into_iter();
        for live in self.held_by(name) {
            let next = new.next();
            live.released = next.is_none();
            live.guard = next.unwrap_or(live.guard);
        }
        self.live.truncate(base);
    }

    /// Reads the condition of an `if` or `while`. What an `if let` looks at
    /// stays alive; the rest does not.
    fn visit_condition(&mut self, condition: Node<'t>) {
        match condition.kind() {
            "let_condition" => {
                let (Some(pattern), Some(value)) = (
                    condition.child_by_field_name("pattern"),
                    condition.child_by_field_name("value"),
                ) else {
                    return;
                };
                self.visit(value);
                let sources = self.guard_sources(value);
                self.name_guards(&sources, pattern);
            }
            "let_chain" => {
                for part in children(condition) {
                    self.visit_condition(part);
                }
            }
            _ => self.scoped(condition),
        }
    }

    fn visit_if(&mut self, node: Node<'t>) {
        let base = self.live.len();
        if let Some(condition) = node.child_by_field_name("condition") {
            self.visit_condition(condition);
        }
        let then = node.child_by_field_name("consequence").map(Branch::Code);
        let otherwise = node.child_by_field_name("alternative");
        if self.if_let_ends_before_else && self.live.len() > base {
            // The `else` starts without them, so it is read on its own.
            let start = self.live[..base].to_vec();
            self.branches(then.into_iter().collect());
            let then_end = std::mem::replace(&mut self.live, start);
            let then_ends = node
                .child_by_field_name("consequence")
                .is_some_and(|then| self.never_ends(then));
            self.branches(vec![otherwise.map_or(Branch::Skip, Branch::Code)]);
            if !then_ends {
                for (live, after) in self.live.iter_mut().zip(&then_end) {
                    live.released |= after.released;
                }
            }
            self.live.extend(then_end.into_iter().skip(base));
        } else {
            let otherwise = otherwise.map_or(Branch::Skip, Branch::Code);
            self.branches(then.into_iter().chain([otherwise]).collect());
        }
        // Before edition 2024 it lives on to the end of the statement.
        if self.if_let_ends_before_else {
            let yielded = self.guard_sources(node);
            self.keep(base, &yielded);
        }
    }

    /// Reads code that runs at another time or on another thread.
    fn visit_unit(&mut self, code: Node<'t>) -> usize {
        let unit = self.found.unit_count;
        self.found.unit_count += 1;
        let live = std::mem::take(&mut self.live);
        let outer = std::mem::replace(&mut self.unit, unit);
        self.scoped(code);
        self.unit = outer;
        self.live = live;
        unit
    }

    fn visit_call(&mut self, node: Node<'t>) {
        let source = self.body.source;
        let method = method_call(node, source);
        let (name, path) = match (&method, callee(node)) {
            (Some((receiver, name, _)), _) => {
                self.visit(*receiver);
                ((*name).to_owned(), None)
            }
            (None, Some(callee)) => {
                self.visit(callee);
                let path = compact_path(self.text(callee));
                (last_name(&path).trim().to_owned(), Some(path))
            }
            (None, None) => return,
        };
        let by_method = method.is_some();
        let receiver_type = method
            .as_ref()
            .and_then(|(receiver, ..)| self.body.type_of(*receiver))
            .filter(|ty| self.body.types.declared(ty, self.body.file.0).is_some())
            .map(|ty| ty.name);
        let parameter = callee(node).and_then(|callee| self.parameter_of(callee));
        // A name bound in the function is no function of the repository.
        let is_bound = callee(node).is_some_and(|callee| {
            callee.kind() == "identifier" && !matches!(self.body.origin(callee), Origin::Free)
        });
        let ours = if is_bound {
            None
        } else {
            self.names
                .callee(&name, path.as_deref(), receiver_type.as_deref())
        };
        let is_ours = ours.is_some();
        let arguments = node
            .child_by_field_name("arguments")
            .map(children)
            .unwrap_or_default();
        let mut read: Vec<Argument> = Vec::new();
        for argument in &arguments {
            read.push(self.visit_argument(*argument, &name, by_method, is_ours));
        }

        // `Some(guard)` is still the guard, and `println!` only borrows it.
        if !matches!(name.as_str(), "Ok" | "Some") && !is_borrowing_macro(node, &name) {
            self.end_moved(&arguments);
        }

        if let Some((receiver, method)) = lock_call(node, source)
            && let Some((lock, is_async)) = self.lock_of(receiver, MAX_STEPS)
        {
            // Not awaited, the call only makes a future.
            if is_async && RETURN_FUTURE.contains(&method.0) && !is_awaited(node) {
                return;
            }
            let guard = Guard {
                source: Source::Lock(lock),
                mode: method.1,
                waits: method.2,
            };
            // Alive only after the step that takes it.
            self.step(Event::Take(self.found.guards.len()));
            self.take(node, guard);
            return;
        }
        if is_ours {
            self.found.calls.push(Call {
                receiver_type,
                receiver_place: method
                    .as_ref()
                    .and_then(|(receiver, ..)| self.place_of(*receiver, MAX_STEPS)),
                spelling: method.as_ref().map_or_else(
                    || path.clone().unwrap_or_default(),
                    |(receiver, ..)| self.text(*receiver).to_owned(),
                ),
                arguments: read,
                is_awaited: is_awaited(node),
                path,
                name: name.clone(),
            });
            let call = self.found.calls.len() - 1;
            self.step(Event::Call(call));
            if ours == Some(true) {
                let guard = Guard {
                    source: Source::Call(call),
                    mode: Mode::Exclusive,
                    waits: true,
                };
                self.take(node, guard);
            }
        } else if let Some(parameter) = parameter {
            self.step(Event::Parameter(parameter));
        } else if let Some((receiver, _)) = lock_call(node, source) {
            let receiver = self.text(receiver);
            // The lock of a standard stream is no mutex of the program.
            let is_stream = ["stdin", "stdout", "stderr"]
                .iter()
                .any(|stream| receiver.contains(stream));
            self.found.unnamed += usize::from(!is_stream);
        }
    }

    /// Ends the guard that the variable at `name` holds.
    fn release(&mut self, name: Node<'t>) {
        if let Some(variable) = self.body.bound_at(name) {
            for live in self.held_by(variable) {
                live.released = true;
            }
        }
    }

    /// Ends the guards that `arguments` hand on by value: what the callee does
    /// with one is not known, so it does not count as held there.
    fn end_moved(&mut self, arguments: &[Node<'t>]) {
        let mut moved = arguments.to_vec();
        while let Some(value) = moved.pop() {
            match value.kind() {
                // `drop((guard, rest))`
                "tuple_expression" => moved.extend(children(value)),
                "identifier" => self.release(value),
                _ => {
                    let mut sources = self.guard_sources(value);
                    // The callee cannot end what it only gets a reference to.
                    sources.retain(|source| !source.is_borrowed);
                    for live in &mut self.live {
                        live.released |= sources.iter().any(|source| source.node == live.node);
                    }
                    // `Some(guard)`
                    for source in sources {
                        if source.node.kind() == "identifier" {
                            self.release(source.node);
                        }
                    }
                }
            }
        }
    }

    fn visit_argument(
        &mut self,
        argument: Node<'t>,
        callee: &str,
        by_method: bool,
        is_ours: bool,
    ) -> Argument {
        if argument.kind() == "closure_expression" {
            let Some(code) = argument.child_by_field_name("body") else {
                return Argument::default();
            };
            if !is_ours && runs_closure_here(callee, by_method) == Some(true) {
                self.branches(vec![Branch::Skip, Branch::Code(code)]);
                return Argument::default();
            }
            return Argument {
                closure: Some(self.visit_unit(code)),
                ..Argument::default()
            };
        }
        self.visit(argument);
        if !is_ours {
            return Argument::default();
        }
        Argument {
            lock: self.lock_of(argument, MAX_STEPS).map(|(lock, _)| lock),
            place: self.place_of(argument, MAX_STEPS),
            closure: None,
            parameter: self.parameter_of(argument),
        }
    }

    // ── what an expression names ────────────────────────────────────────────

    /// The number of the parameter that `node` names, `self` not counted.
    fn parameter_of(&self, node: Node<'t>) -> Option<usize> {
        let node = bare(node);
        if node.kind() != "identifier" {
            return None;
        }
        let Origin::Parameter(pattern) = self.body.origin(node) else {
            return None;
        };
        parameters(self.body.function)
            .iter()
            .position(|(known, _)| *known == pattern)
    }

    /// `node` without references and without the clones of a shared pointer.
    fn unshared(&self, node: Node<'t>) -> Node<'t> {
        let mut node = bare(node);
        loop {
            let inner = match method_call(node, self.body.source) {
                Some((receiver, "clone" | "as_ref" | "deref", _)) => Some(receiver),
                Some(_) => None,
                None => callee(node)
                    .filter(|path| {
                        matches!(
                            self.text(*path),
                            "Arc::clone" | "Rc::clone" | "std::sync::Arc::clone"
                        )
                    })
                    .and_then(|_| node.child_by_field_name("arguments"))
                    .and_then(|arguments| arguments.named_child(0)),
            };
            let Some(inner) = inner else { return node };
            node = bare(inner);
        }
    }

    /// The path of fields that `node` is, from `self`, a parameter or a
    /// variable that is no other name for something else.
    fn place_of(&self, node: Node<'t>, steps: usize) -> Option<String> {
        let steps = steps.checked_sub(1)?;
        let node = self.unshared(node);
        match node.kind() {
            "self" => Some("self".to_owned()),
            "identifier" => match self.body.origin(node) {
                Origin::Value(value) => self
                    .place_of(value, steps)
                    .or_else(|| Some(self.text(node).to_owned())),
                Origin::Parameter(_) | Origin::Other => Some(self.text(node).to_owned()),
                Origin::Free => None,
            },
            "field_expression" => {
                let owner = self.place_of(node.child_by_field_name("value")?, steps)?;
                let field = self.text(node.child_by_field_name("field")?);
                Some(format!("{owner}.{field}"))
            }
            _ => None,
        }
    }

    /// The lock that `node` is, and whether it is taken with `.await`.
    fn lock_of(&self, node: Node<'t>, steps: usize) -> Option<(LockRef, bool)> {
        let steps = steps.checked_sub(1)?;
        let node = self.unshared(node);
        let once = |known: Declared| {
            let lock = LockRef {
                lock: Lock::Declared(known.number),
                place: Some(EVERYWHERE.to_owned()),
            };
            (lock, known.is_async)
        };
        match node.kind() {
            "identifier" => match self.body.origin(node) {
                Origin::Parameter(_) => {
                    let parameter = self.parameter_of(node)?;
                    let (_, ty) = *parameters(self.body.function).get(parameter)?;
                    let ty = self.body.types.read(ty, self.body.source, self.body.file);
                    ty.lock()?;
                    let lock = LockRef {
                        lock: Lock::Parameter(parameter),
                        place: Some(self.text(node).to_owned()),
                    };
                    Some((lock, ty.is_async_lock()))
                }
                Origin::Value(value) => self.lock_of(value, steps),
                Origin::Free => self.names.global(self.text(node)).map(once),
                Origin::Other => None,
            },
            "scoped_identifier" => self.names.global(self.text(node)).map(once),
            "field_expression" => {
                let owner = node.child_by_field_name("value")?;
                let field = self.text(node.child_by_field_name("field")?);
                let known = self.names.field(&self.body.type_of(owner)?, field)?;
                let lock = LockRef {
                    lock: Lock::Declared(known.number),
                    place: self.place_of(node, MAX_STEPS),
                };
                Some((lock, known.is_async))
            }
            "call_expression" => match method_call(node, self.body.source) {
                // A lazy cell makes its lock on first use.
                Some((receiver, "get_or_init" | "force", _)) => self.lock_of(receiver, steps),
                Some(_) => None,
                None => {
                    let name = last_name(self.text(callee(node)?));
                    let no_arguments = children(node.child_by_field_name("arguments")?).is_empty();
                    no_arguments
                        .then(|| self.names.returned(name).map(once))
                        .flatten()
                }
            },
            _ => None,
        }
    }
}

/// Code that may run next.
enum Branch<'t> {
    /// None at all.
    Skip,
    Code(Node<'t>),
    /// A `match` arm, with the expressions whose guards it can name.
    Arm(Node<'t>, Vec<GuardSource<'t>>),
}

/// Whether the future that `node` makes runs in the same expression: awaited
/// itself, or as part of what is, as in `timeout(limit, lock.lock()).await`.
fn is_awaited(node: Node<'_>) -> bool {
    let mut around = node.parent();
    while let Some(outer) = around {
        match outer.kind() {
            "await_expression" => return true,
            "arguments"
            | "call_expression"
            | "field_expression"
            | "parenthesized_expression"
            | "reference_expression" => around = outer.parent(),
            _ => return false,
        }
    }
    false
}

/// The named children that are code.
fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !child.is_extra())
        .collect()
}

fn last_child(node: Node<'_>) -> Option<Node<'_>> {
    children(node).pop()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::query::near_clones::rust_parser;

    fn parse(source: &str) -> Option<Tree> {
        let tree = rust_parser()?.parse(source, None)?;
        (!tree.root_node().has_error()).then_some(tree)
    }

    #[test]
    fn macros_are_written_as_calls_and_the_tree_is_that_of_the_text() {
        for (body, written) in [
            ("f(a)", "f(a)"),
            ("assert!(a.lock())", "assert (a.lock())"),
            ("assert!(matches!(a, B))", "assert (matches!(a, B))"),
            ("dbg!(assert!(dbg!(a)))", "dbg (assert (dbg (a)))"),
            ("other!(assert!(a))", "other!(assert!(a))"),
            ("assert![a]", "assert![a]"),
            // As a call this would not parse, so the macro stays.
            ("assert!(a => b)", "assert!(a => b)"),
        ] {
            let source = format!("fn f() {{ {body}; }}");
            let parsed: RefCell<Vec<String>> = RefCell::default();
            let (text, tree) = with_macros_as_calls(&source, |text| {
                parsed.borrow_mut().push(text.to_owned());
                parse(text)
            })
            .expect("the body parses");
            assert_eq!(text, format!("fn f() {{ {written}; }}"));
            let again = parse(&text).expect("the text parses");
            assert_eq!(tree.root_node().to_sexp(), again.root_node().to_sexp());
            // Most of the cost is the parser: it reads no text twice.
            let mut parsed = parsed.into_inner();
            let count = parsed.len();
            parsed.sort();
            parsed.dedup();
            assert_eq!(parsed.len(), count, "{body}");
        }
        assert!(with_macros_as_calls("fn f() { assert!(a; }", parse).is_none());
    }
}
