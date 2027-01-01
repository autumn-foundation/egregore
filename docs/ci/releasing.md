# Making a release

Each push to trunk replaces the `edge` prerelease. A version is a tag that never changes, so a
fleet or a CI job can pin it.

1. In a PR, set `version` in `Cargo.toml` and run `cargo check`, so that `Cargo.lock` follows.
2. Run `cargo xtask changelog --release-on <YYYY-MM-DD>`. It moves the entries in
   [changelog.d](../../changelog.d/README.md) to a section for that version in `CHANGELOG.md`, and
   deletes their files. Edit the section as you like, and compare it with the PRs since the last
   tag: `git log --merges --oneline v0.1.0..HEAD`.
3. Merge the PR when CI is green. If trunk got more entries in the meantime, move them to the
   section by hand first.
4. Tag the merge commit and push the tag:

   ```sh
   git fetch origin trunk
   git tag v0.1.0 origin/trunk
   git push origin v0.1.0
   ```

`release.yml` then builds `eg` for Linux x86_64 and publishes it with its SHA-256. It takes about
as long as an `edge` build. The text of the release is the section of the changelog.

**What is checked.** The workflow stops before the build when the tag is not `v` and the version
in `Cargo.toml`, or when the changelog has no section for it. `cargo xtask release-notes --tag
v0.1.0` does the same check here and prints the text. A test of `xtask` checks that the version in
`Cargo.toml` has notes, so CI finds a missing section in the PR.

**When something is wrong.** Do not move a tag that was published: somebody can have pinned it.
Fix it, raise the version and make a new release.

`0.x`: a change that breaks a command, its JSON or a store raises the minor version. Everything
else raises the patch version.
