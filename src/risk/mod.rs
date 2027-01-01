//! `eg risk`: how closely to review a change, why, and what to check.
//!
//! The score is the change's size ranked against the changes that landed
//! before it ([`level::size_score`]). The code graph of the base commit
//! supplies reasons and tests to run; it never feeds the score, because a
//! backtest on this repository found that caller counts did not predict which
//! changes later needed a fix (`docs/adr/0021-size-ranked-change-risk.md`).
//!
//! Rules and scan scope are read from `egregore.toml` as it stands at the
//! base, so a change cannot relax the rules that judge it.

#![allow(clippy::redundant_pub_crate)]

pub(crate) mod base_tree;
pub(crate) mod level;
mod library_root;
mod members;
pub(crate) mod patch;
mod reach;
mod surface;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::ir::{GraphRecord, SnapshotHead};
use crate::project_config::{
    CONFIG_FILE_NAME, ProjectConfig, RiskRule, RiskRuleLevel, parse_config,
};
use crate::scan_scope::ScanScope;
use level::{LevelInputs, MIN_PAST_CHANGES, ReviewLevel, review_level, size_score};
use patch::{PastChange, PatchFile, Target};
pub(crate) use reach::{ChangedFunction, TestToRun};

/// Rows printed per list. Totals are always given beside a cut list.
const MAX_ROWS: usize = 20;
/// Match sites printed per rule.
const MAX_SITES: usize = 5;
/// Partner files suggested.
const MAX_PARTNERS: usize = 5;
/// A past change with more files than this says nothing about which files
/// belong together.
const MAX_PARTNER_FILES: usize = 30;
/// Past changes a file must share with its partner.
const MIN_TOGETHER: usize = 5;
/// The share of the file's past changes that must include the partner.
const MIN_TOGETHER_PERCENT: usize = 70;

/// Printed with every answer.
pub(crate) const DISCLAIMER: &str = "The score ranks the size of this change against past changes. It is a review priority, not the probability of a bug. Reasons and tests are leads from static analysis, not proof.";

/// What to compare.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Request<'a> {
    /// Uncommitted work against `HEAD`.
    WorkingTree,
    /// What `head` adds since it left `base`, as a pull request shows it.
    Range {
        /// The branch the change would land on.
        base: &'a str,
        /// The branch or commit with the change.
        head: &'a str,
    },
}

/// Why no answer could be given.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RiskError {
    /// A revision names no commit in this repository.
    #[error("no commit named {0:?} in this repository")]
    MissingCommit(String),
    /// The two sides share no history.
    #[error("the two sides of the range share no commit")]
    NoMergeBase,
    /// Reading the repository failed.
    #[error(transparent)]
    Patch(#[from] patch::PatchError),
    /// Scanning the base commit failed.
    #[error(transparent)]
    Scan(#[from] anyhow::Error),
}

/// Lines added, by what they were added to.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub(crate) struct Size {
    pub files_changed: usize,
    /// The number the score ranks.
    pub production_lines_added: u64,
    pub test_lines_added: u64,
    /// Files that are not code, are not parsed, or are outside the scan scope.
    pub other_lines_added: u64,
}

/// What the score was ranked against.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct History {
    pub changes: usize,
    /// Older history was never fetched into this clone.
    pub shallow_clone: bool,
}

/// A list cut to [`MAX_ROWS`], with its full length.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Listed<T> {
    pub total: usize,
    pub rows: Vec<T>,
}

impl<T> Listed<T> {
    pub(crate) fn new(mut rows: Vec<T>, limit: usize) -> Self {
        let total = rows.len();
        rows.truncate(limit);
        Self { total, rows }
    }
}

/// One place a rule matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Site {
    pub path: String,
    pub line: Option<u32>,
    /// `"base"` when the line exists only before the change.
    pub side: &'static str,
}

/// A repository rule that matched.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MatchedRule {
    pub name: String,
    pub level: &'static str,
    pub sites: Listed<Site>,
}

/// A reason, other than size and rules, to look closer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct Reason {
    pub code: &'static str,
    pub detail: String,
    pub record_id: Option<String>,
    pub path: Option<String>,
    pub line: Option<usize>,
}

/// An input the answer is missing.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Unknown {
    pub code: &'static str,
    pub detail: String,
    pub paths: Listed<String>,
}

/// A file that usually changes with one in the patch, but did not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Partner {
    pub path: String,
    pub changed_path: String,
    /// Past changes to `changed_path` that also changed `path`.
    pub together: usize,
    /// Past changes to `changed_path`.
    pub of: usize,
}

