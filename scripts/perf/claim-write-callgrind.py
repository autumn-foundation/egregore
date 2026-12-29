#!/usr/bin/env python3
"""Deterministic-counter harness for the claims that agents write (Ledger).

An agent that learned something about a symbol posts an observation that cites
it (`POST /v1/records/ingest`). The write worker of the daemon must find which
version of the symbol the citation means before it stores the claim.

For each size this script:
  1. builds one embedded store (uninstrumented, reused by later runs): semver
     `scan-history --max-commits N`, scans of itoa, serde_json and ripgrep,
     and 60 failures and 60 observations about semver symbols;
  2. serves a private copy with `eg daemon run` under callgrind, collecting
     only inside `apply_write`, and posts each write of `writes()` once, with
     a profile dump between them;
  3. prints for each write:
       Ir        instructions of `apply_write`, the work of the write worker;
       check_ir  inclusive Ir of `validate_and_synthesize_evidence_edges`;
       decoded   records decoded from the store: calls of
                 `read_node_record_internal` and its two siblings;
       edges     edges read from the engine: calls of `AletheiaDB::get_edge`;
       allocs    calls into the allocator.
     For `kept`, a claim right after a question that read the store, only the
     instructions mean something.
     The index persist that a daemon may run later is not in `apply_write`.

With `--equivalence` it posts a wider set of writes, refused ones too, to an
uninstrumented daemon over each store and over three more: one with deleted,
restored and evicted records, one with two repositories that share commits,
and one with history as versions. It prints the sha256 of every answer and of
every record that the stores hold after them. Two binaries with one hash
answered, and stored, the same bytes. Use one --out-dir for both.

Wall-clock is NOT a counter here (shared vCPUs).

Usage:
  scripts/perf/claim-write-callgrind.py <corpus-dir> [--eg <path-to-eg>]
      [--out-dir <dir>] [--sizes 100,200,400] [--only <write>,..] [--equivalence]

<corpus-dir> holds the same checkouts, at the same pins, as for
`tool-answers-callgrind.sh`. Recorded numbers: docs/perf/claim-write-baselines.md.

Two runs with their own --port can use one --out-dir at the same time, once
the stores in it are built.
"""

import argparse
import atexit
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

SCANNED = ("itoa", "json", "ripgrep")
WHEN = "2026-01-01T00:00:00Z"
# Set by the daemon or the store from the clock.
CLOCK_FIELDS = re.compile(
    r'"(transaction_time|snapshot_timestamp|producer_started_at|as_of_transaction_time)":"[^"]*"'
)


def run(*command, **options):
    done = subprocess.run([str(part) for part in command], capture_output=True, text=True, **options)
    if done.returncode:
        sys.exit(f"{command}\n{done.stdout}{done.stderr}")
    return done.stdout


def records_of(graph):
    with open(graph) as lines:
        return [json.loads(line) for line in lines]


def git(repo, *args):
    return run("git", "-C", repo, *args).strip()


