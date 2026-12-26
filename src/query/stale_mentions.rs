//! `eg query stale-mentions`: the documentation and comments that still name
//! code the repository no longer has.
//!
//! A compiler finds a call to a deleted function; nothing finds the sentence
//! that sends a reader to it. This lane joins two things that had not met: the
//! code spans of the working tree's prose ([`crate::prose_mentions`]) and the
//! deletions the graph has on record ([`deleted_symbols_matching`]).
//!
//! The deletion record is what keeps it honest. A name that resolves to
//! nothing may be an example, a dependency's or a typo, and guessing among
//! those is noise. A row therefore needs all of:
//!
//! - the graph recorded a symbol of that name (or a file at that path) once;
//! - the current code has none that the name could mean;
//! - for an unqualified name, the word occurs nowhere in the code outside
//!   comments, so it is not a field, a variant, a string or another item.
//!
//! What fails only the last tests is counted, never listed.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::deleted_symbols::{SymbolDeletion, deleted_symbols_matching};
use super::{CommitOrder, RepositoryIndex, head_current_versions, path_is_under_prefix};
use crate::ir::{GraphRecord, NodeKind, SourceSpan};
use crate::prose_mentions::{CodeHandle, MentionSource, ProseCorpus, ProseMention};

/// Default `--limit` for `eg query stale-mentions`.
pub const STALE_MENTIONS_DEFAULT_LIMIT: usize = 200;

/// Maximum accepted `--limit` for `eg query stale-mentions`.
pub const STALE_MENTIONS_MAX_LIMIT: usize = 5000;

/// Most current records listed as leads on one row.
pub const STALE_MENTIONS_MAX_LEADS: usize = 3;

/// The lane's standing disclaimer, carried on every answer.
pub const STALE_MENTIONS_DISCLAIMER: &str = "Leads, not proof: a row says prose names code that \
     the graph recorded and the current code no longer has. Text about the past (a changelog, a \
     decision record, \"this replaced `x`\") names deleted code on purpose; leave it out with \
     --exclude. No row does not prove the prose current: only backticked names are read, and \
     only deletions the graph has on record count.";

const ORDER: &str = "verdict (gone, name_reused), source (code_comment, markdown), \
     repo_relative_path asc, line asc, written asc";

/// What became of the name a row cites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleVerdict {
    /// The file is absent, or the name occurs nowhere in the code.
    Gone,
    /// The qualified name is absent, while its last part still occurs in the
    /// code: the item moved, or something else has the name.
    NameReused,
}

impl StaleVerdict {
    /// The stable snake-case label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gone => "gone",
            Self::NameReused => "name_reused",
        }
    }
}

/// Options of [`stale_mentions`].
pub struct StaleMentionsOptions<'a> {
    /// The repository the working tree belongs to. `None` when the store holds
    /// one repository.
    pub repo: Option<&'a str>,
    /// Keep only prose under this path prefix.
    pub under: Option<&'a str>,
    /// Leave out prose under these path prefixes.
    pub exclude: &'a [String],
    /// Whether the corpus is anchored at a stamped `HEAD`, so commits as well
    /// as refreshes can have deleted code.
    pub committed: bool,
    /// Most rows returned.
    pub limit: usize,
}

/// The deleted code a mention names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeletedTarget {
    /// The deleted record.
    pub record_id: String,
    /// `symbol` or `file`.
    pub kind: &'static str,
    /// The symbol's name; the path for a file.
    pub name: String,
    /// The file it was in.
    pub repo_relative_path: Option<String>,
    /// Its lines in the last recorded version.
    pub span: Option<SourceSpan>,
    /// The commit of the last recorded version, over a history store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_recorded_commit: Option<String>,
    /// How the symbol left the code. Absent for a file, whose removing commit
    /// is not on record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletion: Option<SymbolDeletion>,
}

/// Current code with the same last name part, or the same file name: where the
/// text may want to point now.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CurrentLead {
    /// The current record.
    pub record_id: String,
    /// The symbol's name; the path for a file.
    pub name: String,
    /// The file it is in.
    pub repo_relative_path: Option<String>,
    /// Its lines.
    pub span: Option<SourceSpan>,
}

