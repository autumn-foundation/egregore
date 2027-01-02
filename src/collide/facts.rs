//! What one Rust file declares and uses, read from its syntax tree.
//!
//! Nothing here looks at another file. The facts of a file depend on its text
//! alone, so a file that two branches share is read once. [`super::judge`]
//! compares them over a whole tree.

use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::{Node, Parser, Tree};

/// Levels of syntax that are read. Deeper code would need a larger stack.
const MAX_LEVELS: usize = 300;

/// How a name is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Form {
    /// `name(..)`, `Owner::name(..)`, also as a pattern.
    Call,
    /// `value.name(..)`.
    Method,
    /// `Name { .. }` that makes a value.
    Literal,
    /// `Name { .. }` that takes one apart.
    Pattern,
    /// `value.name`.
    Field,
    /// A type or trait by name.
    Type,
    /// A constant, or an item of a type or module that is not called.
    Value,
    /// The last name of a `use`.
    Import,
    /// `name!`.
    Macro,
}

/// What a use says about the item behind the name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Shape {
    Any,
    /// This many arguments.
    Arguments(usize),
    /// These fields; `rest` when `..` stands for others.
    Fields {
        named: BTreeSet<String>,
        rest: bool,
    },
}

/// A use of a name, without its place.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Mention {
    pub form: Form,
    /// The type or module written before the name.
    pub owner: Option<String>,
    pub name: String,
    pub shape: Shape,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    pub name: Mention,
    pub line: usize,
    pub within: String,
}

/// The fields of a struct or variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Unit,
    Tuple(usize),
    /// The names, and those that only some builds have.
    Named {
        always: BTreeSet<String>,
        sometimes: BTreeSet<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Function {
        parameters: usize,
        method: bool,
        of_trait: bool,
    },
    Struct(Body),
    Variant(Body),
    Enum {
        variants: BTreeSet<String>,
    },
    Trait {
        required: BTreeSet<String>,
        provided: BTreeSet<String>,
        unread: bool,
    },
    /// A constant or static, with its value when that is a whole number.
    Constant(Option<String>),
    /// A type alias, an associated type, a union.
    OtherType,
    Macro,
    Module,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub item: Item,
    pub name: String,
    /// The type or trait that it belongs to.
    pub owner: Option<String>,
    /// The inline modules and the `impl` or function around it.
    pub scope: String,
    /// Some builds leave it out.
    pub conditional: bool,
    pub line: usize,
}

/// A `match` over the variants of one enum, with no arm for the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub owner: String,
    pub variants: BTreeSet<String>,
    pub line: usize,
    pub within: String,
}

/// An `impl Trait for Type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Impl {
    pub of: String,
    pub on: String,
    pub items: BTreeSet<String>,
    pub line: usize,
    pub within: String,
}

/// `[T; 3] = [a, b, c]` whose two counts differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Miscounted {
    pub name: String,
    pub said: usize,
    pub listed: usize,
    pub line: usize,
    pub within: String,
}

/// A path that starts at the root of its crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootPath {
    pub segments: Vec<String>,
    pub line: usize,
    pub within: String,
}

/// What one module brings in, by its inline path in the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    pub names: BTreeSet<String>,
    /// A `*` import or a macro call may bring in any name.
    pub open: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub declarations: Vec<Declaration>,
    pub uses: Vec<Use>,
    pub matches: Vec<Match>,
    pub impls: Vec<Impl>,
    pub miscounted: Vec<Miscounted>,
    pub root_paths: Vec<RootPath>,
    pub modules: BTreeMap<String, Scope>,
    /// A part of the file did not parse.
    pub partial: bool,
}

impl Facts {
    /// What any version of a file declares, for a file that has no merged
    /// version to read. It uses nothing, so nothing in it is judged.
    pub fn of_any<'f>(versions: impl IntoIterator<Item = &'f Self>) -> Self {
        let mut both = Self::default();
        for version in versions {
            both.declarations
                .extend(version.declarations.iter().cloned().map(|mut one| {
                    // All versions declare most items. That is no double.
                    one.conditional = true;
                    one
                }));
            for (module, scope) in &version.modules {
                let known = both.modules.entry(module.clone()).or_default();
                known.names.extend(scope.names.iter().cloned());
                known.open |= scope.open;
            }
        }
        both
    }
}

