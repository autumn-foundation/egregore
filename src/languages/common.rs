//! Language-neutral extraction helpers shared by the per-language extractors.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
};

use tree_sitter::{Node, Tree, TreeCursor};

use crate::{
    error::{CodegraphError, Result},
    fs::SourceFile,
    ir::{EdgeLabel, Graph, GraphRecord, NodeKind, SourceSpan, stable_id},
};

/// Deepest syntax-tree nesting the extractors walk on the CALLER's stack.
///
/// The per-language extractors walk the Tree-sitter tree RECURSIVELY (the
/// module/function/impl scope stack rides the call stack), so a tree nested
/// deeper than the thread stack can hold — a generated 5 000-term
/// `a + b + …` expression, a long builder chain, deeply nested modules,
/// closures, `use` trees, or TypeScript functions — used to overflow the stack
/// and ABORT the whole process (`SIGABRT`, not a catchable panic), taking every
/// other file of the scan or history replay down with it. Tree-sitter itself
/// parses such input fine; only our walk was bounded.
///
/// A tree at most this deep is walked inline: it fits a 2 MiB stack (the
/// smallest Rust gives a spawned thread) even in an unoptimized debug build,
/// which a test pins for every extractor. It is deliberately conservative
/// because the heaviest frames (nested `mod`/`fn`/`impl` scopes) cost tens of
/// KiB per level in debug; real files still sit below it (Egregore's own
/// 290k-line tree peaks at 76), so the dedicated thread is the rare path.
pub const INLINE_SYNTAX_DEPTH: usize = 96;

/// Deepest syntax-tree nesting the extractors walk at all.
///
/// A tree deeper than [`INLINE_SYNTAX_DEPTH`] but at most this deep is walked
/// on a dedicated thread with a [`DEEP_SYNTAX_STACK_BYTES`] stack, so
/// generated code still extracts fully. A tree deeper than this is refused
/// with [`CodegraphError::SyntaxTooDeep`], which the scan funnel and history
/// replay turn into a per-file `syntax_too_deep` skip diagnostic.
///
/// The cap is about TIME as much as stack: extracting nested scopes is
/// super-linear in nesting depth (each symbol re-walks its ancestor chain), so
/// a 512-deep nest of `mod`/`fn` scopes already costs seconds in a debug
/// build, and doubling the cap multiplies that roughly eightfold.
pub const MAX_SYNTAX_DEPTH: usize = 512;

/// Stack reserved for walking a tree deeper than [`INLINE_SYNTAX_DEPTH`].
///
/// Address space only: the OS commits stack pages as they are touched, so a
/// shallow walk costs nothing near this. Sized so the heaviest extractor
/// frame at [`MAX_SYNTAX_DEPTH`] fits in an unoptimized debug build, which a
/// test pins for every extractor.
pub const DEEP_SYNTAX_STACK_BYTES: usize = 64 * 1024 * 1024;

/// Returns `true` when any node of the tree rooted at `root` sits more than
/// `limit` levels below `root`.
///
/// Iterative (a single [`tree_sitter::TreeCursor`]), so it is safe on input of
/// any depth, and it stops at the first node past the limit.
///
/// It descends only into subtrees that could reach past the limit. A cursor
/// visits exactly the visible nodes, and [`Node::descendant_count`] (an O(1)
/// read of the count Tree-sitter keeps per subtree) counts the node itself
/// plus every visible node below it. A chain `k` levels below a node holds
/// `k` distinct nodes below it, so a node at depth `d` with `c` visible nodes
/// below it has nothing deeper than `d + c`. When `d + c <= limit` the whole
/// subtree is skipped, so a file whose items are each smaller than the limit
/// is probed by visiting its top-level items only.
#[must_use]
pub fn syntax_depth_exceeds(root: Node<'_>, limit: usize) -> bool {
    let mut cursor = root.walk();
    let mut depth = 0_usize;
    loop {
        let below = cursor.node().descendant_count().saturating_sub(1);
        if depth.saturating_add(below) > limit && cursor.goto_first_child() {
            depth += 1;
            if depth > limit {
                return true;
            }
            continue;
        }
        loop {
            if depth == 0 {
                return false;
            }
            if cursor.goto_next_sibling() {
                break;
            }
            cursor.goto_parent();
            depth -= 1;
        }
    }
}

/// Longest name the extractors accept, in bytes, counted with the names of the
/// scopes around it.
///
/// Records repeat the names around them: a method's qualified name holds its
/// type and its modules, an imported name's path holds the whole group prefix,
/// and an edge summary holds both of its ends. So one long name and many short
/// members cost the product of the two, and a file of a few hundred kilobytes
/// could ask for more memory than the host has. With this limit the cost stays
/// proportional to the size of the file.
///
/// Real code stays well below it: of 48,128 Rust, Python and TypeScript files
/// from published packages, 5 held a name longer than 512 bytes and none held
/// one longer than 768.
pub const MAX_NAME_BYTES: usize = 2048;

/// Longest `cfg` conditions one item may inherit, in bytes, added up.
///
/// Each item in a scope records the conditions of the scope, so they multiply
/// like names do ([`MAX_NAME_BYTES`]). The limit is higher because real crates
/// list many targets: the longest in 17,272 published Rust files is 2,064
/// bytes (`portable-atomic` 1.13).
pub const MAX_CFG_BYTES: usize = 8192;

/// The limits every extractor applies.
pub const INHERITED_TEXT_LIMITS: InheritedTextLimits = InheritedTextLimits {
    name: MAX_NAME_BYTES,
    gates: MAX_CFG_BYTES,
};

/// The fields that name a scope, for a node that opens one. Nothing for any
/// other node.
fn scope_name_fields(node: Node<'_>) -> &'static [&'static str] {
    match node.kind() {
        "impl_item" => &["trait", "type"],
        "scoped_use_list" => &["path"],
        _ if node.child_by_field_name("body").is_some() => &["name"],
        _ => &[],
    }
}

/// `true` for a node that is a name or a path of names in any of the grammars.
fn is_name(node: Node<'_>) -> bool {
    let kind = node.kind();
    kind.ends_with("identifier") || kind == "dotted_name"
}

/// A build condition that records inherit from the code around them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InheritedGate {
    /// Applies to the next item: `#[cfg(…)]`. Holds the condition's length.
    NextItem(usize),
    /// Applies to the scope it stands in: `#![cfg(…)]`. Holds the condition's
    /// length.
    EnclosingScope(usize),
}

/// The [`InheritedGate`] of a language that has none.
#[must_use]
pub const fn no_gates(_: Node<'_>) -> Option<InheritedGate> {
    None
}

/// The most text a record may inherit from the code around it, in bytes.
#[derive(Debug, Clone, Copy)]
pub struct InheritedTextLimits {
    /// See [`MAX_NAME_BYTES`].
    pub name: usize,
    /// See [`MAX_CFG_BYTES`].
    pub gates: usize,
}

/// One level of the tree above the cursor of [`inherited_text_exceeds`].
struct TextLevel {
    /// Bytes of the names of the scopes around the level.
    names: usize,
    /// Bytes of the conditions that apply to the whole level.
    gates: usize,
    /// Bytes of the conditions that wait for the next item of the level.
    pending: usize,
    /// The fields of the level's parent already counted in `names`.
    counted: &'static [&'static str],
}

