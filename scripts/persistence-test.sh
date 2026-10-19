#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Phase 4 Milestone C — durable-store persistence test (ADR-0016).
#
# Verifies an uploaded verb and its content-addressed module survive a host
# RESTART when RESTACT_DATA_DIR points at a filesystem store: upload to a first
# host, stop it, start a second host over the same data dir, and confirm the
# verb is invocable WITHOUT being re-uploaded.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-persist.XXXXXX")"
LOG="${TMPDIR:-/tmp}/restact-persist.log"
PASS=0
FAIL=0
HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; rm -rf "$DATA"; }
trap cleanup EXIT

start_host() {
  RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
stop_host() { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; }

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)

say "Building host + demo"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }

say "First host — upload persist:echo (data dir = $DATA)"
start_host || { echo "host did not start; see $LOG"; exit 2; }
code=$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=persist:echo&$WALL")
[ "$code" = "201" ] && ok "uploaded persist:echo (201)" || bad "upload failed (HTTP $code)"
got=$(curl -gs -X POST --data-binary 'echo durable' "$B/v1/persist:echo")
[ "$got" = "durable" ] && ok "invoke before restart -> '$got'" || bad "invoke before restart -> '$got'"
stop_host

say "On-disk content-addressed store"
ls "$DATA"/blobs/*.wasm >/dev/null 2>&1 && ok "blob written under $DATA/blobs" || bad "no blob on disk"
grep -q 'persist:echo' "$DATA/deployments.json" 2>/dev/null && ok "manifest records persist:echo" || bad "manifest missing persist:echo"

say "Second host (restart, same data dir) — verb restored WITHOUT re-upload"
start_host || { echo "host did not restart; see $LOG"; exit 2; }
got=$(curl -gs -X POST --data-binary 'echo survived' "$B/v1/persist:echo")
[ "$got" = "survived" ] && ok "invoke after restart -> '$got' (restored from store)" || bad "invoke after restart -> '$got'"
curl -gs "$B/.well-known/restact" | grep -q 'persist:echo' && ok "discovery lists restored verb" || bad "discovery missing restored verb"
stop_host

say "Backward-compat: a pre-PERF-C2 manifest (no \"imports\") recovers by compiling"
# Lazy loading reads imports from the record; strip them to simulate an older
# manifest and confirm the host falls back to compiling to recover imports —
# the verb must still load, invoke, and advertise its capabilities.
python3 - "$DATA/deployments.json" <<'PY'
import json, sys
p = sys.argv[1]
recs = json.load(open(p))
for r in recs:
    r.pop("imports", None)
json.dump(recs, open(p, "w"), indent=2)
PY
if grep -q '"imports"' "$DATA/deployments.json"; then bad "imports not stripped from manifest"; else ok "stripped imports from manifest (simulates old store)"; fi
start_host || { echo "host did not restart; see $LOG"; exit 2; }
got=$(curl -gs -X POST --data-binary 'echo legacy' "$B/v1/persist:echo")
[ "$got" = "legacy" ] && ok "invoke after import-strip -> '$got' (compile-fallback)" || bad "invoke after import-strip -> '$got'"
stop_host

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
