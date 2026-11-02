#!/usr/bin/env bash
# M7 — data-plane built-in tools (list_objects/get_object/put_object/delete_object) + the
# spec-first server instructions. Demo feedback motivating this milestone: agents using the
# bundled MCP bridge were curling the host's data plane directly and never reading the OpenAPI
# spec resource, because the bridge exposed no data-plane tools of its own and nothing steered a
# cold-start agent to the spec. This suite deploys no JS verbs, so (like m1-resources.sh) it does
# NOT require the js-runner.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin

# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT; the old
# the old by-binary-path kill took out every host/bridge on the machine.
test_host_kill_port
test_host_preflight

run_data_tools_round() {
  say "M7 — list_objects/get_object/put_object/delete_object: tools/list shape, round-trip, prefix, delete"

  start_host || exit 1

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

  # A prefix the host refuses surfaces as a tool error that does not echo the prefix.
  for refused in "/x/" "a//"; do
    mcp_req tools/call "$(jq -nc --arg p "$refused" '{name:"list_objects", arguments:{prefix:$p}}')"
    if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg p "$refused" '
        .result.isError == true and ((.result | tojson | contains($p)) | not)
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

  mcp_stop
  stop_host
}

run_write_gate_round() {
  say "M7 — RESTACT_MCP_ALLOW_DATA_WRITES=0: put_object/delete_object hidden and rejected, reads still work"

  start_host || exit 1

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
}

run_instructions_round() {
  say "M7 — initialize instructions are spec-first: name the spec resource and list_objects"

  start_host || exit 1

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
}

run_ancestor_claim_round() {
  say "M7 — put_object above another principal's object: a tool error carrying the 409 ancestor-claim refusal"
  local ALICE_AG BOB_AG
  ALICE_AG=$(mint '{"sub":"alice","exp":9999999999}')
  BOB_AG=$(mint '{"sub":"bob","exp":9999999999}')

  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1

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
}

run_etag_round() {
  say "M7 / restact#201 — get_object returns the ETag that put_object's if_match needs"

  start_host || exit 1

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
  host_body=$(curl -s -D "$hdrs" "$BASE/v1/etag/doc")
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

  mcp_stop
  stop_host
}

run_data_tools_round
run_etag_round
run_ancestor_claim_round
run_write_gate_round
run_instructions_round

summary
