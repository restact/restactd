#!/usr/bin/env bash
# M9 task 5 — create_schedule / create_subscription / list_registrations / delete_registration /
# get_operation (DESIGN.md D27). Against a real host: a 1-second schedule shows up in
# list_registrations, fires (an observable write), and stops firing once deleted; a subscription
# fires on a data-plane write; get_operation reports an async invocation's status; and each tool
# is absent from tools/list when the host (or the flag) does not offer it. Written BEFORE the
# implementation (TDD): every round below is red until it lands.
#
# Waits are bounded and sleep between probes (`wait_until`), never a busy loop.
#
# Port/kill discipline: this suite runs its host on its OWN port and kills only by the PID lib.sh
# recorded (`stop_host`) — it deliberately has no by-pattern kill.
set -u
cd "$(dirname "$0")" || exit 1
M9R_PORT="${M9R_PORT:-18194}"
BASE="http://127.0.0.1:$M9R_PORT"
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner

# a 1-second schedule needs the host's floor lowered from its default of 10
HOSTENV="RESTACT_BIND=127.0.0.1:$M9R_PORT"
MIN1="RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1"

call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
tool_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }
refused_call() { printf '%s' "$BODY" | jq -e '(has("error")) or (.result.isError == true)' >/dev/null 2>&1; }
tool_names() { printf '%s' "$BODY" | jq -c '[.result.tools[].name]'; }
has_tool() { printf '%s' "$BODY" | jq -e --arg t "$1" '[.result.tools[].name] | index($t) != null' >/dev/null 2>&1; }

# wait_until <secs> <cmd...>: run cmd every 0.5 s until it succeeds or the deadline passes.
wait_until() {
  local secs="$1" deadline
  shift
  deadline=$(( $(mono_now) + secs ))
  while [ "$(mono_now)" -lt "$deadline" ]; do
    "$@" && return 0
    sleep 0.5
  done
  "$@"
}

# the numeric/string property <name> of object <obj> on the host ("" when absent)
prop() { curl -gs "$BASE/v1/$1" | jq -r --arg k "$2" '.[$k] // .properties[$k] // empty' 2>/dev/null; }
ticks() { local t; t=$(prop demo ticks); echo "${t:-0}"; }
ticked() { [ "$(ticks)" -ge 1 ] 2>/dev/null; }
reacted() { [ "$(prop demo reacted)" = "yes" ]; }

TICK_JS='function invoke(i) {
  var n = parseInt(obj.get("ticks") || "0", 10) + 1;
  obj.set("ticks", String(n));
  return { ticks: n };
}'
REACT_JS='function invoke(i) { obj.set("reacted", "yes"); return { reacted: true }; }'
SLOW_JS='function invoke(i) { return { finished: true, answer: 42 }; }'

