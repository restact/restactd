#!/usr/bin/env bash
# M3 — the demo. The scripted equivalent of the README's motivating scenario: an agent
# is asked an aggregate question no existing tool answers, forges a small JS verb that
# reads the object data it needs, and calls it — all inside one MCP session. This suite
# asserts the story end to end against a real host: no tool for the aggregate exists yet
# -> resources/list shows the raw data -> deploy_verb -> list_changed -> the new tool
# answers correctly -> delete_verb cleans up. It composes M1 (resources) and M2 (the
# forge) rather than adding new bridge behavior — no src/ change lands with this suite
# (see the M3 task brief: single track, BLOCKED/NEEDS_CONTEXT if the bridge were
# missing something).
set -u
cd "$(dirname "$0")/.." || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. scripts/lib.sh

require_jq
require_host_bin
require_js_runner

# Port-scoped (restact#300): only a restactd listening on RESTACT_TEST_PORT; the old
# the old by-binary-path kill took out every host/bridge on the machine.
test_host_kill_port
test_host_preflight

# -- seed_library: idempotent seeder for the M3 forge-loop demo, inlined here (was the
# standalone repo's scripts/seed-demo.sh, dropped on this crate's move into the restact
# workspace at mcp/ — it also backed a human-runnable DEMO.md walkthrough that doesn't
# apply in-repo; both live on in the archived standalone restact-mcp repo's git history).
# 8 `library/book/<n>` objects, each `{title, pages}` (pages as a numeric STRING —
# REST:ACT property values are strings; the forged JS verb below does the
# `Number(...)` parse, the same idiom as every other JS verb in this repo, e.g.
# m0-bridge.sh's GREET_JS reading `body.name`). `PUT /v1/<path>` is an upsert (draft's
# data-plane semantics), so re-running this against an already-seeded host just
# rewrites the same values rather than erroring — safe to call twice per run below.
#
# Page counts are n*100 so the expected aggregate (what the forged `library:totalPages`
# verb must return) is trivial to verify by hand: 100+200+...+800 = 3600.
seed_library() {
  local books=(
    "Dune|100"
    "Neuromancer|200"
    "Snow Crash|300"
    "The Diamond Age|400"
    "Foundation|500"
    "Hyperion|600"
    "The Left Hand of Darkness|700"
    "A Fire Upon the Deep|800"
  )
  local n=0 entry title pages
  for entry in "${books[@]}"; do
    n=$((n + 1))
    title="${entry%%|*}"
    pages="${entry##*|}"
    req PUT "$BASE/v1/library/book/$n" "$(printf '{"title":"%s","pages":"%s"}' "$title" "$pages")"
    if ! is_2xx; then
      echo "seed library/book/$n failed ($RC): $BODY"
      return 1
    fi
  done
  # Verify at least one book reads back before declaring victory — a 2xx PUT doesn't by
  # itself prove the host stored what we think it did.
  req GET "$BASE/v1/library/book/1"
  if ! is_2xx || ! printf '%s' "$BODY" | grep -q '"title":"Dune"'; then
    echo "seed verification (GET library/book/1) failed ($RC): $BODY"
    return 1
  fi
  echo "seeded $n library/book/<n> objects at $BASE (total pages: 3600)"
}