/// The whole answer.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Assessment {
    pub base: String,
    /// The reviewed commit, or `null` for uncommitted work.
    pub head: Option<String>,
    pub level: &'static str,
    pub score: Option<u8>,
    pub action: &'static str,
    pub size: Size,
    pub history: History,
    pub rules_matched: Vec<MatchedRule>,
    pub reasons: Listed<Reason>,
    pub changed_functions: Listed<ChangedFunction>,
    pub tests_to_run: Listed<TestToRun>,
    pub usually_changed_together: Vec<Partner>,
    pub unknowns: Vec<Unknown>,
    /// Changed files that no part of the score or the reasons looked at.
    pub not_scored: Listed<String>,
    pub disclaimer: &'static str,
}

/// What a changed file counts as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileClass {
    Production,
    Test,
    /// Prose, data, configuration or an image: nothing to parse.
    NotCode,
    /// Possibly code, in a form Egregore does not read.
    Unparsed,
    /// Excluded by the repository's own `[scan]` scope, or build output.
    OutOfScope,
}

fn classify(path: &str, scope: &ScanScope) -> FileClass {
    const NOT_CODE: &[&str] = &[
        "adoc", "cfg", "csv", "gif", "ico", "ini", "jpeg", "jpg", "json", "jsonl", "lock", "md",
        "pdf", "png", "rst", "snap", "svg", "toml", "txt", "webp", "yaml", "yml",
    ];
    const NOT_CODE_NAMES: &[&str] = &[
        ".editorconfig",
        ".gitattributes",
        ".gitignore",
        "CHANGELOG",
        "CODEOWNERS",
        "LICENSE",
        "LICENSE-APACHE",
        "LICENSE-MIT",
        "NOTICE",
        "README",
    ];
    if !scope.admits(path) || path.split('/').any(|part| part == "target") {
        return FileClass::OutOfScope;
    }
    if crate::languages::detect(path).is_some() {
        return if is_test_path(path) {
            FileClass::Test
        } else {
            FileClass::Production
        };
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    // Unknown files beside tests are fixtures, not code that ships.
    if NOT_CODE_NAMES.contains(&name)
        || extension.is_some_and(|e| NOT_CODE.contains(&e.as_str()))
        || is_in_test_dir(path)
    {
        FileClass::NotCode
    } else {
        FileClass::Unparsed
    }
}

/// `true` for a file in a directory that holds only tests.
fn is_in_test_dir(path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(dirs, _)| {
        dirs.split('/')
            .any(|dir| matches!(dir, "tests" | "test" | "benches" | "examples" | "__tests__"))
    })
}

