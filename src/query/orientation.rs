use std::collections::{BTreeMap, BTreeSet};

use super::RepositoryIndex;
use crate::ir::{CallResolution, EdgeLabel, GraphRecord, NodeKind, SourceSpan};

/// A crate entry point or binary target.
#[derive(serde::Serialize, serde::Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct EntryPoint {
    /// Stable record ID of the entry point file.
    pub record_id: String,
    /// Repository-relative path to the entry point file.
    pub repo_relative_path: String,
    /// Owning repository record ID, when attributable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Human-usable repository handle, when attributable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// The kind of a node in the module tree.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Eq, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ModuleNodeKind {
    /// A directory directory segment.
    Directory,
    /// A source file target.
    File,
}

/// A node in the repository module and directory/file tree structure.
#[derive(serde::Serialize, serde::Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct ModuleTreeNode {
    /// Directory segment or filename name.
    pub name: String,
    /// Repo-relative path of this directory or file.
    pub path: String,
    /// Kind of the node: directory or file.
    pub kind: ModuleNodeKind,
    /// Transitive count of symbols contained in files under this path.
    pub symbol_count: usize,
    /// Stable record ID of the file node (if file kind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    /// Documented absent span reason for directories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absent_handle_reason: Option<crate::citation_audit::AbsentHandleRule>,
    /// Nested child directories and files. Empty on a directory cut off by
    /// `--depth` ([`truncate_module_tree`]); `elided_files` then says how many
    /// files sit below it.
    pub children: Vec<Self>,
    /// Number of files below this directory that a `--depth` limit left out
    /// of `children`. Absent when nothing was elided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elided_files: Option<usize>,
    /// Owning repository record ID, when attributable. Only a top-level node
    /// carries it; everything below belongs to the same repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Human-usable repository handle, beside `repository_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// Cuts a module tree at `depth` levels (1 = top-level entries only).
///
/// A directory at the cut keeps its transitive `symbol_count` and records
/// how many files it hid in `elided_files`, so the map stays honest about
/// what it left out. Files are never cut from their own level. `depth == 0`
/// is treated as 1: an orientation map always shows the top level.
pub fn truncate_module_tree(tree: &mut [ModuleTreeNode], depth: usize) {
    for node in tree {
        truncate_node(node, depth.max(1));
    }
}

fn truncate_node(node: &mut ModuleTreeNode, depth: usize) {
    if depth <= 1 {
        if !node.children.is_empty() {
            node.elided_files = Some(count_files(&node.children));
            node.children.clear();
        }
        return;
    }
    for child in &mut node.children {
        truncate_node(child, depth - 1);
    }
}

fn count_files(nodes: &[ModuleTreeNode]) -> usize {
    nodes
        .iter()
        .map(|node| match node.kind {
            ModuleNodeKind::File => 1,
            ModuleNodeKind::Directory => node
                .elided_files
                .unwrap_or(0)
                .saturating_add(count_files(&node.children)),
        })
        .sum()
}

/// A symbol ranked by inbound reference degree.
#[derive(serde::Serialize, serde::Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct ReferencedSymbol {
    /// Stable record ID of the symbol.
    pub record_id: String,
    /// Fully qualified name of the symbol.
    pub name: String,
    /// Repository-relative path containing the symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_relative_path: Option<String>,
    /// Source span of the symbol's definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// Documented absent span reason (if span is None).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absent_handle_reason: Option<crate::citation_audit::AbsentHandleRule>,
    /// Total count of inbound reference/calls edges.
    pub inbound_degree: usize,
    /// Owning repository record ID, when attributable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Human-usable repository handle, when attributable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// Structured orientation map for cold-starting in a repository.
#[derive(serde::Serialize, serde::Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct OrientationMap {
    /// Entry points (roots/binaries).
    pub entry_points: Vec<EntryPoint>,
    /// Directory/file tree with transitive symbol counts. Each repository has
    /// its own top-level nodes, so two may share a `path`.
    pub module_tree: Vec<ModuleTreeNode>,
    /// Top most-referenced symbols ranked by degree.
    pub top_referenced_symbols: Vec<ReferencedSymbol>,
}

