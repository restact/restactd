#!/usr/bin/env bash
# M4 — transport, auth passthrough, multi-host. Round 1 proves stdio is untouched by M4 (the
# existing coproc client, no RESTACT_MCP_LISTEN). Rounds 2-3 drive the bridge's NEW Streamable HTTP
# transport directly with curl (there is no coproc client for it — see the http_* helpers below,
# additive to lib.sh, not replacing it): initialize -> `mcp-session-id` response header -> further
# POSTs carry that header -> per-request `Authorization: Bearer` passthrough overrides env bearers,
# proven on the SAME session per the m4-spike PoC transcript (m4-spike-report.md). Round 4 is
# multi-host (RESTACT_MCP_HOSTS): tool-name prefixing, per-host call routing, resources/list merging,
# and the deploy_verb `host` arg — all transport-orthogonal, so it runs over the existing stdio
# coproc client rather than HTTP.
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

HTTP_PORT="${HTTP_PORT:-18080}"
WIZ_JWT=$(mint '{"sub":"wiz","exp":9999999999}')
RIVAL_JWT=$(mint '{"sub":"rival","exp":9999999999}')

# --- second REST:ACT host (round 4 needs two hosts alive at once; lib.sh's start_host/stop_host
# assume a single $BASE, so this is suite-local rather than a change to lib.sh's existing
# helpers, which every earlier milestone suite still relies on staying single-host) -------------

PORT2="${RESTACT_TEST_PORT_2:-$((RESTACT_TEST_PORT + 1))}"   # second host: primary port + 1
BASE2="http://127.0.0.1:$PORT2"
HOST2_PID=""
DATA_DIR2=""

# start_host2 [ENV=VAL ...] -> a second restactd on port $PORT2. Mirrors lib.sh's start_host
# (stale-host guard, temp data dir, healthz poll) parameterized on BASE2/RESTACT_BIND instead of
# lib.sh's single $BASE/default bind.
start_host2() {
  test_host_kill_port "$PORT2"   # reap a leftover host 2 from an interrupted run
  if curl -fsS "$BASE2/healthz" >/dev/null 2>&1; then
    echo "stale host2 already answering $BASE2/healthz before start_host2"
    return 1
  fi
  DATA_DIR2=$(mktemp -d "${TMPDIR:-/tmp}/m4-transport.XXXXXX")
  env \
    RESTACT_DATA_DIR="$DATA_DIR2" \
    RESTACT_JS_RUNNER_WASM="$JS_RUNNER_WASM" \
    RESTACT_BIND="127.0.0.1:$PORT2" \
    "$@" "$HOST_BIN" >"$DATA_DIR2/host.log" 2>&1 &
  HOST2_PID=$!
  for _ in $(seq 1 150); do
    curl -fsS "$BASE2/healthz" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  echo "host2 failed to start; log:"
  cat "$DATA_DIR2/host.log"
  return 1
}

# stop_host2: same port-release-wait rationale as lib.sh's stop_host (round 4's two sub-rounds
# reuse port $PORT2 across restarts).
stop_host2() {
  if [ -n "$HOST2_PID" ]; then
    kill "$HOST2_PID" 2>/dev/null
    wait "$HOST2_PID" 2>/dev/null
    for _ in $(seq 1 50); do
      curl -fsS "$BASE2/healthz" >/dev/null 2>&1 || break
      sleep 0.1
    done
  fi
  [ -n "$DATA_DIR2" ] && rm -rf "$DATA_DIR2"
  HOST2_PID=""
  DATA_DIR2=""
}

# deploy_js_at <base> <route> <kind> <calls|""> <bearer|""> <src> -> lib.sh's deploy_js hardcodes
# $BASE (every suite before this one only ever drove one host); this is the same POST
# /v1/modules call parameterized on an explicit base URL, needed to seed host B in round 4.
deploy_js_at() {
  local base="$1" route="$2" kind="$3" calls="$4" bearer="$5" src="$6"
  local url="$base/v1/modules?verb=$route&kind=$kind&lang=text/javascript&wall_ms=30000"
  [ -n "$calls" ] && url="$url&calls=$calls"
  local args=(-gs -w $'\n%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "$src" "$url")
  [ -n "$bearer" ] && args+=(-H "authorization: Bearer $bearer")
  local out
  out=$(curl "${args[@]}")
  RC="${out##*$'\n'}"
  BODY="${out%$'\n'*}"
}

# --- Streamable HTTP client (rounds 2-3; curl-driven, one-shot per POST — there's no persistent
# process to keep a coproc around like mcp_start's stdio pipe, just a session id to carry) ------

is_2xx_code() { case "$1" in 2??) return 0;; *) return 1;; esac; }

