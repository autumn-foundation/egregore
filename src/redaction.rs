//! Redaction policy engine — `docs/schema/redaction.md` v1.
//!
//! Implements the v1 redaction policy for sensitive fields in agent-memory,
//! artifact, verification, project, and user-context graph records.
//! Code-graph records (`Repository`, `File`, `Symbol`, etc.) are explicitly
//! outside the gate.
//!
//! # Public surface
//!
//! - [`REDACTION_POLICY_VERSION`]: version string stamped on redacted records.
//! - [`SecretClass`]: the seven named secret classes.
//! - [`detect_secret`]: detect the first secret in a string value.
//! - [`detect_secret_in_json`]: the same over JSON text, string by string.
//! - [`redact_value`]: replace the value with a `<REDACTED:class:hash>` marker.
//! - [`is_redacted`]: check whether a value already carries a redaction marker.
//! - [`parse_redaction_markers`]: extract embedded `<REDACTED:...>` markers.
//! - [`sensitive_fields`]: enumerate present sensitive fields on a record.
//! - [`validate_record`]: gate — reject records with unredacted sensitive fields.

use crate::{
    error::{CodegraphError, Result},
    ir::{GraphRecord, NodeKind},
};

mod json;
pub use json::detect_secret_in_json;

/// Redaction policy version stamped on agent-authored records that passed
/// through redaction.
///
/// Documented in `docs/schema/redaction.md`.
pub const REDACTION_POLICY_VERSION: &str = "v1";

/// Placeholder written in place of a detected secret in code-graph text fields.
///
/// Exposed so callers (e.g. the incremental refresh path) can detect whether an
/// assembled graph still carries masked literals without re-running detection.
pub const REDACTION_MARKER: &str = "«redacted:secret»";

/// Number of hex characters taken from the BLAKE3 hash as the audit prefix.
///
/// 12 hex digits = 6 bytes = 48 bits of correlation space. Not reversible to
/// the secret but sufficient for audit cross-referencing. Public so the
/// resting-store audit (issue #244) emits hash prefixes with the exact same
/// scheme [`redact_value`] uses in `<REDACTED:class:hash_prefix>` markers.
pub const HASH_PREFIX_LEN: usize = 12;

// ── Secret classes ─────────────────────────────────────────────────────────────

/// Named secret classes defined in `docs/schema/redaction.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretClass {
    /// API keys, bearer tokens, OAuth access/refresh tokens.
    ApiToken,
    /// PEM/OpenSSH private key material.
    SshPrivateKey,
    /// Database URLs with embedded credentials.
    DatabaseUrl,
    /// Cloud access keys, secret keys, service-account secrets.
    CloudCredential,
    /// Webhook signing secrets and shared callback tokens.
    WebhookSecret,
    /// Auth/session cookies and JWT session tokens.
    SessionCookie,
    /// `.env`-style `KEY=VALUE` whose key matches the secret-name allowlist.
    EnvSecret,
    /// Email addresses (PII).
    Email,
}

impl SecretClass {
    /// Returns the canonical class name used in redaction markers.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApiToken => "api_token",
            Self::SshPrivateKey => "ssh_private_key",
            Self::DatabaseUrl => "database_url",
            Self::CloudCredential => "cloud_credential",
            Self::WebhookSecret => "webhook_secret",
            Self::SessionCookie => "session_cookie",
            Self::EnvSecret => "env_secret",
            Self::Email => "email",
        }
    }

    /// Resolves a canonical class name back to its [`SecretClass`].
    ///
    /// Returns `None` for any name outside the closed class set defined in
    /// `docs/schema/redaction.md §Secret Classes`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "api_token" => Some(Self::ApiToken),
            "ssh_private_key" => Some(Self::SshPrivateKey),
            "database_url" => Some(Self::DatabaseUrl),
            "cloud_credential" => Some(Self::CloudCredential),
            "webhook_secret" => Some(Self::WebhookSecret),
            "session_cookie" => Some(Self::SessionCookie),
            "env_secret" => Some(Self::EnvSecret),
            "email" => Some(Self::Email),
            _ => None,
        }
    }
}

// ── Detection ──────────────────────────────────────────────────────────────────

/// Detects the first secret in `value`.
///
/// Returns `(class, byte_offset)` of the first match, or `None` when no secret
/// is found. Detection is pattern-based per `docs/schema/redaction.md §Secret
/// Classes`. Patterns are checked most-specific-first; the first match wins. A
/// detector whose anchor (see [`secret_anchors`]) is absent from `value` is
/// skipped, which cannot change the answer.
///
/// Code-graph records should not be scanned via this function; [`validate_record`]
/// already exempts them before calling detection.
#[must_use]
pub fn detect_secret(value: &str) -> Option<(SecretClass, usize)> {
    let anchors = secret_anchors(value);
    let detect = |bit: u16, class: SecretClass, find: fn(&str) -> Option<usize>| {
        if anchors & bit == 0 {
            None
        } else {
            find(value).map(|position| (class, position))
        }
    };
    detect(ANCHOR_SSH, SecretClass::SshPrivateKey, find_ssh_private_key)
        .or_else(|| {
            detect(
                ANCHOR_DATABASE_URL,
                SecretClass::DatabaseUrl,
                find_database_url,
            )
        })
        .or_else(|| {
            detect(
                ANCHOR_CLOUD,
                SecretClass::CloudCredential,
                find_cloud_credential,
            )
        })
        .or_else(|| {
            detect(
                ANCHOR_WEBHOOK,
                SecretClass::WebhookSecret,
                find_webhook_secret,
            )
        })
        .or_else(|| {
            detect(
                ANCHOR_SESSION,
                SecretClass::SessionCookie,
                find_session_cookie,
            )
        })
        .or_else(|| detect(ANCHOR_API_TOKEN, SecretClass::ApiToken, find_api_token))
        .or_else(|| detect(ANCHOR_EMAIL, SecretClass::Email, find_email))
        .or_else(|| detect(ANCHOR_ENV, SecretClass::EnvSecret, find_env_secret))
}

/// [`detect_secret`] without the anchor gate: every detector runs. The
/// reference the gated version is tested against.
#[cfg(test)]
fn detect_secret_ungated(value: &str) -> Option<(SecretClass, usize)> {
    find_ssh_private_key(value)
        .map(|p| (SecretClass::SshPrivateKey, p))
        .or_else(|| find_database_url(value).map(|p| (SecretClass::DatabaseUrl, p)))
        .or_else(|| find_cloud_credential(value).map(|p| (SecretClass::CloudCredential, p)))
        .or_else(|| find_webhook_secret(value).map(|p| (SecretClass::WebhookSecret, p)))
        .or_else(|| find_session_cookie(value).map(|p| (SecretClass::SessionCookie, p)))
        .or_else(|| find_api_token(value).map(|p| (SecretClass::ApiToken, p)))
        .or_else(|| find_email(value).map(|p| (SecretClass::Email, p)))
        .or_else(|| find_env_secret(value).map(|p| (SecretClass::EnvSecret, p)))
}

/// Returns `true` if `value` already carries a redaction marker.
///
/// A marker has the form `<REDACTED:class:hash_prefix>`. Already-redacted
/// values pass [`validate_record`] without triggering a
/// [`CodegraphError::RedactionRequired`] error.
#[must_use]
pub fn is_redacted(value: &str) -> bool {
    value.contains("<REDACTED:")
}

/// Parses every well-formed redaction marker embedded in `value`.
///
/// A well-formed marker is `<REDACTED:secret_class:hash_prefix>` where
/// `secret_class` is one of the named classes in `docs/schema/redaction.md`
/// and `hash_prefix` is a lowercase-hex BLAKE3 prefix of exactly
/// [`HASH_PREFIX_LEN`] characters — the length [`redact_value`] always emits.
/// Marker-shaped substrings with an unknown class, a non-hex hash, or a
/// wrong-length hash are ignored, so a placeholder merely mentioned in a
/// transcript cannot be counted as a redaction. Returns the
/// `(class, hash_prefix)` pairs in order of appearance.
///
/// Used by the at-import redaction report (issue #266) to tie report entries
/// to the markers actually stored on emitted records.
#[must_use]
pub fn parse_redaction_markers(value: &str) -> Vec<(SecretClass, String)> {
    const PREFIX: &str = "<REDACTED:";
    let mut markers = Vec::new();
    let mut search_from = 0_usize;
    while let Some(rel) = value[search_from..].find(PREFIX) {
        let start = search_from + rel;
        let body = &value[start + PREFIX.len()..];
        let Some(end) = body.find('>') else { break };
        let inner = &body[..end];
        if let Some((class_name, hash_prefix)) = inner.split_once(':')
            && let Some(class) = SecretClass::from_name(class_name)
            && hash_prefix.len() == HASH_PREFIX_LEN
            && hash_prefix
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        {
            markers.push((class, hash_prefix.to_owned()));
            search_from = start + PREFIX.len() + end + 1;
        } else {
            search_from = start + PREFIX.len();
        }
    }
    markers
}

// ── Redaction ──────────────────────────────────────────────────────────────────

/// Applies the default v1 redaction policy to `value`.
///
/// When a secret is detected the **entire value** is replaced with:
///
/// ```text
/// <REDACTED:class:hash_prefix>
/// ```
///
/// `hash_prefix` is the first [`HASH_PREFIX_LEN`] hex characters of the BLAKE3
/// hash of the original value. It is safe to store and allows audit correlation
/// without revealing the secret.
///
/// When no secret is detected the value is returned unchanged.
///
/// This function is the canonical redaction closure used by
/// [`crate::traj::ImportOptions::default`] and
/// [`crate::codex::ImportOptions::default`].
#[must_use]
pub fn redact_value(value: &str) -> String {
    let Some((class, _)) = detect_secret(value) else {
        return value.to_owned();
    };
    let hash = blake3::hash(value.as_bytes());
    let hex = hash.to_hex();
    let prefix = &hex.as_str()[..HASH_PREFIX_LEN];
    format!("<REDACTED:{}:{}>", class.as_str(), prefix)
}

/// Computes the BLAKE3 hash prefix used for audit correlation.
///
/// Takes the first [`HASH_PREFIX_LEN`] lowercase-hex characters of the BLAKE3
/// hash of `value` — the exact scheme [`redact_value`] emits in
/// `<REDACTED:class:hash_prefix>` markers, so an audit finding's `hash_prefix`
/// correlates with the marker that would have replaced the value.
///
/// The prefix is safe to store and print: it cannot be reversed into the
/// secret.
#[must_use]
pub fn hash_prefix(value: &str) -> String {
    let hex = blake3::hash(value.as_bytes()).to_hex();
    hex.as_str()[..HASH_PREFIX_LEN].to_owned()
}

/// Builds the `<REDACTED:class:hash_prefix>` marker for an already-located secret
/// span whose [`SecretClass`] the caller obtained from [`detect_secret_span`].
///
/// [`redact_value`] re-detects the class from the value it is given, which is
/// wrong for a caller that has isolated the exact detected span: some classes are
/// only recognizable with surrounding context the span omits (an [`SecretClass::EnvSecret`]
/// span covers only the value bytes, not the `KEY=` that identifies it, so
/// re-detection over the bare value returns `None` and the secret would pass
/// through unredacted). This helper collapses the exact secret slice to one
/// marker using the class the span detector already reported, with the same
/// BLAKE3 hash-prefix scheme [`redact_value`] emits. Byte-identical across runs.
#[must_use]
pub fn redact_span(class: SecretClass, secret_slice: &str) -> String {
    let hash = blake3::hash(secret_slice.as_bytes());
    let hex = hash.to_hex();
    let prefix = &hex.as_str()[..HASH_PREFIX_LEN];
    format!("<REDACTED:{}:{}>", class.as_str(), prefix)
}

// ── Validation ─────────────────────────────────────────────────────────────────

/// Validates a graph record for unredacted sensitive fields.
///
/// Returns `Ok(())` when the record is safe to persist.
/// Returns `Err(CodegraphError::RedactionRequired)` when a sensitive field
/// contains an unredacted raw secret. The error names the field path but **never
/// echoes the raw secret value**.
///
/// **Code-graph records** (`Repository`, `File`, `Symbol`, etc.) always return
/// `Ok(())` — they are explicitly outside the redaction gate per
/// `docs/schema/redaction.md`.
///
/// **Edge and Tombstone records** carry no sensitive agent-authored fields and
/// always return `Ok(())`.
///
/// # Errors
///
/// Returns `Err(CodegraphError::RedactionRequired)` when a sensitive field on a
/// non-code-graph node contains an unredacted secret.
pub fn validate_record(record: &GraphRecord) -> Result<()> {
    let GraphRecord::Node { kind, domain, .. } = record else {
        return Ok(());
    };
    // `NodeKind::Diagnostic` is reused by agent-memory importers (traj, codex) which
    // set a non-None `domain`.  Only code-graph diagnostics (domain == None) are exempt.
    if is_code_graph_kind(*kind) && (*kind != NodeKind::Diagnostic || domain.is_none()) {
        return Ok(());
    }
    check_sensitive_fields(record)
}

/// Returns `true` when `kind` belongs to the code-graph domain.
///
/// Code-graph records are explicitly exempt from the redaction gate per
/// `docs/schema/redaction.md`.
pub(crate) const fn is_code_graph_kind(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Repository
            | NodeKind::File
            | NodeKind::Module
            | NodeKind::Symbol
            | NodeKind::Import
            | NodeKind::Diagnostic
            | NodeKind::PanicRiskSite
            | NodeKind::DebtMarker
            | NodeKind::UnsafeSite
            | NodeKind::LintSuppression
            | NodeKind::ScanCoverage
            | NodeKind::HistoryReplayWindow
            | NodeKind::HistoryReplayTip
            | NodeKind::Commit
            | NodeKind::Change
            | NodeKind::SemanticDrift
            | NodeKind::EmbeddingModel
            | NodeKind::EmbeddingVector
    )
}

