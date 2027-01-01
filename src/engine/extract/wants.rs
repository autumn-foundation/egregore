//! What the store must hold for a tree: the nodes and links of each file, and
//! the nodes that files share.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash as _, Hasher};

use crate::crate_attribution::CrateAttributionIndex;
use crate::engine::reader;
use crate::engine::store::pack::{Mark, Span, pack_lines, pack_marks, pack_sites};
use crate::engine::store::{EdgeLabel, EdgeRef, NodeLabel, NodeRef, Properties, Value};
use crate::extract::language_of;
use crate::ir::{GraphRecord, ImportScope, SymbolRole};
use crate::languages::Language;
use crate::languages::cross_file::meanings::{
    Breadth, CandidateSet, FileMeanings, OutsideKind, OutsideName, TreeMeanings, tree_meanings,
};
use crate::languages::cross_file::{
    FileFacts, ImportNode, cross_file_implements_records, import_target_edges_of, merged_cfg_gates,
    out_of_line_cfg_gates, out_of_line_test_files,
};
use crate::query::{import_match_name, import_names};

use crate::engine::extract::Repository;
use crate::engine::extract::error::ExtractError;
use crate::engine::extract::key;
use crate::engine::extract::parsed::{Link, Parsed, span};

/// Nodes with all the links out of them.
#[derive(Debug, Default)]
pub struct Wants {
    pub nodes: BTreeMap<NodeRef, Properties>,
    pub links: BTreeMap<EdgeRef, Properties>,
}

impl Wants {
    fn put(&mut self, node: NodeRef, properties: Properties) {
        self.nodes.insert(node, properties);
    }

    fn link(
        &mut self,
        source: &NodeRef,
        label: EdgeLabel,
        target: NodeRef,
        properties: Properties,
    ) {
        self.links
            .insert(EdgeRef::new(source.clone(), label, target), properties);
    }

    /// A hash of everything in here. Equal hashes mean that nothing changed.
    pub fn digest(&self) -> [u8; 32] {
        let mut feed = Feed::new();
        self.nodes.hash(&mut feed);
        self.links.hash(&mut feed);
        feed.digest()
    }
}

/// Feeds what `Hash` gives into a hash with no known collisions.
///
/// `Hash` gives a few bytes at a time, and BLAKE3 is several times faster on
/// long input. So this collects them first.
struct Feed {
    hash: blake3::Hasher,
    waiting: Vec<u8>,
}

impl Feed {
    /// Enough for BLAKE3 to hash as many chunks at once as it can.
    const MOST_WAITING: usize = 16 * 1024;

    fn new() -> Self {
        Self {
            hash: blake3::Hasher::new(),
            waiting: Vec::with_capacity(Self::MOST_WAITING),
        }
    }

    fn digest(mut self) -> [u8; 32] {
        self.hash.update(&self.waiting);
        *self.hash.finalize().as_bytes()
    }
}

impl Hasher for Feed {
    fn write(&mut self, bytes: &[u8]) {
        if self.waiting.len() + bytes.len() > Self::MOST_WAITING {
            self.hash.update(&self.waiting);
            self.waiting.clear();
        }
        if bytes.len() > Self::MOST_WAITING {
            self.hash.update(bytes);
        } else {
            self.waiting.extend_from_slice(bytes);
        }
    }

    // Nothing asks for it.
    fn finish(&self) -> u64 {
        0
    }
}

/// What the files of a tree say about each other.
pub struct Tree {
    meanings: TreeMeanings,
    /// The node of each set of [`TreeMeanings::sets`].
    sets: Vec<NodeRef>,
    /// Files that only tests load.
    test_files: BTreeSet<String>,
    /// Conditions that a file inherits.
    cfg_gates: BTreeMap<String, Vec<String>>,
    /// Implementations of a type in another file: source and target.
    implements: HashMap<String, Vec<String>>,
    /// Imports of a file or module of the repository, by the importing file.
    imports: HashMap<String, Vec<(String, Option<ImportScope>)>>,
    /// The record ID of each file.
    files: BTreeSet<String>,
}

