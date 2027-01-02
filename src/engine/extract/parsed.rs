//! One file, as far as it can be understood alone.

use std::collections::HashMap;
use std::ops::Range;

use crate::engine::store::pack::{Mark, Span};
use crate::engine::store::{Properties, Value};
use crate::extract::{SYNTAX_ERROR, language_of};
use crate::ir::{EdgeLabel as Said, EntryPointKind, GraphRecord, NodeKind, SourceSpan, SymbolRole};
use crate::languages::common::syntax_error_places;
use crate::languages::cross_file::ImportNode;
use crate::redaction::{RedactionTally, redact_code_graph_nodes};

use crate::engine::extract::error::ExtractError;

/// What the extractor keeps of one source file. It is a small part of its
/// records: no text is there twice, and no field is empty.
#[derive(Debug)]
pub struct Parsed {
    /// The hash of the bytes.
    pub content_hash: String,
    /// The hash of the code without its layout and comments.
    pub code_hash: String,
    /// The size in bytes.
    pub size: u64,
    /// The record ID of the file.
    pub id: String,
    pub span: Span,
    pub role: Option<SymbolRole>,
    pub cfg: Vec<String>,
    pub symbols: Vec<Symbol>,
    /// The source texts of the symbols. The text of a method is inside that of
    /// its `impl`, and that one inside its module, so most need no room.
    sources: String,
    /// The edges inside the file.
    pub links: Vec<Inside>,
    pub imports: Vec<Import>,
    pub marks: Vec<(Span, Mark)>,
    /// The secrets that a marker replaced, in the texts of this file.
    pub redacted: RedactionTally,
}

/// An edge inside a file.
#[derive(Debug, Clone, Copy)]
pub struct Inside {
    pub link: Link,
    /// The place of the source in [`Parsed::symbols`]. `None` is the file.
    source: Option<u32>,
    target: u32,
}

/// An edge between two symbols of one file, or from the file to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Contains,
    /// The text of the source looks like a call of the target. It can be a
    /// guess: [`crate::engine::extract::wants`] asks the resolver.
    CallText,
    References,
    Implements,
}

/// A function, a type, a module or another thing with a name.
#[derive(Debug)]
pub struct Symbol {
    pub id: String,
    pub span: Span,
    pub role: Option<SymbolRole>,
    pub cfg: Vec<String>,
    /// Everything else, without the source text: see [`Parsed::source`].
    pub properties: Properties,
    /// Where its source text is in [`Parsed::sources`].
    source: Option<Range<usize>>,
}

/// One import declaration.
#[derive(Debug)]
pub struct Import {
    /// The record ID of the file or module that has it.
    pub owner: String,
    pub text: String,
    pub span: Span,
    pub role: Option<SymbolRole>,
    pub doc: Option<String>,
}

/// The place of a record.
pub const fn span(span: SourceSpan) -> Span {
    Span {
        start_byte: span.start_byte as u64,
        end_byte: span.end_byte as u64,
        start_line: span.start_line as u64,
        end_line: span.end_line as u64,
        columns: match (span.start_column, span.end_column) {
            (Some(start), Some(end)) => Some((start as u64, end as u64)),
            _ => None,
        },
    }
}

