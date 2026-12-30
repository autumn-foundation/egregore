# History replay into the new store: instruction counts

`Extractor::replay` ([docs/schema/extractor.md](../schema/extractor.md)) writes
one commit after the other. It reads only the files that a commit changed. The
rest of a commit is `Extractor::write_commit`.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only \
  cargo build --release --example engine_replay
scripts/perf/store-replay-callgrind.sh /path/to/ripgrep 20
```

The counter is callgrind `Ir`. Two runs of one binary differ by up to about
0.2%. The digest covers all that the store holds after each commit, with the
past of each node.

## Baseline (2026-12-29, trunk `e4fb2a4`)

ripgrep at `3e85c6c` and serde_json at `fb0e084`, the newest 20 commits; caddy at
`e3716ae`, the newest 10.

| | ripgrep | serde_json | caddy |
|---|---:|---:|---:|
| All, Ir | 22,265,501,405 | 10,888,945,315 | 11,945,494,810 |
| `write_commit` | 10,568,768,280 (47.47%) | 4,001,752,364 (36.75%) | 2,794,717,300 (23.40%) |
| – `Tree::new`: resolve all calls | 4,286,527,638 (19.25%) | 1,148,346,043 (10.55%) | 204,474,226 (1.71%) |
| – `Tree::file`: the wants of each file | 1,957,336,849 (8.79%) | 768,322,762 (7.06%) | 683,283,625 (5.72%) |
| – `Tree::shared`: the wants that files share | 554,817,875 (2.49%) | 233,191,895 (2.14%) | 228,298,969 (1.91%) |
| – `Write::file`: hash them, compare | 2,420,176,397 (10.87%) | 1,086,393,259 (9.98%) | 1,057,382,934 (8.85%) |
| – `apply_all`: write what differs | 918,366,420 (4.12%) | 534,894,586 (4.91%) | 560,973,465 (4.70%) |

Each commit works out what the store must hold for the whole tree, and hashes
it to find the files that differ. Only `apply_all` depends on the size of the
change.

## After: long input for the hash, and no second look at the same code

Same harness, machine and session. The digests of the stored history are equal.

| Ir | Baseline | Hash in blocks | And the same code skipped | Δ |
|---|---:|---:|---:|---:|
| ripgrep, 20 commits | 22,265,501,405 | 20,748,669,553 | 17,159,774,889 | **−22.9%** |
| serde_json, 20 commits | 10,888,945,315 | 10,200,018,534 | 10,071,375,274 | **−7.5%** |
| caddy, 10 commits | 11,945,494,810 | 11,334,492,652 | 10,881,938,769 | **−8.9%** |

- **Hash in blocks.** `Wants::digest` gave BLAKE3 each length and each short
  text on its own. It now collects 16 KB first. The digest is the same. This
  helps every commit: −5.1% to −6.8%.
- **The same code skipped.** What the code means depends on the read files and
  on the packages of the Cargo manifests. When neither differs from the last
  write, the extractor does not work it out again. This helps only a commit that
  changes neither, such as one of the docs. In the last 200 commits that is 53 of
  ripgrep, 23 of serde_json, 15 of caddy and 3 of this repository.

A commit that changes one function still resolves every call of the tree
(`Tree::new`, 13.7% on ripgrep after this change). That is the largest part left.

The numbers above are of the crate `egregore-extract`. The code is now in
`src/engine`. Built there, on trunk `ee74e28` without and with this change, the
result is the same, and so are the digests:

| Ir | Before | After | Δ |
|---|---:|---:|---:|
| ripgrep, 20 commits | 22,299,110,889 | 17,210,882,757 | −22.8% |
| serde_json, 20 commits | 10,919,778,781 | 10,118,022,177 | −7.3% |
| caddy, 10 commits | 12,002,192,152 | 10,917,760,033 | −9.0% |