run_schedule_round() {
  say "M9 task 5 — a 1-second schedule is listed, fires, and is gone after delete_registration"
  start_host "$HOSTENV" "$MIN1" || exit 1
  deploy_js "demo:tick" action "" "" "$TICK_JS"
  is_2xx && ok "seed demo:tick (action that counts its firings in demo.ticks)" || bad "seed demo:tick ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_REGISTRATIONS=true

  mcp_req tools/list '{}'
  if has_tool create_schedule && has_tool create_subscription && has_tool list_registrations \
     && has_tool delete_registration && has_tool get_operation; then
    ok "with the flag set against a host advertising the features, all five tools are listed"
  else
    bad "a registration/operation tool is missing from tools/list: $(tool_names)"
  fi

  call create_schedule '{"target":"demo:tick","intervalSeconds":1}'
  SCHED_ID=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.id // empty')
  if tool_ok && [ -n "$SCHED_ID" ]; then
    ok "create_schedule registers demo:tick every 1 s and returns its id ($SCHED_ID)"
  else
    bad "create_schedule failed or returned no id: $BODY"
  fi

  call list_registrations '{}'
  if tool_ok && printf '%s' "$BODY" | jq -e --arg id "$SCHED_ID" '[.result.structuredContent.schedules[]?.id] | index($id) != null' >/dev/null 2>&1; then
    ok "list_registrations shows the new schedule"
  else
    bad "list_registrations does not list $SCHED_ID: $BODY"
  fi
  # the host agrees (black-box cross-check, independent of the bridge)
  curl -gs "$BASE/v1/schedules" | jq -e --arg id "$SCHED_ID" '[.schedules[].id] | index($id) != null' >/dev/null 2>&1 \
    && ok "the host's own GET /v1/schedules lists it too" || bad "the host does not list $SCHED_ID"

  if wait_until 20 ticked; then
    ok "the schedule fired: demo.ticks reached $(ticks)"
  else
    bad "the schedule never fired within 20 s (demo.ticks=$(ticks))"
  fi

  call delete_registration "$(jq -nc --arg id "$SCHED_ID" '{id:$id,kind:"schedule"}')"
  tool_ok && ok "delete_registration removes the schedule" || bad "delete_registration failed: $BODY"
  call list_registrations '{}'
  if tool_ok && printf '%s' "$BODY" | jq -e --arg id "$SCHED_ID" '[.result.structuredContent.schedules[]?.id] | index($id) == null' >/dev/null 2>&1; then
    ok "list_registrations no longer shows it"
  else
    bad "the deleted schedule is still listed: $BODY"
  fi
  # let an in-flight firing land, then prove no further firings happen
  sleep 2
  BEFORE=$(ticks)
  sleep 3
  AFTER=$(ticks)
  [ "$BEFORE" = "$AFTER" ] && ok "demo.ticks stayed at $AFTER for 3 s after the delete (it stopped firing)" \
    || bad "the schedule kept firing after delete: $BEFORE -> $AFTER"

  # a second delete is the host's 404 as a tool error, never a crash
  call delete_registration "$(jq -nc --arg id "$SCHED_ID" '{id:$id,kind:"schedule"}')"
  printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.status == 404' >/dev/null 2>&1 \
    && ok "deleting it again is the host's 404 as a tool error" || bad "second delete should be a 404 tool error: $BODY"

  # unsafe ids never reach the host
  for id in '../v1/schedules' 'sch-1/../../x' 'sch-1?all=1' '' '..'; do
    call delete_registration "$(jq -nc --arg id "$id" '{id:$id,kind:"schedule"}')"
    refused_call && ok "delete_registration refuses id '$id'" || bad "delete_registration accepted id '$id': $BODY"
  done
  call create_schedule '{"target":"demo:tick","intervalSeconds":0}'
  refused_call && ok "create_schedule refuses intervalSeconds 0" || bad "intervalSeconds 0 accepted: $BODY"
  call create_schedule '{"target":"demo:tick/policy","intervalSeconds":5}'
  refused_call && ok "create_schedule refuses a facet target" || bad "facet target accepted: $BODY"
  [ "$(curl -gs "$BASE/v1/schedules" | jq '.schedules | length')" = "0" ] \
    && ok "none of the refused calls registered anything" || bad "a refused create_schedule registered something"

  mcp_stop
  stop_host
}

run_subscription_round() {
  say "M9 task 5 — a subscription fires on a data-plane write"
  start_host "$HOSTENV" "$MIN1" || exit 1
  deploy_js "demo:react" action "" "" "$REACT_JS"
  is_2xx && ok "seed demo:react (action that sets demo.reacted)" || bad "seed demo:react ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_REGISTRATIONS=true

  # ADR-0110: a subscription's topic must already exist and be readable, so create it first
  call put_object '{"path":"rooms/lobby","value":{"title":"Lobby"}}'
  tool_ok && ok "put_object creates rooms/lobby before subscribing" || bad "put_object (create) failed: $BODY"
  call create_subscription '{"topic":"rooms/lobby","target":"demo:react"}'
  SUB_ID=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.id // empty')
  if tool_ok && [ -n "$SUB_ID" ]; then
    ok "create_subscription binds rooms/lobby to demo:react ($SUB_ID)"
  else
    bad "create_subscription failed or returned no id: $BODY"
  fi
  call list_registrations '{}'
  if tool_ok && printf '%s' "$BODY" | jq -e --arg id "$SUB_ID" '[.result.structuredContent.subscriptions[]?.id] | index($id) != null' >/dev/null 2>&1; then
    ok "list_registrations shows the subscription"
  else
    bad "list_registrations does not list $SUB_ID: $BODY"
  fi
  reacted && bad "demo.reacted was already set before any write" || ok "control: demo.reacted is unset before the write"

  # the data-plane write, through the bridge's own tool
  call put_object '{"path":"rooms/lobby","value":{"title":"Lobby, renamed"}}'
  tool_ok && ok "put_object updates rooms/lobby" || bad "put_object failed: $BODY"
  if wait_until 20 reacted; then
    ok "the write fired the subscription: demo.reacted is set"
  else
    bad "the subscription never fired within 20 s"
  fi

  call delete_registration "$(jq -nc --arg id "$SUB_ID" '{id:$id,kind:"subscription"}')"
  tool_ok && ok "delete_registration removes the subscription (collection named by kind)" || bad "delete failed: $BODY"
  [ "$(curl -gs "$BASE/v1/subscriptions" | jq '.subscriptions | length')" = "0" ] \
    && ok "the host lists no subscriptions afterwards" || bad "the subscription is still on the host"

  mcp_stop
  stop_host
}