/// Reads `tree`, parsed from `source`. `parser` has the Rust grammar loaded and
/// reads what stands in macro calls.
pub fn read(tree: &Tree, source: &str, parser: &mut Parser) -> Facts {
    let mut reader = Reader {
        source,
        parser,
        first_line: 1,
        level: 0,
        facts: Facts {
            partial: tree.root_node().has_error(),
            ..Facts::default()
        },
        aliases: BTreeMap::new(),
    };
    reader.facts.modules.entry(String::new()).or_default();
    reader.items(tree.root_node(), &Around::default());
    reader.undo_aliases();
    reader.facts
}

/// What is around a node.
#[derive(Debug, Clone, Default)]
struct Around {
    /// Inline modules, joined with `::`.
    module: String,
    /// The same, with the functions and `impl`s.
    path: String,
    /// What `Self` is.
    own_type: Option<String>,
    /// The item is in a trait or in an `impl` of one.
    of_trait: bool,
    /// In the body of a function.
    in_body: bool,
    /// Names that the function around it binds.
    locals: BTreeSet<String>,
}

impl Around {
    fn inside(&self, name: &str) -> Self {
        let mut inner = self.clone();
        inner.path = join(&self.path, name);
        inner
    }
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}::{name}")
    }
}

struct Reader<'s, 'p> {
    source: &'s str,
    parser: &'p mut Parser,
    /// The line of the file that `source` starts on.
    first_line: usize,
    level: usize,
    facts: Facts,
    /// `use name as alias`, by alias. `None` when the file has two.
    aliases: BTreeMap<String, Option<String>>,
}

