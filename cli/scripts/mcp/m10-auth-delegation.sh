#!/usr/bin/env bash
# Consolidated MCP Auth, Provenance & Delegation Suite: M10 provenance, M16 foreign actions, M17 delegated grants, M11 context.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner
command -v python3 >/dev/null 2>&1 || { echo "python3 not found (stub servers, recording sink)"; exit 2; }
[ -x "$VBIN" ] || { echo "restact not built at $VBIN; build: cargo build -p restact"; exit 2; }
CLI_BIN="${RESTACT_BIN:-$REPO_ROOT/target/debug/restact}"
[ -x "$CLI_BIN" ] || { echo "restact binary missing at $CLI_BIN; build: cargo build -p restact"; exit 2; }
# The next three ports above RESTACT_TEST_PORT hold the M15 and M16 stubs, the M11 sink and the bridge listeners, never together; checked once up front.
for pp in $((RESTACT_TEST_PORT + 1)) $((RESTACT_TEST_PORT + 2)) $((RESTACT_TEST_PORT + 3)); do
  if python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$pp"; then
    echo "m10: port $pp is in use; pick a RESTACT_TEST_PORT whose next three ports are free"; exit 2
  fi
done

test_host_kill_port
test_host_preflight

# === M10: Provenance ===
# M10 (ADR-0109 U4) — get_provenance, the delegation stamps (boundVia / deployedVia) passed
# through, and the `delegation-bound` refusal's tool-error wording (DESIGN.md D28). Against a
# real host: get_provenance is listed exactly when the host advertises `object-provenance`
# (a stub discovery document stands in for a host without it: the reference host always
# advertises it), a provenance read returns {created, updated:{subject, actor?, at}}, a
# stranger is refused exactly as a plain GET refuses, get_verb carries `boundVia` for an
# elevated verb written under a delegated token, and a bound token's write becomes a tool
# error whose neutral wording says a delegation refused the call (restact/restactd#270).
#
# Port/kill discipline: own ports, killed only by the PID recorded (`stop_host`, STUB_PID).
M10_PORT="${M10_PORT:-18195}"
M10_STUB_PORT="${M10_STUB_PORT:-18196}"
BOUND_WORDING="a delegation refused this call"

m10_call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
m10_tool_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }
m10_tool_err() { printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1; }
m10_has_tool() { printf '%s' "$BODY" | jq -e --arg t "$1" '[.result.tools[].name] | index($t) != null' >/dev/null 2>&1; }
m10_tool_text() { printf '%s' "$BODY" | jq -r '[.result.content[]?.text] | join(" ")'; }
form_enc() { jq -rn --arg v "$1" '$v|@uri'; }

# The delegation flow (conformance's grant_and_exchange): the subject creates a grant naming the
# actor, the actor exchanges it for a short-lived token whose subject is the grantor.
GT=$(form_enc "urn:ietf:params:oauth:grant-type:token-exchange")
TTG=$(form_enc "urn:restact:params:oauth:token-type:grant")
TTA=$(form_enc "urn:ietf:params:oauth:token-type:access_token")
# delegate <subject-jwt> <actor-sub> <actor-jwt> [grant-json-extra]: sets DTOK (empty on failure).
delegate() {
  local extra="${4:-}" gid out
  req POST "$BASE/act/tokens/grants" "{\"actor\":\"$2\"$extra}" "$1"
  gid=$(printf '%s' "$BODY" | jq -r '.id // empty')
  GRANT_ID="$gid"
  DTOK=""
  [ -n "$gid" ] || return 1
  out=$(curl -gs -X POST "$BASE/act/tokens/exchange" -H 'content-type: application/x-www-form-urlencoded' \
    --data "grant_type=$GT&subject_token=$gid&subject_token_type=$TTG&actor_token=$3&actor_token_type=$TTA")
  DTOK=$(printf '%s' "$out" | jq -r '.access_token // empty')
  [ -n "$DTOK" ]
}

ALICE=$(mint_sub alice)
BOB=$(mint_sub bob)
CAROL=$(mint_sub carol)

run_listing_gate_round() {
  say "M10 — get_provenance is listed exactly when the host advertises object-provenance"
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  m10_has_tool get_provenance && ok "against the reference host (advertises object-provenance), get_provenance is listed" \
    || bad "get_provenance missing from tools/list: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  if printf '%s' "$BODY" | jq -e '(.result.tools[] | select(.name=="get_provenance") | .annotations) as $a
      | ($a.readOnlyHint == true) and ($a.idempotentHint == true)' >/dev/null 2>&1; then
    ok "get_provenance is annotated read-only + idempotent (a read tool, no flag)"
  else
    bad "get_provenance annotations wrong or tool missing"
  fi
  mcp_stop
  stop_host

  # a host that does not advertise the token: a stub serving only discovery + healthz, which
  # records every request path so "nothing was sent" is asserted black-box
  STUB_LOG=$(mktemp "${TMPDIR:-/tmp}/m10-provenance.XXXXXX")
  m10_start_stub "\"data-plane\""
  mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$M10_STUB_PORT"
  mcp_req tools/list '{}'
  if m10_has_tool get_provenance; then
    bad "get_provenance must be absent against a host without object-provenance"
  elif m10_has_tool get_object; then
    ok "against a host without object-provenance, get_provenance is absent (get_object remains)"
  else
    bad "the stub round is broken (no get_object either): $(printf '%s' "$BODY" | head -c 300)"
  fi
  m10_call get_provenance '{"path":"rooms/lobby"}'
  refused_as tool 'does not advertise' && ok "calling get_provenance anyway is refused" || bad "get_provenance on an unadvertising host was accepted: $BODY"
  if printf '%s' "$BODY" | grep -q "object-provenance" && ! grep -q "meta=provenance" "$STUB_LOG"; then
    ok "...the refusal names object-provenance and no provenance request reached the host"
  else
    bad "refusal did not name the token, or a request was sent: $(head -c 300 "$STUB_LOG") / $BODY"
  fi
  mcp_stop
  m10_stop_stub

  # a recording stub that DOES advertise it: unsafe paths are refused with nothing sent, and a
  # safe path (positive control) does reach the host
  : >"$STUB_LOG"
  m10_start_stub "\"data-plane\", \"object-provenance\""
  mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$M10_STUB_PORT"
  m10_call get_provenance '{"path":"rooms/../lobby"}'
  refused_as params 'could address a different object' && ! grep -q "meta=provenance" "$STUB_LOG" \
    && ok "an unsafe path is refused and nothing was sent" \
    || bad "unsafe path accepted or sent: $BODY / $(head -c 300 "$STUB_LOG")"
  m10_call get_provenance '{"path":"rooms/lobby"}'
  grep -q "GET /act/rooms/lobby?meta=provenance" "$STUB_LOG" \
    && ok "positive control: a safe path does reach the host" \
    || bad "safe path never reached the stub: $(head -c 300 "$STUB_LOG")"
  mcp_stop
  m10_stop_stub
  rm -f "$STUB_LOG"
  section_done run_listing_gate_round
}

# m10_start_stub <feature-token-list-as-json-array-items>: sets STUB_PID; logs "METHOD path" to $STUB_LOG.
m10_start_stub() {
  python3 - "$M10_STUB_PORT" "$STUB_LOG" "[$1]" <<'PY' >/dev/null 2>&1 &
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
DOC = json.dumps({"service": {"features": json.loads(sys.argv[3])}, "verbs": []}).encode()
LOG = sys.argv[2]
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        with open(LOG, "a") as f:
            f.write("GET " + self.path + "\n")
        if self.path.startswith("/.well-known/restact"):
            body, ct = DOC, "application/json"
        elif self.path.startswith("/healthz"):
            body, ct = b"ok", "text/plain"
        else:
            body, ct = b'{"status":404}', "application/problem+json"
        self.send_response(200 if ct != "application/problem+json" else 404)
        self.send_header("content-type", ct)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a): pass
HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
  STUB_PID=$!
  for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$M10_STUB_PORT/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
}
m10_stop_stub() {
  [ -n "${STUB_PID:-}" ] || return 0
  kill "$STUB_PID" 2>/dev/null
  wait "$STUB_PID" 2>/dev/null
  STUB_PID=
}
# lib.sh's EXIT trap does not know the stub: a failed round must not leave serve_forever behind
# (it would hold the suite's stdout open, and its port).
# One trap for the whole file: every section's cleanup runs on any exit path, by recorded pid.
cleanup_all() {
  mcp_stop
  force_stop_host
  m10_stop_stub
  local fn
  for fn in cleanup_m15 cleanup_m16 cleanup_m17 cleanup_m11; do
    declare -F "$fn" >/dev/null && "$fn"
  done
}
trap cleanup_all EXIT

run_provenance_round() {
  say "M10 — a provenance read, a stranger's refusal"
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "host failed to start"; return 0; }
  # alice creates a private room object, bob is granted write on it; carol is a stranger
  req PUT "$BASE/act/rooms/lobby" '{"topic":"hello","$policy":{"read":["owner","sub:bob"],"write":["owner","sub:bob"]}}' "$ALICE"
  is_2xx && ok "seed rooms/lobby as alice" || bad "seed rooms/lobby ($RC): $BODY"
  req PUT "$BASE/act/rooms/lobby" '{"topic":"edited"}' "$BOB"
  is_2xx && ok "bob (granted write) edits it" || bad "bob's write ($RC): $BODY"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB"
  m10_call get_provenance '{"path":"rooms/lobby"}'
  if m10_tool_ok && printf '%s' "$BODY" | jq -e '
      .result.structuredContent as $p
      | ($p.created.subject == "alice") and ($p.updated.subject == "bob")
        and ($p.created.at | type == "string") and ($p.updated.at | type == "string")
        and (($p | tostring) | test("grant") | not)' >/dev/null 2>&1; then
    ok "get_provenance: created by alice, last updated by bob, with timestamps, and no grant id"
  else
    bad "get_provenance result wrong: $BODY"
  fi
  # the host agrees (black-box cross-check, independent of the bridge)
  curl -gs -H "authorization: Bearer $BOB" "$BASE/act/rooms/lobby?meta=provenance" \
    | jq -e '.created.subject == "alice" and .updated.subject == "bob"' >/dev/null 2>&1 \
    && ok "the host's own ?meta=provenance agrees" || bad "the host's provenance facet disagrees"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$CAROL"
  m10_call get_provenance '{"path":"rooms/lobby"}'
  if m10_tool_err && ! printf '%s' "$BODY" | jq -e '.result.structuredContent | has("created")' >/dev/null 2>&1; then
    ok "a stranger's get_provenance is a tool error carrying no provenance"
  else
    bad "a stranger read provenance, or the refusal was not a tool error: $BODY"
  fi
  # same refusal a plain get_object gives, not a delegation message
  m10_call get_object '{"path":"rooms/lobby"}'
  PLAIN=$(m10_tool_text)
  m10_call get_provenance '{"path":"rooms/lobby"}'
  [ "$(m10_tool_text)" = "$PLAIN" ] && ok "the refusal text is exactly get_object's" || bad "refusal text differs: [$(m10_tool_text)] vs [$PLAIN]"
  [ -n "$(m10_tool_text)" ] || bad "the stranger's refusal carries no text"
  printf '%s' "$(m10_tool_text)" | grep -q "a delegation refused this call" && bad "a stranger's refusal (a 404) must not use the delegation wording" || ok "...and it is not the delegation wording"
  mcp_stop
  stop_host
  section_done run_provenance_round
}

run_access_round() {
  say "M10 — get_access: the caller's own access, and a stranger's refusal"
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "host failed to start"; return 0; }
  # alice owns the object, bob may read it (not write), carol is a stranger
  req PUT "$BASE/act/rooms/ledger" '{"topic":"books","$policy":{"read":["owner","sub:bob"],"write":["owner"]}}' "$ALICE"
  is_2xx && ok "seed rooms/ledger as alice (bob reads, only the owner writes)" || bad "seed rooms/ledger ($RC): $BODY"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE"
  mcp_req tools/list '{}'
  m10_has_tool get_access && ok "against the reference host (advertises object-access-read), get_access is listed" \
    || bad "get_access missing from tools/list: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  m10_call get_access '{"path":"rooms/ledger"}'
  if m10_tool_ok && printf '%s' "$BODY" | jq -e '.result.structuredContent
      | (.read == true) and (.write == true) and (.delete == true) and (.manage == true)' >/dev/null 2>&1; then
    ok "get_access as the owner: read, write, delete and manage are all true"
  else
    bad "get_access as the owner wrong: $BODY"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB"
  m10_call get_access '{"path":"rooms/ledger"}'
  if m10_tool_ok && printf '%s' "$BODY" | jq -e '.result.structuredContent
      | (.read == true) and (.write == false) and (.delete == false) and (.manage == false)' >/dev/null 2>&1; then
    ok "get_access as a reader (bob): read true, write, delete and manage false"
  else
    bad "get_access as a reader wrong: $BODY"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$CAROL"
  m10_call get_provenance '{"path":"rooms/ledger"}'
  PROV_REFUSAL=$(m10_tool_text)
  m10_call get_access '{"path":"rooms/ledger"}'
  if m10_tool_err && [ -n "$(m10_tool_text)" ] && [ "$(m10_tool_text)" = "$PROV_REFUSAL" ] \
      && ! printf '%s' "$BODY" | jq -e '.result.structuredContent | has("read")' >/dev/null 2>&1; then
    ok "a stranger's get_access is the tool error get_provenance gives, with no access members"
  else
    bad "a stranger's get_access differs from get_provenance's refusal: [$(m10_tool_text)] vs [$PROV_REFUSAL]: $BODY"
  fi
  mcp_stop

  # get_verb_access: alice's verb, which bob may run and not read. Strict binding needs its object first.
  req PUT "$BASE/act/vdesk" '{"v":0}' "$ALICE"
  is_2xx || bad "seed vdesk ($RC): $BODY"
  deploy_js "vdesk:peek" function "" "$ALICE" 'function invoke(i){ return "ok"; }'
  local DEPLOY_RC="$RC"
  req PUT "$BASE/act/vdesk:peek/policy" '{"read":["owner"],"execute":["owner","sub:bob"]}' "$ALICE"
  case "$DEPLOY_RC/$RC" in 2??/2??) ok "alice deploys vdesk:peek and lets bob run it" ;; *) bad "seed vdesk:peek ($DEPLOY_RC/$RC): $BODY" ;; esac

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE"
  mcp_req tools/list '{}'
  m10_has_tool get_verb_access && ok "against the reference host (advertises verb-access-read), get_verb_access is listed" \
    || bad "get_verb_access missing from tools/list: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  m10_call get_verb_access '{"object":"vdesk","verb":"peek"}'
  if m10_tool_ok && printf '%s' "$BODY" | jq -e '.result.structuredContent
      == {route:"vdesk:peek",kind:"function",runsAs:"caller",invoker:false,read:true,execute:true}' >/dev/null 2>&1; then
    ok "get_verb_access as the owner: the verb's facts, read and execute true"
  else
    bad "get_verb_access as the owner wrong: $BODY"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB"
  m10_call get_verb_access '{"object":"vdesk","verb":"peek"}'
  if m10_tool_ok && printf '%s' "$BODY" | jq -e '.result.structuredContent | (.read == false) and (.execute == true)' >/dev/null 2>&1; then
    ok "get_verb_access as an execute-only caller: read false, execute true"
  else
    bad "get_verb_access as an execute-only caller wrong: $BODY"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$CAROL"
  m10_call get_verb_access '{"object":"vdesk","verb":"peek"}'
  if ! m10_tool_ok && ! printf '%s' "$BODY" | jq -e '.result.structuredContent | has("execute")' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q 'vdesk:peek'; then
    ok "a stranger's get_verb_access is refused, with no access members"
  else
    bad "a stranger's get_verb_access was not refused: $BODY"
  fi
  mcp_stop
  stop_host
  section_done run_access_round
}