impl Tree {
    /// Reads the whole tree once. `unread` are source files that could not be
    /// read; a declaration can still name one.
    pub fn new(
        repository: &Repository,
        parsed: &BTreeMap<String, Parsed>,
        facts: &BTreeMap<String, FileFacts>,
        unread: &BTreeMap<String, String>,
        attribution: &CrateAttributionIndex,
    ) -> Self {
        let paths: BTreeSet<String> = parsed.keys().chain(unread.keys()).cloned().collect();
        let test_files = out_of_line_test_files(facts, &paths);
        let cfg_gates = out_of_line_cfg_gates(facts, &paths);
        let mut implements: HashMap<String, Vec<String>> = HashMap::new();
        for record in cross_file_implements_records(&repository.id, facts) {
            if let GraphRecord::Edge { source, target, .. } = record {
                implements.entry(source).or_default().push(target);
            }
        }
        let nodes: Vec<ImportNode<'_>> = parsed
            .iter()
            .flat_map(|(path, file)| file.import_nodes(path))
            .collect();
        let mut imports: HashMap<String, Vec<(String, Option<ImportScope>)>> = HashMap::new();
        for record in
            import_target_edges_of(&repository.id, &nodes, facts, attribution, &test_files)
        {
            let scope = record.import_scope();
            if let GraphRecord::Edge { source, target, .. } = record {
                imports.entry(source).or_default().push((target, scope));
            }
        }
        let meanings = tree_meanings(facts);
        let sets = meanings
            .sets
            .iter()
            .map(|set| set_node(repository, set))
            .collect();
        Self {
            meanings,
            sets,
            test_files,
            cfg_gates,
            implements,
            imports,
            files: parsed.values().map(|file| file.id.clone()).collect(),
        }
    }

    /// The nodes that files share: candidate sets, outside names and the texts
    /// of imports.
    pub fn shared(&self, repository: &Repository, parsed: &BTreeMap<String, Parsed>) -> Wants {
        let mut wants = Wants::default();
        let repo = || Value::from(repository.key.as_str());
        for (set, node) in self.meanings.sets.iter().zip(&self.sets) {
            wants.put(
                node.clone(),
                Properties::from([
                    ("name", Value::from(set.name.as_str())),
                    ("repo", repo()),
                    ("breadth", Value::from(breadth(set.breadth))),
                ]),
            );
            for target in &set.targets {
                let target = key::node(NodeLabel::Symbol, target);
                wants.link(node, EdgeLabel::Candidate, target, Properties::new());
            }
        }
        for (_, name) in self.meanings.files.values().flat_map(|f| f.outside.keys()) {
            wants.put(
                outside_node(repository, name),
                Properties::from([
                    ("name", Value::from(name.name.as_str())),
                    ("repo", repo()),
                    ("kind", Value::from(outside_kind(name.kind))),
                ]),
            );
        }
        let named = by_last_name(parsed);
        for import in parsed.values().flat_map(|file| &file.imports) {
            let node = import_node(repository, &import.text);
            if wants.nodes.contains_key(&node) {
                continue;
            }
            for name in import_names(&import.text) {
                for id in named.get(name).into_iter().flatten() {
                    let target = key::node(NodeLabel::Symbol, id);
                    wants.link(&node, EdgeLabel::Mentions, target, Properties::new());
                }
            }
            wants.put(
                node,
                Properties::from([
                    ("name", Value::from(import.text.as_str())),
                    ("repo", repo()),
                ]),
            );
        }
        wants
    }

