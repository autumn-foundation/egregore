//! `eg mutants`: which small breaks of a change would no test notice?
//!
//! A test that runs a line does not always check it. The way to know is to
//! break the line and see whether a test fails. Done by hand that takes an
//! edit and a build for each break. Here every break goes into one patch,
//! each behind its own switch, so one build tries them all
//! ([`splice::instrument`]).
//!
//! This module reads and plans. It builds nothing, runs no test and writes
//! nothing to the repository. The code graph says which function a break is in
//! and which tests call that function.

#![allow(clippy::redundant_pub_crate)]

pub(crate) mod sites;
pub(crate) mod splice;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use tree_sitter::Parser;

use crate::ir::{GraphRecord, NodeKind, SnapshotHead, SymbolRole};
use crate::languages::{Language, rust_parse::parse_rust};
use crate::query::CallerIndex;
use crate::risk::patch::{self, PatchFile, Target};
use crate::risk::{Listed, Request, RiskError, TestToRun, base_tree};
use sites::{MutantKind, Site, Skipped};

/// Call hops followed from a function to a test.
const MAX_TEST_HOPS: usize = 3;
/// Tests printed for each function.
const MAX_TESTS: usize = 5;

/// Printed with every answer.
pub(crate) const DISCLAIMER: &str = "A mutant that no test notices is a lead, not proof of a missing test: some breaks change nothing that matters. The tests listed are found by resolved calls, so a test that runs the built program is not among them.";

/// Which code to break.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Selection<'a> {
    /// The lines that a change adds.
    Change(Request<'a>),
    /// Everything in the working tree at or below a path.
    Under(&'a str),
}

/// Why no answer could be given.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MutantsError {
    /// The change could not be read, or its tree could not be scanned.
    #[error(transparent)]
    Change(#[from] RiskError),
    /// No Rust file is at or below the path.
    #[error("no Rust file of the scan is at or below {0:?}")]
    NoRustFiles(String),
    /// A number to leave out names no mutant.
    #[error("there is no mutant {0}")]
    UnknownMutant(usize),
}

impl From<anyhow::Error> for MutantsError {
    fn from(error: anyhow::Error) -> Self {
        Self::Change(RiskError::Scan(error))
    }
}

/// One break to try.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Mutant {
    /// The value of `EG_MUTANT` that switches it on.
    pub id: usize,
    pub kind: MutantKind,
    pub line: usize,
    /// 1-based, in bytes.
    pub column: usize,
}

/// A function with mutants.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MutatedFunction {
    pub record_id: String,
    pub name: String,
    pub path: String,
    pub line: usize,
    /// Tests that reach it within three resolved calls, nearest first.
    pub tests: Listed<TestToRun>,
    pub mutants: Vec<Mutant>,
}

/// A file of the selection that was not read, or not all of it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct NotRead {
    pub path: String,
    pub reason: &'static str,
}

/// The answer.
#[derive(Debug, Serialize)]
pub(crate) struct Plan {
    /// The commit that the change is compared with; `null` with `--under`.
    pub base: Option<String>,
    /// The commit that the patch applies to; `null` for the working tree.
    pub head: Option<String>,
    /// Mutants in the patch.
    pub total: usize,
    /// By place.
    pub functions: Vec<MutatedFunction>,
    /// Numbers left out of the patch by the caller.
    pub left_out: Vec<usize>,
    /// Places that look like a mutant and are none, by reason.
    pub skipped: BTreeMap<Skipped, usize>,
    pub not_read: Vec<NotRead>,
    pub disclaimer: &'static str,
    /// The change that writes the mutants into the code.
    #[serde(skip)]
    pub patch: String,
}