/// `true` for a file that holds only tests by its place or name. Test modules
/// inside a production file still count as production lines: past changes are
/// ranked from file paths alone, and both sides must be counted alike.
fn is_test_path(path: &str) -> bool {
    use crate::languages::Language;
    if is_in_test_dir(path) {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    match crate::languages::detect(path) {
        Some(Language::Rust) => stem == "tests",
        Some(Language::Python) => {
            stem.starts_with("test_") || stem.ends_with("_test") || stem == "conftest"
        }
        Some(Language::TypeScript) => [".test", ".spec"].iter().any(|end| stem.ends_with(end)),
        Some(Language::Go) => stem.ends_with("_test"),
        None => false,
    }
}

/// Assesses `request` in the repository rooted at `repo`.
///
/// `graph` is an already scanned graph of the base, to save the scan. Without
/// it the base commit is scanned from Git objects.
pub(crate) fn assess(
    repo: &Path,
    request: Request<'_>,
    graph: Option<&[GraphRecord]>,
) -> Result<Assessment, RiskError> {
    let (base, target) = resolve(repo, request)?;
    let at_base = patch::existing_paths(repo, &base)?;
    let mut unknowns = Vec::new();
    let config = base_config(repo, &base, &at_base, &mut unknowns);
    let scope = ScanScope::new(
        config.scan.include.as_deref(),
        config.scan.exclude.as_deref(),
    )
    .map_err(anyhow::Error::from)?;
    // The scan itself reads the process-wide scope; make it the base's.
    crate::scan_scope::set_process_scope(scope.clone());

    let files = patch::read_patch(repo, &base, &target)?;
    let past = patch::past_changes(repo, &base)?;
    let size = measure(&files, &scope);
    let past_sizes: Vec<u64> = past
        .iter()
        .map(|change| past_size(change, &scope))
        .collect();
    let rank = size_score(size.production_lines_added, &past_sizes);
    if rank.is_none() {
        unknowns.push(Unknown {
            code: "history_too_short",
            detail: format!(
                "{} past changes to rank against; {MIN_PAST_CHANGES} are needed",
                past.len()
            ),
            paths: Listed::new(Vec::new(), 0),
        });
    }

    let mut reasons = Vec::new();
    if rules_changed(repo, &target, &files, &config) {
        reasons.push(Reason {
            code: "risk_rules_changed",
            detail: "changes the [risk] rules; this answer uses the rules from the base".to_owned(),
            record_id: None,
            path: Some(CONFIG_FILE_NAME.to_owned()),
            line: None,
        });
    }
    let base_side = BaseSide {
        repo,
        commit: &base,
        config: &config,
        scope: &scope,
        at_base: &at_base,
        graph,
    };
    let mut reach = base_side.reach(&target, &files, &mut unknowns)?;
    reasons.append(&mut reach.reasons);

    let rules_matched = match_rules(&config.risk.rules, &files);
    let matched = |level: RiskRuleLevel| rules_matched.iter().any(|m| m.level == level.as_str());
    let level: ReviewLevel = review_level(LevelInputs {
        score: rank,
        high_rule: matched(RiskRuleLevel::High),
        missing_input: !unknowns.is_empty(),
        elevated_reason: !reasons.is_empty() || matched(RiskRuleLevel::Elevated),
    });

    let mut not_scored = paths_of(&files, FileClass::NotCode, &scope);
    not_scored.append(&mut paths_of(&files, FileClass::OutOfScope, &scope));
    not_scored.sort();
    Ok(Assessment {
        head: match target {
            Target::Commit(head) => Some(head),
            Target::WorkingTree => None,
        },
        level: level.as_str(),
        score: rank,
        action: level.action(),
        size,
        history: History {
            changes: past.len(),
            shallow_clone: patch::is_shallow(repo),
        },
        rules_matched,
        reasons: Listed::new(reasons, MAX_ROWS),
        changed_functions: Listed::new(reach.functions, MAX_ROWS),
        tests_to_run: Listed::new(reach.tests, MAX_ROWS),
        usually_changed_together: missing_partners(&files, &past, &at_base),
        unknowns,
        not_scored: Listed::new(not_scored, MAX_ROWS),
        disclaimer: DISCLAIMER,
        base,
    })
}

/// The commit to compare with, and what to compare it to.
pub(crate) fn resolve(repo: &Path, request: Request<'_>) -> Result<(String, Target), RiskError> {
    let commit = |rev: &str| {
        patch::resolve_commit(repo, rev).ok_or_else(|| RiskError::MissingCommit(rev.to_owned()))
    };
    match request {
        Request::WorkingTree => Ok((commit("HEAD")?, Target::WorkingTree)),
        Request::Range { base, head } => {
            let head = commit(head)?;
            let shared = patch::merge_base(repo, &commit(base)?, &head);
            Ok((shared.ok_or(RiskError::NoMergeBase)?, Target::Commit(head)))
        }
    }
}

fn paths_of(files: &[PatchFile], class: FileClass, scope: &ScanScope) -> Vec<String> {
    files
        .iter()
        .filter(|file| classify(&file.path, scope) == class)
        .map(|file| file.path.clone())
        .collect()
}

/// The base commit and how to get its graph.
struct BaseSide<'a> {
    repo: &'a Path,
    commit: &'a str,
    config: &'a ProjectConfig,
    scope: &'a ScanScope,
    /// Every path in the base commit.
    at_base: &'a BTreeSet<String>,
    graph: Option<&'a [GraphRecord]>,
}

