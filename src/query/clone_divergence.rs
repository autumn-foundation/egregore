//! `eg query clone-divergence`: near-clone pairs whose history shows one twin
//! edited while the other was left alone.
//!
//! `eg query near-clones` (#544) finds functions that are copies of each other
//! at HEAD. It cannot tell whether a fix landed in one copy and not the other,
//! the classic missed fix. A `scan-history` store holds every commit's body of
//! both twins, so this lane joins the two:
//!
//! 1. The twins are the near-clone pairs among live Rust functions and methods
//!    at each repository's **anchor**, the current commit (the stamped HEAD
//!    when it is indexed, else the newest indexed commit), paired by the same
//!    tokenizer, shingles and exact Jaccard join `near-clones` uses.
//!    Identical pairs (the same tokens apart from each twin's own name, the
//!    token after `fn`) have not diverged and are only counted.
//! 2. For each pair, the **co-live** commits are those where both twins have a
//!    snapshot. A co-live commit with no parent where both twins existed made
//!    the copy (or brought a twin back) and is not an edit.
//! 3. A twin is **edited** at a commit when its stored body differs from its
//!    body at every **co-live parent** (a parent where both twins existed), so
//!    a merge that keeps the body of one co-live side is not a second edit.
//!    Both twins edited is a **co-edit**; exactly one is a **lone edit**. A
//!    change made on a line without the other twin meets the pair at the
//!    merge, so the merge is the edit and [`MergedIn`] names the commit that
//!    wrote the body (#648).
//! 4. Each lone edit carries the pair similarity before (at the first parent
//!    where both twins existed) and after. It is **diverging** when the
//!    similarity dropped and a **twin split** when the parent bodies were
//!    identical apart from the twins' own names.
//!
//! Only pairs with a lone edit are listed. Ordering is byte-stable:
//! `twin_split_count`, `diverging_lone_edit_count`, `divergence_basis_points`
//! and `lone_edit_count` descending, then the two record IDs ascending. No
//! body or token text is ever emitted.

use std::collections::{BTreeMap, HashMap};

use super::held::Held;
use super::hotspots::HotspotAnchor;
use super::liveness::Liveness;
use super::near_clones::{
    NEAR_CLONES_DEFAULT_LIMIT, NEAR_CLONES_DEFAULT_MIN_SIMILARITY, NEAR_CLONES_DEFAULT_MIN_TOKENS,
    NEAR_CLONES_MAX_LIMIT, NEAR_CLONES_SHINGLE_WIDTH, NearCloneMember, body_tokens, rust_parser,
    shingle_set, similarity_join, stored_body,
};
use super::window_anchor::{CommitFacts, IndexedCommits, history_lines};
use super::{CommitOrder, RepositoryIndex, path_is_under_prefix};
use crate::ir::{GraphRecord, NodeKind, SourceSpan};

/// Default `--limit` for `eg query clone-divergence`.
pub const CLONE_DIVERGENCE_DEFAULT_LIMIT: usize = NEAR_CLONES_DEFAULT_LIMIT;

/// Maximum accepted `--limit` for `eg query clone-divergence`.
pub const CLONE_DIVERGENCE_MAX_LIMIT: usize = NEAR_CLONES_MAX_LIMIT;

/// Marker for the well-formed empty answer: twins exist, but none was ever
/// edited alone.
pub const CLONE_DIVERGENCE_EMPTY_REASON: &str = "no_lone_edits";

/// The lane's standing disclaimer, carried on every answer.
pub const CLONE_DIVERGENCE_DISCLAIMER: &str = "Leads, not proof: a lone edit is a commit that \
     changed one near-clone twin's stored body and not the other's. Twins are often meant to \
     differ; read both bodies before calling it a missed fix. History before a rename or move \
     of either twin is not on the pair.";

/// Inputs of [`clone_divergence`].
#[derive(Debug, Clone, Copy)]
pub struct CloneDivergenceOptions<'a> {
    /// Restrict to one repository record ID.
    pub repo_scope: Option<&'a str>,
    /// Only twins whose anchor path is under this repo-relative prefix.
    pub under: Option<&'a str>,
    /// Pair floor at the anchor, percent Jaccard.
    pub min_similarity_percent: u32,
    /// Skip anchor bodies with fewer tokens.
    pub min_tokens: usize,
    /// Pairs returned after ranking.
    pub limit: usize,
    /// Abstract identifiers and literals before shingling.
    pub rename_insensitive: bool,
}

impl Default for CloneDivergenceOptions<'_> {
    fn default() -> Self {
        Self {
            repo_scope: None,
            under: None,
            min_similarity_percent: NEAR_CLONES_DEFAULT_MIN_SIMILARITY,
            min_tokens: NEAR_CLONES_DEFAULT_MIN_TOKENS,
            limit: CLONE_DIVERGENCE_DEFAULT_LIMIT,
            rename_insensitive: false,
        }
    }
}

/// Which twin of a pair a lone edit changed.
#[derive(serde::Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Twin {
    /// The twin with the lower record ID.
    A,
    /// The twin with the higher record ID.
    B,
}

/// Where a merge took the edited twin's body from, when that parent line did
/// not have the other twin.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct MergedIn {
    /// The first merge parent without the other twin that holds this body.
    pub parent_commit: String,
    /// The commit on that line that wrote the body; `None` when it is older
    /// than the indexed history.
    pub introduced_by_commit: Option<String>,
}

/// One commit that changed exactly one twin.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct LoneEdit {
    /// The commit SHA.
    pub commit: String,
    /// The commit's valid time.
    pub valid_time: String,
    /// Which twin changed.
    pub edited: Twin,
    /// Record ID of the twin that changed.
    pub edited_record_id: String,
    /// Pair similarity at the first parent where both twins existed.
    pub similarity_before_basis_points: u32,
    /// Pair similarity at this commit.
    pub similarity_after_basis_points: u32,
    /// The twins' bodies were identical apart from their own names at that
    /// parent.
    pub twin_split: bool,
    /// Set when this commit is a merge that brought the edit in from a line
    /// without the other twin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_in: Option<MergedIn>,
}

