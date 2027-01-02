//! Reads the code of a repository into Egregore's store.
//!
//! ADR `the-database-is-the-engine` gives the reasons, and
//! `docs/schema/extractor.md` says where each fact goes. The parsers and the
//! rules are those of `eg scan`. What is different is what it keeps:
//!
//! - It reads one file at a time and drops the records of that file before the
//!   next one. No graph of the repository is ever in memory.
//! - A call that it cannot resolve is one edge to a set of candidates.
//! - The places of symbols are one property of their file.
//! - It writes only what changed. A second scan of the same code writes
//!   nothing.
//!
//! ```no_run
//! # use std::path::Path;
//! # use crate::engine::extract::{Extractor, Repository};
//! # use crate::engine::store::{Store, ValidTime};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let store = Store::open(Path::new(".egregore-new"))?;
//! let mut extractor = Extractor::new(&store, Repository::of(Path::new("."), None));
//! let report = extractor.scan(Path::new("."), ValidTime::now())?;
//! println!("{} files", report.files);
//! # Ok(())
//! # }
//! ```

mod error;
pub mod feeds;
mod git;
mod history;
pub(in crate::engine) mod key;
mod log_time;
mod parsed;
mod reports;
mod wants;
mod write;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::crate_attribution::{CrateAttributionIndex, ManifestPackageFact};
use crate::engine::store::{
    EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Properties, Receipt, Store, ValidTime, Value,
};
use crate::engine::tools::questions;
use crate::extract::{
    ReadSource, SYNTAX_ERROR, language_of, parser_versions, read_source, repository_name,
    settle_coverage,
};
use crate::fs::{ScanCoverageTally, discover_source_files_with_coverage};
use crate::identity::{
    RepositoryIdentity, compute_repository_identity, working_tree_has_edits, working_tree_snapshot,
};
use crate::ir::{GraphRecord, NodeKind, RepositoryIdentityPayload, SnapshotHead};
use crate::languages::cross_file::{FileFacts, settle_crate_roots};
use crate::manifest_deps::{scan_dependency_records, scan_manifest_package_facts};
use crate::redaction::RedactionTally;

pub use error::ExtractError;
pub use history::{Former, Replayed, former};
pub use reports::{Dangling, Reported, Unlinked, erase_leftovers, find, write_reports};

use parsed::Parsed;
use wants::{Tree, Wants, package, whole};

/// Erases the code, the commits and the logs of the repository with this
/// record ID, also the code that a commit deleted before. A call for one that
/// is not there does nothing.
///
/// # Errors
///
/// When the store refuses. The same call again removes the rest.
pub fn remove_repository(store: &Store, id: &str) -> Result<Receipt, ExtractError> {
    write::remove(store, &key::node(NodeLabel::Repo, id))
}

/// The name of this tool on an `Ingest` node.
const TOOL: &str = "code";

/// The repository that an extractor reads.
#[derive(Debug, Clone)]
pub struct Repository {
    /// The record ID, as `eg scan` gives it.
    id: String,
    key: String,
    name: String,
    identity: RepositoryIdentityPayload,
}

impl Repository {
    /// The repository in `root`. `name` replaces the identity that its remote
    /// or its first commit gives.
    #[must_use]
    pub fn of(root: &Path, name: Option<&str>) -> Self {
        compute_repository_identity(root, name).into()
    }

    /// Its node.
    #[must_use]
    pub fn node(&self) -> NodeRef {
        NodeRef::new(NodeLabel::Repo, self.key.as_str())
    }

    /// Its record ID, as `eg scan` gives it.
    #[must_use]
    pub fn record_id(&self) -> &str {
        &self.id
    }

    /// Its name in the store.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The node of a file.
    #[must_use]
    pub fn file(&self, path: &str) -> NodeRef {
        let id = crate::ir::stable_id(&["node", "file", &self.id, path]);
        key::node(NodeLabel::File, &id)
    }

