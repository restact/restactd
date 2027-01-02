#!/usr/bin/env bash
# Consolidated MCP Admin & Registrations Suite: M9 admin tools + M9 schedules/subscriptions/operations.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner
[ -x "$VBIN" ] || { echo "restact not built at $VBIN; build: cargo build -p restact"; exit 2; }

test_host_kill_port
test_host_preflight

# === M9: Admin Tools ===
# M9 — request plumbing: opt-in flag matrix (DESIGN.md D22), `host_features`, request options
# (`if_match`, `filter`), `RESTACT_MCP_REQUEST_TIMEOUT_SECS`, and compact tool output. Written
# BEFORE the implementation (TDD): task 1's cases were red until it landed; the deploy_verb rounds
# (run_deploy_round, run_deploy_auth_round) cover M9 task 2.
#
# Port/kill discipline: this suite runs its host on its OWN port and kills only by the PID lib.sh
# recorded (`stop_host`) — it deliberately has no by-pattern kill (a kill by binary path
# would take down every other agent's host and bridge on a shared box).
M9_PORT="${M9_PORT:-18192}"
BASE="http://127.0.0.1:$M9_PORT"


HOSTENV="RESTACT_BIND=127.0.0.1:$M9_PORT"

# rollback_verb is gated by RESTACT_MCP_ALLOW_DEPLOY, which defaults ON, so it is not absent here;
# the unit test rollback_verb_follows_allow_deploy pins both directions of that gate.
GATED_TOOLS='["set_verb_policy","set_verb_props","create_schedule","create_subscription","delete_registration","put_blob","get_blob"]'
READ_TOOLS='["get_verb","verb_history","get_policy","host_features","list_registrations","get_operation"]'

# Busy-waits 4 s. The timeout round deploys it with raised wall AND fuel bounds so neither
# host-side limit can end it inside the bridge's 1 s window, on any CPU (restact#335: on the
# default 200M fuel a fast runner hit 429 cpu-budget first).
SLOW_JS='function invoke(input) {
  var t = Date.now();
  while (Date.now() - t < 4000) {}
  return { done: true };
}'

is_tool_error() { printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1; }

run_default_round() {
  say "M9 — no new flags: every gated tool and argument is absent, reads are present, call-time refusal"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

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
    ok "deploy_verb schema has no runs_as/invoker/exec without RESTACT_MCP_ALLOW_VERB_ADMIN"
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

  # Every gated deploy_verb argument is refused at call time, one by one (M9 task 2), with a
  # benign value too: the argument being NAMED is what the gate refuses.
  for kv in '"invoker":false' '"invoker":true' '"exec":"public"' '"exec":"owner"'; do
    mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"x","kind":"function","source":"function invoke(){return 1}",'"$kv"'}}'
    if printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1; then
      ok "deploy_verb naming $kv without the flag is refused with invalid_params"
    else
      bad "deploy_verb $kv without the flag should be invalid_params (-32602): $BODY"
    fi
  done
  req GET "$BASE/.well-known/restact"
  if printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("demo:x") == null' >/dev/null 2>&1; then
    ok "none of the refused deploy_verb calls created demo:x"
  else
    bad "a refused deploy_verb call still deployed demo:x: $BODY"
  fi

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties) as $p
      | ["fuel","mem_mb","wall_ms","description","compose","object_data","event","llm","if_match"]
      | all(. as $k | $p | has($k))
    ' >/dev/null 2>&1; then
    ok "deploy_verb schema offers the ungated options (fuel, mem_mb, wall_ms, description, compose/object/event/llm)"
  else
    bad "deploy_verb schema lacks an ungated option: $BODY"
  fi

  mcp_stop
  stop_host
  section_done run_default_round
}

run_flags_round() {
  say "M9 — flags set: gated tools and arguments appear; host_features echoes discovery"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-admin.XXXXXX")
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE" \
    RESTACT_MCP_ALLOW_VERB_ADMIN=1 RESTACT_MCP_ALLOW_REGISTRATIONS=true \
    RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=true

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
    ok "deploy_verb schema gains runs_as/invoker/exec with RESTACT_MCP_ALLOW_VERB_ADMIN"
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
  section_done run_flags_round
}

run_options_round() {
  say "M9 — request options: stale if_match surfaces the host's 412; list filter; compact output"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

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
  section_done run_options_round
}

run_timeout_round() {
  say "M9 — RESTACT_MCP_REQUEST_TIMEOUT_SECS: a verb that outlives it is a timeout tool error"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  # wall_ms=20000 lifts the verb's own 2 s wall so the HOST never answers first with its own 504,
  # and fuel=100000000000 (the default RESTACT_MAX_VERB_FUEL ceiling) does the same for the 429
  # cpu-budget, whose default 200M a fast CPU burns in under 1 s. The only deadline that can
  # fire inside the 1 s window is then the bridge's.
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary "$SLOW_JS" "$BASE/act/modules?verb=demo:slow&kind=function&lang=text/javascript&wall_ms=20000&fuel=100000000000")
  [ "$RC" = "201" ] || bad "seed of demo:slow failed (RC=$RC)"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_REQUEST_TIMEOUT_SECS=1
  mcp_req tools/call '{"name":"call_function","arguments":{"route":"demo:slow"}}'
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
  section_done run_timeout_round
}

run_ifmatch_scope_round() {
  say "ADR-0108 — if_match on the verb-management writes (verb-conditional-requests): a stale ETag is a 412 and the verb survives"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){return {ok:true}}' "$BASE/act/modules?verb=demo:keep&kind=function&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:keep failed (RC=$RC)"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_VERB_ADMIN=1

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[] | select(.name=="delete_verb" or .name=="rollback_verb" or .name=="set_verb_policy" or .name=="set_verb_props")
        | .inputSchema.properties | has("if_match")] | all)
      and ([.result.tools[] | select(.name=="deploy_verb") | .inputSchema.properties | has("if_none_match")] | all)
    ' >/dev/null 2>&1; then
    ok "the four management writes offer if_match and deploy_verb offers if_none_match (the host advertises verb-conditional-requests)"
  else
    bad "management tool schemas should offer the conditional options: $BODY"
  fi

  mcp_req tools/call '{"name":"delete_verb","arguments":{"object":"demo","verb":"keep","if_match":"\"stale-etag\""}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and ([.result.content[].text] | join(" ") | test("412|precondition"; "i"))' >/dev/null 2>&1; then
    ok "delete_verb with a stale if_match is a tool error carrying the host's 412"
  else
    bad "delete_verb with a stale if_match should surface a 412: $BODY"
  fi
  req GET "$BASE/.well-known/restact"
  if printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("demo:keep") != null' >/dev/null 2>&1; then
    ok "the refused delete_verb changed nothing: demo:keep still exists"
  else
    bad "demo:keep was deleted despite the stale if_match: $BODY"
  fi

  # The code ETag is the quoted sourceSha256 (ADR-0108 D8); the matching ETag deletes.
  local ETAG
  ETAG=$(curl -gsI "$BASE/act/demo:keep/code" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')
  [ -n "$ETAG" ] || bad "GET :code returned no ETag"
  mcp_req tools/call "$(jq -nc --arg e "$ETAG" '{name:"delete_verb",arguments:{object:"demo",verb:"keep",if_match:$e}}')"
  req GET "$BASE/.well-known/restact"
  if printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("demo:keep") == null' >/dev/null 2>&1; then
    ok "delete_verb with the current ETag ($ETAG) deletes the verb"
  else
    bad "delete_verb with the current ETag should delete demo:keep: $BODY"
  fi

  # Create-only: deploy_verb if_none_match "*" on an existing route is a 412 and replaces nothing.
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){return {v:1}}' "$BASE/act/modules?verb=demo:once&kind=function&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:once failed (RC=$RC)"
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"once","kind":"function","source":"function invoke(i){return {v:2}}","if_none_match":"*"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
     && [ "$(curl -gs "$BASE/act/demo:once/code")" = 'function invoke(i){return {v:1}}' ]; then
    ok "deploy_verb if_none_match=* on an existing route is refused and the source is unchanged"
  else
    bad "create-only on an existing route should be refused with nothing replaced: $BODY"
  fi

  # An options redeploy under the deployment tag (ADR-0108 D15), on the same verb.
  mcp_req tools/call '{"name":"get_verb","arguments":{"object":"demo","verb":"once"}}'
  local DTAG
  DTAG=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.etags.deployment // empty')
  if [ -n "$DTAG" ] && [ "$DTAG" = "$(curl -gs "$BASE/act/demo:once/meta" | jq -r '.deploymentTag // empty')" ]; then
    ok "get_verb returns etags.deployment, the deploymentTag of meta"
  else
    bad "get_verb should return etags.deployment: $BODY"
  fi
  mcp_req tools/call "$(jq -nc --arg e "$DTAG" '{name:"deploy_verb",arguments:{object:"demo",verb:"once",kind:"function",source:"function invoke(i){return {v:3}}",wall_ms:1500,if_match:$e}}')"
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && [ "$(curl -gs "$BASE/act/demo:once/code")" = 'function invoke(i){return {v:3}}' ]; then
    ok "an options redeploy with the tag from get_verb replaces the verb"
  else
    bad "an options redeploy with the current tag should replace: $BODY"
  fi
  mcp_req tools/call "$(jq -nc --arg e "$DTAG" '{name:"deploy_verb",arguments:{object:"demo",verb:"once",kind:"function",source:"function invoke(i){return {v:4}}",wall_ms:1700,if_match:$e}}')"
  if printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.status == 412' >/dev/null 2>&1 \
     && [ "$(curl -gs "$BASE/act/demo:once/code")" = 'function invoke(i){return {v:3}}' ]; then
    ok "an options redeploy with a stale tag is a tool error carrying the host's 412, and the verb survives"
  else
    bad "a stale deployment tag should be a 412 that replaces nothing: $BODY"
  fi

  mcp_stop
  stop_host
  section_done run_ifmatch_scope_round
}

# structuredContent of the last tools/call, as compact JSON.
sc() { printf '%s' "$BODY" | jq -c '.result.structuredContent'; }
# The verb descriptor and the policy of a route, read straight from the host (key-sorted).
meta_of()   { curl -gs "$BASE/act/$1/meta" | jq -S '.verb'; }
policy_of() { curl -gs "$BASE/act/$1/policy" | jq -S '.'; }

