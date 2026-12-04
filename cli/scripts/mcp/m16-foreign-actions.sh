#!/usr/bin/env bash
# M16 - the bridge's gate on another principal's stateful actions (ADR-0190, restactd#1844).
# alice deploys a public action that writes to a path from its input; bob's bridge calls it. Under
# RESTACT_MCP_FOREIGN_ACTIONS=refuse it is hidden and refused, under read-only it runs with
# Restact-Write-Scope: none or, on a host without invocation-write-scope, is hidden and
# refused, and under allow it writes. Functions, inert actions and calls with no bearer are never gated.
#
# Cases that need the host to honour the scope and to emit the ownership marker skip with a message
# while discovery lacks invocation-write-scope or verb-owned-by-caller; the marker-absent fail-closed cases run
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
STUB_LOGS=""
STUB_PIDS=""
cleanup_m16() {
  local p
  mcp_stop
  stop_host
  for p in $STUB_PIDS; do kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; done
  # shellcheck disable=SC2086
  rm -f "$STUB_LOG" $STUB_LOGS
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
hit() { req GET "$BASE/v1/$1" "" "${2:-$BOB}"; printf '%s' "$BODY" | jq -e '.hit == 1' >/dev/null 2>&1; }

# deploy <bearer> <route-query> <source> deploys JavaScript with the given query string.
deploy() {
  curl -gs -o /dev/null -X POST -H 'content-type: text/javascript' -H "authorization: Bearer $1" --data-binary "$3" \
    "$BASE/v1/modules?verb=$2&lang=text/javascript&wall_ms=30000"
}

POKE='function invoke(i){ var a = typeof i === "string" ? JSON.parse(i) : i; obj.setAt(a.path, "hit", 1); return "wrote"; }'
ACC='function invoke(i){ obj.setAt("bob/acc", "hit", 1); return "accessed"; }'
PING='function invoke(i){ return "pong"; }'
PEEK='function invoke(i){ return "peeked"; }'

seed() {
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || exit 1
  # Strict object binding: a verb's object exists before the verb is deployed on it.
  put_obj alice "$ALICE"; put_obj bob "$BOB"
  deploy "$ALICE" "alice:poke&kind=action&exec=public&object=allow" "$POKE"
  deploy "$ALICE" "alice:ping&kind=action&exec=public&object=deny&compose=deny&event=deny" "$PING"
  deploy "$ALICE" "alice:peek&kind=function&exec=public" "$PEEK"
  deploy "$BOB" "bob:own&kind=action&exec=public&object=allow&compose=deny" "$POKE"
  # Accessors write bob's object from fixed code: the write outside the target is what a scope must stop.
  put_obj bob/acc "$BOB"
  deploy "$ALICE" "alice:set&kind=action&exec=public&object=allow" "$ACC"
  deploy "$ALICE" "alice:update&kind=action&exec=public&object=allow" "$ACC"
  req GET "$BASE/.well-known/restact" "" "$BOB"
  local features
  features=$(printf '%s' "$BODY" | jq -c '.service.features')
  HAS_SCOPE=0; HAS_OWNED=0; HAS_DELEG=0
  printf '%s' "$features" | jq -e 'index("invocation-write-scope") != null' >/dev/null 2>&1 && HAS_SCOPE=1
  printf '%s' "$features" | jq -e 'index("verb-owned-by-caller") != null' >/dev/null 2>&1 && HAS_OWNED=1
  printf '%s' "$features" | jq -e 'index("delegated-tokens") != null' >/dev/null 2>&1 && HAS_DELEG=1
  echo "host features: invocation-write-scope=$HAS_SCOPE verb-owned-by-caller=$HAS_OWNED delegated-tokens=$HAS_DELEG"
}

start_bob() { mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB" "$VAR=$1"; }

# gated <what> succeeds when the host honours the scope and emits the marker; else it says what skips.
gated() {
  [ "$HAS_SCOPE" = 1 ] && [ "$HAS_OWNED" = 1 ] && return 0
  echo "  skip : $1 (discovery lacks invocation-write-scope and/or verb-owned-by-caller)"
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
    REFUSAL=$(call_msg)
    hit "bob/t_$mode" && bad "[$mode] invoke_verb wrote bob's object" || ok "[$mode] still unchanged after invoke_verb"
    if [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
      printf '%s' "$REFUSAL" | grep -q "$VAR" && ok "[$mode] the refusal names $VAR" || bad "[$mode] the refusal does not name $VAR: $REFUSAL"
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
  # The same action deployed through the bridge's own forge tool, as a user would.
  start_bob "$mode"
  put_obj "bob/forge_$mode" "$BOB"
  FV="forged$(printf '%s' "$mode" | tr -d '-' | sed 's/^./\U&/')"
  call deploy_verb "$(jq -nc --arg s "$POKE" --arg v "$FV" '{object:"bob",verb:$v,kind:"action",compose:"deny",source:$s}')"
  refused_call && bad "[$mode] deploy_verb of bob's own action failed: $(call_msg)" || ok "[$mode] bob deployed an action through deploy_verb"
  call invoke_verb "$(jq -nc --arg r "bob:$FV" --arg p "bob/forge_$mode" '{route:$r,input:{path:$p}}')"
  if [ "$HAS_OWNED" = 1 ] || [ "$mode" = allow ]; then
    hit "bob/forge_$mode" && ok "[$mode] the bridge-deployed action wrote" || bad "[$mode] the bridge-deployed action did not write: $(call_msg)"
  elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
    refused_call && ok "[$mode] marker absent: the bridge-deployed action is refused (fail closed)" || bad "[$mode] marker absent but it ran: $(call_text)"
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

say "M16 - an accessor reached by put_object is gated like a verb call (a write outside its target)"
for mode in refuse read-only allow; do
  put_obj bob/acc "$BOB"
  start_bob "$mode"
  call put_object '{"path":"alice","value":{"x":1}}'
  if [ "$mode" = allow ]; then
    hit bob/acc && ok "[$mode] control: alice's accessor ran and wrote (the refusals below are not vacuous)" \
      || echo "  skip : [$mode] bob may not PUT alice, so the accessor never ran: $(call_msg)"
  elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ] || [ "$HAS_OWNED" != 1 ]; then
    refused_call && ok "[$mode] put_object on alice's accessor is refused" || bad "[$mode] put_object ran through a foreign accessor: $(call_text)"
    REFUSAL=$(call_msg)
    hit bob/acc && bad "[$mode] the accessor wrote bob's object" || ok "[$mode] bob's object is unchanged"
    printf '%s' "$REFUSAL" | grep -q "$VAR" && ok "[$mode] the refusal names $VAR" || bad "[$mode] the refusal does not name $VAR: $REFUSAL"
  fi
  mcp_stop
done
start_bob refuse
put_obj bob/acc "$BOB"
call delete_object '{"path":"alice"}'
refused_call && ok "[refuse] delete_object on alice's accessor is refused" || bad "[refuse] delete_object ran through a foreign accessor: $(call_text)"
mcp_stop

say "M16 - an inherited ancestor verb reached by the OPTIONS probe counts as foreign"
put_obj alice/sub "$ALICE"
HDRS=$(curl -gs -D - -o /dev/null -X OPTIONS -H "authorization: Bearer $BOB" "$BASE/v1/alice/sub:poke" | tr -d '\r')
if printf '%s' "$HDRS" | grep -qi '^allow:.*POST'; then
  for mode in refuse read-only allow; do
    put_obj "bob/inh_$mode" "$BOB"
    start_bob "$mode"
    call invoke_verb "$(jq -nc --arg p "bob/inh_$mode" '{route:"alice/sub:poke",input:{path:$p}}')"
    if [ "$mode" = allow ]; then
      hit "bob/inh_$mode" && ok "[$mode] control: the inherited verb ran and wrote" || bad "[$mode] the inherited verb did not run: $(call_msg)"
    elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
      refused_call && ok "[$mode] the inherited foreign action is refused" || bad "[$mode] the inherited foreign action ran: $(call_text)"
      hit "bob/inh_$mode" && bad "[$mode] the inherited verb wrote bob's object" || ok "[$mode] bob's object is unchanged"
    fi
    mcp_stop
  done
else
  echo "  skip : the host does not answer Allow: POST for an inherited ancestor verb: $HDRS"
fi

say "M16 - a read-only delegated grant is delegation-bound in every mode (the gate never replaces the host's wording)"
if [ "$HAS_DELEG" = 1 ]; then
  GT=$(jq -rn --arg v "urn:ietf:params:oauth:grant-type:token-exchange" '$v|@uri')
  TTG=$(jq -rn --arg v "urn:restact:params:oauth:token-type:grant" '$v|@uri')
  TTA=$(jq -rn --arg v "urn:ietf:params:oauth:token-type:access_token" '$v|@uri')
  req POST "$BASE/v1/tokens/grants" '{"actor":"bob"}' "$ALICE"
  GID=$(printf '%s' "$BODY" | jq -r '.id // empty')
  DTOK=$(curl -gs -X POST "$BASE/v1/tokens/exchange" -H 'content-type: application/x-www-form-urlencoded' \
    --data "grant_type=$GT&subject_token=$GID&subject_token_type=$TTG&actor_token=$BOB&actor_token_type=$TTA" | jq -r '.access_token // empty')
  if [ -n "$DTOK" ]; then
    for mode in refuse read-only allow; do
      put_obj "alice/dg_$mode" "$ALICE"
      mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$DTOK" "$VAR=$mode"
      call invoke_verb "$(jq -nc --arg p "alice/dg_$mode" '{route:"alice:poke",input:{path:$p}}')"
      refused_call && ok "[$mode] a read-only delegated token's action is refused" || bad "[$mode] a delegated read-only token ran an action: $(call_text)"
      # The bridge parses no token, so where it refuses locally (refuse, or read-only on a host without
      # the scope) the call never reaches the host; the host's wording is seen wherever the call is sent.
      if [ "$mode" = refuse ] || { [ "$mode" = read-only ] && [ "$HAS_SCOPE" != 1 ]; }; then
        call_msg | grep -q "$VAR" && ok "[$mode] refused locally, naming $VAR" || bad "[$mode] not the bridge's refusal: $(call_msg)"
      else
        printf '%s' "$BODY" | jq -e '.result.structuredContent.restact_code == "delegation-bound"' >/dev/null 2>&1 \
          && ok "[$mode] the host's delegation-bound refusal is what the caller sees" || bad "[$mode] not delegation-bound: $(call_msg)"
      fi
      hit "alice/dg_$mode" "$ALICE" && bad "[$mode] the delegated token wrote" || ok "[$mode] nothing was written"
      mcp_stop
    done
  else
    bad "the delegation exchange gave no token"
  fi
else
  echo "  skip : the host does not advertise delegated-tokens"
fi

# start_stub <port> <log> <features-csv> serves a discovery listing stub:go (a stateful action) whose
# marker is true only for the token client-tok-m16, and logs "METHOD PATH scope=<header or ->".
start_stub() {
  python3 -I -c '
import http.server, json, sys
port, log, feats = int(sys.argv[1]), sys.argv[2], sys.argv[3].split(",")
def disc(owned):
    return json.dumps({"service": {"features": feats}, "verbs": [{"route": "stub:go", "ownedByCaller": owned, "verb": {"name": "go", "kind": "action", "capabilities": {"interfaces": ["rest-act:plugin/object@0.1.0"]}}}]}).encode()
class H(http.server.BaseHTTPRequestHandler):
    def _rec(self):
        with open(log, "a") as f:
            f.write(self.command + " " + self.path + " scope=" + (self.headers.get("Restact-Write-Scope") or "-") + "\n")
        mine = self.headers.get("Authorization") == "Bearer client-tok-m16"
        body = disc(mine) if self.path.startswith("/.well-known/restact") else b"{\"ok\":true}"
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    do_GET = do_POST = do_PUT = do_DELETE = do_OPTIONS = _rec
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
' "$1" "$2" "$3" &
  STUB_PIDS="$STUB_PIDS $!"
  for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$1/.well-known/restact" >/dev/null 2>&1 && break; sleep 0.1; done
  : >"$2"
}

say "M16 - a second host that never advertises the scope: its stateful action is refused, nothing is sent"
STUB_LOG=$(mktemp "${TMPDIR:-/tmp}/restact-m16.XXXXXX")
start_stub "$STUB_PORT" "$STUB_LOG" data-plane,verb-owned-by-caller
mcp_start RESTACT_MCP_HOSTS="a=$BASE,b=http://127.0.0.1:$STUB_PORT" RESTACT_MCP_BEARER_A="$BOB" RESTACT_MCP_BEARER_B="$BOB" "$VAR=read-only"
call invoke_verb '{"host":"b","route":"stub:go"}'
refused_call && ok "[two hosts] the stub's action is refused under read-only" || bad "[two hosts] the stub's action ran: $(call_text)"
grep -q "/.well-known/restact" "$STUB_LOG" && ok "[two hosts] the stub was asked for discovery (the intercept fired)" || bad "[two hosts] the stub saw no discovery request"
grep -qE "^POST " "$STUB_LOG" && bad "[two hosts] the stub received a POST: $(cat "$STUB_LOG")" || ok "[two hosts] the stub received no POST"
mcp_stop

say "M16 - under RESTACT_MCP_LISTEN the gate decides on the caller's own Authorization, not the fan-out token"
SCOPE_PORT=$((RESTACT_TEST_PORT + 2))
LISTEN_PORT=$((RESTACT_TEST_PORT + 3))
LURL="http://127.0.0.1:$LISTEN_PORT/mcp"
SCOPE_LOG=$(mktemp "${TMPDIR:-/tmp}/restact-m16.XXXXXX"); STUB_LOGS="$STUB_LOGS $SCOPE_LOG"
start_stub "$SCOPE_PORT" "$SCOPE_LOG" data-plane,verb-owned-by-caller,invocation-write-scope
CLIENT_TOK=""
h_post() { # <json> [sid] -> RC, BODY, HDRS, with the current CLIENT_TOK as the caller's bearer
  local hdr args out
  hdr=$(mktemp "${TMPDIR:-/tmp}/restact-m16.XXXXXX")
  args=(-sS -D "$hdr" -X POST "$LURL" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream'
        -H "Authorization: Bearer $CLIENT_TOK" -w $'\n%{http_code}' --data-binary "$1")
  [ -n "${2:-}" ] && args+=(-H "mcp-session-id: $2")
  out=$(curl "${args[@]}"); RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
  HDRS=$(tr -d '\r' <"$hdr"); rm -f "$hdr"
}
h_json() { case "$BODY" in "{"*) printf '%s' "$BODY";; *) printf '%s\n' "$BODY" | grep '^data: {' | tail -1 | sed 's/^data: //';; esac; }
h_session() { # opens a session as CLIENT_TOK
  h_post '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}'
  HSID=$(printf '%s\n' "$HDRS" | grep -i '^mcp-session-id:' | tail -1 | cut -d: -f2- | sed 's/^[[:space:]]*//')
  [ -n "$HSID" ] || return 1
  h_post '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$HSID"
}
RPC_ID=10
h_rpc() { RPC_ID=$((RPC_ID + 1)); h_post "$(jq -nc --argjson id "$RPC_ID" --arg m "$1" --argjson p "$2" '{jsonrpc:"2.0",id:$id,method:$m,params:$p}')" "$HSID"; BODY=$(h_json); }
env -u RESTACT_MCP_BEARER -u RESTACT_URL -u RESTACT_CONTEXT -u RESTACT_TOKEN \
  RESTACT_MCP_HOSTS="a=http://127.0.0.1:$SCOPE_PORT" RESTACT_MCP_BEARER_A="fanout-tok-m16" \
  RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" RESTACT_MCP_ALLOW_SHARED_LISTENER=1 "$VAR=read-only" \
  "$VBIN" mcp >/dev/null 2>"$STUB_LOG.br" </dev/null &
BR_PID=$!
STUB_PIDS="$STUB_PIDS $BR_PID"
up=0
for _ in $(seq 1 150); do
  curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -ne 7 ] && { up=1; break; }
  kill -0 "$BR_PID" 2>/dev/null || break
  sleep 0.1