    /// A file and everything in it, with all the links out of them.
    pub fn file(
        &self,
        repository: &Repository,
        path: &str,
        parsed: &Parsed,
        attribution: &CrateAttributionIndex,
    ) -> Result<Wants, ExtractError> {
        let mut wants = Wants::default();
        let only_test = self.test_files.contains(path);
        let role = |own: Option<SymbolRole>| {
            let role = if only_test {
                Some(SymbolRole::Test)
            } else {
                own
            };
            role.map(|role| ("role", Value::from(role.as_str())))
        };
        let gates = self.cfg_gates.get(path).map_or(&[][..], Vec::as_slice);
        let cfg = |own: &[String]| {
            let gates = if gates.is_empty() {
                own.to_vec()
            } else {
                merged_cfg_gates(gates, own)
            };
            (!gates.is_empty()).then(|| ("cfg", Value::from(gates.join("\n"))))
        };
        let full_path = repository.path(path);

        let lines: Vec<_> = parsed
            .symbols
            .iter()
            .map(|symbol| (key::of_record(&symbol.id), symbol.span))
            .collect();
        let lines = lines.iter().map(|(key, span)| (&**key, *span));
        let lines = pack_lines(lines).map_err(|source| ExtractError::Pack {
            path: path.to_owned(),
            source,
        })?;
        let marks = parsed.marks.iter().map(|(place, mark)| {
            let mark = match mark {
                Mark::Panic { call, .. } if only_test => Mark::Panic {
                    call: call.clone(),
                    test: true,
                },
                other => other.clone(),
            };
            (*place, mark)
        });
        let marks = pack_marks(marks);

        let file = key::node(NodeLabel::File, &parsed.id);
        let mut properties = package(attribution, path);
        properties.extend([
            ("path", Value::from(full_path.as_str())),
            ("content_hash", Value::from(parsed.content_hash.as_str())),
            ("code_hash", Value::from(parsed.code_hash.as_str())),
            ("size", whole(parsed.size)),
            ("line_count", whole(parsed.span.end_line)),
            ("lines", Value::from(lines)),
        ]);
        let reader = reader::stamp(language_of(path).and_then(Language::from_tag));
        properties.insert("reader", Value::from(reader));
        properties.extend(language_of(path).map(|language| ("language", Value::from(language))));
        let end = parsed.span.columns.map(|(_, end)| whole(end));
        properties.extend(end.map(|end| ("end_column", end)));
        properties.extend(role(parsed.role));
        properties.extend(cfg(&parsed.cfg));
        if !marks.is_empty() {
            properties.insert("marks", Value::from(marks));
        }
        wants.put(file.clone(), properties);
        wants.link(
            &repository.node(),
            EdgeLabel::Contains,
            file,
            Properties::new(),
        );
        for symbol in &parsed.symbols {
            let mut properties = symbol.properties.clone();
            let source = parsed.source(symbol);
            properties.extend(source.map(|source| ("source", Value::from(source))));
            properties.insert("path", Value::from(full_path.as_str()));
            properties.extend(role(symbol.role));
            properties.extend(cfg(&symbol.cfg));
            wants.put(key::node(NodeLabel::Symbol, &symbol.id), properties);
        }
        self.links(repository, path, parsed, only_test, &mut wants);
        Ok(wants)
    }

