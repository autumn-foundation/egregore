//! `eg query error-owners <handle>`: route a runtime error signature to the
//! people most likely to know the code its backtrace lands in.
//!
//! A read-time JOIN of two lanes that never met: the `error-context` (#324)
//! handle resolution + `FRAME_RESOLVES_TO` frames (#322), and the `ownership`
//! (#245) per-file authorship shares. Each resolved frame lands on a code
//! record; that record's file is looked up in the ownership map at the
//! repository head; and each author's share of each landed file is weighted by
//! the number of frames that landed there.
//!
//! The score is a closed-form ratio with a documented meaning:
//!
//! ```text
//! score(author) = Σ_paths frame_hits(path) × share(author, path)
//!                 ────────────────────────────────────────────
//!                            Σ_paths frame_hits(path)
//! ```
//!
//! i.e. the fraction of the signature's ROUTED frame mass that lands in
//! commits this author made. Every score lies in `[0, 1]`, and the scores of
//! all owners plus `unowned_frame_share` sum to `1` (up to float rounding) —
//! frame mass that lands on a file with no ownership row is reported as
//! unowned, never redistributed onto the authors that do exist.
//!
//! Mints no edge, adds no node kind, edge label, or trust class. Pure and
//! deterministic: no I/O, no wall clock, byte-identical across runs.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::{
    ErrorContextError, OWNERSHIP_MAX_LIMIT, OwnershipError, OwnershipOptions, RepositoryIndex,
    error_context, ownership_map,
};
use crate::ir::GraphRecord;
use crate::temporal_status::SupersessionMode;

/// Always-present advisory carried on every `error-owners` answer.
pub const ERROR_OWNERS_DISCLAIMER: &str = "Candidate owners are ROUTING LEADS for triage, never \
proof of fault, blame, or responsibility: a resolved frame proves the backtrace NAMES a symbol, \
not that the symbol caused the error, and ownership shares are empirical Git authorship history, \
never declared ownership, CODEOWNERS, review authority, or expertise. Only frames labeled \
`resolved` or `path_only` are routed; `ambiguous`/`unresolved` frames are tallied, never guessed.";

/// Frame-resolution labels whose target is trusted enough to route on.
const ROUTABLE_RESOLUTIONS: [&str; 2] = ["path_only", "resolved"];

/// Options for [`error_owners`].
#[derive(Debug, Clone, Copy)]
pub struct ErrorOwnersOptions<'q> {
    /// Restrict both the signature resolution and the ownership join to one
    /// repository record ID.
    pub repo_scope: Option<&'q str>,
    /// Bus-factor threshold forwarded to the ownership join (`1..=100`).
    pub threshold_percent: u32,
    /// Maximum number of candidate owners returned (1 through [`ERROR_OWNERS_MAX_LIMIT`]).
    pub limit: usize,
    /// Whether records came from an embedded (`--data-dir`) store.
    pub embedded_source: bool,
}

/// Default candidate-owner row cap.
pub const ERROR_OWNERS_DEFAULT_LIMIT: usize = 10;
/// Maximum candidate-owner row cap.
pub const ERROR_OWNERS_MAX_LIMIT: usize = 200;

/// One frame citation on a routed path.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct FrameCitation {
    /// The `ErrorSignature` the frame belongs to.
    pub signature_id: String,
    /// Zero-based backtrace frame index.
    pub frame_index: u32,
    /// Closed frame-resolution label (`resolved` / `path_only`).
    pub frame_resolution: String,
    /// The code-graph record the frame resolved to.
    pub target_record_id: String,
}

/// One author's share of one routed path.
#[derive(Debug, Clone, Serialize)]
pub struct PathAuthor {
    /// Recorded author name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    /// Recorded author email (redaction-eligible PII, same contract as `ownership`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
    /// Distinct in-scope commits this author made to the path.
    pub commits: usize,
    /// `commits / total_commits` for the path.
    pub share: f64,
}

/// One file the signature's frames landed in.
#[derive(Debug, Clone, Serialize)]
pub struct RoutedPath {
    /// Owning repository record ID, when attributed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// Repo-relative path of the landed file.
    pub repo_relative_path: String,
    /// Number of routed frames landing in this file.
    pub frame_hits: usize,
    /// Every frame landing here, sorted.
    pub frames: Vec<FrameCitation>,
    /// `owned` when an ownership row exists at the anchor; `path_not_at_anchor`
    /// when the file is gone at head (or never had a `File` node in history);
    /// `no_history` when the file's repository carries no `Commit` history.
    pub ownership_status: &'static str,
    /// The `File` record ID of the ownership row (`owned` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_record_id: Option<String>,
    /// Anchor commit the ownership row was computed at (`owned` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_commit: Option<String>,
    /// Distinct commits touching the file (`owned` only; `0` otherwise).
    pub total_commits: usize,
    /// Bus factor at the requested threshold (`owned` only; `0` otherwise).
    pub bus_factor: usize,
    /// Ranked authors of the file (empty unless `owned`).
    pub authors: Vec<PathAuthor>,
}