/// Returns `true` when a name or an inherited condition exceeds `limits`.
///
/// A name counts with the names of the scopes around it, and the conditions one
/// item inherits, which `gate_of` reads, are added up.
///
/// Iterative, so it is safe on input of any depth. The pieces counted for one
/// node are separate parts of the text around and inside it, so a subtree
/// whose own text plus what it inherits fits both limits cannot exceed one and
/// is skipped. A file of ordinary items is therefore probed by visiting little
/// more than the items longer than the limits.
#[must_use]
pub fn inherited_text_exceeds(
    root: Node<'_>,
    limits: InheritedTextLimits,
    gate_of: impl Fn(Node<'_>) -> Option<InheritedGate>,
) -> bool {
    let mut cursor = root.walk();
    let mut levels = vec![TextLevel {
        names: 0,
        gates: 0,
        pending: 0,
        counted: &[],
    }];
    while let Some(level) = levels.last_mut() {
        let node = cursor.node();
        let gate = gate_of(node);
        match gate {
            Some(InheritedGate::NextItem(length)) => {
                level.pending = level.pending.saturating_add(length);
            }
            Some(InheritedGate::EnclosingScope(length)) => {
                level.gates = level.gates.saturating_add(length);
            }
            None => {}
        }
        let names = level.names;
        let gates = level.gates.saturating_add(level.pending);
        if gates > limits.gates {
            return true;
        }
        if gate.is_none() && !is_between_gate_and_item(node) {
            level.pending = 0;
        }
        // A condition is counted whole above, and a scope's name with the scope.
        let is_counted = gate.is_some()
            || (!level.counted.is_empty()
                && cursor
                    .field_name()
                    .is_some_and(|field| level.counted.contains(&field)));
        let length = node.byte_range().len();
        let long_name = names.saturating_add(length) > limits.name;
        if !is_counted && (long_name || gates.saturating_add(length) > limits.gates) {
            if long_name && is_name(node) {
                return true;
            }
            let counted = scope_name_fields(node);
            let names = counted
                .iter()
                .filter_map(|field| node.child_by_field_name(field))
                .fold(names, |sum, name| {
                    sum.saturating_add(name.byte_range().len())
                });
            if names > limits.name {
                return true;
            }
            if cursor.goto_first_child() {
                levels.push(TextLevel {
                    names,
                    gates,
                    pending: 0,
                    counted,
                });
                continue;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
            levels.pop();
        }
    }
    false
}

/// `true` for a sibling that may stand between a condition and its item:
/// another attribute or a comment.
fn is_between_gate_and_item(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "attribute_item" | "line_comment" | "block_comment"
    )
}

/// Runs an extractor's recursive `walk` over the tree rooted at `root` on a
/// stack that can hold it.
///
/// A tree within [`INLINE_SYNTAX_DEPTH`] is walked inline. A deeper one, up to
/// [`MAX_SYNTAX_DEPTH`], is walked on a scoped thread with a
/// [`DEEP_SYNTAX_STACK_BYTES`] stack (a panic there is resumed on the caller,
/// exactly as if the walk had run inline). Anything deeper — or a deep tree
/// whose walker thread cannot be spawned — is refused with
/// [`CodegraphError::SyntaxTooDeep`] BEFORE any recursion, so no input can
/// overflow the stack. A tree with a name longer than [`MAX_NAME_BYTES`] is
/// refused before the walk too, and so is one with inherited conditions longer
/// than [`MAX_CFG_BYTES`].
///
/// # Errors
///
/// Returns [`CodegraphError::SyntaxTooDeep`] for a tree that cannot be walked
/// safely, [`CodegraphError::NameTooLong`] for one that holds a name longer
/// than [`MAX_NAME_BYTES`] or conditions longer than [`MAX_CFG_BYTES`], or
/// whatever `walk` returns.
pub fn walk_within_budget<R: Send>(
    root: Node<'_>,
    path: &Path,
    gate_of: impl Fn(Node<'_>) -> Option<InheritedGate>,
    walk: impl FnOnce() -> Result<R> + Send,
) -> Result<R> {
    let too_deep = || CodegraphError::SyntaxTooDeep {
        path: path.to_path_buf(),
        limit: MAX_SYNTAX_DEPTH,
    };
    let fits_inline = !syntax_depth_exceeds(root, INLINE_SYNTAX_DEPTH);
    if !fits_inline && syntax_depth_exceeds(root, MAX_SYNTAX_DEPTH) {
        return Err(too_deep());
    }
    if inherited_text_exceeds(root, INHERITED_TEXT_LIMITS, gate_of) {
        return Err(CodegraphError::NameTooLong {
            path: path.to_path_buf(),
        });
    }
    if fits_inline {
        return walk();
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("egregore-deep-syntax".to_owned())
            .stack_size(DEEP_SYNTAX_STACK_BYTES)
            .spawn_scoped(scope, walk)
            .map_err(|_| too_deep())?;
        handle
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}

/// Name of the `Diagnostic` marker of a file that did not parse cleanly.
pub const SYNTAX_ERROR: &str = "syntax_error";

/// Records that `tree` holds syntax errors, if it does (issue #777).
///
/// Tree-sitter recovers from an error by leaving out what it cannot read, and
/// declarations near the error can be left out with it. The extractor cannot
/// name what it did not see, so the file gets one `Diagnostic` whose span is
/// the first place that did not parse. One marker per file, however many
/// errors there are: a badly broken file must not flood the graph, and the
/// record ID stays the same while the errors move.
///
/// Call this only after the extractor's walk succeeded: a file that is skipped
/// has a skip diagnostic instead.
pub fn record_syntax_errors(
    tree: &Tree,
    file: &SourceFile,
    file_id: &str,
    repository_id: &str,
    language: &'static str,
    graph: &mut Graph,
) {
    let Some((first, places)) = syntax_errors(tree) else {
        return;
    };
    let path = &file.repo_relative_path;
    // The shape of a macro marker's ID, so every reader that finds the
    // repository of a marker by its ID finds this one's too.
    let id = stable_id(&["node", "diagnostic", repository_id, path, SYNTAX_ERROR, "0"]);
    graph.push(GraphRecord::syntax_node(
        id.clone(),
        NodeKind::Diagnostic,
        path.clone(),
        span(first),
        SYNTAX_ERROR.to_owned(),
        language,
        syntax_error_summary(places),
    ));
    add_graph_edge(
        graph,
        EdgeLabel::Contains,
        file_id.to_owned(),
        id,
        format!("{path} contains a syntax error"),
    );
}

/// What the marker of a file says when this many places did not parse.
#[must_use]
pub fn syntax_error_summary(places: usize) -> String {
    let noun = if places == 1 { "place" } else { "places" };
    format!("syntax error: {places} {noun} in this file did not parse, symbols can be missing")
}

/// The count in a [`syntax_error_summary`].
#[must_use]
pub fn syntax_error_places(summary: &str) -> Option<usize> {
    let count = summary.strip_prefix("syntax error: ")?;
    count.split(' ').next()?.parse().ok()
}

/// The first outermost `ERROR` or `MISSING` node of `tree`, and how many there
/// are. Enters only subtrees that hold an error, and never recurses.
fn syntax_errors(tree: &Tree) -> Option<(Node<'_>, usize)> {
    let mut cursor = tree.walk();
    let mut first = None;
    let mut places = 0_usize;
    loop {
        let node = cursor.node();
        if node.is_error() || node.is_missing() {
            first.get_or_insert(node);
            places += 1;
        } else if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return first.map(|node| (node, places));
            }
        }
    }
}

/// A recorded symbol body used to emit cross-symbol reference edges.
#[derive(Debug, Clone)]
pub struct SymbolBody {
    /// Stable record ID for the symbol node.
    pub id: String,
    /// Qualified name of the symbol.
    pub name: String,
    /// Source text of the symbol body.
    pub text: String,
}

/// Pushes a single typed edge onto the graph.
pub fn add_graph_edge(
    graph: &mut Graph,
    label: EdgeLabel,
    source: String,
    target: String,
    summary: String,
) {
    graph.push(GraphRecord::edge(
        label,
        source,
        target,
        Some("1.0".to_owned()),
        summary,
    ));
}

/// Returns the next source-order ordinal for a (kind, name) pair and advances the counter.
///
/// Ordinals start at 0 and increase monotonically per pair so
/// same-named symbols in the same file get distinct stable IDs.
pub fn next_symbol_ordinal(
    ordinals: &mut BTreeMap<(String, String), u64>,
    symbol_kind: &str,
    qualified_name: &str,
) -> u64 {
    let key = (symbol_kind.to_owned(), qualified_name.to_owned());
    let slot = ordinals.entry(key).or_default();
    let current = *slot;
    *slot += 1;
    current
}

/// Returns the stable ID of a `Module` or `Import` node, and its source-order
/// ordinal when an earlier node of the same file already took the plain ID.
///
/// `identity` is the plain preimage. The first occurrence keeps the ID of that
/// preimage, so an ID that never collides is unaffected; a repeat (the same
/// import in two scopes, one module under two `cfg` gates) appends its ordinal
/// (`1`, `2`, …). See `docs/adr/0019-repeated-import-and-module-identity.md`.
pub fn repeatable_node_id(
    ordinals: &mut BTreeMap<String, u64>,
    identity: &[&str],
) -> (String, Option<u64>) {
    let plain = stable_id(identity);
    let slot = ordinals.entry(plain.clone()).or_default();
    let ordinal = *slot;
    *slot += 1;
    if ordinal == 0 {
        return (plain, None);
    }
    let ordinal_part = ordinal.to_string();
    let mut parts = identity.to_vec();
    parts.push(&ordinal_part);
    (stable_id(&parts), Some(ordinal))
}

/// Emits `Calls` / `References` edges between symbol bodies and the
/// definitions visible in the same file.
///
/// The heuristic is deterministic: a body text that contains a definition name
/// as a standalone identifier and also looks like a call site (`name(`,
/// `::name(`, `.name(`) gets a `Calls` edge; any other identifier reference
/// gets a `References` edge. Self-references (body ID == target ID) and
/// name-equality guard loops (name == body name) are skipped.
///
/// `typed_calls` holds (body ID, simple name) pairs that the body calls with
/// type arguments (issue #871). The heuristic does not see `load::<u8>()` or
/// `load<number>()` as a call.
///
/// `suppressed_calls` holds (body ID, [`last_segment`]) pairs whose `Calls`
/// edge is owned by a repo-wide resolution pass instead of this textual one
/// (issue #267: trait-dispatch call pairs, same-file included — the cross-file
/// pass emits them with their resolution labels). Skipping them here keeps the
/// stable edge IDs from colliding with the pass that owns them. `References`
/// edges are unaffected.
///
/// Precision contract (issue #134): callers must supply [`SymbolBody::text`]
/// built by [`reference_text`], so names that appear only inside comments or
/// string literals never produce an edge, and substring occurrences never
/// classify as calls ([`contains_identifier`] / [`looks_like_call`] both
/// require identifier token boundaries).
///
/// `shadowed_names` maps a symbol-body ID to the bare simple names a nested
/// definition shadows for that body (issue #422: a block-local `fn`
/// shadows the same bare name for its enclosing function body). A shadowed
/// BARE name key emits no edge — the bare call binds the nested definition,
/// whose edge the scope-gated resolver emits instead. Qualified keys
/// (`alpha::helper`) are never shadowed: an explicit path selects the outer
/// definition and bypasses the shadowing.
pub fn emit_reference_edges(
    graph: &mut Graph,
    definitions: &BTreeMap<String, String>,
    bodies: &[SymbolBody],
    typed_calls: &BTreeSet<(String, String)>,
    suppressed_calls: &BTreeSet<(String, String)>,
    shadowed_names: &BTreeMap<String, Vec<String>>,
) {
    let keys = DefinitionKeys::new(definitions);
    for body in bodies {
        let shadowed = shadowed_names.get(&body.id);
        // One linear pass over the body replaces a substring search per
        // (body, definition) pair, which made this pass quadratic in file size.
        let identifiers = IdentifierIndex::new(&body.text);
        for index in keys.candidates(&identifiers) {
            let (name, target_id, runs) = &keys.entries[index];
            if body.id == **target_id
                || **name == body.name
                || !identifiers.contains_identifier_runs(&body.text, name, runs)
            {
                continue;
            }
            if !name.contains("::")
                && shadowed.is_some_and(|names| names.iter().any(|simple| simple == *name))
            {
                continue;
            }
            let is_typed_call = || {
                let simple_name = name.rsplit([':', '.']).next().unwrap_or(name);
                !typed_calls.is_empty()
                    && typed_calls.contains(&(body.id.clone(), simple_name.to_owned()))
            };
            if identifiers.looks_like_call(&body.text, name) || is_typed_call() {
                // Issue #267: trait-dispatch pairs are repo-wide owned; the
                // textual pass stays silent so it never shadows the owning
                // pass's resolution-labeled edge with an unlabeled twin.
                if suppressed_calls.contains(&(body.id.clone(), last_segment(name).to_owned())) {
                    continue;
                }
                add_graph_edge(
                    graph,
                    EdgeLabel::Calls,
                    body.id.clone(),
                    (*target_id).clone(),
                    format!("{} calls {name}", body.name),
                );
            } else {
                add_graph_edge(
                    graph,
                    EdgeLabel::References,
                    body.id.clone(),
                    (*target_id).clone(),
                    format!("{} references {name}", body.name),
                );
            }
        }
    }
}

/// The simple name of the callee when the call expression `node` has type
/// arguments: `load` for `a::load::<u8>()` and `x.load<number>()`.
#[must_use]
pub fn call_with_type_arguments(node: Node<'_>, source: &str) -> Option<String> {
    let mut callee = node.child_by_field_name("function")?;
    if callee.kind() == "generic_function" {
        callee = callee.child_by_field_name("function")?;
    } else {
        node.child_by_field_name("type_arguments")?;
    }
    let name = ["name", "field", "property"]
        .iter()
        .find_map(|field| callee.child_by_field_name(field))
        .unwrap_or(callee);
    identifier_text(name, source)
}

/// The [`call_with_type_arguments`] names in the body `node` of the symbol `id`,
/// as `typed_calls` of [`emit_reference_edges`] holds them.
pub fn typed_calls_in<'a>(
    id: &'a str,
    node: Node<'_>,
    source: &'a str,
) -> impl Iterator<Item = (String, String)> {
    descendant_kinds(node, "call_expression")
        .into_iter()
        .filter_map(move |call| call_with_type_arguments(call, source))
        .map(move |name| (id.to_owned(), name))
}

