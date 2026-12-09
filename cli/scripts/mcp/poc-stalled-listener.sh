#!/usr/bin/env bash
# Manual proof, NOT a gate (it needs thousands of deploys to fill a stalled client's socket buffers,
# which is too slow and machine-dependent for CI): one subscriptions/listen client that stops reading
# must not delay anyone's deploy_verb (restact#268; listen.rs sends from each stream's own task).
# Run: HOST_PORT=9348 BR_PORT=9349 PER=1100 cli/scripts/mcp/poc-stalled-listener.sh
# Pass means every worker prints DONE and the final unrelated deploy answers 200.
set -u
POC=$(cd "$(dirname "$0")" && pwd)
WT=$(cd "$POC/../../.." && pwd)
. "$WT/scripts/lib/monotonic.sh"
HOST_PORT="${HOST_PORT:-9348}"
BR_PORT="${BR_PORT:-9349}"
PER="${PER:-1100}"
LOGDIR=$(mktemp -d "${TMPDIR:-/tmp}/poc-stalled-listener.XXXXXX")
DATA=$(mktemp -d "${TMPDIR:-/tmp}/poc-stalled-listener.XXXXXX")
PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done
  [ -n "${STUCK:-}" ] && kill "$STUCK" 2>/dev/null
  [ -n "${GOOD:-}" ] && kill "$GOOD" 2>/dev/null
  [ -n "${BR:-}" ] && kill "$BR" 2>/dev/null
  [ -n "${HOST:-}" ] && kill "$HOST" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$DATA" "$LOGDIR"
}
trap cleanup EXIT

env RESTACT_BIND="127.0.0.1:$HOST_PORT" RESTACT_DATA_DIR="$DATA" RESTACT_EXAMPLES=1 \
  RESTACT_JS_RUNNER_WASM="$WT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm" \
  "$WT/target/debug/restactd" >"$LOGDIR/host.log" 2>&1 &
HOST=$!
for _ in $(seq 1 150); do curl -fsS "http://127.0.0.1:$HOST_PORT/healthz" >/dev/null 2>&1 && break; sleep 0.1; done

env RESTACT_MCP_LISTEN="127.0.0.1:$BR_PORT" RESTACT_MCP_HOST_URL="http://127.0.0.1:$HOST_PORT" \
  "$WT/target/debug/restact" mcp >"$LOGDIR/bridge.log" 2>&1 &
BR=$!
for _ in $(seq 1 100); do curl -sS -o /dev/null "http://127.0.0.1:$BR_PORT/mcp" >/dev/null 2>&1; [ $? -ne 7 ] && break; sleep 0.1; done

META='{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"poc","version":"0"}}'

python3 -I "$POC/poc-stalled-listener.py" "$BR_PORT" 1024 >"$LOGDIR/stuck.out" 2>&1 &
STUCK=$!
for _ in $(seq 1 50); do grep -q ACK "$LOGDIR/stuck.out" && break; sleep 0.2; done
echo "stuck listener: $(cat "$LOGDIR/stuck.out")"

deploy() {
  local verb=$1 i=$2
  curl -s -o /dev/null -w '%{http_code}' --max-time 20 \
    -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    -H 'MCP-Protocol-Version: 2026-07-28' -H 'Mcp-Method: tools/call' -H 'Mcp-Name: deploy_verb' \
    "http://127.0.0.1:$BR_PORT/mcp" \
    -d "$(jq -nc --argjson m "$META" --arg v "$verb" --arg src "function invoke(input) { return { n: $i }; }" \
      '{jsonrpc:"2.0",id:8,method:"tools/call",params:{_meta:$m,name:"deploy_verb",arguments:{object:"demo",verb:$v,kind:"function",source:$src,wall_ms:30000}}}')"
}

rm -f "$LOGDIR"/worker-*.out
for w in 1 2 3 4 5 6 7 8; do
  (
    for i in $(seq 1 "$PER"); do
      if ! deploy "w$w" "$i" >/dev/null; then echo "HUNG at $i" >"$LOGDIR/worker-$w.out"; exit 0; fi
    done
    echo "DONE" >"$LOGDIR/worker-$w.out"
  ) &
  PIDS+=($!)
done

START=$(mono_now)
while :; do
  sleep 5
  q=$(ss -Htn "sport = :$BR_PORT" | awk '$3 > 0 {print $3}' | head -1)
  hung=$(cat "$LOGDIR"/worker-*.out 2>/dev/null | grep -c HUNG)
  done_n=$(cat "$LOGDIR"/worker-*.out 2>/dev/null | grep -c DONE)
  echo "t=$(( $(mono_now) - START ))s stuck Send-Q=${q:-0} hung_workers=$hung done_workers=$done_n"
  if [ "$hung" -gt 0 ] || [ "$done_n" -eq 8 ] || [ $(( $(mono_now) - START )) -gt 600 ]; then break; fi
done
cat "$LOGDIR"/worker-*.out 2>/dev/null
# An unrelated caller (no stuck stream of its own) now deploys a fresh verb.
t0=$(mono_now)
rc=$(deploy fresh 1); ec=$?
t1=$(mono_now)
echo "unrelated deploy: curl exit $ec http=$rc in $((t1 - t0))s"
curl -s "http://127.0.0.1:$HOST_PORT/.well-known/restact" | jq -r '[.verbs[].route] | map(select(. == "demo:fresh")) | "host has demo:fresh: \(length == 1)"'