impl<'s> Reader<'s, '_> {
    fn text(&self, node: Node<'_>) -> &'s str {
        self.source.get(node.byte_range()).unwrap_or("")
    }

    fn line(&self, node: Node<'_>) -> usize {
        node.start_position().row + self.first_line
    }

    fn field(&self, node: Node<'_>, field: &str) -> Option<&'s str> {
        node.child_by_field_name(field)
            .map(|child| self.text(child))
    }

    /// Names each item as it is declared, not as this file calls it.
    fn undo_aliases(&mut self) {
        let real = |name: &mut String| {
            if let Some(Some(declared)) = self.aliases.get(name) {
                name.clone_from(declared);
            }
        };
        for one in &mut self.facts.uses {
            match &mut one.name.owner {
                Some(owner) => real(owner),
                None if matches!(one.name.form, Form::Method | Form::Field | Form::Import) => {}
                None => real(&mut one.name.name),
            }
        }
        for one in &mut self.facts.matches {
            real(&mut one.owner);
        }
        for one in &mut self.facts.impls {
            real(&mut one.of);
        }
    }

    /// Reads the children of `node`.
    fn items(&mut self, node: Node<'_>, around: &Around) {
        let mut conditional = false;
        for child in children(node) {
            if child.kind() == "attribute_item" {
                let text = self.text(child);
                conditional |= text.contains("cfg(") || text.contains("cfg_attr(");
                continue;
            }
            if matches!(child.kind(), "line_comment" | "block_comment") {
                continue;
            }
            self.node(child, around, conditional);
            conditional = false;
        }
    }

    fn declare(
        &mut self,
        node: Node<'_>,
        around: &Around,
        name: &str,
        conditional: bool,
        item: Item,
    ) {
        let owner = if around.in_body {
            None
        } else {
            around.own_type.clone()
        };
        if !around.in_body && owner.is_none() {
            self.module(around).names.insert(name.to_owned());
        }
        self.facts.declarations.push(Declaration {
            item,
            name: name.to_owned(),
            owner,
            scope: around.path.clone(),
            conditional,
            line: self.line(node),
        });
    }

    fn node(&mut self, node: Node<'_>, around: &Around, conditional: bool) {
        if self.level == MAX_LEVELS {
            self.facts.partial = true;
            return;
        }
        self.level += 1;
        self.item(node, around, conditional);
        self.level -= 1;
    }

    /// Reads an item, or whatever else `node` is.
    fn item(&mut self, node: Node<'_>, around: &Around, conditional: bool) {
        let name = self.field(node, "name");
        match (node.kind(), name) {
            ("function_item" | "function_signature_item", Some(name)) => {
                self.function(node, around, name, conditional);
            }
            ("struct_item" | "union_item", Some(name)) => {
                let body = self.body(node);
                let item = if node.kind() == "union_item" {
                    Item::OtherType
                } else {
                    Item::Struct(body)
                };
                self.declare(node, around, name, conditional, item);
                let mut inner = around.inside(name);
                inner.own_type = Some(name.to_owned());
                self.items(node, &inner);
            }
            ("enum_item", Some(name)) => self.enumeration(node, around, name, conditional),
            ("trait_item", Some(name)) => self.trait_item(node, around, name, conditional),
            ("type_item" | "associated_type", Some(name)) => {
                self.declare(node, around, name, conditional, Item::OtherType);
                self.items(node, around);
            }
            ("const_item" | "static_item", Some(name)) => {
                let value = node.child_by_field_name("value");
                let number = value
                    .filter(|value| value.kind() == "integer_literal")
                    .map(|value| self.text(value).to_owned());
                self.declare(node, around, name, conditional, Item::Constant(number));
                self.count(node, around, name);
                self.items(node, &around.inside(name));
            }
            ("macro_definition", Some(name)) => {
                self.declare(node, around, name, conditional, Item::Macro);
            }
            ("mod_item", Some(name)) => {
                self.declare(node, around, name, conditional, Item::Module);
                if let Some(body) = node.child_by_field_name("body") {
                    let mut inner = around.inside(name);
                    inner.module = join(&around.module, name);
                    self.facts.modules.entry(inner.module.clone()).or_default();
                    self.items(body, &inner);
                }
            }
            ("impl_item", _) => self.implementation(node, around),
            ("use_declaration", _) => {
                if let Some(argument) = node.child_by_field_name("argument") {
                    self.import(argument, &[], around);
                }
            }
            ("macro_invocation", _) => self.macro_call(node, around),
            _ => self.expression(node, around),
        }
    }

    /// Reads a macro call. Its arguments are read as those of a function when
    /// they are written like that, as in `assert_eq!(a, b)`.
    fn macro_call(&mut self, node: Node<'_>, around: &Around) {
        if let Some(path) = node.child_by_field_name("macro") {
            let (_, name) = self.path(path, around);
            self.add(node, around, Form::Macro, None, &name, Shape::Any);
        }
        if !around.in_body {
            self.module(around).open = true;
        }
        let tokens = named(node)
            .into_iter()
            .find(|child| child.kind() == "token_tree");
        let Some((tokens, inner)) = tokens.and_then(|tokens| {
            let text = self.text(tokens);
            Some((tokens, text.get(1..text.len().checked_sub(1)?)?))
        }) else {
            return;
        };
        if inner.trim().is_empty() {
            return;
        }
        let source = format!("fn f() {{ f({inner}\n) }}");
        let Some(tree) = self.parser.parse(&source, None) else {
            return;
        };
        if tree.root_node().has_error() {
            return;
        }
        let Some(call) = first_call(tree.root_node()) else {
            return;
        };
        let mut around = around.clone();
        bound(call, &source, &mut around.locals);
        let mut reader = Reader {
            source: &source,
            parser: &mut *self.parser,
            first_line: self.first_line + tokens.start_position().row,
            level: self.level,
            facts: std::mem::take(&mut self.facts),
            aliases: std::mem::take(&mut self.aliases),
        };
        if let Some(arguments) = call.child_by_field_name("arguments") {
            reader.items(arguments, &around);
        }
        self.facts = reader.facts;
        self.aliases = reader.aliases;
    }

    /// The names of the inline module around a place.
    fn module(&mut self, around: &Around) -> &mut Scope {
        self.facts.modules.entry(around.module.clone()).or_default()
    }

    fn function(&mut self, node: Node<'_>, around: &Around, name: &str, conditional: bool) {
        let parameters = node.child_by_field_name("parameters");
        let list: Vec<Node<'_>> = parameters.map(named).unwrap_or_default();
        let variadic = list.iter().any(|one| one.kind() == "variadic_parameter");
        let counted = list
            .iter()
            .filter(|one| one.kind() != "attribute_item" && !one.is_extra())
            .count();
        let method = list.iter().any(|one| {
            one.kind() == "self_parameter"
                || one.kind() == "parameter" && self.field(*one, "pattern") == Some("self")
        });
        if !variadic {
            self.declare(
                node,
                around,
                name,
                conditional,
                Item::Function {
                    parameters: counted,
                    method,
                    of_trait: around.of_trait && !around.in_body,
                },
            );
        }
        let mut inner = around.inside(name);
        inner.in_body = true;
        // A function sees nothing that the code around it binds.
        inner.locals.clear();
        bound(node, self.source, &mut inner.locals);
        for child in children(node) {
            if child.id() != node.child_by_field_name("name").map_or(0, |n| n.id()) {
                self.node(child, &inner, false);
            }
        }
    }

    fn enumeration(&mut self, node: Node<'_>, around: &Around, name: &str, conditional: bool) {
        let mut inner = around.inside(name);
        inner.own_type = Some(name.to_owned());
        inner.in_body = false;
        let mut variants = BTreeSet::new();
        if let Some(list) = node.child_by_field_name("body") {
            let mut cfg = false;
            for child in children(list) {
                if child.kind() == "attribute_item" {
                    cfg |= self.text(child).contains("cfg(");
                    continue;
                }
                if child.kind() != "enum_variant" {
                    continue;
                }
                if let Some(variant) = self.field(child, "name") {
                    if !cfg {
                        variants.insert(variant.to_owned());
                    }
                    let body = self.body(child);
                    self.declare(child, &inner, variant, cfg, Item::Variant(body));
                }
                self.items(child, &inner);
                cfg = false;
            }
        }
        self.declare(node, around, name, conditional, Item::Enum { variants });
    }

    fn trait_item(&mut self, node: Node<'_>, around: &Around, name: &str, conditional: bool) {
        let mut required = BTreeSet::new();
        let mut provided = BTreeSet::new();
        let mut unread = false;
        let body = node.child_by_field_name("body");
        let mut cfg = false;
        for item in body.map(children).unwrap_or_default() {
            if item.kind() == "attribute_item" {
                cfg |= self.text(item).contains("cfg(");
                continue;
            }
            unread |= item.kind() == "macro_invocation";
            if let Some(item_name) = self.field(item, "name") {
                let has_default = cfg
                    || item.kind() == "function_item"
                    || item.child_by_field_name("value").is_some()
                    || item.child_by_field_name("type").is_some()
                        && item.kind() == "associated_type";
                if has_default {
                    &mut provided
                } else {
                    &mut required
                }
                .insert(item_name.to_owned());
                cfg = false;
            }
        }
        self.declare(
            node,
            around,
            name,
            conditional,
            Item::Trait {
                required,
                provided,
                unread,
            },
        );
        let mut inner = around.inside(name);
        inner.own_type = Some(name.to_owned());
        inner.of_trait = true;
        inner.in_body = false;
        for child in children(node) {
            if Some(child) == body {
                self.items(child, &inner);
            } else if child.kind() == "trait_bounds" {
                self.expression(child, &inner);
            }
        }
    }

    fn implementation(&mut self, node: Node<'_>, around: &Around) {
        let on = node.child_by_field_name("type");
        let own = on.map(|on| type_name(self.text(on)));
        let of = node.child_by_field_name("trait");
        let body = node.child_by_field_name("body");
        let label = match (of, on) {
            (Some(of), Some(on)) => {
                format!("<{} as {}>", squeeze(self.text(on)), squeeze(self.text(of)))
            }
            (None, Some(on)) => squeeze(self.text(on)),
            _ => String::new(),
        };
        let mut inner = around.inside(&label);
        inner.own_type.clone_from(&own);
        inner.of_trait = of.is_some();
        inner.in_body = false;
        if let (Some(of), Some(own)) = (of, own) {
            let list = body.map(children).unwrap_or_default();
            if !list.iter().any(|item| item.kind() == "macro_invocation")
                && !self.text(node).trim_start().starts_with("impl !")
            {
                self.facts.impls.push(Impl {
                    of: type_name(self.text(of)),
                    on: own,
                    items: list
                        .iter()
                        .filter_map(|item| self.field(*item, "name"))
                        .map(str::to_owned)
                        .collect(),
                    line: self.line(node),
                    within: around.path.clone(),
                });
            }
        }
        for child in children(node) {
            if Some(child) == body {
                self.items(child, &inner);
            } else {
                self.expression(child, &inner);
            }
        }
    }

    fn body(&self, node: Node<'_>) -> Body {
        let Some(list) = node.child_by_field_name("body") else {
            return Body::Unit;
        };
        if list.kind() == "ordered_field_declaration_list" {
            return Body::Tuple(named_types(list));
        }
        let (mut always, mut sometimes) = (BTreeSet::new(), BTreeSet::new());
        let mut cfg = false;
        for child in children(list) {
            match child.kind() {
                "attribute_item" => cfg |= self.text(child).contains("cfg("),
                "field_declaration" => {
                    if let Some(name) = self.field(child, "name") {
                        if cfg { &mut sometimes } else { &mut always }.insert(name.to_owned());
                    }
                    cfg = false;
                }
                _ => {}
            }
        }
        Body::Named { always, sometimes }
    }

    fn count(&mut self, node: Node<'_>, around: &Around, name: &str) {
        let (Some(ty), Some(mut value)) = (
            node.child_by_field_name("type"),
            node.child_by_field_name("value"),
        ) else {
            return;
        };
        let ty = if ty.kind() == "reference_type" {
            ty.child_by_field_name("type").unwrap_or(ty)
        } else {
            ty
        };
        if value.kind() == "reference_expression" {
            value = value.child_by_field_name("value").unwrap_or(value);
        }
        let said = self
            .field(ty, "length")
            .and_then(|n| n.replace('_', "").parse::<usize>().ok());
        let (Some(said), "array_type", "array_expression") = (said, ty.kind(), value.kind()) else {
            return;
        };
        let list = children(value);
        if list
            .iter()
            .any(|c| c.kind() == ";" || c.kind() == "attribute_item")
        {
            return;
        }
        let listed = named(value).iter().filter(|c| !c.is_extra()).count();
        if said != listed {
            self.facts.miscounted.push(Miscounted {
                name: name.to_owned(),
                said,
                listed,
                line: self.line(node),
                within: around.path.clone(),
            });
        }
    }

    fn add(
        &mut self,
        node: Node<'_>,
        around: &Around,
        form: Form,
        owner: Option<String>,
        name: &str,
        shape: Shape,
    ) {
        self.facts.uses.push(Use {
            name: Mention {
                form,
                owner,
                name: name.to_owned(),
                shape,
            },
            line: self.line(node),
            within: around.path.clone(),
        });
    }

    fn import(&mut self, node: Node<'_>, before: &[String], around: &Around) {
        if self.level == MAX_LEVELS {
            self.facts.partial = true;
            return;
        }
        self.level += 1;
        self.imported(node, before, around);
        self.level -= 1;
    }

    fn imported(&mut self, node: Node<'_>, before: &[String], around: &Around) {
        let segments = |node: Node<'_>| -> Vec<String> {
            before
                .iter()
                .cloned()
                .chain(
                    self.text(node)
                        .split("::")
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                )
                .collect()
        };
        match node.kind() {
            "use_list" => {
                for child in named(node) {
                    self.import(child, before, around);
                }
            }
            "scoped_use_list" => {
                let path = node
                    .child_by_field_name("path")
                    .map_or_else(|| before.to_vec(), segments);
                if let Some(list) = node.child_by_field_name("list") {
                    self.import(list, &path, around);
                }
            }
            "use_wildcard" => {
                if let Some(path) = node.named_child(0) {
                    let path = segments(path);
                    self.leaf(node, path, None, around);
                }
                self.module(around).open = true;
            }
            "use_as_clause" => {
                let (Some(path), alias) =
                    (node.child_by_field_name("path"), self.field(node, "alias"))
                else {
                    return;
                };
                let path = segments(path);
                if let (Some(alias), Some(name)) = (alias, path.last()) {
                    self.aliases
                        .entry(alias.to_owned())
                        .and_modify(|known| {
                            if known.as_ref() != Some(name) {
                                *known = None;
                            }
                        })
                        .or_insert_with(|| Some(name.clone()));
                }
                self.leaf(node, path, alias, around);
            }
            "identifier" | "scoped_identifier" | "self" | "crate" | "super" => {
                let path = segments(node);
                let last = path.iter().rev().find(|s| *s != "self").cloned();
                self.leaf(node, path, last.as_deref(), around);
            }
            _ => {}
        }
    }

    fn leaf(
        &mut self,
        node: Node<'_>,
        mut path: Vec<String>,
        binds: Option<&str>,
        around: &Around,
    ) {
        if path.len() > 1 && path.last().is_some_and(|last| last == "self") {
            path.pop();
        }
        if let Some(binds) = binds
            && !around.in_body
        {
            self.module(around).names.insert(binds.to_owned());
        }
        if let Some(name) = path.last()
            && !matches!(name.as_str(), "self" | "super" | "crate")
        {
            let name = name.clone();
            let owner = path
                .len()
                .checked_sub(2)
                .map(|at| path[at].clone())
                .filter(|o| o.starts_with(char::is_uppercase));
            self.add(node, around, Form::Import, owner, &name, Shape::Any);
        }
        self.root_path(node, path, around);
    }

    fn root_path(&mut self, node: Node<'_>, path: Vec<String>, around: &Around) {
        let module: Vec<String> = around
            .module
            .split("::")
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        // From the module of the file, with the inline modules written out.
        let segments = match path.first().map(String::as_str) {
            Some("crate") => path,
            Some("self") => [vec!["self".to_owned()], module, path[1..].to_vec()].concat(),
            Some("super") => {
                let up = path.iter().take_while(|s| *s == "super").count();
                let start = if up <= module.len() {
                    [
                        vec!["self".to_owned()],
                        module[..module.len() - up].to_vec(),
                    ]
                    .concat()
                } else {
                    vec!["super".to_owned(); up - module.len()]
                };
                [start, path[up..].to_vec()].concat()
            }
            _ => return,
        };
        self.facts.root_paths.push(RootPath {
            segments,
            line: self.line(node),
            within: around.path.clone(),
        });
    }

    /// The owner and last name of a path. `Self` becomes the type it stands for.
    fn path(&self, node: Node<'_>, around: &Around) -> (Option<String>, String) {
        let text = squeeze(self.text(node));
        let segments = segments(&text);
        let mut segments = segments.iter().rev();
        let name = segments.next().cloned().unwrap_or_default();
        let name = if name == "Self" {
            around.own_type.clone().unwrap_or(name)
        } else {
            name
        };
        let owner = segments.next().and_then(|owner| match owner.as_str() {
            "crate" | "self" | "super" | "" => None,
            "Self" => around.own_type.clone().or_else(|| Some("Self".to_owned())),
            other => Some(other.to_owned()),
        });
        (owner, name)
    }

    #[allow(clippy::too_many_lines)]
    fn expression(&mut self, node: Node<'_>, around: &Around) {
        match node.kind() {
            "call_expression" => self.call(node, around),
            "struct_expression" | "struct_pattern" => {
                let literal = node.kind() == "struct_expression";
                let path = node.child_by_field_name(if literal { "name" } else { "type" });
                if let Some(path) = path {
                    let (owner, name) = self.path(path, around);
                    let shape = self.fields(node, literal);
                    let form = if literal {
                        Form::Literal
                    } else {
                        Form::Pattern
                    };
                    self.add(node, around, form, owner, &name, shape);
                    self.rooted(path, around);
                }
                for child in children(node) {
                    if Some(child) != path {
                        self.node(child, around, false);
                    }
                }
            }
            "tuple_struct_pattern" => {
                let path = node.child_by_field_name("type");
                let rest = named(node)
                    .iter()
                    .any(|c| c.kind() == "remaining_field_pattern");
                if let Some(path) = path {
                    let (owner, name) = self.path(path, around);
                    let count = pattern_arguments(node);
                    if rest {
                        self.add(node, around, Form::Value, owner, &name, Shape::Any);
                    } else {
                        self.add(
                            node,
                            around,
                            Form::Call,
                            owner,
                            &name,
                            Shape::Arguments(count),
                        );
                    }
                    self.rooted(path, around);
                }
                for child in children(node) {
                    if Some(child) != path {
                        self.node(child, around, false);
                    }
                }
            }
            "field_expression" => {
                if let Some(field) = node
                    .child_by_field_name("field")
                    .filter(|f| f.kind() == "field_identifier")
                {
                    let name = self.text(field);
                    self.add(field, around, Form::Field, None, name, Shape::Any);
                }
                if let Some(value) = node.child_by_field_name("value") {
                    self.node(value, around, false);
                }
            }
            "match_expression" => {
                self.match_on(node, around);
                self.items(node, around);
            }
            "type_identifier" => {
                let name = self.text(node);
                let name = if name == "Self" { return } else { name };
                self.add(node, around, Form::Type, None, name, Shape::Any);
            }
            "scoped_type_identifier" => {
                let (owner, name) = self.path(node, around);
                self.add(node, around, Form::Type, owner, &name, Shape::Any);
                self.rooted(node, around);
            }
            "scoped_identifier" => {
                let (owner, name) = self.path(node, around);
                self.add(node, around, Form::Value, owner, &name, Shape::Any);
                self.rooted(node, around);
                if let Some(path) = node.child_by_field_name("path") {
                    self.type_arguments(path, around);
                }
            }
            "identifier" => {
                let name = self.text(node);
                if name.len() > 1
                    && !name.contains(char::is_lowercase)
                    && name.starts_with(char::is_uppercase)
                {
                    self.add(node, around, Form::Value, None, name, Shape::Any);
                }
            }
            _ => self.items(node, around),
        }
    }

    /// Reads the types inside a path: `<A>` after a name, or `<A as B>` first.
    fn type_arguments(&mut self, path: Node<'_>, around: &Around) {
        let mut pending = vec![path];
        while let Some(node) = pending.pop() {
            for child in children(node) {
                if matches!(child.kind(), "type_arguments" | "bracketed_type") {
                    self.items(child, around);
                } else {
                    pending.push(child);
                }
            }
        }
    }

    fn rooted(&mut self, path: Node<'_>, around: &Around) {
        let text = squeeze(self.text(path));
        let all = segments(&text);
        if all.len() > 1 {
            self.root_path(path, all, around);
        }
    }

    fn call(&mut self, node: Node<'_>, around: &Around) {
        let (Some(mut function), Some(arguments)) = (
            node.child_by_field_name("function"),
            node.child_by_field_name("arguments"),
        ) else {
            return;
        };
        let count = named(arguments)
            .iter()
            .filter(|c| !c.is_extra() && c.kind() != "attribute_item")
            .count();
        if function.kind() == "generic_function" {
            self.type_arguments(function, around);
            function = function.child_by_field_name("function").unwrap_or(function);
        }
        match function.kind() {
            "identifier" => {
                let (_, name) = self.path(function, around);
                let name = name.as_str();
                if !around.locals.contains(name) {
                    self.add(
                        node,
                        around,
                        Form::Call,
                        None,
                        name,
                        Shape::Arguments(count),
                    );
                }
            }
            "scoped_identifier" => {
                if !self.text(function).trim_start().starts_with('<') {
                    let (owner, name) = self.path(function, around);
                    self.add(
                        node,
                        around,
                        Form::Call,
                        owner,
                        &name,
                        Shape::Arguments(count),
                    );
                    self.rooted(function, around);
                }
                self.type_arguments(function, around);
            }
            "field_expression" => {
                if let Some(field) = function.child_by_field_name("field") {
                    let name = self.text(field);
                    self.add(
                        field,
                        around,
                        Form::Method,
                        None,
                        name,
                        Shape::Arguments(count),
                    );
                }
                if let Some(value) = function.child_by_field_name("value") {
                    self.node(value, around, false);
                }
            }
            _ => self.node(function, around, false),
        }
        self.items(arguments, around);
    }

    fn fields(&self, node: Node<'_>, literal: bool) -> Shape {
        let mut names = BTreeSet::new();
        let mut rest = false;
        let list = if literal {
            node.child_by_field_name("body")
                .map(named)
                .unwrap_or_default()
        } else {
            named(node)
        };
        for child in list {
            match child.kind() {
                "field_initializer" => names.extend(self.field(child, "field").map(str::to_owned)),
                "shorthand_field_initializer" => names.extend(
                    named(child)
                        .iter()
                        .filter(|c| c.kind() == "identifier")
                        .map(|c| self.text(*c).to_owned()),
                ),
                "field_pattern" => names.extend(self.field(child, "name").map(str::to_owned)),
                "base_field_initializer" | "remaining_field_pattern" => rest = true,
                _ => {}
            }
        }
        Shape::Fields { named: names, rest }
    }

    fn match_on(&mut self, node: Node<'_>, around: &Around) {
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        let mut owner: Option<String> = None;
        let mut variants = BTreeSet::new();
        for arm in named(body).into_iter().filter(|c| c.kind() == "match_arm") {
            let Some(pattern) = arm.child_by_field_name("pattern") else {
                return;
            };
            let mut pending = named(pattern);
            let guard = pattern.child_by_field_name("condition");
            pending.retain(|one| Some(*one) != guard && !one.is_extra());
            // `_` has no node of its own.
            if pending.is_empty() {
                return;
            }
            while let Some(one) = pending.pop() {
                // `A | _` and `x @ _` take every variant too.
                if matches!(one.kind(), "or_pattern" | "captured_pattern")
                    && children(one).iter().any(|child| child.kind() == "_")
                {
                    return;
                }
                let path = match one.kind() {
                    "or_pattern" | "captured_pattern" | "ref_pattern" | "mut_pattern"
                    | "reference_pattern" | "tuple_pattern"
                        if one.kind() != "tuple_pattern" || named(one).len() == 1 =>
                    {
                        let named_part = |c: &Node<'_>| {
                            !c.is_extra()
                                && c.kind() != "mutable_specifier"
                                && (one.kind() != "captured_pattern" || c.kind() != "identifier")
                        };
                        pending.extend(named(one).into_iter().filter(named_part));
                        continue;
                    }
                    "scoped_identifier" => one,
                    "tuple_struct_pattern" | "struct_pattern" => {
                        match one.child_by_field_name("type") {
                            Some(p) => p,
                            None => return,
                        }
                    }
                    _ => return,
                };
                let (Some(of), variant) = self.path(path, around) else {
                    return;
                };
                if owner.get_or_insert_with(|| of.clone()) != &of {
                    return;
                }
                variants.insert(variant);
            }
        }
        if let Some(owner) = owner {
            self.facts.matches.push(Match {
                owner,
                variants,
                line: self.line(node),
                within: around.path.clone(),
            });
        }
    }
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