    /// The path of a file in the store. It starts with the name of the
    /// repository.
    #[must_use]
    pub fn path(&self, path: &str) -> String {
        format!("{}/{path}", self.name)
    }

    fn properties(&self) -> Properties {
        let mut properties = Properties::from([
            ("name", Value::from(self.name.as_str())),
            ("record", Value::from(self.id.as_str())),
            (
                "identity",
                Value::from(self.identity.identity_source.as_str()),
            ),
        ]);
        let optional = |name, value: &Option<String>| value.as_deref().map(|v| (name, v.into()));
        properties.extend(optional("remote", &self.identity.remote_url));
        properties.extend(optional("root_commit", &self.identity.root_commit_sha));
        properties
    }
}

impl From<RepositoryIdentity> for Repository {
    fn from(identity: RepositoryIdentity) -> Self {
        Self {
            key: key::of_record(&identity.id).into_owned(),
            id: identity.id,
            name: repository_name(&identity.payload),
            identity: identity.payload,
        }
    }
}

/// What the tree is, next to its source files.
#[derive(Debug, Default)]
pub struct Snapshot {
    /// The commit that the tree is at.
    pub commit: Option<String>,
    /// Whether the files differ from the commit.
    pub dirty: bool,
    /// Whether anything that a scan reads differs from the commit, also a
    /// manifest. The next write of the commit then has
    /// work to do.
    pub edited: bool,
    /// The Cargo manifests of the tree.
    pub manifests: Vec<ManifestPackageFact>,
    /// The records of [`scan_dependency_records`].
    pub dependencies: Vec<GraphRecord>,
    /// What the walk over the tree saw. `None` when there was no walk.
    pub walk: Option<ScanCoverageTally>,
}

/// What a write did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// The files that the store has now.
    pub files: usize,
    /// The files that no parser could use.
    pub unread: usize,
    /// The nodes and edges that the write touched.
    pub receipt: Receipt,
    /// The time from which the tree is true. `None` when nothing changed.
    pub at: Option<ValidTime>,
}

/// Keeps one repository in a store.
///
/// It holds what it needs to understand a changed file next to the others, so
/// a caller that writes commit after commit keeps one and reads only the
/// changed files. A new extractor starts from any state of the store: it
/// compares, and writes the difference.
#[derive(Debug)]
pub struct Extractor<'s> {
    store: &'s Store,
    repository: Repository,
    parsed: BTreeMap<String, Parsed>,
    /// The facts of the parsed files that have some.
    facts: BTreeMap<String, FileFacts>,
    /// Why each of the other source files could not be read.
    unread: BTreeMap<String, String>,
    written: write::Written,
}

impl<'s> Extractor<'s> {
    /// An extractor that has read nothing yet.
    #[must_use]
    pub fn new(store: &'s Store, repository: Repository) -> Self {
        Self {
            store,
            repository,
            parsed: BTreeMap::new(),
            facts: BTreeMap::new(),
            unread: BTreeMap::new(),
            written: write::Written::default(),
        }
    }

