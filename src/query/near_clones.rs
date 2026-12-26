//! `eg query near-clones`: pairs of Rust functions whose bodies are almost,
//! but not exactly, the same.
//!
//! `eg query clones` (#216) answers "where else does this EXACT body live?".
//! The copies that bite are usually not exact: a pasted function whose
//! variables were renamed, or that grew one extra branch, is invisible to a
//! hash. This lane finds those Type-2 (renamed) and Type-3 (edited) clones
//! from facts the graph already holds: every Rust `Symbol` summary carries
//! its comment-stripped, whitespace-collapsed body (#206).
//!
//! How a pair is scored, all deterministic:
//!
//! 1. Each live Rust `function` / `method` body is re-tokenized with
//!    Tree-sitter (its leaf tokens, never a regex split). With
//!    `rename_insensitive`, identifiers become `$id` and literals `$lit`.
//! 2. The tokens become a SET of [`NEAR_CLONES_SHINGLE_WIDTH`]-token
//!    shingles (each a 128-bit BLAKE3 prefix of the joined tokens).
//! 3. Similarity is the exact Jaccard index of two shingle sets. A pair is
//!    reported when `shared * 100 >= min_similarity_percent * union`.
//!
//! The all-pairs join uses prefix filtering (AllPairs): shingles are ranked
//! rarest-first, and only the first `n - ceil(t*n) + 1` of each set are
//! indexed. If `J(x, y) >= t` the two sets share at least one indexed
//! shingle, so the filter never drops a qualifying pair; every candidate is
//! then verified exactly. The answer equals a brute-force all-pairs scan
//! (pinned by a property test below).
//!
//! Byte-identical bodies are left to `eg query clones` and only counted
//! (`exact_pairs_excluded`). No body or token text is ever emitted: rows
//! carry record IDs, paths, spans, names and integer counts.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use tree_sitter::{Parser, TreeCursor};

use super::liveness::Liveness;
use super::load_bearing::supersedes;
use super::{RepositoryIndex, path_is_under_prefix};
use crate::ir::{GraphRecord, NodeKind, SourceSpan};
use crate::languages::common::for_each_child;

/// Default `--limit` (pairs returned).
pub const NEAR_CLONES_DEFAULT_LIMIT: usize = 50;

/// Maximum accepted `--limit`.
pub const NEAR_CLONES_MAX_LIMIT: usize = 500;

/// Default `--min-similarity`, in percent.
pub const NEAR_CLONES_DEFAULT_MIN_SIMILARITY: u32 = 80;

/// Lowest accepted `--min-similarity`, in percent. Below half the shingles
/// in common a "clone" is mostly a shared idiom, and the indexed prefixes
/// grow toward the whole set.
pub const NEAR_CLONES_MIN_SIMILARITY_FLOOR: u32 = 50;

/// Default `--min-tokens`: bodies shorter than this are skipped (counted).
pub const NEAR_CLONES_DEFAULT_MIN_TOKENS: usize = 40;

/// Lowest accepted `--min-tokens`.
pub const NEAR_CLONES_MIN_TOKENS_FLOOR: usize = 10;

/// Highest accepted `--min-tokens`.
pub const NEAR_CLONES_MIN_TOKENS_CEILING: usize = 100_000;

/// Tokens per shingle. Fixed and echoed on every answer.
pub const NEAR_CLONES_SHINGLE_WIDTH: usize = 5;

/// Marker for the well-formed empty answer.
pub const NEAR_CLONES_EMPTY_REASON: &str = "no_near_clone_pairs";

/// The lane's standing disclaimer, carried on every answer.
pub const NEAR_CLONES_DISCLAIMER: &str = "Leads, not proof: similarity is the Jaccard index of \
     5-token shingle sets over comment-stripped Rust bodies. A high score means the token \
     sequences overlap, not that the functions behave alike or should be merged. \
     Byte-identical bodies are excluded here; use `eg query clones` for those.";

/// Separator between the summary header and the normalized body (#206).
const SYMBOL_BODY_MARKER: &str = "\nSource:\n";

/// Placeholder for an identifier under `rename_insensitive`.
pub(super) const ID_TOKEN: &str = "$id";

/// Placeholder for a literal under `rename_insensitive`.
pub(super) const LIT_TOKEN: &str = "$lit";

/// Options for [`near_clone_pairs`].
#[derive(Debug, Clone, Copy)]
pub struct NearClonesOptions<'a> {
    /// Keep only symbols owned by this repository.
    pub repo_scope: Option<&'a str>,
    /// Keep only symbols whose path is at or under this repo-relative prefix.
    pub under: Option<&'a str>,
    /// Report pairs at or above this Jaccard similarity, in percent.
    pub min_similarity_percent: u32,
    /// Skip bodies with fewer tokens than this.
    pub min_tokens: usize,
    /// Maximum pairs returned.
    pub limit: usize,
    /// Abstract identifiers to `$id` and literals to `$lit` (Type-2 clones).
    pub rename_insensitive: bool,
}

impl Default for NearClonesOptions<'_> {
    fn default() -> Self {
        Self {
            repo_scope: None,
            under: None,
            min_similarity_percent: NEAR_CLONES_DEFAULT_MIN_SIMILARITY,
            min_tokens: NEAR_CLONES_DEFAULT_MIN_TOKENS,
            limit: NEAR_CLONES_DEFAULT_LIMIT,
            rename_insensitive: false,
        }
    }
}