    fn links(
        &self,
        repository: &Repository,
        path: &str,
        parsed: &Parsed,
        only_test: bool,
        wants: &mut Wants,
    ) {
        let nothing = FileMeanings::default();
        let meanings = self.meanings.files.get(path).unwrap_or(&nothing);
        let places = parsed.places();
        let source = |id: &str| {
            let label = if id == parsed.id {
                NodeLabel::File
            } else {
                NodeLabel::Symbol
            };
            key::node(label, id)
        };
        let symbol = |id: &str| key::node(NodeLabel::Symbol, id);
        let sites = |id: &str, sites: &[crate::ir::SourceSpan]| {
            let start = places.get(id).copied().unwrap_or(parsed.span);
            let sites = pack_sites(start, sites.iter().map(|site| span(*site)));
            Properties::from([("sites", Value::from(sites))])
        };

        for ((caller, target), found) in &meanings.calls {
            let properties = sites(caller, found);
            wants.link(
                &source(caller),
                EdgeLabel::Calls,
                symbol(target),
                properties,
            );
        }
        let mut guessed: HashMap<&str, Vec<usize>> = HashMap::new();
        for ((caller, set), found) in &meanings.guesses {
            guessed.entry(caller).or_default().push(*set);
            let target = self.sets[*set].clone();
            let properties = sites(caller, found);
            wants.link(&source(caller), EdgeLabel::MayCall, target, properties);
        }
        for ((user, name), found) in &meanings.outside {
            let target = outside_node(repository, name);
            let properties = sites(user, found);
            wants.link(&source(user), EdgeLabel::UsesOutside, target, properties);
        }
        for ((maker, target), made) in &meanings.constructs {
            let mut properties = sites(maker, &made.sites);
            properties.insert("exhaustive", Value::from(made.exhaustive));
            let target = symbol(target);
            wants.link(&source(maker), EdgeLabel::Constructs, target, properties);
        }
        for ((owner, handler), found) in &meanings.routes {
            let properties = sites(owner, found);
            let target = symbol(handler);
            wants.link(
                &source(owner),
                EdgeLabel::RegistersRoute,
                target,
                properties,
            );
        }

        for inside in &parsed.links {
            let (from, to) = parsed.ends(*inside);
            let label = match inside.link {
                Link::Contains => EdgeLabel::Contains,
                Link::References => EdgeLabel::References,
                Link::Implements => EdgeLabel::Implements,
                Link::CallText => {
                    // The resolver saw this call and could not decide it.
                    let has = |set: &usize| self.meanings.sets[*set].has_target(to);
                    let is_guess = guessed.get(from).is_some_and(|sets| sets.iter().any(has));
                    if is_guess
                        || meanings
                            .calls
                            .contains_key(&(from.to_owned(), to.to_owned()))
                    {
                        continue;
                    }
                    EdgeLabel::Calls
                }
            };
            wants.link(&source(from), label, symbol(to), Properties::new());
        }
        for implementer in parsed.symbols.iter().map(|symbol| &symbol.id) {
            for target in self.implements.get(implementer).into_iter().flatten() {
                let target = symbol(target);
                wants.link(
                    &source(implementer),
                    EdgeLabel::Implements,
                    target,
                    Properties::new(),
                );
            }
        }
        for (target, scope) in self.imports.get(&parsed.id).into_iter().flatten() {
            let target = if self.files.contains(target) {
                key::node(NodeLabel::File, target)
            } else {
                symbol(target)
            };
            let scope = scope.map(|scope| ("scope", Value::from(scope.as_str())));
            let properties = scope.into_iter().collect();
            wants.link(&source(&parsed.id), EdgeLabel::Imports, target, properties);
        }
        import_texts(repository, parsed, only_test, &source, &places, wants);
    }
}

/// The record IDs of the symbols by the last part of their name, as an import
/// names them. An import of a module has a link of its own.
fn by_last_name(parsed: &BTreeMap<String, Parsed>) -> HashMap<&str, Vec<&str>> {
    let mut named: HashMap<&str, Vec<&str>> = HashMap::new();
    for symbol in parsed.values().flat_map(|file| &file.symbols) {
        let is_module = symbol.properties.get("kind") == Some(&Value::from("module"));
        if let (false, Some(Value::Text(name))) = (is_module, symbol.properties.get("name")) {
            named
                .entry(import_match_name(name))
                .or_default()
                .push(&symbol.id);
        }
    }
    named
}

/// The links from each owner to the texts that it imports.
fn import_texts(
    repository: &Repository,
    parsed: &Parsed,
    only_test: bool,
    source: &impl Fn(&str) -> NodeRef,
    places: &HashMap<&str, Span>,
    wants: &mut Wants,
) {
    #[derive(Default)]
    struct Text<'a> {
        sites: Vec<Span>,
        test: bool,
        production: bool,
        docs: Vec<&'a str>,
    }
    let mut texts: BTreeMap<(&str, &str), Text<'_>> = BTreeMap::new();
    for import in &parsed.imports {
        let text = texts.entry((&import.owner, &import.text)).or_default();
        text.sites.push(import.span);
        match import.role {
            _ if only_test => text.test = true,
            Some(SymbolRole::Test) => text.test = true,
            Some(SymbolRole::Production) => text.production = true,
            None => {}
        }
        text.docs.extend(import.doc.as_deref());
    }
    for ((owner, name), text) in texts {
        let start = places.get(owner).copied().unwrap_or(parsed.span);
        let sites = pack_sites(start, text.sites);
        let mut properties = Properties::from([("sites", Value::from(sites))]);
        let scope = match (text.production, text.test) {
            (true, true) => Some(ImportScope::Both),
            (true, false) => Some(ImportScope::Production),
            (false, true) => Some(ImportScope::Test),
            (false, false) => None,
        };
        properties.extend(scope.map(|scope| ("scope", Value::from(scope.as_str()))));
        if !text.docs.is_empty() {
            properties.insert("doc", Value::from(text.docs.join("\n")));
        }
        let target = import_node(repository, name);
        wants.link(&source(owner), EdgeLabel::Imports, target, properties);
    }
}

