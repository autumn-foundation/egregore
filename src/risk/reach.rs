//! What a change reaches, read from the graph of the base commit: who calls
//! the changed functions, which tests reach them, and which public items the
//! change removes or alters.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use serde::Serialize;

use super::patch::{PatchFile, Target};
use super::{Reason, after_text, is_scanned};
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, NodeKind, SourceSpan, SymbolRole};
use crate::query::liveness::Liveness;
use crate::query::{RepositoryIndex, non_head_current_record_ids, public_api_surface};
use crate::scan_scope::ScanScope;

/// Production callers at which changing a function is a reason by itself.
const WIDELY_CALLED: usize = 20;
/// Call hops followed from a changed function to a test.
const MAX_TEST_HOPS: usize = 3;

/// A function or method whose body or signature the change touches.
#[derive(Debug, Clone, Serialize)]
pub struct ChangedFunction {
    pub record_id: String,
    pub name: String,
    pub path: String,
    pub line: usize,
    /// Distinct production functions that call it by a resolved call.
    pub callers: usize,
    /// Files those callers are in.
    pub caller_files: usize,
}

/// A test that reaches a changed function.
#[derive(Debug, Clone, Serialize)]
pub struct TestToRun {
    pub record_id: String,
    pub name: String,
    pub path: String,
    pub line: Option<usize>,
    /// Calls between the test and the nearest changed function.
    pub hops: usize,
}

/// Everything read from the graph.
#[derive(Debug, Default)]
pub struct Reach {
    pub reasons: Vec<Reason>,
    pub functions: Vec<ChangedFunction>,
    pub tests: Vec<TestToRun>,
}

/// The signatures each public item has after the change, by name and kind.
pub type PublicAfter = BTreeMap<(String, String), BTreeSet<String>>;

/// Reads the public items of the changed files as they stand after the change.
/// A file that cannot be read as code goes to `unparsed`.
pub fn read_after(
    repo: &Path,
    target: &Target,
    code: &[&PatchFile],
    scope: &ScanScope,
    unparsed: &mut Vec<String>,
) -> PublicAfter {
    let mut after = PublicAfter::new();
    for file in code {
        if file.status == super::patch::FileStatus::Deleted || !is_scanned(&file.path, scope) {
            continue;
        }
        let source = crate::fs::SourceFile {
            path: repo.join(&file.path),
            repo_relative_path: file.path.clone(),
        };
        let records = after_text(repo, target, &file.path)
            .and_then(|text| crate::scan_source_text_records(&source, &text, "eg-risk").ok());
        let Some((records, _)) = records else {
            unparsed.push(file.path.clone());
            continue;
        };
        for symbol in records.iter().filter_map(Symbol::read) {
            if symbol.public {
                after
                    .entry((symbol.name.to_owned(), symbol.kind.to_owned()))
                    .or_default()
                    .insert(symbol.signature.to_owned());
            }
        }
    }
    after
}

/// The parts of a `Symbol` node this module reads.
struct Symbol<'a> {
    id: &'a str,
    name: &'a str,
    kind: &'a str,
    path: &'a str,
    span: SourceSpan,
    signature: &'a str,
    public: bool,
    test: bool,
}

impl<'a> Symbol<'a> {
    fn read(record: &'a GraphRecord) -> Option<Self> {
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            repo_relative_path: Some(path),
            span: Some(span),
            name: Some(name),
            symbol_kind,
            visibility,
            signature,
            role,
            ..
        } = record
        else {
            return None;
        };
        let kind = symbol_kind.as_deref().unwrap_or_default();
        Some(Self {
            id,
            name,
            kind,
            path,
            span: *span,
            signature: signature.as_deref().unwrap_or_default(),
            public: visibility.as_deref() == Some("public"),
            test: *role == Some(SymbolRole::Test) || kind == "test",
        })
    }
}

