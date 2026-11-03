#!/usr/bin/env bash
# M0 — bridge core. Discovery → tools/list, invoke → tools/call, RFC 9457 problems → MCP tool
# errors. Needs the restactd build + js-runner (repo root).
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner

# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT; the old
# the old by-binary-path kill took out every host/bridge on the machine.
test_host_kill_port
test_host_preflight

WIZ_JWT=$(mint '{"sub":"wiz","exp":9999999999}')

GREET_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  var who = (body && body.name) || "world";
  return { greeting: "hello " + who };
}'

run_anonymous_round() {
  say "M0 — anonymous host: discovery, invoke, action side effect, problem mapping"

  start_host || exit 1

  # -- seed two JS verbs + one that throws (for the problem-mapping assertion below) ----------

  deploy_js "demo:greet" function "" "" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet (201)"; else bad "seed demo:greet ($RC): $BODY"; fi

  # demo:record is an ACTION bound to object "demo" (collection binding, ADR-0023's addressing
  # rules). `obj.set` is a one-liner in the JS runner idiom (authoring-verbs.md), so the "side
  # effect visible via curl" path is the robust choice here, not the marker-only fallback: it
  # exercises the object-capable-verb + data-plane read path in the same suite.
  deploy_js "demo:record" action "" "" \
    'function invoke(input) {
      obj.set("recorded", "true");
      return { did: "record" };
    }'
  if [ "$RC" = 201 ]; then ok "seed demo:record (201)"; else bad "seed demo:record ($RC): $BODY"; fi

  deploy_js "demo:boom" function "" "" \
    'function invoke() { throw new Error("boom"); }'
  if [ "$RC" = 201 ]; then ok "seed demo:boom (201)"; else bad "seed demo:boom ($RC): $BODY"; fi

  # -- initialize handshake ---------------------------------------------------------------------

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  if [ "$(printf '%s' "$BODY" | jq -r '.result.serverInfo.name // ""')" = "restact-mcp" ]; then
    ok "initialize: serverInfo.name == restact-mcp"
  else
    bad "initialize serverInfo ($BODY)"
  fi
  if [ "$(printf '%s' "$BODY" | jq -r '.result.capabilities.tools.listChanged // ""')" = "true" ]; then
    ok "initialize: capabilities.tools.listChanged == true"
  else
    bad "initialize capabilities ($BODY)"
  fi

  # -- discovery: tools/list ---------------------------------------------------------------------

  mcp_req tools/list '{}'
  local count
  count=$(printf '%s' "$BODY" | jq '.result.tools | length' 2>/dev/null)
  if [ -n "$count" ] && [ "$count" -ge 2 ] 2>/dev/null; then
    ok "tools/list: at least 2 tools ($count)"
  else
    bad "tools/list count (${count:-<none>}): $BODY"
  fi
  if printf '%s' "$BODY" | jq -e \
      '([.result.tools[].name] | index("demo__greet")) != null and ([.result.tools[].name] | index("demo__record")) != null' \
      >/dev/null 2>&1; then
    ok "tools/list: names include demo__greet and demo__record (: -> __ encoding)"
  else
    bad "tools/list names missing demo__greet/demo__record: $BODY"
  fi

  local greet_desc
  greet_desc=$(printf '%s' "$BODY" | jq -r '.result.tools[] | select(.name=="demo__greet") | .description')
  if printf '%s' "$greet_desc" | grep -q "function" && printf '%s' "$greet_desc" | grep -q "demo:greet"; then
    ok "demo__greet description mentions its kind (function) and route (demo:greet)"
  else
    bad "demo__greet description ($greet_desc)"
  fi

  # -- invoke: tools/call on a function -----------------------------------------------------------

  mcp_req tools/call '{"name":"demo__greet","arguments":{"name":"forge"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "hello forge"; then
    ok "tools/call demo__greet: content has 'hello forge', isError not true"
  else
    bad "tools/call demo__greet ($BODY)"
  fi

  # -- invoke: tools/call on an action, then verify the side effect + method taxonomy over curl --

  mcp_req tools/call '{"name":"demo__record","arguments":{}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "tools/call demo__record: isError not true"
  else
    bad "tools/call demo__record ($BODY)"
  fi

  req GET "$BASE/v1/demo"
  if is_2xx && printf '%s' "$BODY" | grep -q '"recorded":"true"'; then
    ok "action side effect visible via curl GET /v1/demo"
  else
    bad "GET /v1/demo after record ($RC): $BODY"
  fi

  req GET "$BASE/v1/demo:record"
  if [ "$RC" = 405 ]; then
    ok "GET on an action is 405 (taxonomy mismatch)"
  else
    bad "GET demo:record should 405, got $RC"
  fi

  # -- unknown tool -> JSON-RPC error, not a crash -------------------------------------------------

  mcp_req tools/call '{"name":"no_such_tool","arguments":{}}'
  if [ -n "$MCP_ERR" ]; then
    ok "tools/call unknown tool -> JSON-RPC error"
  else
    bad "unknown tool should error: $BODY"
  fi

  # -- RFC 9457 problem -> MCP tool error (isError, not a JSON-RPC-level error) --------------------

  # Assert on the mapped problem structure, not a substring of the JS exception message: the
  # JS runtime guarantees "boom" appears in the response regardless of whether the bridge
  # correctly mapped the RFC 9457 problem, so a `grep -q boom` would pass even if the bridge
  # dropped status/restact_code entirely. Require isError plus a genuine problem signal
  # (an HTTP status >= 400 in structuredContent, or a restact_code) instead.
  mcp_req tools/call '{"name":"demo__boom","arguments":{}}'
  if printf '%s' "$BODY" | jq -e \
      '.result.isError == true and ((.result.structuredContent.status? >= 400) or (.result.structuredContent.restact_code? != null))' \
      >/dev/null 2>&1; then
    ok "tools/call demo__boom: isError true, problem detail surfaced"
  else
    bad "tools/call demo__boom problem mapping ($BODY)"
  fi

  mcp_stop
  stop_host
}