/// One side of a near-clone pair: the symbol's citable handle.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct NearCloneMember {
    /// Stable record ID of the symbol node.
    pub record_id: String,
    /// Qualified symbol name.
    pub qualified_name: String,
    /// Repo-relative file handle.
    pub repo_relative_path: String,
    /// Source span handle.
    pub span: SourceSpan,
    /// Tree-sitter leaf tokens in the body.
    pub token_count: usize,
}

/// One near-clone pair. `a.record_id < b.record_id`.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct NearClonePair {
    /// 1-based rank in the ordered answer.
    pub rank: usize,
    /// `shared_shingles * 10000 / union_shingles`, rounded down.
    pub similarity_basis_points: u32,
    /// Shingles both bodies hold.
    pub shared_shingles: usize,
    /// Shingles either body holds.
    pub union_shingles: usize,
    /// The member with the lower record ID.
    pub a: NearCloneMember,
    /// The member with the higher record ID.
    pub b: NearCloneMember,
}

/// The answer of `eg query near-clones`.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct NearClones {
    /// Standing disclaimer: rows are leads, never proof.
    pub disclaimer: &'static str,
    /// `verbatim` or `rename_insensitive`.
    pub token_mode: &'static str,
    /// Tokens per shingle.
    pub shingle_width: usize,
    /// Similarity floor applied, in percent.
    pub min_similarity_percent: u32,
    /// Token floor applied.
    pub min_tokens: usize,
    /// Live Rust function/method symbols in scope that were compared.
    pub compared_symbol_count: usize,
    /// In-scope symbols skipped for having fewer than `min_tokens` tokens.
    pub skipped_small_symbol_count: usize,
    /// In-scope symbols skipped because the summary carries no body.
    pub skipped_without_body_count: usize,
    /// Qualifying pairs left out because the bodies are byte-identical
    /// (the answer of `eg query clones`).
    pub exact_pairs_excluded: usize,
    /// Qualifying pairs before truncation.
    pub total_pair_count: usize,
    /// Pairs returned.
    pub returned_pair_count: usize,
    /// Whether `limit` cut the pair list. Never silent.
    pub truncated: bool,
    /// `"no_near_clone_pairs"` when nothing qualified: a well-formed empty
    /// answer, never an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_reason: Option<&'static str>,
    /// Pairs ordered by similarity desc, shared shingles desc, then IDs asc.
    pub pairs: Vec<NearClonePair>,
}

/// Typed failure of [`near_clone_pairs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NearClonesError {
    /// No live Rust function or method symbol in scope.
    #[error("no live Rust function or method symbol in scope")]
    NoMatch,
}

impl NearClonesError {
    /// Stable machine-readable outcome code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoMatch => "no_match",
        }
    }

    /// Process exit code for the typed outcome.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::NoMatch => 2,
        }
    }
}

/// Whether a Tree-sitter node kind is an identifier for `rename_insensitive`.
pub(super) fn is_identifier_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier" | "field_identifier" | "type_identifier" | "shorthand_field_identifier"
    )
}

/// Whether a Tree-sitter node kind is a literal for `rename_insensitive`.
/// Literal nodes are taken whole: their inner pieces are never descended.
pub(super) fn is_literal_kind(kind: &str) -> bool {
    matches!(
        kind,
        "string_literal"
            | "raw_string_literal"
            | "char_literal"
            | "integer_literal"
            | "float_literal"
            | "boolean_literal"
    )
}

/// Tree-sitter leaf tokens of a Rust body, abstracted when asked.
///
/// Returns `None` when the parser cannot produce a tree at all. A tree with
/// `ERROR` nodes still yields its leaves, deterministically.
#[must_use]
pub fn body_tokens<'b>(
    parser: &mut Parser,
    body: &'b str,
    rename_insensitive: bool,
) -> Option<Vec<&'b str>> {
    let tree = parser.parse(body, None)?;
    let mut tokens = Vec::new();
    push_leaves(&mut tree.walk(), body, rename_insensitive, &mut tokens);
    Some(tokens)
}

/// Pushes the leaf tokens under the node `cursor` is on. The one cursor moves
/// through the whole body and ends where it started.
fn push_leaves<'b>(
    cursor: &mut TreeCursor<'_>,
    body: &'b str,
    rename: bool,
    out: &mut Vec<&'b str>,
) {
    let node = cursor.node();
    let kind = node.kind();
    if rename && is_literal_kind(kind) {
        out.push(LIT_TOKEN);
        return;
    }
    if node.child_count() == 0 {
        if rename && is_identifier_kind(kind) {
            out.push(ID_TOKEN);
        } else if let Some(text) = body.get(node.byte_range()) {
            if !text.is_empty() {
                out.push(text);
            }
        }
        return;
    }
    for_each_child(cursor, false, |cursor| {
        push_leaves(cursor, body, rename, out);
    });
}

/// The sorted, deduplicated shingle set of a token sequence.
///
/// Each shingle is the first 128 bits of BLAKE3 over the window's tokens,
/// each followed by a `0x1f` unit separator.
#[must_use]
pub fn shingle_set(tokens: &[&str], width: usize) -> Vec<u128> {
    if tokens.is_empty() || width == 0 {
        return Vec::new();
    }
    let width = width.min(tokens.len());
    // Consecutive windows overlap, so the separated tokens are laid out once
    // and each window is hashed as one slice of them.
    let mut joined: Vec<u8> = Vec::new();
    let mut starts: Vec<usize> = vec![0];
    for token in tokens {
        joined.extend_from_slice(token.as_bytes());
        joined.push(0x1f);
        starts.push(joined.len());
    }
    let mut set: Vec<u128> = starts
        .windows(width + 1)
        .map(|window| {
            let digest = blake3::hash(&joined[window[0]..window[width]]);
            let mut head = [0u8; 16];
            head.copy_from_slice(&digest.as_bytes()[..16]);
            u128::from_le_bytes(head)
        })
        .collect();
    set.sort_unstable();
    set.dedup();
    set
}

