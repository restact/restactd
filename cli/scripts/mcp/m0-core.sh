#!/usr/bin/env bash
# Consolidated MCP Core Suite: M0 bridge, M1 resources, M2 forge, M3 demo, M5 affordances, M6 advertised OpenAPI, M8 call_function/call_action.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
# Only the rounds that deploy JavaScript need the runner; the M1 resource rounds run without it.
js_runner_or_fail() {
  [ -f "$JS_RUNNER_WASM" ] && return 0
  bad "js-runner wasm not built at $JS_RUNNER_WASM (see scripts/README.md for the runner build)"
  return 1
}
[ -x "$VBIN" ] || { echo "restact not built at $VBIN; build: cargo build -p restact"; exit 2; }

test_host_kill_port
test_host_preflight

# === M0: Bridge Core ===
# M0 — bridge core. Discovery → tools/list, invoke → tools/call, RFC 9457 problems → MCP tool
# errors. Needs the restactd build + js-runner (repo root).


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

WIZ_JWT=$(mint_sub wiz)

GREET_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  var who = (body && body.name) || "world";
  return { greeting: "hello " + who };
}'

m0_run_anonymous_round() {
  js_runner_or_fail || return 0
  say "M0 — anonymous host: discovery, invoke, action side effect, problem mapping"

  start_host || { bad "start_host failed to start"; return 0; }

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

  req GET "$BASE/act/demo"
  if is_2xx && printf '%s' "$BODY" | grep -q '"recorded":"true"'; then
    ok "action side effect visible via curl GET /act/demo"
  else
    bad "GET /act/demo after record ($RC): $BODY"
  fi

  req GET "$BASE/act/demo:record"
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
  section_done m0_run_anonymous_round
}

# restact_failure (ADR-0214): the verb's owner reads the runtime message and position, another principal
# who may call the verb does not. Synchronous calls, then operation reads.
M0_MARK="m0-runtime-marker"

# start_failing_op BEARER -> OP, the name of a finished respond-async run of demo:bang.
start_failing_op() {
  local done_
  OP=$(curl -s -X POST -H 'Prefer: respond-async' -H "authorization: Bearer $1" "$BASE/act/demo:bang" | jq -r '.name // ""')
  [ -n "$OP" ] || return 1
  for _ in $(seq 1 200); do
    req GET "$BASE/$OP" "" "$1"
    done_=$(printf '%s' "$BODY" | jq -r '.done // false' 2>/dev/null)
    [ "$done_" = true ] && return 0
    sleep 0.05
  done
  return 1
}

m0_failure_member_cells() {
  local throws="function invoke() { throw new Error(\"$M0_MARK\"); }" other rcs
  other=$(mint_sub mallory)
  deploy_js "demo:fail" function "" "$WIZ_JWT" "$throws"
  rcs=$RC
  deploy_js "demo:bang" action "" "$WIZ_JWT" "$throws"
  rcs="$rcs $RC"
  # Another principal must be able to run them, or it would be refused before the verb failed.
  local v
  for v in demo:fail demo:bang; do
    req PUT "$BASE/act/$v/policy" '{"read":"public","execute":"public"}' "$WIZ_JWT"
    is_2xx || rcs="$rcs $v:$RC"
  done
  if [ "$rcs" = "201 201" ]; then ok "seed demo:fail and demo:bang as wiz, execute public"; else bad "seed throwing verbs ($rcs): $BODY"; fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$WIZ_JWT"
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:fail"}}'
  if printf '%s' "$BODY" | jq -e --arg m "$M0_MARK" '
        .result.isError == true
        and (.result.structuredContent.restact_failure | .message == "Error: \($m)" and .source.name == "demo:fail")
        and (.result.content[0].text | test("demo:fail:1:[0-9]+: Error: " + $m))' >/dev/null 2>&1; then
    ok "failed call as the owner: restact_failure forwarded, position and message in the text line"
  else
    bad "failed call as the owner ($BODY)"
  fi
  if start_failing_op "$WIZ_JWT"; then
    mcp_req tools/call "$(jq -nc --arg n "$OP" '{name:"get_operation",arguments:{name:$n}}')"
  else
    BODY="no finished operation: $BODY"
  fi
  if printf '%s' "$BODY" | jq -e --arg m "$M0_MARK" '
        .result.structuredContent.error.restact_failure.message == "Error: \($m)"
        and (.result.content[0].text | contains($m))' >/dev/null 2>&1; then
    ok "get_operation as the owner carries restact_failure"
  else
    bad "get_operation as the owner ($BODY)"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$other" RESTACT_MCP_FOREIGN_ACTIONS=allow
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:fail"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.restact_code == "script-error"' >/dev/null 2>&1 \
      && ! printf '%s' "$BODY" | grep -qE "$M0_MARK|restact_failure"; then
    ok "failed call as another principal: no restact_failure, no runtime text"
  else
    bad "failed call as another principal ($BODY)"
  fi
  if start_failing_op "$other"; then
    mcp_req tools/call "$(jq -nc --arg n "$OP" '{name:"get_operation",arguments:{name:$n}}')"
  else
    BODY="no finished operation: $BODY"
  fi
  if printf '%s' "$BODY" | jq -e '.result.structuredContent.error.restact_code == "script-error"' >/dev/null 2>&1 \
      && ! printf '%s' "$BODY" | grep -qE "$M0_MARK|restact_failure"; then
    ok "get_operation as another principal: no restact_failure, no runtime text"
  else
    bad "get_operation as another principal ($BODY)"
  fi
  mcp_stop
}

m0_run_auth_round() {
  js_runner_or_fail || return 0
  say "M0 — authenticated host: owner execute succeeds, anonymous denied (401), bridge stays up"

  start_host RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }

  # This host signs tokens, so it defaults to strict object binding (restact#282): a verb deploys only
  # onto an existing object its subject owns. wiz creates the demo object first.
  req PUT "$BASE/act/demo" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create demo object as wiz ($RC): $BODY"
  deploy_js "demo:greet" function "" "$WIZ_JWT" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet as wiz (201)"; else bad "seed demo:greet as wiz ($RC): $BODY"; fi

  # Default verb policy is execute:public (http-api.md), which admits anonymous callers even
  # under RESTACT_JWT_SECRET — restrict execute to the deploying subject so the anonymous-denied
  # assertion below actually exercises the 401 path (ADR-0017: 401 for the anonymous principal,
  # 403 for an authenticated-but-non-matching one).
  req PUT "$BASE/act/demo:greet/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
  if is_2xx; then
    ok "restrict demo:greet execute to sub:wiz ($RC)"
  else
    bad "PUT demo:greet/policy ($RC): $BODY"
  fi

  # A verb the anonymous caller may READ but not EXECUTE is listed to it (ADR-0139), and calling its
  # own dynamic tool must still reach the host's execute gate: the 401 comes from the host.
  deploy_js "demo:peek" function "" "$WIZ_JWT" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:peek as wiz (201)"; else bad "seed demo:peek as wiz ($RC): $BODY"; fi
  req PUT "$BASE/act/demo:peek/policy" '{"read":"public","execute":"sub:wiz"}' "$WIZ_JWT"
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
  # caller has no demo__greet tool to call. call_function with the route reaches the host's own
  # execute gate, which answers 401 (a listing never says "not deployed" for a hidden verb).
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:greet","input":{"name":"forge"}}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -qiE '401|unauthorized'; then
    ok "call_function demo:greet anonymous: isError true, mentions 401/unauthorized"
  else
    bad "call_function demo:greet anonymous should be denied ($BODY)"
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

  m0_failure_member_cells

  stop_host
  section_done m0_run_auth_round
}

m0_run_anonymous_round
m0_run_auth_round

# === M1: Resources ===
# M1 — objects as MCP resources. Host `GET /act` (feature `object-listing`) -> MCP
# `resources/list`; host `GET /act/<obj>` (feature `data-plane`) -> MCP `resources/read`, with the
# object's real URL as the resource URI (query string, including `$`-field reads like
# `?meta=policy`, passed through verbatim). M1 deploys no JS verbs, so unlike m0-bridge.sh this
# suite does NOT call require_js_runner: verified empirically (see below) that the reference host
# boots and answers /healthz fine with RESTACT_JS_RUNNER_WASM unset/pointing nowhere, as long as
# nothing tries to deploy a JS verb — the wasm is only needed at deploy time. start_host always
# passes RESTACT_JS_RUNNER_WASM regardless (lib.sh), so this is a documented non-dependency, not a
# workaround.


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

WIZ_JWT=$(mint_sub wiz)

