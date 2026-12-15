// ── Marker-inventory scope rejection (issue #196) ─────────────────────────────

/// Why a marker-inventory lane rejected its scope selectors.
///
/// One vocabulary for the five lanes that share the "Empty vs not-found
/// honesty (issue #196)" contract documented in `docs/cli/debt-markers.md`,
/// `unwrap-expect.md`, `unsafe-sites.md`, `suppressions.md` and
/// `risk-markers.md`: `debt-markers`, `unwrap-expect`, `unsafe-sites`,
/// `suppressions` and `risk-markers`. Every variant carries a stable
/// machine-readable code so an out-of-store path, unknown commit, or malformed
/// prefix is a documented diagnostic and never a silent empty result.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum InventoryScopeError {
    /// The path prefix is empty after stripping trailing slashes.
    MalformedPrefix {
        /// The prefix as supplied by the caller.
        prefix: String,
    },
    /// The path prefix matches no file in the selected store slice.
    ScopeNotFound {
        /// The normalized prefix that matched nothing.
        prefix: String,
    },
    /// No record in the selected store slice carries this commit.
    UnknownCommit {
        /// The commit selector as supplied by the caller.
        commit: String,
    },
    /// The commit prefix matches more than one commit.
    AmbiguousCommit {
        /// The commit selector as supplied by the caller.
        commit: String,
        /// Number of distinct commits matching the prefix.
        count: usize,
    },
}

impl InventoryScopeError {
    /// Stable machine-readable diagnostic code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MalformedPrefix { .. } => "malformed_prefix",
            Self::ScopeNotFound { .. } => "scope_not_found",
            Self::UnknownCommit { .. } => "unknown_commit",
            Self::AmbiguousCommit { .. } => "ambiguous_commit",
        }
    }
}
