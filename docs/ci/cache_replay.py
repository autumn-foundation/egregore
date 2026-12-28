#!/usr/bin/env python3
"""Replay CI's build caches under a save policy. See docs/ci/test-health.md.

  cache_replay.py collect --since 2026-12-26T18:00 > events.tsv   (needs `gh`)
  cache_replay.py replay events.tsv --save all|trunk

GitHub keeps 10 GiB of caches for a repository and evicts the least recently
used. A cache saved by a pull request can be read by that pull request only;
one saved by trunk can be read by every run. `replay` starts with the caches
that the log shows were there: every key whose first use was a full hit, as
trunk's. It does not see cancelled jobs, which restore but never save, nor
the 83 MB embedding-model cache.
"""

import argparse
import collections
import concurrent.futures
import json
import re
import subprocess
import sys

REPO = "repos/autumn-foundation/egregore"
LIMIT = 10 * 1024**3
FIELDS = "saved_at restored_at run workflow scope job key found bytes".split()
Event = collections.namedtuple("Event", FIELDS)
ANSI = re.compile(r"\x1b\[[0-9;]*m")
STAMP = re.compile(r"^(\S+?Z) ", re.M)


def gh(path):
    return subprocess.run(
        ["gh", "api", path], check=True, capture_output=True, text=True
    ).stdout


def parse_log(log):
    """The key a job wanted, what it found, the archive size, and both times."""
    log = ANSI.sub("", log)
    group = re.search(r"##\[group\]Cache Configuration.*?##\[endgroup\]", log, re.S)
    key = re.search(r"Cache Key:\n\S+ +(\S+)", group.group(0)) if group else None
    if not key:
        return None
    hit = re.search(r'Restored from cache key "[^"]+" full match: (\w+)', log)
    found = "miss" if not hit else "full" if hit.group(1) == "true" else "partial"
    sent = re.findall(r"Sent \d+ of (\d+) \(100", log)
    # A hit reports its size after `Restoring cache`; an earlier `Cache Size`
    # line, if any, is another action's.
    held = re.findall(r"Cache Size: ~\d+ MB \((\d+) B\)", log)
    size = sent[-1] if sent else max(held, key=int, default="0")
    restored = [m for m in STAMP.finditer(log) if m.start() < log.index("Cache Key:")]
    return key.group(1), found, size, restored[-1].group(1)


def job_event(run, workflow, job):
    row = parse_log(gh(f"{REPO}/actions/jobs/{job['id']}/logs"))
    if not row:
        return None
    key, found, size, restored_at = row
    # A tag push restores like trunk but saves to its own scope; none is here.
    scope = "trunk" if run["event"] == "push" else run["head_branch"]
    return Event(
        job["completed_at"], restored_at, run["id"], workflow, scope,
        job["name"], key, found, size,
    )  # fmt: skip


def collect(since):
    """One event for each successful job that used rust-cache."""
    jobs = []
    for workflow in ("ci.yml", "release.yml"):
        query = f"created=%3E%3D{since}&per_page=100"
        path = f"{REPO}/actions/workflows/{workflow}/runs?{query}"
        for page in range(1, 11):
            runs = json.loads(gh(f"{path}&page={page}"))["workflow_runs"]
            for run in runs:
                of_run = gh(f"{REPO}/actions/runs/{run['id']}/jobs?per_page=100")
                for job in json.loads(of_run)["jobs"]:
                    if job["conclusion"] == "success":
                        jobs.append((run, workflow, job))
            if len(runs) < 100:
                break
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        events = [e for e in pool.map(lambda job: job_event(*job), jobs) if e]
    return sorted(events, key=lambda e: (e.restored_at, e.job))


def replay(events, save, limit=LIMIT):
    """Yield (event, found) with `found` as the policy `save` would have it."""
    store = {}  # (scope, key) -> [last used, bytes]
    first = {}
    for event in sorted(events, key=lambda e: e.restored_at):
        first.setdefault(event.key, event)
    for event in first.values():
        if event.found == "full":
            store["trunk", event.key] = [event.restored_at, int(event.bytes)]
    steps = [(e.restored_at, 0, e) for e in events]
    steps += [(e.saved_at, 1, e) for e in events]
    exact = set()
    for at, is_save, event in sorted(steps, key=lambda s: (s[0], s[1], s[2].job)):
        scopes = (event.scope, "trunk")
        if not is_save:
            prefix = event.key.rsplit("-", 1)[0]
            full = [(s, event.key) for s in scopes if (s, event.key) in store]
            near = [k for k in store if k[0] in scopes and k[1].startswith(prefix)]
            if full:
                exact.add(id(event))
            used = full[0] if full else max(near, key=lambda k: store[k], default=None)
            if used:
                store[used][0] = at
            yield event, "full" if full else "partial" if near else "miss"
        elif id(event) not in exact and (save == "all" or event.scope == "trunk"):
            store.setdefault((event.scope, event.key), [at, int(event.bytes)])
            while sum(size for _, size in store.values()) > limit:
                del store[min(store, key=lambda k: store[k])]


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("collect")
    command.add_argument("--since", required=True)
    command = commands.add_parser("replay")
    command.add_argument("events")
    command.add_argument("--save", choices=["all", "trunk"], required=True)
    command.add_argument("--limit", type=int, default=LIMIT)
    args = parser.parse_args()
    if args.command == "collect":
        print("\t".join(FIELDS))
        for event in collect(args.since):
            print("\t".join(map(str, event)))
        return
    with open(args.events, encoding="utf-8") as rows:
        events = [Event(*row.rstrip("\n").split("\t")) for row in rows][1:]
    counts = collections.Counter()
    for event, found in replay(events, args.save, args.limit):
        if event.workflow == "ci.yml":
            counts["replayed", found] += 1
            counts["observed", event.found] += 1
            counts["agree"] += found == event.found
    total = sum(n for k, n in counts.items() if k[0] == "observed")
    for source in ("observed", "replayed"):
        row = "  ".join(f"{f} {counts[source, f]}" for f in ("full", "partial", "miss"))
        print(f"{source:9} {row}  of {total}")
    print(f"replay agrees with the log on {counts['agree']} of {total}")


if __name__ == "__main__":
    sys.exit(main())