/// Error kinds returned by the orientation map builder.
#[derive(thiserror::Error, Debug, Clone, Eq, PartialEq)]
pub enum OrientationError {
    /// The graph contains zero code-graph nodes.
    #[error("graph has zero code-graph nodes")]
    EmptyGraph,
    /// No entry-point files were found.
    #[error("no entry-point files found in the graph")]
    NoEntryPoints,
}

/// Helper to determine if a path is considered a crate root or binary target.
#[must_use]
pub fn is_entry_point(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let path_ref = std::path::Path::new(&normalized);
    let extension = path_ref.extension();

    if extension.is_some_and(|ext| ext.eq_ignore_ascii_case("rs")) {
        return normalized == "src/lib.rs"
            || normalized == "src/main.rs"
            || normalized.ends_with("/src/lib.rs")
            || normalized.ends_with("/src/main.rs")
            || normalized.starts_with("src/bin/")
            || normalized.contains("/src/bin/");
    }

    if extension.is_some_and(|ext| ext.eq_ignore_ascii_case("go")) {
        return normalized == "main.go"
            || normalized.ends_with("/main.go")
            || normalized.contains("/cmd/");
    }

    if extension
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ts") || ext.eq_ignore_ascii_case("tsx"))
    {
        return normalized == "index.ts"
            || normalized == "main.ts"
            || normalized == "index.tsx"
            || normalized.ends_with("/index.ts")
            || normalized.ends_with("/main.ts")
            || normalized.ends_with("/index.tsx");
    }

    if extension
        .is_some_and(|ext| ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("jsx"))
    {
        return normalized == "index.js"
            || normalized == "main.js"
            || normalized.ends_with("/index.js")
            || normalized.ends_with("/main.js");
    }

    if extension.is_some_and(|ext| ext.eq_ignore_ascii_case("py")) {
        return normalized == "main.py"
            || normalized == "app.py"
            || normalized.ends_with("/main.py")
            || normalized.ends_with("/app.py");
    }

    false
}

/// Whether an edge's call resolution is firm enough to count toward a
/// symbol's inbound degree.
///
/// An `ambiguous` call carries one edge to EVERY same-named candidate, so a
/// receiver call like `x.as_str()` with an unproven receiver type credits
/// every `as_str` in the repository. Counting those made this repository's
/// top-referenced list ten `as_str`/`path` methods with ~1,600 "references"
/// each (dogfooding, follow-up to #532). Same rule as `query load-bearing`.
///
/// Exhaustive (#247): a new [`CallResolution`] must be classified here.
const fn resolution_counts(resolution: Option<CallResolution>) -> bool {
    match resolution {
        None | Some(CallResolution::Resolved) => true,
        Some(
            CallResolution::Ambiguous
            | CallResolution::Unresolved
            | CallResolution::UnresolvedDispatch,
        ) => false,
    }
}

struct TrieNode {
    name: String,
    path: String,
    is_file: bool,
    symbol_count: usize,
    record_id: Option<String>,
    children: BTreeMap<String, Self>,
}

impl TrieNode {
    fn compute_transitive_counts(&mut self) -> usize {
        let children_sum: usize = self
            .children
            .values_mut()
            .map(Self::compute_transitive_counts)
            .sum();
        if !self.is_file {
            self.symbol_count = children_sum;
        }
        self.symbol_count
    }
}

fn convert_trie_node(node: TrieNode) -> ModuleTreeNode {
    let children: Vec<ModuleTreeNode> =
        node.children.into_values().map(convert_trie_node).collect();
    ModuleTreeNode {
        name: node.name,
        path: node.path,
        kind: if node.is_file {
            ModuleNodeKind::File
        } else {
            ModuleNodeKind::Directory
        },
        symbol_count: node.symbol_count,
        record_id: node.record_id,
        absent_handle_reason: if node.is_file {
            None
        } else {
            Some(crate::citation_audit::AbsentHandleRule::NoSpanModuleLevel)
        },
        children,
        elided_files: None,
        repository_id: None,
        repository: None,
    }
}