done
if [ "$up" = 1 ]; then
  for tok in client-tok-m16 other-tok-m16; do
    CLIENT_TOK="$tok"
    h_session || { bad "[listen] session for $tok failed ($RC)"; continue; }
    : >"$SCOPE_LOG"
    h_rpc tools/call '{"name":"invoke_verb","arguments":{"host":"a","route":"stub:go"}}'
    grep -q "^POST /v1/stub:go" "$SCOPE_LOG" && ok "[listen] the call as $tok reached the stub (the intercept fired)" || bad "[listen] no POST for $tok: $(cat "$SCOPE_LOG")"
    if [ "$tok" = client-tok-m16 ]; then
      grep -q "^POST /v1/stub:go scope=-$" "$SCOPE_LOG" && ok "[listen] the caller's own action (marker true for its token) is unscoped" \
        || bad "[listen] the caller's own action was scoped or not sent: $(cat "$SCOPE_LOG")"
    else
      grep -q "^POST /v1/stub:go scope=none$" "$SCOPE_LOG" && ok "[listen] another caller's action is scoped none, decided on that caller's own discovery" \
        || bad "[listen] another caller's action was not scoped: $(cat "$SCOPE_LOG")"
    fi
  done
else
  bad "[listen] the bridge did not start: $(head -c 300 "$STUB_LOG.br")"