/// Reads the reach of `code` from `records`, the graph of the base commit.
pub fn reach(
    records: &[GraphRecord],
    code: &[&PatchFile],
    after: &PublicAfter,
    scope: &ScanScope,
    unparsed: &mut Vec<String>,
) -> Reach {
    let by_old_path: HashMap<&str, &PatchFile> = code
        .iter()
        .filter_map(|file| Some((file.old_path.as_deref()?, *file)))
        .filter(|(path, _)| is_scanned(path, scope))
        .collect();

    let index = RepositoryIndex::build(records);
    let mut symbols: HashMap<&str, Symbol<'_>> = HashMap::new();
    let mut callers: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut indexed: BTreeSet<&str> = BTreeSet::new();
    for record in current_records(records, &index) {
        if let Some(symbol) = Symbol::read(record) {
            symbols.insert(symbol.id, symbol);
        } else if let GraphRecord::Edge {
            label: EdgeLabel::Calls,
            source,
            target,
            resolution,
            ..
        } = record
        {
            // An ambiguous call names every candidate, so counting it would
            // credit a function with calls to its namesakes.
            if matches!(resolution, None | Some(CallResolution::Resolved)) {
                callers.entry(target).or_default().insert(source);
            }
        } else if let GraphRecord::Node {
            kind: NodeKind::File,
            repo_relative_path: Some(path),
            ..
        } = record
        {
            indexed.insert(path);
        }
    }
    unparsed.extend(
        by_old_path
            .keys()
            .filter(|path| !indexed.contains(**path))
            .map(|path| (*path).to_owned()),
    );

    let mut reach = Reach::default();
    let mut changed: Vec<&Symbol<'_>> = symbols
        .values()
        .filter(|symbol| !symbol.test && matches!(symbol.kind, "function" | "method"))
        .filter(|symbol| {
            by_old_path
                .get(symbol.path)
                .is_some_and(|file| touches(file, symbol.span))
        })
        .collect();
    changed.sort_by_key(|symbol| symbol.id);
    for symbol in &changed {
        let function = with_callers(symbol, &symbols, &callers);
        if function.callers >= WIDELY_CALLED {
            reach.reasons.push(Reason {
                code: "widely_called",
                detail: format!(
                    "changes {}, called from {} functions in {} files",
                    function.name, function.callers, function.caller_files
                ),
                record_id: Some(function.record_id.clone()),
                path: Some(function.path.clone()),
                line: Some(function.line),
            });
        }
        reach.functions.push(function);
    }
    reach.functions.sort_by(|a, b| {
        (b.callers, &a.path, a.line, &a.record_id).cmp(&(a.callers, &b.path, b.line, &b.record_id))
    });
    reach.reasons.extend(public_reasons(
        records,
        &index,
        &symbols,
        &by_old_path,
        after,
    ));
    reach.reasons.sort_by(|a, b| {
        (a.code, &a.path, a.line, &a.record_id).cmp(&(b.code, &b.path, b.line, &b.record_id))
    });
    reach.tests = tests_reaching(&changed, &symbols, &callers);
    reach
}

/// The records that describe the code as it stands. A supplied graph can hold
/// history: old versions, and code that is gone.
fn current_records<'a>(
    records: &'a [GraphRecord],
    index: &RepositoryIndex,
) -> impl Iterator<Item = &'a GraphRecord> {
    let liveness = Liveness::new(records);
    let not_at_head = non_head_current_record_ids(records, index);
    records
        .iter()
        .enumerate()
        .filter_map(move |(position, record)| {
            let (id, latest) = match record {
                GraphRecord::Node { id, .. } => (id, liveness.is_latest_node_version(id, position)),
                GraphRecord::Edge { id, .. } => (id, liveness.is_latest_edge_version(id, position)),
                GraphRecord::Tombstone { .. } => return None,
            };
            (latest && !liveness.deleted(id) && !not_at_head.contains(id.as_str()))
                .then_some(record)
        })
}

