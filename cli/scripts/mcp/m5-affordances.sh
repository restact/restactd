#!/usr/bin/env bash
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
# override. Round 2 below was updated accordingly (outputSchema present, spec resource listed);
# see m6-advertised-openapi.sh for the suite dedicated to the resolution chain itself.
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

# -- JS verb sources (same "parse input, fall back to {}" idiom as m0-bridge.sh's GREET_JS) ----

# demo:greet is the ONE route scripts/fixtures/m5.openapi.yaml describes: a requestBody with a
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

run_suite() {
  say "M5 — cold-start affordances: OpenAPI enrichment, annotations, guide, templates, instructions, D8/D9"

  start_host || exit 1

  # -- seed: the fixture-described verb, a host-only verb, an action, and one plain data
  # object (so resources/list has a real host object to sit alongside the guide) -------------
  deploy_js "demo:greet" function "" "" "$GREET_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:greet (201; the one route $FIXTURE describes)"; else bad "seed demo:greet ($RC): $BODY"; fi

  deploy_js "demo:mystery" function "" "" "$MYSTERY_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:mystery (201; NOT in $FIXTURE)"; else bad "seed demo:mystery ($RC): $BODY"; fi

  deploy_js "demo:record" action "" "" "$RECORD_JS"
  if [ "$RC" = 201 ]; then ok "seed demo:record (201; action, NOT in $FIXTURE)"; else bad "seed demo:record ($RC): $BODY"; fi

  req PUT "$BASE/v1/notes/hello" '{"text":"hi"}'
  if [ "$RC" = 204 ]; then ok "seed notes/hello (204; a plain data object)"; else bad "seed notes/hello ($RC): $BODY"; fi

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

  # 3. demo__greet's outputSchema matches the doc's 200 response ({greeting: string}).
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | ($t.outputSchema != null) and ($t.outputSchema.properties.greeting.type == "string")
    ' >/dev/null 2>&1; then
    ok "demo__greet outputSchema present, matches the doc's 200 response (greeting: string)"
  else
    bad "demo__greet outputSchema missing/mismatched ($BODY)"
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
      | any($ts[]; .name=="restact-object" and .uriTemplate==($base + "/v1/{+path}") and .mimeType=="application/json")
    ' >/dev/null 2>&1; then
    ok "resources/templates/list: restact-object template ($BASE/v1/{+path}, application/json)"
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
  # pinned): POST /v1/modules?verb=demo:Bad-Name rejects a non-camelCase verb name at DEPLOY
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
  # assert_openapi_startup_fails_fast (defined above run_suite): a nonzero, fast (pre-timeout)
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

  ### Round 2 — no RESTACT_MCP_OPENAPI, same host, same route: NOT a regression to fully
  ### permissive anymore (M3/ADR-0054 — see cli/scripts/mcp/m6-advertised-openapi.sh for the
  ### suite dedicated to this): the reference host unconditionally advertises + serves its
  ### own generated /openapi.json, so `openapi::resolve`'s chain finds THAT even with no
  ### env override configured. demo__greet's inputSchema stays permissive-SHAPED (the
  ### host's own generated document uses a permissive schema for every verb — ADR-0054's
  ### own known, separately-tracked gap, SPEC-GAPS (a)), but outputSchema is now PRESENT
  ### (the reliable enriched/unenriched signal — see m6's own module doc) where it used to
  ### be absent pre-M3. ###################################################################

  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="demo__greet")) as $t
      | ($t.inputSchema.additionalProperties == true) and ($t.outputSchema != null)
    ' >/dev/null 2>&1; then
    ok "no RESTACT_MCP_OPENAPI: demo__greet keeps a permissive-SHAPED schema, but outputSchema is now present (enriched from the host's own advertised /openapi.json, M3)"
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
    local route="$1" kind="$2" ins="$3" outs="$4" src="${5:-$ECHO_JS}"
    local url="$BASE/v1/modules?verb=$route&kind=$kind&lang=text/javascript&produces=application/json&wall_ms=30000"
    [ -n "$ins" ] && url="$url&input_schema=$(printf '%s' "$ins" | jq -sRr @uri)"
    [ -n "$outs" ] && url="$url&output_schema=$(printf '%s' "$outs" | jq -sRr @uri)"
    local out
    out=$(curl -gs -w $'\n%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "$src" "$url")
    RC="${out##*$'\n'}"
    BODY="${out%$'\n'*}"
  }

  OBJ_IN='{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}'
  OBJ_OUT='{"type":"object","properties":{"q":{"type":"string"}}}'
  deploy_schema_js "demo:typedObj" function "$OBJ_IN" "$OBJ_OUT"
  if [ "$RC" = 201 ]; then ok "seed demo:typedObj with input_schema+output_schema (201)"; else bad "seed demo:typedObj ($RC): $BODY"; fi
  # The host's generated OpenAPI gives every tool an object outputSchema, and the bridge turns a
  # non-object body from such a tool into a tool error, so this verb echoes {"echo": <input>}.
  STR_JS='function invoke(input) { return "{\"echo\":" + input + "}"; }'
  deploy_schema_js "demo:typedStr" function '{"type":"string"}' "" "$STR_JS"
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

  # 20. tools/call on the wrapper: {"input":"hello"} sends the bare JSON string "hello" as the body.
  mcp_req tools/call '{"name":"demo__typedStr","arguments":{"input":"hello"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and (.result.structuredContent == {"echo":"hello"})
    ' >/dev/null 2>&1; then
    ok "demo__typedStr call {input:\"hello\"} sends the bare JSON string \"hello\" as the body (unwrapped)"
  else
    bad "demo__typedStr call should echo \"hello\" ($BODY)"
  fi

  # 21. negative: {} (missing input) is an MCP error, and so is a stray key (never silently dropped).
  mcp_req tools/call '{"name":"demo__typedStr","arguments":{}}'
  if printf '%s' "$BODY" | jq -e '(.error != null) or (.result.isError == true)' >/dev/null 2>&1; then
    ok "demo__typedStr call {} (no input) is an MCP error"
  else
    bad "demo__typedStr call {} should be an error ($BODY)"
  fi
  mcp_req tools/call '{"name":"demo__typedStr","arguments":{"input":"hello","stray":1}}'
  if printf '%s' "$BODY" | jq -e '(.error != null) or (.result.isError == true)' >/dev/null 2>&1; then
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
}

run_suite

summary
