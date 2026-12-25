#!/usr/bin/env bash
# Consolidated MCP Data & Blobs Suite: M7 data-plane tools, M9 blobs.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
# Only the M9 blob rounds deploy JavaScript; the M7 data-plane rounds run without the runner.
js_runner_or_fail() {
  [ -f "$JS_RUNNER_WASM" ] && return 0
  bad "js-runner wasm not built at $JS_RUNNER_WASM (see scripts/README.md for the runner build)"
  return 1
}
command -v python3 >/dev/null 2>&1 || { echo "python3 not found"; exit 2; }
[ -x "$VBIN" ] || { echo "restact not built at $VBIN; build: cargo build -p restact"; exit 2; }

test_host_kill_port
test_host_preflight

# === M7: Data-Plane Tools ===
# M7 — data-plane built-in tools (list_objects/get_object/put_object/delete_object) + the
# spec-first server instructions. Demo feedback motivating this milestone: agents using the
# bundled MCP bridge were curling the host's data plane directly and never reading the OpenAPI
# spec resource, because the bridge exposed no data-plane tools of its own and nothing steered a
# cold-start agent to the spec. The M7 rounds deploy no JS verbs, so they run without the js-runner;
# the M9 blob rounds below need it. The discovery-failure round (#460) stages a failing discovery with
# a tiny python3 stub server, so python3 is required (exit 2 without it). The stub listens on
# M7_STUB_PORT (default 18197; set it to a free port when running suites side by side).

# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT is touched; a kill by
# binary path would take out every host and bridge on the machine.

run_data_tools_round() {
  say "M7 — list_objects/get_object/put_object/delete_object: tools/list shape, round-trip, prefix, delete"

  start_host || { bad "start_host failed to start"; return 0; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # -- (a) the four tools appear in tools/list with their annotations ---------------------------

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("list_objects")) != null
      and ([.result.tools[].name] | index("get_object")) != null
      and ([.result.tools[].name] | index("put_object")) != null
      and ([.result.tools[].name] | index("delete_object")) != null
    ' >/dev/null 2>&1; then
    ok "tools/list: list_objects/get_object/put_object/delete_object all present"
  else
    bad "tools/list missing one of the four data-plane tools: $BODY"
  fi

  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="list_objects") | .annotations) as $l
      | (.result.tools[] | select(.name=="get_object") | .annotations) as $g
      | ($l.readOnlyHint == true) and ($l.idempotentHint == true)
      and ($g.readOnlyHint == true) and ($g.idempotentHint == true)
    ' >/dev/null 2>&1; then
    ok "list_objects/get_object annotations: readOnlyHint+idempotentHint true"
  else
    bad "list_objects/get_object annotations mismatch ($BODY)"
  fi

  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="put_object") | .annotations) as $p
      | ($p.readOnlyHint != true)
    ' >/dev/null 2>&1; then
    ok "put_object annotations: not read-only"
  else
    bad "put_object should not be read-only ($BODY)"
  fi

  if printf '%s' "$BODY" | jq -e '
      (.result.tools[] | select(.name=="delete_object") | .annotations) as $d
      | ($d.destructiveHint == true)
    ' >/dev/null 2>&1; then
    ok "delete_object annotations: destructiveHint true"
  else
    bad "delete_object should be destructive ($BODY)"
  fi

  # Descriptions name the spec resource (verbatim literal the bridge registers).
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[] | select(.name=="list_objects" or .name=="get_object" or .name=="put_object" or .name=="delete_object")
        | select(.description | contains("restact-mcp:spec/openapi") | not)] | length) == 0
    ' >/dev/null 2>&1; then
    ok "all four data-plane tool descriptions name the restact-mcp:spec/openapi resource"
  else
    bad "a data-plane tool description doesn't name the spec resource: $BODY"
  fi

  # -- (b) put_object -> get_object round-trips a value ------------------------------------------

  mcp_req tools/call "$(jq -nc '{name:"put_object", arguments:{path:"library/book/1", value:{title:"Dune"}}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "put_object library/book/1: success"
  else
    bad "put_object library/book/1 ($BODY)"
  fi

  mcp_req tools/call "$(jq -nc '{name:"get_object", arguments:{path:"library/book/1"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and (.result.structuredContent.title == "Dune")
    ' >/dev/null 2>&1; then
    ok "get_object library/book/1: round-trips the value just written (title=Dune)"
  else
    bad "get_object library/book/1 round-trip ($BODY)"
  fi

  # -- (c) list_objects returns the created object, and honors prefix -----------------------------

  mcp_req tools/call "$(jq -nc '{name:"put_object", arguments:{path:"library/author/1", value:{name:"Herbert"}}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "put_object library/author/1 (a second object, different prefix): success"
  else
    bad "put_object library/author/1 ($BODY)"
  fi

  # -- a null member in put_object removes that property and keeps the others (put-null-removes) --
  mcp_req tools/call "$(jq -nc '{name:"put_object", arguments:{path:"library/nullrm/1", value:{a:"1",b:"2"}}}')"
  mcp_req tools/call "$(jq -nc '{name:"put_object", arguments:{path:"library/nullrm/1", value:{b:null}}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "put_object with a null member: success"
  else
    bad "put_object with a null member ($BODY)"
  fi
  mcp_req tools/call "$(jq -nc '{name:"get_object", arguments:{path:"library/nullrm/1"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true and (.result.structuredContent.a == "1")
      and ((.result.structuredContent | has("b")) | not)
    ' >/dev/null 2>&1; then
    ok "put_object {b:null}: b removed, a kept"
  else
    bad "put_object {b:null} should remove b and keep a ($BODY)"
  fi

  mcp_req tools/call "$(jq -nc '{name:"list_objects", arguments:{}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and ([.result.structuredContent.objects[].path] | index("library/book/1")) != null
      and ([.result.structuredContent.objects[].path] | index("library/author/1")) != null
    ' >/dev/null 2>&1; then
    ok "list_objects (no prefix): both created objects present"
  else
    bad "list_objects (no prefix) ($BODY)"
  fi

  mcp_req tools/call "$(jq -nc '{name:"list_objects", arguments:{prefix:"library/book"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and ([.result.structuredContent.objects[].path] | index("library/book/1")) != null
      and ([.result.structuredContent.objects[].path] | index("library/author/1")) == null
    ' >/dev/null 2>&1; then
    ok "list_objects prefix=library/book: only the book object, not the author"
  else
    bad "list_objects prefix=library/book ($BODY)"
  fi

  # restact#456: a terminated prefix narrows server-side, so a one-row page is the first row
  # UNDER the prefix (library/author/1 sorts first and must not empty the page).
  mcp_req tools/call "$(jq -nc '{name:"list_objects", arguments:{prefix:"library/book/", pageSize:1}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and ([.result.structuredContent.objects[].path] == ["library/book/1"])
    ' >/dev/null 2>&1; then
    ok "list_objects prefix=library/book/ pageSize=1: exactly [library/book/1]"
  else
    bad "list_objects prefix=library/book/ pageSize=1 ($BODY)"
  fi

  # A prefix the host refuses surfaces as a tool error that does not echo the prefix. One leading
  # "/" is accepted (restactd#2257), so two is the refused form.
  for refused in "//x/" "a//"; do
    mcp_req tools/call "$(jq -nc --arg p "$refused" '{name:"list_objects", arguments:{prefix:$p}}')"
    if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg p "$refused" '
        .result.isError == true and ((.result | tojson | contains($p | ltrimstr("/"))) | not)
      ' >/dev/null 2>&1; then
      ok "list_objects prefix=$refused: refused as a tool error, prefix not echoed"
    else
      bad "list_objects prefix=$refused refusal ($BODY)"
    fi
  done

  # -- (d) delete_object removes it ----------------------------------------------------------------

  mcp_req tools/call "$(jq -nc '{name:"delete_object", arguments:{path:"library/book/1"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "delete_object library/book/1: success"
  else
    bad "delete_object library/book/1 ($BODY)"
  fi

  mcp_req tools/call "$(jq -nc '{name:"get_object", arguments:{path:"library/book/1"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true and (.result.structuredContent.status? == 404)
    ' >/dev/null 2>&1; then
    ok "get_object library/book/1 after delete: 404 tool error"
  else
    bad "get_object after delete should 404 ($BODY)"
  fi

  mcp_req tools/call "$(jq -nc '{name:"list_objects", arguments:{prefix:"library/book"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and ([.result.structuredContent.objects[].path] | index("library/book/1")) == null
    ' >/dev/null 2>&1; then
    ok "list_objects prefix=library/book after delete: book/1 gone"
  else
    bad "list_objects after delete should not include book/1 ($BODY)"
  fi

  # A name with a space and a `%`: the listed uri is encoded, and reads back from the host.
  curl -gs -o /dev/null -X PUT -H 'content-type: application/json' -d '{"n":1}' "$BASE/act/odd/a%20b%25c"
  mcp_req resources/list '{}'
  local odd_uri
  odd_uri=$(printf '%s' "$BODY" | jq -r '.result.resources[]? | select(.name == "odd/a b%c") | .uri')
  mcp_req resources/read "$(jq -nc --arg u "$odd_uri" '{uri:$u}')"
  if [ "$odd_uri" = "$BASE/act/odd/a%20b%25c" ] \
    && printf '%s' "$BODY" | jq -e '.result.contents[0].text | fromjson | .n == 1' >/dev/null 2>&1; then
    ok "resources: an object named 'a b%c' is listed with an encoded uri and reads back"
  else
    bad "resources: 'odd/a b%c' listed as '$odd_uri', read gave $BODY"
  fi

  mcp_stop
  stop_host
  section_done run_data_tools_round
}

