#!/usr/bin/env bash
# Consolidated MCP Transport Suite: M4 transport/multi-host, M12 listen, M13 prefix.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner
command -v python3 >/dev/null 2>&1 || { echo "python3 not found"; exit 2; }
[ -x "$VBIN" ] || { echo "restact not built at $VBIN; build: cargo build -p restact"; exit 2; }
PROXY_PORT="${PROXY_PORT:-$((RESTACT_TEST_PORT + 1))}"
if test_host_port_in_use "$PROXY_PORT"; then
  echo "port $PROXY_PORT (the proxy's) is in use; set PROXY_PORT"
  exit 2
fi

test_host_kill_port
test_host_preflight

# === M4: Transport & Multi-Host ===
# M4 — transport, auth passthrough, multi-host. Round 1 proves stdio is untouched by M4 (the
# existing coproc client, no RESTACT_MCP_LISTEN). Rounds 2-3 drive the bridge's NEW Streamable HTTP
# transport directly with curl (there is no coproc client for it — see the http_* helpers below,
# additive to lib.sh, not replacing it): initialize -> `mcp-session-id` response header -> further
# POSTs carry that header -> per-request `Authorization: Bearer` passthrough overrides env bearers,
# proven on the SAME session per the m4-spike PoC transcript (m4-spike-report.md). Round 4 is
# multi-host (RESTACT_MCP_HOSTS): tool-name prefixing, per-host call routing, resources/list merging,
# and the deploy_verb `host` arg — all transport-orthogonal, so it runs over the existing stdio
# coproc client rather than HTTP.


# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

