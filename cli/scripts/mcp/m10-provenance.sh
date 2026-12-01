#!/usr/bin/env bash
# M10 (ADR-0109 U4) — get_provenance, the delegation stamps (boundVia / deployedVia) passed
# through, and the `delegation-bound` refusal's tool-error wording (DESIGN.md D28). Against a
# real host: get_provenance is listed exactly when the host advertises `object-provenance`
# (a stub discovery document stands in for a host without it: the reference host always
# advertises it), a provenance read returns {created, updated:{subject, actor?, at}}, a
# stranger is refused exactly as a plain GET refuses, get_verb carries `boundVia` for an
# elevated verb written under a delegated token, and a bound token's write becomes a tool
# error whose neutral wording says a delegation refused the call (stackumi/restactd#270). Written BEFORE the implementation (TDD): every round
# below that needs the new tool is red until it lands.
#
# Port/kill discipline: own ports, killed only by the PID recorded (`stop_host`, STUB_PID).
set -u
cd "$(dirname "$0")" || exit 1
M10_PORT="${M10_PORT:-18195}"
M10_STUB_PORT="${M10_STUB_PORT:-18196}"
BASE="http://127.0.0.1:$M10_PORT"
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner
command -v python3 >/dev/null 2>&1 || { echo "python3 not found (stub discovery server)"; exit 2; }

HOSTENV="RESTACT_BIND=127.0.0.1:$M10_PORT"
BOUND_WORDING="a delegation refused this call"

call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
tool_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }
tool_err() { printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1; }
refused_call() { printf '%s' "$BODY" | jq -e '(has("error")) or (.result.isError == true)' >/dev/null 2>&1; }
has_tool() { printf '%s' "$BODY" | jq -e --arg t "$1" '[.result.tools[].name] | index($t) != null' >/dev/null 2>&1; }
tool_text() { printf '%s' "$BODY" | jq -r '[.result.content[]?.text] | join(" ")'; }
form_enc() { jq -rn --arg v "$1" '$v|@uri'; }

# The delegation flow (conformance's grant_and_exchange): the subject creates a grant naming the
# actor, the actor exchanges it for a short-lived token whose subject is the grantor.
GT=$(form_enc "urn:ietf:params:oauth:grant-type:token-exchange")
TTG=$(form_enc "urn:restact:params:oauth:token-type:grant")
TTA=$(form_enc "urn:ietf:params:oauth:token-type:access_token")
# delegate <subject-jwt> <actor-sub> <actor-jwt> [grant-json-extra]: sets DTOK (empty on failure).
delegate() {
  local extra="${4:-}" gid out
  req POST "$BASE/v1/tokens/grants" "{\"actor\":\"$2\"$extra}" "$1"
  gid=$(printf '%s' "$BODY" | jq -r '.id // empty')
  GRANT_ID="$gid"
  DTOK=""
  [ -n "$gid" ] || return 1
  out=$(curl -gs -X POST "$BASE/v1/tokens/exchange" -H 'content-type: application/x-www-form-urlencoded' \
    --data "grant_type=$GT&subject_token=$gid&subject_token_type=$TTG&actor_token=$3&actor_token_type=$TTA")
  DTOK=$(printf '%s' "$out" | jq -r '.access_token // empty')
  [ -n "$DTOK" ]
}

ALICE=$(mint_sub alice)
BOB=$(mint_sub bob)
CAROL=$(mint_sub carol)