m1_run_anonymous_round() {
  say "M1 — anonymous host: object-listing, paging, data-plane read, \$-field pass-through, errors"

  start_host || { bad "start_host failed to start"; return 0; }

  # -- seed 3 objects via curl (precondition, not an assert — verified with a direct GET below) --
  local n
  for n in 1 2 3; do
    req PUT "$BASE/act/library/book/$n" "{\"title\":\"Book $n\",\"pages\":\"$((n * 100))\"}"
    if [ "$RC" != 201 ]; then
      bad "seed library/book/$n failed ($RC): $BODY"
      return 0
    fi
  done
  req GET "$BASE/act/library/book/1"
  if ! is_2xx || ! printf '%s' "$BODY" | jq -e '.title == "Book 1"' >/dev/null 2>&1; then
    bad "seed verification (GET library/book/1) failed ($RC): $BODY"
    return 0
  fi

  # -- resources/list: exactly the 3 seeded book resources ---------------------------------------

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  mcp_req resources/list '{}'
  local expected actual
  expected=$(jq -nc --arg base "$BASE" '
    [1,2,3]
    | map({uri: "\($base)/act/library/book/\(.)", name: "library/book/\(.)", mimeType: "application/json"})
    | sort_by(.uri)')
  # M5 adds a bridge-defined `restact-mcp:guide/authoring` resource, listed alongside every
  # host's objects on the first page (DESIGN.md M5, D6) — filter it out of every exact-count/
  # exact-list pipeline below so these M1 asserts stay a check on the 3 seeded HOST objects
  # specifically, not a claim that the guide doesn't exist. `startswith("restact-mcp:")` safely
  # discriminates it from a host object's uri, which is always an http(s) URL under $BASE (M1's
  # "the URI is the object's real URL" design) and never the bridge's own `restact-mcp:` scheme.
  actual=$(printf '%s' "$BODY" | jq -c '
    [.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | {uri, name, mimeType}]
    | sort_by(.uri)' 2>/dev/null)
  if [ -z "$MCP_ERR" ] && [ "$actual" = "$expected" ]; then
    ok "resources/list: exactly the 3 book resources (uri, name=path, mimeType=application/json)"
  else
    bad "resources/list shape mismatch: got $actual want $expected ($BODY)"
  fi

  # -- paging: RESTACT_MCP_PAGE_SIZE=2 exercises host pageSize/nextPageToken <-> MCP cursor/nextCursor

  mcp_stop
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_PAGE_SIZE=2

  mcp_req resources/list '{}'
  local page1_count page1_cursor page1_uris
  # Same M5-guide filter as above, applied before counting: whether or not the guide happens to
  # occupy a pagination slot on this particular page is a bridge-internal detail this M1 suite
  # doesn't pin — filtering first keeps "2 HOST resources on page 1" true regardless.
  page1_count=$(printf '%s' "$BODY" | jq '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not)] | length' 2>/dev/null)
  page1_cursor=$(printf '%s' "$BODY" | jq -r '.result.nextCursor // empty' 2>/dev/null)
  page1_uris=$(printf '%s' "$BODY" | jq -c '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | .uri] | sort' 2>/dev/null)
  if [ -z "$MCP_ERR" ] && [ "$page1_count" = "2" ] && [ -n "$page1_cursor" ]; then
    ok "resources/list page 1 (RESTACT_MCP_PAGE_SIZE=2): 2 resources + non-empty nextCursor"
  else
    bad "resources/list page 1 (count=${page1_count:-<none>} cursor=${page1_cursor:-<none>}): $BODY"
  fi

  mcp_req resources/list "$(jq -nc --arg c "$page1_cursor" '{cursor: $c}')"
  local page2_count page2_cursor page2_uris
  page2_count=$(printf '%s' "$BODY" | jq '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not)] | length' 2>/dev/null)
  page2_cursor=$(printf '%s' "$BODY" | jq -r '.result.nextCursor // empty' 2>/dev/null)
  page2_uris=$(printf '%s' "$BODY" | jq -c '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | .uri] | sort' 2>/dev/null)
  if [ -z "$MCP_ERR" ] && [ "$page2_count" = "1" ] && [ -z "$page2_cursor" ]; then
    ok "resources/list page 2 (cursor=<page 1's nextCursor>): remaining 1 resource, no nextCursor"
  else
    bad "resources/list page 2 (count=${page2_count:-<none>} cursor=${page2_cursor:-<none>}): $BODY"
  fi

  local expected_all combined
  expected_all=$(jq -nc --arg base "$BASE" '[1,2,3] | map("\($base)/act/library/book/\(.)") | sort')
  combined=$(jq -nc --argjson a "${page1_uris:-[]}" --argjson b "${page2_uris:-[]}" '($a + $b) | sort')
  if [ "$combined" = "$expected_all" ]; then
    ok "union of both pages = the 3 seeded paths, no duplicates"
  else
    bad "paging union mismatch: got $combined want $expected_all"
  fi

  # -- resources/read: JSON body round-trips ------------------------------------------------------

  mcp_req resources/read "$(jq -nc --arg uri "$BASE/act/library/book/1" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.contents[0].mimeType == "application/json")
      and ((.result.contents[0].text | fromjson).title == "Book 1")
    ' >/dev/null 2>&1; then
    ok "resources/read library/book/1: mimeType application/json, .title round-trips"
  else
    bad "resources/read library/book/1 ($BODY)"
  fi

  # -- $-field query pass-through: ?meta=policy ----------------------------------------------------
  #
  # Empirical finding (delegated in the brief): the anonymous caller CAN read its own object's
  # policy metadata here — `?meta=policy` is gated on "manage authority" (the object's `write`
  # policy, http-api.md / ADR-0034), and first-writer-owns (ADR-0023) made this anonymous session
  # the object's owner, so it has that authority transparently under the anonymous-open default.
  # No JWT is needed for this assertion. Also: the response key is plain `owner`, NOT `$owner` —
  # ADR-0034 says "`?meta=policy` already echoes `owner`" and the live host confirms it
  # (`{"delete":[...],"owner":"anonymous","read":[...],"write":[...]}`); `$owner` is only the
  # write-side member name; since ADR-0111 a `PUT` may only restate the current owner there, and it is not the read-back key.
  mcp_req resources/read "$(jq -nc --arg uri "$BASE/act/library/book/1?meta=policy" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.contents[0].mimeType == "application/json")
      and ((.result.contents[0].text | fromjson) | has("owner"))
    ' >/dev/null 2>&1; then
    ok "\$-field pass-through: ?meta=policy read has an owner key (anonymous reads its own object's policy)"
  else
    bad "resources/read ?meta=policy pass-through ($BODY)"
  fi

  # -- missing object -> JSON-RPC resource-not-found (-32002) --------------------------------------

  mcp_req resources/read "$(jq -nc --arg uri "$BASE/act/library/book/999" '{uri: $uri}')"
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32002' >/dev/null 2>&1 \
      && printf '%s' "$MCP_ERR" | jq -r '.message' | grep -qiE '404|not.?found'; then
    ok "resources/read of a missing object: JSON-RPC -32002, message mentions 404/not-found"
  else
    bad "resources/read missing object ($BODY)"
  fi

  # -- foreign URI -> JSON-RPC invalid params (-32602) ---------------------------------------------

  mcp_req resources/read '{"uri":"http://evil.example/act/library/book/1"}'
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32602' >/dev/null 2>&1; then
    ok "resources/read of a foreign-host URI: JSON-RPC -32602 invalid params"
  else
    bad "resources/read foreign URI ($BODY)"
  fi

  mcp_stop
  stop_host
  section_done m1_run_anonymous_round
}

m1_run_auth_round() {
  say "M1 — JWT host: owner reads a read-restricted object; anonymous read is denied; bridge stays up"

  start_host RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }

  # -- seed as wiz, then restrict the object's read policy to owner-only (precondition) -----------
  req PUT "$BASE/act/vault/secret" '{"title":"classified"}' "$WIZ_JWT"
  if [ "$RC" != 201 ]; then
    bad "seed vault/secret as wiz failed ($RC): $BODY"
    return 0
  fi
  # Default object policy is read:public (http-api.md ADR-0023/0031) — even under
  # RESTACT_JWT_SECRET, an anonymous caller can read an object it didn't write. Restrict read to
  # the owner so the anonymous round below actually exercises a denied read rather than the
  # anonymous-open default quietly admitting it.
  # The '$policy' below is a literal JSON member name, not a shell variable to expand.
  # shellcheck disable=SC2016
  req PUT "$BASE/act/vault/secret" '{"$policy":{"read":["owner"]}}' "$WIZ_JWT"
  if ! is_2xx; then
    bad "restrict vault/secret read policy failed ($RC): $BODY"
    return 0
  fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$WIZ_JWT"

  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg uri "$BASE/act/vault/secret" \
      '[.result.resources[]?.uri] | index($uri) != null' >/dev/null 2>&1; then
    ok "resources/list as wiz (owner bearer) shows the read-restricted object"
  else
    bad "resources/list as wiz ($BODY)"
  fi

  mcp_req resources/read "$(jq -nc --arg uri "$BASE/act/vault/secret" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e \
      '(.result.contents[0].text | fromjson).title == "classified"' >/dev/null 2>&1; then
    ok "resources/read as wiz (owner bearer) succeeds"
  else
    bad "resources/read as wiz ($BODY)"
  fi
  mcp_stop

  # Anonymous against the SAME now-read-restricted URI on the JWT host.
  #
  # Empirical + spec finding (this deviates from a plain-401 assumption, verified against both the
  # live host and the protocol draft): a REST:ACT object-level read denial is NOT surfaced as
  # 401/403 at all. draft-byrd-restact-protocol-00.md's `$policy` member definition is explicit —
  # "`read` gates retrieval (a denied read behaves as not-found)" — and the reference host's GET
  # data-plane handler (`host/src/data_plane.rs`) has no 401/403 branch: `object_get`/
  # `object_get_repr` (host/src/executors.rs) return the SAME `None` for "absent" and "read-denied",
  # by design, so existence isn't leaked to a caller who can't read. So the bridge maps this through
  # the identical resource-not-found (-32002) path as the missing-object assertion above, not a
  # distinct unauthorized error. What this assertion actually protects: the bridge turns an
  # authorization-shaped denial into a clean protocol error and stays alive, not that data-plane
  # reads get their own auth-error channel (they don't, by spec).
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req resources/read "$(jq -nc --arg uri "$BASE/act/vault/secret" '{uri: $uri}')"
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32002' >/dev/null 2>&1; then
    ok "resources/read anonymous on a read-restricted object -> JSON-RPC resource-not-found (host masks a denied read as absent, per spec)"
  else
    bad "resources/read anonymous on read-restricted object should error ($BODY)"
  fi

  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ]; then
    ok "bridge still answers resources/list after the denied read (stays alive)"
  else
    bad "resources/list after denial ($BODY)"
  fi

  mcp_stop
  stop_host
  section_done m1_run_auth_round
}