# M10 — RESTACT_MCP_WRITE_SCOPE (ADR-0187): the relay shape. alice's harness-only writer is a runs_as=owner action whose
# execute list admits the agent and which checks its invoker; bob, who owns another object, deploys a relay with a *:write
# call edge and the same execute list. A bridge started with RESTACT_MCP_FOREIGN_ACTIONS=allow sends the agent's call through
# bob's relay unscoped, so alice's writer runs; the configured scope must make the host refuse that composed entry.
run_write_scope_round() {
  say "M10 — RESTACT_MCP_WRITE_SCOPE: a relay to another owner's runs_as=owner writer, the data plane under a prefix, startup refusals"
  local AGENT PW SCOPE_VAR="RESTACT_MCP_WRITE_SCOPE" PFX='"agent/notes"' pol W_RC R_RC S_RC v out rc held OP
  AGENT=$(mint_sub agent)
  held=$(mktemp "${TMPDIR:-/tmp}/m10-write-scope-held.XXXXXX")
  marker() { curl -gs -H "authorization: Bearer $ALICE" "$BASE/act/vault" | jq -r '.marker // "absent"'; }
  reset_marker() { req PUT "$BASE/act/vault" '{"marker":"none"}' "$ALICE"; }
  share_with_agent() { # <owner-token> <route> [jq]: add the agent to the execute list, leaving the rest of the policy
    pol=$(curl -gs -H "authorization: Bearer $1" "$BASE/act/$2/policy" | jq -c '.execute=["owner","sub:agent"]'"${3:-}")
    req PUT "$BASE/act/$2/policy" "$pol" "$1"
  }
  m10_status_is() { printf '%s' "$BODY" | jq -e --argjson s "$1" '.result.structuredContent.status == $s' >/dev/null 2>&1; }
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "host failed to start"; rm -f "$held"; return 0; }
  req GET "$BASE/.well-known/restact" "" "$AGENT"
  printf '%s' "$BODY" | jq -e '.service.features | index("invocation-write-scope") != null' >/dev/null 2>&1 \
    && ok "the reference host advertises invocation-write-scope" || bad "the host lacks invocation-write-scope; every row below is meaningless"
  req PUT "$BASE/act/vault" '{"marker":"none"}' "$ALICE"; is_2xx || bad "seed vault ($RC): $BODY"
  req PUT "$BASE/act/hub" '{"x":1}' "$BOB"; is_2xx || bad "seed hub ($RC): $BODY"
  # Under the default pairwise identity alice cannot name the agent in code; her own probe tells her the keyed name.
  deploy_js "vault:whoami" "function&exec=public" "" "$ALICE" 'function invoke(i){ return caller.subject(); }'
  is_2xx || bad "deploy vault:whoami ($RC): $BODY"
  PW=$(curl -gs -H "authorization: Bearer $AGENT" "$BASE/act/vault:whoami" | tr -d '"\r\n')
  deploy_js "vault:write" "action&runs_as=owner&invoker=1&object=allow" "" "$ALICE" \
    "function invoke(i){ if (caller.invoker() !== \"$PW\") { throw new Error(\"invoker is not the agent\"); } obj.set(\"marker\", \"written\"); return \"ok\"; }"
  W_RC="$RC"
  # bob's relay is another account's verb, so the writer lists him for its invoker() check (ADR-0241).
  share_with_agent "$ALICE" vault:write '|.invokerVia=["sub:bob"]'
  case "$W_RC" in
    2??) is_2xx && [ -n "$PW" ] && ok "alice deploys her runs_as=owner writer (execute: owner and the agent), checking the invoker against '${PW:0:8}...'" \
      || bad "writer share or invoker name failed (policy $RC, invoker name '$PW'): $BODY" ;;
    *) bad "writer deploy failed ($W_RC)" ;;
  esac
  deploy_js "hub:relay" "action" "*:write" "$BOB" 'function invoke(i){ return compose("vault:write", ""); }'
  R_RC="$RC"
  share_with_agent "$BOB" hub:relay
  case "$R_RC" in
    2??) is_2xx && ok "bob deploys his relay (*:write call edge, execute: owner and the agent)" || bad "relay share failed ($RC): $BODY" ;;
    *) bad "relay deploy failed ($R_RC)" ;;
  esac

  # Control against the host alone: its refusal of the composed entry is live today, so the rows below test the bridge.
  S_RC=$(curl -gs -o "$held" -w '%{http_code}' -X POST -H "authorization: Bearer $AGENT" -H 'content-type: application/json' \
    -H "Restact-Write-Scope: $PFX" -d '{}' "$BASE/act/hub:relay")
  [ "$S_RC" = 403 ] && grep -q 'another owner' "$held" \
    && ok "control: the host itself refuses the relay under a scope (403, another owner's authority)" \
    || bad "control: the host did not refuse a scoped relay: $S_RC $(head -c 300 "$held")"
  reset_marker

  # Control: no variable. The fixture is live and the relay writes alice's marker.
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$AGENT" RESTACT_MCP_FOREIGN_ACTIONS=allow
  m10_call call_action '{"route":"hub:relay","input":{}}'
  m10_tool_ok && ok "control: through an allow bridge with no write scope the relay call succeeds" \
    || bad "control: the relay did not run, so the fixture is not live: $(m10_tool_text)"
  [ "$(marker)" = written ] && ok "control: alice's marker was written through bob's relay" || bad "control: marker is '$(marker)', the relay never reached the writer"
  mcp_stop
  reset_marker

  # The agent's own async-capable action, for the unsafe-route and poll rows below.
  req PUT "$BASE/act/agent" '{"x":1}' "$AGENT"; is_2xx || bad "seed agent ($RC): $BODY"
  deploy_js "agent:slow" "action" "" "$AGENT" 'function invoke(i){ return "done"; }'
  is_2xx || bad "deploy agent:slow ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$AGENT" RESTACT_MCP_FOREIGN_ACTIONS=allow \
    RESTACT_MCP_ALLOW_REGISTRATIONS=1 "$SCOPE_VAR=$PFX"
  m10_call call_action '{"route":"hub:relay","input":{}}'
  m10_tool_err && ok "a write scope makes the relay call a tool error" || bad "the relay ran under $SCOPE_VAR=$PFX: $(m10_tool_text)"
  if m10_status_is 403 && m10_tool_text | grep -q "does not enter a verb that runs with another owner"; then
    ok "...it is the host's own refusal, status 403 and its wording, unchanged"
  else
    bad "not the host's refusal of the composed entry: $(m10_tool_text) / $(printf '%s' "$BODY" | jq -c '.result.structuredContent' 2>/dev/null)"
  fi
  [ "$(marker)" = none ] && ok "alice's marker is unchanged" || bad "alice's marker changed to '$(marker)' under a write scope"
  # Inside the prefix the agent's own data-plane write goes through; outside it the host refuses it.
  m10_call put_object '{"path":"agent/notes/n1","value":{"v":1}}'
  m10_tool_ok && ok "under the scope the agent's write inside the prefix succeeds" || bad "inside-prefix write refused: $(m10_tool_text)"
  m10_call put_object '{"path":"agent/other/n2","value":{"v":2}}'
  if m10_tool_err && m10_status_is 403 && m10_tool_text | grep -Eqi "outside this request.s write scope"; then
    ok "the agent's write outside the prefix is the host's 403, outside this request's write scope"
  else
    bad "outside-prefix write not refused by the host: $(m10_tool_text)"
  fi
  req GET "$BASE/act/agent/other/n2" "" "$AGENT"
  [ "$RC" = 404 ] && ok "...and nothing was created outside the prefix" || bad "agent/other/n2 exists or is unreadable ($RC): $BODY"
  # A schedule fires later as the caller, outside the scope: the bridge refuses the create itself.
  m10_call create_schedule '{"target":"agent:slow","intervalSeconds":3600}'
  if m10_tool_err && m10_tool_text | grep -q "$SCOPE_VAR" && m10_tool_text | grep -qi "cannot bound"; then
    ok "under the scope a schedule create is refused by the bridge, naming the variable and why"
  else
    bad "the schedule create was not refused by the bridge: $(m10_tool_text)"
  fi
  req GET "$BASE/act/schedules" "" "$AGENT"
  if is_2xx && ! printf '%s' "$BODY" | grep -q 'agent:slow'; then ok "...and the host holds no such schedule"
  else bad "the host lists a schedule for agent:slow ($RC): $BODY"; fi
  # A safe read on a route the host takes no scope on is still served, without the header.
  m10_call get_verb '{"object":"agent","verb":"slow"}'
  m10_tool_ok && ok "under the scope a verb read (get_verb) still works" || bad "get_verb under the scope: $(m10_tool_text)"
  # An async call keeps the scope it started under (the bridge has no way to start one): start it with the scope on
  # the wire, poll it through the bridge.
  S_RC=$(curl -gs -o "$held" -w '%{http_code}' -X POST -H "authorization: Bearer $AGENT" -H 'content-type: application/json' \
    -H 'Prefer: respond-async' -H "Restact-Write-Scope: $PFX" -d '{}' "$BASE/act/agent:slow")
  OP=$(jq -r '.name // empty' "$held" 2>/dev/null | sed 's|^operations/||')
  [ "$S_RC" = 202 ] && [ -n "$OP" ] && ok "a respond-async start inside the scope is accepted (202)" \
    || bad "async start under a scope: $S_RC $(head -c 300 "$held")"
  m10_call get_operation "$(jq -nc --arg id "$OP" '{name:("operations/" + $id)}')"
  m10_tool_ok && ok "the poll through the bridge works under the scope" || bad "operation poll under the scope: $(m10_tool_text)"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$AGENT" RESTACT_MCP_FOREIGN_ACTIONS=allow "$SCOPE_VAR=none"
  m10_call call_action '{"route":"hub:relay","input":{}}'
  if m10_tool_err && m10_status_is 403 && m10_tool_text | grep -q "does not enter a verb that runs with another owner"; then
    ok "$SCOPE_VAR=none: the relay is refused by the host (403)"
  else
    bad "the relay was not refused under none: $(m10_tool_text)"
  fi
  [ "$(marker)" = none ] && ok "$SCOPE_VAR=none: alice's marker is unchanged" || bad "alice's marker changed to '$(marker)' under none"
  mcp_stop
  stop_host
  rm -f "$held"

  # Startup: a malformed value never reaches a host.
  for v in 'agent/notes' ''; do
    out=$(env RESTACT_MCP_HOST_URL="$BASE" "$SCOPE_VAR=$v" "$VBIN" mcp </dev/null 2>&1 >/dev/null); rc=$?
    if [ "$rc" = 2 ] && printf '%s' "$out" | grep -q "$SCOPE_VAR"; then ok "$SCOPE_VAR='$v' exits 2 naming the variable"
    else bad "$SCOPE_VAR='$v': rc=$rc out=$(printf '%s' "$out" | head -c 300)"; fi
  done

  # A host that does not advertise the feature: every call is refused by the bridge, nothing is sent beyond discovery.
  STUB_LOG=$(mktemp "${TMPDIR:-/tmp}/m10-write-scope.XXXXXX")
  m10_start_stub "\"data-plane\""
  mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$M10_STUB_PORT" RESTACT_MCP_BEARER="$AGENT" "$SCOPE_VAR=$PFX"
  m10_call get_object '{"path":"rooms/lobby"}'
  refused_as tool "$SCOPE_VAR" && printf '%s' "$BODY" | grep -q 'invocation-write-scope' \
    && ok "a host without invocation-write-scope: the call is refused, naming $SCOPE_VAR and the feature" \
    || bad "the unadvertising host was served: $BODY"
  if grep -q 'GET /.well-known/restact' "$STUB_LOG" && ! grep -q 'GET /act' "$STUB_LOG"; then
    ok "...and the host saw discovery and nothing else"
  else
    bad "the stub saw something beyond discovery, or no discovery at all: $(head -c 300 "$STUB_LOG")"
  fi
  mcp_stop
  : >"$STUB_LOG"
  mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$M10_STUB_PORT" RESTACT_MCP_BEARER="$AGENT"
  m10_call get_object '{"path":"rooms/lobby"}'
  grep -q 'GET /act/rooms/lobby' "$STUB_LOG" \
    && ok "control: without the variable the same host receives the read" || bad "control: the read never reached the stub: $(head -c 300 "$STUB_LOG")"
  mcp_stop
  m10_stop_stub
  rm -f "$STUB_LOG"
  section_done run_write_scope_round
}

