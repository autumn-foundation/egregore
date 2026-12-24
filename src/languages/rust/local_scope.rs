//! Lexical scopes inside one function body, for naming a bare call's callee.
//!
//! `walk()` calls the innermost thing named `walk`: a parameter, a `let`
//! binding, a closure parameter, a pattern binding, an item or an import of an
//! enclosing block, and only then a module-level function (issue #656).
//! [`LocalScopes`] is the stack of those scopes that the call-site walk
//! maintains as it enters and leaves nodes.

use tree_sitter::Node;

use super::{collect_self_leaves, join_use_path, node_source, use_bound_import_paths};

/// What a name refers to inside a function body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LocalName {
    /// A value binding: calling it calls whatever value it holds.
    Variable,
    /// An item declared in an enclosing block, or a name that several
    /// different block-level imports bind.
    Item,
    /// The single path that a block-level `use` binds the name to.
    Import(String),
}

/// One lexical scope: a block, or the region a parameter list or pattern
/// covers.
#[derive(Debug, Default)]
struct Scope {
    variables: Vec<String>,
    items: Vec<String>,
    imports: Vec<(String, String)>,
    has_glob_import: bool,
}

/// The scopes enclosing the node being visited, outermost first.
#[derive(Debug, Default)]
pub(super) struct LocalScopes {
    scopes: Vec<Scope>,
}

impl LocalScopes {
    pub(super) fn push(&mut self) {
        self.scopes.push(Scope::default());
    }

    pub(super) fn pop(&mut self) {
        self.scopes.pop();
    }

    /// Ends the innermost scope's bindings without closing it: the `else`
    /// branch does not see what the `if let` condition bound.
    pub(super) fn clear_innermost(&mut self) {
        if let Some(scope) = self.scopes.last_mut() {
            *scope = Scope::default();
        }
    }

    /// Adds every variable `pattern` binds to the innermost scope.
    pub(super) fn bind_pattern(&mut self, pattern: Node<'_>, source: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            collect_bound_variables(pattern, source, &mut scope.variables);
        }
    }

    /// Adds the variable `name` to the innermost scope.
    pub(super) fn bind_variable(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.variables.push(name.to_owned());
        }
    }

    /// How many scopes are open.
    pub(super) const fn depth(&self) -> usize {
        self.scopes.len()
    }

    /// Whether a scope opened at `depth` or deeper binds the variable `name`.
    pub(super) fn binds_variable_from(&self, depth: usize, name: &str) -> bool {
        self.scopes
            .iter()
            .skip(depth)
            .any(|scope| scope.variables.iter().any(|variable| variable == name))
    }

    /// Records a block's value item (`fn`, `const`, `static`, a foreign function)
    /// or `use` declaration, which the whole block
    /// sees whatever its position.
    pub(super) fn declare_block_item(&mut self, item: Node<'_>, source: &str) {
        let Some(scope) = self.scopes.last_mut() else {
            return;
        };
        match item.kind() {
            "function_item" | "function_signature_item" | "const_item" | "static_item" => {
                if let Some(name) = item.child_by_field_name("name") {
                    scope.items.push(node_source(name, source).to_owned());
                }
            }
            "foreign_mod_item" => {
                if let Some(body) = item.child_by_field_name("body") {
                    let mut cursor = body.walk();
                    for declaration in body.named_children(&mut cursor) {
                        self.declare_block_item(declaration, source);
                    }
                }
            }
            "use_declaration" => {
                scope.imports.extend(import_bindings(item, source));
                scope.has_glob_import |= has_glob_import(item);
            }
            _ => {}
        }
    }

    /// What `name` refers to as a callee, or `None` when no local scope binds
    /// it.
    pub(super) fn lookup_value(&self, name: &str) -> Option<LocalName> {
        self.lookup(name, true)
    }

    /// What `name` refers to as a type or a module. Values live in another
    /// namespace: a parameter `syntax` does not shadow the module in
    /// `syntax::Config`.
    pub(super) fn lookup_type(&self, name: &str) -> Option<LocalName> {
        self.lookup(name, false)
    }

    fn lookup(&self, name: &str, in_value_namespace: bool) -> Option<LocalName> {
        self.scopes.iter().rev().find_map(|scope| {
            // A `let` shadows an item of its own block.
            if in_value_namespace && scope.variables.iter().any(|variable| variable == name) {
                return Some(LocalName::Variable);
            }
            if in_value_namespace && scope.items.iter().any(|item| item == name) {
                return Some(LocalName::Item);
            }
            let mut paths = scope
                .imports
                .iter()
                .filter(|(bound, _)| bound == name)
                .map(|(_, path)| path);
            let first = paths.next()?;
            Some(if paths.all(|path| path == first) {
                LocalName::Import(first.clone())
            } else {
                LocalName::Item
            })
        })
    }

    /// Whether an enclosing block has a glob import, which can bind any name.
    pub(super) fn has_glob_import(&self) -> bool {
        self.scopes.iter().any(|scope| scope.has_glob_import)
    }
}