/// `symbol` with its production callers counted.
fn with_callers(
    symbol: &Symbol<'_>,
    symbols: &HashMap<&str, Symbol<'_>>,
    callers: &HashMap<&str, BTreeSet<&str>>,
) -> ChangedFunction {
    let production: Vec<&Symbol<'_>> = callers
        .get(symbol.id)
        .into_iter()
        .flatten()
        .filter(|caller| **caller != symbol.id)
        .filter_map(|caller| symbols.get(caller))
        .filter(|caller| !caller.test)
        .collect();
    let files: BTreeSet<&str> = production.iter().map(|caller| caller.path).collect();
    ChangedFunction {
        record_id: symbol.id.to_owned(),
        name: symbol.name.to_owned(),
        path: symbol.path.to_owned(),
        line: symbol.span.start_line,
        callers: production.len(),
        caller_files: files.len(),
    }
}

fn touches(file: &PatchFile, span: SourceSpan) -> bool {
    let line = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    file.hunks
        .iter()
        .any(|hunk| hunk.touches_old(line(span.start_line), line(span.end_line)))
}

/// Public items of the changed files that are gone or declared differently
/// after the change. An item that moved between changed files is not gone.
fn public_reasons(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    symbols: &HashMap<&str, Symbol<'_>>,
    by_old_path: &HashMap<&str, &PatchFile>,
    after: &PublicAfter,
) -> Vec<Reason> {
    let surface = public_api_surface(records, index, None);
    let exported: BTreeSet<&str> = surface
        .items
        .iter()
        .flat_map(|item| [Some(item.record_id), item.target_record_id])
        .flatten()
        .collect();
    exported
        .into_iter()
        .filter_map(|id| symbols.get(id))
        .filter(|symbol| symbol.public && by_old_path.contains_key(symbol.path))
        .filter_map(|symbol| {
            let now = after.get(&(symbol.name.to_owned(), symbol.kind.to_owned()));
            let (code, verb) = match now {
                None => ("public_item_removed", "removes"),
                Some(signatures) if !signatures.contains(symbol.signature) => {
                    ("public_item_changed", "changes the declaration of")
                }
                Some(_) => return None,
            };
            Some(Reason {
                code,
                detail: format!(
                    "{verb} public {} {}",
                    symbol.kind.replace('_', " "),
                    symbol.name
                ),
                record_id: Some(symbol.id.to_owned()),
                path: Some(symbol.path.to_owned()),
                line: Some(symbol.span.start_line),
            })
        })
        .collect()
}

/// Tests within [`MAX_TEST_HOPS`] resolved calls of a changed function,
/// nearest first.
fn tests_reaching(
    changed: &[&Symbol<'_>],
    symbols: &HashMap<&str, Symbol<'_>>,
    callers: &HashMap<&str, BTreeSet<&str>>,
) -> Vec<TestToRun> {
    let mut seen: BTreeSet<&str> = changed.iter().map(|symbol| symbol.id).collect();
    let mut frontier: Vec<&str> = seen.iter().copied().collect();
    let mut tests = Vec::new();
    for hops in 1..=MAX_TEST_HOPS {
        let mut next = Vec::new();
        for caller in frontier.iter().filter_map(|id| callers.get(id)).flatten() {
            let Some(symbol) = symbols.get(caller) else {
                continue;
            };
            if !seen.insert(symbol.id) {
                continue;
            }
            next.push(symbol.id);
            if symbol.test {
                tests.push(TestToRun {
                    record_id: symbol.id.to_owned(),
                    name: symbol.name.to_owned(),
                    path: symbol.path.to_owned(),
                    line: Some(symbol.span.start_line),
                    hops,
                });
            }
        }
        frontier = next;
    }
    tests.sort_by(|a, b| {
        (a.hops, &a.path, &a.name, &a.record_id).cmp(&(b.hops, &b.path, &b.name, &b.record_id))
    });
    tests
}