/// `ceil(percent * n / 100)`: the fewest shared shingles a set of size `n`
/// can have with any partner at `percent` similarity.
const fn min_overlap(percent: u32, n: usize) -> usize {
    (percent as usize * n).div_ceil(100)
}

/// Shared elements of two ascending, deduplicated slices.
fn intersection_size(x: &[u32], y: &[u32]) -> usize {
    let (mut i, mut j, mut shared) = (0, 0, 0);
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
    shared
}

/// One pair the join found: indexes into the candidate list plus counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinedPair {
    /// Lower candidate index.
    pub left: usize,
    /// Higher candidate index.
    pub right: usize,
    /// Shared shingles.
    pub shared: usize,
    /// Union of shingles.
    pub union: usize,
}

/// Whether `shared / union >= percent / 100`, in integers.
const fn qualifies(shared: usize, union: usize, percent: u32) -> bool {
    union > 0 && shared * 100 >= percent as usize * union
}

/// Every pair of `sets` at or above `percent` Jaccard similarity, by the
/// AllPairs prefix-filter join. Pairs come back sorted by `(left, right)`.
///
/// `sets` are arbitrary `u128` shingle sets (ascending, deduplicated).
#[must_use]
pub fn similarity_join(sets: &[Vec<u128>], percent: u32) -> Vec<JoinedPair> {
    // Rank shingles rarest-first; ties break on the hash so the order is
    // total and independent of input order.
    let mut frequency: HashMap<u128, u32> = HashMap::new();
    for set in sets {
        for &shingle in set {
            *frequency.entry(shingle).or_default() += 1;
        }
    }
    let mut order: Vec<(u32, u128)> = frequency.into_iter().map(|(h, f)| (f, h)).collect();
    order.sort_unstable();
    let rank: HashMap<u128, u32> = order
        .iter()
        .enumerate()
        .map(|(r, &(_, h))| (h, u32::try_from(r).unwrap_or(u32::MAX)))
        .collect();
    let ranked: Vec<Vec<u32>> = sets
        .iter()
        .map(|set| {
            let mut r: Vec<u32> = set.iter().map(|h| rank[h]).collect();
            r.sort_unstable();
            r
        })
        .collect();

    // Probe in (size, index) order so every earlier set is no larger.
    let mut probe_order: Vec<usize> = (0..sets.len()).collect();
    probe_order.sort_by_key(|&i| (ranked[i].len(), i));

    let mut postings: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut pairs = Vec::new();
    for &x in &probe_order {
        let xs = &ranked[x];
        if xs.is_empty() {
            continue;
        }
        let need = min_overlap(percent, xs.len());
        let prefix = xs.len() - need + 1;
        let mut candidates: BTreeSet<usize> = BTreeSet::new();
        for token in &xs[..prefix] {
            if let Some(list) = postings.get(token) {
                for &y in list {
                    if ranked[y].len() >= need {
                        candidates.insert(y);
                    }
                }
            }
        }
        for y in candidates {
            let ys = &ranked[y];
            let shared = intersection_size(xs, ys);
            let union = xs.len() + ys.len() - shared;
            if qualifies(shared, union, percent) {
                pairs.push(JoinedPair {
                    left: x.min(y),
                    right: x.max(y),
                    shared,
                    union,
                });
            }
        }
        for &token in &xs[..prefix] {
            postings.entry(token).or_default().push(x);
        }
    }
    pairs.sort_unstable_by_key(|p| (p.left, p.right));
    pairs
}

/// A compared symbol: its handle, exact-body hash and shingle set.
struct Candidate {
    member: NearCloneMember,
    body_hash: blake3::Hash,
    shingles: Vec<u128>,
}

/// The compared corpus: candidates in record-ID order plus the skip counts.
struct Corpus {
    candidates: Vec<Candidate>,
    skipped_small: usize,
    skipped_without_body: usize,
}

/// One live Rust function or method body in scope, before tokenizing.
pub(super) struct LiveBody<'r> {
    /// Stable record ID of the symbol node.
    pub(super) id: &'r str,
    /// Qualified symbol name.
    pub(super) name: &'r str,
    /// Repo-relative file handle.
    pub(super) path: &'r str,
    /// Source span handle.
    pub(super) span: SourceSpan,
    /// The comment-stripped, whitespace-collapsed body (#206).
    pub(super) body: &'r str,
}

impl LiveBody<'_> {
    /// The citable member handle for this body with `token_count` tokens.
    pub(super) fn member(&self, token_count: usize) -> NearCloneMember {
        NearCloneMember {
            record_id: self.id.to_owned(),
            qualified_name: self.name.to_owned(),
            repo_relative_path: self.path.to_owned(),
            span: self.span,
            token_count,
        }
    }
}

/// Live Rust function/method bodies in scope, in record-ID order.
pub(super) struct LiveBodies<'r> {
    /// Bodies in record-ID order.
    pub(super) bodies: Vec<LiveBody<'r>>,
    /// In-scope symbols whose summary carries no body.
    pub(super) skipped_without_body: usize,
}