/// One mention of deleted code.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StaleMentionRow {
    /// Position in the whole answer, from 1.
    pub rank: usize,
    /// What became of the name.
    pub verdict: StaleVerdict,
    /// The kind of text the mention stands in.
    pub source: MentionSource,
    /// The file to fix.
    pub repo_relative_path: String,
    /// The line to fix.
    pub line: usize,
    /// The name as written, without call arguments, `crate::` or `self::`.
    pub written: String,
    /// The deleted code. The latest deletion when several match.
    pub deleted: DeletedTarget,
    /// Deleted records the name matches.
    pub deleted_match_count: usize,
    /// Current code the text may mean, at most [`STALE_MENTIONS_MAX_LEADS`].
    pub current_leads: Vec<CurrentLead>,
    /// Current records with that name part.
    pub current_lead_count: usize,
}

/// The answer of [`stale_mentions`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StaleMentionsReport {
    /// The rows, at most `limit`.
    pub rows: Vec<StaleMentionRow>,
    /// Rows before the limit.
    pub total_row_count: usize,
    /// Whether the limit cut rows.
    pub truncated: bool,
    /// Rows with the verdict `gone`.
    pub gone_count: usize,
    /// Rows with the verdict `name_reused`.
    pub name_reused_count: usize,
    /// Mentions of a deleted symbol's unqualified name that the code outside
    /// comments still uses for something.
    pub still_used_name_count: usize,
    /// Mentions of a deleted symbol's name that are also a plain word
    /// (`config`), which prose may use in its own sense.
    pub plain_word_count: usize,
    /// Code names read in scope.
    pub mention_count: usize,
    /// Markdown files read, whatever the scope.
    pub markdown_file_count: usize,
    /// Source files read, whatever the scope.
    pub source_file_count: usize,
    /// Files that could not be read or parsed.
    pub unread_file_count: usize,
    /// How the rows are ordered.
    pub order: &'static str,
    /// What the rows do not prove.
    pub disclaimer: &'static str,
}

/// Why there is no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StaleMentionsError {
    /// The store holds several repositories and none was named.
    #[error("the store holds {count} repositories; name the working tree's with --repo")]
    RepositoryRequired {
        /// Repositories in the store.
        count: usize,
    },
    /// The store cannot say that anything was deleted.
    #[error(
        "the store has no deleted code on record: a plain scan knows only the current code. \
         Use a graph from `eg scan-history`, or a store kept up with `eg refresh`"
    )]
    NoDeletionsOnRecord,
    /// `--under` and `--exclude` leave no file.
    #[error("no Markdown or source file of the working tree is in scope")]
    ScopeNotFound,
}

impl StaleMentionsError {
    /// The stable code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::RepositoryRequired { .. } => "repository_required",
            Self::NoDeletionsOnRecord => "no_deletions_on_record",
            Self::ScopeNotFound => "scope_not_found",
        }
    }

    /// The process exit code.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::RepositoryRequired { .. } => 1,
            Self::NoDeletionsOnRecord | Self::ScopeNotFound => 2,
        }
    }
}

/// The parts of a stored symbol name, without generics and `impl` headers:
/// `api::impl<T> Gate<T>::open` gives `api`, `Gate`, `open`. Empty for an
/// `impl` block itself, which no text can name.
fn name_segments(name: &str) -> Vec<String> {
    let mut depth = 0usize;
    let plain: String = name
        .chars()
        .filter(|c| match c {
            '<' => {
                depth += 1;
                false
            }
            '>' if depth > 0 => {
                depth -= 1;
                false
            }
            _ => depth == 0,
        })
        .collect();
    let parts = || plain.split("::").flat_map(|part| part.split('.'));
    if parts()
        .last()
        .is_some_and(|last| last.trim().contains(char::is_whitespace))
    {
        return Vec::new();
    }
    parts()
        .filter_map(|part| part.split_whitespace().last())
        .map(str::to_owned)
        .collect()
}

/// Names by their last part.
#[derive(Default)]
struct NameIndex<'r>(HashMap<String, Vec<(Vec<String>, &'r GraphRecord)>>);

