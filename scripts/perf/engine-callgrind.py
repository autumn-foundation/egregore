#!/usr/bin/env python3
"""Deterministic-counter harness for `eg serve --engine` (Ledger).

One process has the new store open, takes the feeds and answers the tools
(docs/cli/serve.md, "One service"). For each size this script:

  1. builds one store through the routes of the server (uninstrumented, reused
     by later runs): the newest commits of semver, ripgrep and itoa by the code
     feed, and then DAYS days of what a fleet sends: per day 24 hours of the log
     of one agent (12 kinds of error with 8 frames each), 24 hours of 30 kinds
     of span, 50 runs, 50 board posts, 10 tasks and 20 claims about functions;
  2. serves a private copy under callgrind and sends each request of
     `requests()` once, with a profile dump after each. The first request after
     a dump pays for what the server does in the background, which is little;
  3. prints for each request:
       Ir       instructions of the whole process;
       views    inclusive Ir of `View::new`, which lists the repositories;
       links    inclusive Ir of `Store::links` and `Store::links_of`;
       reads    nodes and links read from the engine: calls of
                `AletheiaDB::get_node` and `AletheiaDB::get_edge`. The rows that
                a query of the engine reads are not in it.

With `--equivalence` it sends a wider set of requests, refused ones too, to an
uninstrumented server over a copy of the smallest store and over an empty one.
Then it reads every node and every link of both. It prints the sha256 of all of
it. Two binaries with one hash answered, and stored, the same. The numbers and
times that come from the clock are masked. Use one --out for both.

Wall-clock is NOT a counter here (shared vCPUs).

Usage:
  scripts/perf/engine-callgrind.py <corpus-dir> [--eg <path-to-eg>]
      [--out <dir>] [--days 7,28,112] [--only <request>,..] [--equivalence]

<corpus-dir> has clones of github.com/dtolnay/semver, BurntSushi/ripgrep and
dtolnay/itoa with all blobs (no `--filter`). Recorded numbers and pins:
docs/perf/engine-baselines.md. Each size is one process, so three calls with
one size each can run at the same time, once `code.done` is there.
"""
import argparse
import atexit
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path

# The kinds of span, and of error in a log.
KINDS, LOG_KINDS = 30, 12
TOKEN = "x" * 40
START = datetime(2026, 1, 1, tzinfo=timezone.utc)
REPOS = {"dtolnay/semver": ("semver", 200), "BurntSushi/ripgrep": ("ripgrep", 60), "dtolnay/itoa": ("itoa", 60)}
CODE = "BurntSushi/ripgrep"
FILES = ["crates/searcher/src/searcher/mod.rs", "crates/core/main.rs", "crates/globset/src/lib.rs"]


def lines(rows):
    return "".join(json.dumps(row) + "\n" for row in rows)


def stamp(at):
    return at.strftime("%Y-%m-%dT%H:%M:%SZ")


def word(n):
    return "".join(chr(ord("a") + int(d)) for d in str(n))


def log(at, kinds):
    """An hour of the log of an agent: each kind of error, with a backtrace."""
    out = []
    for kind in kinds:
        out.append(f"{stamp(at)} ERROR {word(kind)} went wrong\nstack backtrace:")
        for frame in range(8):
            line = kind * 7 % 600 + frame * 9 + 1
            out.append(f"   {frame}: rg::run{frame}\n             at ./{FILES[kind % 3]}:{line}")
    return "\n".join(out) + "\n"


def spans(at, kinds):
    return lines({
        "format": "span-rollup/1", "service": "rg", "name": f"run {word(kind)}", "hour": stamp(at),
        "count": 9, "errors": 1, "error_kinds": ["timeout"], "p50_us": 1200, "p95_us": 48000,
        "max_us": 91000, "histogram": {"base_us": 1, "counts": [[10, 9]]}, "exemplars": [],
        "agents": ["scout"], "code": {"path": FILES[kind % 3], "line": kind * 7 % 600 + 1},
    } for kind in kinds)