/// One file a candidate owner's score draws from.
#[derive(Debug, Clone, Serialize)]
pub struct OwnerFile {
    /// Repo-relative path of the file.
    pub repo_relative_path: String,
    /// `File` record ID (citation handle).
    pub file_record_id: String,
    /// Frames landing in the file.
    pub frame_hits: usize,
    /// The author's ownership share of the file.
    pub share: f64,
    /// The author's distinct commits to the file.
    pub commits: usize,
}

/// One ranked candidate owner.
#[derive(Debug, Clone, Serialize)]
pub struct CandidateOwner {
    /// One-based rank.
    pub rank: usize,
    /// Recorded author name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    /// Recorded author email (redaction-eligible PII).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
    /// Fraction of routed frame mass this author owns (`[0, 1]`).
    pub score: f64,
    /// Routed frames landing in files this author has touched.
    pub frame_hits: usize,
    /// The files contributing to the score, sorted by path.
    pub files: Vec<OwnerFile>,
}

/// Frames that were NOT routed, tallied by reason.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct UnroutedFrames {
    /// Frames labeled `ambiguous` (several candidates; never guessed).
    pub ambiguous: usize,
    /// Frames labeled `unresolved` (no in-repo target).
    pub unresolved: usize,
    /// Frames with a routable label whose target carries no repo-relative path
    /// or is absent from the store.
    pub target_without_path: usize,
}

/// The assembled answer.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorOwners {
    /// The handle as supplied.
    pub handle: String,
    /// Resolved `ErrorSignature` IDs, sorted.
    pub signature_ids: Vec<String>,
    /// Bus-factor threshold the per-path rows were computed at.
    pub threshold_percent: u32,
    /// Total routed frames (the score denominator).
    pub routed_frame_count: usize,
    /// Fraction of routed frame mass landing on files with no ownership row.
    pub unowned_frame_share: f64,
    /// Total candidate owners before `limit` truncation.
    pub total_candidate_owners: usize,
    /// Whether `candidate_owners` was truncated by `limit`.
    pub truncated: bool,
    /// Ranked candidate owners: score descending, then `(email, name)` ascending.
    pub candidate_owners: Vec<CandidateOwner>,
    /// Every landed file, sorted by `(repository_id, path)`.
    pub routed_paths: Vec<RoutedPath>,
    /// Frames that were not routed.
    pub unrouted_frames: UnroutedFrames,
    /// Stable diagnostic codes (`no_routable_frames`, `no_owned_paths`).
    pub diagnostics: Vec<&'static str>,
    /// Always-present advisory ([`ERROR_OWNERS_DISCLAIMER`]).
    pub disclaimer: &'static str,
}

/// Failure modes of [`error_owners`], mapped to CLI exit codes by the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ErrorOwnersError {
    /// A fingerprint prefix matched two or more signatures (exit 1).
    Ambiguous {
        /// Candidate signature IDs, sorted.
        candidates: Vec<String>,
    },
    /// The handle matched no signature (exit 2).
    NoMatch {
        /// The handle as supplied.
        handle: String,
    },
    /// Frames were routed but the store has no `Commit` history to compute
    /// ownership from (a plain `eg scan` graph) (exit 2).
    NoHistory,
    /// Threshold outside `1..=100` (exit 1).
    InvalidThreshold {
        /// The rejected value.
        threshold_percent: u32,
    },
    /// Limit outside 1 through [`ERROR_OWNERS_MAX_LIMIT`] (exit 1).
    InvalidLimit {
        /// The rejected value.
        limit: usize,
        /// The documented maximum.
        max: usize,
    },
}

/// Author identity key `(email, name)`, absent fields as `None`.
type AuthorKey = (Option<String>, Option<String>);

/// Per-author accumulator: weighted frame mass, frame hits, contributing files.
#[derive(Default)]
struct OwnerAcc {
    mass: f64,
    frame_hits: usize,
    files: Vec<OwnerFile>,
}

