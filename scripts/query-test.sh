#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Verb-tier object query (ADR-0071) — the `object.query` capability method and its
# `obj.query(opts)` JavaScript binding.
#
# The host has owned an ordered, prefix-scoped, ACL-filtered, cursor-paginated object
# query since ADR-0053 (`Executor::query_objects`), but only the HTTP plane (`GET /v1`)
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
#       which re-opens the same store).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-query.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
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
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-query.XXXXXX")"
  # ADR-0113: an authenticated host defaults to strict; this script's fixtures deploy onto absent objects, so pin implicit (measured: 409 on every deploy otherwise)
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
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
q() { local verb="$1" input="$2"; shift 2; curl -gs -G --data-urlencode "input=$input" "$@" "$B/v1/$verb"; }
qbody() { local d="$1" w="$2" verb="$3" input="$4"; shift 4; local g; g="$(q "$verb" "$input" "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
qnbody() { local d="$1" w="$2" verb="$3" input="$4"; shift 4; local g; g="$(q "$verb" "$input" "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

matrix() {
  local p="$1"

  say "[$p] deploy the query verbs (functions — a pure read is not a side effect)"
  code "[$p] deploy q:one"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE"   "$B/v1/modules?verb=q:one&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy q:shape" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_SHAPE" "$B/v1/modules?verb=q:shape&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy q:walk"  201 -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_WALK"  "$B/v1/modules?verb=q:walk&kind=function&lang=text/javascript&$WALL"

  # `ord` is zero-padded so lexicographic == numeric — the only kind of ordering
  # ADR-0071 says is honest to push down to a string-typed store.
  say "[$p] seed 12 rows (ord zero-padded, slot cycling A/B/C)"
  local i k s
  for i in $(seq 0 11); do
    k="$(printf '%04d' "$i")"
    case $((i % 3)) in 0) s=A;; 1) s=B;; *) s=C;; esac
    curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' \
      --data "{\"ord\":\"$k\",\"slot\":\"$s\"}" "$B/v1/t/rows/$k"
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
  code "[$p] seed a sibling tree" 204 -X PUT -H 'Content-Type: application/json' --data '{"ord":"9999"}' "$B/v1/other/1"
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
}

cap_leg() { # the per-call limit cap — seeded once, in the in-process leg only
  say "[cap] seed $((CAP + 5)) objects (the cap is $CAP)"
  seq -f 'big/%04g' 0 $((CAP + 4)) | xargs -P 8 -I{} \
    curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' --data '{"v":"x"}' "$B/v1/{}"
  # Seed verification rides the binding itself: a chunked walk is the only way to see
  # more than one cap's worth at all (`GET /v1` clamps its own page to the same bound),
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
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "Discovery advertises the ADR-0071 feature token"
start_host || exit 1
body "discovery advertises verb-object-query" '"verb-object-query"' "$B/.well-known/restact"
# The HTTP-plane token (ADR-0038) is a DIFFERENT capability and stays advertised — the
# two must never be conflated, which is why the verb tier got its own name.
body "discovery still advertises object-query" '"object-query"'     "$B/.well-known/restact"
matrix "inproc"
cap_leg

say "ACL parity under HS256 auth — the query never widens authority"
command -v openssl >/dev/null 2>&1 || { echo "skip: ACL leg needs openssl to mint JWTs"; }
if command -v openssl >/dev/null 2>&1; then
  SECRET="query-test-secret-$$"
  b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
    h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
    p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
    sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
    printf '%s.%s.%s' "$h" "$p" "$sig"; }
  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  A=(-H "Authorization: Bearer $(mint alice)")
  BOB=(-H "Authorization: Bearer $(mint bob)")

  code "deploy q:one as alice" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$Q_ONE" "$B/v1/modules?verb=q:one&exec=public&kind=function&lang=text/javascript&$WALL"
  # Two owner-only objects and one public one, all under the same prefix.
  code "alice seeds vault/1"   204 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"s1","$policy":{"read":["owner"]}}' "$B/v1/vault/1"
  code "alice seeds vault/2"   204 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"s2","$policy":{"read":["owner"]}}' "$B/v1/vault/2"
  code "alice seeds vault/3"   204 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"open","$policy":{"read":["public"]}}' "$B/v1/vault/3"

  qbody "owner's query sees s1"          '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}' "${A[@]}"
  qbody "owner's query sees s2"          '"body":"s2"'   q:one '{"prefix":"vault/","limit":50}' "${A[@]}"
  qnbody "non-owner's query hides s1"    '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qnbody "non-owner's query hides s2"    '"body":"s2"'   q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qbody "non-owner still sees the public one" '"body":"open"' q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qnbody "and not the private paths"     'vault/1'       q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  # The one-at-a-time path the query accelerates agrees, so the binding is parity: the
  # data plane refuses the read outright (404 — a read-denied object does not confirm
  # its own existence) and the query simply omits the row.
  code "non-owner GET vault/1 refused"   404 "${BOB[@]}" "$B/v1/vault/1"
  # A predicate on a read-denied value is no oracle: it matches nothing for bob and
  # matches for alice — the filter runs on the READABLE map, after the ACL.
  qbody "denied predicate matches nothing" '"objects":[]' q:one '{"prefix":"vault/","predicate":{"key":"body","value":"s1"},"limit":50}' "${BOB[@]}"
  qbody "owner's identical predicate hits" '"path":"vault/1"' q:one '{"prefix":"vault/","predicate":{"key":"body","value":"s1"},"limit":50}' "${A[@]}"
  # Anonymous is a principal too — deny-by-default reaches it identically.
  qnbody "anonymous query hides s1"      '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}'
fi

say "Under process isolation (the capability runs in the worker over the same store)"
start_host RESTACT_ISOLATION=process || exit 1
matrix "isolation"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