HTTP_PORT="${HTTP_PORT:-18080}"
WIZ_JWT=$(mint_sub wiz)
RIVAL_JWT=$(mint_sub rival)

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
# /act/modules call parameterized on an explicit base URL, needed to seed host B in round 4.
deploy_js_at() {
  local base="$1" route="$2" kind="$3" calls="$4" bearer="$5" src="$6"
  local url="$base/act/modules?verb=$route&kind=$kind&lang=text/javascript&wall_ms=30000"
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
trap 'stop_http_bridge; stop_host2; mcp_stop; force_stop_host' EXIT

# =================================================================================================
# Round 1 — stdio regression: a bridge started WITHOUT RESTACT_MCP_LISTEN still answers a stdio
# initialize exactly as M0-M3 (the existing coproc helpers are the whole proof; no new behavior).
# =================================================================================================

run_stdio_round() {
  say "M4 — stdio unchanged: no RESTACT_MCP_LISTEN -> bridge still answers a stdio initialize"

  start_host || { bad "start_host failed to start"; return 0; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  if [ "$(printf '%s' "$BODY" | jq -r '.result.serverInfo.name // ""')" = "restact-mcp" ]; then
    ok "stdio initialize unaffected by M4: serverInfo.name == restact-mcp with no RESTACT_MCP_LISTEN set"
  else
    bad "stdio initialize regression ($BODY)"
  fi

  mcp_stop
  stop_host
  section_done run_stdio_round
}

# =================================================================================================
# Round 2 — HTTP basic (single anonymous host): initialize, tools/list, tools/call, all over
# Streamable HTTP via curl.
# =================================================================================================

run_http_basic_round() {
  say "M4 — HTTP basic (single anonymous host): initialize, tools/list, tools/call over Streamable HTTP"

  start_host || { bad "start_host failed to start"; return 0; }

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
  section_done run_http_basic_round
}

# =================================================================================================
# Round 3 — auth passthrough (JWT host): the caller's own Authorization header overrides env
# bearers per request, on the SAME session — mirrors m0-bridge.sh's auth round but over HTTP, plus
# the spike's signature "two different bearers, one session" proof.
# =================================================================================================

run_http_auth_round() {
  say "M4 — HTTP auth passthrough (JWT host): per-request bearer overrides env, no leakage, per-request identity on one session"

  start_host RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }

  local secret_js='function invoke() { return { secret: "top-secret" }; }'
  # This host signs tokens: strict object binding by default (restact#282), so wiz creates the object first.
  req PUT "$BASE/act/demo" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create demo object as wiz ($RC): $BODY"
  deploy_js "demo:secret" function "" "$WIZ_JWT" "$secret_js"
  if [ "$RC" = 201 ]; then ok "seed demo:secret as wiz (201)"; else bad "seed demo:secret as wiz ($RC): $BODY"; fi

  req PUT "$BASE/act/demo:secret/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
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
  # rival callers have no demo__secret tool. The denial cells below call call_function with the route,
  # which reaches the host's own execute gate (401 for anonymous, 403 for an authenticated
  # non-matching identity) instead of an "unknown tool" error from the bridge.
  # -- assert 6: no header -> anonymous fallback, NOT an env bearer that was never set --
  http_post "$url" '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"call_function","arguments":{"route":"demo:secret"}}}' "" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -qiE '401|unauthorized'; then
    ok "call_function demo:secret WITHOUT Authorization: tool error carrying 401 (anonymous fallback, no env-bearer leakage)"
  else
    bad "call_function demo:secret without bearer should be denied 401 ($BODY)"
  fi

  # -- assert 7 (recommended by the brief): a DIFFERENT identity's bearer on the SAME session,
  # denied distinctly (403, authenticated-but-non-matching per ADR-0017 — same convention
  # m0-bridge.sh's auth round comment cites) — proves auth really is resolved per REQUEST, not
  # bound to the session the way Mcp-Session-Id might naively suggest.
  http_post "$url" '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"call_function","arguments":{"route":"demo:secret"}}}' "$RIVAL_JWT" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -qiE '403|forbidden'; then
    ok "call_function demo:secret WITH a different identity (rival) on the SAME session: denied per-request (403) — proves per-request auth, not session-bound"
  else
    bad "call_function demo:secret with rival bearer should be 403 ($BODY)"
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
  http_post "$url" '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"call_function","arguments":{"route":"demo:secret"}}}' "" "$HTTP_SID"
  if is_2xx && printf '%s' "$(http_json)" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$(http_json)" | grep -qiE '403|forbidden'; then
    ok "call_function demo:secret WITHOUT Authorization header: configured env bearer (rival) is used and denied (403) — confirms env fallback is live, not inert"
  else
    bad "call_function demo:secret without header should fall back to configured rival env bearer and be denied 403 ($BODY)"
  fi

  stop_http_bridge
  stop_host
  section_done run_http_auth_round
}

# =================================================================================================
# Round 4 — multi-host: two REST:ACT hosts, tool-name prefixing, per-host call routing,
# resources/list merge, deploy_verb's host arg, and per-host bearer env resolution. Transport-
# orthogonal, so this drives the bridge over stdio (the existing coproc client), not HTTP.
# =================================================================================================

run_multihost_anonymous_round() {
  say "M4 — multi-host (anonymous): tool prefixing, per-host call routing, resources/list merge, deploy_verb host arg"

  start_host || { bad "start_host failed to start"; return 0; }
  start_host2 || { bad "start_host2 failed to start"; return 0; }

  local mh_a_js='function invoke() { return { who: "host-a" }; }'
  local mh_b_js='function invoke() { return { who: "host-b" }; }'

  deploy_js "mh:thing" function "" "" "$mh_a_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host A (201)"; else bad "seed mh:thing host A ($RC): $BODY"; fi

  deploy_js_at "$BASE2" "mh:thing" function "" "" "$mh_b_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host B (201)"; else bad "seed mh:thing host B ($RC): $BODY"; fi

  req PUT "$BASE/act/data/alphaObj" '{"marker":"alpha-data"}'
  if [ "$RC" = 201 ]; then ok "seed data/alphaObj on host A (201)"; else bad "seed data/alphaObj host A ($RC): $BODY"; fi

  req PUT "$BASE2/act/data/betaObj" '{"marker":"beta-data"}'
  if [ "$RC" = 201 ]; then ok "seed data/betaObj on host B (201)"; else bad "seed data/betaObj host B ($RC): $BODY"; fi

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
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg ua "$BASE/act/data/alphaObj" --arg ub "$BASE2/act/data/betaObj" '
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

  req GET "$BASE2/act/forge:stamp"
  if is_2xx && printf '%s' "$BODY" | jq -e '.landed == "beta"' >/dev/null 2>&1; then
    ok "deploy_verb host:beta actually landed on host B (curl GET host B's forge:stamp)"
  else
    bad "forge:stamp not found on host B after deploy_verb host:beta ($RC): $BODY"
  fi

  req GET "$BASE/act/forge:stamp"
  if [ "$RC" = 404 ]; then
    ok "forge:stamp did NOT land on host A (the default) when host:beta was explicitly given"
  else
    bad "forge:stamp unexpectedly present on host A ($RC): $BODY"
  fi

  mcp_stop
  stop_host2
  stop_host
  section_done run_multihost_anonymous_round
}

run_multihost_bearer_round() {
  say "M4 — multi-host: per-host bearer env resolution (RESTACT_MCP_BEARER_ALPHA, no global RESTACT_MCP_BEARER)"

  start_host RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }
  start_host2 RESTACT_JWT_SECRET="$SECRET" || { bad "start_host2 failed to start"; return 0; }

  local mh_a_js='function invoke() { return { who: "host-a" }; }'
  local mh_b_js='function invoke() { return { who: "host-b" }; }'

  # Both hosts sign tokens: strict object binding by default (restact#282), so wiz creates `mh` on each first.
  req PUT "$BASE/act/mh" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create mh object on host A as wiz ($RC): $BODY"
  req PUT "$BASE2/act/mh" '{"s":"anchor"}' "$WIZ_JWT"
  is_2xx || bad "create mh object on host B as wiz ($RC): $BODY"
  deploy_js "mh:thing" function "" "$WIZ_JWT" "$mh_a_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host A as wiz (201)"; else bad "seed mh:thing host A as wiz ($RC): $BODY"; fi
  req PUT "$BASE/act/mh:thing/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
  if is_2xx; then ok "restrict mh:thing execute to sub:wiz on host A ($RC)"; else bad "PUT mh:thing/policy host A ($RC): $BODY"; fi

  deploy_js_at "$BASE2" "mh:thing" function "" "$WIZ_JWT" "$mh_b_js"
  if [ "$RC" = 201 ]; then ok "seed mh:thing on host B as wiz (201)"; else bad "seed mh:thing host B as wiz ($RC): $BODY"; fi
  req PUT "$BASE2/act/mh:thing/policy" '{"read":"sub:wiz","execute":"sub:wiz"}' "$WIZ_JWT"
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
  # read or invoke it), so the denial is read off call_function with the route, which reaches the
  # host's own execute gate.
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"mh:thing","host":"beta"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -qiE '401|unauthorized'; then
    ok "call_function mh:thing on beta denied anonymous: RESTACT_MCP_BEARER_ALPHA does not leak to host beta"
  else
    bad "call_function mh:thing on beta should be denied anonymous ($BODY)"
  fi

  mcp_stop
  stop_host2
  stop_host
  section_done run_multihost_bearer_round
}

# =================================================================================================
# Round 5 — one HTTP bridge, two callers: each caller's tools/list is computed for its own bearer
# (ADR-0139 D6). alice and bob each own a verb that only they may read or invoke. Concurrent
# tools/list calls as each of them, on one bridge, never return the other's private tool.
# =================================================================================================

run_http_catalog_round() {
  say "M4 — HTTP per-caller catalog (JWT host): concurrent tools/list as alice and bob never cross"

  local alice_jwt bob_jwt
  alice_jwt=$(mint_sub alice)
  bob_jwt=$(mint_sub bob)

  start_host RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }

  # Strict object binding is the default on a host that signs tokens: each owner creates the
  # object first. A verb uploaded through POST /act/modules is born owner-only for read and execute.
  local who jwt
  for who in alice bob; do
    jwt="$alice_jwt"; [ "$who" = bob ] && jwt="$bob_jwt"
    req PUT "$BASE/act/cat$who" '{"s":"anchor"}' "$jwt"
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
  section_done run_http_catalog_round
}

run_stdio_round
run_http_basic_round
run_http_auth_round
run_multihost_anonymous_round
run_multihost_bearer_round
run_http_catalog_round

