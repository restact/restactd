#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
. "$(dirname "${BASH_SOURCE[0]}")/lib/pg-db.sh"
# Verb-tier object query (ADR-0071) — the `object.query` capability method and its
# `obj.query(opts)` JavaScript binding.
#
# The host has owned an ordered, prefix-scoped, ACL-filtered, cursor-paginated object
# query since ADR-0053 (`Executor::query_objects`), but only the HTTP plane (`GET /act`)
# and native verbs could reach it — an uploaded verb rendering a collection paid one
# `get-at` crossing per row per column. ADR-0071 exposes the SAME primitive to the verb
# tier behind the `verb-object-query` feature token. This black-box suite starts its own
# host and asserts:
#   (1) discovery advertises `verb-object-query`, distinctly from the pre-existing
#       HTTP-plane `object-query` token (ADR-0038) which stays advertised;
#   (2) a FUNCTION verb may call it (it is a pure read — view verbs are the point) and
#       gets each row's path + caller-readable property map in one crossing, with the
#       reserved `$`-namespace attributes never exposed;
#   (3) ordering (`orderBy` + `descending`) and the equality `predicate` push down;
#   (4) keyset pagination: a chunked walk threading `page.cursor` visits every row
#       exactly once and terminates with `cursor === null`;
#   (5) the per-call LIMIT CAP is enforced by the host — `limit: 0` and an absurd limit
#       both yield exactly the cap plus a continuation cursor, so a guest can never
#       materialize an unbounded result set inside its 24 MiB script heap;
#   (6) ACL parity under HS256 auth: a non-owner's query over an owner-only tree returns
#       nothing, the owner's identical query returns the rows, and a predicate on a
#       read-denied property is no information-leak oracle;
#   (7) the same matrix under process isolation (the capability runs in the worker,
#       which re-opens the same store);
#   (8) the cursor is SEALED (restact#291, ADR-0071 A1): `cursor.orderValue` is an
#       opaque base64url token and `cursor.path` is always "", so a page cursor never
#       names a row the caller may not read. A cursor the host did not issue for this
#       exact query and caller (forged, a path set, empty, from another query or
#       direction) fails the invocation 422 `invalid-input`; threading a real cursor
#       across two invocations continues the walk (under isolation these are two worker
#       processes, so this proves the workers agree on the key); a parent composing a
#       child that sends a forged cursor may catch `invalid-input`; a verb without the
#       `object` grant still gets an empty page, never 422;
#   (9) the cursor is bound to the CALLER: alice's cursor is refused for bob, a
#       `runs_as=owner` verb seals under the owner and accepts it back only from the
#       same runs-as principal;
#  (10) the isolation worker only LOADS the page-token key: with the key file removed
#       under a running host a worker invocation fails (5xx) and creates nothing, the
#       server (which holds the key in memory) still serves `GET /act` pages, and a
#       restart over the same data dir re-creates the file (32 bytes, mode 600);
#  (11) the `GET /act` `nextPageToken` is sealed the same way: URL-safe, not an object
#       path, a client-built `pageToken` is `400 invalid-input`, and alice's token is
#       refused for bob (restact#380);
#  (12) `GET /act?prefix=` (feature `object-listing-prefix`, restact#456): the listing narrows to
#       the subtree (`lp/a/` is not `lp/ab/`), a prefix that is not empty-or-ending-in-`/` or
#       that no object path can begin with is `400 invalid-input`, a page token is bound to
#       its prefix, and under auth the prefix never widens what bob may read; both backends.
#  (13) typed property values (ADR-0136 D4, #816): query rows carry typed `properties` and a typed
#       `order-value`, mixed-type ordering follows the rank strings/absent < numbers < booleans <
#       arrays < objects (numbers numerically, so 9 < 10), a stored string "10" stays a string, and
#       a keyset walk across the ranks visits every row once; through the Rust probe component and
#       the JS tier, both backends.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
# RESTACT_DATABASE_URL (an admin URL on a PostgreSQL server) turns on the PostgreSQL leg at the end. It is taken
# out of the environment so every other host start stays on its data directory. RESTACT_QUERY_TEST_ONLY_PG=1 runs
# that leg alone. Both refusals come before the run directory exists, so they leave nothing behind.
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"; PG_PREFIX=qpg; unset RESTACT_DATABASE_URL
if [ -z "$PG_ADMIN_URL" ] && [ -n "${RESTACT_TEST_REQUIRE_PG:-}${RESTACT_QUERY_TEST_ONLY_PG:-}" ]; then
  echo "RESTACT_TEST_REQUIRE_PG or RESTACT_QUERY_TEST_ONLY_PG is set but RESTACT_DATABASE_URL is not"; exit 2