run_deploy_round() {
  say "M9 task 2 — deploy_verb options: create, options redeploy refused, created, D12 echo"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_VERB_ADMIN=1

  # --- create with runs_as=owner and invoker, plus a description and a wildcard call edge ---
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"made","kind":"action","source":"function invoke(i){ return {ok:true}; }","runs_as":"owner","invoker":true,"description":"Owns it.","calls":["*:accept"]}}'
  if printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true and .result.structuredContent.created == true' >/dev/null 2>&1; then
    ok "create with runs_as=owner, invoker, description: succeeds and reports created:true"
  else
    bad "create with options should succeed with created:true: $BODY"
  fi
  if meta_of demo:made | jq -e '.runsAs == "owner" and .invoker == true and .description == "Owns it."' >/dev/null 2>&1; then
    ok "the host's meta shows runsAs=owner, invoker=true and the description"
  else
    bad "meta does not show the created options: $(meta_of demo:made)"
  fi
  if meta_of demo:made | jq -e '[.callGraph[].verb] == ["*:accept"]' >/dev/null 2>&1; then
    ok "the wildcard call edge *:accept is recorded"
  else
    bad "calls=*:accept was not recorded: $(meta_of demo:made | jq -c .callGraph)"
  fi

  # --- seed demo:pol straight through the host (not the bridge), so the redeploy assertions below
  # do not depend on the create path working ---
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){ return {ok:true}; }' \
    "$BASE/act/modules?verb=demo:pol&kind=action&lang=text/javascript&runs_as=owner&invoker=1&description=Owns+it.&calls=*:accept")
  [ "$RC" = "201" ] || bad "seed of demo:pol failed (RC=$RC)"

  # --- an options redeploy of an EXISTING route (verb-private-default): ONE request, the policy
  # is kept (D3), every declaration not named is carried over, and `exec` moves execute alone ---
  req PUT "$BASE/act/demo:pol/policy" '{"execute":["owner"]}'
  is_2xx || bad "seed policy PUT failed ($RC): $BODY"
  BEFORE=$(meta_of demo:pol)
  PBEFORE=$(policy_of demo:pol)
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:2}; }","wall_ms":1500}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true and .result.structuredContent.created == false' >/dev/null 2>&1 \
     && [ "$(policy_of demo:pol)" = "$PBEFORE" ] \
     && meta_of demo:pol | jq -e '.runsAs == "owner" and .invoker == true and .description == "Owns it." and ([.callGraph[].verb] == ["*:accept"]) and .capabilities.maxDurationSeconds == 1.5' >/dev/null 2>&1; then
    ok "options redeploy (wall_ms): created:false, policy kept, runsAs/invoker/description/calls carried, the limit changed"
  else
    bad "options redeploy should carry declarations and keep the policy: $BODY / $(meta_of demo:pol) / $(policy_of demo:pol)"
  fi
  [ "$(code_of demo:pol)" = 'function invoke(i){ return {ok:true,v:2}; }' ] \
    && ok "the options redeploy replaced the source" || bad "source not replaced: $(code_of demo:pol)"
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:3}; }","exec":"public"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && [ "$(npolicy_of demo:pol | jq -c .execute)" = '["public"]' ] \
     && [ "$(npolicy_of demo:pol | jq -c .read)" = "$(printf '%s' "$PBEFORE" | jq -c '[.read]|flatten')" ]; then
    ok "exec=public on an options redeploy sets execute only; read is untouched"
  else
    bad "exec should move execute alone: $BODY / $(policy_of demo:pol)"
  fi
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:4}; }","calls":[]}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && meta_of demo:pol | jq -e '(.callGraph // []) | length == 0' >/dev/null 2>&1; then
    ok "calls:[] on an options redeploy clears the call edges"
  else
    bad "calls:[] should clear the edges: $BODY / $(meta_of demo:pol | jq -c .callGraph)"
  fi

  # --- `requires`: feature tokens the verb needs, forwarded to the host's `requires` parameter ---
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:6}; }","requires":["object-data-access"]}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && meta_of demo:pol | jq -e '.requiresFeatures == ["object-data-access"]' >/dev/null 2>&1; then
    ok "requires:[object-data-access] on an options redeploy: the host's meta shows requiresFeatures"
  else
    bad "requires should reach the host and show as requiresFeatures: $BODY / $(meta_of demo:pol | jq -c .requiresFeatures)"
  fi
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:7}; }","wall_ms":1700}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && meta_of demo:pol | jq -e '.requiresFeatures == ["object-data-access"]' >/dev/null 2>&1; then
    ok "another option's redeploy carries requiresFeatures over (a POST that omits it would clear it)"
  else
    bad "requiresFeatures should survive an unrelated options redeploy: $BODY / $(meta_of demo:pol | jq -c .requiresFeatures)"
  fi
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:8}; }","requires":[]}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && meta_of demo:pol | jq -e 'has("requiresFeatures") | not' >/dev/null 2>&1; then
    ok "requires:[] on a redeploy clears requiresFeatures"
  else
    bad "requires:[] should clear the list: $BODY / $(meta_of demo:pol | jq -c .requiresFeatures)"
  fi
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:9}; }","requires":["no-such-feature"]}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and (.result.structuredContent.status? == 501) and (tostring | contains("no-such-feature"))' >/dev/null 2>&1 \
     && meta_of demo:pol | jq -e 'has("requiresFeatures") | not' >/dev/null 2>&1 \
     && [ "$(code_of demo:pol)" = 'function invoke(i){ return {ok:true,v:8}; }' ]; then
    ok "an unadvertised token: 501 naming it, and the verb is untouched"
  else
    bad "an unadvertised token should be 501 naming it with nothing deployed: $BODY / $(code_of demo:pol)"
  fi

  # --- an ALIAS spelling of the existing route ("demo/") is the existing route (review R1) ---
  PBEFORE=$(policy_of demo:pol)
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo/","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:5}; }","wall_ms":1600}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true and .result.structuredContent.created == false' >/dev/null 2>&1 \
     && [ "$(policy_of demo:pol)" = "$PBEFORE" ] \
     && meta_of demo:pol | jq -e '.runsAs == "owner" and .capabilities.maxDurationSeconds == 1.6' >/dev/null 2>&1; then
    ok "alias object 'demo/' with an option is an options redeploy of the existing route (created:false), policy kept, runsAs carried"
  else
    bad "alias options redeploy should replace the existing route: $BODY"
  fi
  BEFORE=$(meta_of demo:pol)
  PBEFORE=$(policy_of demo:pol)
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo/","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:3}; }"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true and .result.structuredContent.created == false' >/dev/null 2>&1 \
     && [ "$(meta_of demo:pol)" = "$BEFORE" ] && [ "$(policy_of demo:pol)" = "$PBEFORE" ]; then
    ok "alias object 'demo/' source-only: created:false, runsAs/limits/description and policy kept"
  else
    bad "alias source-only redeploy replaced or misreported: $BODY"
  fi

  # --- source-only redeploy: declarations and policy untouched, created:false ---
  BEFORE=$(meta_of demo:pol)
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:5}; }"}}'
  if printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true and .result.structuredContent.created == false' >/dev/null 2>&1 \
     && [ "$(meta_of demo:pol)" = "$BEFORE" ]; then
    ok "source-only redeploy: created:false and the descriptor is untouched"
  else
    bad "source-only redeploy changed something or reported wrongly: $BODY"
  fi

  # --- D12 echo ---
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"spender","kind":"action","source":"function invoke(i){ return llm.complete({prompt:\"hi\"}); }","runs_as":"owner","event":"deny"}}'
  # llm is granted only with llm=allow, so an owner verb deployed without it holds no llm and gets no warning;
  # the warning itself is checked in the withhold round, whose host offers llm-connector.
  if printf '%s' "$BODY" | jq -e '.result.isError != true and ((.result.structuredContent.warnings // []) | length) == 0' >/dev/null 2>&1; then
    ok "D12: runs_as=owner with an llm source and no llm flag deploys without a spend-policy warning"
  else
    bad "D12: an owner verb that holds no llm should carry no warning: $BODY"
  fi
  req GET "$BASE/.well-known/restact"
  printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("demo:spender") != null' >/dev/null 2>&1 \
    && ok "D12: demo:spender exists" \
    || bad "demo:spender was not deployed"
  # A script action deployed with no event flag is told that event is withheld.
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"quiet","kind":"action","source":"function invoke(i){ return 1; }","runs_as":"owner"}}'
  if printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true and (.result.structuredContent.warnings | length) == 1 and (.result.structuredContent.warnings[0] | test("event is withheld"))' >/dev/null 2>&1; then
    ok "a script action deployed with no event flag carries the host's event-withheld warning"
  else
    bad "the host's event-withheld warning should reach the tool result: $BODY"
  fi
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"nollm","kind":"action","source":"function invoke(i){ return 1; }","runs_as":"owner","llm":"deny","event":"deny"}}'
  if printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true and ((.result.structuredContent.warnings // []) | length) == 0' >/dev/null 2>&1; then
    ok "D12: an owner action with llm withheld carries no warning"
  else
    bad "llm=deny should silence the warning: $BODY"
  fi
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"plainllm","kind":"action","source":"function invoke(i){ return llm.complete({prompt:\"hi\"}); }","event":"deny"}}'
  if printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true and ((.result.structuredContent.warnings // []) | length) == 0' >/dev/null 2>&1; then
    ok "D12: llm without runs_as carries no warning"
  else
    bad "unexpected warning for llm without runs_as: $BODY"
  fi

  mcp_stop
  stop_host
  section_done run_deploy_round
}

run_noconnector_round() {
  say "restactd#932 — on a connector-less host a script action holds no llm; a bridge options redeploy leaves that unchanged"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  if curl -gs "$BASE/.well-known/restact" | jq -e '.service.features | index("llm-connector") | not' >/dev/null 2>&1; then
    ok "default host does not advertise llm-connector"
  else
    bad "default host unexpectedly advertises llm-connector; this round is vacuous"
  fi
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){ return 1; }' \
    "$BASE/act/modules?verb=demo:nc&kind=action&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:nc failed (RC=$RC)"
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){ return 1; }' \
    "$BASE/act/modules?verb=demo:nc2&kind=action&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of the control demo:nc2 failed (RC=$RC)"
  nc_ok() { meta_of demo:nc | jq -e '([.capabilities.interfaces[]] | index("rest-act:plugin/llm")) == null and .capabilities.networkAccess == "none"' >/dev/null 2>&1; }
  if nc_ok; then ok "a default script action shows no llm and networkAccess none"; else bad "demo:nc should show no llm: $(meta_of demo:nc | jq -c '.capabilities')"; fi
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_VERB_ADMIN=1
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"nc","kind":"action","source":"function invoke(i){ return 2; }","wall_ms":1500}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 && nc_ok \
     && meta_of demo:nc | jq -e '.capabilities.maxDurationSeconds == 1.5' >/dev/null 2>&1; then
    ok "an options redeploy (wall_ms only) leaves llm absent and networkAccess none, and applies the option"
  else
    bad "options redeploy on a connector-less host changed the llm picture: $BODY / $(meta_of demo:nc | jq -c '.capabilities')"
  fi
  mcp_stop
  # Restart on the SAME data dir with the connector: the bridge-redeployed verb and the control
  # (never redeployed) must agree, and neither is granted llm retroactively.
  KEEP_DIR=$DATA_DIR
  kill "$HOST_PID" 2>/dev/null; wait "$HOST_PID" 2>/dev/null
  for _ in $(seq 1 50); do curl -fsS "$BASE/healthz" >/dev/null 2>&1 || break; sleep 0.1; done
  HOST_PID=""; DATA_DIR=""
  EG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/m9-egress.XXXXXX"); chmod 700 "$EG_DIR"
  printf '{}' > "$EG_DIR/secrets.json"; chmod 600 "$EG_DIR/secrets.json"
  start_host "$HOSTENV" RESTACT_DATA_DIR="$KEEP_DIR" RESTACT_SECRETS_URL="file:$EG_DIR/secrets.json" \
    RESTACT_EGRESS_ALLOW=api.example.com:443 RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' || { rm -rf "$EG_DIR" "$KEEP_DIR"; exit 1; }
  A=$(meta_of demo:nc | jq -c '.capabilities | [.interfaces, .networkAccess]')
  B=$(meta_of demo:nc2 | jq -c '.capabilities | [.interfaces, .networkAccess]')
  if [ -n "$A" ] && [ "$A" = "$B" ] && printf '%s' "$A" | jq -e '(.[0] | index("rest-act:plugin/llm")) == null and .[1] == "none"' >/dev/null 2>&1; then
    ok "after a restart with the connector, the bridge-redeployed verb and the untouched control agree (no llm, none)"
  else
    bad "redeployed vs control diverge after the connector returns: $A vs $B"
  fi
  stop_host
  rm -rf "$EG_DIR" "$KEEP_DIR"
  section_done run_noconnector_round
}

