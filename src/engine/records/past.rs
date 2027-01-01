//! How symbols and files changed, as records.
//!
//! A line is the commits that lead to the code of now along the first parents:
//! the store has the code of these, and of no commit that a merge brought in. So
//! what a merge brought in is one change, made by the merge.
//!
//! A scan of the history has each symbol again at each commit. Here a record
//! stands for all commits of a version, and [`Held`] says which they are. A
//! question about one symbol or a few commits still gets a record for each
//! commit.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::engine::store::pack::{MergedCommit, Places, Span};
use crate::engine::store::read::{Entry, EntryId};
use crate::engine::store::{EdgeLabel, NodeLabel, Store, ValidTime};
use crate::engine::tools::{ToolError, time};
use crate::graph_index::Selector;
use crate::ir::{EdgeLabel as Said, GraphRecord, NodeKind, TemporalMetadata};
use crate::query::Held;
use crate::shared_value::Shared;

use super::Window;
use super::code::{Code, Outcome};
use super::history::{self, Trees};

/// Which code of the past an answer needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Past {
    /// Each version of every symbol.
    Versions,
    /// As [`Self::Versions`], and the code that claims cite, wherever it moved.
    Cited(Cited),
    /// The symbols with this ID or name, at each commit.
    Symbol(String),
    /// Each version of the symbols and files from one commit to another. The
    /// start of a SHA is enough.
    Range {
        /// The older one.
        base: String,
        /// The newer one.
        head: String,
        /// Whether to say what called the symbols that differ.
        callers: bool,
    },
    /// As [`Self::Symbol`], and when the store learned each record.
    Learned(String),
    /// The symbols and files with these IDs, at each commit.
    Named(BTreeSet<String>),
    /// The files that each commit from one to another changed, with their
    /// symbols, as they were at the commit and at the one before it.
    Steps {
        /// The older one, which does not count.
        base: String,
        /// The newer one.
        head: String,
    },
    /// The symbols with this ID or name at some commits, and every commit that
    /// leads to these, also those that a merge brought in, with the files that
    /// it changed.
    Who(String, Trees),
}

/// The code that claims cite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cited {
    /// The record IDs of symbols and files.
    pub ids: BTreeSet<String>,
    /// The paths of files, for a claim that names a place and no ID.
    pub paths: BTreeSet<String>,
    /// The SHAs of the commits at which claims saw the code.
    pub commits: BTreeSet<String>,
}

/// One commit of a line.
struct Step {
    commit: MergedCommit,
    /// The last moment of its code.
    until: ValidTime,
    temporal: TemporalMetadata,
    /// The other commits that it brought in, the oldest first. The store has no
    /// code for them.
    merged: Vec<MergedCommit>,
    /// When the store learned of it, for [`Past::Learned`].
    learned: Option<ValidTime>,
}

/// A commit on a line, its time, and what it brought in.
struct Written {
    time: ValidTime,
    commit: MergedCommit,
    merged: Vec<MergedCommit>,
    learned: Option<ValidTime>,
}

/// Where a record of a node goes.
#[derive(Debug, Clone, Copy)]
struct Place {
    /// The place of a commit on the line.
    at: usize,
    /// The place of one of the commits that it brought in.
    merged: Option<usize>,
    version: usize,
}

impl Place {
    const fn on_line(at: usize, version: usize) -> Self {
        Self {
            at,
            merged: None,
            version,
        }
    }
}

/// The commits of a repository that lead to its code, the oldest first.
struct Line {
    /// The record ID of the repository.
    repository: String,
    steps: Vec<Step>,
}

impl Line {
    /// `writes` are the times of every write, also of those of the working tree.
    /// What such a write has belongs to no commit. `is_clean` says that the code
    /// of now is that of `head`.
    fn of(
        repository: String,
        head: Option<&str>,
        is_clean: bool,
        commits: Vec<Written>,
        mut times: Vec<ValidTime>,
    ) -> Self {
        times.extend(commits.iter().map(|written| written.time));
        times.sort_unstable();
        let newest = commits.iter().max_by_key(|written| written.time);
        let newest = newest.map(|written| written.commit.sha.clone());
        let mut by_sha: HashMap<String, Written> = commits
            .into_iter()
            .map(|written| (written.commit.sha.clone(), written))
            .collect();
        let head = head.filter(|head| by_sha.contains_key(*head));
        let is_now = is_clean && head.is_some();
        let mut next = head.map(str::to_owned).or(newest);
        let mut steps: Vec<Step> = Vec::new();
        while let Some(written) = next.and_then(|sha| by_sha.remove(&sha)) {
            let Written {
                time,
                commit,
                merged,
                learned,
            } = written;
            // The code of the last one is that of now, when the working tree has
            // no edits. A push that went back to it can have written the code
            // again, after other commits.
            let after = times.partition_point(|other| *other <= time);
            let after = times.get(after).filter(|_| !(is_now && steps.is_empty()));
            let until = after.map_or(i64::MAX, |after| after.micros() - 1);
            next = commit.parents.first().cloned();
            steps.push(Step {
                until: ValidTime::from_micros(until),
                temporal: TemporalMetadata {
                    git_parent_commits: commit.parents.first().cloned().into_iter().collect(),
                    ..history::temporal(&commit)
                },
                commit,
                merged,
                learned,
            });
        }
        steps.reverse();
        Self { repository, steps }
    }