/// One version per live Rust function or method symbol in scope, with its
/// stored body. Shared by `near-clones` and `rename-slips` so both lanes
/// read the same corpus.
///
/// One version speaks for each record ID: temporal versions are picked by
/// `(valid_time, git_commit)`, otherwise the last write wins; tombstoned IDs
/// drop out.
///
/// # Errors
///
/// [`NearClonesError::NoMatch`] when no live Rust function or method symbol
/// is in scope.
pub(super) fn live_rust_function_bodies<'r>(
    records: &'r [GraphRecord],
    index: &RepositoryIndex,
    repo_scope: Option<&str>,
    under: Option<&str>,
) -> Result<LiveBodies<'r>, NearClonesError> {
    let liveness = Liveness::new(records);
    let mut symbols: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
    for record in records {
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            ..
        } = record
        else {
            continue;
        };
        if liveness.deleted(id) {
            continue;
        }
        match symbols.entry(id.as_str()) {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(record);
            }
            std::collections::btree_map::Entry::Occupied(mut o) => {
                if supersedes(record, o.get()) {
                    o.insert(record);
                }
            }
        }
    }

    let mut in_scope = 0usize;
    let mut skipped_without_body = 0usize;
    let mut bodies: Vec<LiveBody<'r>> = Vec::new();
    for (&id, record) in &symbols {
        let GraphRecord::Node {
            repo_relative_path: Some(path),
            span: Some(span),
            name: Some(name),
            language,
            symbol_kind,
            summary,
            ..
        } = record
        else {
            continue;
        };
        if language.as_deref() != Some("rust")
            || !matches!(symbol_kind.as_deref(), Some("function" | "method"))
        {
            continue;
        }
        if repo_scope.is_some_and(|repo| index.owner_of(id) != Some(repo)) {
            continue;
        }
        if under.is_some_and(|prefix| !path_is_under_prefix(path, prefix)) {
            continue;
        }
        in_scope += 1;
        let Some(body) = stored_body(summary) else {
            skipped_without_body += 1;
            continue;
        };
        bodies.push(LiveBody {
            id,
            name,
            path,
            span: *span,
            body,
        });
    }
    if in_scope == 0 {
        return Err(NearClonesError::NoMatch);
    }
    Ok(LiveBodies {
        bodies,
        skipped_without_body,
    })
}

/// The comment-stripped, whitespace-collapsed body a symbol summary stores
/// after its `Source:` marker (#206), or `None` when it stores no body.
pub(super) fn stored_body(summary: &str) -> Option<&str> {
    summary
        .find(SYMBOL_BODY_MARKER)
        .map(|at| &summary[at + SYMBOL_BODY_MARKER.len()..])
        .filter(|body| !body.trim().is_empty())
}

/// A Rust Tree-sitter parser, or `None` when the grammar cannot load (every
/// body then counts as having no usable body, never a panic).
pub(super) fn rust_parser() -> Option<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_ok()
        .then_some(parser)
}

/// Collects the compared candidates: one version per live Rust function or
/// method symbol in scope, tokenized and shingled.
fn collect_corpus(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &NearClonesOptions<'_>,
) -> Result<Corpus, NearClonesError> {
    let LiveBodies {
        bodies,
        mut skipped_without_body,
    } = live_rust_function_bodies(records, index, options.repo_scope, options.under)?;
    let mut parser = rust_parser();
    let mut skipped_small = 0usize;
    let mut candidates: Vec<Candidate> = Vec::new();
    for live in &bodies {
        let tokens = parser
            .as_mut()
            .and_then(|parser| body_tokens(parser, live.body, options.rename_insensitive));
        let Some(tokens) = tokens else {
            skipped_without_body += 1;
            continue;
        };
        if tokens.len() < options.min_tokens {
            skipped_small += 1;
            continue;
        }
        candidates.push(Candidate {
            member: live.member(tokens.len()),
            body_hash: blake3::hash(live.body.as_bytes()),
            shingles: shingle_set(&tokens, NEAR_CLONES_SHINGLE_WIDTH),
        });
    }
    Ok(Corpus {
        candidates,
        skipped_small,
        skipped_without_body,
    })
}

