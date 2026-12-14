//!
//! `eg refresh --watch` keeps a store current as the repository changes,
//! without the operator re-running `eg refresh`.
//!
//! The loop polls a cheap [`TreeSignature`] (the `HEAD` commit plus the
//! status and size/mtime of every changed tracked file) and feeds each
//! observation to a [`WatchState`]. The state decides when a refresh runs:
//!
//! - **Settle before refreshing.** A signature must be observed unchanged for
//!   `settle_polls + 1` consecutive polls, so a burst of saves, a checkout, or
//!   a rebase in progress refreshes once, at the end, rather than once per
//!   intermediate state.
//! - **Never refresh what is already refreshed.** A settled signature equal to
//!   the last successfully refreshed one is a no-op, including an edit that
//!   was reverted before it settled.
//! - **Retry with backoff.** A failed refresh (for example `store_contended`
//!   while another writer holds the lease) forgets the refreshed signature,
//!   because a partial refresh may have written, so whatever signature is
//!   settled next refreshes, after a backoff that doubles per consecutive
//!   failure up to [`MAX_BACKOFF_POLLS`].
//! - **History follows `HEAD`.** A refresh reports `head_moved` whenever the
//!   settled `HEAD` differs from the last refreshed one (or nothing has been
//!   refreshed yet), which is when the caller catches the history store up.
//!
//! The probe reads Git read-only (`GIT_OPTIONAL_LOCKS=0`, no index refresh),
//! through [`crate::git_command::git`], and never touches the working tree.
//! The module holds no store or extraction code, so the decision rules are
//! tested exhaustively on their own (see the model check in the tests).

use std::path::{Path, PathBuf};

use crate::error::{CodegraphError, Result};

/// The status a [`DirtyEntry`] carries for an index-hidden file
/// (`assume-unchanged` or `skip-worktree`), whatever its content.
pub const HIDDEN_STATUS: &str = "H ";

/// Upper bound on the polls a failing refresh waits before its next retry.
pub const MAX_BACKOFF_POLLS: u32 = 32;

/// One changed tracked file in a [`TreeSignature`].
///
/// `len` and `modified_ns` come from the file's metadata, so a second save
/// to a file Git already reports as modified still changes the signature.
/// Both are `None` for a path that no longer exists (a deletion).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DirtyEntry {
    /// Repository-relative path, as `git status` prints it.
    pub path: String,
    /// The two-letter porcelain status code (`" M"`, `"A "`, `"D "`, …), or
    /// [`HIDDEN_STATUS`] for an index-hidden file.
    pub status: String,
    /// File size in bytes, when the path exists.
    pub len: Option<u64>,
    /// Modification time in nanoseconds since the Unix epoch, when known.
    pub modified_ns: Option<u128>,
}

/// A cheap fingerprint of the repository state the store should reflect.
///
/// Two equal signatures mean the tracked content is the same: clean files
/// equal their `HEAD` blobs, and every changed file is listed with its
/// metadata. Untracked and ignored files are not part of it, because the
/// scanner never reads them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeSignature {
    /// Full SHA of `HEAD`, or `None` for an unborn branch.
    pub head: Option<String>,
    /// Changed tracked files, sorted by path.
    pub dirty: Vec<DirtyEntry>,
}

/// What the loop should do after one observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Do nothing this poll.
    Wait,
    /// Run a refresh of the settled signature.
    Refresh {
        /// `HEAD` differs from the last refreshed `HEAD`, or nothing was
        /// refreshed yet: the caller also catches history up.
        head_moved: bool,
    },
}

/// The settle / dedupe / backoff state of one watch loop.
#[derive(Debug, Clone)]
pub struct WatchState {
    settle_polls: u32,
    refreshed: Option<TreeSignature>,
    last_seen: Option<TreeSignature>,
    stable_polls: u32,
    consecutive_failures: u32,
    backoff_remaining: u32,
    pending: Option<TreeSignature>,
}

impl WatchState {
    /// A loop that refreshes a signature once it has been seen unchanged for
    /// `settle_polls + 1` consecutive polls (`0` refreshes on first sight).
    #[must_use]
    pub const fn new(settle_polls: u32) -> Self {
        Self {
            settle_polls,
            refreshed: None,
            last_seen: None,
            stable_polls: 0,
            consecutive_failures: 0,
            backoff_remaining: 0,
            pending: None,
        }
    }