    /// Leaves out each commit that is not in `window`. A version from before
    /// the first commit that stays then begins there.
    fn keep(&mut self, window: &HashSet<(String, String)>) {
        let repository = &self.repository;
        let is_in =
            |commit: &MergedCommit| window.contains(&(repository.clone(), commit.sha.clone()));
        self.steps.retain_mut(|step| {
            step.merged.retain(is_in);
            is_in(&step.commit)
        });
    }

    /// The place of the commit whose SHA starts with this, when it is the only
    /// one.
    fn find(&self, prefix: &str) -> Option<usize> {
        let prefix = prefix.to_lowercase();
        let mut found = (0..self.steps.len())
            .filter(|place| self.steps[*place].commit.sha.starts_with(&prefix));
        let one = found.next();
        one.filter(|_| found.next().is_none())
    }

    /// Whether a commit of it has a SHA that starts with this, in lower case.
    fn has(&self, prefix: &str) -> bool {
        self.steps
            .iter()
            .any(|step| step.commit.sha.starts_with(prefix))
    }

    /// The commit whose code an answer is about.
    fn end(&self, trees: &Trees) -> Option<usize> {
        match trees {
            Trees::Head => self.steps.len().checked_sub(1),
            Trees::Sha(prefix) => self.find(prefix),
            Trees::Until(time) => self
                .steps
                .iter()
                .rposition(|step| ValidTime::from_seconds(step.commit.committed) <= *time),
        }
    }

    /// What `selectors` name in the code of a commit.
    fn code_at(
        &self,
        place: usize,
        store: &Store,
        selectors: &[Selector],
        into: &mut Vec<GraphRecord>,
    ) -> Outcome<()> {
        let step = &self.steps[place];
        // The links of now have an index.
        let is_now = step.until == ValidTime::from_micros(i64::MAX);
        let at = Some(step.until).filter(|_| !is_now);
        let code = Code::of_past(store, &self.repository, at)?;
        let temporal = Shared::from(step.temporal.clone());
        for record in super::named(code, selectors)? {
            // The repository is there already, as it is now.
            if record.id() != self.repository {
                into.push(record.with_temporal(temporal.clone()));
            }
        }
        Ok(())
    }

    /// Where a symbol of the file `path` was up to a commit, for the question
    /// who changed it last.
    ///
    /// The store has no code for what a merge brought in. So the last one of
    /// these commits that changed the file counts as the one that changed the
    /// symbol, and those after it have the symbol as the merge has it.
    /// `held` gets each commit that counts for several.
    fn up_to(&self, end: usize, runs: &[Run], path: &str, held: &mut Held) -> Vec<Place> {
        let mut places = Vec::new();
        for run in runs.iter().filter(|run| run.first <= end) {
            for at in run.first..=run.last.min(end) {
                places.push(Place::on_line(at, run.version));
            }
            let merged = &self.steps[run.first].merged;
            let changed = |commit: &MergedCommit| commit.changes().any(|(_, own)| own == path);
            // A merge on the branch brings changes of others into it.
            let wrote = |commit: &MergedCommit| commit.parents.len() < 2 && changed(commit);
            let last = merged.iter().rposition(wrote);
            let Some(last) = last.or_else(|| merged.iter().rposition(changed)) else {
                continue;
            };
            let one = &merged[last];
            let is_other = |commit: &&MergedCommit| {
                commit.sha != one.sha && changed(commit) && commit.parents.len() < 2
            };
            if one.parents.len() > 1 || merged.iter().any(|commit| is_other(&commit)) {
                held.guess(one.sha.clone());
            }
            let mut after = HashSet::new();
            for (place, commit) in merged.iter().enumerate().skip(last) {
                if place == last || commit.parents.iter().any(|parent| after.contains(parent)) {
                    after.insert(&commit.sha);
                    places.push(Place {
                        merged: Some(place),
                        ..Place::on_line(run.first, run.version)
                    });
                }
            }
        }
        places
    }

