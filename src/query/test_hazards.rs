//! `eg query test-hazards`: which tests can reach a source of flakiness.
//!
//! A test that reads the clock, sleeps, draws a random value, opens a socket,
//! changes the process environment or starts a child process can pass and fail
//! on the same commit. The line that does so is often not in the test but some
//! calls below it, in production code that nobody thinks of as nondeterministic.
//!
//! [`effects`](super::effects) already proves which functions call such APIs,
//! and the call graph knows what each test runs. This lane joins them, in both
//! directions:
//!
//! - `tests`: per test, each hazard it reaches, with the nearest call and one
//!   shortest call chain to it;
//! - `sources`: per hazardous call, how many tests reach it. Injecting one
//!   clock there settles all of them.
//!
//! A test is a Rust function the extractor marked as a test-harness entry point
//! (`#[test]`, `#[tokio::test]`, `#[bench]`, ...); test helpers are walked
//! through, never listed as tests.
//!
//! Files are deliberately not a hazard: most tests write to a temporary
//! directory of their own. `eg query effects --from` answers that question.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use super::effects::{
    EffectKind, EffectRow, EffectRule, EffectsError, EffectsOptions, EffectsReport, effects,
};
use super::panic_reach::{PanicWitnessStep, ReachGraph, walk, witness_chain};
use super::who_imports::{is_segment_prefix, parse_query_path};
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{CallResolution, EntryPointKind, GraphRecord, NodeKind, SourceSpan};

/// Default `--limit` for `eg query test-hazards`.
pub const TEST_HAZARDS_DEFAULT_LIMIT: usize = 50;

/// Maximum accepted `--limit` for `eg query test-hazards`.
pub const TEST_HAZARDS_MAX_LIMIT: usize = 5000;

/// Default `--max-depth` of the walk from each test.
pub const TEST_HAZARDS_DEFAULT_MAX_DEPTH: usize = 12;

/// Maximum accepted `--max-depth` of the walk from each test.
pub const TEST_HAZARDS_MAX_DEPTH: usize = 32;

/// The lane's standing disclaimer, carried on every answer.
pub const TEST_HAZARDS_DISCLAIMER: &str = "Leads, not proof: a row says a call path exists in \
     the parsed call graph from a Rust test to a cataloged API, not that the test is flaky (it \
     may pin the value, or never assert on it). A test without a row is not proven \
     deterministic: calls inside macro arguments (`assert_eq!(f(), ..)`), method calls the \
     resolver could not bind, hash iteration order, shared files, thread scheduling and what a \
     child process does are outside this lane; name a dependency's entry points with --also.";

const TEST_ORDER: &str = "distinct hazards desc, nearest hop asc, repo_relative_path asc, \
     test start asc, symbol_name asc, record_id asc";

const SOURCE_ORDER: &str = "test_count desc, hazard (env_write, network, sleep, random, clock, \
     env_read, process), repo_relative_path asc, function start asc, symbol_name asc, api asc, \
     record_id asc";

/// Why a test's outcome can depend on more than its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TestHazard {
    /// Changes the environment or working directory, which every test in the
    /// process shares.
    EnvWrite,
    /// Opens or listens on a socket: the port can be taken, the peer slow.
    Network,
    /// Waits for a fixed time and hopes that it was enough.
    Sleep,
    /// Draws a random value.
    Random,
    /// Reads a clock.
    Clock,
    /// Reads the environment or the working directory.
    EnvRead,
    /// Starts a child process: load-dependent timing, and nothing the child
    /// does is visible to this lane.
    Process,
}

