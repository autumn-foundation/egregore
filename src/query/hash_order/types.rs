//! What is known about the type of an expression, from the places that state it:
//! an annotation, a constructor, a struct field, a function's return type.
//!
//! This is no type checker. Every answer comes from written source, and an
//! expression whose type nothing states has none.

use std::cell::RefCell;
use std::collections::BTreeMap;

use tree_sitter::{Node, Parser, Tree};

use super::super::effects::{Callee, FileKey, Imports, compact_path, resolve_callee};
use crate::languages::rust_parse::parse_rust;

/// Collections whose default hasher is seeded per process or per instance, so
/// that two runs iterate the same content in different orders.
const RANDOM_ORDER: [&str; 8] = [
    "std::collections::HashMap",
    "std::collections::HashSet",
    "std::collections::hash_map::HashMap",
    "std::collections::hash_set::HashSet",
    "hashbrown::HashMap",
    "hashbrown::HashSet",
    "ahash::AHashMap",
    "ahash::AHashSet",
];

/// Smart pointers and guards read through to what they point at.
const POINTERS: [&str; 9] = [
    "Box",
    "Rc",
    "Arc",
    "Cow",
    "Ref",
    "RefMut",
    "MutexGuard",
    "RwLockReadGuard",
    "RwLockWriteGuard",
];

/// How a type treats the order in which items reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::query) enum Class {
    /// Iterates in a random order.
    Hash,
    /// Named like a [`Class::Hash`] type, with no import that proves it.
    UnprovenHash,
    /// Keeps the order items arrive in: `Vec`, `String`, `VecDeque`, a slice.
    Sequence,
    /// Sets its own order: the B-trees.
    Sorted,
    /// `BinaryHeap`: gives its items out from the greatest down, but holds
    /// them in an order that depends on the one they arrived in.
    Heap,
    /// An integer, whose sum is the same in every order.
    Integer,
    /// `f32` or `f64`, whose sum depends on the order of its terms.
    Float,
    /// `Result` or `Option`: collecting into one collects into its first
    /// argument.
    Wrapper,
    /// A tuple, its parts in `args`.
    Tuple,
    /// Any other type.
    Other,
}

/// A type read from source.
#[derive(Debug, Clone)]
pub(in crate::query) struct Ty<'a> {
    pub(super) class: Class,
    /// Full path for [`Class::Hash`] and [`ASYNC_LOCKS`], else the last segment as written.
    pub(in crate::query) name: String,
    pub(in crate::query) args: Vec<Self>,
    /// The file whose names the type is written in.
    file: &'a str,
    /// What states the type.
    pub(super) basis: &'static str,
}

/// How a lock admits its holders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::query) enum LockKind {
    /// One holder at a time.
    Mutex,
    /// One writer, or many readers.
    RwLock,
    /// One thread at a time, as often as that thread likes.
    Reentrant,
}

/// Cells that hold one value, made on first use.
const LAZY_CELLS: [&str; 5] = ["LazyLock", "OnceLock", "Lazy", "OnceCell", "OnceBox"];

/// Locks whose lock methods return a future: nothing is taken before `.await`.
/// Their types keep the full path as name.
const ASYNC_LOCKS: [&str; 8] = [
    "tokio::sync::Mutex",
    "tokio::sync::RwLock",
    "async_lock::Mutex",
    "async_lock::RwLock",
    "async_std::sync::Mutex",
    "async_std::sync::RwLock",
    "futures::lock::Mutex",
    "futures_util::lock::Mutex",
];

impl Ty<'_> {
    /// Whether it is an integer or a float.
    pub(in crate::query) const fn is_number(&self) -> bool {
        matches!(self.class, Class::Integer | Class::Float)
    }

    /// Whether this is a lock that is taken with `.await`, itself or in a lazy
    /// cell.
    pub(in crate::query) fn is_async_lock(&self) -> bool {
        ASYNC_LOCKS.contains(&self.name.as_str())
            || (LAZY_CELLS.contains(&self.name.as_str())
                && self.args.first().is_some_and(Self::is_async_lock))
    }

    /// The kind of lock this is, itself or in a lazy cell, and the type of
    /// what it guards.
    pub(in crate::query) fn lock(&self) -> Option<(LockKind, Option<&Self>)> {
        let kind = match self.name.rsplit("::").next().unwrap_or_default() {
            "Mutex" | "FairMutex" => LockKind::Mutex,
            "RwLock" => LockKind::RwLock,
            "ReentrantMutex" | "ReentrantLock" => LockKind::Reentrant,
            name if LAZY_CELLS.contains(&name) => return self.args.first()?.lock(),
            _ => return None,
        };
        Some((kind, self.args.last()))
    }

    const fn stated_by(mut self, basis: &'static str) -> Self {
        self.basis = basis;
        self
    }

    /// This type with `Self` read as `owner`.
    pub(super) fn owned_by(mut self, owner: &Self) -> Self {
        if self.name == "Self" {
            return owner.clone().stated_by(self.basis);
        }
        self.args = self
            .args
            .into_iter()
            .map(|arg| arg.owned_by(owner))
            .collect();
        self
    }

    /// One part of a tuple.
    pub(super) fn part(&self, at: usize) -> Option<Self> {
        (self.class == Class::Tuple)
            .then(|| self.args.get(at).cloned())
            .flatten()
            .map(|part| part.stated_by(self.basis))
    }

    /// The type one `Result` or `Option` holds.
    pub(super) fn inside(&self) -> Option<Self> {
        (self.class == Class::Wrapper)
            .then(|| self.args.first().cloned())
            .flatten()
            .map(|inner| inner.stated_by(self.basis))
    }

    /// The type inside any `Result`s and `Option`s.
    pub(super) fn unwrapped(&self) -> &Self {
        match (self.class, self.args.first()) {
            (Class::Wrapper, Some(inner)) => inner.unwrapped(),
            _ => self,
        }
    }
}