m1_run_anonymous_round
m1_run_auth_round

# === M2: Forge ===
# M2 — the forge. Built-in `deploy_verb`/`delete_verb` MCP tools bridging the host's management
# plane (`POST /act/modules` for a brand-new route, `PUT /act/{route}/code` to redeploy an existing
# one, `DELETE /act/{route}/code`), plus `notifications/tools/list_changed` firing on the SAME
# session so a forged verb is usable without the client guessing to re-list. `RESTACT_MCP_ALLOW_DEPLOY`
# gates both tools out of discovery AND out of the call layer. This suite deploys JS verbs, so
# (unlike m1-resources.sh) it requires the js-runner, same as m0-bridge.sh.


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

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
  js_runner_or_fail || return 0
  say "M2 — RESTACT_MCP_ALLOW_DEPLOY=false: deploy_verb/delete_verb hidden from discovery AND rejected at the call layer"

  start_host || { bad "start_host failed to start"; return 0; }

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
  section_done run_gated_round
}

run_forge_loop_round() {
  js_runner_or_fail || return 0
  say "M2 — the forge loop: deploy, notification, list, call, redeploy, broken source, delete, notification"

  start_host || { bad "start_host failed to start"; return 0; }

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

  # -- deploy_verb a NEW JS function (new route -> POST /act/modules under the hood) ---------------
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
  # report): POST /act/modules with unparseable JS is rejected at DEPLOY time, `422` with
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
  section_done run_forge_loop_round
}

run_gated_round
run_forge_loop_round

# === M3: Demo ===
# M3 — the demo. The scripted equivalent of the README's motivating scenario: an agent
# is asked an aggregate question no existing tool answers, forges a small JS verb that
# reads the object data it needs, and calls it — all inside one MCP session. This suite
# asserts the story end to end against a real host: no tool for the aggregate exists yet
# -> resources/list shows the raw data -> deploy_verb -> list_changed -> the new tool
# answers correctly -> delete_verb cleans up. It composes M1 (resources) and M2 (the
# forge) rather than adding new bridge behavior — no src/ change lands with this suite
# (see the M3 task brief: single track, BLOCKED/NEEDS_CONTEXT if the bridge were
# missing something).


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

# -- seed_library: idempotent seeder for the M3 forge-loop demo, inlined here.
# 8 `library/book/<n>` objects, each `{title, pages}` (pages as a numeric STRING —
# REST:ACT property values are strings; the forged JS verb below does the
# `Number(...)` parse, the same idiom as every other JS verb in this repo, e.g.
# m0-bridge.sh's GREET_JS reading `body.name`). `PUT /act/<path>` is an upsert (draft's
# data-plane semantics), so re-running this against an already-seeded host just
# rewrites the same values rather than erroring — safe to call twice per run below.
#
# Page counts are n*100 so the expected aggregate (what the forged `library:totalPages`
# verb must return) is trivial to verify by hand: 100+200+...+800 = 3600.
seed_library() {
  local books=(
    "Dune|100"
    "Neuromancer|200"
    "Snow Crash|300"
    "The Diamond Age|400"
    "Foundation|500"
    "Hyperion|600"
    "The Left Hand of Darkness|700"
    "A Fire Upon the Deep|800"
  )
  local n=0 entry title pages
  for entry in "${books[@]}"; do
    n=$((n + 1))
    title="${entry%%|*}"
    pages="${entry##*|}"
    req PUT "$BASE/act/library/book/$n" "$(printf '{"title":"%s","pages":"%s"}' "$title" "$pages")"
    if ! is_2xx; then
      echo "seed library/book/$n failed ($RC): $BODY"
      return 1
    fi
  done
  # Verify at least one book reads back before declaring victory — a 2xx PUT doesn't by
  # itself prove the host stored what we think it did.
  req GET "$BASE/act/library/book/1"
  if ! is_2xx || ! printf '%s' "$BODY" | grep -q '"title":"Dune"'; then
    echo "seed verification (GET library/book/1) failed ($RC): $BODY"
    return 1
  fi
  echo "seeded $n library/book/<n> objects at $BASE (total pages: 3600)"
}

# -- the forged verb's source: a pure FUNCTION reading only object data --------------
#
# Empirical finding (verified with `deploy_js` against a real host before this suite was
# written — see the M3 task report): `object.shape()`/`shape-at` children are objects
# EXACTLY ONE path segment deeper than the queried path (ADR-0033's `object_shape`,
# host/src/wasm_exec/data.rs). The seeded books live at `library/book/<n>` — two
# segments below `library` — so a verb BOUND to `library` (`obj.shape()`) sees no
# children there; it must instead reach two segments down with `obj.shapeAt("library/book")`,
# which needs no binding at "library/book" itself (`shape-at` takes an arbitrary path,
# gated the same way `GET /act/library/book` would be — no existence requirement on the
# bound object). This keeps the route `library:totalPages` (matching the task brief's
# named tool `library__totalPages`) rather than forcing the object arg to
# `library/book`. `obj.getAt(path, "pages")` then reads each book's `pages` property
# (ADR-0033 cross-object read, gated by that object's own read ACL, runs-as-caller).
#
# No `calls` declaration is needed for any of this: `calls` gates the COMPOSE call
# graph (`compose(verb, input)`), not the `object` data capability. Deploying via
# `POST /act/modules` with no `object=deny` query param (which `deploy_verb`'s bridge
# args have no way to send — see src/host.rs's post_module) grants the object data
# capability by default (host/src/management.rs: `grant_data = p.object.as_deref() !=
# Some("deny")`), so the anonymous caller this suite runs as can read the seeded books
# through the forged verb with no JWT and no extra deploy_verb argument.
TOTAL_PAGES_JS='function invoke(input) {
  var kids = obj.shapeAt("library/book").children;
  var total = 0;
  for (var i = 0; i < kids.length; i++) {
    var pages = obj.getAt(kids[i], "pages");
    if (pages !== undefined && pages !== null) {
      total += Number(pages) || 0;
    }
  }
  return { totalPages: total, books: kids.length };
}'