HDRS=""

# http_post <url> <json-body> [bearer] [session-id] -> POST a JSON-RPC message to a Streamable
# HTTP /mcp endpoint. Sets RC (status), BODY (raw response body), and HDRS (response headers,
# \r-stripped, for header_value). WHY the Accept header is exactly this pair: verified empirically
# against the m4-spike PoC binary (rmcp 2.1.0's StreamableHttpService) that `Accept:
# application/json` alone gets 406 "Client must accept both application/json and
# text/event-stream" — only the pair is accepted (see m4-spike-report.md / this task's report for
# the full transcript this suite is based on).
http_post() {
  local url="$1" data="$2" bearer="${3:-}" sid="${4:-}"
  local hdrfile
  hdrfile=$(mktemp "${TMPDIR:-/tmp}/m4-transport.XXXXXX")
  local args=(-sS -D "$hdrfile" -X POST "$url" \
    -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' \
    -w $'\n%{http_code}' --data-binary "$data")
  [ -n "$bearer" ] && args+=(-H "Authorization: Bearer $bearer")
  [ -n "$sid" ] && args+=(-H "mcp-session-id: $sid")
  local out
  out=$(curl "${args[@]}")
  RC="${out##*$'\n'}"
  BODY="${out%$'\n'*}"
  HDRS=$(tr -d '\r' <"$hdrfile")
  rm -f "$hdrfile"
}

# header_value <name> -> the value of a response header from the last http_post's HDRS
# (case-insensitive; last match wins, matching curl -D's per-response-append behavior).
header_value() {
  printf '%s\n' "$HDRS" | grep -i "^$1:" | tail -1 | cut -d: -f2- | sed 's/^[[:space:]]*//'
}

# http_json [raw=$BODY] -> the JSON-RPC payload out of a Streamable HTTP response body. WHY: every
# JSON-RPC-returning POST observed against the spike PoC came back `Content-Type:
# text/event-stream` even though it's a single-shot POST response, not a long-lived stream — an
# empty heartbeat `data: ` frame precedes the real `data: {...}` payload (verified empirically;
# see m4-spike-report.md's transcript and this task's report). Also handles a bare JSON body
# defensively, in case a future rmcp version/config ever answers plain JSON instead.
http_json() {
  local raw="${1:-$BODY}" first
  first=$(printf '%s' "$raw" | head -c1)
  if [ "$first" = "{" ]; then
    printf '%s' "$raw"
  else
    printf '%s\n' "$raw" | grep '^data: {' | tail -1 | sed 's/^data: //'
  fi
}

HTTP_SID=""
INIT_RC=""
INIT_BODY=""

# http_mcp_init <url> [bearer] -> the initialize + notifications/initialized handshake (mirrors
# mcp_start's role for the stdio coproc). Captures the initialize response into INIT_RC/INIT_BODY
# BEFORE sending the notification (which would otherwise overwrite the shared RC/BODY globals),
# so a caller can still assert on the initialize response itself (round 2's assert 2). Sets
# HTTP_SID for every subsequent http_post call on this session. Returns 1 (without asserting —
# callers `bad` the round themselves) if the handshake never comes up at all, since every later
# assert in the round depends on it.
http_mcp_init() {
  local url="$1" bearer="${2:-}"
  http_post "$url" \
    '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}' \
    "$bearer"
  INIT_RC="$RC"
  INIT_BODY="$BODY"
  HTTP_SID=$(header_value mcp-session-id)
  if ! is_2xx_code "$INIT_RC" || [ -z "$HTTP_SID" ]; then
    return 1
  fi
  http_post "$url" '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$bearer" "$HTTP_SID"
}

# --- bridge-over-HTTP lifecycle (rounds 2-3; the bridge has no /healthz, so poll the TCP/HTTP
# listener itself) -------------------------------------------------------------------------------

wait_http_listening() {
  local hostport="$1"
  for _ in $(seq 1 150); do
    curl -sS -o /dev/null "http://$hostport/mcp" >/dev/null 2>&1
    [ $? -ne 7 ] && return 0
    sleep 0.1
  done
  return 1
}

BRIDGE_PID=""
BRIDGE_LOG=""

# start_http_bridge <port> [ENV=VAL ...] -> launches `restact mcp` with RESTACT_MCP_LISTEN=127.0.0.1:
# <port> in the background and waits for the listener to come up.
start_http_bridge() {
  local port="$1"
  shift
  test_host_kill_port "$port" 'restact'   # exact comm: never restactd; a stale bridge would satisfy wait_http_listening
  BRIDGE_LOG=$(mktemp "${TMPDIR:-/tmp}/m4-transport.XXXXXX")
  env RESTACT_MCP_LISTEN="127.0.0.1:$port" "$@" "$VBIN" mcp >"$BRIDGE_LOG" 2>&1 &
  BRIDGE_PID=$!
  if wait_http_listening "127.0.0.1:$port"; then
    return 0
  fi
  echo "HTTP bridge failed to start listening on 127.0.0.1:$port; log:"
  cat "$BRIDGE_LOG"
  return 1
}

# wait_http_released <hostport> -> block until a TCP connect to hostport is actually refused
# (curl exit 7), the inverse of wait_http_listening above. Bounded the same way lib.sh's stop_host
# bounds its /healthz-gone poll.
wait_http_released() {
  local hostport="$1"
  for _ in $(seq 1 50); do
    curl -sS -o /dev/null "http://$hostport/mcp" >/dev/null 2>&1
    [ $? -eq 7 ] && return 0
    sleep 0.1
  done
  return 1
}

# stop_http_bridge: kill the HTTP bridge and block until BOTH the process has exited AND the port
# has actually been released — same port-release-race rationale as lib.sh's stop_host (round 3
# rebinds the SAME $HTTP_PORT immediately after round 2 tears it down). `wait` alone only proves
# the process exited, not that the kernel gave up the listening socket; without the follow-up
# poll, round 3's start_http_bridge can lose a bind race against the still-closing round-2
# listener — exactly the class of failure lib.sh's stop_host comment documents for hosts.
stop_http_bridge() {
  if [ -n "$BRIDGE_PID" ]; then
    kill "$BRIDGE_PID" 2>/dev/null
    wait "$BRIDGE_PID" 2>/dev/null
    wait_http_released "127.0.0.1:$HTTP_PORT"
  fi
  [ -n "$BRIDGE_LOG" ] && rm -f "$BRIDGE_LOG"
  BRIDGE_PID=""
  BRIDGE_LOG=""
}

# Extend lib.sh's own `trap ... EXIT` (mcp_stop; stop_host) rather than losing it: every round
# below may start an HTTP bridge and/or a second host on top of what lib.sh already tracks.
trap 'stop_http_bridge; stop_host2; mcp_stop; stop_host' EXIT

# =================================================================================================
# Round 1 — stdio regression: a bridge started WITHOUT RESTACT_MCP_LISTEN still answers a stdio
# initialize exactly as M0-M3 (the existing coproc helpers are the whole proof; no new behavior).
# =================================================================================================

run_stdio_round() {
  say "M4 — stdio unchanged: no RESTACT_MCP_LISTEN -> bridge still answers a stdio initialize"

  start_host || exit 1

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  if [ "$(printf '%s' "$BODY" | jq -r '.result.serverInfo.name // ""')" = "restact-mcp" ]; then
    ok "stdio initialize unaffected by M4: serverInfo.name == restact-mcp with no RESTACT_MCP_LISTEN set"
  else
    bad "stdio initialize regression ($BODY)"
  fi

  mcp_stop
  stop_host
}

# =================================================================================================
# Round 2 — HTTP basic (single anonymous host): initialize, tools/list, tools/call, all over
# Streamable HTTP via curl.
# =================================================================================================

run_http_basic_round() {
  say "M4 — HTTP basic (single anonymous host): initialize, tools/list, tools/call over Streamable HTTP"

  start_host || exit 1

  local greet_js='function invoke(input) {
    var body = {};
    try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
    var who = (body && body.name) || "world";
    return { greeting: "hello-http " + who };
  }'
  deploy_js "demo:httpgreet" function "" "" "$greet_js"
  if [ "$RC" = 201 ]; then ok "seed demo:httpgreet (201)"; else bad "seed demo:httpgreet ($RC): $BODY"; fi

  if ! start_http_bridge "$HTTP_PORT" RESTACT_MCP_HOST_URL="$BASE"; then
    bad "HTTP bridge failed to start on 127.0.0.1:$HTTP_PORT (round 2's remaining asserts skipped)"
    stop_http_bridge
    stop_host
    return
  fi

  local url="http://127.0.0.1:$HTTP_PORT/mcp"
  if ! http_mcp_init "$url"; then
    bad "HTTP initialize/notifications handshake failed (RC=$INIT_RC sid=${HTTP_SID:-<empty>}): $INIT_BODY (round 2's remaining asserts skipped)"
    stop_http_bridge
    stop_host
    return
  fi

  if [ "$(http_json "$INIT_BODY" | jq -r '.result.serverInfo.name // ""')" = "restact-mcp" ]; then
    ok "HTTP initialize: 2xx + mcp-session-id response header + serverInfo.name == restact-mcp"
  else
    bad "HTTP initialize serverInfo (RC=$INIT_RC sid=${HTTP_SID:-<empty>}): $INIT_BODY"
  fi

  http_post "$url" '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '[.result.tools[].name] | index("demo__httpgreet") != null' >/dev/null 2>&1; then
    ok "HTTP tools/list: demo__httpgreet present (session id from initialize accepted)"
  else
    bad "HTTP tools/list ($BODY)"
  fi

  http_post "$url" '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"demo__httpgreet","arguments":{"name":"forge"}}}' "" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -q "hello-http forge"; then
    ok "HTTP tools/call demo__httpgreet: correct result over Streamable HTTP"
  else
    bad "HTTP tools/call demo__httpgreet ($BODY)"
  fi

  stop_http_bridge
  stop_host
}