impl TestHazard {
    /// Every hazard, in answer order.
    pub const ALL: [Self; 7] = [
        Self::EnvWrite,
        Self::Network,
        Self::Sleep,
        Self::Random,
        Self::Clock,
        Self::EnvRead,
        Self::Process,
    ];

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EnvWrite => "env_write",
            Self::Network => "network",
            Self::Sleep => "sleep",
            Self::Random => "random",
            Self::Clock => "clock",
            Self::EnvRead => "env_read",
            Self::Process => "process",
        }
    }

    /// Entry points of this hazard that the `effects` catalog does not hold.
    const fn extra_apis(self) -> &'static [&'static str] {
        match self {
            Self::Sleep => &[
                "async_std::task::sleep",
                "std::thread::park_timeout",
                "std::thread::sleep",
                "tokio::time::sleep",
                "tokio::time::sleep_until",
            ],
            Self::Random => &[
                "rand::random",
                "rand::rng",
                "rand::thread_rng",
                "uuid::Uuid::new_v4",
            ],
            Self::Clock => &[
                "chrono::Local::now",
                "chrono::Utc::now",
                "tokio::time::Instant::now",
            ],
            Self::Process => &["assert_cmd::Command::cargo_bin", "assert_cmd::Command::new"],
            Self::EnvWrite | Self::Network | Self::EnvRead => &[],
        }
    }

    /// The hazard of an API in the built-in catalogs, or `None` when it is no
    /// hazard to a test (files, process exit) or unknown.
    fn of_api(api: &str) -> Option<Self> {
        let extra = Self::ALL
            .into_iter()
            .find(|hazard| hazard.extra_apis().contains(&api));
        extra.or_else(|| match EffectKind::of_path(api)? {
            EffectKind::Process => Some(Self::Process),
            EffectKind::Network => Some(Self::Network),
            EffectKind::Clock => Some(Self::Clock),
            EffectKind::Env => Some(
                if ["::set_var", "::remove_var", "::set_current_dir"]
                    .iter()
                    .any(|name| api.ends_with(name))
                {
                    Self::EnvWrite
                } else {
                    Self::EnvRead
                },
            ),
            EffectKind::FsWrite | EffectKind::FsRead | EffectKind::Exit => None,
        })
    }
}

/// A caller-supplied `HAZARD=PATH` rule: every call at or below `PATH` is a
/// `HAZARD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestHazardRule {
    hazard: TestHazard,
    path: String,
}

impl TestHazardRule {
    /// Parses `random=fastrand` or `clock=time::OffsetDateTime::now_utc`.
    ///
    /// # Errors
    ///
    /// A message naming the accepted shape, for a missing `=`, an unknown
    /// hazard or a malformed path.
    pub fn parse(text: &str) -> Result<Self, String> {
        let shape = || {
            format!(
                "expected HAZARD=PATH with HAZARD one of {} and PATH like fastrand or \
                 time::OffsetDateTime::now_utc",
                TestHazard::ALL.map(TestHazard::as_str).join(", ")
            )
        };
        let (hazard, path) = text.split_once('=').ok_or_else(shape)?;
        let hazard = TestHazard::ALL
            .into_iter()
            .find(|h| h.as_str() == hazard)
            .ok_or_else(shape)?;
        parse_query_path(path).map_err(|_| shape())?;
        Ok(Self {
            hazard,
            path: path.to_owned(),
        })
    }

    fn matches(&self, api: &str) -> bool {
        let rule: Vec<&str> = self.path.split("::").collect();
        let api: Vec<&str> = api.split("::").collect();
        is_segment_prefix(&rule, &api)
    }
}

/// Options for [`test_hazards`].
#[derive(Debug, Clone, Copy)]
pub struct TestHazardsOptions<'a> {
    /// Restrict tests and the functions they reach to one repository record ID.
    pub repo: Option<&'a str>,
    /// Hazards to report; empty means all.
    pub hazards: &'a [TestHazard],
    /// Extra entry points, tried after the catalog.
    pub also: &'a [TestHazardRule],
    /// Keep only tests under this repo-relative path prefix.
    pub under: Option<&'a str>,
    /// Keep one test: its record ID, its name, or the end of its name as the
    /// test harness prints it.
    pub test: Option<&'a str>,
    /// Hop bound of the walk from each test; 0 reads only its own body.
    pub max_depth: usize,
    /// Let the walk follow `ambiguous` `CALLS` edges too.
    pub include_ambiguous: bool,
    /// Maximum rows returned in each of `tests` and `sources`.
    pub limit: usize,
}