run_withhold_round() {
  say "ADR-0108 task 8b — a withhold carries across an options redeploy; a function turned action gains llm only"
  # restactd#932: a script verb lists llm only when granted AND the host has a connector, so this
  # round runs with mediated egress configured (ADR-0094 D8 interlock: allowlist + secrets backend +
  # connector prefix). Nothing is ever sent: no verb calls out, the host only has to advertise
  # llm-connector. Without it "grant held" and "grant withheld" would both show no llm.
  EG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/m9-egress.XXXXXX"); chmod 700 "$EG_DIR"
  printf '{}' > "$EG_DIR/secrets.json"; chmod 600 "$EG_DIR/secrets.json"
  start_host "$HOSTENV" RESTACT_SECRETS_URL="file:$EG_DIR/secrets.json" \
    RESTACT_EGRESS_ALLOW=api.example.com:443 RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' || { rm -rf "$EG_DIR"; exit 1; }
  if curl -gs "$BASE/.well-known/restact" | jq -e '.service.features | index("llm-connector")' >/dev/null 2>&1; then
    ok "withhold round host advertises llm-connector (the cells below can tell held from withheld)"
  else
    bad "withhold round host does not advertise llm-connector; its llm cells are vacuous"
  fi
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){ return 1; }' \
    "$BASE/act/modules?verb=demo:wh&kind=action&lang=text/javascript&compose=deny&llm=deny")
  [ "$RC" = "201" ] || bad "seed of demo:wh failed (RC=$RC)"
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){ return 1; }' \
    "$BASE/act/modules?verb=demo:fn&kind=function&lang=text/javascript&compose=deny")
  [ "$RC" = "201" ] || bad "seed of demo:fn failed (RC=$RC)"
  PBEFORE=$(policy_of demo:wh)
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_VERB_ADMIN=1

  # This host keeps secrets: the bridge has no tool for one, and an input it cannot deliver is not repeated.
  mcp_req tools/list '{}'
  printf '%s' "$BODY" | jq -e '(.result.tools | length) > 0 and [.result.tools[].name | select(test("secret|seal"))] == []' >/dev/null 2>&1 \
    && ok "tools/list has no tool for a secret" || bad "a secret tool is listed: $BODY"
  mcp_req tools/call '{"name":"call_action","arguments":{"route":"ws/1/gh:seal","input":{"value":"m9-canary-value-never-sent"}}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true or .error != null' >/dev/null 2>&1 \
     && ! printf '%s' "$BODY" | grep -q 'm9-canary'; then
    ok "call_action on a route nobody deployed is refused without repeating the input"
  else
    bad "call_action on an absent route: $BODY"
  fi

  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"wh","kind":"action","source":"function invoke(i){ return 2; }","wall_ms":1500}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && meta_of demo:wh | jq -e '[.capabilities.interfaces[]] as $i
         | ($i | index("rest-act:plugin/compose")) == null and ($i | index("rest-act:plugin/llm")) == null
           and .capabilities.maxDurationSeconds == 1.5' >/dev/null 2>&1 \
     && [ "$(policy_of demo:wh)" = "$PBEFORE" ]; then
    ok "withholds (compose, llm) survive an options redeploy that names only wall_ms; the policy is untouched"
  else
    bad "withholds should carry: $BODY / $(meta_of demo:wh | jq -c '.capabilities.interfaces')"
  fi

  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"fn","kind":"action","source":"function invoke(i){ return 2; }","description":"now an action"}}'
  if printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
     && meta_of demo:fn | jq -e '[.capabilities.interfaces[]] as $i
         | ($i | index("rest-act:plugin/compose")) == null and ($i | index("rest-act:plugin/llm")) == null' >/dev/null 2>&1; then
    ok "a function turned action keeps its compose withhold and holds no llm, since none was ever allowed"
  else
    bad "function->action should carry compose=deny and no llm: $BODY / $(meta_of demo:fn | jq -c '.capabilities.interfaces')"
  fi
  # D12: the criterion is structural (runs as owner AND granted llm), not a source scan, so an owner action
  # deployed llm=allow warns even though its source never names llm.
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"spender2","kind":"action","source":"function invoke(i){ return 1; }","runs_as":"owner","llm":"allow","event":"deny"}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and (.result.structuredContent.warnings | length) == 1
      and (.result.structuredContent.warnings[0] | test("spend"; "i") and test("llm"; "i") and test("connector"; "i"))
    ' >/dev/null 2>&1 \
     && meta_of demo:spender2 | jq -e '[.capabilities.interfaces[]] | index("rest-act:plugin/llm") != null' >/dev/null 2>&1; then
    ok "D12: runs_as=owner with llm=allow deploys WITH a spend-policy warning, and the verb holds llm"
  else
    bad "D12 warning missing for runs_as=owner + llm=allow: $BODY"
  fi
  mcp_stop
  stop_host
  rm -rf "$EG_DIR"
  section_done run_withhold_round
}

run_etag_round() {
  say "ADR-0108 B1 — get_verb returns etags; if_match with them succeeds once and a stale one is a 412 (policy, props, rollback)"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary 'function invoke(i){return {v:1}}' \
    "$BASE/act/modules?verb=demo:et&kind=function&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:et failed (RC=$RC)"
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: text/javascript' --data-binary 'function invoke(i){return {v:2}}' "$BASE/act/demo:et/code")
  [ "$RC" = "204" ] || bad "redeploy of demo:et failed (RC=$RC)"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_VERB_ADMIN=1

  call get_verb '{"object":"demo","verb":"et"}'
  local EP EPR EC
  EP=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.etags.policy // empty')
  EPR=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.etags.props // empty')
  EC=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.etags.code // empty')
  if [ -n "$EP" ] && [ -n "$EPR" ] && [ -n "$EC" ]; then
    ok "get_verb returns etags for code, policy and props"
  else
    bad "get_verb should return all three etags: $BODY"
  fi
  [ "$EP" = "$(curl -gsI "$BASE/act/demo:et/policy" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')" ] \
    && [ "$EC" = "$(curl -gsI "$BASE/act/demo:et/code" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')" ] \
    && ok "the returned etags are the host's own headers" || bad "etags differ from the host's headers: $EP / $EC"

  call set_verb_policy "$(jq -nc --arg e "$EP" '{object:"demo",verb:"et",policy:{execute:["public"]},if_match:$e}')"
  tool_ok && ok "set_verb_policy with etags.policy succeeds" || bad "set_verb_policy with the current etag should succeed: $BODY"
  call set_verb_policy "$(jq -nc --arg e "$EP" '{object:"demo",verb:"et",policy:{execute:["owner"]},if_match:$e}')"
  if printf '%s' "$BODY" | jq -e '.result.isError == true and (.result.structuredContent.status == 412)' >/dev/null 2>&1 \
     && [ "$(npolicy_of demo:et | jq -c .execute)" = '["public"]' ]; then
    ok "the now-stale policy etag is a 412 and the policy is unchanged"
  else
    bad "a stale policy etag should be a 412: $BODY"
  fi

  call set_verb_props "$(jq -nc --arg e "$EPR" '{object:"demo",verb:"et",dataProperties:[{name:"note",scope:"shared",default:"hi"}],if_match:$e}')"
  tool_ok && ok "set_verb_props with etags.props succeeds" || bad "set_verb_props with the current etag should succeed: $BODY"
  call set_verb_props "$(jq -nc --arg e "$EPR" '{object:"demo",verb:"et",dataProperties:[],if_match:$e}')"
  if printf '%s' "$BODY" | jq -e '.result.isError == true and (.result.structuredContent.status == 412)' >/dev/null 2>&1 \
     && curl -gs "$BASE/act/demo:et/props" | jq -e '[.dataProperties[].name] == ["note"]' >/dev/null 2>&1; then
    ok "the now-stale props etag is a 412 and the declarations survive"
  else
    bad "a stale props etag should be a 412: $BODY"
  fi

  local HIST SHA SSHA SMT
  HIST=$(curl -gs "$BASE/act/demo:et/history" | jq -cS '.history')
  SHA=$(printf '%s' "$HIST" | jq -r '.[0].sha256')
  SSHA=$(printf '%s' "$HIST" | jq -r '.[0].sourceSha256')
  SMT=$(printf '%s' "$HIST" | jq -r '.[0].sourceMediaType')
  RB=$(jq -nc --arg s "$SHA" --arg ss "$SSHA" --arg m "$SMT" --arg e "$EC" '{object:"demo",verb:"et",sha256:$s,sourceSha256:$ss,sourceMediaType:$m,if_match:$e}')
  call rollback_verb "$RB"
  tool_ok && [ "$(code_of demo:et)" = 'function invoke(i){return {v:1}}' ] \
    && ok "rollback_verb with etags.code succeeds and restores the prior source" || bad "rollback with the current code etag should succeed: $BODY"
  call rollback_verb "$RB"
  if printf '%s' "$BODY" | jq -e '.result.isError == true and (.result.structuredContent.status == 412)' >/dev/null 2>&1; then
    ok "the now-stale code etag is a 412 on rollback_verb (the head moved)"
  else
    bad "a stale code etag should be a 412 on rollback_verb: $BODY"
  fi
  mcp_stop
  stop_host
  section_done run_etag_round
}

