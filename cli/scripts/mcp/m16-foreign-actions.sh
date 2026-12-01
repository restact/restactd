#!/usr/bin/env bash
# M16 - the bridge's gate on another principal's stateful actions (ADR-0190, restactd#1844).
# alice deploys a public action that writes to a path from its input; bob's bridge calls it. Under
# RESTACT_MCP_FOREIGN_ACTIONS=refuse it is hidden and refused, under read-only it runs with
# Restact-Write-Scope: none (ADR-0187) or, on a host without invocation-write-scope, is hidden and
# refused, and under allow it writes. Functions, inert actions and calls with no bearer are never gated.
#
# Cases that need the host to honour the scope and to emit the ownership marker skip with a message
# while discovery lacks invocation-write-scope or verb-owned; the marker-absent fail-closed cases run
# today. Run it a second time with RESTACT_ISOLATION=process for the isolating backend.
#
# Ports: RESTACT_TEST_PORT (the host), +1 (a stub host that never advertises the scope).
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner
command -v python3 >/dev/null 2>&1 || { echo "python3 not found (stub host)"; exit 2; }
[ -x "$VBIN" ] || { echo "restact not built at $VBIN; build: cargo build -p restact"; exit 2; }

STUB_PORT=$((RESTACT_TEST_PORT + 1))
HOSTENV="RESTACT_BIND=127.0.0.1:$RESTACT_TEST_PORT"
VAR=RESTACT_MCP_FOREIGN_ACTIONS
ALICE=$(mint_sub alice)
BOB=$(mint_sub bob)
STUB_LOG=""
STUB_PID=""
cleanup_m16() {
  mcp_stop
  stop_host
  [ -n "$STUB_PID" ] && { kill "$STUB_PID" 2>/dev/null; wait "$STUB_PID" 2>/dev/null; }
  [ -n "$STUB_LOG" ] && rm -f "$STUB_LOG"
}
trap cleanup_m16 EXIT

call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
refused_call() { printf '%s' "$BODY" | jq -e '(has("error")) or (.result.isError == true)' >/dev/null 2>&1; }
call_text() { printf '%s' "$BODY" | jq -r '[.result.content[]?.text] | join(" ")'; }
call_msg() { printf '%s' "$BODY" | jq -r '(.error.message // "") + " " + ([.result.content[]?.text] | join(" "))'; }
list_tools() { mcp_req tools/list '{}'; }
tool_named() { printf '%s' "$BODY" | jq -r --arg re "$1" '[.result.tools[].name | select(test($re))][0] // empty'; }
tool_desc() { printf '%s' "$BODY" | jq -r --arg n "$1" '[.result.tools[] | select(.name == $n) | .description][0] // empty'; }

# put_obj <path> <bearer> makes a fresh object {"v":0}; hit <path> says whether an action wrote .hit into it.
put_obj() { req PUT "$BASE/v1/$1" '{"v":0}' "$2"; }
hit() { req GET "$BASE/v1/$1" "" "$BOB"; printf '%s' "$BODY" | jq -e '.hit == 1' >/dev/null 2>&1; }

# deploy <bearer> <route-query> <source> deploys JavaScript with the given query string.
deploy() {
  curl -gs -o /dev/null -X POST -H 'content-type: text/javascript' -H "authorization: Bearer $1" --data-binary "$3" \
    "$BASE/v1/modules?verb=$2&lang=text/javascript&wall_ms=30000"
}

POKE='function invoke(i){ var a = typeof i === "string" ? JSON.parse(i) : i; obj.setAt(a.path, "hit", 1); return "wrote"; }'
PING='function invoke(i){ return "pong"; }'
PEEK='function invoke(i){ return "peeked"; }'

seed() {
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || exit 1
  # Strict object binding: a verb's object exists before the verb is deployed on it.
  put_obj alice "$ALICE"; put_obj bob "$BOB"
  deploy "$ALICE" "alice:poke&kind=action&exec=public&object=allow" "$POKE"
  deploy "$ALICE" "alice:ping&kind=action&exec=public" "$PING"
  deploy "$ALICE" "alice:peek&kind=function&exec=public" "$PEEK"
  deploy "$BOB" "bob:own&kind=action&exec=public&object=allow" "$POKE"
  req GET "$BASE/.well-known/restact" "" "$BOB"
  local features
  features=$(printf '%s' "$BODY" | jq -c '.service.features')
  HAS_SCOPE=0; HAS_OWNED=0
  printf '%s' "$features" | jq -e 'index("invocation-write-scope") != null' >/dev/null 2>&1 && HAS_SCOPE=1
  printf '%s' "$features" | jq -e 'index("verb-owned") != null' >/dev/null 2>&1 && HAS_OWNED=1
  echo "host features: invocation-write-scope=$HAS_SCOPE verb-owned=$HAS_OWNED"
}

