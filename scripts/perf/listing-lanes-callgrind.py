#!/usr/bin/env python3
"""Deterministic-counter harness for the lanes that list nodes of the code (Ledger).

`eg query symbols`, `complexity`, `unwrap-expect` and others like them give rows
about nodes: no row says who calls what. This asks them over a store
(`--data-dir`), as an agent does, one process for each question. The stores have
rising amounts of live code:

  small   semver and its newest 200 commits;
  fleet   that of engine-callgrind.py after 28 days: semver, ripgrep and itoa
          with their history, and what a fleet reports (logs, spans, claims, ..);
  large   that of blast-radius-callgrind.py: the same, and this repository.

For each question it prints:

  process  instructions of the whole process. Opening the store uses threads that
           also wait for each other, so two runs can differ by 10%;
  lane     inclusive Ir of `cli::query_cmd`, which is the main thread from the open
           of the store to the answer. Two runs differ by less than 0.5%;
  read     inclusive Ir of `engine::records::named`, which makes the records;
  edges    how many edge records it made: calls of `Code::edge`;
  allocs   calls of the allocator in the whole process;
  peak     peak memory in MB of a run without callgrind.

With `--equivalence` it asks every lane of LANES with many flags over the three
stores and over stores with an uncommitted edit, with a removed repository and
with nothing, and prints the sha256 of what the lanes print and of their exit
codes. Two binaries with one hash gave the same answers. Use one --out for both:
the stores are built once.

Wall-clock is NOT a counter here (shared vCPUs).

Usage:
  scripts/perf/listing-lanes-callgrind.py <corpus-dir> [--eg <path-to-eg>]
      [--out <dir>] [--sizes small,fleet,large] [--only <lane>,..] [--equivalence]

<corpus-dir> is that of blast-radius-callgrind.py. Recorded numbers and pins:
docs/perf/listing-lanes-baselines.md. Calls with one size each can run at the
same time, once the stores are built.
"""
import argparse
import hashlib
import importlib.util
import os
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def sibling(name, file):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


engine = sibling("engine", "engine-callgrind.py")
radius = sibling("radius", "blast-radius-callgrind.py")

MEASURED = {
    "symbols": ["symbols", "*parse*"],
    "complexity": ["complexity"],
    "unwrap-expect": ["unwrap-expect"],
    "debt-markers": ["debt-markers"],
    "public-api": ["public-api"],
}
AT = ["debt-markers", "risk-markers", "suppressions", "unsafe-sites", "unwrap-expect"]
HEAD = [*AT, "diagnostics", "near-clones", "rename-slips"]
TEXT = ["clones", "complexity", "manifest-deps", "near-clones", "rename-slips", "stale-mentions", "undocumented"]
LANES = sorted({*HEAD, *TEXT, "public-api"})
IMPORTED = ["std::collections::HashMap", "crate::ir", "serde", "no::such::module"]


def questions(repos):
    """What `--equivalence` asks of a store with these repositories."""
    scopes = [[], *(["--repo", repo] for repo in [*repos, "none/such"])]
    for scope in scopes:
        for lane in LANES:
            yield [lane, *scope]
            if lane in TEXT:
                yield [lane, *scope, "--format", "text"]
        for pattern in ("parse", "*::new", "zz_none", "R*"):
            yield ["symbols", pattern, *scope]
        yield ["symbols", "ERROR", "--case-insensitive", *scope]
        yield ["undocumented", "--include-private", *scope]
        yield ["near-clones", "--families", "--rename-insensitive", *scope]
        for module in IMPORTED:
            yield ["who-imports", module, *scope]
    for package in ("semver", "ripgrep", "grep-searcher", "none"):
        yield ["symbols", "new", "--package", package]
    for lane in AT:
        yield [lane, "--path", "src"]
        yield [lane, "--path", "no/such/path"]
    for lane in HEAD:
        yield [lane, "--at-head"]
    yield ["diagnostics", "--file", "src/lib.rs"]
    yield ["manifest-deps", "--name", "serde"]
    yield ["complexity", "--limit", "3"]


def of_the_past(shas):
    """Questions about old code. Each commit is read, so only the small store gets them."""
    for lane in AT:
        for sha in [*shas, "HEAD", "0123abc"]:
            yield [lane, "--at", sha]
    for lane in [*HEAD, "symbols"]:
        about = ["parse"] if lane == "symbols" else []
        yield [lane, *about, "--all-history"]
        yield [lane, *about, "--all-history", "--max-commits", "5"]


def build(options):
    out = options.out
    small = out / "small.store"
    if not (out / "small.done").exists():
        shutil.rmtree(small, ignore_errors=True)
        server = engine.Server(options.eg, small, out)
        server.code("dtolnay/semver", options.corpus / "semver", 200)
        server.stop()
        (out / "small.done").touch()
    return {"small": small, "fleet": engine.build(options, radius.DAYS), "large": radius.build(options)}