/// One struct or type alias declaration.
#[derive(Clone, Copy)]
pub(in crate::query) struct TypeDecl<'a> {
    pub(in crate::query) path: &'a str,
    pub(super) body: &'a str,
    pub(super) is_alias: bool,
}

/// Declarations by repository and last name segment.
pub(in crate::query) type TypeDecls<'a> = BTreeMap<(Option<&'a str>, &'a str), Vec<TypeDecl<'a>>>;

type Fields<'a> = BTreeMap<String, Ty<'a>>;

/// Reads types out of syntax trees, through each file's imports.
pub(in crate::query) struct TypeReader<'a, 'g> {
    imports: &'g Imports<'a>,
    decls: TypeDecls<'a>,
    parser: RefCell<Parser>,
    paths: RefCell<BTreeMap<(FileKey<'a>, String), (Class, String)>>,
    fields: RefCell<BTreeMap<(FileKey<'a>, String), Fields<'a>>>,
    aliases: RefCell<BTreeMap<(FileKey<'a>, String), Option<Ty<'a>>>>,
    returns: RefCell<BTreeMap<&'a str, Option<Ty<'a>>>>,
}

impl<'a, 'g> TypeReader<'a, 'g> {
    pub(in crate::query) const fn new(
        imports: &'g Imports<'a>,
        decls: TypeDecls<'a>,
        parser: Parser,
    ) -> Self {
        Self {
            imports,
            decls,
            parser: RefCell::new(parser),
            paths: RefCell::new(BTreeMap::new()),
            fields: RefCell::new(BTreeMap::new()),
            aliases: RefCell::new(BTreeMap::new()),
            returns: RefCell::new(BTreeMap::new()),
        }
    }

    /// The tree of a stored body, or `None` when it does not parse cleanly.
    pub(in crate::query) fn parse(&self, body: &str) -> Option<Tree> {
        let syntax = parse_rust(&mut self.parser.borrow_mut(), body)?;
        (!syntax.tree.root_node().has_error()).then_some(syntax.tree)
    }

    /// Reads the type at `node`, written in `source`, a body of `file`.
    pub(in crate::query) fn read(&self, node: Node<'_>, source: &str, file: FileKey<'a>) -> Ty<'a> {
        let ty = |class, name: String, args| Ty {
            class,
            name,
            args,
            file: file.1,
            basis: "annotation",
        };
        match node.kind() {
            "reference_type" | "pointer_type" => node.child_by_field_name("type").map_or_else(
                || ty(Class::Other, String::new(), Vec::new()),
                |inner| self.read(inner, source, file),
            ),
            "array_type" => {
                let element = node.child_by_field_name("element");
                let args = element.map(|element| self.read(element, source, file));
                ty(Class::Sequence, "[]".to_owned(), args.into_iter().collect())
            }
            "tuple_type" => {
                let mut cursor = node.walk();
                let parts = node
                    .named_children(&mut cursor)
                    .map(|part| self.read(part, source, file))
                    .collect();
                ty(Class::Tuple, String::new(), parts)
            }
            "generic_type" | "generic_type_with_turbofish" => {
                let mut args: Vec<Ty<'a>> = Vec::new();
                if let Some(list) = node.child_by_field_name("type_arguments") {
                    let mut cursor = list.walk();
                    args.extend(
                        list.named_children(&mut cursor)
                            .filter(|arg| arg.kind() != "lifetime")
                            .map(|arg| self.read(arg, source, file)),
                    );
                }
                let head = node
                    .child_by_field_name("type")
                    .map_or("", |head| text(head, source));
                let (class, name) = self.classify(head, file);
                if class == Class::Other && POINTERS.contains(&name.as_str()) {
                    if let Some(inner) = args.pop() {
                        return inner;
                    }
                }
                if class == Class::Other
                    && let Some(aliased) = self.aliased(&name, file)
                {
                    return aliased;
                }
                // A third argument to a map, or a second to a set, is a
                // hasher the author chose; it may be a fixed one.
                let default_args = if name.ends_with("Set") { 1 } else { 2 };
                let class = match class {
                    Class::Hash | Class::UnprovenHash if args.len() > default_args => Class::Other,
                    _ => class,
                };
                ty(class, name, args)
            }
            _ => {
                let (class, name) = self.classify(text(node, source), file);
                if class == Class::Other
                    && let Some(aliased) = self.aliased(&name, file)
                {
                    return aliased;
                }
                ty(class, name, Vec::new())
            }
        }
    }

    /// The type a path names, read in `file`: its class, and its full path
    /// for a random-order collection.
    fn classify(&self, written: &str, file: FileKey<'a>) -> (Class, String) {
        let key = (file, compact_path(written));
        if let Some(known) = self.paths.borrow().get(&key) {
            return known.clone();
        }
        let written = key.1.as_str();
        let last = |path: &str| path.rsplit("::").next().unwrap_or(path).to_owned();
        let hash_like = |path: &str| {
            RANDOM_ORDER
                .iter()
                .any(|known| last(known) == last(path))
                .then_some(Class::UnprovenHash)
        };
        let found = match resolve_callee(written, self.imports, file) {
            Callee::Imported(path, _) => {
                if RANDOM_ORDER.contains(&path.as_str()) {
                    (Class::Hash, path)
                } else if ASYNC_LOCKS.contains(&path.as_str()) {
                    (class_of_name(&last(&path)), path)
                } else {
                    (class_of_name(&last(&path)), last(&path))
                }
            }
            Callee::Unbound => {
                let path = written.trim_start_matches("::");
                if RANDOM_ORDER.contains(&path) {
                    (Class::Hash, path.to_owned())
                } else {
                    let name = if ASYNC_LOCKS.contains(&path) {
                        path.to_owned()
                    } else {
                        last(path)
                    };
                    (
                        hash_like(path).unwrap_or_else(|| class_of_name(&last(path))),
                        name,
                    )
                }
            }
            Callee::Conflicting(paths) => (
                paths
                    .iter()
                    .find_map(|path| hash_like(path))
                    .unwrap_or(Class::Other),
                last(written),
            ),
            Callee::Unreadable => (hash_like(written).unwrap_or(Class::Other), last(written)),
        };
        self.paths.borrow_mut().insert(key, found.clone());
        found
    }

    /// The type a method's `Self` is, from the `impl` header in its name.
    pub(in crate::query) fn owner_of(&self, method: &str, file: FileKey<'a>) -> Ty<'a> {
        let name = owner_name(method);
        Ty {
            class: self.classify(&name, file).0,
            name,
            args: Vec::new(),
            file: file.1,
            basis: "field",
        }
    }

    /// The declaration `name` means in `file`: the one of that name there, or
    /// the only one in the repository.
    fn declaration(&self, name: &str, (repo, path): FileKey<'a>) -> Option<TypeDecl<'a>> {
        let declared = self.decls.get(&(repo, name))?;
        let mut here = declared.iter().filter(|decl| decl.path == path);
        match (here.next(), here.next(), declared.as_slice()) {
            (Some(only), None, _) | (None, None, [only]) => Some(*only),
            _ => None,
        }
    }

    /// The type an alias stands for, or `None` when `name` is no alias.
    fn aliased(&self, name: &str, file: FileKey<'a>) -> Option<Ty<'a>> {
        let decl = self.declaration(name, file).filter(|d| d.is_alias)?;
        let key = ((file.0, decl.path), name.to_owned());
        if let Some(known) = self.aliases.borrow().get(&key) {
            return known.clone();
        }
        // Entered before it is read, so that an alias of itself ends.
        self.aliases.borrow_mut().insert(key.clone(), None);
        let read = self.parse(decl.body).and_then(|tree| {
            let root = tree.root_node();
            let mut cursor = root.walk();
            let item = root
                .named_children(&mut cursor)
                .find(|node| node.kind() == "type_item")?;
            Some(self.read(item.child_by_field_name("type")?, decl.body, key.0))
        });
        self.aliases.borrow_mut().insert(key, read.clone());
        read
    }

    /// The declaration of the struct `owner` in `repo`.
    pub(in crate::query) fn declared(
        &self,
        owner: &Ty<'a>,
        repo: Option<&'a str>,
    ) -> Option<TypeDecl<'a>> {
        self.declaration(&owner.name, (repo, owner.file))
    }

    /// The type of `owner.field`.
    pub(in crate::query) fn field(
        &self,
        owner: &Ty<'a>,
        field: &str,
        repo: Option<&'a str>,
    ) -> Option<Ty<'a>> {
        let decl = self.declaration(&owner.name, (repo, owner.file))?;
        let key = ((repo, decl.path), owner.name.clone());
        if !self.fields.borrow().contains_key(&key) {
            let read = self.read_fields(&decl, repo);
            self.fields.borrow_mut().insert(key.clone(), read);
        }
        self.fields.borrow().get(&key)?.get(field).cloned()
    }

    fn read_fields(&self, decl: &TypeDecl<'a>, repo: Option<&'a str>) -> Fields<'a> {
        let mut fields = Fields::new();
        let Some(tree) = self.parse(decl.body) else {
            return fields;
        };
        let file = (repo, decl.path);
        let mut read = |name: String, ty: Node<'_>| {
            fields.insert(name, self.read(ty, decl.body, file).stated_by("field"));
        };
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            let mut cursor = node.walk();
            if node.kind() == "field_declaration" {
                if let (Some(name), Some(ty)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("type"),
                ) {
                    read(text(name, decl.body).to_owned(), ty);
                }
            } else if node.kind() == "ordered_field_declaration_list" {
                for (at, ty) in node.children_by_field_name("type", &mut cursor).enumerate() {
                    read(at.to_string(), ty);
                }
            } else {
                pending.extend(node.named_children(&mut cursor));
            }
        }
        fields
    }

