#!/usr/bin/env bash
# stderr-overhead.sh — ADR-0100 B.6 step 0: an INFORMATIONAL overhead
# measurement of the stderr write path, never a pass/fail gate (ADR-0015
# precedent: "budgets are reported, not gated").
#
# Boots the real (release-built) restact-host binary on an EPHEMERAL port
# with RESTACT_ACCESS_LOG=1 AND RESTACT_ACCESS_LOG_INVOCATIONS=1 — the
# second knob matters: without it a verb POST invocation logs NOTHING via
# `RESTACT_ACCESS_LOG` alone (docs/configuration.md), so the one call site
# this pre-conversion baseline can actually exercise per invocation (the
# `access …` line, `lib.rs`'s TARGET_ACCESS — today the ONLY diagnostic that
# goes through `tracing` rather than a plain `eprintln!`) would never fire.
# With both set, each invocation writes the `tracing`-based `access …` line
# 1:1 (guaranteed — that IS the write path this measurement exists to
# exercise), plus, in principle, one `[guest … log …]` line from the deployed
# verb's own `log()` call — but that second line is NOT 1:1 at this call
# rate: `RESTACT_GUEST_LOG_CEILING_PER_SEC`/`RESTACT_GUEST_LOG_RATE_PER_SEC`/
# `RESTACT_GUEST_LOG_BURST` (ADR-0100 D6, `docs/configuration.md`) throttle
# guest `host.log` lines to a low steady rate with a small burst allowance,
# by design — so a fast sequential run sees only the first few dozen guest
# lines and drops the rest. The sanity check below reports the two counts
# separately for exactly this reason: `access` lines must equal `N * RUNS`
# exactly (enforced PER RUN, not just totalled at the end — see below), while
# `guest` lines are expected to be far fewer and bounded by the ceiling,
# never by `N`. Re-run this same script (same flags) after the LAST B.6
# cluster lands to fill in docs/notes/observability-overhead-2026-09.md's
# "after" row — by then EVERY line here goes through `tracing`, so this same
# measurement recipe becomes the fair pre/post comparison.
#
# Method: deploys one `text/javascript` action verb that calls `log(...)`
# once, then runs N=2000 sequential invocations as ONE `curl` process reusing
# a single kept-alive HTTP connection (a `-K` config file with `next` between
# requests — curl's own idiom for exactly this, distinct from spawning a new
# curl process per request, which would measure fork overhead instead of the
# server's own cost). Stderr is redirected to a FILE (not /dev/null and not
# a pipe this script drains as it goes) so the write itself — not just the
# app-level formatting — is included in what elapses inside the timed
# request loop below. Runs three times and prints the median wall time and
# invocations/s.
#
# Correctness (B.6 step 0 fix round, I-3): the host runs under an EXPLICIT
# environment (`env -i` plus only PATH, HOME and the RESTACT_* vars this
# script itself sets) rather than inheriting the caller's whole shell
# environment — a stray ambient RESTACT_LOG/RESTACT_ISOLATION/OTEL_* etc.
# would otherwise silently change what this recipe measures, with no trace
# in the printed output, defeating the whole point of a later before/after
# re-run. Every `curl -K` request carries a `fail` directive, and after each
# run this script counts that run's OWN `access … status=200` lines and
# ABORTS (non-zero exit, no median printed) unless the count is exactly N —
# a host crash or a non-200 response mid-run would otherwise still produce a
# (wrong) tiny wall time and huge invocations/s, reported as a valid result.
#
# Hazards on THIS box (never violate — see the dispatch brief):
#   - binds an EPHEMERAL port only, never the k3d-claimed dev default;
#   - kills ONLY the PID this script itself started, never by name/pattern;
#   - cleans up ONLY the data dir and temp files THIS script created under a
#     fresh `mktemp`, never any other /tmp path;
#   - never backgrounds itself — run this in the foreground, under `timeout`.
#
# Usage: scripts/perf/stderr-overhead.sh [--n N] [--runs R]
#   --n     invocations per run (default 2000)
#   --runs  number of runs to take the median of (default 3)
#
# No new dependency: uses `cargo`, `curl`, `python3` (to reserve one
# ephemeral port — the same benign-race convention
# `host/tests/adr0100_telemetry_boot.rs`'s `free_port()` uses: bind, read
# back the port, close, and race the small window until this script's own
# `restact-host` binds it for real), and coreutils (`date`, `awk`, `sort`,
# `wc`, `env`, `tail`), all already required elsewhere in this repo's own
# scripts/.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

N=2000
RUNS=3
while [ $# -gt 0 ]; do
  case "$1" in
    --n)
      N="$2"
      shift 2
      ;;
    --runs)
      RUNS="$2"
      shift 2
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

command -v curl >/dev/null 2>&1 || {
  echo "this script needs curl" >&2
  exit 2
}
command -v python3 >/dev/null 2>&1 || {
  echo "this script needs python3 (to reserve an ephemeral port)" >&2
  exit 2
}

echo "building release restact-host…" >&2
cargo build --release -p restact-host >&2

BIN="$ROOT/target/release/restact-host"
[ -x "$BIN" ] || {
  echo "release binary not found at $BIN" >&2
  exit 2
}

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

PORT="$(free_port)"
DATA_DIR="$(mktemp -d "${TMPDIR:-/tmp}/restact-stderr-overhead-data.XXXXXX")"
STDERR_LOG="$(mktemp "${TMPDIR:-/tmp}/restact-stderr-overhead-log.XXXXXX")"
CFG_FILE="$(mktemp "${TMPDIR:-/tmp}/restact-stderr-overhead-cfg.XXXXXX")"
BASE="http://127.0.0.1:$PORT"
VERB="stderroverhead:v"