run_deploy_auth_round() {
  say "M9 task 2 — a non-owner write-grantee passing exec on an existing verb is refused"
  local WIZ BOB
  WIZ=$(mint_sub wiz)
  BOB=$(mint_sub bob)
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }
  # This host signs tokens: strict object binding by default (restact#282), so wiz creates the object first.
  req PUT "$BASE/act/demo" '{"s":"anchor"}' "$WIZ"
  is_2xx || bad "create demo object as wiz ($RC): $BODY"
  deploy_js "demo:co" function "" "$WIZ" 'function invoke(i){ return {ok:true}; }'
  [ "$RC" = 201 ] || bad "seed demo:co as wiz failed ($RC): $BODY"
  req PUT "$BASE/act/demo:co/policy" '{"write":["owner","sub:bob"]}' "$WIZ"
  is_2xx || bad "grant bob write failed ($RC): $BODY"
  PBEFORE=$(curl -gs -H "authorization: Bearer $WIZ" "$BASE/act/demo:co/policy" | jq -S '.')

  CBEFORE=$(curl -gs -H "authorization: Bearer $WIZ" "$BASE/act/demo:co/code")
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB" RESTACT_MCP_ALLOW_VERB_ADMIN=1
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"co","kind":"function","source":"function invoke(i){ return {ok:2}; }","exec":"public"}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError == true and ([.result.content[].text] | join(" ") | test("needs read on the verb"))
    ' >/dev/null 2>&1; then
    ok "a write-grantee without read passing exec on an existing verb: refused at the descriptor read (bob may not read demo:co); nothing is sent"
  else
    bad "expected the descriptor-read refusal for exec on an existing verb: $BODY"
  fi
  [ "$(curl -gs -H "authorization: Bearer $WIZ" "$BASE/act/demo:co/code")" = "$CBEFORE" ] \
    && ok "the refused redeploy left demo:co's code as it was" || bad "demo:co's code was replaced"
  PAFTER=$(curl -gs -H "authorization: Bearer $WIZ" "$BASE/act/demo:co/policy" | jq -S '.')
  [ "$PBEFORE" = "$PAFTER" ] && ok "the refused redeploy left demo:co's policy as it was" || bad "policy moved: $PAFTER"
  mcp_stop
  stop_host
  section_done run_deploy_auth_round
}

# restactd#2510: a code save over an inherited verb the listing omits is a create.
run_override_round() {
  say "M9 — deploy_verb over an inherited verb that discovery leaves out"
  # The verb requires a feature the restarted host no longer advertises: unlisted, still readable.
  local store
  store=$(mktemp -d "${TMPDIR:-/tmp}/m9-override.XXXXXX")
  start_host "$HOSTENV" RESTACT_DATA_DIR="$store" || { bad "start_host failed to start"; return 0; }
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){ return 1; }' \
    "$BASE/act/modules?verb=demo:held&kind=action&lang=text/javascript&requires=schedules")
  [ "$RC" = 201 ] || bad "setup: deploy of demo:held failed (RC=$RC)"
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){ return 1; }' \
    "$BASE/act/modules?verb=demo:lent&kind=action&lang=text/javascript&requires=schedules&runs_as=owner&invoker=1&calls=demo:held")
  [ "$RC" = 201 ] || bad "setup: deploy of demo:lent failed (RC=$RC)"
  stop_host
  start_host "$HOSTENV" RESTACT_DATA_DIR="$store" RESTACT_DISABLE_SCHEDULES=1 || { bad "start_host failed to start"; return 0; }
  if curl -gs "$BASE/.well-known/restact" | jq -e '[.verbs[].route] | index("demo:held") == null' >/dev/null 2>&1 \
     && [ "$(curl -gs -o /dev/null -w '%{http_code}' "$BASE/act/demo/x:held/code")" = 200 ]; then
    mcp_start RESTACT_MCP_HOST_URL="$BASE"
    call deploy_verb '{"object":"demo/x","verb":"held","kind":"function","source":"function invoke(i){ return 2; }"}'
    if printf '%s' "$BODY" | jq -e '
        .result.isError != true and .result.structuredContent.created == true
        and ([.result.content[].text] | join(" ") | (test("call_action") and (test("call_function") | not)))
      ' >/dev/null 2>&1; then
      ok "a code save answered 201 is reported as created, advised by the inherited kind"
    else
      bad "expected created:true and call_action advice: $BODY"
    fi
    if printf '%s' "$BODY" | jq -e '
        [.result.structuredContent.warnings[]? | select(startswith("event is withheld"))] | length == 1
      ' >/dev/null 2>&1; then
      ok "the new definition's withheld capability is warned once"
    else
      bad "expected one withheld-event warning: $BODY"
    fi
    call deploy_verb '{"object":"demo/y","verb":"held","kind":"action","source":"function invoke(i){ return 3; }","wall_ms":1500,"requires":[]}'
    if printf '%s' "$BODY" | jq -e '.result | type == "object" and .isError != true and .structuredContent.created == true' >/dev/null 2>&1 \
       && [ "$(curl -gs "$BASE/act/demo/y:held/meta" | jq -r .route)" = "demo/y:held" ]; then
      ok "a deploy with options over an inherited verb creates the definition"
    else
      bad "expected demo/y:held to be created, with created:true: $BODY"
    fi
    call deploy_verb '{"object":"demo/y","verb":"lent","kind":"action","source":"function invoke(i){ return 3; }","wall_ms":1500,"requires":[]}'
    if printf '%s' "$BODY" | jq -e '
        .result.isError != true and .result.structuredContent.created == true
        and ([.result.structuredContent.warnings[]? | select(contains("inherited verb: runs_as=owner, invoker, calls."))] | length == 1)
      ' >/dev/null 2>&1 \
       && [ "$(curl -gs "$BASE/act/demo:lent/meta" | jq -c '[.verb.runsAs, .verb.invoker, (.verb.callGraph | length)]')" = '["owner",true,1]' ] \
       && curl -gs "$BASE/act/demo/y:lent/meta" \
         | jq -e '.route == "demo/y:lent" and .verb.runsAs != "owner" and .verb.invoker != true and (.verb.callGraph // [] | length) == 0' >/dev/null 2>&1; then
      ok "it takes over neither runs_as=owner, invoker nor calls, and says so"
    else
      bad "expected demo/y:lent to run as its caller, without invoker or calls, and the result to say so: $BODY"
    fi
    mcp_stop
  else
    bad "setup: demo:held should be unlisted and demo/x:held/code readable"
    bad "setup failed: withheld warning not checked"
    bad "setup failed: options deploy not checked"
    bad "setup failed: authority of the options deploy not checked"
  fi
  stop_host
  rm -rf "$store"
  section_done run_override_round
}

# call <tool> <arguments-json>: a tools/call whose arguments are built by jq (no quoting accidents).
call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
# .result is a real object (a JSON-RPC error has none) and is not a tool error.
tool_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }
# a tool error OR a JSON-RPC error: the call did not succeed.
# the policy of a route as sorted JSON with every matcher list normalised to an array.
npolicy_of() { curl -gs "$BASE/act/$1/policy" | jq -S '{owner, read: ([.read]|flatten), execute: ([.execute]|flatten), write: ([.write]|flatten)}'; }
code_of() { curl -gs "$BASE/act/$1/code"; }