impl<'r> NameIndex<'r> {
    fn insert(&mut self, name: &str, record: &'r GraphRecord) {
        let segments = name_segments(name);
        if let Some(last) = segments.last() {
            self.0
                .entry(last.clone())
                .or_default()
                .push((segments, record));
        }
    }

    fn sharing_last<'s>(
        &'s self,
        written: &[String],
    ) -> impl Iterator<Item = &'s (Vec<String>, &'r GraphRecord)> {
        written
            .last()
            .and_then(|last| self.0.get(last))
            .into_iter()
            .flatten()
    }
}

/// Whether `written` can mean the item `full`: its parts in order, ending at
/// the same last part. Gaps are allowed, because a re-export
/// (`query::Row` for `query::rows::Row`) skips modules.
fn may_mean(written: &[String], full: &[String]) -> bool {
    let mut parts = full.iter();
    written.last() == full.last() && written.iter().all(|w| parts.any(|part| part == w))
}

/// The answer over `records`, the whole store in write order, and `prose`, the
/// working tree.
///
/// `retired_nodes` holds the last version of retired nodes a store read drops
/// (empty for a graph file, which keeps them); `owner_of` gives the repository
/// of a record, retired ones included.
///
/// # Errors
///
/// See [`StaleMentionsError`].
pub fn stale_mentions<'r>(
    records: &'r [GraphRecord],
    retired_nodes: &'r [GraphRecord],
    index: &RepositoryIndex,
    owner_of: impl Fn(&str) -> Option<&'r str>,
    prose: &ProseCorpus,
    options: &StaleMentionsOptions<'_>,
) -> Result<StaleMentionsReport, StaleMentionsError> {
    let repositories = index.repository_ids().len();
    if options.repo.is_none() && repositories > 1 {
        return Err(StaleMentionsError::RepositoryRequired {
            count: repositories,
        });
    }
    let in_repo = |id: &str| options.repo.is_none_or(|repo| owner_of(id) == Some(repo));
    let code = RecordedCode::read(records, retired_nodes, index, in_repo);
    if !code.has_deletions_on_record {
        return Err(StaleMentionsError::NoDeletionsOnRecord);
    }

    let in_scope = |path: &str| {
        options.under.is_none_or(|p| path_is_under_prefix(path, p))
            && !options
                .exclude
                .iter()
                .any(|p| path_is_under_prefix(path, p))
    };
    let mut read = prose.markdown_paths.iter().chain(&prose.source_paths);
    if !read.any(|path| in_scope(path)) {
        return Err(StaleMentionsError::ScopeNotFound);
    }

    let mut report = StaleMentionsReport {
        rows: Vec::new(),
        total_row_count: 0,
        truncated: false,
        gone_count: 0,
        name_reused_count: 0,
        still_used_name_count: 0,
        plain_word_count: 0,
        mention_count: 0,
        markdown_file_count: prose.markdown_paths.len(),
        source_file_count: prose.source_paths.len(),
        unread_file_count: prose.unread_paths.len(),
        order: ORDER,
        disclaimer: STALE_MENTIONS_DISCLAIMER,
    };
    // First pass: which mentions name recorded, now absent code. The deletion
    // record of each is looked up once for all of them, because it reads the
    // whole history.
    let mut stale_symbols: Vec<(&ProseMention, &[String])> = Vec::new();
    for mention in &prose.mentions {
        if !in_scope(&mention.repo_relative_path) {
            continue;
        }
        report.mention_count += 1;
        match &mention.handle {
            CodeHandle::File(path) => report
                .rows
                .extend(code.stale_file_row(mention, path, prose)),
            CodeHandle::Symbol { segments, called } => {
                let segments = code.in_crate(segments);
                if !code.names_only_gone_symbols(segments) {
                    continue;
                }
                if let [name] = segments {
                    if prose.code_words.contains(name) {
                        report.still_used_name_count += 1;
                        continue;
                    }
                    if !called && !name.chars().any(|c| !c.is_lowercase()) {
                        report.plain_word_count += 1;
                        continue;
                    }
                }
                stale_symbols.push((mention, segments));
            }
        }
    }

    let wanted: HashSet<&str> = stale_symbols
        .iter()
        .flat_map(|(_, written)| code.gone_matches(written))
        .filter_map(symbol_name)
        .collect();
    let deletions: BTreeMap<&str, SymbolDeletion> = if wanted.is_empty() {
        BTreeMap::new()
    } else {
        deleted_symbols_matching(
            records,
            retired_nodes,
            |name| wanted.contains(name),
            index,
            options.committed,
        )
        .into_iter()
        .map(|deleted| (deleted.record.id(), deleted.deletion))
        .collect()
    };
    for (mention, written) in stale_symbols {
        report
            .rows
            .extend(code.stale_symbol_row(mention, written, prose, &deletions));
    }

    report.rows.sort_by(|a, b| {
        (
            a.verdict,
            a.source,
            &a.repo_relative_path,
            a.line,
            &a.written,
        )
            .cmp(&(
                b.verdict,
                b.source,
                &b.repo_relative_path,
                b.line,
                &b.written,
            ))
    });
    for (position, row) in report.rows.iter_mut().enumerate() {
        row.rank = position + 1;
    }
    report.total_row_count = report.rows.len();
    report.gone_count = report
        .rows
        .iter()
        .filter(|row| row.verdict == StaleVerdict::Gone)
        .count();
    report.name_reused_count = report.total_row_count - report.gone_count;
    report.truncated = report.total_row_count > options.limit;
    report.rows.truncate(options.limit);
    Ok(report)
}