HOST_PID=""
BOOT_FAILED=0
cleanup() {
  if [ -n "$HOST_PID" ] && kill -0 "$HOST_PID" 2>/dev/null; then
    kill "$HOST_PID" 2>/dev/null || true
    wait "$HOST_PID" 2>/dev/null || true
  fi
  if [ "$BOOT_FAILED" -eq 1 ] && [ -s "$STDERR_LOG" ]; then
    echo "restact-host stderr (last 40 lines, printed before cleanup removes the file):" >&2
    tail -n 40 "$STDERR_LOG" >&2
  fi
  rm -rf "$DATA_DIR"
  rm -f "$STDERR_LOG" "$CFG_FILE"
}
trap cleanup EXIT

# I-3(a): an EXPLICIT environment, not the caller's whole shell environment —
# only PATH, HOME and the RESTACT_* vars this measurement itself needs.
env -i \
  PATH="$PATH" \
  HOME="$HOME" \
  RESTACT_BIND="127.0.0.1:$PORT" \
  RESTACT_DATA_DIR="$DATA_DIR" \
  RESTACT_ACCESS_LOG=1 \
  RESTACT_ACCESS_LOG_INVOCATIONS=1 \
  "$BIN" >/dev/null 2>"$STDERR_LOG" &
HOST_PID=$!

deadline=$((SECONDS + 45))
until curl -sf "$BASE/healthz" >/dev/null 2>&1; do
  if ! kill -0 "$HOST_PID" 2>/dev/null; then
    echo "restact-host exited during boot" >&2
    BOOT_FAILED=1
    exit 1
  fi
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "restact-host did not become healthy in time" >&2
    BOOT_FAILED=1
    exit 1
  fi
  sleep 0.1
done

curl -sf -X POST "$BASE/v1/modules?verb=$VERB&kind=action&lang=text/javascript" \
  -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ log("host.log"); return "ok"; }' >/dev/null

# The config file is identical every run (only N and BASE/VERB, both fixed
# for the whole script), so it is generated ONCE here, in the PARENT shell
# (which inherits the EXIT trap — unlike a `$(run_once)` subshell, which
# does not, so a temp file created inside one leaks on interrupt).
gen_cfg() {
  local i
  {
    i=1
    while [ "$i" -le "$N" ]; do
      printf 'url = "%s/v1/%s"\n' "$BASE" "$VERB"
      printf 'request = "POST"\n'
      printf 'data = "ping"\n'
      printf 'silent\n'
      printf 'fail\n'
      printf 'output = "/dev/null"\n'
      if [ "$i" -lt "$N" ]; then
        printf 'next\n'
      fi
      i=$((i + 1))
    done
  } >"$CFG_FILE"
}
gen_cfg

run_once() {
  local start end status
  start=$(date +%s.%N)
  set +e
  curl -K "$CFG_FILE" >/dev/null 2>&1
  status=$?
  set -e
  end=$(date +%s.%N)
  if [ "$status" -ne 0 ]; then
    echo "curl exited $status during a run (a request failed mid-run)" >&2
    return 1
  fi
  awk -v s="$start" -v e="$end" 'BEGIN { printf "%.6f", (e - s) }'
}

echo "N=$N invocations per run, $RUNS runs, keep-alive (one curl process per run)" >&2
walls=()
for r in $(seq 1 "$RUNS"); do
  prev_lines=$(wc -l <"$STDERR_LOG")
  w="$(run_once)"
  # I-3(b): count THIS RUN's own `access … status=200` lines (the tail of
  # the log added since before this run started) and abort — no median
  # printed — unless it is exactly N. A silent host crash or a non-200
  # response mid-run would otherwise still produce a (wrong) tiny wall time
  # and huge invocations/s, reported as a valid result.
  sleep 0.1
  run_access=$(tail -n +"$((prev_lines + 1))" "$STDERR_LOG" | grep -c ' status=200$' || true)
  if [ "$run_access" -ne "$N" ]; then
    echo "run $r: expected exactly N=$N 'access … status=200' lines, got $run_access — aborting, no median printed" >&2
    exit 1
  fi
  walls+=("$w")
  rate=$(awk -v n="$N" -v w="$w" 'BEGIN { printf "%.1f", n / w }')
  echo "run $r: wall=${w}s  ${rate} invocations/s  ($run_access status=200 access lines, as expected)" >&2
done

median=$(printf '%s\n' "${walls[@]}" | sort -n | awk -v n="$RUNS" '{a[NR] = $1} END { print a[int((n + 1) / 2)] }')
median_rate=$(awk -v n="$N" -v w="$median" 'BEGIN { printf "%.1f", n / w }')
echo "median wall=${median}s  median ${median_rate} invocations/s" >&2

# Sanity check, not a gate: with RESTACT_ACCESS_LOG=1 AND
# RESTACT_ACCESS_LOG_INVOCATIONS=1, the `access …` line is 1:1 with
# invocations (the tracing-based write this measurement is really about) —
# already ENFORCED per-run above; the `[guest … log …]` line is throttled by
# ADR-0100 D6's guest-log rate limiter at this call rate, so it is reported
# separately here and is NOT expected to reach N * RUNS.
TOTAL=$(wc -l <"$STDERR_LOG")
ACCESS=$(grep -c '^access ' "$STDERR_LOG" || true)
GUEST=$(grep -c '^\[guest ' "$STDERR_LOG" || true)
EXPECTED=$((N * RUNS))
echo "stderr line count: $TOTAL total, $ACCESS 'access …' lines (exactly N*RUNS=$EXPECTED, already verified per-run above), $GUEST '[guest …]' lines (rate-limited by ADR-0100 D6, expected far below $EXPECTED)" >&2