class Harness:
    def __init__(self, options):
        self.corpus = Path(options.corpus).resolve()
        self.eg = Path(options.eg).resolve()
        self.out = Path(options.out_dir).resolve()
        self.port = options.port
        self.out.mkdir(parents=True, exist_ok=True)

    # ---- stores -----------------------------------------------------------

    def graph(self, name, *command):
        """The graph file `name`, made once by the `eg` command."""
        path = self.out / f"{name}.jsonl"
        if not path.exists():
            part = path.with_suffix(".part")
            run(self.eg, *command, "--no-index", "--out", part)
            part.rename(path)
        return path

    def history(self, commits):
        return self.graph(f"semver{commits}", "scan-history", self.corpus / "semver",
                          "--max-commits", commits)

    def scanned(self):
        return [self.graph(name, "scan", self.corpus / name) for name in SCANNED]

    def claim(self, name, targets, kind="observation"):
        """The records of one claim about `targets`, as `eg write` makes them."""
        path = self.out / f"claim.{name}.{os.getpid()}"
        command = [self.eg, "write", kind, "--agent-id", "ledger", "--agent-kind", "codex",
                   "--session-id", "ledger", "--observed-at", WHEN, "--source-handle", name,
                   "--text", f"claim {name}", "--out", path]
        if kind == "failure":
            command += ["--failure-kind", "command_failure", "--exit-code", "1",
                        "--failed-on", targets[0]]
        else:
            command += ["--confidence", "0.9", "--evidence-domain", "codegraph"]
            for target in targets:
                command += ["--evidence-target", target]
        run(*command)
        records = records_of(path)
        path.unlink()
        for record in records:
            if "ingested_at" in record:
                record["ingested_at"] = WHEN
        return records

    def memory(self, name, graph):
        """60 failures and 60 observations about the symbols of `graph`."""
        path = self.out / f"memory-{name}.jsonl"
        if not path.exists():
            ids = symbols(records_of(graph))
            picked = [ids[n * len(ids) // 60] for n in range(60)]
            with ThreadPoolExecutor(4) as pool:
                claims = pool.map(lambda job: self.claim(*job), [
                    (f"{kind[0]}{n}", [symbol], kind)
                    for n, symbol in enumerate(picked) for kind in ("failure", "observation")])
                path.write_text("".join(
                    json.dumps(record) + "\n" for claim in claims for record in claim))
        return path

    def ingest(self, store, graphs, *flags):
        for graph in graphs:
            run(self.eg, "ingest", graph, "--adapter", "embedded", "--data-dir", store,
                "--no-index", *flags)

    def store(self, name):
        """The store `name`, built once, and the history graph in it."""
        store, done = self.out / f"{name}.store", self.out / f"{name}.done"
        build = getattr(self, f"build_{name}", None)
        graph = self.history(int(name[1:])) if build is None else self.history(100)
        if not done.exists():
            shutil.rmtree(store, ignore_errors=True)
            if build is None:
                self.ingest(store, [graph, *self.scanned(), self.memory(name, graph)])
            else:
                build(store, graph)
            done.touch()
        return store, graph

    def build_versions(self, store, graph):
        self.ingest(store, [graph], "--history-versions")
        self.ingest(store, [self.scanned()[0], self.memory("versions", graph)])

    def build_shared(self, store, graph):
        """A fork: another repository with the same commits, and one more."""
        fork = self.clone("fork", "https://example.invalid/fork/semver")
        with open(fork / "src/lib.rs", "a") as source:
            source.write("\npub fn only_in_the_fork() {}\n")
        dated = {**os.environ, "GIT_AUTHOR_DATE": WHEN, "GIT_COMMITTER_DATE": WHEN}
        run("git", "-C", fork, "-c", "user.name=l", "-c", "user.email=l@example.invalid",
            "commit", "-qam", "fork", env=dated)
        forked = self.graph("fork", "scan-history", fork, "--max-commits", 60)
        self.ingest(store, [graph, forked])

    def build_churn(self, store, graph):
        """Refreshes that deleted, restored and deleted a file; an eviction."""
        tree = self.clone("churn-tree", "https://github.com/dtolnay/semver")
        churned = self.graph("churn", "scan-history", tree, "--max-commits", 40)
        itoa, serde_json, _ = self.scanned()
        self.ingest(store, [churned, itoa, serde_json, self.memory("churn", churned)])
        gone, aside = tree / "src/eval.rs", self.out / "eval.aside"
        for last in (False, True):
            gone.rename(aside)
            run(self.eg, "refresh", tree, "--data-dir", store, "--no-history")
            if not last:
                aside.rename(gone)
                run(self.eg, "refresh", tree, "--data-dir", store, "--no-history")
        evicted = next(r["id"] for r in records_of(itoa) if r.get("kind") == "Repository")
        run(self.eg, "forget-repo", evicted, "--data-dir", store, "--reason", "offboarded",
            "--confirm")

    def clone(self, name, origin):
        """A clone of semver whose identity is `origin`, not a local path."""
        tree = self.out / name
        shutil.rmtree(tree, ignore_errors=True)
        run("git", "clone", "-q", self.corpus / "semver", tree)
        run("git", "-C", tree, "remote", "set-url", "origin", origin)
        return tree

    # ---- the daemon -------------------------------------------------------

    def serve(self, store, profile=None):
        """Serves a private copy of `store`; returns the process."""
        with socket.socket() as probe:
            if probe.connect_ex(("127.0.0.1", self.port)) == 0:
                sys.exit(f"port {self.port} is taken; give --port")
        served = self.out / f"served-{self.port}"
        runtime = Path(f"{served}.egregore-runtime")
        shutil.rmtree(served, ignore_errors=True)
        shutil.rmtree(runtime, ignore_errors=True)
        shutil.copytree(store, served)
        command = [self.eg, "daemon", "run", "--data-dir", served, "--port", self.port]
        if profile:
            command = ["valgrind", "--tool=callgrind", f"--callgrind-out-file={profile}",
                       "--toggle-collect=aletheia_egregore::daemon::apply_write", *command]
        with open(self.out / f"daemon-{self.port}.log", "w") as log:
            daemon = subprocess.Popen([str(part) for part in command], stdout=log, stderr=log)
        atexit.register(daemon.kill)
        for _ in range(2400):
            if daemon.poll() is not None:
                break
            try:
                self.token = json.loads((runtime / "egregored.json").read_text())["token"]
                self.request("/v1/health")
                return daemon
            except (OSError, ValueError, KeyError):
                time.sleep(0.25)
        daemon.kill()
        sys.exit(f"the daemon did not start; see {self.out}/daemon-{self.port}.log")

    def request(self, path, body=None):
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}",
            data=None if body is None else json.dumps(body).encode(),
            headers={"Authorization": f"Bearer {self.token}", "Content-Type": "application/json"})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(request, timeout=3600) as answer:
                return answer.read().decode()
        except urllib.error.HTTPError as refused:
            return refused.read().decode()

    def write(self, label, records):
        body = {"request_id": label, "agent_id": "ledger", "session_id": "ledger",
                "idempotency_key": label, "domain": "agent_memory", "created_at": WHEN,
                "payload": {"records": records}}
        while '"write_pending"' in (answer := self.request("/v1/records/ingest", body)):
            time.sleep(1)
        return answer

    def read_the_store(self):
        """Asks a verb that reads the store, which the daemon then keeps until
        the next write."""
        answer = self.request("/v1/query", {
            "request_id": "read", "verb": "symbol_by_name", "params": {"name": "Version"},
            "budget": {"timeout_ms": 3600000}})
        if not json.loads(answer).get("ok"):
            sys.exit(answer)

    # ---- the writes -------------------------------------------------------

    def linked(self, name, target, **link):
        """A claim about `target`, with `link` over its evidence link."""
        records = self.claim(name, [target])
        for record in records:
            for stored in record.get("evidence_links") or []:
                stored.update(link)
                if link.get("target_repo_relative_path"):
                    del stored["target_record_id"]
        # `eg write` made the edge of the link that was changed.
        return [record for record in records if record["record_type"] == "node"]

    def writes(self, graph):
        """The measured writes: a label and the records of each."""
        records = records_of(graph)
        ids = symbols(records)
        symbol = ids[len(ids) // 2]
        node = next(r for r in records if r["id"] == symbol and r["record_type"] == "node")
        at = node["temporal"]["git_commit"]
        plain = symbols(records_of(self.scanned()[1]))[0]
        yield "plain", self.linked("plain", plain)
        yield "cited", self.linked("cited", symbol)
        yield "pinned", self.linked("pinned", symbol, as_of_commit=at)
        # The claims of one agent share the records of the agent and its session.
        batch = {record["id"]: record for n in range(20) for record in
                 self.linked(f"batch{n}", ids[n * len(ids) // 20])}
        yield "batch", list(batch.values())
        # What a feed does each time it catches up: the store holds all of it.
        yield "resent", list(batch.values())
        yield "place", self.linked(
            "place", symbol, target_repo_relative_path=node["repo_relative_path"],
            target_span=node["span"], target_git_commit=at)
        # Last, and only its instructions count: the calls that its read of the
        # store makes, outside `apply_write`, are in a later dump.
        yield "kept", self.linked("kept", symbol)

    def more_writes(self, graph):
        """Every 40th symbol, file and commit, with and without a pin."""
        records = [r for r in records_of(graph) if r["record_type"] == "node"]
        commits = sorted({r["temporal"]["git_commit"] for r in records if r.get("temporal")})
        for kind in ("Symbol", "File", "Commit", "Repository"):
            ids = sorted({r["id"] for r in records if r["kind"] == kind})
            for n, target in enumerate(ids[:: max(1, len(ids) // 12)]):
                yield f"{kind}{n}", self.linked(f"{kind}{n}", target)
                for pin in (0, len(commits) // 2, -1):
                    yield (f"{kind}{n}@{pin}",
                           self.linked(f"{kind}{n}@{pin}", target, as_of_commit=commits[pin]))
        known = next(r["id"] for r in records if r["kind"] == "Symbol")
        yield "no-commit", self.linked("no-commit", known, as_of_commit="0" * 40)
        yield "no-target", self.linked("no-target", known[:-8] + "0" * 8)
        # One batch that writes a new version of what it cites.
        newer = json.loads(json.dumps(next(r for r in records if r["id"] == known)))
        newer["temporal"]["git_commit"] = "f" * 40
        newer["temporal"]["valid_time"] = "2027-01-01T00:00:00Z"
        yield "newer", [newer, *self.linked("newer", known)]

    # ---- the two reports --------------------------------------------------

    def counters(self, sizes, only):
        print(f"{'store':<8} {'write':<8} {'Ir':>15} {'check_ir':>15} {'decoded':>9} {'edges':>9} {'allocs':>10}")
        for size in sizes:
            store, graph = self.store(f"h{size}")
            writes = [write for write in self.writes(graph) if not only or write[0] in only]
            profile = self.out / f"cg.{self.port}.h{size}"
            for old in self.out.glob(f"{profile.name}*"):
                old.unlink()
            daemon = self.serve(store, profile)
            # Callgrind counts calls while it does not collect: the first dump
            # takes away those of opening the store.
            self.dump(daemon)
            for n, (label, records) in enumerate(writes, 2):
                if label == "kept":
                    self.read_the_store()
                answer = json.loads(self.write(label, records))
                if not answer.get("ok") or answer["result"]["failed"]:
                    sys.exit(f"{label}: {answer}")
                self.dump(daemon)
                print(f"h{size:<7} {label:<8} " + report(Path(f"{profile}.{n}")), flush=True)
            daemon.terminate()
            daemon.wait()

    @staticmethod
    def dump(daemon):
        run("callgrind_control", "-d", daemon.pid)

    def equivalence(self, sizes):
        text = self.out / f"equivalence-{self.port}.txt"
        answers = 0
        with open(text, "w") as out:
            for name in [*(f"h{size}" for size in sizes), "churn", "shared", "versions"]:
                store, graph = self.store(name)
                if name == "churn":
                    graph = self.out / "churn.jsonl"
                graphs = [graph] + ([self.out / "fork.jsonl"] if name == "shared" else [])
                writes = [write for each in graphs
                          for write in (*self.writes(each), *self.more_writes(each))]
                daemon = self.serve(store)
                for n, (label, records) in enumerate(writes):
                    if n % 5 == 0:
                        self.read_the_store()
                    answer = self.write(f"{n}.{label}", records)
                    out.write(f"== {name} {n} {label}\n{answer}\n")
                    answers += 1
                held = self.request("/v1/records")
                out.write(f"== {name} records\n{CLOCK_FIELDS.sub('', held)}\n")
                daemon.terminate()
                daemon.wait()
        digest = hashlib.sha256(text.read_bytes()).hexdigest()
        print(f"equivalence: {digest}  ({answers} writes, {text.stat().st_size} bytes)")


def symbols(records):
    return sorted({r["id"] for r in records if r.get("kind") == "Symbol"})


def report(profile):
    """The counters of one callgrind dump."""
    lines = run("callgrind_annotate", "--inclusive=yes", "--threshold=100", profile)
    total = check = 0
    for line in lines.splitlines():
        if spent := re.match(r"\s*([\d,]+) \(", line):
            spent = int(spent[1].replace(",", ""))
            if "PROGRAM TOTALS" in line:
                total = spent
            elif re.search(r"::validate_and_synthesize_evidence_edges( |$)", line):
                check = max(check, spent)
    # Callees carry a number and, once, a name: "cfn=(12) name", then "calls=N ...".
    names, callee, decoded, edges, allocs = {}, "", 0, 0, 0
    with open(profile) as body:
        for line in body:
            if fn := re.match(r"c?fn=\((\d+)\)(?: (.*))?", line):
                if fn[2]:
                    names[fn[1]] = fn[2]
                callee = names[fn[1]]
            elif line.startswith("calls="):
                calls = int(line[6:].split()[0])
                if re.search(r"::read_(node|edge|tombstone)_record_internal$", callee):
                    decoded += calls
                elif callee.endswith("::AletheiaDB>::get_edge") or callee.endswith(
                        "::AletheiaDB::get_edge"):
                    edges += calls
                elif re.search(r"__rust_alloc(_zeroed)?$", callee):
                    allocs += calls
    return f"{total:>15} {check:>15} {decoded:>9} {edges:>9} {allocs:>10}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("corpus")
    parser.add_argument("--eg", default="target/release/eg")
    parser.add_argument("--out-dir", default="/tmp/eg-claim-write-perf")
    parser.add_argument("--sizes", default="100,200,400")
    parser.add_argument("--only", help="the writes to count, such as cited,batch")
    parser.add_argument("--port", type=int, default=47951)
    parser.add_argument("--equivalence", action="store_true")
    options = parser.parse_args()
    harness = Harness(options)
    sizes = [int(size) for size in options.sizes.split(",")]
    if options.equivalence:
        harness.equivalence(sizes)
    else:
        harness.counters(sizes, options.only and options.only.split(","))


if __name__ == "__main__":
    main()