run_delegation_round() {
  say "M10 — boundVia in get_verb, deployedVia in verb_history, and the delegation-bound wording"
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "host failed to start"; return 0; }
  # Readable by everybody, so carol's refused write below is a 403 and not a 404.
  req PUT "$BASE/act/vault/note" '{"s":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$ALICE"
  is_2xx || bad "seed vault/note ($RC): $BODY"
  # This host signs tokens: strict object binding by default (restact#282), so alice creates the
  # deploy target's object first (the delegated deploy below acts as alice).
  req PUT "$BASE/act/demo" '{"s":"anchor"}' "$ALICE"
  is_2xx || bad "create demo object as alice ($RC): $BODY"
  if ! delegate "$ALICE" bob "$BOB" ',"read_only":false'; then
    bad "could not create a write grant and exchange it (RC=$RC): $BODY"
  fi
  WRITE_GRANT="$GRANT_ID"
  # bob acts as alice: an elevated (runs_as=owner) verb deployed under the delegated token is
  # stamped boundVia = bob; a second delegated deploy puts the first into history with deployedVia.
  deploy_js "demo:stamped" "action&runs_as=owner&exec=public" "" "$DTOK" 'function invoke(i){ return "v1"; }'
  is_2xx && ok "a delegated elevated deploy of demo:stamped succeeds" || bad "delegated deploy ($RC): $BODY"
  deploy_js "demo:stamped" "action&runs_as=owner&exec=public" "" "$DTOK" 'function invoke(i){ return "v2"; }'
  is_2xx && ok "a delegated redeploy succeeds" || bad "delegated redeploy ($RC): $BODY"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE"
  HOSTDV=$(curl -gs -H "authorization: Bearer $ALICE" "$BASE/act/demo:stamped/history" | jq -c '[.history[].deployedVia]')
  m10_call verb_history '{"object":"demo","verb":"stamped"}'
  if [ "$HOSTDV" != "[]" ] && printf '%s' "$HOSTDV" | grep -q bob && m10_tool_ok \
     && printf '%s' "$BODY" | jq -e --argjson want "$HOSTDV" '[.result.structuredContent.history[].deployedVia] == $want' >/dev/null 2>&1; then
    ok "verb_history relays each entry's deployedVia exactly as the host does ($HOSTDV)"
  else
    bad "verb_history deployedVia missing or different (host says $HOSTDV): $BODY"
  fi
  m10_call get_verb '{"object":"demo","verb":"stamped"}'
  HOSTBV=$(curl -gs -H "authorization: Bearer $ALICE" "$BASE/act/demo:stamped/meta" | jq -r '.boundVia // empty')
  if [ -n "$HOSTBV" ] && m10_tool_ok \
     && printf '%s' "$BODY" | jq -e --arg b "$HOSTBV" '.result.structuredContent.boundVia == $b' >/dev/null 2>&1; then
    ok "get_verb carries boundVia ($HOSTBV) exactly as the host's :meta does"
  else
    bad "get_verb boundVia missing or different (host says '$HOSTBV'): $BODY"
  fi
  mcp_stop

  # the default (read-only) delegated token: a write is delegation-bound -> the tool-error wording
  delegate "$ALICE" bob "$BOB" || bad "read-only exchange failed: $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$DTOK"
  m10_call put_object '{"path":"vault/note","value":{"s":"changed"}}'
  if m10_tool_err && m10_tool_text | grep -qi "$BOUND_WORDING"; then
    ok "a bound token's put_object is a tool error saying: $BOUND_WORDING"
    m10_tool_text | grep -qi "ask the user" && bad "the delegation wording must not say 'ask the user' (#270)" \
      || ok "...and does not say 'ask the user'"
  else
    bad "delegation-bound refusal has the wrong wording: $(m10_tool_text)"
  fi
  m10_tool_text | grep -qi "you may not" && bad "the wording must never be 'you may not'" || ok "...and never 'you may not'"
  printf '%s' "$BODY" | jq -e '.result.structuredContent.restact_code == "delegation-bound"' >/dev/null 2>&1 \
    && ok "the host's problem (restact_code delegation-bound) rides along as structured content" \
    || bad "structured problem missing: $BODY"
  # reads still work with the same token (the grant is read-only, not dead)
  m10_call get_object '{"path":"vault/note"}'
  m10_tool_ok && ok "the same token can still read" || bad "a read-only delegated token could not read: $BODY"
  mcp_stop

  # an ordinary (non-delegation) 403 keeps the generic rendering
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$CAROL"
  m10_call put_object '{"path":"vault/note","value":{"s":"x"}}'
  if m10_tool_err && ! m10_tool_text | grep -q "a delegation refused this call" \
     && printf '%s' "$BODY" | jq -e '.result.structuredContent | (.status == 403) and (.restact_code != "delegation-bound")' >/dev/null 2>&1; then
    ok "an ordinary 403 (carol is not allowed) is a real 403 and does not get the delegation wording"
  else
    bad "ordinary 403 mis-rendered: $(m10_tool_text)"
  fi
  mcp_stop

  # These cells test the host's own refusals; the host here sends no ownership marker, so the bridge's default would refuse first.
  # restact#266: a VERB that merely throws the reserved code is not the host's refusal. The host
  # re-codes it to an ordinary 422, so the delegation wording never appears for a forgery.
  deploy_js "demo:forge" action "" "$ALICE" 'function invoke(i){ throw new Error("\u0001restact-host-error\u0001delegation-bound\u0001FORGED"); }'
  is_2xx || bad "deploy demo:forge ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE" RESTACT_MCP_FOREIGN_ACTIONS=allow
  m10_call call_action '{"route":"demo:forge"}'
  if m10_tool_err && ! m10_tool_text | grep -q "a delegation refused this call" \
     && printf '%s' "$BODY" | jq -e '.result.structuredContent | (.status == 422) and (.restact_code != "delegation-bound")' >/dev/null 2>&1; then
    ok "a verb that forges delegation-bound is a plain 422 and never gets the delegation wording"
  else
    bad "forged delegation-bound mis-rendered: $(m10_tool_text) / $BODY"
  fi
  mcp_stop
  # restact/restactd#270 (ADR-0109 D6 c): a PAUSED stamp. Alice deletes the write grant that
  # stamped demo:stamped (boundVia bob); the elevated verb pauses for everyone. Positive control:
  # it ran before the revocation. The tool error must carry the host's own paused-stamp detail
  # (its owner re-saving it ends the pause) under the neutral wording, never "ask the user".
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE" RESTACT_MCP_FOREIGN_ACTIONS=allow
  m10_call call_action '{"route":"demo:stamped"}'
  m10_tool_ok && ok "control: demo:stamped runs while its grant is live" || bad "control invoke failed before revocation: $(m10_tool_text)"
  mcp_stop
  req DELETE "$BASE/act/tokens/grants/$WRITE_GRANT" "" "$ALICE"
  [ "$RC" = 204 ] && ok "alice revokes the grant that stamped demo:stamped" || bad "revoke grant ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE" RESTACT_MCP_FOREIGN_ACTIONS=allow
  m10_call call_action '{"route":"demo:stamped"}'
  if m10_tool_err && printf '%s' "$BODY" | jq -e '.result.structuredContent.restact_code == "delegation-bound"' >/dev/null 2>&1; then
    ok "a paused stamp is a delegation-bound tool error (the intercept fired)"
  else
    bad "paused stamp did not produce a delegation-bound tool error: $(m10_tool_text) / $BODY"
  fi
  m10_tool_text | grep -qi "ask the user" && bad "a paused stamp must not say 'ask the user' (#270)" \
    || ok "...and the line does not say 'ask the user'"
  m10_tool_text | grep -qi "$BOUND_WORDING" && ok "...it uses the neutral wording: $BOUND_WORDING" \
    || bad "paused stamp lacks the neutral wording: $(m10_tool_text)"
  m10_tool_text | grep -qi "re-saving it ends the pause" && ok "...and carries the host's D6 c detail (who can fix it)" \
    || bad "the host's paused-stamp detail is missing from the line: $(m10_tool_text)"
  mcp_stop
  stop_host
  section_done run_delegation_round
}

run_m10() {
  BASE="http://127.0.0.1:$M10_PORT"
  HOSTENV="RESTACT_BIND=127.0.0.1:$M10_PORT"
  run_listing_gate_round
  run_provenance_round
  run_access_round
  run_write_scope_round
  run_delegation_round
  force_stop_host
  section_done m10
}
run_m10
BASE="http://127.0.0.1:$RESTACT_TEST_PORT"

# === M15: Bearer Per Host ===
# M15 - a multi-host listening bridge never hands a client's own Authorization to a host its call
# does not address. Two recording stub hosts sit behind one bridge: the client sends a token on
# tools/list, resources/list and a call to host a, and host b's request log must never hold it.
# Each stub's log is also asserted non-empty, so an unreached stub cannot pass vacuously.
#
# Ports: RESTACT_TEST_PORT+1 (stub a), +2 (stub b), +3 (the bridge's HTTP listener).
M15_PORT_A=$((RESTACT_TEST_PORT + 1))
M15_PORT_B=$((RESTACT_TEST_PORT + 2))
M15_LISTEN_PORT=$((RESTACT_TEST_PORT + 3))
M15_STUB_PID=""
M15_PID_A=""; M15_PID_B=""; M15_BR_PID=""
M15_WORK=""
cleanup_m15() {
  local p
  for p in "$M15_BR_PID" "$M15_PID_A" "$M15_PID_B"; do
    [ -n "$p" ] && { kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; }
  done
  [ -n "$M15_WORK" ] && rm -rf "$M15_WORK"
  M15_BR_PID=""; M15_PID_A=""; M15_PID_B=""; M15_WORK=""
}
run_m15() {
M15_FIXTURE="$REPO_ROOT/cli/tests/fixtures/discovery-real.json"
M15_WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-m15.XXXXXX")"
M15_LOG_A="$M15_WORK/a.log"; M15_LOG_B="$M15_WORK/b.log"
M15_PID_A=""; M15_PID_B=""; M15_BR_PID=""
M15_CLIENT_TOK="client-tok-m15"


# m15_start_stub <port> <log> -> serves discovery and an empty listing, records "PATH<TAB>AUTH" per request.
m15_start_stub() {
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
        elif self.path == "/act" or self.path.startswith("/act?"):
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
' "$1" "$2" "$M15_FIXTURE" &
  M15_STUB_PID=$!
  for _ in $(seq 1 50); do
    python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$1" && return 0
    sleep 0.1
  done
  return 1
}

M15_LURL="http://127.0.0.1:$M15_LISTEN_PORT/mcp"
m15_post() { # <json> [sid] -> RC, BODY, HDRS; always sends the client's token
  local hdr args out
  hdr=$(mktemp "$M15_WORK/hdr.XXXXXX")
  args=(-sS -D "$hdr" -X POST "$M15_LURL" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream'
        -H "Authorization: Bearer $M15_CLIENT_TOK" -w $'\n%{http_code}' --data-binary "$1")
  [ -n "${2:-}" ] && args+=(-H "mcp-session-id: $2")
  out=$(curl "${args[@]}"); RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
  HDRS=$(tr -d '\r' <"$hdr"); rm -f "$hdr"
}
m15_json() { case "$BODY" in "{"*) printf '%s' "$BODY";; *) printf '%s\n' "$BODY" | grep '^data: {' | tail -1 | sed 's/^data: //';; esac; }
m15_session() {
  m15_post '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}'
  M15_SID=$(printf '%s\n' "$HDRS" | grep -i '^mcp-session-id:' | tail -1 | cut -d: -f2- | sed 's/^[[:space:]]*//')
  [ -n "$M15_SID" ] || return 1
  m15_post '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$M15_SID"
}
M15_RPC_ID=10
m15_rpc() { # <method> <params-json> -> BODY is the response envelope
  M15_RPC_ID=$((M15_RPC_ID + 1))
  m15_post "$(jq -nc --argjson id "$M15_RPC_ID" --arg m "$1" --argjson p "$2" '{jsonrpc:"2.0",id:$id,method:$m,params:$p}')" "$M15_SID"
  BODY=$(m15_json)
}

say "M15 — multi-host listen: a client's Authorization reaches only the host its call addresses"

m15_start_stub "$M15_PORT_A" "$M15_LOG_A"; M15_PID_A=$M15_STUB_PID
m15_start_stub "$M15_PORT_B" "$M15_LOG_B"; M15_PID_B=$M15_STUB_PID
[ -n "$M15_PID_A" ] && [ -n "$M15_PID_B" ] && ok "stub hosts a (:$M15_PORT_A) and b (:$M15_PORT_B) listening" || { bad "stubs did not start"; return 0; }

env -u RESTACT_MCP_BEARER -u RESTACT_URL -u RESTACT_CONTEXT -u RESTACT_TOKEN \
  RESTACT_MCP_HOSTS="a=http://127.0.0.1:$M15_PORT_A,b=http://127.0.0.1:$M15_PORT_B" \
  RESTACT_MCP_BEARER_A="tok-a-m15" \
  RESTACT_MCP_LISTEN="127.0.0.1:$M15_LISTEN_PORT" RESTACT_MCP_ALLOW_SHARED_LISTENER=1 \
  "$VBIN" mcp >"$M15_WORK/br.out" 2>"$M15_WORK/br.err" </dev/null &
M15_BR_PID=$!
up=0
for _ in $(seq 1 150); do
  curl -sS -o /dev/null "$M15_LURL" >/dev/null 2>&1; [ $? -ne 7 ] && { up=1; break; }
  kill -0 "$M15_BR_PID" 2>/dev/null || break
  sleep 0.1
done
[ "$up" = 1 ] && ok "multi-host bridge listening on :$M15_LISTEN_PORT" || { bad "bridge did not start: $(head -c 300 "$M15_WORK/br.err")"; return 0; }

if m15_session; then ok "client session opened with its own bearer"; else bad "initialize failed ($RC): $BODY"; return 0; fi
: >"$M15_LOG_A"; : >"$M15_LOG_B"

m15_rpc tools/list '{}'
TOOL_A=$(printf '%s' "$BODY" | jq -r '[.result.tools[]?.name | select(startswith("a--") and contains("demo__greet"))][0] // empty')
[ -n "$TOOL_A" ] && ok "tools/list answered with host a's tools ($TOOL_A)" || bad "tools/list has no a-- demo greet tool: $(printf '%s' "$BODY" | head -c 300)"
m15_rpc resources/list '{}'
m15_rpc resources/templates/list '{}'
m15_rpc resources/read '{"uri":"restact-mcp:guide/authoring"}'

