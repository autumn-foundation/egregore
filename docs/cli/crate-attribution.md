# Owning-Cargo-package attribution (`--package`)

Every code fact Egregore extracts records **which Cargo package owns it** —
the package name plus the repo-relative path of the owning `Cargo.toml` —
resolved from the nearest enclosing manifest (issue #117). `eg query symbol`
and `eg query symbols` accept `--package <NAME>` to scope an answer to one
crate.

Before this, a workspace monorepo was a flat pool of source files: every fact
carried a `repo_relative_path`, but nothing named the package. Agents fell back
to path-prefix guessing (`--under`, issue #83), which conflates a directory with
a package, cannot name it, and assumes one package per top-level directory.

## Synopsis

```powershell
# Every code fact in the graph carries its owning package
eg scan . --out graph.jsonl

# Scope one symbol lookup to one crate
eg query symbol handle --graph graph.jsonl --package alpha

# Enumerate one crate's whole symbol surface
eg query symbols "*" --graph graph.jsonl --package alpha

# Compose with repository scoping in a shared multi-repo store
eg query symbols "*" --data-dir .egregore --package util --repo acme/widget
```

## Arguments

| Flag | Meaning |
|---|---|
| `--package <NAME>` | Return only rows attributed to this Cargo package. Matched **exactly** — no case folding, no `-`/`_` normalization. |

The two validation verdicts answer different questions and read different
corpora:

- **Known-ness** (`unknown_package_selector`) is typo protection — "is this a
  package name this store carries at all?" — and is evaluated **corpus-wide**. A
  real package that owns nothing at the queried commit or instant is still
  known, and yields the ordinary exit-2 "known package, zero rows". Narrowing it
  would print a `known_packages` list omitting a package the store demonstrably
  carries, and steer the caller to fix a spelling that was never wrong.
- **Ambiguity** (`ambiguous_package_selector`) is silent-merge protection —
  "would scoping fold two repositories together?" — and is evaluated over **the
  corpus the answer is computed from**, at the current version of each record. A
  package two repositories held at different times, but only one holds at HEAD,
  is not ambiguous for a HEAD-anchored answer; refusing it would withhold an
  answerable result. `--all-history` widens the corpus, so the same query
  refuses there. Under `--at`/`--as-of` the corpus also excludes records with no
  resolvable time, since those lanes can only return records stamped at the
  selected commit or instant — an undated record from a plain-`scan` repository
  sharing the name would contribute a repository that can never appear in the
  answer. It also excludes tombstoned records: the lanes drop a retracted
  non-temporal record, so counting its package would make a name look owned by
  two repositories when only one can produce a row. Liveness is judged over the
  whole record set, since a narrowed corpus can hold a record without the
  tombstone that retracts it.

`crate_attribution_unavailable` means the corpus carries **no usable
`crate_attribution`** — a pre-#117 store, or one whose every attribution value
fails the checks above and so owns nothing and proves nothing. Either way a
re-scan is the honest remedy, and answering with an empty `known_packages` list
would blame the caller's spelling for a store that cannot answer at all.

Two corpora that *look* empty are **not** that case, and both answer
`unknown_package_selector` with an empty `known_packages` list instead:

- a freshly scanned repository with no `[package]` manifest (only a virtual
  workspace, or none) — every path-bearing record carries a present
  `status: unattributed`, so attribution ran, and re-scanning cannot create a
  package;
- a corpus whose every attributed record has been **retracted** — the field is
  still there, so attribution demonstrably ran, and no re-scan restores a
  deleted package.

The flag is spelled `--package`, **not** `--crate`. `eg query who-imports
--crate <name>` already exists and means something unrelated (rewriting a
leading `crate::` in the query and in import paths so the two spellings unify);
one spelling for two meanings across adjacent lanes would be worse than a
slightly longer flag. `--package` is also Cargo's own spelling.

## Semantics

- **Nearest enclosing manifest wins.** Resolution walks the ancestor
  directories of a file's repo-relative path, nearest first, out to the
  repository root, and resolves at the first `Cargo.toml` it finds. A crate
  vendored inside another crate owns its own subtree; the parent never claims
  it.
- **Segment-aware containment.** `crates/alpha` never claims
  `crates/alphabet/src/x.rs`. Ancestors are derived by splitting on `/`, never
  by string prefix comparison.
- **A virtual manifest is walked past.** A `[workspace]` root with no
  `[package]` table declares no package and cannot own a file, so the walk
  continues outwards — matching Cargo.
- **Every other manifest form stops the walk, fail-closed.** An unparseable,
  unreadable, or unnamed-`[package]` manifest yields its own reason rather than
  letting an ancestor's name be inherited across the broken boundary. Inheriting
  would fabricate a package attribution, which is exactly what this slice
  forbids.
- **The package name is read, never derived.** It comes from `[package].name`
  in the manifest. A directory name is never used, and a Cargo-invalid name
  (`""`, `"bad name"`) is never sanitized into a usable one.
- **The walk is bounded at the repository root.** A `Cargo.toml` in the scan
  root's parent directory is never consulted.
- **Manifests under `target/`, inside a nested Git checkout, or named
  `cargo.toml` (lowercase) are not manifests.** The harvest reuses the same
  exclusions `eg scan` already applies to source discovery.
- **Local and read-only.** No `cargo build`, `cargo check`, `cargo metadata`,
  network call, or remote fetch on any path. The current-tree scan reads
  manifests from the working tree; history replay reads them from Git objects
  via `git ls-tree` / `git show` and never mutates the checkout.
- **Deterministic.** Attribution and ordering are byte-identical across
  repeated runs, independent of record order, and independent of the
  repository's absolute location on disk.

### Absent is not the same as unattributed

| Field state | Meaning |
|---|---|
| `crate_attribution` **absent** | Attribution is **UNKNOWN** — see the two causes below. |
| present, `status: "attributed"` | An owning package was resolved; `package_name` and `manifest_repo_relative_path` are both present. |
| present, `status: "unattributed"` | Attribution **was computed** and there is provably no owning package; `unattributed_reason` names why. |

These are never conflated. Collapsing them would turn an unknown into a
fabricated "proven ownerless" claim. In `--format text`, an absent field prints
**nothing at all**.

An **absent** field has exactly two causes, and they are not distinguishable
from the field alone:

1. The record predates issue #117.
2. The record was minted by a producer **other than** `eg scan`, `eg refresh`,
   or `eg scan-history` — the only three that stamp attribution. `eg
   capture-tests`, `eg resolve-frames`, and `eg import-local-tasks` each mint
   path-bearing `Diagnostic` records without it, because those diagnostics
   describe an artifact outside the code-graph extraction pipeline.

So a single store, written by a single current binary, can legitimately hold
both attributed and attribution-less path-bearing records. To distinguish the
two causes, read the record's producer envelope (issue #234): the inference
"absent ⇒ predates #117" is sound only for records whose `producer_kind` is one
of `code_graph_extractor`, `history_replay`, or `incremental_cache`.

What the total-function property does guarantee is narrower and still useful:
**within one scan, refresh, or replay**, field presence is a function of node
kind alone — every path-bearing code-graph node carries it and no other node
does — so an absent field never means "this kind happens not to be covered".

### The crates of a file (`crate_paths`)

A target can have another name than its package, or its first file in another
place (`[lib]`, `[[bin]]`, `[[test]]`, `[[example]]`, `[[bench]]`,
`package.build`). Then an attributed Rust file has `crate_paths`: its path in
each crate that can have it, sorted (issue #872). For the package `ripgrep` with
`[[bin]] name = "rg"` and `path = "src/main.rs"`:

| File | `crate_paths` |
|---|---|
| `src/main.rs` | `["rg"]` |
| `src/store.rs` | `["rg::store", "ripgrep::store"]` |
| `src/lib.rs` | absent: the crate has the name of the package |

- Absent means that no target changes the answer, or that an older `eg` made the
  record. The crate then has the name of the package, or of the file in
  `src/bin`, `tests`, `examples` or `benches`.
- It comes from the manifest and the place of the file. No `mod` declaration is
  read, so a path in the list is possible and not proven.
- [`resolve-frames`](resolve-frames.md#names-without-a-line) reads it. `--package`
  does not.

### Unattributed reasons (closed set)

| Reason | Meaning |
|---|---|
| `no_enclosing_manifest` | No `Cargo.toml` in any ancestor directory **within the repository**. Typically a stray source file outside every crate — though it also covers a scan rooted inside a crate, whose manifest sits above the scan root. |
| `virtual_manifest_only` | Every enclosing manifest is a virtual workspace root, which declares no package. |
| `unnamed_package` | The nearest manifest declares a `[package]` whose `name` is absent, Cargo-invalid, or longer than 2048 bytes. |
| `unusable_manifest` (malformed `[package]`) | The nearest manifest declares a `[package]` that wrong-types a known field (`name`/`links`/`default-run` strings; `version`/`edition`/`rust-version`/`description`/`homepage`/`repository`/`license`/`license-file`/`documentation` a string or the `x.workspace = true` inheritance table; `authors`/`keywords`/`categories`/`exclude`/`include` string arrays or inherited; `readme` a string, bool, or inherited; `publish` a bool, string array, or inherited; `build` a string, bool, or string
array; and the
automatic-target switches `autolib`/`autobins`/`autoexamples`/`autotests`/`autobenches`
bools, which are the one checked family that takes NO inheritance form — Cargo
rejects a table there; the workspace POINTER `workspace = "../.."`, a string,
distinct from the `x.workspace = true` inheritance form; and `resolver` /
`forced-target` / `default-target` / `metabuild` / `im-a-teapot`, also
non-inheritable). That list is **closed**
against the pinned Cargo version, verified by probing every documented
`[package]` key with a wrong type: every remaining key is either
`metadata`, which accepts any type, or unknown, which Cargo tolerates.

The table models Cargo's **deserializer**, not its feature gates. Cargo
type-checks the manifest before applying gates, so a wrong-typed known field
fails with `invalid type: …` while a well-typed but nightly-gated one fails with
"feature `x` is required". Only the first is modelled: `default-target`,
`metabuild`, and `build`'s array form are all nightly-gated, and a scan has no
way to know which channel or `cargo-features` a crate builds under, so refusing
their well-typed values would un-attribute real nightly crates. This is why the
first two were missed when the list was previously called closed — on stable
*every* value of a gated field fails, so only the wrong-typed one, which fails
earlier and differently, distinguishes it from an unknown key.

An inheritance value must actually BE one: `{ workspace = true }`. Cargo rejects
a wrong-typed `workspace` key, `workspace = false`, and its absence, so those
make the manifest unloadable; extra keys alongside it are tolerated and stay
accepted. Wrong-typed
**top-level sections** are deliberately NOT checked: `lib = 1`, `bin = 1`,
`features = 1`, `dependencies = 1`, `profile = 1`, `badges = 1`, and
`target = 1` beside a valid `[package]` all load cleanly under both
`cargo metadata --no-deps` and `cargo build` on the pinned toolchain, so
rejecting them would un-attribute crates Cargo builds happily. The one
exception is `cargo-features`, which Cargo *does* type-check (an array of
strings, "expected a sequence" otherwise) and which applies to **both** manifest
shapes — a virtual root carrying a malformed one is equally unloadable and stops
the walk rather than being passed over.

`cargo-features` is also checked for **placement**, which is a distinct failure
from a wrong type. Cargo rejects it inside `[package]` — "the field
`cargo-features` should be set at the top of Cargo.toml before any tables" — for
*any* value, so `cargo-features = 1` there fails on placement and never reports
`invalid type`. The rule is specific to `[package]`, verified in the accepting
direction as well: at the document root it is correct, and inside `[workspace]`
Cargo tolerates it as an unknown key, so a virtual root carrying one stays
walkable. Probing the other top-level names nested under `[package]` — `patch`,
`profile`, `features`, `lints`, `badges`, `replace`, `dependencies`, `target`,
`bin` — finds every one tolerated, so this is a one-member class.

A `[workspace]` table is validated **wherever it appears**, not only on a
virtual root: a manifest carrying both `[package]` and `[workspace]` (a root
crate that is also the workspace root) is unloadable if either table is
malformed. And a dependency entry Cargo cannot interpret — a non-string,
non-table value, a table naming no usable source, a wrong-typed known key, an
unparseable requirement, or an invalid name — makes the manifest unloadable too,
so the package it declares owns nothing. The known-key set was closed by probing
the whole dependency-spec key space against real `cargo metadata`: beyond the
source and feature keys it covers `artifact` (string or list of strings),
`lib`/`public` (bool), and `target`/`registry-index`/`base` (string). Their
types are context-free — a `[workspace.dependencies]` template loosens
`workspace` and `optional`, but rejects each of these identically — and, as on
the `[package]` table, only the TYPE disqualifies: `artifact`/`lib`/`target`
need `-Z bindeps` and `base` needs path-bases, so a well-typed value is accepted
even though stable Cargo refuses the manifest, since refusing it would
un-attribute a real nightly crate. That covers the target-specific tables
(`[target.<spec>.dependencies]` and its dev/build siblings) as well, which are
the only other place dependencies live; emitting *rows* for them stays out of
scope, since this only decides whether the manifest loads. Under `target` the
SHAPE is checked too — a spec must be a table and each of its dependency tables
a map — which is a real Cargo asymmetry rather than an oversight at the top
level: `dependencies = 1` beside a valid `[package]` *loads*, so applying the
same rule there would un-attribute crates Cargo builds.

`registry-index` is a **registry source**, so the cross-field source rules treat
it as one: Cargo rejects it beside `git` ("Only one of `git` or `registry` is
allowed") and beside `registry` ("Only one of `registry` or `registry-index`").
It is *not* a conflict beside `version` or `path`, both of which Cargo accepts —
the same asymmetry `registry` already has.

Three **companion-key** rules have the same shape as the
`branch`/`tag`/`rev`-require-`git` rule: `target` and `lib` cannot appear
without `artifact` ("'target' specifier cannot be used without an `artifact = …`
value"), and `base` cannot appear without `path` ("`base` can only be used with
path dependencies"). These are *structural*, not feature gates — with the
companion present only the `-Z bindeps` / path-bases gate remains, and gates are
deliberately not modelled. `lib` is presence-based, so `lib = false` is rejected
too.

Every cross-field rule — the source conflicts and the companion keys alike — is
a **member-table** rule. Cargo validates a `[workspace.dependencies]` template
*lazily*, at inheritance time: an unused template holding `{ path, git }` loads
fine, and "specification is ambiguous" fires only once a member writes
`{ workspace = true }`. Applying member rules to a template would call a
loadable virtual root unusable and stop the walk, un-attributing the subtree —
the same boundary the rest of the template contract draws. The residual is a
false *accept* no per-manifest resolver can avoid: a conflicting template that
**is** inherited breaks the workspace, and seeing that needs the member
manifests this resolver never reads.

Cargo's **underscore table aliases** `[dev_dependencies]` and
`[build_dependencies]` are validated as well, at the top level and inside
`[target.<spec>]`: Cargo really reads them, so a malformed spec in one makes the
manifest unloadable. Probing every hyphenated key this resolver checks bounds
the alias surface to exactly those two table names — no `[package]` or
`[workspace]` field has an underscore alias, nor does the spec key
`registry-index`, and `dependencies` is one word; `default_features` is the one
aliased spec key and was already matched. Their *rows* are not emitted, matching
the target-specific tables: this only decides whether the manifest loads, and
since Cargo accepts both spellings side by side — even declaring the same name
in each — emitting from both could mint a duplicate `DependencyDeclaration`.

`[workspace.dependencies]` entries are validated too, and this one matters most:
a virtual root is *walked past*, so accepting an unloadable one hands the
subtree to an **outer** package. Its acceptance boundary is the workspace
TEMPLATE rule, not the member one — Cargo accepts a source-less table, an empty
table, an unparseable version string, a `workspace` key, and unknown keys here,
while rejecting a non-string/non-table value, a wrong-typed known key,
`optional = true`, and an invalid dependency name. Cargo refuses to load such a manifest, so the package it names does not exist and cannot own the subtree. Every arm — accepted and rejected — was verified against real `cargo metadata`; the inheritance table is accepted everywhere Cargo accepts it, because rejecting it would un-attribute every workspace that inherits. As with `[workspace]`, the residual is VALUE-level validation: `version = "notsemver"` and `edition = "1066"` are Cargo errors this resolver does not evaluate. |
| `unparseable_manifest` | The nearest manifest is not valid TOML. |
| `unusable_manifest` | The nearest manifest parses but is one Cargo refuses to load: it carries neither `[package]` nor `[workspace]`, or it is a virtual (`[workspace]`, no `[package]`) manifest carrying a package-only section (`dependencies`, `dev-dependencies`, `build-dependencies`, their legacy underscore spellings, `features`, `target`, `lib`, `bin`, `bench`, `test`, `example`, `badges`, `lints`, `hints`). That set is pinned to the toolchain this repository targets and can lag a newer Cargo: it is a deny-list because Cargo *tolerates* an unrecognized section in a virtual manifest, so an allow-list would un-attribute every subtree under a manifest carrying a future or tool-specific key. A manifest is treated as a usable virtual root only on POSITIVE confirmation — no `package` key in any shape, a `[workspace]` table whose every KNOWN field is well-typed, and no forbidden section — because walking past is the one direction that can attribute a subtree to an outer package. Cargo type-checks `members` / `exclude` / `default-members` (arrays of strings), `resolver` (string), and `package` / `dependencies` / `lints` (tables), and a wrong type on any of them makes the WHOLE manifest unloadable rather than that one field ignored, so each is checked here too; `metadata` takes any type and an unrecognized key is tolerated, so neither disqualifies. The residual is VALUE-level validation: Cargo also rejects `[workspace.package] version = 1` ("expected semver version") and an unknown `resolver` value, and this resolver confirms a manifest's SHAPE rather than reimplementing Cargo's schema, so a manifest malformed only in that deeper way may still be walked past. |
| `manifest_unreadable` | The nearest manifest could not be read, or is not UTF-8. |

The reason carries no payload: a TOML parse-error message can echo manifest body
text, so it is dropped rather than forwarded.

### Which nodes carry it

`File`, `Module`, `Symbol`, `Import`, `Diagnostic`, `PanicRiskSite`,
`DebtMarker`, `UnsafeSite`, `DependencyDeclaration`, `LintSuppression`, and `Change` — every
code-graph node that carries a `repo_relative_path`. The classifier is an exhaustive match with
no wildcard arm, so a future node kind fails to compile until it is deliberately
classified.

`Repository`, `Commit`, and `ScanCoverage` carry no path and are never
attributed; attributing them would claim the root package owns the repository
itself. Edge and tombstone records never carry it.

A manifest's own `File` node self-attributes: the nearest enclosing manifest of
`crates/alpha/Cargo.toml` is itself, so it is attributed to `alpha`.

A `Change` recording a **deletion** is resolved against the **parent** commit's
manifest tree, not the commit's own. A deletion names a path that is no longer
there, so the post-commit walk would find whatever manifest it reaches next —
which is the enclosing package for a lone file deletion, but an **outer**
package when the commit removes a manifest and its sources together. Resolving
against the tree where the file last existed means a whole-package removal
cites the package that lost the file.

For a **merge**, each deletion is resolved against the parent that *reported*
it. `git diff-tree -m` diffs against every parent and discards which one
produced a given entry, so a file deleted on a side branch — one the first
parent never had — would otherwise be resolved against a tree with no nested
manifest and inherit an outer package. Parents are asked in order and the first
reporting one wins; a single-parent commit reports all of its deletions by
definition and pays no extra Git call.

## Output format

### `--format json`

An attributed row:

```json
"crate_attribution":{"status":"attributed","package_name":"alpha","manifest_repo_relative_path":"crates/alpha/Cargo.toml"}
```

An unattributed row:

```json
"crate_attribution":{"status":"unattributed","unattributed_reason":"virtual_manifest_only"}
```

A legacy row **omits the key entirely** — never `"crate_attribution":null`.

Under `--package`, every row additionally carries
`crate_attribution_disclaimer` with the verbatim containment caveat below.
Unscoped rows carry no disclaimer: their `manifest_repo_relative_path` already
names exactly what the claim rests on.

`eg query file` carries `crate_attribution` on the first row of each DISTINCT
value: it is a file-level fact, but "the file" is not globally unique — a
repo-relative path can exist in several repositories, and over a `scan-history`
graph its owning package can change between commits. Every surviving value is a
fact about the row it rides on, and the common single-package case still emits
exactly one.

### `--format text`

Appended to the row, in the style of the existing `visibility` / `signature` /
`doc` lines:

```text
handle (Symbol) @ crates/alpha/src/lib.rs:1 (extraction: complete)
  package: alpha (crates/alpha/Cargo.toml)
```

```text
generate (Symbol) @ scripts/gen.rs:1 (extraction: complete)
  package: (unattributed: virtual_manifest_only)
```

The text form is a human view and is not a stable contract; parse the JSON.

## Exit codes

| Condition | Exit | Diagnostic |
|---|---|---|
| At least one row after the package filter | 0 | — |
| Package known to the corpus, zero matching rows | 2 | the lane's ordinary `no match found` |
| Package unknown to the corpus | 1 | `{"code":"unknown_package_selector","selector":…,"known_packages":[…]}` |
| No record in the corpus carries attribution at all | 1 | `{"code":"crate_attribution_unavailable","selector":…,"remedy":…}` |
| Package name owned by two or more repositories, no `--repo` | 1 | `{"code":"ambiguous_package_selector","selector":…,"candidates":[…]}` |

A typo is never a silent empty answer: exit 1 with the known packages is
distinguishable from exit 2 "this package owns no matching symbol". An
ambiguous name is never resolved by silently merging two repositories' facts,
which would make the scoped answer's precision claim false.

`known_packages` lists only packages owning at least one **attributed record in
the loaded corpus**. A package whose manifest exists but that owns no indexed
record is not listed and resolves as `unknown_package_selector`.

`--package` always loads the **whole corpus**, opting out of the
[`eg index`](index.md) sidecar fast path exactly as `--repo` does. Both verdicts
above need global knowledge a one-symbol index closure cannot supply: obviously
so for enumerating `known_packages`, and — the trap — for cross-repository
ambiguity, since a package owned by two repositories where only one defines the
queried symbol looks unambiguous inside the narrowed closure. An answer that
changed with the presence of an `.idx` file would break the index's contract of
being a pure access-path optimization.

### A record's attribution is re-checked before it is believed

An attribution read back from a store or a graph is operator-controlled, so the
reader re-derives whether the value is one the resolver could actually have
**produced** before scoping or rendering on it. Six checks, all fail-closed:

1. `status: attributed`, both strings present, no `unattributed_reason` — a
   value carrying both an attribution and a reason is a shape no producer
   writes.
2. The package name satisfies Cargo's manifest-load charset — the same rule that
   gated it at production, shared rather than re-derived.
3. The manifest path has the shape the ancestor walk produces: a relative,
   `/`-separated path with no `.`/`..` segment, no empty segment, no Windows
   drive prefix, whose last segment is `Cargo.toml`.

   The test is what the walk could have **produced**, and on Unix a filename may
   contain almost any byte. A backslash (`crates/odd\dir/…`), a colon outside
   the drive shape (`vendor:patched/…`), and a control character such as a tab
   or newline (`od\td/…`) are therefore **not** disqualifying: all three survive
   path normalization and the scan's NUL-delimited git listings, so they name
   manifests the walk really reaches.

   **NUL is the exception**, and the only one: POSIX forbids it in a filename,
   and it is the delimiter of the `-z` listings the harvest reads, so no
   discovery path can deliver one. A NUL-bearing path provably names nothing,
   so it is rejected — otherwise a crafted record could claim scopable
   ownership and hand back a citation that sanitization silently rewrites into
   a path that never existed. Rejecting them dropped the manifest fact
   and the subtree inherited an **outer** package — a fabricated attribution.
   Text-output safety is handled where the value is printed (below), not by
   refusing to record a real directory.

   The rule is **platform-independent**. On Windows `normalize_path` treats `\`
   as a separator and emits `/`, so a Windows producer cannot write a literal
   backslash — but a graph is portable data, and a store scanned on Linux is a
   legitimate input to a query on Windows. The test is "a shape *some* producer
   could emit"; gating it on the querying host would make one artifact answer
   differently on two machines and silently drop real attribution from a
   backslash-bearing subtree.

   Windows-shaped forgeries are still rejected by rules that already cover them:
   a backslash-*separated* path (`crates\x\Cargo.toml`) has one `/`-segment
   that is not `Cargo.toml`, and a drive prefix is matched as the exact
   letter-plus-colon first segment. One stated false negative remains: a Unix
   directory named exactly `C:` is rejected though the walk could reach it —
   the canonical absolute-path forgery shape is worth more than that
   vanishingly unlikely name.

4. The record's own path is one `normalize_path` could produce — relative,
   `/`-separated, no `.`/`..` segment, no empty segment, no drive prefix, no
   NUL. Ancestry is meaningless over a path no producer emits: the ancestor
   walk always ends at the repository root, so a root manifest would "enclose"
   `../outside.rs`, and a `..` segment reads as an ordinary ancestor, so
   `crates/beta/../../outside.rs` would be enclosed by `crates/beta/Cargo.toml`
   on its way out. It is the same rule as (3) minus the manifest-name
   requirement, shared rather than restated.
5. The cited manifest **encloses the record**. Attribution comes from the
   nearest *enclosing* manifest, so its directory is always an ancestor of — or
   equal to — the record's own directory. A node at `crates/beta/src/lib.rs`
   citing `crates/alpha/Cargo.toml` is a pairing no walk produces: syntactically
   fine, and a forged claim whose citation points somewhere else. Containment
   reuses the walk's own ancestor enumeration, so it is segment-aware
   (`crates/alpha` never encloses `crates/alphabet/x.rs`) and cannot drift from
   the rule it verifies. Two correct shapes that look unusual both pass: a
   manifest's own `File` node cites itself, and a repo-root manifest encloses
   every path.
6. The record's **node kind** is one the resolver stamps, per the same
   exhaustive `carries_crate_attribution` classifier that decides presence at
   production. The other five checks interrogate the value; this one
   interrogates the record carrying it, and it is the same question: a
   `Commit`, `Repository`, `ScanCoverage`, or `Observation` bearing the field is
   as un-producible as a manifest that encloses nothing.

   Ineligible kinds are not inert. They resolve to an owning repository like any
   other record, so one forged in repository B added B as an owner of a package
   only repository A holds — and the **ambiguity** verdict, which exists to
   prevent a silent cross-repository merge, then refused a query that was
   answerable. The same read sets the capability flag, so a single forged node
   could equally mask a pre-#117 corpus (remedy: re-scan) as a mere spelling
   miss. Both arms read through one record-level boundary, so the check cannot
   be applied to one and forgotten on the other.

These checks are **local**: they establish that the value has a shape the
resolver emits and that the cited manifest encloses the record. They do **not**
establish that it is the *nearest* enclosing manifest. A record beneath a nested
package, edited to cite a valid outer `Cargo.toml`, is accepted — that pairing is
exactly what the resolver produces for a tree where the nested manifest is absent
or unusable, and a graph cannot tell the two apart: a dependency-free
`Cargo.toml` mints no `File` node, so the only witness to a nested manifest is
the attribution on the records beneath it, which an edited graph rewrites. The
detectable sliver — a sibling still citing the nearer manifest — is an
internal-consistency signal rather than a boundary, since editing those siblings
(or a package with a single file) evades it; buying it would mean threading
corpus-derived, snapshot-scoped state into per-row consumers whose false
positives un-attribute real records, which is the failure this feature exists to
prevent. The limit is stated rather than papered over.

The **negative** claim carries the same record-path requirement as the positive
one. The resolver never ran over a path no scanner emits, so it proved nothing
about it in either direction — a forged path renders no `package:` line at all,
not a proven-ownerless one.

A value failing any check **owns nothing**: it is not scopable, never appears in
`known_packages`, and renders nothing — indistinguishable downstream from an
absent attribution, and never from a proven-ownerless one.

Because a manifest path may legitimately carry a control character, `--format
text` **sanitizes** it on the way out — control characters become `.`, so a
newline cannot forge an output line and an ANSI escape cannot drive the reader's
terminal. It is never truncated: a truncated handle stops being a citation. The
package name needs no such pass, being charset-gated by the same Cargo
name rule at both production and read-back.

The **negative** claim is re-checked the same way. `status: unattributed` is a
fact — *provably* no owning package — not a fallback for a value that failed the
checks above, so rendering it requires the full unattributed shape: status
`unattributed`, a reason present, and **neither** a package name nor a manifest
path. A record carrying an attribution *and* a reason, or a status of
`attributed` with neither string, is a shape no producer writes; it is no better
evidence for the negative claim than for the positive one, so it renders **no
package line at all** — which is exactly how an absent attribution reads.

`--format json` applies the **same** gate. It is the machine-facing contract, so
it is where a fabricated ownership claim does the most damage: an agent
consuming the row has no reason to re-derive the enclosure rule and will simply
believe the package name. A value the checks refuse is therefore omitted from
the JSON row too, which reads as absent — attribution UNKNOWN, which is what it
is. The row itself is still returned; only the unbelievable claim is dropped,
and the stored bytes stay inspectable through `eg export` and the raw JSONL,
neither of which is a derived answer.

## Example

```console
$ eg query symbol handle --graph graph.jsonl --format text
handle (Symbol) @ crates/alpha/src/lib.rs:1 (extraction: complete)
  package: alpha (crates/alpha/Cargo.toml)
handle (Symbol) @ crates/beta/src/main.rs:1 (extraction: complete)
  package: beta (crates/beta/Cargo.toml)

$ eg query symbol handle --graph graph.jsonl --package alpha --format text
handle (Symbol) @ crates/alpha/src/lib.rs:1 (extraction: complete)
  package: alpha (crates/alpha/Cargo.toml)

$ eg query symbol handle --graph graph.jsonl --package alfa
{"code":"unknown_package_selector","known_packages":["alpha","alphabet","beta","inner"],"selector":"alfa"}
$ echo $LASTEXITCODE
1
```

## Epistemic limits

The load-bearing one, stated verbatim wherever this feature is described and
carried as the value of `crate_attribution_disclaimer`:

> attribution is nearest-enclosing-manifest directory containment, never proof
> the file is compiled into that package

Concretely:

- A `[lib] path` / `[[bin]] path` / `[[test]] path` pointing **outside** the
  package directory attributes that file to whatever owns *its* directory, not
  to the declaring package.
- A `#[path = "…"]` module or an `include!()`d file physically outside the
  package directory is not attributed to the including package.
- An orphan `.rs` file that no `mod` declaration reaches is attributed to the
  enclosing package anyway; Cargo compiles it into nothing.
- A non-Rust file (`.py`, `.ts`, `.go`) inside a crate directory **is**
  attributed to that Cargo package, despite Cargo never compiling it. The rule
  is uniform containment; a carve-out would be more surprising than the rule
  plus this limit.
- A file compiled into more than one package receives exactly **one**
  attribution, chosen by directory. This is a stated one-owner model.
- A `workspace.exclude`d package still owns its own directory tree — which
  nearest-enclosing gets right where a workspace-root `cargo metadata` would
  omit it entirely.
- Workspace membership, versions, features, editions, and Cargo target roles
  (`lib`/`bin`/`test`/`bench`/`example`) are **not** captured and **not**
  inferred.
- Symlinked manifests are invisible on both discovery paths (the working-tree
  walk rejects non-regular files; history replay rejects Git mode `120000`),
  consistent with what `eg scan` already indexes.
- A nested checkout committed as plain tracked files (not a submodule gitlink)
  is excluded by `eg scan` but visible to `eg scan-history`, which cannot
  reconstruct nested-worktree sentinels from a tree listing. Submodules are
  excluded on both paths.

## Out of scope (this slice)

- **Cross-crate canonical symbol identity.** ADR-0004's deferral stands: this
  attributes facts to packages, it does not merge or re-key symbols across
  crates. `crate_attribution` is never an identity input, so adding it moves no
  record ID **within a schema version**. Note that this release ALSO bumps
  `SCHEMA_VERSION` 8 → 9 for the new field, and `stable_id` embeds the version in
  every `codegraph:v<N>:` ID — so every code-graph record does get a new ID in
  this release, for that reason rather than this one. See
  [`schema-versioning.md`](../schema/schema-versioning.md).
- **The inter-crate dependency graph**, crates.io resolution, and
  version/feature resolution. `eg query manifest-deps` (#180) already carries
  declared and lockfile-resolved dependency facts.
- **Non-Cargo build systems and non-Rust languages.**
- **Replacing `--under` path-prefix scoping (#83) or the orientation map
  (#95).** Prefix scoping and package scoping coexist; this slice supplies the
  attribution those surfaces can consume.
- **Workspace-membership facts** (`members`, `exclude`, "is this an excluded
  member"). Resolving them needs glob expansion and directory listing, which
  have no Git-blob equivalent — using them would make `eg scan` and
  `eg scan-history` answer differently for the same tree.
- **Cargo target roles.** A virtual manifest has no `[package].name`, so
  name-absence already decides the AC4 case; reimplementing Cargo's target
  auto-discovery would add a fabrication surface for a small minority of files.
- **`--package` on lanes beyond `query symbol` / `query symbols`.** The field
  exists on every path-bearing node, so every other lane's `--package` is now a
  single-join follow-up.
- **`eg watch`.** It is the agent-transcript watcher: no code-graph scan, no
  incremental cache, no Git access. There is no hook to add.

## See also

- [`query.md`](query.md) — the `eg query symbol` / `eg query symbols` lanes
- [`manifest-deps.md`](manifest-deps.md) — declared Cargo dependency facts
- [`who-imports.md`](who-imports.md) — note the different meaning of its
  `--crate` flag
- [`../schema/schema-versioning.md`](../schema/schema-versioning.md) — the
  codegraph `8 → 9` bump
- [`store-upgrade.md`](store-upgrade.md) — what a store does after an update of
  `eg`