/// Plans the mutants of `selection` in the repository rooted at `repo`, without
/// those numbered in `leave_out`.
pub(crate) fn plan(
    repo: &Path,
    selection: Selection<'_>,
    leave_out: &BTreeSet<usize>,
) -> Result<Plan, MutantsError> {
    let (base, target, chosen, mut not_read) = choose_files(repo, selection)?;
    let graph;
    let records = if chosen.is_empty() {
        &[]
    } else {
        graph = scan(repo, &target, &chosen)?;
        graph.records()
    };
    let mut planner = Planner {
        functions: Functions::of(records),
        callers: CallerIndex::new(records),
        leave_out,
        last_id: 0,
        planned: Vec::new(),
        skipped: BTreeMap::new(),
        left_out: Vec::new(),
        patch: String::new(),
    };
    for (path, lines) in &chosen {
        let gap = match read(repo, &target, path) {
            Ok(text) => planner.file(path, lines, &text)?,
            Err(reason) => Some(reason),
        };
        not_read.extend(gap.map(|reason| NotRead {
            path: path.clone(),
            reason,
        }));
    }
    let left_out = planner.left_out;
    if let Some(unknown) = leave_out.iter().find(|id| !left_out.contains(id)) {
        return Err(MutantsError::UnknownMutant(*unknown));
    }
    not_read.sort();
    Ok(Plan {
        base,
        head: match target {
            Target::Commit(head) => Some(head),
            Target::WorkingTree => None,
        },
        total: planner.last_id - left_out.len(),
        functions: planner.planned,
        left_out,
        skipped: planner.skipped,
        not_read,
        disclaimer: DISCLAIMER,
        patch: planner.patch,
    })
}

/// Collects the answer, one file after the other.
struct Planner<'a> {
    functions: Functions<'a>,
    callers: CallerIndex<'a>,
    leave_out: &'a BTreeSet<usize>,
    last_id: usize,
    planned: Vec<MutatedFunction>,
    skipped: BTreeMap<Skipped, usize>,
    left_out: Vec<usize>,
    patch: String,
}

impl Planner<'_> {
    /// Adds the mutants of one file, and says what of it was not read.
    fn file(&mut self, path: &str, lines: &Lines, text: &str) -> Result<Option<&'static str>> {
        let mut parser = rust_parser()?;
        let Some(syntax) = parse_rust(&mut parser, text)
            .filter(|syntax| syntax.tree.root_node().kind() == "source_file")
        else {
            return Ok(Some("does_not_parse"));
        };
        let root = syntax.tree.root_node();
        let found = sites::find(root, text, &self.functions.never_returning);
        for (why, first, last, start) in found.skipped {
            if lines.touch(first, last) && self.functions.at(path, text, start).is_some() {
                *self.skipped.entry(why).or_insert(0) += 1;
            }
        }
        let mut written: Vec<(usize, Site)> = Vec::new();
        for site in found.sites {
            if !lines.touch(site.first_line, site.last_line) {
                continue;
            }
            let Some(function) = self.functions.at(path, text, site.start) else {
                continue;
            };
            self.last_id += 1;
            if self.leave_out.contains(&self.last_id) {
                self.left_out.push(self.last_id);
                continue;
            }
            written.push((self.last_id, site));
            self.add(&function, &site);
        }
        let broken = splice::instrument(root, text, &written);
        self.patch
            .push_str(&splice::unified_diff(path, text, &broken));
        Ok(root.has_error().then_some("parsed_in_part"))
    }

    fn add(&mut self, function: &Function<'_>, site: &Site) {
        let known = self
            .planned
            .iter()
            .rposition(|planned| planned.record_id == function.id);
        let at = known.unwrap_or_else(|| {
            self.planned.push(function.planned(&self.callers));
            self.planned.len() - 1
        });
        self.planned[at].mutants.push(Mutant {
            id: self.last_id,
            kind: site.kind,
            line: site.line,
            column: site.column,
        });
    }
}

/// The lines of a file that are to be broken.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Lines {
    All,
    /// First and last line of each run, 1-based.
    Runs(Vec<(usize, usize)>),
}

impl Lines {
    /// Whether any chosen line is in `first..=last`.
    fn touch(&self, first: usize, last: usize) -> bool {
        match self {
            Self::All => true,
            Self::Runs(runs) => runs.iter().any(|(from, to)| *from <= last && first <= *to),
        }
    }