fi
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init query; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
# Must match `MAX_VERB_QUERY_LIMIT` in host/src/wasm_exec/data.rs (itself the HTTP
# plane's `object_list::MAX_PAGE_SIZE`) — the cap this suite proves is enforced.
CAP=1000

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   {
  local rc=$?; stop_host
  pg_drop_db
  [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"
}
trap cleanup EXIT

start_host() {
  stop_host
  if [ -z "${KEEP_DATA:-}" ]; then
    [ -n "$DATA" ] && rm -rf "$DATA"
    DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-query.XXXXXX")"
  fi
  # ADR-0113: an authenticated host defaults to strict; this script's fixtures deploy onto absent objects, so pin implicit (measured: 409 on every deploy otherwise)
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# ---- the verbs under test ---------------------------------------------------
#
# A FUNCTION verb (kind=function): `obj.query` is a pure read, so unlike set-at/
# set-at-if it is not refused by the function-purity rule. Input is the raw options
# object, so one deployed verb drives the whole option matrix from the test.
Q_ONE='function invoke(i){ return JSON.stringify(obj.query(i ? JSON.parse(i) : {})); }'
# Just the shape of a page: row count + whether a continuation cursor came back.
Q_SHAPE='function invoke(i){ var p=obj.query(i ? JSON.parse(i) : {}); return JSON.stringify({n:p.objects.length, more:p.cursor!==null}); }'
# The chunked-read pattern the binding exists for: walk the whole prefix in pages of
# `limit`, threading the opaque cursor, and report count/uniqueness/first/last.
Q_WALK='function invoke(i){ var o=JSON.parse(i); var cur=null, all=[], guard=0;
  do { var p=obj.query({prefix:o.prefix, orderBy:o.orderBy, descending:!!o.descending, predicate:o.predicate, limit:o.limit, cursor:cur});
       for (var k=0;k<p.objects.length;k++) all.push(p.objects[k].path);
       cur=p.cursor; guard++; } while (cur && guard<500);
  var uniq={}; var n=0; for (var j=0;j<all.length;j++){ if(!uniq[all[j]]){uniq[all[j]]=1;n++;} }
  return JSON.stringify({n:all.length, uniq:n, pages:guard, first:all[0], last:all[all.length-1]}); }'

# GET a function verb with a JSON input document (feature `query-input`).
q() { local verb="$1" input="$2"; shift 2; curl -gs -G --data-urlencode "input=$input" "$@" "$B/act/$verb"; }
# The paths, and the orderValues, of a page in the order it lists them (comma-joined, one entry per row).
paths_of() { grep -o '"path":"[^"]*"' | sed 's/^"path":"//; s/"$//' | paste -sd, -; }
orderrows_of() { grep -o '"orderValue":"[^"]*"' | sed 's/^"orderValue":"//; s/"$//' | paste -sd, -; }
qbody() { local d="$1" w="$2" verb="$3" input="$4"; shift 4; local g; g="$(q "$verb" "$input" "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
qnbody() { local d="$1" w="$2" verb="$3" input="$4"; shift 4; local g; g="$(q "$verb" "$input" "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

# querySelect (feature verb-object-query-select) takes query's options and a list of names: each page is held against
# query's for the same options, so only the carried properties may differ. Rank order differs from path order.
Q_SEL='function invoke(i){ return JSON.stringify(obj.querySelect(JSON.parse(i))); }'
# sel_page: the rows of a page and whether it continues. sel_keep NAMES: the same, each row cut down to NAMES.
sel_page() { jq -cS '{objects, more: (.cursor != null)}'; }
sel_keep() { jq -cS --argjson k "$1" '{objects: [.objects[] | .properties |= with_entries(select(.key as $n | $k | index($n)))], more: (.cursor != null)}'; }
# sel_same DESC OPTIONS NAMES: query_select with OPTIONS and NAMES is query with OPTIONS, cut down to NAMES.
sel_same() {
  local d="$1" opts="$2" names="$3" full got want
  full="$(q q:selbase "$opts")"
  want="$(printf '%s' "$full" | sel_keep "$names" 2>/dev/null)"
  got="$(q q:sel "$(jq -c --argjson k "$names" '. + {properties: $k}' <<<"$opts")")"
  if [ -n "$want" ] && [ "$(printf '%s' "$got" | sel_page 2>/dev/null)" = "$want" ]; then ok "$d"; else bad "$d - wanted '$want', got '$got'"; fi
}

select_leg() { # select_leg <mode>
  local m="$1" i row all got first next full cur
  say "[$m] querySelect: query with a list of property names"
  body "[$m] discovery advertises verb-object-query-select" '"verb-object-query-select"' "$B/.well-known/restact"
  code "[$m] deploy q:selbase" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/act/modules?verb=q:selbase&kind=function&lang=text/javascript&$WALL"
  code "[$m] deploy q:sel" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_SEL" "$B/act/modules?verb=q:sel&kind=function&lang=text/javascript&$WALL"
  i=0
  for row in 'c g' 'e h' 'a g' 'd g' 'b h'; do
    i=$((i+1))
    code "[$m] seed sel/$i" 201 -X PUT -H 'Content-Type: application/json' --data "{\"rk\":\"${row% *}\",\"grp\":\"${row#* }\",\"name\":\"n$i\",\"extra\":\"x$i\"}" "$B/act/sel/$i"
  done
  all='{"prefix":"sel/","limit":50}'
  qbody "[$m] control: query carries every property" '"extra":"x1"' q:selbase "$all"
  sel_same "[$m] querySelect: prefix and one name" "$all" '["name"]'
  sel_same "[$m] querySelect: two names" "$all" '["name","extra"]'
  sel_same "[$m] querySelect: orderBy a name not selected" '{"prefix":"sel/","orderBy":"rk","limit":50}' '["name"]'
  sel_same "[$m] querySelect: descending" '{"prefix":"sel/","orderBy":"rk","descending":true,"limit":50}' '["name"]'
  sel_same "[$m] querySelect: predicate on a name not selected" '{"prefix":"sel/","predicate":{"key":"grp","value":"g"},"limit":50}' '["name"]'
  sel_same "[$m] querySelect: limit" '{"prefix":"sel/","orderBy":"rk","limit":2}' '["name"]'
  got="$(q q:sel '{"prefix":"sel/","properties":["name"],"orderBy":"rk","descending":true,"predicate":{"key":"grp","value":"g"},"limit":2}' | jq -r '[.objects[].path] | join(",")' 2>/dev/null)"
  [ "$got" = "sel/4,sel/1" ] && ok "[$m] querySelect: every option at once" || bad "[$m] querySelect: every option at once - got '$got'"
  sel_same "[$m] querySelect: a name that is set nowhere is left out" "$all" '["name","nosuch"]'
  sel_same "[$m] querySelect: the empty list selects nothing" '{"prefix":"sel/","orderBy":"rk","limit":50}' '[]'
  got="$(q q:sel '{"prefix":"sel/","properties":[],"limit":50}' | jq -c '[.objects[].properties] | unique' 2>/dev/null)"
  [ "$got" = '[{}]' ] && ok "[$m] querySelect: each row of the empty list has no property" || bad "[$m] querySelect: the empty list - got '$got'"

  # A row holds each stored property as its own, whatever its name; `constructor` is the control.
  code "[$m] seed own/1" 201 -X PUT -H 'Content-Type: application/json' --data '{"__proto__":"text","constructor":"c"}' "$B/act/own/1"
  code "[$m] seed own/2" 201 -X PUT -H 'Content-Type: application/json' --data '{"__proto__":{"x":1},"constructor":"c"}' "$B/act/own/2"
  for row in q:selbase q:sel; do
    names=''; [ "$row" = q:sel ] && names='"properties":["__proto__","constructor"],'
    got="$(q "$row" "{\"prefix\":\"own/\",$names\"limit\":50}" | jq -cS '[.objects[].properties]' 2>/dev/null)"
    [ "$got" = '[{"__proto__":"text","constructor":"c"},{"__proto__":{"x":1},"constructor":"c"}]' ] && ok "[$m] $row: a row holds every stored property" || bad "[$m] $row: a row holds every stored property - got '$got'"
  done

  first="$(q q:sel '{"prefix":"sel/","properties":["name"],"orderBy":"rk","limit":2}')"
  cur="$(printf '%s' "$first" | jq -c .cursor 2>/dev/null)"
  next="$(q q:sel "{\"prefix\":\"sel/\",\"properties\":[\"grp\"],\"orderBy\":\"rk\",\"limit\":2,\"cursor\":${cur:-null}}")"
  full="$(q q:selbase "{\"prefix\":\"sel/\",\"orderBy\":\"rk\",\"limit\":2,\"cursor\":$(q q:selbase '{"prefix":"sel/","orderBy":"rk","limit":2}' | jq -c .cursor 2>/dev/null)}" | sel_keep '["grp"]' 2>/dev/null)"
  if [ -n "$full" ] && [ "$cur" != null ] && [ "$(printf '%s' "$next" | sel_page 2>/dev/null)" = "$full" ]; then
    ok "[$m] querySelect: the cursor continues, with another selection"
  else
    bad "[$m] querySelect: the next page - wanted '$full', got '$next'"
  fi

  qbody "[$m] querySelect without properties is invalid-input" 'invalid-input' q:sel '{"prefix":"sel/"}'
  qbody "[$m] querySelect with a string for properties is invalid-input" 'invalid-input' q:sel '{"prefix":"sel/","properties":"name"}'
  qbody "[$m] querySelect with a number among the names is invalid-input" 'invalid-input' q:sel '{"prefix":"sel/","properties":["name",1]}'
  qbody "[$m] querySelect with more than 1024 names is invalid-input" 'invalid-input' q:sel "$(jq -cn '{prefix:"sel/",properties:[range(1025)|"n\(.)"]}')"
}

# Just the cursor of a page (JSON `{"orderValue":..,"path":..}`, or `null`).
Q_CUR='function invoke(i){ var p=obj.query(i ? JSON.parse(i) : {}); return JSON.stringify(p.cursor); }'
# A child that sends a FORGED cursor, and a parent that composes it and reports whether
# the child's refusal arrives as a catchable `invalid-input` (the JS runner encodes a
# compose error as \u0001restact-host-error\u0001<code>\u0001<message>).
Q_CHILD='function invoke(i){ return JSON.stringify(obj.query({prefix:"t/rows/", limit:5, cursor:{orderValue:"0004", path:"t/rows/0004"}})); }'
Q_PARENT='function invoke(i){ try { compose("q:child", i); return "no-error"; } catch (e) { return String(e && e.message).indexOf("\u0001invalid-input\u0001") >= 0 ? "caught:invalid-input" : "other:" + String(e && e.message); } }'

# The verb must answer 422 with `invalid-input`: a cursor the host did not issue for this
# query and caller. $1 description, $2 verb, $3 input, then curl args.
qrefused() {
  local d="$1" verb="$2" input="$3"; shift 3
  local out c
  out="$(curl -gs -w '\n%{http_code}' -G --data-urlencode "input=$input" "$@" "$B/act/$verb")"
  c="${out##*$'\n'}"
  case "$out" in
    *invalid-input*) [ "$c" = 422 ] && ok "$d (422 invalid-input)" || bad "$d — wanted 422, got HTTP $c: '$out'";;
    *) bad "$d — wanted 422 invalid-input, got HTTP $c: '$out'";;
  esac
}
# refused <desc> <name> curl-args: 400 invalid-input whose detail and errors[0] name the query parameter.
refused() {
  local d="$1" w="$2"; shift 2; local g c; g="$(curl -gs -w '\n%{http_code}' "$@")"; c="${g##*$'\n'}"; g="${g%$'\n'*}"
  if [ "$c" = 400 ] && printf '%s' "$g" | jq -e --arg n "$w" --arg q "'" '.restact_code == "invalid-input" and .errors[0].source.parameter == $n and (.detail | contains($q + $n + $q))' >/dev/null 2>&1
  then ok "$d (400 names $w)"; else bad "$d — wanted 400 naming '$w', got $c $g"; fi
}

# query_names_leg <label> [curl auth args]: GET /act takes exactly its six names (ADR-0216).
query_names_leg() {
  local p="$1" q tok a; shift
  say "[$p] query parameters on the object listing"
  code "[$p] seed qn/1" 201 -X PUT "$@" -H 'Content-Type: application/json' -d '{"v":"1"}' "$B/act/qn/1"
  code "[$p] seed qn/2" 201 -X PUT "$@" -H 'Content-Type: application/json' -d '{"v":"2"}' "$B/act/qn/2"
  tok="$(curl -gs "$@" "$B/act?prefix=qn/&pageSize=1" | pagetok_of)"
  urlsafe "[$p] control: a page token to send back" "$tok"
  for q in "prefix=qn/" "pageSize=5" "filter=v%3D1" "readMask=v" "read_mask=v" "prefix=qn/&prefix=qn/" "prefix=qn/&pageSize=1&pageToken=$tok"; do
    code "[$p] the listing takes $q" 200 "$@" "$B/act?$q"
  done
  for q in zz=1 meta=policy input=x pagesize=1 after=1; do
    refused "[$p] the listing refuses $q" "${q%=*}" "$@" "$B/act?$q"
  done
  code "[$p] HEAD refuses it too" 400 -I "$@" "$B/act?zz=1"
  refused "[$p] an unknown name outranks a bad prefix" zz "$@" "$B/act?prefix=bad&zz=1"
  refused "[$p] a _ name" _ "$@" "$B/act?_=1"
  a="$(curl -gs -w '\n%{http_code}' "$@" "$B/act?access_token=sekrit")"
  case "$a" in *sekrit*) bad "[$p] access_token value echoed: $a";; *$'\n400') ok "[$p] access_token is 400 and not echoed";; *) bad "[$p] access_token: wanted 400, got $a";; esac
}

orderval_of() { sed -n 's/.*"orderValue":"\([^"]*\)".*/\1/p'; }
pagetok_of()  { sed -n 's/.*"nextPageToken":"\([^"]*\)".*/\1/p'; }
# Fail unless $2 is URL-safe base64 with no padding and no slash (so not an object path).
urlsafe() { case "$2" in ''|*[!A-Za-z0-9_-]*) bad "$1 — not a url-safe token: '$2'";; *) ok "$1";; esac; }

# A verb's page ends at what its heap holds, so a script walks large objects in several pages.
Q_PAGED='function invoke(i){ var o=JSON.parse(i); var p=obj.query({prefix:o.prefix, limit:100, cursor:o.c?{orderValue:o.c,path:""}:null});
  return JSON.stringify({paths:p.objects.map(function(r){return r.path;}).join(" "), c:p.cursor?p.cursor.orderValue:""}); }'
