//! Makes one record from what the store has.

use std::rc::Rc;

use crate::engine::reader;
use crate::engine::store::ValidTime;
use crate::engine::store::pack::{Mark, Span};
use crate::engine::store::read::Entry;
use crate::ir::{
    CrateAttribution, CrateAttributionReason, CrateAttributionStatus, DependencyDeclarationPayload,
    DeprecationMark, EntryPointKind, EntryPointMark, GraphRecord, IdentitySource,
    LintSuppressionFacts, LintSuppressionScope, NodeKind, Producer, RepositoryIdentityPayload,
    RouteAnnotation, SnapshotHead, SourceSnapshotPayload, SourceSpan, SymbolRole, stable_id,
};
use crate::languages::common::{SYNTAX_ERROR, syntax_error_summary};
use crate::redaction::REDACTION_POLICY_VERSION;
use crate::shared_value::Shared;

/// The languages, as a record names them and as its summary does.
const LANGUAGES: [(&str, &str); 4] = [
    ("rust", "Rust"),
    ("python", "Python"),
    ("typescript", "TypeScript"),
    ("go", "Go"),
];

/// What the records of one file share.
pub struct Home {
    /// The record ID of the repository.
    pub repository: Rc<str>,
    /// The path in the repository.
    pub path: String,
    pub language: String,
    pub package: Option<CrateAttribution>,
    /// What read the file. An older store does not say it.
    pub producer: Option<Shared<Producer>>,
}

impl Home {
    fn spoken(&self) -> &str {
        let found = LANGUAGES.iter().find(|(tag, _)| *tag == self.language);
        found.map_or(self.language.as_str(), |(_, spoken)| spoken)
    }

    /// The record ID of something in this file.
    fn id(&self, kind: &str, parts: &[&str]) -> String {
        let mut all = vec!["node", kind, &self.repository, &self.path];
        all.extend(parts);
        stable_id(&all)
    }

    /// A node that syntax makes.
    fn node(
        &self,
        id: String,
        kind: NodeKind,
        span: Span,
        name: &str,
        summary: String,
    ) -> GraphRecord {
        self.packaged(GraphRecord::syntax_node(
            id,
            kind,
            self.path.clone(),
            place(span),
            name.to_owned(),
            &self.language,
            summary,
        ))
    }

    fn packaged(&self, node: GraphRecord) -> GraphRecord {
        let node = match &self.producer {
            Some(producer) => node.with_producer(producer.clone()),
            None => node,
        };
        match &self.package {
            Some(package) => node.with_crate_attribution(package.clone()),
            None => node,
        }
    }
}

pub fn place(span: Span) -> SourceSpan {
    let whole = |number| usize::try_from(number).unwrap_or(usize::MAX);
    SourceSpan {
        start_byte: whole(span.start_byte),
        end_byte: whole(span.end_byte),
        start_line: whole(span.start_line),
        end_line: whole(span.end_line),
        start_column: span.columns.map(|(start, _)| whole(start)),
        end_column: span.columns.map(|(_, end)| whole(end)),
    }
}

/// What read a file.
pub fn producer(file: &Entry) -> Option<Shared<Producer>> {
    let stamp = file.stored.text("reader")?;
    let at = crate::engine::tools::time(file.since).unwrap_or_default();
    Some(Shared::from(reader::producer(stamp, at)))
}

/// Says from when a record is true, and what says so.
pub fn since(record: GraphRecord, at: ValidTime, source: &str) -> GraphRecord {
    match crate::engine::tools::time(at) {
        Some(at) => record.with_valid_time(at, source),
        None => record,
    }
}

fn role(entry: &Entry) -> Option<SymbolRole> {
    [SymbolRole::Test, SymbolRole::Production]
        .into_iter()
        .find(|role| entry.stored.text("role") == Some(role.as_str()))
}

fn owned(entry: &Entry, name: &str) -> Option<String> {
    entry.stored.text(name).map(str::to_owned)
}