    /// The live files of the repository, and since when each one says what it
    /// says.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn files(&self) -> Result<BTreeMap<String, ValidTime>, ExtractError> {
        let inside = self.repository.path("");
        let mut files = BTreeMap::new();
        let every = questions::every(NodeLabel::File);
        self.store.visit(every.text, &[], |file| {
            let path = file.stored.text("path").unwrap_or_default();
            if let Some(path) = path.strip_prefix(&inside).filter(|_| file.live) {
                files.insert(path.to_owned(), file.since);
            }
        })?;
        Ok(files)
    }

    /// Whether the store has the commit.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn has_commit(&self, sha: &str) -> Result<bool, ExtractError> {
        let node = self.repository.commit(sha);
        Ok(self.store.get(&node)?.and_then(Found::live).is_some())
    }

    /// The store that it writes to.
    #[must_use]
    pub const fn store(&self) -> &'s Store {
        self.store
    }

    /// Reads one source file. `bytes` is its content, or `None` when nobody
    /// can read it. A file of a language that no parser reads is left out.
    ///
    /// # Errors
    ///
    /// When a parser cannot start, or says something that has no place in the
    /// store.
    pub fn read(&mut self, path: &str, bytes: Option<&[u8]>) -> Result<(), ExtractError> {
        if language_of(path).is_none() {
            return Ok(());
        }
        if let (Some(before), Some(bytes)) = (self.parsed.get(path), bytes)
            && before.content_hash == *blake3::hash(bytes).to_hex()
        {
            return Ok(());
        }
        self.forget(path);
        match read_source(&self.repository.id, path, bytes)? {
            ReadSource::Read { records, mut facts } => {
                let bytes = bytes.unwrap_or_default();
                let parsed = Parsed::new(path, bytes, records)?;
                if !facts.is_empty() {
                    facts.pack();
                    self.facts.insert(path.to_owned(), *facts);
                }
                self.parsed.insert(path.to_owned(), parsed);
            }
            ReadSource::Skipped { reason } => {
                self.unread.insert(path.to_owned(), reason);
            }
        }
        self.written.manifests = None;
        Ok(())
    }

    /// The tree no longer has this file.
    pub fn forget(&mut self, path: &str) {
        let parsed = self.parsed.remove(path);
        let unread = self.unread.remove(path);
        self.facts.remove(path);
        if parsed.is_some() || unread.is_some() {
            self.written.manifests = None;
        }
    }

    /// Reads the tree in `root` and makes the store say what it says, from
    /// `at`.
    ///
    /// # Errors
    ///
    /// When the tree cannot be read or the store refuses.
    pub fn scan(&mut self, root: &Path, at: ValidTime) -> Result<Report, ExtractError> {
        let (head, dirty) = working_tree_snapshot(root);
        self.scan_as(root, &head, dirty, at)
    }

    /// [`Self::scan`] of a tree that the caller has compared with its commit.
    /// `dirty` says that they differ.
    ///
    /// # Errors
    ///
    /// As [`Self::scan`].
    pub fn scan_as(
        &mut self,
        root: &Path,
        head: &SnapshotHead,
        dirty: bool,
        at: ValidTime,
    ) -> Result<Report, ExtractError> {
        let (sources, walk) = discover_source_files_with_coverage(root)?;
        let paths: BTreeSet<&str> = sources
            .iter()
            .map(|file| file.repo_relative_path.as_str())
            .collect();
        let known = self.parsed.keys().chain(self.unread.keys());
        let gone: Vec<String> = known
            .filter(|path| !paths.contains(path.as_str()))
            .cloned()
            .collect();
        for path in gone {
            self.forget(&path);
        }
        for file in &sources {
            let bytes = std::fs::read(&file.path).ok();
            self.read(&file.repo_relative_path, bytes.as_deref())?;
        }
        let snapshot = Snapshot {
            commit: match head {
                SnapshotHead::Commit { sha } => Some(sha.clone()),
                _ => None,
            },
            dirty,
            edited: dirty
                || matches!(head, SnapshotHead::Commit { .. }) && working_tree_has_edits(root),
            manifests: scan_manifest_package_facts(root)?,
            dependencies: scan_dependency_records(root, &self.repository.id)?,
            walk: Some(walk),
        };
        self.write(&snapshot, at)
    }

    /// Makes the store say what the read files say, from `at`. When `at` is
    /// not after the last write of this repository, the write is true from one
    /// microsecond after that one.
    ///
    /// When the store has the same commit and neither tree is dirty, no code
    /// changed: the write [corrects](crate::engine::store::Batch::correcting) the
    /// last one, and `at` does not count. So after a start, first write the
    /// commit that the store has, and then the next one. Else a change of the
    /// extractor looks like a change of the code.
    ///
    /// A write that fits in one transaction is there completely or not at all.
    /// A larger one, such as a first scan, takes several. When it stops half
    /// way, the next write completes it.
    ///
    /// # Errors
    ///
    /// When the store refuses.
    pub fn write(&mut self, snapshot: &Snapshot, at: ValidTime) -> Result<Report, ExtractError> {
        self.put(snapshot, at, None)
    }

    /// Writes the read files as those of a commit, and the commit.
    fn write_commit(
        &mut self,
        snapshot: &Snapshot,
        point: history::Point,
    ) -> Result<Report, ExtractError> {
        self.put(snapshot, point.time, Some(point))
    }

    fn put(
        &mut self,
        snapshot: &Snapshot,
        at: ValidTime,
        point: Option<history::Point>,
    ) -> Result<Report, ExtractError> {
        let (plan, files) = self.plan(snapshot, at, point)?;
        let receipt = write::apply_all(self.store, &plan.steps, plan.time)?;
        self.written = plan.written;
        Ok(Report {
            files,
            unread: self.unread.len(),
            receipt,
            at: (!plan.steps.is_empty()).then_some(plan.time.at),
        })
    }

    /// The steps of a write, and how many files the tree has.
    fn plan(
        &mut self,
        snapshot: &Snapshot,
        at: ValidTime,
        point: Option<history::Point>,
    ) -> Result<(write::Plan, usize), ExtractError> {
        let attribution = CrateAttributionIndex::from_facts(snapshot.manifests.clone());
        // An error leaves `written` empty, so the next write asks the store.
        let mut written = std::mem::take(&mut self.written);
        let same_code = written.manifests.as_ref() == Some(&snapshot.manifests);
        if !same_code {
            written.manifests = Some(snapshot.manifests.clone());
        }
        let mut write = write::Write::new(self.store, &self.repository, written)?;
        if same_code {
            for path in self.parsed.keys() {
                write.same_file(&self.repository.file(path));
            }
        } else {
            settle_crate_roots(&mut self.facts);
            self.code(&mut write, &attribution)?;
        }
        let mut problems: Vec<String> = self
            .unread
            .iter()
            .map(|(path, reason)| format!("{reason} {path}"))
            .collect();
        problems.extend(
            self.parsed
                .iter()
                .filter(|(_, parsed)| parsed.is_broken())
                .map(|(path, _)| format!("{SYNTAX_ERROR} {path}")),
        );
        let manifests = self.manifests(snapshot, &attribution, &mut problems)?;
        let mut indexed: BTreeSet<&str> = self.parsed.keys().map(String::as_str).collect();
        for (path, wants) in manifests {
            indexed.insert(path);
            write.file(self.repository.file(path), wants)?;
        }

        let (repo, ingest) = self.about(snapshot, &indexed, &problems);
        Ok((write.plan(repo, ingest, at, point)?, indexed.len()))
    }

    /// Works out what the store must hold for the read files.
    fn code(
        &self,
        write: &mut write::Write<'_>,
        attribution: &CrateAttributionIndex,
    ) -> Result<(), ExtractError> {
        let tree = Tree::new(
            &self.repository,
            &self.parsed,
            &self.facts,
            &self.unread,
            attribution,
        );
        for (path, parsed) in &self.parsed {
            let wants = tree.file(&self.repository, path, parsed, attribution)?;
            write.file(self.repository.file(path), wants)?;
        }
        write.shared(tree.shared(&self.repository, &self.parsed))
    }

    /// The manifests that declare dependencies. Such a file has a node, though
    /// no parser of code reads it.
    fn manifests<'a>(
        &self,
        snapshot: &'a Snapshot,
        attribution: &CrateAttributionIndex,
        problems: &mut Vec<String>,
    ) -> Result<BTreeMap<&'a str, Wants>, ExtractError> {
        let mut files: BTreeMap<&str, Wants> = BTreeMap::new();
        for record in &snapshot.dependencies {
            let GraphRecord::Node {
                id,
                kind,
                name,
                repo_relative_path: Some(path),
                dependency,
                ..
            } = record
            else {
                // Each edge says that a manifest has one of these nodes.
                continue;
            };
            let name = name.as_deref().unwrap_or_default();
            let full_path = Value::from(self.repository.path(path));
            let file = self.repository.file(path);
            match (kind, dependency) {
                (NodeKind::Diagnostic, _) => problems.push(format!("{name} {path}")),
                (NodeKind::File, _) => {
                    let wants = files.entry(path).or_default();
                    let mut properties = package(attribution, path);
                    properties.insert("path", full_path);
                    let edge = EdgeRef::new(self.repository.node(), EdgeLabel::Contains, file);
                    wants.nodes.insert(edge.target.clone(), properties);
                    wants.links.insert(edge, Properties::new());
                }
                (NodeKind::DependencyDeclaration, Some(facts)) => {
                    let wants = files.entry(path).or_default();
                    let mut properties = Properties::from([
                        ("name", Value::from(name)),
                        ("path", full_path),
                        ("package", Value::from(facts.declaring_package.as_str())),
                        ("kind", Value::from(facts.dependency_kind.as_str())),
                        ("resolution", Value::from(facts.resolution.as_str())),
                    ]);
                    for (property, value) in [
                        ("declared_as", &facts.declared_as),
                        ("requirement", &facts.declared_requirement),
                        ("resolved", &facts.resolved_version),
                    ] {
                        let value = value.as_deref().map(|value| (property, value.into()));
                        properties.extend(value);
                    }
                    let node = key::node(NodeLabel::Dependency, id);
                    wants.nodes.insert(node.clone(), properties);
                    let edge = EdgeRef::new(file, EdgeLabel::Contains, node);
                    wants.links.insert(edge, Properties::new());
                }
                (other, _) => {
                    return Err(ExtractError::NoPlace {
                        path: path.clone(),
                        what: other.as_str().to_owned(),
                    });
                }
            }
        }
        Ok(files)
    }

    /// The content of the `Repo` node and of the `Ingest` node.
    fn about(
        &self,
        snapshot: &Snapshot,
        indexed: &BTreeSet<&str>,
        problems: &[String],
    ) -> (Properties, Properties) {
        let mut repo = self.repository.properties();
        repo.insert("dirty", Value::from(snapshot.dirty));
        if snapshot.edited {
            repo.insert("edited", Value::from(true));
        }
        let commit = snapshot.commit.as_deref();
        repo.extend(commit.map(|sha| ("head", Value::from(sha))));

        let languages = self.parsed.keys().filter_map(|path| language_of(path));
        let mut parsers = Vec::new();
        for (parser, version) in parser_versions(&languages.collect()) {
            parsers.push(format!("{parser} {version}"));
        }
        let mut ingest = Properties::from([
            ("tool", Value::from(TOOL)),
            ("version", Value::from(crate::extract::VERSION)),
            ("repo", Value::from(self.repository.key.as_str())),
            ("parsers", Value::from(parsers.join("\n"))),
        ]);
        ingest.extend(commit.map(|sha| ("commit", Value::from(sha))));
        if let Some(mut walk) = snapshot.walk.clone() {
            settle_coverage(&mut walk, indexed, self.unread.keys().map(String::as_str));
            let skipped: Vec<String> = walk
                .skipped_by_extension
                .iter()
                .map(|(extension, count)| format!("{extension} {count}"))
                .collect();
            ingest.extend([
                ("files_walked", whole(walk.files_walked as u64)),
                ("files_indexed", whole(walk.files_indexed as u64)),
                ("complete", Value::from(walk.coverage_complete)),
                ("skipped", Value::from(skipped.join("\n"))),
            ]);
        }
        let mut secrets = RedactionTally::default();
        for file in self.parsed.values() {
            secrets.add(&file.redacted);
        }
        let mut redacted: Vec<String> = secrets
            .counts
            .iter()
            .map(|(class, count)| format!("{} {count}", class.as_str()))
            .collect();
        redacted.sort();
        if !redacted.is_empty() {
            ingest.insert("redacted", Value::from(redacted.join("\n")));
        }
        if !problems.is_empty() {
            ingest.insert("problems", Value::from(problems.join("\n")));
        }
        (repo, ingest)
    }
}