/// One near-clone pair with at least one lone edit.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct DivergentPair {
    /// 1-based rank after the documented ordering.
    pub rank: usize,
    /// The twin with the lower record ID, cited at the anchor.
    pub a: NearCloneMember,
    /// The twin with the higher record ID, cited at the anchor.
    pub b: NearCloneMember,
    /// Pair similarity at the anchor.
    pub head_similarity_basis_points: u32,
    /// The first commit (topological order) where both twins existed.
    pub twin_since_commit: String,
    /// Pair similarity at `twin_since_commit`.
    pub twin_since_similarity_basis_points: u32,
    /// Highest similarity at `twin_since_commit` or after any edit.
    pub peak_similarity_basis_points: u32,
    /// The earliest commit at which the peak was seen.
    pub peak_commit: String,
    /// `peak - head`, never negative.
    pub divergence_basis_points: u32,
    /// Commits that changed both twins.
    pub co_edit_count: usize,
    /// Commits that changed exactly one twin.
    pub lone_edit_count: usize,
    /// Lone edits that lowered the pair similarity.
    pub diverging_lone_edit_count: usize,
    /// Lone edits whose parent bodies were identical apart from the names.
    pub twin_split_count: usize,
    /// The lone edits, in topological commit order.
    pub lone_edits: Vec<LoneEdit>,
}

/// The ranked answer of [`clone_divergence`].
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct CloneDivergence {
    /// Leads-not-proof disclaimer.
    pub disclaimer: &'static str,
    /// Documented ranking basis.
    pub ranking_basis: &'static str,
    /// Documented stable tie-break chain.
    pub tie_break: &'static str,
    /// How an edit is decided.
    pub edit_basis: &'static str,
    /// `verbatim` or `rename_insensitive`.
    pub token_mode: &'static str,
    /// Tokens per shingle.
    pub shingle_width: usize,
    /// Pair floor at the anchor, percent.
    pub min_similarity_percent: u32,
    /// Smallest compared body, in tokens.
    pub min_tokens: usize,
    /// The anchor commit per repository scope, sorted by repository ID.
    pub anchors: Vec<HotspotAnchor>,
    /// Anchor bodies compared.
    pub compared_symbol_count: usize,
    /// Anchor bodies below `min_tokens`.
    pub skipped_small_symbol_count: usize,
    /// In-scope anchor symbols with no stored body.
    pub skipped_without_body_count: usize,
    /// Qualifying pairs identical apart from their own names at the anchor.
    pub exact_pairs_excluded: usize,
    /// Near-clone pairs at the anchor (exact pairs excluded).
    pub head_pair_count: usize,
    /// Pairs whose every edit was a co-edit.
    pub lockstep_pair_count: usize,
    /// Pairs never edited while both twins lived.
    pub untouched_pair_count: usize,
    /// Pairs with at least one lone edit, before truncation.
    pub total_pair_count: usize,
    /// Pairs returned.
    pub returned_pair_count: usize,
    /// Whether `pairs` was truncated by the limit.
    pub truncated: bool,
    /// Why the answer is empty, when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_reason: Option<&'static str>,
    /// Ranked pairs.
    pub pairs: Vec<DivergentPair>,
    /// Corpus this history lane read (issue #427).
    pub corpus_mode: &'static str,
    /// How the corpus mode was chosen: always `default` for this lane.
    pub corpus_mode_source: &'static str,
    /// One-line human description of the corpus that was read.
    pub corpus_disclaimer: String,
}

/// Typed failure of [`clone_divergence`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CloneDivergenceError {
    /// No `Commit` node in scope: edits are undefined without history.
    #[error("store has no commit history; run `eg scan-history` first")]
    NoHistory,
    /// No live Rust function or method in scope at the anchor.
    #[error("no live Rust function or method symbol in scope at the anchor commit")]
    NoMatch,
}

impl CloneDivergenceError {
    /// Stable machine-readable outcome code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoHistory => "no_history",
            Self::NoMatch => "no_match",
        }
    }

    /// Process exit code for the typed outcome.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::NoHistory | Self::NoMatch => 2,
        }
    }
}

/// One recorded snapshot of a twin candidate at one commit.
struct Snap<'r> {
    body: Option<&'r str>,
    name: Option<&'r str>,
    path: Option<&'r str>,
    span: Option<SourceSpan>,
}

type Snaps<'r> = super::held::Snaps<'r, Snap<'r>>;

/// The token placeholder for a twin's own name, so two copies that differ
/// only in what they are called compare as identical.
const OWN_NAME_TOKEN: &str = "$fn";

/// One body, tokenized: its token count, shingle set (per token mode) and
/// verbatim token digest (own name masked).
struct Shape {
    tokens: usize,
    shingles: Vec<u128>,
    digest: blake3::Hash,
}

/// Shapes per distinct body, tokenized once.
struct Shingler<'r> {
    parser: Option<tree_sitter::Parser>,
    rename_insensitive: bool,
    cache: HashMap<&'r str, Shape>,
}

