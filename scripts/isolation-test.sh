#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Phase 4 (pulled forward) — process-isolation backend test (ADR-0019).
#
# Runs the host with RESTACT_ISOLATION=process: every invocation executes in a
# fresh worker SUBPROCESS that opens the shared durable store. Verifies that
# invocation, composition, resource limits, and error-code fidelity all work
# across the process boundary (the worker maps errors; the parent honors them).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
SUM=examples/summarize/target/wasm32-wasip1/release/summarize.wasm
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-iso.XXXXXX")"
LOG="${TMPDIR:-/tmp}/restact-iso.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; rm -rf "$DATA"; }
trap cleanup EXIT

body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d (got: $g)";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }

B=localhost:$RESTACT_TEST_PORT

say "Build host + guests"
cargo build -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
for g in demo word-count summarize; do
  ( cd "examples/$g" && cargo component build --release >/dev/null 2>&1 ) || { echo "$g build failed"; exit 2; }
done

say "Start host with process isolation (data dir $DATA)"
RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
  ./target/debug/restact-host >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
grep -q 'per-request worker process' "$LOG" && ok "host enabled per-request worker isolation" || bad "isolation not enabled (see $LOG)"

say "Invocation + composition run in the worker subprocess"
code "upload docs:wordCount (function)" 201 -X POST --data-binary @"$WC" "$B/v1/modules?verb=docs:wordCount&kind=function"
body "GET wordCount -> 3 (in worker)" "3" -X GET --data-binary 'alpha beta gamma' "$B/v1/docs:wordCount"
code "upload docs:summarize (composes)" 201 -X POST --data-binary @"$SUM" "$B/v1/modules?verb=docs:summarize&calls=docs:wordCount"
body "summarize composes wordCount (whole tree in worker)" "summary (3 words)" -X POST --data-binary 'alpha beta gamma' "$B/v1/docs:summarize"

say "Limits + error-code fidelity cross the process boundary"
code "memory bomb denied (507) via worker" 507 -X POST --data-binary 'grow 100' "$B/v1/demo:run"
code "infinite loop (fuel 429) via worker"  429 -X POST --data-binary 'loop'     "$B/v1/demo:run"
code "upload loopy:a"                        201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=loopy:a&calls=loopy:a"
body "cycle detected (508 code) via worker" "composition-cycle" -X POST --data-binary 'call loopy:a echo hi' "$B/v1/loopy:a"

say "SEC-H2: per-tenant FUEL quota is enforced across the worker boundary"
# Restart (verbs persist in the durable store) with a tiny cumulative fuel cap.
# The worker must report the fuel its tree consumed back to the parent; with the
# old behavior (debit 0) the cap would never trip and the 2nd call would be 200.
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" RESTACT_QUOTA_FUEL=1 \
  ./target/debug/restact-host >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
code "1st call under fuel cap=1 -> 200"             200 -X GET --data-binary 'alpha beta gamma' "$B/v1/docs:wordCount"
code "worker-reported fuel debited; 2nd call -> 429" 429 -X GET --data-binary 'alpha beta gamma' "$B/v1/docs:wordCount"

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
