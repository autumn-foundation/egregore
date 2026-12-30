//! Which thread each call of a Rust body runs on, read off its syntax tree.
//!
//! A body is cut into regions. An `async` block runs wherever its future is
//! polled, a closure wherever its receiver calls it, and everything else where
//! the function itself runs. [`classes`] says which of those is an async
//! worker thread. A closure is one only when it is handed to something that is
//! known to call it at once: an unknown receiver is [`Class::Unjudged`].

use std::collections::BTreeSet;
use std::ops::Range;

use tree_sitter::Node;

use super::lazy;
use crate::query::dropped_errors::{TokenCall, callee, method_call, text, token_calls};
use crate::query::effects::compact_path;

/// Where the code of an async region is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum AsyncContext {
    /// The body of an `async fn`.
    Function,
    /// An `async` block.
    Block,
    /// An `async` closure.
    Closure,
    /// The body of a hand-written `poll` function.
    Poll,
    /// The body of a synchronous function that the caller of the lane says
    /// runs on a worker.
    Entry,
}

impl AsyncContext {
    /// Stable wire name.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Function => "async_fn",
            Self::Block => "async_block",
            Self::Closure => "async_closure",
            Self::Poll => "poll_fn",
            Self::Entry => "entry",
        }
    }
}

/// The thread a region runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Class {
    /// The thread that polls the future: an async worker.
    Async(AsyncContext),
    /// The thread of whoever calls this function.
    Caller,
    /// A thread that may block.
    Offloaded,
    /// Not known: a closure that something unknown calls.
    Unjudged,
    /// None: a closure that nothing calls.
    Never,
}

impl Class {
    /// The class of code that runs in each of `classes`. The thread that the
    /// lane asks about wins: the code does run there.
    fn of_all(classes: &BTreeSet<Self>) -> Self {
        let mut all = classes
            .iter()
            .copied()
            .filter(|class| *class != Self::Never);
        match (all.next(), all.next()) {
            (None, _) => Self::Never,
            (Some(only), None) => only,
            (Some(first @ (Self::Async(_) | Self::Caller)), _) => first,
            _ => Self::Unjudged,
        }
    }
}

/// Callees that run a closure on a thread that may block.
const OFFLOADERS: [&str; 7] = [
    "asyncify",
    "block_in_place",
    "spawn",
    "spawn_blocking",
    "spawn_blocking_on",
    "spawn_scoped",
    "unblock",
];

/// Macros that turn their tokens into text or syntax and run none of them.
const QUOTING: [&str; 6] = [
    "format_ident",
    "parse_quote",
    "parse_quote_spanned",
    "quote",
    "quote_spanned",
    "stringify",
];

/// Methods that call their closure on the thread they are called from, before
/// they return or when their result is used.
const IMMEDIATE: [&str; 54] = [
    "all",
    "and_then",
    "any",
    "dedup_by_key",
    "filter",
    "filter_map",
    "find",
    "find_map",
    "flat_map",
    "fold",
    "for_each",
    "get_or_init",
    "get_or_insert_with",
    "inspect",
    "inspect_err",
    "is_none_or",
    "is_ok_and",
    "is_some_and",
    "map",
    "map_err",
    "map_or",
    "map_or_else",
    "map_while",
    "max_by",
    "max_by_key",
    "min_by",
    "min_by_key",
    "ok_or_else",
    "or_else",
    "or_insert_with",
    "partition",
    "position",
    "reduce",
    "retain",
    "rposition",
    "scan",
    "skip_while",
    "sort_by",
    "sort_by_cached_key",
    "sort_by_key",
    "sort_unstable_by",
    "sort_unstable_by_key",
    "take_while",
    "then",
    "try_fold",
    "try_for_each",
    "unwrap_or_else",
    "with",
    "with_borrow",
    "with_borrow_mut",
    "with_context",
    "or_insert_with_key",
    "filter_ok",
    "map_ok",
];