/// The package of a file, or why it has none.
pub fn package(file: &Entry) -> Option<CrateAttribution> {
    use CrateAttributionReason as Reason;
    let reason = file.stored.text("no_package").and_then(|name| {
        [
            Reason::NoEnclosingManifest,
            Reason::VirtualManifestOnly,
            Reason::UnnamedPackage,
            Reason::UnparseableManifest,
            Reason::UnusableManifest,
            Reason::ManifestUnreadable,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == name)
    });
    let package_name = owned(file, "package");
    if package_name.is_none() && reason.is_none() {
        return None;
    }
    Some(CrateAttribution {
        status: if package_name.is_some() {
            CrateAttributionStatus::Attributed
        } else {
            CrateAttributionStatus::Unattributed
        },
        package_name,
        manifest_repo_relative_path: owned(file, "manifest"),
        unattributed_reason: reason,
        crate_paths: file
            .stored
            .text("crate_paths")
            .map_or_else(Vec::new, |paths| paths.lines().map(str::to_owned).collect()),
    })
}

pub fn repository(repo: &Entry, id: &str) -> GraphRecord {
    let name = repo.stored.text("name").unwrap_or_default();
    let node = GraphRecord::node(
        id.to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some(name.to_owned()),
        format!("Repository {name}"),
    );
    let source = [
        IdentitySource::Remote,
        IdentitySource::LocalRootCommit,
        IdentitySource::LocalPath,
        IdentitySource::OperatorOverride,
    ]
    .into_iter()
    .find(|source| repo.stored.text("identity") == Some(source.as_str()));
    let node = match source {
        Some(identity_source) => node.with_repository_identity(RepositoryIdentityPayload {
            identity_source,
            remote_url: owned(repo, "remote"),
            root_commit_sha: owned(repo, "root_commit"),
            canonical_path: None,
            basename: name.to_owned(),
        }),
        None => node,
    };
    let ingested = repo.stored.integer("ingested").map(ValidTime::from_micros);
    match ingested.and_then(crate::engine::tools::time) {
        Some(scanned_at) => node.with_source_snapshot(SourceSnapshotPayload {
            head: owned(repo, "head")
                .map_or(SnapshotHead::NoGit, |sha| SnapshotHead::Commit { sha }),
            dirty: repo.stored.flag("dirty").unwrap_or_default(),
            repository_id: id.to_owned(),
            scanned_at,
        }),
        None => node,
    }
}

pub fn file(home: &Home, file: &Entry, id: &str, span: Option<Span>) -> GraphRecord {
    // The store has the source of each symbol, not of the file.
    let summary = if home.language.is_empty() {
        format!("Cargo manifest {}", home.path)
    } else {
        format!("{} source file {}", home.spoken(), home.path)
    };
    let end = file.stored.integer("end_column").map(u64::try_from);
    let span = span.map(|span| Span {
        columns: end.and_then(Result::ok).map(|end| (0, end)),
        ..span
    });
    let node = GraphRecord::node(
        id.to_owned(),
        NodeKind::File,
        Some(home.path.clone()),
        span.map(place),
        Some(home.path.clone()),
        summary,
    );
    let node = home.packaged(gated(node, file));
    match role(file) {
        Some(role) => node.with_role(role),
        None => node,
    }
}

fn gated(node: GraphRecord, entry: &Entry) -> GraphRecord {
    match entry.stored.text("cfg") {
        Some(gates) => node.with_cfg(gates.split('\n').map(str::to_owned).collect()),
        None => node,
    }
}

/// Which one a symbol is, of several with one name in one file.
fn ordinal(symbol: &Entry) -> u64 {
    let ordinal = symbol.stored.integer("ordinal").unwrap_or_default();
    u64::try_from(ordinal).unwrap_or_default()
}

/// The record ID of a symbol or a module.
pub fn symbol_id(repository: &str, path: &str, symbol: &Entry) -> String {
    let name = symbol.stored.text("name").unwrap_or_default();
    let kind = symbol.stored.text("kind").unwrap_or_default();
    let number = ordinal(symbol).to_string();
    if kind != "module" {
        return stable_id(&["node", "symbol", kind, repository, path, name, &number]);
    }
    let mut parts = vec!["node", "module", repository, path, name];
    if number != "0" {
        parts.push(&number);
    }
    stable_id(&parts)
}