    /// The commits at which each version was there: the first and the last one,
    /// and the place of the version. `versions` are in the order of their time.
    fn runs(&self, versions: &[Entry]) -> Vec<Run> {
        let mut runs: Vec<Run> = Vec::new();
        for (place, step) in self.steps.iter().enumerate() {
            let after = versions.partition_point(|version| version.since <= step.until);
            let Some(version) = after.checked_sub(1).filter(|at| versions[*at].live) else {
                continue;
            };
            match runs.last_mut() {
                Some(run) if run.version == version && run.last + 1 == place => run.last = place,
                _ => runs.push(Run {
                    first: place,
                    last: place,
                    version,
                }),
            }
        }
        runs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    first: usize,
    last: usize,
    version: usize,
}

/// The parts of `runs` from one commit to another. The last commit of the last
/// run is a part of its own.
fn between(runs: &[Run], start: usize, end: usize) -> Vec<Run> {
    let clip = |run: &Run| Run {
        first: run.first.max(start),
        last: run.last.min(end),
        ..*run
    };
    let mut parts: Vec<Run> = runs.iter().map(clip).collect();
    parts.retain(|part| part.first <= part.last);
    if let Some(part) = parts.last_mut()
        && part.first < part.last
    {
        let last = Run {
            first: part.last,
            ..*part
        };
        part.last -= 1;
        parts.push(last);
    }
    parts
}

/// The versions of a file, with the places of its symbols.
struct FileLine {
    versions: Vec<Entry>,
    places: HashMap<usize, Places>,
}

impl FileLine {
    /// The place of a symbol at a moment.
    fn span(&mut self, key: &str, at: ValidTime) -> Outcome<Option<Span>> {
        let after = self.versions.partition_point(|version| version.since <= at);
        let Some(version) = after.checked_sub(1) else {
            return Ok(None);
        };
        if !self.places.contains_key(&version) {
            let lines = self.versions[version].stored.bytes("lines");
            let places = Places::unpack(lines.unwrap_or_default())?;
            self.places.insert(version, places);
        }
        Ok(self.places.get(&version).and_then(|places| places.of(key)))
    }
}

/// The records of a question about the past.
struct Writer<'c, 's> {
    code: &'c Code<'s>,
    window: Window<'c>,
    /// Whether each record says when the store learned it.
    learned: bool,
    lines: Vec<Line>,
    records: Vec<GraphRecord>,
}

/// The commits of every line and the code that `past` names.
pub fn past(code: &Code<'_>, past: &Past, window: Window<'_>) -> Outcome<(Vec<GraphRecord>, Held)> {
    let mut held = Held::default();
    let mut writer = Writer::new(code, window);
    writer.learned = matches!(past, Past::Learned(_));
    writer.lines()?;
    for line in &writer.lines {
        let shas = line.steps.iter().map(|step| step.commit.sha.clone());
        held.add_line(shas.collect());
    }
    if !matches!(past, Past::Who(..)) {
        writer.commits();
    }
    match past {
        Past::Versions | Past::Cited(_) => {
            let whole = |line: &Line| {
                let last = line.steps.len().saturating_sub(1);
                (line.repository.clone(), (0, last))
            };
            let within = writer.lines.iter().map(whole).collect();
            let symbols = code.every(NodeLabel::Symbol)?;
            writer.versions(symbols, &within, &mut held)?;
            if let Past::Cited(cited) = past {
                writer.cited(cited)?;
            }
        }
        Past::Symbol(handle) | Past::Learned(handle) => {
            writer.write(symbols(code, handle)?, |_, runs, _| at_each_commit(runs))?;
        }
        Past::Named(ids) => {
            let mut nodes = Vec::with_capacity(ids.len());
            for id in ids {
                nodes.extend(code.with_id(id)?);
            }
            nodes.retain(|node| matches!(node.label, NodeLabel::Symbol | NodeLabel::File));
            writer.write(nodes, |_, runs, _| at_each_commit(runs))?;
        }
        Past::Steps { base, head } => {
            for prefix in [base, head] {
                writer.has_code(prefix)?;
            }
            writer.steps(base, head)?;
        }
        Past::Range {
            base,
            head,
            callers,
        } => {
            for prefix in [base, head] {
                writer.has_code(prefix)?;
            }
            writer.range(base, head, *callers, &mut held)?;
        }
        Past::Who(handle, trees) => {
            if let Trees::Sha(prefix) = trees {
                writer.has_code(prefix)?;
            }
            let ends: HashMap<String, usize> = writer
                .lines
                .iter()
                .filter_map(|line| Some((line.repository.clone(), line.end(trees)?)))
                .collect();
            writer.commits_before(&ends);
            writer.write(symbols(code, handle)?, |line, runs, path| {
                let end = ends.get(&line.repository);
                end.map_or_else(Vec::new, |end| line.up_to(*end, runs, path, &mut held))
            })?;
        }
    }
    Ok((writer.records, held))
}

/// The commits of every line, and what `selectors` name at one commit of each.
pub fn at(
    code: &Code<'_>,
    store: &Store,
    trees: &Trees,
    selectors: &[Selector],
) -> Outcome<Vec<GraphRecord>> {
    let mut writer = Writer::new(code, None);
    writer.lines()?;
    if let Trees::Sha(prefix) = trees {
        writer.has_code(prefix)?;
    }
    writer.commits();
    for selector in selectors {
        if let Selector::ByPath(path) = selector {
            writer.first_files(path)?;
        }
    }
    let Writer {
        lines, mut records, ..
    } = writer;
    for line in &lines {
        if let Some(end) = line.end(trees) {
            line.code_at(end, store, selectors, &mut records)?;
        }
    }
    Ok(records)
}

/// The commits of every line, and what `selectors` name at each of them.
pub fn at_each(
    code: &Code<'_>,
    store: &Store,
    selectors: &[Selector],
    budget: usize,
    window: Window<'_>,
) -> Outcome<Option<Vec<GraphRecord>>> {
    let mut writer = Writer::new(code, window);
    writer.lines()?;
    writer.commits();
    for line in &writer.lines {
        for step in 0..line.steps.len() {
            line.code_at(step, store, selectors, &mut writer.records)?;
            if writer.records.len() > budget {
                return Ok(None);
            }
        }
    }
    writer.last_versions()?;
    Ok(Some(writer.records))
}

/// The record, and when the store learned it.
fn learned(record: GraphRecord, at: Option<ValidTime>) -> GraphRecord {
    match at.and_then(time) {
        Some(at) => record.with_transaction_time(at),
        None => record,
    }
}

/// The symbols of every repository as the store had them at a time. This is
/// what it knew then, and not what was true then.
pub fn known(code: &Code<'_>, at: ValidTime) -> Outcome<Vec<GraphRecord>> {
    let mut writer = Writer::new(code, None);
    writer.lines()?;
    let symbols = code.every(NodeLabel::Symbol)?;
    for (line, group) in writer.by_file(symbols)? {
        let file = writer.file_line(&group[0])?.versions.pop();
        let file = file.map(|file| code.known(&file, at)).transpose()?;
        let places = match file.flatten() {
            Some(file) => Places::unpack(file.stored.bytes("lines").unwrap_or_default())?,
            None => continue,
        };
        let repository = writer.lines[line].repository.clone();
        for node in group {
            if let Some(version) = code.known(&node, at)? {
                let record = code.record(&version, places.of(version.key()))?;
                writer.records.push(record);
                writer.hold(&repository, &node)?;
            }
        }
    }
    Ok(writer.records)
}

/// Every commit of the runs of a node.
fn at_each_commit(runs: &[Run]) -> Vec<Place> {
    let each = |run: &Run| {
        let version = run.version;
        (run.first..=run.last).map(move |at| Place::on_line(at, version))
    };
    runs.iter().flat_map(each).collect()
}

/// The symbols with an ID or a name, deleted or not.
fn symbols(code: &Code<'_>, handle: &str) -> Outcome<Vec<Entry>> {
    let mut found = code.named(handle)?;
    found.extend(code.with_id(handle)?);
    found.retain(|entry| entry.label == NodeLabel::Symbol);
    Ok(found)
}

impl<'c, 's> Writer<'c, 's> {
    const fn new(code: &'c Code<'s>, window: Window<'c>) -> Self {
        Self {
            code,
            window,
            learned: false,
            lines: Vec::new(),
            records: Vec::new(),
        }
    }

