#!/usr/bin/env bash
# M9 — request plumbing: opt-in flag matrix (DESIGN.md D22), `host_features`, request options
# (`if_match`, `filter`), `VERBSMITH_REQUEST_TIMEOUT_SECS`, and compact tool output. Written
# BEFORE the implementation (TDD): every case below is expected to fail until M9 task 1 lands.
#
# Port/kill discipline: this suite runs its host on its OWN port and kills only by the PID lib.sh
# recorded (`stop_host`) — it deliberately has no by-pattern kill (the older suites' `pkill -f`
# lines would take down every other agent's host and bridge on a shared box).
set -u
cd "$(dirname "$0")/.." || exit 1
M9_PORT="${M9_PORT:-18192}"
BASE="http://127.0.0.1:$M9_PORT"
# shellcheck source=SCRIPTDIR/lib.sh
. scripts/lib.sh

require_jq
require_host_bin
require_js_runner

HOSTENV="RESTACT_BIND=127.0.0.1:$M9_PORT"

# rollback_verb is gated by VERBSMITH_ALLOW_DEPLOY, which defaults ON, so it is not absent here;
# the unit test rollback_verb_follows_allow_deploy pins both directions of that gate.
GATED_TOOLS='["set_verb_policy","set_verb_props","create_schedule","create_subscription","delete_registration","put_blob","get_blob"]'
READ_TOOLS='["get_verb","verb_history","get_policy","host_features","list_registrations","get_operation"]'

# Burns ~3.6 s of CPU in the host before its own fuel budget ends it (429), so a 1 s
# bridge-side timeout must fire first.
SLOW_JS='function invoke(input) {
  var t = Date.now();
  while (Date.now() - t < 4000) {}
  return { done: true };
}'

is_tool_error() { printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1; }

run_default_round() {
  say "M9 — no new flags: every gated tool and argument is absent, reads are present, call-time refusal"
  start_host "$HOSTENV" || exit 1
  mcp_start VERBSMITH_HOST_URL="$BASE"

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e --argjson g "$GATED_TOOLS" '
      ([.result.tools[].name] as $n | [$g[] | select(. as $t | $n | index($t))] | length) == 0
    ' >/dev/null 2>&1; then
    ok "tools/list with no M9 flags lists none of the gated tools"
  else
    bad "a gated tool is listed with no flags set: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi

  if printf '%s' "$BODY" | jq -e --argjson r "$READ_TOOLS" '
      ([.result.tools[].name] as $n | [$r[] | select(. as $t | $n | index($t) | not)] | length) == 0
    ' >/dev/null 2>&1; then
    ok "tools/list lists every ungated read tool (get_verb … get_operation)"
  else
    bad "a read tool is missing from tools/list: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi

  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties) as $p
      | ($p | has("runs_as") or has("invoker") or has("exec")) | not
    ' >/dev/null 2>&1; then
    ok "deploy_verb schema has no runs_as/invoker/exec without VERBSMITH_ALLOW_VERB_ADMIN"
  else
    bad "deploy_verb schema leaks a verb-admin argument: $BODY"
  fi

  # Call-time refusal: never the listing alone.
  mcp_req tools/call '{"name":"set_verb_policy","arguments":{"route":"demo:x","policy":{}}}'
  if printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1; then
    ok "calling gated set_verb_policy anyway is refused with invalid_params"
  else
    bad "set_verb_policy without the flag should be invalid_params (-32602): $BODY"
  fi

  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"x","kind":"function","source":"function invoke(){return 1}","runs_as":"owner"}}'
  if printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1; then
    ok "deploy_verb naming runs_as without the flag is refused with invalid_params"
  else
    bad "deploy_verb runs_as without the flag should be invalid_params (-32602): $BODY"
  fi

  mcp_stop
  stop_host
}

