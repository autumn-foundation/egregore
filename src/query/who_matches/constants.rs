//! Which lowercase names in a pattern are constants.
//!
//! `fallback => ..` is a binding, unless a constant of that name is in scope:
//! then it takes one value. Only a constant that the source brings into scope
//! may win, by a declaration in the same module, an import or a glob. One of
//! the same name elsewhere says nothing: `kind` and `name` are everyday
//! bindings. A static does not count, because rustc refuses it there.
//!
//! A pattern may shadow a function, so a function is a binding's name too. It
//! still hides a constant that is further away: one behind a glob of the same
//! scope, or one of a scope around it. A module or a type hides nothing,
//! because its name is not that of a value. When an import leads out of what
//! the graph shows, it may be either, and the answer is unclear.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use super::super::async_blocking::regions::last_name;
use super::super::panic_reach::ReachGraph;
use super::paths::{Item, closure_of, crate_name, rust_symbols};
use crate::ir::{GraphRecord, NodeKind, SourceSpan};
use crate::languages::rust::{ImportBindingReader, file_module_path};

/// A module, by the package and the path that name it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Module<'a> {
    package: Option<String>,
    path: String,
    /// The file that holds it, when the source says which. The library, the
    /// binaries and the integration tests of a package all have a module with
    /// the empty path.
    file: Option<&'a str>,
}

impl Module<'_> {
    /// Whether this may name the module `other`, whose file is known.
    fn is(&self, other: &Module<'_>) -> bool {
        self.path == other.path
            && self.package == other.package
            && (self.file.is_none() || self.file == other.file)
    }

    /// Whether code here may name what `holder` declares: a private item is
    /// for its own module and those below it. A `pub(..)` counts as public.
    fn may_name(&self, holder: &Module<'_>, is_public: bool) -> bool {
        let is_below = || {
            holder.path.is_empty()
                || self
                    .path
                    .strip_prefix(&holder.path)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        };
        is_public || (self.package == holder.package && is_below())
    }
}

/// An item of a block that can say what a name in a pattern means.
#[derive(Debug)]
pub(super) enum BlockItem {
    /// The name of a `const`.
    Constant(String),
    /// The name of a `fn`.
    Function(String),
    /// The text of a `use` declaration.
    Use(String),
}

/// What an item is to a name in a pattern.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Meaning {
    Constant,
    Function,
    /// Not a value, so a constant may have the same name.
    Type,
}

impl Meaning {
    fn of(symbol_kind: &str) -> Option<Self> {
        match symbol_kind {
            "const" => Some(Self::Constant),
            "function" => Some(Self::Function),
            "struct" | "enum" | "trait" | "type_alias" => Some(Self::Type),
            _ => None,
        }
    }
}

/// What a name is as a value. Ordered: of several under different `cfg`s, or
/// when the source does not say which target is meant, the greatest counts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Value {
    /// An import that is not followed: a function, a type, a module.
    Unfollowed,
    /// A function: a pattern may shadow it.
    Shadowed,
    /// A constant, unless an import that is not followed hides it.
    Unclear,
    Constant,
}

impl Value {
    /// This, further away than an import that is not followed.
    fn behind_unfollowed(self) -> Self {
        self.min(Self::Unclear)
    }
}

/// The value that has a lowercase name, given the items of each block around it.
pub(super) type ValueOf<'r> = dyn Fn(&str, &[Vec<BlockItem>]) -> Option<Value> + 'r;

/// An item that a module declares.
struct Declaration<'a> {
    module: Module<'a>,
    name: &'a str,
    meaning: Meaning,
    is_public: bool,
}

/// One `use` declaration that may bring a value into scope.
struct Import<'a> {
    module: Module<'a>,
    /// Whether it re-exports what it names.
    is_public: bool,
    /// Bound names, each with its path.
    bindings: Vec<(String, String)>,
    /// Paths opened with a glob.
    globs: Vec<String>,
}

impl<'a> Import<'a> {
    fn read(text: &str, module: Module<'a>, reader: &mut ImportBindingReader) -> Self {
        let bindings = reader.bindings(text);
        let mut globs = Vec::new();
        if text.contains('*') {
            globs = reader.named_paths(text);
            globs.retain(|path| bindings.iter().all(|(_, bound)| bound != path));
        }
        Self {
            module,
            is_public: text.trim_start().starts_with("pub"),
            bindings,
            globs,
        }
    }
}