/// The `(bound name, path)` pairs of a `use` declaration, `self` leaves
/// included: `use std::fs::{self, File}` binds `fs` and `File`.
pub(super) fn import_bindings(node: Node<'_>, source: &str) -> Vec<(String, String)> {
    let mut out = use_bound_import_paths(node, source);
    for (_, path) in &mut out {
        // `{self as f}` is joined as `std::fs::self`.
        if let Some(module) = path.strip_suffix("::self") {
            *path = module.to_owned();
        }
    }
    if let Some(argument) = node.child_by_field_name("argument") {
        collect_self_leaves(argument, source, "", &mut out);
    }
    out
}

/// Whether a `use` declaration has a visibility modifier (`pub`, `pub(crate)`).
pub(super) fn is_public_use(node: Node<'_>) -> bool {
    node.named_child(0)
        .is_some_and(|child| child.kind() == "visibility_modifier")
}

/// Whether a `use` declaration holds a `*` leaf.
pub(super) fn has_glob_import(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.kind() == "use_wildcard" || node.named_children(&mut cursor).any(has_glob_import)
}

/// Appends the module path that each `*` leaf of a use-tree opens.
pub(super) fn collect_glob_paths(
    node: Node<'_>,
    source: &str,
    prefix: &str,
    out: &mut Vec<String>,
) {
    let join = |path: Option<Node<'_>>| {
        path.map_or_else(
            || prefix.to_owned(),
            |path| join_use_path(prefix, node_source(path, source).trim()),
        )
    };
    match node.kind() {
        // A bare `*` in a group opens the group's own path.
        "use_wildcard" => out.push(join(node.named_child(0))),
        "scoped_use_list" => {
            if let Some(list) = node.child_by_field_name("list") {
                let prefix = join(node.child_by_field_name("path"));
                collect_glob_paths(list, source, &prefix, out);
            }
        }
        "use_declaration" | "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_glob_paths(child, source, prefix, out);
            }
        }
        _ => {}
    }
}

/// Collects the variables a pattern binds.
///
/// Paths (`Kind::A`, `limits::MAX`), a match guard, and a parameter's type hold
/// identifiers that bind nothing. An identifier that starts uppercase names a
/// constant or a unit variant (`None`), not a new binding.
fn collect_bound_variables(node: Node<'_>, source: &str, out: &mut Vec<String>) {
    match node.kind() {
        "identifier" | "shorthand_field_identifier" => {
            let name = node_source(node, source);
            if !name.starts_with(char::is_uppercase) {
                out.push(name.to_owned());
            }
        }
        "scoped_identifier" | "generic_pattern" | "range_pattern" | "const_block"
        | "macro_invocation" | "attribute_item" => {}
        "parameter" => {
            if let Some(pattern) = node.child_by_field_name("pattern") {
                collect_bound_variables(pattern, source, out);
            }
        }
        _ => {
            let skipped = match node.kind() {
                "match_pattern" => node.child_by_field_name("condition"),
                "tuple_struct_pattern" | "struct_pattern" => node.child_by_field_name("type"),
                _ => None,
            };
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if Some(child) != skipped {
                    collect_bound_variables(child, source, out);
                }
            }
        }
    }
}