run_forge_loop_demo() {
  js_runner_or_fail || return 0
  say "M3 — the forge loop: no tool for the aggregate -> deploy -> list_changed -> call -> delete"

  start_host || { bad "start_host failed to start"; return 0; }

  # -- seed the library (seed_library, above) -----------------------------------------
  seed_library || { bad "seed_library failed"; return 0; }
  req GET "$BASE/act/library/book/1"
  if is_2xx && printf '%s' "$BODY" | jq -e '.title == "Dune" and .pages == "100"' >/dev/null 2>&1; then
    ok "seed_library: library/book/1 reads back {title: Dune, pages: 100}"
  else
    bad "seed precondition failed ($RC): $BODY"
  fi

  # -- idempotency: re-run seed_library a SECOND time, right now, while THIS host is
  # still up and already holds the 8 books just seeded above -------------------------
  #
  # seed_library must be re-runnable against an already-seeded host (PUT's upsert semantics). A
  # round that boots a virgin host never re-seeds one, and a reset host is empty again, so this is
  # the one place a populated host is re-seeded for real: the second run exits 0, AND the host
  # still has exactly the 8 expected library/book objects (GET /act listing, ADR-0028) with
  # book-1's value unchanged.
  local second_book1_ok=false
  if seed_library; then
    req GET "$BASE/act/library/book/1"
    if is_2xx && printf '%s' "$BODY" | jq -e '.title == "Dune" and .pages == "100"' >/dev/null 2>&1; then
      second_book1_ok=true
    fi
  fi
  req GET "$BASE/act"
  local expected_objects
  expected_objects=$(jq -nc '[1,2,3,4,5,6,7,8] | map({path: "library/book/\(.)", properties: 2})')
  if [ "$second_book1_ok" = true ] && is_2xx \
      && [ "$(printf '%s' "$BODY" | jq -c '.objects | sort_by(.path)' 2>/dev/null)" = "$expected_objects" ]; then
    ok "seed_library re-run against an already-seeded host: exits 0, library/book/1 unchanged, still exactly the 8 seeded library/book/<n> objects"
  else
    bad "seed_library re-run idempotency check failed (book1 unchanged=$second_book1_ok, GET /act: $BODY)"
  fi

  # One coproc session spans the whole loop — the point of the demo is a SINGLE agent
  # session noticing the gap, forging the fix, and using it, same as m2-forge.sh's
  # deploy/list_changed/call sequence.
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # -- the gap: no tool answers the aggregate question yet -----------------------------
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      [.result.tools[].name] | index("library__totalPages") == null
    ' >/dev/null 2>&1; then
    ok "tools/list: no library__totalPages tool yet (the gap the agent is about to fill)"
  else
    bad "tools/list should have no library__totalPages before deploy ($BODY)"
  fi

  # -- the raw data the forged verb will read is visible as MCP resources -------------
  mcp_req resources/list '{}'
  local expected
  expected=$(jq -nc --arg base "$BASE" '
    [1,2,3,4,5,6,7,8]
    | map({uri: "\($base)/act/library/book/\(.)", name: "library/book/\(.)", mimeType: "application/json"})
    | sort_by(.uri)')
  # M5 adds a bridge-defined `restact-mcp:guide/authoring` resource, listed alongside every
  # host's objects on the first page (DESIGN.md M5, D6) — filter it out so this exact-list
  # assert stays a check on the 8 seeded HOST objects specifically, not a claim that the guide
  # doesn't exist. `startswith("restact-mcp:")` safely discriminates it from a host object's uri,
  # which is always an http(s) URL under $BASE (M1's "the URI is the object's real URL" design)
  # and never the bridge's own `restact-mcp:` scheme.
  if [ -z "$MCP_ERR" ] && [ "$(printf '%s' "$BODY" | jq -c '
      [.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | {uri, name, mimeType}]
      | sort_by(.uri)' 2>/dev/null)" = "$expected" ]; then
    ok "resources/list: exactly the 8 seeded library/book/<n> resources"
  else
    bad "resources/list mismatch ($BODY)"
  fi

  # -- deploy_verb: forge library:totalPages, an object-reads-only JS function --------
  mcp_req tools/call "$(jq -nc --arg src "$TOTAL_PAGES_JS" \
    '{name:"deploy_verb", arguments:{object:"library", verb:"totalPages", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "library:totalPages" && printf '%s' "$BODY" | grep -q "library__totalPages"; then
    ok "deploy_verb library:totalPages: success, result names the route and the new tool library__totalPages"
  else
    bad "deploy_verb library:totalPages ($BODY)"
  fi

  # -- list_changed observed on the SAME session, no client polling required ----------
  if mcp_wait_notification notifications/tools/list_changed; then
    ok "notifications/tools/list_changed observed on the same session after deploy_verb"
  else
    bad "no list_changed notification after deploy_verb"
  fi

  # -- the forged tool is now in the palette ------------------------------------------
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("library__totalPages") != null' >/dev/null 2>&1; then
    ok "library__totalPages appears in tools/list after deploy"
  else
    bad "library__totalPages missing from tools/list after deploy ($BODY)"
  fi

  # -- one call answers the aggregate question — the exact sum, since the seeder
  # controls the data: 100+200+...+800 = 3600 over the 8 seeded books -----------------
  mcp_req tools/call '{"name":"library__totalPages","arguments":{}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and (.result.structuredContent.totalPages == 3600)
      and (.result.structuredContent.books == 8)
    ' >/dev/null 2>&1; then
    ok "tools/call library__totalPages: totalPages == 3600 over the 8 seeded books"
  else
    bad "tools/call library__totalPages ($BODY)"
  fi

  # -- delete_verb cleans up ------------------------------------------------------------
  # shellcheck disable=SC2034  # NOTIFS: cleared so the delete's own list_changed below
  # can't spuriously match one already queued from the deploy round (same rationale as
  # m2-forge.sh's identical clear before its delete_verb call).
  NOTIFS=()
  mcp_req tools/call '{"name":"delete_verb","arguments":{"object":"library","verb":"totalPages"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "delete_verb library:totalPages: success"
  else
    bad "delete_verb library:totalPages ($BODY)"
  fi

  if mcp_wait_notification notifications/tools/list_changed; then
    ok "notifications/tools/list_changed observed on the same session after delete_verb"
  else
    bad "no list_changed notification after delete_verb"
  fi

  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("library__totalPages") == null' >/dev/null 2>&1; then
    ok "library__totalPages gone from tools/list after delete_verb"
  else
    bad "library__totalPages still in tools/list after delete ($BODY)"
  fi

  mcp_stop
  stop_host
  section_done run_forge_loop_demo
}

run_forge_loop_demo

# === M5: Affordances ===
# M5 — cold-start agent affordances. Two clean-room demo runs showed an agent burning
# exploratory round-trips on things that are static, knowable information: what shape a
# verb's arguments are (SPEC-GAPS (a)), that the forge workflow exists, and how to author a
# JS verb. This suite asserts the fixes: operator-supplied OpenAPI enrichment
# (RESTACT_MCP_OPENAPI) turns the permissive fallback schema into a real inputSchema/
# outputSchema wherever the doc describes a route; tools/list carries MCP tool annotations
# (function = read-only + idempotent, action = none, deploy_verb/delete_verb = destructive);
# an embedded `restact-mcp:guide/authoring` markdown resource and a `restact-object` resource
# template are always present; `initialize`'s instructions point an agent at both; a 422
# deploy error hints at the guide; and deploy/redeploy success shapes drop the empty-body
# `{"host":{"$raw":""}}` noise (D9). Also pins RESTACT_MCP_OPENAPI's three-way config-error split
# (DESIGN.md D1): a bad FILE (missing or unparseable) is a startup error, but a bad URL (fetch
# failure) only warns and degrades to the permissive schema. One anonymous host; three MCP
# sessions against it (enriched, a URL-fetch-failure degrade check, then a same-route regression
# check with the env var unset) plus two direct process runs (sharing one helper) for the
# file-based startup-failure cases. Deploys JS verbs, so (like m0/m2/m3) this requires the
# js-runner.
#
# M5-R2 field-run fixes (added to the same enriched/regression rounds above, no new MCP
# sessions): the operator-supplied OpenAPI doc RESTACT_MCP_OPENAPI already configures is now
# ALSO exposed as its own MCP resource (`restact-mcp:spec/openapi`, listed + read back verbatim)
# instead of sitting invisibly in config while an agent brute-forces the object landscape;
# `initialize`'s instructions gain a numbered workflow step naming that resource; and the
# guide's `shapeAt` aggregate example (which had children wrong — see SPEC-GAPS (i)) now says
# "full object paths" explicitly. The no-RESTACT_MCP_OPENAPI regression round additionally checks
# the spec resource is NOT listed at all.
#
# M3 update (ADR-0054, cli/scripts/mcp/m6-advertised-openapi.sh): "no RESTACT_MCP_OPENAPI" is no longer
# a full regression to the fully-permissive schema — the reference host unconditionally serves
# its own generated /openapi.json, which `openapi::resolve`'s chain now finds even with no env
# override. Round 2 below asserts what that document gives (no outputSchema, spec resource listed);
# see m6-advertised-openapi.sh for the suite dedicated to the resolution chain itself.


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

FIXTURE="fixtures/m5.openapi.yaml"

# -- JS verb sources (same "parse input, fall back to {}" idiom as m0-bridge.sh's GREET_JS) ----

# demo:greet is described by scripts/fixtures/m5.openapi.yaml (so is demo/{id}:greet, same source): a requestBody with a
# plain `name` property plus a local $ref (`GreetOptions.loud`), and a `{greeting}` 200
# response — so tools/list enrichment (assert 2/3 below) has both an inline property and a
# bundled $defs entry to check.
GREET_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  var who = (body && body.name) || "world";
  var loud = !!(body && body.options && body.options.loud);
  var g = "hello " + who;
  return { greeting: loud ? g.toUpperCase() : g };
}'

# demo:mystery is deployed to the SAME host but never mentioned in the fixture doc, so it must
# keep the permissive fallback schema (assert: doc-only enriches, host-only stays permissive —
# DESIGN.md M5 D3/D4).
MYSTERY_JS='function invoke(input) { return { answer: 42 }; }'

# demo:record is an ACTION, also absent from the fixture — it exists purely so the suite has
# an action tool to assert carries NO .annotations at all (D5: actions are unknowable, the
# bridge doesn't guess), independent of whatever OpenAPI enrichment is or isn't in play.
RECORD_JS='function invoke(input) {
  obj.set("recorded", "true");
  return { did: "record" };
}'

# Syntactically invalid JS — 422/invalid-source at deploy time (verified empirically in
# m2-forge.sh's report, reconfirmed here); the new thing this suite checks is D8's hint line
# pointing the caller at the guide resource.
BROKEN_JS='function invoke( { return'

# assert_openapi_startup_fails_fast <RESTACT_MCP_OPENAPI value> <label> -- shared by the
# nonexistent-file and unparseable-file startup-error cases (DESIGN.md D1: "an unreadable or
# unparseable file is a startup error", unlike a URL fetch failure, which only warns). The
# mcp_start/mcp_req coproc helpers are built around a live JSON-RPC handshake, which a bridge
# that exits immediately at startup never completes, so this runs "$VBIN" directly under
# `timeout` instead of going through them.
#
# Empirical finding while validating this suite pre-merge (see the M5-B task report):
# `</dev/null` here is a trap. Any run of the CURRENT (pre-M5) bridge with /dev/null on stdin
# exits 1 regardless of RESTACT_MCP_OPENAPI, simply because rmcp's stdio transport sees immediate
# EOF before an `initialize` request ever arrives ("connection closed: initialize request") — so
# a naive `</dev/null` + "nonzero -> ok" check would report a false pass for the wrong reason on
# EVERY bridge build, forever, never actually exercising the config check this assert is
# supposed to pin. Holding stdin OPEN instead removes that confound: a bridge that passes its
# config check and starts reading for a JSON-RPC message blocks on that read and is killed by
# `timeout` (rc 124, treated below as "did not fail fast" — a bad result, not a pass), while a
# bridge whose startup validation rejects the bad file exits nonzero on its own, quickly, before
# `timeout`'s deadline (rc != 0 and != 124 — the only shape this assert accepts as a genuine
# pass).
#
# stdin is held open via a FIFO opened O_RDWR on our own fd 3, rather than a background
# `sleep`-fed process substitution (`< <(sleep N)`): opening a FIFO read-write never blocks
# waiting for a peer, and since our own fd 3 keeps a writer attached for as long as we hold it
# open, "$VBIN"'s (duped) stdin read never sees EOF either — same blocking behavior as the
# sleep, but self-cleaning: no stray process left behind once fd 3 is closed and the FIFO
# unlinked below (vs. a bounded-but-real orphaned `sleep` under process substitution).
assert_openapi_startup_fails_fast() {
  local openapi_val="$1" label="$2"
  local fifo badrc
  fifo=$(mktemp -u "${TMPDIR:-/tmp}/m5-affordances.XXXXXX")
  mkfifo "$fifo"
  exec 3<>"$fifo"
  timeout 5 env RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_OPENAPI="$openapi_val" \
    "$VBIN" mcp <&3 >/dev/null 2>&1
  badrc=$?
  exec 3<&-
  rm -f "$fifo"
  if [ "$badrc" -ne 0 ] && [ "$badrc" -ne 124 ]; then
    ok "RESTACT_MCP_OPENAPI=$label: bridge exits nonzero at startup, before ever reading stdin (rc=$badrc)"
  else
    bad "RESTACT_MCP_OPENAPI=$label should fail startup fast, not hang/succeed (rc=$badrc)"
  fi
}

