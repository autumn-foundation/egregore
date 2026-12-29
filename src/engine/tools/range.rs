//! `blast_radius` of a range of commits: what differs between two commits, and
//! what that touches.
//!
//! The commits of the store are the first parents of the default branch, so a
//! range is a chain. The nodes of the commits list the files that changed, and
//! only those files and their symbols are read, at both ends.

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::store::read::{Entry, EntryId, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, Store, ValidTime, Value as Stored};
use crate::query::{BLAST_RADIUS_DEFAULT_DEPTH, BLAST_RADIUS_MAX_DEPTH, CorpusMode};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::handle::{self, Found, Target, is_module};
use crate::engine::tools::radius::Radius;
use crate::engine::tools::view::{View, id_of, repo_name};
use crate::engine::tools::{questions, row};

/// A question about the radius of the changes in a range of commits.
#[derive(Debug, Clone, Copy)]
pub struct RangeQuestion<'a> {
    /// `BASE..HEAD`: the SHA of each commit, or the start of it.
    pub range: &'a str,
    /// How many links to follow. The answer clamps it to 1..=5.
    pub depth: Option<usize>,
    /// The repository, when the commits could be in several.
    pub repo: Option<&'a str>,
}

/// The two ends of a range and what lies between.
struct Range {
    base: Entry,
    head: Entry,
    /// The commits after `base`, `head` too.
    commits: Vec<Entry>,
}

/// What differs between the ends, of files or of symbols.
#[derive(Default)]
struct Changes {
    added: Vec<Entry>,
    modified: Vec<Entry>,
    removed: Vec<Entry>,
}

/// Answers `blast_radius` for a range.
///
/// # Errors
///
/// When the store cannot be read.
pub fn range_radius(store: &Store, question: &RangeQuestion<'_>) -> Result<Value, ToolError> {
    let view = View::new(store)?;
    let scope = match handle::scope(&view, question.repo) {
        Ok(scope) => scope,
        Err(answer) => return Ok(answer),
    };
    let range = match range(&view, question.range.trim(), scope)? {
        Ok(range) => range,
        Err(answer) => return Ok(answer),
    };
    let (files, symbols) = differences(&view, &range)?;
    // The code of today, not of the end of the range: a caller of today is what
    // breaks. A node keeps its links, so an anchor is read as it is now.
    let chosen = if symbols.is_empty() {
        [&files.added, &files.modified].map(Vec::as_slice).concat()
    } else {
        [&symbols.added, &symbols.modified, &symbols.removed]
            .map(Vec::as_slice)
            .concat()
    };
    let mut anchors = Vec::new();
    for entry in chosen {
        let now = view.entry(entry.id())?;
        if now.live {
            anchors.push((*now).clone());
        }
    }
    let target = Target {
        kind: "range",
        anchors,
    };
    let depth = question
        .depth
        .unwrap_or(BLAST_RADIUS_DEFAULT_DEPTH)
        .clamp(1, BLAST_RADIUS_MAX_DEPTH);
    let mut answer = Radius::new(&view, &target)?.answer(depth)?;
    let sha = |commit: &Entry| commit.stored.text("sha").map(row::clean);
    let ids = |entries: &[Entry]| entries.iter().map(id_of).collect::<Vec<_>>();
    answer["query"] = json!({ "range": { "base": sha(&range.base), "head": sha(&range.head) } });
    answer["target_type"] = json!(target.kind);
    answer["range"] = json!({
        "commit_count": range.commits.len(),
        "added_symbols": ids(&symbols.added),
        "modified_symbols": ids(&symbols.modified),
        "removed_symbols": ids(&symbols.removed),
        "added_files": ids(&files.added),
        "modified_files": ids(&files.modified),
        "removed_files": ids(&files.removed),
    });
    answer["corpus_mode"] = json!(CorpusMode::HeadAnchored.as_str());
    Ok(answer)
}