/// Enumerates the present sensitive field `(field_path, value)` pairs on a
/// node record, in canonical field order.
///
/// This is the single source of truth for the sensitive-field index documented
/// in `docs/cli/redaction.md §Sensitive field index`. Absent fields are never
/// enumerated, so a caller can rely on the absent-vs-present distinction.
/// Edge and Tombstone records enumerate no fields.
///
/// Note: enumeration does **not** apply the code-graph exemption —
/// [`validate_record`] exempts code-graph kinds before checking, and the
/// redaction report (issue #266) deliberately scans every emitted record.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn sensitive_fields(record: &GraphRecord) -> Vec<(String, &str)> {
    let GraphRecord::Node {
        text,
        validation_summary,
        arguments_summary,
        arguments_handle,
        result_handle,
        stdout_handle,
        stderr_handle,
        patch_handle,
        title,
        body_handle,
        diff_hunk_handle,
        assignees,
        labels,
        url,
        user_context,
        ..
    } = record
    else {
        return Vec::new();
    };

    let mut fields: Vec<(String, &str)> = Vec::new();
    add(&mut fields, "text", text.as_deref());
    add(
        &mut fields,
        "validation_summary",
        validation_summary.as_deref(),
    );
    add(
        &mut fields,
        "arguments_summary",
        arguments_summary.as_deref(),
    );
    if let Some(h) = arguments_handle {
        add(&mut fields, "arguments_handle.inline", h.inline.as_deref());
    }
    if let Some(h) = result_handle {
        add(&mut fields, "result_handle.inline", h.inline.as_deref());
    }
    if let Some(h) = patch_handle {
        add(&mut fields, "patch_handle.inline", h.inline.as_deref());
    }
    if let Some(h) = stdout_handle {
        add(&mut fields, "stdout_handle.inline", h.inline.as_deref());
    }
    if let Some(h) = stderr_handle {
        add(&mut fields, "stderr_handle.inline", h.inline.as_deref());
    }
    add(&mut fields, "title", title.as_deref());
    if let Some(h) = body_handle {
        add(&mut fields, "body_handle.inline", h.inline.as_deref());
    }
    if let Some(h) = diff_hunk_handle {
        add(&mut fields, "diff_hunk_handle.inline", h.inline.as_deref());
    }
    add(&mut fields, "url", url.as_deref());
    if let Some(items) = assignees {
        for (i, item) in items.iter().enumerate() {
            add(&mut fields, &format!("assignees[{i}]"), Some(item.as_str()));
        }
    }
    if let Some(items) = labels {
        for (i, item) in items.iter().enumerate() {
            add(&mut fields, &format!("labels[{i}]"), Some(item.as_str()));
        }
    }
    add(
        &mut fields,
        "proposed_rule_text",
        user_context.proposed_rule_text.as_deref(),
    );
    add(
        &mut fields,
        "prompt_text",
        user_context.prompt_text.as_deref(),
    );
    add(
        &mut fields,
        "decision_rationale",
        user_context.decision_rationale.as_deref(),
    );
    add(
        &mut fields,
        "edited_rule_text",
        user_context.edited_rule_text.as_deref(),
    );
    add(&mut fields, "rule_text", user_context.rule_text.as_deref());
    add(
        &mut fields,
        "action_summary",
        user_context.action_summary.as_deref(),
    );
    add(
        &mut fields,
        "constraint_text",
        user_context.constraint_text.as_deref(),
    );

    fields
}

/// Appends a `(field_path, value)` pair when the field is present.
fn add<'a>(fields: &mut Vec<(String, &'a str)>, path: &str, value: Option<&'a str>) {
    if let Some(v) = value {
        fields.push((path.to_owned(), v));
    }
}

/// Checks all sensitive fields on a non-code-graph node.
fn check_sensitive_fields(record: &GraphRecord) -> Result<()> {
    let fields = sensitive_fields(record);

    // Pass 1: reject raw (unredacted) secrets.
    for (field_path, value) in &fields {
        check_field(field_path, Some(value))?;
    }

    // Pass 2: if any sensitive field carries a redaction marker, the node must
    // also carry `redaction_policy_version` so auditors can trace the policy
    // that was applied.  Reject marker-bearing fields when the version is absent.
    let GraphRecord::Node {
        redaction_policy_version,
        ..
    } = record
    else {
        return Ok(());
    };
    if redaction_policy_version.is_none() {
        for (field_path, value) in &fields {
            check_marker_field(field_path, Some(value))?;
        }
    }

    Ok(())
}

/// Checks a single optional field value for unredacted secrets.
fn check_field(field_path: &str, value: Option<&str>) -> Result<()> {
    let Some(v) = value else { return Ok(()) };
    if detect_secret(v).is_some() {
        return Err(CodegraphError::RedactionRequired {
            field_path: field_path.to_owned(),
        });
    }
    Ok(())
}

/// Rejects a field that carries a redaction marker when the node has no policy version.
fn check_marker_field(field_path: &str, value: Option<&str>) -> Result<()> {
    let Some(v) = value else { return Ok(()) };
    if is_redacted(v) {
        return Err(CodegraphError::RedactionMetadataMissing {
            field_path: field_path.to_owned(),
        });
    }
    Ok(())
}

// ── Pattern matchers ───────────────────────────────────────────────────────────

/// The first and last line of each kind of private key block.
const PRIVATE_KEY_BLOCKS: &[(&str, &str)] = &[
    (
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
    ),
    (
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "-----END OPENSSH PRIVATE KEY-----",
    ),
    (
        "-----BEGIN EC PRIVATE KEY-----",
        "-----END EC PRIVATE KEY-----",
    ),
    (
        "-----BEGIN DSA PRIVATE KEY-----",
        "-----END DSA PRIVATE KEY-----",
    ),
    ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----"),
    (
        "-----BEGIN ENCRYPTED PRIVATE KEY-----",
        "-----END ENCRYPTED PRIVATE KEY-----",
    ),
    (
        "-----BEGIN PGP PRIVATE KEY BLOCK-----",
        "-----END PGP PRIVATE KEY BLOCK-----",
    ),
];

fn find_ssh_private_key(value: &str) -> Option<usize> {
    PRIVATE_KEY_BLOCKS
        .iter()
        .find_map(|(begin, _)| value.find(begin))
}

fn find_database_url(value: &str) -> Option<usize> {
    const SCHEMES: &[&str] = &[
        "postgres://",
        "postgresql://",
        "mysql://",
        "mongodb://",
        "mongodb+srv://",
        "redis://",
        "mssql://",
    ];
    // Case-insensitive matching: `to_ascii_lowercase` preserves byte length for ASCII,
    // so positions in `lower` are identical to positions in `value`.
    let lower = value.to_ascii_lowercase();
    for scheme in SCHEMES {
        // Scan ALL occurrences so a non-credentialed decoy (e.g. `postgres://readonly@host/db`)
        // does not shadow a later credentialed URL with the same scheme.
        let mut search_from = 0_usize;
        while let Some(rel) = lower[search_from..].find(scheme) {
            let abs = search_from + rel;
            // Use the original value for credential extraction so we preserve the original casing.
            let after = &value[abs + scheme.len()..];
            // Limit credential search to the URL authority (everything before the first path,
            // query, fragment, or whitespace delimiter) to avoid matching an `@` that appears
            // in unrelated prose after the URL.
            let authority_end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#'))
                .unwrap_or(after.len());
            let authority = &after[..authority_end];
            // Require user:password@host — @ must follow a colon-separated pair.
            if let Some(at) = authority.find('@') {
                let before_at = &authority[..at];
                if let Some(colon) = before_at.find(':') {
                    // Password (after colon) must be non-empty; username may be empty
                    // to cover password-only URLs like `redis://:p4ssw0rd@host`.
                    if colon + 1 < before_at.len() {
                        return Some(abs);
                    }
                }
            }
            search_from = abs + 1;
            if search_from >= value.len() {
                break;
            }
        }
    }
    None
}

fn find_cloud_credential(value: &str) -> Option<usize> {
    const PREFIXES: &[&str] = &["AKIA", "ASIA"];
    for prefix in PREFIXES {
        let mut haystack = value;
        let mut base = 0_usize;
        while let Some(rel) = haystack.find(prefix) {
            let abs = base + rel;
            let tail = &value[abs + prefix.len()..];
            // Exactly 16 uppercase alphanumeric chars must follow.
            let key16: String = tail.chars().take(16).collect();
            if key16.len() == 16
                && key16
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                let end = abs + prefix.len() + 16;
                let next = value[end..].chars().next();
                let word_end = next.is_none_or(|c| !c.is_ascii_alphanumeric());
                let word_start =
                    abs == 0 || !value[..abs].ends_with(|c: char| c.is_ascii_alphanumeric());
                if word_start && word_end {
                    return Some(abs);
                }
            }
            base = abs + 1;
            if base >= value.len() {
                break;
            }
            haystack = &value[base..];
        }
    }
    None
}

fn find_webhook_secret(value: &str) -> Option<usize> {
    // Scan ALL occurrences so a short non-secret example (e.g. `whsec_test`)
    // does not shadow a later real signing secret.
    let mut search_from = 0_usize;
    while let Some(rel) = value[search_from..].find("whsec_") {
        let abs = search_from + rel;
        let after = &value[abs + 6..];
        let len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .count();
        if len >= 20 {
            return Some(abs);
        }
        search_from = abs + 1;
        if search_from >= value.len() {
            break;
        }
    }
    None
}

fn find_session_cookie(value: &str) -> Option<usize> {
    // Named session cookie prefixes (declared before any statements per Clippy).
    const SESSION_PREFIXES: &[&str] = &["sessionid=", "session=", "sid=", "connect.sid="];

    // JWT tokens always begin with eyJ (base64url of `{"`).
    // Scan ALL occurrences so a short mention ("JWTs start with eyJ") does not
    // shadow a real token that follows.
    let mut search_from = 0_usize;
    while let Some(rel) = value[search_from..].find("eyJ") {
        let abs = search_from + rel;
        let after = &value[abs + 3..];
        let len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/'))
            .count();
        if len >= 20 {
            return Some(abs);
        }
        search_from = abs + 1;
        if search_from >= value.len() {
            break;
        }
    }

    // Named session cookie prefixes — scan ALL occurrences per prefix so a short
    // decoy value ("session=test") does not block detection of the real cookie.
    for prefix in SESSION_PREFIXES {
        let mut search_from = 0_usize;
        while let Some(rel) = value[search_from..].find(prefix) {
            let abs = search_from + rel;
            let after = &value[abs + prefix.len()..];
            let len = after
                .find(|c: char| c.is_whitespace() || matches!(c, ';' | ','))
                .unwrap_or(after.len());
            if len >= 8 {
                return Some(abs);
            }
            search_from = abs + 1;
            if search_from >= value.len() {
                break;
            }
        }
    }
    None
}

fn find_api_token(value: &str) -> Option<usize> {
    if let Some((start, _)) = find_api_prefix_span(value) {
        return Some(start);
    }
    // Bearer token (HTTP Authorization header) — matched case-insensitively.
    // Scan ALL occurrences so a short example ("Bearer test") does not shadow
    // a real token that appears later in the same field.
    let lower = value.to_ascii_lowercase();
    let mut search_from = 0_usize;
    while let Some(rel) = lower[search_from..].find("bearer ") {
        let abs = search_from + rel;
        let after = &value[abs + 7..];
        let len = after
            .find(|c: char| c.is_whitespace())
            .unwrap_or(after.len());
        if len >= 20 {
            return Some(abs);
        }
        search_from = abs + 1;
        if search_from >= lower.len() {
            break;
        }
    }
    find_http_credential_span(value)
        .or_else(|| find_url_user_info_span(value))
        .map(|(start, _)| start)
}

/// Keeps the earlier of the best span so far and a newly found one (ties keep `best`).
///
/// A multi-pattern detector returns its EARLIEST match across every pattern, at
/// that pattern's full extent, so a forward-only caller never skips an earlier
/// secret and an overlapping later pattern never truncates an earlier match.
fn keep_earlier(best: &mut Option<(usize, usize)>, found: (usize, usize)) {
    if best.is_none_or(|kept| found.0 < kept.0) {
        *best = Some(found);
    }
}

/// Header names whose whole value is a credential (matched case-insensitively).
///
/// Only hyphenated names: a hyphen cannot appear in a source identifier, so a
/// `name: value` match is an HTTP header (or a header map key), never a struct
/// field or keyword argument.
const CREDENTIAL_HEADERS: &[&str] = &[
    "x-api-key",
    "api-key",
    "x-auth-token",
    "x-access-token",
    "private-token",
    "x-goog-api-key",
];

/// Header names whose value is `<scheme> <credential>`.
const AUTHORIZATION_HEADERS: &[&str] = &["proxy-authorization", "authorization"];

/// Authorization schemes whose parameter is a reusable credential. `Negotiate`
/// and `Digest` carry per-request challenge material and are left alone.
const AUTHORIZATION_SCHEMES: &[&str] = &["basic", "bearer", "token"];

/// URL query keys whose value is a credential (matched case-insensitively,
/// only directly after `?` or `&`).
const CREDENTIAL_QUERY_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "api-key",
    "access_token",
    "refresh_token",
    "id_token",
    "client_secret",
    "password",
    "token",
];

/// Shortest header or query value treated as a credential (the `env_secret` floor).
const MIN_HTTP_CREDENTIAL_LEN: usize = 8;

/// Bytes of a header credential or query value: every printable ASCII byte
/// except the delimiters that end a value in a log line, a header map, a shell
/// command or a source literal (whitespace, quotes, backtick, `<`, `>`, and the
/// braces of a header map or a `${…}` template interpolation).
///
/// A password is free to contain `!`, `$`, `@`, `*` or `^`; ending the value at
/// the first such byte left the tail raw, or (with a head under the floor) the
/// whole credential. `<` is excluded, so a `<REDACTED:…>` marker is never
/// re-detected, and non-ASCII bytes are excluded so a `«redacted:…»` marker is
/// not either. A query value additionally ends at `&` and `#`
/// ([`is_query_credential_byte`]).
const fn is_http_credential_byte(byte: u8) -> bool {
    byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\'' | b'`' | b'<' | b'>' | b'{' | b'}')
}

/// Bytes of a URL query value: [`is_http_credential_byte`] minus the `&` that
/// starts the next parameter and the `#` that starts the fragment.
const fn is_query_credential_byte(byte: u8) -> bool {
    is_http_credential_byte(byte) && !matches!(byte, b'&' | b'#')
}

/// Length of the header credential run at the start of `bytes`.
fn http_credential_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take_while(|b| is_http_credential_byte(**b))
        .count()
}

/// Length of the query value at the start of `bytes`.
fn query_credential_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take_while(|b| is_query_credential_byte(**b))
        .count()
}

/// Number of leading bytes of `bytes` that are in `set`.
fn skip_bytes(bytes: &[u8], set: &[u8]) -> usize {
    bytes.iter().take_while(|b| set.contains(b)).count()
}