/// The `repository_id` / `repository` pair of a row owned by `owner`.
fn repository_handles(
    index: &RepositoryIndex,
    owner: Option<&str>,
) -> (Option<String>, Option<String>) {
    (
        owner.map(ToOwned::to_owned),
        owner
            .and_then(|id| index.display_of(id))
            .map(ToOwned::to_owned),
    )
}

/// Builds the module tree of each repository and lists them one after the
/// other, by repository handle, then ID; files without an owner come last.
///
/// Paths are unique only inside one repository, so files and symbols are
/// joined on repository and path (issue #778). `files` and `symbols` hold
/// `(record ID, path)` pairs.
fn module_forest(
    index: &RepositoryIndex,
    files: &[(&str, &str)],
    symbols: &[(&str, &str)],
) -> Vec<ModuleTreeNode> {
    // BTreeMap keys: record order must not pick the file a path cites.
    let mut file_ids: BTreeMap<(Option<&str>, String), &str> = BTreeMap::new();
    let mut owners_by_path: BTreeMap<String, BTreeSet<Option<&str>>> = BTreeMap::new();
    for (id, path) in files {
        let path = path.replace('\\', "/");
        let owner = index.owner_of(id);
        owners_by_path
            .entry(path.clone())
            .or_default()
            .insert(owner);
        file_ids
            .entry((owner, path))
            .and_modify(|cited| *cited = (*cited).min(id))
            .or_insert(id);
    }

    let mut symbol_counts: BTreeMap<(Option<&str>, String), usize> = BTreeMap::new();
    for (id, path) in symbols {
        let path = path.replace('\\', "/");
        // A symbol no containment edge attributes belongs to the file at its
        // path only when a single repository has one there.
        let owner = index.owner_of(id).or_else(|| {
            let owners = owners_by_path.get(&path)?;
            if owners.len() == 1 {
                owners.first().copied().flatten()
            } else {
                None
            }
        });
        *symbol_counts.entry((owner, path)).or_default() += 1;
    }

    let mut tries: BTreeMap<Option<&str>, BTreeMap<String, TrieNode>> = BTreeMap::new();
    for ((owner, path), id) in &file_ids {
        let count = symbol_counts
            .get(&(*owner, path.clone()))
            .copied()
            .unwrap_or(0);
        insert_file(tries.entry(*owner).or_default(), path, id, count);
    }

    let mut tries: Vec<_> = tries.into_iter().collect();
    tries.sort_by_key(|(owner, _)| {
        (
            owner.is_none(),
            owner.and_then(|id| index.display_of(id)),
            *owner,
        )
    });
    tries
        .into_iter()
        .flat_map(|(owner, roots)| {
            roots.into_values().map(move |mut root| {
                root.compute_transitive_counts();
                let mut node = convert_trie_node(root);
                (node.repository_id, node.repository) = repository_handles(index, owner);
                node
            })
        })
        .collect()
}

/// Adds the file at `path` and its parent directories to one repository's trie.
fn insert_file(
    roots: &mut BTreeMap<String, TrieNode>,
    path: &str,
    record_id: &str,
    symbol_count: usize,
) {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut level = roots;
    for (i, segment) in segments.iter().enumerate() {
        let is_file = i + 1 == segments.len();
        level = &mut level
            .entry((*segment).to_owned())
            .or_insert_with(|| TrieNode {
                name: (*segment).to_owned(),
                path: segments[..=i].join("/"),
                is_file,
                symbol_count: if is_file { symbol_count } else { 0 },
                record_id: is_file.then(|| record_id.to_owned()),
                children: BTreeMap::new(),
            })
            .children;
    }
}

