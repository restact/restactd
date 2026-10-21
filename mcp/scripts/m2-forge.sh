#!/usr/bin/env bash
# M2 — the forge. Built-in `deploy_verb`/`delete_verb` MCP tools bridging the host's management
# plane (`POST /v1/modules` for a brand-new route, `PUT /v1/{route}/code` to redeploy an existing
# one, `DELETE /v1/{route}/code`), plus `notifications/tools/list_changed` firing on the SAME
# session so a forged verb is usable without the client guessing to re-list. `RESTACT_MCP_ALLOW_DEPLOY`
# gates both tools out of discovery AND out of the call layer. This suite deploys JS verbs, so
# (unlike m1-resources.sh) it requires the js-runner, same as m0-bridge.sh.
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

# -- JS verb sources (same "parse input, fall back to {}" idiom as m0-bridge.sh's GREET_JS) -------

SHOUT_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  var who = (body && body.name) || "world";
  return { shout: (who + "!").toUpperCase() };
}'

# A deliberately DIFFERENT response shape from SHOUT_JS, so a post-redeploy call can only match
# this one (proves the PUT path actually replaced the code, not that the old verb was still live).
SHOUT_JS_V2='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  var who = (body && body.name) || "world";
  return { shout: "REDEPLOYED-" + who };
}'

# Syntactically invalid JS — verified empirically against the real host (see report) that this
# is rejected at deploy time (422 invalid-source), not merely at first invoke.
BROKEN_JS='function invoke( { return'

run_gated_round() {
  say "M2 — RESTACT_MCP_ALLOW_DEPLOY=false: deploy_verb/delete_verb hidden from discovery AND rejected at the call layer"

  start_host || exit 1

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY=false

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("deploy_verb")) == null
      and ([.result.tools[].name] | index("delete_verb")) == null
    ' >/dev/null 2>&1; then
    ok "tools/list: deploy_verb/delete_verb both absent when deploy is disallowed"
  else
    bad "tools/list should hide deploy_verb/delete_verb ($BODY)"
  fi

  # Discovery hiding a tool is not by itself proof the call path is guarded too — a client that
  # cached an older tools/list (or just guesses the name) must still be rejected, so this asserts
  # the call layer independently of the list-omission above.
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"nope","kind":"function","source":"function invoke(){ return {}; }"}}'
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32602' >/dev/null 2>&1; then
    ok "tools/call deploy_verb while disallowed: JSON-RPC -32602 (invalid params), not a tool error"
  else
    bad "tools/call deploy_verb while disallowed should be -32602 ($MCP_ERR / $BODY)"
  fi

  mcp_stop
  stop_host
}