/// Detects a credential carried as an HTTP header value or a URL query value.
///
/// Recognized forms (names case-insensitive):
/// - `x-api-key: <v>` and the other [`CREDENTIAL_HEADERS`], also as a quoted
///   header-map entry (`"X-Api-Key": "<v>"`);
/// - `Authorization: Basic|Bearer|Token <v>` (and `Proxy-Authorization`);
/// - `?api_key=<v>` / `&access_token=<v>` and the other [`CREDENTIAL_QUERY_KEYS`].
///
/// Returns the byte span of the credential VALUE only (the header name, scheme
/// and query key stay as structural context, as for `env_secret`), and only when
/// the value is at least [`MIN_HTTP_CREDENTIAL_LEN`] bytes.
fn find_http_credential_span(value: &str) -> Option<(usize, usize)> {
    let mut best = None;
    let lower = value.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let headers = CREDENTIAL_HEADERS
        .iter()
        .map(|name| (*name, false))
        .chain(AUTHORIZATION_HEADERS.iter().map(|name| (*name, true)));
    for (name, has_scheme) in headers {
        let mut search_from = 0_usize;
        while let Some(rel) = lower[search_from..].find(name) {
            let abs = search_from + rel;
            search_from = abs + 1;
            let starts_token =
                abs == 0 || !matches!(bytes[abs - 1], b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_');
            if !starts_token {
                continue;
            }
            let mut pos = abs + name.len();
            pos += skip_bytes(&bytes[pos..], b"\"'");
            pos += skip_bytes(&bytes[pos..], b" \t");
            if bytes.get(pos) != Some(&b':') {
                continue;
            }
            pos += 1;
            pos += skip_bytes(&bytes[pos..], b" \t");
            pos += skip_bytes(&bytes[pos..], b"\"'");
            if has_scheme {
                let Some(scheme) = AUTHORIZATION_SCHEMES.iter().find(|scheme| {
                    bytes[pos..].starts_with(scheme.as_bytes())
                        && bytes.get(pos + scheme.len()) == Some(&b' ')
                }) else {
                    continue;
                };
                pos += scheme.len();
                pos += skip_bytes(&bytes[pos..], b" ");
            }
            let len = http_credential_len(&bytes[pos..]);
            if len >= MIN_HTTP_CREDENTIAL_LEN {
                keep_earlier(&mut best, (pos, len));
                break;
            }
        }
    }
    for key in CREDENTIAL_QUERY_KEYS {
        let mut search_from = 0_usize;
        while let Some(rel) = lower[search_from..].find(key) {
            let abs = search_from + rel;
            search_from = abs + 1;
            if abs == 0 || !matches!(bytes[abs - 1], b'?' | b'&') {
                continue;
            }
            let pos = abs + key.len();
            if bytes.get(pos) != Some(&b'=') {
                continue;
            }
            let len = query_credential_len(&bytes[pos + 1..]);
            if len >= MIN_HTTP_CREDENTIAL_LEN {
                keep_earlier(&mut best, (pos + 1, len));
                break;
            }
        }
    }
    best
}

/// The earliest login in a URL: the `user:password` of `https://user:password@host`.
fn find_url_user_info_span(value: &str) -> Option<(usize, usize)> {
    let bytes = value.as_bytes();
    memchr::memchr_iter(b':', bytes).find_map(|colon| url_user_info_at(bytes, colon))
}

/// The `(start, len)` of the login in the URL whose scheme ends before the `:`
/// at `colon`, or `None` when that is no URL or its host has no login with a `:`.
///
/// Any scheme counts, so `amqps://`, `postgresql+psycopg2://` and a proxy URL
/// need no list. The user name is masked with the password, because some hosts
/// take the token as the user (`https://<token>:x-oauth-basic@host`). A login
/// without a `:`, as in `ssh://git@host`, names an account and is no secret.
///
/// The login ends at the last `@` before the host ends, as browsers and curl
/// read it, so an `@` in the password leaves no tail. The bytes read stop at the
/// first `/`, so a text costs one pass however many URLs it holds. A letter
/// outside ASCII is part of the login: people type a password as it is.
fn url_user_info_at(bytes: &[u8], colon: usize) -> Option<(usize, usize)> {
    // JSON text may escape each slash.
    let start = [&b"://"[..], br":\/\/"]
        .iter()
        .find(|slashes| bytes[colon..].starts_with(slashes))
        .map(|slashes| colon + slashes.len())?;
    if colon == 0 || !bytes[colon - 1].is_ascii_alphanumeric() {
        return None;
    }
    let authority = &bytes[start..];
    let end = authority
        .iter()
        .position(|&byte| {
            byte.is_ascii() && !is_http_credential_byte(byte)
                || matches!(byte, b'/' | b'?' | b'#' | b'\\')
        })
        .unwrap_or(authority.len());
    let len = memchr::memrchr(b'@', &authority[..end])?;
    let login = &authority[..len];
    let masked = memchr::memmem::find(login, REDACTION_MARKER.as_bytes()).is_some();
    (login.len() > 1 && login.contains(&b':') && !masked).then_some((start, len))
}

fn find_env_secret(value: &str) -> Option<usize> {
    find_env_assignment(value, true).map(|found| found.key_start)
}

/// Scans backwards from `eq_pos` to find the start byte of the env key.
fn env_key_start(value: &str, eq_pos: usize) -> usize {
    value[..eq_pos]
        .rfind(|c: char| !c.is_ascii_uppercase() && !c.is_ascii_digit() && c != '_')
        .map_or(0, |p| {
            let ch = value[p..].chars().next().unwrap_or(' ');
            p + ch.len_utf8()
        })
}

fn find_email(value: &str) -> Option<usize> {
    const BLOCKED_EXTENSIONS: &[&str] = &[
        "js", "go", "ts", "cpp", "rb", "json", "yaml", "yml", "toml", "txt", "html", "css", "bat",
        "lock", "class",
    ];

    // `@` is ASCII, so its byte positions are exactly its `char` positions.
    for idx in memchr::memchr_iter(b'@', value.as_bytes()) {
        let before = &value[..idx];
        let username_len = before
            .chars()
            .rev()
            .take_while(|&ch| {
                ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '%' | '+' | '-')
            })
            .count();
        if username_len == 0 {
            continue;
        }

        // Context-aware check: reject if username is preceded by a path separator
        let start_idx = idx - username_len;
        if start_idx > 0 {
            let prev_char = value[..start_idx].chars().next_back();
            if prev_char == Some('/') || prev_char == Some('\\') {
                continue;
            }
        }

        // Parse domain walking forward
        let after = &value[idx + 1..];
        let mut domain_len = 0;
        for ch in after.chars() {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' {
                domain_len += ch.len_utf8();
            } else {
                break;
            }
        }

        // Context-aware check: reject if domain is followed by a path separator
        let next_char = after[domain_len..].chars().next();
        if next_char == Some('/') || next_char == Some('\\') {
            continue;
        }
        if next_char == Some(':') {
            let after_colon = after[domain_len + 1..].chars().next();
            if after_colon.is_some_and(|ch| !ch.is_whitespace()) {
                continue;
            }
        }

        let mut domain_str = &after[..domain_len];
        while domain_str.ends_with('.') || domain_str.ends_with('-') {
            domain_str = &domain_str[..domain_str.len() - 1];
        }
        let labels: Vec<&str> = domain_str.split('.').collect();

        if labels.len() >= 2 && labels.iter().all(|l| !l.is_empty()) {
            let last_label = labels.last().unwrap();
            let is_punycode = last_label.to_lowercase().starts_with("xn--")
                && last_label.len() >= 6
                && last_label[4..]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-');
            let is_alphabetic =
                last_label.len() >= 2 && last_label.chars().all(|c| c.is_ascii_alphabetic());

            if is_alphabetic || is_punycode {
                let tld_lower = last_label.to_lowercase();
                if !BLOCKED_EXTENSIONS.contains(&tld_lower.as_str()) {
                    return Some(start_idx);
                }
            }
        }
    }
    None
}

// ── Span Matchers ─────────────────────────────────────────────────────────────

fn find_ssh_private_key_span(value: &str) -> Option<(usize, usize)> {
    let mut best = None;
    for (begin, end) in PRIVATE_KEY_BLOCKS {
        if let Some(start) = value.find(begin) {
            // A block with no last line runs to the end of the text.
            let len = value[start..]
                .find(end)
                .map_or(value.len() - start, |at| at + end.len());
            keep_earlier(&mut best, (start, len));
        }
    }
    best
}

fn find_database_url_span(value: &str) -> Option<(usize, usize)> {
    const SCHEMES: &[&str] = &[
        "postgres://",
        "postgresql://",
        "mysql://",
        "mongodb://",
        "mongodb+srv://",
        "redis://",
        "mssql://",
    ];
    let mut best = None;
    let lower = value.to_ascii_lowercase();
    for scheme in SCHEMES {
        let mut search_from = 0_usize;
        while let Some(rel) = lower[search_from..].find(scheme) {
            let abs = search_from + rel;
            let after = &value[abs + scheme.len()..];
            let authority_end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#'))
                .unwrap_or(after.len());
            let authority = &after[..authority_end];
            if let Some(at) = authority.find('@') {
                let before_at = &authority[..at];
                if let Some(colon) = before_at.find(':')
                    && colon + 1 < before_at.len()
                {
                    let url_len = value[abs..]
                        .find(|c: char| {
                            c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ',' | ';')
                        })
                        .unwrap_or_else(|| value[abs..].len());
                    keep_earlier(&mut best, (abs, url_len));
                    break;
                }
            }
            search_from = abs + 1;
            if search_from >= value.len() {
                break;
            }
        }
    }
    best
}

fn find_cloud_credential_span(value: &str) -> Option<(usize, usize)> {
    const PREFIXES: &[&str] = &["AKIA", "ASIA"];
    let mut best = None;
    for prefix in PREFIXES {
        let mut haystack = value;
        let mut base = 0_usize;
        while let Some(rel) = haystack.find(prefix) {
            let abs = base + rel;
            let tail = &value[abs + prefix.len()..];
            let key16: String = tail.chars().take(16).collect();
            if key16.len() == 16
                && key16
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                let end = abs + prefix.len() + 16;
                let next = value[end..].chars().next();
                let word_end = next.is_none_or(|c| !c.is_ascii_alphanumeric());
                let word_start =
                    abs == 0 || !value[..abs].ends_with(|c: char| c.is_ascii_alphanumeric());
                if word_start && word_end {
                    keep_earlier(&mut best, (abs, prefix.len() + 16));
                    break;
                }
            }
            base = abs + 1;
            if base >= value.len() {
                break;
            }
            haystack = &value[base..];
        }
    }
    best
}

fn find_webhook_secret_span(value: &str) -> Option<(usize, usize)> {
    let mut search_from = 0_usize;
    while let Some(rel) = value[search_from..].find("whsec_") {
        let abs = search_from + rel;
        let after = &value[abs + 6..];
        let len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .count();
        if len >= 20 {
            return Some((abs, 6 + len));
        }
        search_from = abs + 1;
        if search_from >= value.len() {
            break;
        }
    }
    None
}

fn find_session_cookie_span(value: &str) -> Option<(usize, usize)> {
    const SESSION_PREFIXES: &[&str] = &["sessionid=", "session=", "sid=", "connect.sid="];
    let mut best = None;
    let mut search_from = 0_usize;
    while let Some(rel) = value[search_from..].find("eyJ") {
        let abs = search_from + rel;
        let after = &value[abs + 3..];
        let len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/'))
            .count();
        if len >= 20 {
            keep_earlier(&mut best, (abs, 3 + len));
            break;
        }
        search_from = abs + 1;
        if search_from >= value.len() {
            break;
        }
    }
    for prefix in SESSION_PREFIXES {
        let mut search_from = 0_usize;
        while let Some(rel) = value[search_from..].find(prefix) {
            let abs = search_from + rel;
            let after = &value[abs + prefix.len()..];
            // A cookie value may stand in quotes. A quote after which no value
            // starts closes a string (`"sid=" + id`), so it is not one.
            let opening = after.len() - after.trim_start_matches('\\').len();
            let opening = match after.as_bytes().get(opening..) {
                Some([b'"' | b'\'', first, ..]) if first.is_ascii_alphanumeric() => opening + 1,
                _ => 0,
            };
            let len = after[opening..]
                .find(|c: char| c.is_whitespace() || matches!(c, ';' | ',' | '"' | '\''))
                .map_or(after.len(), |len| opening + len);
            if len - opening >= 8 {
                // The backslashes of an escaped closing quote stay with it.
                let len = if after[len..].starts_with(['"', '\'']) {
                    after[..len].trim_end_matches('\\').len()
                } else {
                    len
                };
                keep_earlier(&mut best, (abs, prefix.len() + len));
                break;
            }
            search_from = abs + 1;
            if search_from >= value.len() {
                break;
            }
        }
    }
    best
}

/// Every part of the API-token detector, ungated: the test reference.
#[cfg(test)]
fn find_api_token_span(value: &str) -> Option<(usize, usize)> {
    find_api_token_span_gated(value, ANCHOR_API_TOKEN)
}

/// A detector part: the earliest `(start, len)` span it finds in a text.
type SpanFinder = fn(&str) -> Option<(usize, usize)>;

/// The API-token detector running only the parts whose anchor bit (see
/// [`secret_anchors`]) is set in `anchors`; a skipped part cannot match, so the
/// answer is the same as with every part run.
///
/// Two parts can match overlapping text: in `https://ghp_…:password@host` the
/// user name is a token by itself. The span covers both, because the rest of a
/// login is no longer seen without its start.
fn find_api_token_span_gated(value: &str, anchors: u16) -> Option<(usize, usize)> {
    let parts: [(u16, SpanFinder); 4] = [
        (ANCHOR_API_PREFIX, find_api_prefix_span),
        (ANCHOR_API_BEARER, find_bearer_token_span),
        (ANCHOR_API_HTTP, find_http_credential_span),
        (ANCHOR_API_USER_INFO, find_url_user_info_span),
    ];
    let found = parts
        .into_iter()
        .filter(|(bit, _)| anchors & bit != 0)
        .filter_map(|(_, find)| find(value))
        .map(|(start, len)| (SecretClass::ApiToken, start, len));
    earliest_whole(found).map(|(_, start, len)| (start, len))
}

/// Well-known API token prefixes.
const API_TOKEN_PREFIXES: &[&str] = &[
    "sk-",         // OpenAI and compatible providers
    "sk_",         // Stripe live/test secret keys
    "rk_",         // Stripe live/test restricted keys
    "ghp_",        // GitHub personal access token (classic)
    "ghs_",        // GitHub server-to-server token
    "github_pat_", // GitHub fine-grained PAT
    "glpat-",      // GitLab personal access token
    "xoxb-",       // Slack bot token
    "xoxp-",       // Slack user token
];

/// The shortest run of token bytes after a prefix that counts as a token.
const MIN_TOKEN_BYTES: usize = 20;

/// The earliest well-known API token prefix followed by at least
/// [`MIN_TOKEN_BYTES`] token bytes, unless it is part of a name
/// ([`is_name_of_words`]).
fn find_api_prefix_span(value: &str) -> Option<(usize, usize)> {
    let mut best = None;
    for prefix in API_TOKEN_PREFIXES {
        let mut search_from = 0_usize;
        while let Some(rel) = value[search_from..].find(prefix) {
            let abs = search_from + rel;
            let after = &value[abs + prefix.len()..];
            let len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                .count();
            if len >= MIN_TOKEN_BYTES && !is_name_of_words(&value[..abs], &after[..len]) {
                keep_earlier(&mut best, (abs, prefix.len() + len));
                break;
            }
            search_from = abs + prefix.len();
        }
    }
    best
}

/// Whether a token prefix is only the end of a word in a name, as in
/// `task_priority_queue_store`, `network_request_timeout` or `risk-based-review`.
///
/// Two things must hold, and in doubt the answer is no, so the text is masked:
///
/// - `before` ends in a lowercase letter that belongs to a word. In JSON text
///   the `n` of a `\n` escape does not;
/// - `tail`, the token bytes after the prefix, is all words ([`is_word`]). A
///   generated key is not, also when it stands directly after a word.
fn is_name_of_words(before: &str, tail: &str) -> bool {
    let after_a_word = match before.as_bytes() {
        [] | [.., b'\\', _] => false,
        [.., last] => last.is_ascii_lowercase(),
    };
    after_a_word && tail.split(['_', '-', '.']).all(is_word)
}