impl BaseSide<'_> {
    /// What the change reaches. The base is scanned only when the change
    /// touches code that exists there.
    fn reach(
        &self,
        target: &Target,
        files: &[PatchFile],
        unknowns: &mut Vec<Unknown>,
    ) -> Result<reach::Reach, RiskError> {
        let old_code = |file: &PatchFile| {
            let old = file.old_path.as_deref();
            old.is_some_and(|path| is_scanned(path, self.scope))
        };
        let code: Vec<&PatchFile> = files
            .iter()
            .filter(|file| old_code(file) || is_scanned(&file.path, self.scope))
            .collect();
        let mut unparsed = paths_of(files, FileClass::Unparsed, self.scope);
        let after = surface::read_after(
            self.repo,
            self.commit,
            target,
            &code,
            self.scope,
            &mut unparsed,
        );
        let reach = if code.iter().any(|file| old_code(file)) {
            let identity = crate::identity::compute_repository_identity(
                self.repo,
                self.config.repo_id_override.as_deref(),
            );
            let scanned;
            let records = if let Some(records) = self.graph {
                if !is_graph_of(records, &identity.id, self.commit) {
                    unknowns.push(Unknown {
                        code: "stale_graph",
                        detail: format!(
                            "the graph was not scanned from a clean checkout of {}; leave out --graph to scan it",
                            short(self.commit)
                        ),
                        paths: Listed::new(Vec::new(), 0),
                    });
                }
                records
            } else {
                scanned = base_tree::scan_commit(self.repo, self.commit, &identity, self.scope)?;
                scanned.records()
            };
            reach::reach(records, &code, &after, self.scope, &mut unparsed)
        } else {
            reach::Reach::default()
        };
        let unread = library_root::unread_libraries(self.repo, self.commit, self.at_base, &code);
        if !unread.is_empty() {
            unknowns.push(Unknown {
                code: "public_api_not_checked",
                detail: "the public API of these files' packages was not compared: the library is not at src/lib.rs, or Cargo.toml cannot be read".to_owned(),
                paths: Listed::new(unread, MAX_ROWS),
            });
        }
        if !unparsed.is_empty() {
            unparsed.sort();
            unparsed.dedup();
            unknowns.push(Unknown {
                code: "changed_code_not_parsed",
                detail: "these changed files may be code, but could not be read as code".to_owned(),
                paths: Listed::new(unparsed, MAX_ROWS),
            });
        }
        Ok(reach)
    }
}

/// The first 12 characters of a commit ID, for prose.
pub(crate) fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn is_scanned(path: &str, scope: &ScanScope) -> bool {
    matches!(
        classify(path, scope),
        FileClass::Production | FileClass::Test
    )
}

/// The config at the base. An unreadable one leaves the defaults in force and
/// says so, because a rule may be going unchecked.
fn base_config(
    repo: &Path,
    base: &str,
    at_base: &BTreeSet<String>,
    unknowns: &mut Vec<Unknown>,
) -> ProjectConfig {
    if !at_base.contains(CONFIG_FILE_NAME) {
        return ProjectConfig::default();
    }
    let parsed = patch::file_at(repo, base, CONFIG_FILE_NAME)
        .and_then(|text| parse_config(&text, Path::new(CONFIG_FILE_NAME)).ok());
    parsed.unwrap_or_else(|| {
        unknowns.push(Unknown {
            code: "base_config_unreadable",
            detail: format!("this version of eg cannot read {CONFIG_FILE_NAME} at the base"),
            paths: Listed::new(vec![CONFIG_FILE_NAME.to_owned()], 1),
        });
        ProjectConfig::default()
    })
}

fn rules_changed(repo: &Path, target: &Target, files: &[PatchFile], base: &ProjectConfig) -> bool {
    let touched = files.iter().any(|file| {
        file.path == CONFIG_FILE_NAME || file.old_path.as_deref() == Some(CONFIG_FILE_NAME)
    });
    if !touched {
        return false;
    }
    let rules = after_text(repo, target, CONFIG_FILE_NAME).map_or_else(
        || Some(Vec::new()),
        |text| {
            parse_config(&text, Path::new(CONFIG_FILE_NAME))
                .ok()
                .map(|c| c.risk.rules)
        },
    );
    rules.as_ref() != Some(&base.risk.rules)
}

/// The text of `path` after the change.
fn after_text(repo: &Path, target: &Target, path: &str) -> Option<String> {
    match target {
        Target::Commit(head) => patch::file_at(repo, head, path),
        Target::WorkingTree => crate::fs::read_repo_file(repo, &repo.join(path)).ok(),
    }
}

/// `true` when `records` were scanned from a clean checkout of `base`.
fn is_graph_of(records: &[GraphRecord], repository_id: &str, base: &str) -> bool {
    crate::freshness::stored_snapshot(records, repository_id).is_some_and(|snapshot| {
        !snapshot.dirty && matches!(&snapshot.head, SnapshotHead::Commit { sha } if sha == base)
    })
}