    /// Writes the last version of each symbol that is here. An answer shows that
    /// one, also when the symbol had nothing to do with the question by then.
    fn last_versions(&mut self) -> Outcome<()> {
        let mut last: HashMap<&str, &str> = HashMap::new();
        for record in &self.records {
            if let GraphRecord::Node {
                id,
                kind: NodeKind::Symbol,
                temporal: Some(temporal),
                ..
            } = record
            {
                last.insert(id, &temporal.git_commit);
            }
        }
        let mut nodes = Vec::with_capacity(last.len());
        for id in last.keys() {
            nodes.extend(self.code.with_id(id)?);
        }
        let last: HashSet<(String, String)> = last
            .into_iter()
            .map(|(id, commit)| (id.to_owned(), commit.to_owned()))
            .collect();
        for (line, group) in self.by_file(nodes)? {
            let mut file = self.file_line(&group[0])?;
            for node in group {
                let versions = self.code.versions(node.id())?;
                let line = &self.lines[line];
                let Some(run) = line.runs(&versions).pop() else {
                    continue;
                };
                let step = &line.steps[run.last];
                let own = (self.code.id(&node)?.to_string(), step.commit.sha.clone());
                if !last.contains(&own) {
                    let record = self.record(&versions[run.version], step, None, &mut file)?;
                    self.records.push(record);
                }
            }
        }
        Ok(())
    }

