//! Operator scan scope: the `[scan] include` / `exclude` pins in `egregore.toml`.
//!
//! Reserved by issue #99; consumed since the dogfooding follow-up to #532.
//!
//! A repository often tracks source that is not part of the project an agent
//! is orienting in: test fixtures that are whole toy crates, evaluation corpora
//! that copy real modules, vendored trees. Indexing them doubles symbol hits
//! and pollutes every structural lane. The scope pins let the operator say,
//! in the checked-in config, which repo-relative paths are in scope.
//!
//! Semantics, applied identically by every path that enumerates source:
//! working-tree discovery (`eg scan`, `refresh`, `init`, `verify-scan`, the
//! incremental cache) and Git history replay (`eg scan-history`):
//!
//! * Patterns are globs over the repo-relative, `/`-separated path. `*` and
//!   `?` never cross a `/`; `**` matches any number of directories.
//! * A path is in scope when it matches at least one `include` pattern (or no
//!   `include` is pinned) and matches no `exclude` pattern. Exclude wins.
//! * An out-of-scope file is not walked at all, exactly like a file under
//!   `target/` or `.git/`: it never enters the coverage tally either.
//!
//! The scope is process-wide: the CLI resolves it once from the discovered
//! config ([`set_process_scope`]); library callers that never set it scan
//! unscoped, as before.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};

/// A compiled scan scope. [`ScanScope::default`] admits every path.
#[derive(Debug, Clone, Default)]
pub struct ScanScope {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
    /// The `exclude` patterns of the form `<dir glob>/**`, as `<dir glob>`:
    /// a directory matching one has every path below it excluded, so a
    /// filesystem walk can prune it without reading it.
    excluded_dirs: Option<GlobSet>,
}

/// A scope pattern that is not a valid glob.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid scan scope pattern {pattern:?}: {reason}")]
pub struct ScopePatternError {
    /// The pattern as written in the config.
    pub pattern: String,
    /// Why the glob compiler rejected it.
    pub reason: String,
}

impl ScanScope {
    /// Compiles a scope from the config's `include` / `exclude` pins.
    ///
    /// `include: None` admits every path; `include: Some(&[])` admits none
    /// (an explicitly empty allow-list). `exclude` empty or `None` excludes
    /// nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ScopePatternError`] for the first pattern that is not a valid
    /// glob.
    pub fn new(
        include: Option<&[String]>,
        exclude: Option<&[String]>,
    ) -> Result<Self, ScopePatternError> {
        let exclude = exclude.filter(|patterns| !patterns.is_empty());
        let dir_patterns: Vec<String> = exclude
            .unwrap_or_default()
            .iter()
            .filter_map(|pattern| pattern.strip_suffix("/**"))
            .filter(|dir| !dir.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(Self {
            include: include.map(compile).transpose()?,
            exclude: exclude.map(compile).transpose()?,
            excluded_dirs: if dir_patterns.is_empty() {
                None
            } else {
                Some(compile(&dir_patterns)?)
            },
        })
    }

    /// `true` when this scope admits every path (no pins).
    #[must_use]
    pub const fn is_unscoped(&self) -> bool {
        self.include.is_none() && self.exclude.is_none()
    }

    /// `true` when the repo-relative, `/`-separated `path` is in scope.
    #[must_use]
    pub fn admits(&self, repo_relative_path: &str) -> bool {
        let included = self
            .include
            .as_ref()
            .is_none_or(|set| set.is_match(repo_relative_path));
        included
            && !self
                .exclude
                .as_ref()
                .is_some_and(|set| set.is_match(repo_relative_path))
    }
}

impl ScanScope {
    /// `true` when every path below the repo-relative directory `dir` is
    /// excluded (an `exclude` pattern `<glob>/**` whose `<glob>` matches
    /// `dir`), so a filesystem walk may skip reading it. Conservative: `false`
    /// whenever that cannot be proven from the patterns' shape.
    #[must_use]
    pub fn excludes_dir(&self, dir: &str) -> bool {
        self.excluded_dirs
            .as_ref()
            .is_some_and(|set| set.is_match(dir))
    }
}

/// Checks that every pattern compiles, for config validation.
///
/// # Errors
///
/// Returns [`ScopePatternError`] for the first invalid pattern.
pub fn validate_patterns(patterns: &[String]) -> Result<(), ScopePatternError> {
    compile(patterns).map(|_| ())
}

fn glob(pattern: &str) -> Result<Glob, ScopePatternError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|error| ScopePatternError {
            pattern: pattern.to_owned(),
            reason: error.kind().to_string(),
        })
}