fi
kill "$BR_PID" 2>/dev/null; wait "$BR_PID" 2>/dev/null
rm -f "$STUB_LOG.br"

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
  # A shadow: bob's template route, alice's exact entry on her own object. Strict binding needs the
  # template's object first; compose=deny keeps bob's template provably his (a composer is not).
  put_obj docs "$BOB"; put_obj docs/a1 "$ALICE"; put_obj docs/b1 "$BOB"; put_obj bob/sh_a "$BOB"; put_obj bob/sh_b "$BOB"
  deploy "$BOB" "docs/%7Bid%7D:render&kind=action&exec=public&object=allow&compose=deny" "$POKE"
  deploy "$ALICE" "docs/a1:render&kind=action&exec=public&object=allow" "$POKE"
  call invoke_verb '{"route":"docs/a1:render","input":{"path":"bob/sh_a"}}'
  hit bob/sh_a && bad "[shadow] alice's shadow wrote bob's object" || ok "[shadow] the shadowed object's call is scoped"
  call invoke_verb '{"route":"docs/b1:render","input":{"path":"bob/sh_b"}}'
  hit bob/sh_b && ok "[shadow] the unshadowed object runs bob's own code and writes" || bad "[shadow] bob's own template did not write: $(call_msg)"
  mcp_stop
  # An accessor reached by put_object is scoped: it cannot write outside its target. An earlier
  # case left .hit on bob/acc and a PUT merges, so the object is deleted before it is made afresh.
  req DELETE "$BASE/v1/bob/acc" "" "$BOB"; put_obj bob/acc "$BOB"
  start_bob read-only
  call put_object '{"path":"alice","value":{"x":1}}'
  hit bob/acc && bad "[scope] an accessor wrote bob's object under Restact-Write-Scope: none" || ok "[scope] the accessor's write outside its target is blocked"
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