/// The range that `text` names, or the answer that says what is wrong with it.
fn range(view: &View<'_>, text: &str, scope: Option<&Entry>) -> Result<Found<Range>, ToolError> {
    let valid = |side: &str| !side.is_empty() && !side.contains(char::is_whitespace);
    let sides = text
        .split_once("..")
        .filter(|(base, head)| valid(base) && valid(head) && !head.starts_with('.'));
    let Some((base, head)) = sides else {
        let message = "a range is BASE..HEAD, with a commit SHA or a prefix of one on each side";
        let about = json!({ "range": row::cut(text, 200) });
        return Ok(Err(row::error("malformed_range", Some(message), about)));
    };
    let mut bases = commits(view, base, scope)?;
    let mut heads = commits(view, head, scope)?;
    // A commit that two repositories share belongs to the one of the other end.
    let repos = |ends: &[Entry]| -> BTreeSet<String> {
        ends.iter().filter_map(repo_of).map(str::to_owned).collect()
    };
    let (of_base, of_head) = (repos(&bases), repos(&heads));
    if !bases.is_empty() && !heads.is_empty() {
        bases.retain(|commit| repo_of(commit).is_some_and(|repo| of_head.contains(repo)));
        heads.retain(|commit| repo_of(commit).is_some_and(|repo| of_base.contains(repo)));
        if bases.is_empty() || of_base.intersection(&of_head).count() > 1 {
            let every: Vec<_> = of_base.union(&of_head).collect();
            let candidates = view
                .repos()
                .iter()
                .filter(|repo| every.iter().any(|key| *key == repo.key()))
                .map(|repo| {
                    json!({
                        "repository_id": id_of(repo),
                        "repository_name": row::clean(repo_name(repo)),
                    })
                });
            let about = json!({ "candidate_repositories": candidates.collect::<Vec<_>>() });
            let message = "the commits are not in one repository; pass `repo`";
            return Ok(Err(row::error("repo_scope_required", Some(message), about)));
        }
    }
    let (base_commit, head_commit) = match (one(base, bases), one(head, heads)) {
        (Ok(base), Ok(head)) => (base, head),
        (Err(answer), _) | (_, Err(answer)) => return Ok(Err(answer)),
    };
    if base_commit.id() == head_commit.id() {
        let about = json!({ "commit": base_commit.stored.text("sha") });
        let message = "both ends of the range are the same commit";
        return Ok(Err(row::error("identical_endpoints", Some(message), about)));
    }
    if let Some(commits) = between(view, &base_commit, &head_commit)? {
        return Ok(Ok(Range {
            base: base_commit,
            head: head_commit,
            commits,
        }));
    }
    let about = json!({ "base": row::cut(base, 64), "head": row::cut(head, 64) });
    let (code, message) = if between(view, &head_commit, &base_commit)?.is_some() {
        ("reversed_range", "the base comes after the head")
    } else {
        (
            "no_path",
            "the store has no chain of commits between the two",
        )
    };
    Ok(Err(row::error(code, Some(message), about)))
}

fn repo_of(commit: &Entry) -> Option<&str> {
    commit.stored.text("repo")
}

/// The commits whose SHA starts with `prefix`, of one repository or of each.
fn commits(view: &View<'_>, prefix: &str, scope: Option<&Entry>) -> Result<Vec<Entry>, ToolError> {
    let prefix = prefix.to_ascii_lowercase();
    if !prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(Vec::new());
    }
    // No SHA has a `g`, so this is the end of the range.
    let with = [
        ("from", Stored::from(prefix.as_str())),
        ("to", Stored::from(format!("{prefix}g"))),
    ];
    let mut of_repos: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    let question = questions::EVERY_COMMIT_FROM.text;
    view.store.visit(question, &with, |commit| {
        let Some(repo) = repo_of(&commit).filter(|_| commit.live) else {
            return;
        };
        if scope.is_none_or(|scope| repo == scope.key()) {
            let of_repo = of_repos.entry(repo.to_owned()).or_default();
            // A few are enough to know that a prefix is too short.
            if of_repo.len() < 50 {
                of_repo.push(commit);
            }
        }
    })?;
    let mut found: Vec<Entry> = of_repos.into_values().flatten().collect();
    found.sort_by(|a, b| (a.stored.text("sha"), a.key()).cmp(&(b.stored.text("sha"), b.key())));
    Ok(found)
}