    /// The return type of the function `id`, called `name`, whose stored body
    /// is `body`.
    pub(in crate::query) fn returned(
        &self,
        id: &'a str,
        name: &str,
        body: &str,
        file: FileKey<'a>,
    ) -> Option<Ty<'a>> {
        if let Some(known) = self.returns.borrow().get(id) {
            return known.clone();
        }
        let read = self.parse(body).and_then(|tree| {
            let node = function_node(&tree)?.child_by_field_name("return_type")?;
            let ty = self.read(node, body, file).stated_by("function_return");
            Some(ty.owned_by(&self.owner_of(name, file)))
        });
        self.returns.borrow_mut().insert(id, read.clone());
        read
    }

    /// The type an associated function such as `HashMap::new` builds.
    pub(super) fn constructed(&self, path: Node<'_>, source: &str, file: FileKey<'a>) -> Ty<'a> {
        self.read(path, source, file).stated_by("constructor")
    }

    /// A type known without a written name (`vec![]`, `0.5`).
    pub(super) const fn literal(class: Class, file: FileKey<'a>) -> Ty<'a> {
        Ty {
            class,
            name: String::new(),
            args: Vec::new(),
            file: file.1,
            basis: "constructor",
        }
    }
}

fn class_of_name(name: &str) -> Class {
    match name {
        "Vec" | "VecDeque" | "LinkedList" | "String" | "SmallVec" | "ArrayVec" | "IndexMap"
        | "IndexSet" => Class::Sequence,
        "BTreeMap" | "BTreeSet" => Class::Sorted,
        "BinaryHeap" => Class::Heap,
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128"
        | "usize" => Class::Integer,
        "f32" | "f64" => Class::Float,
        "Result" | "Option" => Class::Wrapper,
        _ => Class::Other,
    }
}