impl Default for TestHazardsOptions<'_> {
    fn default() -> Self {
        Self {
            repo: None,
            hazards: &[],
            also: &[],
            under: None,
            test: None,
            max_depth: TEST_HAZARDS_DEFAULT_MAX_DEPTH,
            include_ambiguous: false,
            limit: TEST_HAZARDS_DEFAULT_LIMIT,
        }
    }
}

/// One function calling one hazardous API.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct HazardCall {
    /// Hazard (see [`TestHazard`]).
    pub hazard: &'static str,
    /// Full path of the API, after reading through the file's imports.
    pub api: String,
    /// `catalog`, or `also` for a caller-supplied rule.
    pub matched_by: &'static str,
    /// Record ID of the calling function.
    pub record_id: String,
    /// Qualified name of the calling function.
    pub symbol_name: String,
    /// `production` or `test`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the calling function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// The call itself, when the graph places it in this function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_span: Option<SourceSpan>,
    /// Why `call_span` is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_span_absent_reason: Option<&'static str>,
    /// Record ID of the `CALLS` edge behind the call.
    pub call_edge_record_id: String,
}

/// A hazardous call and how many tests reach it.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct HazardSource {
    /// The call.
    #[serde(flatten)]
    pub call: HazardCall,
    /// Tests in scope that reach it.
    pub test_count: usize,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// One hazard of one test.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ReachedHazard {
    /// The nearest call with this hazard.
    pub nearest: HazardCall,
    /// Hazardous calls of this kind the test reaches, the nearest included.
    pub source_count: usize,
    /// Calls between the test and `nearest`; 0 is the test's own body.
    pub hop: usize,
    /// `resolved` when every witness edge is resolved, else `ambiguous`.
    pub path_resolution: &'static str,
    /// Shortest call chain, the test first.
    pub witness: Vec<PanicWitnessStep>,
}

/// One test that reaches at least one hazard.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TestHazardRow {
    /// Record ID of the test.
    pub record_id: String,
    /// Qualified name of the test.
    pub symbol_name: String,
    /// Repository-relative file.
    pub repo_relative_path: String,
    /// Span of the test.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// The hazards it reaches, one entry per hazard, in hazard order.
    pub hazards: Vec<ReachedHazard>,
    /// Whether `max_depth` cut callees off: counts are then lower bounds.
    pub depth_capped: bool,
    /// Owning repository record ID, when attributable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
}

/// Deterministic test-hazards report.
#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TestHazardsReport {
    /// Documented order of `tests`.
    pub test_order: &'static str,
    /// Documented order of `sources`.
    pub source_order: &'static str,
    /// Edges the walk followed.
    pub traversal: &'static str,
    /// Hop bound of the walk.
    pub max_depth: usize,
    /// Tests in scope.
    pub test_count: usize,
    /// Tests in scope that reach a hazard.
    pub exposed_test_count: usize,
    /// Tests in scope whose walk `max_depth` cut off.
    pub depth_capped_test_count: usize,
    /// Exposed tests per hazard; hazards no test reaches are left out.
    pub hazard_test_counts: BTreeMap<&'static str, usize>,
    /// Hazardous calls that a test in scope reaches.
    pub source_count: usize,
    /// Calls in the repository that `eg query effects` could not prove (file
    /// calls included): each may hide a hazard.
    pub unproven_call_count: usize,
    /// The limit applied to `tests` and to `sources`.
    pub limit: usize,
    /// Whether `tests` was cut at `limit`.
    pub tests_truncated: bool,
    /// Whether `sources` was cut at `limit`.
    pub sources_truncated: bool,
    /// Hazardous calls, the one that most tests reach first.
    pub sources: Vec<HazardSource>,
    /// Exposed tests.
    pub tests: Vec<TestHazardRow>,
    /// Corpus read: always `head_anchored` (a plain scan is its own HEAD).
    pub corpus_mode: &'static str,
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
}