/// How `suppressed_calls` of [`emit_reference_edges`] names the key `name`:
/// `now` for `now`, and `::now` for every qualified key such as `a::now`.
fn last_segment(name: &str) -> &str {
    name.rfind("::").map_or(name, |at| &name[at..])
}

/// The definitions of one file, split into identifier runs once per file
/// instead of once per (body, definition) pair, and indexed by their first
/// run.
///
/// A definition can only match a body whose identifier index holds every one
/// of its runs ([`IdentifierIndex::contains_identifier_runs`]), so the first
/// run alone selects a superset of the matching definitions. A body then
/// probes only the definitions keyed by its own tokens (or, when it has more
/// distinct tokens than the file has definitions, filters the definitions by
/// their key), visiting them in the map's sorted order so edges are emitted
/// exactly as a full scan of `definitions` would emit them.
struct DefinitionKeys<'d> {
    /// `(name, target ID, identifier runs)` in `definitions` order.
    entries: Vec<(&'d String, &'d String, Vec<&'d str>)>,
    /// Entry indices by first identifier run, each list ascending.
    by_first_run: HashMap<&'d str, Vec<usize>>,
    /// Entries with no identifier run at all (empty or symbol-only names),
    /// which never have a key and are always probed.
    runless: Vec<usize>,
}

impl<'d> DefinitionKeys<'d> {
    fn new(definitions: &'d BTreeMap<String, String>) -> Self {
        let mut entries = Vec::with_capacity(definitions.len());
        let mut by_first_run: HashMap<&'d str, Vec<usize>> = HashMap::new();
        let mut runless = Vec::new();
        for (index, (name, target_id)) in definitions.iter().enumerate() {
            let runs: Vec<&'d str> = identifier_runs(name).collect();
            match runs.first() {
                Some(first) => by_first_run.entry(first).or_default().push(index),
                None => runless.push(index),
            }
            entries.push((name, target_id, runs));
        }
        Self {
            entries,
            by_first_run,
            runless,
        }
    }

    /// Entry indices, ascending, whose first run the body contains (plus
    /// every runless entry): a superset of the definitions the body can
    /// match.
    fn candidates(&self, identifiers: &IdentifierIndex<'_>) -> Vec<usize> {
        if identifiers.tokens.len() < self.entries.len() {
            let mut candidates = self.runless.clone();
            for token in &identifiers.tokens {
                if let Some(indices) = self.by_first_run.get(token) {
                    candidates.extend_from_slice(indices);
                }
            }
            candidates.sort_unstable();
            candidates
        } else {
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, (_, _, runs))| {
                    runs.first()
                        .is_none_or(|first| identifiers.tokens.contains(first))
                })
                .map(|(index, _)| index)
                .collect()
        }
    }
}

/// The maximal runs of ASCII identifier bytes in `name`, in order.
fn identifier_runs(name: &str) -> impl Iterator<Item = &str> {
    name.split(|c: char| !c.is_ascii() || !is_ident_byte(c as u8))
        .filter(|run| !run.is_empty())
}

/// How a language declares names inside a function body, for
/// [`reference_text_by_trigger`].
#[derive(Debug, Clone, Copy)]
pub struct Declarations {
    /// Node kinds whose `name` field declares an item.
    pub kinds: &'static [&'static str],
    /// Words of which at least one stands in every function body that holds a
    /// node of `kinds`. They may stand in other bodies too.
    pub keywords: &'static [&'static str],
}

/// Returns a symbol body's source text with comment and string-literal
/// content removed, for same-file reference-edge matching (issue #134), and
/// with the names that it declares removed (issue #738).
///
/// A declaration `fn go(` is not a call of `go`, so the name of `node` itself
/// and of each node inside it whose kind is in `declaring_kinds` becomes a
/// space too. A computed TypeScript name `[KEY]` is code that runs, so it
/// loses only its bracket: that hides the declared name, brackets included,
/// and keeps the reference to `KEY`.
///
/// Every descendant node (named or anonymous, including tokens inside macro
/// token trees) whose kind appears in `excluded_kinds` is replaced by a single
/// space, so a definition name that occurs only inside a comment, a string
/// literal, or another excluded node can never satisfy
/// [`contains_identifier`] or [`looks_like_call`]. The exclusion list is
/// per-language because Tree-sitter grammars name their comment and literal
/// nodes differently. Output is deterministic: ranges come from one pre-order
/// AST walk that never descends into an excluded node.
#[must_use]
pub fn reference_text(
    node: Node<'_>,
    source: &str,
    excluded_kinds: &[&str],
    declaring_kinds: &[&str],
) -> String {
    let mut excluded_ranges: Vec<(usize, usize)> = Vec::new();
    collect_excluded_ranges(node, excluded_kinds, declaring_kinds, &mut excluded_ranges);
    splice_excluded_ranges(node, source, &excluded_ranges)
}

/// [`reference_text`] for a grammar whose excluded nodes each contain a
/// trigger byte: the same string, found without walking every node.
///
/// Contract (the caller's, checked per language by tests): the text of every
/// node whose kind is in `excluded_kinds` contains at least one byte of
/// `triggers`. Go's comments start with `/`, its string literals with `"` or
/// `` ` ``, and its rune literals with `'`; Rust's comments start with `/`,
/// its string and raw string literals contain `"`, and its char literals `'`.
///
/// Instead of a pre-order walk over the whole body, this scans the body's
/// bytes for triggers and, per trigger not already inside a found range,
/// descends from `node` to that byte with one cursor, stopping at the first
/// excluded node on the way down. That node is exactly the outermost excluded
/// node the walk would have found there (sibling ranges are disjoint, and the
/// walk never descends into an excluded node), and trigger bytes are visited
/// in source order, so the ranges, and the text, are identical.
///
/// A body with a syntax error falls back to the full walk: error recovery
/// can insert a zero-width MISSING literal, which holds no trigger byte. So
/// does a body with a word of [`Declarations::keywords`] after its own name,
/// because it may declare more names.
#[must_use]
pub fn reference_text_by_trigger(
    node: Node<'_>,
    source: &str,
    excluded_kinds: &[&str],
    triggers: &[u8],
    declarations: Declarations,
) -> String {
    let own_name = node.child_by_field_name("name");
    let after_name = own_name.map_or_else(|| node.start_byte(), |name| name.end_byte());
    let may_declare = || {
        identifier_runs(&source[after_name..node.end_byte()])
            .any(|word| declarations.keywords.contains(&word))
    };
    if node.has_error() || may_declare() {
        return reference_text(node, source, excluded_kinds, declarations.kinds);
    }
    let mut excluded_ranges: Vec<(usize, usize)> = Vec::new();
    collect_triggered_excluded_ranges(node, source, excluded_kinds, triggers, &mut excluded_ranges);
    if let Some(name) = own_name {
        // A comment can stand before the name.
        let at = excluded_ranges.partition_point(|&(start, _)| start < name.start_byte());
        excluded_ranges.insert(at, (name.start_byte(), name.end_byte()));
    }
    splice_excluded_ranges(node, source, &excluded_ranges)
}