    /// Writes the files at a path as they first were, so that an answer can
    /// tell a file of another time from a path that no commit had.
    fn first_files(&mut self, path: &str) -> Outcome<()> {
        let mut files = self.code.at_path(path)?;
        files.retain(|node| node.label == NodeLabel::File);
        self.write(files, |_, runs, _| {
            let first = runs.first();
            let place = first.map(|run| Place::on_line(run.first, run.version));
            place.into_iter().collect()
        })
    }

    /// Finds the lines, and writes the repositories.
    fn lines(&mut self) -> Outcome<()> {
        let mut own: HashMap<String, Vec<Written>> = HashMap::new();
        for (repository, entry) in self.code.commits()? {
            let time = entry.stored.integer("time").unwrap_or_default();
            // The node itself is the last one, after those that it brought in.
            let mut commits = history::commits(&entry)?;
            if let Some(commit) = commits.pop() {
                let own = own.entry(repository).or_default();
                own.push(Written {
                    time: ValidTime::from_micros(time),
                    commit,
                    merged: commits,
                    learned: self.learned_at(&entry)?,
                });
            }
        }
        let (mut writes, clean) = (self.code.writes()?, self.code.clean()?);
        for (repository, head) in self.code.repositories()? {
            let id = repository.id().to_owned();
            let commits = own.remove(&id).unwrap_or_default();
            let writes = writes.remove(&id).unwrap_or_default();
            self.records.push(repository);
            let is_clean = clean.contains(&id);
            let mut line = Line::of(id, head.as_deref(), is_clean, commits, writes);
            if let Some(window) = self.window {
                line.keep(window);
            }
            self.lines.push(line);
        }
        Ok(())
    }

    /// When the store learned a version, where the answer needs it.
    fn learned_at(&self, version: &Entry) -> Outcome<Option<ValidTime>> {
        if self.learned {
            self.code.learned(version)
        } else {
            Ok(None)
        }
    }

    /// Refuses a commit that has no code.
    fn has_code(&self, prefix: &str) -> Outcome<()> {
        let prefix = prefix.to_lowercase();
        if self.lines.iter().any(|line| line.has(&prefix)) {
            return Ok(());
        }
        let steps = self.lines.iter().flat_map(|line| &line.steps);
        let mut others = steps.flat_map(|step| &step.merged);
        let found = others.find(|commit| commit.sha.starts_with(&prefix));
        found.map_or(Ok(()), |commit| Err(ToolError::NoCode(commit.sha.clone())))
    }

    /// Writes the commits of the lines, each with one parent.
    fn commits(&mut self) {
        for line in &self.lines {
            let known: HashSet<&str> = line.steps.iter().map(|step| &*step.commit.sha).collect();
            for step in &line.steps {
                let commit = MergedCommit {
                    changed: String::new(),
                    parents: step.temporal.git_parent_commits.clone(),
                    ..step.commit.clone()
                };
                let files = HashMap::new();
                let known = |parent: &str| known.contains(parent);
                let first = self.records.len();
                history::write(&line.repository, &commit, known, &files, &mut self.records);
                for record in &mut self.records[first..] {
                    *record = learned(record.clone(), step.learned);
                }
            }
        }
    }