verb_page_leg() {
  local p="$1"; shift
  local rows=20 i out tok='' seen='' pages=0 doc="$RUN_DIR/big.json" want=''
  say "[$p] A verb's cursor loop over rows that need several pages"
  { printf '{"body":"'; head -c 921600 /dev/zero | tr '\0' x; printf '"}'; } >"$doc"
  for i in $(seq -w 1 "$rows"); do
    code "[$p] store heap/r$i" 201 "$@" -X PUT -H 'Content-Type: application/json' --data-binary "@$doc" "$B/act/heap/r$i"
    want="$want${want:+,}heap/r$i"
  done
  code "[$p] deploy q:paged" 201 "$@" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_PAGED" "$B/act/modules?verb=q:paged&exec=public&kind=function&lang=text/javascript&$WALL"
  while :; do
    out="$(q q:paged "{\"prefix\":\"heap/\",\"c\":\"$tok\"}" "$@")"
    case "$out" in *'"paths"'*) ;; *) bad "[$p] page $((pages + 1)) of the verb's walk: ${out:0:200}"; break;; esac
    pages=$((pages + 1))
    seen="$seen $(printf '%s' "$out" | sed -n 's/.*"paths":"\([^"]*\)".*/\1/p')"
    tok="$(printf '%s' "$out" | sed -n 's/.*"c":"\([^"]*\)".*/\1/p')"
    { [ -n "$tok" ] && [ "$pages" -lt "$rows" ]; } || break
  done
  # shellcheck disable=SC2086  # one path per word
  [ "$(printf '%s\n' $seen | sort | paste -sd, -)" = "$want" ] && ok "[$p] the verb's walk returns every row once" || bad "[$p] the verb's walk returned:$seen"
  [ "$pages" -gt 1 ] && ok "[$p] the verb's walk takes $pages pages" || bad "[$p] the verb's walk took $pages page"
}

matrix() {
  local p="$1"

  say "[$p] deploy the query verbs (functions — a pure read is not a side effect)"
  code "[$p] deploy q:one"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE"   "$B/act/modules?verb=q:one&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy q:shape" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_SHAPE" "$B/act/modules?verb=q:shape&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy q:walk"  201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_WALK"  "$B/act/modules?verb=q:walk&kind=function&lang=text/javascript&$WALL"

  # `ord` is zero-padded so lexicographic == numeric — the only kind of ordering
  # ADR-0071 says is honest to push down to a string-typed store.
  say "[$p] seed 12 rows (ord zero-padded, slot cycling A/B/C)"
  local i k s
  for i in $(seq 0 11); do
    k="$(printf '%04d' "$i")"
    case $((i % 3)) in 0) s=A;; 1) s=B;; *) s=C;; esac
    curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' \
      --data "{\"ord\":\"$k\",\"slot\":\"$s\"}" "$B/act/t/rows/$k"
  done

  say "[$p] a page carries paths + the caller-readable property map"
  qbody "[$p] rows come back under the prefix"  '"path":"t/rows/0000"' q:one '{"prefix":"t/rows/","limit":50}'
  qbody "[$p] with their property maps"         '"slot":"A"'           q:one '{"prefix":"t/rows/","limit":50}'
  qbody "[$p] and the ordering value"           '"orderValue"'         q:one '{"prefix":"t/rows/","limit":50}'
  qbody "[$p] exhausted page has cursor null"   '"cursor":null'        q:one '{"prefix":"t/rows/","limit":50}'
  # Reserved `$`-namespace attributes are host bookkeeping, never guest-visible —
  # same rule the data-plane representation follows.
  qnbody "[$p] no \$owner in a row's properties" '$owner'              q:one '{"prefix":"t/rows/","limit":50}'
  qnbody "[$p] no \$policy in a row's properties" '$policy'            q:one '{"prefix":"t/rows/","limit":50}'
  # The prefix really scopes: a sibling tree is not swept in.
  code "[$p] seed a sibling tree" 201 -X PUT -H 'Content-Type: application/json' --data '{"ord":"9999"}' "$B/act/other/1"
  qnbody "[$p] prefix excludes siblings" 'other/1' q:one '{"prefix":"t/rows/","limit":50}'

  say "[$p] ordering + equality predicate push down to the host"
  qbody "[$p] ascending starts at 0000"  '{"n":12,"uniq":12,"pages":1,"first":"t/rows/0000","last":"t/rows/0011"}' \
        q:walk '{"prefix":"t/rows/","orderBy":"ord","limit":50}'
  qbody "[$p] descending reverses"       '"first":"t/rows/0011","last":"t/rows/0000"' \
        q:walk '{"prefix":"t/rows/","orderBy":"ord","descending":true,"limit":50}'
  qbody "[$p] predicate keeps slot=A only" '{"n":4,"uniq":4,"pages":1,"first":"t/rows/0000","last":"t/rows/0009"}' \
        q:walk '{"prefix":"t/rows/","orderBy":"ord","predicate":{"key":"slot","value":"A"},"limit":50}'
  qbody "[$p] a predicate matching nothing is empty" '"objects":[]' \
        q:one '{"prefix":"t/rows/","predicate":{"key":"slot","value":"ZZ"},"limit":50}'

  say "[$p] keyset pagination: a chunked walk sees every row exactly once"
  qbody "[$p] pages of 5 cover 12 rows"  '{"n":12,"uniq":12,"pages":3,' \
        q:walk '{"prefix":"t/rows/","orderBy":"ord","limit":5}'
  qbody "[$p] pages of 1 cover 12 rows"  '{"n":12,"uniq":12,"pages":12,' \
        q:walk '{"prefix":"t/rows/","orderBy":"ord","limit":1}'
  qbody "[$p] pages of 5 in path order"  '{"n":12,"uniq":12,"pages":3,"first":"t/rows/0000","last":"t/rows/0011"}' \
        q:walk '{"prefix":"t/rows/","limit":5}'
  qbody "[$p] paginated predicate too"   '{"n":4,"uniq":4,"pages":4,' \
        q:walk '{"prefix":"t/rows/","orderBy":"ord","predicate":{"key":"slot","value":"A"},"limit":1}'

  sealed_cursor_leg "$p"
  prefix_grammar_leg "$p"
}

# The verb tier's prefix is empty or ends in '/', as the listing prefix. A non-empty prefix without the
# trailing '/', or one no object path can begin with, fails the invocation 422 invalid-input with the
# listing's rule text, never the prefix value. A verb without the object grant is answered first, an
# empty page for any prefix.
qprefix_refused() {
  local d="$1" verb="$2" input="$3"; shift 3
  local out c
  out="$(curl -gs -w '\n%{http_code}' -G --data-urlencode "input=$input" "$@" "$B/act/$verb")"
  c="${out##*$'\n'}"
  case "$out" in
    *invalid-input*prefix*|*prefix*invalid-input*)
      [ "$c" = 422 ] && ok "$d (422 invalid-input, rule text)" || bad "$d — wanted 422, got HTTP $c: '$out'";;
    *) bad "$d — wanted 422 invalid-input with the rule text, got HTTP $c: '$out'";;
  esac
}

prefix_grammar_leg() {
  local p="$1" pre limit
  say "[$p] verb query prefix grammar: empty or ending in '/'; no slash is invalid-input"
  # Controls: the same verb with grammatical prefixes still returns rows, so the refusals below are the
  # grammar's and not a broken route or an unseeded store.
  qbody "[$p] prefix grammar control: t/rows/ lists rows"   '"path":"t/rows/0000"' q:one '{"prefix":"t/rows/","limit":50}'
  qbody "[$p] prefix grammar control: the empty prefix lists rows" '"path":"other/1"' q:one '{"prefix":"","limit":1000}'
  qbody "[$p] prefix grammar control: a one-row page has a cursor" '"cursor":{' q:one '{"prefix":"t/rows/","limit":1}'
  for pre in 't/rows' 't/rows/0001' 't' 't/ro'; do
    for limit in 1 50; do
      qprefix_refused "[$p] prefix '$pre' (limit $limit): no trailing slash" q:one "{\"prefix\":\"$pre\",\"limit\":$limit}"
    done
  done
  for pre in '//t/rows/' 't//rows/' 't/./' 't/../' 't/@x/'; do
    for limit in 1 50; do
      qprefix_refused "[$p] prefix '$pre' (limit $limit): begins no object path" q:one "{\"prefix\":\"$pre\",\"limit\":$limit}"
    done
  done
  # The text is the rule's, never the caller's value.
  qnbody "[$p] the refusal does not echo the prefix" 'zzleakmarker' q:one '{"prefix":"zzleakmarker","limit":5}'
  qprefix_refused "[$p] a marker prefix is refused" q:one '{"prefix":"zzleakmarker","limit":5}'
  qnbody "[$p] a marker prefix with a slash-less tail is not echoed either" 'zzleakmarker2' q:one '{"prefix":"//zzleakmarker2/","limit":5}'
  # Neither a forged cursor, an order nor a predicate rescues a prefix without the slash.
  qprefix_refused "[$p] prefix 't/rows' with a forged cursor" q:one '{"prefix":"t/rows","limit":5,"cursor":{"orderValue":"garbage","path":"x"}}'
  qprefix_refused "[$p] prefix 't/rows' with order and predicate" q:one \
        '{"prefix":"t/rows","orderBy":"ord","predicate":{"key":"slot","value":"A"},"limit":50}'
  qrefused "[$p] control: the same forged cursor under a grammatical prefix is still refused" q:one '{"prefix":"t/rows/","limit":5,"cursor":{"orderValue":"garbage","path":"x"}}'
  # The deny-by-default read tier answers first: an empty page for the same bad prefix, never 422.
  qbody "[$p] no grant, prefix 't/rows': an empty page" '"objects":[]' q:nogrant '{"prefix":"t/rows","limit":5}'
  qbody "[$p] no grant, prefix 't/rows': and no cursor" '"cursor":null' q:nogrant '{"prefix":"t/rows","limit":5}'
  # A composing parent can catch the child's refusal as invalid-input.
  code "[$p] deploy q:pchild" 201 -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return JSON.stringify(obj.query({prefix:"t/rows", limit:5})); }' "$B/act/modules?verb=q:pchild&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy q:pparent" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "${Q_PARENT//q:child/q:pchild}" "$B/act/modules?verb=q:pparent&kind=function&lang=text/javascript&calls=q:pchild&$WALL"
  body "[$p] a parent catches the child's prefix refusal" 'caught:invalid-input' -G --data-urlencode 'input={}' "$B/act/q:pparent"
}