/// The outermost excluded nodes under `node` that contain a trigger byte, in
/// source order. See [`reference_text_by_trigger`] for why this equals
/// [`collect_excluded_ranges`] under the trigger contract.
fn collect_triggered_excluded_ranges(
    node: Node<'_>,
    source: &str,
    excluded_kinds: &[&str],
    triggers: &[u8],
    excluded_ranges: &mut Vec<(usize, usize)>,
) {
    let mut is_trigger = [false; 256];
    for &byte in triggers {
        is_trigger[usize::from(byte)] = true;
    }
    let start = node.start_byte();
    let end = node.end_byte();
    let mut cursor = node.walk();
    let mut at = start;
    while at < end {
        let Some(offset) = source.as_bytes()[at..end]
            .iter()
            .position(|&byte| is_trigger[usize::from(byte)])
        else {
            break;
        };
        let byte = at + offset;
        at = byte + 1;
        // Descend to `byte`; the cursor starts on `node`, which the walk
        // never classifies itself.
        cursor.reset(node);
        while cursor.goto_first_child_for_byte(byte).is_some() {
            let child = cursor.node();
            if child.start_byte() > byte {
                // `byte` falls between children: no descendant holds it.
                break;
            }
            if excluded_kinds.contains(&child.kind()) {
                excluded_ranges.push((child.start_byte(), child.end_byte()));
                at = at.max(child.end_byte());
                break;
            }
        }
    }
}

/// Copies `node`'s text with each of `excluded_ranges` (ascending, from one
/// of the collectors above) replaced by a single space.
fn splice_excluded_ranges(
    node: Node<'_>,
    source: &str,
    excluded_ranges: &[(usize, usize)],
) -> String {
    let start = node.start_byte();
    let text = &source[start..node.end_byte()];
    if excluded_ranges.is_empty() {
        return text.to_owned();
    }
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for &(range_start, range_end) in excluded_ranges {
        let relative_start = range_start - start;
        let relative_end = range_end - start;
        if relative_start > cursor {
            result.push_str(&text[cursor..relative_start]);
        }
        result.push(' ');
        cursor = cursor.max(relative_end);
    }
    if cursor < text.len() {
        result.push_str(&text[cursor..]);
    }
    result
}

/// Collects the byte ranges that reference matching must not read, in source
/// order: descendant nodes whose kind is excluded, without descending into
/// them, and declared names (see [`reference_text`]).
fn collect_excluded_ranges(
    node: Node<'_>,
    excluded_kinds: &[&str],
    declaring_kinds: &[&str],
    excluded_ranges: &mut Vec<(usize, usize)>,
) {
    // One cursor for the whole subtree: a `node.walk()` per level allocated
    // a fresh cursor stack for every node visited.
    let mut cursor = node.walk();
    collect_excluded_ranges_at(
        &mut cursor,
        true,
        excluded_kinds,
        declaring_kinds,
        excluded_ranges,
    );
}

/// [`collect_excluded_ranges`] for the node `cursor` is on, which declares its
/// `name` when `declares`; leaves `cursor` on that node.
fn collect_excluded_ranges_at(
    cursor: &mut TreeCursor<'_>,
    declares: bool,
    excluded_kinds: &[&str],
    declaring_kinds: &[&str],
    excluded_ranges: &mut Vec<(usize, usize)>,
) {
    for_each_child(cursor, false, |cursor| {
        let child = cursor.node();
        let kind = child.kind();
        let is_declared_name = declares && cursor.field_name() == Some("name");
        let is_computed = kind == "computed_property_name";
        if excluded_kinds.contains(&kind) || (is_declared_name && !is_computed) {
            excluded_ranges.push((child.start_byte(), child.end_byte()));
            return;
        }
        if is_declared_name {
            excluded_ranges.push((child.start_byte(), child.start_byte() + 1));
        }
        collect_excluded_ranges_at(
            cursor,
            declaring_kinds.contains(&kind),
            excluded_kinds,
            declaring_kinds,
            excluded_ranges,
        );
    });
}

/// Visits the children of the node `cursor` is on, in source order, with
/// `cursor` moved onto each child in turn, then moves it back to the node.
///
/// With `named_only` the anonymous children are skipped, so the visit order
/// is exactly [`Node::named_children`]'s; without it, [`Node::children`]'s.
/// Unlike those iterators it needs no cursor of its own, so a recursive walk
/// can thread ONE cursor through a whole subtree instead of allocating a
/// cursor (and its stack) per node. `visit` must leave `cursor` on the child
/// it was given, which a recursive visitor built on this helper does.
pub(crate) fn for_each_child<'tree>(
    cursor: &mut TreeCursor<'tree>,
    named_only: bool,
    mut visit: impl FnMut(&mut TreeCursor<'tree>),
) {
    if !cursor.goto_first_child() {
        return;
    }
    loop {
        let child = cursor.node();
        if !named_only || child.is_named() {
            visit(cursor);
            debug_assert_eq!(cursor.node(), child, "visitor must not move the cursor");
        }
        if !cursor.goto_next_sibling() {
            break;
        }
    }
    cursor.goto_parent();
}

/// Reads the text of a Tree-sitter node as a trimmed, non-empty string.
#[must_use]
pub fn identifier_text(node: Node<'_>, source: &str) -> Option<String> {
    node.utf8_text(source.as_bytes())
        .ok()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

/// Reads the `name` field of a declaration node as trimmed text.
#[must_use]
pub fn node_name(node: Node<'_>, source: &str) -> Option<String> {
    node.child_by_field_name("name")
        .and_then(|n| identifier_text(n, source))
}

/// Collapses runs of whitespace to a single space and trims the ends.
#[must_use]
pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Splits a repo-relative path on `/` and `\`, discarding empty segments.
///
/// Used by per-language module-path helpers to canonicalize path traversal.
#[must_use]
pub fn path_segments(repo_relative_path: &str) -> Vec<String> {
    repo_relative_path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Returns all descendant nodes of the given kind (depth-first, pre-order).
///
/// Stops recursing into a subtree once a matching node is found at that level,
/// so children of a matched node are not collected as additional matches.
#[must_use]
pub fn descendant_kinds<'tree>(node: Node<'tree>, kind: &str) -> Vec<Node<'tree>> {
    let mut found = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == kind {
            found.push(child);
        } else {
            found.extend(descendant_kinds(child, kind));
        }
    }
    found
}

/// Normalizes C-like source by stripping `//` and `/* */` comments, collapsing
/// whitespace, and preserving string and character literal contents.
///
/// Delimiters listed in `raw_delims` are treated as raw-string openers —
/// backslash escapes inside them are passed through unchanged (e.g. Go's
/// backtick raw strings). Pass `&[]` for languages where all quoted delimiters
/// process escapes (TypeScript), or `&['\x60']` for Go (backtick = raw).
#[must_use]
pub fn normalize_c_like_code(code: &str, raw_delims: &[char]) -> String {
    let mut result = String::new();
    let mut pending_space = false;
    let mut last_pushed: Option<char> = None;

    let chars: Vec<char> = code.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let c = chars[i];

        // Line comment: // … \n
        if c == '/' && i + 1 < len && chars[i + 1] == '/' {
            i += 2;
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            pending_space = true;
            continue;
        }

        // Block comment: /* … */
        if c == '/' && i + 1 < len && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < len && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            } else {
                i = len;
            }
            pending_space = true;
            continue;
        }

        // String / character literals: delim opens, matching delim closes.
        if c == '"' || c == '\'' || c == '`' {
            if pending_space {
                pending_space = false;
                let is_current_ident = c.is_alphanumeric() || c == '_';
                let is_last_ident =
                    last_pushed.is_some_and(|last| last.is_alphanumeric() || last == '_');
                if is_current_ident && is_last_ident {
                    result.push(' ');
                }
            }
            let delim = c;
            let raw = raw_delims.contains(&delim);
            result.push(c);
            last_pushed = Some(c);
            i += 1;
            let mut escaped = false;
            while i < len {
                let sc = chars[i];
                result.push(sc);
                last_pushed = Some(sc);
                i += 1;
                if escaped {
                    escaped = false;
                } else if !raw && sc == '\\' {
                    escaped = true;
                } else if sc == delim {
                    break;
                }
            }
            continue;
        }

        if c.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space {
                pending_space = false;
                let is_current_ident = c.is_alphanumeric() || c == '_';
                let is_last_ident =
                    last_pushed.is_some_and(|last| last.is_alphanumeric() || last == '_');
                if is_current_ident && is_last_ident {
                    result.push(' ');
                }
            }
            result.push(c);
            last_pushed = Some(c);
        }
        i += 1;
    }
    result.trim().to_owned()
}

/// Builds a [`SourceSpan`] from a Tree-sitter node's byte, line, and column
/// positions (issue #463).
///
/// Line numbers are 1-based to match editor conventions; columns are 0-based
/// byte offsets from the start of the line (Tree-sitter `Point.column`
/// semantics), which the SCIP exporter declares as
/// `UTF8CodeUnitOffsetFromLineStart`.
#[must_use]
pub fn span(node: Node<'_>) -> SourceSpan {
    SourceSpan {
        start_byte: node.start_byte(),
        end_byte: node.end_byte(),
        start_line: node.start_position().row + 1,
        end_line: node.end_position().row + 1,
        start_column: Some(node.start_position().column),
        end_column: Some(node.end_position().column),
    }
}

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// True when `name` is a non-empty run of identifier bytes only.
fn is_plain_identifier(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_ident_byte)
}

/// The maximal identifier-byte runs of one text, for answering
/// [`contains_identifier`] and [`looks_like_call`] without a substring search.
///
/// For a name made only of identifier bytes, an occurrence flanked by
/// non-identifier bytes is exactly a maximal run equal to the name, and a
/// call occurrence (`name(` at a token start) is exactly such a run followed
/// by `(`. Names containing any other byte (`::`, `.`, non-ASCII) fall back to
/// the substring functions, so every answer is identical to theirs.
struct IdentifierIndex<'text> {
    tokens: HashSet<&'text str>,
    called: HashSet<&'text str>,
}