/// Typed absences of the test-hazards lane.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum TestHazardsError {
    /// The graph holds no Rust test in scope.
    #[error("no Rust test in scope")]
    NoTests,
    /// `under` matches no test's file.
    #[error("no Rust test under '{prefix}'")]
    ScopeNotFound {
        /// The prefix searched.
        prefix: String,
    },
    /// `test` names no live test.
    #[error("no live Rust test named '{handle}'")]
    TestNotFound {
        /// The handle searched.
        handle: String,
    },
    /// `test` names several live tests.
    #[error("'{handle}' names {} tests; pass one record ID", candidates.len())]
    AmbiguousTest {
        /// The handle searched.
        handle: String,
        /// Record IDs of every match, sorted.
        candidates: Vec<String>,
    },
    /// Tests are in scope and none reaches a matching hazard.
    #[error(
        "none of {test_count} test(s) reaches a matching hazard ({unproven_call_count} unproven \
         call(s); {depth_capped_test_count} walk(s) stopped at --max-depth){}",
        if *.ambiguous_calls_followed {
            ""
        } else {
            "; ambiguous calls were not followed, --include-ambiguous does"
        }
    )]
    NoHazards {
        /// Tests in scope.
        test_count: usize,
        /// See [`TestHazardsReport::unproven_call_count`].
        unproven_call_count: usize,
        /// See [`TestHazardsReport::depth_capped_test_count`].
        depth_capped_test_count: usize,
        /// Whether the walk followed `ambiguous` edges.
        ambiguous_calls_followed: bool,
    },
}

impl TestHazardsError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoTests => "no_tests",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::TestNotFound { .. } => "no_match",
            Self::AmbiguousTest { .. } => "ambiguous_symbol",
            Self::NoHazards { .. } => "no_hazards",
        }
    }

    /// Process exit code: 1 when the caller must choose, 2 for an absence.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::AmbiguousTest { .. } => 1,
            Self::NoTests
            | Self::ScopeNotFound { .. }
            | Self::TestNotFound { .. }
            | Self::NoHazards { .. } => 2,
        }
    }
}