# === M12: Listen Subscriptions ===
# M12 (restact#268) — `subscriptions/listen` on a 2026-07-28 session. The bridge advertises
# `tools.listChanged`, and its guide tells agents to wait for notifications/tools/list_changed after
# deploy_verb; on a 2026-07-28 connection that notification is only delivered on a
# `subscriptions/listen` stream, which the bridge must therefore accept. A 2025-11-25 session keeps
# receiving the plain notification.
#
# A 2026-07-28 request is stateless: every request carries `_meta` with the protocol version and the
# client capabilities, with no initialize handshake. lib.sh's mcp_req/mcp_wait_notification are reused;
# only the session start and the request metadata are local to this file.
HTTP_PORT="${M12_HTTP_PORT:-18081}"



META26='{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}'

SHOUT_JS='function invoke(input) { return { shout: "A!" }; }'
SHOUT_JS_V2='function invoke(input) { return { shout: "B!" }; }'

# mcp26_start [ENV=VAL ...] -> a bridge session with no initialize handshake.
mcp26_start() {
  MCP_STDERR_LOG=$(mktemp "${TMPDIR:-/tmp}/m12-listen.XXXXXX")
  MCP_ID=0
  NOTIFS=()
  coproc MCP { env "$@" "$VBIN" mcp ${MCP_ARGS[@]+"${MCP_ARGS[@]}"} 2>>"$MCP_STDERR_LOG"; }
}

# mcp26_req <method> <params-json> -> mcp_req with the 2026-07-28 request metadata merged in.
mcp26_req() {
  mcp_req "$1" "$(jq -nc --argjson p "$2" --argjson m "$META26" '$p + {_meta: ($m + ($p._meta // {}))}')"
}

# mcp26_listen <filter-json> -> sends a subscriptions/listen request and does NOT wait for a response
# (the stream stays open). Sets LISTEN_ID. The caller observes the acknowledgement and the
# notifications through mcp_wait_notification.
LISTEN_ID=""
mcp26_listen() {
  MCP_ID=$((MCP_ID + 1))
  LISTEN_ID="$MCP_ID"
  jq -nc --argjson id "$MCP_ID" --argjson f "$1" --argjson m "$META26" \
    '{jsonrpc:"2.0",id:$id,method:"subscriptions/listen",params:{_meta:$m,notifications:$f}}' >&"${MCP[1]}"
}

# notif_for <method> -> the first queued notification with that method, tagged for the listen id.
listen_notif_count() {
  local n=0 line
  for line in "${NOTIFS[@]}"; do
    printf '%s' "$line" | jq -e --arg m "$1" --argjson id "$LISTEN_ID" '
      .method == $m and (.params._meta["io.modelcontextprotocol/subscriptionId"] == $id)' >/dev/null 2>&1 && n=$((n + 1))
  done
  echo "$n"
}

# drain [secs] -> read whatever else arrives into NOTIFS for a short window (to prove an ABSENCE).
drain() {
  local deadline=$(( $(mono_s) + ${1:-2})) line
  while [ "$(mono_s)" -lt "$deadline" ]; do
    if read -r -t 1 -u "${MCP[0]}" line; then NOTIFS+=("$line"); fi
  done
}

# wait_ack <subscription-id> [secs] -> read into NOTIFS until the acknowledgement tagged with that
# subscription id has arrived (an earlier stream's acknowledgement does not count).
wait_ack() {
  local deadline=$(( $(mono_s) + ${2:-5})) line
  while [ "$(mono_s)" -lt "$deadline" ]; do
    if printf '%s\n' "${NOTIFS[@]-}" | jq -e --argjson id "$1" 'select(.method=="notifications/subscriptions/acknowledged")
        | select(.params._meta["io.modelcontextprotocol/subscriptionId"] == $id)' >/dev/null 2>&1; then
      return 0
    fi
    if read -r -t 1 -u "${MCP[0]}" line; then NOTIFS+=("$line"); fi
  done
  return 1
}

