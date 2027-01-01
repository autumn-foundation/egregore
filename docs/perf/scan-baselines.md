# `eg scan` deterministic-counter baselines

Recorded with `scripts/perf/scan-callgrind.sh` (valgrind 3.22, callgrind and
DHAT) on a release build with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`.
Instruction counts (`Ir`) and allocation counts are the gate; wall-clock time
is not recorded because it is not reproducible on shared vCPUs. Run-to-run
`Ir` noise on these workloads is under 0.01%.

`graph_sha256` hashes the scan output with its four wall-clock stamps masked
(see the script). An optimization must leave it unchanged.

| Workload | Commit | Records | Ir | DHAT total allocs | DHAT total bytes | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep | `3e85c6c` | 47,427 | 10,832,384,511 | 6,494,463 | 1,924,470,280 | `4c6beaff…00f3` |
| serde_json | `fb0e084` | 11,864 | 3,760,562,346 | | | `156da411…5a42` |

Baseline commit: trunk `c54c567`.

## Where the cost goes (ripgrep, baseline)

Inclusive `Ir` share from `callgrind_annotate --inclusive=yes`. For a
recursive function read the non-recursive entry frame (or its caller):
callgrind's `'2` recursion frames over-count inclusive cost.

| Function | Inclusive Ir |
|---|---|
| `scan_repository_with_exclusions` | 88.3% |
| `rust::RustExtractor::walk` (whole per-file extraction) | 86.4% |
| `common::reference_text` (per-body comment/literal mask walk) | 3.6% |
| `common::emit_reference_edges` (same-file CALLS/REFERENCES text pass) | 18.8% |
| `cross_file::DefinitionIndex::candidates` | 8.7% |
| `cross_file::crate_root_id` | 7.8% |
| `ir::Graph::to_jsonl` | 5.6% |
| `redaction::redact_code_graph` | 4.8% |

The single hottest self-cost entry is `core::str::pattern::StrSearcher::new`
(10.6% self, 12.2% with its slice-index helper): substring-search setup that
`emit_reference_edges` pays once per (body, definition) pair through
`contains_identifier` and `looks_like_call`.

## After: one identifier pass per body in `emit_reference_edges`

Same harness, same machine and session. `emit_reference_edges` builds one set
of maximal identifier runs per symbol body (and the runs followed by `(`), then
answers each (body, definition) check by set lookup. Qualified names
(`module::Type::method`) are first rejected exactly when any of their
identifier runs is absent from the body, and only fall back to the substring
search when every run is present. Verdicts are identical to
`contains_identifier`/`looks_like_call` (property-checked in
`languages::common::tests`).

| Workload | Ir before | Ir after | Δ Ir | graph_sha256 |
|---|---|---|---|---|
| ripgrep | 10,832,384,511 | 9,567,691,895 | −11.7% | unchanged (`4c6beaff…00f3`) |
| serde_json | 3,760,562,346 | 3,417,393,973 | −9.1% | unchanged (`156da411…5a42`) |

DHAT on ripgrep: 6,494,463 → 6,497,171 allocations (+0.04%), 1,924,470,280 →
1,927,520,364 bytes (+0.16%), peak heap unchanged (447.65 MB). The small
increase is the per-body hash sets. `emit_reference_edges` falls from 18.8% to
7.8% inclusive of the ripgrep scan.

Next candidates by inclusive share on ripgrep: `cross_file::DefinitionIndex::candidates`
(8.7%, most of it collecting candidate `Vec`s) and `cross_file::crate_root_id`
(7.8%). Not investigated in this change.

## Baseline: per-candidate crate-root recomputation (trunk `83195d2`)

