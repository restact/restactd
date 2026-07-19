#!/usr/bin/env bash
# demo-stop.sh — stop the demo host started by scripts/demo.sh, if it is still
# running (e.g. the demo.sh terminal was closed without Ctrl-C).
set -euo pipefail
cd "$(dirname "$0")/.."

HOST_BIN="target/debug/restact-host"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

if ! pgrep -f "$HOST_BIN" >/dev/null 2>&1; then
  say "no demo host running — nothing to stop"
  exit 0
fi

say "stopping the demo host"
pkill -f "$HOST_BIN" 2>/dev/null || true
for _ in $(seq 1 50); do
  pgrep -f "$HOST_BIN" >/dev/null 2>&1 || break
  sleep 0.1
done

if pgrep -f "$HOST_BIN" >/dev/null 2>&1; then
  say "host did not exit — sending SIGKILL"
  pkill -9 -f "$HOST_BIN" 2>/dev/null || true
fi

say "demo host stopped"