    /// Records one observation and decides what to do.
    ///
    /// After a [`Decision::Refresh`], the caller reports the result with
    /// [`Self::refresh_succeeded`] or [`Self::refresh_failed`] before the
    /// next observation.
    pub fn observe(&mut self, signature: TreeSignature) -> Decision {
        if self.last_seen.as_ref() == Some(&signature) {
            self.stable_polls = self.stable_polls.saturating_add(1);
        } else {
            self.last_seen = Some(signature.clone());
            self.stable_polls = 0;
        }
        if self.refreshed.as_ref() == Some(&signature) {
            return Decision::Wait;
        }
        if self.backoff_remaining > 0 {
            self.backoff_remaining -= 1;
            return Decision::Wait;
        }
        if self.stable_polls < self.settle_polls {
            return Decision::Wait;
        }
        let head_moved = self
            .refreshed
            .as_ref()
            .is_none_or(|refreshed| refreshed.head != signature.head);
        self.pending = Some(signature);
        Decision::Refresh { head_moved }
    }

    /// The refresh started by the last [`Decision::Refresh`] succeeded: its
    /// signature is now the refreshed state.
    pub fn refresh_succeeded(&mut self) {
        if let Some(signature) = self.pending.take() {
            self.refreshed = Some(signature);
        }
        self.consecutive_failures = 0;
        self.backoff_remaining = 0;
    }

    /// The refresh started by the last [`Decision::Refresh`] failed: wait
    /// `min(2^(failures-1), MAX_BACKOFF_POLLS)` polls before the next attempt.
    ///
    /// A failed refresh may still have written (the tree ingest can succeed
    /// before the history catch-up fails), so the store no longer provably
    /// matches the last refreshed signature: forget it. The next settled
    /// signature, whatever it is, refreshes with `head_moved`.
    pub fn refresh_failed(&mut self) {
        self.pending = None;
        self.refreshed = None;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let exponent = self.consecutive_failures.saturating_sub(1).min(31);
        self.backoff_remaining = (1_u32 << exponent).min(MAX_BACKOFF_POLLS);
    }

    /// The last successfully refreshed signature, if any.
    #[must_use]
    pub const fn refreshed(&self) -> Option<&TreeSignature> {
        self.refreshed.as_ref()
    }