impl Parsed {
    /// Takes the records of one file apart. `path` is for the errors.
    ///
    /// It masks secrets first, as `eg scan` does. Everything after that, the
    /// hash of a body included, sees only the marker.
    pub fn new(
        path: &str,
        bytes: &[u8],
        mut records: Vec<GraphRecord>,
    ) -> Result<Self, ExtractError> {
        let redacted = redact_code_graph_nodes(&mut records);
        let mut parsed = Self {
            content_hash: blake3::hash(bytes).to_hex().to_string(),
            code_hash: String::new(),
            size: bytes.len() as u64,
            id: String::new(),
            span: Span {
                start_byte: 0,
                end_byte: 0,
                start_line: 1,
                end_line: 0,
                columns: None,
            },
            role: None,
            cfg: Vec::new(),
            symbols: Vec::new(),
            sources: String::new(),
            links: Vec::new(),
            imports: Vec::new(),
            marks: Vec::new(),
            redacted,
        };
        // The place of each import, so its edge can name the owner.
        let mut imports: HashMap<String, usize> = HashMap::new();
        let mut edges = Vec::new();
        for record in records {
            match record {
                GraphRecord::Edge {
                    label,
                    source,
                    target,
                    ..
                } => edges.push((label, source, target)),
                node @ GraphRecord::Node { .. } => {
                    parsed.node(path, &node, &mut imports)?;
                }
                GraphRecord::Tombstone { .. } => {
                    return Err(no_place(path, "a tombstone"));
                }
            }
        }
        let mut links = Vec::new();
        let mut symbols: HashMap<&str, u32> = HashMap::new();
        for (place, symbol) in parsed.symbols.iter().enumerate() {
            let place = u32::try_from(place).map_err(|_| no_place(path, "so many symbols"))?;
            symbols.insert(&symbol.id, place);
        }
        for (label, source, target) in edges {
            let link = match label {
                Said::Imports => {
                    if let Some(place) = imports.get(&target) {
                        parsed.imports[*place].owner = source;
                        continue;
                    }
                    return Err(no_place(path, "an import of something else"));
                }
                // The other targets are the file itself and its marks.
                Said::Contains if !symbols.contains_key(target.as_str()) => continue,
                Said::Contains | Said::Defines => Link::Contains,
                Said::Calls => Link::CallText,
                Said::References => Link::References,
                Said::Implements => Link::Implements,
                other => return Err(no_place(path, other.as_str())),
            };
            let Some(&target) = symbols.get(target.as_str()) else {
                return Err(no_place(path, "an edge to something that is no symbol"));
            };
            let source = match symbols.get(source.as_str()) {
                Some(&source) => Some(source),
                None if source == parsed.id => None,
                None => return Err(no_place(path, "an edge from something that is no symbol")),
            };
            links.push(Inside {
                link,
                source,
                target,
            });
        }
        parsed.links = links;
        parsed.pack_sources();
        // An extractor keeps every file of its repository.
        parsed.symbols.shrink_to_fit();
        parsed.links.shrink_to_fit();
        parsed.imports.shrink_to_fit();
        parsed.marks.shrink_to_fit();
        Ok(parsed)
    }

    fn node(
        &mut self,
        path: &str,
        record: &GraphRecord,
        imports: &mut HashMap<String, usize>,
    ) -> Result<(), ExtractError> {
        let GraphRecord::Node {
            id,
            kind,
            span: Some(place),
            name: Some(name),
            role,
            cfg,
            doc,
            note,
            call_context,
            lint_suppression,
            summary,
            ..
        } = record
        else {
            return Err(no_place(path, "a record with no name or no place"));
        };
        let place = span(*place);
        let cfg = || cfg.clone().unwrap_or_default();
        match kind {
            NodeKind::File => {
                self.id.clone_from(id);
                self.span = place;
                self.role = *role;
                self.cfg = cfg();
                self.code_hash = blake3::hash(summary.as_bytes()).to_hex().to_string();
            }
            NodeKind::Symbol | NodeKind::Module => {
                self.symbols.push(Symbol {
                    id: id.clone(),
                    span: place,
                    role: *role,
                    cfg: cfg(),
                    properties: symbol(record, name),
                    source: None,
                });
            }
            NodeKind::Import => {
                imports.insert(id.clone(), self.imports.len());
                self.imports.push(Import {
                    owner: String::new(),
                    text: name.clone(),
                    span: place,
                    role: *role,
                    doc: doc.clone(),
                });
            }
            NodeKind::PanicRiskSite => self.marks.push((
                place,
                Mark::Panic {
                    call: name.clone(),
                    test: call_context.as_deref() == Some("test"),
                },
            )),
            NodeKind::UnsafeSite => self
                .marks
                .push((place, Mark::Unsafe { what: name.clone() })),
            NodeKind::DebtMarker => self.marks.push((
                place,
                Mark::Debt {
                    category: name.clone(),
                    note: note.as_deref().unwrap_or_default().to_owned(),
                },
            )),
            NodeKind::LintSuppression => {
                let Some(facts) = lint_suppression else {
                    return Err(no_place(path, "a lint with no facts"));
                };
                self.marks.push((
                    place,
                    Mark::Lint {
                        scope: facts.scope.as_str().to_owned(),
                        lints: facts.lints.clone(),
                        justified: facts.has_justification,
                        inner: facts.is_inner,
                    },
                ));
            }
            NodeKind::Diagnostic if name == SYNTAX_ERROR => {
                let places = syntax_error_places(summary).unwrap_or(1) as u64;
                self.marks.push((place, Mark::Broken { places }));
            }
            other => return Err(no_place(path, other.as_str())),
        }
        Ok(())
    }