run_listen_round() {
  say "M12 / restact#268 — 2026-07-28: subscriptions/listen is accepted and carries tools/list_changed"
  start_host || { bad "start_host failed to start"; return 0; }
  mcp26_start RESTACT_MCP_HOST_URL="$BASE"

  mcp26_req server/discover '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.capabilities.tools.listChanged == true' >/dev/null 2>&1; then
    ok "server/discover on a 2026-07-28 request advertises tools.listChanged"
  else
    bad "server/discover should advertise tools.listChanged ($BODY; stderr: $(head -c 200 "$MCP_STDERR_LOG"))"
  fi

  # The stream is accepted: an acknowledgement naming toolsListChanged arrives, tagged with the
  # listen request id, and no error response (-32601) is sent for it.
  mcp26_listen '{"toolsListChanged":true}'
  if mcp_wait_notification notifications/subscriptions/acknowledged 5; then
    if [ "$(listen_notif_count notifications/subscriptions/acknowledged)" -ge 1 ] \
       && printf '%s\n' "${NOTIFS[@]}" | jq -e 'select(.method=="notifications/subscriptions/acknowledged") | .params.notifications.toolsListChanged == true' >/dev/null 2>&1; then
      ok "subscriptions/listen {toolsListChanged:true}: acknowledged with toolsListChanged true, tagged with the request id"
    else
      bad "acknowledgement should grant toolsListChanged and carry the subscriptionId (${NOTIFS[*]})"
    fi
  else
    bad "subscriptions/listen was not acknowledged (no notifications/subscriptions/acknowledged) (${NOTIFS[*]-none}); stderr: $(head -c 200 "$MCP_STDERR_LOG")"
  fi
  if printf '%s\n' "${NOTIFS[@]-}" | jq -e 'select(.id == '"$LISTEN_ID"' and has("error"))' >/dev/null 2>&1; then
    bad "subscriptions/listen answered with an error: ${NOTIFS[*]}"
  else
    ok "subscriptions/listen was not refused with an error response"
  fi

  # deploy_verb -> the stream gets tools/list_changed, tagged with the listen id.
  mcp26_req tools/call "$(jq -nc --arg src "$SHOUT_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "deploy_verb demo:shout on the 2026-07-28 session: success"
  else
    bad "deploy_verb demo:shout ($BODY)"
  fi
  mcp_wait_notification notifications/tools/list_changed 5
  drain 1
  if [ "$(listen_notif_count notifications/tools/list_changed)" -ge 1 ]; then
    ok "after deploy_verb the listening subscription received notifications/tools/list_changed (subscriptionId = listen id)"
  else
    bad "no tools/list_changed on the listen stream after deploy_verb (${NOTIFS[*]-none})"
  fi

  # A redeploy of the same route, then rollback_verb: the stream hears about the rollback too.
  NOTIFS=()
  mcp26_req tools/call "$(jq -nc --arg src "$SHOUT_JS_V2" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  # Delivery is asynchronous: take the redeploy's own notification before the reset below, or it
  # could arrive late and satisfy the rollback cell.
  mcp_wait_notification notifications/tools/list_changed 5
  drain 1
  local HIST SHA SSHA SMT CODE_ETAG
  HIST=$(curl -gs "$BASE/act/demo:shout/history" | jq -cS '.history')
  # History lists superseded versions only: entry 0 is the first deploy.
  SHA=$(printf '%s' "$HIST" | jq -r '.[0].sha256 // empty')
  SSHA=$(printf '%s' "$HIST" | jq -r '.[0].sourceSha256 // empty')
  SMT=$(printf '%s' "$HIST" | jq -r '.[0].sourceMediaType // empty')
  CODE_ETAG=$(curl -gsI "$BASE/act/demo:shout/code" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')
  if [ -z "$SHA" ]; then bad "setup: the host kept no earlier history entry for demo:shout ($HIST)"; fi
  NOTIFS=()   # the redeploy's own notification must not satisfy the rollback cell
  mcp26_req tools/call "$(jq -nc --arg s "$SHA" --arg ss "$SSHA" --arg m "$SMT" --arg e "$CODE_ETAG" \
    '{name:"rollback_verb", arguments:{object:"demo",verb:"shout",sha256:$s,sourceSha256:$ss,sourceMediaType:$m,if_match:$e}}')"
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "rollback_verb demo:shout: success"
  else
    bad "rollback_verb demo:shout ($BODY)"
  fi
  mcp_wait_notification notifications/tools/list_changed 5
  drain 1
  if [ "$(listen_notif_count notifications/tools/list_changed)" -ge 1 ]; then
    ok "after rollback_verb the listening subscription received notifications/tools/list_changed"
  else
    bad "no tools/list_changed on the listen stream after rollback_verb (${NOTIFS[*]-none})"
  fi

  # delete_verb -> the stream hears about it.
  NOTIFS=()
  mcp26_req tools/call '{"name":"delete_verb","arguments":{"object":"demo","verb":"shout"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "delete_verb demo:shout: success"
  else
    bad "delete_verb demo:shout ($BODY)"
  fi
  mcp_wait_notification notifications/tools/list_changed 5
  drain 1
  if [ "$(listen_notif_count notifications/tools/list_changed)" -ge 1 ]; then
    ok "after delete_verb the listening subscription received notifications/tools/list_changed"
  else
    bad "no tools/list_changed on the listen stream after delete_verb (${NOTIFS[*]-none})"
  fi

  mcp_stop
  stop_host
  section_done run_listen_round
}

run_filter_round() {
  say "M12 / restact#268 — a listen stream that did not ask for tools changes gets none; an unsupported category is not granted"
  start_host || { bad "start_host failed to start"; return 0; }
  mcp26_start RESTACT_MCP_HOST_URL="$BASE"
  mcp26_req server/discover '{}'

  # Only resources changes requested: the bridge must not deliver tools/list_changed on this stream.
  mcp26_listen '{"resourcesListChanged":true}'
  mcp_wait_notification notifications/subscriptions/acknowledged 5 \
    && ok "listen {resourcesListChanged:true}: acknowledged" \
    || bad "listen {resourcesListChanged:true} was not acknowledged (${NOTIFS[*]-none})"
  if printf '%s\n' "${NOTIFS[@]-}" | jq -e 'select(.method=="notifications/subscriptions/acknowledged") | .params.notifications.toolsListChanged == true' >/dev/null 2>&1; then
    bad "an acknowledgement granted toolsListChanged to a stream that did not ask for it"
  else
    ok "the acknowledgement does not grant toolsListChanged to a stream that did not ask"
  fi
  # Categories the bridge does not offer (it advertises no prompts) are not granted either.
  mcp26_listen '{"toolsListChanged":true,"promptsListChanged":true}'
  wait_ack "$LISTEN_ID" 5 >/dev/null
  drain 1
  if printf '%s\n' "${NOTIFS[@]-}" | jq -e 'select(.method=="notifications/subscriptions/acknowledged") | select(.params._meta["io.modelcontextprotocol/subscriptionId"] == '"$LISTEN_ID"') | .params.notifications | (.toolsListChanged == true) and (.promptsListChanged != true)' >/dev/null 2>&1; then
    ok "listen {tools,prompts}: tools granted, prompts (not advertised) not granted"
  else
    bad "ack for {tools,prompts} should grant tools only (${NOTIFS[*]-none})"
  fi

  NOTIFS=()
  mcp26_req tools/call "$(jq -nc --arg src "$SHOUT_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  drain 2
  # The first stream (resources only) must have heard nothing about tools; the second (id LISTEN_ID) did.
  if printf '%s\n' "${NOTIFS[@]-}" | jq -e 'select(.method=="notifications/tools/list_changed") | select(.params._meta["io.modelcontextprotocol/subscriptionId"] == '"$((LISTEN_ID - 1))"')' >/dev/null 2>&1; then
    bad "tools/list_changed leaked onto a stream that asked only for resources changes"
  else
    ok "no tools/list_changed on the resources-only stream"
  fi
  if [ "$(listen_notif_count notifications/tools/list_changed)" -ge 1 ]; then
    ok "the stream that asked for tools changes got tools/list_changed"
  else
    bad "the tools stream should have received tools/list_changed (${NOTIFS[*]-none})"
  fi

  mcp_stop
  stop_host
  section_done run_filter_round
}

run_legacy_round() {
  say "M12 / restact#268 — an initialize-based (2025) session keeps receiving the plain notification"
  start_host || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE"   # lib.sh's handshake: initialize + notifications/initialized
  mcp_req tools/call "$(jq -nc --arg src "$SHOUT_JS" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  if mcp_wait_notification notifications/tools/list_changed 5; then
    ok "initialize-based session: plain notifications/tools/list_changed after deploy_verb"
  else
    bad "the initialize-based session lost its tools/list_changed notification"
  fi
  # A rollback changes the tool list too, so a 2025 session hears about it.
  NOTIFS=()
  mcp_req tools/call "$(jq -nc --arg src "$SHOUT_JS_V2" \
    '{name:"deploy_verb", arguments:{object:"demo", verb:"shout", kind:"function", source:$src, wall_ms:30000}}')"
  mcp_wait_notification notifications/tools/list_changed 5
  drain 1
  local HIST SHA SSHA SMT CODE_ETAG
  HIST=$(curl -gs "$BASE/act/demo:shout/history" | jq -cS '.history')
  SHA=$(printf '%s' "$HIST" | jq -r '.[0].sha256 // empty')
  SSHA=$(printf '%s' "$HIST" | jq -r '.[0].sourceSha256 // empty')
  SMT=$(printf '%s' "$HIST" | jq -r '.[0].sourceMediaType // empty')
  CODE_ETAG=$(curl -gsI "$BASE/act/demo:shout/code" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')
  NOTIFS=()
  mcp_req tools/call "$(jq -nc --arg s "$SHA" --arg ss "$SSHA" --arg m "$SMT" --arg e "$CODE_ETAG" \
    '{name:"rollback_verb", arguments:{object:"demo",verb:"shout",sha256:$s,sourceSha256:$ss,sourceMediaType:$m,if_match:$e}}')"
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && mcp_wait_notification notifications/tools/list_changed 5; then
    ok "initialize-based session: notifications/tools/list_changed after rollback_verb"
  else
    bad "no tools/list_changed on the initialize-based session after rollback_verb ($BODY; ${NOTIFS[*]-none})"
  fi
  # The plain notification is not a subscription notification.
  if printf '%s\n' "${NOTIFS[@]-}" | jq -e 'select(.method=="notifications/tools/list_changed") | select(.params._meta["io.modelcontextprotocol/subscriptionId"] != null)' >/dev/null 2>&1; then
    bad "the plain notification should carry no subscriptionId"
  else
    ok "the plain notification carries no subscriptionId"
  fi
  mcp_stop
  stop_host
  section_done run_legacy_round
}

# Streamable HTTP carries 2026-07-28 requests statelessly, each on its own POST: a listen stream is
# one POST held open, and a deploy made by another POST reaches it.
run_http_round() {
  say "M12 / restact#268 — Streamable HTTP: a subscriptions/listen POST receives tools/list_changed from a deploy on another POST"
  start_host || { bad "start_host failed to start"; return 0; }
  local port=$((HTTP_PORT)) url sse bridge_log bridge_pid
  url="http://127.0.0.1:$port/mcp"
  sse=$(mktemp "${TMPDIR:-/tmp}/m12-listen.XXXXXX")
  bridge_log=$(mktemp "${TMPDIR:-/tmp}/m12-listen.XXXXXX")
  test_host_kill_port "$port" 'restact'
  env RESTACT_MCP_LISTEN="127.0.0.1:$port" RESTACT_MCP_HOST_URL="$BASE" "$VBIN" mcp >"$bridge_log" 2>&1 &
  bridge_pid=$!
  local up=0 _
  for _ in $(seq 1 100); do
    kill -0 "$bridge_pid" 2>/dev/null || break   # the bridge died at startup
    curl -sS -o /dev/null "$url" >/dev/null 2>&1; [ $? -ne 7 ] && { up=1; break; }
    sleep 0.1
  done
  if [ "$up" != 1 ]; then bad "HTTP bridge did not start on $port: $(head -c 300 "$bridge_log")"; stop_host; return; fi

  curl -sN --max-time 20 -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    -H 'MCP-Protocol-Version: 2026-07-28' -H 'Mcp-Method: subscriptions/listen' "$url" \
    -d "$(jq -nc --argjson m "$META26" '{jsonrpc:"2.0",id:7,method:"subscriptions/listen",params:{_meta:$m,notifications:{toolsListChanged:true}}}')" \
    >"$sse" 2>&1 &
  local listen_pid=$!
  for _ in $(seq 1 50); do grep -q 'subscriptions/acknowledged' "$sse" && break; sleep 0.2; done
  if grep -q 'subscriptions/acknowledged' "$sse"; then
    ok "HTTP: subscriptions/listen is acknowledged on its POST stream"
  else
    bad "HTTP: subscriptions/listen was not acknowledged ($(head -c 300 "$sse"))"
  fi

  curl -s -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    -H 'MCP-Protocol-Version: 2026-07-28' -H 'Mcp-Method: tools/call' -H 'Mcp-Name: deploy_verb' "$url" \
    -d "$(jq -nc --argjson m "$META26" --arg src "$SHOUT_JS" \
      '{jsonrpc:"2.0",id:8,method:"tools/call",params:{_meta:$m,name:"deploy_verb",arguments:{object:"demo",verb:"shout",kind:"function",source:$src,wall_ms:30000}}}')" \
    >/dev/null
  for _ in $(seq 1 50); do grep -q 'tools/list_changed' "$sse" && break; sleep 0.2; done
  if grep 'tools/list_changed' "$sse" | grep -q '"io.modelcontextprotocol/subscriptionId":7'; then
    ok "HTTP: a deploy_verb on another POST reached the listen stream, tagged with its subscriptionId"
  else
    bad "HTTP: no tagged tools/list_changed on the listen stream ($(head -c 400 "$sse"))"
  fi

  kill "$listen_pid" 2>/dev/null
  kill "$bridge_pid" 2>/dev/null
  wait "$bridge_pid" 2>/dev/null
  rm -f "$sse" "$bridge_log"
  stop_host
  section_done run_http_round
}

# 256 listen streams are the cap, one pool for the process. The 257th is acknowledged with no grant
# and ends at once; cancelling one stream frees a slot for the next.
run_capacity_round() {
  say "M12 / restact#268 — the listen stream cap: refused past 256, a cancel frees a slot"
  start_host || { bad "start_host failed to start"; return 0; }
  mcp26_start RESTACT_MCP_HOST_URL="$BASE"
  local n id
  for n in $(seq 1 256); do mcp26_listen '{"toolsListChanged":true}'; done
  local first_id=1 granted=0 line deadline=$(( $(mono_s) + 60))
  while [ "$granted" -lt 256 ] && [ "$(mono_s)" -lt "$deadline" ]; do
    if read -r -t 2 -u "${MCP[0]}" line; then
      case "$line" in *'"toolsListChanged":true'*) granted=$((granted + 1));; esac
    fi
  done
  if [ "$granted" -eq 256 ]; then ok "256 listen streams were each granted toolsListChanged"; else bad "only $granted of 256 listen streams were acknowledged"; fi

  mcp26_listen '{"toolsListChanged":true}'
  id="$LISTEN_ID"
  NOTIFS=()
  wait_ack "$id" 5
  if printf '%s\n' "${NOTIFS[@]-}" | jq -e --argjson id "$id" 'select(.method=="notifications/subscriptions/acknowledged")
      | select(.params._meta["io.modelcontextprotocol/subscriptionId"] == $id) | .params.notifications.toolsListChanged != true' >/dev/null 2>&1; then
    ok "the 257th listen stream is acknowledged with no toolsListChanged grant"
  else
    bad "the 257th stream should be granted nothing (${NOTIFS[*]-none})"
  fi

  printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":$first_id}}" >&"${MCP[1]}"
  sleep 1
  mcp26_listen '{"toolsListChanged":true}'
  id="$LISTEN_ID"
  NOTIFS=()
  wait_ack "$id" 5
  if printf '%s\n' "${NOTIFS[@]-}" | jq -e --argjson id "$id" 'select(.method=="notifications/subscriptions/acknowledged")
      | select(.params._meta["io.modelcontextprotocol/subscriptionId"] == $id) | .params.notifications.toolsListChanged == true' >/dev/null 2>&1; then
    ok "after cancelling one stream, the next listen is admitted"
  else
    bad "a freed slot should admit a new listen (${NOTIFS[*]-none})"
  fi
  mcp_stop
  stop_host
  section_done run_capacity_round
}

# A listening bridge shares its file root and fallback bearer with every local process, loopback
# included, so it refuses to start with either unless RESTACT_MCP_ALLOW_SHARED_LISTENER acknowledges it.
# The refusal is black-boxed against its own control: the acknowledged bridge DOES open the port, so a
# closed port in the refused case proves the refusal and not a wrong port or a bridge that never ran.
run_shared_listener_round() {
  say "restact#985 — a listener sharing a file root or fallback bearer refuses to start without RESTACT_MCP_ALLOW_SHARED_LISTENER"
  start_host || { bad "start_host failed to start"; return 0; }
  local port=$((HTTP_PORT)) url root log pid rc _ up
  url="http://127.0.0.1:$port/mcp"
  root=$(mktemp -d "${TMPDIR:-/tmp}/m12-listen.XXXXXX")
  local part
  for part in "RESTACT_MCP_FILE_ROOT=$root" "RESTACT_MCP_BEARER=shared-fallback-token"; do
    test_host_kill_port "$port" 'restact'
    log=$(mktemp "${TMPDIR:-/tmp}/m12-listen.XXXXXX")
    env RESTACT_MCP_LISTEN="127.0.0.1:$port" RESTACT_MCP_HOST_URL="$BASE" "$part" "$VBIN" mcp >"$log" 2>&1 &
    pid=$!
    up=0
    for _ in $(seq 1 50); do
      kill -0 "$pid" 2>/dev/null || break
      curl -sS -o /dev/null "$url" >/dev/null 2>&1; [ $? -ne 7 ] && { up=1; break; }
      sleep 0.1
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
      bad "${part%%=*} + LISTEN with no acknowledgement: the bridge stayed up (port open: $up)"
    else
      wait "$pid"; rc=$?
      if [ "$rc" -ne 0 ] && [ "$up" = 0 ] && grep -q 'RESTACT_MCP_ALLOW_SHARED_LISTENER' "$log"; then
        if grep -q 'shared-fallback-token' "$log"; then
          bad "${part%%=*} refusal echoed the bearer value"
        else
          ok "${part%%=*} + LISTEN with no acknowledgement: exit $rc, port never opened, message names RESTACT_MCP_ALLOW_SHARED_LISTENER"
        fi
      else
        bad "${part%%=*} + LISTEN with no acknowledgement: exit $rc, port open $up, log: $(head -c 300 "$log")"
      fi
    fi
    rm -f "$log"

    # Control: the same configuration acknowledged opens the port (the intercept above is the refusal).
    test_host_kill_port "$port" 'restact'
    log=$(mktemp "${TMPDIR:-/tmp}/m12-listen.XXXXXX")
    env RESTACT_MCP_LISTEN="127.0.0.1:$port" RESTACT_MCP_HOST_URL="$BASE" "$part" \
      RESTACT_MCP_ALLOW_SHARED_LISTENER=1 "$VBIN" mcp >"$log" 2>&1 &
    pid=$!
    up=0
    for _ in $(seq 1 100); do
      kill -0 "$pid" 2>/dev/null || break
      curl -sS -o /dev/null "$url" >/dev/null 2>&1; [ $? -ne 7 ] && { up=1; break; }
      sleep 0.1
    done
    if [ "$up" = 1 ]; then ok "${part%%=*} + LISTEN + RESTACT_MCP_ALLOW_SHARED_LISTENER=1: the port opens"
    else bad "${part%%=*} + LISTEN acknowledged: the port never opened: $(head -c 300 "$log")"; fi
    if grep -q 'restact mcp: warning: this listener shares' "$log" && ! grep -q 'shared-fallback-token' "$log"; then
      ok "${part%%=*} acknowledged: startup warns that the listener is shared, with no value echoed"
    else bad "${part%%=*} acknowledged: no shared-listener warning (or a value echoed): $(head -c 300 "$log")"; fi
    kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
    rm -f "$log"
  done
  rm -rf "$root"
  stop_host
  section_done run_shared_listener_round
}

run_listen_round
run_filter_round
run_legacy_round
run_http_round
run_capacity_round
run_shared_listener_round

# === structuredContent by negotiated revision ===
# MCP 2026-07-28 admits any JSON value as structuredContent; an older revision admits an object only, so
# there a non-object result is its text block alone (D29, D31). The declared type decides what is JSON.

# structured_call <tool-call-params-json> -> one tools/call on the session's own revision (REV).
structured_call() {
  if [ "$REV" = 2026-07-28 ]; then mcp26_req tools/call "$1"; else mcp_req tools/call "$1"; fi
}

# structured_is <label> <text> <structured-json|absent> -> one row: a success with exactly that text block and
# that structuredContent, or none.
structured_is() {
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg t "$2" --arg s "$3" '
      .result.isError != true and (.result.content | length == 1 and .[0].text == $t)
      and (if $s == "absent" then (.result | has("structuredContent") | not)
           else (.result | has("structuredContent")) and .result.structuredContent == ($s | fromjson) end)' >/dev/null 2>&1; then
    ok "$REV: $1"
  else
    bad "$REV: $1 (want text $2, structuredContent $3; got $BODY)"
  fi
}

# structured_deploy <verb> <source> [extra-arguments-json]
structured_deploy() {
  local extra="${3:-}"
  [ -n "$extra" ] || extra='{}'
  structured_call "$(jq -nc --arg v "$1" --arg src "$2" --argjson x "$extra" \
    '{name:"deploy_verb", arguments:({object:"shape", verb:$v, kind:"function", source:$src, wall_ms:30000} + $x)}')"
  printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 || bad "setup: deploy shape:$1 ($BODY)"
}

run_structured_round() {
  say "structuredContent follows the negotiated revision: any JSON value on 2026-07-28, an object only before it"
  local REV LIST WORD
  for REV in 2026-07-28 2025-06-18; do
    start_host || { bad "start_host failed to start"; return 0; }
    if [ "$REV" = 2026-07-28 ]; then
      mcp26_start RESTACT_MCP_HOST_URL="$BASE"
      LIST='[1,2]' WORD='"hi"'
    else
      mcp_start RESTACT_MCP_HOST_URL="$BASE"
      printf '%s' "$BODY" | jq -e --arg v "$REV" '.result.protocolVersion == $v' >/dev/null 2>&1 || bad "setup: the session did not negotiate $REV ($BODY)"
      LIST=absent WORD=absent
    fi
    structured_deploy list 'function invoke(input) { return [1, 2]; }'
    structured_deploy word 'function invoke(input) { return JSON.stringify("hi"); }' '{"produces":"application/json"}'
    structured_deploy obj 'function invoke(input) { return { a: 1 }; }'
    structured_deploy bytes 'function invoke(input) { return [1, 2]; }' '{"produces":"application/octet-stream"}'
    structured_deploy typed 'function invoke(input) { return [1, 2]; }' '{"output_schema":{"type":"object"}}'

    structured_call '{"name":"shape__list","arguments":{}}'
    structured_is "a verb's own tool, array result" '[1,2]' "$LIST"
    structured_call '{"name":"call_function","arguments":{"route":"shape:list"}}'
    structured_is "call_function, array result" '[1,2]' "$LIST"
    structured_call '{"name":"call_function","arguments":{"route":"shape:word"}}'
    structured_is "call_function, string result" '"hi"' "$WORD"
    structured_call '{"name":"call_function","arguments":{"route":"shape:obj"}}'
    structured_is "call_function, object result" '{"a":1}' '{"a":1}'
    structured_call '{"name":"call_function","arguments":{"route":"shape:bytes"}}'
    structured_is "application/octet-stream is text, never structured" '[1,2]' absent
    structured_call '{"name":"shape__typed","arguments":{}}'
    if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
        .result.isError == true and (.result | has("structuredContent") | not)
        and (.result.content[0].text | contains("outputSchema")) and .result.content[1].text == "[1,2]"' >/dev/null 2>&1; then
      ok "$REV: an array from a verb that declares an object outputSchema is a tool error"
    else
      bad "$REV: an array against a declared object outputSchema should be a tool error ($BODY)"
    fi
    mcp_stop
    stop_host
  done
  section_done run_structured_round
}

run_structured_round

# === M13: Path Prefix ===
# M13 — a base URL with a path prefix. The bridge is given `http://127.0.0.1:<port>/restact` and a
# strip-prefix reverse proxy in front of a real restactd answers only under that prefix: discovery,
# a tool call and a resource read all have to work through it, and every request must reach the
# proxy under the prefix (the proxy answers anything else 404 and logs it as a MISS).

PREFIX=/restact
PBASE="http://127.0.0.1:$PROXY_PORT$PREFIX"

SHOUT_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  return { shout: (((body && body.name) || "world") + "!").toUpperCase() };
}'