run_verb_admin_round() {
  say "M9 task 3 — verb admin tools: get_verb, verb_history, rollback_verb, set_verb_policy, set_verb_props, get_policy"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  local V1='function invoke(i){return {v:1}}' V2='function invoke(i){return {v:2}}'
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "$V1" \
    "$BASE/act/modules?verb=demo:adm&kind=function&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:adm failed (RC=$RC)"
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: text/javascript' --data-binary "$V2" "$BASE/act/demo:adm/code")
  [ "$RC" = "204" ] || bad "redeploy of demo:adm failed (RC=$RC)"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_VERB_ADMIN=1

  # --- schema: the props tool takes an array (the host's body), rollback takes the hash triple ---
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[] | select(.name=="set_verb_props") | .inputSchema.properties.dataProperties.type] == ["array"])
      and ([.result.tools[] | select(.name=="set_verb_props") | .inputSchema.properties.dataProperties.items
            | (.additionalProperties == false) and (.properties | keys == ["acl","default","final","inherit","maxBytes","name","scope","type"])
              and (.properties.default | has("type") | not) and (.properties.acl.additionalProperties == false)] == [true])
      and ([.result.tools[] | select(.name=="rollback_verb") | .inputSchema.properties | has("sourceSha256") and has("sourceMediaType")] == [true])
      and ([.result.tools[] | select(.name=="set_verb_policy" or .name=="set_verb_props" or .name=="rollback_verb") | .inputSchema.properties | has("if_match")] | all)
    ' >/dev/null 2>&1; then
    ok "schemas: set_verb_props.dataProperties is an array; rollback_verb has the triple; all three offer if_match (verb-conditional-requests)"
  else
    bad "admin tool schemas are wrong: $(printf '%s' "$BODY" | jq -c '[.result.tools[] | select(.name|test("verb_(props|policy)|rollback")) | {name, p: .inputSchema.properties}]')"
  fi

  # --- get_verb ---
  call get_verb '{"object":"demo","verb":"adm"}'
  if tool_ok && printf '%s' "$BODY" | jq -e '.result.structuredContent.verb.name == "adm" and .result.structuredContent.verb.kind == "function" and (.result.structuredContent | has("source") | not)' >/dev/null 2>&1; then
    ok "get_verb returns the descriptor and no source by default"
  else
    bad "get_verb should return the descriptor only: $BODY"
  fi
  if [ "$(printf '%s' "$BODY" | jq -cS '.result.structuredContent.policy')" = "$(curl -gs "$BASE/act/demo:adm/policy" | jq -cS '.')" ]; then
    ok "get_verb includes the verb's policy (owner, read, execute, write), as the host reports it"
  else
    bad "get_verb should return the policy: $BODY"
  fi
  call get_verb '{"object":"demo","verb":"adm","source":true}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -r '.result.structuredContent.source')" = "$V2" ]; then
    ok "get_verb source:true returns the current source text verbatim"
  else
    bad "get_verb source:true should return $V2: $BODY"
  fi

  # --- verb_history is the host's own, newest first ---
  local HOSTHIST
  HOSTHIST=$(curl -gs "$BASE/act/demo:adm/history" | jq -cS '.history')
  call verb_history '{"object":"demo","verb":"adm"}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -cS '.result.structuredContent.history')" = "$HOSTHIST" ] \
     && [ "$(printf '%s' "$HOSTHIST" | jq 'length')" = "1" ]; then
    ok "verb_history returns the host's history unchanged (one superseded entry)"
  else
    bad "verb_history differs from the host's history ($HOSTHIST): $BODY"
  fi

  # --- rollback restores the prior hash: stale echo refused first, then the real triple ---
  # (A source verb's `sha256` is the shared runner's hash: the versions differ by sourceSha256.)
  local SHA SSHA SMT CURSRC
  SHA=$(printf '%s' "$HOSTHIST" | jq -r '.[0].sha256')
  SSHA=$(printf '%s' "$HOSTHIST" | jq -r '.[0].sourceSha256')
  SMT=$(printf '%s' "$HOSTHIST" | jq -r '.[0].sourceMediaType')
  CURSRC=$(curl -gs "$BASE/act/demo:adm/history" | jq -r '.sourceSha256')
  [ "$SSHA" != "$CURSRC" ] || bad "precondition: the history entry should differ from the current source"
  call rollback_verb '{"object":"demo","verb":"adm","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}'
  if refused_as tool 'rollback target does not match any entry currently in the deployment history' && [ "$(code_of demo:adm)" = "$V2" ]; then
    ok "rollback_verb to an unknown hash is a tool error and the code is unchanged"
  else
    bad "an unknown rollback target should fail with nothing changed: $BODY"
  fi
  call rollback_verb "$(jq -nc --arg s "$SHA" --arg ss "$SSHA" --arg m "$SMT" '{object:"demo",verb:"adm",sha256:$s,sourceSha256:$ss,sourceMediaType:$m}')"
  if tool_ok && [ "$(code_of demo:adm)" = "$V1" ] && [ "$(curl -gs "$BASE/act/demo:adm/history" | jq -r '.sourceSha256')" = "$SSHA" ]; then
    ok "rollback_verb restores the prior version: the host serves the first source again"
  else
    bad "rollback_verb should restore source $SSHA (current was $CURSRC): $BODY / now $(code_of demo:adm)"
  fi
  call get_verb '{"object":"demo","verb":"adm","source":true}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -r '.result.structuredContent.source')" = "$V1" ]; then
    ok "get_verb after the rollback reads the restored source"
  else
    bad "get_verb should show the restored source: $BODY"
  fi

  # --- set_verb_policy merges per action: execute only, read and write untouched ---
  # A verb is born owner-only (ADR-0108), so the seed names execute: public itself — the
  # precondition below then proves the seed took, and the merge test starts from a known state.
  req PUT "$BASE/act/demo:adm/policy" '{"read":"owner","execute":"public","write":["owner","sub:bob"]}'
  is_2xx || bad "seed policy PUT failed ($RC): $BODY"
  local PBEFORE PAFTER
  PBEFORE=$(npolicy_of demo:adm)
  if [ "$(printf '%s' "$PBEFORE" | jq -c '.execute')" != '["public"]' ]; then bad "precondition: execute should start public: $PBEFORE"; fi
  call set_verb_policy '{"object":"demo","verb":"adm","policy":{"execute":["owner"]}}'
  PAFTER=$(npolicy_of demo:adm)
  if tool_ok \
     && [ "$(printf '%s' "$PAFTER" | jq -c '.execute')" = '["owner"]' ] \
     && [ "$(printf '%s' "$PAFTER" | jq -c '.read')" = "$(printf '%s' "$PBEFORE" | jq -c '.read')" ] \
     && [ "$(printf '%s' "$PAFTER" | jq -c '.write')" = "$(printf '%s' "$PBEFORE" | jq -c '.write')" ]; then
    ok "set_verb_policy {execute} changes execute only: read and write (with sub:bob) are unchanged"
  else
    bad "set_verb_policy must merge per action. before=$PBEFORE after=$PAFTER: $BODY"
  fi
  PBEFORE=$PAFTER
  call set_verb_policy '{"object":"demo","verb":"adm","policy":{"read":["public"]}}'
  PAFTER=$(npolicy_of demo:adm)
  if tool_ok && [ "$(printf '%s' "$PAFTER" | jq -c '.read')" = '["public"]' ] \
     && [ "$(printf '%s' "$PAFTER" | jq -c '.execute')" = "$(printf '%s' "$PBEFORE" | jq -c '.execute')" ]; then
    ok "set_verb_policy {read} leaves the execute set earlier alone"
  else
    bad "a second partial policy write clobbered another action. before=$PBEFORE after=$PAFTER: $BODY"
  fi

  # --- invokerVia: set, shown by get_verb, and no other key moves ---
  PBEFORE=$PAFTER
  call set_verb_policy '{"object":"demo","verb":"adm","policy":{"invokerVia":["sub:site"]}}'
  if tool_ok; then call get_verb '{"object":"demo","verb":"adm"}'; fi
  if printf '%s' "$BODY" | jq -e --argjson p "$PBEFORE" '
      .result.isError != true and (.result.structuredContent.policy
        | ([.invokerVia]|flatten) == ["sub:site"] and ([.read]|flatten) == $p.read
          and ([.execute]|flatten) == $p.execute and ([.write]|flatten) == $p.write)
    ' >/dev/null 2>&1; then
    ok "set_verb_policy {invokerVia} is stored, get_verb shows it, and the actions are unchanged"
  else
    bad "invokerVia should round-trip through set_verb_policy and get_verb: $BODY"
  fi

  # --- a key outside the closed set is refused, never reported as success ---
  PBEFORE=$(npolicy_of demo:adm)
  local BADKEY
  for BADKEY in exec executes Execute 'execute '; do
    call set_verb_policy "$(jq -nc --arg k "$BADKEY" '{object:"demo",verb:"adm",policy:{($k):["owner"]}}')"
    PAFTER=$(npolicy_of demo:adm)
    if ! tool_ok && [ "$PAFTER" = "$PBEFORE" ]; then
      ok "set_verb_policy with the key '$BADKEY' is refused and the policy is unchanged"
    else
      bad "set_verb_policy '$BADKEY' must be refused, not a false success: $BODY"
    fi
  done
  call set_verb_policy '{"object":"demo","verb":"adm","policy":"owner"}'
  if refused_as params "'policy' must be an object" && printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1; then
    ok "set_verb_policy with a non-object policy is invalid_params"
  else
    bad "a string policy should be invalid_params: $BODY"
  fi

  # --- set_verb_props takes the declarations array ---
  call set_verb_props '{"object":"demo","verb":"adm","dataProperties":[{"name":"note","scope":"shared","default":"hi"}]}'
  if tool_ok && curl -gs "$BASE/act/demo:adm/props" | jq -e '[.dataProperties[].name] == ["note"]' >/dev/null 2>&1; then
    ok "set_verb_props declares the property on the host"
  else
    bad "set_verb_props should declare 'note': $BODY / $(curl -gs "$BASE/act/demo:adm/props")"
  fi
  call set_verb_props '{"object":"demo","verb":"adm","dataProperties":{"note":"x"}}'
  if refused_as params "'dataProperties' must be an array" && curl -gs "$BASE/act/demo:adm/props" | jq -e '[.dataProperties[].name] == ["note"]' >/dev/null 2>&1; then
    ok "set_verb_props with an object (not an array) is refused and the declarations survive"
  else
    bad "an object dataProperties should be refused: $BODY"
  fi
  # #1220: the schema's acl and non-string default reach the host as declared
  call set_verb_props '{"object":"demo","verb":"adm","dataProperties":[{"name":"note","scope":"shared","default":"hi"},{"name":"hp","default":{"max":10},"acl":{"read":["role:editor"],"write":["owner"]}}]}'
  if tool_ok && curl -gs "$BASE/act/demo:adm/props" | jq -e '.dataProperties[] | select(.name=="hp") | .default == {"max":10} and .acl.read == ["role:editor"] and .acl.write == ["owner"]' >/dev/null 2>&1; then
    ok "set_verb_props sets a declaration with an acl and an object default"
  else
    bad "set_verb_props should store hp's acl and object default: $BODY / $(curl -gs "$BASE/act/demo:adm/props")"
  fi
  # the host's overlap warning reaches the model, and only where two verbs' declarations overlap
  call deploy_verb '{"object":"ovl/{id}","verb":"one","kind":"action","source":"function invoke(i){ return 1; }"}'
  tool_ok || bad "precondition: ovl/{id}:one did not deploy: $BODY"
  call deploy_verb '{"object":"ovl/7","verb":"two","kind":"action","source":"function invoke(i){ return 2; }"}'
  tool_ok || bad "precondition: ovl/7:two did not deploy: $BODY"
  call set_verb_props '{"object":"ovl/{id}","verb":"one","dataProperties":[{"name":"note"}]}'
  local ALONE=$BODY
  call set_verb_props '{"object":"ovl/7","verb":"two","dataProperties":[{"name":"note"}]}'
  if tool_ok && printf '%s' "$ALONE" | jq -e '.result | (.isError != true) and (.structuredContent | has("warnings") | not)' >/dev/null 2>&1 \
     && printf '%s' "$BODY" | jq -e '.result | .structuredContent.warnings == ["property-overlap"] and ([.content[].text] | any(startswith("Warning: ")))' >/dev/null 2>&1; then
    ok "set_verb_props shows the host's property-overlap warning, and none for a name declared once"
  else
    bad "set_verb_props should pass on property-overlap for the second declaration only: $ALONE / $BODY"
  fi

  # --- get_policy reads ?meta=policy, raw adds raw=1 ---
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/json' -d '{"title":"Dune"}' "$BASE/act/library/book/1")
  [ "$RC" = "201" ] || bad "seed object library/book/1 failed (RC=$RC)"
  call get_policy '{"path":"library/book/1"}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -cS '.result.structuredContent')" = "$(curl -gs "$BASE/act/library/book/1?meta=policy" | jq -cS '.')" ]; then
    ok "get_policy returns the host's ?meta=policy body"
  else
    bad "get_policy should return the object's policy: $BODY"
  fi
  call get_policy '{"path":"library/book/1","raw":true}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -cS '.result.structuredContent')" = "$(curl -gs "$BASE/act/library/book/1?meta=policy&raw=1" | jq -cS '.')" ]; then
    ok "get_policy raw:true returns the stored (raw=1) policy"
  else
    bad "get_policy raw:true should send raw=1: $BODY"
  fi

  # --- F2.6 facet refusal: the data tools cannot reach a verb facet or a metadata channel ---
  PBEFORE=$(npolicy_of demo:adm)
  call put_object '{"path":"demo:adm/policy","value":{"execute":"public"}}'
  if printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 && [ "$(npolicy_of demo:adm)" = "$PBEFORE" ]; then
    ok "put_object on a verb facet path is invalid_params and the policy is untouched"
  else
    bad "put_object demo:adm/policy must be refused: $BODY"
  fi
  for P in 'library/book/1?meta=policy' 'library/book/1#x' 'library/book/1%3Fmeta=policy' 'library/book/1%3Av' 'library/book/1:v'; do
    call get_object "$(jq -nc --arg p "$P" '{path:$p}')"
    if printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1; then
      ok "get_object path '$P' is invalid_params"
    else
      bad "get_object path '$P' must be refused: $BODY"
    fi
  done
  call get_object '{"path":"library/book/1?meta=policy"}'
  printf '%s' "$BODY" | jq -e '.error.message | test("get_policy")' >/dev/null 2>&1 \
    && ok "the ?meta=policy refusal names get_policy" || bad "the refusal should name get_policy: $BODY"
  local tool
  for tool in call_function call_action; do
    call "$tool" '{"route":"demo:adm/policy"}'
    if printf '%s' "$BODY" | jq -e '.error.code == -32602 and (.error.message | test("set_verb_policy|get_verb|verb_history|rollback_verb|set_verb_props|deploy_verb"))' >/dev/null 2>&1; then
      ok "$tool on a facet-suffixed route is invalid_params and names the dedicated tool"
    else
      bad "$tool demo:adm/policy must be refused naming a tool: $BODY"
    fi
  done
  call put_object '{"path":"library/book/2","value":{"title":"Emma"}}'
  tool_ok && ok "a plain object path is still accepted by put_object" || bad "plain put_object refused: $BODY"

  # --- an alias spelling of the route is that route ---
  call set_verb_policy '{"object":"demo/","verb":"adm","policy":{"execute":["public"]}}'
  if tool_ok && [ "$(npolicy_of demo:adm | jq -c '.execute')" = '["public"]' ]; then
    ok "set_verb_policy through the alias 'demo/' lands on demo:adm"
  else
    bad "alias spelling should reach demo:adm: $BODY / $(npolicy_of demo:adm)"
  fi
  local H0
  H0=$(curl -gs "$BASE/act/demo:adm/history" | jq -c '.history[0]')
  PBEFORE=$(npolicy_of demo:adm)
  call rollback_verb "$(printf '%s' "$H0" | jq -c '{object:"demo/",verb:"adm",sha256:.sha256,sourceSha256:.sourceSha256,sourceMediaType:.sourceMediaType}')"
  if tool_ok && [ "$(code_of demo:adm)" = "$V2" ] && [ "$(npolicy_of demo:adm)" = "$PBEFORE" ]; then
    ok "rollback_verb through the alias 'demo/' lands on demo:adm and leaves its policy as it was"
  else
    bad "the alias rollback should restore V2 on demo:adm with the policy untouched: $BODY / $(code_of demo:adm)"
  fi

  # --- a route no discovery lists is an error, nothing is created ---
  call set_verb_policy '{"object":"demo","verb":"ghost","policy":{"execute":["owner"]}}'
  if refused_as params "unknown route 'demo:ghost'"; then ok "set_verb_policy on an unknown verb fails"; else bad "unknown verb should fail: $BODY"; fi

  # --- a folder's `create` and the `creator` matcher pass through both tools (ADR-0232) ---
  mcp_stop
  stop_host
  start_host "$HOSTENV" RESTACT_POLICY_INHERITANCE=1 || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  local RULES='{"inherit":true,"read":["public"],"create":["public"],"write":["owner","creator"]}'
  call put_object "$(jq -nc --argjson r "$RULES" '{path:"board",value:{"$policy":$r}}')"
  local PUT_BODY="$BODY"
  call get_policy '{"path":"board"}'
  if tool_ok && printf '%s' "$BODY" | jq -e '[.result.structuredContent | .. | objects | select(has("create"))]
       | length > 0 and (.[0] | ([.create] | flatten) == ["public"] and ([.write] | flatten | index("creator")) != null)' >/dev/null 2>&1; then
    ok "a \$policy with create and creator goes through put_object and comes back from get_policy"
  else
    bad "get_policy should return create and creator: $PUT_BODY / $BODY"
  fi

  mcp_stop
  stop_host
  section_done run_verb_admin_round
}

