#!/usr/bin/env bash
# M12 (restact#268) — `subscriptions/listen` on a 2026-07-28 session. The bridge advertises
# `tools.listChanged`, and its guide tells agents to wait for notifications/tools/list_changed after
# deploy_verb; on a 2026-07-28 connection that notification is only delivered on a
# `subscriptions/listen` stream, which the bridge must therefore accept. A 2025-11-25 session keeps
# receiving the plain notification.
#
# A 2026-07-28 request is stateless: every request carries `_meta` with the protocol version and the
# client capabilities, with no initialize handshake. lib.sh's mcp_req/mcp_wait_notification are reused;
# only the session start and the request metadata are local to this file.
set -u
HTTP_PORT="${HTTP_PORT:-18081}"
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner

test_host_kill_port
test_host_preflight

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
  local deadline=$(( $(mono_now) + ${1:-2})) line
  while [ "$(mono_now)" -lt "$deadline" ]; do
    if read -r -t 1 -u "${MCP[0]}" line; then NOTIFS+=("$line"); fi
  done
}

# wait_ack <subscription-id> [secs] -> read into NOTIFS until the acknowledgement tagged with that
# subscription id has arrived (an earlier stream's acknowledgement does not count).
wait_ack() {
  local deadline=$(( $(mono_now) + ${2:-5})) line
  while [ "$(mono_now)" -lt "$deadline" ]; do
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
  start_host || exit 1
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
  HIST=$(curl -gs "$BASE/v1/demo:shout/history" | jq -cS '.history')
  # History lists superseded versions only: entry 0 is the first deploy.
  SHA=$(printf '%s' "$HIST" | jq -r '.[0].sha256 // empty')
  SSHA=$(printf '%s' "$HIST" | jq -r '.[0].sourceSha256 // empty')
  SMT=$(printf '%s' "$HIST" | jq -r '.[0].sourceMediaType // empty')
  CODE_ETAG=$(curl -gsI "$BASE/v1/demo:shout/code" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')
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
}

run_filter_round() {
  say "M12 / restact#268 — a listen stream that did not ask for tools changes gets none; an unsupported category is not granted"
  start_host || exit 1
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
}

run_legacy_round() {
  say "M12 / restact#268 — an initialize-based (2025) session keeps receiving the plain notification"
  start_host || exit 1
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
  HIST=$(curl -gs "$BASE/v1/demo:shout/history" | jq -cS '.history')
  SHA=$(printf '%s' "$HIST" | jq -r '.[0].sha256 // empty')
  SSHA=$(printf '%s' "$HIST" | jq -r '.[0].sourceSha256 // empty')
  SMT=$(printf '%s' "$HIST" | jq -r '.[0].sourceMediaType // empty')
  CODE_ETAG=$(curl -gsI "$BASE/v1/demo:shout/code" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')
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
}

# Streamable HTTP carries 2026-07-28 requests statelessly, each on its own POST: a listen stream is
# one POST held open, and a deploy made by another POST reaches it.
run_http_round() {
  say "M12 / restact#268 — Streamable HTTP: a subscriptions/listen POST receives tools/list_changed from a deploy on another POST"
  start_host || exit 1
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
}

# 256 listen streams are the cap, one pool for the process. The 257th is acknowledged with no grant
# and ends at once; cancelling one stream frees a slot for the next.
run_capacity_round() {
  say "M12 / restact#268 — the listen stream cap: refused past 256, a cancel frees a slot"
  start_host || exit 1
  mcp26_start RESTACT_MCP_HOST_URL="$BASE"
  local n id
  for n in $(seq 1 256); do mcp26_listen '{"toolsListChanged":true}'; done
  local first_id=1 granted=0 line deadline=$(( $(mono_now) + 60))
  while [ "$granted" -lt 256 ] && [ "$(mono_now)" -lt "$deadline" ]; do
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
}

# A listening bridge shares its file root and fallback bearer with every local process, loopback
# included, so it refuses to start with either unless RESTACT_MCP_ALLOW_SHARED_LISTENER acknowledges it.
# The refusal is black-boxed against its own control: the acknowledged bridge DOES open the port, so a
# closed port in the refused case proves the refusal and not a wrong port or a bridge that never ran.
run_shared_listener_round() {
  say "restact#985 — a listener sharing a file root or fallback bearer refuses to start without RESTACT_MCP_ALLOW_SHARED_LISTENER"
  start_host || exit 1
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
}

run_listen_round
run_filter_round
run_legacy_round
run_http_round
run_capacity_round
run_shared_listener_round

summary
