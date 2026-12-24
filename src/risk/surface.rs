//! The public API before and after a change, for `eg risk`.
//!
//! The surface after the change is computed over the base graph with the changed
//! files swapped for their new contents, so an item disappears whether its
//! declaration, its re-export or a module above it changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::patch::{FileStatus, PatchFile, Target};
use super::{Reason, after_text, is_scanned};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind};
use crate::query::{PublicApiSurface, RepositoryIndex, public_api_surface};
use crate::scan_scope::ScanScope;

/// The changed files as they stand after the change.
#[derive(Debug, Default)]
pub struct After {
    /// Base paths whose records no longer hold.
    replaced: BTreeSet<String>,
    /// The records of the new contents.
    records: Vec<GraphRecord>,
}

/// Reads the changed files as they stand after the change. A file that cannot
/// be read as code goes to `unparsed` and keeps its base records.
pub fn read_after(
    repo: &Path,
    target: &Target,
    code: &[&PatchFile],
    scope: &ScanScope,
    unparsed: &mut Vec<String>,
) -> After {
    let mut after = After::default();
    for file in code {
        if file.status != FileStatus::Deleted && is_scanned(&file.path, scope) {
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
            after.records.extend(records);
        }
        after.replaced.extend(file.old_path.clone());
    }
    after
}

/// Public items that are gone or declared differently after the change.
pub fn public_reasons(current: &[&GraphRecord], after: &After) -> Vec<Reason> {
    let before = api_records(current.iter().copied());
    let mut now: Vec<GraphRecord> = before
        .iter()
        .filter(|record| match record {
            GraphRecord::Node {
                repo_relative_path: Some(path),
                ..
            } => !after.replaced.contains(path),
            _ => true,
        })
        .cloned()
        .collect();
    now.extend(api_records(after.records.iter()));

    let old = surface_of(&before);
    let new = Declared::of(&surface_of(&now), &now);
    let old_signatures = signatures(&before);
    let mut reasons = Vec::new();
    let mut removed: BTreeSet<&str> = BTreeSet::new();
    // Sorted by path, so a module comes before what it holds.
    for item in &old.items {
        let signature = item
            .signature
            .or_else(|| old_signatures.get(item.target_record_id?).copied());
        let key = (item.path.clone(), item.kind.clone());
        let (code, verb) = match new.items.get(&key) {
            None => {
                let known = ancestors(&item.path).any(|module| removed.contains(module));
                removed.insert(&item.path);
                if known {
                    // The module's own row says it.
                    continue;
                }
                ("public_item_removed", "removes")
            }
            Some(declared) if !declared.contains(signature.unwrap_or_default()) => {
                ("public_item_changed", "changes the declaration of")
            }
            Some(_) => continue,
        };
        reasons.push(Reason {
            code,
            detail: format!(
                "{verb} public {} {}",
                item.kind.replace('_', " "),
                item.path
            ),
            record_id: Some(item.record_id.to_owned()),
            path: item.repo_relative_path.map(str::to_owned),
            line: item.span.map(|span| span.start_line),
        });
    }
    reasons.extend(removed_globs(&before, &old, &new.globs));
    reasons
}

/// What one surface declares, owned so that it can be compared with another.
struct Declared {
    /// Signatures by path and kind. `cfg` variants give an item several.
    items: BTreeMap<(String, String), BTreeSet<String>>,
    /// Glob re-exports, whose items cannot be listed.
    globs: BTreeSet<String>,
}

impl Declared {
    fn of(surface: &PublicApiSurface<'_>, records: &[GraphRecord]) -> Self {
        let by_id = signatures(records);
        let mut items: BTreeMap<_, BTreeSet<String>> = BTreeMap::new();
        for item in &surface.items {
            let signature = item
                .signature
                .or_else(|| by_id.get(item.target_record_id?).copied());
            items
                .entry((item.path.clone(), item.kind.clone()))
                .or_default()
                .insert(signature.unwrap_or_default().to_owned());
        }
        Self {
            items,
            globs: globs(surface).map(|(_, glob)| glob.to_owned()).collect(),
        }
    }
}

/// The record ID and text of each public glob re-export.
fn globs<'a>(surface: &'a PublicApiSurface<'_>) -> impl Iterator<Item = (&'a str, &'a str)> {
    surface
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == "glob_reexport_unresolved")
        .filter_map(|diagnostic| {
            let glob = diagnostic.detail.split(" cannot be").next()?;
            Some((diagnostic.record_id.as_deref()?, glob))
        })
}

fn removed_globs(
    records: &[GraphRecord],
    old: &PublicApiSurface<'_>,
    kept: &BTreeSet<String>,
) -> Vec<Reason> {
    globs(old)
        .filter(|(_, glob)| !kept.contains(*glob))
        .map(|(id, glob)| {
            let place = records.iter().find_map(|record| match record {
                GraphRecord::Node {
                    id: found,
                    repo_relative_path,
                    span,
                    ..
                } if found == id => Some((repo_relative_path.clone(), *span)),
                _ => None,
            });
            let (path, span) = place.unwrap_or_default();
            Reason {
                code: "public_item_removed",
                detail: format!("removes {glob}"),
                record_id: Some(id.to_owned()),
                path,
                line: span.map(|span| span.start_line),
            }
        })
        .collect()
}

/// The modules above `path`, outermost first.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices("::").map(|(end, _)| &path[..end])
}

/// The records a public API surface is computed from.
fn api_records<'a>(records: impl Iterator<Item = &'a GraphRecord>) -> Vec<GraphRecord> {
    records
        .filter(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::Module | NodeKind::Symbol | NodeKind::Import,
                    ..
                } | GraphRecord::Edge {
                    label: EdgeLabel::Imports,
                    ..
                }
            )
        })
        .cloned()
        .collect()
}

fn surface_of(records: &[GraphRecord]) -> PublicApiSurface<'_> {
    public_api_surface(records, &RepositoryIndex::build(records), None)
}

fn signatures(records: &[GraphRecord]) -> BTreeMap<&str, &str> {
    records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                id,
                signature: Some(signature),
                ..
            } => Some((id.as_str(), signature.as_str())),
            _ => None,
        })
        .collect()
}