/// What the files of one repository declare, by position.
#[derive(Default)]
struct Files<'a> {
    packages: BTreeMap<&'a str, String>,
    /// Inline modules that hold something, with their qualified names.
    modules: BTreeMap<&'a str, Vec<(SourceSpan, &'a str)>>,
    /// The modules that `mod c;` puts in another file: where that stands, and
    /// the qualified name.
    outlined: BTreeSet<(&'a str, &'a str)>,
    /// Functions, `impl`s, traits and every other symbol.
    symbols: BTreeMap<&'a str, Vec<SourceSpan>>,
}

impl<'a> Files<'a> {
    /// The module around the byte `at` of `file`.
    fn module_at(&self, file: &'a str, at: usize) -> Module<'a> {
        let innermost = self
            .modules
            .get(file)
            .into_iter()
            .flatten()
            .filter(|(span, _)| span.start_byte < at && at < span.end_byte)
            .max_by_key(|(span, _)| span.start_byte);
        Module {
            package: self.packages.get(file).cloned(),
            path: innermost.map_or_else(
                || file_module_path(file).join("::"),
                |(_, name)| (*name).to_owned(),
            ),
            file: Some(file),
        }
    }

    /// Whether `span` lies inside another symbol of `file`.
    fn is_inside_symbol(&self, file: &str, span: SourceSpan) -> bool {
        self.symbols.get(file).into_iter().flatten().any(|outer| {
            outer.start_byte <= span.start_byte && span.end_byte <= outer.end_byte && *outer != span
        })
    }

    /// The one crate root of `package` that declares the module `below`, or the
    /// library when a path names the package.
    fn root(&self, package: &str, below: Option<&String>) -> Option<&'a str> {
        let mut roots = self.packages.iter().filter(|(file, owner)| {
            *owner == package
                && file_module_path(file).is_empty()
                && below.map_or_else(
                    || file.ends_with("src/lib.rs"),
                    |path| {
                        let top = path.split("::").next().unwrap_or(path);
                        self.outlined.contains(&(**file, top))
                    },
                )
        });
        let only = roots.next().map(|(file, _)| *file);
        only.filter(|_| roots.next().is_none())
    }

    /// Whether the repository has the module `path` of `package`.
    fn has_module(&self, package: Option<&String>, path: &str) -> bool {
        let inline = self
            .modules
            .iter()
            .flat_map(|(file, inside)| inside.iter().map(move |(_, name)| (*file, *name)));
        inline
            .chain(self.outlined.iter().copied())
            .any(|(file, name)| name == path && self.packages.get(file) == package)
    }

    fn holds(&self, file: &str, module: &str) -> bool {
        file_module_path(file).join("::") == module
            || self
                .modules
                .get(file)
                .is_some_and(|inline| inline.iter().any(|(_, name)| *name == module))
    }
}

/// The constants of one repository, and how lowercase names reach them.
pub(super) struct Constants<'a, 'g> {
    /// Lowercase names that some constant has or is given by an import.
    names: BTreeSet<String>,
    /// Items of a module: none of an `impl`, trait or body. Every constant,
    /// and the functions and types whose name matters to one of `names`.
    declared: Vec<Declaration<'a>>,
    imports: Vec<Import<'a>>,
    files: Files<'a>,
    packages: &'g BTreeSet<String>,
    reader: Option<RefCell<ImportBindingReader>>,
}