    /// Consecutive failed refreshes since the last success.
    #[must_use]
    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

/// Reads the [`TreeSignature`] of `repo_path`, read-only.
///
/// `excluded` paths (the store directory, the cache file) are left out of the
/// dirty set, so the loop's own writes never look like source changes.
///
/// # Errors
///
/// [`CodegraphError::GitCommand`] when `repo_path` is not a Git working tree or Git
/// cannot run; the caller reports `not_a_git_repository`.
pub fn probe_signature(repo_path: &Path, excluded: &[PathBuf]) -> Result<TreeSignature> {
    let top = git_output(repo_path, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim());
    let head = git_output(repo_path, &["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .ok()
        .map(|sha| String::from_utf8_lossy(&sha).trim().to_owned())
        .filter(|sha| !sha.is_empty());

    let status = git_output(
        &top,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=all",
            "--no-renames",
        ],
    )?;
    let excluded_relative: Vec<PathBuf> = excluded
        .iter()
        .filter_map(|path| relative_to(&top, path))
        .collect();
    // `git status` is blind to edits of `assume-unchanged` / `skip-worktree`
    // files, which the scanner still reads: stat those too.
    let hidden = crate::identity::index_hidden_source_inputs(&top)
        .into_iter()
        .map(|path| (HIDDEN_STATUS.to_owned(), path));
    let mut dirty = Vec::new();
    for (status, path) in parse_porcelain_z(&status).into_iter().chain(hidden) {
        if excluded_relative
            .iter()
            .any(|excluded| Path::new(&path).starts_with(excluded))
        {
            continue;
        }
        let metadata = std::fs::symlink_metadata(top.join(&path)).ok();
        let len = metadata.as_ref().map(std::fs::Metadata::len);
        let modified_ns = metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_nanos());
        dirty.push(DirtyEntry {
            path,
            status,
            len,
            modified_ns,
        });
    }
    dirty.sort();
    Ok(TreeSignature { head, dirty })
}

/// Parses `git status --porcelain=v1 -z --no-renames` output into
/// `(status, path)` pairs. Malformed entries (shorter than `XY path`) are
/// skipped rather than guessed at.
#[must_use]
pub fn parse_porcelain_z(raw: &[u8]) -> Vec<(String, String)> {
    raw.split(|byte| *byte == 0)
        .filter(|entry| entry.len() > 3 && entry[2] == b' ')
        .map(|entry| {
            (
                String::from_utf8_lossy(&entry[..2]).into_owned(),
                String::from_utf8_lossy(&entry[3..]).into_owned(),
            )
        })
        .collect()
}

fn relative_to(top: &Path, path: &Path) -> Option<PathBuf> {
    let absolute = std::fs::canonicalize(path)
        .ok()
        .or_else(|| path.is_absolute().then(|| path.to_path_buf()))
        .or_else(|| std::env::current_dir().ok().map(|cwd| cwd.join(path)))?;
    let top = std::fs::canonicalize(top).unwrap_or_else(|_| top.to_path_buf());
    absolute
        .strip_prefix(&top)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = crate::git_command::git()
        .args(args)
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|error| CodegraphError::GitCommand {
            command: args.join(" "),
            message: error.to_string(),
        })?;
    if !output.status.success() {
        return Err(CodegraphError::GitCommand {
            command: args.join(" "),
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(head: &str, dirty: &[&str]) -> TreeSignature {
        TreeSignature {
            head: Some(head.to_owned()),
            dirty: dirty
                .iter()
                .map(|path| DirtyEntry {
                    path: (*path).to_owned(),
                    status: " M".to_owned(),
                    len: Some(1),
                    modified_ns: Some(1),
                })
                .collect(),
        }
    }

    #[test]
    fn first_settled_observation_refreshes_with_head_moved() {
        let mut state = WatchState::new(1);
        assert_eq!(state.observe(sig("a", &[])), Decision::Wait);
        assert_eq!(
            state.observe(sig("a", &[])),
            Decision::Refresh { head_moved: true }
        );
        state.refresh_succeeded();
        assert_eq!(state.observe(sig("a", &[])), Decision::Wait);
    }

    #[test]
    fn an_edit_refreshes_once_without_moving_head() {
        let mut state = WatchState::new(0);
        assert!(matches!(
            state.observe(sig("a", &[])),
            Decision::Refresh { .. }
        ));
        state.refresh_succeeded();
        assert_eq!(
            state.observe(sig("a", &["src/lib.rs"])),
            Decision::Refresh { head_moved: false }
        );
        state.refresh_succeeded();
        assert_eq!(state.observe(sig("a", &["src/lib.rs"])), Decision::Wait);
    }

    #[test]
    fn a_commit_refreshes_with_head_moved() {
        let mut state = WatchState::new(0);
        let _ = state.observe(sig("a", &[]));
        state.refresh_succeeded();
        assert_eq!(
            state.observe(sig("b", &[])),
            Decision::Refresh { head_moved: true }
        );
    }

    #[test]
    fn a_burst_of_saves_refreshes_once_after_it_settles() {
        let mut state = WatchState::new(2);
        let _ = (0..3).map(|_| state.observe(sig("a", &[]))).last();
        state.refresh_succeeded();
        // Every poll sees a different save: never settles, never refreshes.
        for step in 0..10_u128 {
            let mut changing = sig("a", &["src/lib.rs"]);
            changing.dirty[0].modified_ns = Some(step + 10);
            assert_eq!(state.observe(changing), Decision::Wait);
        }
        let mut settled = sig("a", &["src/lib.rs"]);
        settled.dirty[0].modified_ns = Some(99);
        assert_eq!(state.observe(settled.clone()), Decision::Wait);
        assert_eq!(state.observe(settled.clone()), Decision::Wait);
        assert_eq!(
            state.observe(settled),
            Decision::Refresh { head_moved: false }
        );
    }

    #[test]
    fn an_edit_reverted_before_it_settles_never_refreshes() {
        let mut state = WatchState::new(1);
        let _ = state.observe(sig("a", &[]));
        let _ = state.observe(sig("a", &[]));
        state.refresh_succeeded();
        assert_eq!(state.observe(sig("a", &["x.rs"])), Decision::Wait);
        assert_eq!(state.observe(sig("a", &[])), Decision::Wait);
        assert_eq!(state.observe(sig("a", &[])), Decision::Wait);
    }

    #[test]
    fn a_failed_refresh_retries_with_doubling_backoff() {
        let mut state = WatchState::new(0);
        assert!(matches!(
            state.observe(sig("a", &[])),
            Decision::Refresh { .. }
        ));
        state.refresh_failed();
        let mut waits = Vec::new();
        for _ in 0..7 {
            let mut waited = 0;
            while state.observe(sig("a", &[])) == Decision::Wait {
                waited += 1;
            }
            waits.push(waited);
            state.refresh_failed();
        }
        assert_eq!(waits, vec![1, 2, 4, 8, 16, 32, 32]);
        assert_eq!(state.consecutive_failures(), 8);

        // A success resets the backoff.
        let mut state = WatchState::new(0);
        let _ = state.observe(sig("a", &[]));
        state.refresh_failed();
        assert_eq!(state.observe(sig("a", &[])), Decision::Wait);
        assert!(matches!(
            state.observe(sig("a", &[])),
            Decision::Refresh { .. }
        ));
        state.refresh_succeeded();
        assert_eq!(state.consecutive_failures(), 0);
        assert!(matches!(
            state.observe(sig("b", &[])),
            Decision::Refresh { .. }
        ));
    }

    #[test]
    fn a_failed_refresh_keeps_head_moved_for_the_retry() {
        let mut state = WatchState::new(0);
        let _ = state.observe(sig("a", &[]));
        state.refresh_succeeded();
        assert_eq!(
            state.observe(sig("b", &[])),
            Decision::Refresh { head_moved: true }
        );
        state.refresh_failed();
        assert_eq!(state.observe(sig("b", &[])), Decision::Wait);
        assert_eq!(
            state.observe(sig("b", &[])),
            Decision::Refresh { head_moved: true }
        );
    }

    #[test]
    fn a_failed_refresh_forgets_the_baseline_so_a_revert_refreshes() {
        // Regression (PR #602 review): A refreshed, B's refresh wrote the tree
        // then failed. Returning to A must refresh A, not wait forever.
        let mut state = WatchState::new(0);
        let _ = state.observe(sig("a", &[]));
        state.refresh_succeeded();
        assert!(matches!(
            state.observe(sig("a", &["x.rs"])),
            Decision::Refresh { .. }
        ));
        state.refresh_failed();
        assert_eq!(state.observe(sig("a", &[])), Decision::Wait); // backoff
        assert_eq!(
            state.observe(sig("a", &[])),
            Decision::Refresh { head_moved: true }
        );
    }

    /// Model check: every observation sequence of length 1..=7 over three
    /// signatures (two sharing a `HEAD`), with every success/failure outcome
    /// for each refresh, for settle values 0..=2. Checks the invariants the
    /// module docs promise against a direct reference model.
    #[test]
    fn model_check_invariants_over_all_short_sequences() {
        let alphabet = [sig("a", &[]), sig("a", &["x.rs"]), sig("b", &[])];
        for settle in 0..=2_u32 {
            for len in 1..=7_u32 {
                let total = 3_u32.pow(len);
                for code in 0..total {
                    let seq: Vec<usize> = (0..len)
                        .map(|i| ((code / 3_u32.pow(i)) % 3) as usize)
                        .collect();
                    // Outcomes: bit i of `outcomes` fails the i-th refresh.
                    for outcomes in 0..(1_u32 << len) {
                        check_sequence(&alphabet, &seq, settle, outcomes);
                    }
                }
            }
        }
    }

    fn check_sequence(alphabet: &[TreeSignature], seq: &[usize], settle: u32, outcomes: u32) {
        let mut state = WatchState::new(settle);
        let mut refreshed: Option<usize> = None;
        let mut run = 0_u32;
        let mut refresh_index = 0_u32;
        let mut backoff = 0_u32;
        let mut failures = 0_u32;
        for (step, &symbol) in seq.iter().enumerate() {
            run = if step > 0 && seq[step - 1] == symbol {
                run + 1
            } else {
                0
            };
            let decision = state.observe(alphabet[symbol].clone());
            // Reference model.
            let expected = if refreshed.is_some_and(|r| alphabet[r] == alphabet[symbol]) {
                None
            } else if backoff > 0 {
                backoff -= 1;
                None
            } else if run < settle {
                None
            } else {
                Some(refreshed.is_none_or(|r| alphabet[r].head != alphabet[symbol].head))
            };
            match (decision, expected) {
                (Decision::Wait, None) => {}
                (Decision::Refresh { head_moved }, Some(expected_moved)) => {
                    // Invariant: a refresh is always of a settled signature.
                    assert!(run >= settle, "refreshed before settling: {seq:?}");
                    // Invariant: never re-refresh the refreshed signature.
                    assert_ne!(refreshed, Some(symbol));
                    assert_eq!(head_moved, expected_moved, "{seq:?}");
                    let fail = outcomes & (1 << refresh_index) != 0;
                    refresh_index += 1;
                    if fail {
                        state.refresh_failed();
                        refreshed = None;
                        failures += 1;
                        backoff = (1_u32 << (failures - 1).min(31)).min(MAX_BACKOFF_POLLS);
                    } else {
                        state.refresh_succeeded();
                        refreshed = Some(symbol);
                        failures = 0;
                        backoff = 0;
                    }
                }
                (decision, expected) => {
                    panic!(
                        "settle={settle} seq={seq:?} outcomes={outcomes:b} step={step}: got {decision:?}, expected {expected:?}"
                    );
                }
            }
            assert_eq!(
                state.refreshed(),
                refreshed.map(|r| &alphabet[r]),
                "{seq:?}"
            );
        }
    }

    #[test]
    fn porcelain_parser_reads_nul_separated_entries() {
        let raw = b" M src/lib.rs\0A  new file.rs\0D  gone.rs\0";
        assert_eq!(
            parse_porcelain_z(raw),
            vec![
                (" M".to_owned(), "src/lib.rs".to_owned()),
                ("A ".to_owned(), "new file.rs".to_owned()),
                ("D ".to_owned(), "gone.rs".to_owned()),
            ]
        );
        assert!(parse_porcelain_z(b"").is_empty());
        assert!(parse_porcelain_z(b"M\0").is_empty());
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let status = crate::git_command::git()
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn probe_tracks_head_edits_saves_and_excludes_the_store() {
        let repo = tempfile::tempdir().expect("tempdir");
        let root = repo.path();
        git_in(root, &["init", "-q"]);
        assert!(
            probe_signature(root, &[])
                .expect("unborn probe")
                .head
                .is_none()
        );
        std::fs::write(root.join("lib.rs"), "fn a() {}\n").expect("write");
        git_in(root, &["add", "lib.rs"]);
        git_in(root, &["commit", "-q", "-m", "one"]);
        let clean = probe_signature(root, &[]).expect("probe");
        assert!(clean.head.is_some());
        assert!(clean.dirty.is_empty());

        // Untracked files (including a store dir) never count.
        std::fs::create_dir(root.join(".egregore")).expect("mkdir");
        std::fs::write(root.join(".egregore/x"), "x").expect("write");
        std::fs::write(root.join("untracked.rs"), "fn u() {}\n").expect("write");
        assert_eq!(probe_signature(root, &[]).expect("probe"), clean);

        // A first edit, then a second save of the same file, both change it.
        std::fs::write(root.join("lib.rs"), "fn b() {}\n").expect("write");
        let edited = probe_signature(root, &[]).expect("probe");
        assert_eq!(edited.dirty.len(), 1);
        assert_eq!(edited.dirty[0].path, "lib.rs");
        std::fs::write(root.join("lib.rs"), "fn bb() {}\n").expect("write");
        let saved_again = probe_signature(root, &[]).expect("probe");
        assert_ne!(saved_again, edited);

        // A tracked file under an excluded path is ignored.
        std::fs::create_dir(root.join("store")).expect("mkdir");
        std::fs::write(root.join("store/tracked.rs"), "fn s() {}\n").expect("write");
        git_in(root, &["add", "store/tracked.rs"]);
        let with_store = probe_signature(root, &[root.join("store")]).expect("probe");
        assert!(
            with_store
                .dirty
                .iter()
                .all(|e| !e.path.starts_with("store"))
        );

        // An assume-unchanged file is invisible to `git status`, but an edit
        // to it still changes the signature (PR #602 review).
        git_in(root, &["commit", "-q", "-am", "store"]);
        git_in(root, &["update-index", "--assume-unchanged", "lib.rs"]);
        let hidden = probe_signature(root, &[]).expect("probe");
        assert!(
            hidden
                .dirty
                .iter()
                .any(|e| e.path == "lib.rs" && e.status == HIDDEN_STATUS)
        );
        std::fs::write(root.join("lib.rs"), "fn hidden_edit() {}\n").expect("write");
        assert_ne!(probe_signature(root, &[]).expect("probe"), hidden);
        git_in(root, &["update-index", "--no-assume-unchanged", "lib.rs"]);

        // A commit moves HEAD.
        git_in(root, &["commit", "-q", "-am", "two"]);
        let committed = probe_signature(root, &[]).expect("probe");
        assert_ne!(committed.head, clean.head);
        assert!(committed.dirty.is_empty());
    }

    #[test]
    fn probe_outside_a_git_tree_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(probe_signature(dir.path(), &[]).is_err());
    }
}