    /// Moves the source texts out of the symbols, each one inside the text of
    /// the symbol around it where that says the same.
    fn pack_sources(&mut self) {
        // The symbols around the current one, with the places of their texts.
        let mut around: Vec<(Span, Range<usize>)> = Vec::new();
        for symbol in &mut self.symbols {
            let Some(Value::Text(text)) = symbol.properties.remove("source") else {
                continue;
            };
            let own = symbol.span;
            while around
                .last()
                .is_some_and(|(outer, _)| outer.end_byte < own.end_byte)
            {
                around.pop();
            }
            let inside = around.last().and_then(|(outer, place)| {
                let offset = usize::try_from(own.start_byte.checked_sub(outer.start_byte)?).ok()?;
                let start = place.start.checked_add(offset)?;
                let inside = start..start.checked_add(text.len())?;
                let is_same = inside.end <= place.end
                    && self.sources.get(inside.clone()) == Some(text.as_str());
                is_same.then_some(inside)
            });
            let place = inside.unwrap_or_else(|| {
                let start = self.sources.len();
                self.sources.push_str(&text);
                start..self.sources.len()
            });
            around.push((own, place.clone()));
            symbol.source = Some(place);
        }
        self.sources.shrink_to_fit();
    }

    /// The source text of one of the symbols.
    pub fn source(&self, symbol: &Symbol) -> Option<&str> {
        self.sources.get(symbol.source.clone()?)
    }

    /// Whether a place in the file did not parse, so symbols can be missing.
    pub fn is_broken(&self) -> bool {
        let is_broken = |mark: &Mark| matches!(mark, Mark::Broken { .. });
        self.marks.iter().any(|(_, mark)| is_broken(mark))
    }

    /// The record IDs of the source and the target of a link.
    pub fn ends(&self, link: Inside) -> (&str, &str) {
        let id = |place: u32| self.symbols[place as usize].id.as_str();
        (link.source.map_or(self.id.as_str(), id), id(link.target))
    }

    /// What the pass over the imports reads of this file: the file, its modules
    /// and its imports.
    pub fn import_nodes<'a>(&'a self, path: &'a str) -> impl Iterator<Item = ImportNode<'a>> {
        let language = language_of(path);
        let node = move |id, kind, name, role| ImportNode {
            id,
            kind,
            path,
            name,
            language,
            role,
        };
        let modules = self.symbols.iter().filter_map(move |symbol| {
            let text = |property| match symbol.properties.get(property) {
                Some(Value::Text(text)) => Some(text.as_str()),
                _ => None,
            };
            (text("kind") == Some("module"))
                .then(|| node(&symbol.id, NodeKind::Module, text("name"), symbol.role))
        });
        // No rule asks for the ID of an import.
        let imports = self
            .imports
            .iter()
            .map(move |import| node("", NodeKind::Import, Some(&import.text), import.role));
        std::iter::once(node(&self.id, NodeKind::File, None, self.role))
            .chain(modules)
            .chain(imports)
    }

    /// The place of the file or of a symbol in it.
    pub fn places(&self) -> HashMap<&str, Span> {
        self.symbols
            .iter()
            .map(|symbol| (symbol.id.as_str(), symbol.span))
            .chain([(self.id.as_str(), self.span)])
            .collect()
    }
}