PROXY_DIR=""
PROXY_PID=""

# A strip-prefix proxy: `<prefix>/x` is forwarded as `/x`; anything else is a 404 and a MISS line.
start_proxy() {
  PROXY_DIR=$(mktemp -d "${TMPDIR:-/tmp}/m13-prefix.XXXXXX")
  cat >"$PROXY_DIR/proxy.py" <<'PY'
import http.client, json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

listen, upstream, prefix, log = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
HOP = {"connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade", "proxy-authorization", "proxy-authenticate", "host", "content-length"}

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    def note(self, tag):
        with open(log, "a") as f:
            f.write(f"{tag} {self.command} {self.path}\n")
    def handle_any(self):
        if not (self.path == prefix or self.path.startswith(prefix + "/") or self.path.startswith(prefix + "?")):
            self.note("MISS")
            self.send_response(404)
            self.send_header("content-length", "0")
            self.end_headers()
            return
        self.note("HIT")
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n) if n else None
        conn = http.client.HTTPConnection("127.0.0.1", upstream, timeout=30)
        hdrs = {k: v for k, v in self.headers.items() if k.lower() not in HOP}
        conn.request(self.command, self.path[len(prefix):] or "/", body=body, headers=hdrs)
        r = conn.getresponse()
        data = r.read()
        # restactd writes root-relative references; a server mounted under a prefix writes them with it.
        if self.path.startswith(prefix + "/.well-known/restact") and r.status == 200:
            doc = json.loads(data)
            ref = doc.get("service", {}).get("openapi")
            if isinstance(ref, str) and ref.startswith("/"):
                doc["service"]["openapi"] = prefix + ref
            data = json.dumps(doc).encode()
        self.send_response(r.status)
        for k, v in r.getheaders():
            if k.lower() in HOP:
                continue
            if k.lower() == "location" and v.startswith("/"):
                v = prefix + v
            self.send_header(k, v)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = do_OPTIONS = do_HEAD = handle_any
    def log_message(self, *a):
        pass