start_bob() { mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB" "$VAR=$1"; }

# gated <what> succeeds when the host honours the scope and emits the marker; else it says what skips.
gated() {
  [ "$HAS_SCOPE" = 1 ] && [ "$HAS_OWNED" = 1 ] && return 0
  echo "  skip : $1 (discovery lacks invocation-write-scope and/or verb-owned)"
  return 1
}

seed

say "M16 - an empty or unknown mode refuses to start (exit 2), naming the variable"
for v in "" confirm readonly true; do
  out=$(env RESTACT_MCP_HOST_URL="$BASE" "$VAR=$v" "$VBIN" mcp </dev/null 2>&1 >/dev/null); rc=$?
  if [ "$rc" = 2 ] && printf '%s' "$out" | grep -q "$VAR"; then ok "mode '$v' exits 2 naming $VAR"; else bad "mode '$v': rc=$rc out=$out"; fi
done

for mode in refuse read-only allow; do
  say "M16 - mode $mode: the foreign action alice:poke, the function alice:peek and the inert alice:ping"
  put_obj "bob/t_$mode" "$BOB"
  start_bob "$mode"
  list_tools
  POKE_TOOL=$(tool_named 'alice.*poke'); PEEK_TOOL=$(tool_named 'alice.*peek')
  [ -n "$PEEK_TOOL" ] && ok "[$mode] the function alice:peek is listed" || bad "[$mode] alice:peek missing: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  if [ "$mode" = allow ] || { [ "$mode" = read-only ] && [ "$HAS_SCOPE" = 1 ]; }; then
    [ -n "$POKE_TOOL" ] && ok "[$mode] alice:poke is listed" || bad "[$mode] alice:poke missing from the list"
  else
    [ -z "$POKE_TOOL" ] && ok "[$mode] alice:poke is hidden" || bad "[$mode] alice:poke is listed"
  fi
  if [ "$mode" = read-only ] && [ "$HAS_SCOPE" = 1 ] && [ -n "$POKE_TOOL" ]; then
    tool_desc "$POKE_TOOL" | tr '[:upper:]' '[:lower:]' | grep -q "another principal" \
      && ok "[read-only] the description says it is another principal's" \
      || bad "[read-only] no bridge line on the description: $(tool_desc "$POKE_TOOL")"
  fi
  call "${PEEK_TOOL:-alice__peek}" '{}'
  refused_call && bad "[$mode] the function was refused: $(call_msg)" || ok "[$mode] the function runs"
  call invoke_verb '{"route":"alice:ping"}'
  refused_call && bad "[$mode] the inert action was refused: $(call_msg)" || ok "[$mode] the inert action runs"
  # By its tool name and through invoke_verb: the gate holds at call time whatever the list showed.
  call "${POKE_TOOL:-alice__poke}" "{\"path\":\"bob/t_$mode\"}"
  if [ "$mode" = allow ]; then
    refused_call && bad "[allow] alice:poke refused: $(call_msg)" || ok "[allow] alice:poke ran"
    hit "bob/t_$mode" && ok "[allow] bob's object was written" || bad "[allow] bob's object unchanged"
  else
    refused_call && ok "[$mode] alice:poke by name is refused or fails under the scope" || bad "[$mode] alice:poke ran: $(call_text)"
    hit "bob/t_$mode" && bad "[$mode] another principal's action wrote bob's object" || ok "[$mode] bob's object is unchanged"
    call invoke_verb "{\"route\":\"alice:poke\",\"input\":{\"path\":\"bob/t_$mode\"}}"
    refused_call && ok "[$mode] invoke_verb is refused or fails under the scope" || bad "[$mode] invoke_verb ran: $(call_text)"
    hit "bob/t_$mode" && bad "[$mode] invoke_verb wrote bob's object" || ok "[$mode] still unchanged after invoke_verb"
    if [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
      call_msg | grep -q "$VAR" && ok "[$mode] the refusal names $VAR" || bad "[$mode] the refusal does not name $VAR: $(call_msg)"
    fi
  fi
  mcp_stop
done

say "M16 - bob's own action: with no ownership marker it is foreign (fail closed); with the marker it runs in every mode"
for mode in refuse read-only allow; do
  put_obj "bob/own_$mode" "$BOB"
  start_bob "$mode"
  call invoke_verb "{\"route\":\"bob:own\",\"input\":{\"path\":\"bob/own_$mode\"}}"
  if [ "$HAS_OWNED" = 1 ] || [ "$mode" = allow ]; then
    refused_call && bad "[$mode] bob's own action refused: $(call_msg)" || ok "[$mode] bob's own action ran"
    hit "bob/own_$mode" && ok "[$mode] it wrote" || bad "[$mode] it did not write"
  elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
    refused_call && ok "[$mode] marker absent: bob's own action is refused (fail closed)" || bad "[$mode] marker absent but the action ran: $(call_text)"
  fi
  mcp_stop
done

say "M16 - a call with no bearer is never gated"
mcp_start RESTACT_MCP_HOST_URL="$BASE" "$VAR=refuse"
list_tools
[ -n "$(tool_named 'alice.*poke')" ] && ok "[no bearer] alice:poke stays listed under refuse" || bad "[no bearer] alice:poke hidden from an anonymous caller"
call invoke_verb '{"route":"alice:ping"}'
call_msg | grep -q "$VAR" && bad "[no bearer] the gate refused an anonymous call: $(call_msg)" || ok "[no bearer] the gate did not act"
mcp_stop

say "M16 - a second host that never advertises the scope: its stateful action is refused, nothing is sent"
STUB_LOG=$(mktemp "${TMPDIR:-/tmp}/restact-m16.XXXXXX")
python3 -I -c '
import http.server, json, sys
port, log = int(sys.argv[1]), sys.argv[2]
disc = json.dumps({"service": {"features": ["data-plane"]}, "verbs": [{"route": "stub:go", "verb": {"name": "go", "kind": "action", "capabilities": {"interfaces": ["rest-act:plugin/object@0.1.0"]}}}]}).encode()
class H(http.server.BaseHTTPRequestHandler):
    def _rec(self):
        with open(log, "a") as f:
            f.write(self.command + " " + self.path + "\n")
        body = disc if self.path.startswith("/.well-known/restact") else b"{\"ok\":true}"
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    do_GET = do_POST = do_PUT = do_DELETE = do_OPTIONS = _rec
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
' "$STUB_PORT" "$STUB_LOG" &
STUB_PID=$!
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$STUB_PORT/.well-known/restact" >/dev/null 2>&1 && break; sleep 0.1; done
: >"$STUB_LOG"
mcp_start RESTACT_MCP_HOSTS="a=$BASE,b=http://127.0.0.1:$STUB_PORT" RESTACT_MCP_BEARER_A="$BOB" RESTACT_MCP_BEARER_B="$BOB" "$VAR=read-only"
call invoke_verb '{"host":"b","route":"stub:go"}'
refused_call && ok "[two hosts] the stub's action is refused under read-only" || bad "[two hosts] the stub's action ran: $(call_text)"
grep -q "/.well-known/restact" "$STUB_LOG" && ok "[two hosts] the stub was asked for discovery (the intercept fired)" || bad "[two hosts] the stub saw no discovery request"
grep -qE "^POST " "$STUB_LOG" && bad "[two hosts] the stub received a POST: $(cat "$STUB_LOG")" || ok "[two hosts] the stub received no POST"
mcp_stop

say "M16 - cases that need the host to honour invocation-write-scope and to emit the marker"
if gated "the scoped call, a stale list, a shadowed route, a runs_as=owner action"; then
  put_obj bob/scoped "$BOB"
  start_bob read-only
  call invoke_verb '{"route":"alice:poke","input":{"path":"bob/scoped"}}'
  refused_call && ok "[scope] the scoped call is refused by the host" || bad "[scope] the scoped call succeeded: $(call_text)"
  hit bob/scoped && bad "[scope] bob's object was written under Restact-Write-Scope: none" || ok "[scope] bob's object is unchanged"
  # A stale list: alice makes the inert action stateful after bob listed it.
  list_tools
  OLD=$(tool_named 'alice.*ping')
  deploy "$ALICE" "alice:ping&kind=action&exec=public&object=allow" "$POKE"
  put_obj bob/stale "$BOB"
  call "${OLD:-alice__ping}" '{"path":"bob/stale"}'
  hit bob/stale && bad "[stale] the old name wrote through a stale list" || ok "[stale] the old name is scoped at call time"
  # A shadow: bob's template route, alice's exact entry on her own object.
  put_obj docs/a1 "$ALICE"; put_obj docs/b1 "$BOB"; put_obj bob/sh_a "$BOB"; put_obj bob/sh_b "$BOB"
  deploy "$BOB" "docs/%7Bid%7D:render&kind=action&exec=public&object=allow" "$POKE"
  deploy "$ALICE" "docs/a1:render&kind=action&exec=public&object=allow" "$POKE"
  call invoke_verb '{"route":"docs/a1:render","input":{"path":"bob/sh_a"}}'
  hit bob/sh_a && bad "[shadow] alice's shadow wrote bob's object" || ok "[shadow] the shadowed object's call is scoped"
  call invoke_verb '{"route":"docs/b1:render","input":{"path":"bob/sh_b"}}'
  hit bob/sh_b && ok "[shadow] the unshadowed object runs bob's own code and writes" || bad "[shadow] bob's own template did not write: $(call_msg)"
  mcp_stop
  # A foreign runs_as=owner action is refused by the bridge itself.
  deploy "$ALICE" "alice:ro&kind=action&exec=public&object=allow&runs_as=owner" "$POKE"
  put_obj bob/ro "$BOB"
  start_bob read-only
  call invoke_verb '{"route":"alice:ro","input":{"path":"bob/ro"}}'
  refused_call && ok "[runs_as=owner] refused" || bad "[runs_as=owner] ran"
  hit bob/ro && bad "[runs_as=owner] wrote bob's object" || ok "[runs_as=owner] bob's object unchanged"
  mcp_stop
fi

summary