/// Finds near-clone pairs among live Rust function and method symbols.
///
/// `records` is the corpus to read (the CLI passes the HEAD-anchored view by
/// default). One version speaks for each record ID: temporal versions are
/// picked by `(valid_time, git_commit)`, otherwise the last write wins;
/// tombstoned IDs drop out.
///
/// # Errors
///
/// [`NearClonesError::NoMatch`] when no live Rust function or method symbol
/// is in scope.
pub fn near_clone_pairs(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &NearClonesOptions<'_>,
) -> Result<NearClones, NearClonesError> {
    let Corpus {
        candidates,
        skipped_small,
        skipped_without_body,
    } = collect_corpus(records, index, options)?;
    let sets: Vec<Vec<u128>> = candidates.iter().map(|c| c.shingles.clone()).collect();
    let mut exact_pairs_excluded = 0usize;
    let mut pairs: Vec<NearClonePair> = Vec::new();
    for joined in similarity_join(&sets, options.min_similarity_percent) {
        let (left, right) = (&candidates[joined.left], &candidates[joined.right]);
        if left.body_hash == right.body_hash {
            exact_pairs_excluded += 1;
            continue;
        }
        // Candidates are in record-ID order, so `left` holds the lower ID.
        let basis_points = joined.shared * 10_000 / joined.union;
        pairs.push(NearClonePair {
            rank: 0,
            similarity_basis_points: u32::try_from(basis_points).unwrap_or(10_000),
            shared_shingles: joined.shared,
            union_shingles: joined.union,
            a: left.member.clone(),
            b: right.member.clone(),
        });
    }
    // Similarity desc by exact cross-multiplication, then shared desc, then IDs.
    pairs.sort_by(|p, q| {
        let lhs = q.shared_shingles as u128 * p.union_shingles as u128;
        let rhs = p.shared_shingles as u128 * q.union_shingles as u128;
        lhs.cmp(&rhs)
            .then_with(|| q.shared_shingles.cmp(&p.shared_shingles))
            .then_with(|| p.a.record_id.cmp(&q.a.record_id))
            .then_with(|| p.b.record_id.cmp(&q.b.record_id))
    });
    let total_pair_count = pairs.len();
    let truncated = total_pair_count > options.limit;
    pairs.truncate(options.limit);
    for (i, pair) in pairs.iter_mut().enumerate() {
        pair.rank = i + 1;
    }

    Ok(NearClones {
        disclaimer: NEAR_CLONES_DISCLAIMER,
        token_mode: if options.rename_insensitive {
            "rename_insensitive"
        } else {
            "verbatim"
        },
        shingle_width: NEAR_CLONES_SHINGLE_WIDTH,
        min_similarity_percent: options.min_similarity_percent,
        min_tokens: options.min_tokens,
        compared_symbol_count: candidates.len(),
        skipped_small_symbol_count: skipped_small,
        skipped_without_body_count: skipped_without_body,
        exact_pairs_excluded,
        total_pair_count,
        returned_pair_count: pairs.len(),
        truncated,
        empty_reason: (total_pair_count == 0).then_some(NEAR_CLONES_EMPTY_REASON),
        pairs,
    })
}

/// Marker for the well-formed empty `--families` answer.
pub const NEAR_CLONE_FAMILIES_EMPTY_REASON: &str = "no_near_clone_families";

/// The `--families` disclaimer, carried on every families answer.
pub const NEAR_CLONE_FAMILIES_DISCLAIMER: &str = "Leads, not proof: a family is a connected \
     component of the near-clone pairs (single linkage), so two members can be linked only \
     through a third; `min_similarity_basis_points` is over every member pair, not only the \
     links. Byte-identical copies are family members here. `duplicate_tokens` estimates the \
     tokens one shared copy would remove, not the cost or safety of merging. The most \
     divergent member is the copy least like its siblings: check whether a fix landed in it \
     alone, or skipped it.";

/// One member of a near-clone family.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct NearCloneFamilyMember {
    /// The member's citable handle.
    #[serde(flatten)]
    pub member: NearCloneMember,
    /// Mean similarity to every other member, in basis points (each pair's
    /// `shared * 10000 / union` rounded down, the mean rounded down).
    pub mean_similarity_basis_points: u32,
}

/// One near-clone family: a connected component of qualifying pairs.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct NearCloneFamily {
    /// 1-based rank in the ordered answer.
    pub rank: usize,
    /// Members in the family (at least 2).
    pub member_count: usize,
    /// Distinct normalized bodies among the members (1: all byte-identical).
    pub distinct_body_count: usize,
    /// Distinct files the members live in.
    pub file_count: usize,
    /// Qualifying pairs inside the family, byte-identical pairs included.
    pub linked_pair_count: usize,
    /// Lowest similarity over EVERY member pair, linked or not.
    pub min_similarity_basis_points: u32,
    /// Highest similarity over every member pair.
    pub max_similarity_basis_points: u32,
    /// Sum of the members' token counts.
    pub total_tokens: usize,
    /// `total_tokens` minus the largest member's: the tokens one shared copy
    /// would remove. The ranking key.
    pub duplicate_tokens: usize,
    /// Record ID of the member with the lowest mean similarity to the rest
    /// (ties: lower record ID). Absent for a two-member family, where the
    /// relation is symmetric.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub most_divergent_record_id: Option<String>,
    /// Members in record-ID order.
    pub members: Vec<NearCloneFamilyMember>,
}

/// The answer of `eg query near-clones --families`.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct NearCloneFamilies {
    /// Standing disclaimer: rows are leads, never proof.
    pub disclaimer: &'static str,
    /// Always `"families"`.
    pub grouping: &'static str,
    /// `verbatim` or `rename_insensitive`.
    pub token_mode: &'static str,
    /// Tokens per shingle.
    pub shingle_width: usize,
    /// Similarity floor applied to links, in percent.
    pub min_similarity_percent: u32,
    /// Token floor applied.
    pub min_tokens: usize,
    /// Live Rust function/method symbols in scope that were compared.
    pub compared_symbol_count: usize,
    /// In-scope symbols skipped for having fewer than `min_tokens` tokens.
    pub skipped_small_symbol_count: usize,
    /// In-scope symbols skipped because the summary carries no body.
    pub skipped_without_body_count: usize,
    /// Qualifying pairs across all families, byte-identical ones included.
    pub linked_pair_count: usize,
    /// How many of `linked_pair_count` are byte-identical.
    pub exact_pair_count: usize,
    /// Symbols that belong to some family.
    pub family_member_count: usize,
    /// Families before truncation.
    pub total_family_count: usize,
    /// Families returned.
    pub returned_family_count: usize,
    /// Whether `limit` cut the family list. Never silent.
    pub truncated: bool,
    /// `"no_near_clone_families"` when nothing qualified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_reason: Option<&'static str>,
    /// Families ordered by `duplicate_tokens` desc, `member_count` desc,
    /// `min_similarity_basis_points` desc, then first member record ID asc.
    pub families: Vec<NearCloneFamily>,
}

