#!/usr/bin/env bash
# demo-stop.sh — stop the demo host started by scripts/demo.sh, if it is still
# running (e.g. the demo.sh terminal was closed without Ctrl-C).
set -euo pipefail
cd "$(dirname "$0")/.."

. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

# Port-scoped (restact#300): only a restact-host listening on RESTACT_TEST_PORT (default 8080).
if [ -z "$(test_host_listeners "$RESTACT_TEST_PORT")" ]; then
  say "no demo host running on :$RESTACT_TEST_PORT — nothing to stop"
  exit 0
fi

say "stopping the demo host on :$RESTACT_TEST_PORT"
test_host_kill_port
for _ in $(seq 1 50); do
  [ -z "$(test_host_listeners "$RESTACT_TEST_PORT")" ] && break
  sleep 0.1
done

if [ -n "$(test_host_listeners "$RESTACT_TEST_PORT")" ]; then
  say "host did not exit — sending SIGKILL"
  test_host_kill_port "$RESTACT_TEST_PORT" 'restact-host*' KILL
fi

if [ -n "$(test_host_listeners "$RESTACT_TEST_PORT")" ]; then
  say "something still listens on :$RESTACT_TEST_PORT (not a restact-host, or it ignored SIGTERM); left alone"
  exit 1
fi

say "demo host stopped"
