# Verus proofs

`cargo xtask verus` verifies `src/lib.rs`. CI runs it in the job `proofs`. It
downloads a pinned Verus release. Set `VERUS` to a local `verus` binary to skip
the download.

| Proof | Mirrors | Property |
|---|---|---|
| `src/write_rule.rs` `choose`, `step`, `run`, `theorem_any_run` | `crates/egregore-store/src/rule.rs` `choose` | After any run of writes, one key has one node, and the key is live exactly when its last write asked for content, with that content. A write of one key changes no other key. A write of what is already there adds no version. A deleted key comes back on the same node |
| `src/write_rule.rs` `next_time` | `crates/egregore-store/src/rule.rs` `next_time` | Each version starts after the one before it. A time that is past the last version and not in the future stays as asked. A version is in the future only to come after the one before it |

A proof covers a copy of the Rust function. The test `verus_mirror` of
`egregore-store` fails when the bodies between `// mirror-begin` and
`// mirror-end` differ, so change both in one commit.

The model has nodes only. An edge has no deleted state in the store: an edge
that ends leaves the current state, and a new one takes its place. The lookups,
the transaction and the edges are not proved. `tests/model.rs` tests them
against a model with random batches.