# -- the forged verb's source: a pure FUNCTION reading only object data --------------
#
# Empirical finding (verified with `deploy_js` against a real host before this suite was
# written — see the M3 task report): `object.shape()`/`shape-at` children are objects
# EXACTLY ONE path segment deeper than the queried path (ADR-0033's `object_shape`,
# host/src/wasm_exec/data.rs). The seeded books live at `library/book/<n>` — two
# segments below `library` — so a verb BOUND to `library` (`obj.shape()`) sees no
# children there; it must instead reach two segments down with `obj.shapeAt("library/book")`,
# which needs no binding at "library/book" itself (`shape-at` takes an arbitrary path,
# gated the same way `GET /v1/library/book` would be — no existence requirement on the
# bound object). This keeps the route `library:totalPages` (matching the task brief's
# named tool `library__totalPages`) rather than forcing the object arg to
# `library/book`. `obj.getAt(path, "pages")` then reads each book's `pages` property
# (ADR-0033 cross-object read, gated by that object's own read ACL, runs-as-caller).
#
# No `calls` declaration is needed for any of this: `calls` gates the COMPOSE call
# graph (`compose(verb, input)`), not the `object` data capability. Deploying via
# `POST /v1/modules` with no `object=deny` query param (which `deploy_verb`'s bridge
# args have no way to send — see src/host.rs's post_module) grants the object data
# capability by default (host/src/management.rs: `grant_data = p.object.as_deref() !=
# Some("deny")`), so the anonymous caller this suite runs as can read the seeded books
# through the forged verb with no JWT and no extra deploy_verb argument.
TOTAL_PAGES_JS='function invoke(input) {
  var kids = obj.shapeAt("library/book").children;
  var total = 0;
  for (var i = 0; i < kids.length; i++) {
    var pages = obj.getAt(kids[i], "pages");
    if (pages !== undefined && pages !== null) {
      total += Number(pages) || 0;
    }
  }
  return { totalPages: total, books: kids.length };
}'