/// Lists the tests that reach a source of flakiness, and those sources.
///
/// Strictly read-only and deterministic: the answer depends only on record
/// content, never on record order or wall-clock time.
///
/// # Errors
///
/// [`TestHazardsError`] for each typed absence, and for a `test` name that
/// several tests share.
pub fn test_hazards(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &TestHazardsOptions<'_>,
) -> Result<TestHazardsReport, TestHazardsError> {
    let graph = ReachGraph::new(records, index);
    let tests = tests_in_scope(&graph, index, options)?;
    let (sources, unproven_call_count) = hazard_sources(records, index, options);
    let outbound = graph.outbound(records, options.include_ambiguous);

    let mut depth_capped_test_count = 0;
    let mut hazard_test_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut reaching_tests: BTreeMap<SourceId<'_>, usize> = BTreeMap::new();
    let mut rows: Vec<TestHazardRow> = Vec::new();
    for test in &tests {
        let walk = walk(test.id, &outbound, options.max_depth);
        depth_capped_test_count += usize::from(walk.depth_capped);

        // Every source the test reaches, nearest first within each hazard.
        let mut reached: BTreeMap<TestHazard, Vec<(usize, &Source)>> = BTreeMap::new();
        for (function, (hop, _)) in &walk.visited {
            for source in sources.get(*function).into_iter().flatten() {
                *reaching_tests.entry(source.id()).or_default() += 1;
                reached
                    .entry(source.hazard)
                    .or_default()
                    .push((*hop, source));
            }
        }
        let hazards: Vec<ReachedHazard> = reached
            .into_values()
            .filter_map(|calls| {
                let source_count = calls.len();
                let (hop, source) = calls
                    .into_iter()
                    .min_by(|(a_hop, a), (b_hop, b)| (a_hop, a.key()).cmp(&(b_hop, b.key())))?;
                let witness = witness_chain(&source.call.record_id, &walk.visited, &graph.nodes);
                let ambiguous = Some(CallResolution::Ambiguous.as_str());
                Some(ReachedHazard {
                    nearest: source.call.clone(),
                    source_count,
                    hop,
                    path_resolution: if witness.iter().any(|s| s.via_resolution == ambiguous) {
                        "ambiguous"
                    } else {
                        "resolved"
                    },
                    witness,
                })
            })
            .collect();
        if hazards.is_empty() {
            continue;
        }
        for hazard in &hazards {
            *hazard_test_counts.entry(hazard.nearest.hazard).or_default() += 1;
        }
        rows.push(TestHazardRow {
            record_id: test.id.to_owned(),
            symbol_name: test.name.to_owned(),
            repo_relative_path: test.path.to_owned(),
            span: test.span,
            hazards,
            depth_capped: walk.depth_capped,
            repository_id: index.owner_of(test.id).map(str::to_owned),
        });
    }
    if rows.is_empty() {
        return Err(TestHazardsError::NoHazards {
            test_count: tests.len(),
            unproven_call_count,
            depth_capped_test_count,
            ambiguous_calls_followed: options.include_ambiguous,
        });
    }

    rows.sort_by(|a, b| test_key(a).cmp(&test_key(b)));
    let mut ranked: Vec<(&Source, usize)> = sources
        .values()
        .flatten()
        .filter_map(|source| Some((source, *reaching_tests.get(&source.id())?)))
        .collect();
    ranked.sort_by(|(a, a_tests), (b, b_tests)| {
        (Reverse(a_tests), a.hazard, a.key()).cmp(&(Reverse(b_tests), b.hazard, b.key()))
    });
    let (exposed_test_count, source_count) = (rows.len(), ranked.len());
    rows.truncate(options.limit);
    ranked.truncate(options.limit);
    Ok(TestHazardsReport {
        test_order: TEST_ORDER,
        source_order: SOURCE_ORDER,
        traversal: if options.include_ambiguous {
            "outbound CALLS, resolved and ambiguous"
        } else {
            "outbound CALLS, resolved only"
        },
        max_depth: options.max_depth,
        test_count: tests.len(),
        exposed_test_count,
        depth_capped_test_count,
        hazard_test_counts,
        source_count,
        unproven_call_count,
        limit: options.limit,
        tests_truncated: exposed_test_count > rows.len(),
        sources_truncated: source_count > ranked.len(),
        sources: ranked
            .into_iter()
            .map(|(source, test_count)| HazardSource {
                call: source.call.clone(),
                test_count,
                repository_id: index.owner_of(&source.call.record_id).map(str::to_owned),
            })
            .collect(),
        tests: rows,
        corpus_mode: "head_anchored",
        disclaimer: TEST_HAZARDS_DISCLAIMER,
    })
}

/// The facts read off one Rust test.
struct Test<'a> {
    id: &'a str,
    name: &'a str,
    path: &'a str,
    span: Option<SourceSpan>,
}

impl<'a> Test<'a> {
    fn read(id: &'a str, record: &'a GraphRecord) -> Option<Self> {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            name: Some(name),
            repo_relative_path: Some(path),
            language: Some(language),
            span,
            entry_point: Some(entry_point),
            ..
        } = record
        else {
            return None;
        };
        (language == "rust" && entry_point.kind == EntryPointKind::Test).then_some(Self {
            id,
            name,
            path,
            span: *span,
        })
    }

    /// Whether the test harness could print `handle` for this test.
    ///
    /// The harness names modules from its crate root. The graph's name starts
    /// at `src/`, which can be further out, and leaves out the file of a test
    /// under `tests/`, so what the name lacks is read off the path.
    fn is_printed_as(&self, handle: &str) -> bool {
        if ends_with_path(self.name, handle) {
            return true;
        }
        let module = self.path.strip_suffix(".rs").unwrap_or(self.path);
        let module = module.strip_suffix("/mod").unwrap_or(module);
        handle
            .strip_suffix(self.name)
            .and_then(|head| head.strip_suffix("::"))
            .is_some_and(|head| ends_with_path(&module.replace('/', "::"), head))
    }
}