    /// Writes the commits that lead to one commit of each line, itself
    /// included, and those of the line after it.
    fn commits_before(&mut self, ends: &HashMap<String, usize>) {
        for line in &self.lines {
            let Some(end) = ends.get(&line.repository) else {
                continue;
            };
            let mut own: HashMap<&str, &MergedCommit> = HashMap::new();
            for step in &line.steps {
                let all = step.merged.iter().chain([&step.commit]);
                own.extend(all.map(|commit| (&*commit.sha, commit)));
            }
            let mut before = BTreeSet::new();
            let mut next = vec![line.steps[*end].commit.sha.as_str()];
            while let Some(sha) = next.pop() {
                if let Some(commit) = own.get(sha).filter(|_| before.insert(sha)) {
                    next.extend(commit.parents.iter().map(String::as_str));
                }
            }
            for sha in &before {
                let known = |parent: &str| before.contains(parent);
                let files = HashMap::new();
                history::write(&line.repository, own[sha], known, &files, &mut self.records);
            }
            // `--as-of` walks back from the last commit. What a merge brought in
            // after `end` has no part in that.
            for step in &line.steps[*end + 1..] {
                let commit = MergedCommit {
                    parents: step.temporal.git_parent_commits.clone(),
                    ..step.commit.clone()
                };
                let files = HashMap::new();
                let known = |_: &str| true;
                history::write(&line.repository, &commit, known, &files, &mut self.records);
            }
        }
    }

    /// The nodes of a file together, and the place of the line of each.
    fn by_file(&self, mut nodes: Vec<Entry>) -> Outcome<Vec<(usize, Vec<Entry>)>> {
        let path = |node: &Entry| node.stored.text("path").unwrap_or_default().to_owned();
        nodes.sort_by_cached_key(|node| (path(node), node.key().to_owned()));
        nodes.dedup_by_key(|node| node.id());
        let mut files: Vec<(usize, Vec<Entry>)> = Vec::new();
        for node in nodes {
            let owner = self.code.owner_id(&node)?;
            let Some(line) = self.lines.iter().position(|line| line.repository == owner) else {
                continue;
            };
            match files.last_mut() {
                Some((own, group)) if *own == line && path(&group[0]) == path(&node) => {
                    group.push(node);
                }
                _ => files.push((line, vec![node])),
            }
        }
        Ok(files)
    }

    /// The versions of the file that has a symbol.
    fn file_line(&self, symbol: &Entry) -> Outcome<FileLine> {
        Ok(FileLine {
            versions: self.code.file_versions(symbol)?,
            places: HashMap::new(),
        })
    }

    /// A node as it was at a commit.
    fn record(
        &self,
        version: &Entry,
        step: &Step,
        merged: Option<usize>,
        file: &mut FileLine,
    ) -> Outcome<GraphRecord> {
        let record = if version.label == NodeLabel::File {
            self.code.whole_file(version)?
        } else {
            let span = file.span(version.key(), step.until)?;
            self.code.record(version, span)?
        };
        let merged = merged.and_then(|place| step.merged.get(place));
        let temporal = merged.map_or_else(|| step.temporal.clone(), history::temporal);
        // The store cannot know the code of a commit before the commit.
        let at = self.learned_at(version)?.max(step.learned);
        Ok(learned(record.with_temporal(temporal), at))
    }

    /// Says which repository and file hold a symbol, at the commit of the last
    /// record.
    fn hold(&mut self, repository: &str, node: &Entry) -> Outcome<()> {
        let at = match self.records.last() {
            Some(GraphRecord::Node { temporal, .. }) => temporal.clone(),
            _ => None,
        };
        let edge = |label, source: &str, target: &str| {
            let words = format!("{source} holds {target}");
            let edge = GraphRecord::edge(label, source.to_owned(), target.to_owned(), None, words);
            match &at {
                Some(at) => edge.with_temporal(at.clone()),
                None => edge,
            }
        };
        let file = self.code.file_id(node)?;
        let mut links = vec![edge(Said::Contains, repository, &file)];
        if node.label != NodeLabel::File {
            let id = self.code.id(node)?;
            links.push(edge(Said::Defines, &file, &id));
        }
        self.records.extend(links);
        Ok(())
    }