# restact#291: the cursor is sealed, bound and refused when not issued.
sealed_cursor_leg() {
  local p="$1" cur ov
  say "[$p] sealed cursor: shape, forgery, binding, cross-invocation"
  code "[$p] deploy q:cur"     201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_CUR"    "$B/act/modules?verb=q:cur&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy q:child"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_CHILD"  "$B/act/modules?verb=q:child&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy q:parent"  201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_PARENT" "$B/act/modules?verb=q:parent&kind=function&lang=text/javascript&calls=q:child&$WALL"
  code "[$p] deploy q:nogrant (object=deny)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/act/modules?verb=q:nogrant&kind=function&lang=text/javascript&object=deny&$WALL"

  # Cursor shape: path is "" and the order value names no row.
  cur="$(q q:cur '{"prefix":"t/rows/","limit":5}')"
  case "$cur" in *'"path":""'*) ok "[$p] cursor.path is empty";; *) bad "[$p] cursor.path must be \"\", got '$cur'";; esac
  case "$cur" in *t/rows/*) bad "[$p] cursor.orderValue leaks a row path: '$cur'";; *) ok "[$p] cursor.orderValue names no row";; esac

  # Forgeries and mismatches all fail the invocation, identically in both backends.
  qrefused "[$p] a forged cursor (the old plain shape)" q:one \
    '{"prefix":"t/rows/","limit":5,"cursor":{"orderValue":"0004","path":"t/rows/0004"}}'
  ov="$(printf '%s' "$cur" | orderval_of)"
  qrefused "[$p] a real order value with a path set" q:one \
    "{\"prefix\":\"t/rows/\",\"limit\":5,\"cursor\":{\"orderValue\":\"$ov\",\"path\":\"x\"}}"
  qrefused "[$p] an empty cursor" q:one '{"prefix":"t/rows/","limit":5,"cursor":{"orderValue":"","path":""}}'
  cur="$(q q:cur '{"prefix":"t/rows/","orderBy":"ord","limit":5}')"
  qrefused "[$p] an ascending cursor passed to the descending query" q:one \
    "{\"prefix\":\"t/rows/\",\"orderBy\":\"ord\",\"descending\":true,\"limit\":5,\"cursor\":$cur}"
  qrefused "[$p] a cursor from another prefix" q:one "{\"prefix\":\"other/\",\"orderBy\":\"ord\",\"limit\":5,\"cursor\":$cur}"

  # A real cursor, threaded into a SECOND invocation, continues the walk. Under
  # isolation these are two worker processes: this proves the workers share the key.
  qbody  "[$p] invocation 2 continues at row 5"        't/rows/0005' q:one "{\"prefix\":\"t/rows/\",\"orderBy\":\"ord\",\"limit\":5,\"cursor\":$cur}"
  qbody  "[$p] and reaches row 9"                      't/rows/0009' q:one "{\"prefix\":\"t/rows/\",\"orderBy\":\"ord\",\"limit\":5,\"cursor\":$cur}"
  qnbody "[$p] without repeating row 4"                't/rows/0004' q:one "{\"prefix\":\"t/rows/\",\"orderBy\":\"ord\",\"limit\":5,\"cursor\":$cur}"

  # Composition: the child's refusal reaches the parent as a catchable invalid-input.
  body "[$p] parent catches the child's refusal" 'caught:invalid-input' -G --data-urlencode 'input={}' "$B/act/q:parent"

  # No `object` grant: deny-by-default answers first, an empty page whatever is passed.
  qbody  "[$p] no grant: an empty page"  '"objects":[]' q:nogrant '{"prefix":"t/rows/","cursor":{"orderValue":"garbage","path":"x"}}'
  qbody  "[$p] no grant: and no cursor"  '"cursor":null' q:nogrant '{"prefix":"t/rows/","cursor":{"orderValue":"garbage","path":"x"}}'

  say "[$p] the GET /act listing token is sealed (restact#380)"
  local tok
  tok="$(curl -gs "$B/act?pageSize=2" | pagetok_of)"
  urlsafe "[$p] listing nextPageToken is url-safe and not a path" "$tok"
  code "[$p] an issued listing token is accepted" 200 "$B/act?pageSize=2&pageToken=$tok"
  code "[$p] a client-built pageToken is refused"   400 "$B/act?pageSize=2&pageToken=t/rows/0003"
  body "[$p] and named invalid-input"               'invalid-input' "$B/act?pageSize=2&pageToken=t/rows/0003"

  say "[$p] GET /act?prefix= narrows the listing (restact#456)"
  local lp
  for lp in lp/a/1 lp/a/2 lp/ab/1 lp/b/1; do
    code "[$p] seed $lp" 201 -X PUT -H 'Content-Type: application/json' --data '{"k":"v"}' "$B/act/$lp"
  done
  body  "[$p] prefix=lp/a/ lists lp/a/1"               '"path":"lp/a/1"'  "$B/act?prefix=lp/a/"
  nbody "[$p] prefix=lp/a/ does not list lp/ab/1"      '"path":"lp/ab/1"' "$B/act?prefix=lp/a/"
  nbody "[$p] prefix=lp/a/ does not list lp/b/1"       '"path":"lp/b/1"'  "$B/act?prefix=lp/a/"
  code  "[$p] prefix=lp/a (no trailing slash) is refused" 400 "$B/act?prefix=lp/a"
  body  "[$p] and names invalid-input"                 'invalid-input'    "$B/act?prefix=lp/a"
  body  "[$p] prefix=/lp/a/ (one leading slash) lists lp/a/1" '"path":"lp/a/1"' "$B/act?prefix=/lp/a/"
  code  "[$p] prefix=//lp/ (two leading slashes) is refused" 400 "$B/act?prefix=//lp/"
  body  "[$p] and names invalid-input"                 'invalid-input'    "$B/act?prefix=//lp/"
  local ptok
  ptok="$(curl -gs "$B/act?prefix=lp/a/&pageSize=1" | pagetok_of)"
  urlsafe "[$p] a prefixed listing token is url-safe"  "$ptok"
  code  "[$p] the token continues under the same prefix" 200 "$B/act?prefix=lp/a/&pageSize=1&pageToken=$ptok"
  body  "[$p] and the next row is lp/a/2"              '"path":"lp/a/2"'  "$B/act?prefix=lp/a/&pageSize=1&pageToken=$ptok"
  code  "[$p] the token is refused under prefix=lp/"   400 "$B/act?prefix=lp/&pageSize=1&pageToken=$ptok"
  body  "[$p] and names invalid-input"                 'invalid-input'    "$B/act?prefix=lp/&pageSize=1&pageToken=$ptok"
}

cap_leg() { # the per-call limit cap — seeded once, in the in-process leg only
  say "[cap] seed $((CAP + 5)) objects (the cap is $CAP)"
  seq -f 'big/%04g' 0 $((CAP + 4)) | xargs -P 8 -I{} \
    curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' --data '{"v":"x"}' "$B/act/{}"
  # Seed verification rides the binding itself: a chunked walk is the only way to see
  # more than one cap's worth at all (`GET /act` clamps its own page to the same bound),
  # and it doubles as the proof that the cap costs nothing but extra crossings.
  qbody "[cap] chunked walk covers all $((CAP + 5))" "{\"n\":$((CAP + 5)),\"uniq\":$((CAP + 5))," \
        q:walk '{"prefix":"big/","limit":400}'

  # `limit: 0` is NOT "unbounded" at the verb tier — the host reads it as the cap.
  qbody "[cap] limit 0 yields the cap + a cursor"      "{\"n\":$CAP,\"more\":true}" q:shape '{"prefix":"big/","limit":0}'
  qbody "[cap] an absurd limit clamps to the cap"      "{\"n\":$CAP,\"more\":true}" q:shape '{"prefix":"big/","limit":100000}'
  qbody "[cap] an omitted limit clamps to the cap"     "{\"n\":$CAP,\"more\":true}" q:shape '{"prefix":"big/"}'
  qbody "[cap] a within-cap limit is honored exactly"  '{"n":250,"more":true}'      q:shape '{"prefix":"big/","limit":250}'
}

say "Build host"
# The PostgreSQL leg needs the feature; a binary with it runs every other leg the same.
if [ -n "$PG_ADMIN_URL" ]; then
  command -v psql >/dev/null 2>&1 || command -v docker >/dev/null 2>&1 || { echo "RESTACT_DATABASE_URL is set but neither psql nor docker is available"; exit 2; }
  cargo build -p restactd --features postgres >/dev/null || { echo "host build failed"; exit 2; }
else
  cargo build -p restactd >/dev/null || { echo "host build failed"; exit 2; }
fi
if [ ! -f "$JS_RUNNER" ]; then
  [ -n "${RESTACT_TEST_REQUIRE_PG:-}" ] && { echo "RESTACT_TEST_REQUIRE_PG is set but the JS runner is not built (scripts/build-js-runner.sh)"; exit 2; }
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0
fi

# A page holds at most 64 MiB of what the caller may read: rows passing that together come over several pages,
# each row once through `GET /act?readMask=`, and a verb's query stops at the same limit. Args: label, then curl auth args.
wide_rows_leg() {
  local p="$1"; shift
  local rows=5 i out tok='' seen='' pages=0 doc="$RUN_DIR/wide.json"
  say "[$p] Rows that pass the page's byte limit together"
  { printf '{"n":['; awk 'BEGIN{for(i=1;i<500000;i++)printf "0,"; printf "0"}'; printf ']}'; } >"$doc"
  for i in $(seq 1 "$rows"); do
    code "[$p] store wide/r$i" 201 "$@" -X PUT -H 'Content-Type: application/json' --data-binary "@$doc" "$B/act/wide/r$i"
  done
  # The Rust probe, since a script's heap cannot hold such a page; it asks once, so this is the first page.
  code "[$p] deploy q:wide" 201 "$@" -X POST -H 'Content-Type: application/wasm' --data-binary @"$PROBE" "$B/act/modules?verb=q:wide&exec=public&kind=action&mem_mb=256&fuel=1000000000000&$WALL"
  out="$(curl -gs "$@" -X POST --data-binary 'qry wide/ - 0 50' "$B/act/q:wide" | awk '{print $1}' | paste -sd, -)"
  case "$out" in
    wide/r1|wide/r1,wide/r2|wide/r1,wide/r2,wide/r3|wide/r1,wide/r2,wide/r3,wide/r4) ok "[$p] the verb's first page stops short of all five rows";;
    *) bad "[$p] the verb's first page: wanted fewer than five rows from r1, got '${out:0:200}'";;
  esac
  while :; do
    out="$(curl -gs "$@" "$B/act?prefix=wide/&readMask=n&pageSize=50${tok:+&pageToken=$tok}" | grep -o '"path":"wide/r[0-9]*"\|"nextPageToken":"[^"]*"')"
    pages=$((pages + 1))
    seen="$seen $(printf '%s' "$out" | sed -n 's/^"path":"\(.*\)"$/\1/p' | paste -sd' ' -)"
    tok="$(printf '%s' "$out" | pagetok_of)"
    { [ -n "$tok" ] && [ "$pages" -lt 10 ]; } || break
  done
  # shellcheck disable=SC2086  # one path per word
  [ "$(printf '%s\n' $seen | sort | paste -sd, -)" = "wide/r1,wide/r2,wide/r3,wide/r4,wide/r5" ] && ok "[$p] the listing walk returns every row once" || bad "[$p] the listing walk returned:$seen"
  [ "$pages" -gt 1 ] && ok "[$p] the listing takes $pages pages" || bad "[$p] the listing returned every row in one page"
}

# The pg leg is a function so RESTACT_QUERY_TEST_ONLY_PG can run it first and alone; it otherwise runs last.
# PostgreSQL places rows the same way as the other stores: the owner-only and prop: cells again, in-process
# and under isolation, each on a fresh database of the server RESTACT_DATABASE_URL names.
pg_legs() {
  if [ -z "$PG_ADMIN_URL" ]; then
    echo "SKIP the PostgreSQL leg: RESTACT_DATABASE_URL unset"; return 0
  fi
  if ! command -v openssl >/dev/null 2>&1; then
    [ -n "${RESTACT_TEST_REQUIRE_PG:-}" ] && { echo "RESTACT_TEST_REQUIRE_PG is set but openssl is not installed"; exit 2; }
    echo "skip: the PostgreSQL leg needs openssl to mint JWTs"; return 0
  fi
  say "PostgreSQL: row-dependent placement"
  pg_leg() {
    local label="$1"; shift
    pg_fresh_db || { echo "create database failed"; exit 2; }
    # The server may offer no TLS: the loopback opt-out is the host's own switch for that.
    start_host RESTACT_PG_ALLOW_PLAINTEXT=1 RESTACT_DATABASE_URL="$PG_URL" RESTACT_JWT_SECRET="$SECRET" "$@" || exit 1
    order_scope_leg "$label"
    wide_rows_leg "$label" -H "Authorization: Bearer $(mint alice)"
    verb_page_leg "$label" -H "Authorization: Bearer $(mint alice)"
    row_dependent_leg "$label"
    query_names_leg "$label" -H "Authorization: Bearer $(mint alice)"
  }
  pg_leg "pg"
  pg_leg "pg-isolation" RESTACT_ISOLATION=process
}
finish() { say "Results: $PASS passed, $FAIL failed"; [ "$FAIL" = 0 ] || exit 1; }

# The JWT helpers the ACL legs and the pg leg share.
SECRET="query-test-secret-$$-padding-to-32-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }


# ---- (13) typed rows and the D4 rank order (ADR-0136, #816) ---------------------------------------
#
# PROBE EXTENSION (examples/obj-probe, implemented by dispatch 2 of #816): the command
#   qry <prefix> <order_by|-> <desc 0|1> <limit>
# calls object::query (no predicate, no cursor) and prints one line per row:
#   "<path> ov=<kind>:<text> <key>=<kind>:<text>,<key>=<kind>:<text>"
# where <kind> is "text" or "json" (json text is the canonical form) and the property list is empty for a
# row with no readable member. See the object-parity group of cas-test.sh (typed values) for the whole extension.
PROBE=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
# One line per row: name=<typeof orderValue>:<json orderValue>/<json properties>
Q_TYPED='function invoke(i){ var p=obj.query(JSON.parse(i)); return p.objects.map(function(r){ return r.path.split("/")[1]+"="+typeof r.orderValue+":"+JSON.stringify(r.orderValue)+"/"+JSON.stringify(r.properties); }).join(";"); }'

typed_query_matrix() {
  local p="$1" g want J=(-H 'Content-Type: application/json')
  say "[$p] (13) typed rows and the D4 rank order"
  if guests_prebuilt; then require_guest "$PROBE" || exit 2; ok "[$p] obj-probe prebuilt"
  else
    GUEST_BUILD_LOG="$RUN_DIR/restact-probe-build.log" build_guest component obj-probe \
      && ok "[$p] obj-probe builds against the typed WIT" \
      || bad "[$p] obj-probe does not build (see $RUN_DIR/restact-probe-build.log)"
  fi
  code "[$p] deploy tq:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$PROBE" "$B/act/modules?verb=tq:probe&kind=action&$WALL"
  code "[$p] deploy tq:js" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_TYPED" "$B/act/modules?verb=tq:js&kind=function&lang=text/javascript&$WALL"
  # r9 has no `v` at all (absent sorts as "" in rank 1); r10 holds the STRING "10".
  local r
  for r in 'r1 {"v":"b"}' 'r2 {"v":10}' 'r3 {"v":9}' 'r4 {"v":true}' 'r5 {"v":false}' 'r6 {"v":[1]}' 'r7 {"v":{"a":1}}' 'r8 {"v":"a"}' 'r9 {"x":"only"}' 'r10 {"v":"10"}'; do
    code "[$p] seed tq/${r%% *}" 201 -X PUT "${J[@]}" --data "${r#* }" "$B/act/tq/${r%% *}"
  done
  # ascending: strings/absent (bytewise: "" "10" "a" "b"), numbers (9 < 10), booleans, array, object.
  # r9 carries the unrelated member x; its order value is the absent-as-"" text.
  want='r9=string:""/{"x":"only"};r10=string:"10"/{"v":"10"};r8=string:"a"/{"v":"a"};r1=string:"b"/{"v":"b"};r3=number:9/{"v":9};r2=number:10/{"v":10};r5=boolean:false/{"v":false};r4=boolean:true/{"v":true};r6=object:[1]/{"v":[1]};r7=object:{"a":1}/{"v":{"a":1}}'
  g="$(q tq:js '{"prefix":"tq/","orderBy":"v","limit":50}')"
  [ "$g" = "$want" ] && ok "[$p] js rows: typed properties, typed orderValue, D4 rank order" || bad "[$p] js rows — wanted '$want', got '$g'"
  want='r7=object:{"a":1}/{"v":{"a":1}};r6=object:[1]/{"v":[1]};r4=boolean:true/{"v":true};r5=boolean:false/{"v":false};r2=number:10/{"v":10};r3=number:9/{"v":9};r1=string:"b"/{"v":"b"};r8=string:"a"/{"v":"a"};r10=string:"10"/{"v":"10"};r9=string:""/{"x":"only"}'
  g="$(q tq:js '{"prefix":"tq/","orderBy":"v","descending":true,"limit":50}')"
  [ "$g" = "$want" ] && ok "[$p] js rows: descending reverses the whole key" || bad "[$p] js rows (desc) — wanted '$want', got '$g'"
  qbody "[$p] a keyset walk across the ranks sees every row once (pages of 3)" '{"n":10,"uniq":10,"pages":4,"first":"tq/r9","last":"tq/r7"}' \
        q:walk '{"prefix":"tq/","orderBy":"v","limit":3}'
  qbody "[$p] and descending, pages of 1" '{"n":10,"uniq":10,"pages":10,"first":"tq/r7","last":"tq/r9"}' \
        q:walk '{"prefix":"tq/","orderBy":"v","descending":true,"limit":1}'

  # The Rust probe: same rows, rendered with their WIT kinds.
  g="$(curl -gs -X POST --data-binary 'qry tq/ v 0 50' "$B/act/tq:probe")"
  case "$g" in
    *"tq/r2 ov=json:10 v=json:10"*) ok "[$p] probe: a numeric row is json:10 (property and order value)";;
    *) bad "[$p] probe: expected a 'tq/r2 ov=json:10 v=json:10' line, got '$g'";;
  esac
  case "$g" in *"tq/r10 ov=text:10 v=text:10"*) ok "[$p] probe: the stored string \"10\" is text";; *) bad "[$p] probe: expected 'tq/r10 ov=text:10 v=text:10', got '$g'";; esac
  case "$g" in *"tq/r6 ov=json:[1] v=json:[1]"*) ok "[$p] probe: an array row is json";; *) bad "[$p] probe: expected 'tq/r6 ov=json:[1] v=json:[1]', got '$g'";; esac
  case "$g" in *"tq/r9 ov=text: x=text:only"*) ok "[$p] probe: an absent order property reports text(\"\")";; *) bad "[$p] probe: expected 'tq/r9 ov=text: x=text:only', got '$g'";; esac
  g="$(printf '%s' "$g" | awk '{print $1}' | paste -sd, -)"
  want='tq/r9,tq/r10,tq/r8,tq/r1,tq/r3,tq/r2,tq/r5,tq/r4,tq/r6,tq/r7'
  [ "$g" = "$want" ] && ok "[$p] probe: rows arrive in the D4 rank order" || bad "[$p] probe order — wanted $want, got $g"
}

# A query's ordering column never discloses a value the caller cannot read. Needs the
# HS256 helpers (mint) and a host started with RESTACT_JWT_SECRET. $1 = backend label.
order_scope_leg() {
  local p="$1" A BOB g
  A=(-H "Authorization: Bearer $(mint alice)"); BOB=(-H "Authorization: Bearer $(mint bob)")
  local JSON=(-X PUT -H 'Content-Type: application/json')
  local SEC="0-stale-secret-4b2e"
  # `body` stays readable so a row survives when m is hidden (a row with an empty readable map is dropped)
  local PUB='"$policy":{"read":["public"]}'
  say "[$p] An ordering column never discloses a value the caller cannot read"
  code "[$p] deploy q:ord as alice" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/act/modules?verb=q:ord&exec=public&kind=function&lang=text/javascript&$WALL"
  code "[$p] declare ordo:decl (the verb that carries the declarations)" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "d"; }' "$B/act/modules?verb=ordo:decl&exec=public&kind=action&lang=text/javascript&$WALL"

  # (a) the declared owner-only ACL: orderValue is the path, rows in path order (restact#261).
  code "[$p] P declared instance, read owner" 204 "${A[@]}" "${JSON[@]}" -d '{"dataProperties":[{"name":"m","acl":{"read":["owner"],"write":["owner"]}}]}' "$B/act/ordo:decl/props"
  code "[$p] alice seeds ordo/1 (m=b)"  201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"b\",\"body\":\"x\",$PUB}" "$B/act/ordo/1"
  code "[$p] alice seeds ordo/2 (m=secret)" 201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"$SEC\",\"body\":\"x\",$PUB}" "$B/act/ordo/2"
  code "[$p] alice seeds ordo/3 (m=z)"  201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"z\",\"body\":\"x\",$PUB}" "$B/act/ordo/3"
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","limit":10}' "${BOB[@]}")"
  case "$g" in *"$SEC"*) bad "[$p] owner-only P: bob's verb query leaks the value: '$g'";; *) ok "[$p] owner-only P: no value in bob's verb page";; esac
  # bob owns none of these rows, so the column is absent on every one: path order, orderValue text("").
  [ "$(printf '%s' "$g" | paths_of)" = "ordo/1,ordo/2,ordo/3" ] && ok "[$p] owner-only P: bob's rows are in path order" || bad "[$p] owner-only P: bob wanted ordo/1,2,3, got '$g'"
  [ "$(printf '%s' "$g" | orderrows_of)" = ",," ] && ok "[$p] owner-only P: bob's orderValue is text(\"\") on every row" || bad "[$p] owner-only P: bob wanted three empty orderValues, got '$g'"
  # alice owns every row, so she reads m on all of them and the page orders on the stored value.
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","limit":10}' "${A[@]}")"
  [ "$(printf '%s' "$g" | paths_of)" = "ordo/2,ordo/1,ordo/3" ] && ok "[$p] owner-only P: the owner's rows are in m order" || bad "[$p] owner-only P: alice wanted ordo/2,1,3, got '$g'"
  [ "$(printf '%s' "$g" | orderrows_of)" = "$SEC,b,z" ] && ok "[$p] owner-only P: the owner's orderValue is the stored value" || bad "[$p] owner-only P: alice wanted $SEC,b,z, got '$g'"

  # (b) the stale instance value: the same instance values, then P is redeployed shared + public.
  code "[$p] P redeployed scope=shared, read public" 204 "${A[@]}" "${JSON[@]}" -d '{"dataProperties":[{"name":"m","scope":"shared","acl":{"read":["public"],"write":["owner"]}}]}' "$B/act/ordo:decl/props"
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","limit":10}' "${BOB[@]}")"
  case "$g" in *'"m"'*) bad "[$p] shared P: precondition, a row shows m: '$g'";; *) ok "[$p] shared P: precondition, no row shows m";; esac
  case "$g" in *"$SEC"*) bad "[$p] shared P: bob's verb query discloses the stale instance value: '$g'";; *) ok "[$p] shared P: no stale value in bob's verb page";; esac
  case "$g" in *'"path":"ordo/1"'*'"path":"ordo/2"'*'"path":"ordo/3"'*) ok "[$p] shared P: verb rows in path order";; *) bad "[$p] shared P: verb rows must be in path order, got '$g'";; esac
  [ "$(printf '%s' "$g" | grep -o '"orderValue":""' | wc -l)" -eq 3 ] && ok "[$p] shared P: every orderValue is text(\"\")" || bad "[$p] shared P: wanted three orderValue \"\", got '$g'"
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","descending":true,"limit":10}' "${BOB[@]}")"
  case "$g" in *"$SEC"*) bad "[$p] shared P desc: verb page discloses the stale value: '$g'";; *) ok "[$p] shared P desc: no stale value";; esac
  case "$g" in *'"path":"ordo/3"'*'"path":"ordo/2"'*'"path":"ordo/1"'*) ok "[$p] shared P desc: path order reversed";; *) bad "[$p] shared P desc: wanted ordo/3,2,1, got '$g'";; esac
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","limit":1}' "${BOB[@]}")"
  case "$g" in *"$SEC"*) bad "[$p] shared P: the one-row page discloses the stale value: '$g'";; *) ok "[$p] shared P: the one-row page carries no stale value";; esac
  case "$g" in *'"path":"ordo/1"'*) ok "[$p] shared P: the one-row page is ordo/1";; *) bad "[$p] shared P: the one-row page must be ordo/1, got '$g'";; esac
  # Guard: an instance-scope public P still orders (the column is not dropped needlessly).
  code "[$p] P redeployed instance, read public" 204 "${A[@]}" "${JSON[@]}" -d '{"dataProperties":[{"name":"m","acl":{"read":["public"],"write":["owner"]}}]}' "$B/act/ordo:decl/props"
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","limit":10}' "${BOB[@]}")"
  case "$g" in *'"path":"ordo/2"'*'"path":"ordo/1"'*'"path":"ordo/3"'*) ok "[$p] public instance P: rows ordered by m";; *) bad "[$p] public instance P: wanted ordo/2,1,3 (m order), got '$g'";; esac

  # (c) a read ACL that statically excludes bob on every row: the column sorts as absent, so each
  # row reports orderValue text("") (not its path) and descending reverses the path tie-break.
  code "[$p] P redeployed instance, read sub:alice" 204 "${A[@]}" "${JSON[@]}" -d '{"dataProperties":[{"name":"m","acl":{"read":["sub:alice"],"write":["owner"]}}]}' "$B/act/ordo:decl/props"
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","limit":10}' "${BOB[@]}")"
  case "$g" in *"$SEC"*) bad "[$p] static-deny P: bob's verb page leaks the value: '$g'";; *) ok "[$p] static-deny P: no value in bob's verb page";; esac
  case "$g" in *'"path":"ordo/1"'*'"path":"ordo/2"'*'"path":"ordo/3"'*) ok "[$p] static-deny P: path order";; *) bad "[$p] static-deny P: wanted ordo/1,2,3, got '$g'";; esac
  [ "$(printf '%s' "$g" | grep -o '"orderValue":""' | wc -l)" -eq 3 ] && ok "[$p] static-deny P: every orderValue is text(\"\")" || bad "[$p] static-deny P: wanted three orderValue \"\", got '$g'"
  g="$(q q:ord '{"prefix":"ordo/","orderBy":"m","descending":true,"limit":10}' "${BOB[@]}")"
  case "$g" in *'"path":"ordo/3"'*'"path":"ordo/2"'*'"path":"ordo/1"'*) ok "[$p] static-deny P desc: path order reversed";; *) bad "[$p] static-deny P desc: wanted ordo/3,2,1, got '$g'";; esac
  [ "$(printf '%s' "$g" | grep -o '"orderValue":""' | wc -l)" -eq 3 ] && ok "[$p] static-deny P desc: every orderValue is text(\"\")" || bad "[$p] static-deny P desc: wanted three orderValue \"\", got '$g'"
}

# A read ACL that depends on the row (owner, prop:) places each row by what THIS caller reads on it:
# a readable row orders on its stored value, a hidden one as absent with orderValue text(""), and
# descending reverses the whole order. Needs the HS256 helpers and q:ord from order_scope_leg. $1 = backend label.
row_dependent_leg() {
  local p="$1" A BOB g
  A=(-H "Authorization: Bearer $(mint alice)"); BOB=(-H "Authorization: Bearer $(mint bob)")
  local JSON=(-X PUT -H 'Content-Type: application/json')
  local PUB='"$policy":{"read":["public"]}'
  say "[$p] A row-dependent read ACL places each row by what the caller reads on it"
  local pfx
  for pfx in rowo rowp; do
    code "[$p] declare $pfx:decl" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "d"; }' "$B/act/modules?verb=$pfx:decl&exec=public&kind=action&lang=text/javascript&$WALL"
  done
  code "[$p] rowo: m readable by its row's owner only" 204 "${A[@]}" "${JSON[@]}" -d '{"dataProperties":[{"name":"m","acl":{"read":["owner"],"write":["owner"]}}]}' "$B/act/rowo:decl/props"
  code "[$p] rowp: m readable by the subject its row's reader names" 204 "${A[@]}" "${JSON[@]}" -d '{"dataProperties":[{"name":"m","acl":{"read":["prop:reader"],"write":["owner"]}}]}' "$B/act/rowp:decl/props"
  # owner-only: alice owns rowo/1 (c) and rowo/3 (a); bob owns rowo/2 (b) and rowo/4 (d).
  code "[$p] alice seeds rowo/1" 201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"c\",\"body\":\"x\",$PUB}" "$B/act/rowo/1"
  code "[$p] bob seeds rowo/2"   201 "${BOB[@]}" "${JSON[@]}" --data "{\"m\":\"b\",\"body\":\"x\",$PUB}" "$B/act/rowo/2"
  code "[$p] alice seeds rowo/3" 201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"a\",\"body\":\"x\",$PUB}" "$B/act/rowo/3"
  code "[$p] bob seeds rowo/4"   201 "${BOB[@]}" "${JSON[@]}" --data "{\"m\":\"d\",\"body\":\"x\",$PUB}" "$B/act/rowo/4"
  # prop:: alice names the reader on each row; bob reads rowp/1 (c) and rowp/3 (b), alice rowp/2 (a).
  code "[$p] alice seeds rowp/1" 201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"c\",\"reader\":\"bob\",\"body\":\"x\",$PUB}" "$B/act/rowp/1"
  code "[$p] alice seeds rowp/2" 201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"a\",\"reader\":\"alice\",\"body\":\"x\",$PUB}" "$B/act/rowp/2"
  code "[$p] alice seeds rowp/3" 201 "${A[@]}" "${JSON[@]}" --data "{\"m\":\"b\",\"reader\":\"bob\",\"body\":\"x\",$PUB}" "$B/act/rowp/3"

  # cell NAME PREFIX DESC WHO PATHS VALUES
  rowcell() {
    local name="$1" prefix="$2" desc="$3" who="$4" wp="$5" wv="$6" out
    if [ "$who" = alice ]; then out="$(q q:ord "{\"prefix\":\"$prefix\",\"orderBy\":\"m\",\"descending\":$desc,\"limit\":10}" "${A[@]}")"
    else out="$(q q:ord "{\"prefix\":\"$prefix\",\"orderBy\":\"m\",\"descending\":$desc,\"limit\":10}" "${BOB[@]}")"; fi
    [ "$(printf '%s' "$out" | paths_of)" = "$wp" ] && ok "[$p] $name: rows in the placed order" || bad "[$p] $name: wanted $wp, got '$out'"
    [ "$(printf '%s' "$out" | orderrows_of)" = "$wv" ] && ok "[$p] $name: orderValues" || bad "[$p] $name: wanted orderValues '$wv', got '$out'"
  }
  rowcell "owner-only, bob asc"    rowo/ false bob   "rowo/1,rowo/3,rowo/2,rowo/4" ",,b,d"
  rowcell "owner-only, bob desc"   rowo/ true  bob   "rowo/4,rowo/2,rowo/3,rowo/1" "d,b,,"
  rowcell "owner-only, alice asc"  rowo/ false alice "rowo/2,rowo/4,rowo/3,rowo/1" ",,a,c"
  rowcell "owner-only, alice desc" rowo/ true  alice "rowo/1,rowo/3,rowo/4,rowo/2" "c,a,,"
  rowcell "prop:, bob asc"         rowp/ false bob   "rowp/2,rowp/3,rowp/1" ",b,c"
  rowcell "prop:, bob desc"        rowp/ true  bob   "rowp/1,rowp/3,rowp/2" "c,b,"
  rowcell "prop:, alice asc"       rowp/ false alice "rowp/1,rowp/3,rowp/2" ",,a"
  rowcell "prop:, alice desc"      rowp/ true  alice "rowp/2,rowp/3,rowp/1" "a,,"
}

# An ordering on a column whose read ACL depends on the row examines the whole prefix before it can name
# the first row, so past the per-call scan bound (10000 rows, no knob) it answers 501 unsupported-feature
# through a verb. The same prefix ordered by an undeclared column is a static order and answers 200.
# Needs mint. $1 = backend label; $2 = seed (declare, deploy and store the rows) or check (rows already there).
scan_bound_leg() {
  local p="$1" mode="$2" A out c tok_next n=0 stored=0 chunks=0 hi rows=10001
  A=(-H "Authorization: Bearer $(mint alice)")
  say "[$p] A row-dependent ordering over more rows than one call may examine is 501"
  if [ "$mode" = seed ]; then
    code "[$p] declare bnd:decl" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "d"; }' "$B/act/modules?verb=bnd:decl&exec=public&kind=action&lang=text/javascript&$WALL"
    code "[$p] bnd: m readable by its row's owner only" 204 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"dataProperties":[{"name":"m","acl":{"read":["owner"],"write":["owner"]}}]}' "$B/act/bnd:decl/props"
    code "[$p] deploy q:bord" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/act/modules?verb=q:bord&exec=public&kind=function&lang=text/javascript&$WALL"
    # Rows go in through an action verb, 32 per call (the per-invocation write cap), as alice so she owns them.
    # Run under atomic-invocation, a chunk is one commit; a request per row costs minutes on a loaded runner.
    code "[$p] deploy bnd:seed" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ var r=i.split(","), a=Number(r[0]), z=Number(r[1]); for (var k=a;k<z;k++){ var p="bnd/r"+("00000"+k).slice(-5); obj.setAt(p,"m","x"); obj.setAt(p,"body","x"); } return String(z-a); }' "$B/act/modules?verb=bnd:seed&exec=public&kind=action&lang=text/javascript&$WALL"
    for ((n = 0; n < rows; n += 32)); do
      hi=$((n + 32 < rows ? n + 32 : rows))
      out="$(curl -gs "${A[@]}" -X POST --data-binary "$n,$hi" "$B/act/bnd:seed")"
      [ "$out" = "$((hi - n))" ] || { bad "[$p] seed chunk at $n answered '$out', wanted $((hi - n))"; break; }
      chunks=$((chunks + 1))
    done
    [ "$chunks" = $(((rows + 31) / 32)) ] && ok "[$p] all $chunks seed chunks answered" || bad "[$p] only $chunks seed chunks answered"
    # One row in a subtree of its own, for the narrower-prefix control below (a prefix ends in '/').
    code "[$p] store bnd/sub/x" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"m":"x","body":"x"}' "$B/act/bnd/sub/x"
    return
  fi
  # The listing counts what is stored: more than the bound, or the 501 below proves nothing.
  tok_next=""
  while :; do
    out="$(curl -gs "${A[@]}" "$B/act?prefix=bnd/&pageSize=1000${tok_next:+&pageToken=$tok_next}")"
    n=$(printf '%s' "$out" | grep -o '"path":"bnd/' | wc -l); stored=$((stored + n))
    tok_next="$(printf '%s' "$out" | pagetok_of)"
    [ -n "$tok_next" ] || break
  done
  [ "$stored" = "$((rows + 1))" ] && ok "[$p] all $rows rows and bnd/sub/x are stored under bnd/ (past the 10000 bound)" || bad "[$p] wanted $((rows + 1)) rows under bnd/, found $stored"
  out="$(q q:bord '{"prefix":"bnd/","orderBy":"body","limit":5}' -w '\n%{http_code}' "${A[@]}")"; c="${out##*$'\n'}"
  [ "$c" = 200 ] && ok "[$p] control: a static order over $stored rows is 200" || bad "[$p] control: wanted 200, got HTTP $c: '$out'"
  out="$(q q:bord '{"prefix":"bnd/","orderBy":"m","limit":5}' -w '\n%{http_code}' "${A[@]}")"; c="${out##*$'\n'}"
  case "$out" in
    *unsupported-feature*) [ "$c" = 501 ] && ok "[$p] a row-dependent order over $stored rows is 501 unsupported-feature" || bad "[$p] wanted 501, got HTTP $c: '$out'";;
    *) bad "[$p] a row-dependent order over $stored rows must name unsupported-feature, got HTTP $c: '$out'";;
  esac
  out="$(q q:bord '{"prefix":"bnd/sub/","orderBy":"m","limit":5}' -w '\n%{http_code}' "${A[@]}")"; c="${out##*$'\n'}"
  [ "$c" = 200 ] && ok "[$p] a narrower prefix of the same column is 200" || bad "[$p] a narrower prefix wanted 200, got HTTP $c: '$out'"
}

# ---- A value over maxBytes is left out and named (ADR-0240) ----------------------------------------------------
# Every page of querySelect: each row's title, "-" when it carries none, and what each row names as too large.
BIG_WALK_JS='function invoke(i){ var a=JSON.parse(i), cur=null, rows=[], big=[], pages=0;
  do { var o={prefix:a.prefix, properties:["title"], limit:50, cursor:cur}; if(a.max) o.maxBytes=a.max;
    var p=obj.querySelect(o);
    p.objects.forEach(function(r){ var id=r.path.slice(a.prefix.length), t=r.properties.title;
      rows.push(id+"="+(t===undefined?"-":t)); if(a.max&&r.tooLarge.length) big.push(id+":"+r.tooLarge.join("+")); });
    cur=p.cursor; } while (cur && ++pages<20);
  return rows.join(",")+" tooLarge="+big.join(","); }'
BIG_WALK_PY='import json
def invoke(i):
    a = json.loads(i)
    cur = None
    rows = []
    big = []
    for page in range(20):
        if a.get("max"):
            p = obj.query_select(a["prefix"], ["title"], limit=50, cursor=cur, max_bytes=a["max"])
        else:
            p = obj.query_select(a["prefix"], ["title"], limit=50, cursor=cur)
        for r in p.objects:
            name = r.path[len(a["prefix"]):]
            rows.append(name + "=" + str(r.properties.get("title", "-")))
            if a.get("max") and r.too_large:
                big.append(name + ":" + "+".join(r.too_large))
        cur = p.cursor
        if cur is None:
            break
    return ",".join(rows) + " tooLarge=" + ",".join(big)'

# A row as the bound verb reads it: by getManyAt, or as the first row of querySelect ordered by `rank`.
HID_JS='function invoke(i){ var a=JSON.parse(i), me=obj.path();
  if (a.how==="many") { var names=["open","secret","rank"];
    if (!a.max) return JSON.stringify({p:obj.getManyAt(me,names)});
    var m=obj.getManyAt(me,names,{maxBytes:a.max}); return JSON.stringify({p:m.properties, t:m.tooLarge}); }
  var q={prefix:a.prefix, properties:["open","secret"], orderBy:"rank"}; if (a.max) q.maxBytes=a.max;
  var r=obj.querySelect(q).objects[0];
  return JSON.stringify({path:r.path, p:r.properties, o:r.orderValue===undefined?null:r.orderValue, t:r.tooLarge}); }'
HID_PY='import json
def invoke(i):
    a = json.loads(i)
    me = obj.path()
    if a["how"] == "many":
        names = ["open", "secret", "rank"]
        if not a.get("max"):
            return json.dumps({"p": obj.get_many_at(me, names)})
        m = obj.get_many_at(me, names, max_bytes=a["max"])
        return json.dumps({"p": m.properties, "t": m.too_large})
    if a.get("max"):
        r = obj.query_select(a["prefix"], ["open", "secret"], order_by="rank", max_bytes=a["max"]).objects[0]
        return json.dumps({"path": r.path, "p": r.properties, "o": r.order_value, "t": r.too_large})
    r = obj.query_select(a["prefix"], ["open", "secret"], order_by="rank").objects[0]
    return json.dumps({"path": r.path, "p": r.properties, "o": r.order_value})'

# over_budget DESC VERB INPUT: 429 cpu-budget, so the value is one the runner cannot parse.
over_budget() {
  local d="$1" out c; out="$(q "$2" "$3" -w '\n%{http_code}')"; c="${out##*$'\n'}"
  if [ "$c" = 429 ] && [[ "$out" == *cpu-budget* ]]; then ok "$d (429 cpu-budget)"; else bad "$d: wanted 429 cpu-budget, got $c ${out:0:200}"; fi
}
big_rows_lang() { # big_rows_lang <mode> <js|py>
  local m="$1" l="$2" t=text/javascript src="$BIG_WALK_JS" i pre="big$2/" v="big$2:walk" want="1=t1,2=t2,3=t3,4=t4,5=t5,6=t6,7=t7 tooLarge="
  [ "$l" = py ] && { t=text/x-python; src="$BIG_WALK_PY"; }
  code "[$m] deploy $v" 201 -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=$v&kind=function&lang=$t&$WALL"
  for i in 1 2 3 4 5 6 7; do
    code "[$m] $l: seed $pre$i" 201 -X PUT -H 'Content-Type: application/json' --data "{\"title\":\"t$i\"}" "$B/act/$pre$i"
  done
  g="$(q "$v" "{\"prefix\":\"$pre\"}")"
  if [ "$g" = "$want" ]; then ok "[$m] $l control: without the option every row is read"; else bad "[$m] $l control: wanted '$want', got '${g:0:300}'"; fi
  code "[$m] $l: a 1 MB list becomes the title of row 4" 204 -X PUT -H 'Content-Type: application/json' --data-binary "@$RUN_DIR/big-title.json" "$B/act/${pre}4"
  over_budget "[$m] $l control: without the option the large row ends the call" "$v" "{\"prefix\":\"$pre\"}"
  g="$(q "$v" "{\"prefix\":\"$pre\",\"max\":4096}")"
  want="1=t1,2=t2,3=t3,4=-,5=t5,6=t6,7=t7 tooLarge=4:title"
  if [ "$g" = "$want" ]; then ok "[$m] $l: maxBytes lists all seven rows and names the large value"; else bad "[$m] $l: wanted '$want', got '${g:0:300}'"; fi
}
big_rows_leg() { # big_rows_leg <mode>
  local g
  say "[$1] querySelect with maxBytes goes past a value that is too large (ADR-0240)"
  python3 -c 'import json,sys; json.dump({"title": [123456789] * 100000}, open(sys.argv[1], "w"), separators=(",", ":"))' "$RUN_DIR/big-title.json"
  big_rows_lang "$1" js
  if [ -f "$PY_RUNNER" ]; then big_rows_lang "$1" py; else bad "[$1] the Python runner is not built (scripts/build-py-runner.sh)"; fi
}

# hid_ask VERB-ROUTE INPUT [curl auth args]: the answer with sorted members.
hid_ask() { local r="$1" input="$2"; shift 2; local g; g="$(q "$r" "$input" "$@")"; printf '%s' "$g" | jq -cS . 2>/dev/null || printf '%s' "$g"; }
hid_is() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: wanted '$2', got '${3:0:300}'"; fi; }
# A large value the caller may not read is in neither list; the owner sees the name. Needs A and BOB.
hidden_large_lang() { # hidden_large_lang <mode> <js|py>
  local m="$1" l="$2" t=text/javascript src="$HID_JS" o="hl$2" r base many row large
  [ "$l" = py ] && { t=text/x-python; src="$HID_PY"; }
  r="$o/1:read"; large="$(printf 'z%.0s' $(seq 1 8000))"
  code "[$m] $l: alice deploys $o/{id}:read" 201 "${A[@]}" -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=$o/%7Bid%7D:read&exec=public&kind=function&lang=$t&$WALL"
  code "[$m] $l: declare the properties only alice reads" 204 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"dataProperties":[{"name":"secret","acl":{"read":["sub:alice"],"write":["sub:alice"]}},{"name":"rank","acl":{"read":["sub:alice"],"write":["sub:alice"]}}]}' "$B/act/$o/%7Bid%7D:read/props"
  code "[$m] $l: alice seeds $o/1" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data "{\"open\":\"o\",\"secret\":\"s$large\",\"rank\":\"r$large\",\"\$policy\":{\"read\":[\"owner\",\"sub:bob\"],\"list\":[\"owner\",\"sub:bob\"],\"write\":[\"owner\"]}}" "$B/act/$o/1"
  many='{"how":"many","max":4096}'; row="{\"how\":\"row\",\"prefix\":\"$o/\",\"max\":4096}"
  hid_is "[$m] $l owner: getManyAt names both large values" '{"p":{"open":"o"},"t":["rank","secret"]}' "$(hid_ask "$r" "$many" "${A[@]}")"
  hid_is "[$m] $l owner: a row names the large property and the large order property" "{\"o\":null,\"p\":{\"open\":\"o\"},\"path\":\"$o/1\",\"t\":[\"rank\",\"secret\"]}" "$(hid_ask "$r" "$row" "${A[@]}")"
  hid_is "[$m] $l caller: getManyAt names neither hidden value" '{"p":{"open":"o"},"t":[]}' "$(hid_ask "$r" "$many" "${BOB[@]}")"
  base="$(hid_ask "$r" "{\"how\":\"row\",\"prefix\":\"$o/\"}" "${BOB[@]}")"
  case "$base" in *zzzz*) bad "[$m] $l control: the caller's row without the option holds a hidden value";; *"$o/1"*) ok "[$m] $l control: the caller gets the row without the option";; *) bad "[$m] $l control: the caller must get the row, got '${base:0:300}'";; esac
  hid_is "[$m] $l caller: the row is the one without the option, and names nothing" "$(printf '%s' "$base" | jq -cS '. + {t: []}' 2>/dev/null)" "$(hid_ask "$r" "$row" "${BOB[@]}")"
}
hidden_large_leg() { # hidden_large_leg <mode>
  say "[$1] a hidden value is not named in tooLarge (ADR-0240)"
  hidden_large_lang "$1" js
  if [ -f "$PY_RUNNER" ]; then hidden_large_lang "$1" py; else bad "[$1] the Python runner is not built (scripts/build-py-runner.sh)"; fi
}

# Everything above only defines; the legs start here, after the one the pg-only switch runs alone.
if [ -n "${RESTACT_QUERY_TEST_ONLY_PG:-}" ]; then pg_legs; finish; exit 0; fi

say "Discovery advertises the ADR-0071 feature token"
start_host || exit 1
body "discovery advertises verb-object-query" '"verb-object-query"' "$B/.well-known/restact"
# The HTTP-plane token (ADR-0038) is a DIFFERENT capability and stays advertised — the
# two must never be conflated, which is why the verb tier got its own name.
body "discovery still advertises object-query" '"object-query"'     "$B/.well-known/restact"
body "discovery advertises object-listing-prefix" '"object-listing-prefix"' "$B/.well-known/restact"

matrix "inproc"
typed_query_matrix "inproc"
select_leg "inproc"
big_rows_leg "inproc"
# obj.query shows an object to a caller who may both read it and list it (ADR-0228). Runs as alice and bob.
list_leg() { # list_leg <mode>
  local m="$1" AL=(-H "Authorization: Bearer $(mint alice)") BO=(-H "Authorization: Bearer $(mint bob)") J=(-H 'Content-Type: application/json')
  say "[$m] a query asks who may list as well as who may read"
  code "[$m] alice deploys q:lst" 201 "${AL[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/act/modules?verb=q:lst&exec=public&kind=function&lang=text/javascript&$WALL"
  code "[$m] alice seeds listed/both"   201 "${AL[@]}" "${J[@]}" -X PUT --data '{"body":"both","$policy":{"read":["owner","sub:bob"],"list":["owner","sub:bob"]}}' "$B/act/listed/both"
  code "[$m] alice seeds listed/hidden" 201 "${AL[@]}" "${J[@]}" -X PUT --data '{"body":"hidden","$policy":{"read":["owner","sub:bob"],"list":["owner"]}}' "$B/act/listed/hidden"
  code "[$m] alice seeds listed/named"  201 "${AL[@]}" "${J[@]}" -X PUT --data '{"body":"named","$policy":{"read":["owner"],"list":["owner","sub:bob"]}}' "$B/act/listed/named"
  qbody  "[$m] control: alice, on every list, gets listed/hidden" '"path":"listed/hidden"' q:lst '{"prefix":"listed/","limit":50}' "${AL[@]}"
  qbody  "[$m] control: ... and listed/named" '"path":"listed/named"' q:lst '{"prefix":"listed/","limit":50}' "${AL[@]}"
  qbody  "[$m] bob gets the object he may read and list" '"path":"listed/both"' q:lst '{"prefix":"listed/","limit":50}' "${BO[@]}"
  qnbody "[$m] ... not the one he may only read" 'listed/hidden' q:lst '{"prefix":"listed/","limit":50}' "${BO[@]}"
  qnbody "[$m] ... nor the one he may only list" 'listed/named' q:lst '{"prefix":"listed/","limit":50}' "${BO[@]}"
  code   "[$m] the one he may only read opens by its path" 200 "${BO[@]}" "$B/act/listed/hidden"
}

query_names_leg "inproc"
cap_leg
wide_rows_leg "inproc"
verb_page_leg "inproc"

say "ACL parity under HS256 auth — the query never widens authority"
command -v openssl >/dev/null 2>&1 || { echo "skip: ACL leg needs openssl to mint JWTs"; }
if command -v openssl >/dev/null 2>&1; then
  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  A=(-H "Authorization: Bearer $(mint alice)")
  BOB=(-H "Authorization: Bearer $(mint bob)")

  code "deploy q:one as alice" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/act/modules?verb=q:one&exec=public&kind=function&lang=text/javascript&$WALL"
  # Two owner-only objects and one public one, all under the same prefix.
  code "alice seeds vault/1"   201 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"s1","$policy":{"read":["owner"]}}' "$B/act/vault/1"
  code "alice seeds vault/2"   201 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"s2","$policy":{"read":["owner"]}}' "$B/act/vault/2"
  code "alice seeds vault/3"   201 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"open","$policy":{"read":["public"]}}' "$B/act/vault/3"

  qbody "owner's query sees s1"          '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}' "${A[@]}"
  qbody "owner's query sees s2"          '"body":"s2"'   q:one '{"prefix":"vault/","limit":50}' "${A[@]}"
  qnbody "non-owner's query hides s1"    '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qnbody "non-owner's query hides s2"    '"body":"s2"'   q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qbody "non-owner still sees the public one" '"body":"open"' q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qnbody "and not the private paths"     'vault/1'       q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  # The one-at-a-time path the query accelerates agrees, so the binding is parity: the
  # data plane refuses the read outright (404 — a read-denied object does not confirm
  # its own existence) and the query simply omits the row.
  code "non-owner GET vault/1 refused"   404 "${BOB[@]}" "$B/act/vault/1"
  # A predicate on a read-denied value is no oracle: it matches nothing for bob and
  # matches for alice — the filter runs on the READABLE map, after the ACL.
  qbody "denied predicate matches nothing" '"objects":[]' q:one '{"prefix":"vault/","predicate":{"key":"body","value":"s1"},"limit":50}' "${BOB[@]}"
  qbody "owner's identical predicate hits" '"path":"vault/1"' q:one '{"prefix":"vault/","predicate":{"key":"body","value":"s1"},"limit":50}' "${A[@]}"
  # Anonymous is a principal too — deny-by-default reaches it identically.
  qnbody "anonymous query hides s1"      '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}'

  say "Sealed cursors are bound to the caller (restact#291)"
  code "deploy q:cur as alice"  201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_CUR" "$B/act/modules?verb=q:cur&exec=public&kind=function&lang=text/javascript&$WALL"
  ACUR="$(q q:cur '{"prefix":"vault/","limit":1}' "${A[@]}")"
  case "$ACUR" in *orderValue*) ok "alice's page returns a cursor";; *) bad "alice's page must return a cursor, got '$ACUR'";; esac
  qbody "alice resumes her own cursor"  'vault/2' q:one "{\"prefix\":\"vault/\",\"limit\":1,\"cursor\":$ACUR}" "${A[@]}"
  qrefused "bob threading alice's cursor" q:one "{\"prefix\":\"vault/\",\"limit\":1,\"cursor\":$ACUR}" "${BOB[@]}"
  qrefused "anonymous threading alice's cursor" q:one "{\"prefix\":\"vault/\",\"limit\":1,\"cursor\":$ACUR}"

  # runs_as=owner: the verb queries as alice (its owner), so the cursor it hands bob is
  # sealed under alice. It is accepted back by the same runs-as principal only.
  code "alice deploys q:own (runs_as=owner)"  201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/act/modules?verb=q:own&runs_as=owner&exec=public&kind=function&lang=text/javascript&$WALL"
  code "alice deploys q:ownc (runs_as=owner)" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_CUR" "$B/act/modules?verb=q:ownc&runs_as=owner&exec=public&kind=function&lang=text/javascript&$WALL"
  BCUR="$(q q:ownc '{"prefix":"vault/","limit":1}' "${BOB[@]}")"
  case "$BCUR" in *orderValue*) ok "bob gets a cursor from the runs_as=owner verb";; *) bad "bob must get a cursor from q:ownc, got '$BCUR'";; esac
  qbody "bob threads it back into q:own, the next row follows" 'vault/2' q:own "{\"prefix\":\"vault/\",\"limit\":1,\"cursor\":$BCUR}" "${BOB[@]}"
  qrefused "bob threads it into q:one (runs as bob)" q:one "{\"prefix\":\"vault/\",\"limit\":1,\"cursor\":$BCUR}" "${BOB[@]}"
  qbody "alice threads it into q:one (runs as alice)" 'vault/2' q:one "{\"prefix\":\"vault/\",\"limit\":1,\"cursor\":$BCUR}" "${A[@]}"

  # The listing token, same binding.
  LTOK="$(curl -gs "${A[@]}" "$B/act?pageSize=1" | pagetok_of)"
  urlsafe "alice's listing token is url-safe" "$LTOK"
  code "alice resumes her listing token" 200 "${A[@]}" "$B/act?pageSize=1&pageToken=$LTOK"
  code "bob presenting alice's listing token" 400 "${BOB[@]}" "$B/act?pageSize=1&pageToken=$LTOK"
  body "and it names invalid-input" 'invalid-input' "${BOB[@]}" "$B/act?pageSize=1&pageToken=$LTOK"

  # A prefix only narrows: bob's prefixed listing omits alice's owner-only rows (restact#456).
  body  "bob's prefix=vault/ listing still shows the public row" '"path":"vault/3"' "${BOB[@]}" "$B/act?prefix=vault/"
  nbody "bob's prefix=vault/ listing omits vault/1"             '"path":"vault/1"' "${BOB[@]}" "$B/act?prefix=vault/"
  nbody "bob's prefix=vault/ listing omits vault/2"             '"path":"vault/2"' "${BOB[@]}" "$B/act?prefix=vault/"
  body  "alice's prefix=vault/ listing shows vault/1"           '"path":"vault/1"' "${A[@]}" "$B/act?prefix=vault/"

  order_scope_leg "inproc"
  row_dependent_leg "inproc"
  list_leg "inproc"
  hidden_large_leg "inproc"
fi

say "Under process isolation (the capability runs in the worker over the same store)"
start_host RESTACT_ISOLATION=process || exit 1
matrix "isolation"
typed_query_matrix "isolation"
select_leg "isolation"
big_rows_leg "isolation"
query_names_leg "isolation"
wide_rows_leg "isolation"
verb_page_leg "isolation"

say "The isolation worker only LOADS the page-token key (never creates it)"
KEYFILE="$DATA/store/page-token.key"
ITOK="$(curl -gs "$B/act?pageSize=1" | pagetok_of)"
urlsafe "[worker] a listing token to carry across the key removal" "$ITOK"
rm -f "$KEYFILE"   # -f: the file does not exist before the fix
c="$(curl -gs -o /dev/null -w '%{http_code}' -G --data-urlencode 'input={"prefix":"t/rows/","limit":2}' "$B/act/q:one")"
case "$c" in 5??) ok "[worker] with the key removed a worker invocation fails (HTTP $c)";; *) bad "[worker] a worker invocation without the key must fail 5xx, got HTTP $c";; esac
[ ! -e "$KEYFILE" ] && ok "[worker] the worker created no key" || bad "[worker] $KEYFILE was re-created by a request path"
code "[worker] the server still lists (it holds the key in memory)" 200 "$B/act?pageSize=1"
code "[worker] and still accepts its own earlier token"             200 "$B/act?pageSize=1&pageToken=$ITOK"
KEEP_DATA=1 start_host RESTACT_ISOLATION=process || exit 1
if [ -f "$KEYFILE" ]; then
  [ "$(file_size "$KEYFILE")" = 32 ] && ok "[worker] a restart re-creates a 32-byte key" || bad "[worker] key file is not 32 bytes"
  [ "$(file_mode "$KEYFILE")" = 600 ] && ok "[worker] with mode 600" || bad "[worker] key file mode is $(file_mode "$KEYFILE"), want 600"
else
  bad "[worker] a restart must re-create $KEYFILE"
fi
qbody "[worker] after the restart q:one answers again" '"objects"' q:one '{"prefix":"t/rows/","limit":2}'

if command -v openssl >/dev/null 2>&1; then
  start_host RESTACT_ISOLATION=process RESTACT_JWT_SECRET="$SECRET" || exit 1
  order_scope_leg "isolation"
  row_dependent_leg "isolation"
  list_leg "isolation"
  hidden_large_leg "isolation"

  # Last, because seeding the rows costs the most: seeded once under atomic-invocation, then checked by a
  # default-consistency host and by an isolating host over the same data directory.
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_CONSISTENCY=atomic-invocation || exit 1
  scan_bound_leg "seed" seed
  KEEP_DATA=1 start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  scan_bound_leg "inproc" check
  KEEP_DATA=1 start_host RESTACT_ISOLATION=process RESTACT_JWT_SECRET="$SECRET" || exit 1
  scan_bound_leg "isolation" check
fi

pg_legs

finish