fn compile(patterns: &[String]) -> Result<GlobSet, ScopePatternError> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(glob(pattern)?);
    }
    builder.build().map_err(|error| ScopePatternError {
        pattern: patterns.join(", "),
        reason: error.kind().to_string(),
    })
}

static PROCESS_SCOPE: OnceLock<ScanScope> = OnceLock::new();

/// Whether any source walk in this process has left a path out of scope.
static EXCLUDED_ANY: AtomicBool = AtomicBool::new(false);

/// Records that a source walk left a path (or a whole directory) out of scope,
/// so the CLI can say a graph is scoped only when the scope changed it.
pub fn record_exclusion() {
    EXCLUDED_ANY.store(true, Ordering::Relaxed);
}

/// `true` once any source walk in this process excluded a path.
#[must_use]
pub fn excluded_any() -> bool {
    EXCLUDED_ANY.load(Ordering::Relaxed)
}

/// Sets the scope every source enumeration in this process honors. The first
/// call wins; later calls are ignored (the CLI resolves config once).
pub fn set_process_scope(scope: ScanScope) {
    let _ = PROCESS_SCOPE.set(scope);
}

/// The process-wide scope: what [`set_process_scope`] set, else unscoped.
#[must_use]
pub fn current() -> &'static ScanScope {
    static UNSCOPED: ScanScope = ScanScope {
        include: None,
        exclude: None,
        excluded_dirs: None,
    };
    PROCESS_SCOPE.get().unwrap_or(&UNSCOPED)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn no_pins_admit_everything() {
        let scope = ScanScope::new(None, None).expect("scope");
        assert!(scope.is_unscoped());
        assert!(scope.admits("src/lib.rs"));
        assert!(scope.admits("corpus/x/src/lib.rs"));
    }

    #[test]
    fn exclude_double_star_drops_a_whole_subtree() {
        let exclude = strings(&["corpus/**", "tests/fixtures/**"]);
        let scope = ScanScope::new(None, Some(&exclude)).expect("scope");
        assert!(!scope.is_unscoped());
        assert!(scope.admits("src/lib.rs"));
        assert!(scope.admits("tests/integration/main.rs"));
        assert!(!scope.admits("corpus/accuracy/src/lib.rs"));
        assert!(!scope.admits("tests/fixtures/rust_basic/src/lib.rs"));
        // A sibling that merely shares the prefix text stays in scope.
        assert!(scope.admits("corpus_tools/lib.rs"));
    }

    #[test]
    fn single_star_does_not_cross_directories() {
        let exclude = strings(&["src/*.rs"]);
        let scope = ScanScope::new(None, Some(&exclude)).expect("scope");
        assert!(!scope.admits("src/lib.rs"));
        assert!(scope.admits("src/cli/mod.rs"));
    }

    #[test]
    fn include_restricts_and_exclude_wins() {
        let include = strings(&["src/**"]);
        let exclude = strings(&["src/generated/**"]);
        let scope = ScanScope::new(Some(&include), Some(&exclude)).expect("scope");
        assert!(scope.admits("src/lib.rs"));
        assert!(!scope.admits("build.rs"));
        assert!(!scope.admits("src/generated/out.rs"));
    }

    #[test]
    fn explicitly_empty_include_admits_nothing_and_empty_exclude_is_no_op() {
        let empty: Vec<String> = Vec::new();
        let scope = ScanScope::new(Some(&empty), Some(&empty)).expect("scope");
        assert!(!scope.admits("src/lib.rs"));
        let scope = ScanScope::new(None, Some(&empty)).expect("scope");
        assert!(scope.is_unscoped());
    }

    #[test]
    fn only_double_star_excludes_prune_whole_directories() {
        let exclude = strings(&["vendor/**", "tests/fixtures/**", "src/*.rs", "**/gen/**"]);
        let scope = ScanScope::new(None, Some(&exclude)).expect("scope");
        assert!(scope.excludes_dir("vendor"));
        assert!(scope.excludes_dir("tests/fixtures"));
        assert!(scope.excludes_dir("a/b/gen"));
        assert!(!scope.excludes_dir("tests"));
        assert!(!scope.excludes_dir("src"));
        assert!(!scope.excludes_dir("vendor_tools"));
        assert!(!ScanScope::default().excludes_dir("vendor"));
    }

    #[test]
    fn invalid_pattern_is_rejected_with_the_pattern_named() {
        let error = validate_patterns(&strings(&["src/**", "a[b"])).expect_err("invalid");
        assert_eq!(error.pattern, "a[b");
    }
}