run_forge_loop_demo() {
  say "M3 — the forge loop: no tool for the aggregate -> deploy -> list_changed -> call -> delete"

  start_host || exit 1

  # -- seed the library (seed_library, above) -----------------------------------------
  seed_library || { echo "seed_library failed"; exit 1; }
  req GET "$BASE/v1/library/book/1"
  if is_2xx && printf '%s' "$BODY" | jq -e '.title == "Dune" and .pages == "100"' >/dev/null 2>&1; then
    ok "seed_library: library/book/1 reads back {title: Dune, pages: 100}"
  else
    bad "seed precondition failed ($RC): $BODY"
  fi

  # -- idempotency: re-run seed_library a SECOND time, right now, while THIS host is
  # still up and already holds the 8 books just seeded above -------------------------
  #
  # WHY this assert exists: seed_library must be re-runnable without error against an
  # already-seeded host (PUT's upsert semantics). But every suite round here goes
  # through start_host, which hands out a FRESH mktemp data dir every time — so running
  # this suite (or `make ci`) twice back to back never actually re-seeds a populated
  # host; each round seeds a virgin one. That made an earlier "verified by running make
  # ci twice" claim an inference from PUT semantics, not an observation of the real
  # thing. This is the one place in the repo where the host is genuinely already-seeded
  # when seed_library runs again — so re-seed it for real and check nothing moved:
  # second run exits 0, AND the host still has exactly the 8 expected library/book
  # objects (GET /v1 collection listing, ADR-0028) with book-1's value unchanged.
  local second_book1_ok=false
  if seed_library; then
    req GET "$BASE/v1/library/book/1"
    if is_2xx && printf '%s' "$BODY" | jq -e '.title == "Dune" and .pages == "100"' >/dev/null 2>&1; then
      second_book1_ok=true
    fi
  fi
  req GET "$BASE/v1"
  local expected_objects
  expected_objects=$(jq -nc '[1,2,3,4,5,6,7,8] | map({path: "library/book/\(.)", properties: 2})')
  if [ "$second_book1_ok" = true ] && is_2xx \
      && [ "$(printf '%s' "$BODY" | jq -c '.objects | sort_by(.path)' 2>/dev/null)" = "$expected_objects" ]; then
    ok "seed_library re-run against an already-seeded host: exits 0, library/book/1 unchanged, still exactly the 8 seeded library/book/<n> objects"
  else
    bad "seed_library re-run idempotency check failed (book1 unchanged=$second_book1_ok, GET /v1: $BODY)"
  fi

  # One coproc session spans the whole loop — the point of the demo is a SINGLE agent
  # session noticing the gap, forging the fix, and using it, same as m2-forge.sh's
  # deploy/list_changed/call sequence.
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  # -- the gap: no tool answers the aggregate question yet -----------------------------
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      [.result.tools[].name] | index("library__totalPages") == null
    ' >/dev/null 2>&1; then
    ok "tools/list: no library__totalPages tool yet (the gap the agent is about to fill)"
  else
    bad "tools/list should have no library__totalPages before deploy ($BODY)"
  fi

  # -- the raw data the forged verb will read is visible as MCP resources -------------
  mcp_req resources/list '{}'
  local expected
  expected=$(jq -nc --arg base "$BASE" '
    [1,2,3,4,5,6,7,8]
    | map({uri: "\($base)/v1/library/book/\(.)", name: "library/book/\(.)", mimeType: "application/json"})
    | sort_by(.uri)')
  # M5 adds a bridge-defined `restact-mcp:guide/authoring` resource, listed alongside every
  # host's objects on the first page (DESIGN.md M5, D6) — filter it out so this exact-list
  # assert stays a check on the 8 seeded HOST objects specifically, not a claim that the guide
  # doesn't exist. `startswith("restact-mcp:")` safely discriminates it from a host object's uri,
  # which is always an http(s) URL under $BASE (M1's "the URI is the object's real URL" design)
  # and never the bridge's own `restact-mcp:` scheme.
  if [ -z "$MCP_ERR" ] && [ "$(printf '%s' "$BODY" | jq -c '
      [.result.resources[]? | select(.uri | startswith("restact-mcp:") | not) | {uri, name, mimeType}]
      | sort_by(.uri)' 2>/dev/null)" = "$expected" ]; then
    ok "resources/list: exactly the 8 seeded library/book/<n> resources"
  else
    bad "resources/list mismatch ($BODY)"
  fi

  # -- deploy_verb: forge library:totalPages, an object-reads-only JS function --------
  mcp_req tools/call "$(jq -nc --arg src "$TOTAL_PAGES_JS" \
    '{name:"deploy_verb", arguments:{object:"library", verb:"totalPages", kind:"function", source:$src, wall_ms:30000}}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1 \
      && printf '%s' "$BODY" | grep -q "library:totalPages" && printf '%s' "$BODY" | grep -q "library__totalPages"; then
    ok "deploy_verb library:totalPages: success, result names the route and the new tool library__totalPages"
  else
    bad "deploy_verb library:totalPages ($BODY)"
  fi

  # -- list_changed observed on the SAME session, no client polling required ----------
  if mcp_wait_notification notifications/tools/list_changed; then
    ok "notifications/tools/list_changed observed on the same session after deploy_verb"
  else
    bad "no list_changed notification after deploy_verb"
  fi

  # -- the forged tool is now in the palette ------------------------------------------
  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("library__totalPages") != null' >/dev/null 2>&1; then
    ok "library__totalPages appears in tools/list after deploy"
  else
    bad "library__totalPages missing from tools/list after deploy ($BODY)"
  fi

  # -- one call answers the aggregate question — the exact sum, since the seeder
  # controls the data: 100+200+...+800 = 3600 over the 8 seeded books -----------------
  mcp_req tools/call '{"name":"library__totalPages","arguments":{}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '
      .result.isError != true
      and (.result.structuredContent.totalPages == 3600)
      and (.result.structuredContent.books == 8)
    ' >/dev/null 2>&1; then
    ok "tools/call library__totalPages: totalPages == 3600 over the 8 seeded books"
  else
    bad "tools/call library__totalPages ($BODY)"
  fi

  # -- delete_verb cleans up ------------------------------------------------------------
  # shellcheck disable=SC2034  # NOTIFS: cleared so the delete's own list_changed below
  # can't spuriously match one already queued from the deploy round (same rationale as
  # m2-forge.sh's identical clear before its delete_verb call).
  NOTIFS=()
  mcp_req tools/call '{"name":"delete_verb","arguments":{"object":"library","verb":"totalPages"}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true' >/dev/null 2>&1; then
    ok "delete_verb library:totalPages: success"
  else
    bad "delete_verb library:totalPages ($BODY)"
  fi

  if mcp_wait_notification notifications/tools/list_changed; then
    ok "notifications/tools/list_changed observed on the same session after delete_verb"
  else
    bad "no list_changed notification after delete_verb"
  fi

  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("library__totalPages") == null' >/dev/null 2>&1; then
    ok "library__totalPages gone from tools/list after delete_verb"
  else
    bad "library__totalPages still in tools/list after delete ($BODY)"
  fi

  mcp_stop
  stop_host
}

run_forge_loop_demo

summary