/// The properties of a symbol that no other file can change.
fn symbol(record: &GraphRecord, name: &str) -> Properties {
    let GraphRecord::Node {
        kind,
        language,
        symbol_kind,
        disambiguator,
        visibility,
        signature,
        doc,
        content_signature,
        route,
        deprecated,
        entry_point,
        complexity,
        summary,
        ..
    } = record
    else {
        return Properties::new();
    };
    let kind = match kind {
        NodeKind::Module => "module",
        _ => symbol_kind.as_deref().unwrap_or("symbol"),
    };
    let source = summary.split_once("\nSource:\n").map(|(_, source)| source);
    let body_hash = source.map_or_else(
        || {
            let hash = content_signature.as_deref()?;
            Some(hash.strip_prefix("blake3:").unwrap_or(hash).to_owned())
        },
        |source| Some(blake3::hash(source.as_bytes()).to_hex().to_string()),
    );
    let mut properties = Properties::from([
        ("name", Value::from(name)),
        (
            "short_name",
            Value::from(short_name(name, kind, language.as_deref())),
        ),
        ("kind", Value::from(kind)),
    ]);
    let mut text = |property, text: Option<String>| {
        if let Some(text) = text {
            properties.insert(property, Value::from(text));
        }
    };
    text("visibility", visibility.clone());
    text("signature", signature.clone());
    text("doc", doc.clone());
    text("source", source.map(str::to_owned));
    text("body_hash", body_hash);
    text(
        "entry_point",
        entry_point.map(|mark| entry_point_name(mark.kind).to_owned()),
    );
    text(
        "routes",
        route.as_ref().map(|routes| {
            let routes: Vec<String> = routes
                .iter()
                .map(|route| format!("{} {}", route.method, route.path))
                .collect();
            routes.join("\n")
        }),
    );
    if let Some(mark) = deprecated {
        text("deprecated_since", mark.since.clone());
        text("deprecated_note", mark.note.clone());
        properties.insert("deprecated", Value::from(true));
    }
    if let Some(ordinal) = disambiguator.filter(|ordinal| *ordinal > 0) {
        let ordinal = i64::try_from(ordinal).unwrap_or(i64::MAX);
        properties.insert("ordinal", Value::from(ordinal));
    }
    if let Some(complexity) = complexity {
        properties.insert("complexity", Value::from(i64::from(*complexity)));
    }
    properties
}

const fn entry_point_name(kind: EntryPointKind) -> &'static str {
    match kind {
        EntryPointKind::Test => "test",
        EntryPointKind::FfiExport => "ffi_export",
        EntryPointKind::BinaryEntry => "binary_entry",
    }
}

/// The name that code uses next to the symbol: `run` for `cli::Command::run`.
/// The name of an `impl` block has paths of its own, so it stays whole.
fn short_name<'a>(name: &'a str, kind: &str, language: Option<&str>) -> &'a str {
    if kind == "impl" {
        return match name.split_once("::impl") {
            Some((module, _)) if !module.starts_with("impl") => &name[module.len() + 2..],
            _ => name,
        };
    }
    let separator = if language == Some("rust") { "::" } else { "." };
    name.rsplit(separator).next().unwrap_or(name)
}

fn no_place(path: &str, what: &str) -> ExtractError {
    ExtractError::NoPlace {
        path: path.to_owned(),
        what: what.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text inside another one takes no more room, and comes back whole.
    #[test]
    fn a_source_text_inside_another_is_kept_once() {
        let code = "mod a {\n    struct S;\n    impl S {\n        fn größe() {}\n        \
                    fn two() {}\n    }\n}\nfn last() {}\n";
        let path = "src/lib.rs";
        let bytes = code.as_bytes();
        let read = crate::extract::read_source("repo", path, Some(bytes)).unwrap();
        let crate::extract::ReadSource::Read { records, .. } = read else {
            panic!("the file is read");
        };
        let said: HashMap<String, String> = records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    id,
                    kind: NodeKind::Symbol,
                    summary,
                    ..
                } => {
                    let (_, source) = summary.split_once("\nSource:\n")?;
                    Some((id.clone(), source.to_owned()))
                }
                _ => None,
            })
            .collect();
        let parsed = Parsed::new(path, bytes, records).unwrap();
        for symbol in &parsed.symbols {
            assert!(!symbol.properties.contains_key("source"));
            let source = parsed.source(symbol);
            assert_eq!(source, said.get(&symbol.id).map(String::as_str));
        }
        assert!(said.len() >= 5, "{said:?}");
        assert!(parsed.sources.len() <= code.len(), "{}", parsed.sources);
    }

    #[test]
    fn a_short_name_is_what_code_writes() {
        let rust = Some("rust");
        assert_eq!(short_name("a::B::run", "method", rust), "run");
        assert_eq!(short_name("run", "function", rust), "run");
        assert_eq!(short_name("a.b.run", "function", Some("python")), "run");
        assert_eq!(
            short_name("a::impl std::fmt::Display for B", "impl", rust),
            "impl std::fmt::Display for B"
        );
        assert_eq!(
            short_name("impl<T> a::B<T>", "impl", rust),
            "impl<T> a::B<T>"
        );
    }
}
