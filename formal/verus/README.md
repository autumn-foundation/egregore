# Verus proofs

`cargo xtask verus` verifies `src/lib.rs`. CI runs it in the job `proofs`. It
downloads a pinned Verus release. Set `VERUS` to a local `verus` binary to skip
the download.

| Proof | Mirrors | Property |
|---|---|---|
| `src/write_rule.rs` `choose`, `step`, `run`, `theorem_any_run` | `src/engine/store/rule.rs` `choose` | After any run of writes, one key has one node, and the key is live exactly when its last write asked for content, with that content. A write of one key changes no other key. A write of what is already there adds no version. A deleted key comes back on the same node. A key whose last write erased it has no content in the current state |
| `src/write_rule.rs` `next_time` | `src/engine/store/rule.rs` `next_time` | Each version starts after the one before it. A time that is past the last version and not in the future stays as asked. A version is in the future only to come after the one before it |
| `src/merge_rule.rs` `would_merge`, `theorem_a_hold_always_holds`, `theorem_more_worry_never_merges` | `xtask/src/merge_trial/rule.rs` `would_merge` | A change merges exactly when it is low, within the cap, and nothing holds it. One hold is enough, whatever the score. A change that is worse in every fact never merges where the better one holds |
| `src/merge_rule.rs` `mostly_deletes` | `xtask/src/merge_trial/rule.rs` `mostly_deletes` | It answers yes only when more than 50 lines go and more than twice what comes in, and always from two lines past twice |

A proof covers a copy of the Rust function. The test `verus_mirror` of
`engine`, and `the_proved_rule_is_the_rule_of_the_trial` of `xtask`, fail when the bodies between `// mirror-begin` and
`// mirror-end` differ, so change both in one commit.

The model has nodes only. An edge has no deleted state in the store: an edge
that ends leaves the current state, and a new one takes its place. The lookups,
the transaction and the edges are not proved. `tests/engine/store/model.rs` tests them
against a model with random batches.