fn symbol_name(record: &GraphRecord) -> Option<&str> {
    match record {
        GraphRecord::Node { name, .. } => name.as_deref(),
        _ => None,
    }
}

/// Orders two recorded versions, the later one greater. Commit times have whole
/// seconds, so at equal times the commit with the longer ancestry is the later
/// one. What is still equal is ordered by its content, never by its position.
fn compare_versions(order: &CommitOrder<'_>, a: &GraphRecord, b: &GraphRecord) -> Ordering {
    let key = |record| {
        let (at, commit) = version(record);
        (at, commit.map_or(0, |commit| order.rank(commit)), commit)
    };
    key(a)
        .cmp(&key(b))
        .then_with(|| b.id().cmp(a.id()))
        .then_with(|| {
            serde_json::to_string(a)
                .ok()
                .cmp(&serde_json::to_string(b).ok())
        })
}

/// The valid time and commit of a node's version.
fn version(record: &GraphRecord) -> (Option<chrono::DateTime<chrono::FixedOffset>>, Option<&str>) {
    let GraphRecord::Node {
        temporal,
        valid_time,
        ..
    } = record
    else {
        return (None, None);
    };
    let at = temporal
        .as_ref()
        .map(|t| t.valid_time.as_str())
        .or(valid_time.as_deref())
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
    (at, temporal.as_ref().map(|t| t.git_commit.as_str()))
}

fn path_and_span(record: &GraphRecord) -> (Option<String>, Option<SourceSpan>) {
    match record {
        GraphRecord::Node {
            repo_relative_path,
            span,
            ..
        } => (repo_relative_path.clone(), *span),
        _ => (None, None),
    }
}

/// The code of one repository, split into what is current and what is gone.
struct RecordedCode<'r> {
    order: CommitOrder<'r>,
    /// Whether the store replayed commits or retired code: without either, an
    /// empty answer would only say that nothing was looked at.
    has_deletions_on_record: bool,
    /// The repository's own crate names, which prose writes in front of a
    /// path and stored names leave out.
    crate_names: BTreeSet<String>,
    current_symbols: NameIndex<'r>,
    gone_symbols: NameIndex<'r>,
    /// Current file nodes by path.
    current_files: BTreeMap<&'r str, &'r GraphRecord>,
    /// The last recorded version of each file node with no current one.
    gone_files: BTreeMap<&'r str, &'r GraphRecord>,
}

