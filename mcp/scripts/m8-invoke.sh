#!/usr/bin/env bash
# M8 — the static generic invoker. Built-in `invoke_verb` MCP tool: invoke ANY verb by its raw
# REST:ACT route (function -> GET, action -> POST), kind resolved from the host's discovery
# document with a one-shot re-discovery when the route isn't in the bridge's catalog yet. The
# tool exists because the bridge cannot control CLIENT-side tool-list caching: an MCP client
# that snapshots tools/list at connect time never surfaces a dynamic tool registered after
# deploy_verb, however promptly the bridge emits notifications/tools/list_changed (a
# downstream M4 field failure — see DESIGN.md's M8 section). This suite deploys JS verbs, so
# (like m2-forge.sh) it requires the js-runner.
set -u
cd "$(dirname "$0")/.." || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. scripts/lib.sh

require_jq
require_host_bin
require_js_runner

# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT; the old
# the old by-binary-path kill took out every host/bridge on the machine.
test_host_kill_port
test_host_preflight

# -- JS verb sources (same "parse input, fall back to {}" idiom as m2-forge.sh) ------------------

SHOUT_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  var who = (body && body.name) || "world";
  return { shout: (who + "!").toUpperCase() };
}'

# An ACTION with an observable result shape — if the bridge wrongly invoked an action route
# with GET, the host itself would refuse the method, so a plain success here IS the
# method-mapping assertion.
SAVE_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  return { saved: true, note: (body && body.note) || "" };
}'

# Deployed OUT-OF-BAND (raw curl, not through this MCP session) so the bridge's catalog has
# never seen the route when invoke_verb names it — the refresh-on-unknown-route path.
TALLY_JS='function invoke(input) {
  return { tally: 42 };
}'

# Deploys fine (the host does no entry-point validation at deploy time — SPEC-GAPS (e)) but
# fails at CALL time: the host's problem response must ride through invoke_verb verbatim as a
# tool error, exactly as it would through the route's own dynamic tool.
NO_ENTRY_JS='function notInvoke() { return {}; }'

run_invoke_loop_round() {
  say "M8 — invoke_verb: static schema, deploy-then-invoke without a re-list, out-of-band routes, action POST, unknown route, problem passthrough"

  start_host || exit 1

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # -- tools/list: invoke_verb present with a REAL schema, before anything is deployed -----------
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="invoke_verb").inputSchema) as $s
      | ($s.type == "object")
      and ($s.additionalProperties == false)
      and ($s.required == ["route"])
      and ($s.properties | has("route") and has("input"))
    ' >/dev/null 2>&1; then
    ok "tools/list: invoke_verb has a real object schema (required [route], optional input, additionalProperties false)"
  else
    bad "tools/list invoke_verb schema check failed: $BODY"
  fi

  # -- deploy demo:shout via MCP; the success text must hand the agent the invoke_verb recipe ----
  mcp_req tools/call "$(jq -nc --arg src "$SHOUT_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "invoke_verb"; then
    ok "deploy_verb success text names invoke_verb as the immediate-call path for cached-tool-list clients"
  else
    bad "deploy_verb success should name invoke_verb ($BODY)"
  fi

  # -- the M4-field-failure scenario, fixed: call the fresh verb with NO tools/list re-list ------
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:shout","input":{"name":"forge"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.shout == "FORGE!"
    ' >/dev/null 2>&1; then
    ok "invoke_verb demo:shout right after deploy, no re-list: runs (structuredContent.shout FORGE!)"
  else
    bad "invoke_verb demo:shout after deploy ($MCP_ERR / $BODY)"
  fi

  # -- a route deployed OUT-OF-BAND (curl, not this session): refresh-on-unknown-route ------------
  deploy_js "demo:tally" function "" "" "$TALLY_JS"
  if is_2xx; then
    ok "seed: demo:tally deployed out-of-band via curl (bridge session has never seen it)"
  else
    bad "curl deploy of demo:tally failed (RC=$RC BODY=$BODY)"
  fi
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:tally"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.tally == 42
    ' >/dev/null 2>&1; then
    ok "invoke_verb demo:tally (unknown to the bridge until now): re-discovers and runs"
  else
    bad "invoke_verb demo:tally ($MCP_ERR / $BODY)"
  fi

  # -- an ACTION route goes out as POST (the host would refuse the wrong method) ------------------
  deploy_js "demo:save" action "" "" "$SAVE_JS"
  is_2xx || bad "curl deploy of demo:save failed (RC=$RC BODY=$BODY)"
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:save","input":{"note":"hi"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.saved == true
      and .result.structuredContent.note == "hi"
    ' >/dev/null 2>&1; then
    ok "invoke_verb demo:save (action): POST method mapping, input passthrough"
  else
    bad "invoke_verb demo:save ($MCP_ERR / $BODY)"
  fi

  # -- an unknown route is a clean JSON-RPC invalid-params naming the route ----------------------
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:missing"}}'
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32602 and (.message | contains("demo:missing"))' >/dev/null 2>&1; then
    ok "invoke_verb demo:missing: -32602 invalid params naming the route (never a blind guessed-method call)"
  else
    bad "invoke_verb demo:missing should be -32602 naming the route ($MCP_ERR / $BODY)"
  fi

  # -- a host problem rides through as a tool error with its status, same as a dynamic tool ------
  deploy_js "demo:noEntry" function "" "" "$NO_ENTRY_JS"
  is_2xx || bad "curl deploy of demo:noEntry failed (RC=$RC BODY=$BODY)"
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:noEntry"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true and (.result.structuredContent.status? == 422)
    ' >/dev/null 2>&1; then
    ok "invoke_verb demo:noEntry: host 422 problem becomes a tool error carrying the status (bridge stays healthy)"
  else
    bad "invoke_verb demo:noEntry should be a 422 tool error ($MCP_ERR / $BODY)"
  fi

  mcp_stop
  stop_host
}

run_gated_bridge_round() {
  say "M8 — deploy/data-write gates must NOT touch invoke_verb: still listed, still callable"

  start_host || exit 1

  # Seed before the bridge starts — this round's bridge has no deploy tools at all.
  deploy_js "demo:shout" function "" "" "$SHOUT_JS"
  is_2xx || bad "curl seed of demo:shout failed (RC=$RC BODY=$BODY)"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY=false RESTACT_MCP_ALLOW_DATA_WRITES=false

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("invoke_verb")) != null
      and ([.result.tools[].name] | index("deploy_verb")) == null
    ' >/dev/null 2>&1; then
    ok "tools/list: invoke_verb present while deploy_verb is gated out"
  else
    bad "invoke_verb should stay listed under both gates ($BODY)"
  fi

  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:shout","input":{"name":"gated"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.shout == "GATED!"
    ' >/dev/null 2>&1; then
    ok "invoke_verb still invokes under RESTACT_MCP_ALLOW_DEPLOY=false + RESTACT_MCP_ALLOW_DATA_WRITES=false"
  else
    bad "invoke_verb under both gates ($MCP_ERR / $BODY)"
  fi

  mcp_stop
  stop_host
}

run_invoke_loop_round
run_gated_bridge_round

summary