/// Connected components of `node_count` nodes under `pairs` (indexes into
/// the nodes). Isolated nodes are left out. Each component is ascending, and
/// components are ordered by their smallest node.
#[must_use]
pub fn connected_components(node_count: usize, pairs: &[(usize, usize)]) -> Vec<Vec<usize>> {
    fn root(parent: &mut [usize], mut node: usize) -> usize {
        while parent[node] != node {
            parent[node] = parent[parent[node]];
            node = parent[node];
        }
        node
    }
    let mut parent: Vec<usize> = (0..node_count).collect();
    let mut linked = vec![false; node_count];
    for &(x, y) in pairs {
        linked[x] = true;
        linked[y] = true;
        let (rx, ry) = (root(&mut parent, x), root(&mut parent, y));
        // Union toward the smaller root, so a root is its component's minimum.
        if rx != ry {
            parent[rx.max(ry)] = rx.min(ry);
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (node, &is_linked) in linked.iter().enumerate() {
        if is_linked {
            let r = root(&mut parent, node);
            groups.entry(r).or_default().push(node);
        }
    }
    groups.into_values().collect()
}

/// `shared * 10000 / union` of two ascending shingle sets, rounded down.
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
        return 10_000;
    }
    u32::try_from(shared * 10_000 / union).unwrap_or(10_000)
}

/// Groups near-clone pairs into families: connected components of every
/// qualifying pair, byte-identical pairs included.
///
/// Uses the same corpus, tokens, shingles and join as [`near_clone_pairs`];
/// `options.limit` caps families instead of pairs.
///
/// # Errors
///
/// [`NearClonesError::NoMatch`] when no live Rust function or method symbol
/// is in scope.
pub fn near_clone_families(
    records: &[GraphRecord],
    index: &RepositoryIndex,
    options: &NearClonesOptions<'_>,
) -> Result<NearCloneFamilies, NearClonesError> {
    let Corpus {
        candidates,
        skipped_small,
        skipped_without_body,
    } = collect_corpus(records, index, options)?;
    let sets: Vec<Vec<u128>> = candidates.iter().map(|c| c.shingles.clone()).collect();
    let joined = similarity_join(&sets, options.min_similarity_percent);
    let exact_pair_count = joined
        .iter()
        .filter(|p| candidates[p.left].body_hash == candidates[p.right].body_hash)
        .count();
    let links: Vec<(usize, usize)> = joined.iter().map(|p| (p.left, p.right)).collect();
    let components = connected_components(candidates.len(), &links);
    let mut component_of = vec![usize::MAX; candidates.len()];
    for (c, members) in components.iter().enumerate() {
        for &m in members {
            component_of[m] = c;
        }
    }
    let mut links_per_component = vec![0usize; components.len()];
    for &(left, _) in &links {
        links_per_component[component_of[left]] += 1;
    }

    let mut families: Vec<NearCloneFamily> = components
        .iter()
        .zip(&links_per_component)
        .map(|(members, &linked_pair_count)| family_of(&candidates, members, linked_pair_count))
        .collect();
    families.sort_by(|p, q| {
        q.duplicate_tokens
            .cmp(&p.duplicate_tokens)
            .then_with(|| q.member_count.cmp(&p.member_count))
            .then_with(|| {
                q.min_similarity_basis_points
                    .cmp(&p.min_similarity_basis_points)
            })
            .then_with(|| {
                p.members[0]
                    .member
                    .record_id
                    .cmp(&q.members[0].member.record_id)
            })
    });
    let family_member_count = families.iter().map(|f| f.member_count).sum();
    let total_family_count = families.len();
    let truncated = total_family_count > options.limit;
    families.truncate(options.limit);
    for (i, family) in families.iter_mut().enumerate() {
        family.rank = i + 1;
    }

    Ok(NearCloneFamilies {
        disclaimer: NEAR_CLONE_FAMILIES_DISCLAIMER,
        grouping: "families",
        token_mode: if options.rename_insensitive {
            "rename_insensitive"
        } else {
            "verbatim"
        },
        shingle_width: NEAR_CLONES_SHINGLE_WIDTH,
        min_similarity_percent: options.min_similarity_percent,
        min_tokens: options.min_tokens,
        compared_symbol_count: candidates.len(),
        skipped_small_symbol_count: skipped_small,
        skipped_without_body_count: skipped_without_body,
        linked_pair_count: links.len(),
        exact_pair_count,
        family_member_count,
        total_family_count,
        returned_family_count: families.len(),
        truncated,
        empty_reason: (total_family_count == 0).then_some(NEAR_CLONE_FAMILIES_EMPTY_REASON),
        families,
    })
}

