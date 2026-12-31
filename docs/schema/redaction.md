# Redaction Schema - v1

**Status:** Active at v1. This document owns the redaction policy names and
marker grammar used by agent-authored records. It is referenced by producer
schemas such as [`docs/schema/agent-actions.md`](agent-actions.md), which name
the concrete fields that must pass through this policy.

Structural facts of code-graph records are reproducible and remain plaintext by
construction (e.g. repository paths, symbol names, spans, commits, and topology edges).
However, literal payloads captured into node descriptions (such as the `summary` of
File and Symbol nodes) and vector embeddings are subject to this secret-masking policy.

One code-graph exception exists for PII (issue #116): `Commit` records carry
the Git author identity as deterministic VCS-derived facts on the
`author_name` and `author_email` fields. `author_email` is redaction-eligible:
a redaction-off local store retains the raw author email address at rest,
while evidence-bundle export (`eg bundle export`,
[`docs/cli/bundle.md`](../cli/bundle.md)) always replaces it with a
`<REDACTED:email:hash_prefix>` marker and passes `author_name` through the
detection policy, so an exported bundle contains
zero raw author email addresses.

Coordination: [`docs/schema/project-graph.md`](project-graph.md) reserves the
project fields that must pass through this policy:
`Task.title`, `Task.body_handle.inline`, `Task.labels`, `Task.assignees`,
`AcceptanceCriterion.text`, and `ExternalLink.url`.
[`docs/schema/local-project-jsonl.md`](local-project-jsonl.md) narrows the
local-file import-time targets to `task.title`, `task.body` inline form,
`task.labels`, `task.assignees`, `acceptance_criterion.text`, and
`external_link.url`; the on-disk local JSONL file does not redact at rest.
Coordination: [`docs/schema/user-context.md`](user-context.md) reserves
`PromoteCandidate.proposed_rule_text`, `PromotionPrompt.prompt_text`,
`PromotionDecision.decision_rationale`, `PromotionDecision.edited_rule_text`,
`Preference.rule_text`, `WorkflowRule.rule_text`, `WorkflowRule.action_summary`,
and `Constraint.constraint_text` as user-context redaction fields.
Coordination: [`docs/schema/log-graph.md`](log-graph.md) reserves the
log-signature excerpt fields that pass through this policy before persistence:
`ErrorSignature.template_excerpt`, `LogEvent.event_excerpt`, and (reserved for
#322/#323) resolved backtrace-frame text. `scan-logs` applies the policy to the
normalized `template-v1` fingerprint, so a secret never enters the fingerprint
hash preimage; detection also runs on the RAW message, because normalization is
lossy and can erase a detector's context while keeping the secret bytes
(`postgres://user:pw@host` normalizes to `postgres:<PATH>:pw@host`), and a secret
found only in the raw message collapses the normalized template to one marker of
that class. Excerpts are additionally bounded to 200 characters. A log record
whose excerpt carries a redaction marker sets `redaction_policy_version`.

## Secret Classes

The default policy must redact at least these named classes before persistence:

| Class | Examples |
|-------|----------|
| `api_token` | API keys, bearer tokens, OAuth access/refresh tokens. |
| `ssh_private_key` | PEM/OpenSSH private key material (RSA, EC, DSA, PKCS #8, encrypted) and PGP private key blocks. |
| `database_url` | Database URLs with embedded credentials. |
| `cloud_credential` | Cloud access keys, secret keys, service-account secrets. |
| `webhook_secret` | Webhook signing secrets and shared callback tokens. |
| `session_cookie` | Auth/session cookies. |
| `env_secret` | `.env`-style `KEY=VALUE` assignments whose key matches the documented secret-name allowlist. |
| `email` | Email addresses (PII), including the Git author email on exported `Commit` records. |

An API key is found by its prefix (`sk-`, `sk_`, `rk_`, `ghp_`, `ghs_`,
`github_pat_`, `glpat-`, `xoxb-`, `xoxp-`) and at least 20 letters, digits, `-`,
`_` or `.` after it. A prefix that is only the end of a word in a name is not a
key, so `task_priority_queue_store`, `network_request_timeout_is_reported` and
`risk-based-review-checklist` stay as they are. That holds only when the name
goes on in words (`queue`, `utf8`, `MAIN`, `EventId`, `2026`), each shorter than
20 characters. A name with any other part, such as `task_3f9ac01b77de4c5d8a21`,
is masked, because a key can stand directly after a word.

The `api_token` class also covers credentials carried in HTTP form, matched
case-insensitively wherever they appear in a redacted field (a log line, a
`curl -H` argument, a header map, a string literal). Only the credential value
is replaced; the header name, scheme and query key stay as context. A value
shorter than 8 bytes, or one that already is a marker, is left alone.

A value is every printable ASCII byte up to the first delimiter: whitespace, a
control byte, a quote (`"` `'` `` ` ``), `<`, `>`, `{` or `}`; a query value also
ends at `&` (the next parameter) or `#` (the fragment). Punctuation such as `!`,
`$`, `@`, `*` or `^` is part of the value, so `?password=Wd!rest` is masked
whole. The 8-byte floor applies to the whole value.

| Form | Names |
|------|-------|
| `<header>: <value>` (also `"<header>": "<value>"`) | `x-api-key`, `api-key`, `x-auth-token`, `x-access-token`, `private-token`, `x-goog-api-key` |
| `<header>: <scheme> <value>` | `authorization`, `proxy-authorization`, with scheme `basic`, `bearer` or `token` |
| `?<key>=<value>` or `&<key>=<value>` | `api_key`, `apikey`, `api-key`, `access_token`, `refresh_token`, `id_token`, `client_secret`, `password`, `token` |
| `<scheme>://<user>:<password>@<host>` | any scheme, such as `https`, `amqps` or `postgresql+psycopg2` |

A login in a URL is masked with its user name, because some hosts take the token
as the user (`https://<token>:x-oauth-basic@host`). It has no 8-byte floor, and
it ends at the last `@` before the host ends. The scheme and the host stay. A
user name alone (`ssh://git@host`) is no secret, so a token that stands there
without a `:` is found only by its prefix. A raw `/`, `?`, `#`, `\`, quote or
brace is not legal in a login, and one that holds it is not found.

Lower-case `key=value` pairs outside a URL query (`password=…` in a logfmt
line) are not matched: the same shape is an ordinary keyword argument in
source code. The upper-case `.env` form below still applies.

A secret can span several lines: a private key block, or a quoted `KEY="…"`
value with a line break. It is masked as a whole, from its first line to its
last. A private key block with no `END` line is masked to the end of the field.
An importer that masks line by line (GitHub bodies and diff hunks) replaces the
lines of such a secret with one marker. When two secrets overlap, as in
`KEY=$'-----BEGIN RSA PRIVATE KEY-----…`, both are masked.

An `env_secret` value ends at the first space, tab, line break or semicolon. A
quoted value ends at its closing quote instead, so `DB_PASSWORD="four plain
words"` is masked whole. The 8-byte floor counts the quotes. These spellings are
known:

| Spelling | Example |
|----------|---------|
| Quotes | `KEY="my words"`, `KEY='my words'`, `KEY="my \"own\" words"` |
| Shell strings | `KEY=$'my words'`, `KEY=$"my words"`, `KEY=my\ words` |
| Quotes inside a string literal | `{"cmd":"KEY=\"my words\" make"}` |
| Quotes with a tail | `KEY="my words"!more` |

A quote with no partner is an ordinary byte: the value then ends as an unquoted
one does, and later words stay. A `session_cookie` value can stand in quotes too
(`session="…"`).

The initial secret-name allowlist includes keys containing:

`TOKEN`, `SECRET`, `PASSWORD`, `PASS`, `PWD`, `PRIVATE_KEY`, `ACCESS_KEY`,
`API_KEY`, `AUTH`, `COOKIE`, `DATABASE_URL`, `DB_URL`, `WEBHOOK_SECRET`.

## Marker Grammar

Redacted values are replaced with:

```text
<REDACTED:secret_class:hash_prefix>
```

`secret_class` is one of the named classes above. `hash_prefix` is a non-secret
prefix of a BLAKE3 hash of the raw value, long enough for audit correlation but
not sufficient to recover the secret.

## Metadata Fields

Agent-authored records that carry redacted fields must preserve:

| Field | Meaning |
|-------|---------|
| `redaction_policy_version` | The policy version applied to the record. |
| redaction marker | The marker replacing the raw secret. |
| source handle/hash | Provenance for the upstream transcript or artifact. |

Producer schemas own their concrete redacted-field lists. For example,
[`docs/schema/agent-actions.md`](agent-actions.md) reserves
`PatchArtifact.validation_summary`, `PatchArtifact.patch_handle.inline`,
`ToolCall.arguments_summary`, `ToolCall.arguments_handle.inline`, and
`ToolCall.result_handle.inline`.

## Code Facts Redaction Workflow

By default, egregore scans detect and mask secrets in code facts (such as node summaries/descriptions).

To run the workflow offline against a repository:

```powershell
eg init <repo-path> --data-dir .egregore
```

To retain raw literals and skip redaction, use the `--raw-literals` command-line flag during the scan:
```powershell
eg scan <repo-path> --out graph.jsonl --raw-literals
```