impl<'r> Shingler<'r> {
    /// The shape of a body; `None` when it cannot be parsed. The token after
    /// the first `fn` keyword (the twin's own name) becomes
    /// [`OWN_NAME_TOKEN`]. Shingles follow the token mode; the identity
    /// digest always hashes VERBATIM tokens, so a literal-only fix still
    /// splits twins under `rename_insensitive`.
    fn get(&mut self, body: &'r str) -> Option<&Shape> {
        if !self.cache.contains_key(body) {
            let parser = self.parser.as_mut()?;
            let mut tokens = body_tokens(parser, body, self.rename_insensitive)?;
            mask_own_name(&mut tokens);
            let digest = if self.rename_insensitive {
                let mut verbatim = body_tokens(parser, body, false)?;
                mask_own_name(&mut verbatim);
                token_digest(&verbatim)
            } else {
                token_digest(&tokens)
            };
            let shape = Shape {
                tokens: tokens.len(),
                shingles: shingle_set(&tokens, NEAR_CLONES_SHINGLE_WIDTH),
                digest,
            };
            self.cache.insert(body, shape);
        }
        self.cache.get(body)
    }

    /// Whether two optional bodies have the same tokens apart from their own
    /// names.
    fn same_shape(&mut self, x: Option<&'r str>, y: Option<&'r str>) -> bool {
        let (Some(x), Some(y)) = (x, y) else {
            return false;
        };
        let Some(xd) = self.get(x).map(|s| s.digest) else {
            return false;
        };
        self.get(y).is_some_and(|s| s.digest == xd)
    }

    /// Jaccard similarity of two optional bodies, in basis points.
    fn similarity(&mut self, x: Option<&'r str>, y: Option<&'r str>) -> u32 {
        let (Some(x), Some(y)) = (x, y) else {
            return 0;
        };
        let Some(xs) = self.get(x).map(|s| s.shingles.clone()) else {
            return 0;
        };
        let Some(ys) = self.get(y) else {
            return 0;
        };
        similarity_basis_points(&xs, &ys.shingles)
    }
}

/// Replaces the token after the first `fn` (the twin's own name).
fn mask_own_name(tokens: &mut [&str]) {
    if let Some(at) = tokens.iter().position(|t| *t == "fn")
        && let Some(name) = tokens.get_mut(at + 1)
    {
        *name = OWN_NAME_TOKEN;
    }
}

/// BLAKE3 over a token sequence, each token followed by `0x1f`.
fn token_digest(tokens: &[&str]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    for token in tokens {
        hasher.update(token.as_bytes());
        hasher.update(&[0x1f]);
    }
    hasher.finalize()
}

/// Exact Jaccard index of two ascending, deduplicated shingle sets, in basis
/// points (`0` when both are empty).
fn similarity_basis_points(x: &[u128], y: &[u128]) -> u32 {
    let (mut i, mut j, mut shared) = (0, 0, 0usize);
    while i < x.len() && j < y.len() {
        match x[i].cmp(&y[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = x.len() + y.len() - shared;
    if union == 0 {
        return 0;
    }
    u32::try_from(shared * 10_000 / union).unwrap_or(10_000)
}

/// Whether a twin was edited at a commit: its body differs from its body at
/// every co-live parent. A commit with no co-live parent edits nothing.
fn edited(co_live_parents: &[&str], body: Option<&str>, snaps: &Snaps<'_>) -> bool {
    !co_live_parents.is_empty()
        && co_live_parents
            .iter()
            .all(|p| snaps.get(p).is_some_and(|parent| parent.body != body))
}

/// The commit that wrote the body `snaps` holds at `from`: follows parents
/// (first match wins) for as long as one holds the same body. `None` when a
/// parent that could hold it is outside the indexed history.
fn introduced_by<'r>(history: &History<'r>, snaps: &Snaps<'r>, from: &'r str) -> Option<&'r str> {
    let body = snaps.get(from)?.body;
    let mut at = from;
    // Bounded by the commit count, so a cyclic parent list cannot hang it.
    for _ in 0..history.parents.len() {
        let parents = history.parents.get(at).copied()?;
        let same = parents
            .iter()
            .map(String::as_str)
            .find(|p| snaps.get(p).is_some_and(|parent| parent.body == body));
        if let Some(parent) = same {
            at = parent;
            continue;
        }
        return parents
            .iter()
            .all(|p| history.parents.contains_key(p.as_str()))
            .then_some(at);
    }
    None
}

/// Where the edited twin's body at merge `commit` came from, when a parent
/// that is not co-live holds it.
fn merged_in<'r>(
    history: &History<'r>,
    commit: &str,
    co_live_parents: &[&str],
    snaps: &Snaps<'r>,
) -> Option<MergedIn> {
    let body = snaps.get(commit)?.body;
    let parent = history
        .parents
        .get(commit)
        .copied()?
        .iter()
        .map(String::as_str)
        .filter(|p| !co_live_parents.contains(p))
        .find(|p| snaps.get(p).is_some_and(|snap| snap.body == body))?;
    Some(MergedIn {
        parent_commit: parent.to_owned(),
        introduced_by_commit: introduced_by(history, snaps, parent).map(ToOwned::to_owned),
    })
}

/// A HEAD twin candidate.
struct Candidate<'r> {
    id: &'r str,
    member: NearCloneMember,
    body: &'r str,
}

/// The per-pair walk over the co-live commits.
struct PairWalk {
    twin_since: String,
    twin_since_similarity: u32,
    peak: u32,
    peak_commit: String,
    co_edits: usize,
    lone_edits: Vec<LoneEdit>,
}

/// History gathered from the store, scoped to the repository selector.
struct History<'r> {
    parents: BTreeMap<&'r str, &'r [String]>,
    valid_times: BTreeMap<&'r str, &'r str>,
    commits_by_owner: BTreeMap<Option<&'r str>, IndexedCommits<'r>>,
    snaps: BTreeMap<&'r str, Snaps<'r>>,
}