pub fn symbol(home: &Home, symbol: &Entry, id: &str, span: Option<Span>) -> GraphRecord {
    let stored = &symbol.stored;
    let name = stored.text("name").unwrap_or_default();
    let kind = stored.text("kind").unwrap_or_default();
    let is_module = kind == "module";
    let head = format!("{} {kind} {name}", home.spoken());
    let summary = match stored.text("source") {
        Some(source) => format!("{head}\nSource:\n{source}"),
        None => head,
    };
    // Each symbol has a place in its file. Only a damaged store has none.
    let span = span.unwrap_or(Span {
        start_byte: 0,
        end_byte: 0,
        start_line: 1,
        end_line: 1,
        columns: None,
    });
    let mut node = if is_module {
        home.node(id.to_owned(), NodeKind::Module, span, name, summary)
            .with_repeat_ordinal(Some(ordinal(symbol)).filter(|ordinal| *ordinal > 0))
    } else {
        home.packaged(GraphRecord::syntax_symbol(
            id.to_owned(),
            kind,
            home.path.clone(),
            place(span),
            name.to_owned(),
            &home.language,
            ordinal(symbol),
            summary,
        ))
    };
    let deprecated = stored.flag("deprecated") == Some(true);
    let doc = owned(symbol, "doc");
    if doc.is_some() || deprecated {
        node = node.with_redaction_policy_version(REDACTION_POLICY_VERSION);
    }
    node = gated(node, symbol).with_declaration_surface(
        owned(symbol, "visibility"),
        owned(symbol, "signature"),
        doc,
    );
    if let (true, Some(hash)) = (is_module, stored.text("body_hash")) {
        node = node.with_content_signature(format!("blake3:{hash}"));
    }
    if let Some(role) = role(symbol) {
        node = node.with_role(role);
    }
    let entry_point = match stored.text("entry_point") {
        Some("test") => Some(EntryPointKind::Test),
        Some("ffi_export") => Some(EntryPointKind::FfiExport),
        Some("binary_entry") => Some(EntryPointKind::BinaryEntry),
        _ => None,
    };
    if let Some(kind) = entry_point {
        node = node.with_entry_point(EntryPointMark { kind });
    }
    if let Some(routes) = stored.text("routes") {
        let route = |line: &str| {
            let (method, path) = line.split_once(' ')?;
            Some(RouteAnnotation {
                method: method.to_owned(),
                path: path.to_owned(),
            })
        };
        node = node.with_route(routes.lines().filter_map(route).collect());
    }
    if deprecated {
        node = node.with_deprecated(DeprecationMark {
            since: owned(symbol, "deprecated_since"),
            note: owned(symbol, "deprecated_note"),
        });
    }
    match stored.integer("complexity").map(u32::try_from) {
        Some(Ok(complexity)) => node.with_complexity(complexity),
        _ => node,
    }
}

/// The record ID of a dependency that a manifest declares.
pub fn dependency_id(repository: &str, path: &str, dependency: &Entry) -> String {
    let text = |name| dependency.stored.text(name).unwrap_or_default();
    let mut parts = vec!["node", "dependency-declaration", repository, path];
    parts.extend(["package", "kind", "name"].map(text));
    parts.extend(dependency.stored.text("declared_as"));
    stable_id(&parts)
}

pub fn dependency(home: &Home, dependency: &Entry, id: &str) -> GraphRecord {
    let text = |name| dependency.stored.text(name).unwrap_or_default();
    let (package, kind, name) = (text("package"), text("kind"), text("name"));
    let declared_as = dependency.stored.text("declared_as");
    let other_name = declared_as.map_or_else(String::new, |key| format!(" (declared as {key})"));
    let requirement = dependency.stored.text("requirement");
    let resolved = dependency.stored.text("resolved");
    let version = resolved.map_or_else(
        || text("resolution").to_owned(),
        |version| format!("locked {version}"),
    );
    let summary = format!(
        "Cargo dependency {name}{other_name} ({kind}) declared by {package} in {}: \
         requirement {}, {version}",
        home.path,
        requirement.unwrap_or("(no version requirement)"),
    );
    let node = GraphRecord::node(
        id.to_owned(),
        NodeKind::DependencyDeclaration,
        Some(home.path.clone()),
        None,
        Some(name.to_owned()),
        summary,
    );
    home.packaged(node.with_dependency(DependencyDeclarationPayload {
        declaring_package: package.to_owned(),
        dependency_kind: kind.to_owned(),
        declared_as: declared_as.map(str::to_owned),
        declared_requirement: requirement.map(str::to_owned),
        resolved_version: resolved.map(str::to_owned),
        resolution: text("resolution").to_owned(),
    }))
}

