#!/usr/bin/env bash
# Phase 4 (pulled forward) — process-isolation backend test (ADR-0019).
#
# Runs the host with RESTACT_ISOLATION=process: every invocation executes in a
# fresh worker SUBPROCESS that opens the shared durable store. Verifies that
# invocation, composition, resource limits, and error-code fidelity all work
# across the process boundary (the worker maps errors; the parent honors them).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin"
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

B=localhost:8080

say "Build host + guests"
cargo build -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
for g in demo word-count summarize; do
  ( cd "examples/$g" && cargo component build --release >/dev/null 2>&1 ) || { echo "$g build failed"; exit 2; }
done

say "Start host with process isolation (data dir $DATA)"
RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
  ./target/debug/restact-host >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 80); do curl -sf localhost:8080/healthz >/dev/null 2>&1 && break; sleep 0.1; done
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

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
