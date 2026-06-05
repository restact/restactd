#!/usr/bin/env bash
# run.sh — build (if needed), launch the REST/ACT host with the JS tier, seed the
# MOO world + verbs, and serve the SPA at http://127.0.0.1:8080/moo
#
# One-shot demo launcher. Re-running is safe: it stops any prior host, wipes the
# scratch data dir, rebuilds only if the binary is missing, and re-seeds.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"        # moo-demo/
REPO="$(cd "$ROOT/.." && pwd)"                  # repo root
cd "$REPO"

# cargo lives in ~/.cargo on this box and isn't on the non-interactive PATH.
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

BIN="$REPO/target/debug/restact-host"
JS_RUNNER="$REPO/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
DATA="${MOO_DATA_DIR:-/tmp/moo-data}"
SECRET="${RESTACT_JWT_SECRET:-moo-demo-secret}"
BIND="${RESTACT_BIND:-127.0.0.1:8080}"

[ -f "$JS_RUNNER" ] || { echo "JS runner missing — build it first: ./scripts/build-js-runner.sh" >&2; exit 1; }
[ -f "$ROOT/core/LambdaCore.db" ] || { echo "fetching LambdaCore.db…"; bash "$ROOT/scripts/fetch-core.sh"; }
[ -f "$ROOT/seed/world.json" ] || { echo "importing core…"; node "$ROOT/tools/import-core.mjs"; }

if [ ! -x "$BIN" ]; then
  echo "==> building restact-host (first run)…"
  cargo build -p restact-host
fi

echo "==> stopping any running host"
pkill -f "$BIN" 2>/dev/null || true
sleep 1
echo "==> resetting data dir $DATA"
rm -rf "$DATA"; mkdir -p "$DATA"

echo "==> launching host on $BIND (site = moo-demo/web)"
RESTACT_DATA_DIR="$DATA" \
RESTACT_JWT_SECRET="$SECRET" \
RESTACT_JS_RUNNER_WASM="$JS_RUNNER" \
RESTACT_SITE_DIR="$ROOT/web" \
RESTACT_BIND="$BIND" \
  "$BIN" >/tmp/moo-host.log 2>&1 &
HOST_PID=$!
echo "    host pid $HOST_PID  (logs: /tmp/moo-host.log)"

echo "==> seeding"
MOO_BASE="http://$BIND" RESTACT_JWT_SECRET="$SECRET" bash "$ROOT/scripts/seed.sh"

echo
echo "============================================================"
echo "  REST/ACT MOO is live:  http://$BIND/moo"
echo "  Open a second browser window as another character to play together."
echo "  Stop with:  pkill -f restact-host"
echo "============================================================"