/// Builds one family from its member indexes (ascending, so record-ID order).
fn family_of(
    candidates: &[Candidate],
    members: &[usize],
    linked_pair_count: usize,
) -> NearCloneFamily {
    let k = members.len();
    let mut sums = vec![0u64; k];
    let (mut min_bp, mut max_bp) = (u32::MAX, 0u32);
    for i in 0..k {
        for j in i + 1..k {
            let bp = similarity_basis_points(
                &candidates[members[i]].shingles,
                &candidates[members[j]].shingles,
            );
            sums[i] += u64::from(bp);
            sums[j] += u64::from(bp);
            min_bp = min_bp.min(bp);
            max_bp = max_bp.max(bp);
        }
    }
    let others = (k as u64).saturating_sub(1).max(1);
    let family_members: Vec<NearCloneFamilyMember> = members
        .iter()
        .zip(&sums)
        .map(|(&m, &sum)| NearCloneFamilyMember {
            member: candidates[m].member.clone(),
            mean_similarity_basis_points: u32::try_from(sum / others).unwrap_or(10_000),
        })
        .collect();
    let most_divergent_record_id = (k >= 3)
        .then(|| {
            family_members
                .iter()
                .min_by(|a, b| {
                    a.mean_similarity_basis_points
                        .cmp(&b.mean_similarity_basis_points)
                        .then_with(|| a.member.record_id.cmp(&b.member.record_id))
                })
                .map(|m| m.member.record_id.clone())
        })
        .flatten();
    let distinct_body_count = members
        .iter()
        .map(|&m| *candidates[m].body_hash.as_bytes())
        .collect::<BTreeSet<_>>()
        .len();
    let file_count = family_members
        .iter()
        .map(|m| m.member.repo_relative_path.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let total_tokens: usize = family_members.iter().map(|m| m.member.token_count).sum();
    let largest = family_members
        .iter()
        .map(|m| m.member.token_count)
        .max()
        .unwrap_or(0);
    NearCloneFamily {
        rank: 0,
        member_count: k,
        distinct_body_count,
        file_count,
        linked_pair_count,
        min_similarity_basis_points: min_bp,
        max_similarity_basis_points: max_bp,
        total_tokens,
        duplicate_tokens: total_tokens - largest,
        most_divergent_record_id,
        members: family_members,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Brute-force all-pairs Jaccard: the oracle the prefix-filter join must
    /// match exactly.
    fn brute_force(sets: &[Vec<u128>], percent: u32) -> Vec<JoinedPair> {
        let mut out = Vec::new();
        for left in 0..sets.len() {
            for right in left + 1..sets.len() {
                let a: BTreeSet<u128> = sets[left].iter().copied().collect();
                let b: BTreeSet<u128> = sets[right].iter().copied().collect();
                let shared = a.intersection(&b).count();
                let union = a.union(&b).count();
                if qualifies(shared, union, percent) {
                    out.push(JoinedPair {
                        left,
                        right,
                        shared,
                        union,
                    });
                }
            }
        }
        out
    }

    /// Small deterministic generator (SplitMix64) so the property test needs
    /// no extra crate and replays identically.
    struct SplitMix(u64);
    impl SplitMix {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Property: on random families (with planted near-duplicates), the
    /// prefix-filter join equals brute force at every threshold.
    #[test]
    fn prefix_join_equals_brute_force_on_random_families() {
        let mut rng = SplitMix(0x5eed);
        for _round in 0..200 {
            let universe = 1 + rng.below(60);
            let count = 2 + usize::try_from(rng.below(14)).unwrap();
            let mut sets: Vec<Vec<u128>> = Vec::new();
            for i in 0..count {
                let set: BTreeSet<u128> = if i > 0 && rng.below(2) == 0 {
                    // Mutate an earlier set: drop and add a few elements.
                    let base = &sets[usize::try_from(rng.below(i as u64)).unwrap()];
                    let mut s: BTreeSet<u128> =
                        base.iter().copied().filter(|_| rng.below(8) != 0).collect();
                    for _ in 0..rng.below(3) {
                        s.insert(u128::from(rng.below(universe)));
                    }
                    s
                } else {
                    let len = rng.below(25);
                    (0..len).map(|_| u128::from(rng.below(universe))).collect()
                };
                sets.push(set.into_iter().collect());
            }
            for percent in [50, 60, 75, 80, 90, 100] {
                assert_eq!(
                    similarity_join(&sets, percent),
                    brute_force(&sets, percent),
                    "percent {percent} sets {sets:?}"
                );
            }
        }
    }

    #[test]
    fn join_is_independent_of_input_order_up_to_reindexing() {
        let sets: Vec<Vec<u128>> = vec![
            vec![1, 2, 3, 4, 5],
            vec![1, 2, 3, 4, 6],
            vec![7, 8, 9],
            vec![1, 2, 3, 4, 5, 6],
        ];
        let forward = similarity_join(&sets, 60);
        let reversed: Vec<Vec<u128>> = sets.iter().rev().cloned().collect();
        let n = sets.len() - 1;
        let mut back: Vec<JoinedPair> = similarity_join(&reversed, 60)
            .into_iter()
            .map(|p| JoinedPair {
                left: (n - p.left).min(n - p.right),
                right: (n - p.left).max(n - p.right),
                ..p
            })
            .collect();
        back.sort_unstable_by_key(|p| (p.left, p.right));
        assert_eq!(forward, back);
    }

    #[test]
    fn rename_insensitive_tokens_abstract_names_and_literals() {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let a = body_tokens(&mut parser, "fn f(x: u32) -> u32 { x + 1 }", true).unwrap();
        let b = body_tokens(&mut parser, "fn g(y: u32) -> u32 { y + 42 }", true).unwrap();
        assert_eq!(a, b);
        assert!(a.contains(&ID_TOKEN) && a.contains(&LIT_TOKEN));
        // `u32` is a primitive type, kept verbatim.
        assert!(a.contains(&"u32"));
        let verbatim = body_tokens(&mut parser, "fn f(x: u32) -> u32 { x + 1 }", false).unwrap();
        assert_eq!(
            verbatim,
            [
                "fn", "f", "(", "x", ":", "u32", ")", "->", "u32", "{", "x", "+", "1", "}"
            ]
        );
    }

    #[test]
    fn string_literal_is_one_token_when_renamed() {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let t = body_tokens(&mut parser, r#"fn f() { g("a b \n c") }"#, true).unwrap();
        assert_eq!(t.iter().filter(|t| **t == LIT_TOKEN).count(), 1);
    }

    #[test]
    fn shingle_set_is_sorted_deduplicated_and_order_sensitive() {
        let s = shingle_set(&["a", "b", "a", "b", "a", "b"], 2);
        assert_eq!(s.len(), 2, "ab and ba");
        assert!(s.windows(2).all(|w| w[0] < w[1]));
        assert_ne!(shingle_set(&["a", "b"], 2), shingle_set(&["b", "a"], 2));
        // Separator: ["ab","c"] and ["a","bc"] never collide.
        assert_ne!(shingle_set(&["ab", "c"], 2), shingle_set(&["a", "bc"], 2));
        assert_eq!(
            shingle_set(&["x"], 5).len(),
            1,
            "short input is one shingle"
        );
        assert!(shingle_set(&[], 5).is_empty());
    }

    /// The definition of a shingle set, one hasher per window: the oracle for
    /// [`shingle_set`].
    fn shingle_set_by_definition(tokens: &[&str], width: usize) -> Vec<u128> {
        let set: BTreeSet<u128> = tokens
            .windows(width.min(tokens.len()))
            .map(|window| {
                let mut hasher = blake3::Hasher::new();
                for token in window {
                    hasher.update(token.as_bytes());
                    hasher.update(&[0x1f]);
                }
                let mut head = [0u8; 16];
                head.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
                u128::from_le_bytes(head)
            })
            .collect();
        set.into_iter().collect()
    }

    #[test]
    fn shingle_set_matches_its_definition() {
        // Longer than one BLAKE3 chunk (1,024 bytes), and not ASCII.
        let long = "é".repeat(700);
        let words = ["a", "b", "", "fn", "::", long.as_str()];
        let mut rng = SplitMix(0xb1a4);
        for len in 1..60usize {
            let tokens: Vec<&str> = (0..len)
                .map(|_| words[usize::try_from(rng.below(words.len() as u64)).unwrap()])
                .collect();
            for width in [1, 2, NEAR_CLONES_SHINGLE_WIDTH, 100] {
                assert_eq!(
                    shingle_set(&tokens, width),
                    shingle_set_by_definition(&tokens, width),
                    "width {width} tokens {tokens:?}"
                );
            }
        }
    }

    /// BFS oracle for [`connected_components`].
    fn bfs_components(n: usize, pairs: &[(usize, usize)]) -> Vec<Vec<usize>> {
        let mut adjacency = vec![Vec::new(); n];
        for &(x, y) in pairs {
            adjacency[x].push(y);
            adjacency[y].push(x);
        }
        let mut seen = vec![false; n];
        let mut out = Vec::new();
        for start in 0..n {
            if seen[start] || adjacency[start].is_empty() {
                continue;
            }
            let mut component = vec![start];
            seen[start] = true;
            let mut frontier = vec![start];
            while let Some(node) = frontier.pop() {
                for &next in &adjacency[node] {
                    if !seen[next] {
                        seen[next] = true;
                        component.push(next);
                        frontier.push(next);
                    }
                }
            }
            component.sort_unstable();
            out.push(component);
        }
        out
    }

    /// Property: union-find components equal BFS components on random
    /// graphs, independent of pair order, and partition the linked nodes.
    #[test]
    fn components_equal_bfs_and_partition_linked_nodes() {
        let mut rng = SplitMix(0xfa31);
        for _round in 0..300 {
            let n = 1 + usize::try_from(rng.below(30)).unwrap();
            let edges = usize::try_from(rng.below(40)).unwrap();
            let mut pairs: Vec<(usize, usize)> = Vec::new();
            for _ in 0..edges {
                let x = usize::try_from(rng.below(n as u64)).unwrap();
                let y = usize::try_from(rng.below(n as u64)).unwrap();
                if x != y {
                    pairs.push((x.min(y), x.max(y)));
                }
            }
            let got = connected_components(n, &pairs);
            assert_eq!(got, bfs_components(n, &pairs), "pairs {pairs:?}");
            let mut reversed = pairs.clone();
            reversed.reverse();
            assert_eq!(got, connected_components(n, &reversed));
            // Partition: every linked node in exactly one component, every
            // pair inside one component.
            let mut owner = vec![None; n];
            for (c, members) in got.iter().enumerate() {
                assert!(members.len() >= 2);
                for &m in members {
                    assert!(owner[m].is_none(), "node {m} in two components");
                    owner[m] = Some(c);
                }
            }
            for &(x, y) in &pairs {
                assert!(owner[x].is_some() && owner[x] == owner[y]);
            }
        }
    }

    #[test]
    fn similarity_basis_points_rounds_down() {
        assert_eq!(similarity_basis_points(&[1, 2, 3], &[1, 2, 3]), 10_000);
        // 2 shared of 3 in the union: 6666.67 rounds to 6666.
        assert_eq!(similarity_basis_points(&[1, 2], &[1, 2, 3]), 6_666);
        assert_eq!(similarity_basis_points(&[1], &[2]), 0);
        assert_eq!(similarity_basis_points(&[], &[]), 10_000);
    }

    #[test]
    fn min_overlap_rounds_up() {
        assert_eq!(min_overlap(80, 10), 8);
        assert_eq!(min_overlap(80, 11), 9);
        assert_eq!(min_overlap(100, 7), 7);
        assert_eq!(min_overlap(50, 1), 1);
    }
}