/// Whether `part` of a name is a word: `queue`, `utf8`, `MAIN`, `2026`,
/// `EventId`, or nothing (`a__b`). Digits stand at the end only, each capital of
/// a mixed-case word starts a new one, and no word reaches
/// [`MIN_TOKEN_BYTES`]. Random text breaks one of these within a few bytes.
fn is_word(part: &str) -> bool {
    let letters = part.trim_end_matches(|c: char| c.is_ascii_digit());
    if part.len() - letters.len() >= MIN_TOKEN_BYTES {
        return false;
    }
    if letters.bytes().all(|b| b.is_ascii_uppercase()) {
        return letters.len() < MIN_TOKEN_BYTES;
    }
    letters
        .split(|c: char| c.is_ascii_uppercase())
        .enumerate()
        .all(|(index, rest)| {
            (index == 0 || !rest.is_empty())
                && rest.len() < MIN_TOKEN_BYTES
                && rest.bytes().all(|b| b.is_ascii_lowercase())
        })
}

/// The earliest `bearer ` (any ASCII case) followed by at least 20 token bytes.
fn find_bearer_token_span(value: &str) -> Option<(usize, usize)> {
    let mut best = None;
    let lower = value.to_ascii_lowercase();
    let mut search_from = 0_usize;
    while let Some(rel) = lower[search_from..].find("bearer ") {
        let abs = search_from + rel;
        let after = &value[abs + 7..];
        let len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
            .unwrap_or(after.len());
        if len >= 20 {
            keep_earlier(&mut best, (abs, 7 + len));
            break;
        }
        search_from = abs + 1;
        if search_from >= lower.len() {
            break;
        }
    }
    best
}

fn find_email_span(value: &str) -> Option<(usize, usize)> {
    const BLOCKED_EXTENSIONS: &[&str] = &[
        "js", "go", "ts", "cpp", "rb", "json", "yaml", "yml", "toml", "txt", "html", "css", "bat",
        "lock", "class",
    ];
    // `@` is ASCII, so its byte positions are exactly its `char` positions.
    for idx in memchr::memchr_iter(b'@', value.as_bytes()) {
        let before = &value[..idx];
        let username_len = before
            .chars()
            .rev()
            .take_while(|&ch| {
                ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '%' | '+' | '-')
            })
            .count();
        if username_len == 0 {
            continue;
        }
        let start_idx = idx - username_len;
        if start_idx > 0 {
            let prev_char = value[..start_idx].chars().next_back();
            if prev_char == Some('/') || prev_char == Some('\\') {
                continue;
            }
        }
        let after = &value[idx + 1..];
        let mut domain_len = 0;
        for ch in after.chars() {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' {
                domain_len += ch.len_utf8();
            } else {
                break;
            }
        }
        let next_char = after[domain_len..].chars().next();
        if next_char == Some('/') || next_char == Some('\\') {
            continue;
        }
        if next_char == Some(':') {
            let after_colon = after[domain_len + 1..].chars().next();
            if after_colon.is_some_and(|ch| !ch.is_whitespace()) {
                continue;
            }
        }
        let mut domain_str = &after[..domain_len];
        while domain_str.ends_with('.') || domain_str.ends_with('-') {
            domain_str = &domain_str[..domain_str.len() - 1];
        }
        let labels: Vec<&str> = domain_str.split('.').collect();
        if labels.len() >= 2 && labels.iter().all(|l| !l.is_empty()) {
            let last_label = labels.last().unwrap();
            let is_punycode = last_label.to_lowercase().starts_with("xn--")
                && last_label.len() >= 6
                && last_label[4..]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-');
            let is_alphabetic =
                last_label.len() >= 2 && last_label.chars().all(|c| c.is_ascii_alphabetic());
            if is_alphabetic || is_punycode {
                let tld_lower = last_label.to_lowercase();
                if !BLOCKED_EXTENSIONS.contains(&tld_lower.as_str()) {
                    let total_len = idx + 1 + domain_str.len() - start_idx;
                    return Some((start_idx, total_len));
                }
            }
        }
    }
    None
}

/// Returns true when `token` is EXACTLY one redaction placeholder and nothing
/// else — either the `«redacted:secret»` [`REDACTION_MARKER`] or a well-formed
/// `<REDACTED:…>` marker (matching `^<REDACTED:[^>]*>$`) with no bytes after the
/// closing `>`. The env-secret span matcher uses this to skip a value that is
/// ALREADY fully redacted, while still redacting a value that merely BEGINS with a
/// placeholder and hides a secret tail after it (e.g. `<REDACTED:secret>!tail`,
/// produced when `redact_code_text` redacts a leading higher-priority API token
/// first). A prefix-only `starts_with("<REDACTED:")` guard leaked that tail
/// (Codex round-9 P1).
fn is_exact_placeholder(token: &str) -> bool {
    if token == REDACTION_MARKER {
        return true;
    }
    token
        .strip_prefix("<REDACTED:")
        .is_some_and(|rest| rest.ends_with('>') && !rest[..rest.len() - 1].contains('>'))
}

fn find_env_secret_span(value: &str) -> Option<(usize, usize)> {
    find_env_assignment(value, false).map(|found| (found.start, found.len))
}

/// A `KEY=value` assignment whose key names a secret.
struct EnvAssignment {
    key_start: usize,
    /// Where the value starts, after an opening quote.
    start: usize,
    /// The length of the value, without a closing quote.
    len: usize,
}

/// The first assignment in `value` that holds a secret.
///
/// Both [`find_env_secret`] and [`find_env_secret_span`] are this one search.
/// They were two copies, and a passphrase with spaces was a secret to one and
/// harmless to the other.
///
/// With `whole_text`, a placeholder behind a quote with no partner still counts
/// (`PASSWORD="<REDACTED:secret> horse`): only the first word of that value was
/// masked, and a caller that replaces the whole text can cover the rest.
fn find_env_assignment(value: &str, whole_text: bool) -> Option<EnvAssignment> {
    // Secret-name allowlist per docs/schema/redaction.md.
    const KEYWORDS: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASS",
        "PWD",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "API_KEY",
        "AUTH",
        "COOKIE",
        "DATABASE_URL",
        "DB_URL",
        "WEBHOOK_SECRET",
    ];
    // `=` is ASCII, so its byte positions are exactly its `char` positions.
    for eq_pos in memchr::memchr_iter(b'=', value.as_bytes()) {
        let key_start = env_key_start(value, eq_pos);
        let key = &value[key_start..eq_pos];
        // `env_key_start` stops at the first byte that an env-var name cannot
        // hold, so a non-empty key is well formed.
        if key.is_empty() || !KEYWORDS.iter().any(|kw| key.contains(kw)) {
            continue;
        }
        let rest = &value[eq_pos + 1..];
        let Some((offset, len)) = env_value_span(rest) else {
            continue;
        };
        let start = eq_pos + 1 + offset;
        // Only a value that is EXACTLY one placeholder is already redacted. One
        // that begins with a placeholder can hide a secret tail after it
        // (`PASSWORD=<REDACTED:secret>!tail`), so it is a secret as a whole.
        if is_exact_placeholder(&value[start..start + len])
            && !(whole_text && offset > 0 && quoted_env_value(rest).is_none())
        {
            continue;
        }
        return Some(EnvAssignment {
            key_start,
            start,
            len,
        });
    }
    None
}

/// The shortest value, with its quotes, that counts as a secret.
const MIN_ENV_VALUE_LEN: usize = 8;

/// Where the value at the start of `rest` begins and how long it is, without
/// its quotes. `None` when it is too short to be a secret.
///
/// A quoted value runs to its closing quote, with the spaces, semicolons and
/// line breaks in it. A quote with no partner, or one that closes at once
/// (`KEY=''secret`), is an ordinary byte, so a stray quote cannot swallow the
/// rest of the text.
fn env_value_span(rest: &str) -> Option<(usize, usize)> {
    let quoted = quoted_env_value(rest);
    if let Some((open, inner, close)) = quoted
        && open + inner + close >= MIN_ENV_VALUE_LEN
        && inner > 0
    {
        let end = open + inner + close;
        // `"abc"def` is one shell word, so mask its tail too. A byte that ends
        // the literal or the list around the assignment is not part of it.
        let tail = rest[end..]
            .starts_with(|c: char| !c.is_whitespace() && !";,:}])>\"'`\\&|<".contains(c));
        return Some(if tail {
            (0, end + unquoted_env_value_len(&rest[end..]))
        } else {
            (open, inner)
        });
    }
    let len = unquoted_env_value_len(rest);
    if len < MIN_ENV_VALUE_LEN {
        return None;
    }
    // Leave an opening quote with no partner in place.
    let open = usize::from(quoted.is_none() && rest.starts_with(['"', '\'']));
    Some((open, len - open))
}

/// The lengths of the opening quote, the text and the closing quote at the
/// start of `rest`.
///
/// Besides `"…"` and `'…'` it knows the shell's `$'…'` and `$"…"`, and a quote
/// inside a string literal (`\"…\"` in JSON, with more backslashes for each
/// level). Within `"…"` and `$'…'` a backslash escapes a quote.
fn quoted_env_value(rest: &str) -> Option<(usize, usize, usize)> {
    let word = rest.strip_prefix('$').unwrap_or(rest);
    let dollar = rest.len() - word.len();
    let level = word.len() - word.trim_start_matches('\\').len();
    let quote = *word
        .as_bytes()
        .get(level)
        .filter(|byte| matches!(byte, b'"' | b'\''))?;
    let open = dollar + level + 1;
    let inner = &rest[open..];
    let escapes = quote == b'"' || dollar > 0;
    let mut first = None;
    for at in memchr::memchr_iter(quote, inner.as_bytes()) {
        let backslashes = inner.as_bytes()[..at]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
            .count();
        let Some(more) = backslashes.checked_sub(level) else {
            continue;
        };
        let found = (open, at - level, level + 1);
        if !escapes || more % (2 * (level + 1)) == 0 {
            return Some(found);
        }
        first.get_or_insert(found);
    }
    // Every quote is escaped, as in `"C:\dir\"`. Then the first one closes.
    first
}

/// The length of a value with no quotes: up to the first space, tab, line
/// break or semicolon. A backslash takes the space, tab or semicolon after it
/// into the value, as in a shell.
fn unquoted_env_value_len(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut from = 0;
    while let Some(at) = rest[from..].find(['\n', '\r', ';', ' ', '\t']) {
        let at = from + at;
        // A pair of backslashes is one literal backslash, so only an odd run
        // escapes the byte after it.
        let backslashes = bytes[from..at]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
            .count();
        let escaped = backslashes % 2 == 1 && !matches!(bytes[at], b'\n' | b'\r');
        if !escaped {
            return at;
        }
        from = at + 1;
    }
    rest.len()
}

/// Anchor bits for [`secret_anchors`]: one per detector, for a substring that
/// every one of its matches must contain.
const ANCHOR_SSH: u16 = 1 << 0;
const ANCHOR_DATABASE_URL: u16 = 1 << 1;
const ANCHOR_CLOUD: u16 = 1 << 2;
const ANCHOR_WEBHOOK: u16 = 1 << 3;
const ANCHOR_SESSION: u16 = 1 << 4;
const ANCHOR_API_PREFIX: u16 = 1 << 5;
const ANCHOR_EMAIL: u16 = 1 << 6;
const ANCHOR_ENV: u16 = 1 << 7;
const ANCHOR_API_BEARER: u16 = 1 << 8;
const ANCHOR_API_HTTP: u16 = 1 << 9;
const ANCHOR_API_USER_INFO: u16 = 1 << 10;
/// Any part of the API-token detector: it runs when one of its four parts can.
const ANCHOR_API_TOKEN: u16 =
    ANCHOR_API_PREFIX | ANCHOR_API_BEARER | ANCHOR_API_HTTP | ANCHOR_API_USER_INFO;

/// Finds which detectors (of [`detect_secret`] and [`detect_secret_span`]) can
/// possibly match `value`.
///
/// Each bit is a necessary condition for its detector, never a sufficient
/// one: a set bit means "run the detector", a clear bit means the detector is
/// certain to return `None`, because every match it can report contains the
/// anchor named here.
///
/// - SSH key: every marker starts `-----BEGIN `.
/// - Database URL: a `://` directly after one of the scheme names, in any
///   ASCII case (the detector searches an ASCII-lowercased copy for
///   `<scheme>://`), so an `https://` link does not wake it.
/// - Cloud credential: `AKIA` or `ASIA`.
/// - Webhook secret: `whsec_`.
/// - Session cookie: `eyJ`, or an `=` directly after `sessionid`, `session`
///   or `sid` (the last also ends `connect.sid`).
/// - API token, one bit per part of the detector: one of the nine prefixes
///   (`ANCHOR_API_PREFIX`); `bearer ` in any ASCII case (`ANCHOR_API_BEARER`:
///   the detector searches an ASCII-lowercased copy, and ASCII lowercasing
///   maps byte for byte); an HTTP credential (`ANCHOR_API_HTTP`): a header
///   name (each of [`CREDENTIAL_HEADERS`] contains `api-key` or `-token`,
///   each of [`AUTHORIZATION_HEADERS`] contains `authorization`) or a `?`/`&`
///   directly followed by one of [`CREDENTIAL_QUERY_KEYS`], all in any ASCII
///   case; a login in a URL (`ANCHOR_API_USER_INFO`), found in full, because
///   every `https://` link holds the `://`. A prefix such as `sk_` also ends
///   `task_`, so the parts are gated apart: a snake-case name runs the prefix
///   search only.
/// - Email: an `@` directly after a username byte (ASCII alphanumeric or one
///   of `._%+-`): the detector skips an `@` with an empty username, so a
///   decorator does not wake it.
/// - Env secret: an `=` directly after an ASCII uppercase letter, digit or
///   `_`: the detector skips an `=` whose key is empty or holds any other
///   byte, so `x = 1` does not wake it.
///
/// Every anchor is ASCII, so a byte-level match is also a match of the `str`
/// searches the detectors run. Each anchor is found from a pivot byte that
/// every one of its occurrences contains at a fixed offset, located with
/// `memchr`, instead of a branch per byte of `value`.
fn secret_anchors(value: &str) -> u16 {
    let bytes = value.as_bytes();
    let mut anchors = 0_u16;
    for pos in memchr::memchr3_iter(b'-', b'_', b'=', bytes) {
        anchors |= match bytes[pos] {
            b'-' => dash_anchors(bytes, pos),
            b'_' => underscore_anchors(bytes, pos),
            _ => equals_anchors(bytes, pos),
        };
    }
    for pos in memchr::memchr3_iter(b'@', b':', b'?', bytes) {
        if bytes[pos] == b':' && url_user_info_at(bytes, pos).is_some() {
            anchors |= ANCHOR_API_USER_INFO;
        }
        anchors |= match bytes[pos] {
            b'@' if pos > 0 && is_username_byte(bytes[pos - 1]) => ANCHOR_EMAIL,
            b':' if bytes[pos..].starts_with(b"://")
                && ends_with_database_scheme(&bytes[..pos]) =>
            {
                ANCHOR_DATABASE_URL
            }
            b'?' if starts_with_query_key(&bytes[pos + 1..]) => ANCHOR_API_HTTP,
            _ => 0,
        };
    }
    if memchr::memchr_iter(b'&', bytes).any(|pos| starts_with_query_key(&bytes[pos + 1..])) {
        anchors |= ANCHOR_API_HTTP;
    }
    if memchr::memchr2_iter(b'b', b'B', bytes)
        .any(|pos| starts_with_ignore_ascii_case(&bytes[pos..], b"bearer "))
    {
        anchors |= ANCHOR_API_BEARER;
    }
    // `authorization` holds its only `z` at offset 7.
    if memchr::memchr2_iter(b'z', b'Z', bytes)
        .any(|pos| pos >= 7 && starts_with_ignore_ascii_case(&bytes[pos - 7..], b"authorization"))
    {
        anchors |= ANCHOR_API_HTTP;
    }
    if memchr::memmem::find(bytes, b"AKIA").is_some()
        || memchr::memmem::find(bytes, b"ASIA").is_some()
    {
        anchors |= ANCHOR_CLOUD;
    }
    if memchr::memmem::find(bytes, b"eyJ").is_some() {
        anchors |= ANCHOR_SESSION;
    }
    anchors
}