impl<'r> RecordedCode<'r> {
    fn read(
        records: &'r [GraphRecord],
        retired_nodes: &'r [GraphRecord],
        index: &RepositoryIndex,
        in_repo: impl Fn(&str) -> bool,
    ) -> Self {
        let evicted = crate::repo_evict::active_eviction_tombstoned_ids(records);
        let retired = super::as_of::worktree_retired_code_ids(records);
        let mut current: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
        for record in head_current_versions(records, index) {
            let id = record.id();
            if named_code(record).is_some() && !retired.contains(id) && !evicted.contains(id) {
                current.insert(id, record);
            }
        }
        let order = CommitOrder::build(records);
        // The last recorded version of each other ID.
        let mut gone: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
        for record in records.iter().chain(retired_nodes) {
            let id = record.id();
            if named_code(record).is_none() || current.contains_key(id) || evicted.contains(id) {
                continue;
            }
            let slot = gone.entry(id).or_insert(record);
            if compare_versions(&order, record, slot).is_gt() {
                *slot = record;
            }
        }

        let mut code = Self {
            order,
            has_deletions_on_record: false,
            crate_names: BTreeSet::new(),
            current_symbols: NameIndex::default(),
            gone_symbols: NameIndex::default(),
            current_files: BTreeMap::new(),
            gone_files: BTreeMap::new(),
        };
        for (is_current, versions) in [(true, current), (false, gone)] {
            for (id, record) in versions {
                let Some((kind, name)) = named_code(record) else {
                    continue;
                };
                if !in_repo(id) {
                    continue;
                }
                // A replayed commit counts as well: that history deletes
                // nothing is then a fact.
                code.has_deletions_on_record |= !is_current || version(record).1.is_some();
                if let Some((package, _)) = record.owning_package() {
                    code.crate_names.insert(package.replace('-', "_"));
                }
                match (kind, is_current) {
                    (NodeKind::File, true) => {
                        code.current_files.insert(name, record);
                    }
                    (NodeKind::File, false) => {
                        code.gone_files.insert(name, record);
                    }
                    // A module is current code a name can mean, but its
                    // removal shows as the removal of its file.
                    (_, true) => code.current_symbols.insert(name, record),
                    (NodeKind::Symbol, false) => code.gone_symbols.insert(name, record),
                    (_, false) => {}
                }
            }
        }
        code
    }

    /// `written` without the name of one of the repository's own crates.
    fn in_crate<'s>(&self, written: &'s [String]) -> &'s [String] {
        match written {
            [first, rest @ ..] if !rest.is_empty() && self.crate_names.contains(first) => rest,
            _ => written,
        }
    }

    /// The gone symbols `written` is the end of.
    fn gone_matches<'s>(&'s self, written: &'s [String]) -> impl Iterator<Item = &'r GraphRecord> {
        self.gone_symbols
            .sharing_last(written)
            .filter(|(full, _)| full.ends_with(written))
            .map(|(_, record)| *record)
    }

    fn names_only_gone_symbols(&self, written: &[String]) -> bool {
        self.gone_matches(written).next().is_some()
            && !self
                .current_symbols
                .sharing_last(written)
                .any(|(full, _)| may_mean(written, full))
    }

    fn stale_file_row(
        &self,
        mention: &ProseMention,
        written: &str,
        prose: &ProseCorpus,
    ) -> Option<StaleMentionRow> {
        // A nested crate's README writes paths from its own directory.
        let beside = mention
            .repo_relative_path
            .rsplit_once('/')
            .map(|(dir, _)| format!("{dir}/{written}"));
        let readings = [Some(written), beside.as_deref()];
        let mut readings = readings.into_iter().flatten();
        if readings
            .clone()
            .any(|path| prose.source_paths.contains(path))
        {
            return None;
        }
        let (path, record) = readings.find_map(|path| self.gone_files.get_key_value(path))?;
        let file_name = |path: &str| path.rsplit('/').next().map(str::to_owned);
        let same_name = self
            .current_files
            .iter()
            .filter(|(current, _)| file_name(current) == file_name(path))
            .map(|(_, record)| *record);
        Some(row(
            mention,
            StaleVerdict::Gone,
            target(record, None),
            1,
            same_name.collect(),
        ))
    }

    fn stale_symbol_row(
        &self,
        mention: &ProseMention,
        written: &[String],
        prose: &ProseCorpus,
        deletions: &BTreeMap<&str, SymbolDeletion>,
    ) -> Option<StaleMentionRow> {
        let mut matches: Vec<&GraphRecord> = self
            .gone_matches(written)
            .filter(|record| deletions.contains_key(record.id()))
            .collect();
        matches.sort_by(|a, b| compare_versions(&self.order, b, a));
        let latest = *matches.first()?;
        let still_used = written
            .last()
            .is_some_and(|last| prose.code_words.contains(last));
        let mut leads: Vec<&GraphRecord> = self
            .current_symbols
            .sharing_last(written)
            .map(|(_, record)| *record)
            .collect();
        leads.sort_by_key(|record| (symbol_name(record), record.id()));
        Some(row(
            mention,
            if still_used {
                StaleVerdict::NameReused
            } else {
                StaleVerdict::Gone
            },
            target(latest, deletions.get(latest.id()).cloned()),
            matches.len(),
            leads,
        ))
    }
}