def odd_stores(options, stores):
    """Stores in states that are rare: edits nobody committed, a repository that somebody removed, nothing."""
    out, eg = options.out, options.eg
    odd = {name: out / f"{name}.store" for name in ("edited", "removed", "empty")}
    if (out / "odd.done").exists():
        return odd
    for store in odd.values():
        shutil.rmtree(store, ignore_errors=True)
    shutil.rmtree(out / "tree", ignore_errors=True)
    tree = out / "tree"
    subprocess.run(["git", "clone", "-q", options.corpus / "semver", tree], check=True)
    remote = ["git", "-C", tree, "remote", "set-url", "origin", "https://github.com/dtolnay/semver.git"]
    subprocess.run(remote, check=True)

    def refresh():
        subprocess.run([eg, "refresh", tree, "--data-dir", odd["edited"]], check=True, capture_output=True)

    # A file goes and comes back, one goes for good, and one changes.
    odd["edited"].mkdir()
    refresh()
    (tree / "src/eval.rs").rename(out / "eval.rs")
    refresh()
    (out / "eval.rs").rename(tree / "src/eval.rs")
    (tree / "src/display.rs").unlink()
    with open(tree / "src/parse.rs", "a") as file:
        file.write("\n// TODO: more\npub fn parse_more(x: Option<u8>) -> u8 { x.unwrap() }\nfn half( {\n")
    refresh()
    shutil.copytree(stores["fleet"], odd["removed"])
    forget = [eg, "forget-repo", engine.CODE, "--data-dir", odd["removed"], "--reason", "test", "--confirm"]
    subprocess.run(forget, check=True, capture_output=True)
    odd["empty"].mkdir()
    server = engine.Server(eg, odd["empty"], out)
    server.stop()
    (out / "odd.done").touch()
    return odd


def command(options, store, question):
    return [str(part) for part in (options.eg, "query", *question, "--data-dir", store)]


def ask(options, store, question, *wrap):
    # Not in a repository: a lane must not find files beside the store.
    asked = [*wrap, *command(options, store, question)]
    return subprocess.run(asked, capture_output=True, text=True, cwd=options.out)


def peak_of(options, store, question):
    null = subprocess.DEVNULL
    run = subprocess.Popen(command(options, store, question), stdout=null, stderr=null, cwd=options.out)
    _, _, usage = os.wait4(run.pid, 0)
    run.returncode = 0
    return usage.ru_maxrss // 1024


def counters(options, stores):
    print(f"{'store':<6} {'lane':<14} {'process':>12} {'lane':>12} {'read':>12} {'edges':>8} {'allocs':>10} {'peak':>6}")
    for size in options.sizes:
        for lane, question in MEASURED.items():
            if options.only and lane not in options.only:
                continue
            profile = options.out / f"cg.list.{size}.{lane}"
            ran = ask(options, stores[size], question, "valgrind", "--tool=callgrind",
                      f"--callgrind-out-file={profile}")
            if ran.returncode:
                sys.exit(f"{lane}: {ran.stderr[-800:]}")
            total, (own, _), (read, _), (_, edges), (_, allocs) = engine.profile_of(
                profile, r"cli::query_cmd$", r"engine::records::named$", r"records::code::Code>?::edge$", r"__rust_alloc(_zeroed)?$")
            peak = peak_of(options, stores[size], question)
            print(f"{size:<6} {lane:<14} {total:>12} {own:>12} {read:>12} {edges:>8} {allocs:>10} {peak:>6}",
                  flush=True)


def equivalence(options, stores):
    asked = {**stores, **odd_stores(options, stores)}
    repos = [*engine.REPOS, radius.OWN]
    log = subprocess.run(["git", "-C", options.corpus / "semver", "log", "--first-parent", "-200", "--format=%H"],
                         check=True, capture_output=True, text=True).stdout.split()
    of = {"small": repos[:1], "edited": repos[:1], "empty": []}
    todo = [(name, store, question) for name, store in asked.items()
            for question in questions(of.get(name, engine.REPOS))
            if name != "large" or not {"--repo", "--format"} & set(question)]
    todo += [("small", stores["small"], question) for question in of_the_past(log[::66])]
    for name in ("fleet", "large"):
        for repo in repos if name == "large" else engine.REPOS:
            tree = ["--repo", repo, "--repo-path", options.corpus / repo.split("/")[1]]
            todo.append((name, stores[name], ["stale-mentions", *map(str, tree)]))

    def answer(job):
        name, store, question = job
        ran = ask(options, store, question)
        said = ran.stderr.replace(str(store), "STORE")
        return f"{name} {' '.join(question)}\nexit {ran.returncode}\n{ran.stdout}{said}\n"

    sums, size, exits = hashlib.sha256(), 0, {}
    with open(options.out / f"listing-{options.name}.txt", "w") as out:
        # A lane needs up to 4 GB for the large store.
        for workers, is_large in ((os.cpu_count(), False), (2, True)):
            with ThreadPoolExecutor(workers) as pool:
                for text in pool.map(answer, [job for job in todo if (job[0] == "large") == is_large]):
                    out.write(text)
                    sums.update(text.encode())
                    size += len(text)
                    code = text.split("\n")[1]
                    exits[code] = exits.get(code, 0) + 1
    print(f"{len(todo)} answers, {size} bytes, {exits}, sha256 {sums.hexdigest()}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("corpus", type=Path)
    parser.add_argument("--eg", type=Path, default=Path("target/release/eg"))
    parser.add_argument("--out", type=Path, default=Path("/tmp/eg-engine-perf"))
    parser.add_argument("--sizes", type=lambda text: text.split(","), default=["small", "fleet", "large"])
    parser.add_argument("--only", type=lambda text: text.split(","))
    parser.add_argument("--equivalence", action="store_true")
    parser.add_argument("--name", default="answers", help="names the file with the answers, in --out")
    options = parser.parse_args()
    options.corpus, options.eg, options.out = (
        path.resolve() for path in (options.corpus, options.eg, options.out))
    options.out.mkdir(parents=True, exist_ok=True)
    stores = build(options)
    (equivalence if options.equivalence else counters)(options, stores)


if __name__ == "__main__":
    main()