/// Whether `path` ends in the whole segments of `tail`.
fn ends_with_path(path: &str, tail: &str) -> bool {
    !tail.is_empty()
        && path
            .strip_suffix(tail)
            .is_some_and(|head| head.is_empty() || head.ends_with("::"))
}

/// The live tests `options` selects, in record-ID order.
fn tests_in_scope<'a>(
    graph: &ReachGraph<'a, '_>,
    index: &RepositoryIndex,
    options: &TestHazardsOptions<'_>,
) -> Result<Vec<Test<'a>>, TestHazardsError> {
    let mut tests: Vec<Test<'a>> = graph
        .nodes
        .iter()
        .filter(|(id, _)| {
            options
                .repo
                .is_none_or(|repo| index.owner_of(id) == Some(repo))
        })
        .filter_map(|(id, record)| Test::read(id, record))
        .collect();
    if tests.is_empty() {
        return Err(TestHazardsError::NoTests);
    }
    if let Some(prefix) = options.under {
        tests.retain(|test| path_is_under_prefix(test.path, prefix));
        if tests.is_empty() {
            return Err(TestHazardsError::ScopeNotFound {
                prefix: prefix.to_owned(),
            });
        }
    }
    let Some(handle) = options.test else {
        return Ok(tests);
    };
    // An exact name wins over the end of a longer one.
    let exact = |test: &Test<'_>| test.id == handle || test.name == handle;
    if tests.iter().any(exact) {
        tests.retain(exact);
    } else {
        tests.retain(|test| test.is_printed_as(handle));
    }
    match tests.len() {
        0 => Err(TestHazardsError::TestNotFound {
            handle: handle.to_owned(),
        }),
        1 => Ok(tests),
        _ => Err(TestHazardsError::AmbiguousTest {
            handle: handle.to_owned(),
            candidates: tests.iter().map(|test| test.id.to_owned()).collect(),
        }),
    }
}

/// One hazardous call.
struct Source {
    hazard: TestHazard,
    call: HazardCall,
}

/// What makes two calls one source: the function and the API.
type SourceId<'a> = (&'a str, &'a str);

type SourceKey<'a> = (&'a str, Option<usize>, &'a str, &'a str, &'a str);

impl Source {
    fn id(&self) -> SourceId<'_> {
        (&self.call.record_id, &self.call.api)
    }

    /// Position among calls of one hazard.
    fn key(&self) -> SourceKey<'_> {
        (
            &self.call.repo_relative_path,
            self.call.span.map(|span| span.start_byte),
            &self.call.symbol_name,
            &self.call.api,
            &self.call.record_id,
        )
    }
}

/// Every selected hazardous call by calling function, and how many calls the
/// `effects` lane could not prove.
fn hazard_sources(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &TestHazardsOptions<'_>,
) -> (BTreeMap<String, Vec<Source>>, usize) {
    // `effects` keeps the calls it can name; which hazard each is gets decided
    // here, so the effect kind of these rules carries no meaning.
    let rules: Vec<EffectRule> = TestHazard::ALL
        .into_iter()
        .flat_map(|hazard| hazard.extra_apis().iter().map(|api| *api as &str))
        .chain(options.also.iter().map(|rule| rule.path.as_str()))
        .filter_map(|path| EffectRule::parse(&format!("clock={path}")).ok())
        .collect();
    let answer = effects(
        records,
        index,
        &EffectsOptions {
            repo: options.repo,
            also: &rules,
            include_tests: true,
            limit: usize::MAX,
            ..EffectsOptions::default()
        },
    );
    let (rows, unproven) = match answer {
        Ok(EffectsReport {
            rows,
            unproven_call_count,
            ..
        }) => (rows, unproven_call_count),
        Err(EffectsError::NoEffects {
            unproven_call_count,
            ..
        }) => (Vec::new(), unproven_call_count),
        Err(_) => (Vec::new(), 0),
    };
    let mut sources: BTreeMap<String, Vec<Source>> = BTreeMap::new();
    for row in rows {
        let Some((hazard, matched_by)) = classify(&row.api, options.also) else {
            continue;
        };
        if !options.hazards.is_empty() && !options.hazards.contains(&hazard) {
            continue;
        }
        let of_function = sources.entry(row.record_id.clone()).or_default();
        // Two spellings of one API are two effect rows and one source.
        match of_function
            .iter_mut()
            .find(|source| source.call.api == row.api)
        {
            Some(known) if known.call.call_span.is_none() && row.call_span.is_some() => {
                known.call = hazard_call(hazard, matched_by, row);
            }
            Some(_) => {}
            None => of_function.push(Source {
                hazard,
                call: hazard_call(hazard, matched_by, row),
            }),
        }
    }
    (sources, unproven)
}