# The intercept: both stubs were reached, so an empty match below means the token was withheld.
[ -s "$M15_LOG_A" ] && ok "stub a was asked for discovery during the listings" || bad "stub a was never reached"
[ -s "$M15_LOG_B" ] && ok "stub b was asked for discovery during the listings" || bad "stub b was never reached"
if grep -q "$M15_CLIENT_TOK" "$M15_LOG_B"; then bad "listing: host b received the client's token: $(grep "$M15_CLIENT_TOK" "$M15_LOG_B" | head -2)"
else ok "listing: host b never received the client's token"; fi
if grep -q "$M15_CLIENT_TOK" "$M15_LOG_A"; then bad "listing: host a received the client's token: $(grep "$M15_CLIENT_TOK" "$M15_LOG_A" | head -2)"
else ok "listing: host a never received the client's token either (it got its own)"; fi
if grep -q "Bearer tok-a-m15" "$M15_LOG_A"; then ok "listing: host a was asked as its own configured identity"
else bad "listing: host a never saw RESTACT_MCP_BEARER_A: $(head -3 "$M15_LOG_A")"; fi

: >"$M15_LOG_A"; : >"$M15_LOG_B"
if [ -n "$TOOL_A" ]; then
  m15_rpc tools/call "$(jq -nc --arg n "$TOOL_A" '{name:$n,arguments:{}}')"
  if grep -q "greet.*Bearer $M15_CLIENT_TOK" "$M15_LOG_A"; then ok "a call to host a carries the client's token to host a"
  else bad "the call did not reach host a with the client's token: $(head -3 "$M15_LOG_A")"; fi
  if grep -q "$M15_CLIENT_TOK" "$M15_LOG_B"; then bad "a call to host a leaked the client's token to host b"
  else ok "a call to host a: host b never saw the client's token"; fi
fi

section_done m15
}

# === M16: Foreign Actions ===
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

run_m16() {
BASE="http://127.0.0.1:$RESTACT_TEST_PORT"
local STUB_PORT VAR ALICE BOB POKE ACC PING PEEK HDRS SCOPE_PORT LISTEN_PORT LURL SCOPE_LOG CLIENT_TOK RPC_ID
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
  force_stop_host
  for p in $STUB_PIDS; do kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; done
  # shellcheck disable=SC2086
  rm -f "$STUB_LOG" $STUB_LOGS
  STUB_PIDS=""; STUB_LOG=""; STUB_LOGS=""
}

m16_call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
m16_tool_ok() { result_ok; }
m16_call_text() { printf '%s' "$BODY" | jq -r '[.result.content[]?.text] | join(" ")'; }
m16_call_msg() { printf '%s' "$BODY" | jq -r '(.error.message // "") + " " + ([.result.content[]?.text] | join(" "))'; }
list_tools() { mcp_req tools/list '{}'; }
tool_named() { printf '%s' "$BODY" | jq -r --arg re "$1" '[.result.tools[].name | select(test($re))][0] // empty'; }
tool_desc() { printf '%s' "$BODY" | jq -r --arg n "$1" '[.result.tools[] | select(.name == $n) | .description][0] // empty'; }

# put_obj <path> <bearer> makes a fresh object {"v":0}; hit <path> says whether an action wrote .hit into it.
put_obj() { req PUT "$BASE/act/$1" '{"v":0}' "$2"; }
hit() { req GET "$BASE/act/$1" "" "${2:-$BOB}"; printf '%s' "$BODY" | jq -e '.hit == 1' >/dev/null 2>&1; }

# deploy <bearer> <route-query> <source> deploys JavaScript with the given query string, which states the kind.
deploy() {
  local out
  out=$(curl -gs -w '\n%{http_code}' -X POST -H 'content-type: text/javascript' -H "authorization: Bearer $1" --data-binary "$3" \
    "$BASE/act/modules?verb=$2&lang=text/javascript&wall_ms=30000")
  [ "${out##*$'\n'}" = 201 ] || bad "setup: deploy of ${2%%&*} answered ${out##*$'\n'}, want 201: ${out%$'\n'*}"
}

POKE='function invoke(i){ var a = typeof i === "string" ? JSON.parse(i) : i; obj.setAt(a.path, "hit", 1); return "wrote"; }'
ACC='function invoke(i){ obj.setAt("bob/acc", "hit", 1); return "accessed"; }'
PING='function invoke(i){ return "pong"; }'
PEEK='function invoke(i){ return "peeked"; }'

seed() {
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "host failed to start"; return 0; }
  # Strict object binding: a verb's object exists before the verb is deployed on it.
  # alice is readable by everybody, so a refused delete of it is the host's 403 and not a 404.
  req PUT "$BASE/act/alice" '{"v":0,"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$ALICE"
  is_2xx || bad "seed alice ($RC): $BODY"
  put_obj bob "$BOB"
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

# mode_wording <mode> -> the refusal the mode must give on this host: refuse and read-only without the
# scope are refused by the bridge (nothing sent); read-only with the scope is sent scoped and the host
# answers 403 "outside this request's write scope".
mode_wording() {
  case "$1" in
    refuse) printf '%s=refuse does not run it' "$VAR" ;;
    *) if [ "$HAS_SCOPE" = 1 ]; then printf "outside this request.s write scope"
       else printf '%s=read-only runs it with no write access' "$VAR"; fi ;;
  esac
}

# accessor_wording <mode> -> the refusal a put_object through another principal's accessor must give:
# refuse is refused by the bridge; read-only without the scope is refused by the bridge too, saying why;
# read-only with the scope is sent scoped and the host answers 403 "outside this request's write scope".
accessor_wording() {
  case "$1" in
    refuse) printf "another principal's .update. accessor, and %s=refuse does not run it" "$VAR" ;;
    *) if [ "$HAS_SCOPE" = 1 ]; then printf "outside this request.s write scope"
       else printf '%s=read-only does not run it here, because host .* does not advertise' "$VAR"; fi ;;
  esac
}

