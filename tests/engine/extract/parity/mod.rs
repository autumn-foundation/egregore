//! Compares what the extractor stored with a scan of the same files.
//!
//! Both sides become sets of short texts, one set per topic. A text that only
//! one side has is a difference. There are three known ones:
//!
//! - The scan finds calls inside a file by their text, and overlooks some, such
//!   as `Self::new(..)` with no edge of its own. The resolver finds them, and
//!   the store has them. They are `beyond` the scan.
//! - The scan calls a macro with several definitions unsupported. The store
//!   has those definitions as candidates. The comparison reads that as what the
//!   scan says.
//! - The scan says `production` of a module in a file that only tests load,
//!   and `test` of the file and of its functions. The store says `test` of
//!   all. The comparison expects that.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use aletheia_egregore::engine::store::pack::{Mark, Span, find_line, unpack_marks, unpack_sites};
use aletheia_egregore::engine::store::{EdgeLabel, NodeLabel, NodeRef, Properties, Store, Value};
use aletheia_egregore::extract::repository_name;
use aletheia_egregore::ir::{
    CallResolution, CrateAttributionReason, EdgeLabel as Said, Graph, GraphRecord, ImportScope,
    NodeKind, SymbolRole,
};
use aletheia_egregore::redaction::redact_code_graph_nodes;

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// Topic to facts.
#[derive(Debug, Default)]
struct Facts {
    topics: BTreeMap<&'static str, BTreeSet<String>>,
    /// The file of each symbol.
    files: HashMap<String, String>,
}

impl Facts {
    fn say(&mut self, topic: &'static str, fact: String) {
        self.topics.entry(topic).or_default().insert(fact);
    }

    fn of(&self, topic: &'static str) -> BTreeSet<String> {
        self.topics.get(topic).cloned().unwrap_or_default()
    }
}

/// One topic, compared.
pub struct Topic {
    pub name: &'static str,
    /// How many facts both have.
    pub same: usize,
    /// Those that only the scan has.
    pub missing: Vec<String>,
    /// The calls between two symbols of one file that only the store has.
    pub beyond: usize,
    /// The others that only the store has.
    pub extra: Vec<String>,
}

impl Topic {
    pub const fn agrees(&self) -> bool {
        self.missing.is_empty() && self.extra.is_empty()
    }
}

/// The counts in one line, and then some of the differences.
impl fmt::Display for Topic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SHOWN: usize = 5;
        let Self {
            name, same, beyond, ..
        } = self;
        let (missing, extra) = (self.missing.len(), self.extra.len());
        write!(
            f,
            "{name:<18} {same:>8} {beyond:>8} {missing:>8} {extra:>8}"
        )?;
        for fact in self.missing.iter().take(SHOWN) {
            write!(f, "\n  - {fact}")?;
        }
        for fact in self.extra.iter().take(SHOWN) {
            write!(f, "\n  + {fact}")?;
        }
        Ok(())
    }
}

fn key(id: &str) -> &str {
    &id[id.len() - 64..][..32]
}

fn place(span: Span) -> String {
    format!(
        "{}..{} lines {}..{} columns {:?}",
        span.start_byte, span.end_byte, span.start_line, span.end_line, span.columns
    )
}

fn scan_place(span: aletheia_egregore::ir::SourceSpan) -> Span {
    Span {
        start_byte: span.start_byte as u64,
        end_byte: span.end_byte as u64,
        start_line: span.start_line as u64,
        end_line: span.end_line as u64,
        columns: span
            .start_column
            .zip(span.end_column)
            .map(|(start, end)| (start as u64, end as u64)),
    }
}

fn test_file(record: &GraphRecord) -> Option<&str> {
    match record {
        GraphRecord::Node {
            kind: NodeKind::File,
            role: Some(SymbolRole::Test),
            repo_relative_path,
            ..
        } => repo_relative_path.as_deref(),
        _ => None,
    }
}