run_forge_loop_round() {
  say "M2 — the forge loop: deploy, notification, list, call, redeploy, broken source, delete, notification"

  start_host || exit 1

  # One coproc session spans the whole loop — the mid-session notification observation
  # (deploy -> list_changed -> the SAME session sees the new tool) is the point of the design.
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # -- tools/list: deploy_verb/delete_verb present with a REAL object schema ---------------------
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("delete_verb")) != null
      and ((.result.tools[] | select(.name=="deploy_verb").inputSchema) as $s
        | ($s.type == "object")
        and ($s.additionalProperties == false)
        and (["object","verb","kind","source"] - $s.required | length == 0))
    ' >/dev/null 2>&1; then
    ok "tools/list: deploy_verb has a real object schema (required object/verb/kind/source, additionalProperties false); delete_verb present"
  else
    bad "tools/list deploy_verb/delete_verb schema check failed: $BODY"
  fi

  # -- deploy_verb a NEW JS function (new route -> POST /v1/modules under the hood) ---------------
  mcp_req tools/call "$(jq -nc --arg src "$SHOUT_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "demo:shout" && printf '%s' "$BODY" | grep -q "demo__shout"; then
    ok "deploy_verb demo:shout (new route): success, result names the route and the new tool demo__shout"
  else
    bad "deploy_verb demo:shout ($BODY)"
  fi

  # -- list_changed observed on the SAME session, without the client polling for it ----------------
  if mcp_wait_notification notifications/tools/list_changed; then
    ok "notifications/tools/list_changed observed on the same session after deploy_verb"
  else
    bad "no list_changed notification after deploy_verb"
  fi

  # -- the forged tool is in the palette -------------------------------------------------------------
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '([.result.tools[].name] | index("demo__shout")) != null' >/dev/null 2>&1; then
    ok "demo__shout appears in tools/list after deploy"
  else
    bad "demo__shout missing from tools/list after deploy ($BODY)"
  fi

  # -- the forged tool actually runs -----------------------------------------------------------------
  mcp_req tools/call '{"name":"demo__shout","arguments":{"name":"forge"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "FORGE!"; then
    ok "tools/call demo__shout: forged tool runs (content has FORGE!)"
  else
    bad "tools/call demo__shout ($BODY)"
  fi

  # -- redeploy the SAME route with modified source (existing route -> PUT .../code) ----------------
  #
  # This redeploy also fires its own list_changed, which lands in NOTIFS below but is never
  # asserted on by name — the deploy-round and delete-round waits are the only ones this suite
  # checks, and clearing NOTIFS before delete_verb (see WHY comment there) discards this entry
  # along with the original deploy's, so it's intentionally left unasserted rather than silently
  # matched by a later wait.
  mcp_req tools/call "$(jq -nc --arg src "$SHOUT_JS_V2" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "deploy_verb demo:shout again (existing route -> PUT path): success"
  else
    bad "redeploy demo:shout ($BODY)"
  fi

  mcp_req tools/call '{"name":"demo__shout","arguments":{"name":"forge"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "REDEPLOYED-forge"; then
    ok "tools/call demo__shout after redeploy: NEW behavior (REDEPLOYED-forge), proving PUT actually replaced the code"
  else
    bad "tools/call demo__shout after redeploy ($BODY)"
  fi

  # -- deploy_verb with intentionally broken JS source -> tool error, not a protocol error -----------
  #
  # Empirical finding (delegated in the brief, verified with curl against a real host — see
  # report): POST /v1/modules with unparseable JS is rejected at DEPLOY time, `422` with
  # `restact_code: invalid-source`, not merely at first invoke. The bridge maps host problems to
  # MCP tool errors (M0's "problems become tool errors" posture, DESIGN.md), so this must surface
  # as `isError: true` carrying that detail, not a JSON-RPC-level error.
  mcp_req tools/call "$(jq -nc --arg src "$BROKEN_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"broken", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true
      and ((.result.structuredContent.status? == 422) or (.result.structuredContent.restact_code? == "invalid-source"))
    ' >/dev/null 2>&1; then
    ok "deploy_verb with broken JS source: tool error, 422/invalid-source surfaced"
  else
    bad "deploy_verb broken JS source ($BODY)"
  fi

  # -- bridge session survives a deploy failure -------------------------------------------------------
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ]; then
    ok "bridge still answers tools/list after the broken-JS deploy error (stays alive)"
  else
    bad "tools/list after broken-JS deploy error ($BODY)"
  fi

  # -- delete_verb removes the route, and fires its own list_changed ------------------------------------
  #
  # WHY clear NOTIFS here: mcp_wait_notification (lib.sh) scans the whole session-lifetime NOTIFS
  # array and never consumes a match — it only resets in mcp_start, which runs once per round, not
  # once per wait. By this point NOTIFS already holds the deploy round's list_changed (asserted
  # above) plus the redeploy's list_changed (deliberately unasserted, see the comment above the
  # redeploy call). Without clearing, the delete-round's `mcp_wait_notification
  # notifications/tools/list_changed` below would match one of those stale entries and return 0
  # immediately, making the assert structurally unable to fail even if the merged bridge never
  # emits list_changed on delete. Clearing BEFORE the delete_verb request (not after) matters:
  # mcp_req stashes any notification that arrives while it's waiting for the delete_verb response
  # into NOTIFS, so if delete's own list_changed happens to arrive interleaved with that response
  # (as deploy's did above), clearing after the request would throw away the very notification the
  # wait needs. Clearing here keeps only notifications from the delete request onward.
  #
  # NOTIFS is declared in lib.sh and read there too (mcp_wait_notification, mcp_req); a per-file
  # static-analysis pass on this script alone can't see that use, hence the disable below (same
  # rationale as lib.sh's own MCP_ERR disables).
  # shellcheck disable=SC2034
  NOTIFS=()

  mcp_req tools/call '{"name":"delete_verb","arguments":{"object":"demo","verb":"shout"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "delete_verb demo:shout: success"
  else
    bad "delete_verb demo:shout ($BODY)"
  fi

  if mcp_wait_notification notifications/tools/list_changed; then
    ok "notifications/tools/list_changed observed on the same session after delete_verb"
  else
    bad "no list_changed notification after delete_verb"
  fi

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '([.result.tools[].name] | index("demo__shout")) == null' >/dev/null 2>&1; then
    ok "demo__shout gone from tools/list after delete_verb"
  else
    bad "demo__shout still in tools/list after delete ($BODY)"
  fi

  # -- calling the deleted tool errors either way the merged bridge might legitimately do it -----------
  #
  # WHY accept both shapes: DESIGN.md's "Catalog refresh policy" says a tools/call whose name
  # isn't in the current catalog gets ONE refresh-and-retry before failing — demo__shout WAS in
  # the catalog built by the tools/list two lines up, so this call's refresh-retry will rebuild
  # the catalog, find the route gone, and the name simply won't resolve: that is a bridge-side
  # lookup failure (JSON-RPC error, unknown tool — M0's convention, see m0-bridge.sh's "unknown
  # tool" assertion), never reaching the host at all. But the spec-honest alternative is also
  # legitimate: if the merged bridge instead always forwards to the last-resolved route and lets
  # the host answer, DELETE already removed the code, so the host's own 404 (restact_code
  # not-found, verified empirically against the real host above) comes back as an MCP tool error
  # the same way the broken-JS case above does. Both are "the bridge correctly reports the verb
  # is gone"; this suite doesn't lock in which layer catches it, since that's an implementation
  # choice the brief explicitly left to the merged src track.
  mcp_req tools/call '{"name":"demo__shout","arguments":{"name":"forge"}}'
  if [ -n "$MCP_ERR" ] || printf '%s' "$BODY" | jq -e '
      .result.isError == true
      and ((.result.structuredContent.status? == 404) or (.result.structuredContent.restact_code? == "not-found"))
    ' >/dev/null 2>&1; then
    ok "tools/call demo__shout after delete: errors (JSON-RPC unknown-tool after refresh-retry, or a tool error carrying the host's 404)"
  else
    bad "tools/call demo__shout after delete should error one way or the other ($MCP_ERR / $BODY)"
  fi

  mcp_stop
  stop_host
}

run_gated_round
run_forge_loop_round

summary