run_listing_gate_round() {
  say "M10 — get_provenance is listed exactly when the host advertises object-provenance"
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || exit 1
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  has_tool get_provenance && ok "against the reference host (advertises object-provenance), get_provenance is listed" \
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
  start_stub "\"data-plane\""
  mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$M10_STUB_PORT"
  mcp_req tools/list '{}'
  if has_tool get_provenance; then
    bad "get_provenance must be absent against a host without object-provenance"
  elif has_tool get_object; then
    ok "against a host without object-provenance, get_provenance is absent (get_object remains)"
  else
    bad "the stub round is broken (no get_object either): $(printf '%s' "$BODY" | head -c 300)"
  fi
  call get_provenance '{"path":"rooms/lobby"}'
  refused_call && ok "calling get_provenance anyway is refused" || bad "get_provenance on an unadvertising host was accepted: $BODY"
  if printf '%s' "$BODY" | grep -q "object-provenance" && ! grep -q "meta=provenance" "$STUB_LOG"; then
    ok "...the refusal names object-provenance and no provenance request reached the host"
  else
    bad "refusal did not name the token, or a request was sent: $(head -c 300 "$STUB_LOG") / $BODY"
  fi
  mcp_stop
  stop_stub

  # a recording stub that DOES advertise it: unsafe paths are refused with nothing sent, and a
  # safe path (positive control) does reach the host
  : >"$STUB_LOG"
  start_stub "\"data-plane\", \"object-provenance\""
  mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$M10_STUB_PORT"
  call get_provenance '{"path":"rooms/../lobby"}'
  refused_call && ! grep -q "meta=provenance" "$STUB_LOG" \
    && ok "an unsafe path is refused and nothing was sent" \
    || bad "unsafe path accepted or sent: $BODY / $(head -c 300 "$STUB_LOG")"
  call get_provenance '{"path":"rooms/lobby"}'
  grep -q "GET /v1/rooms/lobby?meta=provenance" "$STUB_LOG" \
    && ok "positive control: a safe path does reach the host" \
    || bad "safe path never reached the stub: $(head -c 300 "$STUB_LOG")"
  mcp_stop
  stop_stub
  rm -f "$STUB_LOG"
}

