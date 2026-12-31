#!/usr/bin/env python3
"""Deterministic-counter harness for `blast_radius` of `eg serve --engine` (Ledger).

The question of an agent before it changes a file. The store is that of
engine-callgrind.py after 28 days (semver, ripgrep and itoa with their history,
and what a fleet reports), with the newest 20 commits of this repository added.

It asks for files of rising size: one of semver, two of ripgrep and two of this
repository. For each it prints:

  process   instructions of the whole process, which has the store open. Its
            threads in the background add up to 150 million that differ from
            run to run, so the shares are of `answer`;
  answer    inclusive Ir of `radius::blast_radius`: the answer without its JSON;
  evidence  inclusive Ir of `Judge::evidence`, which ranks the possible callers;
  pairs     calls of it: one for each possible caller of each symbol of the file;
  share     `evidence` divided by `answer`.

With `--equivalence` it asks an uninstrumented server for the radius of every
file, of 400 symbols, and of handles that name nothing or fit several
repositories, and prints the sha256 of the answers. Two binaries with one hash
gave the same answers. Use one --out for both: the store is built once.

Wall-clock is NOT a counter here (shared vCPUs).

Usage:
  scripts/perf/blast-radius-callgrind.py <corpus-dir> [--eg <path-to-eg>]
      [--out <dir>] [--equivalence]

<corpus-dir> is that of engine-callgrind.py, and `egregore`: a clone of this
repository. Recorded numbers and pins: docs/perf/blast-radius-baselines.md.
"""
import argparse
import hashlib
import importlib.util
import re
import shutil
import subprocess
import sys
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("engine", Path(__file__).with_name("engine-callgrind.py"))
engine = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(engine)

DAYS = 28
OWN = "autumn-foundation/egregore"
ASKED = [
    ("dtolnay/semver", "src/lib.rs"),
    ("BurntSushi/ripgrep", "crates/searcher/src/searcher/mod.rs"),
    ("BurntSushi/ripgrep", "crates/globset/src/lib.rs"),
    (OWN, "src/cli/mod.rs"),
    (OWN, "src/ir.rs"),
]


def build(options):
    store, done = options.out / "radius.store", options.out / "radius.done"
    if done.exists():
        return store
    base = engine.build(options, DAYS)
    shutil.rmtree(store, ignore_errors=True)
    shutil.copytree(base, store)
    server = engine.Server(options.eg, store, options.out)
    server.code(OWN, options.corpus / "egregore", 20)
    server.stop()
    done.touch()
    return store


def counters(options, store):
    for old in options.out.glob("cg.radius.*"):
        old.unlink()
    server = engine.Server(options.eg, engine.copy_of(store, "served.radius"), options.out,
                           options.out / "cg.radius.out")

    def dump(name):
        known = set(options.out.glob("cg.radius.*"))
        subprocess.run(["callgrind_control", "-d", str(server.process.pid)], check=True, capture_output=True)
        [new] = set(options.out.glob("cg.radius.*")) - known
        return new.rename(options.out / f"cg.radius.{name}")

    # The first questions also pay for what the database does after it opens.
    server.call("inspect_store")
    server.call("blast_radius", handle="src/lib.rs", repo="dtolnay/itoa")
    dump("start")
    print(f"{'file':<44} {'process':>11} {'answer':>11} {'evidence':>11} {'pairs':>6} {'share':>6}")
    for number, (repo, path) in enumerate(ASKED):
        reply = server.call("blast_radius", handle=path, repo=repo)
        if '"ok":true' not in reply:
            sys.exit(f"{repo} {path}: {reply[:400]}")
        total, (answer, _), (evidence, pairs) = engine.profile_of(
            dump(number), r"radius::blast_radius$", r"evidence::Judge::evidence$")
        print(f"{repo.split('/')[1] + ' ' + path:<44} {total:>11} {answer:>11} {evidence:>11} {pairs:>6}"
              f" {evidence / answer:>6.1%}", flush=True)
    server.process.kill()


def equivalence(options, store):
    server = engine.Server(options.eg, engine.copy_of(store, "served.radius-eq"), options.out)
    handles = sorted({file["path"] for file in server.rows("MATCH (f:File) WHERE f.live = true RETURN f")})
    symbols = sorted(symbol["id"] for symbol in server.rows("MATCH (s:Symbol) RETURN s"))
    handles += symbols[:: len(symbols) // 400]
    handles += ["src/lib.rs", "Cargo.toml", "no such code", "Symbol:" + "0" * 32]
    sums = hashlib.sha256()
    with open(options.out / "radius-equivalence.txt", "w") as out:
        for handle in handles:
            # The path in the store starts with the name of the repository.
            repo = next((repo for repo in [*engine.REPOS, OWN] if handle.startswith(repo + "/")), None)
            asked = {"handle": handle[len(repo) + 1:], "repo": repo} if repo else {"handle": handle}
            line = f"{handle} {server.call('blast_radius', **asked)}\n"
            out.write(line)
            sums.update(line.encode())
    server.stop()
    named = len(re.findall('"evidence":"', (options.out / "radius-equivalence.txt").read_text()))
    print(f"{len(handles)} answers, {named} rows with evidence, sha256 {sums.hexdigest()}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("corpus", type=Path)
    parser.add_argument("--eg", type=Path, default=Path("target/release/eg"))
    parser.add_argument("--out", type=Path, default=Path("/tmp/eg-engine-perf"))
    parser.add_argument("--equivalence", action="store_true")
    options = parser.parse_args()
    options.corpus, options.eg, options.out = (
        path.resolve() for path in (options.corpus, options.eg, options.out))
    options.out.mkdir(parents=True, exist_ok=True)
    store = build(options)
    (equivalence if options.equivalence else counters)(options, store)


if __name__ == "__main__":
    main()