# gated <what> succeeds when the host honours the scope and emits the marker; else it says what skips.
gated() {
  [ "$HAS_SCOPE" = 1 ] && [ "$HAS_OWNED" = 1 ] && return 0
  skip "$1 (discovery lacks invocation-write-scope and/or verb-owned-by-caller)"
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
  m16_call "${PEEK_TOOL:-alice__peek}" '{}'
  m16_tool_ok && ok "[$mode] the function runs" || bad "[$mode] the function was refused or errored: $(m16_call_msg)"
  m16_call call_action '{"route":"alice:ping"}'
  m16_tool_ok && ok "[$mode] the inert action runs" || bad "[$mode] the inert action was refused or errored: $(m16_call_msg)"
  # By its tool name and through call_action: the gate holds at call time whatever the list showed.
  m16_call "${POKE_TOOL:-alice__poke}" "{\"path\":\"bob/t_$mode\"}"
  if [ "$mode" = allow ]; then
    m16_tool_ok && ok "[allow] alice:poke ran" || bad "[allow] alice:poke refused or errored: $(m16_call_msg)"
    hit "bob/t_$mode" && ok "[allow] bob's object was written" || bad "[allow] bob's object unchanged"
  else
    refused_as tool "$(mode_wording "$mode")" && ok "[$mode] alice:poke by name is refused or fails under the scope" || bad "[$mode] alice:poke ran: $(m16_call_text)"
    hit "bob/t_$mode" && bad "[$mode] another principal's action wrote bob's object" || ok "[$mode] bob's object is unchanged"
    m16_call call_action "{\"route\":\"alice:poke\",\"input\":{\"path\":\"bob/t_$mode\"}}"
    refused_as tool "$(mode_wording "$mode")" && ok "[$mode] call_action is refused or fails under the scope" || bad "[$mode] call_action ran: $(m16_call_text)"
    REFUSAL=$(m16_call_msg)
    hit "bob/t_$mode" && bad "[$mode] call_action wrote bob's object" || ok "[$mode] still unchanged after call_action"
    if [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
      printf '%s' "$REFUSAL" | grep -q "$(mode_wording "$mode")" && printf '%s' "$REFUSAL" | grep -q "Nothing was sent" \
        && ok "[$mode] the bridge refused locally, naming $VAR, and sent nothing" || bad "[$mode] not the bridge's local refusal: $REFUSAL"
    fi
  fi
  mcp_stop
done

say "M16 - bob's own action: with no ownership marker it is foreign (fail closed); with the marker it runs in every mode"
for mode in refuse read-only allow; do
  put_obj "bob/own_$mode" "$BOB"
  start_bob "$mode"
  m16_call call_action "{\"route\":\"bob:own\",\"input\":{\"path\":\"bob/own_$mode\"}}"
  if [ "$HAS_OWNED" = 1 ] || [ "$mode" = allow ]; then
    m16_tool_ok && ok "[$mode] bob's own action ran" || bad "[$mode] bob's own action refused or errored: $(m16_call_msg)"
    hit "bob/own_$mode" && ok "[$mode] it wrote" || bad "[$mode] it did not write"
  elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
    refused_as tool "$(mode_wording "$mode")" && ok "[$mode] marker absent: bob's own action is refused (fail closed)" || bad "[$mode] marker absent but the action ran: $(m16_call_text)"
  fi
  # The same action deployed through the bridge's own forge tool, as a user would.
  start_bob "$mode"
  put_obj "bob/forge_$mode" "$BOB"
  FV="forged$(printf '%s' "$mode" | tr -d '-' | sed 's/^./\U&/')"
  m16_call deploy_verb "$(jq -nc --arg s "$POKE" --arg v "$FV" '{object:"bob",verb:$v,kind:"action",compose:"deny",source:$s}')"
  m16_tool_ok && ok "[$mode] bob deployed an action through deploy_verb" || bad "[$mode] deploy_verb of bob's own action failed: $(m16_call_msg)"
  m16_call call_action "$(jq -nc --arg r "bob:$FV" --arg p "bob/forge_$mode" '{route:$r,input:{path:$p}}')"
  if [ "$HAS_OWNED" = 1 ] || [ "$mode" = allow ]; then
    hit "bob/forge_$mode" && ok "[$mode] the bridge-deployed action wrote" || bad "[$mode] the bridge-deployed action did not write: $(m16_call_msg)"
  elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
    refused_as tool "$(mode_wording "$mode")" && ok "[$mode] marker absent: the bridge-deployed action is refused (fail closed)" || bad "[$mode] marker absent but it ran: $(m16_call_text)"
  fi
  mcp_stop
done

say "M16 - a call with no bearer is never gated"
mcp_start RESTACT_MCP_HOST_URL="$BASE" "$VAR=refuse"
list_tools
[ -n "$(tool_named 'alice.*poke')" ] && ok "[no bearer] alice:poke stays listed under refuse" || bad "[no bearer] alice:poke hidden from an anonymous caller"
m16_call call_action '{"route":"alice:ping"}'
m16_tool_ok && ! m16_call_msg | grep -q "$VAR" && ok "[no bearer] the gate did not act and the action ran" || bad "[no bearer] the anonymous call was refused or errored: $(m16_call_msg)"
mcp_stop

say "M16 - an accessor reached by put_object is gated like a verb call (a write outside its target)"
for mode in refuse read-only allow; do
  put_obj bob/acc "$BOB"
  start_bob "$mode"
  m16_call put_object '{"path":"alice","value":{"x":1}}'
  if [ "$mode" = allow ]; then
    hit bob/acc && ok "[$mode] control: alice's accessor ran and wrote (the refusals below are not vacuous)" \
      || skip "[$mode] bob may not PUT alice, so the accessor never ran: $(m16_call_msg)"
  elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ] || [ "$HAS_OWNED" != 1 ]; then
    refused_as tool "$(accessor_wording "$mode")" && ok "[$mode] put_object on alice's accessor is refused" || bad "[$mode] put_object ran through a foreign accessor: $(m16_call_text)"
    REFUSAL=$(m16_call_msg)
    hit bob/acc && bad "[$mode] the accessor wrote bob's object" || ok "[$mode] bob's object is unchanged"
    if [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
      printf '%s' "$REFUSAL" | grep -q "Nothing was sent. Set $VAR=allow to write as before" \
        && ok "[$mode] the bridge refused locally, sent nothing, and names $VAR=allow" || bad "[$mode] not the bridge's local refusal: $REFUSAL"
    else
      printf '%s' "$REFUSAL" | grep -qi "write scope" \
        && ok "[$mode] the call went out scoped and the host refused it by the write scope" || bad "[$mode] not the host's write-scope refusal: $REFUSAL"
    fi
  fi
  mcp_stop
done
start_bob refuse
put_obj bob/acc "$BOB"
m16_call delete_object '{"path":"alice"}'
refused_as tool "may not delete object" && ok "[refuse] bob's delete_object of alice's object is refused by the host" || bad "[refuse] bob's delete_object of alice's object was not refused by the host: $(m16_call_text)"
mcp_stop

say "M16 - an inherited ancestor verb reached by the OPTIONS probe counts as foreign"
put_obj alice/sub "$ALICE"
HDRS=$(curl -gs -D - -o /dev/null -X OPTIONS -H "authorization: Bearer $BOB" "$BASE/act/alice/sub:poke" | tr -d '\r')
if printf '%s' "$HDRS" | grep -qi '^allow:.*POST'; then
  for mode in refuse read-only allow; do
    put_obj "bob/inh_$mode" "$BOB"
    start_bob "$mode"
    m16_call call_action "$(jq -nc --arg p "bob/inh_$mode" '{route:"alice/sub:poke",input:{path:$p}}')"
    if [ "$mode" = allow ]; then
      hit "bob/inh_$mode" && ok "[$mode] control: the inherited verb ran and wrote" || bad "[$mode] the inherited verb did not run: $(m16_call_msg)"
    elif [ "$mode" = refuse ] || [ "$HAS_SCOPE" != 1 ]; then
      refused_as tool "$(mode_wording "$mode")" && ok "[$mode] the inherited foreign action is refused" || bad "[$mode] the inherited foreign action ran: $(m16_call_text)"
      hit "bob/inh_$mode" && bad "[$mode] the inherited verb wrote bob's object" || ok "[$mode] bob's object is unchanged"
    fi
    mcp_stop
  done
else
  skip "the host does not answer Allow: POST for an inherited ancestor verb: $HDRS"
fi

say "M16 - a read-only delegated grant is delegation-bound in every mode (the gate never replaces the host's wording)"
if [ "$HAS_DELEG" = 1 ]; then
  GT=$(jq -rn --arg v "urn:ietf:params:oauth:grant-type:token-exchange" '$v|@uri')
  TTG=$(jq -rn --arg v "urn:restact:params:oauth:token-type:grant" '$v|@uri')
  TTA=$(jq -rn --arg v "urn:ietf:params:oauth:token-type:access_token" '$v|@uri')
  req POST "$BASE/act/tokens/grants" '{"actor":"bob"}' "$ALICE"
  GID=$(printf '%s' "$BODY" | jq -r '.id // empty')
  DTOK=$(curl -gs -X POST "$BASE/act/tokens/exchange" -H 'content-type: application/x-www-form-urlencoded' \
    --data "grant_type=$GT&subject_token=$GID&subject_token_type=$TTG&actor_token=$BOB&actor_token_type=$TTA" | jq -r '.access_token // empty')
  if [ -n "$DTOK" ]; then
    for mode in refuse read-only allow; do
      put_obj "alice/dg_$mode" "$ALICE"
      mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$DTOK" "$VAR=$mode"
      m16_call call_action "$(jq -nc --arg p "alice/dg_$mode" '{route:"alice:poke",input:{path:$p}}')"
      refused_as tool "$(if [ "$mode" = refuse ] || { [ "$mode" = read-only ] && [ "$HAS_SCOPE" != 1 ]; }; then mode_wording "$mode"; else printf 'delegation-bound'; fi)" && ok "[$mode] a read-only delegated token's action is refused" || bad "[$mode] a delegated read-only token ran an action: $(m16_call_text)"
      # The bridge parses no token, so where it refuses locally (refuse, or read-only on a host without
      # the scope) the call never reaches the host; the host's wording is seen wherever the call is sent.
      if [ "$mode" = refuse ] || { [ "$mode" = read-only ] && [ "$HAS_SCOPE" != 1 ]; }; then
        m16_call_msg | grep -q "Nothing was sent" && refused_as tool "$(mode_wording "$mode")" && ok "[$mode] refused locally, naming $VAR, nothing sent" || bad "[$mode] not the bridge's refusal: $(m16_call_msg)"
      else
        printf '%s' "$BODY" | jq -e '.result.structuredContent.restact_code == "delegation-bound"' >/dev/null 2>&1 \
          && ok "[$mode] the host's delegation-bound refusal is what the caller sees" || bad "[$mode] not delegation-bound: $(m16_call_msg)"
      fi
      hit "alice/dg_$mode" "$ALICE" && bad "[$mode] the delegated token wrote" || ok "[$mode] nothing was written"
      mcp_stop
    done
  else
    bad "the delegation exchange gave no token"
  fi
else
  skip "the host does not advertise delegated-tokens"
fi

# m16_start_stub <port> <log> <features-csv> serves a discovery listing stub:go (a stateful action) whose
# marker is true only for the token client-tok-m16, and logs "METHOD PATH scope=<header or ->".
m16_start_stub() {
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
m16_start_stub "$STUB_PORT" "$STUB_LOG" data-plane,verb-owned-by-caller
mcp_start RESTACT_MCP_HOSTS="a=$BASE,b=http://127.0.0.1:$STUB_PORT" RESTACT_MCP_BEARER_A="$BOB" RESTACT_MCP_BEARER_B="$BOB" "$VAR=read-only"
m16_call call_action '{"host":"b","route":"stub:go"}'
refused_as tool "$VAR=read-only.*invocation-write-scope" && ok "[two hosts] the stub's action is refused under read-only" || bad "[two hosts] the stub's action ran: $(m16_call_text)"
grep -q "/.well-known/restact" "$STUB_LOG" && ok "[two hosts] the stub was asked for discovery (the intercept fired)" || bad "[two hosts] the stub saw no discovery request"
grep -qE "^POST " "$STUB_LOG" && bad "[two hosts] the stub received a POST: $(cat "$STUB_LOG")" || ok "[two hosts] the stub received no POST"
mcp_stop

say "M16 - under RESTACT_MCP_LISTEN the gate decides on the caller's own Authorization, not the fan-out token"
SCOPE_PORT=$((RESTACT_TEST_PORT + 2))
LISTEN_PORT=$((RESTACT_TEST_PORT + 3))
LURL="http://127.0.0.1:$LISTEN_PORT/mcp"
SCOPE_LOG=$(mktemp "${TMPDIR:-/tmp}/restact-m16.XXXXXX"); STUB_LOGS="$STUB_LOGS $SCOPE_LOG"
m16_start_stub "$SCOPE_PORT" "$SCOPE_LOG" data-plane,verb-owned-by-caller,invocation-write-scope
CLIENT_TOK=""
m16_h_post() { # <json> [sid] -> RC, BODY, HDRS, with the current CLIENT_TOK as the caller's bearer
  local hdr args out
  hdr=$(mktemp "${TMPDIR:-/tmp}/restact-m16.XXXXXX")
  args=(-sS -D "$hdr" -X POST "$LURL" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream'
        -H "Authorization: Bearer $CLIENT_TOK" -w $'\n%{http_code}' --data-binary "$1")
  [ -n "${2:-}" ] && args+=(-H "mcp-session-id: $2")
  out=$(curl "${args[@]}"); RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
  HDRS=$(tr -d '\r' <"$hdr"); rm -f "$hdr"
}
m16_h_json() { case "$BODY" in "{"*) printf '%s' "$BODY";; *) printf '%s\n' "$BODY" | grep '^data: {' | tail -1 | sed 's/^data: //';; esac; }
m16_h_session() { # opens a session as CLIENT_TOK
  m16_h_post '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}'
  HSID=$(printf '%s\n' "$HDRS" | grep -i '^mcp-session-id:' | tail -1 | cut -d: -f2- | sed 's/^[[:space:]]*//')
  [ -n "$HSID" ] || return 1
  m16_h_post '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$HSID"
}
RPC_ID=10
m16_h_rpc() { RPC_ID=$((RPC_ID + 1)); m16_h_post "$(jq -nc --argjson id "$RPC_ID" --arg m "$1" --argjson p "$2" '{jsonrpc:"2.0",id:$id,method:$m,params:$p}')" "$HSID"; BODY=$(m16_h_json); }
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
    m16_h_session || { bad "[listen] session for $tok failed ($RC)"; continue; }
    : >"$SCOPE_LOG"
    m16_h_rpc tools/call '{"name":"call_action","arguments":{"host":"a","route":"stub:go"}}'
    grep -q "^POST /act/stub:go" "$SCOPE_LOG" && ok "[listen] the call as $tok reached the stub (the intercept fired)" || bad "[listen] no POST for $tok: $(cat "$SCOPE_LOG")"
    if [ "$tok" = client-tok-m16 ]; then
      grep -q "^POST /act/stub:go scope=-$" "$SCOPE_LOG" && ok "[listen] the caller's own action (marker true for its token) is unscoped" \
        || bad "[listen] the caller's own action was scoped or not sent: $(cat "$SCOPE_LOG")"
    else
      grep -q "^POST /act/stub:go scope=none$" "$SCOPE_LOG" && ok "[listen] another caller's action is scoped none, decided on that caller's own discovery" \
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
  m16_call call_action '{"route":"alice:poke","input":{"path":"bob/scoped"}}'
  refused_as tool "outside this request.s write scope" && ok "[scope] the scoped call is refused by the host" || bad "[scope] the scoped call succeeded: $(m16_call_text)"
  hit bob/scoped && bad "[scope] bob's object was written under Restact-Write-Scope: none" || ok "[scope] bob's object is unchanged"
  # A stale list: alice makes the inert action stateful after bob listed it.
  list_tools
  OLD=$(tool_named 'alice.*ping')
  deploy "$ALICE" "alice:ping&kind=action&exec=public&object=allow" "$POKE"
  put_obj bob/stale "$BOB"
  m16_call "${OLD:-alice__ping}" '{"path":"bob/stale"}'
  hit bob/stale && bad "[stale] the old name wrote through a stale list" || ok "[stale] the old name is scoped at call time"
  # A shadow: bob's template route, alice's exact entry on her own object. Strict binding needs the
  # template's object first; compose=deny keeps bob's template provably his (a composer is not).
  put_obj docs "$BOB"; put_obj docs/a1 "$ALICE"; put_obj docs/b1 "$BOB"; put_obj bob/sh_a "$BOB"; put_obj bob/sh_b "$BOB"
  deploy "$BOB" "docs/%7Bid%7D:render&kind=action&exec=public&object=allow&compose=deny" "$POKE"
  deploy "$ALICE" "docs/a1:render&kind=action&exec=public&object=allow" "$POKE"
  m16_call call_action '{"route":"docs/a1:render","input":{"path":"bob/sh_a"}}'
  hit bob/sh_a && bad "[shadow] alice's shadow wrote bob's object" || ok "[shadow] the shadowed object's call is scoped"
  m16_call call_action '{"route":"docs/b1:render","input":{"path":"bob/sh_b"}}'
  hit bob/sh_b && ok "[shadow] the unshadowed object runs bob's own code and writes" || bad "[shadow] bob's own template did not write: $(m16_call_msg)"
  mcp_stop
  # An accessor reached by put_object is scoped: it cannot write outside its target. An earlier
  # case left .hit on bob/acc and a PUT merges, so the object is deleted before it is made afresh.
  req DELETE "$BASE/act/bob/acc" "" "$BOB"; put_obj bob/acc "$BOB"
  start_bob read-only
  m16_call put_object '{"path":"alice","value":{"x":1}}'
  hit bob/acc && bad "[scope] an accessor wrote bob's object under Restact-Write-Scope: none" || ok "[scope] the accessor's write outside its target is blocked"
  mcp_stop
  # A foreign runs_as=owner action is refused by the bridge itself.
  deploy "$ALICE" "alice:ro&kind=action&exec=public&object=allow&runs_as=owner" "$POKE"
  put_obj bob/ro "$BOB"
  start_bob read-only
  m16_call call_action '{"route":"alice:ro","input":{"path":"bob/ro"}}'
  refused_as tool "runs as its owner" && ok "[runs_as=owner] refused" || bad "[runs_as=owner] ran or was refused for another reason: $(m16_call_msg)"
  hit bob/ro && bad "[runs_as=owner] wrote bob's object" || ok "[runs_as=owner] bob's object unchanged"
  mcp_stop
fi
section_done m16
}

# === M17: Delegated Grants ===
# M17 - `restact mcp` on a grant context. The bridge gets its bearer from the grant
# session: it exchanges for its own 15-minute token on demand, saves each rotated secret before
# using the token, and keeps working while a parallel `restact` command rotates the same secret.
# Against a real HS256 host with delegation on: grant create, then the bridge on that context lists
# verbs and runs a function; an action under the read-only grant is delegation-bound; a parallel
# CLI exchange rotates the secret while the bridge runs; after grant rm the next tool call says
# the grant is gone and names the command to run again.
#
# Ports: RESTACT_TEST_PORT (the host).