run_write_gate_round() {
  say "M7 — RESTACT_MCP_ALLOW_DATA_WRITES=0: put_object/delete_object hidden and rejected, reads still work"

  start_host || { bad "start_host failed to start"; return 0; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DATA_WRITES=0

  # -- (e) with RESTACT_MCP_ALLOW_DATA_WRITES=0 the write tools are ABSENT and reads still work ------

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("list_objects")) != null
      and ([.result.tools[].name] | index("get_object")) != null
      and ([.result.tools[].name] | index("put_object")) == null
      and ([.result.tools[].name] | index("delete_object")) == null
    ' >/dev/null 2>&1; then
    ok "RESTACT_MCP_ALLOW_DATA_WRITES=0: put_object/delete_object absent, list_objects/get_object still present"
  else
    bad "tools/list should hide only put_object/delete_object ($BODY)"
  fi

  # Discovery hiding the write tools is not by itself proof the call path is guarded too — a
  # client that cached an older tools/list (or just guesses the name) must still be rejected.
  mcp_req tools/call "$(jq -nc '{name:"put_object", arguments:{path:"library/book/1", value:{title:"Dune"}}}')"
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32602' >/dev/null 2>&1; then
    ok "tools/call put_object while writes disallowed: JSON-RPC -32602 (invalid params), not a tool error"
  else
    bad "tools/call put_object while writes disallowed should be -32602 ($MCP_ERR / $BODY)"
  fi

  # Reads still work: list_objects (against whatever's already stored, e.g. nothing) succeeds.
  mcp_req tools/call "$(jq -nc '{name:"list_objects", arguments:{}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "list_objects still works with RESTACT_MCP_ALLOW_DATA_WRITES=0"
  else
    bad "list_objects should still work when only writes are disallowed ($BODY)"
  fi

  mcp_stop
  stop_host
  section_done run_write_gate_round
}

