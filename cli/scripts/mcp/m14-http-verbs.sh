#!/usr/bin/env bash
# M14 - HTTP-shaped verbs through the `restact mcp` bridge (ADR-0161 Channel reach). Every HTTP
# verb's tool declares the result envelope {status, location?, body?} as its outputSchema and
# answers with exactly that as structuredContent, so a granted 303 validates against what the
# tool declared; the verb's own error is told from a server's or a proxy's by provenance; and
# deploy_verb carries the HTTP declaration (parameters, host warnings, options redeploy). A
# verify-gated webhook receiver is no tool: its deploy says "signed deliveries only" and hands out
# no call_action recipe.
# Each cell drives the real bridge over stdio against a live host and checks the outcome.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

# These cells test HTTP-verb result shapes; the reference host sends no ownership marker, so the
# bridge's default would hide and refuse the actions before the host sees them.
export RESTACT_MCP_FOREIGN_ACTIONS=allow

require_jq
require_host_bin
require_js_runner
command -v python3 >/dev/null 2>&1 || { echo "python3 not found"; exit 2; }
python3 -I -c 'import jsonschema' >/dev/null 2>&1 || { echo "python3 jsonschema not found (pip install jsonschema); the cells validate structuredContent against the tool's outputSchema"; exit 2; }

STUB_PORT="${STUB_PORT:-$((RESTACT_TEST_PORT + 1))}"
test_host_kill_port
test_host_preflight
if test_host_port_in_use "$STUB_PORT"; then
  echo "port $STUB_PORT (the stub's) is in use; set STUB_PORT"
  exit 2
fi