    /// Writes nodes at the commits that `choose` takes from their runs and
    /// the path of their file.
    fn write(
        &mut self,
        nodes: Vec<Entry>,
        mut choose: impl FnMut(&Line, &[Run], &str) -> Vec<Place>,
    ) -> Outcome<()> {
        for (line, group) in self.by_file(nodes)? {
            let mut file = self.file_line(&group[0])?;
            let path = self.code.path_of(&group[0])?;
            for node in group {
                let versions = self.code.versions(node.id())?;
                let line = &self.lines[line];
                let chosen = choose(line, &line.runs(&versions), &path);
                if chosen.is_empty() {
                    continue;
                }
                let mut found = Vec::with_capacity(chosen.len());
                for place in chosen {
                    let (version, step) = (&versions[place.version], &line.steps[place.at]);
                    found.push(self.record(version, step, place.merged, &mut file)?);
                }
                let repository = line.repository.clone();
                self.records.extend(found);
                self.hold(&repository, &node)?;
            }
        }
        Ok(())
    }

    /// Writes one record for each version of each node from one commit of its
    /// line to another, and one for the last commit, because the place of a
    /// symbol is that of its last commit. `within` has the two commits.
    fn versions(
        &mut self,
        nodes: Vec<Entry>,
        within: &HashMap<String, (usize, usize)>,
        held: &mut Held,
    ) -> Outcome<()> {
        for (at, group) in self.by_file(nodes)? {
            let Some((start, end)) = within.get(&self.lines[at].repository).copied() else {
                continue;
            };
            let mut file = self.file_line(&group[0])?;
            for node in group {
                let versions = self.code.versions(node.id())?;
                let line = &self.lines[at];
                let runs = between(&line.runs(&versions), start, end);
                if runs.is_empty() {
                    continue;
                }
                let repository = line.repository.clone();
                let mut found = Vec::with_capacity(runs.len());
                for run in &runs {
                    let step = &line.steps[run.first];
                    found.push(self.record(&versions[run.version], step, None, &mut file)?);
                }
                let runs = runs.iter().map(|run| (run.first, run.last)).collect();
                held.hold(self.code.id(&node)?.to_string(), at, runs);
                self.records.extend(found);
                self.hold(&repository, &node)?;
            }
        }
        Ok(())
    }

    /// Writes the code that claims cite at each commit where it changed or moved,
    /// at the commits of the claims and at the last one. [`Self::versions`] has one
    /// place for each version, and a version can move without a change.
    fn cited(&mut self, cited: &Cited) -> Outcome<()> {
        let mut nodes = Vec::new();
        for id in &cited.ids {
            nodes.extend(self.code.with_id(id)?);
        }
        for path in &cited.paths {
            nodes.extend(self.code.at_path(path)?);
        }
        nodes.retain(|node| matches!(node.label, NodeLabel::Symbol | NodeLabel::File));
        let of_commit = |record: &GraphRecord| match record {
            GraphRecord::Node {
                id,
                temporal: Some(at),
                ..
            } => Some((id.clone(), at.git_commit.clone())),
            _ => None,
        };
        let mut known: HashSet<_> = self.records.iter().filter_map(of_commit).collect();
        for (at, group) in self.by_file(nodes)? {
            let mut file = self.file_line(&group[0])?;
            for node in group {
                let id = self.code.id(&node)?;
                let versions = self.code.versions(node.id())?;
                let line = &self.lines[at];
                let mut places = at_each_commit(&line.runs(&versions));
                let last = places.last().map(|place| place.at);
                // A claim finds its version by time, and the time of a commit can
                // be before that of its parent.
                places.sort_by_key(|place| (line.steps[place.at].commit.committed, place.at));
                let mut before = None;
                let mut found = Vec::new();
                for place in places {
                    let step = &line.steps[place.at];
                    let sha = &step.commit.sha;
                    let span = match node.label {
                        NodeLabel::File => None,
                        _ => file.span(node.key(), step.until)?,
                    };
                    let now = Some((place.version, span));
                    let is_new = before != now;
                    before = now;
                    if (is_new || Some(place.at) == last || cited.commits.contains(sha))
                        && known.insert((id.to_string(), sha.clone()))
                    {
                        found.push(self.record(&versions[place.version], step, None, &mut file)?);
                    }
                }
                self.records.extend(found);
            }
        }
        Ok(())
    }