run_instructions_round() {
  say "M7 — initialize instructions are spec-first: name the spec resource and list_objects"

  start_host || { bad "start_host failed to start"; return 0; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # -- (f) the initialize instructions mention the spec resource and list_objects -----------------

  if printf '%s' "$BODY" | jq -e '
      (.result.instructions // "") as $i
      | ($i | contains("restact-mcp:spec/openapi")) and ($i | contains("list_objects"))
    ' >/dev/null 2>&1; then
    ok "initialize instructions name the spec resource and list_objects"
  else
    bad "initialize instructions missing spec resource or list_objects mention: $BODY"
  fi

  # Spec-first: the spec resource is mentioned before list_objects (numbered recipe order).
  spec_pos=$(printf '%s' "$BODY" | jq -r '.result.instructions // ""' | grep -bo "restact-mcp:spec/openapi" | head -1 | cut -d: -f1)
  list_objects_pos=$(printf '%s' "$BODY" | jq -r '.result.instructions // ""' | grep -bo "list_objects" | head -1 | cut -d: -f1)
  if [ -n "$spec_pos" ] && [ -n "$list_objects_pos" ] && [ "$spec_pos" -lt "$list_objects_pos" ]; then
    ok "initialize instructions read the spec resource before list_objects is mentioned"
  else
    bad "initialize instructions should mention the spec resource before list_objects (spec@${spec_pos:-<none>} list_objects@${list_objects_pos:-<none>})"
  fi

  mcp_stop
  stop_host
  section_done run_instructions_round
}

run_ancestor_claim_round() {
  say "M7 — put_object above another principal's object: a tool error carrying the 409 ancestor-claim refusal"
  local ALICE_AG BOB_AG
  ALICE_AG=$(mint_sub alice)
  BOB_AG=$(mint_sub bob)

  start_host RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$ALICE_AG"
  mcp_req tools/call "$(jq -nc '{name:"put_object", arguments:{path:"claim/inner", value:{k:"v"}}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "alice put_object claim/inner: success"
  else
    bad "alice put_object claim/inner ($BODY)"
  fi
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB_AG"
  mcp_req tools/call "$(jq -nc '{name:"put_object", arguments:{path:"claim", value:{k:"v"}}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true and (.result.structuredContent.status? == 409)
      and ((.result | tojson | contains("ancestor-claim")))
    ' >/dev/null 2>&1; then
    ok "bob put_object claim above alice's claim/inner: 409 ancestor-claim tool error"
  else
    bad "bob put_object above alice's object should be a 409 ancestor-claim tool error ($BODY)"
  fi
  mcp_req tools/call "$(jq -nc '{name:"get_object", arguments:{path:"claim"}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError == true and (.result.structuredContent.status? == 404)' >/dev/null 2>&1; then
    ok "the refused put_object created nothing"
  else
    bad "the refused put_object should leave no object ($BODY)"
  fi
  mcp_stop
  stop_host
  section_done run_ancestor_claim_round
}

run_etag_round() {
  say "M7 / restact#201 — get_object returns the ETag that put_object's if_match needs"

  start_host || { bad "start_host failed to start"; return 0; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # if_match's description says where the ETag comes from (get_object), on both writes.
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      [.result.tools[] | select(.name=="put_object" or .name=="delete_object")
        | .inputSchema.properties.if_match.description | contains("get_object")] | (length == 2 and all)
    ' >/dev/null 2>&1; then
    ok "put_object/delete_object if_match descriptions name get_object as the ETag source"
  else
    bad "if_match descriptions must say the ETag comes from get_object ($BODY)"
  fi

  mcp_req tools/call '{"name":"put_object","arguments":{"path":"etag/doc","value":{"title":"one"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "put_object etag/doc: created"
  else
    bad "put_object etag/doc setup ($BODY)"
  fi

  # The host's own ETag and body, via curl.
  local hdrs host_etag host_body
  hdrs=$(mktemp "${TMPDIR:-/tmp}/m7-data-tools.XXXXXX")
  host_body=$(curl -s -D "$hdrs" "$BASE/act/etag/doc")
  host_etag=$(tr -d '\r' <"$hdrs" | awk 'tolower($1)=="etag:" {sub(/^[^:]*: */,""); print; exit}')
  rm -f "$hdrs"
  if [ -n "$host_etag" ]; then
    ok "setup: the host serves an ETag for etag/doc ($host_etag)"
  else
    bad "setup: the host returned no ETag header for etag/doc"
  fi

  # The ETag is in the result's _meta.etag; the body shape (structuredContent, text) is untouched.
  mcp_req tools/call '{"name":"get_object","arguments":{"path":"etag/doc"}}'
  local tool_etag
  tool_etag=$(printf '%s' "$BODY" | jq -r '.result._meta.etag // ""')
  if [ -n "$host_etag" ] && [ "$tool_etag" = "$host_etag" ]; then
    ok "get_object: result._meta.etag equals the host's ETag header"
  else
    bad "get_object should return the host's ETag ($host_etag) in result._meta.etag, got '$tool_etag' ($BODY)"
  fi
  if printf '%s' "$BODY" | jq -e --argjson b "$host_body" '
      .result.isError != true and (.result.structuredContent == $b)
      and (.result.content | length == 1) and (.result.content[0].text | fromjson == $b)
    ' >/dev/null 2>&1; then
    ok "get_object: structuredContent and the single text block are still exactly the object body"
  else
    bad "get_object body shape changed ($BODY)"
  fi

  # A put_object carrying that ETag succeeds ...
  mcp_req tools/call "$(jq -nc --arg e "$tool_etag" '{name:"put_object", arguments:{path:"etag/doc", value:{title:"two"}, if_match:$e}}')"
  if [ -n "$tool_etag" ] && [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "put_object with get_object's ETag as if_match succeeds"
  else
    bad "put_object with the fresh ETag should succeed (etag='$tool_etag') ($BODY)"
  fi

  # ... and the same ETag is now stale: 412 as a tool error, and nothing is written.
  mcp_req tools/call "$(jq -nc --arg e "$tool_etag" '{name:"put_object", arguments:{path:"etag/doc", value:{title:"three"}, if_match:$e}}')"
  if [ -n "$tool_etag" ] && [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true and (.result.structuredContent.status? == 412)
    ' >/dev/null 2>&1; then
    ok "put_object with the now-stale ETag: 412 tool error"
  else
    bad "put_object with a stale ETag should be a 412 tool error (etag='$tool_etag') ($BODY)"
  fi
  mcp_req tools/call '{"name":"get_object","arguments":{"path":"etag/doc"}}'
  if printf '%s' "$BODY" | jq -e '.result.structuredContent.title == "two"' >/dev/null 2>&1; then
    ok "the refused stale put_object wrote nothing"
  else
    bad "title should still be 'two' after the refused write ($BODY)"
  fi

  # The ETag moves with the object: the second get_object returns a different one.
  local etag2
  etag2=$(printf '%s' "$BODY" | jq -r '.result._meta.etag // ""')
  if [ -n "$etag2" ] && [ "$etag2" != "$tool_etag" ]; then
    ok "get_object after a write returns a new ETag"
  else
    bad "ETag should change after a write (before='$tool_etag' after='$etag2')"
  fi

  # ADR-0148 cell 20 (restact#252): a `$policy` write moves the ETag, so a member put_object
  # guarded by the tag taken before it is a 412 tool error and writes nothing.
  mcp_req tools/call '{"name":"put_object","arguments":{"path":"etag/doc","value":{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "put_object {\$policy} on etag/doc succeeds"
  else
    bad "put_object {\$policy} setup ($BODY)"
  fi
  mcp_req tools/call "$(jq -nc --arg e "$etag2" '{name:"put_object", arguments:{path:"etag/doc", value:{title:"four"}, if_match:$e}}')"
  if [ -n "$etag2" ] && [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError == true and (.result.structuredContent.status? == 412)
    ' >/dev/null 2>&1; then
    ok "ADR-0148: a member put_object with the pre-\$policy ETag is a 412 tool error"
  else
    bad "ADR-0148: a member put_object with the pre-\$policy ETag should be a 412 tool error ($BODY)"
  fi
  mcp_req tools/call '{"name":"get_object","arguments":{"path":"etag/doc"}}'
  if printf '%s' "$BODY" | jq -e '.result.structuredContent.title == "two"' >/dev/null 2>&1; then
    ok "ADR-0148: the refused put_object wrote nothing"
  else
    bad "ADR-0148: title should still be 'two' ($BODY)"
  fi

  mcp_stop
  stop_host
  section_done run_etag_round
}

# restactd#2394/#2323: put_object/delete_object send Idempotency-Key and create-only If-None-Match.
run_write_args_round() {
  js_runner_or_fail || return 0
  say "M7 — idempotency_key and if_none_match on the object writes"

  # An authenticated host: the host ignores an anonymous caller's key.
  local alice long
  alice=$(mint_sub alice)
  long=$(printf 'k%.0s' $(seq 1 300))
  start_host "$HOSTENV" RESTACT_JWT_SECRET="$SECRET" || { bad "start_host failed to start"; return 0; }

  # Strict binding: the objects exist before their accessors. Each accessor only counts its runs.
  local o
  for o in idem idem/doc idem/plain; do
    req PUT "$BASE/act/$o" '{"s":"anchor"}' "$alice"
    is_2xx || bad "setup: create $o ($RC): $BODY"
  done
  local counting='function invoke(i){ var n = parseInt(obj.get("runs") || "0", 10) + 1; obj.set("runs", String(n)); return { runs: n }; }'
  for o in update delete; do
    deploy_js "idem/doc:$o" action "" "$alice" "$counting"
    [ "$RC" = 201 ] || bad "setup: deploy idem/doc:$o ($RC): $BODY"
  done
  runs() { curl -gs -H "authorization: Bearer $alice" "$BASE/act/idem/doc" | jq -r '.runs // "0"'; }
  stored() { curl -gs -H "authorization: Bearer $alice" "$BASE/act/$1" | jq -r '.title // ""'; }
  # keyed_put <path> <title> <key> -> the host's status.
  keyed_put() {
    curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "authorization: Bearer $alice" -H "idempotency-key: $3" \
      -H 'content-type: application/json' --data-binary "{\"title\":\"$2\"}" "$BASE/act/$1"
  }

  # What the descriptions claim about the host, asked of the host itself.
  if [[ "$(keyed_put idem/plain one same-key)" == 2?? ]] && [[ "$(keyed_put idem/plain two same-key)" == 2?? ]] \
     && [ "$(stored idem/plain)" = "two" ]; then
    ok "host: a plain object write ignores Idempotency-Key (the second write with one key is applied)"
  else
    bad "host: expected the second keyed plain write to apply, stored '$(stored idem/plain)'"
  fi
  if [[ "$(keyed_put idem/plain three "$long")" == 2?? ]] && [ "$(keyed_put idem/doc x "$long")" = 400 ]; then
    ok "host: a 300-byte key is refused only where an accessor serves the write"
  else
    bad "host: a 300-byte key should be ignored on a plain write and 400 on an accessor write"
  fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$alice"

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      [.result.tools[] | select(.name=="put_object" or .name=="delete_object") | {(.name): .inputSchema.properties}]
      | add | (.put_object | has("idempotency_key") and has("if_none_match"))
        and (.delete_object | has("idempotency_key") and (has("if_none_match") | not))
    ' >/dev/null 2>&1; then
    ok "tools/list: both writes offer idempotency_key, put_object alone offers if_none_match"
  else
    bad "tools/list: put_object/delete_object arguments are wrong ($BODY)"
  fi

  local tool args before first
  for tool in put_object delete_object; do
    args='{"path":"idem/doc","value":{"title":"t"}}'
    [ "$tool" = delete_object ] && args='{"path":"idem/doc"}'

    before=$(runs)
    call "$tool" "$(jq -c --arg k "key-$tool" '. + {idempotency_key: $k}' <<<"$args")"
    first=$(printf '%s' "$BODY" | jq -c '.result.isError != true and (.result | type) == "object"')
    call "$tool" "$(jq -c --arg k "key-$tool" '. + {idempotency_key: $k}' <<<"$args")"
    if [ "$first" = true ] && tool_ok && [ "$(runs)" -eq $((before + 1)) ]; then
      ok "$tool: two calls with one idempotency_key run the accessor once"
    else
      bad "$tool: one key should run the accessor once (runs $before -> $(runs)) ($BODY)"
    fi

    before=$(runs)
    call "$tool" "$args"
    call "$tool" "$args"
    if tool_ok && [ "$(runs)" -eq $((before + 2)) ]; then
      ok "$tool: two calls without a key run the accessor twice"
    else
      bad "$tool: unkeyed calls should each run the accessor (runs $before -> $(runs)) ($BODY)"
    fi
  done

  before=$(runs)
  call put_object "$(jq -nc --arg k "$long" '{path:"idem/doc", value:{title:"t"}, idempotency_key:$k}')"
  if refused_as tool 'Idempotency-Key' && [ "$(runs)" -eq "$before" ]; then
    ok "put_object: the host's 400 for an over-long key is a tool error and nothing runs"
  else
    bad "put_object: an over-long key should be the host's 400 ($BODY)"
  fi

  call put_object '{"path":"idem/plain","value":{"title":"four"},"idempotency_key":"again"}'
  first=$(printf '%s' "$BODY" | jq -c '.result.isError != true and (.result | type) == "object"')
  call put_object '{"path":"idem/plain","value":{"title":"five"},"idempotency_key":"again"}'
  if [ "$first" = true ] && tool_ok && [ "$(stored idem/plain)" = five ]; then
    ok "put_object: a key on a plain write is accepted and both writes apply"
  else
    bad "put_object: a plain write should ignore the key, stored '$(stored idem/plain)' ($BODY)"
  fi

  before=$(runs)
  call put_object '{"path":"idem/doc","value":{"title":"t"},"if_none_match":"*"}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and (.result.structuredContent.status? == 400)' >/dev/null 2>&1 \
     && [ "$(runs)" -eq "$before" ]; then
    ok "put_object if_none_match through an accessor: the host's 400 is a tool error and nothing runs"
  else
    bad "put_object if_none_match on an accessor-served path should be the host's 400 ($BODY)"
  fi

  call put_object '{"path":"idem/fresh","value":{"title":"created"},"if_none_match":"*"}'
  if tool_ok && [ "$(stored idem/fresh)" = created ]; then
    ok "put_object if_none_match creates an absent object"
  else
    bad "put_object if_none_match should create idem/fresh ($BODY)"
  fi
  call put_object '{"path":"idem/fresh","value":{"title":"clobbered"},"if_none_match":"*"}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and (.result.structuredContent.status? == 412)' >/dev/null 2>&1 \
     && [ "$(stored idem/fresh)" = created ]; then
    ok "put_object if_none_match on an existing object is the host's 412 and the value is unchanged"
  else
    bad "put_object if_none_match on idem/fresh should be a 412 tool error ($BODY)"
  fi

  mcp_stop
  stop_host
  section_done run_write_args_round
}

# restact/restactd#460: a host whose DISCOVERY answers an HTTP failure. The reference host
# never fails discovery, so a stub stands in (python3; killed by the recorded PID only).
M7_STUB_PORT="${M7_STUB_PORT:-18197}"

# start_discovery_stub <status> <problem|plain>: /healthz 200, /.well-known/restact -> <status>.
# Every request path is logged to $STUB_LOG, so "discovery was asked" is asserted, not assumed.
start_discovery_stub() {
  python3 -I - "$M7_STUB_PORT" "$STUB_LOG" "$1" "$2" <<'PY' >/dev/null 2>&1 &
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
LOG, STATUS, KIND = sys.argv[2], int(sys.argv[3]), sys.argv[4]
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        with open(LOG, "a") as f:
            f.write("GET " + self.path + "\n")
        if self.path.startswith("/healthz"):
            code, body, ct = 200, b"ok", "text/plain"
        elif self.path.startswith("/.well-known/restact"):
            if KIND == "problem":
                code, ct = STATUS, "application/problem+json"
                body = json.dumps({"status": STATUS, "restact_code": "unauthenticated",
                                   "detail": "stub: a bearer token is required here"}).encode()
            else:
                code, body, ct = STATUS, b"stub upstream melted", "text/plain"
        else:
            code, body, ct = 404, b'{"status":404}', "application/problem+json"
        self.send_response(code)
        self.send_header("content-type", ct)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a): pass
HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
  STUB_PID=$!
  for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$M7_STUB_PORT/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
}
stop_discovery_stub() {
  [ -n "${STUB_PID:-}" ] || return 0
  kill "$STUB_PID" 2>/dev/null
  wait "$STUB_PID" 2>/dev/null
  STUB_PID=
}
# lib.sh's EXIT trap does not know the stub or its log: a failed round must not leave
# serve_forever (or its port, or a temp file) behind.
cleanup_discovery_stub() {
  stop_discovery_stub
  [ -n "${STUB_LOG:-}" ] && rm -f "$STUB_LOG"
}
trap 'mcp_stop; force_stop_host; cleanup_discovery_stub' EXIT

run_discovery_http_failure_round() {
  say "M7 — an HTTP failure from discovery inside a tool call is a TOOL error, not -32603 (#460)"
  STUB_LOG=$(mktemp "${TMPDIR:-/tmp}/m7-data-tools.XXXXXX")
  local kind status label
  for spec in "401 problem" "503 plain"; do
    status=${spec% *}; kind=${spec#* }
    : >"$STUB_LOG"
    start_discovery_stub "$status" "$kind"
    mcp_start RESTACT_MCP_HOST_URL="http://127.0.0.1:$M7_STUB_PORT"
    # control: list_objects without a prefix never needs discovery, so it was already a tool error
    mcp_req tools/call '{"name":"list_objects","arguments":{}}'
    label="discovery $status ($kind)"
    printf '%s' "$BODY" | jq -e '(has("error") | not)' >/dev/null 2>&1 \
      && ok "$label: list_objects {} is not a protocol error (control)" \
      || bad "$label: list_objects {} came back as a protocol error: $BODY"
    mcp_req tools/call '{"name":"list_objects","arguments":{"prefix":"notes/"}}'
    if printf '%s' "$BODY" | jq -e --arg s "$status" '(has("error") | not) and .result.isError == true
        and ([.result.content[]?.text] | join(" ") | contains($s))' >/dev/null 2>&1; then
      ok "$label: list_objects {prefix} is a tool error naming the status"
    else
      bad "$label: list_objects {prefix} must be a tool error naming $status, not a protocol error: $BODY"
    fi
    if [ "$kind" = problem ]; then
      printf '%s' "$BODY" | jq -e '.result.structuredContent.restact_code == "unauthenticated"' >/dev/null 2>&1 \
        && ok "$label: the host's problem rides along as structured content" \
        || bad "$label: the problem body was not relayed: $BODY"
    fi
    mcp_req tools/call '{"name":"put_object","arguments":{"path":"notes/a","value":{"k":"v"},"if_match":"\"e\""}}'
    printf '%s' "$BODY" | jq -e '(has("error") | not) and .result.isError == true' >/dev/null 2>&1 \
      && ok "$label: put_object {if_match} is a tool error" \
      || bad "$label: put_object {if_match} must be a tool error, not a protocol error: $BODY"
    mcp_req tools/call '{"name":"host_features","arguments":{}}'
    printf '%s' "$BODY" | jq -e '(has("error") | not) and .result.isError == true' >/dev/null 2>&1 \
      && ok "$label: host_features is a tool error" \
      || bad "$label: host_features must be a tool error, not a protocol error: $BODY"
    mcp_req tools/call '{"name":"deploy_verb","arguments":{"object":"demo","verb":"shout","kind":"function","source":"return 1;"}}'
    printf '%s' "$BODY" | jq -e '(has("error") | not) and .result.isError == true' >/dev/null 2>&1 \
      && ok "$label: deploy_verb is a tool error" \
      || bad "$label: deploy_verb must be a tool error, not a protocol error: $BODY"
    local tool
    for tool in call_function call_action; do
      mcp_req tools/call "{\"name\":\"$tool\",\"arguments\":{\"route\":\"demo:shout\"}}"
      printf '%s' "$BODY" | jq -e '(has("error") | not) and .result.isError == true' >/dev/null 2>&1 \
        && ok "$label: $tool is a tool error" \
        || bad "$label: $tool must be a tool error, not a protocol error: $BODY"
    done
    grep -q "GET /.well-known/restact" "$STUB_LOG" \
      && ok "$label: the stub's discovery route was actually hit (intercept fired)" \
      || bad "$label: discovery never reached the stub: $(head -c 300 "$STUB_LOG")"
    mcp_stop
    stop_discovery_stub
  done
  rm -f "$STUB_LOG"
  section_done run_discovery_http_failure_round
}

run_data_tools_round
run_discovery_http_failure_round
run_etag_round
run_ancestor_claim_round
run_write_gate_round
run_instructions_round

# === M9: Blobs ===
# M9 task 4 — put_blob / get_blob (DESIGN.md D26): a PNG round-trips byte-identically with its
# Content-Type and ETag, RESTACT_MCP_MAX_BLOB_BYTES refuses an oversize file locally, the host's own
# 413 surfaces as a tool error, file-root escapes and facet paths are refused before anything
# reaches the host, get_blob never overwrites or creates directories, and with the root unset both
# tools are absent. Written BEFORE the implementation (TDD): every round below is red until it lands.
#
# The "host does not advertise binary-values" gate cannot be reproduced black-box (the reference
# host advertises the token unconditionally, ADR-0053); the unit tests in cli/src/mcp/tools.rs and
# cli/src/mcp/bridge.rs (m9_blob_tests) pin that direction against a mock host.
#
# Port/kill discipline: this suite runs its host on its OWN port and kills only by the PID lib.sh
# recorded (`stop_host`) — it deliberately has no by-pattern kill.
M9B_PORT="${M9B_PORT:-18193}"
BASE="http://127.0.0.1:$M9B_PORT"


# The host's own blob cap (ADR-0053): 1 MiB, so a 2 MiB upload is the host's 413 while the
# bridge's default 25 MiB local cap lets it through.
HOSTENV="RESTACT_BIND=127.0.0.1:$M9B_PORT"
HOST_CAP=1048576

call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
tool_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }
# the host's status for GET /act/<path>, never following anything
status_of() { curl -gs -o /dev/null -w '%{http_code}' "$BASE/act/$1"; }

# A PNG-shaped file: the real 8-byte signature, then bytes that are not valid UTF-8.
make_png() { { printf '\x89PNG\r\n\x1a\n\x00\xff\xfe'; head -c "$2" /dev/urandom; } >"$1"; }

run_roundtrip_round() {
  js_runner_or_fail || return 0
  say "M9 task 4 — a PNG round-trips byte-identically with Content-Type and ETag"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" "RESTACT_MAX_BLOB_BYTES=$HOST_CAP" || { bad "start_host failed to start"; return 0; }
  make_png "$FILE_ROOT/logo.png" 5000
  mkdir "$FILE_ROOT/dl"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=true

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("put_blob")) != null and ([.result.tools[].name] | index("get_blob")) != null
      and ((.result.tools[] | select(.name=="get_blob") | .inputSchema.properties) | has("inline") and has("overwrite"))
    ' >/dev/null 2>&1; then
    ok "with RESTACT_MCP_FILE_ROOT set, put_blob and get_blob are listed (get_blob offers inline and overwrite)"
  else
    bad "blob tools missing or incomplete in tools/list: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi

  call put_blob '{"path":"art/logo","file":"logo.png","content_type":"image/png"}'
  tool_ok && ok "put_blob uploads logo.png" || bad "put_blob failed: $BODY"

  curl -gs -D "$FILE_ROOT/h.txt" -o "$FILE_ROOT/served.png" "$BASE/act/art/logo"
  if cmp -s "$FILE_ROOT/logo.png" "$FILE_ROOT/served.png"; then
    ok "the host serves the exact bytes that were uploaded"
  else
    bad "host bytes differ from the uploaded file"
  fi
  if grep -qi '^content-type: *image/png' "$FILE_ROOT/h.txt"; then
    ok "the host stored Content-Type image/png"
  else
    bad "host Content-Type is not image/png: $(grep -i '^content-type' "$FILE_ROOT/h.txt")"
  fi
  ETAG=$(grep -i '^etag:' "$FILE_ROOT/h.txt" | sed 's/^[^:]*: *//' | tr -d '\r')
  [ -n "$ETAG" ] && ok "the host served an ETag ($ETAG)" || bad "no ETag served"

  # JSON-family types and empty files are not blob uploads: refused locally, nothing sent.
  echo '{"title":"from-file"}' >"$FILE_ROOT/settings.json"
  : >"$FILE_ROOT/empty.bin"
  for ct in application/json 'Application/JSON; charset=utf-8' text/json application/ld+json; do
    call put_blob "$(jq -nc --arg c "$ct" '{path:"art/jsonput",file:"settings.json",content_type:$c}')"
    refused_as tool 'is a JSON type' && ok "put_blob refuses content type '$ct'" || bad "put_blob accepted '$ct': $BODY"
  done
  call put_blob '{"path":"art/jsonput","file":"empty.bin","content_type":"application/octet-stream"}'
  refused_as tool 'is empty' && ok "put_blob refuses an empty file" || bad "put_blob accepted an empty file: $BODY"
  [ "$(status_of art/jsonput)" = "404" ] && ok "none of the refused uploads touched art/jsonput" || bad "art/jsonput exists on the host"

  call get_blob '{"path":"art/logo","file":"dl/copy.png"}'
  if tool_ok && cmp -s "$FILE_ROOT/logo.png" "$FILE_ROOT/dl/copy.png"; then
    ok "get_blob writes a byte-identical copy under the root"
  else
    bad "get_blob copy missing or different: $BODY"
  fi
  SIZE=$(wc -c <"$FILE_ROOT/logo.png" | tr -d ' ')
  if printf '%s' "$BODY" | jq -e --argjson n "$SIZE" --arg etag "$ETAG" '
      .result.structuredContent.bytes == $n
      and .result.structuredContent.contentType == "image/png"
      and .result.structuredContent.etag == $etag
    ' >/dev/null 2>&1; then
    ok "get_blob reports {bytes, contentType, etag} matching the host"
  else
    bad "get_blob result lacks matching bytes/contentType/etag (size=$SIZE etag=$ETAG): $BODY"
  fi

  # no overwrite without the flag, the file stays byte-identical
  head -c 64 /dev/urandom >"$FILE_ROOT/dl/keep.bin"
  cp "$FILE_ROOT/dl/keep.bin" "$FILE_ROOT/keep.orig"
  call get_blob '{"path":"art/logo","file":"dl/keep.bin"}'
  if refused_as tool 'already exists; pass overwrite' && cmp -s "$FILE_ROOT/dl/keep.bin" "$FILE_ROOT/keep.orig"; then
    ok "get_blob onto an existing file is refused and the file is untouched"
  else
    bad "get_blob overwrote (or did not refuse) an existing file: $BODY"
  fi
  call get_blob '{"path":"art/logo","file":"dl/keep.bin","overwrite":true}'
  if tool_ok && cmp -s "$FILE_ROOT/logo.png" "$FILE_ROOT/dl/keep.bin"; then
    ok "overwrite:true replaces the file"
  else
    bad "overwrite:true did not replace the file: $BODY"
  fi

  # inline: base64 for at most 64 KiB
  call get_blob '{"path":"art/logo","file":"dl/inline.png","inline":true}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -r '.result.structuredContent.base64' | base64 -d | cmp - "$FILE_ROOT/logo.png" && echo same)" = "same" ]; then
    ok "inline:true returns the bytes as base64"
  else
    bad "inline:true did not return the exact bytes as base64: $BODY"
  fi
  head -c 70000 /dev/urandom >"$FILE_ROOT/big.bin"
  call put_blob '{"path":"art/big","file":"big.bin","content_type":"application/octet-stream"}'
  tool_ok || bad "seed put_blob of a 70000-byte blob failed: $BODY"
  call get_blob '{"path":"art/big","file":"dl/big-inline.bin","inline":true}'
  if refused_as tool 'larger than the inline cap' && [ ! -e "$FILE_ROOT/dl/big-inline.bin" ]; then
    ok "inline:true above 64 KiB is refused"
  else
    bad "inline above 64 KiB must be refused: $BODY"
  fi
  call get_blob '{"path":"art/big","file":"dl/big.bin"}'
  if tool_ok && cmp -s "$FILE_ROOT/big.bin" "$FILE_ROOT/dl/big.bin"; then
    ok "the same 70000-byte blob downloads to a file"
  else
    bad "70000-byte blob did not download to a file: $BODY"
  fi

  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
  section_done run_roundtrip_round
}

run_cap_round() {
  js_runner_or_fail || return 0
  say "M9 task 4 — RESTACT_MCP_MAX_BLOB_BYTES refuses locally; the host's 413 surfaces"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" "RESTACT_MAX_BLOB_BYTES=$HOST_CAP" || { bad "start_host failed to start"; return 0; }
  head -c 500 /dev/urandom >"$FILE_ROOT/ok.bin"
  head -c 2000 /dev/urandom >"$FILE_ROOT/over.bin"
  head -c $((HOST_CAP * 2)) /dev/urandom >"$FILE_ROOT/huge.bin"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_MAX_BLOB_BYTES=1000
  call put_blob '{"path":"art/ok","file":"ok.bin","content_type":"application/octet-stream"}'
  tool_ok && ok "a file under RESTACT_MCP_MAX_BLOB_BYTES uploads" || bad "an under-cap file was refused: $BODY"
  call put_blob '{"path":"art/over","file":"over.bin","content_type":"application/octet-stream"}'
  if refused_as tool 'RESTACT_MCP_MAX_BLOB_BYTES' && printf '%s' "$BODY" | jq -e '[.. | strings] | join(" ") | test("RESTACT_MCP_MAX_BLOB_BYTES")' >/dev/null 2>&1; then
    ok "a 2000-byte file over RESTACT_MCP_MAX_BLOB_BYTES=1000 is refused, naming the knob"
  else
    bad "an over-cap file must be refused naming the knob: $BODY"
  fi
  call get_object '{"path":"art/ok"}'
  if tool_ok && printf '%s' "$BODY" | jq -e '(.result.content // []) | length > 0' >/dev/null 2>&1; then
    ok "get_object of a 500-byte object under RESTACT_MCP_MAX_BLOB_BYTES=1000 returns inline"
  else
    bad "an under-cap get_object must return inline: $BODY"
  fi
  head -c 1500 /dev/urandom >"$FILE_ROOT/mid.bin"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/octet-stream' --data-binary @"$FILE_ROOT/mid.bin" "$BASE/act/art/mid")" = "201" ] \
    || bad "seeding art/mid (1500 bytes) failed"
  call get_object '{"path":"art/mid"}'
  if refused_as tool 'RESTACT_MCP_MAX_BLOB_BYTES' && printf '%s' "$BODY" | jq -e '[.. | strings] | join(" ") | test("RESTACT_MCP_MAX_BLOB_BYTES")' >/dev/null 2>&1; then
    ok "get_object of a 1500-byte object over RESTACT_MCP_MAX_BLOB_BYTES=1000 is refused, naming the knob"
  else
    bad "an over-cap get_object must be refused naming the knob: $BODY"
  fi
  [ "$(status_of art/over)" = "404" ] && ok "the refused file never reached the host" || bad "art/over exists on the host"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT"
  call put_blob '{"path":"art/huge","file":"huge.bin","content_type":"application/octet-stream"}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.status == 413' >/dev/null 2>&1; then
    ok "a file over the HOST's blob cap (default local cap lets it through) is the host's 413 as a tool error"
  else
    bad "the host's 413 should surface as a tool error with status 413: $BODY"
  fi
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
  section_done run_cap_round
}

run_confinement_round() {
  js_runner_or_fail || return 0
  say "M9 task 4 — root escapes and facet paths are refused before anything reaches the host"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  OUTSIDE=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  make_png "$FILE_ROOT/logo.png" 200
  echo "secret" >"$OUTSIDE/secret.txt"
  mkdir "$FILE_ROOT/sub"
  ln -s "$OUTSIDE/secret.txt" "$FILE_ROOT/leak.txt"
  ln -s "$OUTSIDE" "$FILE_ROOT/portal"
  ln -s "$OUTSIDE/planted.png" "$FILE_ROOT/dangling.png"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=true

  call put_blob '{"path":"art/ok","file":"logo.png","content_type":"image/png"}'
  tool_ok && ok "control: a file inside the root uploads" || bad "control upload failed: $BODY"

  for f in "../$(basename "$OUTSIDE")/secret.txt" "sub/../../$(basename "$OUTSIDE")/secret.txt" "$OUTSIDE/secret.txt" \
           "leak.txt" "portal/secret.txt" "sub" "." "logo.png/"; do
    call put_blob "$(jq -nc --arg f "$f" '{path:"art/escape",file:$f,content_type:"text/plain"}')"
    refused_as tool "('\\.\\.' segment|is absolute|outside RESTACT_MCP_FILE_ROOT|not a regular file|names the root|names a directory)" && ok "put_blob refuses file '$f'" || bad "put_blob accepted file '$f': $BODY"
  done
  [ "$(status_of art/escape)" = "404" ] && ok "none of the refused uploads created art/escape" || bad "art/escape exists on the host"

  call get_blob '{"path":"art/ok","file":"fresh.png"}'
  tool_ok && ok "control: get_blob writes a new file in the root" || bad "control download failed: $BODY"
  for f in "../$(basename "$OUTSIDE")/x.png" "$OUTSIDE/x.png" "portal/x.png" "leak.txt" "dangling.png" "nodir/x.png" "sub/"; do
    call get_blob "$(jq -nc --arg f "$f" '{path:"art/ok",file:$f,overwrite:true}')"
    refused_as tool "('\\.\\.' segment|is absolute|symlink|does not exist|names a directory)" && ok "get_blob refuses file '$f' even with overwrite" || bad "get_blob accepted file '$f': $BODY"
  done
  if [ "$(cat "$OUTSIDE/secret.txt")" = "secret" ] && [ ! -e "$OUTSIDE/x.png" ] && [ ! -e "$OUTSIDE/planted.png" ] && [ ! -e "$FILE_ROOT/nodir" ]; then
    ok "nothing was written outside the root and no directory was created"
  else
    bad "a refused download still wrote outside the root or created a directory"
  fi

  for p in 'art/ok?meta=policy' 'art/ok#f' 'art/ok:verb' 'art/../ok' 'art/a%2Fb'; do
    call put_blob "$(jq -nc --arg p "$p" '{path:$p,file:"logo.png",content_type:"image/png"}')"
    refused_as tool 'not a plain object path|could address a different object' && ok "put_blob refuses path '$p'" || bad "put_blob accepted path '$p': $BODY"
    call get_blob "$(jq -nc --arg p "$p" '{path:$p,file:"other.png"}')"
    refused_as tool 'not a plain object path|could address a different object' && ok "get_blob refuses path '$p'" || bad "get_blob accepted path '$p': $BODY"
  done
  [ ! -e "$FILE_ROOT/other.png" ] && ok "a refused path wrote no file" || bad "other.png was written for a refused path"

  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT" "$OUTSIDE"
  section_done run_confinement_round
}

m9b_run_gating_round() {
  js_runner_or_fail || return 0
  say "M9 task 4 — gates: no root means no blob tools; data writes off means no put_blob"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '[.result.tools[].name] | (index("put_blob") == null) and (index("get_blob") == null)' >/dev/null 2>&1; then
    ok "with RESTACT_MCP_FILE_ROOT unset, put_blob and get_blob are both absent"
  else
    bad "blob tools listed with no file root: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi
  call put_blob '{"path":"art/x","file":"x.png","content_type":"image/png"}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 && ok "calling put_blob anyway is invalid_params" || bad "put_blob without a root should be -32602: $BODY"
  call get_blob '{"path":"art/x","file":"x.png"}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 && ok "calling get_blob anyway is invalid_params" || bad "get_blob without a root should be -32602: $BODY"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=false
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '[.result.tools[].name] | (index("put_blob") == null) and (index("get_blob") != null)' >/dev/null 2>&1; then
    ok "with data writes off, get_blob is listed and put_blob is not"
  else
    bad "RESTACT_MCP_ALLOW_DATA_WRITES=false should hide only put_blob: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
  section_done m9b_run_gating_round
}

run_overwrite_gate_round() {
  js_runner_or_fail || return 0
  say "#1012 — get_blob overwrite needs RESTACT_MCP_ALLOW_DATA_WRITES; a replaced file is 0600"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  # seed the blob straight on the host: put_blob is not listed with data writes off
  printf '\x89PNG\r\n\x1a\n\x00\xff\xfe' >"$FILE_ROOT/seed.png"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: image/png' --data-binary @"$FILE_ROOT/seed.png" "$BASE/act/art/seed")" = "201" ] \
    && ok "seeded art/seed on the host" || bad "could not seed art/seed on the host"
  mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=false
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | (index("get_blob") != null) and (index("put_blob") == null))
      and ((.result.tools[] | select(.name=="get_blob") | .inputSchema.properties) | has("inline") and (has("overwrite") | not))
    ' >/dev/null 2>&1; then
    ok "data writes off: get_blob is listed without an overwrite property; put_blob is not listed"
  else
    bad "data-writes-off listing wrong: $(printf '%s' "$BODY" | jq -c '[.result.tools[] | {name, props: (.inputSchema.properties // {} | keys)}] | map(select(.name|test("blob")))')"
  fi

  call get_blob '{"path":"art/seed","file":"new.png"}'
  if tool_ok && cmp -s "$FILE_ROOT/seed.png" "$FILE_ROOT/new.png"; then
    ok "data writes off: get_blob still downloads to a new file"
  else
    bad "get_blob to a new file failed with data writes off: $BODY"
  fi

  head -c 64 /dev/urandom >"$FILE_ROOT/keep.bin"
  chmod 755 "$FILE_ROOT/keep.bin"
  cp "$FILE_ROOT/keep.bin" "$FILE_ROOT/keep.orig"
  call get_blob '{"path":"art/seed","file":"keep.bin","overwrite":true}'
  if printf '%s' "$BODY" | jq -e '.error.code == -32602 and (.error.message | contains("RESTACT_MCP_ALLOW_DATA_WRITES"))' >/dev/null 2>&1; then
    ok "data writes off: overwrite:true is invalid_params naming RESTACT_MCP_ALLOW_DATA_WRITES"
  else
    bad "overwrite:true with data writes off must be -32602 naming the switch: $BODY"
  fi
  if cmp -s "$FILE_ROOT/keep.bin" "$FILE_ROOT/keep.orig" && [ "$(mode_of "$FILE_ROOT/keep.bin")" = "755" ]; then
    ok "the refused overwrite left the file byte-identical with its mode unchanged"
  else
    bad "the refused overwrite changed keep.bin (mode $(mode_of "$FILE_ROOT/keep.bin"))"
  fi
  call get_blob '{"path":"art/seed","file":"keep.bin","overwrite":false}'
  refused_as tool 'already exists; pass overwrite' && cmp -s "$FILE_ROOT/keep.bin" "$FILE_ROOT/keep.orig" \
    && ok "overwrite:false onto an existing file is refused like omitted; file untouched" \
    || bad "overwrite:false onto an existing file must be refused: $BODY"
  call get_blob '{"path":"art/seed","file":"fresh.png","overwrite":false}'
  tool_ok && cmp -s "$FILE_ROOT/seed.png" "$FILE_ROOT/fresh.png" \
    && ok "overwrite:false to a new file behaves as omitted" || bad "overwrite:false to a new file failed: $BODY"
  call put_blob '{"path":"art/nope","file":"seed.png","content_type":"image/png"}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 && ok "put_blob is refused at call time" || bad "put_blob should be -32602: $BODY"
  mcp_stop

  # switch on: overwrite replaces the file, and the replacement is 0600 (the exec bit is not kept)
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=true
  mcp_req tools/list '{}'
  printf '%s' "$BODY" | jq -e '(.result.tools[] | select(.name=="get_blob") | .inputSchema.properties) | has("overwrite")' >/dev/null 2>&1 \
    && ok "data writes on: get_blob offers overwrite" || bad "data writes on: overwrite missing from get_blob's schema"
  call get_blob '{"path":"art/seed","file":"keep.bin","overwrite":true}'
  if tool_ok && cmp -s "$FILE_ROOT/seed.png" "$FILE_ROOT/keep.bin"; then
    ok "data writes on: overwrite:true replaces the file"
  else
    bad "data writes on: overwrite:true did not replace the file: $BODY"
  fi
  [ "$(mode_of "$FILE_ROOT/keep.bin")" = "600" ] && ok "the replaced file is mode 0600" || bad "replaced file mode is $(mode_of "$FILE_ROOT/keep.bin"), want 600"
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
  section_done run_overwrite_gate_round
}

run_binary_read_round() {
  js_runner_or_fail || return 0
  say "#1171 — get_object and resources/read return a binary body byte-exact (image block / blob contents)"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || { bad "start_host failed to start"; return 0; }
  make_png "$FILE_ROOT/pic.png" 3000
  [ "$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: image/png' --data-binary @"$FILE_ROOT/pic.png" "$BASE/act/art/pic")" = "201" ] \
    && ok "seeded art/pic on the host" || bad "could not seed art/pic on the host"
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  call get_object '{"path":"art/pic"}'
  printf '%s' "$BODY" | jq -r '.result.content[0] | select(.type=="image") | .data' | base64 -d >"$FILE_ROOT/via-tool.png"
  if printf '%s' "$BODY" | jq -e '.result.isError != true and (.result.content | length) == 1 and .result.content[0].type == "image" and .result.content[0].mimeType == "image/png" and (.result._meta.etag | type) == "string"' >/dev/null 2>&1 \
    && cmp -s "$FILE_ROOT/via-tool.png" "$FILE_ROOT/pic.png"; then
    ok "get_object returns one image block whose bytes equal what was put"
  else
    bad "get_object did not return the exact PNG as an image block: $(printf '%s' "$BODY" | head -c 400)"
  fi

  mcp_req resources/read "$(jq -nc --arg u "$BASE/act/art/pic" '{uri:$u}')"
  printf '%s' "$BODY" | jq -r '.result.contents[0].blob // empty' | base64 -d >"$FILE_ROOT/via-res.png"
  if printf '%s' "$BODY" | jq -e '(.result.contents | length) == 1 and (.result.contents[0] | has("blob")) and .result.contents[0].mimeType == "image/png"' >/dev/null 2>&1 \
    && cmp -s "$FILE_ROOT/via-res.png" "$FILE_ROOT/pic.png"; then
    ok "resources/read returns a blob contents entry whose bytes equal what was put"
  else
    bad "resources/read did not return the exact PNG as a blob: $(printf '%s' "$BODY" | head -c 400)"
  fi
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
  section_done run_binary_read_round
}

run_roundtrip_round
run_cap_round
run_confinement_round
m9b_run_gating_round
run_overwrite_gate_round
run_binary_read_round
run_write_args_round

force_stop_host
MCP_SECTIONS="run_data_tools_round run_write_args_round run_discovery_http_failure_round run_etag_round run_ancestor_claim_round run_write_gate_round run_instructions_round run_roundtrip_round run_cap_round run_confinement_round m9b_run_gating_round run_overwrite_gate_round run_binary_read_round"
MCP_EXPECT_ROWS=140
summary
