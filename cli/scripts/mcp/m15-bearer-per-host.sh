#!/usr/bin/env bash
# M15 — a multi-host listening bridge never hands a client's own Authorization to a host its call
# does not address. Two recording stub hosts sit behind one bridge: the client sends a token on
# tools/list, resources/list and a call to host a, and host b's request log must never hold it.
# Each stub's log is also asserted non-empty, so an unreached stub cannot pass vacuously.
#
# Ports: RESTACT_TEST_PORT+1 (stub a), +2 (stub b), +3 (the bridge's HTTP listener).
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
command -v python3 >/dev/null 2>&1 || { echo "this suite needs python3 for the recording stubs"; exit 2; }
[ -x "$VBIN" ] || { echo "restact not built at $VBIN; build: cargo build -p restact"; exit 2; }

PORT_A=$((RESTACT_TEST_PORT + 1))
PORT_B=$((RESTACT_TEST_PORT + 2))
LISTEN_PORT=$((RESTACT_TEST_PORT + 3))
for pp in "$PORT_A" "$PORT_B" "$LISTEN_PORT"; do
  if python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$pp"; then
    echo "m15: port $pp is in use; pick a RESTACT_TEST_PORT whose next three ports are free"; exit 2
  fi
done

FIXTURE="$REPO_ROOT/cli/tests/fixtures/discovery-real.json"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-m15.XXXXXX")"
LOG_A="$WORK/a.log"; LOG_B="$WORK/b.log"
PID_A=""; PID_B=""; BR_PID=""
CLIENT_TOK="client-tok-m15"

cleanup_m15() {
  local p
  for p in "$BR_PID" "$PID_A" "$PID_B"; do
    [ -n "$p" ] && { kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; }
  done
  rm -rf "$WORK"
}
trap 'cleanup_m15; mcp_stop; stop_host' EXIT

# start_stub <port> <log> -> serves discovery and an empty listing, records "PATH<TAB>AUTH" per request.
start_stub() {
  python3 -I -c '
import http.server, sys
port, log, fixture = int(sys.argv[1]), sys.argv[2], sys.argv[3]
disc = open(fixture, "rb").read()
class H(http.server.BaseHTTPRequestHandler):
    def _rec(self):
        with open(log, "a") as f:
            f.write(self.path + "\t" + (self.headers.get("Authorization") or "-") + "\n")
        if self.path.startswith("/.well-known/restact"):
            body = disc
        elif self.path == "/v1" or self.path.startswith("/v1?"):
            body = b"{\"objects\":[]}"
        else:
            body = b"{\"ok\":true}"
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_GET = do_POST = do_PUT = do_DELETE = _rec
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
' "$1" "$2" "$FIXTURE" &
  STUB_PID=$!
  for _ in $(seq 1 50); do
    python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$1" && return 0
    sleep 0.1
  done
  return 1
}

LURL="http://127.0.0.1:$LISTEN_PORT/mcp"
h_post() { # <json> [sid] -> RC, BODY, HDRS; always sends the client's token
  local hdr args out
  hdr=$(mktemp "$WORK/hdr.XXXXXX")
  args=(-sS -D "$hdr" -X POST "$LURL" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream'
        -H "Authorization: Bearer $CLIENT_TOK" -w $'\n%{http_code}' --data-binary "$1")
  [ -n "${2:-}" ] && args+=(-H "mcp-session-id: $2")
  out=$(curl "${args[@]}"); RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
  HDRS=$(tr -d '\r' <"$hdr"); rm -f "$hdr"
}
h_json() { case "$BODY" in "{"*) printf '%s' "$BODY";; *) printf '%s\n' "$BODY" | grep '^data: {' | tail -1 | sed 's/^data: //';; esac; }
h_session() {
  h_post '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}'
  HSID=$(printf '%s\n' "$HDRS" | grep -i '^mcp-session-id:' | tail -1 | cut -d: -f2- | sed 's/^[[:space:]]*//')
  [ -n "$HSID" ] || return 1
  h_post '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$HSID"
}
RPC_ID=10
h_rpc() { # <method> <params-json> -> BODY is the response envelope
  RPC_ID=$((RPC_ID + 1))
  h_post "$(jq -nc --argjson id "$RPC_ID" --arg m "$1" --argjson p "$2" '{jsonrpc:"2.0",id:$id,method:$m,params:$p}')" "$HSID"
  BODY=$(h_json)
}