/// [`secret_anchors`] bits pivoted on a `-` at `pos`: the SSH marker, the
/// `-token` and `api-key` header fragments, and the token prefixes ending `-`.
fn dash_anchors(bytes: &[u8], pos: usize) -> u16 {
    const DASH_PREFIXES: &[&[u8]] = &[b"sk-", b"glpat-", b"xoxb-", b"xoxp-"];
    let rest = &bytes[pos..];
    let head = &bytes[..=pos];
    let mut anchors = 0;
    if rest.starts_with(b"-----BEGIN ") {
        anchors |= ANCHOR_SSH;
    }
    if starts_with_ignore_ascii_case(rest, b"-token")
        || (pos >= 3 && starts_with_ignore_ascii_case(&bytes[pos - 3..], b"api-key"))
    {
        anchors |= ANCHOR_API_HTTP;
    }
    if DASH_PREFIXES.iter().any(|prefix| head.ends_with(prefix)) {
        anchors |= ANCHOR_API_PREFIX;
    }
    anchors
}

/// [`secret_anchors`] bits pivoted on a `_` at `pos`: `whsec_` and the token
/// prefixes ending `_`.
fn underscore_anchors(bytes: &[u8], pos: usize) -> u16 {
    let head = &bytes[..=pos];
    // Dispatch on the byte before the `_`, which tells the candidates apart:
    // `_` is common in source (every snake-case name), these endings are not.
    match pos.checked_sub(1).map(|before| bytes[before]) {
        Some(b'c') if head.ends_with(b"whsec_") => ANCHOR_WEBHOOK,
        Some(b'k') if head.ends_with(b"sk_") || head.ends_with(b"rk_") => ANCHOR_API_PREFIX,
        Some(b'p') if head.ends_with(b"ghp_") => ANCHOR_API_PREFIX,
        Some(b's') if head.ends_with(b"ghs_") => ANCHOR_API_PREFIX,
        Some(b't') if head.ends_with(b"github_pat_") => ANCHOR_API_PREFIX,
        _ => 0,
    }
}

/// [`secret_anchors`] bits pivoted on an `=` at `pos`: a named session cookie
/// and an env-style key.
fn equals_anchors(bytes: &[u8], pos: usize) -> u16 {
    let head = &bytes[..pos];
    let mut anchors = 0;
    if head.ends_with(b"session") || head.ends_with(b"sessionid") || head.ends_with(b"sid") {
        anchors |= ANCHOR_SESSION;
    }
    if head
        .last()
        .is_some_and(|&byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        anchors |= ANCHOR_ENV;
    }
    anchors
}

/// Whether `head` ends with a database-URL scheme name, in any ASCII case.
fn ends_with_database_scheme(head: &[u8]) -> bool {
    const SCHEME_NAMES: &[&[u8]] = &[
        b"postgres",
        b"postgresql",
        b"mysql",
        b"mongodb",
        b"mongodb+srv",
        b"redis",
        b"mssql",
    ];
    SCHEME_NAMES.iter().any(|name| {
        head.len() >= name.len() && head[head.len() - name.len()..].eq_ignore_ascii_case(name)
    })
}

/// Whether `rest` starts with one of [`CREDENTIAL_QUERY_KEYS`], in any ASCII case.
fn starts_with_query_key(rest: &[u8]) -> bool {
    CREDENTIAL_QUERY_KEYS
        .iter()
        .any(|key| starts_with_ignore_ascii_case(rest, key.as_bytes()))
}

/// The bytes an email username may end with (see `find_email_span`).
const fn is_username_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn starts_with_ignore_ascii_case(rest: &[u8], pattern: &[u8]) -> bool {
    rest.len() >= pattern.len() && rest[..pattern.len()].eq_ignore_ascii_case(pattern)
}

/// Detects the span (class, start byte offset, and length) of the EARLIEST secret
/// in `value`.
///
/// Every detector that can match runs and the match with the smallest start offset wins; a tie
/// goes to the higher-priority class (the order below). Returning the earliest
/// match, not the first class's match, is what makes a forward-only caller safe:
/// `proof_capture::redact_verifier_output` copies everything before the returned
/// span verbatim, so a class-priority pick that lay after an earlier secret let
/// that earlier secret through (Codex review on #620). Each detector likewise
/// returns its own earliest match across all of its patterns, at full extent.
///
/// The span also covers every match that overlaps it. In
/// `KEY=$'-----BEGIN RSA PRIVATE KEY-----…` the environment value starts first
/// but ends at the first space, and without its `BEGIN` the key is no longer
/// seen.
///
/// A detector whose anchor (see [`secret_anchors`]) is absent from `value` is
/// skipped, which cannot change the answer: it would have returned `None`.
#[must_use]
pub fn detect_secret_span(value: &str) -> Option<(SecretClass, usize, usize)> {
    earliest_whole(detector_matches(value).into_iter().flatten())
}

/// The earliest of `matches`, widened over each one that overlaps it.
fn earliest_whole(
    matches: impl Iterator<Item = (SecretClass, usize, usize)>,
) -> Option<(SecretClass, usize, usize)> {
    let mut found: Vec<_> = matches.collect();
    // The sort is stable, so a tie stays with the higher-priority class listed
    // earlier.
    found.sort_by_key(|(_, start, _)| *start);
    let mut found = found.into_iter();
    let (class, start, len) = found.next()?;
    let mut end = start + len;
    for (_, next, len) in found {
        if next >= end {
            break;
        }
        end = end.max(next + len);
    }
    Some((class, start, end - start))
}

/// Each detector's own first match in `value`, in class-priority order. A
/// detector whose anchor is absent from `value` is not run: it cannot match.
fn detector_matches(value: &str) -> [Option<(SecretClass, usize, usize)>; 8] {
    let anchors = secret_anchors(value);
    let run = |bit: u16, class: SecretClass, find: fn(&str) -> Option<(usize, usize)>| {
        if anchors & bit == 0 {
            None
        } else {
            find(value).map(|(start, len)| (class, start, len))
        }
    };
    [
        run(
            ANCHOR_SSH,
            SecretClass::SshPrivateKey,
            find_ssh_private_key_span,
        ),
        run(
            ANCHOR_DATABASE_URL,
            SecretClass::DatabaseUrl,
            find_database_url_span,
        ),
        run(
            ANCHOR_CLOUD,
            SecretClass::CloudCredential,
            find_cloud_credential_span,
        ),
        run(
            ANCHOR_WEBHOOK,
            SecretClass::WebhookSecret,
            find_webhook_secret_span,
        ),
        run(
            ANCHOR_SESSION,
            SecretClass::SessionCookie,
            find_session_cookie_span,
        ),
        find_api_token_span_gated(value, anchors)
            .map(|(start, len)| (SecretClass::ApiToken, start, len)),
        run(ANCHOR_EMAIL, SecretClass::Email, find_email_span),
        run(ANCHOR_ENV, SecretClass::EnvSecret, find_env_secret_span),
    ]
}

/// [`detect_secret_span`] without the anchor gate: every detector runs. The
/// reference the gated version is tested against.
#[cfg(test)]
fn detect_secret_span_ungated(value: &str) -> Option<(SecretClass, usize, usize)> {
    earliest_whole(detector_matches_ungated(value).into_iter().flatten())
}

/// [`detector_matches`] without the anchor gate.
#[cfg(test)]
fn detector_matches_ungated(value: &str) -> [Option<(SecretClass, usize, usize)>; 8] {
    [
        find_ssh_private_key_span(value)
            .map(|(start, len)| (SecretClass::SshPrivateKey, start, len)),
        find_database_url_span(value).map(|(start, len)| (SecretClass::DatabaseUrl, start, len)),
        find_cloud_credential_span(value)
            .map(|(start, len)| (SecretClass::CloudCredential, start, len)),
        find_webhook_secret_span(value)
            .map(|(start, len)| (SecretClass::WebhookSecret, start, len)),
        find_session_cookie_span(value)
            .map(|(start, len)| (SecretClass::SessionCookie, start, len)),
        find_api_token_span(value).map(|(start, len)| (SecretClass::ApiToken, start, len)),
        find_email_span(value).map(|(start, len)| (SecretClass::Email, start, len)),
        find_env_secret_span(value).map(|(start, len)| (SecretClass::EnvSecret, start, len)),
    ]
}

/// Redacts all secrets in `value` by replacing them with `placeholder`.
/// Returns the redacted string and a map of counts per secret class detected.
#[must_use]
pub fn redact_code_text(
    mut value: String,
    placeholder: &str,
) -> (String, std::collections::HashMap<SecretClass, usize>) {
    let mut counts = std::collections::HashMap::new();
    // Byte cursor into `value`. Advances only PAST an already-inserted placeholder
    // that was re-detected as a no-op match; a real replacement leaves it in place
    // so overlapping/lower-priority secrets that just became contiguous are caught.
    let mut scan_from = 0;
    while let Some((class, rel_start, len)) = detect_secret_span(&value[scan_from..]) {
        let start = scan_from + rel_start;
        let end = start + len;
        // Forward-progress guard: some span matchers (e.g. `find_env_secret_span`)
        // strip wrapping quotes and re-detect the placeholder they just wrote as
        // the env value on a later iteration — e.g. `KEY="<REDACTED:secret>"`.
        // Replacing that slice with the identical placeholder is a no-op, so
        // re-scanning from the same cursor would spin forever. When the matched
        // slice is already exactly the placeholder, SKIP past it and keep scanning
        // the rest of the text — do NOT `break`, or a second, independent secret
        // after an already-redacted quoted placeholder (e.g.
        // `API_KEY="a" PASSWORD=b`) would never be scanned and would survive into
        // the protected log payload and every other `redact_code_text` caller.
        if &value[start..end] == placeholder {
            scan_from = end;
            continue;
        }
        value.replace_range(start..end, placeholder);
        *counts.entry(class).or_insert(0) += 1;
        // Do NOT advance `scan_from` here: re-detect from the same cursor so an
        // overlapping lower-priority secret that just became contiguous (its span
        // now containing this placeholder) is caught and fully redacted. The next
        // iteration re-detects the placeholder as a no-op and advances the cursor,
        // so the loop still makes forward progress and always terminates.
    }
    (value, counts)
}

/// Masks each detected secret span in free text, keeping the rest.
///
/// Each span becomes a `<REDACTED:class:hash_prefix>` marker (auditable,
/// irreversible). Returns the redacted text and the number of spans redacted.
///
/// The shared helper for text that is stored for the record but may carry an
/// inlined credential: captured verifier output and the command lines the
/// `capture-*` lanes record (`GITHUB_TOKEN=… cargo test`). The cursor always
/// advances past an inserted marker, so the loop terminates; a marker is never
/// re-scanned. Byte-identical across runs.
#[must_use]
pub fn redact_secret_spans(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut count = 0;
    while let Some((class, rel_start, len)) = detect_secret_span(rest) {
        let Some(secret) = rest.get(rel_start..rel_start + len) else {
            break;
        };
        out.push_str(&rest[..rel_start]);
        out.push_str(&redact_span(class, secret));
        rest = &rest[rel_start + len..];
        count += 1;
    }
    out.push_str(rest);
    (out, count)
}

/// The whole lines, as byte ranges, of each secret in `text` that spans more
/// than one line: a private key block, or a quoted value with a line break.
///
/// For a caller that redacts line by line. Such a secret looks like one only as
/// a whole, so each range has to be redacted as one piece. The ranges are in
/// order, do not overlap, and leave out the final line break.
#[must_use]
pub(crate) fn multi_line_secrets(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some((_, at, len)) = detect_secret_span(&text[from..]) {
        let start = from + at;
        from = start + len;
        if text[start..from].contains('\n') {
            let first = text[..start].rfind('\n').map_or(0, |at| at + 1);
            from += text[from..].find('\n').unwrap_or(text.len() - from);
            ranges.push(first..from);
        }
    }
    ranges
}

/// Redacts secrets in every source-bearing text field of a code-graph node.
///
/// Scrubs the `summary` plus the issue #124 `signature`/`doc` capture fields in
/// place — each embeds raw source and can therefore carry an inlined secret.
/// Returns the accumulated per-class literal counts across all fields (empty when
/// the node was clean).
#[must_use]
pub fn redact_node_text_fields(
    summary: &mut String,
    signature: &mut Option<String>,
    doc: &mut Option<String>,
    placeholder: &str,
) -> std::collections::HashMap<SecretClass, usize> {
    let mut counts: std::collections::HashMap<SecretClass, usize> =
        std::collections::HashMap::new();

    let (clean, summary_counts) = redact_code_text(std::mem::take(summary), placeholder);
    *summary = clean;
    for (class, count) in summary_counts {
        *counts.entry(class).or_insert(0) += count;
    }

    for text in [signature, doc].into_iter().flatten() {
        let (clean, field_counts) = redact_code_text(std::mem::take(text), placeholder);
        *text = clean;
        for (class, count) in field_counts {
            *counts.entry(class).or_insert(0) += count;
        }
    }

    counts
}

/// Redaction outcome for one text value: `None` when the text is clean,
/// otherwise the redacted text and its per-class literal counts.
type RedactedText = Option<(String, std::collections::HashMap<SecretClass, usize>)>;

/// Two-generation memo of [`redact_code_text`] results for repeated texts.
///
/// [`redact_code_text`] is a pure function of its input, so a text seen
/// before can reuse the earlier answer instead of re-running every detector.
/// A history replay re-emits every unchanged file's nodes on every commit, so
/// almost every text it redacts is one it redacted for the previous commit.
///
/// Keys are the full raw texts (never a hash: a collision would skip
/// redaction of a secret). Memory stays bounded to about two batches of
/// text: [`redact_code_graph_memoized`] drops, after each batch, every entry
/// that batch did not use, so a text survives only while consecutive batches
/// keep it.
#[derive(Debug, Default)]
pub struct RedactionMemo {
    current: std::collections::HashMap<String, RedactedText>,
    previous: std::collections::HashMap<String, RedactedText>,
}