# =================================================================================================
# Round 3 — auth passthrough (JWT host): the caller's own Authorization header overrides env
# bearers per request, on the SAME session — mirrors m0-bridge.sh's auth round but over HTTP, plus
# the spike's signature "two different bearers, one session" proof.
# =================================================================================================

run_http_auth_round() {
  say "M4 — HTTP auth passthrough (JWT host): per-request bearer overrides env, no leakage, per-request identity on one session"

  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1

  local secret_js='function invoke() { return { secret: "top-secret" }; }'
  # This host signs tokens: strict object binding by default (restact#282), so wiz creates the object first.
  req PUT "$BASE/v1/demo" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create demo object as wiz ($RC): $BODY"
  deploy_js "demo:secret" function "" "$WIZ_JWT" "$secret_js"
  if [ "$RC" = 201 ]; then ok "seed demo:secret as wiz (201)"; else bad "seed demo:secret as wiz ($RC): $BODY"; fi

  req PUT "$BASE/v1/demo:secret/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
  if is_2xx; then
    ok "restrict demo:secret execute to sub:wiz ($RC)"
  else
    bad "PUT demo:secret/policy ($RC): $BODY"
  fi

  # The bridge itself gets NO env bearer here — the whole point of this round is that the HTTP
  # caller's own header is what authorizes each call, not something the operator configured.
  if ! start_http_bridge "$HTTP_PORT" RESTACT_MCP_HOST_URL="$BASE"; then
    bad "HTTP bridge failed to start on 127.0.0.1:$HTTP_PORT (round 3's remaining asserts skipped)"
    stop_http_bridge
    stop_host
    return
  fi

  local url="http://127.0.0.1:$HTTP_PORT/mcp"
  if ! http_mcp_init "$url"; then
    bad "HTTP initialize/notifications handshake failed (RC=$INIT_RC): $INIT_BODY (round 3's remaining asserts skipped)"
    stop_http_bridge
    stop_host
    return
  fi

  # -- assert 5: the caller's own Authorization header authorizes the call (env has no bearer) --
  http_post "$url" '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"demo__secret","arguments":{}}}' "$WIZ_JWT" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -q "top-secret"; then
    ok "tools/call demo__secret WITH Authorization: Bearer wiz-jwt succeeds (per-request passthrough)"
  else
    bad "tools/call demo__secret with wiz bearer ($BODY)"
  fi

  # ADR-0139: the host lists a verb only to a caller who may read or invoke it, so the anonymous and
  # rival callers have no demo__secret tool. The denial cells below call invoke_verb with the route,
  # which reaches the host's own execute gate (401 for anonymous, 403 for an authenticated
  # non-matching identity) instead of an "unknown tool" error from the bridge.
  # -- assert 6: no header -> anonymous fallback, NOT an env bearer that was never set --
  http_post "$url" '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"invoke_verb","arguments":{"route":"demo:secret"}}}' "" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -qiE '401|unauthorized'; then
    ok "invoke_verb demo:secret WITHOUT Authorization: tool error carrying 401 (anonymous fallback, no env-bearer leakage)"
  else
    bad "invoke_verb demo:secret without bearer should be denied 401 ($BODY)"
  fi

  # -- assert 7 (recommended by the brief): a DIFFERENT identity's bearer on the SAME session,
  # denied distinctly (403, authenticated-but-non-matching per ADR-0017 — same convention
  # m0-bridge.sh's auth round comment cites) — proves auth really is resolved per REQUEST, not
  # bound to the session the way Mcp-Session-Id might naively suggest.
  http_post "$url" '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"invoke_verb","arguments":{"route":"demo:secret"}}}' "$RIVAL_JWT" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -qiE '403|forbidden'; then
    ok "invoke_verb demo:secret WITH a different identity (rival) on the SAME session: denied per-request (403) — proves per-request auth, not session-bound"
  else
    bad "invoke_verb demo:secret with rival bearer should be 403 ($BODY)"
  fi

  # -- assert 7a: a non-viewer's tools/list omits the tool (ADR-0139), while the owner's lists it.
  http_post "$url" '{"jsonrpc":"2.0","id":30,"method":"tools/list","params":{}}' "$RIVAL_JWT" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '[.result.tools[].name] | index("demo__secret") == null' >/dev/null 2>&1; then
    ok "tools/list WITH the rival bearer omits demo__secret (a non-viewer is not listed the verb)"
  else
    bad "tools/list with rival bearer should omit demo__secret ($BODY)"
  fi

  # -- assert 7b/7c: header OVERRIDES a CONFIGURED env bearer, not just "fills in when env is
  # unset". WHY this pair exists: every assert above (5, 6, 7) starts the bridge with NO env
  # bearer at all, so "header present -> success" is equally consistent with correct
  # header-overrides-env precedence AND with a buggy env-before-header resolution that just
  # never had an env value to prefer — the two are indistinguishable without a case where a
  # configured env bearer would itself be denied. Restart the bridge WITH
  # RESTACT_MCP_BEARER=<rival> (a bearer demo:secret's policy denies, per assert 7's 403 above) and
  # prove the caller's OWN wiz header still succeeds — that only happens if per-request
  # Authorization genuinely overrides the configured env bearer, mirroring the bearer resolution
  # order in DESIGN.md (header, step 1, beats RESTACT_MCP_BEARER, step 3).
  stop_http_bridge
  if ! start_http_bridge "$HTTP_PORT" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$RIVAL_JWT" RESTACT_MCP_ALLOW_SHARED_LISTENER=1; then
    bad "HTTP bridge (configured env bearer=rival) failed to start on 127.0.0.1:$HTTP_PORT (override-precedence asserts skipped)"
    stop_http_bridge
    stop_host
    return
  fi

  if ! http_mcp_init "$url"; then
    bad "HTTP initialize/notifications handshake failed with env bearer configured (RC=$INIT_RC): $INIT_BODY (override-precedence asserts skipped)"
    stop_http_bridge
    stop_host
    return
  fi

  http_post "$url" '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"demo__secret","arguments":{}}}' "$WIZ_JWT" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -q "top-secret"; then
    ok "tools/call demo__secret WITH Authorization: Bearer wiz-jwt succeeds even though the CONFIGURED env bearer (rival) would itself be denied — header genuinely OVERRIDES env, not mere passthrough-when-unset"
  else
    bad "tools/call demo__secret with wiz header should override a configured rival env bearer ($BODY)"
  fi

  # -- assert 7c (pairs with 7b; the inverse drops out naturally with the bridge already up on
  # this env): no header -> the CONFIGURED env bearer (rival) is actually used, and denied,
  # confirming the env fallback is live rather than silently ignored in both directions.
  http_post "$url" '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"invoke_verb","arguments":{"route":"demo:secret"}}}' "" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -qiE '403|forbidden'; then
    ok "invoke_verb demo:secret WITHOUT Authorization header: configured env bearer (rival) is used and denied (403) — confirms env fallback is live, not inert"
  else
    bad "invoke_verb demo:secret without header should fall back to configured rival env bearer and be denied 403 ($BODY)"
  fi

  stop_http_bridge
  stop_host
}