m5_run_suite() {
  js_runner_or_fail || return 0
  say "M5 — cold-start affordances: OpenAPI enrichment, annotations, guide, templates, instructions, D8/D9"

  start_host || { bad "start_host failed to start"; return 0; }

  # -- seed: the fixture-described verb, a host-only verb, an action, and one plain data
  # object (so resources/list has a real host object to sit alongside the guide) -------------
  deploy_js "demo:greet" function "" "" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet (201; described by $FIXTURE)"; else bad "seed demo:greet ($RC): $BODY"; fi

  deploy_js "demo/%7Bid%7D:greet" function "" "" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo/{id}:greet (201; described by $FIXTURE, its body only a \$ref)"; else bad "seed demo/{id}:greet ($RC): $BODY"; fi

  deploy_js "demo:mystery" function "" "" "$MYSTERY_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:mystery (201; NOT in $FIXTURE)"; else bad "seed demo:mystery ($RC): $BODY"; fi

  deploy_js "demo:record" action "" "" "$RECORD_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:record (201; action, NOT in $FIXTURE)"; else bad "seed demo:record ($RC): $BODY"; fi

  req PUT "$BASE/act/notes/hello" '{"text":"hi"}'
  if [ "$RC" = 201 ]; then ok "seed notes/hello (201; a plain data object)"; else bad "seed notes/hello ($RC): $BODY"; fi

  ### Round 1 — enriched bridge (RESTACT_MCP_OPENAPI points at the fixture) ###################

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_OPENAPI="$FIXTURE"

  # 1. initialize instructions point an agent at the guide and at the forge's notification.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.instructions // "") as $i
      | ($i | contains("restact-mcp:guide/authoring")) and ($i | contains("tools/list_changed"))
    ' >/dev/null 2>&1; then
    ok "initialize: instructions mention restact-mcp:guide/authoring and tools/list_changed"
  else
    bad "initialize instructions missing pinned substrings ($BODY)"
  fi

  # 1b. (M5-R2) initialize instructions ALSO name the spec resource — the new numbered
  # workflow step pointing an agent at it before it starts writing verb source.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.instructions // "") | contains("restact-mcp:spec/openapi")
    ' >/dev/null 2>&1; then
    ok "initialize: instructions mention restact-mcp:spec/openapi (M5-R2 workflow step)"
  else
    bad "initialize instructions missing restact-mcp:spec/openapi ($BODY)"
  fi

  mcp_req tools/list '{}'

  # 2. demo__greet's inputSchema is the doc's real shape: the inline `name` property plus a
  # bundled $defs entry (from the local $ref) carrying GreetOptions' `loud` property — NOT the
  # permissive additionalProperties:true fallback.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | ($t.inputSchema.additionalProperties != true)
      and ($t.inputSchema.properties.name.type == "string")
      and ($t.inputSchema.properties.options | has("$ref"))
      and ($t.inputSchema."$defs" | to_entries | any(.value.properties.loud != null))
    ' >/dev/null 2>&1; then
    ok "demo__greet inputSchema enriched: name/options properties + bundled \$defs from the local \$ref"
  else
    bad "demo__greet inputSchema not enriched as expected ($BODY)"
  fi

  # 3. demo__greet's 200 response is only a $ref; a client of an older MCP version still gets it, with
  # the object type at the root and the definition bundled.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | ($t.outputSchema.type == "object")
      and ($t.outputSchema["$ref"] == "#/$defs/GreetResult")
      and ($t.outputSchema["$defs"].GreetResult.properties.greeting.type == "string")
    ' >/dev/null 2>&1; then
    ok "demo__greet outputSchema: a \$ref response has type object at the root and its definition bundled"
  else
    bad "demo__greet outputSchema missing/mismatched ($BODY)"
  fi

  # 3b. A route with a placeholder whose body is only a $ref to a closed schema: __path and the body's
  # own properties stand together at the root, so arguments that satisfy the schema exist.
  local item_tool
  item_tool=$(printf '%s' "$BODY" | jq -r '
      [.result.tools[] | select(.inputSchema.properties.__path != null)] | if length == 1 then .[0].name else "" end' 2>/dev/null)
  if [ -n "$item_tool" ] && printf '%s' "$BODY" | jq -e --arg t "$item_tool" '
      (.result.tools[] | select(.name==$t) | .inputSchema) as $s
      | ($s | has("$ref") | not)
      and ($s.type == "object") and ($s.additionalProperties == false)
      and (($s.properties | keys) == ["__path", "name"])
      and (($s.required | sort) == ["__path", "name"])
    ' >/dev/null 2>&1; then
    ok "demo/{id}:greet inputSchema: the \$ref body's properties and __path stand together at the root"
  else
    bad "demo/{id}:greet inputSchema should hold name and __path at the root ($BODY)"
  fi

  # 4. demo__greet (function): annotations readOnlyHint + idempotentHint true.
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet") | .annotations) as $a
      | ($a.readOnlyHint == true) and ($a.idempotentHint == true)
    ' >/dev/null 2>&1; then
    ok "demo__greet (function) annotations: readOnlyHint+idempotentHint true"
  else
    bad "demo__greet annotations missing/wrong ($BODY)"
  fi

  # 5. demo__record (action): NO .annotations at all — actions are unknowable, the bridge
  # doesn't guess (D5).
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__record")) as $t
      | ($t | has("annotations") | not) or ($t.annotations == null)
    ' >/dev/null 2>&1; then
    ok "demo__record (action) tool has no .annotations"
  else
    bad "demo__record should have no annotations ($BODY)"
  fi

  # 6. deploy_verb/delete_verb: pinned destructive/idempotent/not-open-world annotations.
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="deploy_verb") | .annotations) as $d
      | ($d.destructiveHint == true) and ($d.idempotentHint == true) and ($d.openWorldHint == false)
    ' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="delete_verb") | .annotations) as $d
      | ($d.destructiveHint == true) and ($d.idempotentHint == true) and ($d.openWorldHint == false)
    ' >/dev/null 2>&1; then
    ok "deploy_verb/delete_verb annotations: destructiveHint+idempotentHint true, openWorldHint false"
  else
    bad "deploy_verb/delete_verb annotations mismatch ($BODY)"
  fi

  # 7. demo__mystery (deployed, NOT in the fixture doc) keeps the permissive schema, no
  # outputSchema — the "host-only stays permissive" half of D3/D4.
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__mystery")) as $t
      | ($t.inputSchema.additionalProperties == true)
      and ($t.inputSchema.type == "object")
      and ($t.outputSchema == null)
    ' >/dev/null 2>&1; then
    ok "demo__mystery (not in $FIXTURE) keeps the permissive schema, no outputSchema"
  else
    bad "demo__mystery should stay permissive ($BODY)"
  fi

  # 7b. The arguments that schema asks for reach the verb.
  mcp_req tools/call "$(jq -nc --arg t "$item_tool" '{name: $t, arguments: {__path: "demo/one", name: "ada"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.isError != true) and (.result.structuredContent.greeting == "hello ada")
    ' >/dev/null 2>&1; then
    ok "tools/call demo/{id}:greet with __path and name: greets"
  else
    bad "tools/call demo/{id}:greet ($BODY)"
  fi

  # 8. resources/list: the guide resource is listed (uri + mimeType) alongside a real host
  # object, on the first page.
  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      ([.result.resources[]? | select(.uri=="restact-mcp:guide/authoring")]) as $g
      | ($g | length) == 1
      and ($g[0].mimeType == "text/markdown")
      and ([.result.resources[]? | select(.uri | startswith("restact-mcp:") | not)] | length) >= 1
    ' >/dev/null 2>&1; then
    ok "resources/list: guide (restact-mcp:guide/authoring, text/markdown) listed alongside a host object"
  else
    bad "resources/list guide/object mismatch ($BODY)"
  fi

  # 8b. (M5-R2) resources/list: the spec resource is ALSO listed beside the guide, with
  # the pinned single-host URI and a mimeType matching the YAML fixture's sniffed format.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      ([.result.resources[]? | select(.uri=="restact-mcp:spec/openapi")]) as $s
      | ($s | length) == 1
      and ($s[0].mimeType == "application/yaml")
    ' >/dev/null 2>&1; then
    ok "resources/list: spec resource (restact-mcp:spec/openapi, application/yaml) listed"
  else
    bad "resources/list spec resource mismatch ($BODY)"
  fi

  # 9. resources/read of the guide: text/markdown, contains the two literal authoring
  # anchors an agent needs (the entry point and the shape-at idiom), plus the corrected
  # "full object paths" children wording (M5-R2, SPEC-GAPS (i)).
  mcp_req resources/read '{"uri":"restact-mcp:guide/authoring"}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.contents[0].mimeType == "text/markdown")
      and (.result.contents[0].text | contains("invoke(input)"))
      and (.result.contents[0].text | contains("shapeAt"))
    ' >/dev/null 2>&1; then
    ok "resources/read restact-mcp:guide/authoring: text/markdown, contains invoke(input) and shapeAt"
  else
    bad "resources/read guide mismatch ($BODY)"
  fi

  # 9b. (M5-R2) the same guide read contains the corrected "full object paths" wording —
  # the fix for the deploy-call-redeploy-costing children bug (SPEC-GAPS (i)).
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.contents[0].text | contains("full object paths")
    ' >/dev/null 2>&1; then
    ok "resources/read restact-mcp:guide/authoring: contains the corrected \"full object paths\" wording"
  else
    bad "resources/read guide missing the \"full object paths\" wording ($BODY)"
  fi

  # 9c. (M5-R2) resources/read of the spec resource returns the operator's doc back
  # verbatim-ish: an x-restact-annotated OpenAPI doc, recognizable by its own markers.
  mcp_req resources/read '{"uri":"restact-mcp:spec/openapi"}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.contents[0].mimeType == "application/yaml")
      and (.result.contents[0].text | contains("x-restact"))
      and (.result.contents[0].text | contains("openapi:"))
    ' >/dev/null 2>&1; then
    ok "resources/read restact-mcp:spec/openapi: application/yaml, contains x-restact and openapi:"
  else
    bad "resources/read spec resource mismatch ($BODY)"
  fi

  # 10. resources/templates/list: the data-plane template for this host.
  mcp_req resources/templates/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg base "$BASE" '
      [.result.resourceTemplates[]?] as $ts
      | any($ts[]; .name=="restact-object" and .uriTemplate==($base + "/act/{+path}") and .mimeType=="application/json")
    ' >/dev/null 2>&1; then
    ok "resources/templates/list: restact-object template ($BASE/act/{+path}, application/json)"
  else
    bad "resources/templates/list missing the pinned template ($BODY)"
  fi

  # 11. deploy_verb with broken JS source -> 422 tool error, text carries the guide hint (D8).
  mcp_req tools/call "$(jq -nc --arg src "$BROKEN_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"broken", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "restact-mcp:guide/authoring"; then
    ok "deploy_verb broken JS source: 422 tool error text carries the guide hint"
  else
    bad "deploy_verb broken JS source hint missing ($BODY)"
  fi

  # 12. deploy_verb with an invalid verb NAME -> tool error carrying the host's OWN 400.
  # Empirical finding (curled directly against the reference host before this assert was
  # pinned): POST /act/modules?verb=demo:Bad-Name&kind=action rejects a non-camelCase verb name at DEPLOY
  # time with 400, restact_code "invalid-input" (detail: "verb name 'Bad-Name' is not a valid
  # identifier (camelCase: [a-z][a-zA-Z0-9]*)") — a distinct problem/status from the
  # broken-source 422 above, so this is its own assert rather than folded into #11.
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"Bad-Name","kind":"function","source":"function invoke(input) { return {}; }"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true
      and ((.result.structuredContent.status? == 400) or (.result.structuredContent.restact_code? == "invalid-input"))
    ' >/dev/null 2>&1; then
    ok "deploy_verb invalid verb name (Bad-Name): tool error carries the host's 400/invalid-input"
  else
    bad "deploy_verb invalid verb name should surface the host's 400 ($BODY)"
  fi

  # 13. Redeploy the existing demo:greet route (-> the PUT .../code path, 204 empty body):
  # structuredContent has route+tool, and NO host key at all (D9 — the fix for the
  # {"host":{"$raw":""}} wart PUT-redeploy used to produce, confirmed via a direct curl PUT
  # against the reference host's .../code endpoint while writing this suite: 204, empty body —
  # see the M5-B task report for the transcript).
  mcp_req tools/call "$(jq -nc --arg src "$GREET_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"greet", kind:"function", source:$src}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and (.result.structuredContent | has("route"))
      and (.result.structuredContent | has("tool"))
      and (.result.structuredContent | has("host") | not)
    ' >/dev/null 2>&1; then
    ok "redeploy demo:greet (PUT path, 204 empty body): structuredContent has route+tool, no host key (D9)"
  else
    bad "redeploy demo:greet D9 shape check failed ($BODY)"
  fi

  mcp_stop

  ### Round 1.5 — URL fetch failure degrades to permissive, NOT a startup error (D1) #########
  # WHY this pair of asserts exists — DESIGN.md D1's pinned contract line: "an `http(s)://` URL
  # is fetched once at startup and a fetch failure only **warns and continues** unenriched
  # (network is a runtime condition, not a config error)" — the opposite of the FILE case below
  # (missing/unparseable file -> startup error). 127.0.0.1:1 is a port nothing can ever be
  # listening on (port 1 is a privileged, universally-unbound port), so the connection refusal
  # is immediate and deterministic with no real network dependency, sandboxing, or timing
  # sensitivity.

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_OPENAPI="http://127.0.0.1:1/x.yaml"

  # 14. initialize handshake still completes despite the fetch failure (warn, don't fail).
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e 'has("result")' >/dev/null 2>&1; then
    ok "RESTACT_MCP_OPENAPI=http://127.0.0.1:1/x.yaml (refused connection): initialize still completes (warn, don't fail)"
  else
    bad "RESTACT_MCP_OPENAPI URL fetch failure should still complete initialize, not fail startup ($BODY)"
  fi

  mcp_req tools/list '{}'

  # 15. tools/list shows demo__greet with the PERMISSIVE fallback schema — the fetch failure
  # left nothing to enrich with, so this must look identical to the no-RESTACT_MCP_OPENAPI-at-all
  # regression case (Round 2 below), not merely "not-crashed."
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | ($t.inputSchema.additionalProperties == true) and ($t.outputSchema == null)
    ' >/dev/null 2>&1; then
    ok "RESTACT_MCP_OPENAPI URL fetch failure: demo__greet keeps the permissive schema (degrade, don't fail)"
  else
    bad "RESTACT_MCP_OPENAPI URL fetch failure should degrade to permissive, not enrich or error ($BODY)"
  fi

  mcp_stop

  ### Startup-failure cases — RESTACT_MCP_OPENAPI pointing at a bad FILE is a config error (D1) ##
  # Both the nonexistent-path and unparseable-content cases go through
  # assert_openapi_startup_fails_fast (defined above m5_run_suite): a nonzero, fast (pre-timeout)
  # exit is the only passing shape, mirroring `RESTACT_MCP_HOSTS`'s duplicate-name/empty-URL
  # startup checks.

  # 16. A nonexistent RESTACT_MCP_OPENAPI file.
  assert_openapi_startup_fails_fast /nonexistent-m5-openapi.yaml "/nonexistent-m5-openapi.yaml (missing file)"

  # 17. A file that EXISTS but doesn't parse as YAML/JSON (the other half of D1's "missing or
  # unparseable file" startup-error clause — only the missing-file half was previously asserted).
  # The content is exactly `{garbage`: its first non-whitespace byte is `{`, which routes it to
  # the JSON parser, and `{garbage` is a deterministic JSON syntax error. Arbitrary "garbage"
  # text would NOT do — most such strings are valid YAML as a plain string scalar, making the
  # assert hinge on YAML-parser leniency rather than on D1's config-error contract.
  local garbage_file
  garbage_file=$(mktemp "${TMPDIR:-/tmp}/m5-affordances.XXXXXX")
  printf '%s' '{garbage' >"$garbage_file"
  assert_openapi_startup_fails_fast "$garbage_file" "$garbage_file (unparseable file)"
  rm -f "$garbage_file"

  ### Round 2 — no RESTACT_MCP_OPENAPI, same host, same route: the host's own generated document
  ### gives a verb that declares no schema a placeholder ("any object"), which says nothing about
  ### the result, so the tool keeps the permissive inputSchema and advertises no outputSchema. ###

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | ($t.inputSchema.additionalProperties == true) and ($t.outputSchema == null)
    ' >/dev/null 2>&1; then
    ok "no RESTACT_MCP_OPENAPI: demo__greet keeps the permissive inputSchema and gets no outputSchema from the host's placeholder"
  else
    bad "no-RESTACT_MCP_OPENAPI schema check failed ($BODY)"
  fi

  # (M5-R2, superseded by M3) with no RESTACT_MCP_OPENAPI configured, the spec resource IS
  # now listed too — it's backed by whichever document `openapi::resolve` landed on for
  # this host (env, advertised, or probed; see bridge.rs's `docs` field), not only an
  # operator-supplied one. Its mimeType is application/json here (the host's generated
  # document, not the YAML fixture Round 1 configured via RESTACT_MCP_OPENAPI).
  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      ([.result.resources[]? | select(.uri=="restact-mcp:spec/openapi")]) as $s
      | ($s | length) == 1
      and ($s[0].mimeType == "application/json")
    ' >/dev/null 2>&1; then
    ok "no RESTACT_MCP_OPENAPI: spec resource IS listed anyway (application/json, sourced from the host's own advertised doc, M3)"
  else
    bad "no-RESTACT_MCP_OPENAPI spec resource check failed ($BODY)"
  fi

  mcp_stop


  ### Round 3 — verb-declared schemas (ADR-0137 D8, restactd#808; feature `verb-schemas`) #####
  # A verb's own inputSchema/outputSchema wins over the OpenAPI-derived one. Needs a host with
  # the `verb-schemas` token (task 02); until it lands the deploys below are the red.

  # Echo the input bytes verbatim and declare them JSON: a verb returning a bare string would be
  # sent as text/plain, so the wrapped-string echo (assertion 20) would not be a JSON string.
  ECHO_JS='function invoke(input) { return input; }'

  # deploy_schema_js <route> <kind> <input-schema|""> <output-schema|""> -> RC/BODY
  deploy_schema_js() {
    local route="$1" kind="$2" ins="$3" outs="$4"
    local url="$BASE/act/modules?verb=$route&kind=$kind&lang=text/javascript&produces=application/json&wall_ms=30000"
    [ -n "$ins" ] && url="$url&input_schema=$(printf '%s' "$ins" | jq -sRr @uri)"
    [ -n "$outs" ] && url="$url&output_schema=$(printf '%s' "$outs" | jq -sRr @uri)"
    local out
    out=$(curl -gs -w $'\n%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "$ECHO_JS" "$url")
    RC="${out##*$'\n'}"
    BODY="${out%$'\n'*}"
  }

  OBJ_IN='{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}'
  OBJ_OUT='{"type":"object","properties":{"q":{"type":"string"}}}'
  deploy_schema_js "demo:typedObj" function "$OBJ_IN" "$OBJ_OUT"
  if [ "$RC" = 201 ]; then ok "seed demo:typedObj with input_schema+output_schema (201)"; else bad "seed demo:typedObj ($RC): $BODY"; fi
  deploy_schema_js "demo:typedStr" function '{"type":"string"}' ""
  if [ "$RC" = 201 ]; then ok "seed demo:typedStr with a string input_schema (201)"; else bad "seed demo:typedStr ($RC): $BODY"; fi

  # The OpenAPI fixture does not mention these routes; a declared schema must still be used
  # (precedence over a fixture entry is pinned by the tools.rs unit tests).
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_OPENAPI="$FIXTURE"
  mcp_req tools/list '{}'

  # 18. object-rooted declared schema is the tool's inputSchema, exactly; outputSchema too.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --argjson i "$OBJ_IN" --argjson o "$OBJ_OUT" '
      (.result.tools[] | select(.name=="demo__typedObj")) as $t
      | ($t.inputSchema == $i) and ($t.outputSchema == $o)
    ' >/dev/null 2>&1; then
    ok "demo__typedObj: tools/list inputSchema/outputSchema are exactly the declared schemas"
  else
    bad "demo__typedObj schemas not the declared ones ($BODY)"
  fi

  # 19. a string-typed input is wrapped as {input}; no outputSchema (none declared, none in doc).
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__typedStr")) as $t
      | $t.inputSchema == {"type":"object","properties":{"input":{"type":"string"}},
                           "required":["input"],"additionalProperties":false}
    ' >/dev/null 2>&1; then
    ok "demo__typedStr: tools/list shows the {input} wrapper around the string schema"
  else
    bad "demo__typedStr should be the {input} wrapper ($BODY)"
  fi

  # 20. tools/call on the wrapper: {"input":"hello"} returns the echoed JSON string.
  mcp_req tools/call '{"name":"demo__typedStr","arguments":{"input":"hello"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and ((.result.content[0].text | fromjson?) == "hello")
      and (.result.structuredContent == null)
    ' >/dev/null 2>&1; then
    ok "demo__typedStr call {input:\"hello\"} echoes the JSON string \"hello\" (body unwrapped)"
  else
    bad "demo__typedStr call should echo \"hello\" ($BODY)"
  fi

  # 21. negative: {} (missing input) is an MCP error, and so is a stray key (never silently dropped).
  mcp_req tools/call '{"name":"demo__typedStr","arguments":{}}'
  if refused_as params 'which is missing'; then
    ok "demo__typedStr call {} (no input) is an MCP error"
  else
    bad "demo__typedStr call {} should be an error ($BODY)"
  fi
  mcp_req tools/call '{"name":"demo__typedStr","arguments":{"input":"hello","stray":1}}'
  if refused_as params "unexpected argument 'stray'"; then
    ok "demo__typedStr call with an extra key is an MCP error (no silent drop)"
  else
    bad "demo__typedStr extra key should be an error ($BODY)"
  fi

  # 22. deploy_verb with input_schema gives a typed tool on the next tools/list.
  mcp_req tools/call "$(jq -nc --arg src "$ECHO_JS" --argjson i '{"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]}' \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"viaForge", kind:"function", source:$src, wall_ms:30000, input_schema:$i}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "deploy_verb with input_schema succeeds"
  else
    bad "deploy_verb with input_schema failed ($BODY)"
  fi
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__viaForge")) as $t
      | $t.inputSchema.properties.n.type == "integer" and ($t.inputSchema.required == ["n"])
    ' >/dev/null 2>&1; then
    ok "deploy_verb input_schema: the next tools/list shows the typed demo__viaForge tool"
  else
    bad "demo__viaForge should be typed after deploy_verb input_schema ($BODY)"
  fi

  # 23. an options redeploy through the bridge keeps the schemas (the carry-over).
  mcp_req tools/call "$(jq -nc --arg src "$ECHO_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"viaForge", kind:"function", source:$src, wall_ms:25000}}')"
  REDEPLOY_BODY="$BODY"
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$REDEPLOY_BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__viaForge")) | .inputSchema.properties.n.type == "integer"
    ' >/dev/null 2>&1; then
    ok "redeploy through deploy_verb keeps the declared inputSchema"
  else
    bad "redeploy dropped the declared inputSchema ($BODY)"
  fi

  mcp_stop

  stop_host
  section_done m5_run_suite
}

