#!/usr/bin/env bash
# M6 — the MCP bridge resolves its OpenAPI enrichment document FROM THE SERVER ITSELF
# (ADR-0054), instead of relying solely on an operator-supplied RESTACT_MCP_OPENAPI file/URL (M5).
# `openapi::resolve`'s per-host chain — env override > discovery-advertised `service.openapi` >
# conventional probe (`<base>/openapi.json` then `.yaml`) > none — means a plain
# `RESTACT_MCP_HOST_URL="$BASE"` bridge with NO RESTACT_MCP_OPENAPI configured now gets real
# per-verb schemas anyway, sourced from the reference host's own generated `GET /openapi.json`
# (which it serves unconditionally; `host/src/openapi_doc.rs`). This suite asserts three things
# the unit tests (`cli/src/mcp/openapi.rs`, synthetic discovery docs + a mock HTTP server) can't:
# against a REAL reference host, (1) the no-RESTACT_MCP_OPENAPI case really does enrich from the
# advertised doc, (2) an env override still wins when both are available, and (3) a bridge
# started while the host is down degrades gracefully and then picks up the document on its own,
# lazily, the moment the host comes up and a client calls tools/list again — no restart needed.
#
# Distinguishing "enriched" from "not enriched" here is subtler than in m5-affordances.sh:
# the reference host's OWN generated /openapi.json deliberately uses PERMISSIVE per-verb
# schemas for every route (ADR-0054's known, separately-tracked gap — see openapi_doc.rs's
# module doc), so an enriched tool's inputSchema can look identical in SHAPE to the bridge's
# own unenriched fallback (`{"type":"object","additionalProperties":true}`). The reliable
# signal is `outputSchema`: `tools::build_catalog` only ever sets it when SOME document (host-
# generated or operator-supplied) described a 200 response for that route at all — the
# unenriched fallback has no `outputSchema` key whatsoever (see tools.rs's
# `discovered_route_falls_back_to_permissive_schema_when_lookup_misses` unit test). So round 1
# below asserts `outputSchema != null` rather than a non-permissive shape. Round 2 (env
# override) uses the SAME `fixtures/m5.openapi.yaml` fixture m5-affordances.sh already
# relies on, whose demo:greet DOES have a non-permissive inputSchema (a real `name: string`
# property) — a shape the host's own generated document could never produce, so seeing it
# proves the env doc won, not the advertised one.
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

FIXTURE="fixtures/m5.openapi.yaml"

# Same idiom as m5-affordances.sh's GREET_JS (self-contained per suite, not shared — see this
# workspace's convention of each milestone script inlining its own fixture sources): a function
# whose input the fixture above describes with a real `name`/`options` shape.
GREET_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  var who = (body && body.name) || "world";
  var loud = !!(body && body.options && body.options.loud);
  var g = "hello " + who;
  return { greeting: loud ? g.toUpperCase() : g };
}'