run_literal_route_round() {
  say "M9 task 3 — a literal route (%2F, dot segments, facet-bearing verb) never reaches a DIFFERENT verb"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  # `a%252Fb` in the query decodes to the literal route `a%2Fb:pol`; `a/b:pol` is the verb a raw
  # interpolation of it would hit, `demo:pol` the one `demo/../demo` would collapse to. The host
  # itself refuses a `demo/../demo` deploy, so only the verb it would collapse to is seeded.
  local R1='function invoke(i){return {real:1}}' R2='function invoke(i){return {real:2}}'
  for spec in "a%252Fb:pol|function invoke(i){return {lit:1}}" "a/b:pol|$R1" "demo:pol|$R2"; do
    RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "${spec#*|}" \
      "$BASE/act/modules?verb=${spec%%|*}&kind=function&lang=text/javascript")
    [ "$RC" = "201" ] || bad "seed of ${spec%%|*} failed (RC=$RC)"
  done
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){return {lit:2}}' "$BASE/act/modules?verb=demo/../demo:pol&kind=function&lang=text/javascript")
  [ "$RC" = "400" ] && ok "the host refuses a deploy at 'demo/../demo:pol' (400)" || bad "a dot-segment deploy must be 400, got $RC"
  req GET "$BASE/.well-known/restact"
  printf '%s' "$BODY" | jq -e '[.verbs[].route] | (index("a%2Fb:pol") != null) and (index("a/b:pol") != null)' >/dev/null 2>&1 \
    || bad "precondition: both the literal and the real route should be listed: $(printf '%s' "$BODY" | jq -c '[.verbs[].route]')"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_VERB_ADMIN=1
  local PA PB
  PA=$(npolicy_of a/b:pol)
  PB=$(npolicy_of demo:pol)

  call set_verb_policy '{"object":"a%2Fb","verb":"pol","policy":{"execute":["owner"]}}'
  [ "$(npolicy_of a/b:pol)" = "$PA" ] && ok "set_verb_policy on 'a%2Fb' left the REAL a/b:pol policy alone" || bad "a%2Fb reached a/b:pol: $BODY"
  call set_verb_policy '{"object":"demo/../demo","verb":"pol","policy":{"execute":["owner"]}}'
  if [ "$(npolicy_of demo:pol)" = "$PB" ] && refused_as params 'not addressable safely'; then
    ok "set_verb_policy on 'demo/../demo' is refused and demo:pol is untouched"
  else
    bad "demo/../demo must be refused: $BODY"
  fi
  local tool
  for tool in call_function call_action; do
    call "$tool" '{"route":"a%2Fb:pol"}'
    if printf '%s' "$BODY" | jq -e '(.result.structuredContent.real? // null) == null and (.result != null or .error != null)' >/dev/null 2>&1 \
        && ! printf '%s' "$BODY" | grep -q 'unknown tool'; then
      ok "$tool 'a%2Fb:pol' did not run the REAL a/b:pol"
    else
      bad "$tool a%2Fb:pol ran a/b:pol, or the tool is missing: $BODY"
    fi
  done
  call get_verb '{"object":"a%2Fb","verb":"pol","source":true}'
  if ! printf '%s' "$BODY" | jq -e '(.result.structuredContent.source? // "") | test("real")' >/dev/null 2>&1; then
    ok "get_verb 'a%2Fb' did not read the REAL a/b:pol's source"
  else
    bad "get_verb a%2Fb returned a/b:pol's source: $BODY"
  fi
  call deploy_verb '{"object":"a%2Fb","verb":"pol","kind":"function","source":"function invoke(i){return {hijacked:true}}"}'
  [ "$(code_of a/b:pol)" = "$R1" ] && ok "deploy_verb on 'a%2Fb' did not overwrite the REAL a/b:pol" || bad "a%2Fb deploy overwrote a/b:pol: $(code_of a/b:pol)"
  call deploy_verb '{"object":"demo/../demo","verb":"pol","kind":"function","source":"function invoke(i){return {hijacked:true}}"}'
  [ "$(code_of demo:pol)" = "$R2" ] && ok "deploy_verb on 'demo/../demo' did not overwrite demo:pol" || bad "dot-segment deploy overwrote demo:pol: $(code_of demo:pol)"
  call delete_verb '{"object":"a%2Fb","verb":"pol"}'
  req GET "$BASE/.well-known/restact"
  printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("a/b:pol") != null' >/dev/null 2>&1 \
    && ok "delete_verb on 'a%2Fb' did not delete the REAL a/b:pol" || bad "a%2Fb delete removed a/b:pol"
  call delete_verb '{"object":"demo/../demo","verb":"pol"}'
  req GET "$BASE/.well-known/restact"
  printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("demo:pol") != null' >/dev/null 2>&1 \
    && ok "delete_verb on 'demo/../demo' did not delete demo:pol" || bad "dot-segment delete removed demo:pol"
  call set_verb_policy '{"object":"demo","verb":"pol/policy","policy":{"execute":["owner"]}}'
  refused_as params 'not addressable safely' && ok "a verb name carrying a facet ('pol/policy') is refused" || bad "facet-bearing verb name accepted: $BODY"

  mcp_stop
  stop_host
  section_done run_literal_route_round
}