impl RedactionMemo {
    /// Ends a batch: entries the batch used stay, every other entry is dropped.
    fn advance(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    /// Redacts `text` in place with the code placeholder, returning its
    /// per-class counts (empty when clean). Byte-identical to
    /// [`redact_code_text`].
    fn redact(&mut self, text: &mut String) -> std::collections::HashMap<SecretClass, usize> {
        if let Some(outcome) = self.current.get(text.as_str()) {
            return apply_redacted_text(text, outcome.as_ref());
        }
        let (key, outcome) = self
            .previous
            .remove_entry(text.as_str())
            .unwrap_or_else(|| {
                let (clean, counts) = redact_code_text(text.clone(), REDACTION_MARKER);
                let outcome = (!counts.is_empty()).then_some((clean, counts));
                (text.clone(), outcome)
            });
        let counts = apply_redacted_text(text, outcome.as_ref());
        self.current.insert(key, outcome);
        counts
    }
}

/// Writes a memoized redaction outcome over `text` and returns its counts.
fn apply_redacted_text(
    text: &mut String,
    outcome: Option<&(String, std::collections::HashMap<SecretClass, usize>)>,
) -> std::collections::HashMap<SecretClass, usize> {
    match outcome {
        None => std::collections::HashMap::new(),
        Some((clean, counts)) => {
            text.clone_from(clean);
            counts.clone()
        }
    }
}

/// Post-processes and redacts all code-graph records in place, appending a
/// `Diagnostic` node recording the redaction evidence count/classes.
pub fn redact_code_graph(records: &mut Vec<GraphRecord>, raw_literals: bool, repository_id: &str) {
    redact_code_graph_inner(records, raw_literals, repository_id, None);
}

/// [`redact_code_graph`] over one batch that answers repeated texts from `memo`.
///
/// Produces exactly the records [`redact_code_graph`] would; the memo only
/// skips re-running the detectors on a text it has already redacted. Each call
/// is one batch: it ends with [`RedactionMemo::advance`], so texts the next
/// batch does not repeat are dropped and the memo's memory stays bounded.
pub fn redact_code_graph_memoized(
    records: &mut Vec<GraphRecord>,
    raw_literals: bool,
    repository_id: &str,
    memo: &mut RedactionMemo,
) {
    redact_code_graph_inner(records, raw_literals, repository_id, Some(&mut *memo));
    memo.advance();
}

/// The redaction evidence of one temporal group: secrets masked per detector
/// class, and how many nodes had any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactionTally {
    /// Masked literals per detector class.
    pub counts: std::collections::HashMap<SecretClass, usize>,
    /// Nodes with at least one masked literal.
    pub masked_nodes: usize,
}

impl RedactionTally {
    /// Adds `other`'s evidence to this tally.
    pub fn add(&mut self, other: &Self) {
        for (class, count) in &other.counts {
            *self.counts.entry(*class).or_insert(0) += count;
        }
        self.masked_nodes += other.masked_nodes;
    }
}

/// Redacts the code-graph node texts of `records` in place, exactly as
/// [`redact_code_graph`] does, and returns the evidence.
///
/// No diagnostic is appended: the caller folds tallies from several record sets of one
/// temporal group into one [`redaction_evidence_diagnostic`].
pub fn redact_code_graph_nodes(records: &mut [GraphRecord]) -> RedactionTally {
    let mut tally = RedactionTally::default();
    for record in records.iter_mut() {
        if let GraphRecord::Node {
            kind,
            summary,
            signature,
            doc,
            ..
        } = record
            && is_code_graph_kind(*kind)
        {
            let counts = redact_node_text_fields(summary, signature, doc, REDACTION_MARKER);
            if !counts.is_empty() {
                tally.masked_nodes += 1;
                for (class, count) in counts {
                    *tally.counts.entry(class).or_insert(0) += count;
                }
            }
        }
    }
    tally
}

/// The `redaction_evidence` diagnostic for one temporal group's tally, as
/// [`redact_code_graph`] appends it.
///
/// `fallback_valid_time` (time, source)
/// stamps a group with no temporal metadata; `producer` is the batch's.
#[must_use]
pub fn redaction_evidence_diagnostic(
    repository_id: &str,
    temporal: Option<crate::ir::TemporalMetadata>,
    tally: &RedactionTally,
    fallback_valid_time: (&Option<String>, &Option<String>),
    producer: Option<&crate::ir::Producer>,
) -> GraphRecord {
    let total_literals: usize = tally.counts.values().sum();
    let total_nodes = tally.masked_nodes;

    let mut class_details = tally
        .counts
        .iter()
        .map(|(class, count)| format!("{}: {}", class.as_str(), count))
        .collect::<Vec<_>>();
    class_details.sort();
    let class_details_str = class_details.join(", ");

    let summary = format!(
        "Redacted {total_literals} literals across {total_nodes} nodes. Detector classes: {class_details_str}"
    );

    let commit_sha = temporal.as_ref().map(|t| t.git_commit.as_str());
    let diag_id = commit_sha.map_or_else(
        || crate::stable_id(&["node", "diagnostic", "redaction_evidence", repository_id]),
        |sha| {
            crate::stable_id(&[
                "node",
                "diagnostic",
                "redaction_evidence",
                repository_id,
                sha,
            ])
        },
    );

    let mut diag = GraphRecord::node(
        diag_id,
        NodeKind::Diagnostic,
        None,
        None,
        Some("redaction_evidence".to_owned()),
        summary,
    );

    if let GraphRecord::Node {
        redaction_policy_version,
        ..
    } = &mut diag
    {
        *redaction_policy_version = Some(crate::redaction::REDACTION_POLICY_VERSION.to_owned());
    }

    if let Some(t) = temporal {
        diag = diag.with_temporal(t);
    } else if let GraphRecord::Node {
        valid_time,
        valid_time_source,
        ..
    } = &mut diag
    {
        valid_time.clone_from(fallback_valid_time.0);
        valid_time_source.clone_from(fallback_valid_time.1);
    }

    if let Some(prod) = producer {
        diag = diag.with_producer(prod.clone());
    }
    diag
}

#[allow(clippy::too_many_lines)]
fn redact_code_graph_inner(
    records: &mut Vec<GraphRecord>,
    raw_literals: bool,
    repository_id: &str,
    mut memo: Option<&mut RedactionMemo>,
) {
    use crate::ir::TemporalMetadata;
    use std::collections::{BTreeMap, HashMap};

    if raw_literals {
        return;
    }

    let existing_producer = records.iter().find_map(|r| match r {
        GraphRecord::Node { producer, .. }
        | GraphRecord::Edge { producer, .. }
        | GraphRecord::Tombstone { producer, .. } => producer.clone(),
    });

    let mut existing_valid_time = None;
    let mut existing_valid_time_source = None;
    for r in &*records {
        if let GraphRecord::Node {
            valid_time: Some(vt),
            valid_time_source,
            ..
        } = r
        {
            existing_valid_time = Some(vt.clone());
            existing_valid_time_source.clone_from(valid_time_source);
            break;
        }
    }

    // Ordered maps keyed on the temporal group so the per-commit diagnostics are
    // built in a deterministic order regardless of record traversal, preserving
    // the byte-identical scan contract across process runs (Codex C3). The final
    // `diags.sort_by(id)` still normalizes emission order, but the ordered map
    // also removes the residual same-id tie ambiguity a `HashMap` could expose.
    let mut group_counts: BTreeMap<Option<TemporalMetadata>, HashMap<SecretClass, usize>> =
        BTreeMap::new();
    let mut group_masked_nodes: BTreeMap<Option<TemporalMetadata>, usize> = BTreeMap::new();

    for record in records.iter_mut() {
        if let GraphRecord::Node {
            kind,
            temporal,
            summary,
            signature,
            doc,
            ..
        } = record
            && is_code_graph_kind(*kind)
        {
            let counts = match memo.as_deref_mut() {
                Some(memo) => {
                    let mut counts = memo.redact(summary);
                    for text in [signature, doc].into_iter().flatten() {
                        for (class, count) in memo.redact(text) {
                            *counts.entry(class).or_insert(0) += count;
                        }
                    }
                    counts
                }
                None => redact_node_text_fields(summary, signature, doc, REDACTION_MARKER),
            };
            if !counts.is_empty() {
                let t_key = temporal.as_deref().cloned();
                *group_masked_nodes.entry(t_key.clone()).or_insert(0) += 1;
                let sub_map = group_counts.entry(t_key).or_default();
                for (class, count) in counts {
                    *sub_map.entry(class).or_insert(0) += count;
                }
            }
        }
    }

    let mut diags = Vec::new();
    for (temporal, counts) in group_counts {
        if counts.is_empty() {
            continue;
        }
        let tally = RedactionTally {
            masked_nodes: group_masked_nodes.get(&temporal).copied().unwrap_or(0),
            counts,
        };
        diags.push(redaction_evidence_diagnostic(
            repository_id,
            temporal,
            &tally,
            (&existing_valid_time, &existing_valid_time_source),
            existing_producer.as_deref(),
        ));
    }

    diags.sort_by(|a, b| a.id().cmp(b.id()));
    records.extend(diags);
}

#[cfg(test)]
mod redact_code_text_termination_tests {
    use super::{
        SecretClass, detect_secret, detect_secret_span, find_api_token_span,
        find_http_credential_span, redact_code_text,
    };
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    const SECRET: &str = "hunterSECRETtokenValueLong";