fn gather<'r>(
    records: &'r [GraphRecord],
    stands: &'r Held,
    index: &'r RepositoryIndex,
    repo_scope: Option<&str>,
) -> History<'r> {
    let tombstoned = Liveness::new(records).active_tombstoned_ids();
    let owned = |id: &str| repo_scope.is_none_or(|r| index.owner_of(id) == Some(r));
    let mut history = History {
        parents: BTreeMap::new(),
        valid_times: BTreeMap::new(),
        commits_by_owner: BTreeMap::new(),
        snaps: BTreeMap::new(),
    };
    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            name,
            symbol_kind,
            language,
            repo_relative_path,
            span,
            summary,
            temporal: Some(t),
            ..
        } = record
        else {
            continue;
        };
        if tombstoned.contains(id.as_str()) || !owned(id) {
            continue;
        }
        match kind {
            NodeKind::Commit => {
                let sha = t.git_commit.as_str();
                history.parents.insert(sha, t.git_parent_commits.as_slice());
                history.valid_times.insert(sha, t.valid_time.as_str());
                history
                    .commits_by_owner
                    .entry(index.owner_of(id))
                    .or_default()
                    .insert(sha, CommitFacts::from(&**t));
            }
            NodeKind::Symbol
                if language.as_deref() == Some("rust")
                    && matches!(symbol_kind.as_deref(), Some("function" | "method")) =>
            {
                let snaps = history.snaps.entry(id.as_str());
                snaps.or_insert_with(|| Snaps::new(stands, id)).insert(
                    t.git_commit.as_str(),
                    Snap {
                        body: stored_body(summary),
                        name: name.as_deref(),
                        path: repo_relative_path.as_deref(),
                        span: *span,
                    },
                );
            }
            _ => {}
        }
    }
    history
}

/// Ranks near-clone pairs at the anchor commit by how often one twin
/// was edited without the other. See the module docs for the definitions.
///
/// # Errors
///
/// [`CloneDivergenceError::NoHistory`] when no `Commit` node is in scope, and
/// [`CloneDivergenceError::NoMatch`] when no live Rust function or method is
/// in scope at the anchor.
pub fn clone_divergence(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &CloneDivergenceOptions<'_>,
) -> Result<CloneDivergence, CloneDivergenceError> {
    clone_divergence_held(records, &Held::default(), index, options)
}

/// [`clone_divergence`] of snapshots that can stand for several commits.
///
/// # Errors
///
/// As [`clone_divergence`].
#[expect(clippy::too_many_lines, reason = "one walk over the pairs")]
pub fn clone_divergence_held(
    records: &[GraphRecord],
    stands: &Held,
    index: &RepositoryIndex,
    options: &CloneDivergenceOptions<'_>,
) -> Result<CloneDivergence, CloneDivergenceError> {
    let mut history = gather(records, stands, index, options.repo_scope);
    if history.parents.is_empty() {
        return Err(CloneDivergenceError::NoHistory);
    }
    let order = CommitOrder::build(records);
    let by_rank = |a: &&str, b: &&str| order.rank(a).cmp(&order.rank(b)).then_with(|| a.cmp(b));

    let lines = history_lines(records, &history.commits_by_owner);
    let anchors = lines
        .iter()
        .map(|(owner, line)| HotspotAnchor::new(index, *owner, line))
        .collect();
    // Only the anchor and its ancestors are the twins' history (issue #795).
    for (id, snaps) in &mut history.snaps {
        if let Some(line) = lines.get(&index.owner_of(id)) {
            snaps.retain(|sha| line.contains(sha));
        }
    }

    let mut shingler = Shingler {
        parser: rust_parser(),
        rename_insensitive: options.rename_insensitive,
        cache: HashMap::new(),
    };
    let mut in_scope = 0usize;
    let mut skipped_small = 0usize;
    let mut skipped_without_body = 0usize;
    let mut candidates: Vec<Candidate<'_>> = Vec::new();
    for (&id, snaps) in &history.snaps {
        let Some(line) = lines.get(&index.owner_of(id)) else {
            continue;
        };
        // Live means present at the anchor: history replay writes no
        // tombstone for a deletion between commits.
        let Some(Snap {
            body,
            name: Some(name),
            path: Some(path),
            span: Some(span),
        }) = snaps.get(line.anchor)
        else {
            continue;
        };
        if options
            .under
            .is_some_and(|prefix| !path_is_under_prefix(path, prefix))
        {
            continue;
        }
        in_scope += 1;
        let Some((body, tokens)) =
            body.and_then(|b| shingler.get(b).map(|shape| (b, shape.tokens)))
        else {
            skipped_without_body += 1;
            continue;
        };
        if tokens < options.min_tokens {
            skipped_small += 1;
            continue;
        }
        candidates.push(Candidate {
            id,
            member: NearCloneMember {
                record_id: id.to_owned(),
                qualified_name: (*name).to_owned(),
                repo_relative_path: (*path).to_owned(),
                span: *span,
                token_count: tokens,
            },
            body,
        });
    }
    if in_scope == 0 {
        return Err(CloneDivergenceError::NoMatch);
    }

    let sets: Vec<Vec<u128>> = candidates
        .iter()
        .map(|c| {
            shingler
                .get(c.body)
                .map(|shape| shape.shingles.clone())
                .unwrap_or_default()
        })
        .collect();
    let mut exact_pairs_excluded = 0usize;
    let mut head_pair_count = 0usize;
    let mut lockstep_pair_count = 0usize;
    let mut untouched_pair_count = 0usize;
    let mut pairs: Vec<DivergentPair> = Vec::new();
    for joined in similarity_join(&sets, options.min_similarity_percent) {
        let (a, b) = (&candidates[joined.left], &candidates[joined.right]);
        if shingler.same_shape(Some(a.body), Some(b.body)) {
            exact_pairs_excluded += 1;
            continue;
        }
        head_pair_count += 1;
        let (Some(sa), Some(sb)) = (history.snaps.get(a.id), history.snaps.get(b.id)) else {
            continue;
        };
        let Some(walk) = walk_pair(&history, sa, sb, a.id, b.id, &by_rank, &mut shingler) else {
            untouched_pair_count += 1;
            continue;
        };
        if walk.lone_edits.is_empty() {
            if walk.co_edits > 0 {
                lockstep_pair_count += 1;
            } else {
                untouched_pair_count += 1;
            }
            continue;
        }
        let head = u32::try_from(joined.shared * 10_000 / joined.union).unwrap_or(10_000);
        let diverging = walk
            .lone_edits
            .iter()
            .filter(|e| e.similarity_after_basis_points < e.similarity_before_basis_points)
            .count();
        let splits = walk.lone_edits.iter().filter(|e| e.twin_split).count();
        pairs.push(DivergentPair {
            rank: 0,
            a: a.member.clone(),
            b: b.member.clone(),
            head_similarity_basis_points: head,
            twin_since_commit: walk.twin_since,
            twin_since_similarity_basis_points: walk.twin_since_similarity,
            peak_similarity_basis_points: walk.peak,
            peak_commit: walk.peak_commit,
            divergence_basis_points: walk.peak.saturating_sub(head),
            co_edit_count: walk.co_edits,
            lone_edit_count: walk.lone_edits.len(),
            diverging_lone_edit_count: diverging,
            twin_split_count: splits,
            lone_edits: walk.lone_edits,
        });
    }

    pairs.sort_by(|p, q| {
        q.twin_split_count
            .cmp(&p.twin_split_count)
            .then_with(|| {
                q.diverging_lone_edit_count
                    .cmp(&p.diverging_lone_edit_count)
            })
            .then_with(|| q.divergence_basis_points.cmp(&p.divergence_basis_points))
            .then_with(|| q.lone_edit_count.cmp(&p.lone_edit_count))
            .then_with(|| p.a.record_id.cmp(&q.a.record_id))
            .then_with(|| p.b.record_id.cmp(&q.b.record_id))
    });
    let total_pair_count = pairs.len();
    let truncated = total_pair_count > options.limit;
    pairs.truncate(options.limit);
    for (i, pair) in pairs.iter_mut().enumerate() {
        pair.rank = i + 1;
    }

    let (corpus_mode, corpus_mode_source, corpus_disclaimer) =
        super::disclose_corpus(records, super::CorpusMode::Union);

    Ok(CloneDivergence {
        disclaimer: CLONE_DIVERGENCE_DISCLAIMER,
        ranking_basis: "lone edits on near-clone twins at the anchor commit",
        tie_break: "twin_split_count_desc,diverging_lone_edit_count_desc,\
                    divergence_basis_points_desc,lone_edit_count_desc,a_record_id_asc,\
                    b_record_id_asc",
        edit_basis: "a twin is edited when its stored body differs from its body at every parent \
                     where both twins existed; both edited is a co-edit, one is a lone edit; \
                     commits with no such parent are not edits; merged_in names the source of an \
                     edit a merge brought in from a line without the other twin",
        token_mode: if options.rename_insensitive {
            "rename_insensitive"
        } else {
            "verbatim"
        },
        shingle_width: NEAR_CLONES_SHINGLE_WIDTH,
        min_similarity_percent: options.min_similarity_percent,
        min_tokens: options.min_tokens,
        anchors,
        compared_symbol_count: candidates.len(),
        skipped_small_symbol_count: skipped_small,
        skipped_without_body_count: skipped_without_body,
        exact_pairs_excluded,
        head_pair_count,
        lockstep_pair_count,
        untouched_pair_count,
        total_pair_count,
        returned_pair_count: pairs.len(),
        truncated,
        empty_reason: (total_pair_count == 0).then_some(CLONE_DIVERGENCE_EMPTY_REASON),
        pairs,
        corpus_mode: corpus_mode.as_str(),
        corpus_mode_source: corpus_mode_source.as_str(),
        corpus_disclaimer,
    })
}