fn named(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn named_types(list: Node<'_>) -> usize {
    let mut cursor = list.walk();
    list.children_by_field_name("type", &mut cursor).count()
}

fn pattern_arguments(node: Node<'_>) -> usize {
    // `_` has no node of its own, so count what stands between the commas.
    let mut count = 0;
    let mut open = false;
    let mut filled = false;
    for child in children(node) {
        match child.kind() {
            "(" if !open => open = true,
            "," | ")" if open => {
                count += usize::from(filled);
                filled = false;
            }
            _ if open && !child.is_extra() => filled = true,
            _ => {}
        }
    }
    count
}

/// The names that patterns inside `node` bind.
fn bound(node: Node<'_>, source: &str, names: &mut BTreeSet<String>) {
    // `true` inside a pattern.
    let mut pending = vec![(node, false)];
    while let Some((node, in_pattern)) = pending.pop() {
        if in_pattern && matches!(node.kind(), "identifier" | "shorthand_field_identifier") {
            names.extend(source.get(node.byte_range()).map(str::to_owned));
        }
        let pattern = node.child_by_field_name("pattern");
        for child in children(node) {
            let binds = Some(child) == pattern || child.kind() == "closure_parameters";
            pending.push((child, in_pattern || binds));
        }
    }
}

/// The call that stands around the arguments of a macro.
fn first_call(root: Node<'_>) -> Option<Node<'_>> {
    let body = root.named_child(0)?.child_by_field_name("body")?;
    let call = body.named_child(0)?;
    (call.kind() == "call_expression").then_some(call)
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The segments of a path, without type arguments.
fn segments(path: &str) -> Vec<String> {
    let mut depth = 0_usize;
    let mut plain = String::new();
    let mut last = ' ';
    for c in path.chars() {
        match c {
            '<' => depth += 1,
            '>' if last != '-' => depth = depth.saturating_sub(1),
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
        last = c;
    }
    plain
        .split("::")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The name of a type, without references, path and arguments.
fn type_name(text: &str) -> String {
    let text = squeeze(text);
    let text = text
        .trim_start_matches(['&', '*'])
        .trim_start_matches("mut ")
        .trim_start_matches("dyn ");
    segments(text).pop().unwrap_or_default()
}