run_auth_round() {
  say "M0 — authenticated host: owner execute succeeds, anonymous denied (401), bridge stays up"

  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1

  # This host signs tokens, so it defaults to strict object binding (restact#282): a verb deploys only
  # onto an existing object its subject owns. wiz creates the demo object first.
  req PUT "$BASE/v1/demo" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create demo object as wiz ($RC): $BODY"
  deploy_js "demo:greet" function "" "$WIZ_JWT" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet as wiz (201)"; else bad "seed demo:greet as wiz ($RC): $BODY"; fi

  # Default verb policy is execute:public (http-api.md), which admits anonymous callers even
  # under RESTACT_JWT_SECRET — restrict execute to the deploying subject so the anonymous-denied
  # assertion below actually exercises the 401 path (ADR-0017: 401 for the anonymous principal,
  # 403 for an authenticated-but-non-matching one).
  req PUT "$BASE/v1/demo:greet/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
  if is_2xx; then
    ok "restrict demo:greet execute to sub:wiz ($RC)"
  else
    bad "PUT demo:greet/policy ($RC): $BODY"
  fi

  # A verb the anonymous caller may READ but not EXECUTE is listed to it (ADR-0139), and calling its
  # own dynamic tool must still reach the host's execute gate: the 401 comes from the host.
  deploy_js "demo:peek" function "" "$WIZ_JWT" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:peek as wiz (201)"; else bad "seed demo:peek as wiz ($RC): $BODY"; fi
  req PUT "$BASE/v1/demo:peek/policy" '{"read":"public","execute":"sub:wiz"}' "$WIZ_JWT"
  if is_2xx; then ok "demo:peek: read public, execute sub:wiz ($RC)"; else bad "PUT demo:peek/policy ($RC): $BODY"; fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$WIZ_JWT"
  mcp_req tools/call '{"name":"demo__greet","arguments":{"name":"forge"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "hello forge"; then
    ok "tools/call demo__greet as wiz (owner bearer) succeeds"
  else
    bad "tools/call demo__greet as wiz ($BODY)"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  # ADR-0139: the host lists a verb only to a caller who may read or invoke it, so the anonymous
  # caller has no demo__greet tool to call. invoke_verb with the route reaches the host's own
  # execute gate, which answers 401 (a listing never says "not deployed" for a hidden verb).
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:greet","input":{"name":"forge"}}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -qiE '401|unauthorized'; then
    ok "invoke_verb demo:greet anonymous: isError true, mentions 401/unauthorized"
  else
    bad "invoke_verb demo:greet anonymous should be denied ($BODY)"
  fi

  mcp_req tools/call '{"name":"demo__peek","arguments":{"name":"forge"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -qiE '401|unauthorized'; then
    ok "tools/call demo__peek anonymous (listed, not executable): the host's 401"
  else
    bad "tools/call demo__peek anonymous should get the host's 401 ($BODY)"
  fi

  # ADR-0139: a caller who may neither read nor invoke a verb does not see its tool.
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("demo__greet") == null' >/dev/null 2>&1; then
    ok "tools/list as anonymous omits demo__greet (a non-viewer is not listed the verb)"
  else
    bad "tools/list as anonymous should omit demo__greet ($BODY)"
  fi

  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '(.result.tools | length) >= 1' >/dev/null 2>&1; then
    ok "bridge still answers tools/list after a denied call (stays alive)"
  else
    bad "tools/list after denial ($BODY)"
  fi

  mcp_stop
  stop_host
}

run_anonymous_round
run_auth_round

summary