/// Route an error signature to its likely owners.
///
/// # Errors
///
/// See [`ErrorOwnersError`].
pub fn error_owners(
    records: &[GraphRecord],
    handle: &str,
    options: &ErrorOwnersOptions<'_>,
) -> Result<ErrorOwners, ErrorOwnersError> {
    if !(1..=100).contains(&options.threshold_percent) {
        return Err(ErrorOwnersError::InvalidThreshold {
            threshold_percent: options.threshold_percent,
        });
    }
    if options.limit == 0 || options.limit > ERROR_OWNERS_MAX_LIMIT {
        return Err(ErrorOwnersError::InvalidLimit {
            limit: options.limit,
            max: ERROR_OWNERS_MAX_LIMIT,
        });
    }

    let ctx = error_context(
        records,
        handle,
        options.repo_scope,
        None,
        None,
        SupersessionMode::Exclude,
        None,
        options.embedded_source,
    )
    .map_err(|err| match err {
        ErrorContextError::Ambiguous { candidates } => ErrorOwnersError::Ambiguous { candidates },
        // Protected-store variants are unreachable without `--protected-store`;
        // fold them into the no-match verdict rather than invent a code.
        ErrorContextError::NoMatch { .. }
        | ErrorContextError::ProtectedHandleInGraph
        | ErrorContextError::ProtectedStoreUnreadable { .. } => ErrorOwnersError::NoMatch {
            handle: handle.to_owned(),
        },
    })?;

    // Every target path, keyed by record ID. A record ID embeds its path, so
    // every version agrees; the first seen wins deterministically.
    let mut target_paths: BTreeMap<&str, &str> = BTreeMap::new();
    for record in records {
        if let GraphRecord::Node {
            id,
            repo_relative_path: Some(path),
            ..
        } = record
        {
            target_paths.entry(id.as_str()).or_insert(path.as_str());
        }
    }
    let repo_index = RepositoryIndex::build(records);

    // ── route frames onto (repository, path) ─────────────────────────────────
    let mut unrouted = UnroutedFrames::default();
    // An ambiguous frame mints one `FRAME_RESOLVES_TO` edge PER CANDIDATE, all
    // sharing the frame index, so the tally counts distinct
    // `(signature, frame_index)` pairs, never candidate edges.
    let mut ambiguous_frames: BTreeSet<(&str, u32)> = BTreeSet::new();
    let mut unresolved_frames: BTreeSet<(&str, u32)> = BTreeSet::new();
    let mut routed: BTreeMap<(Option<String>, String), BTreeSet<FrameCitation>> = BTreeMap::new();
    for block in &ctx.signatures {
        for frame in &block.frames {
            let label = frame.frame_resolution.as_str();
            if !ROUTABLE_RESOLUTIONS.contains(&label) {
                let key = (block.record_id.as_str(), frame.frame_index);
                if label == "ambiguous" {
                    ambiguous_frames.insert(key);
                } else {
                    unresolved_frames.insert(key);
                }
                continue;
            }
            let Some(path) = target_paths.get(frame.target_record_id.as_str()) else {
                unrouted.target_without_path += 1;
                continue;
            };
            let repo = repo_index
                .owner_of(&frame.target_record_id)
                .map(ToOwned::to_owned);
            routed
                .entry((repo, (*path).to_owned()))
                .or_default()
                .insert(FrameCitation {
                    signature_id: block.record_id.clone(),
                    frame_index: frame.frame_index,
                    frame_resolution: frame.frame_resolution.clone(),
                    target_record_id: frame.target_record_id.clone(),
                });
        }
    }

    unrouted.ambiguous = ambiguous_frames.len();
    unrouted.unresolved = unresolved_frames.len();

    // ── join each landed path against the ownership map ──────────────────────
    let mut routed_paths = Vec::with_capacity(routed.len());
    for ((repository_id, path), frames) in routed {
        let scope = repository_id.as_deref().or(options.repo_scope);
        let ownership = ownership_map(
            records,
            &OwnershipOptions {
                path: Some(&path),
                at_commit: None,
                as_of: None,
                repo_scope: scope,
                threshold_percent: options.threshold_percent,
                limit: OWNERSHIP_MAX_LIMIT,
            },
        );
        let mut row = RoutedPath {
            repository_id: repository_id.clone(),
            repo_relative_path: path.clone(),
            frame_hits: frames.len(),
            frames: frames.into_iter().collect(),
            ownership_status: "path_not_at_anchor",
            file_record_id: None,
            anchor_commit: None,
            total_commits: 0,
            bus_factor: 0,
            authors: Vec::new(),
        };
        match ownership {
            Ok(map) => {
                // Join ONLY a row with the same repository attribution: an
                // unattributed target must never borrow another repository's
                // authors just because the relative path matches.
                if let Some(file) = map
                    .files
                    .iter()
                    .find(|f| f.repo_relative_path == path && f.repository_id == repository_id)
                {
                    row.ownership_status = "owned";
                    row.file_record_id = Some(file.record_id.to_owned());
                    row.anchor_commit = map
                        .anchors
                        .iter()
                        .find(|a| a.repository_id == file.repository_id)
                        .map(|a| a.commit_sha.to_owned());
                    row.total_commits = file.total_commits;
                    row.bus_factor = file.bus_factor;
                    row.authors = file
                        .authors
                        .iter()
                        .map(|a| PathAuthor {
                            author_name: a.author_name.map(ToOwned::to_owned),
                            author_email: a.author_email.map(ToOwned::to_owned),
                            commits: a.commits,
                            share: a.share,
                        })
                        .collect();
                }
            }
            Err(OwnershipError::EmptyHistory) => row.ownership_status = "no_history",
            // Unknown path (gone at head) and the remaining selector errors
            // (unreachable: no selectors are forwarded) leave the row unowned.
            Err(_) => {}
        }
        routed_paths.push(row);
    }

    if !routed_paths.is_empty()
        && routed_paths
            .iter()
            .all(|p| p.ownership_status == "no_history")
    {
        return Err(ErrorOwnersError::NoHistory);
    }

    // ── score ────────────────────────────────────────────────────────────────
    let routed_frame_count: usize = routed_paths.iter().map(|p| p.frame_hits).sum();
    let mut owners: BTreeMap<AuthorKey, OwnerAcc> = BTreeMap::new();
    let mut unowned_mass = 0usize;
    for path in &routed_paths {
        let Some(file_record_id) = path.file_record_id.as_ref() else {
            unowned_mass += path.frame_hits;
            continue;
        };
        for author in &path.authors {
            let acc = owners
                .entry((author.author_email.clone(), author.author_name.clone()))
                .or_default();
            #[allow(clippy::cast_precision_loss)]
            {
                acc.mass += path.frame_hits as f64 * author.share;
            }
            acc.frame_hits += path.frame_hits;
            acc.files.push(OwnerFile {
                repo_relative_path: path.repo_relative_path.clone(),
                file_record_id: file_record_id.clone(),
                frame_hits: path.frame_hits,
                share: author.share,
                commits: author.commits,
            });
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let denominator = routed_frame_count as f64;
    let mut ranked: Vec<(AuthorKey, OwnerAcc)> = owners.into_iter().collect();
    for (_, acc) in &mut ranked {
        acc.mass /= denominator;
        acc.files.sort_by(|a, b| {
            a.repo_relative_path
                .cmp(&b.repo_relative_path)
                .then_with(|| a.file_record_id.cmp(&b.file_record_id))
        });
    }
    ranked.sort_by(|(ka, a), (kb, b)| b.mass.total_cmp(&a.mass).then_with(|| ka.cmp(kb)));
    let total_candidate_owners = ranked.len();
    let truncated = total_candidate_owners > options.limit;
    let candidate_owners = ranked
        .into_iter()
        .take(options.limit)
        .enumerate()
        .map(|(i, ((email, name), acc))| CandidateOwner {
            rank: i + 1,
            author_name: name,
            author_email: email,
            score: acc.mass,
            frame_hits: acc.frame_hits,
            files: acc.files,
        })
        .collect();

    let mut diagnostics = Vec::new();
    if routed_frame_count == 0 {
        diagnostics.push("no_routable_frames");
    } else if total_candidate_owners == 0 {
        diagnostics.push("no_owned_paths");
    }
    #[allow(clippy::cast_precision_loss)]
    let unowned_frame_share = if routed_frame_count == 0 {
        0.0
    } else {
        unowned_mass as f64 / denominator
    };

    Ok(ErrorOwners {
        handle: handle.to_owned(),
        signature_ids: ctx.signature_ids,
        threshold_percent: options.threshold_percent,
        routed_frame_count,
        unowned_frame_share,
        total_candidate_owners,
        truncated,
        candidate_owners,
        routed_paths,
        unrouted_frames: unrouted,
        diagnostics,
        disclaimer: ERROR_OWNERS_DISCLAIMER,
    })
}