impl<'a, 'g> Constants<'a, 'g> {
    pub(super) fn new(
        graph: &ReachGraph<'a, '_>,
        packages: &'g BTreeSet<String>,
        in_repo: impl Fn(&str) -> bool,
    ) -> Self {
        let mut constants = Self {
            names: BTreeSet::new(),
            declared: Vec::new(),
            imports: Vec::new(),
            files: Files::default(),
            packages,
            reader: None,
        };
        let Some(mut reader) = ImportBindingReader::new() else {
            return constants;
        };
        let mut found = Vec::new();
        for (record, kind, symbol) in rust_symbols(graph).filter(|(.., it)| in_repo(it.id)) {
            let GraphRecord::Node {
                span: Some(span),
                visibility,
                ..
            } = record
            else {
                continue;
            };
            let symbols = constants.files.symbols.entry(symbol.path).or_default();
            symbols.push(*span);
            if let Some(meaning) = Meaning::of(kind) {
                let is_public = visibility.as_deref() != Some("private");
                found.push((
                    last_name(symbol.name),
                    symbol.path,
                    *span,
                    meaning,
                    is_public,
                ));
            }
        }
        let (modules, imports) = modules_and_imports(graph, &in_repo);
        let renames = renames(&imports, &mut reader);
        let of_constants = found
            .iter()
            .filter(|(.., meaning, _)| *meaning == Meaning::Constant)
            .map(|(name, ..)| *name);
        constants.names = lowercase_names(of_constants, &renames);
        if constants.names.is_empty() {
            return constants;
        }
        // What those names stand for, through each rename on the way.
        let mut originals: BTreeSet<&str> = BTreeSet::new();
        loop {
            let known = originals.len();
            for (bound, path) in &renames {
                if constants.names.contains(bound) || originals.contains(bound.as_str()) {
                    originals.insert(last_name(path));
                }
            }
            if originals.len() == known {
                break;
            }
        }
        found.retain(|(name, .., meaning, _)| {
            *meaning == Meaning::Constant
                || constants.names.contains(*name)
                || originals.contains(name)
        });
        for (id, record) in &graph.nodes {
            if let GraphRecord::Node {
                repo_relative_path: Some(path),
                ..
            } = record
                && let Some((package, _)) = record.owning_package()
                && in_repo(id)
            {
                let packages = &mut constants.files.packages;
                packages.insert(path, crate_name(package));
            }
        }
        for (file, span, name) in modules {
            // `mod c;` only names a module of another file.
            let is_inline = |inner: &SourceSpan| {
                span.start_byte < inner.start_byte && inner.end_byte < span.end_byte
            };
            let symbols = constants.files.symbols.get(file).into_iter().flatten();
            let has_import = imports
                .iter()
                .any(|(path, inner, _)| *path == file && is_inline(inner));
            if !has_import && !symbols.into_iter().any(is_inline) {
                constants.files.outlined.insert((file, name));
                continue;
            }
            let inline = constants.files.modules.entry(file).or_default();
            inline.push((span, name));
        }
        let files = &constants.files;
        constants.declared = found
            .iter()
            .filter(|(_, file, span, ..)| !files.is_inside_symbol(file, *span))
            .map(|(name, file, span, meaning, is_public)| Declaration {
                module: files.module_at(file, span.start_byte),
                name,
                meaning: *meaning,
                is_public: *is_public,
            })
            .collect();
        // A `use` in a body ends with its block: see `is_in_scope`.
        constants.imports = imports
            .into_iter()
            .filter(|(file, span, _)| !files.is_inside_symbol(file, *span))
            .map(|(file, span, text)| {
                Import::read(text, files.module_at(file, span.start_byte), &mut reader)
            })
            .collect();
        constants.reader = Some(RefCell::new(reader));
        constants
    }

    /// What `name`, alone in a pattern of `item`, is; `None` without a value of
    /// that name. `nearby` are the items of each block around the pattern, the
    /// nearest last. The nearest scope that has such a value decides.
    pub(super) fn in_scope(
        &self,
        name: &str,
        nearby: &[Vec<BlockItem>],
        item: &Item<'a>,
    ) -> Option<Value> {
        let span = item.function.span.filter(|_| self.names.contains(name))?;
        let reader = self.reader.as_ref()?;
        let module = self.files.module_at(item.function.path, span.start_byte);
        let mut seen = Seen::new();
        let mut scopes = Vec::new();
        for block in nearby.iter().rev() {
            let mut imports = Vec::new();
            let mut named = Vec::new();
            for local in block {
                match local {
                    BlockItem::Constant(it) if it == name => named.push(Value::Constant),
                    BlockItem::Function(it) if it == name => named.push(Value::Shadowed),
                    BlockItem::Constant(_) | BlockItem::Function(_) => {}
                    BlockItem::Use(text) => {
                        let mut reader = reader.borrow_mut();
                        imports.push(Import::read(text, module.clone(), &mut reader));
                    }
                }
            }
            for import in &imports {
                named.extend(self.named(import, name, &mut seen));
            }
            let globs = imports.iter();
            let globbed = globs.filter_map(|import| self.globbed(import, name, &mut seen));
            // Names win over globs of the same block.
            scopes.extend([named.into_iter().max(), globbed.max()]);
        }
        scopes.push(self.value(&module, name, &module, &mut seen));
        nearest(scopes)
    }

