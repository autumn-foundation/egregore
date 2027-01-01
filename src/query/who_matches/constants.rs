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
//!
//! A path to a constant may start at, or lead through, a name that a `use`
//! gives to a module. Such a name is followed like any other, the nearest
//! first, before a module of that name further away is taken.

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
    /// The path of `name` in this module.
    fn path_of(&self, name: &str) -> String {
        if self.path.is_empty() {
            name.to_owned()
        } else {
            format!("{}::{name}", self.path)
        }
    }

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
    /// How many of the blocks around a pattern its paths can see.
    depth: usize,
}

impl<'a> Import<'a> {
    fn read(
        text: &str,
        module: Module<'a>,
        depth: usize,
        reader: &mut ImportBindingReader,
    ) -> Self {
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
            depth,
        }
    }
}

/// What the files of one repository declare, by position.
#[derive(Default)]
struct Files<'a> {
    packages: BTreeMap<&'a str, String>,
    /// The files that may be the root of a crate.
    roots: BTreeSet<&'a str>,
    /// Inline modules that hold something, with their qualified names.
    modules: BTreeMap<&'a str, Vec<(SourceSpan, &'a str)>>,
    /// The modules that `mod c;` puts in another file: where that stands, and
    /// the qualified name.
    outlined: BTreeSet<(&'a str, &'a str)>,
    /// The files that declare each module, of either kind, by qualified name.
    declaring: BTreeMap<&'a str, BTreeSet<&'a str>>,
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
        let mut roots = self.roots.iter().filter(|file| {
            self.packages.get(*file).is_some_and(|it| it == package)
                && below.map_or_else(
                    || file.ends_with("src/lib.rs"),
                    |path| {
                        let top = path.split("::").next().unwrap_or(path);
                        self.outlined.contains(&(**file, top))
                    },
                )
        });
        let only = roots.next().copied();
        only.filter(|_| roots.next().is_none())
    }

    /// Whether the source of `module` declares the module `name` in it.
    fn declares(&self, module: &Module<'_>, name: &str) -> bool {
        self.has_module(module, &module.path_of(name))
    }

    /// Whether the repository has `module`: it is a crate root, or declared.
    fn has(&self, module: &Module<'_>) -> bool {
        module.path.is_empty() || module.file.is_some() || self.has_module(module, &module.path)
    }

    /// Whether the package of `beside` declares the module `path`, in the file
    /// of `beside` when that is known.
    fn has_module(&self, beside: &Module<'_>, path: &str) -> bool {
        self.declaring.get(path).into_iter().flatten().any(|file| {
            beside.file.is_none_or(|it| it == *file)
                && self.packages.get(file) == beside.package.as_ref()
        })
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
    /// By the path of the module around each.
    imports: BTreeMap<String, Vec<Import<'a>>>,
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
            imports: BTreeMap::new(),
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
        // A type that an import renames may hide a module.
        let given_a_name: BTreeSet<&str> =
            renames.iter().map(|(_, path)| last_name(path)).collect();
        found.retain(|(name, .., meaning, _)| {
            *meaning == Meaning::Constant
                || (*meaning == Meaning::Type && given_a_name.contains(name))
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
                if file_module_path(path).is_empty() {
                    constants.files.roots.insert(path);
                }
            }
        }
        for (file, span, name) in modules {
            let declaring = &mut constants.files.declaring;
            declaring.entry(name).or_default().insert(file);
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
        for (file, span, text) in imports {
            if !files.is_inside_symbol(file, span) {
                let module = files.module_at(file, span.start_byte);
                let beside = constants.imports.entry(module.path.clone()).or_default();
                beside.push(Import::read(text, module, 0, &mut reader));
            }
        }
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
        let blocks: Vec<Vec<Import<'a>>> = nearby
            .iter()
            .enumerate()
            .map(|(at, block)| {
                let uses = block.iter().filter_map(|local| match local {
                    BlockItem::Use(text) => Some(text),
                    BlockItem::Constant(_) | BlockItem::Function(_) => None,
                });
                uses.map(|text| {
                    Import::read(text, module.clone(), at + 1, &mut reader.borrow_mut())
                })
                .collect()
            })
            .collect();
        let mut seen = Seen {
            blocks: &blocks,
            values: BTreeMap::new(),
            modules: BTreeMap::new(),
            opened: BTreeMap::new(),
        };
        let mut scopes = Vec::new();
        for (block, imports) in nearby.iter().zip(&blocks).rev() {
            let mut named = block
                .iter()
                .filter_map(|local| match local {
                    BlockItem::Constant(it) if it == name => Some(Value::Constant),
                    BlockItem::Function(it) if it == name => Some(Value::Shadowed),
                    BlockItem::Constant(_) | BlockItem::Function(_) | BlockItem::Use(_) => None,
                })
                .max();
            for import in imports {
                named = named.max(self.named(import, name, &mut seen));
            }
            let globs = imports.iter();
            let globbed = globs.filter_map(|import| self.globbed(import, name, &mut seen));
            // Names win over globs of the same block.
            scopes.extend([named, globbed.max()]);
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
        seen: &mut Seen<'_, 'a>,
    ) -> Option<Value> {
        let key = (module.clone(), from.clone(), name.to_owned());
        if let Some(known) = seen.values.get(&key) {
            return *known;
        }
        // Ends a circle of re-exports.
        seen.values.insert(key.clone(), None);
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
        for import in self.imports_of(module) {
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
        for import in self
            .imports_of(module)
            .filter(|it| from.may_name(&it.module, it.is_public))
        {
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
        seen.values.insert(key, value);
        value
    }

    /// The imports that stand in `module`.
    fn imports_of(&self, module: &Module<'a>) -> impl Iterator<Item = &Import<'a>> {
        let beside = self.imports.get(&module.path).into_iter().flatten();
        beside.filter(move |import| module.is(&import.module))
    }

    /// The value that `import` binds to `name`.
    fn named(&self, import: &Import<'a>, name: &str, seen: &mut Seen<'_, 'a>) -> Option<Value> {
        let from = &import.module;
        let paths = import.bindings.iter().filter(|(bound, _)| bound == name);
        paths
            // One segment is a crate or a module.
            .filter_map(|(_, path)| path.rsplit_once("::"))
            .filter_map(|(owner, last)| {
                let owners = self.opened(owner, import, seen);
                let values = owners
                    .iter()
                    .filter_map(|owner| self.value(owner, last, from, seen));
                values.max().or_else(|| {
                    let is_type = owners.iter().any(|owner| {
                        let found = self.modules(owner, last, from, seen);
                        found.is_some_and(|found| !found.is_empty())
                    });
                    (!is_type).then_some(Value::Unfollowed)
                })
            })
            .max()
    }

    /// The value `name` behind a glob of `import`.
    fn globbed(&self, import: &Import<'a>, name: &str, seen: &mut Seen<'_, 'a>) -> Option<Value> {
        let mut found = None;
        for path in &import.globs {
            for module in self.opened(path, import, seen) {
                found = found.max(self.value(&module, name, &import.module, seen));
            }
        }
        found
    }

    /// The modules and types that `name` may mean in `module`, as far as the
    /// module `from` may name them.
    fn modules(
        &self,
        module: &Module<'a>,
        name: &str,
        from: &Module<'a>,
        seen: &mut Seen<'_, 'a>,
    ) -> Meant<'a> {
        let key = (0, module.clone(), from.clone(), name.to_owned());
        if let Some(known) = seen.modules.get(&key) {
            return known.clone();
        }
        // Ends a circle of re-exports.
        seen.modules.insert(key.clone(), None);
        let is_declared = self.files.declares(module, name)
            || self.declared.iter().any(|item| {
                item.meaning == Meaning::Type && item.name == name && module.is(&item.module)
            });
        let mut meant = is_declared.then(|| vec![self.child(module, name)]);
        // As for a value, a name that `from` may not see still hides a glob.
        let mut is_hidden = false;
        for import in self.imports_of(module) {
            let bound = self.bound(import, name, seen);
            if from.may_name(&import.module, import.is_public) {
                add(&mut meant, bound);
            } else {
                is_hidden |= bound.is_some();
            }
        }
        if meant.is_none() && !is_hidden {
            for import in self.imports_of(module) {
                if from.may_name(&import.module, import.is_public) {
                    add(&mut meant, self.modules_behind_globs(import, name, seen));
                }
            }
        }
        seen.modules.insert(key, meant.clone());
        meant
    }

    /// The same for the imports of the block `depth`, counted from 1.
    fn modules_of_block(
        &self,
        depth: usize,
        name: &str,
        from: &Module<'a>,
        seen: &mut Seen<'_, 'a>,
    ) -> Meant<'a> {
        let key = (depth, from.clone(), from.clone(), name.to_owned());
        if let Some(known) = seen.modules.get(&key) {
            return known.clone();
        }
        seen.modules.insert(key.clone(), None);
        let imports = &seen.blocks[depth - 1];
        let mut meant = None;
        for import in imports {
            add(&mut meant, self.bound(import, name, seen));
        }
        if meant.is_none() {
            for import in imports {
                add(&mut meant, self.modules_behind_globs(import, name, seen));
            }
        }
        seen.modules.insert(key, meant.clone());
        meant
    }

    /// The modules and types that `import` binds to `name`.
    fn bound(&self, import: &Import<'a>, name: &str, seen: &mut Seen<'_, 'a>) -> Meant<'a> {
        let mut meant = None;
        for (_, path) in import.bindings.iter().filter(|(bound, _)| bound == name) {
            let split = path
                .rsplit_once("::")
                .filter(|(_, last)| !matches!(*last, "self" | "super"));
            let Some((owner, last)) = split else {
                // A crate or a module, never a value.
                add(&mut meant, Some(self.opened(path, import, seen)));
                continue;
            };
            let owners = self.opened(owner, import, seen);
            if owners.is_empty() {
                add(&mut meant, Some(Vec::new()));
            }
            for owner in owners {
                let found = self.modules(&owner, last, &import.module, seen);
                // What a module of the repository does not show is a value.
                let is_outside = found.is_none() && !self.files.has(&owner);
                add(&mut meant, found.or_else(|| is_outside.then(Vec::new)));
            }
        }
        meant
    }

    /// The modules and types `name` behind the globs of `import`.
    fn modules_behind_globs(
        &self,
        import: &Import<'a>,
        name: &str,
        seen: &mut Seen<'_, 'a>,
    ) -> Meant<'a> {
        let mut meant = None;
        for path in &import.globs {
            for module in self.opened(path, import, seen) {
                add(
                    &mut meant,
                    self.modules(&module, name, &import.module, seen),
                );
            }
        }
        meant
    }

    /// The modules that `path` may mean in `import`. None, when it leads out
    /// of what the graph shows. A name that nothing declares or imports is
    /// taken for a module below: a macro may declare it.
    fn opened(&self, path: &str, import: &Import<'a>, seen: &mut Seen<'_, 'a>) -> Vec<Module<'a>> {
        let from = &import.module;
        let key = (import.depth, from.clone(), path.to_owned());
        if let Some(known) = seen.opened.get(&key) {
            return known.clone();
        }
        let mut here = vec![from.clone()];
        let inner = path.trim_start_matches("::");
        let is_of_a_crate = inner.len() < path.len();
        for (at, segment) in inner.split("::").map(str::trim).enumerate() {
            here = match segment {
                "self" => here,
                "crate" => here.iter().map(|it| self.at(it, String::new())).collect(),
                "super" => here
                    .iter()
                    .map(|it| {
                        let above = it.path.rsplit_once("::").map_or("", |(above, _)| above);
                        self.at(it, above.to_owned())
                    })
                    .collect(),
                _ if at == 0 => {
                    let meant = if is_of_a_crate {
                        None
                    } else {
                        (1..=import.depth)
                            .rev()
                            .find_map(|depth| self.modules_of_block(depth, segment, from, seen))
                            .or_else(|| self.modules(from, segment, from, seen))
                    };
                    meant.unwrap_or_else(|| {
                        vec![if self.packages.contains(segment) {
                            Module {
                                package: Some(segment.to_owned()),
                                path: String::new(),
                                file: self.files.root(segment, None),
                            }
                        } else {
                            self.child(from, segment)
                        }]
                    })
                }
                _ => {
                    let mut next = Some(Vec::new());
                    for module in &here {
                        let meant = self.modules(module, segment, from, seen);
                        add(
                            &mut next,
                            meant.or_else(|| Some(vec![self.child(module, segment)])),
                        );
                    }
                    next.unwrap_or_default()
                }
            };
        }
        seen.opened.insert(key, here.clone());
        here
    }

    /// The module `name` in `module`.
    fn child(&self, module: &Module<'a>, name: &str) -> Module<'a> {
        self.at(module, module.path_of(name))
    }

    /// The module `path` of the target that holds `beside`.
    fn at(&self, beside: &Module<'a>, path: String) -> Module<'a> {
        let file = beside
            .file
            .filter(|file| self.files.holds(file, &path))
            .or_else(|| {
                let root = path.is_empty().then_some(beside.package.as_deref())??;
                self.files.root(root, Some(&beside.path))
            });
        Module {
            package: beside.package.clone(),
            path,
            file,
        }
    }
}

/// The modules and types that a name may mean: several under different `cfg`s.
/// `None` when nothing has that name, and an empty list when an import gives it
/// to something that the graph does not show.
type Meant<'a> = Option<Vec<Module<'a>>>;

/// Adds what `more` has to `meant`.
fn add<'a>(meant: &mut Meant<'a>, more: Meant<'a>) {
    let Some(more) = more else {
        return;
    };
    let known = meant.get_or_insert_default();
    for module in more {
        if !known.contains(&module) {
            known.push(module);
        }
    }
}

/// What one look for a name has found so far.
struct Seen<'s, 'a> {
    /// The imports of each block around the pattern, the nearest last.
    blocks: &'s [Vec<Import<'a>>],
    /// In which module, for which one, the name, and the answer.
    values: BTreeMap<(Module<'a>, Module<'a>, String), Option<Value>>,
    /// The same for modules, by block too: 0 is the module itself.
    modules: BTreeMap<(usize, Module<'a>, Module<'a>, String), Meant<'a>>,
    /// What the paths of imports open, by block, module and text.
    opened: BTreeMap<(usize, Module<'a>, String), Vec<Module<'a>>>,
}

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