# =================================================================================================
# Round 4 — multi-host: two REST:ACT hosts, tool-name prefixing, per-host call routing,
# resources/list merge, deploy_verb's host arg, and per-host bearer env resolution. Transport-
# orthogonal, so this drives the bridge over stdio (the existing coproc client), not HTTP.
# =================================================================================================

run_multihost_anonymous_round() {
  say "M4 — multi-host (anonymous): tool prefixing, per-host call routing, resources/list merge, deploy_verb host arg"

  start_host || exit 1
  start_host2 || exit 1

  local mh_a_js='function invoke() { return { who: "host-a" }; }'
  local mh_b_js='function invoke() { return { who: "host-b" }; }'

  deploy_js "mh:thing" function "" "" "$mh_a_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host A (201)"; else bad "seed mh:thing host A ($RC): $BODY"; fi

  deploy_js_at "$BASE2" "mh:thing" function "" "" "$mh_b_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host B (201)"; else bad "seed mh:thing host B ($RC): $BODY"; fi

  req PUT "$BASE/v1/data/alphaObj" '{"marker":"alpha-data"}'
  if [ "$RC" = 204 ]; then ok "seed data/alphaObj on host A (204)"; else bad "seed data/alphaObj host A ($RC): $BODY"; fi

  req PUT "$BASE2/v1/data/betaObj" '{"marker":"beta-data"}'
  if [ "$RC" = 204 ]; then ok "seed data/betaObj on host B (204)"; else bad "seed data/betaObj host B ($RC): $BODY"; fi

  mcp_start RESTACT_MCP_HOSTS="alpha=$BASE,beta=$BASE2"

  # -- assert 8: tools/list shows both alpha--/beta-- prefixed sets; built-ins stay unprefixed --
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("alpha--mh__thing")) != null
      and ([.result.tools[].name] | index("beta--mh__thing")) != null
    ' >/dev/null 2>&1; then
    ok "tools/list: alpha--mh__thing and beta--mh__thing both present (multi-host tool prefixing)"
  else
    bad "tools/list multi-host prefixing ($BODY)"
  fi

  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      ([.result.tools[] | select(.name=="deploy_verb")] | length) == 1
      and ([.result.tools[] | select(.name=="delete_verb")] | length) == 1
    ' >/dev/null 2>&1; then
    ok "tools/list: deploy_verb/delete_verb each appear exactly once, unprefixed, in multi-host mode"
  else
    bad "tools/list built-ins should stay unprefixed and singular in multi-host mode ($BODY)"
  fi

  # -- assert 9: calling alpha's tool hits host A, beta's hits host B (distinct seeded output) --
  mcp_req tools/call '{"name":"alpha--mh__thing","arguments":{}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "host-a"; then
    ok "tools/call alpha--mh__thing routes to host A (distinct seeded output host-a)"
  else
    bad "tools/call alpha--mh__thing ($BODY)"
  fi

  mcp_req tools/call '{"name":"beta--mh__thing","arguments":{}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "host-b"; then
    ok "tools/call beta--mh__thing routes to host B (distinct seeded output host-b)"
  else
    bad "tools/call beta--mh__thing ($BODY)"
  fi

  # -- assert 10: resources/list merges both hosts, alpha:/beta: name prefixes, absolute per-host
  # URIs (the M1 residual this closes: list_resources used to be first-host-only) --
  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg ua "$BASE/v1/data/alphaObj" --arg ub "$BASE2/v1/data/betaObj" '
      ([.result.resources[]? | select(.uri == $ua) | .name] | index("alpha:data/alphaObj")) != null
      and ([.result.resources[]? | select(.uri == $ub) | .name] | index("beta:data/betaObj")) != null
    ' >/dev/null 2>&1; then
    ok "resources/list merges both hosts: alpha:/beta: name prefixes, absolute per-host URIs"
  else
    bad "resources/list multi-host merge ($BODY)"
  fi

  # -- assert 11: deploy_verb's optional host arg lands the verb on THAT host, not the default one --
  mcp_req tools/call "$(jq -nc --arg src 'function invoke() { return { landed: "beta" }; }' \
    '{name:"deploy_verb", arguments:{object:"forge", verb:"stamp", kind:"function", source:$src, wall_ms:30000, host:"beta"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "deploy_verb forge:stamp with host:beta: success"
  else
    bad "deploy_verb forge:stamp host:beta ($BODY)"
  fi

  req GET "$BASE2/v1/forge:stamp"
  if is_2xx && printf '%s' "$BODY" | jq -e '.landed == "beta"' >/dev/null 2>&1; then
    ok "deploy_verb host:beta actually landed on host B (curl GET host B's forge:stamp)"
  else
    bad "forge:stamp not found on host B after deploy_verb host:beta ($RC): $BODY"
  fi

  req GET "$BASE/v1/forge:stamp"
  if [ "$RC" = 404 ]; then
    ok "forge:stamp did NOT land on host A (the default) when host:beta was explicitly given"
  else
    bad "forge:stamp unexpectedly present on host A ($RC): $BODY"
  fi

  mcp_stop
  stop_host2
  stop_host
}