    /// The value `name` of `module`, as far as the module `from` may name it.
    fn value(
        &self,
        module: &Module<'a>,
        name: &str,
        from: &Module<'a>,
        seen: &mut Seen<'a>,
    ) -> Option<Value> {
        let key = (module.clone(), from.clone(), name.to_owned());
        if let Some(known) = seen.get(&key) {
            return *known;
        }
        // Ends a circle of re-exports.
        seen.insert(key.clone(), None);
        // What a module names itself, it does not take from a glob. That holds
        // too when `from` may not see it.
        let mut named = Vec::new();
        for item in self.declared.iter().filter(|item| {
            item.name == name && item.meaning != Meaning::Type && module.is(&item.module)
        }) {
            let value = if item.meaning == Meaning::Constant {
                Value::Constant
            } else {
                Value::Shadowed
            };
            let is_visible = from.may_name(&item.module, item.is_public);
            named.push((&item.module, value, is_visible));
        }
        let imports = || {
            let all = self.imports.iter();
            all.filter(|import| module.is(&import.module))
        };
        for import in imports() {
            if let Some(value) = self.named(import, name, seen) {
                let is_visible = from.may_name(&import.module, import.is_public);
                named.push((&import.module, value, is_visible));
            }
        }
        let mut value = named
            .iter()
            .filter(|(.., is_visible)| *is_visible)
            .map(|(_, value, _)| *value)
            .max();
        for import in imports().filter(|it| from.may_name(&it.module, it.is_public)) {
            let beside = named
                .iter()
                .filter(|(holder, ..)| **holder == import.module);
            let globbed = match beside.map(|(_, value, _)| *value).max() {
                None => self.globbed(import, name, seen),
                Some(Value::Unfollowed) => self
                    .globbed(import, name, seen)
                    .map(Value::behind_unfollowed),
                Some(_) => None,
            };
            value = value.max(globbed);
        }
        seen.insert(key, value);
        value
    }

    /// The value that `import` binds to `name`.
    fn named(&self, import: &Import<'a>, name: &str, seen: &mut Seen<'a>) -> Option<Value> {
        let from = &import.module;
        let paths = import.bindings.iter().filter(|(bound, _)| bound == name);
        paths
            // One segment is a crate or a module.
            .filter_map(|(_, path)| path.rsplit_once("::"))
            .filter_map(|(owner, last)| {
                let owner = self.opened(owner, from);
                self.value(&owner, last, from, seen).or_else(|| {
                    let is_type = self.is_type(&owner, last, &mut BTreeSet::new());
                    (!is_type).then_some(Value::Unfollowed)
                })
            })
            .max()
    }

    /// The value `name` behind a glob of `import`.
    fn globbed(&self, import: &Import<'a>, name: &str, seen: &mut Seen<'a>) -> Option<Value> {
        let from = &import.module;
        let globs = import.globs.iter();
        globs
            .filter_map(|path| self.value(&self.opened(path, from), name, from, seen))
            .max()
    }