m5_run_suite

# === M6: Advertised OpenAPI ===
# M6 — the MCP bridge resolves its OpenAPI enrichment document FROM THE SERVER ITSELF
# (ADR-0054), instead of relying solely on an operator-supplied RESTACT_MCP_OPENAPI file/URL (M5).
# `openapi::resolve`'s per-host chain — env override > discovery-advertised `service.openapi` >
# conventional probe (`<base>/openapi.json` then `.yaml`) > none — means a plain
# `RESTACT_MCP_HOST_URL="$BASE"` bridge with NO RESTACT_MCP_OPENAPI configured takes
# what the host's own `GET /openapi.json` describes (`host/src/openapi_doc.rs`). This suite asserts three things
# the unit tests (`cli/src/mcp/openapi.rs`, synthetic discovery docs + a mock HTTP server) can't:
# against a REAL reference host, (1) the no-RESTACT_MCP_OPENAPI case really does enrich from the
# advertised doc, (2) an env override still wins when both are available, and (3) a bridge
# started while the host is down degrades gracefully and then picks up the document on its own,
# lazily, the moment the host comes up and a client calls tools/list again — no restart needed.
#
# The reference host's generated document gives a verb that declares no schema a placeholder, from
# which the bridge takes no `outputSchema`. So the hosts here start with RESTACT_OPENAPI_SPEC
# (ADR-0055), a base document that describes demo:greet's and mine:priv's responses with an
# `advertised` property: a tool whose `outputSchema` has it was enriched from the document the host
# advertises. Round 2 (env override) uses `fixtures/m5.openapi.yaml`, whose demo:greet has a real
# `name: string` input and no `advertised` output, so its shape proves the env document won.


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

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