/// Those of [`IMMEDIATE`] that an iterator calls only when its items are
/// pulled.
const LAZY: [&str; 11] = [
    "filter",
    "filter_map",
    "filter_ok",
    "flat_map",
    "inspect",
    "map",
    "map_ok",
    "map_while",
    "scan",
    "skip_while",
    "take_while",
];

/// Functions that call their closure before they return.
const IMMEDIATE_FUNCTIONS: [&str; 2] = ["catch_unwind", "scope"];

/// Wraps a closure and does not call it: the call around it says who does.
const WRAPPER: &str = "AssertUnwindSafe";

/// What a region is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RegionKind {
    Body(Class),
    Async(AsyncContext),
    Closure,
}

/// One region of a body.
#[derive(Debug)]
struct Region {
    /// The region around it; the body is its own.
    parent: usize,
    kind: RegionKind,
    handed: Handed,
    /// The bytes of the source it covers.
    bytes: Range<usize>,
}

/// The last segment of `path`.
pub(in crate::query) fn last_name(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// The call a closure is handed to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Receiver {
    /// The callee as written, for a path.
    written: String,
    /// Last name of the callee.
    pub(super) name: String,
    /// Whether it is called as a method.
    pub(super) by_method: bool,
    /// Which argument of the callee it is, `self` counted as the first.
    pub(super) position: usize,
}

/// A parameter that takes a closure.
#[derive(Debug)]
struct ClosureParameter {
    name: String,
    /// As in [`Receiver::position`].
    position: usize,
    /// Whether the body names it at all.
    is_mentioned: bool,
}

/// One call.
#[derive(Debug)]
pub(super) struct Site<T> {
    region: usize,
    /// The callee as written: `store::save`, or `.save` of a method.
    pub(super) written: String,
    /// Last name of the callee.
    pub(super) name: String,
    pub(super) by_method: bool,
    /// What tells two calls of one name apart: the path, or the receiver.
    pub(super) spelling: String,
    /// What the caller of [`read`] makes of it.
    pub(super) fact: T,
}

/// The regions and calls of one body.
#[derive(Debug)]
pub(super) struct Shape<T> {
    regions: Vec<Region>,
    /// In source order, but for those of a macro, which are together.
    pub(super) sites: Vec<Site<T>>,
    closures: Vec<ClosureParameter>,
    /// The region where such a parameter is handed on, its name, and the calls
    /// it is handed to.
    handed_on: Vec<(usize, String, Handed)>,
    /// The region of each macro whose calls were not read.
    unread_macros: Vec<usize>,
}

/// Whether `node` has the keyword `async` before its body.
fn is_async(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|child| match child.kind() {
        "async" => true,
        "function_modifiers" => is_async(child),
        _ => false,
    })
}

/// The first function under `root`: a stored body is one function, perhaps
/// with attributes before it. One declared in a trait has no body.
pub(super) fn function_item(root: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = root.walk();
    root.named_children(&mut cursor)
        .find(|child| matches!(child.kind(), "function_item" | "function_signature_item"))
}

/// The parameters of `function` as (name, type) nodes.
pub(in crate::query) fn parameters(function: Node<'_>) -> Vec<(Node<'_>, Node<'_>)> {
    placed_parameters(function)
        .into_iter()
        .map(|(_, name, ty)| (name, ty))
        .collect()
}

/// The nodes in a list of parameters or arguments that are one.
fn items_of(list: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = list.walk();
    list.named_children(&mut cursor)
        .filter(|child| !child.is_extra() && child.kind() != "attribute_item")
        .collect()
}

/// As [`parameters`], each with its position. A plain `self` has no type and is
/// left out, but it is counted.
fn placed_parameters(function: Node<'_>) -> Vec<(usize, Node<'_>, Node<'_>)> {
    function
        .child_by_field_name("parameters")
        .map(items_of)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(position, parameter)| {
            Some((
                position,
                parameter.child_by_field_name("pattern")?,
                parameter.child_by_field_name("type")?,
            ))
        })
        .collect()
}

