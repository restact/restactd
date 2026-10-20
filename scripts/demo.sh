#!/usr/bin/env bash
# demo.sh — one-command local demo tour (the SMALLER demos, not tabularasa).
#
# Launches the host with everything its startup bootstrap seeds — the demo verbs
# (`demo:run` etc.), the JS/Python playground examples (when the runners are
# built), the rendered `docs:*` pages — plus the small book-library dataset from
# scripts/seed-demo.sh (the DEMO.md corpus: library/book/<n> + derived
# author/series objects). Then it opens a web browser on the site's demos page
# and stays in the foreground; Ctrl-C stops the host.
#
# For the BIG presentation-verbs demo instead, see scripts/seed-library.sh +
# scripts/tabularasa-demo.sh — deliberately not part of this script.
#
# Env knobs:
#   DEMO_NO_BROWSER=1   don't open a browser (CI / headless)
#   DEMO_URL=<url>      page to open (default $BASE/demos.html)
#   BASE=<url>          host base URL (default http://127.0.0.1:$RESTACT_TEST_PORT, port default 8080)
set -euo pipefail
cd "$(dirname "$0")/.."
. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)

BASE="${BASE:-http://127.0.0.1:$RESTACT_TEST_PORT}"
HOST_BIN="target/debug/restactd"
LOG="${TMPDIR:-/tmp}/restact-demo.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

# ---------------------------------------------------------------------------
# Build what's missing. The host bootstrap is best-effort (a missing artifact
# just means that demo is skipped), so only the host itself is mandatory.
# ---------------------------------------------------------------------------
if [ ! -x "$HOST_BIN" ]; then
  say "building the host (first run)"
  cargo build -p restactd
fi
if [ ! -f examples/demo/target/wasm32-wasip1/release/demo.wasm ]; then
  say "building the example verbs (first run)"
  ./scripts/build-examples.sh
fi
[ -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ] \
  || echo "note: JS runner not built — the JS playground examples will be skipped (scripts/build-js-runner.sh)" >&2
[ -f examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm ] \
  || echo "note: Python runner not built — the Python playground examples will be skipped (scripts/build-py-runner.sh)" >&2

# ---------------------------------------------------------------------------
# Start the host (only one instance binds :$RESTACT_TEST_PORT at a time).
# ---------------------------------------------------------------------------
say "stopping any running host"
test_host_kill_port
for _ in $(seq 1 50); do
  curl -fsS -o /dev/null --max-time 1 "$BASE/healthz" 2>/dev/null || break
  sleep 0.1
done

say "starting the host (in-memory store, demo bootstrap; log: $LOG)"
RESTACT_DOCS_DIR=docs RESTACT_BUILTIN_SITE=1 RESTACT_DEMO_NATIVE=1 "$HOST_BIN" >"$LOG" 2>&1 &
HOST_PID=$!
cleanup() {
  kill "$HOST_PID" 2>/dev/null || true
  test_host_kill_port
}
trap cleanup EXIT INT TERM

say "waiting for the host to answer at $BASE"
up=0
for _ in $(seq 1 100); do
  kill -0 "$HOST_PID" 2>/dev/null || break
  if curl -fsS -o /dev/null --max-time 1 "$BASE/healthz" 2>/dev/null; then up=1; break; fi
  sleep 0.2
done
if [ "$up" != 1 ]; then
  echo "error: host did not become healthy — last log lines:" >&2
  tail -20 "$LOG" >&2
  exit 1
fi

# ---------------------------------------------------------------------------
# Seed the small library demo (idempotent; DEMO.md's corpus).
# ---------------------------------------------------------------------------
say "seeding the library demo (scripts/seed-demo.sh)"
BASE="$BASE" ./scripts/seed-demo.sh

# ---------------------------------------------------------------------------
# Open the browser and hold the host in the foreground.
# ---------------------------------------------------------------------------
URL="${DEMO_URL:-$BASE/demos.html}"
if [ "${DEMO_NO_BROWSER:-0}" != 1 ]; then
  say "opening $URL"
  if command -v open >/dev/null 2>&1; then open "$URL"        # macOS
  elif command -v xdg-open >/dev/null 2>&1; then xdg-open "$URL"
  else echo "note: no 'open'/'xdg-open' — browse to $URL yourself" >&2; fi
fi

say "demo host running (pid $HOST_PID) — Ctrl-C to stop"
echo "    site:       $BASE/          playground: $BASE/playground.html"
echo "    demos:      $URL"
echo "    discovery:  $BASE/.well-known/restact"
echo "    library:    $BASE/v1/library/book/1"
wait "$HOST_PID"