impl<'text> IdentifierIndex<'text> {
    fn new(text: &'text str) -> Self {
        let bytes = text.as_bytes();
        let mut tokens = HashSet::new();
        let mut called = HashSet::new();
        let mut index = 0;
        while index < bytes.len() {
            if !is_ident_byte(bytes[index]) {
                index += 1;
                continue;
            }
            let start = index;
            while index < bytes.len() && is_ident_byte(bytes[index]) {
                index += 1;
            }
            // Both ends are ASCII bytes or the text bounds, so the slice is
            // on char boundaries.
            let token = &text[start..index];
            tokens.insert(token);
            if bytes.get(index) == Some(&b'(') {
                called.insert(token);
            }
        }
        Self { tokens, called }
    }

    /// Same answer as [`contains_identifier`] on the indexed text.
    ///
    /// Every identifier run inside a matching occurrence of `name` is a
    /// maximal run of the text: interior runs are flanked by the name's own
    /// non-identifier bytes, and the outer runs by the token-boundary check.
    /// So a name with any run missing from the index cannot match, which
    /// settles most path-qualified names (`module::Type::method`) without a
    /// substring search.
    #[cfg(test)]
    fn contains_identifier(&self, text: &str, name: &str) -> bool {
        if is_plain_identifier(name) {
            return self.tokens.contains(name);
        }
        let every_run_present = name
            .split(|c: char| !c.is_ascii() || !is_ident_byte(c as u8))
            .filter(|run| !run.is_empty())
            .all(|run| self.tokens.contains(run));
        every_run_present && contains_identifier(text, name)
    }

    /// Same answer as [`contains_identifier`] on the indexed text, given
    /// `runs`, the [`identifier_runs`] of `name`.
    fn contains_identifier_runs(&self, text: &str, name: &str, runs: &[&str]) -> bool {
        if let [only] = runs
            && only.len() == name.len()
        {
            // A single run spanning the whole name: a plain identifier.
            return self.tokens.contains(name);
        }
        runs.iter().all(|run| self.tokens.contains(run)) && contains_identifier(text, name)
    }

    /// Same answer as [`looks_like_call`] on the indexed text.
    fn looks_like_call(&self, text: &str, name: &str) -> bool {
        let simple_name = name.rsplit("::").next().unwrap_or(name);
        let simple_name = simple_name.rsplit('.').next().unwrap_or(simple_name);
        if is_plain_identifier(simple_name) {
            self.called.contains(simple_name)
        } else {
            looks_like_call(text, name)
        }
    }
}

/// True when `text` invokes `name` — i.e. the (possibly path-qualified) simple
/// name is immediately followed by `(`, as a direct call `name(`, an associated
/// call `::name(`, or a method call `.name(`.
///
/// The occurrence must start at an identifier token boundary, so `run(` inside
/// `prerun(` never classifies a mention of `run` as a call (issue #134).
#[must_use]
pub fn looks_like_call(text: &str, name: &str) -> bool {
    let simple_name = name.rsplit("::").next().unwrap_or(name);
    let simple_name = simple_name.rsplit('.').next().unwrap_or(simple_name);
    if simple_name.is_empty() {
        return false;
    }
    let needle = format!("{simple_name}(");
    let bytes = text.as_bytes();
    text.match_indices(&needle)
        .any(|(idx, _)| idx == 0 || !is_ident_byte(bytes[idx - 1]))
}