run_flags_round() {
  say "M9 — flags set: gated tools and arguments appear; host_features echoes discovery"
  FILE_ROOT=$(mktemp -d)
  start_host "$HOSTENV" || exit 1
  mcp_start VERBSMITH_HOST_URL="$BASE" \
    VERBSMITH_ALLOW_VERB_ADMIN=1 VERBSMITH_ALLOW_REGISTRATIONS=true \
    VERBSMITH_FILE_ROOT="$FILE_ROOT" VERBSMITH_ALLOW_DATA_WRITES=true

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e --argjson g "$GATED_TOOLS" '
      ([.result.tools[].name] as $n | [$g[] | select(. as $t | $n | index($t) | not)] | length) == 0
    ' >/dev/null 2>&1; then
    ok "tools/list with every flag set lists all seven gated tools"
  else
    bad "a gated tool is missing with its flag set: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi

  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties)
      | has("runs_as") and has("invoker") and has("exec")
    ' >/dev/null 2>&1; then
    ok "deploy_verb schema gains runs_as/invoker/exec with VERBSMITH_ALLOW_VERB_ADMIN"
  else
    bad "deploy_verb schema lacks a verb-admin argument with the flag set: $BODY"
  fi

  req GET "$BASE/.well-known/restact"
  local want
  want=$(printf '%s' "$BODY" | jq -cS '.service.features')

  mcp_req tools/call '{"name":"host_features","arguments":{}}'
  if printf '%s' "$BODY" | jq -e --argjson want "$want" '
      .result.isError != true
      and (.result.structuredContent.features | sort) == ($want | sort)
      and (.result.structuredContent | has("serviceConfig"))
    ' >/dev/null 2>&1; then
    ok "host_features returns service.features (matching the host's discovery) plus serviceConfig"
  else
    bad "host_features does not echo discovery's service.features: $BODY"
  fi

  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
}

run_options_round() {
  say "M9 — request options: stale if_match surfaces the host's 412; list filter; compact output"
  start_host "$HOSTENV" || exit 1
  mcp_start VERBSMITH_HOST_URL="$BASE"

  mcp_req tools/call '{"name":"put_object","arguments":{"path":"library/book/1","value":{"title":"Dune","kind":"book"}}}'
  is_tool_error && bad "seed put_object failed: $BODY"
  mcp_req tools/call '{"name":"put_object","arguments":{"path":"library/disc/1","value":{"title":"Alien","kind":"disc"}}}'
  is_tool_error && bad "seed put_object (disc) failed: $BODY"

  mcp_req tools/call '{"name":"put_object","arguments":{"path":"library/book/1","value":{"title":"Dune II"},"if_match":"\"stale-etag\""}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError == true and (.result.structuredContent.status == 412)
    ' >/dev/null 2>&1; then
    ok "put_object with a stale if_match: tool error carrying the host's 412 problem JSON"
  else
    bad "stale if_match should surface a 412 tool error with problem JSON: $BODY"
  fi

  mcp_req tools/call '{"name":"get_object","arguments":{"path":"library/book/1"}}'
  if printf '%s' "$BODY" | jq -e '.result.structuredContent.title == "Dune"' >/dev/null 2>&1; then
    ok "the refused conditional write changed nothing"
  else
    bad "object changed despite a failed precondition: $BODY"
  fi

  mcp_req tools/call '{"name":"list_objects","arguments":{"filter":"kind=book"}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and ([.result.structuredContent.objects[].path] | index("library/book/1")) != null
      and ([.result.structuredContent.objects[].path] | index("library/disc/1")) == null
    ' >/dev/null 2>&1; then
    ok "list_objects filter=kind=book narrows to the matching object (object-query advertised)"
  else
    bad "list_objects filter should narrow the listing: $BODY"
  fi

  # Compact output: exactly one text block, whose bytes are the minified body plus a small fixed
  # overhead at most (no pretty-printed or summary copy).
  mcp_req tools/call '{"name":"host_features","arguments":{}}'
  local n_blocks text_bytes body_bytes
  n_blocks=$(printf '%s' "$BODY" | jq '.result.content | length')
  text_bytes=$(printf '%s' "$BODY" | jq -j '.result.content[0].text' | wc -c)
  body_bytes=$(printf '%s' "$BODY" | jq -cj '.result.structuredContent' | wc -c)
  if [ "$n_blocks" = "1" ] && [ "$text_bytes" -le $((body_bytes + 16)) ] && [ "$body_bytes" -gt 0 ]; then
    ok "host_features result: one text block, ${text_bytes}B text vs ${body_bytes}B minified body"
  else
    bad "result is not compact: blocks=$n_blocks text=${text_bytes}B body=${body_bytes}B"
  fi

  # A body with several fields, so a pretty-printed copy cannot hide inside the overhead.
  mcp_req tools/call '{"name":"put_object","arguments":{"path":"library/book/2","value":{"title":"Emma","author":"Austen","year":"1815","kind":"book","shelf":"A3","note":"first edition"}}}'
  is_tool_error && bad "seed put_object (book 2) failed: $BODY"
  mcp_req tools/call '{"name":"get_object","arguments":{"path":"library/book/2"}}'
  n_blocks=$(printf '%s' "$BODY" | jq '.result.content | length')
  text_bytes=$(printf '%s' "$BODY" | jq -j '.result.content[0].text' | wc -c)
  body_bytes=$(printf '%s' "$BODY" | jq -cj '.result.structuredContent' | wc -c)
  if [ "$n_blocks" = "1" ] && [ "$text_bytes" -le $((body_bytes + 16)) ] && [ "$body_bytes" -gt 0 ]; then
    ok "get_object result: one text block, ${text_bytes}B text vs ${body_bytes}B minified body"
  else
    bad "get_object result is not compact: blocks=$n_blocks text=${text_bytes}B body=${body_bytes}B"
  fi

  mcp_stop
  stop_host
}