    /// Writes the symbols and files at two commits and between them.
    fn range(&mut self, base: &str, head: &str, callers: bool, stands: &mut Held) -> Outcome<()> {
        let mut nodes = self.code.every(NodeLabel::Symbol)?;
        nodes.extend(self.code.source_files()?);
        let mut ends = HashMap::new();
        for line in &self.lines {
            if let (Some(base), Some(head)) = (line.find(base), line.find(head))
                && base < head
            {
                ends.insert(line.repository.clone(), (base, head));
            }
        }
        let is_called = |node: &&Entry| callers && node.label == NodeLabel::Symbol;
        let called: Vec<Entry> = nodes.iter().filter(is_called).cloned().collect();
        self.versions(nodes, &ends, stands)?;
        for symbol in called {
            let owner = self.code.owner_id(&symbol)?;
            let line = self.lines.iter().find(|line| line.repository == owner);
            if let (Some(line), Some((base, head))) = (line, ends.get(&owner)) {
                let versions = self.code.versions(symbol.id())?;
                let runs = line.runs(&versions);
                let at = |place: usize| {
                    let run = runs.iter().find(|r| r.first <= place && place <= r.last);
                    run.map(|run| run.version)
                };
                if at(*base).is_some() && at(*base) != at(*head) {
                    let step = &line.steps[*base];
                    let edges = self.callers(&symbol, step)?;
                    self.records.extend(edges);
                }
            }
        }
        Ok(())
    }

    /// Writes what each commit after `base` up to `head` changed: the symbols
    /// and files of its files, at it and at the commit before it. A commit
    /// changed what its merge brought in too, because only it has the code.
    fn steps(&mut self, base: &str, head: &str) -> Outcome<()> {
        let mut nodes = self.code.every(NodeLabel::Symbol)?;
        nodes.extend(self.code.source_files()?);
        let mut changed: HashMap<(String, String), BTreeSet<usize>> = HashMap::new();
        for line in &self.lines {
            let (Some(base), Some(head)) = (line.find(base), line.find(head)) else {
                continue;
            };
            for at in (base + 1)..=head {
                let step = &line.steps[at];
                for commit in step.merged.iter().chain([&step.commit]) {
                    for (_, path) in commit.changes() {
                        let key = (line.repository.clone(), path.to_owned());
                        changed.entry(key).or_default().insert(at);
                    }
                }
            }
        }
        let places = |line: &Line, path: &str| {
            let key = (line.repository.clone(), path.to_owned());
            changed.get(&key).cloned().unwrap_or_default()
        };
        self.write(nodes, |line, runs, path| {
            let own = places(line, path);
            let before = own.iter().map(|at| at - 1);
            let wanted: BTreeSet<usize> = own.iter().copied().chain(before).collect();
            let mut places = at_each_commit(runs);
            // An answer shows the last version of what a commit changed.
            let last = places.last().filter(|_| !wanted.is_empty()).copied();
            places.retain(|place| wanted.contains(&place.at));
            let is_new = |last: &Place| places.last().is_some_and(|place| place.at != last.at);
            let last = last.filter(is_new);
            places.extend(last);
            places
        })?;
        let mut links = Vec::new();
        for line in &self.lines {
            let by_sha: HashMap<&str, usize> =
                line.steps.iter().map(|s| &*s.commit.sha).zip(0..).collect();
            for record in &self.records {
                let GraphRecord::Node {
                    id,
                    kind: NodeKind::Symbol | NodeKind::File,
                    repo_relative_path: Some(path),
                    temporal: Some(temporal),
                    ..
                } = record
                else {
                    continue;
                };
                let at = by_sha.get(&*temporal.git_commit);
                if at.is_some_and(|at| places(line, path).contains(at)) {
                    links.push(history::changed_in(&line.repository, id, temporal));
                }
            }
        }
        self.records.extend(links);
        Ok(())
    }

    /// The calls of a symbol at a commit, guessed ones too, as a scan has them.
    fn callers(&self, symbol: &Entry, step: &Step) -> Outcome<Vec<GraphRecord>> {
        let to = |id: EntryId, label: EdgeLabel| self.code.sources_at(id, label, step.until);
        let mut callers: BTreeSet<EntryId> =
            to(symbol.id(), EdgeLabel::Calls)?.into_iter().collect();
        for set in to(symbol.id(), EdgeLabel::Candidate)? {
            if self.code.is_guess(set)? {
                callers.extend(to(set, EdgeLabel::MayCall)?);
            }
        }
        let target = self.code.id(symbol)?;
        let mut edges = Vec::new();
        for caller in callers {
            if let Some(source) = self.code.id_of(caller)? {
                let words = format!("{source} calls {target}");
                let (source, target): (Rc<str>, Rc<str>) = (source, Rc::clone(&target));
                edges.push(
                    GraphRecord::edge(
                        Said::Calls,
                        source.to_string(),
                        target.to_string(),
                        None,
                        words,
                    )
                    .with_temporal(step.temporal.clone()),
                );
            }
        }
        Ok(edges)
    }
}