m6_run_suite() {
  js_runner_or_fail || return 0
  local spec
  spec=$(mktemp "${TMPDIR:-/tmp}/m6-advertised.XXXXXX")
  jq -n '
    def op: {get: {responses: {"200": {description: "ok", content: {"application/json": {schema:
      {type: "object", properties: {advertised: {type: "string"}}}}}}}}};
    {openapi: "3.1.0", info: {title: "m6", version: "1"}, paths: {"/act/demo:greet": op, "/act/mine:priv": op}}' >"$spec"
  say "M6 — the bridge resolves its OpenAPI enrichment doc from the server itself (ADR-0054)"

  ### Round 1 — no RESTACT_MCP_OPENAPI at all: enrichment sourced from the host's own
  ### discovery-advertised /openapi.json ######################################################

  start_host RESTACT_OPENAPI_SPEC="$spec" || { bad "start_host failed to start"; return 0; }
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
  # 1. demo__greet carries the advertised document's outputSchema with NO RESTACT_MCP_OPENAPI configured.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | $t.outputSchema.properties.advertised.type == "string"
    ' >/dev/null 2>&1; then
    ok "no RESTACT_MCP_OPENAPI: demo__greet is enriched from the host's own advertised /openapi.json"
  else
    bad "no RESTACT_MCP_OPENAPI: demo__greet should be enriched from the discovery-advertised doc ($BODY)"
  fi

  mcp_stop

  ### Round 2 — RESTACT_MCP_OPENAPI env override still wins over the advertised doc ############

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_OPENAPI="$FIXTURE"
  mcp_req tools/list '{}'
  # 2. demo__greet's inputSchema matches the FIXTURE's real shape (a `name: string` property) —
  # a shape the advertised document does not have, so seeing it proves the env-configured doc took priority over the advertised one.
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

  force_stop_host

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
  start_host RESTACT_OPENAPI_SPEC="$spec" || { bad "start_host failed to start"; return 0; }
  deploy_js "demo:greet" function "" "" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet on the now-up host (201)"; else bad "seed demo:greet ($RC): $BODY"; fi

  mcp_req tools/list '{}'
  # 5. THE SAME bridge session's SECOND tools/list call now succeeds AND shows demo__greet
  # enriched — lazy re-resolution picked up the document the moment the
  # host came up, with no bridge restart in between.
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | $t.outputSchema.properties.advertised.type == "string"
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
  owner_jwt=$(mint_sub alice)
  start_host RESTACT_OPENAPI_SPEC="$spec" RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }
  req PUT "$BASE/act/mine" '{"s":"anchor"}' "$owner_jwt"
  is_2xx || bad "create mine object as alice ($RC): $BODY"
  deploy_js "mine:priv" function "" "$owner_jwt" 'function invoke() { return { ok: true }; }'
  if [ "$RC" = 201 ]; then ok "seed mine:priv as alice (201, born owner-only)"; else bad "seed mine:priv as alice ($RC): $BODY"; fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$owner_jwt"
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="mine__priv")) as $t
      | $t.outputSchema.properties.advertised.type == "string"
    ' >/dev/null 2>&1; then
    ok "owner bearer: mine__priv is listed AND enriched from the caller's own /openapi.json"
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
  rm -f "$spec"
  section_done m6_run_suite
}

