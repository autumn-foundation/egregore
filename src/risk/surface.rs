//! The public API before and after a change, for `eg risk`.
//!
//! The surface after the change is computed over the base graph with the changed
//! files swapped for their new contents, so an item disappears whether its
//! declaration, its re-export or a module above it changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::members::members;
use super::patch::{self, FileStatus, PatchFile, Target};
use super::{Reason, after_text, is_scanned};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind};
use crate::languages::normalize_line_endings;
use crate::query::{PublicApiItem, PublicApiSurface, RepositoryIndex, public_api_surface};
use crate::scan_scope::ScanScope;

/// The changed files as they stand after the change.
#[derive(Debug, Default)]
pub struct After {
    /// Base paths whose records no longer hold.
    replaced: BTreeSet<String>,
    /// The records of the new contents.
    records: Vec<GraphRecord>,
    /// Those contents by path.
    texts: BTreeMap<String, String>,
    /// The contents at the base, by base path.
    base_texts: BTreeMap<String, String>,
}

/// Reads the changed files as they stand after the change. A file that cannot
/// be read as code goes to `unparsed` and keeps its base records.
pub fn read_after(
    repo: &Path,
    base: &str,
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
            let read = after_text(repo, target, &file.path).and_then(|text| {
                let scan = crate::scan_source_text_records(&source, &text, "eg-risk");
                Some((text, scan.ok()?.0))
            });
            let Some((text, records)) = read else {
                unparsed.push(file.path.clone());
                continue;
            };
            after.records.extend(records);
            after
                .texts
                .insert(file.path.clone(), normalize_line_endings(&text));
        }
        if let Some(path) = &file.old_path {
            after.replaced.insert(path.clone());
            if let Some(text) = patch::file_at(repo, base, path) {
                after
                    .base_texts
                    .insert(path.clone(), normalize_line_endings(&text));
            }
        }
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
    let old_details = Details::of(&before, &after.base_texts);
    let new = Declared::of(&surface_of(&now), &Details::of(&now, &after.texts));
    let mut reasons = Vec::new();
    let mut removed: BTreeSet<&str> = BTreeSet::new();
    // Sorted by path, so a module comes before what it holds.
    for item in &old.items {
        let declared = new.items.get(&(item.path.clone(), item.kind.clone()));
        let (code, verb) = match declared {
            None => {
                let known = ancestors(&item.path).any(|module| removed.contains(module));
                removed.insert(&item.path);
                if known {
                    // The module's own row says it.
                    continue;
                }
                ("public_item_removed", "removes")
            }
            Some(now) if !now.signatures.contains(&old_details.signature(item)) => {
                ("public_item_changed", "changes the declaration of")
            }
            Some(now) if now.lacks_any(old_details.members(item).as_ref()) => {
                ("public_item_changed", "removes or changes a member of")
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

/// What is declared under one path and kind. `cfg` variants give several.
struct Declaration {
    signatures: BTreeSet<String>,
    /// `None` when one of them is in a file whose contents were not read.
    members: Option<BTreeSet<String>>,
}

impl Declaration {
    fn lacks_any(&self, members: Option<&BTreeSet<String>>) -> bool {
        match (members, &self.members) {
            (Some(old), Some(new)) => !old.is_subset(new),
            _ => false,
        }
    }
}

/// What one surface declares, owned so that it can be compared with another.
struct Declared {
    items: BTreeMap<(String, String), Declaration>,
    /// Glob re-exports, whose items cannot be listed.
    globs: BTreeSet<String>,
}

impl Declared {
    fn of(surface: &PublicApiSurface<'_>, details: &Details<'_>) -> Self {
        let mut items: BTreeMap<_, Declaration> = BTreeMap::new();
        for item in &surface.items {
            let members = details.members(item);
            let entry = items
                .entry((item.path.clone(), item.kind.clone()))
                .or_insert_with(|| Declaration {
                    signatures: BTreeSet::new(),
                    members: Some(BTreeSet::new()),
                });
            entry.signatures.insert(details.signature(item));
            entry.members = entry.members.take().zip(members).map(|(mut all, more)| {
                all.extend(more);
                all
            });
        }
        Self {
            items,
            globs: globs(surface).map(|(_, glob)| glob.to_owned()).collect(),
        }
    }
}

/// Looks up what a surface row leaves out about its declaration.
struct Details<'a> {
    nodes: BTreeMap<&'a str, &'a GraphRecord>,
    texts: &'a BTreeMap<String, String>,
}

impl<'a> Details<'a> {
    fn of(records: &'a [GraphRecord], texts: &'a BTreeMap<String, String>) -> Self {
        let nodes = records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node { id, .. } => Some((id.as_str(), record)),
                _ => None,
            })
            .collect();
        Self { nodes, texts }
    }

    fn declaration(&self, item: &PublicApiItem<'_>) -> Option<&'a GraphRecord> {
        let id = if item.via_reexport {
            item.target_record_id?
        } else {
            item.record_id
        };
        self.nodes.get(id).copied()
    }

    /// The declaration's header. A re-export of something outside the graph,
    /// such as another crate's type, is known only by its target.
    fn signature(&self, item: &PublicApiItem<'_>) -> String {
        match self.declaration(item) {
            Some(GraphRecord::Node { signature, .. }) => signature.clone().unwrap_or_default(),
            _ => item.target.clone().unwrap_or_default(),
        }
    }

    /// `None` when the declaring file is not one of the texts.
    fn members(&self, item: &PublicApiItem<'_>) -> Option<BTreeSet<String>> {
        let Some(GraphRecord::Node {
            repo_relative_path: Some(path),
            span: Some(span),
            ..
        }) = self.declaration(item)
        else {
            return None;
        };
        let source = self.texts.get(path)?.get(span.start_byte..span.end_byte)?;
        Some(
            if matches!(item.kind.as_str(), "struct" | "enum" | "trait") {
                members(source)
            } else {
                BTreeSet::new()
            },
        )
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