run_verb_admin_gates_round() {
  say "M9 task 3 — gates: rollback_verb follows ALLOW_DEPLOY, set_verb_policy/props follow ALLOW_VERB_ADMIN"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary 'function invoke(i){return {v:1}}' \
    "$BASE/act/modules?verb=demo:gate&kind=function&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:gate failed (RC=$RC)"
  local PBEFORE
  PBEFORE=$(npolicy_of demo:gate)

  # deploy off, verb-admin on
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY=false RESTACT_MCP_ALLOW_VERB_ADMIN=1
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] as $n | ($n | index("rollback_verb")) == null and ($n | index("set_verb_policy")) != null and ($n | index("set_verb_props")) != null and ($n | index("get_verb")) != null)
    ' >/dev/null 2>&1; then
    ok "ALLOW_DEPLOY=false hides rollback_verb only; the verb-admin tools and reads stay"
  else
    bad "wrong listing with ALLOW_DEPLOY=false: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi
  call rollback_verb '{"object":"demo","verb":"gate","sha256":"abc"}'
  if printf '%s' "$BODY" | jq -e '.error.code == -32602 and (.error.message | test("RESTACT_MCP_ALLOW_DEPLOY"))' >/dev/null 2>&1; then
    ok "calling rollback_verb anyway is invalid_params naming RESTACT_MCP_ALLOW_DEPLOY"
  else
    bad "rollback_verb with deploy off should be refused naming the flag: $BODY"
  fi
  call get_verb '{"object":"demo","verb":"gate"}'
  tool_ok && ok "get_verb works with ALLOW_DEPLOY=false" || bad "reads must not need a gate: $BODY"
  mcp_stop

  # deploy on, verb-admin off
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '([.result.tools[].name] as $n | ($n | index("rollback_verb")) != null and ($n | index("set_verb_policy")) == null and ($n | index("set_verb_props")) == null)' >/dev/null 2>&1; then
    ok "default flags: rollback_verb listed, set_verb_policy/props absent"
  else
    bad "wrong default listing: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi
  for T in 'set_verb_policy|{"object":"demo","verb":"gate","policy":{"execute":["owner"]}}' 'set_verb_props|{"object":"demo","verb":"gate","dataProperties":[]}'; do
    call "${T%%|*}" "${T#*|}"
    if printf '%s' "$BODY" | jq -e '.error.code == -32602 and (.error.message | test("RESTACT_MCP_ALLOW_VERB_ADMIN"))' >/dev/null 2>&1 \
       && [ "$(npolicy_of demo:gate)" = "$PBEFORE" ]; then
      ok "${T%%|*} with valid arguments and no flag: invalid_params naming RESTACT_MCP_ALLOW_VERB_ADMIN, nothing changed"
    else
      bad "${T%%|*} should be refused at call time: $BODY"
    fi
  done
  call set_verb_policy '{"object":"demo","verb":"gate","policy":{"execute":["owner"]},"if_match":"\"x\""}'
  refused_as params "set_verb_policy' is disabled.*RESTACT_MCP_ALLOW_VERB_ADMIN" && ok "an if_match on set_verb_policy is refused at call time" || bad "if_match accepted: $BODY"
  mcp_stop
  stop_host
  section_done run_verb_admin_gates_round
}

run_source_bound_round() {
  say "M9 task 3 — get_verb source is bounded by RESTACT_MCP_MAX_SOURCE_BYTES (over the bound is an error, never a truncation)"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  local PAD SRC
  PAD=$(printf 'x%.0s' $(seq 1 200))
  SRC="function invoke(i){ /* $PAD */ return {big:true}; }"
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "$SRC" \
    "$BASE/act/modules?verb=demo:big&kind=function&lang=text/javascript")
  [ "$RC" = "201" ] || bad "seed of demo:big failed (RC=$RC)"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_MAX_SOURCE_BYTES=64
  call get_verb '{"object":"demo","verb":"big","source":true}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and ([.result.content[].text] | join(" ") | test("RESTACT_MCP_MAX_SOURCE_BYTES")) and ((.result.structuredContent | has("source")) | not)' >/dev/null 2>&1; then
    ok "a 250-byte source over RESTACT_MCP_MAX_SOURCE_BYTES=64 is a tool error naming the knob, with no source in it"
  else
    bad "an over-bound source must be a tool error: $BODY"
  fi
  call get_verb '{"object":"demo","verb":"big"}'
  tool_ok && ok "the same verb without source:true is unaffected by the bound" || bad "the bound must only apply to source: $BODY"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_MAX_SOURCE_BYTES=100000
  call get_verb '{"object":"demo","verb":"big","source":true}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -r '.result.structuredContent.source')" = "$SRC" ]; then
    ok "a raised RESTACT_MCP_MAX_SOURCE_BYTES returns the whole source"
  else
    bad "with the bound raised the source should come back whole: $BODY"
  fi
  mcp_stop
  stop_host
  section_done run_source_bound_round
}

run_default_round
run_flags_round
run_ifmatch_scope_round
run_options_round
run_timeout_round
run_deploy_round
run_noconnector_round
run_withhold_round
run_etag_round
run_deploy_auth_round
run_verb_admin_round
run_literal_route_round
run_verb_admin_gates_round
run_source_bound_round
run_override_round

# === M9: Registrations ===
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
M9R_PORT="${M9R_PORT:-18194}"
BASE="http://127.0.0.1:$M9R_PORT"


# a 1-second schedule needs the host's floor lowered from its default of 10
HOSTENV="RESTACT_BIND=127.0.0.1:$M9R_PORT"
MIN1="RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1"

m9r_call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
m9r_tool_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }
tool_names() { printf '%s' "$BODY" | jq -c '[.result.tools[].name]'; }
has_tool() { printf '%s' "$BODY" | jq -e --arg t "$1" '[.result.tools[].name] | index($t) != null' >/dev/null 2>&1; }

# wait_until <secs> <cmd...>: run cmd every 0.5 s until it succeeds or the deadline passes.
wait_until() {
  local secs="$1" deadline
  shift
  deadline=$(( $(mono_s) + secs ))
  while [ "$(mono_s)" -lt "$deadline" ]; do
    "$@" && return 0
    sleep 0.5
  done
  "$@"
}

# the numeric/string property <name> of object <obj> on the host ("" when absent)
prop() { curl -gs "$BASE/act/$1" | jq -r --arg k "$2" '.[$k] // .properties[$k] // empty' 2>/dev/null; }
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
  start_host "$HOSTENV" "$MIN1" || { bad "start_host failed to start"; return 0; }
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

  m9r_call create_schedule '{"target":"demo:tick","intervalSeconds":1}'
  SCHED_ID=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.id // empty')
  if m9r_tool_ok && [ -n "$SCHED_ID" ]; then
    ok "create_schedule registers demo:tick every 1 s and returns its id ($SCHED_ID)"
  else
    bad "create_schedule failed or returned no id: $BODY"
  fi

  m9r_call list_registrations '{}'
  if m9r_tool_ok && printf '%s' "$BODY" | jq -e --arg id "$SCHED_ID" '[.result.structuredContent.schedules[]?.id] | index($id) != null' >/dev/null 2>&1; then
    ok "list_registrations shows the new schedule"
  else
    bad "list_registrations does not list $SCHED_ID: $BODY"
  fi
  # the host agrees (black-box cross-check, independent of the bridge)
  curl -gs "$BASE/act/schedules" | jq -e --arg id "$SCHED_ID" '[.schedules[].id] | index($id) != null' >/dev/null 2>&1 \
    && ok "the host's own GET /act/schedules lists it too" || bad "the host does not list $SCHED_ID"

  if wait_until 20 ticked; then
    ok "the schedule fired: demo.ticks reached $(ticks)"
  else
    bad "the schedule never fired within 20 s (demo.ticks=$(ticks))"
  fi

  m9r_call delete_registration "$(jq -nc --arg id "$SCHED_ID" '{id:$id,kind:"schedule"}')"
  m9r_tool_ok && ok "delete_registration removes the schedule" || bad "delete_registration failed: $BODY"
  m9r_call list_registrations '{}'
  if m9r_tool_ok && printf '%s' "$BODY" | jq -e --arg id "$SCHED_ID" '[.result.structuredContent.schedules[]?.id] | index($id) == null' >/dev/null 2>&1; then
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
  m9r_call delete_registration "$(jq -nc --arg id "$SCHED_ID" '{id:$id,kind:"schedule"}')"
  printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.status == 404' >/dev/null 2>&1 \
    && ok "deleting it again is the host's 404 as a tool error" || bad "second delete should be a 404 tool error: $BODY"

  # unsafe ids never reach the host
  for id in '../act/schedules' 'sch-1/../../x' 'sch-1?all=1' '' '..'; do
    m9r_call delete_registration "$(jq -nc --arg id "$id" '{id:$id,kind:"schedule"}')"
    refused_as params 'is not a plain id' && ok "delete_registration refuses id '$id'" || bad "delete_registration accepted id '$id': $BODY"
  done
  m9r_call create_schedule '{"target":"demo:tick","intervalSeconds":0}'
  refused_as params "intervalSeconds' must be a positive" && ok "create_schedule refuses intervalSeconds 0" || bad "intervalSeconds 0 accepted: $BODY"
  m9r_call create_schedule '{"target":"demo:tick/policy","intervalSeconds":5}'
  refused_as params 'verb facet' && ok "create_schedule refuses a facet target" || bad "facet target accepted: $BODY"
  [ "$(curl -gs "$BASE/act/schedules" | jq '.schedules | length')" = "0" ] \
    && ok "none of the refused calls registered anything" || bad "a refused create_schedule registered something"

  mcp_stop
  stop_host
  section_done run_schedule_round
}