    /// Whether `module` declares or re-exports a type or a module `name`.
    /// `seen` ends a circle of re-exports.
    fn is_type(
        &self,
        module: &Module<'a>,
        name: &str,
        seen: &mut BTreeSet<(Module<'a>, String)>,
    ) -> bool {
        if !seen.insert((module.clone(), name.to_owned())) {
            return false;
        }
        let path = if module.path.is_empty() {
            name.to_owned()
        } else {
            format!("{}::{name}", module.path)
        };
        let is_declared = self.files.has_module(module.package.as_ref(), &path)
            || self.declared.iter().any(|item| {
                item.meaning == Meaning::Type && item.name == name && module.is(&item.module)
            });
        is_declared
            || self
                .imports
                .iter()
                .filter(|import| module.is(&import.module))
                .any(|import| {
                    let from = &import.module;
                    let mut named = import.bindings.iter().filter(|(bound, _)| bound == name);
                    named.any(|(_, path)| {
                        // One segment is a crate or a module.
                        path.rsplit_once("::").is_none_or(|(owner, last)| {
                            self.is_type(&self.opened(owner, from), last, seen)
                        })
                    }) || import
                        .globs
                        .iter()
                        .any(|path| self.is_type(&self.opened(path, from), name, seen))
                })
    }

    /// The module that `path` means in a `use` of the module `from`.
    fn opened(&self, path: &str, from: &Module<'a>) -> Module<'a> {
        let mut package = from.package.clone();
        let mut full: Vec<&str> = from.path.split("::").filter(|it| !it.is_empty()).collect();
        let path = path.trim_start_matches("::");
        let mut is_same_target = true;
        for (at, segment) in path.split("::").enumerate() {
            match segment {
                "crate" => full.clear(),
                "self" => {}
                "super" => {
                    full.pop();
                }
                _ if at == 0 && self.packages.contains(segment) => {
                    package = Some(segment.to_owned());
                    full.clear();
                    is_same_target = false;
                }
                _ => full.push(segment),
            }
        }
        let path = full.join("::");
        let file = from
            .file
            .filter(|file| is_same_target && self.files.holds(file, &path))
            .or_else(|| {
                let root = path.is_empty().then_some(package.as_deref())??;
                self.files.root(root, is_same_target.then_some(&from.path))
            });
        Module {
            package,
            path,
            file,
        }
    }
}

/// The names already looked up: in which module, for which one, and the answer.
type Seen<'a> = BTreeMap<(Module<'a>, Module<'a>, String), Option<Value>>;

/// The value that counts among those of `scopes`, the nearest first.
fn nearest(scopes: Vec<Option<Value>>) -> Option<Value> {
    let mut is_doubtful = false;
    for value in scopes.into_iter().flatten() {
        if value == Value::Unfollowed {
            is_doubtful = true;
        } else if is_doubtful {
            return Some(value.behind_unfollowed());
        } else {
            return Some(value);
        }
    }
    is_doubtful.then_some(Value::Unfollowed)
}

type Positioned<'a> = Vec<(&'a str, SourceSpan, &'a str)>;

/// The Rust modules and `use` declarations: file, span and name of each.
fn modules_and_imports<'a>(
    graph: &ReachGraph<'a, '_>,
    in_repo: impl Fn(&str) -> bool,
) -> (Positioned<'a>, Positioned<'a>) {
    let (mut modules, mut imports) = (Vec::new(), Vec::new());
    for (id, record) in &graph.nodes {
        let GraphRecord::Node {
            kind: kind @ (NodeKind::Module | NodeKind::Import),
            name: Some(name),
            repo_relative_path: Some(path),
            language: Some(language),
            span: Some(span),
            ..
        } = *record
        else {
            continue;
        };
        if language == "rust" && in_repo(id) {
            let into = if *kind == NodeKind::Module {
                &mut modules
            } else {
                &mut imports
            };
            into.push((path.as_str(), *span, name.as_str()));
        }
    }
    (modules, imports)
}

/// Each name that a `use .. as ..` gives, with the path it stands for.
fn renames(imports: &Positioned<'_>, reader: &mut ImportBindingReader) -> Vec<(String, String)> {
    imports
        .iter()
        .filter(|(.., text)| text.contains(" as "))
        .flat_map(|(.., text)| reader.bindings(text))
        .filter(|(bound, path)| bound != last_name(path))
        .collect()
}

/// The lowercase ones among `constants` and the names that `renames` give to
/// one of them.
fn lowercase_names<'a>(
    constants: impl Iterator<Item = &'a str>,
    renames: &[(String, String)],
) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = constants.map(str::to_owned).collect();
    let given = closure_of(renames.to_vec(), |path| names.contains(last_name(path)));
    names.extend(given);
    names.retain(|name| !name.starts_with(char::is_uppercase));
    names
}
