#!/usr/bin/env bash
# M9 — request plumbing: opt-in flag matrix (DESIGN.md D22), `host_features`, request options
# (`if_match`, `filter`), `VERBSMITH_REQUEST_TIMEOUT_SECS`, and compact tool output. Written
# BEFORE the implementation (TDD): task 1's cases were red until it landed; the deploy_verb rounds
# (run_deploy_round, run_deploy_auth_round) cover M9 task 2.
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

# structuredContent of the last tools/call, as compact JSON.
sc() { printf '%s' "$BODY" | jq -c '.result.structuredContent'; }
# The verb descriptor and the policy of a route, read straight from the host (key-sorted).
meta_of()   { curl -gs "$BASE/v1/$1/meta" | jq -S '.verb'; }
policy_of() { curl -gs "$BASE/v1/$1/policy" | jq -S '.'; }

run_deploy_round() {
  say "M9 task 2 — deploy_verb options: create, options redeploy refused, created, D12 echo"
  start_host "$HOSTENV" || exit 1
  mcp_start VERBSMITH_HOST_URL="$BASE" VERBSMITH_ALLOW_VERB_ADMIN=1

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
    "$BASE/v1/modules?verb=demo:pol&kind=action&lang=text/javascript&runs_as=owner&invoker=1&description=Owns+it.&calls=*:accept")
  [ "$RC" = "201" ] || bad "seed of demo:pol failed (RC=$RC)"

  # --- an options redeploy of an EXISTING route is refused, sends nothing, and leaves the
  # verb's declarations and policy exactly as they were (POST /v1/modules would reset the policy
  # to public on today's host; review B1) ---
  req PUT "$BASE/v1/demo:pol/policy" '{"execute":["owner"]}'
  is_2xx || bad "seed policy PUT failed ($RC): $BODY"
  BEFORE=$(meta_of demo:pol)
  PBEFORE=$(policy_of demo:pol)
  for ARGS in '"wall_ms":1500' '"exec":"public"' '"runs_as":"owner"' '"llm":"deny"' '"calls":["demo:x"]' '"description":"x"'; do
    mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:2}; }",'"$ARGS"'}}'
    if printf '%s' "$BODY" | jq -e '.result.isError == true and ([.result.content[].text] | join(" ") | test("cannot change"))' >/dev/null 2>&1 \
       && [ "$(meta_of demo:pol)" = "$BEFORE" ] && [ "$(policy_of demo:pol)" = "$PBEFORE" ]; then
      ok "options redeploy of an existing route ($ARGS) is refused; meta and policy untouched"
    else
      bad "options redeploy ($ARGS) should be refused with nothing changed: $BODY"
    fi
  done

  # --- an ALIAS spelling of the existing route ("demo/") is the existing route (review R1): an
  # options call is refused, a source-only call is a PUT that keeps runsAs, and the policy holds ---
  BEFORE=$(meta_of demo:pol)
  PBEFORE=$(policy_of demo:pol)
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo/","verb":"pol","kind":"action","source":"function invoke(i){ return {ok:true,v:2}; }","wall_ms":1500}}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true' >/dev/null 2>&1 \
     && [ "$(meta_of demo:pol)" = "$BEFORE" ] && [ "$(policy_of demo:pol)" = "$PBEFORE" ]; then
    ok "alias object 'demo/' with an option: refused, meta and policy untouched"
  else
    bad "alias options redeploy should be refused: $BODY"
  fi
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
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"spender","kind":"action","source":"function invoke(i){ return llm.complete({prompt:\"hi\"}); }","runs_as":"owner"}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and (.result.structuredContent.warnings | length) == 1
      and (.result.structuredContent.warnings[0] | test("spend"; "i") and test("llm"; "i") and test("connector"; "i"))
    ' >/dev/null 2>&1; then
    ok "D12: runs_as=owner with an llm source deploys WITH a spend-policy warning"
  else
    bad "D12 warning missing for runs_as=owner + llm: $BODY"
  fi
  req GET "$BASE/.well-known/restact"
  printf '%s' "$BODY" | jq -e '[.verbs[].route] | index("demo:spender") != null' >/dev/null 2>&1 \
    && ok "D12: the warning is non-blocking (demo:spender exists)" \
    || bad "demo:spender was not deployed"
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"quiet","kind":"action","source":"function invoke(i){ return 1; }","runs_as":"owner"}}'
  if printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true and ((.result.structuredContent.warnings // []) | length) == 0' >/dev/null 2>&1; then
    ok "D12: runs_as=owner without llm carries no warning"
  else
    bad "unexpected warning for runs_as=owner without llm: $BODY"
  fi
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"plainllm","kind":"action","source":"function invoke(i){ return llm.complete({prompt:\"hi\"}); }"}}'
  if printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true and ((.result.structuredContent.warnings // []) | length) == 0' >/dev/null 2>&1; then
    ok "D12: llm without runs_as carries no warning"
  else
    bad "unexpected warning for llm without runs_as: $BODY"
  fi

  mcp_stop
  stop_host
}

run_deploy_auth_round() {
  say "M9 task 2 — a non-owner write-grantee passing exec on an existing verb is refused"
  local WIZ BOB
  WIZ=$(mint '{"sub":"wiz","exp":9999999999}')
  BOB=$(mint '{"sub":"bob","exp":9999999999}')
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || exit 1
  deploy_js "demo:co" function "" "$WIZ" 'function invoke(i){ return {ok:true}; }'
  [ "$RC" = 201 ] || bad "seed demo:co as wiz failed ($RC): $BODY"
  req PUT "$BASE/v1/demo:co/policy" '{"write":["owner","sub:bob"]}' "$WIZ"
  is_2xx || bad "grant bob write failed ($RC): $BODY"
  PBEFORE=$(curl -gs -H "authorization: Bearer $WIZ" "$BASE/v1/demo:co/policy" | jq -S '.')

  mcp_start VERBSMITH_HOST_URL="$BASE" VERBSMITH_BEARER="$BOB" VERBSMITH_ALLOW_VERB_ADMIN=1
  mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"co","kind":"function","source":"function invoke(i){ return {ok:2}; }","exec":"public"}}'
  if printf '%s' "$BODY" | jq -e '
      .result.isError == true and ([.result.content[].text] | join(" ") | test("cannot change exec"))
    ' >/dev/null 2>&1; then
    ok "a non-owner passing exec on an existing verb: refused by the bridge before anything is sent"
  else
    bad "expected a refusal for exec on an existing verb: $BODY"
  fi
  PAFTER=$(curl -gs -H "authorization: Bearer $WIZ" "$BASE/v1/demo:co/policy" | jq -S '.')
  [ "$PBEFORE" = "$PAFTER" ] && ok "the refused redeploy left demo:co's policy as it was" || bad "policy moved: $PAFTER"
  mcp_stop
  stop_host
}

run_default_round
run_flags_round
run_ifmatch_scope_round
run_options_round
run_timeout_round
run_deploy_round
run_deploy_auth_round

summary