run_subscription_round() {
  say "M9 task 5 — a subscription fires on a data-plane write"
  start_host "$HOSTENV" "$MIN1" || { bad "start_host failed to start"; return 0; }
  deploy_js "demo:react" action "" "" "$REACT_JS"
  is_2xx && ok "seed demo:react (action that sets demo.reacted)" || bad "seed demo:react ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_REGISTRATIONS=true

  # ADR-0110: a subscription's topic must already exist and be readable, so create it first
  m9r_call put_object '{"path":"rooms/lobby","value":{"title":"Lobby"}}'
  m9r_tool_ok && ok "put_object creates rooms/lobby before subscribing" || bad "put_object (create) failed: $BODY"
  m9r_call create_subscription '{"topic":"rooms/lobby","target":"demo:react"}'
  SUB_ID=$(printf '%s' "$BODY" | jq -r '.result.structuredContent.id // empty')
  if m9r_tool_ok && [ -n "$SUB_ID" ]; then
    ok "create_subscription binds rooms/lobby to demo:react ($SUB_ID)"
  else
    bad "create_subscription failed or returned no id: $BODY"
  fi
  m9r_call list_registrations '{}'
  if m9r_tool_ok && printf '%s' "$BODY" | jq -e --arg id "$SUB_ID" '[.result.structuredContent.subscriptions[]?.id] | index($id) != null' >/dev/null 2>&1; then
    ok "list_registrations shows the subscription"
  else
    bad "list_registrations does not list $SUB_ID: $BODY"
  fi
  reacted && bad "demo.reacted was already set before any write" || ok "control: demo.reacted is unset before the write"

  # the data-plane write, through the bridge's own tool
  m9r_call put_object '{"path":"rooms/lobby","value":{"title":"Lobby, renamed"}}'
  m9r_tool_ok && ok "put_object updates rooms/lobby" || bad "put_object failed: $BODY"
  if wait_until 20 reacted; then
    ok "the write fired the subscription: demo.reacted is set"
  else
    bad "the subscription never fired within 20 s"
  fi

  m9r_call delete_registration "$(jq -nc --arg id "$SUB_ID" '{id:$id,kind:"subscription"}')"
  m9r_tool_ok && ok "delete_registration removes the subscription (collection named by kind)" || bad "delete failed: $BODY"
  [ "$(curl -gs "$BASE/act/subscriptions" | jq '.subscriptions | length')" = "0" ] \
    && ok "the host lists no subscriptions afterwards" || bad "the subscription is still on the host"

  mcp_stop
  stop_host
  section_done run_subscription_round
}

run_operation_round() {
  say "M9 task 5 — get_operation returns the status of an async invocation"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  deploy_js "demo:slow" action "" "" "$SLOW_JS"
  is_2xx && ok "seed demo:slow" || bad "seed demo:slow ($RC): $BODY"
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  LOC=$(curl -gs -D - -o /dev/null -X POST -H 'Prefer: respond-async' --data-binary 'x' "$BASE/act/demo:slow" \
    | tr -d '\r' | sed -n 's/^[Ll]ocation: *//p')
  OP_ID="${LOC##*/}"
  if [ -n "$OP_ID" ]; then
    ok "Prefer: respond-async answered 202 with an operation ($LOC)"
  else
    bad "no operation Location from the async invoke"
  fi

  opdone() { m9r_call get_operation "$(jq -nc --arg id "$OP_ID" '{name:("operations/" + $id)}')"; printf '%s' "$BODY" | jq -e '.result.structuredContent.done == true' >/dev/null 2>&1; }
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

  m9r_call get_operation '{"name":"operations/op-0-doesnotexist"}'
  printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.status == 404' >/dev/null 2>&1 \
    && ok "an unknown operation is the host's 404 as a tool error" || bad "unknown op should be a 404 tool error: $BODY"
  local name
  for name in 'operations/../act/schedules' 'operations/a/b' 'operations/op-1?x=1' '' 'operations/..' '/operations/op-0' 'op-1'; do
    m9r_call get_operation "$(jq -nc --arg name "$name" '{name:$name}')"
    refused_as params 'operations/' && ok "get_operation refuses name '$name'" || bad "get_operation accepted name '$name': $BODY"
  done
  m9r_call get_operation '{"id":"op-1"}'
  refused_as params "unexpected argument 'id'" && ok "get_operation refuses the old id member" || bad "get_operation accepted id: $BODY"
  mcp_stop
  stop_host
  section_done run_operation_round
}

m9r_run_gating_round() {
  say "M9 task 5 — gating: the flag, and the host's own features"
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if ! has_tool create_schedule && ! has_tool create_subscription && ! has_tool delete_registration \
     && has_tool list_registrations && has_tool get_operation; then
    ok "without RESTACT_MCP_ALLOW_REGISTRATIONS the three writes are absent and the two reads are listed"
  else
    bad "flag-off listing wrong: $(tool_names)"
  fi
  for t in create_schedule create_subscription delete_registration; do
    m9r_call "$t" '{"id":"sch-1-x","target":"demo:tick","intervalSeconds":5,"topic":"a/b"}'
    printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 \
      && ok "calling $t anyway is invalid_params" || bad "$t without the flag should be -32602: $BODY"
  done
  mcp_stop
  stop_host

  # a host without `schedules`: no create_schedule, the rest still served
  start_host "$HOSTENV" RESTACT_DISABLE_SCHEDULES=1 || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_REGISTRATIONS=true
  mcp_req tools/list '{}'
  if ! has_tool create_schedule && has_tool create_subscription && has_tool list_registrations && has_tool delete_registration; then
    ok "on a host without \`schedules\`, create_schedule is absent (subscriptions tools remain)"
  else
    bad "listing against a schedules-less host is wrong: $(tool_names)"
  fi
  m9r_call create_schedule '{"target":"demo:tick","intervalSeconds":5}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602 or .result.isError == true' >/dev/null 2>&1 \
    && ok "calling create_schedule anyway is refused" || bad "create_schedule on a schedules-less host was accepted: $BODY"
  m9r_call list_registrations '{}'
  m9r_tool_ok && printf '%s' "$BODY" | jq -e '.result.structuredContent | has("schedules") | not' >/dev/null 2>&1 \
    && ok "list_registrations on that host asks only for subscriptions" || bad "list_registrations should omit schedules there: $BODY"
  mcp_stop
  stop_host

  # a host without event delivery: no verb-subscriptions token, so no create_subscription
  start_host "$HOSTENV" RESTACT_DISABLE_EVENTS=1 || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_REGISTRATIONS=true
  mcp_req tools/list '{}'
  if ! has_tool create_subscription && has_tool create_schedule; then
    ok "on a host without \`verb-subscriptions\`, create_subscription is absent (create_schedule remains)"
  else
    bad "listing against an events-less host is wrong: $(tool_names)"
  fi
  mcp_stop
  stop_host
  section_done m9r_run_gating_round
}

run_elevated_delete_round() {
  say "A refused delete_object lists the verbs to remove first; delete_verb then delete_object succeed (ADR-0217)"
  start_host "$HOSTENV" RESTACT_OBJECT_BINDING=strict || { bad "start_host failed to start"; return 0; }
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/json' -d '{"k":"v"}' "$BASE/act/elev")
  [ "$RC" = "201" ] || bad "seed of elev failed (RC=$RC)"
  local spec
  for spec in 'elev:purge&runs_as=owner' 'elev:who&invoker=1'; do
    RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
      --data-binary 'function invoke(i){return 1}' "$BASE/act/modules?kind=action&lang=text/javascript&verb=$spec")
    [ "$RC" = "201" ] || bad "seed of $spec failed (RC=$RC)"
  done
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  call delete_object '{"path":"elev"}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true
      and .result.structuredContent.restact_blocking_verbs == ["elev:purge","elev:who"]' >/dev/null 2>&1; then
    ok "delete_object's refusal carries restact_blocking_verbs in the structured result"
  else
    bad "delete_object should be refused with the two verbs listed: $BODY"
  fi
  req GET "$BASE/act/elev"
  [ "$RC" = "200" ] && ok "the object survives the refusal" || bad "elev is gone or unreadable (RC=$RC)"
  local v
  for v in purge who; do
    call delete_verb '{"object":"elev","verb":"'"$v"'"}'
    tool_ok && ok "delete_verb removes the listed elev:$v" || bad "delete_verb elev:$v failed: $BODY"
  done
  call delete_object '{"path":"elev"}'
  tool_ok && ok "delete_object then succeeds" || bad "delete_object after teardown failed: $BODY"

  mcp_stop
  stop_host
  section_done run_elevated_delete_round
}

run_deploys_off_delete_round() {
  say "With deploys off, delete_object is refused while a verb is stored on the object (ADR-0219)"
  start_host "$HOSTENV" RESTACT_OBJECT_BINDING=strict || { bad "start_host failed to start"; return 0; }
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/json' -d '{"k":"v"}' "$BASE/act/kept")
  [ "$RC" = "201" ] || bad "seed of kept failed (RC=$RC)"
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' \
    --data-binary 'function invoke(i){return 1}' "$BASE/act/modules?kind=action&lang=text/javascript&verb=kept:note")
  [ "$RC" = "201" ] || bad "seed of kept:note failed (RC=$RC)"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY=false

  mcp_req tools/list '{}'
  has_tool delete_object && ! has_tool delete_verb \
    && ok "with deploys off delete_object is listed and delete_verb is not" \
    || bad "deploys-off listing wrong: $(tool_names)"

  call delete_object '{"path":"kept"}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true
      and .result.structuredContent.restact_blocking_verbs == ["kept:note"]
      and ([.result.content[].text // ""] | join(" ") | contains("Do not delete the verbs another way"))' >/dev/null 2>&1; then
    ok "delete_object is a tool error naming the stored verb, and says not to delete it another way"
  else
    bad "delete_object should be refused naming kept:note: $BODY"
  fi
  req GET "$BASE/act/kept"
  [ "$RC" = "200" ] && ok "the object survives the refusal" || bad "kept is gone or unreadable (RC=$RC)"
  req GET "$BASE/.well-known/restact"
  if printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("kept:note") != null' >/dev/null 2>&1; then
    ok "the verb survives the refusal"
  else
    bad "kept:note was removed by a delete_object with deploys off"
  fi

  # A person removes the verb; the bridge has no tool for it here.
  RC=$(curl -gs -o /dev/null -w '%{http_code}' -X DELETE "$BASE/act/kept:note/code")
  is_2xx || echo "note: removing kept:note answered $RC"
  call delete_object '{"path":"kept"}'
  tool_ok && ok "delete_object succeeds once no verb is stored on the object" || bad "delete_object without verbs failed: $BODY"
  req GET "$BASE/act/kept"
  [ "$RC" = "404" ] && ok "the object is gone" || bad "kept still answers (RC=$RC)"

  mcp_stop
  stop_host
  section_done run_deploys_off_delete_round
}

run_schedule_round
run_subscription_round
run_operation_round
m9r_run_gating_round
run_elevated_delete_round
run_deploys_off_delete_round

force_stop_host
MCP_SECTIONS="run_default_round run_flags_round run_ifmatch_scope_round run_options_round run_timeout_round run_deploy_round run_noconnector_round run_withhold_round run_etag_round run_deploy_auth_round run_verb_admin_round run_literal_route_round run_verb_admin_gates_round run_source_bound_round run_override_round run_schedule_round run_subscription_round run_operation_round m9r_run_gating_round run_elevated_delete_round run_deploys_off_delete_round"
MCP_EXPECT_ROWS=188
summary