m6_run_suite

# === M8: Static Invoke ===
# M8 — the static generic invokers. Built-in `call_function`/`call_action` MCP tools: invoke ANY verb by its raw
# REST:ACT route (function -> GET, action -> POST), kind resolved from the host's discovery
# document with a one-shot re-discovery when the route isn't in the bridge's catalog yet. The
# tool exists because the bridge cannot control CLIENT-side tool-list caching: an MCP client
# that snapshots tools/list at connect time never surfaces a dynamic tool registered after
# deploy_verb, however promptly the bridge emits notifications/tools/list_changed (a
# failure seen in a field run; see DESIGN.md's M8 section). This suite deploys JS verbs, so
# (like m2-forge.sh) it requires the js-runner.


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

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
# never seen the route when call_function names it — the refresh-on-unknown-route path.
TALLY_JS='function invoke(input) {
  return { tally: 42 };
}'

# Deploys fine (the host does no entry-point validation at deploy time — SPEC-GAPS (e)) but
# fails at CALL time: the host's problem response must ride through call_function verbatim as a
# tool error, exactly as it would through the route's own dynamic tool.
NO_ENTRY_JS='function notInvoke() { return {}; }'

run_invoke_loop_round() {
  js_runner_or_fail || return 0
  say "M8 — call_function/call_action: static schema, deploy-then-invoke without a re-list, out-of-band routes, action POST, unknown route, problem passthrough"

  start_host || { bad "start_host failed to start"; return 0; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # -- tools/list: both verb tools present with a REAL schema, before anything is deployed -------
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="call_function")) as $t
      | $t.inputSchema as $s
      | ($s.type == "object")
      and ($s.additionalProperties == false)
      and ($s.required == ["route"])
      and ($s.properties | keys == ["input","query","route"])
      and ($t.annotations.readOnlyHint == true)
      and ([.result.tools[].name] | index("invoke_verb")) == null
    ' >/dev/null 2>&1; then
    ok "tools/list: call_function is read-only with schema {route, input, query}, and invoke_verb is gone"
  else
    bad "tools/list call_function check failed: $BODY"
  fi
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="call_action")) as $t
      | $t.inputSchema as $s
      | ($s.additionalProperties == false)
      and ($s.required == ["route"])
      and ($s.properties | keys == ["idempotency_key","input","query","route"])
      and ($t.annotations.readOnlyHint != true)
      and (($t.annotations // {}) | has("destructiveHint") | not)
    ' >/dev/null 2>&1; then
    ok "tools/list: call_action has schema {route, input, query, idempotency_key} and no read-only or destructive hint"
  else
    bad "tools/list call_action check failed: $BODY"
  fi

  # -- deploy demo:shout via MCP; the success text must hand the agent the call_function recipe ----
  mcp_req tools/call "$(jq -nc --arg src "$SHOUT_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "call_function"; then
    ok "deploy_verb success text names call_function as the immediate-call path for cached-tool-list clients"
  else
    bad "deploy_verb success should name call_function ($BODY)"
  fi

  # -- the M4-field-failure scenario, fixed: call the fresh verb with NO tools/list re-list ------
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:shout","input":{"name":"forge"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.shout == "FORGE!"
    ' >/dev/null 2>&1; then
    ok "call_function demo:shout right after deploy, no re-list: runs (structuredContent.shout FORGE!)"
  else
    bad "call_function demo:shout after deploy ($MCP_ERR / $BODY)"
  fi

  # -- a route deployed OUT-OF-BAND (curl, not this session): refresh-on-unknown-route ------------
  deploy_js "demo:tally" function "" "" "$TALLY_JS"
  if is_2xx; then
    ok "seed: demo:tally deployed out-of-band via curl (bridge session has never seen it)"
  else
    bad "curl deploy of demo:tally failed (RC=$RC BODY=$BODY)"
  fi
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:tally"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.tally == 42
    ' >/dev/null 2>&1; then
    ok "call_function demo:tally (unknown to the bridge until now): re-discovers and runs"
  else
    bad "call_function demo:tally ($MCP_ERR / $BODY)"
  fi

  # -- an ACTION route goes out as POST (the host would refuse the wrong method) ------------------
  deploy_js "demo:save" action "" "" "$SAVE_JS"
  is_2xx || bad "curl deploy of demo:save failed (RC=$RC BODY=$BODY)"
  mcp_req tools/call '{"name":"call_action","arguments":{"route":"demo:save","input":{"note":"hi"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.saved == true
      and .result.structuredContent.note == "hi"
    ' >/dev/null 2>&1; then
    ok "call_action demo:save (action): POST method mapping, input passthrough"
  else
    bad "call_action demo:save ($MCP_ERR / $BODY)"
  fi

  # -- an unknown route is a clean JSON-RPC invalid-params naming the route ----------------------
  local tool
  for tool in call_function call_action; do
    mcp_req tools/call "{\"name\":\"$tool\",\"arguments\":{\"route\":\"demo:missing\"}}"
    if printf '%s' "$MCP_ERR" | jq -e '.code == -32602 and (.message | contains("demo:missing"))' >/dev/null 2>&1; then
      ok "$tool demo:missing: -32602 invalid params naming the route (never a blind guessed-method call)"
    else
      bad "$tool demo:missing should be -32602 naming the route ($MCP_ERR / $BODY)"
    fi
  done

  # -- an argument the tool does not list is refused by name, and nothing is written ---------------
  mcp_req tools/call '{"name":"put_object","arguments":{"path":"unlisted/probe","value":{"n":1},"ttl":"canary-4b7e"}}'
  local after
  after="$(curl -s -o /dev/null -w '%{http_code}' "$BASE/act/unlisted/probe")"
  if refused_as params "unexpected argument 'ttl'; nothing was sent" && [ "$after" = 404 ] \
      && ! printf '%s' "$BODY" | grep -q canary-4b7e; then
    ok "put_object with an unlisted argument: -32602 naming it, not its value, and the object was not written"
  else
    bad "put_object with an unlisted argument should be refused unsent (GET $after / $BODY)"
  fi

  # -- a tool with no property ignores the filler argument ----------------------------------------
  mcp_req tools/call '{"name":"host_features","arguments":{"random_string":"canary-4b7e"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and (.result.structuredContent.features | type == "array")
    ' >/dev/null 2>&1 && ! printf '%s' "$BODY" | grep -q canary-4b7e; then
    ok "host_features ignores random_string and does not echo it"
  else
    bad "host_features with random_string should answer as without it ($MCP_ERR / $BODY)"
  fi

  # -- the wrong kind is a tool error naming the other tool ---------------------------------------
  mcp_req tools/call '{"name":"call_action","arguments":{"route":"demo:tally"}}'
  if [ -z "$MCP_ERR" ] && refused_as tool 'call_function'; then
    ok "call_action on a function is refused, naming call_function"
  else
    bad "call_action demo:tally should name call_function ($MCP_ERR / $BODY)"
  fi
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:save","input":{"note":"no"}}}'
  if [ -z "$MCP_ERR" ] && refused_as tool 'call_action'; then
    ok "call_function on an action is refused, naming call_action"
  else
    bad "call_function demo:save should name call_action ($MCP_ERR / $BODY)"
  fi

  # -- a host problem rides through as a tool error with its status, same as a dynamic tool ------
  deploy_js "demo:noEntry" function "" "" "$NO_ENTRY_JS"
  is_2xx || bad "curl deploy of demo:noEntry failed (RC=$RC BODY=$BODY)"
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:noEntry"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true and (.result.structuredContent.status? == 422)
    ' >/dev/null 2>&1; then
    ok "call_function demo:noEntry: host 422 problem becomes a tool error carrying the status (bridge stays healthy)"
  else
    bad "call_function demo:noEntry should be a 422 tool error ($MCP_ERR / $BODY)"
  fi

  mcp_stop
  stop_host
  section_done run_invoke_loop_round
}

run_gated_bridge_round() {
  js_runner_or_fail || return 0
  say "M8 — deploy/data-write gates must NOT touch the verb tools: still listed, still callable"

  start_host || { bad "start_host failed to start"; return 0; }

  # Seed before the bridge starts — this round's bridge has no deploy tools at all.
  deploy_js "demo:shout" function "" "" "$SHOUT_JS"
  is_2xx || bad "curl seed of demo:shout failed (RC=$RC BODY=$BODY)"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY=false RESTACT_MCP_ALLOW_DATA_WRITES=false

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("call_function")) != null
      and ([.result.tools[].name] | index("call_action")) != null
      and ([.result.tools[].name] | index("deploy_verb")) == null
    ' >/dev/null 2>&1; then
    ok "tools/list: call_function and call_action present while deploy_verb is gated out"
  else
    bad "call_function and call_action should stay listed under both gates ($BODY)"
  fi

  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:shout","input":{"name":"gated"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and .result.structuredContent.shout == "GATED!"
    ' >/dev/null 2>&1; then
    ok "call_function still invokes under RESTACT_MCP_ALLOW_DEPLOY=false + RESTACT_MCP_ALLOW_DATA_WRITES=false"
  else
    bad "call_function under both gates ($MCP_ERR / $BODY)"
  fi

  mcp_stop
  stop_host
  section_done run_gated_bridge_round
}

run_invoke_loop_round
run_gated_bridge_round

force_stop_host
MCP_SECTIONS="m0_run_anonymous_round m0_run_auth_round m1_run_anonymous_round m1_run_auth_round run_gated_round run_forge_loop_round run_forge_loop_demo m5_run_suite m6_run_suite run_invoke_loop_round run_gated_bridge_round"
MCP_EXPECT_ROWS=134
summary