run_timeout_round() {
  say "M9 — VERBSMITH_REQUEST_TIMEOUT_SECS: a verb that outlives it is a timeout tool error"
  start_host "$HOSTENV" || exit 1
  # wall_ms=20000 lifts the verb's own 2 s wall so the HOST never answers first with its own 408;
  # the only deadline that can fire inside the 1 s window is the bridge's.
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary "$SLOW_JS" "$BASE/v1/modules?verb=demo:slow&kind=function&lang=text/javascript&wall_ms=20000")
  [ "$RC" = "201" ] || bad "seed of demo:slow failed (RC=$RC)"

  mcp_start VERBSMITH_HOST_URL="$BASE" VERBSMITH_REQUEST_TIMEOUT_SECS=1
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:slow"}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError == true
      and (.result.structuredContent.status? == null)
      and ([.result.content[].text] | join(" ") | test("timed out|timeout"; "i"))
    ' >/dev/null 2>&1; then
    ok "a verb sleeping past the request timeout yields a tool error that says it was a timeout ($(printf "%s" "$BODY" | jq -c "[.result.content[].text]" | cut -c1-200))"
  else
    bad "expected a timeout tool error, got: $BODY"
  fi

  mcp_stop
  stop_host
}

run_ifmatch_scope_round() {
  say "M9 — if_match only where the host enforces it: delete_verb refuses it and the verb survives"
  start_host "$HOSTENV" || exit 1
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){return {ok:true}}' "$BASE/v1/modules?verb=demo:keep&kind=function&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:keep failed (RC=$RC)"
  mcp_start VERBSMITH_HOST_URL="$BASE"

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[] | select(.name=="delete_verb") | .inputSchema.properties | has("if_match")] | any) | not
    ' >/dev/null 2>&1; then
    ok "delete_verb's schema does not offer if_match (the host ignores it on DELETE :code)"
  else
    bad "delete_verb schema offers if_match: $BODY"
  fi

  mcp_req tools/call '{"name":"delete_verb","arguments":{"object":"demo","verb":"keep","if_match":"\"stale-etag\""}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError == true and ([.result.content[].text] | join(" ") | test("does not enforce"))
    ' >/dev/null 2>&1; then
    ok "delete_verb with if_match is a tool error saying the host does not enforce it"
  else
    bad "delete_verb with if_match should be refused: $BODY"
  fi

  req GET "$BASE/.well-known/restact"
  if printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("demo:keep") != null' >/dev/null 2>&1; then
    ok "the refused delete_verb changed nothing: demo:keep still exists"
  else
    bad "demo:keep was deleted despite the refusal: $BODY"
  fi

  mcp_stop
  stop_host
}

run_default_round
run_flags_round
run_ifmatch_scope_round
run_options_round
run_timeout_round

summary