/// Whether `function` is a hand-written poll: `poll` or `poll_..` taking a
/// `Context`.
fn is_poll(function: Node<'_>, source: &str) -> bool {
    function
        .child_by_field_name("name")
        .map(|name| text(name, source))
        .is_some_and(|name| name == "poll" || name.starts_with("poll_"))
        && parameters(function)
            .iter()
            .any(|(_, ty)| text(*ty, source).contains("Context"))
}

/// Whether a parameter of type `ty` takes a closure: the type, or its bound in
/// the header of `function`, says `Fn`.
fn takes_closure(function: Node<'_>, ty: Node<'_>, source: &str) -> bool {
    let ty = text(ty, source);
    if ty.contains("Fn") {
        return true;
    }
    let mut cursor = function.walk();
    let mut pending: Vec<Node<'_>> = function
        .named_children(&mut cursor)
        .filter(|child| matches!(child.kind(), "type_parameters" | "where_clause"))
        .collect();
    while let Some(node) = pending.pop() {
        if let Some(bounds) = node.child_by_field_name("bounds")
            && node
                .named_child(0)
                .is_some_and(|bound| text(bound, source) == ty)
            && text(bounds, source).contains("Fn")
        {
            return true;
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    false
}

/// The call `argument` is handed to, when it is directly an argument.
fn receiver_of(argument: Node<'_>, source: &str) -> Option<Receiver> {
    let arguments = argument
        .parent()
        .filter(|parent| parent.kind() == "arguments")?;
    let position = items_of(arguments)
        .into_iter()
        .position(|item| item == argument)?;
    let call = arguments.parent()?;
    if let Some((_, name, _)) = method_call(call, source) {
        return Some(Receiver {
            written: String::new(),
            name: name.to_owned(),
            by_method: true,
            position: position + 1,
        });
    }
    let path = compact_path(text(callee(call)?, source));
    Some(Receiver {
        name: path.rsplit("::").next()?.to_owned(),
        written: path,
        by_method: false,
        position,
    })
}

/// `node` with the parentheses around it.
fn out_of_parentheses(mut node: Node<'_>) -> Node<'_> {
    while let Some(parent) = node
        .parent()
        .filter(|parent| parent.kind() == "parenthesized_expression")
    {
        node = parent;
    }
    node
}

/// What the code around a closure does with it.
#[derive(Debug, Default)]
struct Handed {
    /// The call it is an argument of, the call that one is an argument of, and
    /// so on outwards. All are kept because a wrapper may go by another name
    /// until [`Shape::resolve_names`]. A method is no wrapper, so it is the
    /// last.
    receivers: Vec<Receiver>,
    /// Whether the outermost of them, or the closure itself when there is
    /// none, is called on the spot: `(|| ..)()`.
    called_here: bool,
    /// Where the closure runs instead, when a lazy iterator takes it: the
    /// places that use the iterator.
    pulled: Option<lazy::Uses>,
}

impl Handed {
    fn of(closure: Node<'_>, source: &str) -> Self {
        let mut handed = Self::default();
        let mut inner = out_of_parentheses(closure);
        while let Some(receiver) = receiver_of(inner, source) {
            let by_method = receiver.by_method;
            let is_lazy = by_method && LAZY.contains(&receiver.name.as_str());
            handed.receivers.push(receiver);
            let call = inner.parent().and_then(|arguments| arguments.parent());
            match call {
                Some(call) if !by_method => inner = out_of_parentheses(call),
                Some(call) if is_lazy => {
                    handed.pulled = lazy::uses(call, source, |node| macro_calls(node, source).1);
                    return handed;
                }
                _ => return handed,
            }
        }
        handed.called_here = inner.parent().is_some_and(|parent| {
            parent.kind() == "call_expression"
                && parent.child_by_field_name("function") == Some(inner)
        });
        handed
    }

    /// The first call that is not a wrapper: it decides where the closure runs.
    /// None when the closure is at most wrapped.
    fn taker(&self) -> Option<&Receiver> {
        self.receivers
            .iter()
            .find(|receiver| receiver.by_method || receiver.name != WRAPPER)
    }

    /// Where the closure runs, when that is known. `helper` is as in
    /// [`Shape::classes`].
    fn closure_use(&self, helper: impl Fn(&Receiver) -> Option<ClosureUse>) -> Option<ClosureUse> {
        self.taker().map_or_else(
            || self.called_here.then_some(ClosureUse::CallsHere),
            |to| helper(to).or_else(|| ClosureUse::by_name(to)),
        )
    }
}

impl Handed {
    /// The places where a lazy iterator calls the closure, unless `helper`
    /// knows better: a function of the repository may be called `map` too.
    fn pulled_at(&self, helper: impl Fn(&Receiver) -> Option<ClosureUse>) -> Option<&lazy::Uses> {
        let uses = self.pulled.as_ref()?;
        helper(self.taker()?).is_none().then_some(uses)
    }
}

/// A call as [`read`] shows it to its caller.
pub(super) enum Call<'t, 's> {
    Node(Node<'t>),
    /// Among the tokens of a macro: only the path of the callee is known.
    Path(&'s str),
}

/// Reads the regions and calls of `function`; `judge` looks at each call.
/// `on_worker` says that a synchronous function runs on an async worker.
///
/// A nested `fn` is a function of its own and is left out.
pub(super) fn read<'t, T>(
    function: Node<'t>,
    source: &str,
    on_worker: bool,
    mut judge: impl FnMut(Call<'t, '_>) -> T,
) -> Shape<T> {
    let code = function.child_by_field_name("body");
    let body = if code.is_none() {
        Class::Caller
    } else if is_async(function) {
        Class::Async(AsyncContext::Function)
    } else if is_poll(function, source) {
        Class::Async(AsyncContext::Poll)
    } else if on_worker {
        Class::Async(AsyncContext::Entry)
    } else {
        Class::Caller
    };
    let mut shape = Shape {
        regions: vec![Region {
            parent: 0,
            kind: RegionKind::Body(body),
            handed: Handed::default(),
            bytes: function.byte_range(),
        }],
        sites: Vec::new(),
        closures: code
            .map(|code| closure_parameters(function, code, source))
            .unwrap_or_default(),
        handed_on: Vec::new(),
        unread_macros: Vec::new(),
    };
    let mut pending: Vec<(Node<'t>, usize)> = code.map(|body| (body, 0)).into_iter().collect();
    while let Some((node, outer)) = pending.pop() {
        let kind = match node.kind() {
            "function_item" => continue,
            "async_block" => Some(RegionKind::Async(AsyncContext::Block)),
            "closure_expression" if is_async(node) => {
                Some(RegionKind::Async(AsyncContext::Closure))
            }
            "closure_expression"
                if receiver_of(node, source).is_some_and(|to| to.name == "poll_fn") =>
            {
                Some(RegionKind::Async(AsyncContext::Poll))
            }
            "closure_expression" => Some(RegionKind::Closure),
            _ => None,
        };
        let region = kind.map_or(outer, |kind| {
            shape.regions.push(Region {
                parent: outer,
                kind,
                handed: Handed::of(node, source),
                bytes: node.byte_range(),
            });
            shape.regions.len() - 1
        });
        match node.kind() {
            "macro_invocation" => {
                shape.read_macro(node, source, region, &mut judge);
                continue;
            }
            "call_expression" => {
                if let Some(site) = site(node, source, region, &mut judge) {
                    shape.sites.push(site);
                }
            }
            "identifier" if shape.takes(text(node, source)) => {
                let handed = Handed::of(node, source);
                if !handed.receivers.is_empty() {
                    let name = text(node, source).to_owned();
                    shape.handed_on.push((region, name, handed));
                }
            }
            _ => {}
        }
        let first = pending.len();
        let mut cursor = node.walk();
        pending.extend(
            node.named_children(&mut cursor)
                .map(|child| (child, region)),
        );
        // The last one pushed is read first.
        pending[first..].reverse();
    }
    shape
}

/// The calls among the tokens of a macro, and whether a closure, an `async`
/// block or an offloading call among them hides where they run.
fn macro_calls<'s>(node: Node<'_>, source: &'s str) -> (Vec<TokenCall<'s>>, bool) {
    let is_quoting = |name: &str| QUOTING.contains(&last_name(&compact_path(name)));
    if node
        .child_by_field_name("macro")
        .is_some_and(|name| is_quoting(text(name, source)))
    {
        return (Vec::new(), false);
    }
    let mut calls = Vec::new();
    let mut opaque = false;
    let mut pending = vec![node];
    while let Some(tree) = pending.pop() {
        let mut cursor = tree.walk();
        let (mut name, mut before) = ("", "");
        for token in tree.children(&mut cursor) {
            let word = text(token, source);
            let quoted = before == "!" && is_quoting(name);
            (name, before) = (before, word);
            if token.kind() == "token_tree" {
                if !quoted {
                    pending.push(token);
                }
            } else {
                opaque |= matches!(word, "|" | "||" | "async" | "fn") || OFFLOADERS.contains(&word);
            }
        }
        if tree.kind() == "token_tree" {
            calls.extend(token_calls(tree, source));
        }
    }
    (calls, opaque)
}

/// The parameters of `function` that take a closure. One that `code` takes
/// apart, as in `(first, second): (F, G)`, has no name to follow.
fn closure_parameters(function: Node<'_>, code: Node<'_>, source: &str) -> Vec<ClosureParameter> {
    placed_parameters(function)
        .into_iter()
        .filter(|(_, name, ty)| {
            matches!(name.kind(), "identifier" | "_") && takes_closure(function, *ty, source)
        })
        .map(|(position, name, _)| {
            let name = text(name, source);
            ClosureParameter {
                name: name.to_owned(),
                position,
                is_mentioned: name != "_" && lazy::mentions(text(code, source), name),
            }
        })
        .collect()
}

fn site<'t, T>(
    call: Node<'t>,
    source: &str,
    region: usize,
    judge: &mut impl FnMut(Call<'t, '_>) -> T,
) -> Option<Site<T>> {
    let (written, name, by_method, spelling) =
        if let Some((receiver, name, _)) = method_call(call, source) {
            let receiver = text(receiver, source).to_owned();
            (format!(".{name}"), name.to_owned(), true, receiver)
        } else {
            let path = compact_path(text(callee(call)?, source));
            let name = path.rsplit("::").next()?.to_owned();
            (path.clone(), name, false, path)
        };
    Some(Site {
        region,
        written,
        name,
        by_method,
        spelling,
        fact: judge(Call::Node(call)),
    })
}

impl<T> Shape<T> {
    /// Whether a parameter called `name` takes a closure.
    fn takes(&self, name: &str) -> bool {
        self.closures.iter().any(|parameter| parameter.name == name)
    }

    /// Gives each function called by a path the last name of its full path, so
    /// that `use store::load as read` hides nothing. `full_path` is asked for
    /// every path as written.
    pub(super) fn resolve_names(&mut self, mut full_path: impl FnMut(&str) -> Option<String>) {
        let sites = self
            .sites
            .iter_mut()
            .map(|site| (&site.written, &mut site.name, site.by_method));
        let receivers = self
            .regions
            .iter_mut()
            .map(|region| &mut region.handed)
            .chain(self.handed_on.iter_mut().map(|(_, _, handed)| handed))
            .flat_map(|handed| &mut handed.receivers)
            .map(|to| (&to.written, &mut to.name, to.by_method));
        for (written, name, by_method) in sites.chain(receivers) {
            if by_method {
                continue;
            }
            if let Some(last) = full_path(written).as_deref().map(last_name) {
                last.clone_into(name);
            }
        }
    }

    /// Reads the calls among the tokens of a macro, which run where the macro
    /// is, as in `format!("{}", load())`. Tokens do not show where a closure or
    /// an `async` block ends, so a macro with one is left unread, and so is one
    /// that hands work to another thread.
    fn read_macro<'t>(
        &mut self,
        node: Node<'t>,
        source: &str,
        region: usize,
        judge: &mut impl FnMut(Call<'t, '_>) -> T,
    ) {
        let (calls, opaque) = macro_calls(node, source);
        if opaque {
            if !calls.is_empty() {
                self.unread_macros.push(region);
            }
            return;
        }
        for call in calls {
            let path = compact_path(&call.path);
            self.sites.push(Site {
                region,
                written: call
                    .receiver
                    .map_or_else(|| path.clone(), |_| format!(".{}", call.name)),
                name: call.name.to_owned(),
                by_method: call.receiver.is_some(),
                spelling: call.receiver.map_or_else(|| path.clone(), str::to_owned),
                fact: judge(if call.receiver.is_some() {
                    Call::Path("")
                } else {
                    Call::Path(&path)
                }),
            });
        }
    }

    /// Whether the body runs on the thread of whoever calls the function.
    pub(super) fn runs_on_caller(&self) -> bool {
        self.regions[0].kind == RegionKind::Body(Class::Caller)
    }

    /// The class of each region. `helper` says what a function of the
    /// repository does with a closure it is given, when it knows.
    pub(super) fn classes(&self, helper: impl Fn(&Receiver) -> Option<ClosureUse>) -> Vec<Class> {
        // A region waits for the one around it, and a closure in a lazy
        // iterator for the later ones that pull the items.
        let mut classes: Vec<Option<Class>> = vec![None; self.regions.len()];
        loop {
            let mut found = false;
            for (index, region) in self.regions.iter().enumerate() {
                if classes[index].is_none() {
                    classes[index] = self.class_of(region, &classes, &helper);
                    found |= classes[index].is_some();
                }
            }
            if !found {
                break;
            }
        }
        classes
            .into_iter()
            .map(|class| class.unwrap_or(Class::Unjudged))
            .collect()
    }

    /// The class of `region`, once those it depends on are in `classes`.
    fn class_of(
        &self,
        region: &Region,
        classes: &[Option<Class>],
        helper: impl Fn(&Receiver) -> Option<ClosureUse>,
    ) -> Option<Class> {
        if let RegionKind::Body(class) = region.kind {
            return Some(class);
        }
        let outer = classes[region.parent]?;
        if outer == Class::Never {
            return Some(outer);
        }
        if let RegionKind::Async(context) = region.kind {
            // `block_on` polls it on this very thread.
            let polled_here = region
                .handed
                .taker()
                .is_some_and(|to| to.name == "block_on");
            return Some(if polled_here && outer == Class::Offloaded {
                outer
            } else {
                Class::Async(context)
            });
        }
        if let Some(uses) = region.handed.pulled_at(&helper) {
            return self.class_of_uses(uses, classes);
        }
        if outer == Class::Offloaded {
            return Some(outer);
        }
        Some(match region.handed.closure_use(helper) {
            Some(ClosureUse::Offloads) => Class::Offloaded,
            Some(ClosureUse::CallsHere) => outer,
            Some(ClosureUse::Drops) => Class::Never,
            None => Class::Unjudged,
        })
    }

    /// The class of a closure that runs at each of `uses`, once theirs are in
    /// `classes`.
    fn class_of_uses(&self, uses: &lazy::Uses, classes: &[Option<Class>]) -> Option<Class> {
        let mut all = uses
            .at
            .iter()
            .map(|at| {
                // The last region that holds it is the innermost.
                let region = self
                    .regions
                    .iter()
                    .rposition(|region| region.bytes.contains(at))?;
                classes[region]
            })
            .collect::<Option<BTreeSet<Class>>>()?;
        if uses.hidden {
            all.insert(Class::Unjudged);
        }
        Some(Class::of_all(&all))
    }

    /// What this function does with the closure it is given as the argument at
    /// `position`, when its body says.
    pub(super) fn closure_use(&self, position: usize) -> Option<ClosureUse> {
        let parameter = self
            .closures
            .iter()
            .find(|parameter| parameter.position == position)?;
        if !parameter.is_mentioned {
            return Some(ClosureUse::Drops);
        }
        let classes = self.classes(|_| None);
        let on = |class: Class| match class {
            Class::Offloaded => Some(ClosureUse::Offloads),
            Class::Async(AsyncContext::Function | AsyncContext::Entry) | Class::Caller => {
                Some(ClosureUse::CallsHere)
            }
            Class::Async(_) | Class::Unjudged | Class::Never => None,
        };
        let called = self
            .sites
            .iter()
            .filter(|site| site.written == parameter.name)
            .map(|site| on(classes[site.region]));
        let known: Vec<Option<Class>> = classes.iter().copied().map(Some).collect();
        let handed_on = self
            .handed_on
            .iter()
            .filter(|(_, name, _)| *name == parameter.name)
            .map(|(region, _, to)| {
                if let Some(uses) = to.pulled_at(|_| None) {
                    return on(self.class_of_uses(uses, &known)?);
                }
                // Off this thread at either step is off this thread.
                Some(on(classes[*region])?.max(to.closure_use(|_| None)?))
            });
        let uses: BTreeSet<Option<ClosureUse>> = called.chain(handed_on).collect();
        match uses.into_iter().collect::<Vec<_>>().as_slice() {
            [only] => *only,
            _ => None,
        }
    }

    /// How many macros in async regions hold calls that were not read.
    pub(super) fn unread_macro_count(&self, classes: &[Class]) -> usize {
        self.unread_macros
            .iter()
            .filter(|region| matches!(classes[**region], Class::Async(_)))
            .count()
    }
}

impl<T> Site<T> {
    pub(super) fn class(&self, classes: &[Class]) -> Class {
        classes[self.region]
    }
}

/// What a function does with a closure it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ClosureUse {
    /// Calls it on the thread it was itself called from.
    CallsHere,
    /// Calls it on a thread that may block.
    Offloads,
    /// Never calls it.
    Drops,
}

/// Whether something called `name` runs a closure at once, on the thread and
/// at the place it is called from. `None` when that is not known.
pub(in crate::query) fn runs_closure_here(name: &str, by_method: bool) -> Option<bool> {
    ClosureUse::by_name(&Receiver {
        written: String::new(),
        name: name.to_owned(),
        by_method,
        position: 0,
    })
    .map(|closure_use| closure_use == ClosureUse::CallsHere)
}

impl ClosureUse {
    fn by_name(receiver: &Receiver) -> Option<Self> {
        if OFFLOADERS.contains(&receiver.name.as_str()) {
            Some(Self::Offloads)
        } else if (receiver.by_method && IMMEDIATE.contains(&receiver.name.as_str()))
            || (!receiver.by_method && IMMEDIATE_FUNCTIONS.contains(&receiver.name.as_str()))
        {
            Some(Self::CallsHere)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::rust_parse::parse_rust;
    use crate::query::near_clones::rust_parser;

    /// `written: class` of every call in `source`.
    fn calls(source: &str) -> Vec<String> {
        let mut parser = rust_parser().expect("grammar");
        let syntax = parse_rust(&mut parser, source).expect("tree");
        let function = function_item(syntax.tree.root_node()).expect("fn");
        let shape = read(function, source, false, |_| ());
        let classes = shape.classes(|_| None);
        shape
            .sites
            .iter()
            .map(|site| {
                let class = match site.class(&classes) {
                    Class::Async(context) => context.as_str(),
                    Class::Caller => "caller",
                    Class::Offloaded => "offloaded",
                    Class::Unjudged => "unjudged",
                    Class::Never => "never",
                };
                format!("{}: {class}", site.written)
            })
            .filter(|line| line.starts_with('x'))
            .collect()
    }

    #[test]
    fn each_body_kind_has_its_thread() {
        for (source, expected) in [
            ("fn f() { x() }", "x: caller"),
            ("pub(crate) async fn f() { x() }", "x: async_fn"),
            ("async unsafe fn f() { x() }", "x: async_fn"),
            ("fn f() { go(async move { x() }) }", "x: async_block"),
            ("fn f() { go(async |a| x()) }", "x: async_closure"),
            (
                "fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) { x() }",
                "x: poll_fn",
            ),
            ("fn poll(&self, n: u8) { x() }", "x: caller"),
        ] {
            assert_eq!(calls(source), [expected], "{source}");
        }
    }

    #[test]
    fn a_closure_runs_where_its_receiver_calls_it() {
        for (body, expected) in [
            ("spawn_blocking(move || x())", "x: offloaded"),
            ("tokio::task::block_in_place(|| x())", "x: offloaded"),
            ("std::thread::Builder::new().spawn(|| x())", "x: offloaded"),
            ("items.iter().map(|i| x(i))", "x: async_fn"),
            (
                "spawn_blocking(|| items.iter().map(|i| x(i)))",
                "x: offloaded",
            ),
            ("spawn_blocking(|| register(|| x()))", "x: offloaded"),
            ("register(|| x())", "x: unjudged"),
            ("pool.scope(|| x())", "x: unjudged"),
            ("let later = || x();", "x: unjudged"),
            ("std::panic::catch_unwind(|| x())", "x: async_fn"),
            ("let later = AssertUnwindSafe(|| x());", "x: unjudged"),
            ("register(AssertUnwindSafe(|| x()))", "x: unjudged"),
            ("AssertUnwindSafe(|| x())()", "x: async_fn"),
            ("(AssertUnwindSafe(|| x()))()", "x: async_fn"),
            ("(|| x())()", "x: async_fn"),
            ("catch_unwind((AssertUnwindSafe((|| x()))))", "x: async_fn"),
            ("register(|| x())()", "x: unjudged"),
            ("spawn_blocking(|| (|| x())())", "x: offloaded"),
            (
                "catch_unwind(std::panic::AssertUnwindSafe(|| x()))",
                "x: async_fn",
            ),
            ("spawn_blocking(AssertUnwindSafe(|| x()))", "x: offloaded"),
            (
                "spawn_blocking(AssertUnwindSafe(AssertUnwindSafe(|| x())))",
                "x: offloaded",
            ),
            (
                "Builder::new().spawn(AssertUnwindSafe(|| x()))",
                "x: offloaded",
            ),
            ("spawn_blocking(register(|| x()))", "x: unjudged"),
            (
                "spawn_blocking(|| rt.block_on(AssertUnwindSafe(async { x() })))",
                "x: offloaded",
            ),
            ("std::future::poll_fn(|cx| x())", "x: poll_fn"),
            ("println!(\"{}\", x())", "x: async_fn"),
            ("spawn_blocking(|| assert!(all(x())))", "x: offloaded"),
            ("register(|| async { x() })", "x: async_block"),
            (
                "spawn_blocking(|| rt.block_on(async { x() }))",
                "x: offloaded",
            ),
            (
                "spawn_blocking(|| tokio::spawn(async { x() }))",
                "x: async_block",
            ),
        ] {
            let source = format!("async fn f() {{ {body} }}");
            assert_eq!(calls(&source), [expected], "{body}");
        }
    }

    #[test]
    fn a_macro_that_hides_where_its_calls_run_is_not_read() {
        for body in [
            "select! { a = b() => spawn_blocking(x()) }",
            "json!({ \"a\": items.map(|i| x(i)) })",
            "join!(async { x() })",
        ] {
            assert!(
                calls(&format!("async fn f() {{ {body}; }}")).is_empty(),
                "{body}"
            );
        }
    }

    #[test]
    fn a_nested_function_is_not_part_of_the_body() {
        assert!(calls("async fn f() { fn g() { x() } }").is_empty());
    }

    #[test]
    fn no_name_is_both_immediate_and_an_offloader() {
        assert!(IMMEDIATE.iter().all(|name| !OFFLOADERS.contains(name)));
        let distinct: BTreeSet<&str> = IMMEDIATE.into_iter().collect();
        assert_eq!(distinct.len(), IMMEDIATE.len());
        assert!(LAZY.iter().all(|name| distinct.contains(name)));
    }
}