/// The package that owns a path, or why there is none.
pub fn package(attribution: &CrateAttributionIndex, path: &str) -> Properties {
    let found = attribution.attribution_for(path);
    let mut properties = Properties::new();
    properties.extend(
        found
            .package_name
            .map(|name| ("package", Value::from(name))),
    );
    let manifest = found.manifest_repo_relative_path;
    properties.extend(manifest.map(|path| ("manifest", Value::from(path))));
    if !found.crate_paths.is_empty() {
        let paths = found.crate_paths.join("\n");
        properties.insert("crate_paths", Value::from(paths));
    }
    let reason = found.unattributed_reason;
    properties.extend(reason.map(|reason| ("no_package", Value::from(reason.as_str()))));
    properties
}

pub fn whole(number: u64) -> Value {
    Value::from(i64::try_from(number).unwrap_or(i64::MAX))
}

/// A set with a rule is the same set when its symbols change.
fn set_node(repository: &Repository, set: &CandidateSet) -> NodeRef {
    let mut parts = vec![repository.key.as_str(), breadth(set.breadth), &set.name];
    if set.breadth == Breadth::These {
        parts.extend(set.targets.iter().map(String::as_str));
    }
    NodeRef::new(
        NodeLabel::Candidates,
        key::of_parts(NodeLabel::Candidates, &parts),
    )
}

fn outside_node(repository: &Repository, name: &OutsideName) -> NodeRef {
    let parts = [&repository.key, outside_kind(name.kind), &name.name];
    NodeRef::new(
        NodeLabel::Outside,
        key::of_parts(NodeLabel::Outside, &parts),
    )
}

fn import_node(repository: &Repository, text: &str) -> NodeRef {
    let parts = [repository.key.as_str(), text];
    NodeRef::new(NodeLabel::Import, key::of_parts(NodeLabel::Import, &parts))
}

const fn breadth(breadth: Breadth) -> &'static str {
    match breadth {
        Breadth::Methods => "methods",
        Breadth::Functions => "functions",
        Breadth::Macros => "macros",
        Breadth::These => "these",
    }
}

const fn outside_kind(kind: OutsideKind) -> &'static str {
    match kind {
        OutsideKind::Function => "function",
        OutsideKind::TraitMethod => "trait_method",
        OutsideKind::Macro => "macro",
    }
}

#[cfg(test)]
mod tests {
    use super::Feed;
    use std::hash::Hasher as _;

    /// Two trees with one digest would look the same, so no byte may get lost
    /// or change its place.
    #[test]
    fn a_feed_hashes_all_bytes_in_order() {
        let most = Feed::MOST_WAITING;
        let long = [1, most - 1, most, most + 1, 3 * most, 7, 0, most / 2, most];
        let many = vec![9; 5_000];
        for sizes in [&[][..], &[5], &[most], &[most, 1], &long, &many] {
            let mut feed = Feed::new();
            let mut plain = blake3::Hasher::new();
            for (at, size) in sizes.iter().enumerate() {
                let start = u8::try_from(at % 251).unwrap();
                let bytes: Vec<u8> = (start..251).chain(0..start).cycle().take(*size).collect();
                feed.write(&bytes);
                plain.update(&bytes);
            }
            assert_eq!(feed.digest(), *plain.finalize().as_bytes());
        }
    }
}