run_suite() {
  say "M6 — the bridge resolves its OpenAPI enrichment doc from the server itself (ADR-0054)"

  ### Round 1 — no RESTACT_MCP_OPENAPI at all: enrichment sourced from the host's own
  ### discovery-advertised /openapi.json ######################################################

  start_host || exit 1
  deploy_js "demo:greet" function "" "" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet (201)"; else bad "seed demo:greet ($RC): $BODY"; fi

  # Sanity check this whole suite rests on: the reference host really does advertise
  # service.openapi + the openapi-document feature token, and really does serve /openapi.json.
  req GET "$BASE/.well-known/restact"
  if [ "$RC" = 200 ] && printf '%s' "$BODY" | jq -e '
      .service.openapi == "/openapi.json"
      and (.service.features | index("openapi-document") != null)
    ' >/dev/null 2>&1; then
    ok "sanity: host discovery advertises service.openapi=/openapi.json + the openapi-document feature"
  else
    bad "sanity: host discovery is missing service.openapi/openapi-document ($BODY)"
  fi
  req GET "$BASE/openapi.json"
  if [ "$RC" = 200 ]; then
    ok "sanity: GET /openapi.json serves the live document (200)"
  else
    bad "sanity: GET /openapi.json should serve 200 ($RC)"
  fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  mcp_req tools/list '{}'
  # 1. demo__greet carries an outputSchema even though NO RESTACT_MCP_OPENAPI is configured —
  # the only source that could have produced one is the host's own discovery-advertised
  # /openapi.json (see the module doc for why outputSchema-present, not schema shape, is the
  # reliable enriched/unenriched signal here).
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | $t.outputSchema != null
    ' >/dev/null 2>&1; then
    ok "no RESTACT_MCP_OPENAPI: demo__greet is enriched (outputSchema present) from the host's own advertised /openapi.json"
  else
    bad "no RESTACT_MCP_OPENAPI: demo__greet should be enriched from the discovery-advertised doc ($BODY)"
  fi

  mcp_stop

  ### Round 2 — RESTACT_MCP_OPENAPI env override still wins over the advertised doc ############

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_OPENAPI="$FIXTURE"
  mcp_req tools/list '{}'
  # 2. demo__greet's inputSchema matches the FIXTURE's real shape (a `name: string` property) —
  # a shape the host's own generated document (permissive-only, by design) could never produce,
  # so seeing it proves the env-configured doc took priority over the advertised one.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | ($t.inputSchema.additionalProperties != true)
      and ($t.inputSchema.properties.name.type == "string")
    ' >/dev/null 2>&1; then
    ok "RESTACT_MCP_OPENAPI env override wins over the discovery-advertised doc (demo__greet gets the fixture's real inputSchema)"
  else
    bad "RESTACT_MCP_OPENAPI env override should win over the advertised doc ($BODY)"
  fi
  mcp_stop

  stop_host

  ### Round 3 — host up late: the bridge starts with the host DOWN, degrades gracefully, then
  ### lazily resolves the very moment the host comes up and a client calls tools/list again ###

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  # 3. initialize still completes even though the configured host is unreachable (M3's
  # "host down at startup" edge case: openapi::resolve degrades to no document rather than
  # erroring the whole bridge — see openapi.rs's resolve_no_env_and_host_unreachable_... test).
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e 'has("result")' >/dev/null 2>&1; then
    ok "bridge starts fine with the configured host down (initialize still completes)"
  else
    bad "bridge should still complete initialize with the host down ($BODY)"
  fi

  mcp_req tools/list '{}'
  # 4. tools/list itself fails while the host stays down — unchanged, pre-M3 behavior
  # (refresh_catalog's own discovery call is mandatory for building the catalog at all); this is
  # the precondition the "picks it up once the host is up" half below actually exercises.
  if [ -n "$MCP_ERR" ]; then
    ok "tools/list fails while the host is still down (discovery is required to build the catalog)"
  else
    bad "tools/list should fail while the host is down, not silently succeed empty ($BODY)"
  fi

  # Now bring the host up (fresh data dir/process — same as any other round) and seed it.
  start_host || exit 1
  deploy_js "demo:greet" function "" "" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet on the now-up host (201)"; else bad "seed demo:greet ($RC): $BODY"; fi

  mcp_req tools/list '{}'
  # 5. THE SAME bridge session's SECOND tools/list call now succeeds AND shows demo__greet
  # enriched (outputSchema present) — lazy re-resolution picked up the document the moment the
  # host came up, with no bridge restart in between.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | $t.outputSchema != null
    ' >/dev/null 2>&1; then
    ok "host-up-late: the SAME bridge session's next tools/list lazily resolves and enriches demo__greet"
  else
    bad "host-up-late: tools/list should lazily resolve + enrich once the host is up ($BODY)"
  fi

  mcp_stop
  stop_host

  ### Round 4 — the host's document is per caller (ADR-0139): an owner-only verb is enriched for
  ### its owner's bearer (the same-origin advertised document is fetched with it) and absent
  ### from an anonymous caller's tools/list #####################################################

  local owner_jwt
  owner_jwt=$(mint '{"sub":"alice","exp":9999999999}')
  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  req PUT "$BASE/v1/mine" '{"s":"anchor"}' "$owner_jwt"
  is_2xx || bad "create mine object as alice ($RC): $BODY"
  deploy_js "mine:priv" function "" "$owner_jwt" 'function invoke() { return { ok: true }; }'
  if [ "$RC" = 201 ]; then ok "seed mine:priv as alice (201, born owner-only)"; else bad "seed mine:priv as alice ($RC): $BODY"; fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$owner_jwt"
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="mine__priv")) as $t
      | $t.outputSchema != null
    ' >/dev/null 2>&1; then
    ok "owner bearer: mine__priv is listed AND enriched (outputSchema present) from the caller's own /openapi.json"
  else
    bad "owner bearer: mine__priv should be enriched from the owner's own document ($BODY)"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("mine__priv") == null' >/dev/null 2>&1; then
    ok "anonymous: the owner-only mine__priv is absent from tools/list"
  else
    bad "anonymous: mine__priv should not be listed ($BODY)"
  fi
  mcp_stop
  stop_host
}

run_suite

summary