/// The type name in a method's qualified name: `Store` in
/// `store::impl<'a, T> Store<'a, T>::names`.
pub(in crate::query) fn owner_name(method: &str) -> String {
    let mut depth = 0_usize;
    let mut plain = String::new();
    for c in method.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    let owner = plain.rsplit_once("::").map_or("", |(owner, _)| owner);
    owner
        .rsplit(|c: char| c == ':' || c.is_whitespace())
        .next()
        .unwrap_or("")
        .to_owned()
}

/// The source text of a node.
pub(super) fn text<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    source.get(node.byte_range()).unwrap_or("")
}

/// The function a stored body holds.
pub(in crate::query) fn function_node(tree: &Tree) -> Option<Node<'_>> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    root.named_children(&mut cursor)
        .find(|node| matches!(node.kind(), "function_item" | "function_signature_item"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_name_reads_every_impl_header_form() {
        for (method, owner) in [
            ("store::Store::names", "Store"),
            ("store::impl<'a, T> Store<'a, T>::names", "Store"),
            ("impl<T: Into<x::Y>> a::Store<T>::names", "Store"),
            ("store::std::iter::Iterator for Store<'_>::next", "Store"),
            ("free", ""),
        ] {
            assert_eq!(owner_name(method), owner, "{method}");
        }
    }

    #[test]
    fn insertion_ordered_maps_are_sequences() {
        assert_eq!(class_of_name("IndexMap"), Class::Sequence);
        assert_eq!(class_of_name("BTreeMap"), Class::Sorted);
        assert_eq!(class_of_name("HashMap"), Class::Other);
    }
}