/// The co-live commits of a pair in topological order, each with its co-live
/// parents in Git parent order (none for the commit that made the copy).
fn co_live<'r>(
    history: &History<'r>,
    sa: &Snaps<'r>,
    sb: &Snaps<'r>,
    by_rank: &impl Fn(&&str, &&str) -> std::cmp::Ordering,
) -> Vec<(&'r str, Vec<&'r str>)> {
    // Where a snapshot stands for several commits, a commit that changed neither
    // twin is left out.
    let first_commits = sa.iter().chain(sb.iter()).map(|(c, _)| c);
    let mut commits: Vec<&'r str> = first_commits
        .filter(|c| sa.get(c).is_some() && sb.get(c).is_some())
        .collect();
    commits.sort_by(by_rank);
    commits.dedup();
    commits
        .into_iter()
        .map(|c| {
            let parents = history
                .parents
                .get(c)
                .copied()
                .unwrap_or_default()
                .iter()
                .map(String::as_str)
                .filter(|p| sa.get(p).is_some() && sb.get(p).is_some())
                .collect();
            (c, parents)
        })
        .collect()
}

/// Walks one pair's co-live commits; `None` when the twins never coexisted.
fn walk_pair<'r>(
    history: &History<'r>,
    sa: &Snaps<'r>,
    sb: &Snaps<'r>,
    a_id: &str,
    b_id: &str,
    by_rank: &impl Fn(&&str, &&str) -> std::cmp::Ordering,
    shingler: &mut Shingler<'r>,
) -> Option<PairWalk> {
    let commits = co_live(history, sa, sb, by_rank);
    let first = commits.first()?.0;
    let body = |snaps: &Snaps<'r>, c: &str| snaps.get(c).and_then(|s| s.body);
    let since = shingler.similarity(body(sa, first), body(sb, first));
    let mut walk = PairWalk {
        twin_since: first.to_owned(),
        twin_since_similarity: since,
        peak: since,
        peak_commit: first.to_owned(),
        co_edits: 0,
        lone_edits: Vec::new(),
    };
    for (c, parents) in commits {
        let Some(&parent) = parents.first() else {
            continue;
        };
        let edited_a = edited(&parents, body(sa, c), sa);
        let edited_b = edited(&parents, body(sb, c), sb);
        if !edited_a && !edited_b {
            continue;
        }
        let after = shingler.similarity(body(sa, c), body(sb, c));
        if after > walk.peak {
            walk.peak = after;
            c.clone_into(&mut walk.peak_commit);
        }
        if edited_a && edited_b {
            walk.co_edits += 1;
            continue;
        }
        let (before_a, before_b) = (body(sa, parent), body(sb, parent));
        let (side, id, snaps) = if edited_a {
            (Twin::A, a_id, sa)
        } else {
            (Twin::B, b_id, sb)
        };
        walk.lone_edits.push(LoneEdit {
            commit: c.to_owned(),
            valid_time: history
                .valid_times
                .get(c)
                .map_or_else(String::new, |t| (*t).to_owned()),
            edited: side,
            edited_record_id: id.to_owned(),
            similarity_before_basis_points: shingler.similarity(before_a, before_b),
            similarity_after_basis_points: after,
            twin_split: shingler.same_shape(before_a, before_b),
            merged_in: merged_in(history, c, &parents, snaps),
        });
    }
    Some(walk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::TemporalMetadata;

    fn temporal(sha: &str, parents: &[&str]) -> TemporalMetadata {
        TemporalMetadata {
            git_commit: sha.to_owned(),
            git_parent_commits: parents.iter().map(|&p| p.to_owned()).collect(),
            valid_time: format!("2026-01-0{}T00:00:00Z", sha.trim_start_matches('c')),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        }
    }

    fn commit(sha: &str, parents: &[&str]) -> GraphRecord {
        GraphRecord::node(
            format!("commit:{sha}"),
            NodeKind::Commit,
            None,
            None,
            Some(sha.to_owned()),
            format!("commit {sha}"),
        )
        .with_temporal(temporal(sha, parents))
    }

    const SPAN: SourceSpan = SourceSpan {
        start_byte: 0,
        end_byte: 10,
        start_line: 1,
        end_line: 3,
        start_column: None,
        end_column: None,
    };

    fn snap(id: &str, sha: &str, body: &str) -> GraphRecord {
        let mut node = GraphRecord::node(
            id.to_owned(),
            NodeKind::Symbol,
            Some(format!("src/{id}.rs")),
            Some(SPAN),
            Some(format!("crate::{id}")),
            format!("Function {id}\nSource:\n{body}"),
        )
        .with_temporal(temporal(sha, &[]));
        if let GraphRecord::Node {
            symbol_kind,
            language,
            ..
        } = &mut node
        {
            *symbol_kind = Some("function".to_owned());
            *language = Some("rust".to_owned());
        }
        node
    }

    /// A body long enough to pair: 12 statements, `n` of them changed.
    fn body(variant: &str, changed: usize) -> String {
        let mut stmts: Vec<String> = (0..12)
            .map(|i| format!("let v{i} = input.step({i}) + {i};"))
            .collect();
        for (i, stmt) in stmts.iter_mut().take(changed).enumerate() {
            *stmt = format!("let v{i} = input.{variant}_{i}({i}) * 7;");
        }
        format!("fn f(input: &Input) -> u32 {{ {} v0 }}", stmts.join(" "))
    }

    fn linear(n: usize) -> Vec<GraphRecord> {
        (1..=n)
            .map(|i| {
                let parents: Vec<String> = if i == 1 {
                    Vec::new()
                } else {
                    vec![format!("c{}", i - 1)]
                };
                let refs: Vec<&str> = parents.iter().map(String::as_str).collect();
                commit(&format!("c{i}"), &refs)
            })
            .collect()
    }

    fn options() -> CloneDivergenceOptions<'static> {
        CloneDivergenceOptions {
            min_similarity_percent: 50,
            min_tokens: 10,
            ..CloneDivergenceOptions::default()
        }
    }

    fn run(records: &[GraphRecord]) -> CloneDivergence {
        let index = RepositoryIndex::build(records);
        clone_divergence(records, &index, &options()).expect("answer")
    }

    #[test]
    fn a_lone_edit_that_splits_identical_twins_ranks_with_its_similarities() {
        let mut records = linear(3);
        let twin = body("x", 0);
        for sha in ["c1", "c2"] {
            records.push(snap("a", sha, &twin));
            records.push(snap("b", sha, &twin));
        }
        records.push(snap("a", "c3", &body("fix", 1)));
        records.push(snap("b", "c3", &twin));
        let out = run(&records);
        assert_eq!(out.total_pair_count, 1);
        let pair = &out.pairs[0];
        assert_eq!(
            (pair.a.record_id.as_str(), pair.b.record_id.as_str()),
            ("a", "b")
        );
        assert_eq!(pair.twin_since_commit, "c1");
        assert_eq!(pair.twin_since_similarity_basis_points, 10_000);
        assert_eq!(pair.peak_similarity_basis_points, 10_000);
        assert_eq!(pair.peak_commit, "c1");
        assert_eq!(pair.lone_edit_count, 1);
        assert_eq!(pair.twin_split_count, 1);
        assert_eq!(pair.diverging_lone_edit_count, 1);
        let edit = &pair.lone_edits[0];
        assert_eq!(edit.commit, "c3");
        assert_eq!(edit.valid_time, "2026-01-03T00:00:00Z");
        assert_eq!(edit.edited, Twin::A);
        assert_eq!(edit.edited_record_id, "a");
        assert_eq!(edit.similarity_before_basis_points, 10_000);
        assert!(edit.similarity_after_basis_points < 10_000);
        assert_eq!(
            pair.head_similarity_basis_points,
            edit.similarity_after_basis_points
        );
        assert_eq!(
            pair.divergence_basis_points,
            10_000 - pair.head_similarity_basis_points
        );
    }

    #[test]
    fn co_edits_are_lockstep_and_never_listed() {
        let mut records = linear(2);
        records.push(snap("a", "c1", &body("x", 0)));
        records.push(snap("b", "c1", &body("y", 1)));
        records.push(snap("a", "c2", &body("x", 2)));
        records.push(snap("b", "c2", &body("y", 3)));
        let out = run(&records);
        assert_eq!(out.head_pair_count, 1);
        assert_eq!(out.lockstep_pair_count, 1);
        assert_eq!(out.untouched_pair_count, 0);
        assert!(out.pairs.is_empty());
        assert_eq!(out.empty_reason, Some(CLONE_DIVERGENCE_EMPTY_REASON));
    }

    #[test]
    fn the_copy_commit_is_not_an_edit_and_unchanged_pairs_are_untouched() {
        let mut records = linear(3);
        records.push(snap("a", "c1", &body("x", 0)));
        records.push(snap("a", "c2", &body("x", 1)));
        // `b` is pasted at c2 and nothing changes at c3.
        records.push(snap("b", "c2", &body("y", 2)));
        records.push(snap("a", "c3", &body("x", 1)));
        records.push(snap("b", "c3", &body("y", 2)));
        let out = run(&records);
        assert_eq!(out.head_pair_count, 1);
        assert_eq!(out.untouched_pair_count, 1);
        assert!(out.pairs.is_empty());
    }

    #[test]
    fn exact_twins_at_head_are_excluded_even_after_a_resync() {
        let mut records = linear(3);
        let twin = body("x", 0);
        records.push(snap("a", "c1", &twin));
        records.push(snap("b", "c1", &twin));
        records.push(snap("a", "c2", &body("x", 1)));
        records.push(snap("b", "c2", &twin));
        records.push(snap("a", "c3", &body("x", 1)));
        records.push(snap("b", "c3", &body("x", 1)));
        let out = run(&records);
        assert_eq!(out.exact_pairs_excluded, 1);
        assert_eq!(out.head_pair_count, 0);
        assert!(out.pairs.is_empty());
    }

    #[test]
    fn a_twin_deleted_before_the_anchor_never_pairs() {
        let mut records = linear(3);
        let twin = body("x", 0);
        records.push(snap("a", "c1", &twin));
        records.push(snap("b", "c1", &twin));
        records.push(snap("a", "c2", &body("x", 1)));
        records.push(snap("b", "c2", &twin));
        records.push(snap("a", "c3", &body("x", 1)));
        let out = run(&records);
        assert_eq!(out.head_pair_count, 0);
        assert_eq!(out.compared_symbol_count, 1);
    }

    #[test]
    fn a_merge_that_keeps_one_side_is_not_a_second_edit() {
        // c1 -> c2 (edits a) -> c4 merge of c2 and c3 (c3 touches nothing).
        let mut records = vec![
            commit("c1", &[]),
            commit("c2", &["c1"]),
            commit("c3", &["c1"]),
            commit("c4", &["c2", "c3"]),
        ];
        let twin = body("x", 0);
        let fixed = body("fix", 1);
        for (sha, a) in [("c1", &twin), ("c2", &fixed), ("c3", &twin), ("c4", &fixed)] {
            records.push(snap("a", sha, a));
            records.push(snap("b", sha, &twin));
        }
        let out = run(&records);
        assert_eq!(out.pairs.len(), 1);
        let commits: Vec<&str> = out.pairs[0]
            .lone_edits
            .iter()
            .map(|e| e.commit.as_str())
            .collect();
        assert_eq!(commits, vec!["c2"]);
    }

    /// c1 has only `a`. c2 -> c3 is the line that edits `a` alone, c4 pastes
    /// `b` from the old `a`, and c5 merges c3 and c4 in the given order.
    fn concurrent_copy(merge_parents: &[&str]) -> Vec<GraphRecord> {
        let (old, fixed) = (body("x", 0), body("fix", 1));
        let mut records = vec![
            commit("c1", &[]),
            commit("c2", &["c1"]),
            commit("c3", &["c2"]),
            commit("c4", &["c1"]),
            commit("c5", merge_parents),
        ];
        for (sha, a) in [
            ("c1", &old),
            ("c2", &fixed),
            ("c3", &fixed),
            ("c4", &old),
            ("c5", &fixed),
        ] {
            records.push(snap("a", sha, a));
        }
        records.push(snap("b", "c4", &old));
        records.push(snap("b", "c5", &old));
        records
    }

    #[test]
    fn a_fix_from_a_line_without_the_copy_is_a_lone_edit_at_the_merge() {
        for parents in [["c3", "c4"], ["c4", "c3"]] {
            let mut records = concurrent_copy(&parents);
            let out = run(&records);
            assert_eq!(out.untouched_pair_count, 0);
            assert_eq!(out.pairs.len(), 1);
            let pair = &out.pairs[0];
            assert_eq!(pair.twin_since_commit, "c4");
            assert_eq!(pair.twin_split_count, 1);
            assert_eq!(pair.lone_edits.len(), 1);
            let edit = &pair.lone_edits[0];
            assert_eq!((edit.commit.as_str(), edit.edited), ("c5", Twin::A));
            assert_eq!(edit.similarity_before_basis_points, 10_000);
            // The merge's parent only carried the fix; c2 wrote it.
            assert_eq!(
                edit.merged_in,
                Some(MergedIn {
                    parent_commit: "c3".to_owned(),
                    introduced_by_commit: Some("c2".to_owned()),
                })
            );
            records.reverse();
            assert_eq!(out, run(&records));
        }
    }

    #[test]
    fn a_merged_in_fix_older_than_the_indexed_history_has_no_introducer() {
        // The window starts at c3 and c4: c1 and c2 are not indexed.
        let mut records = concurrent_copy(&["c3", "c4"]);
        records.retain(|r| {
            !matches!(r, GraphRecord::Node { temporal: Some(t), .. }
                if matches!(t.git_commit.as_str(), "c1" | "c2"))
        });
        let out = run(&records);
        assert_eq!(
            out.pairs[0].lone_edits[0].merged_in,
            Some(MergedIn {
                parent_commit: "c3".to_owned(),
                introduced_by_commit: None,
            })
        );
    }

    #[test]
    fn a_merge_that_carries_the_fix_into_the_copy_is_a_co_edit() {
        let mut records = concurrent_copy(&["c3", "c4"]);
        records.pop();
        // The merge applies the fix to `b` too, with a difference of its own.
        records.push(snap("b", "c5", &body("fix", 2)));
        let out = run(&records);
        assert_eq!(out.lockstep_pair_count, 1);
        assert!(out.pairs.is_empty());
    }

    #[test]
    fn merging_back_a_line_that_already_took_the_fix_is_not_a_second_edit() {
        // c5 is a merge of the fix into the copy's branch; c6 merges that
        // branch back into the line that still has no copy.
        let mut records = concurrent_copy(&["c4", "c3"]);
        records.push(commit("c6", &["c3", "c5"]));
        records.push(snap("a", "c6", &body("fix", 1)));
        records.push(snap("b", "c6", &body("x", 0)));
        let out = run(&records);
        let commits: Vec<&str> = out.pairs[0]
            .lone_edits
            .iter()
            .map(|e| e.commit.as_str())
            .collect();
        assert_eq!(commits, vec!["c5"]);
    }

    #[test]
    fn ranking_puts_twin_splits_first_and_ignores_record_order() {
        let mut records = linear(3);
        let twin = body("x", 0);
        // Pair (a, b): identical, then a lone edit splits them.
        records.push(snap("a", "c1", &twin));
        records.push(snap("b", "c1", &twin));
        records.push(snap("a", "c2", &twin));
        records.push(snap("b", "c2", &body("fix", 1)));
        // Pair (c, d): different from the start, two lone edits, no split.
        let other = |v: &str, n: usize| body(v, n).replace("step", "walk");
        records.push(snap("c", "c1", &other("p", 1)));
        records.push(snap("d", "c1", &other("q", 2)));
        records.push(snap("c", "c2", &other("p", 3)));
        records.push(snap("d", "c2", &other("q", 2)));
        records.push(snap("c", "c3", &other("p", 3)));
        records.push(snap("d", "c3", &other("q", 4)));
        records.push(snap("a", "c3", &twin));
        records.push(snap("b", "c3", &body("fix", 1)));
        let forward = run(&records);
        let ids: Vec<(&str, &str)> = forward
            .pairs
            .iter()
            .map(|p| (p.a.record_id.as_str(), p.b.record_id.as_str()))
            .collect();
        assert_eq!(ids[0], ("a", "b"));
        assert!(ids.contains(&("c", "d")));
        assert_eq!(forward.pairs[0].lone_edits[0].edited, Twin::B);
        records.reverse();
        assert_eq!(forward, run(&records));
    }

    #[test]
    fn limit_truncates_and_ranks_from_one() {
        let mut records = linear(2);
        let twin = body("x", 0);
        for id in ["a", "b", "c"] {
            records.push(snap(id, "c1", &twin));
        }
        records.push(snap("a", "c2", &body("fix", 1)));
        records.push(snap("b", "c2", &twin));
        records.push(snap("c", "c2", &body("fix", 2)));
        let index = RepositoryIndex::build(&records);
        let out = clone_divergence(
            &records,
            &index,
            &CloneDivergenceOptions {
                limit: 1,
                ..options()
            },
        )
        .expect("answer");
        assert!(out.truncated);
        assert_eq!(out.returned_pair_count, 1);
        assert_eq!(out.pairs[0].rank, 1);
        assert!(out.total_pair_count >= 2);
    }

    #[test]
    fn no_commits_is_no_history_and_no_live_symbol_is_no_match() {
        let index = RepositoryIndex::build(&[]);
        assert_eq!(
            clone_divergence(&[], &index, &options()),
            Err(CloneDivergenceError::NoHistory)
        );
        let records = linear(1);
        let index = RepositoryIndex::build(&records);
        assert_eq!(
            clone_divergence(&records, &index, &options()),
            Err(CloneDivergenceError::NoMatch)
        );
    }

    #[test]
    fn rename_insensitive_still_sees_a_literal_only_fix_as_a_split() {
        // A bounds fix that changes one literal leaves the abstracted tokens
        // equal; identity must still be judged on verbatim tokens.
        let mut records = linear(2);
        let twin = body("x", 0);
        records.push(snap("a", "c1", &twin));
        records.push(snap("b", "c1", &twin));
        records.push(snap("a", "c2", &twin.replace("+ 11;", "+ 12;")));
        records.push(snap("b", "c2", &twin));
        let index = RepositoryIndex::build(&records);
        let out = clone_divergence(
            &records,
            &index,
            &CloneDivergenceOptions {
                rename_insensitive: true,
                ..options()
            },
        )
        .expect("answer");
        assert_eq!(out.exact_pairs_excluded, 0);
        assert_eq!(out.total_pair_count, 1);
        assert_eq!(out.pairs[0].twin_split_count, 1);
    }

    #[test]
    fn similarity_is_exact_jaccard() {
        assert_eq!(similarity_basis_points(&[1, 2, 3], &[2, 3, 4]), 5_000);
        assert_eq!(similarity_basis_points(&[1], &[1]), 10_000);
        assert_eq!(similarity_basis_points(&[], &[]), 0);
    }
}