run_multihost_bearer_round() {
  say "M4 — multi-host: per-host bearer env resolution (RESTACT_MCP_BEARER_ALPHA, no global RESTACT_MCP_BEARER)"

  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  start_host2 RESTACT_JWT_SECRET="$SECRET" || exit 1

  local mh_a_js='function invoke() { return { who: "host-a" }; }'
  local mh_b_js='function invoke() { return { who: "host-b" }; }'

  # Both hosts sign tokens: strict object binding by default (restact#282), so wiz creates `mh` on each first.
  req PUT "$BASE/v1/mh" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create mh object on host A as wiz ($RC): $BODY"
  req PUT "$BASE2/v1/mh" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create mh object on host B as wiz ($RC): $BODY"
  deploy_js "mh:thing" function "" "$WIZ_JWT" "$mh_a_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host A as wiz (201)"; else bad "seed mh:thing host A as wiz ($RC): $BODY"; fi
  req PUT "$BASE/v1/mh:thing/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
  if is_2xx; then ok "restrict mh:thing execute to sub:wiz on host A ($RC)"; else bad "PUT mh:thing/policy host A ($RC): $BODY"; fi

  deploy_js_at "$BASE2" "mh:thing" function "" "$WIZ_JWT" "$mh_b_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host B as wiz (201)"; else bad "seed mh:thing host B as wiz ($RC): $BODY"; fi
  req PUT "$BASE2/v1/mh:thing/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
  if is_2xx; then ok "restrict mh:thing execute to sub:wiz on host B ($RC)"; else bad "PUT mh:thing/policy host B ($RC): $BODY"; fi

  # No global RESTACT_MCP_BEARER: only alpha gets an env bearer, via the per-host override.
  mcp_start RESTACT_MCP_HOSTS="alpha=$BASE,beta=$BASE2" RESTACT_MCP_BEARER_ALPHA="$WIZ_JWT"

  # -- assert 12a: RESTACT_MCP_BEARER_ALPHA supplies the owner bearer for host alpha --
  mcp_req tools/call '{"name":"alpha--mh__thing","arguments":{}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "alpha--mh__thing succeeds: RESTACT_MCP_BEARER_ALPHA supplies host alpha's bearer"
  else
    bad "alpha--mh__thing with RESTACT_MCP_BEARER_ALPHA ($BODY)"
  fi

  # -- assert 12b: the alpha-only override does NOT leak to beta (no global RESTACT_MCP_BEARER) --
  # ADR-0139: anonymous has no beta--mh__thing tool (the host lists a verb only to a caller who may
  # read or invoke it), so the denial is read off invoke_verb with the route, which reaches the
  # host's own execute gate.
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"mh:thing","host":"beta"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -qiE '401|unauthorized'; then
    ok "invoke_verb mh:thing on beta denied anonymous: RESTACT_MCP_BEARER_ALPHA does not leak to host beta"
  else
    bad "invoke_verb mh:thing on beta should be denied anonymous ($BODY)"
  fi

  mcp_stop
  stop_host2
  stop_host
}