    fn added_by(file: &PatchFile) -> Self {
        Self::Runs(
            file.hunks
                .iter()
                .filter(|hunk| !hunk.added.is_empty())
                .map(|hunk| {
                    let first = hunk.new_start as usize;
                    (first, first + hunk.added.len() - 1)
                })
                .collect(),
        )
    }
}

type Chosen = (Option<String>, Target, Vec<(String, Lines)>, Vec<NotRead>);

/// The Rust files to break, and the changed code in other languages.
fn choose_files(repo: &Path, selection: Selection<'_>) -> Result<Chosen, MutantsError> {
    let request = match selection {
        Selection::Change(request) => request,
        Selection::Under(under) => {
            let wanted = under.trim_start_matches("./").trim_end_matches('/');
            let mut files: Vec<(String, Lines)> = crate::fs::discover_source_files(repo)
                .map_err(anyhow::Error::from)?
                .into_iter()
                .map(|file| file.repo_relative_path)
                .filter(|path| {
                    matches!(wanted, "" | ".")
                        || path
                            .strip_prefix(wanted)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                })
                .filter(|path| crate::languages::detect(path) == Some(Language::Rust))
                .map(|path| (path, Lines::All))
                .collect();
            files.sort_by(|a, b| a.0.cmp(&b.0));
            if files.is_empty() {
                return Err(MutantsError::NoRustFiles(under.to_owned()));
            }
            return Ok((None, Target::WorkingTree, files, Vec::new()));
        }
    };
    let (base, target) = crate::risk::resolve(repo, request)?;
    let scope = crate::scan_scope::current();
    let mut files = Vec::new();
    let mut not_read = Vec::new();
    for file in patch::read_patch(repo, &base, &target).map_err(RiskError::from)? {
        let lines = Lines::added_by(&file);
        if lines == Lines::Runs(Vec::new()) || !scope.admits(&file.path) {
            continue;
        }
        match crate::languages::detect(&file.path) {
            Some(Language::Rust) => files.push((file.path, lines)),
            Some(Language::Python | Language::TypeScript | Language::Go) => {
                not_read.push(NotRead {
                    path: file.path,
                    reason: "language_not_supported",
                });
            }
            None => {}
        }
    }
    Ok((Some(base), target, files, not_read))
}

/// Scans the tree that the patch applies to.
fn scan(repo: &Path, target: &Target, chosen: &[(String, Lines)]) -> Result<crate::Graph> {
    let identity = crate::identity::compute_repository_identity(repo, None);
    if let Target::Commit(head) = target {
        return base_tree::scan_commit(repo, head, &identity, crate::scan_scope::current());
    }
    let copy = copy_working_tree(repo, chosen)?;
    Ok(crate::scan_tree(
        copy.path(),
        &identity,
        (SnapshotHead::UnbornHead, true),
        base_tree::SCAN_TIME,
        None,
        Some(base_tree::SCAN_TIME),
        base_tree::is_read,
    )?)
}

/// The source files and manifests of the working tree, in a private directory.
///
/// A scan of the repository itself reads only files that Git tracks. A new file
/// is often most of a change, so the copy has those of `chosen` too.
fn copy_working_tree(repo: &Path, chosen: &[(String, Lines)]) -> Result<tempfile::TempDir> {
    let copy = tempfile::Builder::new()
        .prefix("eg-mutants-")
        .tempdir()
        .context("could not create a temporary directory for the scan")?;
    let tracked = crate::fs::discover_source_files(repo)?
        .into_iter()
        .chain(crate::fs::discover_cargo_manifests(repo)?)
        .map(|file| file.repo_relative_path);
    let paths: BTreeSet<String> = tracked
        .chain(chosen.iter().map(|(path, _)| path.clone()))
        .collect();
    for path in paths {
        // A file that cannot be read is reported when it is to be broken.
        let Ok(text) = crate::fs::read_repo_file(repo, &repo.join(&path)) else {
            continue;
        };
        let target = copy.path().join(&path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, text)
            .with_context(|| format!("could not copy {path} for the scan"))?;
    }
    Ok(copy)
}