/// True when `name` occurs in `text` as a standalone identifier.
///
/// Each occurrence must not be flanked by identifier characters. Avoids substring
/// false positives such as `Error` matching inside `ParseError`.
#[must_use]
pub fn contains_identifier(text: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let nlen = name.len();
    // `match_indices` yields byte offsets at valid char boundaries, so no manual
    // slicing can split a multi-byte UTF-8 character (Unicode identifiers would
    // otherwise panic during a scan). A non-identifier flanking byte — including
    // any UTF-8 continuation/lead byte — counts as a token boundary.
    text.match_indices(name).any(|(idx, _)| {
        let before_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let end = idx + nlen;
        let after_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
        before_ok && after_ok
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_with(language: &tree_sitter::Language, source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(language).expect("grammar loads");
        parser.parse(source, None).expect("source parses")
    }

    /// The probe before subtree pruning: visits every node of the tree.
    /// Kept as the oracle for `pruned_depth_probe_matches_the_full_walk`.
    fn syntax_depth_exceeds_full_walk(root: Node<'_>, limit: usize) -> bool {
        let mut cursor = root.walk();
        let mut depth = 0_usize;
        loop {
            if cursor.goto_first_child() {
                depth += 1;
                if depth > limit {
                    return true;
                }
                continue;
            }
            loop {
                if depth == 0 {
                    return false;
                }
                if cursor.goto_next_sibling() {
                    break;
                }
                cursor.goto_parent();
                depth -= 1;
            }
        }
    }

    fn recursive_depth(node: Node<'_>) -> usize {
        let mut cursor = node.walk();
        node.children(&mut cursor)
            .map(|child| 1 + recursive_depth(child))
            .max()
            .unwrap_or(0)
    }

    /// The iterative probe agrees with a straightforward recursive depth
    /// count, exactly at the boundary.
    #[test]
    fn syntax_depth_exceeds_matches_recursive_depth_at_the_boundary() {
        for source in [
            "",
            "fn f() {}",
            "mod a { fn f() { let x = (1 + 2) * g(h(3)); } }",
        ] {
            let tree = parse_with(&tree_sitter_rust::LANGUAGE.into(), source);
            let depth = recursive_depth(tree.root_node());
            assert!(!syntax_depth_exceeds(tree.root_node(), depth), "{source:?}");
            if depth > 0 {
                assert!(
                    syntax_depth_exceeds(tree.root_node(), depth - 1),
                    "{source:?}"
                );
            }
        }
    }

    /// Deepest visible-node level below `root`, iteratively (the deep shapes
    /// overflow a recursive count).
    fn max_syntax_depth(root: Node<'_>) -> usize {
        let mut cursor = root.walk();
        let (mut depth, mut deepest) = (0_usize, 0_usize);
        loop {
            if cursor.goto_first_child() {
                depth += 1;
                deepest = deepest.max(depth);
                continue;
            }
            loop {
                if depth == 0 {
                    return deepest;
                }
                if cursor.goto_next_sibling() {
                    break;
                }
                cursor.goto_parent();
                depth -= 1;
            }
        }
    }

    /// The pruned probe agrees with the full walk with the tree's root as
    /// probe root at every limit from 0 to one past its depth, and with every
    /// other node as probe root at the limits around its own depth (and 0, 1
    /// and half of it).
    fn assert_pruned_probe_matches(root: Node<'_>, what: &str) {
        let mut cursor = root.walk();
        loop {
            let node = cursor.node();
            let deepest = max_syntax_depth(node);
            assert!(
                !syntax_depth_exceeds(node, deepest),
                "{what}: {} at {:?} fits its own depth {deepest}",
                node.kind(),
                node.byte_range()
            );
            let limits: Vec<usize> = if node == root {
                (0..=deepest + 1).collect()
            } else {
                vec![
                    0,
                    1,
                    deepest / 2,
                    deepest.saturating_sub(1),
                    deepest,
                    deepest + 1,
                ]
            };
            for limit in limits {
                assert_eq!(
                    syntax_depth_exceeds(node, limit),
                    syntax_depth_exceeds_full_walk(node, limit),
                    "{what}: {} at {:?}, limit {limit}, depth {deepest}",
                    node.kind(),
                    node.byte_range()
                );
            }
            if cursor.goto_first_child() {
                continue;
            }
            loop {
                if cursor.goto_next_sibling() {
                    break;
                }
                if !cursor.goto_parent() {
                    return;
                }
            }
        }
    }

    /// Pruning by descendant count never changes the answer: the pruned probe
    /// and the full walk agree on every deep shape (each language, around and
    /// past the inline limit) and on real Rust, TypeScript, Python and Go
    /// sources, rooted at every node, at every limit up to one past the
    /// depth.
    #[test]
    fn pruned_depth_probe_matches_the_full_walk() {
        for (language, path, shape) in deep_shapes() {
            for n in [1, 2, 3, 7, 40, INLINE_SYNTAX_DEPTH / 2, INLINE_SYNTAX_DEPTH] {
                let tree = parse_with(&language, &shape(n));
                assert_pruned_probe_matches(tree.root_node(), &format!("{path} shape n={n}"));
            }
        }
        let real_sources: [(tree_sitter::Language, &str); 5] = [
            (tree_sitter_rust::LANGUAGE.into(), include_str!("common.rs")),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                include_str!("../../tests/fixtures/coverage_mixed/web.ts"),
            ),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                include_str!("../../tests/fixtures/typescript_basic_shifted/src/widget.ts"),
            ),
            (
                tree_sitter_python::LANGUAGE.into(),
                include_str!("../../tests/fixtures/coverage_mixed/app.py"),
            ),
            (
                tree_sitter_go::LANGUAGE.into(),
                include_str!("../../tests/fixtures/coverage_mixed/main.go"),
            ),
        ];
        for (index, (language, source)) in real_sources.iter().enumerate() {
            let tree = parse_with(language, source);
            assert_pruned_probe_matches(tree.root_node(), &format!("real source {index}"));
        }
    }

    /// The probe itself is iterative: a 200 000-level tree (which overflows
    /// any recursive walk) is classified without touching the stack depth.
    #[test]
    fn syntax_depth_probe_survives_pathological_nesting() {
        let source = format!("fn f() {{ {} }}", vec!["1"; 200_000].join(" + "));
        let tree = parse_with(&tree_sitter_rust::LANGUAGE.into(), &source);
        assert!(syntax_depth_exceeds(tree.root_node(), MAX_SYNTAX_DEPTH));
    }

    /// Nesting shapes that used to overflow the recursive extractors, by
    /// language, each as `(language grammar, repo path, generator)`.
    /// One nesting shape: grammar, repo path, and a generator of depth `n`.
    type DeepShape = (tree_sitter::Language, &'static str, fn(usize) -> String);

    fn deep_shapes() -> Vec<DeepShape> {
        vec![
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("fn f() -> u64 {{ {} }}", vec!["1"; n].join(" + "))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("fn f() {}{}", "{".repeat(n), "}".repeat(n))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("fn f() {{ x{}; }}", ".a()".repeat(n))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("{}{}", "mod a {".repeat(n), "}".repeat(n))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("fn f() {{ let x = {}1; }}", "||".repeat(n))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("use {}b{};", "a::{".repeat(n), "}".repeat(n))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("{}{}", "fn f() {".repeat(n), "}".repeat(n))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("{}{}", "fn f() { impl A { ".repeat(n), "} }".repeat(n))
            }),
            (tree_sitter_rust::LANGUAGE.into(), "a.rs", |n| {
                format!("{}{}", "trait T { fn f() { ".repeat(n), "} }".repeat(n))
            }),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "a.ts",
                |n| format!("{}{}", "class A { m() { ".repeat(n), "} }".repeat(n)),
            ),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "a.ts",
                |n| format!("{}{}", "namespace N { ".repeat(n), "}".repeat(n)),
            ),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "a.ts",
                |n| format!("{}{}", "function f() {".repeat(n), "}".repeat(n)),
            ),
            (tree_sitter_go::LANGUAGE.into(), "a.go", |n| {
                format!(
                    "package m\nvar x = {}{}",
                    "func(){".repeat(n),
                    "}".repeat(n)
                )
            }),
            // Python's indentation scanner bounds block nesting, so the deep
            // shapes are expressions: nested lambdas and nested lists.
            (tree_sitter_python::LANGUAGE.into(), "a.py", |n| {
                format!("x = {}1\n", "lambda: ".repeat(n))
            }),
            (tree_sitter_python::LANGUAGE.into(), "a.py", |n| {
                format!("def f():\n    return {}{}\n", "[".repeat(n), "]".repeat(n))
            }),
        ]
    }

    /// Largest `n` whose `shape(n)` tree stays within `limit` (depth is
    /// monotone in `n`), plus that input and the one a step deeper.
    fn boundary_inputs(
        language: &tree_sitter::Language,
        shape: fn(usize) -> String,
        limit: usize,
    ) -> (String, String) {
        let fits = |n: usize| {
            let tree = parse_with(language, &shape(n));
            !syntax_depth_exceeds(tree.root_node(), limit)
        };
        let (mut lo, mut hi) = (1_usize, 4 * limit);
        assert!(
            fits(lo) && !fits(hi),
            "shape must straddle the {limit} limit: {:?}",
            &shape(1)[..shape(1).len().min(40)]
        );
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if fits(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (shape(lo), shape(hi))
    }

    /// Extracts `source` as `path` on a fresh 2 MiB-stack thread (the
    /// smallest stack Rust gives a spawned thread), reporting an overflow as
    /// a test failure naming the shape rather than aborting the test binary.
    fn extract_on_small_stack(
        path: &'static str,
        source: String,
    ) -> std::result::Result<(), String> {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let file = crate::fs::SourceFile {
                    path: std::path::PathBuf::from(path),
                    repo_relative_path: path.to_owned(),
                };
                let mut graph = Graph::default();
                crate::parser::extract_source_text(
                    &file,
                    &source,
                    "file:test",
                    "repo:test",
                    &mut graph,
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
            })
            .expect("spawn small-stack thread")
            .join()
            .expect("extraction thread panicked")
    }

    /// The limits are SAFE, not just present. For every shape that used to
    /// overflow: the deepest input walked INLINE fits a 2 MiB stack, the
    /// deepest input walked at all fits (on the dedicated deep-syntax
    /// thread), and one level past [`MAX_SYNTAX_DEPTH`] is refused, never
    /// walked — in whatever profile the tests run, including unoptimized
    /// debug, where frames are largest.
    #[test]
    fn syntax_depth_limits_are_safe_for_every_extractor_on_a_small_stack() {
        for (index, (language, path, shape)) in deep_shapes().into_iter().enumerate() {
            let (inline_deepest, _) = boundary_inputs(&language, shape, INLINE_SYNTAX_DEPTH);
            assert_eq!(
                extract_on_small_stack(path, inline_deepest),
                Ok(()),
                "shape {index} ({path}) at the inline limit must extract"
            );
            let (deepest, beyond) = boundary_inputs(&language, shape, MAX_SYNTAX_DEPTH);
            assert_eq!(
                extract_on_small_stack(path, deepest),
                Ok(()),
                "shape {index} ({path}) at the hard limit must extract"
            );
            let refused = extract_on_small_stack(path, beyond)
                .expect_err("one level past the hard limit must be refused");
            assert!(
                refused.contains("nests deeper than"),
                "shape {index}: {refused}"
            );
        }
    }

    /// The longest name under the definition [`inherited_text_exceeds`] documents,
    /// computed without skipping anything.
    fn longest_name(node: Node<'_>, outer: usize, longest: &mut usize) {
        if is_name(node) {
            *longest = (*longest).max(outer + node.byte_range().len());
        }
        let fields = scope_name_fields(node);
        let scope = fields
            .iter()
            .filter_map(|field| node.child_by_field_name(field))
            .fold(outer, |sum, name| sum + name.byte_range().len());
        *longest = (*longest).max(scope);
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                if !cursor.field_name().is_some_and(|f| fields.contains(&f)) {
                    longest_name(cursor.node(), scope, longest);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// The skipping probe agrees with the definition at every limit around the
    /// true maximum, in every grammar.
    #[test]
    fn name_length_probe_finds_exactly_the_longest_name() {
        let rust = || tree_sitter_rust::LANGUAGE.into();
        let sources: Vec<(tree_sitter::Language, &str, usize)> = vec![
            (rust(), "fn abc() {}", 3),
            (rust(), "mod ab { mod cd { fn efg() {} } fn h() {} }", 7),
            (rust(), "impl Trait for Type<Arg> { fn abc(&self) {} }", 17),
            (rust(), "use aa::bb::{cc::{dd, e}, ffffffffff};", 16),
            (rust(), "use aaaa::bbbb as c;", 10),
            (rust(), "fn f(x: Looooong) {}", 9),
            (
                rust(),
                "fn f() { x::yyyyyy(\"a long string is not a name\"); }",
                10,
            ),
            (
                tree_sitter_python::LANGUAGE.into(),
                "from aaa.bbb import c\nclass Dd:\n  def eeeeee(self): pass\n",
                12,
            ),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "namespace Aa { class Bbb { ccc() { return dd; } } }",
                10,
            ),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "const { aaa, bbb, ccc, ddd } = require('eeeeeeeeeeeeeee');",
                7,
            ),
            (
                tree_sitter_go::LANGUAGE.into(),
                "package m\nfunc (r *Receiver) Close() { abc() }\n",
                13,
            ),
            // Real files: only the agreement is pinned, not the value.
            (
                rust(),
                include_str!("../../tests/fixtures/coverage_mixed/src/lib.rs"),
                0,
            ),
            (
                tree_sitter_python::LANGUAGE.into(),
                include_str!("../../tests/fixtures/coverage_mixed/app.py"),
                0,
            ),
            (rust(), include_str!("common.rs"), 0),
        ];
        for (language, source, expected) in sources {
            let tree = parse_with(&language, source);
            let mut longest = 0;
            longest_name(tree.root_node(), 0, &mut longest);
            let shown = &source[..source.len().min(60)];
            if expected > 0 {
                assert_eq!(longest, expected, "definition for {shown:?}");
            }
            for limit in 0..longest + 3 {
                assert_eq!(
                    inherited_text_exceeds(
                        tree.root_node(),
                        InheritedTextLimits {
                            name: limit,
                            gates: 0
                        },
                        no_gates
                    ),
                    longest > limit,
                    "limit {limit} for {shown:?}"
                );
            }
        }
    }

    #[test]
    fn name_length_probe_survives_pathological_nesting() {
        let source = format!("fn f() {{ {} }}", vec!["1"; 200_000].join(" + "));
        let tree = parse_with(&tree_sitter_rust::LANGUAGE.into(), &source);
        assert!(!inherited_text_exceeds(
            tree.root_node(),
            INHERITED_TEXT_LIMITS,
            no_gates
        ));
    }

    #[test]
    fn a_name_at_the_limit_is_extracted_and_one_byte_more_is_refused() {
        let source = |bytes: usize| format!("mod aa {{ fn {}() {{}} }}", "b".repeat(bytes - 2));
        assert_eq!(
            extract_on_small_stack("a.rs", source(MAX_NAME_BYTES)),
            Ok(())
        );
        let refused = extract_on_small_stack("a.rs", source(MAX_NAME_BYTES + 1))
            .expect_err("one byte past the limit must be refused");
        assert!(refused.contains("is too long"), "{refused}");
    }

    #[test]
    fn contains_identifier_requires_token_boundaries() {
        // Whole-identifier matches are accepted, including qualified paths.
        assert!(contains_identifier("let x: Error = make();", "Error"));
        assert!(contains_identifier("foo::Error::new()", "Error"));
        assert!(contains_identifier("-> Widget {", "Widget"));
        // Substrings of a larger identifier are rejected.
        assert!(!contains_identifier("let e: ParseError = x;", "Error"));
        assert!(!contains_identifier("Errorhandler::run()", "Error"));
        assert!(!contains_identifier("my_widget", "widget"));
        // A multi-byte Unicode identifier appearing only inside a larger
        // identifier must be rejected without panicking on a char boundary.
        assert!(!contains_identifier("xéx", "é"));
        assert!(contains_identifier("call(é)", "é"));
    }

    /// Deterministic xorshift stream; no external crate needed.
    fn next_random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn random_text(state: &mut u64, alphabet: &[&str], max_len: u64) -> String {
        let len = next_random(state) % (max_len + 1);
        (0..len)
            .map(|_| {
                let pick = usize::try_from(next_random(state) % alphabet.len() as u64)
                    .expect("alphabet index fits usize");
                alphabet[pick]
            })
            .collect()
    }

    #[test]
    fn identifier_index_agrees_with_substring_matchers() {
        // The index must give byte-for-byte the same verdicts as the substring
        // functions it replaces in `emit_reference_edges`, for plain names,
        // path-qualified names, dotted names, and non-ASCII names alike.
        let text_alphabet = [
            "a", "b", "ab", "_", "1", "(", ")", " ", "::", ":", ".", "é", "x", "\n", "{",
        ];
        let name_alphabet = ["a", "b", "_", "1", "::", ":", ".", "é", "x", "("];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let (mut contained, mut called) = (0_usize, 0_usize);
        for _ in 0..4_000 {
            let text = random_text(&mut state, &text_alphabet, 24);
            let index = IdentifierIndex::new(&text);
            for _ in 0..16 {
                let name = random_text(&mut state, &name_alphabet, 5);
                assert_eq!(
                    index.contains_identifier(&text, &name),
                    contains_identifier(&text, &name),
                    "contains_identifier({text:?}, {name:?})"
                );
                assert_eq!(
                    index.looks_like_call(&text, &name),
                    looks_like_call(&text, &name),
                    "looks_like_call({text:?}, {name:?})"
                );
                contained += usize::from(contains_identifier(&text, &name));
                called += usize::from(looks_like_call(&text, &name));
            }
        }
        // Guard against a vacuous sample: both verdicts must occur often.
        assert!(contained > 1_000 && called > 250, "{contained} {called}");
    }

    /// The pre-index `emit_reference_edges`: probes every definition for
    /// every body. Kept as the oracle for the keyed candidate selection.
    fn emit_reference_edges_unkeyed(
        graph: &mut Graph,
        definitions: &BTreeMap<String, String>,
        bodies: &[SymbolBody],
        suppressed_calls: &BTreeSet<(String, String)>,
        shadowed_names: &BTreeMap<String, Vec<String>>,
    ) {
        for body in bodies {
            let shadowed = shadowed_names.get(&body.id);
            let identifiers = IdentifierIndex::new(&body.text);
            for (name, target_id) in definitions {
                if body.id == *target_id
                    || name == &body.name
                    || !identifiers.contains_identifier(&body.text, name)
                {
                    continue;
                }
                if !name.contains("::")
                    && shadowed.is_some_and(|names| names.iter().any(|simple| simple == name))
                {
                    continue;
                }
                let label = if identifiers.looks_like_call(&body.text, name) {
                    if suppressed_calls.contains(&(body.id.clone(), last_segment(name).to_owned()))
                    {
                        continue;
                    }
                    (EdgeLabel::Calls, "calls")
                } else {
                    (EdgeLabel::References, "references")
                };
                add_graph_edge(
                    graph,
                    label.0,
                    body.id.clone(),
                    target_id.clone(),
                    format!("{} {} {name}", body.name, label.1),
                );
            }
        }
    }

    #[test]
    fn keyed_reference_edges_match_the_unkeyed_scan() {
        // Random files: definition names drawn from plain, path-qualified,
        // dotted, symbol-only and non-ASCII shapes; bodies sized both below
        // and above the definition count so both candidate strategies run.
        // The edge records must match the full scan in content AND push order.
        let name_alphabet = ["a", "b", "_", "1", "::", ".", "é", "x", "Ty"];
        let text_alphabet = [
            "a", "b", "ab", "_", "1", "(", ")", " ", "::", ".", "é", "x", "Ty", "\n", "{",
        ];
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut edges = 0_usize;
        for file in 0..600 {
            let mut definitions = BTreeMap::new();
            let definition_count = next_random(&mut state) % 24;
            for ordinal in 0..definition_count {
                let name = random_text(&mut state, &name_alphabet, 4);
                definitions.insert(name, format!("def-{file}-{ordinal}"));
            }
            let names: Vec<String> = definitions.keys().cloned().collect();
            let mut bodies = Vec::new();
            let mut suppressed_calls = BTreeSet::new();
            let mut shadowed_names = BTreeMap::new();
            for ordinal in 0..(next_random(&mut state) % 6) {
                // Some bodies are definitions themselves (self-edge guard).
                let (id, name) = match names.get(usize::try_from(ordinal).expect("small")) {
                    Some(name) if ordinal % 2 == 0 => (definitions[name].clone(), name.clone()),
                    _ => (format!("body-{file}-{ordinal}"), format!("body{ordinal}")),
                };
                let max_len = if ordinal % 3 == 0 { 200 } else { 12 };
                let text = random_text(&mut state, &text_alphabet, max_len);
                if let Some(name) = names.first() {
                    suppressed_calls.insert((id.clone(), name.clone()));
                }
                if let Some(name) = names.last() {
                    shadowed_names.insert(id.clone(), vec![name.clone()]);
                }
                bodies.push(SymbolBody { id, name, text });
            }
            let mut keyed = Graph::new();
            emit_reference_edges(
                &mut keyed,
                &definitions,
                &bodies,
                &BTreeSet::new(),
                &suppressed_calls,
                &shadowed_names,
            );
            let mut unkeyed = Graph::new();
            emit_reference_edges_unkeyed(
                &mut unkeyed,
                &definitions,
                &bodies,
                &suppressed_calls,
                &shadowed_names,
            );
            assert_eq!(keyed.records(), unkeyed.records(), "file {file}");
            edges += keyed.records().len();
        }
        // Guard against a vacuous sample.
        assert!(edges > 1_000, "{edges}");
    }

    #[test]
    fn identifier_index_handles_known_edge_cases() {
        let text = "prerun(); let e: ParseError = x; Type::assoc(é) obj.method()";
        let index = IdentifierIndex::new(text);
        for name in [
            "run",
            "prerun",
            "Error",
            "ParseError",
            "assoc",
            "Type::assoc",
            "method",
            "obj.method",
            "é",
            "",
            "x",
            "e",
            "Type::other",
            "Other::assoc",
            "::assoc",
            "assoc(é",
            "ype::assoc",
        ] {
            assert_eq!(
                index.contains_identifier(text, name),
                contains_identifier(text, name),
                "contains_identifier {name:?}"
            );
            assert_eq!(
                index.looks_like_call(text, name),
                looks_like_call(text, name),
                "looks_like_call {name:?}"
            );
        }
    }

    #[test]
    fn looks_like_call_detects_dotted_and_pathed_invocations() {
        assert!(looks_like_call("foo()", "foo"));
        assert!(looks_like_call("obj.method()", "method"));
        assert!(looks_like_call("Type::assoc()", "assoc"));
        assert!(looks_like_call("pkg.mod.func()", "func"));
        assert!(!looks_like_call("let x = foo;", "foo"));
    }

    #[test]
    fn looks_like_call_requires_identifier_boundary() {
        // `run(` inside `prerun(` must not classify `run` as called (issue #134).
        assert!(!looks_like_call("prerun()", "run"));
        assert!(!looks_like_call("let x = run; prerun()", "run"));
        assert!(looks_like_call("let x = prerun; run()", "run"));
        assert!(looks_like_call("(run())", "run"));
        assert!(!looks_like_call("anything", ""));
    }

    #[test]
    fn span_records_zero_based_byte_offset_columns() {
        // Issue #463: columns are zero-based byte offsets from the start of
        // the line (Tree-sitter `Point.column` semantics), matching the SCIP
        // `UTF8CodeUnitOffsetFromLineStart` position encoding.
        let source = "fn top() {}\n    fn indented() {}\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .expect("rust grammar loads");
        let tree = parser.parse(source, None).expect("source parses");
        let root = tree.root_node();
        let mut cursor = root.walk();
        let items: Vec<tree_sitter::Node<'_>> = root
            .children(&mut cursor)
            .filter(|node| node.kind() == "function_item")
            .collect();
        assert_eq!(items.len(), 2);

        let top = span(items[0]);
        assert_eq!(top.start_line, 1);
        assert_eq!(top.start_column, Some(0));
        assert_eq!(top.end_line, 1);
        assert_eq!(top.end_column, Some("fn top() {}".len()));

        let indented = span(items[1]);
        assert_eq!(indented.start_line, 2);
        assert_eq!(indented.start_column, Some(4));
        assert_eq!(indented.end_line, 2);
        assert_eq!(indented.end_column, Some(4 + "fn indented() {}".len()));
    }

    /// Preorder of every node under `node` through the allocating iterators
    /// (`named_children` when `named_only`, else `children`): the reference
    /// [`for_each_child`] must reproduce.
    fn reference_preorder<'t>(node: Node<'t>, named_only: bool, out: &mut Vec<Node<'t>>) {
        out.push(node);
        let mut cursor = node.walk();
        let children: Vec<Node<'t>> = if named_only {
            node.named_children(&mut cursor).collect()
        } else {
            node.children(&mut cursor).collect()
        };
        for child in children {
            reference_preorder(child, named_only, out);
        }
    }

    /// The same preorder, threading ONE cursor through the whole walk.
    fn one_cursor_preorder<'t>(
        cursor: &mut TreeCursor<'t>,
        named_only: bool,
        out: &mut Vec<Node<'t>>,
    ) {
        out.push(cursor.node());
        for_each_child(cursor, named_only, |cursor| {
            one_cursor_preorder(cursor, named_only, out);
        });
    }

    #[test]
    fn one_cursor_walk_matches_the_child_iterators() {
        // Comments (named extras), anonymous punctuation, nested scopes, an
        // empty body, a macro token tree and a syntax error: every shape whose
        // children the recursive extractor walks visit.
        let samples: [(tree_sitter::Language, &str); 4] = [
            (
                tree_sitter_rust::LANGUAGE.into(),
                "// c\nmod m { /* b */ fn f(a: u8) -> u8 { let x = g(a, |y| y + 1); \
                 if x > 0 && a < 2 { m!(x) } else { {} } } impl T for S { fn h(&self) {} } }\n\
                 fn broken( { let = ; }\n",
            ),
            (
                tree_sitter_python::LANGUAGE.into(),
                "# c\nclass A:\n    def f(self, x):\n        return [y for y in x if y]  # t\n",
            ),
            (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "// c\nclass A { f(x: number): number { return x ? g(x) : 0; } }\n",
            ),
            (
                tree_sitter_go::LANGUAGE.into(),
                "package p\n// c\nfunc f(x int) int { if x > 0 { return g(x) }; return 0 }\n",
            ),
        ];
        for (language, source) in samples {
            let tree = parse_with(&language, source);
            for named_only in [false, true] {
                let mut expected = Vec::new();
                reference_preorder(tree.root_node(), named_only, &mut expected);
                let mut actual = Vec::new();
                let mut cursor = tree.root_node().walk();
                one_cursor_preorder(&mut cursor, named_only, &mut actual);
                assert_eq!(
                    actual, expected,
                    "named_only={named_only} source={source:?}"
                );
                assert_eq!(cursor.node(), tree.root_node(), "cursor is restored");
                assert!(expected.len() > 10, "sample exercises a real tree");
            }
        }
    }

    /// The excluded nodes inside `node`, without any declared name.
    fn walked_excluded_ranges(node: Node<'_>, excluded_kinds: &[&str]) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        collect_excluded_ranges_at(&mut node.walk(), false, excluded_kinds, &[], &mut ranges);
        ranges
    }

    /// Every node of `tree` (each one a possible body root), compared between
    /// the full walk and the trigger-byte descent. Returns how many excluded
    /// ranges the walk found, so callers can assert the sample exercised them.
    fn assert_triggered_matches_walk_at_every_node(
        tree: &tree_sitter::Tree,
        source: &str,
        excluded_kinds: &[&str],
        triggers: &[u8],
        declarations: Declarations,
    ) -> usize {
        let mut nodes = Vec::new();
        reference_preorder(tree.root_node(), false, &mut nodes);
        nodes.push(tree.root_node());
        let mut excluded = 0;
        for node in nodes {
            assert_triggered_matches_walk(node, source, excluded_kinds, triggers, declarations);
            excluded += walked_excluded_ranges(node, excluded_kinds).len();
        }
        excluded
    }

    fn assert_triggered_matches_walk(
        node: Node<'_>,
        source: &str,
        excluded_kinds: &[&str],
        triggers: &[u8],
        declarations: Declarations,
    ) {
        if !node.has_error() {
            // The descent itself, not only the guarded public entry point.
            let mut descended = Vec::new();
            collect_triggered_excluded_ranges(
                node,
                source,
                excluded_kinds,
                triggers,
                &mut descended,
            );
            assert_eq!(
                descended,
                walked_excluded_ranges(node, excluded_kinds),
                "ranges for {:?}",
                node.kind()
            );
        }
        // The keyword contract covers whole files and function bodies, not the
        // inside of a declaration, such as the variants of an `enum`.
        if matches!(
            node.kind(),
            "source_file" | "function_item" | "function_declaration" | "method_declaration"
        ) {
            assert_eq!(
                reference_text_by_trigger(node, source, excluded_kinds, triggers, declarations),
                reference_text(node, source, excluded_kinds, declarations.kinds),
                "text for {:?} at {}",
                node.kind(),
                node.start_byte()
            );
        }
    }

    /// The trigger contract itself: every excluded node's text holds a
    /// trigger byte.
    fn assert_every_excluded_node_holds_a_trigger(
        tree: &tree_sitter::Tree,
        source: &str,
        excluded_kinds: &[&str],
        triggers: &[u8],
    ) {
        let mut nodes = Vec::new();
        reference_preorder(tree.root_node(), false, &mut nodes);
        for node in nodes {
            if excluded_kinds.contains(&node.kind()) && !node.has_error() {
                let text = &source.as_bytes()[node.start_byte()..node.end_byte()];
                assert!(
                    text.iter().any(|byte| triggers.contains(byte)),
                    "{:?} node {:?} holds no trigger byte",
                    node.kind(),
                    String::from_utf8_lossy(text)
                );
            }
        }
    }

    const GO_TRIGGER_SAMPLES: [&str; 4] = [
        "package p\n\n// lead comment names g\nfunc f(x int) int {\n\
         \ty := x / 2 // halve, call g(x)\n\
         \ts := \"g(x) \\\" not a call\" + `raw g(x)\n multi` + string('g')\n\
         \t/* block g(x) */ r := '\\''\n\
         \tb := []byte(\"\")\n\
         \treturn g(y) + len(s) + int(r) + len(b) + h(func() int { return 1 /* g */ })\n}\n\
         func (w *W) M() string { return fmt.Sprintf(\"%d/%s\", 1, `a/b`) }\n\
         var v = map[string]rune{\"k\": 'v'}\n",
        "package p\nfunc /* c */ f(x interface{ G(int) error }) { type T struct{ a int }; _ = T{} }\n\
         func (w W) M() { type I = interface{ H() }; var i I; i.H() }\n",
        "package p\nfunc empty() {}\nfunc slashes(a, b int) int { return a / b / (a/b) }\n",
        // Syntax errors: unterminated literals and a broken body.
        "package p\nfunc broken(x int) { s := \"unterminated\n y := `raw\n}\nfunc ok() { g(\"x\") }\n",
    ];

    const RUST_TRIGGER_SAMPLES: [&str; 4] = [
        "// lead g()\n/// doc g()\nfn f<'a>(x: &'a str) -> u8 {\n\
         \x20   let y = 4 / 2; // halve, g()\n\
         \x20   let s = \"g() \\\" not a call\"; let r = r#\"raw \"g()\" \"#; let b = b\"g()\";\n\
         \x20   let c = 'g'; let q = '\\''; let bc = b'/'; /* block /* nested */ g() */\n\
         \x20   println!(\"{} {}\", g(), 'x'); m!(a / b, \"s\", 'c', // in tokens\n);\n\
         \x20   h(|z| z / 2) + y as u8 + c as u8 + q as u8 + bc\n}\n\
         impl<'b> T for S<'b> { fn m(&self) -> &'b str { \"/\" } }\n",
        "fn /* c */ f() { struct P(u8); enum E { A(u8), B }\n\
         \x20   impl P { const K: u8 = 1; fn g(&self) { g(\"x\") } } trait T { type O; fn h(); }\n\
         \x20   macro_rules! m { () => { g() } } let c: fn(u8) = i; c(1) }\n\
         fn plain<T>(x: T) { g(x) }\n",
        "fn empty() {}\nfn slashes(a: u8, b: u8) -> u8 { a / b / (a / b) }\n",
        "fn broken() { let s = \"unterminated;\n let c = '; }\nfn ok() { g(\"x\") }\n",
    ];

    #[test]
    fn triggered_reference_text_matches_the_walk_in_go() {
        let language: tree_sitter::Language = tree_sitter_go::LANGUAGE.into();
        let kinds = super::super::go::REFERENCE_EXCLUDED_KINDS;
        let triggers = super::super::go::REFERENCE_TRIGGER_BYTES;
        let declarations = super::super::go::DECLARATIONS;
        let mut excluded = 0;
        for source in GO_TRIGGER_SAMPLES {
            let tree = parse_with(&language, source);
            assert_every_excluded_node_holds_a_trigger(&tree, source, kinds, triggers);
            excluded += assert_triggered_matches_walk_at_every_node(
                &tree,
                source,
                kinds,
                triggers,
                declarations,
            );
        }
        assert!(
            excluded > 20,
            "samples exercise every excluded kind ({excluded})"
        );
        for fixture in [
            "tests/fixtures/go_basic/widget/widget.go",
            "tests/fixtures/go_basic/widget/widget_test.go",
            "tests/fixtures/coverage_mixed/main.go",
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture);
            let source = std::fs::read_to_string(&path).expect("fixture is readable");
            let tree = parse_with(&language, &source);
            assert_every_excluded_node_holds_a_trigger(&tree, &source, kinds, triggers);
            assert_triggered_matches_walk_at_every_node(
                &tree,
                &source,
                kinds,
                triggers,
                declarations,
            );
        }
    }

    #[test]
    fn triggered_reference_text_matches_the_walk_in_rust() {
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let kinds = super::super::rust::REFERENCE_EXCLUDED_KINDS;
        let triggers = super::super::rust::REFERENCE_TRIGGER_BYTES;
        let declarations = super::super::rust::DECLARATIONS;
        let mut excluded = 0;
        for source in RUST_TRIGGER_SAMPLES {
            let tree = parse_with(&language, source);
            assert_every_excluded_node_holds_a_trigger(&tree, source, kinds, triggers);
            excluded += assert_triggered_matches_walk_at_every_node(
                &tree,
                source,
                kinds,
                triggers,
                declarations,
            );
        }
        assert!(
            excluded > 20,
            "samples exercise every excluded kind ({excluded})"
        );
        // A large real corpus, compared at every function body: this crate's
        // own extractors (every literal and comment shape they use).
        for file in ["src/languages/rust.rs", "src/redaction.rs"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
            let source = std::fs::read_to_string(&path).expect("source is readable");
            let tree = parse_with(&language, &source);
            assert_every_excluded_node_holds_a_trigger(&tree, &source, kinds, triggers);
            let mut nodes = Vec::new();
            reference_preorder(tree.root_node(), true, &mut nodes);
            let bodies: Vec<_> = nodes
                .into_iter()
                .filter(|node| node.kind() == "function_item")
                .collect();
            assert!(bodies.len() > 20, "{file} has real bodies");
            for body in bodies {
                assert_triggered_matches_walk(body, &source, kinds, triggers, declarations);
            }
            assert_triggered_matches_walk(tree.root_node(), &source, kinds, triggers, declarations);
        }
    }
}