HOSTENV=(RESTACT_VERB_HTTP_HANDLERS=on RESTACT_VERB_HTTP_REDIRECT_ORIGINS=https://elsewhere.example)
OUTSCHEMA='{"type":"object","properties":{"id":{"type":"string"}}}'
OUTSCHEMA_Q=$(jq -rn --arg v "$OUTSCHEMA" '$v|@uri')

# ---- helpers -------------------------------------------------------------------------------

call() { local a="${2:-}"; [ -n "$a" ] || a='{}'; mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$a" '{name:$n,arguments:$a}')"; }
sc()   { printf '%s' "$BODY" | jq -c '.result.structuredContent'; }
texts() { printf '%s' "$BODY" | jq -r '[.result.content[]? | select(.type=="text") | .text] | join("\n")'; }
first_text() { printf '%s' "$BODY" | jq -r '[.result.content[]? | select(.type=="text") | .text][0] // ""'; }
is_err() { printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1; }
is_ok()  { printf '%s' "$BODY" | jq -e '(.result|type)=="object" and (.result.isError != true)' >/dev/null 2>&1; }
sc_is()  { printf '%s' "$BODY" | jq -e --argjson w "$1" '.result.structuredContent == $w' >/dev/null 2>&1; }

# dep <route> <kind> <extra query> <js source>: a JavaScript verb straight through the host.
dep() {
  local route="$1" kind="$2" extra="$3" src="$4" bearer="${5:-}"
  local args=(-gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "$src"
    "$BASE/act/modules?verb=$route&kind=$kind&lang=text/javascript&exec=public&wall_ms=30000&$extra")
  [ -n "$bearer" ] && args+=(-H "authorization: Bearer $bearer")
  RC=$(curl "${args[@]}")
}

# validates <tool>: the last tools/call's structuredContent against that tool's declared
# outputSchema in the last tools/list (TOOLS). A tool declaring none fails.
validates() {
  local why
  if why=$(jq -nc --argjson t "$TOOLS" --arg n "$1" --argjson r "$BODY" \
      '{schema: ($t.result.tools[] | select(.name==$n) | .outputSchema), instance: $r.result.structuredContent}' \
    | python3 -I -c '
import json, sys
from jsonschema import Draft202012Validator
d = json.load(sys.stdin)
if d["schema"] is None:
    print("the tool declares no outputSchema"); sys.exit(1)
errs = list(Draft202012Validator(d["schema"]).iter_errors(d["instance"]))
if errs:
    print("; ".join(e.message for e in errs)); sys.exit(1)'); then
    return 0
  fi
  VALIDATION_WHY="$why"
  return 1
}
VALIDATION_WHY=""

# ---- round 1: the envelope, end to end ------------------------------------------------------

run_envelope_round() {
  say "M14 - the result envelope: a granted 303, 201, 204, a body that says status, a cross-origin Location"
  start_host "${HOSTENV[@]}" || { bad "start_host failed to start"; return 0; }

  dep hv:see action "http=true&redirects=same-origin&output_schema=$OUTSCHEMA_Q" \
    "function handle(i){ return {status: 303, headers: {Location: '/act/notes/1'}}; }"
  [ "$RC" = 201 ] || bad "seed hv:see (RC=$RC)"
  dep hv:made action "http=true&output_schema=$OUTSCHEMA_Q" \
    "function handle(i){ return {status: 201, headers: {Location: '/act/notes/2'}}; }"
  [ "$RC" = 201 ] || bad "seed hv:made (RC=$RC)"
  dep hv:gone action "http=true&output_schema=$OUTSCHEMA_Q" "function handle(i){ return {status: 204}; }"
  [ "$RC" = 201 ] || bad "seed hv:gone (RC=$RC)"
  dep hv:echo function "http=true&http_produces=application/json" \
    "function handle(i){ return {status: 200, body: {status: 404}}; }"
  [ "$RC" = 201 ] || bad "seed hv:echo (RC=$RC)"
  dep hv:away action "http=true&redirects=listed-origins" \
    "function handle(i){ return {status: 303, headers: {Location: 'https://elsewhere.example/landing'}}; }"
  [ "$RC" = 201 ] || bad "seed hv:away (RC=$RC)"
  dep hv:text function "http=true&http_produces=text/plain" \
    "function handle(i){ return {status: 200, headers: {'content-type': 'text/plain'}, body: 'hello there'}; }"
  [ "$RC" = 201 ] || bad "seed hv:text (RC=$RC)"
  dep hv:plain function "" "function invoke(i){ return {shout: 'HI!'}; }"
  [ "$RC" = 201 ] || bad "seed hv:plain (RC=$RC)"
  dep 'hvacc/%7Bid%7D:update' action "http=true&http_produces=text/plain" \
    "function handle(i){ return {status: 200, headers: {'content-type': 'text/plain'}, body: 'ACCESSOR-BODY'}; }"
  [ "$RC" = 201 ] || bad "seed the hvacc accessor (RC=$RC)"

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  TOOLS="$BODY"

  # every HTTP verb's tool declares the envelope; a plain verb's does not
  if printf '%s' "$TOOLS" | jq -e '
      [.result.tools[] | select(.name=="hv__see" or .name=="hv__made" or .name=="hv__gone" or .name=="hv__echo" or .name=="hv__away" or .name=="hv__text")
        | .outputSchema | (.type=="object") and (.required==["status"]) and (.properties.status.type=="integer") and (.properties.location.type=="string")]
      | length == 6 and all' >/dev/null 2>&1; then
    ok "tools/list: each HTTP verb's tool declares {status: integer, location?: string, body?} with status required"
  else
    bad "HTTP verbs' outputSchema is not the envelope: $(printf '%s' "$TOOLS" | jq -c '[.result.tools[] | select(.name|startswith("hv__")) | {name, outputSchema}]')"
  fi
  printf '%s' "$TOOLS" | jq -e '.result.tools[] | select(.name=="hv__see") | .outputSchema.properties.body.properties.id.type == "string"' >/dev/null 2>&1 \
    && ok "the verb's declared output schema is the schema of body" || bad "hv__see's body schema is not the declared output schema"
  # a plain verb keeps whatever output schema it had (the OpenAPI route's), never the envelope
  printf '%s' "$TOOLS" | jq -e '.result.tools[] | select(.name=="hv__plain") | (.outputSchema // {})
      | (.properties.status == null) and ((.required // []) | index("status") | not)' >/dev/null 2>&1 \
    && ok "a plain verb's tool declares no envelope" \
    || bad "hv__plain's outputSchema is the envelope: $(printf '%s' "$TOOLS" | jq -c '.result.tools[] | select(.name=="hv__plain") | .outputSchema')"

  # the #1157 cell: a real granted 303 validates against the schema the tool declared
  call hv__see
  if is_ok && sc_is '{"status":303,"location":"/act/notes/1"}'; then
    ok "a granted 303: a success whose structuredContent is {status: 303, location}"
  else
    bad "granted 303 result: $BODY"
  fi
  validates hv__see && ok "...and it validates against the tool's declared outputSchema" || bad "the 303 result does not validate: $VALIDATION_WHY"
  [[ "$(first_text)" == "the verb answered 303; Location: /act/notes/1"* ]] \
    && ok "...with the Location in the content text too: $(first_text)" || bad "the 303 text is wrong: $(texts)"
  printf '%s' "$BODY" | jq -e '.result._meta["restact/http-response"] | .status == 303 and .location == "/act/notes/1"' >/dev/null 2>&1 \
    && ok "...and in _meta[\"restact/http-response\"], for apps" || bad "_meta carries no status and Location: $(printf '%s' "$BODY" | jq -c '.result._meta')"

  call hv__made
  if is_ok && sc_is '{"status":201,"location":"/act/notes/2"}' && validates hv__made; then
    ok "a 201 with Location against an object output schema: a valid success, {status, location}"
  else
    bad "201 result: $BODY / $VALIDATION_WHY"
  fi
  call hv__gone
  if is_ok && sc_is '{"status":204}' && validates hv__gone; then
    ok "a 204 against an object output schema: a valid success, {status: 204}"
  else
    bad "204 result: $BODY / $VALIDATION_WHY"
  fi

  call hv__echo
  if is_ok && sc_is '{"status":200,"body":{"status":404}}' && validates hv__echo; then
    ok "a 200 whose body says {\"status\": 404} is {status: 200, body: {status: 404}}: the status is the one received"
  else
    bad "status-in-body result: $BODY / $VALIDATION_WHY"
  fi
  call hv__text
  if is_ok && sc_is '{"status":200,"body":"hello there"}' && texts | grep -q 'hello there' && [[ "$(first_text)" == "the verb answered 200"* ]]; then
    ok "a text body is the body member, and follows 'the verb answered 200' in the text"
  else
    bad "text body result: $BODY"
  fi

  call hv__away
  if is_ok && sc_is '{"status":303,"location":"https://elsewhere.example/landing"}'; then
    ok "a cross-origin Location is kept whole in structuredContent"
  else
    bad "cross-origin result: $BODY"
  fi
  [[ "$(first_text)" == "the verb answered 303; Location: https://elsewhere.example/landing (cross-origin; not followed)"* ]] \
    && ok "...and marked (cross-origin; not followed) in the text" || bad "the cross-origin text is wrong: $(texts)"

  call hv__plain
  if is_ok && sc_is '{"shout":"HI!"}' && [ "$(texts)" = '{"shout":"HI!"}' ]; then
    ok "a plain verb's result keeps D8's shape: the body as structuredContent, one text block"
  else
    bad "plain verb result changed: $BODY"
  fi
  printf '%s' "$BODY" | jq -e '(.result._meta // {}) | has("restact/http-response") | not' >/dev/null 2>&1 \
    && ok "...and carries no restact/http-response meta" || bad "a plain verb's result carries http-response meta"

  call call_action '{"route":"hv:see"}'
  is_ok && sc_is '{"status":303,"location":"/act/notes/1"}' \
    && ok "call_action renders the same envelope for an HTTP verb" || bad "call_action on an HTTP verb: $BODY"

  # put_object served by an accessor that answers in plain text: a success that says so
  call put_object '{"path":"hvacc/1","value":{"k":"v"}}'
  if is_ok && sc_is '{"path":"hvacc/1"}' && printf '%s' "$BODY" | jq -e \
      --arg first "Wrote object data to 'hvacc/1' (merged into any existing stored properties)." '
      [.result.content[].text] as $t | ($t | length) == 2 and $t[0] == $first
      and ($t[1] | contains("text/plain") and contains("accessor"))
      and (tojson | contains("ACCESSOR-BODY") | not)' >/dev/null 2>&1; then
    ok "put_object answered by a plain-text accessor: the usual success plus one note"
  else
    bad "put_object answered by a plain-text accessor carries no note: $BODY"
  fi

  mcp_stop
  stop_host
  section_done run_envelope_round
}

# ---- round 2: the verb's own error -----------------------------------------------------------

run_error_round() {
  say "M14 - a 409 is the verb's own tool error carrying the envelope"
  start_host "${HOSTENV[@]}" || { bad "start_host failed to start"; return 0; }
  dep hv:clash action "http=true&http_produces=text/plain" \
    "function handle(i){ return {status: 409, headers: {'content-type': 'text/plain'}, body: 'already exists'}; }"
  [ "$RC" = 201 ] || bad "seed hv:clash (RC=$RC)"
  dep hv:odd action "http=true" "function handle(i){ return {status: 422, headers: {'content-type': 'text/plain'}, body: 'bad shape'}; }"
  [ "$RC" = 400 ] && ok "control: a verb may not answer a type its http_produces omits at deploy" || true
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  TOOLS="$BODY"
  call hv__clash
  if is_err && sc_is '{"status":409,"body":"already exists"}' && [[ "$(first_text)" == "the verb answered 409"* ]] && texts | grep -q 'already exists'; then
    ok "a 409: isError with {status: 409, body: \"already exists\"}, text opening 'the verb answered 409'"
  else
    bad "409 result: $BODY"
  fi
  validates hv__clash && ok "...and the error validates against the declared outputSchema too" || bad "the 409 envelope does not validate: $VALIDATION_WHY"
  mcp_stop
  stop_host
  section_done run_error_round
}

# ---- round 3: provenance, a stub that is not the verb ---------------------------------------

start_stub() {
  python3 -I - "$STUB_PORT" <<'PY' >/dev/null 2>&1 &
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
def verb(name):
    return {"route": "demo:" + name, "verb": {"name": name, "kind": "action",
            "httpVerb": {"requestHeaders": [], "produces": ["application/json"], "redirects": "none"}}}
DOC = json.dumps({"service": {"features": ["data-plane", "verb-http-handler"]},
                  "verbs": [verb("axum400"), verb("proxy502"), verb("own409")]}).encode()
ANS = {
    "/act/demo:axum400": (400, "text/plain; charset=utf-8", b"Failed to parse the request body as JSON"),
    "/act/demo:proxy502": (502, "text/plain", b"Bad Gateway"),
    "/act/demo:own409": (409, "application/json", b'{"why":"taken"}'),
}
class H(BaseHTTPRequestHandler):
    def reply(self, status, ct, body):
        self.send_response(status)
        self.send_header("content-type", ct)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path.startswith("/.well-known/restact"):
            self.reply(200, "application/json", DOC)
        elif self.path.startswith("/healthz"):
            self.reply(200, "text/plain", b"ok")
        else:
            self.reply(404, "text/plain", b"nope")
    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        if n:
            self.rfile.read(n)
        self.reply(*ANS.get(self.path.split("?")[0], (404, "text/plain", b"nope")))
    def log_message(self, *a): pass
HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
  STUB_PID=$!
  for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$STUB_PORT/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
}
stop_stub() {
  [ -n "${STUB_PID:-}" ] || return 0
  kill "$STUB_PID" 2>/dev/null
  wait "$STUB_PID" 2>/dev/null
  STUB_PID=
}
trap 'mcp_stop; force_stop_host; stop_stub' EXIT

run_provenance_round() {
  say "M14 - provenance: only the verb's own error says 'the verb answered'"
  start_stub
  mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$STUB_PORT"
  mcp_req tools/list '{}'
  printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("demo__axum400") != null' >/dev/null 2>&1 \
    || bad "the stub's verbs are not listed: $(printf '%s' "$BODY" | head -c 300)"
  call demo__axum400
  if is_err && texts | grep -q 'HTTP 400' && ! texts | grep -q 'the verb answered'; then
    ok "a non-problem 400 (axum/hyper text/plain, not a type the verb produces) keeps 'HTTP 400'"
  else
    bad "axum-shaped 400: $BODY"
  fi
  call demo__proxy502
  if is_err && texts | grep -q 'HTTP 502' && ! texts | grep -q 'the verb answered'; then
    ok "a stub proxy's 502 keeps 'HTTP 502'"
  else
    bad "proxy 502: $BODY"
  fi
  call demo__own409
  if is_err && [[ "$(first_text)" == "the verb answered 409"* ]]; then
    ok "control: a 409 in a produced type is the verb's own, so the stub does answer as a verb (the cells above are not vacuous)"
  else
    bad "own 409 control: $BODY"
  fi
  mcp_stop
  stop_stub
  section_done run_provenance_round
}

# ---- round 4: the header ceiling ---------------------------------------------------------------

run_ceiling_round() {
  say "M14 - a tool whose header names leave the host's ceiling is annotated 'always 501 on this host'"
  local keep
  keep=$(mktemp -d "${TMPDIR:-/tmp}/m14-ceiling.XXXXXX")
  start_host "${HOSTENV[@]}" RESTACT_DATA_DIR="$keep" RESTACT_VERB_HTTP_REQUEST_HEADERS=x-tenant,accept || { bad "start_host failed to start"; return 0; }
  dep hv:outside action "http=true&request_headers=x-tenant" "function handle(i){ return {status: 200}; }"
  [ "$RC" = 201 ] || bad "seed hv:outside (RC=$RC)"
  dep hv:inside action "http=true&request_headers=accept" "function handle(i){ return {status: 200}; }"
  [ "$RC" = 201 ] || bad "seed hv:inside (RC=$RC)"
  stop_host
  # Restarted without the wider ceiling: the stored verb that names x-tenant now answers 501.
  start_host "${HOSTENV[@]}" RESTACT_DATA_DIR="$keep" || { bad "start_host failed to start"; return 0; }
  local advertised
  advertised=$(curl -fsS "$BASE/.well-known/restact" | jq -c '.service.httpVerbs.requestHeaders')
  printf '%s' "$advertised" | jq -e 'index("x-tenant") == null and index("accept") != null' >/dev/null 2>&1 \
    && ok "control: the restarted host's ceiling lacks x-tenant and keeps accept ($advertised)" || bad "unexpected ceiling: $advertised"
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '[.result.tools[] | select(.name=="hv__outside") | .description] | .[0] | contains("always 501 on this host")' >/dev/null 2>&1; then
    ok "hv__outside (x-tenant is off the ceiling) is annotated 'always 501 on this host'"
  else
    bad "hv__outside is not annotated: $(printf '%s' "$BODY" | jq -c '[.result.tools[] | select(.name|startswith("hv__")) | {name, description}]')"
  fi
  if printf '%s' "$BODY" | jq -e '[.result.tools[] | select(.name=="hv__inside") | .description] | .[0] | (. != null) and (contains("always 501") | not)' >/dev/null 2>&1; then
    ok "hv__inside (accept is on the ceiling) carries no such note"
  else
    bad "hv__inside is annotated or missing"
  fi
  mcp_stop
  stop_host
  rm -rf "$keep"
  section_done run_ceiling_round
}

# ---- round 5: deploy_verb -----------------------------------------------------------------

ALICE=$(mint_sub alice)
meta_of() { curl -gs -H "authorization: Bearer $ALICE" "$BASE/act/$1/meta" | jq -S '.verb'; }

run_deploy_round() {
  say "M14 - deploy_verb: HTTP parameters, runs_as behind verb admin, host warnings, options redeploy"
  start_host "${HOSTENV[@]}" RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }
  for o in hr adv; do
    RC=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/json' -H "authorization: Bearer $ALICE" -d '{"a":"1"}' "$BASE/act/$o")
    [ "$RC" = 201 ] || bad "seed object $o (RC=$RC)"
  done

  # without verb admin: runs_as is not offered and is refused; the HTTP parameters are offered
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE"
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '(.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties) as $p
      | ($p | has("http") and has("request_headers") and has("http_produces") and has("redirects")) and ($p | has("runs_as") | not)' >/dev/null 2>&1; then
    ok "deploy_verb offers http, request_headers, http_produces and redirects, and no runs_as without verb admin"
  else
    bad "deploy_verb schema: $(printf '%s' "$BODY" | jq -c '.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties | keys')"
  fi
  printf '%s' "$BODY" | jq -e '.result.tools[] | select(.name=="deploy_verb") | .description | contains("HTTP") and contains("redirects")' >/dev/null 2>&1 \
    && ok "deploy_verb's description has an HTTP section" || bad "deploy_verb's description names no HTTP section"
  call deploy_verb '{"object":"hr","verb":"x","kind":"action","source":"function handle(i){return {status:200};}","runs_as":"caller"}'
  { printf '%s' "$MCP_ERR" | jq -e '.code == -32602' >/dev/null 2>&1 || is_err; } \
    && ok "runs_as without RESTACT_MCP_ALLOW_VERB_ADMIN is refused" || bad "runs_as without verb admin was accepted: $BODY"
  call deploy_verb '{"object":"hr","verb":"y","kind":"action","source":"function handle(i){return {status:200};}","llm":"allow"}'
  { [ -n "$MCP_ERR" ] || is_err; } && ok "llm stays 'deny' only: llm=allow is refused" || bad "llm=allow was accepted: $BODY"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE" RESTACT_MCP_ALLOW_VERB_ADMIN=1
  mcp_req tools/list '{}'
  printf '%s' "$BODY" | jq -e '.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties.runs_as.enum == ["owner","caller"]' >/dev/null 2>&1 \
    && ok "with verb admin, runs_as takes owner or caller" || bad "runs_as enum is not [owner, caller]"

  # create with the HTTP declaration, through the tool
  call deploy_verb '{"object":"hr","verb":"made","kind":"action","source":"function handle(i){ return {status: 201, headers: {Location: \"/act/hr/1\"}}; }",
                     "http":true,"request_headers":["accept"],"http_produces":["text/plain"],"redirects":"same-origin","runs_as":"caller"}'
  if is_ok && sc_is_created; then
    ok "deploy_verb with http, request_headers, http_produces, redirects and runs_as=caller creates the verb"
  else
    bad "deploy_verb with the HTTP parameters: $BODY"
  fi
  if meta_of hr:made | jq -e '.httpVerb | (.requestHeaders == ["accept"]) and (.redirects == "same-origin") and (.produces | index("text/plain") != null)' >/dev/null 2>&1; then
    ok "the host's meta shows the declaration the tool sent"
  else
    bad "meta does not show the declaration: $(meta_of hr:made | jq -c '.httpVerb')"
  fi

  # an options redeploy keeps the declaration; an explicit argument overrides; http=false drops it
  call deploy_verb '{"object":"hr","verb":"made","kind":"action","source":"function handle(i){ return {status: 201, headers: {Location: \"/act/hr/1\"}}; }","wall_ms":20000}'
  if is_ok && meta_of hr:made | jq -e '.httpVerb | (.requestHeaders == ["accept"]) and (.redirects == "same-origin") and (.produces | index("text/plain") != null)' >/dev/null 2>&1; then
    ok "an options redeploy (wall_ms) keeps the whole declaration"
  else
    bad "the redeploy lost the declaration: $BODY / $(meta_of hr:made | jq -c '.httpVerb')"
  fi
  call deploy_verb '{"object":"hr","verb":"made","kind":"action","source":"function handle(i){ return {status: 201, headers: {Location: \"/act/hr/1\"}}; }","redirects":"none"}'
  if is_ok && meta_of hr:made | jq -e '.httpVerb | (.redirects == "none") and (.requestHeaders == ["accept"])' >/dev/null 2>&1; then
    ok "an explicit redirects=none overrides it and the rest rides over"
  else
    bad "explicit override: $BODY / $(meta_of hr:made | jq -c '.httpVerb')"
  fi
  call deploy_verb '{"object":"hr","verb":"made","kind":"action","source":"function invoke(i){ return {ok: true}; }","http":false}'
  if is_ok && meta_of hr:made | jq -e 'has("httpVerb") | not' >/dev/null 2>&1; then
    ok "http=false drops the declaration"
    if printf '%s' "$BODY" | jq -e '(.result.structuredContent.warnings // []) | any(test("removes the http declaration"))' >/dev/null 2>&1 \
       && texts | grep -qi 'removes the http declaration'; then
      ok "the host's removal warning reaches the text and structuredContent.warnings"
    else
      bad "the host's removal warning was dropped: $BODY"
    fi
  else
    bad "http=false did not drop it: $BODY / $(meta_of hr:made | jq -c '.httpVerb')"
  fi
  call deploy_verb '{"object":"hr","verb":"made","kind":"action","source":"function invoke(i){ return {ok: true}; }","wall_ms":10000}'
  meta_of hr:made | jq -e 'has("httpVerb") | not' >/dev/null 2>&1 \
    && ok "...and it stays dropped on the next redeploy" || bad "the dropped declaration came back"

  # the host's warning joins the bridge's own, in text and structuredContent.warnings
  call deploy_verb '{"object":"adv/{id}","verb":"get","kind":"function","source":"function handle(i){ return {status: 200, headers: {\"content-type\": \"text/plain\"}, body: \"x\"}; }","http":true,"http_produces":["text/plain"]}'
  if is_ok && printf '%s' "$BODY" | jq -e '(.result.structuredContent.warnings // []) | index("accessor-read-boundary") != null' >/dev/null 2>&1; then
    ok "an HTTP accessor deploy: the host's warning is in structuredContent.warnings"
  else
    bad "no host warning in structuredContent: $BODY"
  fi
  texts | grep -qi 'warning' && texts | grep -qi 'accessor' \
    && ok "...and in the text" || bad "the host's warning is not in the text: $(texts)"
  mcp_stop
  stop_host
  section_done run_deploy_round
}

sc_is_created() { printf '%s' "$BODY" | jq -e '.result.structuredContent.created == true' >/dev/null 2>&1; }

# ---- round 6: verify-gated webhook receivers ---------------------------------------------------

SIGNED_ONLY='signed deliveries only'
D22_RULE='clearing verify on a verb that runs as its owner also needs runs_as'
HOOK_SRC='function handle(i){ return {status: 200}; }'

# secret_ref <name> <value> <route>: a reference under the mount, written by alice and bound to the
# route; the value goes in through seal.
secret_ref() {
  local code
  code=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/json' -H "authorization: Bearer $ALICE" -d "$(jq -nc --arg r "$3" '{verifiers: ([{route:$r, owner:"alice"}] | tojson)}')" "$BASE/act/ws/1/secrets/$1")
  [ "$code" = 201 ] || [ "$code" = 200 ] || bad "seed secret reference $1 (HTTP $code)"
  code=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: application/json' -H "authorization: Bearer $ALICE" -d "$(jq -nc --arg v "$2" '{value:$v}')" "$BASE/act/ws/1/secrets/$1:seal")
  [ "$code" = 200 ] || bad "seal secret $1 (HTTP $code)"
}

run_webhook_round() {
  say "M14 - a verify-gated verb is reachable only by a signed delivery: no tool, no recipe, verify=none behind verb admin"
  local sec
  sec=$(mktemp -d "${TMPDIR:-/tmp}/m14-secrets.XXXXXX"); chmod 700 "$sec"
  printf '{}' > "$sec/secrets.json"; chmod 600 "$sec/secrets.json"
  start_host "${HOSTENV[@]}" RESTACT_JWT_SECRET="$SECRET" RESTACT_WEBHOOK_VERIFICATION=on \
    RESTACT_SECRETS_URL="file:$sec/secrets.json" RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' || { rm -rf "$sec"; exit 1; }
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/json' -H "authorization: Bearer $ALICE" -d '{"a":"1"}' "$BASE/act/hv")
  [ "$RC" = 201 ] || bad "seed object hv (RC=$RC)"
  secret_ref hook-key 0123456789abcdef0123456789abcdef hv:hook
  secret_ref short-key 0123abcd hv:short

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE"
  mcp_req tools/list '{}'
  printf '%s' "$BODY" | jq -e '.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties | has("verify") and has("verify_secret")' >/dev/null 2>&1 \
    && ok "deploy_verb offers verify and verify_secret" || bad "deploy_verb's schema lacks verify and verify_secret"
  printf '%s' "$BODY" | jq -e --arg r "$D22_RULE" '.result.tools[] | select(.name=="deploy_verb") | .description | contains($r)' >/dev/null 2>&1 \
    && ok "deploy_verb's description names the D22 rule" || bad "deploy_verb's description lacks: $D22_RULE"

  # The host lists seal to alice, so a missing tool is the bridge's doing.
  if curl -fsS -H "authorization: Bearer $ALICE" "$BASE/.well-known/restact" | jq -e '[.verbs[] | select(.route | endswith(":seal"))] | length == 1' >/dev/null 2>&1 \
     && printf '%s' "$BODY" | jq -e '[.result.tools[].name | select(contains("seal"))] == []' >/dev/null 2>&1; then
    ok "tools/list has no seal"
  else
    bad "a seal tool is listed, or the host lists no seal: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi
  call call_action '{"route":"ws/1/secrets/hook-key:seal","input":{"value":"m14-canary-value-never-sent"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true or .error != null' >/dev/null 2>&1 \
     && printf '%s' "$BODY" | grep -q 'restact call' && ! printf '%s' "$BODY" | grep -q 'm14-canary'; then
    ok "call_action on a mount seal is refused, naming restact call and not the input"
  else
    bad "call_action on a mount seal: $BODY"
  fi

  # A gated verb's `requires` names webhook-verification, so a host that stops advertising it hides the
  # verb from discovery; that is a setup failure here, not a skip.
  curl -fsS "$BASE/.well-known/restact" | jq -e '.service.features | index("webhook-verification") != null' >/dev/null 2>&1 \
    || bad "setup: the host does not advertise webhook-verification"

  call deploy_verb "$(jq -nc --arg s "$HOOK_SRC" '{object:"hv",verb:"hook",kind:"action",source:$s,http:true,verify:"github",verify_secret:"ws/1/secrets/hook-key"}')"
  if is_ok && sc_created_with_reachable; then
    ok "deploy_verb with verify and verify_secret creates the receiver; the result says reachable: \"$SIGNED_ONLY\""
  else
    bad "verify-gated deploy: $BODY"
  fi
  if texts | grep -q 'call_action' || texts | grep -q 'callable as MCP tool'; then
    bad "the deploy result still offers a way to call the verb: $(texts)"
  else
    ok "...and offers no call_action recipe or tool name"
  fi
  curl -gs -H "authorization: Bearer $ALICE" "$BASE/act/hv:hook/meta" | jq -e '.verb.httpVerb.verify == {"scheme":"github"}' >/dev/null 2>&1 \
    && ok "control: the host recorded the gate (discovery names the scheme, never the reference)" || bad "setup: the host's meta shows no verify gate"

  # a plain HTTP verb on the same host is still a tool
  call deploy_verb "$(jq -nc --arg s "$HOOK_SRC" '{object:"hv",verb:"open",kind:"action",source:$s,http:true}')"
  is_ok || bad "seed hv:open: $BODY"
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '[.result.tools[].name] | (index("hv__hook") == null) and (index("hv__open") != null)' >/dev/null 2>&1; then
    ok "tools/list: hv:hook is absent and the plain HTTP verb hv:open is a tool"
  else
    bad "tools/list: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name | select(startswith("hv__"))]')"
  fi

  # call_action and get_verb on the receiver
  call call_action '{"route":"hv:hook"}'
  if { is_err || [ -n "$MCP_ERR" ]; } && { texts | grep -q "$SIGNED_ONLY" || printf '%s' "$MCP_ERR" | grep -q "$SIGNED_ONLY"; }; then
    ok "call_action on the receiver is refused and says '$SIGNED_ONLY'"
  else
    bad "call_action on the receiver: $BODY $MCP_ERR"
  fi
  call get_verb '{"object":"hv","verb":"hook"}'
  if is_ok && printf '%s' "$BODY" | jq -e --arg r "$SIGNED_ONLY" '.result.structuredContent.reachable == $r' >/dev/null 2>&1; then
    ok "get_verb says the receiver is reachable: \"$SIGNED_ONLY\""
  else
    bad "get_verb on the receiver: $BODY"
  fi

  # an options redeploy keeps the gate: the bridge sends neither verify nor verify_secret
  call deploy_verb "$(jq -nc --arg s "$HOOK_SRC" '{object:"hv",verb:"hook",kind:"action",source:$s,wall_ms:20000}')"
  if is_ok && curl -gs -H "authorization: Bearer $ALICE" "$BASE/act/hv:hook/meta" | jq -e '.verb.httpVerb.verify == {"scheme":"github"}' >/dev/null 2>&1; then
    ok "an options redeploy keeps the gate on the host"
  else
    bad "the options redeploy lost or refused the gate: $BODY"
  fi

  # a host D22 refusal comes back as a tool error with the host's detail (the key is too short)
  call deploy_verb "$(jq -nc --arg s "$HOOK_SRC" '{object:"hv",verb:"short",kind:"action",source:$s,http:true,verify:"github",verify_secret:"ws/1/secrets/short-key"}')"
  if is_err && texts | grep -q 'shorter than the 16 bytes'; then
    ok "a host refusal (secret under 16 bytes) is a tool error carrying the host's detail"
  else
    bad "the host's refusal was not passed through: $BODY"
  fi
  curl -gs -o /dev/null -w '%{http_code}' -H "authorization: Bearer $ALICE" "$BASE/act/hv:short/meta" | grep -q 404 \
    && ok "...and nothing was deployed" || bad "the refused verb exists"

  # verify=none without verb admin: refused before anything is sent
  call deploy_verb '{"object":"hv","verb":"bare","kind":"action","source":"function handle(i){ return {status: 200}; }","http":true,"verify":"none"}'
  if { is_err || [ -n "$MCP_ERR" ]; } && { texts | grep -q 'RESTACT_MCP_ALLOW_VERB_ADMIN' || printf '%s' "$MCP_ERR" | grep -q 'RESTACT_MCP_ALLOW_VERB_ADMIN'; } \
    && curl -gs -o /dev/null -w '%{http_code}' -H "authorization: Bearer $ALICE" "$BASE/act/hv:bare/meta" | grep -q 404; then
    ok "verify=none without RESTACT_MCP_ALLOW_VERB_ADMIN is refused, naming it, and deploys nothing"
  else
    bad "verify=none without verb admin: $BODY $MCP_ERR"
  fi
  mcp_stop
  stop_host
  rm -rf "$sec"
  section_done run_webhook_round
}

sc_created_with_reachable() {
  printf '%s' "$BODY" | jq -e --arg r "$SIGNED_ONLY" '.result.structuredContent | .created == true and .reachable == $r' >/dev/null 2>&1
}

# ---- round 7: declared query parameters ----------------------------------------------------

# qmeta <route>: the stored httpVerb of a verb the host holds.
qmeta() { curl -gs "$BASE/act/$1/meta" | jq -S '.verb.httpVerb'; }

run_query_round() {
  say "M14 - declared query parameters: __query on the tool, query on call_action, request_query on deploy_verb (restactd#2206)"
  start_host "${HOSTENV[@]}" || { bad "start_host failed to start"; return 0; }
  local src='function handle(i){ return {status: 200, body: {a: request.query("a"), b: request.queryAll("b")}}; }'
  dep hv:q action "http=true&request_query=a,b&http_produces=application/json" "$src"
  [ "$RC" = 201 ] || bad "seed hv:q (RC=$RC)"
  dep hv:noq action "http=true&http_produces=application/json" "function handle(i){ return {status: 200, body: {}}; }"
  [ "$RC" = 201 ] || bad "seed hv:noq (RC=$RC)"
  dep hv:qc action "http=true&request_query=c" "function handle(i){ return {status: 200}; }"
  [ "$RC" = 201 ] || bad "seed hv:qc (RC=$RC)"
  qmeta hv:qc | jq -e '.requestQuery == ["c"]' >/dev/null 2>&1 || bad "control: hv:qc does not hold requestQuery [c]: $(qmeta hv:qc | jq -c .)"

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '.result.tools[] | select(.name=="hv__q") | .inputSchema.properties.__query
      | (.type == "object") and (.additionalProperties == false) and ((.properties | keys) == ["a","b"])' >/dev/null 2>&1; then
    ok "hv__q's input schema has a __query object naming exactly the declared names"
  else
    bad "hv__q has no __query: $(printf '%s' "$BODY" | jq -c '.result.tools[] | select(.name=="hv__q") | .inputSchema')"
  fi
  if printf '%s' "$BODY" | jq -e '.result.tools[] | select(.name=="hv__noq") | (.inputSchema.properties // {}) | has("__query") | not' >/dev/null 2>&1; then
    ok "hv__noq declares no query names and has no __query"
  else
    bad "hv__noq has a __query: $(printf '%s' "$BODY" | jq -c '.result.tools[] | select(.name=="hv__noq") | .inputSchema')"
  fi
  if printf '%s' "$BODY" | jq -e '.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties.request_query | (.type == "array") and (.items.type == "string")' >/dev/null 2>&1; then
    ok "deploy_verb offers request_query as a list of strings"
  else
    bad "deploy_verb has no request_query: $(printf '%s' "$BODY" | jq -c '.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties | keys')"
  fi

  call hv__q '{"__query":{"a":"1","b":["x","y"]}}'
  if is_ok && sc_is '{"status":200,"body":{"a":"1","b":["x","y"]}}'; then
    ok "hv__q: the declared names reach the verb through request.query and request.queryAll"
  else
    bad "hv__q with __query: $BODY"
  fi
  call hv__q '{"__query":{"zz":"1"}}'
  { [ -n "$MCP_ERR" ] || is_err; } && ok "hv__q: an undeclared name is refused" || bad "an undeclared __query name was accepted: $BODY"
  call hv__q '{"__query":{"access_token":"t"}}'
  { [ -n "$MCP_ERR" ] || is_err; } && ok "hv__q: access_token is refused" || bad "access_token in __query was accepted: $BODY"

  call call_action '{"route":"hv:q","query":{"a":"2"}}'
  if is_ok && sc_is '{"status":200,"body":{"a":"2","b":[]}}'; then
    ok "call_action takes the same names in query"
  else
    bad "call_action with query: $BODY"
  fi
  call call_action '{"route":"hv:q","query":{"zz":"1"}}'
  { [ -n "$MCP_ERR" ] || is_err; } && ok "call_action: an undeclared name is refused" || bad "an undeclared call_action query name was accepted: $BODY"

  call deploy_verb '{"object":"hv","verb":"qd","kind":"action","source":"function handle(i){ return {status: 200}; }","request_query":["c"]}'
  { [ -n "$MCP_ERR" ] || is_err; } && ok "deploy_verb: request_query without http is refused" || bad "request_query without http was accepted: $BODY"
  call deploy_verb '{"object":"hv","verb":"qd","kind":"action","source":"function handle(i){ return {status: 200}; }","http":true,"request_query":["c"]}'
  if is_ok && qmeta hv:qd | jq -e '.requestQuery == ["c"]' >/dev/null 2>&1; then
    ok "deploy_verb with http and request_query: the host's meta shows requestQuery"
  else
    bad "deploy_verb with request_query: $BODY / $(qmeta hv:qd | jq -c .)"
  fi
  call deploy_verb '{"object":"hv","verb":"qd","kind":"action","source":"function handle(i){ return {status: 200}; }","wall_ms":20000}'
  if is_ok && qmeta hv:qd | jq -e '.requestQuery == ["c"]' >/dev/null 2>&1; then
    ok "an options redeploy keeps requestQuery"
  else
    bad "the redeploy lost requestQuery: $BODY / $(qmeta hv:qd | jq -c .)"
  fi
  call deploy_verb '{"object":"hv","verb":"qc","kind":"action","source":"function handle(i){ return {status: 200}; }","request_query":[]}'
  if is_ok && qmeta hv:qc | jq -e '(.requestQuery // []) == []' >/dev/null 2>&1; then
    ok "an empty request_query clears the declaration"
  else
    bad "request_query [] did not clear it: $BODY / $(qmeta hv:qc | jq -c .)"
  fi
  mcp_stop
  stop_host
  section_done run_query_round
}

run_envelope_round
run_error_round
run_provenance_round
run_ceiling_round
run_deploy_round
run_webhook_round
run_query_round

MCP_SECTIONS="run_envelope_round run_error_round run_provenance_round run_ceiling_round run_deploy_round run_webhook_round run_query_round"
MCP_EXPECT_ROWS=65
summary