ThreadingHTTPServer(("127.0.0.1", listen), H).serve_forever()
PY
  : >"$PROXY_DIR/hits.log"
  python3 "$PROXY_DIR/proxy.py" "$PROXY_PORT" "$RESTACT_TEST_PORT" "$PREFIX" "$PROXY_DIR/hits.log" >"$PROXY_DIR/proxy.out" 2>&1 &
  PROXY_PID=$!
  for _ in $(seq 1 50); do
    curl -fsS "$PBASE/healthz" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  echo "proxy failed to start:"; cat "$PROXY_DIR/proxy.out"
  return 1
}

stop_proxy() {
  [ -n "$PROXY_PID" ] && kill "$PROXY_PID" 2>/dev/null
  [ -n "$PROXY_PID" ] && wait "$PROXY_PID" 2>/dev/null
  PROXY_PID=""
  [ -n "$PROXY_DIR" ] && rm -rf "$PROXY_DIR"
  PROXY_DIR=""
}
trap 'stop_http_bridge; stop_host2; mcp_stop; force_stop_host; stop_proxy' EXIT

m13_hit() { grep -qxF "HIT $1" "$PROXY_DIR/hits.log"; }

run_prefix_round() {
  say "M13 — base URL with a path prefix ($PREFIX): discovery, a tool call and a resource read through a strip-prefix proxy"

  start_host || { bad "start_host failed to start"; return 0; }
  start_proxy || { bad "start_proxy failed to start"; return 0; }

  deploy_js "demo:shout" function "" "" "$SHOUT_JS"
  is_2xx || { bad "seed deploy failed ($RC): $BODY"; return 0; }
  req PUT "$BASE/act/library/book/1" '{"title":"Book 1"}'
  [ "$RC" = 201 ] || { bad "seed library/book/1 failed ($RC): $BODY"; return 0; }

  # The proxy is the only way to the host that the bridge is given; the prefix is its path.
  req GET "$PBASE/.well-known/restact"
  if is_2xx && printf '%s' "$BODY" | jq -e '.service.features | length > 0' >/dev/null 2>&1; then
    ok "precondition: the proxy serves discovery at <base>/.well-known/restact"
  else
    bad "precondition: discovery through the proxy ($RC): $BODY"
  fi
  req GET "http://127.0.0.1:$PROXY_PORT/.well-known/restact"
  if [ "$RC" = 404 ]; then
    ok "precondition: the proxy answers nothing outside the prefix (the origin's root is 404)"
  else
    bad "precondition: the origin root must be 404 through the proxy, got $RC"
  fi
  : >"$PROXY_DIR/hits.log"

  mcp_start RESTACT_MCP_HOST_URL="$PBASE"

  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("call_function") != null and index("call_action") != null and index("invoke_verb") == null' >/dev/null 2>&1 \
      && m13_hit "GET $PREFIX/.well-known/restact"; then
    ok "discovery: tools/list is built from <base>/.well-known/restact"
  else
    bad "discovery through the prefixed base ($MCP_ERR / $BODY) hits: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:shout","input":{"name":"prefix"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true and .result.structuredContent.shout == "PREFIX!"' >/dev/null 2>&1 \
      && m13_hit "GET $PREFIX/act/demo:shout"; then
    ok "tool call: call_function reaches <base>/act/demo:shout and returns the verb's output"
  else
    bad "tool call through the prefixed base ($MCP_ERR / $BODY) hits: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg u "$PBASE/act/library/book/1" '[.result.resources[].uri] | index($u) != null' >/dev/null 2>&1; then
    ok "resources/list: the object's URI carries the prefix ($PBASE/act/library/book/1)"
  else
    bad "resources/list under the prefixed base ($MCP_ERR / $BODY)"
  fi

  mcp_req resources/read "$(jq -nc --arg uri "$PBASE/act/library/book/1" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.contents[0].text | fromjson | .title == "Book 1"' >/dev/null 2>&1 \
      && m13_hit "GET $PREFIX/act/library/book/1"; then
    ok "resource read: <base>/act/library/book/1 returns the object"
  else
    bad "resource read through the prefixed base ($MCP_ERR / $BODY) hits: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  if m13_hit "GET $PREFIX/openapi.json"; then
    ok "the advertised OpenAPI document (service.openapi, a reference) is fetched under the prefix"
  else
    bad "service.openapi was not requested under the prefix: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  if grep -q '^MISS ' "$PROXY_DIR/hits.log"; then
    bad "a request left the prefix: $(grep '^MISS ' "$PROXY_DIR/hits.log" | tr '\n' ';')"
  else
    ok "no request left the prefix (the proxy logged no MISS)"
  fi

  mcp_stop
  stop_host
  stop_proxy
  section_done run_prefix_round
}

run_prefix_round

force_stop_host
MCP_SECTIONS="run_stdio_round run_http_basic_round run_http_auth_round run_multihost_anonymous_round run_multihost_bearer_round run_http_catalog_round run_listen_round run_filter_round run_legacy_round run_http_round run_capacity_round run_shared_listener_round run_structured_round run_prefix_round"
MCP_EXPECT_ROWS=86
summary