run_m17() {
BASE="http://127.0.0.1:$RESTACT_TEST_PORT"
local ALICE CLEAN BASE_ENV STDIN_DATA
M17_WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-m17.XXXXXX")"
CFGDIR="$M17_WORK/cfg"; CFG="$CFGDIR/config.toml"; HOMED="$M17_WORK/home"
mkdir -p "$HOMED"
cleanup_m17() { mcp_stop; force_stop_host; [ -n "$M17_WORK" ] && rm -rf "$M17_WORK"; M17_WORK=""; }

ALICE=$(mint_sub alice)
CLEAN=(-u RESTACT_MCP_HOST_URL -u RESTACT_MCP_HOSTS -u RESTACT_MCP_BEARER -u RESTACT_URL -u RESTACT_CONTEXT -u RESTACT_TOKEN)
# allow: the suite checks the host's own delegation-bound answer, not the bridge's foreign-action scoping.
BASE_ENV=(HOME="$HOMED" RESTACT_CONFIG="$CFG" RESTACT_MCP_FOREIGN_ACTIONS=allow)

# m17_cli <args...>: the real restact CLI against the private config (stdin: $STDIN_DATA).
m17_cli() {
  printf '%s' "${STDIN_DATA-}" | env -i PATH="$PATH" HOME="$HOMED" RESTACT_CONFIG="$CFG" "$CLI_BIN" "$@" >"$M17_WORK/m17_cli.out" 2>"$M17_WORK/m17_cli.err"
}
m17_call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
m17_call_msg() { printf '%s' "$BODY" | jq -r '(.error.message // "") + " " + ([.result.content[]?.text] | join(" "))'; }
m17_whoami_subject() {
  m17_call call_function '{"route":"ctx:whoami"}'
  printf '%s' "$BODY" | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null
}
deploy_pub() { # <route> <kind> <source>
  curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' -H "authorization: Bearer $ALICE" \
    --data-binary "$3" "$BASE/act/modules?verb=$1&kind=$2&lang=text/javascript&wall_ms=30000&exec=public"
}

say "M17 - restact mcp on a grant context"
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit || { bad "host failed to start"; return 0; }
rc=$(deploy_pub ctx:whoami function 'function invoke() { return { subject: caller.isAnonymous() ? "anonymous" : caller.subject() }; }')
if [ "$rc" = 201 ]; then ok "seed ctx:whoami (201)"; else bad "seed ctx:whoami ($rc)"; fi
rc=$(deploy_pub ctx:poke action 'function invoke() { return "done"; }')
if [ "$rc" = 201 ]; then ok "seed ctx:poke (201)"; else bad "seed ctx:poke ($rc)"; fi

if STDIN_DATA="$ALICE"$'\n' m17_cli context add alice --url "$BASE" --token-stdin --use; then ok "context alice added"; else bad "context add alice: $(cat "$M17_WORK/m17_cli.err")"; fi
chmod 600 "$CFG" "$CFGDIR"/credentials.toml 2>/dev/null
STDIN_DATA=""
if m17_cli grant create agent; then ok "grant create agent"; else bad "grant create agent: $(cat "$M17_WORK/m17_cli.err")"; fi
chmod 600 "$CFG" 2>/dev/null

# -- 1. the bridge lists verbs and runs a function as the grantor ------------------------------------
MCP_ARGS=(--context agent)
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
if [ -z "$MCP_ERR" ]; then ok "the bridge starts on the grant context"
else bad "initialize ($MCP_ERR); stderr: $(head -c 300 "$MCP_STDERR_LOG" 2>/dev/null)"; fi
mcp_req tools/list '{}'
if printf '%s' "$BODY" | jq -e '[.result.tools[].name] | any(test("whoami"))' >/dev/null 2>&1; then
  ok "tools/list shows the whoami verb"
else bad "tools/list: $(printf '%s' "$BODY" | head -c 300)"; fi
got=$(m17_whoami_subject)
if [ "$got" = alice ]; then ok "a function runs for the grantor (ctx:whoami answers alice)"; else bad "ctx:whoami answered '$got'"; fi

# -- 2. an action under the read-only grant is delegation-bound ---------------------------------------
m17_call call_action '{"route":"ctx:poke"}'
if refused_as tool "a delegation refused this call"; then
  ok "an action under the read-only grant is refused as delegation-bound"
else bad "action under a read-only grant: $BODY"; fi

# -- 3. a parallel CLI exchange rotates the secret while the bridge runs -----------------------------------
if m17_cli --context agent get ctx:whoami; then ok "a parallel restact --context agent get rotates the secret"; else bad "parallel get: $(cat "$M17_WORK/m17_cli.err")"; fi
got=$(m17_whoami_subject)
if [ "$got" = alice ]; then ok "the running bridge keeps working"; else bad "after the rotation ctx:whoami answered '$got'"; fi
# A new bridge starts from the rotated secret on disk.
mcp_stop
# shellcheck disable=SC2034  # read by lib.sh
MCP_ARGS=(--context agent)
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
got=$(m17_whoami_subject)
if [ "$got" = alice ]; then ok "a new bridge uses the secret the CLI left"; else bad "new bridge: ctx:whoami answered '$got'"; fi
if grep -q "grant-secret\|access-token" "$MCP_STDERR_LOG" 2>/dev/null; then bad "the bridge's stderr names a secret"; else ok "the bridge's stderr names no secret"; fi

# -- 4. after grant rm the next call says the grant is gone ---------------------------------------------------
if m17_cli --context alice grant rm agent --yes; then ok "grant rm agent"; else bad "grant rm: $(cat "$M17_WORK/m17_cli.err")"; fi
m17_call call_function '{"route":"ctx:whoami"}'
if refused_as tool "restact grant create agent"; then
  ok "after grant rm the next tool call is an error naming restact grant create agent"
else bad "call after grant rm: $BODY"; fi
mcp_req ping '{}'
if [ -z "$MCP_ERR" ]; then ok "the bridge is still up"; else bad "the bridge went away: $MCP_ERR"; fi
mcp_stop
force_stop_host
section_done m17
}

# === M11: CLI Context ===
# M11 — `restact mcp` takes its host and bearer from the selected CLI context (restact#486, design
# cli.md 2.4 and 3.2). Target precedence: `--url`, `--context`, RESTACT_URL, RESTACT_CONTEXT, the
# config's current-context. RESTACT_MCP_HOST_URL / RESTACT_MCP_HOSTS / RESTACT_MCP_BEARER* win,
# unchanged, when set. A context's stored token goes only to that context's own origin (T6): a
# --url (or RESTACT_MCP_HOST_URL) target is ad hoc and never gets it.
#
# The proof of "which token was sent" is an authenticated tool call: ctx:whoami returns the
# caller's subject, so alice's token answers "alice", bob's "bob", and no token "anonymous". The
# "not sent" rows also run against a sink that records every request header, and assert the
# sink was hit at all (an unreached sink would pass vacuously).
#
# Review round 1 (restact#486) rows: RESTACT_TOKEN follows the same trusted-config rule as a stored
# token; with RESTACT_MCP_LISTEN set the context supplies the URL only, never a token (only an
# explicit RESTACT_MCP_BEARER is lent to header-less HTTP clients); --json never puts a startup
# error on the MCP wire (stdout).
#
# Ports: RESTACT_TEST_PORT (restactd), +1 (the recording sink), +2 (nothing listens), +3 (the
# bridge's own HTTP listener, RESTACT_MCP_LISTEN rows), and 127.0.0.1:8080 (the built-in fallback's
# recording sink, section 9b, bound after m11's host has stopped; held by another process it SKIPs,
# or fails when CI is set).

run_m11() {
BASE="http://127.0.0.1:$RESTACT_TEST_PORT"
local SINK_PORT DEAD_PORT SINK_URL DEAD_URL LISTEN_PORT ALICE BOB ROOT_JWT CLEAN BASE_ENV STDIN_DATA ALT_URL LURL N1_RC SINK_HITS OFF_BOX

SINK_PORT=$((RESTACT_TEST_PORT + 1))
DEAD_PORT=$((RESTACT_TEST_PORT + 2))
SINK_URL="http://127.0.0.1:$SINK_PORT"
DEAD_URL="http://127.0.0.1:$DEAD_PORT"
LISTEN_PORT=$((RESTACT_TEST_PORT + 3))

WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-m11.XXXXXX")"
CFGDIR="$WORK/cfg"; CFG="$CFGDIR/config.toml"; CRED="$CFGDIR/credentials.toml"; HOMED="$WORK/home"
SINK_LOG="$WORK/sink.log"; SINK_PID=""; BR_PID=""
mkdir -p "$HOMED"

cleanup_m11() {
  [ -n "$BR_PID" ] && { kill "$BR_PID" 2>/dev/null; wait "$BR_PID" 2>/dev/null; }
  [ -n "$SINK_PID" ] && { kill "$SINK_PID" 2>/dev/null; wait "$SINK_PID" 2>/dev/null; }
  BR_PID=""; SINK_PID=""
  [ -n "$WORK" ] && rm -rf "$WORK"
  WORK=""
}

ALICE=$(mint_sub alice)
BOB=$(mint_sub bob)
ROOT_JWT=$(mint_sub root)

# Variables a developer shell may carry; every bridge launch below drops them first.
CLEAN=(-u RESTACT_MCP_HOST_URL -u RESTACT_MCP_HOSTS -u RESTACT_MCP_BEARER -u RESTACT_URL -u RESTACT_CONTEXT -u RESTACT_TOKEN)
BASE_ENV=(HOME="$HOMED" RESTACT_CONFIG="$CFG")

# cli <args...> : the real restact CLI against the private config (stdin: $STDIN_DATA).
cli() {
  printf '%s' "${STDIN_DATA-}" | env -i PATH="$PATH" HOME="$HOMED" RESTACT_CONFIG="$CFG" "$CLI_BIN" "$@" >"$WORK/cli.out" 2>"$WORK/cli.err"
}

# Starts a sink that records the raw request head of every request and answers 404.
start_sink() {
  local port="${1:-$SINK_PORT}"
  : >"$SINK_LOG"
  python3 -I -c '
import http.server, sys
log = sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    def _rec(self):
        with open(log, "a") as f:
            f.write(self.command + " " + self.path + "\n")
            for k, v in self.headers.items():
                f.write("  " + k + ": " + v + "\n")
        body = b"{}"
        self.send_response(404)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_GET = do_POST = do_PUT = do_DELETE = _rec
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
' "$port" "$SINK_LOG" &
  SINK_PID=$!
  for _ in $(seq 1 50); do
    python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$port" && return 0
    sleep 0.1
  done
  return 1
}

# whoami_subject -> the caller subject the host saw for ctx:whoami through the live bridge session.
whoami_subject() {
  [ -n "${MCP_PID:-}" ] || { echo NONE; return; }
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"ctx:whoami"}}'
  printf '%s' "$BODY" | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null
}

say "M11 — restact mcp: host and bearer from the selected context"

# Which token was sent is proved by the name the verb reads, so verbs see real identities (ADR-0173 D1).
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit || { bad "host failed to start"; return 0; }
# exec=public: the verb must run for any caller (anonymous included) so the subject it reports is the
# only thing that differs between the rows.
out=$(curl -gs -w $'\n%{http_code}' -X POST -H 'content-type: text/javascript' -H "authorization: Bearer $ROOT_JWT" \
  --data-binary 'function invoke() { return { subject: caller.isAnonymous() ? "anonymous" : caller.subject() }; }' \
  "$BASE/act/modules?verb=ctx:whoami&kind=function&lang=text/javascript&wall_ms=30000&exec=public")
RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
if [ "$RC" = 201 ]; then ok "seed ctx:whoami (201)"; else bad "seed ctx:whoami ($RC): $BODY"; fi

# The host answers alice's token with "alice", bob's with "bob", no token with "anonymous".
req GET "$BASE/act/ctx:whoami" "" "$ALICE"; [ "$(printf '%s' "$BODY" | jq -r .subject 2>/dev/null)" = alice ] && ok "host: alice's token is subject alice" || bad "host whoami (alice): $RC $BODY"
req GET "$BASE/act/ctx:whoami" "" "";        [ "$(printf '%s' "$BODY" | jq -r .subject 2>/dev/null)" = anonymous ] && ok "host: no token is subject anonymous" || bad "host whoami (anon): $RC $BODY"

# Contexts: alice -> the host with alice's token; dead -> nothing listens, with bob's token.
STDIN_DATA="$ALICE"$'\n' cli context add alice --url "$BASE" --token-stdin --use
[ $? -eq 0 ] && ok "context alice added (token via stdin) and selected" || bad "context add alice: $(cat "$WORK/cli.err")"
STDIN_DATA="$BOB"$'\n' cli context add dead --url "$DEAD_URL" --token-stdin
[ $? -eq 0 ] && ok "context dead added" || bad "context add dead: $(cat "$WORK/cli.err")"
STDIN_DATA=""
chmod 600 "$CFG" "$CRED" 2>/dev/null

# -- 1. nothing set: the current context supplies URL and token ----------------------------------
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
if [ -z "$MCP_ERR" ] && [ "$(printf '%s' "$BODY" | jq -r '.result.serverInfo.name // ""')" = "restact-mcp" ]; then
  ok "context: initialize succeeds with no RESTACT_MCP_* target variable set (serverInfo.name stays restact-mcp)"
else
  bad "context: initialize ($MCP_ERR / $BODY); stderr: $(head -c 300 "$MCP_STDERR_LOG" 2>/dev/null)"
fi
got=$(whoami_subject)
if [ "$got" = alice ]; then ok "context: the current context's URL and token are used (ctx:whoami answers alice)"
else bad "context: ctx:whoami answered '$got', wanted alice ($BODY)"; fi
mcp_stop

# -- 2. --context selects another context ---------------------------------------------------------
cli context use dead
mcp_stop; MCP_ARGS=(--context alice)
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
got=$(whoami_subject)
if [ "$got" = alice ]; then ok "--context alice beats current-context dead (ctx:whoami answers alice)"
else bad "--context alice: ctx:whoami answered '$got', wanted alice ($BODY)"; fi
mcp_stop
cli context use alice

# -- 3. RESTACT_URL / RESTACT_CONTEXT follow the CLI's precedence -----------------------------------
cli context use dead
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_CONTEXT=alice
got=$(whoami_subject)
if [ "$got" = alice ]; then ok "RESTACT_CONTEXT=alice beats current-context dead (ctx:whoami answers alice)"
else bad "RESTACT_CONTEXT=alice: ctx:whoami answered '$got', wanted alice ($BODY)"; fi
mcp_stop
cli context use alice

# -- 4. --url overrides the context, and the context's token does not follow it --------------------
# The ad hoc target is the real host under a DIFFERENT url than alice's context names (localhost, not
# 127.0.0.1), so a pass proves the --url was the one chosen (the context url would be 127.0.0.1) and
# that its stored token stayed home: the caller is anonymous.
ALT_URL="http://localhost:$RESTACT_TEST_PORT"
MCP_ARGS=(--url "$ALT_URL")
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
got=$(whoami_subject)
if [ "$got" = anonymous ]; then ok "--url $ALT_URL: the URL wins and no context token is sent (ctx:whoami answers anonymous)"
else bad "--url: ctx:whoami answered '$got', wanted anonymous ($BODY)"; fi
mcp_stop

# RESTACT_URL is the same ad hoc target one rung down: with current-context dead, only RESTACT_URL
# can have reached the host; and it gets no stored token either.
cli context use dead
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_URL="$BASE"
got=$(whoami_subject)
if [ "$got" = anonymous ]; then ok "RESTACT_URL beats current-context dead and carries no stored token (ctx:whoami answers anonymous)"
else bad "RESTACT_URL: ctx:whoami answered '$got', wanted anonymous ($BODY)"; fi
mcp_stop
cli context use alice

# -- 5. a context token never reaches a different origin (recording sink) --------------------------
start_sink && ok "sink listening on :$SINK_PORT" || bad "sink did not start"
MCP_ARGS=(--url "$SINK_URL")
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop
sleep 0.3
hits=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
if [ "${hits:-0}" -ge 1 ]; then ok "sink: --url made the bridge talk to the sink ($hits request(s)); the intercept fired"
else bad "sink: --url $SINK_URL was never contacted (log: $(head -c 200 "$SINK_LOG"))"; fi
if grep -qiE 'authorization|'"$ALICE"'|'"$BOB" "$SINK_LOG" 2>/dev/null; then
  bad "sink: a context token or Authorization header reached a --url origin: $(grep -iE 'authorization' "$SINK_LOG" | head -2)"
else ok "sink: no Authorization header and no context token reached the --url origin"; fi

# Same for the explicit RESTACT_MCP_HOST_URL: the env URL is ad hoc, so the context token stays home.
: >"$SINK_LOG"
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$SINK_URL"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop
sleep 0.3
hits=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
[ "${hits:-0}" -ge 1 ] && ok "sink: RESTACT_MCP_HOST_URL reached the sink ($hits request(s))" || bad "sink: RESTACT_MCP_HOST_URL $SINK_URL never contacted"
if grep -qiE 'authorization|'"$ALICE"'|'"$BOB" "$SINK_LOG" 2>/dev/null; then
  bad "sink: a context token reached RESTACT_MCP_HOST_URL's origin"