/// What the scan says.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each kind of record or link"
)]
fn scanned(records: &[GraphRecord]) -> Facts {
    let mut facts = Facts::default();
    // The nodes that are no symbol, and what they stand for.
    let mut others: HashMap<&str, (NodeKind, String)> = HashMap::new();
    let test_files: BTreeSet<&str> = records.iter().filter_map(test_file).collect();
    let mut proven = BTreeSet::new();
    let mut guessed = BTreeSet::new();
    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            name,
            repo_relative_path,
            span,
            symbol_kind,
            visibility,
            signature,
            doc,
            role,
            cfg,
            complexity,
            disambiguator,
            crate_attribution,
            summary,
            call_context,
            note,
            lint_suppression,
            repository_identity,
            ..
        } = record
        else {
            continue;
        };
        let name = name.as_deref().unwrap_or_default();
        let path = repo_relative_path.as_deref().unwrap_or_default();
        let role = if *kind == NodeKind::Module && test_files.contains(path) {
            Some("test")
        } else {
            role.map(SymbolRole::as_str)
        };
        let cfg = cfg.as_ref().map(|gates| gates.join("\n"));
        let at = span.map(|span| place(scan_place(span))).unwrap_or_default();
        others.insert(id, (*kind, name.to_owned()));
        match kind {
            NodeKind::Repository => {
                let identity = repository_identity.as_ref().unwrap();
                facts.say("repository", repository_name(identity));
            }
            NodeKind::File => {
                let owner = crate_attribution.as_ref().map(|found| {
                    let reason = found
                        .unattributed_reason
                        .map(CrateAttributionReason::as_str);
                    (
                        &found.package_name,
                        &found.manifest_repo_relative_path,
                        reason,
                        // The store has no list for a file with the usual name.
                        (!found.crate_paths.is_empty()).then(|| found.crate_paths.join("\n")),
                    )
                });
                let (package, manifest, reason, crates) =
                    owner.unwrap_or((&None, &None, None, None));
                facts.say(
                    "files",
                    format!(
                        "{} {path} {:?} {role:?} {cfg:?} {package:?} {manifest:?} {reason:?} \
                         {crates:?}",
                        key(id),
                        span.map(|span| span.end_line)
                    ),
                );
            }
            NodeKind::Symbol | NodeKind::Module => {
                facts.files.insert(key(id).to_owned(), path.to_owned());
                let kind = symbol_kind.as_deref().unwrap_or("module");
                facts.say(
                    "symbols",
                    format!(
                        "{} {path} {name} {kind} {visibility:?} {signature:?} {doc:?} {role:?} \
                         {cfg:?} {complexity:?} {}",
                        key(id),
                        disambiguator.unwrap_or(0)
                    ),
                );
                facts.say("places", format!("{} {at}", key(id)));
                if let Some((_, source)) = summary.split_once("\nSource:\n") {
                    let hash = blake3::hash(source.as_bytes()).to_hex();
                    facts.say("bodies", format!("{} {hash}", key(id)));
                }
            }
            NodeKind::PanicRiskSite => {
                let test = call_context.as_deref() == Some("test");
                facts.say("marks", format!("{path} {at} panic {name} {test}"));
            }
            NodeKind::UnsafeSite => facts.say("marks", format!("{path} {at} unsafe {name}")),
            NodeKind::DebtMarker => {
                let note = note.as_deref().unwrap_or_default();
                facts.say("marks", format!("{path} {at} debt {name} {note}"));
            }
            NodeKind::LintSuppression => {
                let lint = lint_suppression.as_ref().unwrap();
                facts.say(
                    "marks",
                    format!(
                        "{path} {at} lint {} {:?} {} {}",
                        lint.scope.as_str(),
                        lint.lints,
                        lint.has_justification,
                        lint.is_inner
                    ),
                );
            }
            NodeKind::Diagnostic if name == "syntax_error" => {
                let places = summary.split(' ').nth(2).unwrap_or_default();
                facts.say("marks", format!("{path} {at} broken {places}"));
            }
            NodeKind::Diagnostic if summary.starts_with("unsupported macro") => {
                facts.say("outside macros", format!("{path} {name} {at}"));
            }
            _ => {}
        }
    }
    let end = |id: &str| others[id].1.clone();
    for record in records {
        let GraphRecord::Edge {
            label,
            source,
            target,
            resolution,
            call_site_spans,
            is_exhaustive,
            import_scope,
            ..
        } = record
        else {
            continue;
        };
        let pair = format!("{} {}", key(source), key(target));
        let kind = others[target.as_str()].0;
        let code = matches!(
            kind,
            NodeKind::Symbol | NodeKind::Module | NodeKind::File | NodeKind::DependencyDeclaration
        );
        match (label, resolution) {
            (Said::Contains | Said::Defines, _) if code => facts.say("contains", pair),
            (Said::References, _) => facts.say("references", pair),
            (Said::Implements, _) => facts.say("implements", pair),
            (Said::RegistersRoute, _) => facts.say("routes", pair),
            (Said::Constructs, _) => {
                facts.say("constructs", format!("{pair} {is_exhaustive:?}"));
            }
            (Said::Imports, _) if code => {
                let scope = import_scope.map(ImportScope::as_str);
                facts.say("imports of code", format!("{pair} {scope:?}"));
            }
            (Said::Imports, _) => {
                facts.say("import texts", format!("{} {}", key(source), end(target)));
            }
            (Said::Calls, Some(CallResolution::Ambiguous)) => {
                guessed.insert(pair);
            }
            (Said::Calls, Some(CallResolution::Unresolved)) => {
                facts.say("outside calls", format!("{} {}", key(source), end(target)));
            }
            (Said::Calls, Some(CallResolution::UnresolvedDispatch)) => {
                let name = end(target).replace("unresolved_dispatch: ", "");
                facts.say("outside dispatch", format!("{} {name}", key(source)));
            }
            (Said::Calls, _) => {
                let sites: Option<BTreeSet<Span>> = call_site_spans
                    .as_ref()
                    .map(|spans| spans.iter().copied().map(scan_place).collect());
                facts.say("calls", format!("{pair} {sites:?}"));
                proven.insert(pair);
            }
            _ => {}
        }
    }
    for pair in guessed.difference(&proven) {
        facts.say("guesses", pair.clone());
    }
    facts
}

