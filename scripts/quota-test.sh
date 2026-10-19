#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Phase 4 Milestone C-3 — per-tenant quota test (ADR-0016 / draft §Security).
#
# Starts the host with a small per-principal invocation cap and confirms the
# fail-closed circuit breaker: the anonymous tenant gets N calls, then 429 with
# restact_code=quota. (RESTACT_QUOTA_FUEL caps cumulative compute the same way.)
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
LOG="${TMPDIR:-/tmp}/restact-quota.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; }
trap cleanup EXIT

code() { # code <desc> <want> <curl-args...>
  local desc="$1" want="$2"; shift 2
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"
  [ "$c" = "$want" ] && ok "$desc (HTTP $c)" || bad "$desc — wanted $want, got $c"
}

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)

say "Build + start host (RESTACT_QUOTA_CALLS=3)"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }
RESTACT_QUOTA_CALLS=3 RESTACT_DEMO_WASM="$DEMO" ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
# MIN-15: fail loudly if the host never came up, rather than running every assertion
# against a dead host (a cascade of unrelated failures that hides the real cause).
curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 || { echo "host did not start (see $LOG)"; cat "$LOG" 2>/dev/null; exit 2; }

say "Anonymous tenant: 3 calls allowed, then fail-closed"
code "call 1 -> 200" 200 -X POST --data-binary 'echo a' "$B/v1/demo:run"
code "call 2 -> 200" 200 -X POST --data-binary 'echo b' "$B/v1/demo:run"
code "call 3 -> 200" 200 -X POST --data-binary 'echo c' "$B/v1/demo:run"
code "call 4 -> 429 (quota)" 429 -X POST --data-binary 'echo d' "$B/v1/demo:run"
body4="$(curl -gs -X POST --data-binary 'echo e' "$B/v1/demo:run")"
case "$body4" in *'"restact_code":"quota"'*) ok "over-quota body carries restact_code=quota" ;; *) bad "expected quota code, got: $body4" ;; esac

# Data-plane writes are metered too (ADR-0023 / review H-sec3): once the call
# cap is hit, PUT /v1/<obj> is refused, bounding an unauthenticated disk-fill.
code "data-plane PUT over quota -> 429" 429 -X PUT -H 'content-type: application/json' -d '{"a":"b"}' "$B/v1/qobj/1"
# MOD-D1: a wasm DEPLOY is metered too — an over-quota tenant can't keep deploying
# verbs (denial-of-wallet / disk exhaustion), just like data-plane writes.
code "wasm deploy over quota -> 429" 429 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=qd:op&$WALL"

# Windowed quota (ADR-0057): with RESTACT_QUOTA_WINDOW_SECS set, a tripped tenant
# recovers once the window elapses (lazy reset — no restart / admin reset needed),
# and the cap re-enforces inside the new window.
say "Windowed quota: RESTACT_QUOTA_CALLS=2 RESTACT_QUOTA_WINDOW_SECS=2"
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
RESTACT_QUOTA_CALLS=2 RESTACT_QUOTA_WINDOW_SECS=2 RESTACT_DEMO_WASM="$DEMO" ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 || { echo "windowed host did not start (see $LOG)"; cat "$LOG" 2>/dev/null; exit 2; }
code "windowed call 1 -> 200" 200 -X POST --data-binary 'echo a' "$B/v1/demo:run"
code "windowed call 2 -> 200" 200 -X POST --data-binary 'echo b' "$B/v1/demo:run"
code "windowed call 3 -> 429 (tripped)" 429 -X POST --data-binary 'echo c' "$B/v1/demo:run"
# ADR-0057 signaling: the windowed 429 names the tripped dimension in its detail
# and carries an honest window-aware Retry-After (≤ the 2s window), not the
# generic advisory 1s stamp.
resp="$(curl -gsi -X POST --data-binary 'echo c2' "$B/v1/demo:run")"
case "$resp" in
  *'per-tenant calls quota exhausted; window resets in ~'*) ok "429 detail names the calls dimension + rollover" ;;
  *) bad "429 detail should name calls + rollover, got: $(printf '%s' "$resp" | tail -1)" ;;
esac
ra="$(printf '%s' "$resp" | tr -d '\r' | awk -F': ' 'tolower($1)=="retry-after"{print $2}')"
case "$ra" in
  1|2) ok "Retry-After is window-aware ($ra s <= 2s window)" ;;
  *) bad "Retry-After: want 1 or 2, got '$ra'" ;;
esac
grep -q 'quota: .*window=2s' "$LOG" && ok "startup echoes the resolved quota posture" \
  || bad "startup quota echo missing (see $LOG)"
sleep 3
code "after the window elapses -> 200 (recovered, no restart)" 200 -X POST --data-binary 'echo d' "$B/v1/demo:run"
code "second call in the new window -> 200" 200 -X POST --data-binary 'echo e' "$B/v1/demo:run"
code "third call in the new window -> 429 (cap re-enforces)" 429 -X POST --data-binary 'echo f' "$B/v1/demo:run"

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