/// One import declaration. `ordinal` counts those with this text in the file.
pub fn import(
    home: &Home,
    text: &str,
    span: Span,
    ordinal: u64,
    role: Option<SymbolRole>,
    doc: Option<&str>,
) -> GraphRecord {
    let number = ordinal.to_string();
    let parts = [text, &number];
    let id = home.id("import", if ordinal == 0 { &parts[..1] } else { &parts });
    let summary = format!("{} import {text}", home.spoken());
    let node = home
        .node(id, NodeKind::Import, span, text, summary)
        .with_repeat_ordinal((ordinal > 0).then_some(ordinal));
    let node = match role {
        Some(role) => node.with_role(role),
        None => node,
    };
    match doc {
        Some(doc) => node
            .with_declaration_surface(None, None, Some(doc.to_owned()))
            .with_redaction_policy_version(REDACTION_POLICY_VERSION),
        None => node,
    }
}

/// The kind of a mark in a record ID, and the name that its marks share.
pub fn mark_name(mark: &Mark) -> (&'static str, &str) {
    match mark {
        Mark::Panic { call, .. } => ("panic_risk_site", call),
        Mark::Unsafe { what } => ("unsafe_site", what),
        Mark::Debt { category, .. } => ("debt_marker", category),
        Mark::Lint { scope, .. } => ("lint_suppression", scope),
        Mark::Broken { .. } => ("diagnostic", SYNTAX_ERROR),
    }
}

/// A mark in the code. `ordinal` counts those with this name in the file.
pub fn mark(home: &Home, mark: &Mark, span: Span, ordinal: u64) -> GraphRecord {
    let (kind, name) = mark_name(mark);
    let id = home.id(kind, &[name, &ordinal.to_string()]);
    match mark {
        Mark::Panic { call, test } => {
            let summary = format!("Rust .{call}() panic-risk call site");
            home.node(id, NodeKind::PanicRiskSite, span, call, summary)
                .with_call_context(if *test { "test" } else { "production" })
        }
        Mark::Unsafe { what } => {
            let summary = format!("Rust unsafe {what} site");
            home.node(id, NodeKind::UnsafeSite, span, what, summary)
        }
        Mark::Debt { category, note } => {
            let summary = format!("Rust {} debt-comment marker", category.to_ascii_uppercase());
            home.node(id, NodeKind::DebtMarker, span, category, summary)
                .with_note(note)
                .with_redaction_policy_version(REDACTION_POLICY_VERSION)
        }
        Mark::Broken { places } => {
            let places = usize::try_from(*places).unwrap_or(usize::MAX);
            let summary = syntax_error_summary(places);
            home.node(id, NodeKind::Diagnostic, span, name, summary)
        }
        Mark::Lint {
            scope,
            lints,
            justified,
            inner,
        } => {
            let known = [
                LintSuppressionScope::Item,
                LintSuppressionScope::Module,
                LintSuppressionScope::Crate,
            ];
            let found = known.into_iter().find(|known| known.as_str() == scope);
            let summary = format!("Rust #[allow(...)] lint suppression ({scope} scope)");
            home.node(id, NodeKind::LintSuppression, span, scope, summary)
                .with_lint_suppression(LintSuppressionFacts {
                    lints: lints.clone(),
                    scope: found.unwrap_or(LintSuppressionScope::Item),
                    has_justification: *justified,
                    is_inner: *inner,
                })
        }
    }
}

/// What kind of name a file uses and the repository does not define.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Unknown {
    Function,
    TraitMethod,
    Macro,
}

/// The marker of an unknown name. Each use of a macro has a marker of its own,
/// so `ordinal` counts them.
pub fn unknown(home: &Home, unknown: Unknown, name: &str, span: Span, ordinal: u64) -> GraphRecord {
    let kind = NodeKind::Diagnostic;
    match unknown {
        Unknown::Function => {
            let id = home.id("diagnostic", &["unresolved-call", name]);
            let summary = format!("unresolved call target {name} (no in-repo definition)");
            home.node(id, kind, span, name, summary)
        }
        Unknown::TraitMethod => {
            let (owner, method) = name.rsplit_once("::").unwrap_or(("", name));
            let id = home.id("diagnostic", &["unresolved-dispatch", owner, method]);
            let summary =
                format!("unresolved trait-dispatch target {name} (no in-crate implementor method)");
            let name = format!("unresolved_dispatch: {name}");
            home.node(id, kind, span, &name, summary)
        }
        Unknown::Macro => {
            let id = home.id("diagnostic", &[name, &ordinal.to_string()]);
            let summary = format!("unsupported macro invocation {name}");
            home.node(id, kind, span, name, summary)
        }
    }
}