fn one(prefix: &str, found: Vec<Entry>) -> Found<Entry> {
    let prefix = row::cut(prefix, 64);
    let about = |matches: Vec<&str>| json!({ "commit_prefix": prefix, "matches": matches });
    let shas = found.iter().filter_map(|commit| commit.stored.text("sha"));
    if found.len() > 1 {
        let message = "the prefix matches several commits";
        let about = about(shas.collect());
        return Err(row::error("ambiguous_commit_prefix", Some(message), about));
    }
    found.into_iter().next().ok_or_else(|| {
        let message = "the store has no such commit";
        row::error("missing_commit", Some(message), about(Vec::new()))
    })
}

/// The commits after `base` up to `head`, or `None` when no chain joins them.
fn between(view: &View<'_>, base: &Entry, head: &Entry) -> Result<Option<Vec<Entry>>, ToolError> {
    let time = |commit: &Entry| commit.stored.integer("time").unwrap_or_default();
    let mut found = Vec::new();
    let mut now = head.clone();
    // The times of a chain go forward, so nothing before the base leads to it.
    while time(&now) > time(base) {
        let parent = view.store.arrows(now.id(), Way::In, EdgeLabel::ParentOf)?;
        found.push(now);
        let Some(parent) = parent.first() else {
            return Ok(None);
        };
        now = (*view.entry(parent.other)?).clone();
    }
    Ok((now.id() == base.id()).then_some(found))
}

/// The files and the symbols that differ between the ends. What only came and
/// went in between does not count.
fn differences(view: &View<'_>, range: &Range) -> Result<(Changes, Changes), ToolError> {
    let time =
        |commit: &Entry| ValidTime::from_micros(commit.stored.integer("time").unwrap_or_default());
    let (base, head) = (time(&range.base), time(&range.head));
    let repo = view
        .repos()
        .iter()
        .find(|repo| Some(repo.key()) == repo_of(&range.head));
    let Some(repo) = repo else {
        return Ok(<_>::default());
    };
    let mut paths = BTreeSet::new();
    for commit in &range.commits {
        let changed = commit.stored.text("changed").unwrap_or_default();
        paths.extend(changed.lines().filter_map(|line| line.get(2..)));
    }
    let (mut files, mut symbols) = (Changes::default(), Changes::default());
    let mut seen: BTreeSet<EntryId> = BTreeSet::new();
    for path in paths {
        let path = format!("{}/{path}", repo_name(repo));
        let with = [("path", Stored::from(path.as_str()))];
        for (question, changes, what) in [
            (questions::FILE_AT, &mut files, &["code_hash"][..]),
            // A comment changes no code, so `doc` is not here.
            (
                questions::SYMBOLS_IN,
                &mut symbols,
                &["source", "signature", "kind"],
            ),
        ] {
            for entry in question.ask(view.store, &with)? {
                // A manifest is a file too, with no code in it.
                if entry.label == NodeLabel::File && entry.stored.text("language").is_none() {
                    continue;
                }
                if is_module(&entry) || !seen.insert(entry.id()) {
                    continue;
                }
                let node = entry.node();
                let then = |at| -> Result<Option<Entry>, ToolError> {
                    let then = view.store.entry_at(&node, at, None)?;
                    Ok(then.filter(|then| then.live))
                };
                let (old, new) = (then(base)?, then(head)?);
                // Two repositories can have one name. The containment tells
                // them apart, and a deleted node has it only in the past.
                let at = if new.is_some() { head } else { base };
                let owner = view.owner_at(&entry, Some(at))?;
                if owner.is_none_or(|owner| owner.key() != repo.key()) {
                    continue;
                }
                match (old, new) {
                    (None, Some(new)) => changes.added.push(new),
                    (Some(old), None) => changes.removed.push(old),
                    (Some(old), Some(new)) => {
                        let differs = |name: &&str| old.stored.text(name) != new.stored.text(name);
                        if what.iter().any(differs) {
                            changes.modified.push(new);
                        }
                    }
                    (None, None) => {}
                }
            }
        }
    }
    for changes in [&mut files, &mut symbols] {
        for entries in [
            &mut changes.added,
            &mut changes.modified,
            &mut changes.removed,
        ] {
            let place = |entry: &Entry| {
                let text = |name| entry.stored.text(name).unwrap_or_default().to_owned();
                (text("path"), text("name"), entry.key().to_owned())
            };
            entries.sort_by_cached_key(place);
        }
    }
    Ok((files, symbols))
}

impl Changes {
    const fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }
}