fn text(properties: &Properties, name: &str) -> Option<String> {
    match properties.get(name) {
        Some(Value::Text(text)) => Some(text.clone()),
        _ => None,
    }
}

fn whole(properties: &Properties, name: &str) -> Option<i64> {
    match properties.get(name) {
        Some(Value::Integer(number)) => Some(*number),
        _ => None,
    }
}

fn bytes<'a>(properties: &'a Properties, name: &str) -> &'a [u8] {
    match properties.get(name) {
        Some(Value::Bytes(bytes)) => bytes,
        _ => &[],
    }
}

/// What the store says, from the node of the repository down.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each kind of record or link"
)]
fn stored(store: &Store, repo: &NodeRef) -> Outcome<Facts> {
    let live = |node: &NodeRef| -> Outcome<Properties> {
        let found = store
            .get(node)?
            .and_then(aletheia_egregore::engine::store::Found::live);
        Ok(found
            .ok_or_else(|| format!("{node} is not live"))?
            .properties)
    };
    let mut facts = Facts::default();
    let name = text(&live(repo)?, "name").unwrap_or_default();
    facts.say("repository", name.clone());
    let mut proven = BTreeSet::new();
    let mut guessed = BTreeSet::new();
    let mut sets: HashMap<NodeRef, Vec<String>> = HashMap::new();
    for contained in store.links(repo)? {
        let file = contained.target;
        let content = live(&file)?;
        let path = text(&content, "path").unwrap_or_default();
        let path = path[name.len() + 1..].to_owned();
        facts.say("contains", format!("{} {}", repo.key, file.key));
        facts.say(
            "files",
            format!(
                "{} {path} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
                file.key,
                whole(&content, "line_count"),
                text(&content, "role").as_deref(),
                text(&content, "cfg"),
                text(&content, "package"),
                text(&content, "manifest"),
                text(&content, "no_package").as_deref(),
                text(&content, "crate_paths"),
            ),
        );
        for (at, mark) in unpack_marks(bytes(&content, "marks"))? {
            let at = place(at);
            facts.say(
                "marks",
                match mark {
                    Mark::Panic { call, test } => format!("{path} {at} panic {call} {test}"),
                    Mark::Unsafe { what } => format!("{path} {at} unsafe {what}"),
                    Mark::Broken { places } => format!("{path} {at} broken {places}"),
                    Mark::Debt { category, note } => {
                        format!("{path} {at} debt {category} {note}")
                    }
                    Mark::Lint {
                        scope,
                        lints,
                        justified,
                        inner,
                    } => format!("{path} {at} lint {scope} {lints:?} {justified} {inner}"),
                },
            );
        }
        let lines = bytes(&content, "lines");
        let mut open = vec![file.clone()];
        while let Some(node) = open.pop() {
            let mut start = Span {
                start_byte: 0,
                end_byte: 0,
                start_line: 1,
                end_line: 1,
                columns: None,
            };
            if node.label == NodeLabel::Symbol {
                let symbol = live(&node)?;
                facts.say(
                    "symbols",
                    format!(
                        "{} {path} {} {} {:?} {:?} {:?} {:?} {:?} {:?} {}",
                        node.key,
                        text(&symbol, "name").unwrap_or_default(),
                        text(&symbol, "kind").unwrap_or_default(),
                        text(&symbol, "visibility"),
                        text(&symbol, "signature"),
                        text(&symbol, "doc"),
                        text(&symbol, "role").as_deref(),
                        text(&symbol, "cfg"),
                        whole(&symbol, "complexity"),
                        whole(&symbol, "ordinal").unwrap_or(0),
                    ),
                );
                if text(&symbol, "source").is_some() {
                    let hash = text(&symbol, "body_hash").unwrap_or_default();
                    facts.say("bodies", format!("{} {hash}", node.key));
                }
                start = find_line(lines, &node.key)?.ok_or("a symbol with no place")?;
                facts.say("places", format!("{} {}", node.key, place(start)));
            }
            for edge in store.links(&node)? {
                let properties = store.edge(&edge)?.ok_or("an edge that is not there")?;
                let pair = format!("{} {}", node.key, edge.target.key);
                let sites = || unpack_sites(start, bytes(&properties, "sites"));
                match edge.label {
                    EdgeLabel::Contains => {
                        facts.say("contains", pair);
                        if edge.target.label == NodeLabel::Symbol {
                            open.push(edge.target);
                        }
                    }
                    EdgeLabel::References => facts.say("references", pair),
                    EdgeLabel::Implements => facts.say("implements", pair),
                    EdgeLabel::RegistersRoute => facts.say("routes", pair),
                    EdgeLabel::Constructs => {
                        let exhaustive = match properties.get("exhaustive") {
                            Some(Value::Flag(flag)) => Some(*flag),
                            _ => None,
                        };
                        facts.say("constructs", format!("{pair} {exhaustive:?}"));
                    }
                    EdgeLabel::Imports if edge.target.label == NodeLabel::Import => {
                        let import = text(&live(&edge.target)?, "name").unwrap_or_default();
                        facts.say("import texts", format!("{} {import}", node.key));
                    }
                    EdgeLabel::Imports => {
                        let scope = text(&properties, "scope");
                        facts.say("imports of code", format!("{pair} {:?}", scope.as_deref()));
                    }
                    EdgeLabel::Calls => {
                        let spans = properties
                            .contains_key("sites")
                            .then(&sites)
                            .transpose()?
                            .map(BTreeSet::from_iter);
                        let spans: Option<BTreeSet<Span>> = spans;
                        facts.say("calls", format!("{pair} {spans:?}"));
                        proven.insert(pair);
                    }
                    EdgeLabel::MayCall
                        if text(&live(&edge.target)?, "breadth").as_deref() == Some("macros") =>
                    {
                        let name = text(&live(&edge.target)?, "name").unwrap_or_default();
                        for site in sites()? {
                            let at = place(site);
                            facts.say("outside macros", format!("{path} {name}! {at}"));
                        }
                    }
                    EdgeLabel::MayCall => {
                        if !sets.contains_key(&edge.target) {
                            let found = store.links(&edge.target)?;
                            let targets = found.into_iter().map(|link| link.target.key);
                            sets.insert(edge.target.clone(), targets.collect());
                        }
                        // A set can hold the caller itself.
                        let others = sets[&edge.target].iter().filter(|key| **key != node.key);
                        guessed.extend(others.map(|target| format!("{} {target}", node.key)));
                    }
                    EdgeLabel::UsesOutside => {
                        let outside = live(&edge.target)?;
                        let name = text(&outside, "name").unwrap_or_default();
                        match text(&outside, "kind").as_deref() {
                            Some("macro") => {
                                for site in sites()? {
                                    let at = place(site);
                                    facts.say("outside macros", format!("{path} {name} {at}"));
                                }
                            }
                            Some("trait_method") => {
                                facts.say("outside dispatch", format!("{} {name}", node.key));
                            }
                            _ => facts.say("outside calls", format!("{} {name}", node.key)),
                        }
                    }
                    other => return Err(format!("no comparison of {other:?}").into()),
                }
            }
        }
    }
    for pair in guessed.difference(&proven) {
        facts.say("guesses", pair.clone());
    }
    Ok(facts)
}

