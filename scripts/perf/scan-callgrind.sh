#!/usr/bin/env bash
# Deterministic-counter harness for the `eg scan` workload (Bolt).
#
# Runs one `eg scan <repo>` under valgrind callgrind (instruction counts) and,
# with --dhat, under valgrind DHAT (allocation counts). Wall-clock time is NOT
# measured: it is inadmissible on shared vCPUs. Prints one summary line per
# tool plus a sha256 of the scan output with the four wall-clock stamps a scan
# writes (`producer_started_at`, `valid_time`, `scanned_at`,
# `coverage_generation`) masked, so a before/after pair can prove the graph is
# otherwise byte-identical.
#
# Usage:
#   scripts/perf/scan-callgrind.sh <repo-dir> [--history <N>] [--dhat] [--strace]
#                                  [--peak] [--focus <function>]
#                                  [--eg <path-to-eg>] [--out-dir <dir>]
#
# --focus <function> also prints the inclusive Ir of the function whose name
# ends with <function> (`rust::bare_simple_name_is_ambiguous`), its share of
# the scan and how often it was called. It needs a binary with line tables and
# a function that was not inlined and does not recurse.
#
# --history <N> profiles `eg scan-history <repo> --max-commits <N>` instead of
# `eg scan` (the history replay workload). --strace adds one run under
# `strace -f -c` and prints the syscall total plus the number of child
# processes spawned (`execve` calls minus the eg exec itself; every one is a
# read-only `git` plumbing command during a history replay).
#
# --peak adds one run outside valgrind and prints the peak resident memory of
# the process (`VmHWM`, as `wait4` reports it). The Rust heap is jemalloc's
# (ADR 0022), which valgrind's DHAT does not see, so this is the number for a
# claim about memory. It repeats within about 1%.
#
# Reference workloads (clone once, check out the pinned commit):
#   ripgrep     https://github.com/BurntSushi/ripgrep  3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f
#   serde_json  https://github.com/serde-rs/json       fb0e0849a5f39efdf2847519d762fd130ec9f290
#   pydantic    https://github.com/pydantic/pydantic    779f9c03144d2732b0d7ec792b6a6507525ae098  (Python)
#   caddy       https://github.com/caddyserver/caddy    e3716ae16d2b12a0a797f2d40e5e0d1b2411dc9f  (Go)
#   zod         https://github.com/colinhacks/zod      e3309646b9165cffa3e0af305d9c01f6167bc2da
#               (TypeScript: 515 source files, about 103k lines of .ts)
#   bevy        https://github.com/bevyengine/bevy     bdeecf1d4d5277f2993d9da10d6ecd8f2ae4cacf
#               (Rust with many types and trait impls: scan crates/bevy_ecs,
#               crates/bevy_render and crates/bevy_ui for a series of sizes)
#   tokio       https://github.com/tokio-rs/tokio      96a844a2
#   glam        https://github.com/bitshifter/glam-rs  e8ed32dcd0232b8078b2be91d6fd8f3b99c28842  (0.32.1)
#               (Rust where many types have the same method names, so nearly
#               every record is an ambiguous call edge. For a series of sizes
#               scan a Git repository of Cargo.toml, src/*.rs and some of
#               src/f32, src/f64, src/i32, src/u32)
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/scan-baselines.md.
set -euo pipefail

repo=""
dhat=0
strace_run=0
peak=0
history=""
focus=""
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-scan-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dhat) dhat=1; shift ;;
    --strace) strace_run=1; shift ;;
    --peak) peak=1; shift ;;
    --history) history="$2"; shift 2 ;;
    --focus) focus="$2"; shift 2 ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
if [[ -z "$repo" ]]; then
  echo "usage: $0 <repo-dir> [--history <N>] [--dhat] [--strace] [--peak] [--focus <function>] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
mkdir -p "$out_dir"
name="$(basename "$repo")"
if [[ -n "$history" ]]; then
  name="$name.history$history"
  eg_cmd=(scan-history "$repo" --max-commits "$history")
else
  eg_cmd=(scan "$repo")
fi
head_sha="$(git -C "$repo" rev-parse HEAD 2>/dev/null || echo unknown)"