/// The kind and handle of a node that prose can name: a file's path, or the
/// name of a symbol or module.
fn named_code(record: &GraphRecord) -> Option<(NodeKind, &str)> {
    let GraphRecord::Node {
        kind,
        name,
        repo_relative_path,
        ..
    } = record
    else {
        return None;
    };
    match kind {
        NodeKind::File => repo_relative_path.as_deref().map(|path| (*kind, path)),
        NodeKind::Symbol | NodeKind::Module => name.as_deref().map(|name| (*kind, name)),
        _ => None,
    }
}

fn target(record: &GraphRecord, deletion: Option<SymbolDeletion>) -> DeletedTarget {
    let (repo_relative_path, span) = path_and_span(record);
    let (kind, name) = match named_code(record) {
        Some((NodeKind::File, path)) => ("file", path),
        Some((_, name)) => ("symbol", name),
        None => ("symbol", ""),
    };
    DeletedTarget {
        record_id: record.id().to_owned(),
        kind,
        name: name.to_owned(),
        repo_relative_path,
        span,
        last_recorded_commit: version(record).1.map(str::to_owned),
        deletion,
    }
}

fn row(
    mention: &ProseMention,
    verdict: StaleVerdict,
    deleted: DeletedTarget,
    deleted_match_count: usize,
    leads: Vec<&GraphRecord>,
) -> StaleMentionRow {
    StaleMentionRow {
        rank: 0,
        verdict,
        source: mention.source,
        repo_relative_path: mention.repo_relative_path.clone(),
        line: mention.line,
        written: mention.handle.display(),
        deleted,
        deleted_match_count,
        current_lead_count: leads.len(),
        current_leads: leads
            .into_iter()
            .take(STALE_MENTIONS_MAX_LEADS)
            .map(|record| {
                let (repo_relative_path, span) = path_and_span(record);
                CurrentLead {
                    record_id: record.id().to_owned(),
                    name: named_code(record).map_or("", |(_, name)| name).to_owned(),
                    repo_relative_path,
                    span,
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(name: &str) -> Vec<String> {
        name.split("::").map(str::to_owned).collect()
    }

    #[test]
    fn a_stored_name_loses_generics_and_impl_headers() {
        for (stored, expected) in [
            ("fs::walk", "fs::walk"),
            ("api::impl<T> Gate<T>::open", "api::Gate::open"),
            (
                "a::impl Iterator<Item = b::C> for Walk<'a>::next",
                "a::Walk::next",
            ),
            ("pkg.module.Class.method", "pkg::module::Class::method"),
            ("walk", "walk"),
        ] {
            assert_eq!(name_segments(stored), parts(expected), "{stored}");
        }
        for block in ["uri::impl Error for Uri", "impl<T> Gate<T>"] {
            assert_eq!(name_segments(block), Vec::<String>::new(), "{block}");
        }
    }

    #[test]
    fn a_name_can_mean_an_item_whose_modules_it_skips_but_not_reorders() {
        let full = parts("query::rows::Row::open");
        for (written, expected) in [
            ("open", true),
            ("Row::open", true),
            ("query::Row::open", true),
            ("query::rows::Row::open", true),
            ("Row::query::open", false),
            ("other::open", false),
            ("query::rows::Row", false),
        ] {
            assert_eq!(may_mean(&parts(written), &full), expected, "{written}");
        }
    }
}