    /// Runs `redact_code_text` on a background thread with a hard deadline so a
    /// termination regression FAILS the test instead of hanging the suite. Before
    /// the forward-progress guard, a quoted env secret spun forever here: the env
    /// span matcher strips the wrapping quotes, re-detects the `<REDACTED:secret>`
    /// placeholder it just wrote as the value, and re-replaces it with the
    /// identical placeholder, so `value` never changes.
    fn redact_with_deadline(
        input: &str,
    ) -> (String, std::collections::HashMap<SecretClass, usize>) {
        let owned = input.to_owned();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let out = redact_code_text(owned, "<REDACTED:secret>");
            let _ = tx.send(out);
        });
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("redact_code_text must terminate (no infinite loop) on a quoted env secret");
        handle.join().expect("worker thread joins");
        got
    }

    #[test]
    fn terminates_and_redacts_double_quoted_env_secret() {
        let input = format!("API_KEY=\"{SECRET}\" trailing");
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains(SECRET),
            "double-quoted env secret must be fully redacted: {redacted}"
        );
        assert!(
            redacted.contains("<REDACTED:"),
            "a redaction marker must be present: {redacted}"
        );
    }

    #[test]
    fn terminates_and_redacts_single_quoted_env_secret() {
        let input = format!("API_KEY='{SECRET}' trailing");
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains(SECRET),
            "single-quoted env secret must be fully redacted: {redacted}"
        );
        assert!(
            redacted.contains("<REDACTED:"),
            "a redaction marker must be present: {redacted}"
        );
    }

    #[test]
    fn continues_redacting_after_quoted_placeholder() {
        // Two INDEPENDENT env secrets, the first quoted. After the first is
        // redacted the loop re-detects the `<REDACTED:secret>` placeholder it just
        // wrote as the (quote-stripped) env value. The old forward-progress guard
        // `break`-ed out of the whole loop there, so the SECOND, unquoted secret
        // after it was never scanned and survived into the protected log payload
        // (Codex round-8 P1). The cursor fix must skip PAST the placeholder and
        // keep scanning, redacting the second secret too.
        let input = "API_KEY=\"firstSecretValue\" PASSWORD=secondSecretValue".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("firstSecretValue"),
            "the first (quoted) env secret must be redacted: {redacted}"
        );
        assert!(
            !redacted.contains("secondSecretValue"),
            "the second env secret after the quoted placeholder must ALSO be redacted: {redacted}"
        );
        assert!(
            redacted.contains("<REDACTED:"),
            "a redaction marker must be present: {redacted}"
        );
    }

    #[test]
    fn terminates_and_fully_redacts_overlapping_env_value_with_suffix() {
        // Unquoted env value whose bytes CONTAIN a higher-priority API token plus a
        // trailing suffix. The re-scan-from-0 loop must collapse the whole value
        // (prefix + token + suffix) and still terminate.
        let input = "PASSWORD=abcdefgh-sk-abcdefghijklmnopqrst!tail rest".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("!tail"),
            "the trailing suffix of the overlapping env value must not survive: {redacted}"
        );
        assert!(
            redacted.contains("<REDACTED:"),
            "a redaction marker must be present: {redacted}"
        );
        assert!(
            redacted.contains("rest"),
            "text after the env value token is preserved: {redacted}"
        );
    }

    #[test]
    fn terminates_and_fully_redacts_env_value_starting_with_token() {
        // Round-9 Codex P1: the env value BEGINS with a higher-priority API token
        // (no prefix before it) and carries a secret suffix after it. Pass 1 redacts
        // only the leading token, leaving `PASSWORD=<REDACTED:secret>!TAILLEAKMARKER`.
        // A prefix-only "already redacted" guard then skips the assignment because
        // the value STARTS WITH `<REDACTED:`, and the tail leaks into the protected
        // blob. The exact-placeholder guard must re-detect the whole value and
        // collapse prefix + token + tail into one placeholder — and terminate.
        let input = "PASSWORD=sk-abcdefghijklmnopqrst!TAILLEAKMARKER".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("TAILLEAKMARKER"),
            "the secret tail after the leading token must not survive: {redacted}"
        );
        assert!(
            !redacted.contains('!'),
            "no byte of the env value may survive: {redacted}"
        );
        assert_eq!(
            redacted, "PASSWORD=<REDACTED:secret>",
            "the whole env value collapses to exactly one placeholder: {redacted}"
        );
    }

    #[test]
    fn terminates_and_fully_redacts_quoted_env_value_starting_with_token() {
        // Case 4: the quoted env value begins with the token and hides a tail after
        // it. Quotes are preserved; every secret byte inside them is redacted.
        let input = "PASSWORD=\"sk-abcdefghijklmnopqrst!TAILLEAKMARKER\"".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("TAILLEAKMARKER"),
            "the secret tail inside the quotes must not survive: {redacted}"
        );
        assert_eq!(
            redacted, "PASSWORD=\"<REDACTED:secret>\"",
            "the quoted env value collapses to exactly one placeholder: {redacted}"
        );
    }

    #[test]
    fn does_not_re_redact_exact_placeholder_env_value() {
        // Case 3: an env value that is ALREADY exactly one placeholder must be left
        // untouched and MUST terminate — the exact-placeholder skip, not a prefix
        // heuristic, is what prevents an infinite re-redaction loop here.
        let input = "PASSWORD=<REDACTED:secret>".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert_eq!(
            redacted, input,
            "a value that is exactly a placeholder is not re-redacted: {redacted}"
        );
    }

    #[test]
    fn terminates_and_redacts_double_quoted_env_secret_with_spaces() {
        // Round-10 Codex P1: a quoted passphrase whose value contains INTERNAL
        // whitespace. The delimiter-only value boundary truncated the span at the
        // first space, redacting only `correct`; the next pass then read the
        // `"<REDACTED:secret>` head as an already-redacted exact placeholder and left
        // `horse PASSPHRASELEAK staple` in the protected-capture blob. The quote-aware
        // boundary must run the value span to the matching CLOSING quote so the whole
        // passphrase — spaces included — collapses to exactly one placeholder.
        let input = "PASSWORD=\"correct horse PASSPHRASELEAK staple\"".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("PASSPHRASELEAK"),
            "the multi-word passphrase must not survive past the first space: {redacted}"
        );
        assert!(
            !redacted.contains("horse") && !redacted.contains("staple"),
            "no whitespace-separated word of the quoted value may survive: {redacted}"
        );
        assert_eq!(
            redacted, "PASSWORD=\"<REDACTED:secret>\"",
            "the whole quoted passphrase collapses to exactly one placeholder: {redacted}"
        );
    }

    #[test]
    fn terminates_and_redacts_single_quoted_env_secret_with_spaces() {
        // Same round-10 leak, single-quoted. Internal whitespace is part of the value;
        // the matching single quote closes it.
        let input = "PASSWORD='correct horse PASSPHRASELEAK staple'".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("PASSPHRASELEAK"),
            "the single-quoted passphrase must be fully redacted: {redacted}"
        );
        assert!(
            !redacted.contains("horse") && !redacted.contains("staple"),
            "no whitespace-separated word of the single-quoted value may survive: {redacted}"
        );
        assert_eq!(
            redacted, "PASSWORD='<REDACTED:secret>'",
            "the whole single-quoted passphrase collapses to exactly one placeholder: {redacted}"
        );
    }

    #[test]
    fn terminates_and_redacts_quoted_env_secret_with_token_and_trailing_words() {
        // Round-10, trace 3: a quoted value that BEGINS with a higher-priority API
        // token, then whitespace, then a secret tail. Pass 1 redacts the token; the
        // quote-aware env boundary must then collapse the whole quoted run — token
        // placeholder AND the trailing words — to one placeholder.
        let input = "PASSWORD=\"sk-abcdefghijklmnopqrst PASSPHRASELEAK words\"".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("PASSPHRASELEAK"),
            "the trailing words after the in-value token must not survive: {redacted}"
        );
        assert!(
            !redacted.contains("words"),
            "no trailing word inside the quotes may survive: {redacted}"
        );
        assert_eq!(
            redacted, "PASSWORD=\"<REDACTED:secret>\"",
            "the whole quoted value collapses to exactly one placeholder: {redacted}"
        );
    }

    /// Each spelling of a value: the span is the value, and both detectors
    /// see it.
    #[test]
    fn env_value_span_covers_the_whole_value() {
        let cases: &[(&str, &str)] = &[
            ("TOKEN=abcdefgh next", "abcdefgh"),
            ("TOKEN=\"my dog\" next", "my dog"),
            ("TOKEN='my dog; or\ncat' next", "my dog; or\ncat"),
            ("TOKEN=$'my dog\\'s bed' next", "my dog\\'s bed"),
            (r#"{"a":"TOKEN=\"my dog\" next"}"#, "my dog"),
            (
                r#"TOKEN=\"my \\\"dog\\\" sat\" next"#,
                r#"my \\\"dog\\\" sat"#,
            ),
            (r#"TOKEN=\\\"my dog\\\" next"#, "my dog"),
            (r#"TOKEN="my \"dog\" sat" next"#, r#"my \"dog\" sat"#),
            (r#"TOKEN="my dog\\" next "x""#, r"my dog\\"),
            (r#"TOKEN="C:\my dir\" next"#, r"C:\my dir\"),
            (r"TOKEN='C:\my dir\' next", r"C:\my dir\"),
            (r"TOKEN=my\ dog\ sat next", r"my\ dog\ sat"),
            (r"TOKEN=abcdefgh\\ next", r"abcdefgh\\"),
            (r"TOKEN=abcdefgh\\\ sat next", r"abcdefgh\\\ sat"),
            ("docker -e 'TOKEN=\"my dog\"' next", "my dog"),
            // One shell word: the tail after the quote is part of the value.
            ("TOKEN=\"my dog\"!sat next", "\"my dog\"!sat"),
            ("TOKEN=''abcdefgh next", "''abcdefgh"),
            // A quote with no partner takes no more than its own word.
            ("TOKEN=\"abcdefgh next", "abcdefgh"),
        ];
        for (input, secret) in cases {
            let (start, len) = super::find_env_secret_span(input)
                .unwrap_or_else(|| panic!("{input:?} should be detected"));
            assert_eq!(&input[start..start + len], *secret, "{input:?}");
            assert_eq!(
                detect_secret(input).map(|(class, _)| class),
                Some(SecretClass::EnvSecret),
                "{input:?}"
            );
        }
    }

    /// Short values, empty values and masked values are no secrets, quoted or
    /// not, and neither is a query string built in code.
    #[test]
    fn harmless_assignments_stay() {
        for input in [
            "TOKEN=\"a b\" next words",
            "TOKEN='' next words",
            "TOKEN= \"my dog sat\"",
            "TOKEN=\"<REDACTED:secret>\"",
            "TOKEN='<REDACTED:env_secret:0123456789ab>' next",
            r#"{"a":"TOKEN=\"<REDACTED:secret>\""}"#,
            "THEME=\"my dog sat\"",
            r#"url + "?sid=" + encode(identifier)"#,
            r#"url+"?sid="+encode(identifier)+"&x""#,
        ] {
            assert_eq!(detect_secret_span(input), None, "{input:?}");
        }
    }

    #[test]
    fn a_quoted_session_cookie_is_masked() {
        for input in [
            "Cookie: session=\"abcdefgh12\"; theme=dark",
            "Cookie: sid='abcdefgh12'; theme=dark",
            r#"{"cookie":"sessionid=\"abcdefgh12\"; theme=dark"}"#,
        ] {
            let (masked, _) = redact_code_text(input.to_owned(), "<REDACTED:secret>");
            assert!(!masked.contains("abcdefgh12"), "{masked}");
            assert!(masked.contains("theme=dark"), "{masked}");
        }
    }

    #[test]
    fn http_credential_span_covers_only_the_value() {
        let cases: &[(&str, &str)] = &[
            ("x-api-key: abcdefgh12345", "abcdefgh12345"),
            ("X-API-KEY:abcdefgh12345 tail", "abcdefgh12345"),
            ("{\"X-Api-Key\": \"abcdefgh12345\"}", "abcdefgh12345"),
            ("{'private-token': 'abcdefgh12345'}", "abcdefgh12345"),
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            ("proxy-authorization: token abcdefgh1", "abcdefgh1"),
            ("GET /v1?api_key=abcdefgh12345&page=2", "abcdefgh12345"),
            ("cb?state=1&Access_Token=abc%2Fdefgh#frag", "abc%2Fdefgh"),
            // Punctuation is part of the value; the floor is on the whole value.
            ("/login?password=Wd!rest123&user=bob", "Wd!rest123"),
            ("/v1?client_secret=abcdefgh*tail#frag", "abcdefgh*tail"),
            ("x-api-key: Wd$rest123 tail", "Wd$rest123"),
            ("{\"X-Api-Key\": \"Wd^r@st:1,2\"}", "Wd^r@st:1,2"),
            ("curl -H 'x-api-key: Wd@rest123'", "Wd@rest123"),
            ("Authorization: Basic Wd!rest123)", "Wd!rest123)"),
        ];
        for (input, secret) in cases {
            let (start, len) = find_http_credential_span(input)
                .unwrap_or_else(|| panic!("{input:?} should be detected"));
            assert_eq!(&input[start..start + len], *secret, "{input:?}");
            assert_eq!(
                detect_secret_span(input).map(|(class, _, _)| class),
                Some(SecretClass::ApiToken),
                "{input:?}"
            );
            assert!(detect_secret(input).is_some(), "{input:?}");
        }
    }

    /// Totality over the documented forms: every name, both cases, every
    /// separator spelling, every scheme and every credential alphabet byte is
    /// masked, and nothing of the value survives `redact_code_text`.
    #[test]
    fn every_documented_http_credential_form_is_masked() {
        const VALUE: &str = "Ab0-_.~+/=%Zz9";
        let mut forms = Vec::new();
        for name in super::CREDENTIAL_HEADERS {
            for sep in [": ", ":", " : ", "\": \"", "': '", ":\t"] {
                forms.push(format!("{name}{sep}{VALUE}"));
                forms.push(format!("{}{sep}{VALUE}", name.to_ascii_uppercase()));
            }
        }
        for name in super::AUTHORIZATION_HEADERS {
            for scheme in super::AUTHORIZATION_SCHEMES {
                forms.push(format!("{name}: {scheme} {VALUE}"));
                forms.push(format!(
                    "{}: {} {VALUE}",
                    name.to_ascii_uppercase(),
                    scheme.to_ascii_uppercase()
                ));
            }
        }
        for key in super::CREDENTIAL_QUERY_KEYS {
            for lead in ['?', '&'] {
                forms.push(format!("https://h/p{lead}{key}={VALUE}&x=1"));
            }
        }
        for form in forms {
            let wrapped = format!("before \"{form}\" after");
            let (out, counts) = redact_code_text(wrapped.clone(), "<REDACTED:secret>");
            assert!(!out.contains("Zz9"), "{wrapped:?} -> {out:?}");
            assert_eq!(counts.get(&SecretClass::ApiToken), Some(&1), "{wrapped:?}");
        }
    }

    /// Codex review on #620: an earlier match must keep its own full extent even
    /// when a later pattern of the same detector overlaps it (a JWT-shaped run
    /// inside a `sid=` cookie), or the context that identifies the tail is lost.
    #[test]
    fn overlapping_patterns_keep_the_earlier_match_whole() {
        let input = "sid=abcdefgheyJhbGciOiJIUzI1NiJ9abcdefgh!TAILSECRET";
        assert_eq!(
            detect_secret_span(input),
            Some((SecretClass::SessionCookie, 0, input.len()))
        );
        let (out, _) = redact_code_text(input.to_owned(), "<REDACTED:secret>");
        assert_eq!(out, "<REDACTED:secret>");
        let header_then_prefix = "x-api-key: abcdefghghp_abcdefghijklmnopqrstuvwxyz TAIL";
        let (start, len) = find_api_token_span(header_then_prefix).expect("detected");
        assert_eq!(
            &header_then_prefix[start..start + len],
            "abcdefghghp_abcdefghijklmnopqrstuvwxyz"
        );
    }

    /// Whatever stands before the block on its line, no line of a private key
    /// survives a redactor that works by spans.
    #[test]
    fn no_line_of_a_private_key_survives_whatever_stands_before_it() {
        for (begin, end) in super::PRIVATE_KEY_BLOCKS {
            for before in [
                "",
                "+",
                "key: ",
                "TLS_PRIVATE_KEY=",
                "TLS_PRIVATE_KEY=\"",
                "TLS_PRIVATE_KEY=\\\"",
                "TLS_PRIVATE_KEY=$'",
                "TLS_PRIVATE_KEY=bob@example.com,",
                "x-api-key: a",
                "?token=a",
                "bob@example.com ",
                "PASSWORD=hunter2hunter2 ",
            ] {
                for eol in ["\n", "\r\n", "\\n"] {
                    for last in [*end, "SENTINEL"] {
                        let text = format!("head\n{before}{begin}{eol}SENTINEL{eol}{last}");
                        let (code, _) = redact_code_text(text.clone(), "<REDACTED:secret>");
                        let (spans, _) = super::redact_secret_spans(&text);
                        for out in [code, spans] {
                            assert!(!out.contains("SENTINEL"), "{text:?} left {out:?}");
                            assert!(out.starts_with("head\n"), "{text:?} left {out:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn http_credential_span_ignores_non_credentials() {
        for input in [
            "missing header x-api-key",
            "x-api-key: short",
            "x-api-keys: abcdefgh12345",
            "my_x-api-key: abcdefgh12345",
            "Authorization: Negotiate abcdefgh12345",
            "authorization: req.headers.auth",
            "authorization: await getToken()",
            "apiKey: process.env.API_KEY",
            "connect(user, password=hunter2hunter2)",
            "/v1?page=2&sort=name",
            "/v1?api_key=&page=2",
            "/v1?grant_type=refresh_token",
            "x-api-key: <REDACTED:api_token:0123456789abcdef>",
            "Authorization: Basic «redacted:secret»",
            "x-api-key: Wd!rest",
            "/login?password=Wd!rest&user=bob",
            "Authorization: `Bearer ${token}`",
            "headers: {'x-api-key': apiKey}",
        ] {
            assert_eq!(find_http_credential_span(input), None, "{input:?}");
        }
    }

    #[test]
    fn redact_code_text_masks_every_http_credential_once() {
        let input = "curl -H \"x-api-key: abcdefgh12345\" \"https://h/v1?api_key=zyxwvuts98765&token=qwertyuiop\"";
        let (out, counts) = redact_code_text(input.to_owned(), "<REDACTED:secret>");
        assert_eq!(
            out,
            "curl -H \"x-api-key: <REDACTED:secret>\" \"https://h/v1?api_key=<REDACTED:secret>&token=<REDACTED:secret>\""
        );
        assert_eq!(counts.get(&SecretClass::ApiToken), Some(&3));
    }

    #[test]
    fn unquoted_env_value_space_still_delimits() {
        // Regression guard for the quote-aware fix: an UNQUOTED env value must keep the
        // existing behavior exactly — a space genuinely ends the value, so a following
        // word is NOT part of the secret and must be preserved verbatim.
        let input = "PASSWORD=secretvaluelong nextword".to_owned();
        let (redacted, _counts) = redact_with_deadline(&input);
        assert!(
            !redacted.contains("secretvaluelong"),
            "the unquoted secret value must be redacted: {redacted}"
        );
        assert_eq!(
            redacted, "PASSWORD=<REDACTED:secret> nextword",
            "the word after an unquoted env value is preserved (space delimits): {redacted}"
        );
    }
}

#[cfg(test)]
mod redact_secret_spans_tests {
    use super::{detect_secret_span, redact_secret_spans};

    #[test]
    fn clean_text_is_returned_unchanged() {
        let (out, count) = redact_secret_spans("cargo test -p mini_crate -- --format json");
        assert_eq!(out, "cargo test -p mini_crate -- --format json");
        assert_eq!(count, 0);
    }

    #[test]
    fn every_credential_is_masked_and_the_rest_survives() {
        let input = "GITHUB_TOKEN=ghp_WardenSentinel0123456789abcdefghijklm \
                     DATABASE_URL=postgres://ci:WardenDbSentinelPw99@db/x cargo test";
        let (out, count) = redact_secret_spans(input);
        assert!(!out.contains("ghp_WardenSentinel"), "{out}");
        assert!(!out.contains("WardenDbSentinelPw99"), "{out}");
        assert!(out.ends_with(" cargo test"), "{out}");
        assert_eq!(count, 2, "{out}");
        assert_eq!(detect_secret_span(&out).map(|(c, ..)| c), None, "{out}");
        // Deterministic: the same input yields the same bytes.
        assert_eq!(redact_secret_spans(input).0, out);
    }
}

#[cfg(test)]
mod secret_anchor_gate_tests {
    use super::{
        ANCHOR_API_BEARER, ANCHOR_API_HTTP, ANCHOR_API_PREFIX, ANCHOR_API_USER_INFO, ANCHOR_CLOUD,
        ANCHOR_DATABASE_URL, ANCHOR_EMAIL, ANCHOR_ENV, ANCHOR_SESSION, ANCHOR_SSH, ANCHOR_WEBHOOK,
        CREDENTIAL_QUERY_KEYS, detect_secret, detect_secret_span, detect_secret_span_ungated,
        detect_secret_ungated, find_url_user_info_span, is_username_byte, redact_code_text,
        redact_secret_spans, redact_value, secret_anchors,
    };

    /// Fragments that build texts near every detector's edge: each anchor,
    /// near misses (wrong case, truncated, split), values long and short
    /// enough to cross each detector's length threshold, non-ASCII bytes and
    /// plain source code.
    const FRAGMENTS: &[&str] = &[
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN",
        "----BEGIN ",
        "POSTGRES://",
        "postgres://",
        "mongodb+srv://",
        "user:pw@host",
        ":/",
        "://",
        "AKIA",
        "ASIA",
        "AKIAIOSFODNN7EXAMPLE",
        "AKI",
        "whsec_",
        "whsec_abcdefghijklmnopqrstuvwxyz",
        "eyJ",
        "eyJhbGciOiJIUzI1NiJ9.payload",
        "sessionid=",
        "session=",
        "sid=",
        "connect.sid=",
        "abcdef0123456789",
        "sk-",
        "sk_",
        "rk_",
        "ghp_",
        "ghs_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "s",
        "k",
        "_",
        "Bearer ",
        "BEARER ",
        "bearer",
        "BeArEr ",
        "X-Api-Key: ",
        "\"X-Goog-Api-Key\": \"",
        "x-auth-token:",
        "Private-Token: ",
        "Authorization: Basic ",
        "proxy-authorization: Token ",
        "AUTHORIZATION:",
        "?api_key=",
        "&Access_Token=",
        "?password=",
        "&token",
        "api-key",
        "-token",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
        "@",
        "a.b@example.com",
        "user@",
        "=",
        "API_KEY=",
        "PASSWORD=\"correct horse battery staple\"",
        "TOKEN='",
        "<REDACTED:secret>",
        "«redacted:secret»",
        "é",
        "🔑",
        " ",
        "\n",
        ";",
        "fn main() { let x = y(); }",
        "self.session.get()",
        // Near misses of the tightened anchors: a URL scheme that is not a
        // database, a decorator, a spaced assignment, a lowercase key, split
        // and mixed-case header names, and a scheme name glued to a word.
        "https://",
        "https://u:pw@h/",
        "https:\\/\\/u:pw@h",
        ":pw",
        "\\/",
        "MySQL",
        "MongoDB+SRV",
        "redis",
        "@property\n",
        "x = 1",
        "x=1",
        "Z=",
        "/",
        "Session",
        "SESSIONID=",
        "sessionid",
        "AuThOrIzAtIoN",
        "authori",
        "zation",
        "z",
        "Api-",
        "Key",
        "-Token",
        "whsec",
        "github_",
        "pat_",
        "ghp",
        "?",
        "&",
        "Token=",
        "task_",
        "disk_",
        "Ghp_",
        "_pat_",
        "sec_",
    ];

    /// A deterministic xorshift generator, so the test needs no new crate.
    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// The anchor gate never changes an answer: over 20,000 generated texts
    /// (plus every fragment alone and every ordered pair of fragments) both
    /// gated detectors return exactly what running every detector returns.
    #[test]
    fn gated_detection_matches_ungated_detection() {
        let mut texts: Vec<String> = FRAGMENTS.iter().map(|f| (*f).to_owned()).collect();
        for a in FRAGMENTS {
            for b in FRAGMENTS {
                texts.push(format!("{a}{b}"));
            }
        }
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..20_000 {
            let len = usize::try_from(next(&mut state) % 8).unwrap_or(0) + 1;
            let mut text = String::new();
            for _ in 0..len {
                let pick = usize::try_from(next(&mut state)).unwrap_or(0) % FRAGMENTS.len();
                text.push_str(FRAGMENTS[pick]);
            }
            texts.push(text);
        }
        let mut detected = 0_usize;
        for text in &texts {
            let gated = detect_secret_span(text);
            assert_eq!(gated, detect_secret_span_ungated(text), "{text:?}");
            assert_eq!(detect_secret(text), detect_secret_ungated(text), "{text:?}");
            detected += usize::from(gated.is_some());
        }
        // The corpus exercises both outcomes heavily, not only the gate.
        assert!(
            detected > 1_000 && detected < texts.len() - 1_000,
            "{detected}"
        );
    }

    /// The write gate never calls a text clean in which a span is a secret,
    /// and an environment value is a secret to both detectors or to neither,
    /// except a half-masked one behind a quote with no partner.
    /// [`redact_secret_spans`] leaves no environment value behind.
    #[test]
    fn both_detectors_agree_on_generated_texts() {
        const PARTS: &[&str] = &[
            "DB_PASSWORD=",
            "API_KEY=",
            "session=",
            "sid=",
            "KEY=",
            "=",
            "\"",
            "'",
            "\\\"",
            "\\'",
            "\\\\\\\"",
            "\\",
            "$'",
            "$\"",
            " ",
            ";",
            "\n",
            ",",
            "}",
            "my dog",
            "abcdefgh",
            "x",
            "é",
            "ghp_abcdefghijklmnopqrstuvwxyz0123",
            "postgres://u:hunter22@db/x",
            "a.b@example.com",
            "<REDACTED:env_secret:0123456789ab>",
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..50_000 {
            let len = next(&mut state) % 9 + 1;
            let text: String = (0..len)
                .map(|_| {
                    let pick = usize::try_from(next(&mut state)).unwrap_or(0) % PARTS.len();
                    PARTS[pick]
                })
                .collect();
            if detect_secret_span(&text).is_some() {
                assert!(detect_secret(&text).is_some(), "{text:?}");
            }
            let half_masked = text.contains("=\"<REDACTED") || text.contains("='<REDACTED");
            assert!(
                super::find_env_secret(&text).is_some()
                    == super::find_env_secret_span(&text).is_some()
                    || half_masked,
                "{text:?}"
            );
            let (masked, _) = super::redact_secret_spans(&text);
            assert_eq!(
                super::find_env_secret_span(&masked),
                None,
                "{text:?} -> {masked:?}"
            );
        }
    }

    /// Each detector still fires when its anchor is the only one present, so
    /// no anchor bit is wired to the wrong detector.
    #[test]
    fn each_detector_fires_through_its_own_anchor() {
        for text in [
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----",
            "MySQL://admin:hunter2@db.internal/app",
            "AKIAIOSFODNN7EXAMPLE",
            "whsec_abcdefghijklmnopqrstuvwxyz",
            "eyJhbGciOiJIUzI1NiJ9abcdefghijkl",
            "connect.sid=abcdefgh1234",
            "ghp_abcdefghijklmnopqrstuvwxyz0123",
            "Authorization: BEARER abcdefghijklmnopqrstuvwxyz",
            "X-Api-Key: abcdefgh12345678",
            "curl 'https://api.example/v1?client_secret=abcdefgh12345678'",
            "mail ops@example.com",
            "API_KEY=supersecretvalue",
            "clone https://bot:hunter2@git.example.com/app",
        ] {
            assert!(detect_secret_span(text).is_some(), "{text:?}");
            assert_eq!(
                detect_secret_span(text),
                detect_secret_span_ungated(text),
                "{text:?}"
            );
            let (redacted, counts) = redact_code_text(text.to_owned(), "<REDACTED:secret>");
            assert_ne!(redacted, text, "{text:?}");
            assert!(counts.values().sum::<usize>() >= 1, "{text:?}");
        }
    }

    /// Names of ordinary code. Each one holds `sk_`, `rk_` or `sk-` at the end
    /// of a word, and at least 20 token characters after it.
    #[test]
    fn a_word_that_ends_like_a_key_prefix_is_not_an_api_token() {
        for text in [
            "task_priority_queue_store",
            "crate::task_render_control_chars::tests",
            "tests/integration/task_render_control_chars.rs",
            "network_request_timeout_is_reported",
            "a_benchmark_reports_utf8_and_sha256_rates",
            "see docs/risk-based-review-checklist-2026.md",
            "fork_event.ForkSessionStartEvent.event_id",
            "test_task_sets_main_name_MP_MAIN_FILE",
            "disk__usage__of__every__volume",
        ] {
            assert_eq!(detect_secret(text), None, "{text:?}");
            assert_eq!(detect_secret_span(text), None, "{text:?}");
            assert_eq!(redact_value(text), text);
            assert_eq!(redact_secret_spans(text), (text.to_owned(), 0));
        }
    }

    /// A key stays a secret after a word, after an escape, and behind a name in
    /// the same run of token characters. The keys are generated in the shapes
    /// that providers issue.
    #[test]
    fn a_key_after_a_word_is_still_an_api_token() {
        const BASE62: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        const HEX: &[u8] = b"0123456789abcdef";
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..5_000 {
            for (prefix, alphabet, len) in [
                ("sk_live_", BASE62, 24),
                ("rk_test_", BASE62, 24),
                ("sk-proj-", BASE62, 48),
                ("sk-", BASE62, 48),
                ("sk_", HEX, 32),
            ] {
                let mut key = prefix.to_owned();
                for _ in 0..len {
                    let pick = usize::try_from(next(&mut state) >> 8).unwrap_or(0) % alphabet.len();
                    key.push(char::from(alphabet[pick]));
                }
                for before in ["", "key: ", "my", "\\n", "task_", "task_priority_queue_"] {
                    let text = format!("{before}{key} rest");
                    assert!(detect_secret(&text).is_some(), "{text:?}");
                    let (masked, _) = redact_secret_spans(&text);
                    assert!(!masked.contains(&key[prefix.len()..]), "{text:?}");
                }
            }
        }
        // An escape is not a word, so a key of plain words after it is masked.
        let plain = r#"{"text":"a\nsk-correct-horse-battery-staple"}"#;
        assert!(detect_secret(plain).is_some(), "{plain:?}");
    }

    /// A login in a URL is masked whole for each password a URL can hold, and
    /// the scheme and the host stay.
    #[test]
    fn a_url_login_is_masked_whole_whatever_its_password() {
        let allowed: Vec<char> = ('!'..='~')
            .filter(|c| !"\"'`<>{}/?#\\".contains(*c))
            .chain(['é', '«', '🔑'])
            .collect();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..5_000 {
            // `~` marks the password, so a tail that stays is seen.
            let mut password = String::from("~");
            for _ in 0..next(&mut state) % 12 {
                let pick = usize::try_from(next(&mut state) >> 8).unwrap_or(0) % allowed.len();
                password.push(allowed[pick]);
            }
            password.push('~');
            for (scheme, slashes) in [("https", "://"), ("s3+x", "://"), ("http", ":\\/\\/")] {
                for user in ["", "bot", "ghp_abcdefghijklmnopqrstuvwxyz0123"] {
                    let text = format!("go {scheme}{slashes}{user}:{password}@db:80/x end");
                    let (masked, _) = redact_secret_spans(&text);
                    assert!(detect_secret(&text).is_some(), "{text:?}");
                    assert!(!masked.contains('~'), "{text:?} -> {masked:?}");
                    assert!(
                        masked.starts_with(&format!("go {scheme}{slashes}<REDACTED:")),
                        "{text:?} -> {masked:?}"
                    );
                    assert!(masked.ends_with(">@db:80/x end"), "{text:?} -> {masked:?}");
                    assert_eq!(detect_secret(&masked), None, "{masked:?}");
                }
            }
        }
    }

    /// A URL with no login, or with a user name alone, is no secret, and a
    /// masked login is not masked again.
    #[test]
    fn a_url_without_a_password_is_kept() {
        for text in [
            "https://host:8443/a@b",
            "https://host:8443?to=@b",
            "ssh://git@host/a:b",
            "git@host:team/app",
            "http://a:80 @b",
            "\"http://a:80\", \"@b\"",
            r"http://a:80\n@b",
            "https://{user}:{password}@host/",
            "https://:@host/",
            "https://<REDACTED:api_token:0123456789ab>@host/",
            "https://«redacted:secret»@host/",
        ] {
            assert_eq!(detect_secret(text), None, "{text:?}");
        }
    }

    /// The anchors written out as plain substring tests, one per bit: the
    /// specification the `memchr`-pivoted [`secret_anchors`] must equal.
    fn reference_anchors(value: &str) -> u16 {
        const DATABASE_SCHEMES: &[&str] = &[
            "postgres://",
            "postgresql://",
            "mysql://",
            "mongodb://",
            "mongodb+srv://",
            "redis://",
            "mssql://",
        ];
        const API_PREFIXES: &[&str] = &[
            "sk-",
            "sk_",
            "rk_",
            "ghp_",
            "ghs_",
            "github_pat_",
            "glpat-",
            "xoxb-",
            "xoxp-",
        ];
        let lower = value.to_ascii_lowercase();
        let bytes = value.as_bytes();
        let pair = |second: u8, first: fn(u8) -> bool| {
            bytes.windows(2).any(|w| w[1] == second && first(w[0]))
        };
        let bit = |on: bool, bit: u16| if on { bit } else { 0 };
        bit(value.contains("-----BEGIN "), ANCHOR_SSH)
            | bit(
                DATABASE_SCHEMES.iter().any(|s| lower.contains(s)),
                ANCHOR_DATABASE_URL,
            )
            | bit(
                value.contains("AKIA") || value.contains("ASIA"),
                ANCHOR_CLOUD,
            )
            | bit(value.contains("whsec_"), ANCHOR_WEBHOOK)
            | bit(
                ["eyJ", "sessionid=", "session=", "sid="]
                    .iter()
                    .any(|a| value.contains(a)),
                ANCHOR_SESSION,
            )
            | bit(
                API_PREFIXES.iter().any(|p| value.contains(p)),
                ANCHOR_API_PREFIX,
            )
            | bit(lower.contains("bearer "), ANCHOR_API_BEARER)
            | bit(
                ["-token", "api-key", "authorization"]
                    .iter()
                    .any(|a| lower.contains(a))
                    || CREDENTIAL_QUERY_KEYS.iter().any(|key| {
                        lower.contains(&format!("?{key}")) || lower.contains(&format!("&{key}"))
                    }),
                ANCHOR_API_HTTP,
            )
            | bit(pair(b'@', is_username_byte), ANCHOR_EMAIL)
            | bit(
                pair(b'=', |b| {
                    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
                }),
                ANCHOR_ENV,
            )
            | bit(
                find_url_user_info_span(value).is_some(),
                ANCHOR_API_USER_INFO,
            )
    }

    /// The pivoted anchor pass equals its plain specification on every text
    /// of the fragment corpus, and every bit is both set and clear somewhere,
    /// so the comparison covers each anchor.
    #[test]
    fn pivoted_anchors_match_the_plain_specification() {
        let mut texts: Vec<String> = FRAGMENTS.iter().map(|f| (*f).to_owned()).collect();
        for a in FRAGMENTS {
            for b in FRAGMENTS {
                texts.push(format!("{a}{b}"));
            }
        }
        let mut seen = [0_usize; 11];
        for text in &texts {
            let anchors = secret_anchors(text);
            assert_eq!(anchors, reference_anchors(text), "{text:?}");
            for (index, count) in seen.iter_mut().enumerate() {
                *count += usize::from(anchors & (1 << index) != 0);
            }
        }
        for (index, count) in seen.iter().enumerate() {
            assert!(*count > 0 && *count < texts.len(), "bit {index}: {count}");
        }
    }

    /// Code that holds none of the detectors' anchors wakes none of them:
    /// `https://` links, decorators and spaced assignments are the common
    /// Python text the gate must let through untouched.
    #[test]
    fn common_source_text_sets_no_anchor() {
        for text in [
            "@property\ndef name(self) -> str:\n    return self._name",
            "x = compute(a, b=2)  # see https://docs.pydantic.dev/latest/",
            "user_session.close()",
        ] {
            assert_eq!(secret_anchors(text), 0, "{text:?}");
        }
    }
}