graph_digest() {
  sed -E 's/"(producer_started_at|valid_time|scanned_at|coverage_generation)":"[^"]*"/"\1":"<masked>"/g' "$1" \
    | LC_ALL=C sort | sha256sum | cut -d' ' -f1
}

cg_out="$out_dir/callgrind.$name.out"
valgrind --tool=callgrind --callgrind-out-file="$cg_out" \
  "$eg_bin" "${eg_cmd[@]}" --out "$out_dir/$name.callgrind.jsonl" --no-index \
  >"$out_dir/callgrind.$name.log" 2>&1
ir="$(grep -E '^summary:' "$cg_out" | awk '{print $2}')"
records="$(wc -l <"$out_dir/$name.callgrind.jsonl" | tr -d ' ')"
echo "callgrind repo=$name head=$head_sha Ir=$ir records=$records graph_sha256=$(graph_digest "$out_dir/$name.callgrind.jsonl")"

if [[ -n "$focus" ]]; then
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg_out" 2>/dev/null \
    | awk -v target="$focus" -v total="$ir" '
        /^ *[0-9,]+ \( *[0-9.]+%\)  </ {
          if (match($0, /\([0-9,]+x\)/)) {
            n = substr($0, RSTART + 1, RLENGTH - 3); gsub(",", "", n); pending += n
          }
          next
        }
        /^ *[0-9,]+ \( *[0-9.]+%\)  \*  / {
          line = $0; sub(/ \[[^][]*\]$/, "", line)
          # Calls are listed only against the function itself, not against the
          # inlined parts of it that other source files hold.
          if (pending && substr(line, length(line) - length(target) + 1) == target) {
            cost = $1; gsub(",", "", cost); sum += cost; calls += pending
          }
          pending = 0; next
        }
        /^$/ { pending = 0 }
        END { printf "focus fn=%s Ir=%.0f share=%.2f%% calls=%d\n", target, sum, 100 * sum / total, calls }
      '
fi

if [[ "$peak" -eq 1 ]]; then
  python3 -I -c '
import resource, subprocess, sys
subprocess.run(sys.argv[2:], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
print(f"peak repo={sys.argv[1]} rss_kib={resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss}")
' "$name" "$eg_bin" "${eg_cmd[@]}" --out "$out_dir/$name.peak.jsonl" --no-index
  rm -f "$out_dir/$name.peak.jsonl"
fi

if [[ "$dhat" -eq 1 ]]; then
  dh_log="$out_dir/dhat.$name.log"
  valgrind --tool=dhat --dhat-out-file="$out_dir/dhat.$name.json" \
    "$eg_bin" "${eg_cmd[@]}" --out "$out_dir/$name.dhat.jsonl" --no-index >"$dh_log" 2>&1
  total="$(grep -E 'Total:' "$dh_log" | head -1 | sed -E 's/.*Total: *//')"
  peak="$(grep -E 'At t-gmax:' "$dh_log" | head -1 | sed -E 's/.*At t-gmax: *//')"
  echo "dhat repo=$name total=[$total] t-gmax=[$peak]"
fi

if [[ "$strace_run" -eq 1 ]]; then
  command -v strace >/dev/null || { echo "strace is required for --strace" >&2; exit 2; }
  st_out="$out_dir/strace.$name.txt"
  strace -f -c -o "$st_out" \
    "$eg_bin" "${eg_cmd[@]}" --out "$out_dir/$name.strace.jsonl" --no-index >/dev/null 2>&1
  syscalls="$(awk '$NF == "total" {print $4}' "$st_out")"
  execs="$(awk '$NF == "execve" {print $4}' "$st_out")"
  # `strace -c` counts each PATH probe of one exec as a failed execve; count
  # successful execs (calls minus errors) and drop the eg process itself.
  exec_errors="$(awk '$NF == "execve" {print ($5 ~ /^[0-9]+$/) ? $5 : 0}' "$st_out")"
  spawned=$(( ${execs:-0} - ${exec_errors:-0} - 1 ))
  echo "strace repo=$name syscalls=$syscalls child_processes=$spawned"
fi