fn classify(api: &str, also: &[TestHazardRule]) -> Option<(TestHazard, &'static str)> {
    TestHazard::of_api(api)
        .map(|hazard| (hazard, "catalog"))
        .or_else(|| {
            also.iter()
                .find(|rule| rule.matches(api))
                .map(|rule| (rule.hazard, "also"))
        })
}

fn hazard_call(hazard: TestHazard, matched_by: &'static str, row: EffectRow) -> HazardCall {
    HazardCall {
        hazard: hazard.as_str(),
        api: row.api,
        matched_by,
        record_id: row.record_id,
        symbol_name: row.symbol_name,
        role: row.role,
        repo_relative_path: row.repo_relative_path,
        span: row.span,
        call_span: row.call_span,
        call_span_absent_reason: row.call_span_absent_reason,
        call_edge_record_id: row.call_edge_record_id,
    }
}

type TestKey<'a> = (
    Reverse<usize>,
    Option<usize>,
    &'a str,
    Option<usize>,
    &'a str,
    &'a str,
);

fn test_key(row: &TestHazardRow) -> TestKey<'_> {
    (
        Reverse(row.hazards.len()),
        row.hazards.iter().map(|hazard| hazard.hop).min(),
        &row.repo_relative_path,
        row.span.map(|span| span.start_byte),
        &row.symbol_name,
        &row.record_id,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn no_api_has_two_hazards_and_no_extra_repeats_the_effects_catalog() {
        let mut seen = BTreeSet::new();
        for hazard in TestHazard::ALL {
            for api in hazard.extra_apis() {
                assert!(seen.insert(*api), "{api} is cataloged twice");
                assert!(EffectKind::of_path(api).is_none(), "{api} is an effect");
                assert_eq!(TestHazard::of_api(api), Some(hazard));
                assert!(EffectRule::parse(&format!("clock={api}")).is_ok());
            }
        }
    }

    #[test]
    fn environment_writes_are_told_apart_from_reads() {
        for (api, hazard) in [
            ("std::env::set_var", Some(TestHazard::EnvWrite)),
            ("std::env::remove_var", Some(TestHazard::EnvWrite)),
            ("std::env::set_current_dir", Some(TestHazard::EnvWrite)),
            ("std::env::var", Some(TestHazard::EnvRead)),
            ("std::env::current_dir", Some(TestHazard::EnvRead)),
            ("std::fs::write", None),
            ("std::process::exit", None),
        ] {
            assert_eq!(TestHazard::of_api(api), hazard, "{api}");
        }
    }

    #[test]
    fn error_codes_and_exit_codes_are_stable() {
        let ambiguous = TestHazardsError::AmbiguousTest {
            handle: "x".to_owned(),
            candidates: Vec::new(),
        };
        let none = TestHazardsError::NoHazards {
            test_count: 1,
            unproven_call_count: 0,
            depth_capped_test_count: 0,
            ambiguous_calls_followed: false,
        };
        assert_eq!(
            (ambiguous.code(), ambiguous.exit_code()),
            ("ambiguous_symbol", 1)
        );
        assert_eq!((none.code(), none.exit_code()), ("no_hazards", 2));
    }
}
