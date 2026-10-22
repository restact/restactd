#!/usr/bin/env bash
# M1 — objects as MCP resources. Host `GET /v1` (feature `object-listing`) -> MCP
# `resources/list`; host `GET /v1/<obj>` (feature `data-plane`) -> MCP `resources/read`, with the
# object's real URL as the resource URI (query string, including `$`-field reads like
# `?meta=policy`, passed through verbatim). M1 deploys no JS verbs, so unlike m0-bridge.sh this
# suite does NOT call require_js_runner: verified empirically (see below) that the reference host
# boots and answers /healthz fine with RESTACT_JS_RUNNER_WASM unset/pointing nowhere, as long as
# nothing tries to deploy a JS verb — the wasm is only needed at deploy time. start_host always
# passes RESTACT_JS_RUNNER_WASM regardless (lib.sh), so this is a documented non-dependency, not a
# workaround.
set -u
cd "$(dirname "$0")/.." || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. scripts/lib.sh

require_jq
require_host_bin

# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT; the old
# the old by-binary-path kill took out every host/bridge on the machine.
test_host_kill_port
test_host_preflight

WIZ_JWT=$(mint '{"sub":"wiz","exp":9999999999}')

run_anonymous_round() {
  say "M1 — anonymous host: object-listing, paging, data-plane read, \$-field pass-through, errors"

  start_host || exit 1

  # -- seed 3 objects via curl (precondition, not an assert — verified with a direct GET below) --
  local n
  for n in 1 2 3; do
    req PUT "$BASE/v1/library/book/$n" "{\"title\":\"Book $n\",\"pages\":\"$((n * 100))\"}"
    if [ "$RC" != 204 ]; then
      echo "seed library/book/$n failed ($RC): $BODY"
      exit 1
    fi
  done
  req GET "$BASE/v1/library/book/1"
  if ! is_2xx || ! printf '%s' "$BODY" | jq -e '.title == "Book 1"' >/dev/null 2>&1; then
    echo "seed verification (GET library/book/1) failed ($RC): $BODY"
    exit 1
  fi

  # -- resources/list: exactly the 3 seeded book resources ---------------------------------------

  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  mcp_req resources/list '{}'
  local expected actual
  expected=$(jq -nc --arg base "$BASE" '
    [1,2,3]
    | map({uri: "\($base)/v1/library/book/\(.)", name: "library/book/\(.)", mimeType: "application/json"})
    | sort_by(.uri)')
  # M5 adds a bridge-defined `restact-mcp:guide/authoring` resource, listed alongside every
  # host's objects on the first page (DESIGN.md M5, D6) — filter it out of every exact-count/
  # exact-list pipeline below so these M1 asserts stay a check on the 3 seeded HOST objects
  # specifically, not a claim that the guide doesn't exist. `startswith("restact-mcp:")` safely
  # discriminates it from a host object's uri, which is always an http(s) URL under $BASE (M1's
  # "the URI is the object's real URL" design) and never the bridge's own `restact-mcp:` scheme.
  actual=$(printf '%s' "$BODY" | jq -c '
    [.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | {uri, name, mimeType}]
    | sort_by(.uri)' 2>/dev/null)
  if [ -z "$MCP_ERR" ] && [ "$actual" = "$expected" ]; then
    ok "resources/list: exactly the 3 book resources (uri, name=path, mimeType=application/json)"
  else
    bad "resources/list shape mismatch: got $actual want $expected ($BODY)"
  fi

  # -- paging: RESTACT_MCP_PAGE_SIZE=2 exercises host pageSize/nextPageToken <-> MCP cursor/nextCursor

  mcp_stop
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_PAGE_SIZE=2

  mcp_req resources/list '{}'
  local page1_count page1_cursor page1_uris
  # Same M5-guide filter as above, applied before counting: whether or not the guide happens to
  # occupy a pagination slot on this particular page is a bridge-internal detail this M1 suite
  # doesn't pin — filtering first keeps "2 HOST resources on page 1" true regardless.
  page1_count=$(printf '%s' "$BODY" | jq '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not)] | length' 2>/dev/null)
  page1_cursor=$(printf '%s' "$BODY" | jq -r '.result.nextCursor // empty' 2>/dev/null)
  page1_uris=$(printf '%s' "$BODY" | jq -c '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | .uri] | sort' 2>/dev/null)
  if [ -z "$MCP_ERR" ] && [ "$page1_count" = "2" ] && [ -n "$page1_cursor" ]; then
    ok "resources/list page 1 (RESTACT_MCP_PAGE_SIZE=2): 2 resources + non-empty nextCursor"
  else
    bad "resources/list page 1 (count=${page1_count:-<none>} cursor=${page1_cursor:-<none>}): $BODY"
  fi

  mcp_req resources/list "$(jq -nc --arg c "$page1_cursor" '{cursor: $c}')"
  local page2_count page2_cursor page2_uris
  page2_count=$(printf '%s' "$BODY" | jq '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not)] | length' 2>/dev/null)
  page2_cursor=$(printf '%s' "$BODY" | jq -r '.result.nextCursor // empty' 2>/dev/null)
  page2_uris=$(printf '%s' "$BODY" | jq -c '[.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | .uri] | sort' 2>/dev/null)
  if [ -z "$MCP_ERR" ] && [ "$page2_count" = "1" ] && [ -z "$page2_cursor" ]; then
    ok "resources/list page 2 (cursor=<page 1's nextCursor>): remaining 1 resource, no nextCursor"
  else
    bad "resources/list page 2 (count=${page2_count:-<none>} cursor=${page2_cursor:-<none>}): $BODY"
  fi

  local expected_all combined
  expected_all=$(jq -nc --arg base "$BASE" '[1,2,3] | map("\($base)/v1/library/book/\(.)") | sort')
  combined=$(jq -nc --argjson a "${page1_uris:-[]}" --argjson b "${page2_uris:-[]}" '($a + $b) | sort')
  if [ "$combined" = "$expected_all" ]; then
    ok "union of both pages = the 3 seeded paths, no duplicates"
  else
    bad "paging union mismatch: got $combined want $expected_all"
  fi

  # -- resources/read: JSON body round-trips ------------------------------------------------------

  mcp_req resources/read "$(jq -nc --arg uri "$BASE/v1/library/book/1" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.contents[0].mimeType == "application/json")
      and ((.result.contents[0].text | fromjson).title == "Book 1")
    ' >/dev/null 2>&1; then
    ok "resources/read library/book/1: mimeType application/json, .title round-trips"
  else
    bad "resources/read library/book/1 ($BODY)"
  fi

  # -- $-field query pass-through: ?meta=policy ----------------------------------------------------
  #
  # Empirical finding (delegated in the brief): the anonymous caller CAN read its own object's
  # policy metadata here — `?meta=policy` is gated on "manage authority" (the object's `write`
  # policy, http-api.md / ADR-0034), and first-writer-owns (ADR-0023) made this anonymous session
  # the object's owner, so it has that authority transparently under the anonymous-open default.
  # No JWT is needed for this assertion. Also: the response key is plain `owner`, NOT `$owner` —
  # ADR-0034 says "`?meta=policy` already echoes `owner`" and the live host confirms it
  # (`{"delete":[...],"owner":"anonymous","read":[...],"write":[...]}`); `$owner` is only the
  # write-side member name; since ADR-0111 a `PUT` may only restate the current owner there, and it is not the read-back key.
  mcp_req resources/read "$(jq -nc --arg uri "$BASE/v1/library/book/1?meta=policy" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      (.result.contents[0].mimeType == "application/json")
      and ((.result.contents[0].text | fromjson) | has("owner"))
    ' >/dev/null 2>&1; then
    ok "\$-field pass-through: ?meta=policy read has an owner key (anonymous reads its own object's policy)"
  else
    bad "resources/read ?meta=policy pass-through ($BODY)"
  fi

  # -- missing object -> JSON-RPC resource-not-found (-32002) --------------------------------------

  mcp_req resources/read "$(jq -nc --arg uri "$BASE/v1/library/book/999" '{uri: $uri}')"
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32002' >/dev/null 2>&1 \
      && printf '%s' "$MCP_ERR" | jq -r '.message' | grep -qiE '404|not.?found'; then
    ok "resources/read of a missing object: JSON-RPC -32002, message mentions 404/not-found"
  else
    bad "resources/read missing object ($BODY)"
  fi

  # -- foreign URI -> JSON-RPC invalid params (-32602) ---------------------------------------------

  mcp_req resources/read '{"uri":"http://evil.example/v1/library/book/1"}'
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32602' >/dev/null 2>&1; then
    ok "resources/read of a foreign-host URI: JSON-RPC -32602 invalid params"
  else
    bad "resources/read foreign URI ($BODY)"
  fi

  mcp_stop
  stop_host
}

run_auth_round() {
  say "M1 — JWT host: owner reads a read-restricted object; anonymous read is denied; bridge stays up"

  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1

  # -- seed as wiz, then restrict the object's read policy to owner-only (precondition) -----------
  req PUT "$BASE/v1/vault/secret" '{"title":"classified"}' "$WIZ_JWT"
  if [ "$RC" != 204 ]; then
    echo "seed vault/secret as wiz failed ($RC): $BODY"
    exit 1
  fi
  # Default object policy is read:public (http-api.md ADR-0023/0031) — even under
  # RESTACT_JWT_SECRET, an anonymous caller can read an object it didn't write. Restrict read to
  # the owner so the anonymous round below actually exercises a denied read rather than the
  # anonymous-open default quietly admitting it.
  # The '$policy' below is a literal JSON member name, not a shell variable to expand.
  # shellcheck disable=SC2016
  req PUT "$BASE/v1/vault/secret" '{"$policy":{"read":["owner"]}}' "$WIZ_JWT"
  if ! is_2xx; then
    echo "restrict vault/secret read policy failed ($RC): $BODY"
    exit 1
  fi

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$WIZ_JWT"

  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg uri "$BASE/v1/vault/secret" \
      '[.result.resources[]?.uri] | index($uri) != null' >/dev/null 2>&1; then
    ok "resources/list as wiz (owner bearer) shows the read-restricted object"
  else
    bad "resources/list as wiz ($BODY)"
  fi

  mcp_req resources/read "$(jq -nc --arg uri "$BASE/v1/vault/secret" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e \
      '(.result.contents[0].text | fromjson).title == "classified"' >/dev/null 2>&1; then
    ok "resources/read as wiz (owner bearer) succeeds"
  else
    bad "resources/read as wiz ($BODY)"
  fi
  mcp_stop

  # Anonymous against the SAME now-read-restricted URI on the JWT host.
  #
  # Empirical + spec finding (this deviates from a plain-401 assumption, verified against both the
  # live host and the protocol draft): a REST:ACT object-level read denial is NOT surfaced as
  # 401/403 at all. draft-byrd-restact-protocol-00.md's `$policy` member definition is explicit —
  # "`read` gates retrieval (a denied read behaves as not-found)" — and the reference host's GET
  # data-plane handler (`host/src/data_plane.rs`) has no 401/403 branch: `object_get`/
  # `object_get_repr` (host/src/executors.rs) return the SAME `None` for "absent" and "read-denied",
  # by design, so existence isn't leaked to a caller who can't read. So the bridge maps this through
  # the identical resource-not-found (-32002) path as the missing-object assertion above, not a
  # distinct unauthorized error. What this assertion actually protects: the bridge turns an
  # authorization-shaped denial into a clean protocol error and stays alive, not that data-plane
  # reads get their own auth-error channel (they don't, by spec).
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req resources/read "$(jq -nc --arg uri "$BASE/v1/vault/secret" '{uri: $uri}')"
  if printf '%s' "$MCP_ERR" | jq -e '.code == -32002' >/dev/null 2>&1; then
    ok "resources/read anonymous on a read-restricted object -> JSON-RPC resource-not-found (host masks a denied read as absent, per spec)"
  else
    bad "resources/read anonymous on read-restricted object should error ($BODY)"
  fi

  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ]; then
    ok "bridge still answers resources/list after the denied read (stays alive)"
  else
    bad "resources/list after denial ($BODY)"
  fi

  mcp_stop
  stop_host
}

run_anonymous_round
run_auth_round

summary