run_operation_round() {
  say "M9 task 5 — get_operation returns the status of an async invocation"
  start_host "$HOSTENV" || exit 1
  deploy_js "demo:slow" action "" "" "$SLOW_JS"
  is_2xx && ok "seed demo:slow" || bad "seed demo:slow ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  LOC=$(curl -gs -D - -o /dev/null -X POST -H 'Prefer: respond-async' --data-binary 'x' "$BASE/v1/demo:slow" \
    | tr -d '\r' | sed -n 's/^[Ll]ocation: *//p')
  OP_ID="${LOC##*/}"
  if [ -n "$OP_ID" ]; then
    ok "Prefer: respond-async answered 202 with an operation ($LOC)"
  else
    bad "no operation Location from the async invoke"
  fi

  opdone() { call get_operation "$(jq -nc --arg id "$OP_ID" '{id:$id}')"; printf '%s' "$BODY" | jq -e '.result.structuredContent.done == true' >/dev/null 2>&1; }
  if wait_until 20 opdone; then
    ok "get_operation reports done: true"
  else
    bad "get_operation never reported done: $BODY"
  fi
  if printf '%s' "$BODY" | jq -e '.result.isError != true and (.result.structuredContent | has("result") or has("error"))' >/dev/null 2>&1; then
    ok "the finished operation carries its result (or error)"
  else
    bad "a done operation lacks result/error: $BODY"
  fi

  call get_operation '{"id":"op-0-doesnotexist"}'
  printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.status == 404' >/dev/null 2>&1 \
    && ok "an unknown operation is the host's 404 as a tool error" || bad "unknown op should be a 404 tool error: $BODY"
  for id in '../v1/schedules' 'a/b' 'op-1?x=1' '' '..'; do
    call get_operation "$(jq -nc --arg id "$id" '{id:$id}')"
    refused_call && ok "get_operation refuses id '$id'" || bad "get_operation accepted id '$id': $BODY"
  done
  mcp_stop
  stop_host
}

run_gating_round() {
  say "M9 task 5 — gating: the flag, and the host's own features"
  start_host "$HOSTENV" || exit 1
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if ! has_tool create_schedule && ! has_tool create_subscription && ! has_tool delete_registration \
     && has_tool list_registrations && has_tool get_operation; then
    ok "without RESTACT_MCP_ALLOW_REGISTRATIONS the three writes are absent and the two reads are listed"
  else
    bad "flag-off listing wrong: $(tool_names)"
  fi
  for t in create_schedule create_subscription delete_registration; do
    call "$t" '{"id":"sch-1-x","target":"demo:tick","intervalSeconds":5,"topic":"a/b"}'
    printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 \
      && ok "calling $t anyway is invalid_params" || bad "$t without the flag should be -32602: $BODY"
  done
  mcp_stop
  stop_host

  # a host without `schedules`: no create_schedule, the rest still served
  start_host "$HOSTENV" RESTACT_DISABLE_SCHEDULES=1 || exit 1
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_REGISTRATIONS=true
  mcp_req tools/list '{}'
  if ! has_tool create_schedule && has_tool create_subscription && has_tool list_registrations && has_tool delete_registration; then
    ok "on a host without \`schedules\`, create_schedule is absent (subscriptions tools remain)"
  else
    bad "listing against a schedules-less host is wrong: $(tool_names)"
  fi
  call create_schedule '{"target":"demo:tick","intervalSeconds":5}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602 or .result.isError == true' >/dev/null 2>&1 \
    && ok "calling create_schedule anyway is refused" || bad "create_schedule on a schedules-less host was accepted: $BODY"
  call list_registrations '{}'
  tool_ok && printf '%s' "$BODY" | jq -e '.result.structuredContent | has("schedules") | not' >/dev/null 2>&1 \
    && ok "list_registrations on that host asks only for subscriptions" || bad "list_registrations should omit schedules there: $BODY"
  mcp_stop
  stop_host

  # a host without event delivery: no verb-subscriptions token, so no create_subscription
  start_host "$HOSTENV" RESTACT_DISABLE_EVENTS=1 || exit 1
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_REGISTRATIONS=true
  mcp_req tools/list '{}'
  if ! has_tool create_subscription && has_tool create_schedule; then
    ok "on a host without \`verb-subscriptions\`, create_subscription is absent (create_schedule remains)"
  else
    bad "listing against an events-less host is wrong: $(tool_names)"
  fi
  mcp_stop
  stop_host
}

run_schedule_round
run_subscription_round
run_operation_round
run_gating_round

summary