def runs(at, numbers):
    return lines({
        "format": "littleguy-run/1", "agent": "scout", "session": f"s{n // 20}", "run": f"r{n}",
        "trigger": "chat", "started_at": stamp(at), "finished_at": stamp(at + timedelta(seconds=90)),
        "outcome": "ok", "tools": [{"name": "run_code", "calls": 2, "errors": 0}], "error_kinds": [],
    } for n in numbers)


def posts(at, numbers):
    return lines({
        "format": "board-post/1", "board": "b", "thread": f"t{n // 30}", "post": f"p{n}", "author": "scout",
        "at": stamp(at), "text": f"Post {n} about the code",
    } for n in numbers)


def project(tasks, closed=0, *more):
    rows = [{"kind": "header", "schema_version": 1, "project_slug": "fleet", "created_at": stamp(START)}]
    for n in range(tasks):
        at = stamp(START + timedelta(hours=n))
        rows.append({"kind": "task", "local_id": str(n), "title": f"Task {n}", "body": "What to do.",
                     "status": "closed_completed" if n < closed or n % 4 else "open", "priority": "low",
                     "assignees": [], "labels": [], "created_at": at, "updated_at": at})
    return lines([*rows, *more])


class Server:
    def __init__(self, eg, store, logs, profile=None):
        command = [eg, "serve", "--engine", "--listen", "127.0.0.1:0", "--allow-local-remotes",
                   "--data-dir", store, "--repo-path", logs]
        if profile:
            command = ["valgrind", "--tool=callgrind", f"--callgrind-out-file={profile}", *command]
        self.process = subprocess.Popen([str(c) for c in command], stdout=subprocess.PIPE,
                                        stderr=open(logs / "server.log", "a"), text=True,
                                        env={**os.environ, "EGREGORE_SERVE_TOKEN": TOKEN})
        atexit.register(self.process.kill)
        line = self.process.stdout.readline()
        if not line:
            sys.exit(f"the server did not start; see {logs}/server.log")
        self.base = "http://" + json.loads(line)["listening"]
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def request(self, path, body=None):
        if isinstance(body, dict):
            body = json.dumps(body)
        request = urllib.request.Request(self.base + path, data=None if body is None else body.encode(), headers={
            "Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream", "Egregore-Author": "agent=scout; session=s1"})
        try:
            with self.opener.open(request, timeout=3600) as answer:
                return answer.read().decode()
        except urllib.error.HTTPError as refused:
            return refused.read().decode()

    def feed(self, path, body):
        answer = self.request(path, body)
        if '"ok":true' not in answer:
            sys.exit(f"{path}: {answer}")
        return answer

    def code(self, repo, remote, commits):
        self.request("/feed/code", {"repo": repo, "remote": f"file://{remote}", "max_commits": commits})
        while True:
            state = json.loads(self.request("/feed/status"))["repos"][repo]
            if state["state"] != "running":
                break
            time.sleep(0.5)
        if state["state"] != "done":
            sys.exit(f"{repo}: {state}")

    def call(self, tool, **arguments):
        answer = json.loads(self.request("/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                                  "params": {"name": tool, "arguments": arguments}}))
        return answer["result"]["content"][0]["text"] if "result" in answer else json.dumps(answer)

    def rows(self, text):
        """All rows of a question about one thing, which the text returns last."""
        column = text.split()[-1]
        rows, asked = [], {"text": text}
        while True:
            page = json.loads(self.call("query", limit=1000, **asked))
            if not page["ok"]:
                sys.exit(f"{text}: {page}")
            rows += page["rows"]
            if not page["cursor"]:
                return [row[column] for row in rows]
            asked = {"cursor": page["cursor"]}

    def stop(self):
        self.process.terminate()
        self.process.wait(600)


def claim(server, n, symbols):
    """What an agent found about a function. One claim of ten is about the first one."""
    common = dict(agent_kind="other", observed_at=stamp(START + timedelta(minutes=30 * n)),
                  source_handle=f"runs/{n}", text=f"What number {n} found")
    symbol = symbols[0 if n % 10 == 0 else n * 7 % len(symbols)]
    if n % 3 == 0:
        return server.call("record_failure", failure_kind="assumption_rejected", failed_on=[symbol], **common)
    return server.call("record_observation", confidence=0.8,
                       evidence=[{"target_record_id": symbol, "target_domain": "codegraph"}], **common)


def build(options, days):
    """The store of that many days, built once. All sizes share the code."""
    store, done = options.out / f"d{days}.store", options.out / f"d{days}.done"
    if done.exists():
        return store
    shutil.rmtree(store, ignore_errors=True)
    code = options.out / "code.store"
    if not (options.out / "code.done").exists():
        shutil.rmtree(code, ignore_errors=True)
        server = Server(options.eg, code, options.out)
        for repo, (name, commits) in REPOS.items():
            server.code(repo, options.corpus / name, commits)
        symbols = server.rows("MATCH (s:Symbol) WHERE s.live = true AND s.kind = 'function' RETURN s")
        symbols = sorted(({"id": s["id"], "name": s["name"]} for s in symbols), key=lambda s: s["id"])
        (options.out / "symbols.json").write_text(json.dumps(symbols))
        server.stop()
        (options.out / "code.done").touch()
    shutil.copytree(code, store)
    server = Server(options.eg, store, options.out)
    server.feed("/feed/project", project(days * 10))
    symbols = [symbol["id"] for symbol in json.loads((options.out / "symbols.json").read_text())]
    for day in range(days):
        at = START + timedelta(days=day)
        hours = [at + timedelta(hours=hour) for hour in range(24)]
        server.feed("/feed/logs?agent=scout", "".join(log(hour, range(LOG_KINDS)) for hour in hours))
        server.feed(f"/feed/spans?repo={CODE}", "".join(spans(hour, range(KINDS)) for hour in hours))
        server.feed("/feed/runs", runs(at, range(day * 50, day * 50 + 50)))
        server.feed("/feed/board", posts(at, range(day * 50, day * 50 + 50)))
        for n in range(day * 20, day * 20 + 20):
            answer = claim(server, n, symbols)
            if '"ok":true' not in answer:
                sys.exit(answer)
    server.stop()
    done.touch()
    return store


def requests(options, server, days):
    """The measured requests: a name, and what sends it."""
    at = START + timedelta(days=days)
    syms = json.loads((options.out / "symbols.json").read_text())
    first, other = syms[0], syms[len(syms) // 2]
    task = min(t["id"] for t in server.rows("MATCH (t:Task) WHERE t.status = 'open' RETURN t"))
    feed, call = server.feed, server.call
    yield "warm", lambda: call("inspect_store")
    yield "log_hour", lambda: feed("/feed/logs?agent=scout", log(at, range(LOG_KINDS)))
    yield "log_again", lambda: feed("/feed/logs?agent=scout", log(at, range(LOG_KINDS)))
    yield "span_hour", lambda: feed(f"/feed/spans?repo={CODE}", spans(at, range(KINDS)))
    yield "runs", lambda: feed("/feed/runs", runs(at, range(days * 50, days * 50 + 10)))
    yield "posts", lambda: feed("/feed/board", posts(at, range(days * 50, days * 50 + 10)))
    yield "project", lambda: feed("/feed/project", project(days * 10 + 1))
    yield "claim", lambda: claim(server, days * 20 + 1, [s["id"] for s in syms])
    yield "blast_claimed", lambda: call("blast_radius", handle=first["id"])
    yield "blast_other", lambda: call("blast_radius", handle=other["id"])
    yield "blast_file", lambda: call("blast_radius", handle=FILES[1])
    yield "context", lambda: call("symbol_context", symbol_name=other["name"])
    yield "symbol_at", lambda: call("symbol_at", symbol_name=other["name"], as_of="2200-01-01T00:00:00Z")
    yield "neighbors", lambda: call("node_neighbors", id=other["id"])
    yield "browse", lambda: call("browse_nodes")
    yield "failures", lambda: call("failure_history", handle=first["id"])
    yield "task", lambda: call("task_evidence", id_or_handle=task)
    yield "hot_paths", lambda: call("hot_paths")
    yield "inspect", lambda: call("inspect_store")
    yield "fresh", lambda: call("store_freshness")


def profile_of(dump, *functions):
    """The counters in one dump of callgrind: the total, and then those of the
    table, or the inclusive Ir and the calls of each of `functions`."""
    names, calls, total, callee = {}, {}, 0, None
    with open(dump) as profile:
        for line in profile:
            line = line.rstrip()
            if line.startswith("cfn="):
                number, _, name = line[4:].partition(" ")
                callee = number
                names.setdefault(number, name) if name else None
            elif line.startswith("fn="):
                number, _, name = line[3:].partition(" ")
                names.setdefault(number, name) if name else None
            elif line.startswith("calls="):
                count = int(line[6:].split()[0])
                cost = int(next(profile).split()[1])
                before = calls.get(callee, (0, 0))
                calls[callee] = (before[0] + count, before[1] + cost)
            elif line.startswith(("summary:", "totals:")):
                total = int(line.split()[1])

    def of(pattern, field):
        return sum(call[field] for number, call in calls.items()
                   if re.search(pattern, names.get(number, "")))

    if functions:
        return total, *((of(function, 1), of(function, 0)) for function in functions)
    return (total, of(r"tools::view::View::new$", 1), of(r"Store::links(_of)?$", 1),
            of(r"AletheiaDB>::get_(node|edge)$", 0))


def copy_of(store, name):
    served = store.parent / name
    shutil.rmtree(served, ignore_errors=True)
    shutil.copytree(store, served)
    return served


def counters(options, days):
    store = build(options, days)
    served = copy_of(store, f"served.d{days}")
    for old in options.out.glob(f"cg.d{days}.*"):
        old.unlink()
    server = Server(options.eg, served, options.out, options.out / f"cg.d{days}.out")
    # The names come from the profile, so the setup of `requests` is in the first dump.
    todo = list(requests(options, server, days))

    def dump(name):
        known = set(options.out.glob(f"cg.d{days}.*"))
        subprocess.run(["callgrind_control", "-d", str(server.process.pid)], check=True, capture_output=True)
        [new] = set(options.out.glob(f"cg.d{days}.*")) - known
        return new.rename(options.out / f"cg.d{days}.{name}")

    dump("start")
    for name, send in todo:
        if options.only and name not in options.only:
            continue
        answer = send()
        if '"ok":true' not in answer:
            sys.exit(f"{name}: {answer[:400]}")
        ir, views, links, reads = profile_of(dump(name))
        print(f"d{days:<4} {name:<14} {ir:>12} {views:>11} {links:>12} {reads:>7}", flush=True)
    server.process.kill()


def wide(options, server, days):
    """Many requests of each kind, good and bad ones."""
    at = START + timedelta(days=days)
    feed, call = server.request, server.call
    criterion = {"kind": "acceptance_criterion", "local_id": "c1", "parent_task_local_id": "1", "ordinal": 1,
                 "text": "works", "status": "unverified", "updated_at": stamp(at)}

    def task(status, when, **more):
        return {"kind": "task", "local_id": "odd", "title": "Odd", "body": "", "status": status, "priority": "low",
                "assignees": [], "labels": [], "created_at": stamp(START), "updated_at": stamp(when), **more}

    later = at + timedelta(hours=1)
    yield feed("/feed/logs?agent=scout", log(at, range(LOG_KINDS)))
    yield feed("/feed/logs?agent=scout", log(at, range(LOG_KINDS)))
    yield feed("/feed/logs?agent=scout", log(later, range(4, LOG_KINDS + 4)) + log(at, range(3)))
    yield feed("/feed/logs?agent=vesper", log(at, range(3)))
    yield feed("/feed/logs?agent=../x", log(at, range(3)))
    yield feed(f"/feed/spans?repo={CODE}", spans(at, range(KINDS)))
    yield feed("/feed/spans", spans(at, range(3)))
    yield feed("/feed/runs", runs(at, range(5)))
    yield feed("/feed/runs", runs(later, range(5)) + "{}\n")
    yield feed("/feed/board", posts(at, range(5)))
    # A task that names two others, then one, then none.
    yield feed("/feed/project", project(5, 0, task("open", at, depends_on=["1", "2"]), criterion))
    yield feed("/feed/project", project(5, 3, task("open", later, depends_on=["2"]), criterion))
    yield feed("/feed/project", project(5, 3, task("closed_completed", later + timedelta(hours=1))))
    symbols = json.loads((options.out / "symbols.json").read_text())
    picked = symbols[:2] + symbols[:: len(symbols) // 12]
    ids = [symbol["id"] for symbol in picked]
    for n in range(9):
        yield claim(server, 9000 + n, ids)
    yield claim(server, 1, ["Symbol:" + "0" * 32])
    handles = [*ids, *FILES, "src/lib.rs", "1", "no such code", "Symbol:" + "0" * 32]
    for label in ("Repo", "File", "Task", "Observation", "Failure", "ErrorSignature", "SpanSignature", "Commit"):
        nodes = sorted(node["id"] for node in server.rows(f"MATCH (n:{label}) RETURN n"))
        handles += nodes[:: max(1, len(nodes) // 4)]
    for repo in (None, *REPOS, "ripgrep", "littleguy/scout", "none/such"):
        scope = {"repo": repo} if repo else {}
        for handle in handles if repo is None else [*FILES, picked[3]["name"]]:
            yield call("blast_radius", handle=handle, **scope)
        yield call("hot_paths", **scope)
        yield call("hot_paths", under="crates/core", **scope)
        for text in ({}, {"text": "parse"}, {"kind": "Repo"}, {"limit": 5}):
            yield call("browse_nodes", **text, **scope)
    for handle in handles:
        yield call("node_neighbors", id=handle)
        yield call("failure_history", handle=handle)
        yield call("task_evidence", id_or_handle=handle)
    for symbol in picked:
        yield call("symbol_context", symbol_name=symbol["name"])
        for moment in ("2200-01-01T00:00:00Z", "2020-01-01T00:00:00Z"):
            yield call("symbol_at", symbol_name=symbol["name"], as_of=moment)
    yield call("inspect_store")
    yield call("store_freshness")


def all_of(server):
    """Every node and every link of the store, sorted."""
    for label in json.loads(server.call("query"))["nodes"]:
        rows = server.rows(f"MATCH (n:{label}) RETURN n")
        yield from sorted(json.dumps(row, sort_keys=True) for row in rows)
        rows = server.rows(f"MATCH (n:{label})-[r]->(m) RETURN r")
        yield from sorted(json.dumps(row, sort_keys=True) for row in rows)


def equivalence(options, days):
    now = time.time()
    today = stamp(datetime.fromtimestamp(now, timezone.utc))

    def masked(text):
        text = re.sub(r"\b\d{16}\b", lambda n: "NOW" if int(n[0]) >= now * 1e6 - 1e6 else n[0], text)
        return re.sub(r"\b2\d{3}-\d\d-\d\dT[0-9:.]+Z", lambda t: "NOW" if today <= t[0] < "2199" else t[0], text)

    build(options, days)
    empty = options.out / "empty.store"
    empty.mkdir(exist_ok=True)
    sums, count = hashlib.sha256(), 0
    with open(options.out / "equivalence.txt", "w") as out:
        for store in (options.out / f"d{days}.store", empty):
            server = Server(options.eg, copy_of(store, "served.eq"), options.out)
            for rows in (wide(options, server, days), all_of(server)):
                before = count
                for row in rows:
                    line = masked(row) + "\n"
                    out.write(line)
                    sums.update(line.encode())
                    count += 1
                print(f"{store.name}: {count - before} rows")
            server.stop()
    print(f"sha256 {sums.hexdigest()}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("corpus", type=Path)
    parser.add_argument("--eg", type=Path, default=Path("target/release/eg"))
    parser.add_argument("--out", type=Path, default=Path("/tmp/eg-engine-perf"))
    parser.add_argument("--days", type=lambda text: [int(n) for n in text.split(",")], default=[7, 28, 112])
    parser.add_argument("--only", type=lambda text: text.split(","))
    parser.add_argument("--equivalence", action="store_true")
    options = parser.parse_args()
    options.corpus, options.eg, options.out = (
        path.resolve() for path in (options.corpus, options.eg, options.out))
    options.out.mkdir(parents=True, exist_ok=True)
    if options.equivalence:
        return equivalence(options, options.days[0])
    print(f"{'size':<5} {'request':<14} {'Ir':>12} {'views':>11} {'links':>12} {'reads':>7}")
    for days in options.days:
        counters(options, days)


if __name__ == "__main__":
    main()