Same harness, re-measured on trunk `83195d2` (after #521 and later trunk work).

| Workload | Records | Ir | DHAT total allocs | DHAT total bytes | graph_sha256 |
|---|---|---|---|---|---|
| ripgrep | 47,427 | 9,634,342,476 | 6,497,195 | 1,927,539,503 | `4c6beaff…00f3` |
| serde_json | 11,864 | 3,444,763,750 | 1,630,988 | 571,772,282 | `156da411…5a42` |

Where the cost goes now (ripgrep, inclusive Ir): `cross_file::DefinitionIndex::candidates`
9.85%, of which `cross_file::crate_root_id` is 8.72% (211,418 calls from the
candidate filter closures, each splitting the definition's path into owned
segments and formatting a fresh `String`). The definition set is fixed once the
index is built, so the same few hundred paths are re-derived on every
(call site, candidate) pair.

## After: crate-root table built once per `DefinitionIndex`

Same harness, same machine and session. `DefinitionIndex::build` computes the
path-derived `crate_root_id` once per distinct definition file and the candidate
filters (`definition_crate_root`, trait-dispatch confinement) read it from that
table. Values are exactly `crate_root_id`, and the aux-helper remap (#475) still
wins (pinned by `precomputed_crate_roots_match_crate_root_id_for_every_layout`).

| Workload | Ir before | Ir after | Δ Ir | Allocs before | Allocs after | Δ allocs | Δ bytes | graph_sha256 |
|---|---|---|---|---|---|---|---|---|
| ripgrep | 9,634,342,476 | 8,894,684,263 | −7.68% | 6,497,195 | 3,799,639 | −41.5% | −3.2% | unchanged (`4c6beaff…00f3`) |
| serde_json | 3,444,763,750 | 3,441,390,888 | −0.10% | 1,630,988 | 1,589,387 | −2.6% | −0.2% | unchanged (`156da411…5a42`) |

serde_json makes few qualified-path calls (the filter that re-derived roots), so
it barely moves; the gain scales with `Path`/trait-dispatch call sites times
same-named candidates. Peak heap is unchanged on both.

`DefinitionIndex::candidates` falls from 9.85% to 2.20% inclusive of the ripgrep
scan; `crate_root_id` calls drop from 211,418 under the candidate filters to the
~100 table builds (one per distinct definition file).

## Baseline: repeated `prev_sibling` attribute walks (trunk `f6c16e8`)

Same harness, re-measured on trunk `f6c16e8` (after #527 and later trunk work).

| Workload | Records | Ir | DHAT total allocs | DHAT total bytes | graph_sha256 |
|---|---|---|---|---|---|
| ripgrep | 47,427 | 9,198,712,508 | 3,800,152 | 1,865,842,308 | `4c6beaff…00f3` |
| serde_json | 11,864 | 3,553,685,579 | | | `156da411…5a42` |

Where the cost goes now (ripgrep, inclusive Ir): `tree_sitter::Node::prev_sibling`
is 6.49% (95,382 calls, ~6,200 Ir each). 60% of that is `ts_node_parent`, which
re-finds the parent by descending from the tree root on every call; the rest
rescans the parent's children. The callers are the Rust extractor's
attribute/doc readers, each walking the same run of attributes and comments
above an item: `add_symbol` (inlined readers) 2.75%, `own_cfg_gates` 1.34%
(re-run on every ancestor of every symbol), `symbol_doc` 0.91%, `symbol_role`
0.89%, `has_test_attribute` 0.58%. A symbol with k doc/attribute lines pays
k+1 `prev_sibling` calls per reader, about five readers per symbol.

## After: one attribute run per item, ancestor cfg gates cached per file

Same harness, same machine and session. `leading_attribute_run` walks the
attribute/comment run above an item once (still a `prev_sibling` chain, so the
sequence is unchanged), and every reader takes that run as a slice:
`add_symbol` computes it once for doc, visibility, route, deprecation, entry
point, role and cfg; `extract_function` shares it with `has_test_attribute`;
`extract_module` with its role, `#[cfg(test)]`, `#[path]` and gate readers. The
per-ancestor `own_cfg_gates` that every symbol's gate chain re-read is cached
by Tree-sitter node id for the file (a pure function of the AST).

| Workload | Ir before | Ir after | Δ Ir | Allocs before | Allocs after | Δ allocs | graph_sha256 |
|---|---|---|---|---|---|---|---|
| ripgrep | 9,198,712,508 | 8,639,024,483 | −6.08% | 3,800,152 | 3,800,221 | +0.002% | unchanged (`4c6beaff…00f3`) |
| serde_json | 3,553,685,579 | 3,242,251,752 | −8.76% | | | | unchanged (`156da411…5a42`) |

`prev_sibling` falls from 95,382 calls (6.49% inclusive) to 14,855 calls
(1.10%) on ripgrep; DHAT bytes 1,865,842,308 → 1,866,021,941 (+0.01%), peak
heap unchanged (447.65 MB).

Tried and dropped: a `TreeCursor` seeking to the item and stepping
`goto_previous_sibling` changed the output (tree-sitter 0.26's
`ts_tree_cursor_child_iterator_previous` stops when the child index is 255
mod 256, truncating a long ripgrep doc block; fixed upstream in 0.27). A forward
cursor pass over the parent's children to find the run was +18% Ir: it is
O(index) at ~300 Ir per child.

## `eg scan-history`: baseline (trunk `0312b0a`)

`scripts/perf/scan-callgrind.sh <repo> --history 10 [--dhat] [--strace]`
profiles `eg scan-history <repo> --max-commits 10` over the same pinned
workloads (the 10 commits ending at the pinned HEAD). `--strace` runs it once
under `strace -f -c` and reports the syscall total and the number of child
processes (every one a read-only `git` plumbing command). The graph hash uses
the same four masked stamps.

| Workload | Records | Ir | DHAT allocs | DHAT bytes | Peak heap | Syscalls | Child processes | graph_sha256 |
|---|---|---|---|---|---|---|---|---|
| ripgrep ×10 | 475,221 | 108,478,933,681 | 53,316,101 | 25,633,721,438 | 495,599,783 | 594,784 | 1,114 | `9f34f77e…179d` |
| serde_json ×10 | 122,914 | 38,708,906,689 | | | | 289,917 | 778 | `5ae6843b…fc8` |

Where the cost goes (ripgrep ×10, inclusive Ir): `replay_commit` 66.8%, of
which `scan_source_text_records` (per-file Tree-sitter extraction) is 57.3%;
JSONL spill serialization ~13%, `redact_code_graph` 5.5%,
`cross_file_call_records` 5.0%. Every commit re-reads (`git show`) and
re-extracts every indexed source in its tree, though only a few files change
per commit: ripgrep's tree has 105 `.rs` files, so ten commits run ~1,050
extractions and ~1,050 `git show` processes for a few dozen changed blobs.

## `eg scan-history`: after: reuse an unchanged blob's extraction

Same harness, same machine and session. `list_commit_tree` keeps each source's
blob OID, and the replay keeps a `ReplayMemo` of the previous tree's
extractions keyed by path. A source whose path and blob OID match the previous
commit's reuses that extraction (records and cross-file facts, cloned and then
stamped with this commit's temporal provenance), so it is neither read with
`git show` nor re-parsed. Extraction is a pure function of path, blob bytes and
repository ID, all fixed by the key within one replay. The memo advances with
each tree and keeps only that tree's paths.

| Workload | Ir before | Ir after | Δ Ir | Allocs before | Allocs after | Δ allocs | Child processes | Syscalls | graph_sha256 |
|---|---|---|---|---|---|---|---|---|---|
| ripgrep ×10 | 108,478,933,681 | 54,903,144,577 | −49.39% | 53,316,101 | 32,530,841 | −38.99% | 1,114 → 176 | 594,784 → 342,522 (−42.4%) | unchanged (`9f34f77e…179d`) |
| serde_json ×10 | 38,708,906,689 | 19,892,166,063 | −48.61% | | | | 778 → 132 | 289,917 → 117,618 (−59.4%) | unchanged (`5ae6843b…fc8`) |

DHAT bytes on ripgrep fall 25,633,721,438 → 18,935,874,269 (−26.1%). Peak heap
rises 495,599,783 → 585,842,741 bytes (+18.2%): the memo holds one tree's
extractions alongside the commit being replayed, so peak memory still tracks
one tree (issue #519), not history depth.
`scan_source_text_records` falls from 57.3% to 15.1% of inclusive Ir; the
largest remaining costs are JSONL serialization (13.6%), `redact_code_graph`
(10.9%) and `cross_file_call_records` (9.2%), all still paid per record or per
commit.

## `eg scan-history`: baseline before stamping the producer by byte splice

Trunk `2beb32c`, same harness and pinned corpora, release build with line
tables. `write_repository_history_jsonl` writes each commit's redacted records
to an unstamped spill file, then re-reads every line, parses it back into a
`GraphRecord`, sets the replay-wide producer and serializes it again before
the external sort. Per record that is two serializations and one parse.

| Workload | Records | Ir | DHAT allocs | DHAT bytes | Peak heap | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep ×10 | 475,221 | 54,991,864,566 | 32,530,372 | 18,935,875,434 | 585,842,728 | `9f34f77e…179d` |
| serde_json ×10 | 122,914 | 19,906,761,431 | | | | `5ae6843b…fc8` |

Where the cost goes (ripgrep ×10, inclusive Ir): `GraphRecord::serialize`
25.1% (both passes), the pass-2 `serde_json::from_str` parse 16.9%,
`replay_commit` 34.4% (of which Tree-sitter extraction 15.4%). Top self cost
is `serde_json::ser::format_escaped_str_contents` at 14.6%.

## `eg scan-history`: after: splice the producer into each spilled line

Same harness, machine and session. Pass 1 now clears any producer before
spilling (pass 2 replaced it anyway), so every spilled line is the unstamped
form. `producer` is the last field of every `GraphRecord` variant and is
skipped when `None`, so the stamped serialization is the unstamped object with
`,"producer":<producer JSON>` inserted before the closing brace.
`append_producer_json` does exactly that with the producer serialized once per
replay; no line is parsed. A unit test pins the splice equal to serde for every
variant (including the flattened user-context fields and a stale producer),
and `history_streaming` still pins streamed bytes equal to the in-memory
replay.

| Workload | Ir before | Ir after | Δ Ir | Allocs before | Allocs after | Δ allocs | graph |
|---|---|---|---|---|---|---|---|
| ripgrep ×10 | 54,991,864,566 | 36,721,474,085 | −33.22% | 32,530,372 | 18,705,463 | −42.50% | byte-identical (`cmp`, unmasked) |
| serde_json ×10 | 19,906,761,431 | 14,769,663,855 | −25.81% | | | | byte-identical (`cmp`, unmasked) |

DHAT bytes on ripgrep fall 18,935,875,434 → 16,482,705,573 (−12.96%); peak
heap is unchanged (585,842,728 → 585,842,692 bytes): pass 2 holds one line at
a time either way.

After this change (ripgrep ×10, inclusive Ir): `replay_commit` 51.5%
(Tree-sitter extraction 23.1%), the one remaining serialization 17.4%, and
`redact_code_graph` 16.5%, which re-redacts every unchanged memoized record on
every commit.

## `eg scan-history`: baseline before memoizing redaction across commits

Trunk `f45b914`, same harness (`--history 10`), fresh container. After #548
the replay re-runs every secret detector on every node text of every commit,
although `ReplayMemo` re-emits an unchanged file's nodes, texts included,
verbatim from the previous commit.

| Workload | Records | Ir | DHAT allocs | DHAT bytes | Peak heap | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep ×10 | 475,221 | 36,727,346,846 | 18,705,853 | 16,482,717,278 | 585,842,763 | `9f34f77e…179d` |
| serde_json ×10 | 122,914 | 14,790,758,465 | | | | `5ae6843b…6fc8` |

Where the cost goes (ripgrep ×10, inclusive Ir): `replay_commit` 51.5%
(Tree-sitter extraction 21.4%), `GraphRecord::serialize` 17.4%,
`redact_code_graph` 16.5% (almost all `detect_secret_span`),
`cross_file_call_records` 14.6%.

## `eg scan-history`: after: memoize redaction across consecutive commits

Same harness, machine and session. `redact_code_text` is a pure function of
its input, so `RedactionMemo` keeps each node text's outcome (clean, or the
redacted text plus per-class counts) keyed by the full raw text, never a
hash. `write_repository_history_jsonl` redacts each commit batch through
`redact_code_graph_memoized`, which after each batch keeps only the texts
that batch used, so the memo holds about two commits'
texts and memory stays bounded as #519 requires. The per-commit redaction
diagnostics are still built from per-node counts, so they are unchanged. A
test (`memoized_code_graph_redaction_matches_plain_redaction`) pins memoized
batches byte-equal to plain `redact_code_graph`, including a secret that left
the memo and came back.

| Workload | Ir before | Ir after | Δ Ir | Allocs before | Allocs after | Δ allocs | graph |
|---|---|---|---|---|---|---|---|
| ripgrep ×10 | 36,727,346,846 | 31,672,152,199 | −13.76% | 18,705,853 | 18,453,038 | −1.35% | masked sha identical |
| serde_json ×10 | 14,790,758,465 | 12,619,156,377 | −14.68% | | | | masked sha identical |

DHAT bytes on ripgrep 16,482,717,278 → 16,462,945,232 (−0.12%); peak heap
585,842,763 → 590,476,426 (+0.79%, the memo's two generations of texts).
`redact_code_graph` falls from 16.5% to 3.7% of ripgrep Ir; what remains is
mostly SipHash over the memo keys plus the detectors on the commit's changed
texts.

## `eg scan-history`: baseline before reusing cross-file records on source-free commits

Trunk `deb46ea`, same harness (`--history 10`), fresh container. Every
replayed commit reruns the tree-wide cross-file passes (CALLS, IMPLEMENTS,
macros) over the whole tree's facts, even when the commit touched no source
file at all (docs, CI, `Cargo.lock`). In the last 200 commits, 87 of
ripgrep's, 79 of serde_json's and 92 of egregore's change no indexed source
file; in the ripgrep ×10 window it is 6 of 10, in serde_json ×10 2 of 10.

| Workload | Records | Ir | DHAT allocs | DHAT bytes | Peak heap | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep ×10 | 475,221 | 31,652,631,417 | 18,453,090 | 16,462,984,865 | 590,476,406 | `9f34f77e…179d` |
| serde_json ×10 | 122,914 | 12,616,830,713 | | | | `5ae6843b…6fc8` |

Where the cost goes (ripgrep ×10, inclusive Ir): `replay_commit` 59.6%
(Tree-sitter extraction 26.7%), `GraphRecord::serialize` 20.1%,
`cross_file_call_records` 16.9% (`DefinitionIndex::candidates` 6.1%,
`record_candidate_edge` 3.9%, `DefinitionIndex::build` 3.4%,
`cross_file_construct_records` 2.7%), `label_same_file_call_resolutions`
5.0%, `redact_code_graph` 3.3%.

## `eg scan-history`: after: reuse cross-file records on source-free commits

Same harness, machine and session. The CALLS, IMPLEMENTS and macro passes
read only the repository ID and the per-file facts, and the facts are a pure
function of the tree's `(path, blob OID)` pairs, which `ReplayMemo` already
tracks. `ReplayMemo::cross_file` keeps the previous tree's unstamped
cross-file records; `replay_commit_sources` clears it whenever any source
path or OID differs from the previous tree (a changed or added blob, or a
path left over, i.e. a deletion), so a commit that touches no source file
re-stamps the kept records with its own temporal provenance instead of
re-resolving every call. A test
(`source_free_commits_restamp_cross_file_calls_and_deletions_recompute_them`)
pins docs-only commits, a pure deletion and a restore; it fails if the
leftover-path check is dropped.

| Workload | Source-free commits | Ir before | Ir after | Δ Ir | graph |
|---|---|---|---|---|---|
| ripgrep ×10 | 6 / 10 | 31,652,631,417 | 28,614,888,753 | −9.60% | masked sha identical, masked file byte-identical |
| ripgrep ×30 | 15 / 30 | 80,811,319,275 | 73,419,569,066 | −9.15% | masked sha identical, masked file byte-identical |
| serde_json ×10 | 2 / 10 | 12,616,830,713 | 12,179,871,793 | −3.46% | masked sha identical, masked file byte-identical |

DHAT on ripgrep ×10: allocs 18,453,090 → 17,239,755 (−6.58%), bytes
16,462,984,865 → 15,094,138,799 (−8.31%), peak heap 590,476,406 →
696,391,838 (+17.9%): the memo holds one tree's cross-file records (about
28k CALLS edges at ripgrep HEAD) next to the commit being replayed. It is
still bounded by one tree, as #519 requires.

## `eg scan`: baseline before gating secret detection on one anchor pass

Trunk `b474492`, same harness (plain `eg scan`), fresh container. Every
code-graph text field (`summary`, `signature`, `doc`) goes through
`redaction::detect_secret_span`, which runs eight detectors in priority order.
Between them they make about 30 full-text substring searches (5 SSH markers,
7 database schemes, 2 cloud prefixes, `whsec_`, `eyJ` and 4 cookie prefixes,
9 token prefixes and `bearer `) and two whole-text ASCII-lowercase copies, on
every field, although almost no source text contains any of those anchors.

| Workload | Records | Ir | DHAT allocs | DHAT bytes | Peak heap | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep | 47,427 | 8,815,119,170 | 4,085,267 | 1,904,021,085 | 445,522,864 | `eb2a7daf…b937` |
| serde_json | 11,864 | 3,182,740,760 | | | | `48f5b000…bfc2` |

Where the cost goes (ripgrep, inclusive Ir): Rust extraction walk 90.5%
(Tree-sitter parse 22.8%, `collect_call_sites` 23.3%, `scan_body_binders`
15.1%, `emit_reference_edges` 7.6%, `reference_text` 4.4%,
`syntax_depth_exceeds` 3.4%), `redact_code_graph` 6.82% of which
`detect_secret_span` 6.79% (14,411 calls; 80% of it inlined `str::find`
searching), `Graph::to_jsonl` 6.8%, `cross_file_call_records` 6.5%.
serde_json: `detect_secret_span` 8.26%.

## `eg scan`: after: gate secret detection on one anchor pass

Same harness, machine and session. `redaction::secret_anchors` walks the
bytes of a text once and sets one bit per detector whose anchor occurs: SSH
`-----BEGIN `, database `://`, cloud `AKIA`/`ASIA`, webhook `whsec_`, session
`eyJ`/`session`/`sid=`, API token (the nine prefixes, or `bearer ` in any
ASCII case), email `@`, env `=`. Each anchor is a substring every match of
its detector contains, so `detect_secret_span` and `detect_secret` skip only
detectors that would have returned `None`; the priority order and every
detector body are unchanged. A test
(`gated_detection_matches_ungated_detection`) compares both gated detectors
with the ungated chain over every fragment pair and 20,000 generated texts;
dropping the `sid=` anchor makes it fail.

| Workload | Ir before | Ir after | Δ Ir | graph |
|---|---|---|---|---|
| ripgrep | 8,815,119,170 | 8,310,916,738 | −5.72% | masked sha identical, masked file byte-identical |
| serde_json | 3,182,740,760 | 2,971,371,870 | −6.64% | masked sha identical, masked file byte-identical |

`detect_secret_span` on ripgrep: 598,382,081 → 138,557,156 Ir (−76.8%; 6.79%
→ 1.67% of the run). What remains is the anchor pass plus the email and env
detectors, which run on almost every text because source code is full of `=`.
DHAT on ripgrep: allocs 4,085,267 → 4,053,708 (−0.77%, the two lowercase
copies per text), bytes 1,904,021,085 → 1,897,152,736, peak heap unchanged.

## `eg scan`: re-measured after merging trunk `8e51b18`

Trunk `8e51b18` (#620) changed `detect_secret_span` to run every detector and
return the earliest match, and added HTTP header and URL-query credentials to
`api_token`. That raised the cost of detection on trunk (ripgrep
`detect_secret_span` 9.44% of Ir). The anchor pass gains three `api_token`
anchors for the new forms (`api-key`, `-token`, `authorization` in any ASCII
case, and `?`/`&` directly followed by a credential query key). Same harness,
machine and session:

| Workload | Ir trunk `8e51b18` | Ir merged | Δ Ir | graph |
|---|---|---|---|---|
| ripgrep | 9,097,196,871 | 8,312,102,058 | −8.63% | masked file byte-identical |
| serde_json | 3,300,574,408 | 2,969,903,280 | −10.02% | masked file byte-identical |

`detect_secret_span` on ripgrep: 858,981,889 → 139,859,042 Ir (−83.7%).

## `eg scan`: baseline before keying the same-file reference pass (trunk `9912849`)

Same harness (`scripts/perf/scan-callgrind.sh <repo> [--dhat]`), plain scan,
re-measured on trunk `9912849`.

| Workload | Records | Ir | DHAT total allocs | DHAT total bytes | Peak heap | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep | 47,427 | 9,183,301,378 | 4,101,141 | 1,907,621,756 | 445,522,862 | `eb2a7daf…b937` |
| serde_json | 11,864 | 3,319,345,934 | | | | `48f5b000…bfbc2` |

Where the cost goes (ripgrep, inclusive Ir): Rust extraction walk 87%
(Tree-sitter parse 21.9%, `collect_excluded_ranges` via `reference_text`
4.3%, `collect_call_sites` 4.1%, `scan_body_binders` 2.8%), `redact_code_graph`
9.4% (before #615 merged), `common::emit_reference_edges` **8.17%** (750,561,702 Ir,
almost all of it inlined self cost: identifier-run splitting, SipHash probes
of the body's token set), `Graph::to_jsonl` 6.6%, `cross_file_call_records`
6.3%. `emit_reference_edges` still probes every (body, definition) pair of a
file, about 1.35 M pairs here, and re-splits each path-qualified definition
name into identifier runs once per pair.

## `eg scan`: after: key the same-file reference pass by first identifier run

Same harness, machine and session. `DefinitionKeys` splits each definition
name into identifier runs once per file and indexes the definitions by their
first run. A definition can only match a body whose token set holds every one
of its runs, so a body probes only the definitions keyed by its own tokens
(or, when it has more distinct tokens than the file has definitions, filters
the definitions by key), in ascending `definitions` order, so edges are pushed
in exactly the order of the full scan. Names with no identifier run (empty,
symbol-only, non-ASCII-only) are always probed. A test
(`keyed_reference_edges_match_the_unkeyed_scan`) checks record-for-record,
push-order equality against the full scan on 600 random files.

| Workload | Ir before | Ir after | Δ Ir | graph_sha256 |
|---|---|---|---|---|
| ripgrep | 9,183,301,378 | 8,609,025,327 | −6.25% | unchanged (`eb2a7daf…b937`) |
| serde_json | 3,319,345,934 | 3,236,718,304 | −2.49% | unchanged (`48f5b000…bfbc2`) |

`emit_reference_edges` falls from 750,561,702 Ir (8.17%) to 167,642,918
(1.95%) on ripgrep. DHAT on ripgrep: allocs 4,101,141 → 4,115,320 (+0.35%,
one candidate list per body), bytes 1,907,621,756 → 1,909,275,834 (+0.09%),
peak heap unchanged. A native `eg scan` of this repository (Rust, Python, Go
and TypeScript files, 628,138 records) gives the same masked digest before
and after.

## `eg scan`: per-node Tree-sitter cursor allocations (baseline, trunk `0463701`)

Same harness (`scripts/perf/scan-callgrind.sh <repo> --dhat`), release build
with line tables. DHAT attributes 1,121,999 of ripgrep's 4,053,827 allocations
(27.7%, and 15.3% of bytes) to `tree_sitter::Node::walk`: recursive body walks
(`common::collect_excluded_ranges`, `rust::control_flow_complexity`,
`RustExtractor::collect_call_sites`, `RustExtractor::scan_body_binders`,
`RustExtractor::walk_children`) create a fresh cursor, whose stack is a heap
allocation, for every node they visit. `collect_call_sites` and
`scan_body_binders` also collect each node's children into a `Vec`.

| Workload | Ir | allocs (blocks) | bytes | peak heap | masked graph sha256 |
|---|---|---|---|---|---|
| ripgrep | 8,409,385,673 | 4,053,827 | 1,897,271,880 | 445,522,868 | `eb2a7daf…5d03b937` |
| serde_json | 2,990,911,781 | 1,580,223 | 571,237,904 | 116,380,749 | `48f5b000…2aabfbc2` |

### After: thread one cursor through the recursive body walks

`common::for_each_child` visits a node's children (all, or named only, in
exactly `Node::children` / `Node::named_children` order) by moving one cursor
down and back up, so a recursive walk allocates one cursor per walk instead of
one per node. `collect_excluded_ranges`, `collect_call_sites` and
`scan_body_binders` thread one cursor through their recursion (and drop the
per-node child `Vec`); `control_flow_complexity` reuses one cursor for its
explicit stack. `RustExtractor::walk_children` (4.5% of allocations) is left
alone: its recursion runs through every `extract_*` method. A test
(`one_cursor_walk_matches_the_child_iterators`) compares the one-cursor
preorder with the iterator preorder for all four grammars.

| Workload | allocs before | allocs after | Δ allocs | Δ bytes | Δ Ir | graph |
|---|---|---|---|---|---|---|
| ripgrep | 4,053,827 | 3,008,094 | −25.80% | −12.10% (1,667,683,074) | −3.27% (8,134,336,720) | masked sha identical |
| serde_json | 1,580,223 | 1,183,342 | −25.12% | −15.35% (483,557,882) | −3.45% (2,887,710,310) | masked sha identical |

Peak heap is unchanged (445,522,867 / 116,380,748 bytes).

Re-measured after merging trunk `256854e` (which includes #626), same harness
and session, ripgrep:

| Counter | trunk `256854e` | merged | Δ |
|---|---|---|---|
| DHAT allocations | 4,068,026 | 3,022,283 | −25.71% |
| DHAT bytes | 1,898,926,976 | 1,669,347,932 | −12.09% |
| callgrind Ir | 7,814,406,993 | 7,547,946,068 | −3.41% |

Masked graph sha256 identical (`eb2a7daf…5d03b937`).

## `eg scan`: secret-anchor gate on Python (baseline, trunk `3523f0c`)

First Python reference workload: pydantic `779f9c0` (3,166 `.py` files,
226k lines; the repository also carries a Rust crate and a vendored SDK
benchmark corpus). Secret redaction (`redact_code_graph` →
`detect_secret_span`) is **14.5%** of all instructions here, against 1.9% on
ripgrep and 8.0% on zod. `secret_anchors` alone is 5.0% (about 70 `Ir` per
text byte over 22 MB of node text), and the detectors it lets through cost
the other 9.5%: its anchors are true for most Python text. `=` fires the env
detector on 77% of text bytes (every `x = 1`), `@` fires the email detector
on 26% (every decorator), `://` fires the database-URL detector on 18% (every
`https://` docstring link), and `session` the session-cookie detector on 7%.

| Workload | Ir | detect_secret_span (incl.) | secret_anchors (incl.) | masked graph sha256 |
|---|---|---|---|---|
| pydantic | 31,856,308,463 | 4,625,200,136 (14.52%) | 1,584,382,853 (4.97%) | `c31db874…49baa08d` |
| zod | 8,708,003,904 | 696,166,469 (7.99%) | 329,073,045 (3.78%) | `0e7351f8…06ccea5a` |
| ripgrep | 7,548,726,540 | 139,727,969 (1.85%) | 100,890,819 (1.34%) | `eb2a7daf…5d03b937` |
| serde_json | 2,804,767,245 | 61,652,414 (2.20%) | 42,324,164 (1.51%) | `48f5b000…2aabfbc2` |

### After: tighter anchors, found from `memchr` pivots

Each anchor is now a tighter necessary condition, still checked against every
detector by the gated/ungated equivalence tests: an `=` directly after an
env-key byte (`[A-Z0-9_]`), an `@` directly after a username byte, a `://`
directly after a database scheme name, `session=`/`sessionid=`/`sid=` rather
than any `session`. The API-token detector is gated per part (prefix, bearer,
HTTP credential): `sk_` also ends `task_`, and used to run the header and
query search too. The anchors are found from `memchr`-located pivot bytes
instead of a branch per byte, and the env and email detectors find `=` and
`@` with `memchr` instead of decoding every `char`. A test
(`pivoted_anchors_match_the_plain_specification`) compares the pivoted pass
with a plain substring specification of every bit.

| Workload | Ir before | Ir after | Δ Ir | detect_secret_span after (incl.) | graph |
|---|---|---|---|---|---|
| pydantic | 31,856,308,463 | 28,792,522,924 | −9.62% | 1,578,771,696 (5.48%; was 4,625,200,136) | masked sha identical |
| zod | 8,708,003,904 | 8,164,264,299 | −6.24% | 149,680,655 (1.83%; was 696,166,469) | masked sha identical |
| ripgrep | 7,548,726,540 | 7,467,614,956 | −1.07% | | masked sha identical |
| serde_json | 2,804,767,245 | 2,767,820,738 | −1.32% | | masked sha identical |

Left on pydantic: `secret_anchors` itself is 2.5% (dense `_`, `=` and `-`
hits in snake-case Python), and the env and email detectors still run over
the large File-node texts that hold one real anchor (an `X_Y=` or `a@b`
somewhere in the file).

## Go: comment and literal exclusion in the same-file reference pass (2026-12-20)

First Go profile: `eg scan` over caddy (`caddyserver/caddy` `e3716ae1`, 429
`.go` files, 140k lines), trunk `3098485`, release build with line tables.
Parsing is about half of all instructions (inherent). The largest piece of
extraction that is not parsing is `common::reference_text`: **10.5%** of all
instructions on caddy (4.0% on ripgrep). Every function and method body is
walked node by node, punctuation included, only to find the few comment and
string/rune literal nodes whose text the reference pass must blank out.

### Before (trunk `3098485`)

| Workload | Ir | allocs (DHAT blocks) | reference_text (incl.) | masked graph sha256 |
|---|---|---|---|---|
| caddy (Go) | 7,907,941,178 | 2,317,743 | 829,544,573 (10.49%) | `229754c0…36abf` |
| ripgrep (Rust) | 7,474,424,186 | | 300,894,644 (4.03%) | `eb2a7daf…5d03b937` |

### After: excluded nodes found from trigger bytes

Every Go and Rust excluded node holds a trigger byte: comments start with
`/`, string literals contain `"` (or `` ` `` for Go raw strings), and rune or
char literals `'`. `reference_text_by_trigger` scans the body's bytes for
those, and per trigger not already inside a found range descends from the
body to that byte with one cursor (`goto_first_child_for_byte`), stopping at
the first excluded node on the way down: the same outermost node the walk
finds, in the same order. A body with a syntax error keeps the full walk.
Python and TypeScript keep the walk: their excluded nodes (`string_content`,
`string_fragment`) hold no quote byte of their own. Tests
`triggered_reference_text_matches_the_walk_in_go` and `…_in_rust` compare
ranges and text at every node of the samples and every function of two
large source files, and check the trigger contract on every excluded node.

| Workload | Ir before | Ir after | Δ Ir | reference text (incl.) after | graph |
|---|---|---|---|---|---|
| caddy (Go) | 7,907,941,178 | 7,382,056,763 | −6.65% | 273,152,926 (3.70%; was 829,544,573) | masked sha identical |
| ripgrep (Rust) | 7,474,424,186 | 7,221,423,757 | −3.38% | 63,057,043 (0.87%; was 300,894,644) | masked sha identical |

DHAT on caddy: 2,317,743 → 2,315,300 blocks (flat; the walk already shared
one cursor). A self-scan of this repository is also masked-sha identical.

## `eg scan`: TypeScript workload (zod), baseline before pruning the depth probe

Trunk 26523ac, same harness, with a third reference workload: zod
(`colinhacks/zod` at `e3309646`, 515 TypeScript source files, about 103k
lines), the first TypeScript profile in this log. Release `eg` built with
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`.

| Workload | Records | Ir | DHAT total allocs | DHAT total bytes | Peak heap | graph_sha256 |
|---|---|---|---|---|---|---|
| zod | 27,355 | 8,792,802,076 | 3,199,516 | 1,234,299,201 | 261,169,284 | `0e7351f8…ea5a` |
| ripgrep | 47,427 | 7,810,425,383 | 4,068,038 | 1,898,932,314 | 445,522,865 | `eb2a7daf…b937` |
| serde_json | 11,864 | 2,901,357,265 | 1,588,155 | 573,037,094 | 116,380,746 | `48f5b000…bfbc2` |

Where the cost goes (zod, inclusive Ir): TypeScript extraction 78.3%, of
which Tree-sitter parsing is most (`ts_parser_parse` and the lexer and stack
under it), the extractor walk 17.2% and the stack-budget depth probe
`common::syntax_depth_exceeds` **7.33%** (644,910,357 Ir over 515 calls, about
1.25 M Ir per file); `redact_code_graph` 7.97%, `Graph::to_jsonl` 4.62%,
`collect_excluded_ranges` via `reference_text` 4.4%. The depth probe walks
every visible node of every file's tree with a cursor, punctuation tokens
included, only to learn whether any node sits more than 96 levels deep; the
deepest zod file is nowhere near that.

## `eg scan`: after: prune the depth probe by descendant count

Same harness, machine and session. `syntax_depth_exceeds` descends into a
node only when its depth plus the number of visible nodes below it (Tree-sitter
keeps that count per subtree; `Node::descendant_count` reads it in O(1))
exceeds the limit: a chain `k` levels below a node holds `k` distinct visible
nodes, so a smaller subtree cannot reach past the limit, and the cursor visits
exactly the visible nodes the count counts. A test
(`pruned_depth_probe_matches_the_full_walk`) checks the pruned probe against
the full walk on every deep shape of every language and on real Rust,
TypeScript, Python and Go sources, rooted at every node.

| Workload | Ir before | Ir after | Δ Ir | DHAT allocs before → after | graph_sha256 |
|---|---|---|---|---|---|
| zod | 8,792,802,076 | 8,234,948,301 | **−6.34%** | 3,199,516 → 3,199,041 | unchanged (`0e7351f8…ea5a`) |
| ripgrep | 7,810,425,383 | 7,558,458,660 | −3.23% | 4,068,038 → 4,067,945 | unchanged (`eb2a7daf…b937`) |
| serde_json | 2,901,357,265 | 2,811,230,996 | −3.11% | 1,588,155 → 1,588,072 | unchanged (`48f5b000…bfbc2`) |

`syntax_depth_exceeds` falls from 644,910,357 Ir (7.33%) to 79,012,500
(0.96%) on zod. Allocations and peak heap are unchanged (the probe never
allocated beyond its cursor). A native `eg scan` of this repository (Rust,
Python, Go and TypeScript, 640,082 records) gives the same masked digest
before and after.

## `eg scan-history`: every tree's cross-file facts cloned at every commit (2026-12-21)

`eg scan-history --max-commits 10`, trunk `b8b8fd9`, release build with line
tables, harness `scripts/perf/scan-callgrind.sh <repo> --history 10 --dhat`.
Both replay pipelines (the unit-cached `history::native` replay and the full
`replay_commit_sources` path) build the commit's `facts_by_file` map by
cloning the memoized `FileFacts` of **every** source in the tree, then drop
the whole map at the end of the commit, although only the files whose blob
changed have new facts. Clone plus drop of `FileFacts`:

### Before (trunk `b8b8fd9`)

| Workload | Ir | allocs (DHAT blocks) | bytes | `FileFacts` clone + drop (Ir) | clone allocs | masked graph sha256 |
|---|---|---|---|---|---|---|
| ripgrep x10 (Rust) | 13,448,386,921 | 7,307,213 | 2,699,085,233 | 417M + 332M (5.55%) | 1,450,812 (19.9%) | `5c79857b…c6afd9` |
| serde_json x10 (Rust) | 7,907,208,342 | 4,880,170 | 1,266,300,708 | 564M + 426M (12.5%) | 1,965,883 (40.3%) | `9d743a48…c72299` |
| caddy x10 (Go) | 10,678,503,034 | 4,170,664 | 1,782,058,658 | 0 (Go files carry no cross-file facts) | 0 | `c38f971e…d57d24a` |

The replay runs its unit rebuilds on worker threads, so callgrind's total
moves by up to ~0.4% between identical runs (ripgrep x10 measured
13,504,236,296 and 13,448,386,921 on the same binary); DHAT block counts are
the stable gate here.

### After: the tree's facts live in the replay memo

`ReplayMemo::facts` holds the current tree's non-empty `FileFacts` by path,
and `advance_source_memo` keeps it in step with the source memo: a reused
`(path, blob OID)` keeps its entry, a freshly extracted blob replaces or
removes it, and a path the tree no longer has drops it. Both replay
pipelines read that map instead of cloning a fresh one per commit, and
`BlobExtraction::Extracted` now holds the records alone, so no stale copy of
the facts is left to read. Test
`history::replay_memo_facts_tests::memo_facts_match_a_fresh_extraction_of_every_tree`
compares the map with a from-scratch extraction of every tree across
modifies, deletes, adds, a blob that loses its facts, a blob that stops
being UTF-8, a revert and a source-free commit (mutation-checked: dropping
either removal fails it).

| Workload | allocs before | allocs after | Δ allocs | Ir before | Ir after | Δ Ir | peak heap | graph |
|---|---|---|---|---|---|---|---|---|
| ripgrep x10 (Rust) | 7,307,213 | 6,024,075 | **−17.56%** | 13,448,386,921 | 12,916,009,358 | −3.96% | 457.7 → 448.9 MB | masked sha identical |
| serde_json x10 (Rust) | 4,880,170 | 4,431,587 | −9.19% | 7,907,208,342 | 7,712,850,104 | −2.46% | 139.4 → 136.5 MB | masked sha identical |
| caddy x10 (Go) | 4,170,664 | 4,170,230 | −0.01% | 10,678,503,034 | 10,664,340,103 | −0.13% | 280.0 → 279.8 MB | masked sha identical |

serde_json keeps most of its `FileFacts` clones (32% of its remaining
blocks): `cross_file::apply_crate_root_remap` clones the **whole** facts map
to rewrite the crate root of a few auxiliary-target helper files, and it runs
once per tree-wide pass (`IncrementalCallResolver::resolve_with` and the
IMPLEMENTS, macro, construct/route passes). serde_json has such helpers
(`tests/`), ripgrep has none. Rewriting only the remapped files is the next
candidate.

## `eg scan`: baseline before sharing one call resolution per scan (2026-12-22)

Trunk `dfff906`, same harness, release `eg` built with
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`.

| Workload | Records | Ir | DHAT total allocs | DHAT total bytes | Peak heap | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep (Rust) | 47,427 | 6,968,682,939 | 3,019,972 | 1,666,682,811 | 445,522,893 | `eb2a7daf…b937` |
| serde_json (Rust) | 11,864 | 2,572,179,042 | 1,190,261 | 484,387,477 | 116,380,774 | `48f5b000…bfbc2` |
| caddy (Go) | 25,114 | 6,880,335,015 | 2,315,151 | 1,032,679,766 | 247,919,851 | `229754c0…6abf` |
| zod (TypeScript) | 27,355 | 7,597,332,742 | 2,871,263 | 1,143,172,827 | 261,169,312 | `0e7351f8…ea5a` |

A scan resolves every call site of the tree twice. `cross_file_call_records`
builds the repo-wide `DefinitionIndex`, resolves each file and merges the
per-file maps, then drops the merged same-file statuses;
`label_same_file_call_resolutions` rebuilds the same index from the same facts
and resolves and merges every file again to get exactly those statuses.
Separately, `apply_crate_root_remap` clones every file's facts on each of the
passes that need auxiliary-helper roots, including the CONSTRUCTS and route
passes, which are handed facts the call pass has already remapped.

| Share of the scan | ripgrep | serde_json |
|---|---|---|
| `label_same_file_call_resolutions`, Ir (inclusive) | 385,953,147 (5.54%) | 73,033,262 (2.84%) |
| `label_same_file_call_resolutions`, allocs | 323,478 (10.71%) | 85,834 (7.21%) |
| `apply_crate_root_remap`, Ir (inclusive) | 0 (no helper to remap) | 60,158,196 (2.34%) |
| `apply_crate_root_remap`, allocs | 0 | 225,905 (18.98%) |

caddy and zod record no Rust call facts, so neither pass runs there; they are
the controls.

## `eg scan`: after: one call resolution and one helper remap per scan

Same harness, machine and session. `cross_file_call_records_with_same_file`
returns the CALLS records and the same-file statuses of one walk, and the scan
stamps those statuses instead of resolving the tree again.
`apply_crate_root_remap` borrows the facts when they already carry the remap,
so the CONSTRUCTS and route passes no longer re-clone what the call pass hands
them.

| Workload | Ir before | Ir after | Δ Ir | DHAT allocs before → after | Δ allocs | graph_sha256 |
|---|---|---|---|---|---|---|
| ripgrep | 6,968,682,939 | 6,572,433,943 | **−5.69%** | 3,019,972 → 2,707,283 | **−10.35%** | unchanged |
| serde_json | 2,572,179,042 | 2,409,634,820 | **−6.32%** | 1,190,261 → 927,047 | **−22.11%** | unchanged |
| caddy (control) | 6,880,335,015 | 6,879,648,149 | −0.01% | 2,315,151 → 2,315,144 | 0% | unchanged |
| zod (control) | 7,597,332,742 | 7,598,741,752 | +0.02% | 2,871,263 → 2,871,263 | 0% | unchanged |

Peak heap is unchanged on all four. `scan-history` already resolved calls once,
but shares the helper remap, so a repository with a remapped helper gains there
too:

| Workload | Ir before | Ir after | Δ Ir | DHAT allocs before → after | Δ allocs | graph_sha256 |
|---|---|---|---|---|---|---|
| serde_json `--history 10` | 7,717,855,960 | 6,976,998,624 | −9.60% | 4,881,944 → 3,445,863 | −29.42% | unchanged (`9d743a48…2299`) |

(A replay's Ir varies by about 0.4% between runs because it is multi-threaded.)
A native `eg scan` of this repository (617,397 records, four languages) gives
the same masked digest before and after. Tests:
`incremental_matches_full_resolution_over_random_histories` compares the
one-pass form with the two separate passes over random trees, and
`single_includer_test_helper_is_reassigned_to_entry_crate_root` checks when the
remap may borrow.

## `eg scan`: peak memory (2026-12-27, trunk `5bcfc74`)

Peak resident memory of the whole process, release build. Graphs are
byte-identical before and after once the wall-clock stamps are masked.

| Input | Graph | Before | After |
| --- | --- | --- | --- |
| this repository | 625,191 records, 490 MB | 3,440 MB | 1,737 MB |
| 400 callers × 400 same-named methods, two files | 164,413 records, 101 MB | 775 MB | 458 MB |
| 3,000 callers × 3,000 same-named methods, one file | 36,005 records, 25 MB | 5,246 MB | 2,829 MB |

`Graph::to_jsonl` held every line, one text joined from them and a copy of
that text beside the records. `scan` now turns each record into its line and
frees it (`Graph::into_jsonl_lines`), then writes the lines. Call edges are
built as the graph takes them, and `Graph::extend` grows the record list once
for all of them. A record is 1,480 bytes wide, mostly fields that an edge
never has, so the record list is still over half of what remains.

## `eg scan`: two crafted files that cost the square of their size (issue #748)

Release build, 4 cores, trunk `62357a6` before and after. The graphs are
byte-identical with the wall-clock stamps masked: these inputs, `corpus/`, this
repository and `scan-history --max-commits 3` over it.

| Input | Source | Peak before | Peak after | Time before | Time after |
|---|---|---|---|---|---|
| 1,000 types with a method `f` and 1,000 `g().f()` calls, one file | 68 KB | 362 MB | 84 MB | 1.2 s | 0.2 s |
| 3,000 × 3,000, one file | 212 KB | 2,827 MB | 161 MB | 10.5 s | 0.6 s |
| 400 × 400, two files | 27 KB | 457 MB | 455 MB | 1.0 s | 0.7 s |
| 3,000 functions in one function | 35 KB | 58 MB | 55 MB | 3.0 s | 0.1 s |
| 6,000 functions in one function | 71 KB | 87 MB | 83 MB | 12.7 s | 0.2 s |

- **Same-file pairs.** Each ambiguous call was one map entry per method of the
  name, to label the edges of the per-file pass. That pass emits few of them.
  `SameFileCallResolutions` now holds each set of candidates once, and a caller
  names its sets.
- **Items of a block.** Each nested function read every item of the blocks
  around it again. `LocalScopes` now reads a block once.

The two-file input keeps its peak on purpose: each pair is an edge of the graph,
and no edge is dropped. Since issue #853 a file with both the calls and the methods
has those edges too, and costs the same: 1,000 × 1,000 in one file peaks at 2,541 MB
(2,535 MB in two files).

## `eg scan`: same-named type check, baseline (2026-12-28, trunk `2b8eddb`)

A Rust `impl` that names its trait or type without a path is resolved only when
one type of the crate has that name. `ImplTargetIndex` checked this by reading
the name of every trait, struct, enum and type alias in the graph, once per
check. The checks grow with the `impl` blocks and each check grows with the
types, so the cost grows with the square of the crate.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/scan-callgrind.sh /path/to/bevy/crates/bevy_ecs \
  --focus rust::bare_simple_name_is_ambiguous
```

| Workload | Types | Ir | Check, Ir | Share | Checks | Ir per check |
|---|---:|---:|---:|---:|---:|---:|
| bevy_ui | 167 | 2,606,722,191 | 73,059,581 | 2.80% | 804 | 90,870 |
| bevy_render | 559 | 4,460,730,405 | 384,471,197 | 8.62% | 1,263 | 304,411 |
| bevy_ecs | 2,275 | 22,408,986,568 | 4,886,694,506 | **21.81%** | 6,406 | 762,831 |
| all of bevy | | 166,229,744,936 | 17,862,315,840 | 10.75% | 26,427 | 675,912 |
| tokio | 1,380 | 26,315,424,754 | 1,801,948,530 | 6.85% | 6,403 | 281,423 |
| ripgrep | 435 | 6,689,864,947 | 66,342,954 | 0.99% | 1,099 | 60,367 |
| serde_json | 358 | 2,510,119,494 | 56,775,823 | 2.26% | 740 | 76,724 |

The three bevy crates are at `bdeecf1` and tokio at `96a844a`.

## `eg scan`: after: the same-named type check reads one name's entries

Same harness, machine and session. The check asks the index that already groups
the types by name (`ImplTargetIndex::with_leaf`), so a check no longer depends
on how many types the crate has.

| Workload | Ir before | Ir after | Δ Ir | Ir per check before → after | graph_sha256 |
|---|---:|---:|---:|---:|---|
| bevy_ui | 2,606,722,191 | 2,537,587,272 | −2.65% | 90,870 → 927 | unchanged |
| bevy_render | 4,460,730,405 | 4,079,266,696 | **−8.55%** | 304,411 → 1,242 | unchanged |
| bevy_ecs | 22,408,986,568 | 17,486,742,385 | **−21.97%** | 762,831 → 1,586 | unchanged |
| all of bevy | 166,229,744,936 | 148,295,646,474 | **−10.79%** | 675,912 → 1,778 | unchanged |
| tokio | 26,315,424,754 | 24,524,285,281 | **−6.81%** | 281,423 → 1,544 | unchanged |
| ripgrep | 6,689,864,947 | 6,632,950,033 | −0.85% | 60,367 → 2,052 | unchanged |
| serde_json | 2,510,119,494 | 2,457,412,623 | −2.10% | 76,724 → 1,496 | unchanged |

A native `eg scan` of this repository (640,554 records) and
`eg scan-history --max-commits 10` of serde_json give the same masked digest
before and after. Test:
`the_same_named_type_check_matches_a_count_over_the_whole_index`.

## `eg scan`: where many types share method names, baseline (2027-01-01, trunk `f88bf85`)

A call on a receiver of unknown type has an edge to every method of its name.
In a crate such as glam, where some hundred types all have `dot`, `new` and
`mul`, over 90% of the records are these edges. Each was a `GraphRecord` in one
list, and a record is 1,480 bytes wide, mostly for fields that only nodes have.
`eg scan` of glam 0.32.1 (246,000 lines of Rust) is killed on a machine with
15 GB. `glam_a`, `glam_b` and `glam_c` are parts of it:

```bash
git clone --branch 0.32.1 https://github.com/bitshifter/glam-rs glam
part() { # <name> <directories of src>
  mkdir -p "$1/src"; cp glam/Cargo.toml "$1"; cp glam/src/*.rs "$1/src"
  for dir in "${@:2}"; do cp -r "glam/src/$dir" "$1/src"; done
  git -C "$1" init -q; git -C "$1" add -A; git -C "$1" commit -qm part
}
part glam_a f32; part glam_b f32 f64; part glam_c f32 f64 i32 u32
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/scan-callgrind.sh glam_a --peak
```

| Workload | Records | Ambiguous edges | Ir | Peak memory |
|---|---:|---:|---:|---:|
| serde_json | 12,091 | 2,321 | 2,509,564,380 | 76 MB |
| ripgrep | 51,590 | 28,191 | 6,815,407,943 | 180 MB |
| bevy_ecs | 189,287 | 133,547 | 18,222,628,148 | 550 MB |
| tokio | 281,764 | 203,305 | 25,126,495,943 | 991 MB |
| glam_a | 418,615 | 388,907 | 18,571,990,930 | 1,089 MB |
| glam_b | 613,954 | 577,732 | 25,832,027,013 | 1,857 MB |
| glam_c | 925,995 | 878,562 | 36,664,648,109 | 2,346 MB |
| glam | | | | killed at 15 GB |

On `glam_a`, `Graph::into_jsonl_lines` is 29.2% of the instructions. Each line
grows by doubling while it is written (`__rust_realloc`: 9.9% of the scan), and
each writes the same producer again (8.5%). Moving the edges into the graph is
another 12.7%.

## `eg scan`: after: a call edge is built when its line is written

Same harness, machine and session. `eg scan` now keeps the edges between files
as the pairs that the resolution made (`ScanToWrite`) and builds each record
when it writes its line. No later pass reads or changes these edges. A line
gets an allocation of its own length, and the JSON of the producer is made once
for all of them.

| Workload | Ir after | Δ Ir | Peak before | Peak after | Δ peak | graph_sha256 |
|---|---:|---:|---:|---:|---:|---|
| serde_json | 2,472,286,436 | −1.49% | 76 MB | 78 MB | +2.4% | unchanged |
| ripgrep | 6,566,595,927 | −3.65% | 180 MB | 124 MB | −31.2% | unchanged |
| bevy_ecs | 17,126,454,180 | **−6.02%** | 550 MB | 263 MB | **−52.1%** | unchanged |
| tokio | 23,485,998,215 | **−6.53%** | 991 MB | 423 MB | **−57.3%** | unchanged |
| glam_a | 15,620,794,677 | **−15.89%** | 1,089 MB | 403 MB | **−63.0%** | unchanged |
| glam_b | 21,425,634,158 | **−17.06%** | 1,857 MB | 568 MB | **−69.4%** | unchanged |
| glam_c | 30,420,894,813 | **−17.03%** | 2,346 MB | 838 MB | **−64.3%** | unchanged |
| glam (4,504,626 records, 3.1 GB) | | | killed at 15 GB | 3,691 MB | | no graph before |

The whole glam crate with its sidecar index (the default) peaks at 6,065 MB.
The library functions that return a `Graph` still hold every edge as a record.
Tests: `a_scan_to_write_has_the_lines_of_the_scanned_graph` compares the lines
with those of the library's graph, and `scan_memory_peak` holds 160,000 such
edges to a limit that the old code went over.