fn measure(files: &[PatchFile], scope: &ScanScope) -> Size {
    let mut size = Size {
        files_changed: files.len(),
        ..Size::default()
    };
    for file in files {
        *match classify(&file.path, scope) {
            FileClass::Production => &mut size.production_lines_added,
            FileClass::Test => &mut size.test_lines_added,
            FileClass::NotCode | FileClass::Unparsed | FileClass::OutOfScope => {
                &mut size.other_lines_added
            }
        } += file.added_lines();
    }
    size
}

fn past_size(change: &PastChange, scope: &ScanScope) -> u64 {
    change
        .files
        .iter()
        .filter(|(path, _)| classify(path, scope) == FileClass::Production)
        .map(|(_, added)| added)
        .sum()
}

/// The rules that match, in config order.
fn match_rules(rules: &[RiskRule], files: &[PatchFile]) -> Vec<MatchedRule> {
    rules
        .iter()
        .filter_map(|rule| {
            // The globs were checked when the config was parsed.
            let globs = ScanScope::new(Some(&rule.paths), None).ok()?;
            let sites: Vec<Site> = files
                .iter()
                .filter(|file| {
                    globs.admits(&file.path)
                        || file
                            .old_path
                            .as_deref()
                            .is_some_and(|old| globs.admits(old))
                })
                .flat_map(|file| match_sites(file, rule.contains.as_deref()))
                .collect();
            (!sites.is_empty()).then(|| MatchedRule {
                name: rule.name.clone(),
                level: rule.level.as_str(),
                sites: Listed::new(sites, MAX_SITES),
            })
        })
        .collect()
}

fn match_sites(file: &PatchFile, contains: Option<&[String]>) -> Vec<Site> {
    let old_path = file.old_path.as_ref().unwrap_or(&file.path);
    let Some(texts) = contains else {
        return vec![Site {
            path: file.path.clone(),
            line: file.hunks.first().map(|hunk| hunk.new_start.max(1)),
            side: "change",
        }];
    };
    let hits = |lines: &[String], start: u32, path: &str, side: &'static str| -> Vec<Site> {
        (start..)
            .zip(lines)
            .filter(|(_, line)| texts.iter().any(|text| line.contains(text.as_str())))
            .map(|(number, _)| Site {
                path: path.to_owned(),
                line: Some(number),
                side,
            })
            .collect()
    };
    file.hunks
        .iter()
        .flat_map(|hunk| {
            let mut sites = hits(&hunk.added, hunk.new_start, &file.path, "change");
            sites.extend(hits(&hunk.removed, hunk.old_start, old_path, "base"));
            sites
        })
        .collect()
}

/// Files that changed in most past changes to a patched file, still exist, and
/// are not in the patch. Each is listed once, under its strongest partner.
fn missing_partners(
    files: &[PatchFile],
    past: &[PastChange],
    at_base: &BTreeSet<String>,
) -> Vec<Partner> {
    let patched: BTreeSet<&str> = files
        .iter()
        .flat_map(|file| [Some(file.path.as_str()), file.old_path.as_deref()])
        .flatten()
        .collect();
    let mut best: BTreeMap<&str, Partner> = BTreeMap::new();
    for &changed in &patched {
        let mut of = 0;
        let mut together: BTreeMap<&str, usize> = BTreeMap::new();
        for change in past.iter().filter(|c| c.files.len() <= MAX_PARTNER_FILES) {
            if change.files.iter().any(|(path, _)| path == changed) {
                of += 1;
                for (path, _) in &change.files {
                    *together.entry(path).or_default() += 1;
                }
            }
        }
        for (path, together) in together {
            if together < MIN_TOGETHER
                || together * 100 < of * MIN_TOGETHER_PERCENT
                || patched.contains(path)
                || !at_base.contains(path)
            {
                continue;
            }
            let found = Partner {
                path: path.to_owned(),
                changed_path: changed.to_owned(),
                together,
                of,
            };
            match best.entry(path) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(found);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if stronger(&found, slot.get()).is_lt() {
                        slot.insert(found);
                    }
                }
            }
        }
    }
    let mut partners: Vec<Partner> = best.into_values().collect();
    partners.sort_by(|a, b| stronger(a, b).then_with(|| a.path.cmp(&b.path)));
    partners.truncate(MAX_PARTNERS);
    partners
}

/// Orders the higher share first, then the larger count.
fn stronger(a: &Partner, b: &Partner) -> std::cmp::Ordering {
    (b.together * a.of)
        .cmp(&(a.together * b.of))
        .then_with(|| b.together.cmp(&a.together))
}