else ok "sink: no context token reached RESTACT_MCP_HOST_URL's origin"; fi

# -- 6. explicit RESTACT_MCP_HOST_URL / RESTACT_MCP_BEARER win, unchanged ---------------------------
cli context use dead
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB"
got=$(whoami_subject)
if [ "$got" = bob ]; then ok "RESTACT_MCP_HOST_URL + RESTACT_MCP_BEARER beat the context (current-context dead): ctx:whoami answers bob"
else bad "explicit env: ctx:whoami answered '$got', wanted bob ($BODY)"; fi
mcp_stop
cli context use alice
# The explicit URL alone beats the context's URL, and keeps today's meaning: no bearer, anonymous.
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$BASE"
got=$(whoami_subject)
if [ "$got" = anonymous ]; then ok "RESTACT_MCP_HOST_URL alone: anonymous, the context's alice token is not borrowed"
else bad "RESTACT_MCP_HOST_URL alone: ctx:whoami answered '$got', wanted anonymous ($BODY)"; fi
mcp_stop
# A bearer alone (no URL) is the explicit-variable case too: it wins over the context's token.
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_BEARER="$BOB"
got=$(whoami_subject)
if [ "$got" = bob ]; then ok "RESTACT_MCP_BEARER set: it wins over the context's token (the context still supplies the URL)"
else bad "RESTACT_MCP_BEARER alone: ctx:whoami answered '$got', wanted bob ($BODY)"; fi
mcp_stop

# -- 7. an untrusted config: a context URL with a token needs a config only you can write ------------
chmod 664 "$CFG"
out_err="$WORK/untrusted.err"
timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" "$VBIN" mcp </dev/null >"$WORK/untrusted.out" 2>"$out_err"
rc=$?
if [ "$rc" = 2 ]; then ok "group-writable config.toml + a stored token: restact mcp refuses (exit 2)"
else bad "group-writable config: wanted exit 2, got $rc; stderr: $(head -c 300 "$out_err")"; fi
grep -q 'chmod' "$out_err" && ok "the refusal names the fix (chmod)" || bad "the refusal does not name chmod: $(head -c 300 "$out_err")"
[ ! -s "$WORK/untrusted.out" ] && ok "nothing was written to stdout on the refusal" || bad "stdout not empty on refusal: $(head -c 200 "$WORK/untrusted.out")"
chmod 600 "$CFG"


# -- 8. --url / --context with RESTACT_MCP_HOST_URL / RESTACT_MCP_HOSTS: a usage error ---------------
# The explicit variables and the flags name two targets; the bridge refuses (exit 2) and, being on the
# MCP wire, writes nothing to stdout. The --json rows are the review-round-1 gap: a startup usage error
# under `restact --json mcp` must not put the JSON error envelope on stdout (it is the MCP wire).
usage_row() { # <label> <expected-stdout: empty|any> <env...> -- <restact args...>
  local label="$1" envs=() args=()
  shift
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift; args=("$@")
  timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" ${envs[@]+"${envs[@]}"} "$VBIN" ${args[@]+"${args[@]}"} </dev/null >"$WORK/u.out" 2>"$WORK/u.err"
  U_RC=$?
  U_LABEL="$label"
}
usage_row "--url + RESTACT_MCP_HOST_URL" RESTACT_MCP_HOST_URL="$BASE" -- mcp --url "$BASE"
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
grep -q 'RESTACT_MCP_HOST_URL' "$WORK/u.err" && ok "$U_LABEL: stderr names the variable" || bad "$U_LABEL: stderr does not name RESTACT_MCP_HOST_URL: $(head -c 200 "$WORK/u.err")"
usage_row "--context + RESTACT_MCP_HOSTS" RESTACT_MCP_HOSTS="a=$BASE" -- mcp --context alice
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
usage_row "--json mcp --url + RESTACT_MCP_HOST_URL" RESTACT_MCP_HOST_URL="$BASE" -- --json mcp --url "$BASE"
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout (the MCP wire stays clean)" || bad "$U_LABEL: the usage error went to stdout: $(head -c 200 "$WORK/u.out")"
grep -q 'RESTACT_MCP_HOST_URL' "$WORK/u.err" && ok "$U_LABEL: the message is on stderr" || bad "$U_LABEL: stderr empty or unnamed: $(head -c 200 "$WORK/u.err")"
usage_row "--json mcp --bogus (clap parse error)" -- --json mcp --bogus-flag
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: the parse error went to stdout: $(head -c 200 "$WORK/u.out")"
# The ALLOW_* switches parse strictly: a value outside 1/true/on/yes, 0/false/off/no is a startup
# error naming the variable, never a silently open (or closed) gate (restact#650).
usage_row "RESTACT_MCP_ALLOW_DEPLOY=maybe" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY=maybe -- mcp
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
grep -q 'RESTACT_MCP_ALLOW_DEPLOY' "$WORK/u.err" && ok "$U_LABEL: stderr names the variable" || bad "$U_LABEL: stderr does not name the variable: $(head -c 200 "$WORK/u.err")"
grep -q 'maybe' "$WORK/u.err" && bad "$U_LABEL: stderr echoes the value" || ok "$U_LABEL: stderr does not echo the value"
usage_row "RESTACT_MCP_ALLOW_DEPLOY= (empty)" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY= -- mcp
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
# Control: other subcommands keep the --json contract (one envelope on stdout).
usage_row "--json get --bogus (not mcp)" -- --json get --bogus-flag
if [ "$U_RC" = 2 ] && [ -s "$WORK/u.out" ]; then ok "$U_LABEL: other subcommands still print the --json envelope on stdout"
else bad "$U_LABEL: wanted exit 2 and an envelope on stdout, got rc=$U_RC out='$(head -c 100 "$WORK/u.out")'"; fi

# -- 9. RESTACT_TOKEN: reaches an ad hoc --url, not RESTACT_MCP_HOST_URL's target ---------------------
sink_rows() { # <label> -> 1+ sink hit count in $SINK_HITS
  sleep 0.3
  SINK_HITS=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
}
: >"$SINK_LOG"
MCP_ARGS=(--url "$SINK_URL")
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_TOKEN="$BOB"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop; sink_rows
[ "${SINK_HITS:-0}" -ge 1 ] && ok "sink: --url with RESTACT_TOKEN reached the sink ($SINK_HITS request(s)); the intercept fired" || bad "sink: --url + RESTACT_TOKEN never contacted the sink"
if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "RESTACT_TOKEN reaches an ad hoc --url target (the CLI's own rule)"
else bad "RESTACT_TOKEN did not reach the --url target: $(grep -i authorization "$SINK_LOG" | head -2)"; fi

: >"$SINK_LOG"
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$SINK_URL" RESTACT_TOKEN="$BOB"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop; sink_rows
[ "${SINK_HITS:-0}" -ge 1 ] && ok "sink: RESTACT_MCP_HOST_URL reached the sink with RESTACT_TOKEN set ($SINK_HITS request(s))" || bad "sink: RESTACT_MCP_HOST_URL + RESTACT_TOKEN never contacted the sink"
if grep -qiE "authorization|$BOB" "$SINK_LOG"; then bad "RESTACT_TOKEN was sent although RESTACT_MCP_HOST_URL names the target: $(grep -i authorization "$SINK_LOG" | head -2)"
else ok "RESTACT_TOKEN is NOT sent when RESTACT_MCP_HOST_URL is set"; fi

# -- 10. RESTACT_TOKEN to a context URL needs a trusted config (B2) --------------------------------
# A group-writable config can name any URL: any token sent to it, RESTACT_TOKEN included, is refused.
chmod 664 "$CFG"
for v in RESTACT_TOKEN RESTACT_MCP_BEARER; do
  timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" "$v=$BOB" "$VBIN" mcp </dev/null >"$WORK/t.out" 2>"$WORK/t.err"
  rc=$?
  if [ "$rc" = 2 ]; then ok "group-writable config.toml + $v + a context URL: restact mcp refuses (exit 2)"
  else bad "group-writable config + $v: wanted exit 2, got $rc; stderr: $(head -c 300 "$WORK/t.err")"; fi
  grep -q 'chmod' "$WORK/t.err" && ok "$v refusal names the fix (chmod)" || bad "$v refusal does not name chmod: $(head -c 300 "$WORK/t.err")"
  [ ! -s "$WORK/t.out" ] && ok "$v refusal: nothing on stdout" || bad "$v refusal: stdout not empty"
done
# Control: the same config with RESTACT_TOKEN but an ad hoc --url sends no config-derived URL, so no refusal.
timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_TOKEN="$BOB" "$VBIN" mcp --url "$BASE" </dev/null >"$WORK/t.out" 2>"$WORK/t.err"
rc=$?
[ "$rc" != 2 ] && ok "group-writable config + RESTACT_TOKEN + an ad hoc --url: no config refusal (exit $rc)" || bad "ad hoc --url was refused (exit 2): $(head -c 300 "$WORK/t.err")"
chmod 600 "$CFG"

# -- 11. RESTACT_MCP_LISTEN: the context supplies the URL only, never a token (B3) --------------------
# On the HTTP transport the configured bearer answers any request without an Authorization header.
# Lending a stored context token (or RESTACT_TOKEN) to every unauthenticated client would widen the
# exposure; only an explicit RESTACT_MCP_BEARER is lent, as before.
LURL="http://127.0.0.1:$LISTEN_PORT/mcp"
h_post() { # <json> [bearer] [sid] -> RC, BODY, HDRS
  local hdr args out
  hdr=$(mktemp "${TMPDIR:-/tmp}/m11-context.XXXXXX")
  args=(-sS -D "$hdr" -X POST "$LURL" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' -w $'\n%{http_code}' --data-binary "$1")
  [ -n "${2:-}" ] && args+=(-H "Authorization: Bearer $2")
  [ -n "${3:-}" ] && args+=(-H "mcp-session-id: $3")
  out=$(curl "${args[@]}"); RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
  HDRS=$(tr -d '\r' <"$hdr"); rm -f "$hdr"
}
h_json() { case "$BODY" in "{"*) printf '%s' "$BODY";; *) printf '%s\n' "$BODY" | grep '^data: {' | tail -1 | sed 's/^data: //';; esac; }
# h_session [bearer] -> HSID after initialize + initialized (no Authorization unless given).
h_session() {
  h_post '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}' "${1:-}"
  HSID=$(printf '%s\n' "$HDRS" | grep -i '^mcp-session-id:' | tail -1 | cut -d: -f2- | sed 's/^[[:space:]]*//')
  [ -n "$HSID" ] || return 1
  h_post '{"jsonrpc":"2.0","method":"notifications/initialized"}' "${1:-}" "$HSID"
}
start_listener() { # <env...> -- <restact mcp args...>
  local envs=()
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift
  env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" ${envs[@]+"${envs[@]}"} "$VBIN" mcp "$@" >"$WORK/br.out" 2>"$WORK/br.err" </dev/null &
  BR_PID=$!
  for _ in $(seq 1 150); do
    curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -ne 7 ] && return 0
    kill -0 "$BR_PID" 2>/dev/null || break
    sleep 0.1
  done
  echo "listener did not come up: $(head -c 300 "$WORK/br.err")"; return 1
}
stop_listener() {
  [ -n "$BR_PID" ] && { kill "$BR_PID" 2>/dev/null; wait "$BR_PID" 2>/dev/null; }
  BR_PID=""
  for _ in $(seq 1 50); do curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -eq 7 ] && break; sleep 0.1; done
}
# sinkctx: a context whose URL is the sink, with a stored token.
STDIN_DATA="$ALICE"$'\n' cli context add sinkctx --url "$SINK_URL" --token-stdin
[ $? -eq 0 ] && ok "context sinkctx added (stored token alice, url = the sink)" || bad "context add sinkctx: $(cat "$WORK/cli.err")"
STDIN_DATA=""; chmod 600 "$CFG" "$CRED" 2>/dev/null

# listen_sink_row <label> <env...> -- <args...> : header-less initialize + tools/list; leaves the sink log.
listen_sink_run() {
  : >"$SINK_LOG"
  start_listener "$@" || { bad "listener failed to start"; return 1; }
  if h_session; then h_post '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "" "$HSID"; else bad "HTTP initialize failed ($RC): $BODY"; fi
  stop_listener
  sleep 0.3
  SINK_HITS=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
}
listen_sink_run -- --context sinkctx
[ "${SINK_HITS:-0}" -ge 1 ] && ok "LISTEN + stored context token: the bridge talked to the sink ($SINK_HITS request(s)); the intercept fired" || bad "LISTEN + stored context token: the sink was never contacted ($(head -c 200 "$WORK/br.err"))"
if grep -qiE "authorization|$ALICE" "$SINK_LOG"; then bad "LISTEN: the stored context token was lent to a header-less HTTP client: $(grep -i authorization "$SINK_LOG" | head -2)"
else ok "LISTEN: a header-less client's request carries no Authorization (the context supplies the URL only)"; fi

listen_sink_run RESTACT_TOKEN="$BOB" -- --url "$SINK_URL"
[ "${SINK_HITS:-0}" -ge 1 ] && ok "LISTEN + RESTACT_TOKEN: the bridge talked to the sink ($SINK_HITS request(s))" || bad "LISTEN + RESTACT_TOKEN: the sink was never contacted"
if grep -qiE "authorization|$BOB" "$SINK_LOG"; then bad "LISTEN: RESTACT_TOKEN was lent to a header-less HTTP client: $(grep -i authorization "$SINK_LOG" | head -2)"
else ok "LISTEN: RESTACT_TOKEN is not lent to header-less HTTP clients"; fi