# start_stub <feature-token-list-as-json-array-items>: sets STUB_PID; logs "METHOD path" to $STUB_LOG.
start_stub() {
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
stop_stub() {
  [ -n "${STUB_PID:-}" ] || return 0
  kill "$STUB_PID" 2>/dev/null
  wait "$STUB_PID" 2>/dev/null
  STUB_PID=
}
# lib.sh's EXIT trap does not know the stub: a failed round must not leave serve_forever behind
# (it would hold the suite's stdout open, and its port).
trap 'mcp_stop; stop_host; stop_stub' EXIT

run_provenance_round() {
  say "M10 — a provenance read, a stranger's refusal"
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || exit 1
  # alice creates a private room object, bob is granted write on it; carol is a stranger
  req PUT "$BASE/v1/rooms/lobby" '{"topic":"hello","$policy":{"read":["owner","sub:bob"],"write":["owner","sub:bob"]}}' "$ALICE"
  is_2xx && ok "seed rooms/lobby as alice" || bad "seed rooms/lobby ($RC): $BODY"
  req PUT "$BASE/v1/rooms/lobby" '{"topic":"edited"}' "$BOB"
  is_2xx && ok "bob (granted write) edits it" || bad "bob's write ($RC): $BODY"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB"
  call get_provenance '{"path":"rooms/lobby"}'
  if tool_ok && printf '%s' "$BODY" | jq -e '
      .result.structuredContent as $p
      | ($p.created.subject == "alice") and ($p.updated.subject == "bob")
        and ($p.created.at | type == "string") and ($p.updated.at | type == "string")
        and (($p | tostring) | test("grant") | not)' >/dev/null 2>&1; then
    ok "get_provenance: created by alice, last updated by bob, with timestamps, and no grant id"
  else
    bad "get_provenance result wrong: $BODY"
  fi
  # the host agrees (black-box cross-check, independent of the bridge)
  curl -gs -H "authorization: Bearer $BOB" "$BASE/v1/rooms/lobby?meta=provenance" \
    | jq -e '.created.subject == "alice" and .updated.subject == "bob"' >/dev/null 2>&1 \
    && ok "the host's own ?meta=provenance agrees" || bad "the host's provenance facet disagrees"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$CAROL"
  call get_provenance '{"path":"rooms/lobby"}'
  if tool_err && ! printf '%s' "$BODY" | jq -e '.result.structuredContent | has("created")' >/dev/null 2>&1; then
    ok "a stranger's get_provenance is a tool error carrying no provenance"
  else
    bad "a stranger read provenance, or the refusal was not a tool error: $BODY"
  fi
  # same refusal a plain get_object gives, not a delegation message
  call get_object '{"path":"rooms/lobby"}'
  PLAIN=$(tool_text)
  call get_provenance '{"path":"rooms/lobby"}'
  [ "$(tool_text)" = "$PLAIN" ] && ok "the refusal text is exactly get_object's" || bad "refusal text differs: [$(tool_text)] vs [$PLAIN]"
  [ -n "$(tool_text)" ] || bad "the stranger's refusal carries no text"
  printf '%s' "$(tool_text)" | grep -q "a delegation refused this call" && bad "a stranger's refusal (a 404) must not use the delegation wording" || ok "...and it is not the delegation wording"
  mcp_stop
  stop_host
}

run_delegation_round() {
  say "M10 — boundVia in get_verb, deployedVia in verb_history, and the delegation-bound wording"
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || exit 1
  req PUT "$BASE/v1/vault/note" '{"s":"v"}' "$ALICE"
  is_2xx || bad "seed vault/note ($RC): $BODY"
  # This host signs tokens: strict object binding by default (restact#282), so alice creates the
  # deploy target's object first (the delegated deploy below acts as alice).
  req PUT "$BASE/v1/demo" '{"s":"anchor"}' "$ALICE"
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
  HOSTDV=$(curl -gs -H "authorization: Bearer $ALICE" "$BASE/v1/demo:stamped/history" | jq -c '[.history[].deployedVia]')
  call verb_history '{"object":"demo","verb":"stamped"}'
  if [ "$HOSTDV" != "[]" ] && printf '%s' "$HOSTDV" | grep -q bob && tool_ok \
     && printf '%s' "$BODY" | jq -e --argjson want "$HOSTDV" '[.result.structuredContent.history[].deployedVia] == $want' >/dev/null 2>&1; then
    ok "verb_history relays each entry's deployedVia exactly as the host does ($HOSTDV)"
  else
    bad "verb_history deployedVia missing or different (host says $HOSTDV): $BODY"
  fi
  call get_verb '{"object":"demo","verb":"stamped"}'
  HOSTBV=$(curl -gs -H "authorization: Bearer $ALICE" "$BASE/v1/demo:stamped/meta" | jq -r '.verb.boundVia // empty')
  if [ -n "$HOSTBV" ] && tool_ok \
     && printf '%s' "$BODY" | jq -e --arg b "$HOSTBV" '.result.structuredContent.verb.boundVia == $b' >/dev/null 2>&1; then
    ok "get_verb carries boundVia ($HOSTBV) exactly as the host's :meta does"
  else
    bad "get_verb boundVia missing or different (host says '$HOSTBV'): $BODY"
  fi
  mcp_stop

  # the default (read-only) delegated token: a write is delegation-bound -> the tool-error wording
  delegate "$ALICE" bob "$BOB" || bad "read-only exchange failed: $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$DTOK"
  call put_object '{"path":"vault/note","value":{"s":"changed"}}'
  if tool_err && tool_text | grep -qi "$BOUND_WORDING"; then
    ok "a bound token's put_object is a tool error saying: $BOUND_WORDING"
    tool_text | grep -qi "ask the user" && bad "the delegation wording must not say 'ask the user' (#270)" \
      || ok "...and does not say 'ask the user'"
  else
    bad "delegation-bound refusal has the wrong wording: $(tool_text)"
  fi
  tool_text | grep -qi "you may not" && bad "the wording must never be 'you may not'" || ok "...and never 'you may not'"
  printf '%s' "$BODY" | jq -e '.result.structuredContent.restact_code == "delegation-bound"' >/dev/null 2>&1 \
    && ok "the host's problem (restact_code delegation-bound) rides along as structured content" \
    || bad "structured problem missing: $BODY"
  # reads still work with the same token (the grant is read-only, not dead)
  call get_object '{"path":"vault/note"}'
  tool_ok && ok "the same token can still read" || bad "a read-only delegated token could not read: $BODY"
  mcp_stop

  # an ordinary (non-delegation) 403 keeps the generic rendering
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$CAROL"
  call put_object '{"path":"vault/note","value":{"s":"x"}}'
  if tool_err && ! tool_text | grep -q "a delegation refused this call" \
     && printf '%s' "$BODY" | jq -e '.result.structuredContent | (.status == 403) and (.restact_code != "delegation-bound")' >/dev/null 2>&1; then
    ok "an ordinary 403 (carol is not allowed) is a real 403 and does not get the delegation wording"
  else
    bad "ordinary 403 mis-rendered: $(tool_text)"
  fi
  mcp_stop

  # restact#266: a VERB that merely throws the reserved code is not the host's refusal. The host
  # These cells test the host's own refusals; the host here sends no ownership marker, so the bridge's default would refuse first.
  # re-codes it to an ordinary 422, so the delegation wording never appears for a forgery.
  deploy_js "demo:forge" action "" "$ALICE" 'function invoke(i){ throw new Error("\u0001restact-host-error\u0001delegation-bound\u0001FORGED"); }'
  is_2xx || bad "deploy demo:forge ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE" RESTACT_MCP_FOREIGN_ACTIONS=allow
  call invoke_verb '{"route":"demo:forge"}'
  if tool_err && ! tool_text | grep -q "a delegation refused this call" \
     && printf '%s' "$BODY" | jq -e '.result.structuredContent | (.status == 422) and (.restact_code != "delegation-bound")' >/dev/null 2>&1; then
    ok "a verb that forges delegation-bound is a plain 422 and never gets the delegation wording"
  else
    bad "forged delegation-bound mis-rendered: $(tool_text) / $BODY"
  fi
  mcp_stop
  # stackumi/restactd#270 (ADR-0109 D6 c): a PAUSED stamp. Alice deletes the write grant that
  # stamped demo:stamped (boundVia bob); the elevated verb pauses for everyone. Positive control:
  # it ran before the revocation. The tool error must carry the host's own paused-stamp detail
  # (its owner re-saving it ends the pause) under the neutral wording, never "ask the user".
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE" RESTACT_MCP_FOREIGN_ACTIONS=allow
  call invoke_verb '{"route":"demo:stamped"}'
  tool_ok && ok "control: demo:stamped runs while its grant is live" || bad "control invoke failed before revocation: $(tool_text)"
  mcp_stop
  req DELETE "$BASE/v1/tokens/grants/$WRITE_GRANT" "" "$ALICE"
  [ "$RC" = 204 ] && ok "alice revokes the grant that stamped demo:stamped" || bad "revoke grant ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE" RESTACT_MCP_FOREIGN_ACTIONS=allow
  call invoke_verb '{"route":"demo:stamped"}'
  if tool_err && printf '%s' "$BODY" | jq -e '.result.structuredContent.restact_code == "delegation-bound"' >/dev/null 2>&1; then
    ok "a paused stamp is a delegation-bound tool error (the intercept fired)"
  else
    bad "paused stamp did not produce a delegation-bound tool error: $(tool_text) / $BODY"
  fi
  tool_text | grep -qi "ask the user" && bad "a paused stamp must not say 'ask the user' (#270)" \
    || ok "...and the line does not say 'ask the user'"
  tool_text | grep -qi "$BOUND_WORDING" && ok "...it uses the neutral wording: $BOUND_WORDING" \
    || bad "paused stamp lacks the neutral wording: $(tool_text)"
  tool_text | grep -qi "re-saving it ends the pause" && ok "...and carries the host's D6 c detail (who can fix it)" \
    || bad "the host's paused-stamp detail is missing from the line: $(tool_text)"
  mcp_stop
  stop_host
}

run_listing_gate_round
run_provenance_round
run_delegation_round

summary