/// Returns a repository orientation map (entry points, module tree, top symbols).
///
/// # Errors
///
/// Returns `OrientationError::EmptyGraph` if there are no code nodes, or
/// `OrientationError::NoEntryPoints` if no entry point files exist.
pub fn orientation_map(
    records: &[GraphRecord],
    repo_id: Option<&str>,
    limit: usize,
) -> Result<OrientationMap, OrientationError> {
    let tombstoned_ids: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| {
            if let GraphRecord::Tombstone { deleted_id, .. } = r {
                Some(deleted_id.as_str())
            } else {
                None
            }
        })
        .collect();

    let index = RepositoryIndex::build(records);

    let is_owned =
        |id: &str| -> bool { repo_id.is_none_or(|r_id| index.owner_of(id) == Some(r_id)) };

    let is_code_edge = |label: EdgeLabel| -> bool {
        matches!(
            label,
            EdgeLabel::Contains
                | EdgeLabel::Defines
                | EdgeLabel::Imports
                | EdgeLabel::References
                | EdgeLabel::Calls
                | EdgeLabel::Implements
                | EdgeLabel::Mentions
                // A struct-literal `CONSTRUCTS` edge (issue #443) is code
                // topology and counts toward a type's inbound reference degree.
                | EdgeLabel::Constructs
                // A `REGISTERS_ROUTE` edge (issue #445) is code topology and
                // counts toward a handler's inbound reference degree, so an
                // attribute-routed handler is not misclassified as dead.
                | EdgeLabel::RegistersRoute
        )
    };

    // 1. Zero code-graph nodes check
    let code_nodes_count = records
        .iter()
        .filter(|r| {
            if let GraphRecord::Node { id, kind, .. } = r {
                if tombstoned_ids.contains(id.as_str()) {
                    return false;
                }
                if !is_owned(id.as_str()) {
                    return false;
                }
                matches!(
                    kind,
                    NodeKind::Repository
                        | NodeKind::File
                        | NodeKind::Module
                        | NodeKind::Symbol
                        | NodeKind::Import
                        | NodeKind::Diagnostic
                )
            } else {
                false
            }
        })
        .count();

    if code_nodes_count == 0 {
        return Err(OrientationError::EmptyGraph);
    }

    // 2. Entry points extraction
    let mut entry_points = Vec::new();
    for r in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::File,
            repo_relative_path: Some(path),
            ..
        } = r
        {
            if tombstoned_ids.contains(id.as_str()) {
                continue;
            }
            if !is_owned(id.as_str()) {
                continue;
            }
            if is_entry_point(path) {
                let (repository_id, repository) = repository_handles(&index, index.owner_of(id));
                entry_points.push(EntryPoint {
                    record_id: id.clone(),
                    repo_relative_path: path.clone(),
                    repository_id,
                    repository,
                });
            }
        }
    }
    if entry_points.is_empty() {
        return Err(OrientationError::NoEntryPoints);
    }
    // Repository and ID break the tie of two repositories with the same path.
    entry_points.sort_by(|a, b| {
        let key = |e: &EntryPoint| (e.repository.is_none(), e.repository.clone());
        a.repo_relative_path
            .cmp(&b.repo_relative_path)
            .then_with(|| key(a).cmp(&key(b)))
            .then_with(|| a.record_id.cmp(&b.record_id))
    });

    // 3. Module/file tree
    let mut files = Vec::new();
    for r in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::File,
            repo_relative_path: Some(path),
            ..
        } = r
        {
            if tombstoned_ids.contains(id.as_str()) {
                continue;
            }
            if !is_owned(id.as_str()) {
                continue;
            }
            files.push((id.as_str(), path.as_str()));
        }
    }

    let mut symbols = Vec::new();
    for r in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            repo_relative_path: Some(path),
            ..
        } = r
        {
            if tombstoned_ids.contains(id.as_str()) {
                continue;
            }
            if !is_owned(id.as_str()) {
                continue;
            }
            symbols.push((id.as_str(), path.as_str()));
        }
    }

    let module_tree = module_forest(&index, &files, &symbols);

    // 4. Top-referenced symbols
    let mut inbound_degrees: BTreeMap<String, usize> = BTreeMap::new();
    let mut active_symbols = BTreeMap::new();
    for r in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            name,
            repo_relative_path,
            span,
            ..
        } = r
        {
            if tombstoned_ids.contains(id.as_str()) {
                continue;
            }
            if !is_owned(id.as_str()) {
                continue;
            }
            active_symbols.insert(
                id.clone(),
                (
                    name.clone().unwrap_or_default(),
                    repo_relative_path.clone(),
                    *span,
                ),
            );
        }
    }

    for r in records {
        if let GraphRecord::Edge {
            id,
            label,
            target,
            source,
            resolution,
            ..
        } = r
        {
            if tombstoned_ids.contains(id.as_str()) {
                continue;
            }
            if !is_code_edge(*label) {
                continue;
            }
            if !resolution_counts(*resolution) {
                continue;
            }
            if !is_owned(source.as_str()) {
                continue;
            }
            if active_symbols.contains_key(target) {
                *inbound_degrees.entry(target.clone()).or_default() += 1;
            }
        }
    }

    let mut ranked_symbols: Vec<ReferencedSymbol> = active_symbols
        .into_iter()
        .map(|(id, (name, repo_relative_path, span))| {
            let inbound_degree = inbound_degrees.get(&id).copied().unwrap_or(0);
            let (repository_id, repository) = repository_handles(&index, index.owner_of(&id));
            ReferencedSymbol {
                record_id: id,
                name,
                repo_relative_path,
                span,
                absent_handle_reason: if span.is_none() {
                    Some(crate::citation_audit::AbsentHandleRule::NoSpanModuleLevel)
                } else {
                    None
                },
                inbound_degree,
                repository_id,
                repository,
            }
        })
        .collect();

    ranked_symbols.sort_by(|a, b| {
        b.inbound_degree
            .cmp(&a.inbound_degree)
            .then_with(|| a.record_id.cmp(&b.record_id))
    });
    ranked_symbols.truncate(limit);

    Ok(OrientationMap {
        entry_points,
        module_tree,
        top_referenced_symbols: ranked_symbols,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, kind: NodeKind, path: Option<&str>) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            kind,
            path.map(ToOwned::to_owned),
            None,
            Some(id.to_owned()),
            id.to_owned(),
        )
    }

    /// Repository `name` holding the file `file:<name>` at `path`.
    fn repository(name: &str, path: &str) -> Vec<GraphRecord> {
        let file = format!("file:{name}");
        vec![
            node(name, NodeKind::Repository, None),
            node(&file, NodeKind::File, Some(path)),
            GraphRecord::edge(
                EdgeLabel::Contains,
                name.to_owned(),
                file,
                None,
                String::new(),
            ),
        ]
    }

    /// `(repository, symbol count)` of each top-level node.
    fn counts(records: &[GraphRecord]) -> Vec<(Option<String>, usize)> {
        orientation_map(records, None, 10)
            .expect("map")
            .module_tree
            .into_iter()
            .map(|root| (root.repository, root.symbol_count))
            .collect()
    }

    #[test]
    fn a_symbol_without_owner_counts_only_where_its_path_has_one_repository() {
        let mut records = repository("one", "src/lib.rs");
        records.push(node("symbol:a", NodeKind::Symbol, Some("src/lib.rs")));
        assert_eq!(counts(&records), [(Some("one".to_owned()), 1)]);

        records.extend(repository("two", "src/lib.rs"));
        assert_eq!(
            counts(&records),
            [(Some("one".to_owned()), 0), (Some("two".to_owned()), 0)],
            "nothing says which repository has the symbol"
        );
    }

    #[test]
    fn files_without_owner_come_last_in_a_tree_of_their_own() {
        let mut records = vec![
            node("file:legacy", NodeKind::File, Some("src/lib.rs")),
            node("symbol:a", NodeKind::Symbol, Some("src/lib.rs")),
        ];
        records.extend(repository("one", "src/lib.rs"));
        assert_eq!(counts(&records), [(Some("one".to_owned()), 0), (None, 1)]);
    }
}