/// The text of a file of the target, or why it cannot be broken.
fn read(repo: &Path, target: &Target, path: &str) -> Result<String, &'static str> {
    // Git writes such a path in quotes, with escapes.
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\\'))
    {
        return Err("unusual_path");
    }
    match target {
        Target::Commit(head) => patch::file_at(repo, head, path),
        Target::WorkingTree => crate::fs::read_repo_file(repo, &repo.join(path)).ok(),
    }
    .ok_or("unreadable")
}

fn rust_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
    Ok(parser)
}

/// A function of the graph.
#[derive(Debug, Clone, Copy)]
struct Function<'a> {
    id: &'a str,
    name: &'a str,
    path: &'a str,
    line: usize,
    start: usize,
    end: usize,
    test: bool,
}

impl Function<'_> {
    fn planned(&self, callers: &CallerIndex<'_>) -> MutatedFunction {
        let mut tests: Vec<TestToRun> = callers
            .covering_rows(self.id, MAX_TEST_HOPS)
            .iter()
            .filter_map(|row| {
                let GraphRecord::Node {
                    id,
                    name: Some(name),
                    repo_relative_path: Some(path),
                    span,
                    ..
                } = row.record
                else {
                    return None;
                };
                Some(TestToRun {
                    record_id: id.clone(),
                    name: name.clone(),
                    path: path.clone(),
                    line: span.as_ref().map(|span| span.start_line),
                    hops: row.hop,
                })
            })
            .collect();
        tests.sort_by(|a, b| {
            (a.hops, &a.path, &a.name, &a.record_id).cmp(&(b.hops, &b.path, &b.name, &b.record_id))
        });
        MutatedFunction {
            record_id: self.id.to_owned(),
            name: self.name.to_owned(),
            path: self.path.to_owned(),
            line: self.line,
            tests: Listed::new(tests, MAX_TESTS),
            mutants: Vec::new(),
        }
    }
}

/// The functions of the graph, by file.
struct Functions<'a> {
    by_path: BTreeMap<&'a str, Vec<Function<'a>>>,
    /// Names of those that are declared to return `!`.
    never_returning: BTreeSet<String>,
}

impl<'a> Functions<'a> {
    fn of(records: &'a [GraphRecord]) -> Self {
        let mut functions = Self {
            by_path: BTreeMap::new(),
            never_returning: BTreeSet::new(),
        };
        for record in records {
            let GraphRecord::Node {
                id,
                kind: NodeKind::Symbol,
                repo_relative_path: Some(path),
                span: Some(span),
                name: Some(name),
                symbol_kind: Some(kind),
                role,
                signature,
                ..
            } = record
            else {
                continue;
            };
            if !matches!(kind.as_str(), "function" | "method" | "test") {
                continue;
            }
            functions.by_path.entry(path).or_default().push(Function {
                id,
                name,
                path,
                line: span.start_line,
                start: span.start_byte,
                end: span.end_byte,
                test: *role == Some(SymbolRole::Test) || kind == "test",
            });
            if signature
                .as_deref()
                .is_some_and(|signature| signature.contains("->!"))
            {
                let last = name.rsplit("::").next().unwrap_or(name);
                functions.never_returning.insert(last.to_owned());
            }
        }
        functions
    }

    /// The innermost function around a byte of a file, unless it is a test.
    fn at(&self, path: &str, text: &str, byte: usize) -> Option<Function<'a>> {
        // The graph counts a CRLF as one byte.
        let byte = byte - text[..byte].matches("\r\n").count();
        self.by_path
            .get(path)?
            .iter()
            .filter(|function| function.start <= byte && byte < function.end)
            .min_by_key(|function| (function.end - function.start, function.id))
            .filter(|function| !function.test)
            .copied()
    }
}