say "M15 — multi-host listen: a client's Authorization reaches only the host its call addresses"

start_stub "$PORT_A" "$LOG_A"; PID_A=$STUB_PID
start_stub "$PORT_B" "$LOG_B"; PID_B=$STUB_PID
[ -n "$PID_A" ] && [ -n "$PID_B" ] && ok "stub hosts a (:$PORT_A) and b (:$PORT_B) listening" || { bad "stubs did not start"; exit 1; }

env -u RESTACT_MCP_BEARER -u RESTACT_URL -u RESTACT_CONTEXT -u RESTACT_TOKEN \
  RESTACT_MCP_HOSTS="a=http://127.0.0.1:$PORT_A,b=http://127.0.0.1:$PORT_B" \
  RESTACT_MCP_BEARER_A="tok-a-m15" \
  RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" RESTACT_MCP_ALLOW_SHARED_LISTENER=1 \
  "$VBIN" mcp >"$WORK/br.out" 2>"$WORK/br.err" </dev/null &
BR_PID=$!
up=0
for _ in $(seq 1 150); do
  curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -ne 7 ] && { up=1; break; }
  kill -0 "$BR_PID" 2>/dev/null || break
  sleep 0.1
done
[ "$up" = 1 ] && ok "multi-host bridge listening on :$LISTEN_PORT" || { bad "bridge did not start: $(head -c 300 "$WORK/br.err")"; exit 1; }

if h_session; then ok "client session opened with its own bearer"; else bad "initialize failed ($RC): $BODY"; exit 1; fi
: >"$LOG_A"; : >"$LOG_B"

h_rpc tools/list '{}'
TOOL_A=$(printf '%s' "$BODY" | jq -r '[.result.tools[]?.name | select(startswith("a--") and contains("demo__greet"))][0] // empty')
[ -n "$TOOL_A" ] && ok "tools/list answered with host a's tools ($TOOL_A)" || bad "tools/list has no a-- demo greet tool: $(printf '%s' "$BODY" | head -c 300)"
h_rpc resources/list '{}'
h_rpc resources/templates/list '{}'
h_rpc resources/read '{"uri":"restact-mcp:guide/authoring"}'

# The intercept: both stubs were reached, so an empty match below means the token was withheld.
[ -s "$LOG_A" ] && ok "stub a was asked for discovery during the listings" || bad "stub a was never reached"
[ -s "$LOG_B" ] && ok "stub b was asked for discovery during the listings" || bad "stub b was never reached"
if grep -q "$CLIENT_TOK" "$LOG_B"; then bad "listing: host b received the client's token: $(grep "$CLIENT_TOK" "$LOG_B" | head -2)"
else ok "listing: host b never received the client's token"; fi
if grep -q "$CLIENT_TOK" "$LOG_A"; then bad "listing: host a received the client's token: $(grep "$CLIENT_TOK" "$LOG_A" | head -2)"
else ok "listing: host a never received the client's token either (it got its own)"; fi
if grep -q "Bearer tok-a-m15" "$LOG_A"; then ok "listing: host a was asked as its own configured identity"
else bad "listing: host a never saw RESTACT_MCP_BEARER_A: $(head -3 "$LOG_A")"; fi

: >"$LOG_A"; : >"$LOG_B"
if [ -n "$TOOL_A" ]; then
  h_rpc tools/call "$(jq -nc --arg n "$TOOL_A" '{name:$n,arguments:{}}')"
  if grep -q "greet.*Bearer $CLIENT_TOK" "$LOG_A"; then ok "a call to host a carries the client's token to host a"
  else bad "the call did not reach host a with the client's token: $(head -3 "$LOG_A")"; fi
  if grep -q "$CLIENT_TOK" "$LOG_B"; then bad "a call to host a leaked the client's token to host b"
  else ok "a call to host a: host b never saw the client's token"; fi
fi

summary