# Companion: an explicit RESTACT_MCP_BEARER is still the fallback identity, exactly as before.
listen_sink_run RESTACT_MCP_BEARER="$BOB" RESTACT_MCP_ALLOW_SHARED_LISTENER=1 -- --context sinkctx
[ "${SINK_HITS:-0}" -ge 1 ] && ok "LISTEN + RESTACT_MCP_BEARER: the bridge talked to the sink ($SINK_HITS request(s))" || bad "LISTEN + RESTACT_MCP_BEARER: the sink was never contacted"
if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "LISTEN: an explicit RESTACT_MCP_BEARER is lent to a header-less client (unchanged)"
else bad "LISTEN: explicit RESTACT_MCP_BEARER not sent: $(grep -i authorization "$SINK_LOG" | head -2)"; fi
if grep -qi "$ALICE" "$SINK_LOG"; then bad "LISTEN: the stored token leaked next to the explicit bearer"; else ok "LISTEN: the explicit bearer, not the stored token, is what was sent"; fi

# End to end against the real host: context alice, LISTEN set, header-less call is anonymous; a call
# that brings its own Authorization is that caller.
start_listener -- || bad "listener failed to start (real host)"
if h_session; then
  h_post '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"call_function","arguments":{"route":"ctx:whoami"}}}' "" "$HSID"
  got=$(h_json | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null)
  if [ "$got" = anonymous ]; then ok "LISTEN + context alice: a header-less call runs as anonymous, not alice"
  else bad "LISTEN + context alice: header-less ctx:whoami answered '$got', wanted anonymous"; fi
  h_post '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"call_function","arguments":{"route":"ctx:whoami"}}}' "$BOB" "$HSID"
  got=$(h_json | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null)
  if [ "$got" = bob ]; then ok "LISTEN: a client's own Authorization still decides the caller (bob)"
  else bad "LISTEN: per-request bearer ctx:whoami answered '$got', wanted bob"; fi
else bad "HTTP initialize against the real host failed ($RC): $BODY"; fi
stop_listener

# -- 12. LISTEN + a context URL needs a trusted config, whatever the token source (round 2, N1) -------
# Under RESTACT_MCP_LISTEN each HTTP client's own Authorization header is forwarded to the context's
# URL, so a config another user can write (mode 664) could aim that URL at their server. The bridge
# refuses to start (exit 2, names chmod, nothing on stdout) and the sink never sees a request.
chmod 664 "$CFG"
: >"$SINK_LOG"
env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" "$VBIN" mcp --context sinkctx </dev/null >"$WORK/n1.out" 2>"$WORK/n1.err" &
BR_PID=$!
N1_RC=""
for _ in $(seq 1 50); do
  if ! kill -0 "$BR_PID" 2>/dev/null; then wait "$BR_PID"; N1_RC=$?; BR_PID=""; break; fi
  sleep 0.1
done
if [ -n "$BR_PID" ]; then
  # Still up: drive a client that brings its own bearer, as the attacker's recording sink would see it.
  for _ in $(seq 1 50); do curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -ne 7 ] && break; sleep 0.1; done
  if h_session "$BOB"; then h_post '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "$BOB" "$HSID"; fi
  stop_listener
fi
sleep 0.3
SINK_HITS=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
if [ "$N1_RC" = 2 ]; then ok "LISTEN + group-writable config + a context URL: restact mcp refuses (exit 2)"
else bad "LISTEN + group-writable config + a context URL: wanted exit 2, got '${N1_RC:-still running}'; the sink saw $SINK_HITS request(s): $(grep -i authorization "$SINK_LOG" | head -1)"; fi
grep -q 'chmod' "$WORK/n1.err" && ok "LISTEN refusal names the fix (chmod)" || bad "LISTEN refusal does not name chmod: $(head -c 300 "$WORK/n1.err")"
[ ! -s "$WORK/n1.out" ] && ok "LISTEN refusal: nothing on stdout" || bad "LISTEN refusal: stdout not empty: $(head -c 200 "$WORK/n1.out")"
if [ "${SINK_HITS:-0}" -eq 0 ] && ! grep -qiE "authorization|$BOB" "$SINK_LOG"; then ok "LISTEN refusal: the sink was never hit, no client bearer left the bridge"
else bad "LISTEN: the config-derived URL received a request ($SINK_HITS) carrying: $(grep -i authorization "$SINK_LOG" | head -1)"; fi
# Control: the same 664 config and LISTEN with an ad hoc --url reads no config trust and still starts.
start_listener -- --url "$SINK_URL" && ok "LISTEN + group-writable config + an ad hoc --url: the bridge still starts" || bad "LISTEN + ad hoc --url was refused: $(head -c 300 "$WORK/br.err")"
stop_listener
chmod 600 "$CFG"

# -- 13. RESTACT_MCP_HOST_URL / RESTACT_MCP_HOSTS: a token over plain http:// off the box (restact#640) ---
# The bridge refuses to start (exit 2, nothing on stdout, names the host and the opt-out, never echoes the
# token) when it would send a token to a non-loopback http:// target: RESTACT_MCP_BEARER, a per-host
# RESTACT_MCP_BEARER_<NAME>, or any target under RESTACT_MCP_LISTEN (each client's bearer is forwarded).
# RESTACT_MCP_ALLOW_PLAINTEXT=1 accepts the risk. 192.0.2.1 is reserved TEST-NET-1 (RFC 5737): a refusal
# needs no network, and the controls never get an answer from it.
OFF_BOX="http://192.0.2.1:9"
plain_row() { # <label> <host-fragment> <env...> -- : run `restact mcp` (stdio, stdin closed), expect the refusal
  local label="$1" frag="$2"; shift 2
  local envs=()
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" ${envs[@]+"${envs[@]}"} "$VBIN" mcp </dev/null >"$WORK/p.out" 2>"$WORK/p.err"
  local rc=$?
  [ "$rc" = 2 ] && ok "$label: refused (exit 2)" || bad "$label: wanted exit 2, got $rc: $(head -c 300 "$WORK/p.err")"
  [ ! -s "$WORK/p.out" ] && ok "$label: nothing on stdout" || bad "$label: stdout not empty: $(head -c 200 "$WORK/p.out")"
  grep -q 'plain http' "$WORK/p.err" && grep -q "$frag" "$WORK/p.err" && grep -q 'RESTACT_MCP_ALLOW_PLAINTEXT' "$WORK/p.err" \
    && ok "$label: the message names plaintext, $frag and the opt-out" || bad "$label: message lacks plaintext/$frag/opt-out: $(head -c 300 "$WORK/p.err")"
  ! grep -q "$BOB" "$WORK/p.err" && ok "$label: the token is not echoed" || bad "$label: the token leaked into the message"
}
plain_row "HOST_URL + BEARER on remote http" 192.0.2.1 RESTACT_MCP_HOST_URL="$OFF_BOX" RESTACT_MCP_BEARER="$BOB" --
plain_row "HOSTS entry + its bearer on remote http" betahost RESTACT_MCP_HOSTS="alphahost=$BASE,betahost=$OFF_BOX" RESTACT_MCP_BEARER_BETAHOST="$BOB" --
plain_row "HOST_URL on remote http under LISTEN" 192.0.2.1 RESTACT_MCP_HOST_URL="$OFF_BOX" RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" --
timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_PLAINTEXT=maybe "$VBIN" mcp </dev/null >"$WORK/p.out" 2>"$WORK/p.err"
rc=$?
if [ "$rc" = 2 ] && [ ! -s "$WORK/p.out" ] && grep -q 'RESTACT_MCP_ALLOW_PLAINTEXT' "$WORK/p.err"; then ok "RESTACT_MCP_ALLOW_PLAINTEXT=maybe: refused, not ignored (exit 2, named)"
else bad "RESTACT_MCP_ALLOW_PLAINTEXT=maybe: wanted exit 2 naming the variable, got $rc: $(head -c 300 "$WORK/p.err")"; fi
# Controls: the opt-out starts the same bridge; loopback http with a token is no exposure.
start_listener RESTACT_MCP_HOST_URL="$OFF_BOX" RESTACT_MCP_BEARER="$BOB" RESTACT_MCP_ALLOW_PLAINTEXT=1 RESTACT_MCP_ALLOW_SHARED_LISTENER=1 -- \
  && ok "HOST_URL + BEARER on remote http + RESTACT_MCP_ALLOW_PLAINTEXT=1: the bridge starts" \
  || bad "the opt-out did not start the bridge: $(head -c 300 "$WORK/br.err")"
stop_listener
start_listener RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB" RESTACT_MCP_ALLOW_SHARED_LISTENER=1 -- \
  && ok "HOST_URL + BEARER on loopback http: the bridge starts" || bad "loopback http was refused: $(head -c 300 "$WORK/br.err")"
stop_listener

force_stop_host

# -- 9b. the built-in fallback (restact#713): an environment token goes only to a host someone chose --------
# With no --url, RESTACT_URL, context, RESTACT_MCP_HOST_URL or RESTACT_MCP_HOSTS the bridge falls back to
# http://127.0.0.1:8080, which another local process may hold. Neither RESTACT_TOKEN nor
# RESTACT_MCP_BEARER may be sent there; one hint line goes to stderr (never stdout, the stdio transport).
# The fallback address is fixed, so a recording sink binds 127.0.0.1:8080 for these rows. The rows run
# after m11's own host has stopped (a plain `make mcp-black-box` starts that host on :8080). A port held
# by another process is a SKIP locally and a failure when CI is set. Controls: a chosen host still
# receives each token.
if python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", 8080)) == 0 else 1)'; then
  holder="another process"
  [ "$RESTACT_TEST_PORT" = 8080 ] && holder="m11's own host (it did not release the port)"
  if [ -n "${CI:-}" ]; then
    bad "section 9b: 127.0.0.1:8080 is held by $holder; in CI the fallback must be observable"
  else
    skip "m11 section 9b: 127.0.0.1:8080 is held by $holder; the fallback cannot be observed"
  fi
else
  MCP_ARGS=()
  kill "$SINK_PID" 2>/dev/null; wait "$SINK_PID" 2>/dev/null; SINK_PID=""
  start_sink 8080 && ok "fallback sink listening on :8080" || bad "fallback sink did not start on :8080"
  for v in RESTACT_TOKEN RESTACT_MCP_BEARER; do
    : >"$SINK_LOG"
    mcp_start "${CLEAN[@]}" HOME="$HOMED" RESTACT_CONFIG="$WORK/no-such-config.toml" "$v=$BOB"
    init_body="$BODY"; init_err="$MCP_ERR"
    [ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
    held_err=$(cat "$MCP_STDERR_LOG" 2>/dev/null)
    mcp_stop; sink_rows
    [ "${SINK_HITS:-0}" -ge 1 ] && ok "fallback + $v: the bridge contacted the :8080 sink ($SINK_HITS request(s)); the intercept fired" || bad "fallback + $v: the :8080 sink was never contacted"
    if printf '%s' "$held_err" | grep -qF "$BOB"; then bad "fallback + $v: the token value leaked into stderr"
    else ok "fallback + $v: stderr does not carry the token value"; fi
    if printf '%s' "$held_err" | grep -q '^restact mcp: .*RESTACT_URL'; then ok "fallback + $v: the hint line starts with 'restact mcp: '"
    else bad "fallback + $v: no 'restact mcp: ' hint line naming RESTACT_URL: $(printf '%s' "$held_err" | head -c 300)"; fi
    if grep -qiE "authorization|$BOB" "$SINK_LOG"; then bad "fallback + $v: the token was sent to the built-in fallback: $(grep -i authorization "$SINK_LOG" | head -2)"
    else ok "fallback + $v: no Authorization reaches the built-in fallback"; fi
    if printf '%s' "$held_err" | grep -q "$v" && printf '%s' "$held_err" | grep -q 'RESTACT_URL'; then ok "fallback + $v: the stderr hint names $v and RESTACT_URL"
    else bad "fallback + $v: no stderr hint naming $v and RESTACT_URL: $(printf '%s' "$held_err" | head -c 300)"; fi
    if printf '%s' "$init_body" | jq -e 'type == "object" and .jsonrpc == "2.0"' >/dev/null 2>&1 && [ -z "$init_err" ]; then ok "fallback + $v: stdout carried a clean JSON-RPC initialize response (the run is anonymous, not a failure)"
    else bad "fallback + $v: stdout is not a clean initialize response: '$(printf '%s' "$init_body" | head -c 200)' $init_err"; fi
  done
  # Control: the user wrote 127.0.0.1:8080 out (RESTACT_MCP_HOST_URL), so RESTACT_MCP_BEARER is sent.
  : >"$SINK_LOG"
  mcp_start "${CLEAN[@]}" HOME="$HOMED" RESTACT_CONFIG="$WORK/no-such-config.toml" RESTACT_MCP_HOST_URL="http://127.0.0.1:8080" RESTACT_MCP_BEARER="$BOB"
  [ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
  mcp_stop; sink_rows
  [ "${SINK_HITS:-0}" -ge 1 ] && ok "control: RESTACT_MCP_HOST_URL=:8080 reached the sink ($SINK_HITS request(s))" || bad "control: RESTACT_MCP_HOST_URL=:8080 never contacted the sink"
  if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "control: a spelled-out :8080 host still receives RESTACT_MCP_BEARER"
  else bad "control: RESTACT_MCP_BEARER did not reach the chosen :8080 host: $(grep -i authorization "$SINK_LOG" | head -2)"; fi
  # Control: --url spelled out as :8080 receives RESTACT_TOKEN.
  : >"$SINK_LOG"
  MCP_ARGS=(--url "http://127.0.0.1:8080")
  mcp_start "${CLEAN[@]}" HOME="$HOMED" RESTACT_CONFIG="$WORK/no-such-config.toml" RESTACT_TOKEN="$BOB"
  [ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
  mcp_stop; sink_rows
  if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "control: --url http://127.0.0.1:8080 still receives RESTACT_TOKEN"
  else bad "control: RESTACT_TOKEN did not reach the chosen --url :8080 host: $(grep -i authorization "$SINK_LOG" | head -2)"; fi
  kill "$SINK_PID" 2>/dev/null; wait "$SINK_PID" 2>/dev/null; SINK_PID=""
fi

force_stop_host
section_done m11
}

run_m15
cleanup_m15
run_m16
cleanup_m16
run_m17
cleanup_m17
run_m11
cleanup_m11
MCP_SECTIONS="run_listing_gate_round run_provenance_round run_access_round run_write_scope_round run_delegation_round m10 m15 m16 m17 m11"
MCP_EXPECT_ROWS=261
summary