/// Every topic, with the differences between the scan and the store. It masks
/// secrets in the scan first, as `eg scan` does before it writes.
pub fn compare(graph: &Graph, store: &Store, repo: &NodeRef) -> Outcome<Vec<Topic>> {
    let mut records = graph.records().to_vec();
    redact_code_graph_nodes(&mut records);
    let scanned = scanned(&records);
    let stored = stored(store, repo)?;
    let names: BTreeSet<&'static str> = scanned
        .topics
        .keys()
        .chain(stored.topics.keys())
        .copied()
        .collect();
    Ok(names
        .into_iter()
        .map(|name| {
            let (scan, store) = (scanned.of(name), stored.of(name));
            let in_one_file = |fact: &&String| {
                let mut ends = fact.split(' ').map(|key| scanned.files.get(key));
                matches!(name, "calls" | "guesses")
                    && matches!((ends.next(), ends.next()), (Some(Some(a)), Some(Some(b))) if a == b)
            };
            let (beyond, extra): (Vec<&String>, Vec<&String>) =
                store.difference(&scan).partition(in_one_file);
            Topic {
                name,
                same: scan.intersection(&store).count(),
                missing: scan.difference(&store).cloned().collect(),
                beyond: beyond.len(),
                extra: extra.into_iter().cloned().collect(),
            }
        })
        .collect())
}