# =================================================================================================
# Round 5 — one HTTP bridge, two callers: each caller's tools/list is computed for its own bearer
# (ADR-0139 D6). alice and bob each own a verb that only they may read or invoke. Concurrent
# tools/list calls as each of them, on one bridge, never return the other's private tool.
# =================================================================================================

run_http_catalog_round() {
  say "M4 — HTTP per-caller catalog (JWT host): concurrent tools/list as alice and bob never cross"

  local alice_jwt bob_jwt
  alice_jwt=$(mint '{"sub":"alice","exp":9999999999}')
  bob_jwt=$(mint '{"sub":"bob","exp":9999999999}')

  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1

  # Strict object binding is the default on a host that signs tokens: each owner creates the
  # object first. A verb uploaded through POST /v1/modules is born owner-only for read and execute.
  local who jwt
  for who in alice bob; do
    jwt="$alice_jwt"; [ "$who" = bob ] && jwt="$bob_jwt"
    req PUT "$BASE/v1/cat$who" '{"s":"anchor"}' "$jwt"
    is_2xx || bad "create cat$who object as $who ($RC): $BODY"
    deploy_js "cat$who:priv" function "" "$jwt" 'function invoke() { return { ok: true }; }'
    if [ "$RC" = 201 ]; then ok "seed cat$who:priv as $who (201, born owner-only)"; else bad "seed cat$who:priv as $who ($RC): $BODY"; fi
  done

  if ! start_http_bridge "$HTTP_PORT" RESTACT_MCP_HOST_URL="$BASE"; then
    bad "HTTP bridge failed to start on 127.0.0.1:$HTTP_PORT (round 5 skipped)"
    stop_http_bridge
    stop_host
    return
  fi

  local url="http://127.0.0.1:$HTTP_PORT/mcp"
  # One session per request (six per caller), initialised first and then all listed at once, so a
  # catalog cached for one caller and served to the other shows up as a crossed name.
  local sids_a=() sids_b=() i
  for i in 1 2 3 4 5 6; do
    if ! http_mcp_init "$url" "$alice_jwt"; then bad "alice handshake $i failed (RC=$INIT_RC): $INIT_BODY"; stop_http_bridge; stop_host; return; fi
    sids_a+=("$HTTP_SID")
    if ! http_mcp_init "$url" "$bob_jwt"; then bad "bob handshake $i failed (RC=$INIT_RC): $INIT_BODY"; stop_http_bridge; stop_host; return; fi
    sids_b+=("$HTTP_SID")
  done

  local out; out=$(mktemp -d "${TMPDIR:-/tmp}/m4-transport.XXXXXX")
  local list='{"jsonrpc":"2.0","id":9,"method":"tools/list"}' pids=()
  for i in 1 2 3 4 5 6; do
    ( curl -sS -X POST "$url" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
        -H "Authorization: Bearer $alice_jwt" -H "mcp-session-id: ${sids_a[$((i - 1))]}" --data-binary "$list" >"$out/a$i" 2>&1 ) &
    pids+=($!)
    ( curl -sS -X POST "$url" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
        -H "Authorization: Bearer $bob_jwt" -H "mcp-session-id: ${sids_b[$((i - 1))]}" --data-binary "$list" >"$out/b$i" 2>&1 ) &
    pids+=($!)
  done
  wait "${pids[@]}"   # only the curls: a bare wait would also wait on the host and the bridge

  local sample='' names a_has_own=0 a_sees_bob=0 b_has_own=0 b_sees_alice=0 empty=0
  for i in 1 2 3 4 5 6; do
    names=$(http_json "$(cat "$out/a$i")" | jq -r '.result.tools[]?.name' 2>/dev/null)
    [ -z "$names" ] && { empty=$((empty + 1)); sample=$(head -c 300 "$out/a$i"); }
    printf '%s\n' "$names" | grep -qx 'catalice__priv' && a_has_own=$((a_has_own + 1))
    printf '%s\n' "$names" | grep -qx 'catbob__priv' && a_sees_bob=$((a_sees_bob + 1))
    names=$(http_json "$(cat "$out/b$i")" | jq -r '.result.tools[]?.name' 2>/dev/null)
    [ -z "$names" ] && empty=$((empty + 1))
    printf '%s\n' "$names" | grep -qx 'catbob__priv' && b_has_own=$((b_has_own + 1))
    printf '%s\n' "$names" | grep -qx 'catalice__priv' && b_sees_alice=$((b_sees_alice + 1))
  done
  rm -rf "$out"

  # Vacuity guards: every list answered, and each caller sees its own verb, so an empty or
  # failed response cannot make the negative asserts pass.
  if [ "$empty" -eq 0 ]; then ok "all 12 concurrent tools/list calls returned tools"; else bad "$empty of 12 tools/list calls returned no tools (sample: $sample)"; fi
  if [ "$a_has_own" -eq 6 ]; then ok "alice's tools/list includes catalice__priv (6/6)"; else bad "alice's tools/list included catalice__priv in $a_has_own of 6"; fi
  if [ "$b_has_own" -eq 6 ]; then ok "bob's tools/list includes catbob__priv (6/6)"; else bad "bob's tools/list included catbob__priv in $b_has_own of 6"; fi
  if [ "$b_sees_alice" -eq 0 ]; then ok "bob's tools/list never returns alice's private tool"; else bad "bob's tools/list returned catalice__priv in $b_sees_alice of 6"; fi
  if [ "$a_sees_bob" -eq 0 ]; then ok "alice's tools/list never returns bob's private tool"; else bad "alice's tools/list returned catbob__priv in $a_sees_bob of 6"; fi

  stop_http_bridge
  stop_host
}

run_stdio_round
run_http_basic_round
run_http_auth_round
run_multihost_anonymous_round
run_multihost_bearer_round
run_http_catalog_round

summary
