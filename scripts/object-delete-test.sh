#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Verb-side object delete and binary-value removal (restactd#2234): object.delete / delete-at (feature
# object-delete) and object.remove-bytes / remove-bytes-at (feature object-binary-write), over HTTP.
#
# Legs (each boots its own HS256 host, with policy inheritance on):
#   in-process, implicit binding, conditional | in-process, strict binding, conditional |
#   in-process, implicit binding, atomic-invocation | RESTACT_ISOLATION=process, implicit | process, strict |
#   process, implicit, atomic-invocation |
#   PostgreSQL, in process and isolated (when RESTACT_DATABASE_URL, an admin URL, is set; a fresh database per leg).
# Sections per leg: discovery; delete-at and bound delete (success, 404, 403); trap-after-delete per
# consistency level; write-after-delete conflict; strict binding refusal and pattern-record delete; the
# shared state of a bound verb per binding mode; governing anchor; one onDelete event and one onDelete hook run; remove-bytes (content type flips, no-op ETag).
# Repeated-delete legs: under strict binding, a DELETE at a path with no object removes the verb left there.
# Blob-ledger legs (ADR-0152 D3, under a 100-byte RESTACT_QUOTA_STORAGE_BYTES, with RESTACT_DEMO_NATIVE=1): a blob the
# invocation tree committed stays charged to it after a wasm or a native child removes it, and after a child whose
# delete committed and whose shared write then failed.
# The Wasm cells need examples/obj-remove-probe (scripts/build-examples.sh); the hook cell needs the JS runner.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
JA='Content-Type: application/json'
# RESTACT_DATABASE_URL (an admin URL on a PostgreSQL server) turns on the PostgreSQL leg. It is taken out of the
# environment so every other host start stays on its data directory.
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"; PG_DB=; PG_N=0; PG_URL=; unset RESTACT_DATABASE_URL
if [ -z "$PG_ADMIN_URL" ] && [ -n "${RESTACT_TEST_REQUIRE_PG:-}" ]; then
  echo "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"; exit 2
fi
PASS=0; FAIL=0; SKIPPED=0; HOST=; DATA=; run_dir_init object-delete; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
RM_PROBE=examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm
SECRET="object-delete-secret-$$-padding-to-32-bytes"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
skip() { SKIPPED=$((SKIPPED+1)); printf '  \033[33mSKIP\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d - wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d - wanted *$w*, got '$g'";; esac; }
has() { case "$3" in *"$2"*) ok "$1";; *) bad "$1 - wanted *$2*, got '$3'";; esac; }
hasnt() { case "$3" in *"$2"*) bad "$1 - '$2' unexpectedly present in '$3'";; *) ok "$1";; esac; }
eq() { [ "$2" = "$3" ] && ok "$1" || bad "$1 - '$2' vs '$3'"; }
etag_of() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}'; }
ctype_of() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk 'tolower($1)=="content-type:"{print $2}'; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
pg_sql() { # one SQL statement against the admin database
  if command -v psql >/dev/null 2>&1; then
    psql "$PG_ADMIN_URL" -tAc "$1" 2>&1
  else
    docker run --rm --network host postgres:16@sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084 psql "$PG_ADMIN_URL" -tAc "$1" 2>&1
  fi
}
# pg_fresh_db: drop the previous leg's database, create an empty one, and set PG_URL to it.
pg_fresh_db() {
  local base="${PG_ADMIN_URL%%\?*}" q=''
  [ "$base" != "$PG_ADMIN_URL" ] && q="?${PG_ADMIN_URL#*\?}"
  [ -n "$PG_DB" ] && pg_sql "DROP DATABASE IF EXISTS $PG_DB WITH (FORCE)" >/dev/null
  PG_N=$((PG_N+1)); PG_DB="odpg$$_$PG_N"
  pg_sql "CREATE DATABASE $PG_DB" >/dev/null || return 1
  PG_URL="${base%/*}/$PG_DB$q"
}
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$PG_DB" ] && pg_sql "DROP DATABASE IF EXISTS $PG_DB WITH (FORCE)" >/dev/null; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  stop_host
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "something already answers on $B; refusing to reuse it"; return 1; }
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-odel.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  test_host_adopt "$HOST" "$RESTACT_TEST_PORT" 2>/dev/null || true
  for _ in $(seq 1 3000); do
    curl -sf "$B/healthz" >/dev/null 2>&1 && return 0
    kill -0 "$HOST" 2>/dev/null || break
    sleep 0.1
  done
  bad "host failed to start (see $LOG)"; stop_host; return 1
}

mint() { RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub "$1"; }

say "Build host"
if [ -n "$PG_ADMIN_URL" ]; then
  command -v psql >/dev/null 2>&1 || command -v docker >/dev/null 2>&1 || { echo "RESTACT_DATABASE_URL is set but neither psql nor docker is available"; exit 2; }
  cargo build -p restactd --features postgres >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
else
  cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
fi
HAVE_JS=0; [ -f "$JS_RUNNER" ] && HAVE_JS=1
if [ "$HAVE_JS" = 0 ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "FAIL: JS runner missing ($JS_RUNNER) and RESTACT_REQUIRE_JS=1" >&2; exit 2; fi
[ -f "$RM_PROBE" ] || { echo "FAIL: obj-remove-probe is not built ($RM_PROBE): run scripts/build-examples.sh" >&2; exit 2; }

# probe TOKEN OBJECT OPS: run the Wasm probe's script on OBJECT as TOKEN's subject (one command per line).
probe() { curl -gs -X POST -H "Authorization: Bearer $1" -H 'Content-Type: text/plain' --data-binary "$3" "$B/act/$2:wrun"; }
# wait_line PATTERN FILE: up to 3 s; the cell that reads the file reports a line that never came.
wait_line() { for _ in $(seq 1 30); do grep -q "$1" "$2" 2>/dev/null && return 0; sleep 0.1; done; return 1; }
put() { curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $1" -H "$JA" -d "$3" "$B/act/$2"; }
OPEN='"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
PUBREAD='"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}'
OWNONLY='"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}'
ANCHOR='"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}'
NL=$'\n'

delete_matrix() {
  local p="$1" level="$2" binding="$3" A B2 line abs hid sse e0 e1
  A="$(mint alice)"; B2="$(mint bob)"
  local AH=(-H "Authorization: Bearer $A") BH=(-H "Authorization: Bearer $B2")
  say "[$p] discovery and setup"
  body "[$p] discovery advertises object-delete" '"object-delete"' "$B/.well-known/restact"
  body "[$p] discovery advertises object-binary-write" '"object-binary-write"' "$B/.well-known/restact"
  code "[$p] seed the pattern's root $p" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$OPEN"'}' "$B/act/$p"
  code "[$p] deploy the probe as $p/{id}:wrun" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
    "$B/act/modules?verb=$p/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"
  code "[$p] seed $p/home" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$OPEN"'}' "$B/act/$p/home"

  say "[$p] delete-at and bound delete"
  put "$A" "$p/t1" '{"a":"1",'"$OPEN"'}' >/dev/null
  line="$(probe "$A" "$p/home" "delat $p/t1${NL}getat $p/t1 a")"
  eq "[$p] owner's delat deletes, a later read sees none" "ok${NL}<none>" "$line"
  code "[$p] the data plane agrees: GET is 404" 404 "${AH[@]}" "$B/act/$p/t1"
  abs="$(probe "$A" "$p/home" "delat $p/free")"
  has "[$p] delat of a free path is not-found" "ERR:not-found" "$abs"
  put "$A" "$p/hidden" '{"a":"1",'"$OWNONLY"'}' >/dev/null
  hid="$(probe "$B2" "$p/home" "delat $p/hidden")"
  abs="$(probe "$B2" "$p/home" "delat $p/free")"
  eq "[$p] a non-reader gets the free-path answer" "${abs//$p\/free/<P>}" "${hid//$p\/hidden/<P>}"
  code "[$p] ...and the hidden object stands" 200 "${AH[@]}" "$B/act/$p/hidden"
  put "$A" "$p/readable" '{"a":"1",'"$PUBREAD"'}' >/dev/null
  has "[$p] a reader without delete authority is forbidden" "ERR:forbidden" "$(probe "$B2" "$p/home" "delat $p/readable")"
  code "[$p] ...and the object stands" 200 "${AH[@]}" "$B/act/$p/readable"
  has "[$p] an unaddressable path is forbidden" "ERR:forbidden" "$(probe "$A" "$p/home" "delat @shared/x")"
  put "$A" "$p/t2" '{"a":"1",'"$OPEN"'}' >/dev/null
  eq "[$p] a bound del succeeds" "ok" "$(probe "$A" "$p/t2" "del")"
  code "[$p] ...and GET is 404" 404 "${AH[@]}" "$B/act/$p/t2"

  say "[$p] trap after delete ($level)"
  put "$A" "$p/t3" '{"a":"1",'"$OPEN"'}' >/dev/null
  probe "$A" "$p/t3" "del${NL}fail" >/dev/null
  code "[$p] a trap after a bound del leaves the object" 200 "${AH[@]}" "$B/act/$p/t3"
  put "$A" "$p/t4" '{"a":"1",'"$OPEN"'}' >/dev/null
  probe "$A" "$p/home" "delat $p/t4${NL}fail" >/dev/null
  if [ "$level" = atomic-invocation ]; then
    code "[$p] atomic: a trap after delat leaves the object" 200 "${AH[@]}" "$B/act/$p/t4"
  else
    code "[$p] conditional: delat commits at the call, a later trap keeps it deleted" 404 "${AH[@]}" "$B/act/$p/t4"
  fi
  put "$A" "$p/t5" '{"a":"1",'"$OPEN"'}' >/dev/null
  has "[$p] a write after a bound del is a conflict" "ERR:conflict" "$(probe "$A" "$p/t5" "del${NL}set x 1" | tail -n1)"
  put "$A" "$p/t6" '{"a":"1",'"$OPEN"'}' >/dev/null
  has "[$p] a second del is not-found" "ERR:not-found" "$(probe "$A" "$p/t6" "del${NL}del" | tail -n1)"

  say "[$p] strict binding and records under a pattern ($binding)"
  put "$A" "$p/sx" '{"a":"1",'"$OPEN"'}' >/dev/null
  code "[$p] deploy $p/sx:v" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
    "$B/act/modules?verb=$p/sx:v&kind=action&exec=public&object=allow&$WALL"
  if [ "$binding" = strict ]; then
    has "[$p] strict: a caller without delete authority never sees object-binding" "ERR:forbidden" "$(probe "$B2" "$p/home" "delat $p/sx")"
    line="$(probe "$A" "$p/home" "delat $p/sx")"
    has "[$p] strict: delat of an object with a bound verb is object-binding" "ERR:object-binding" "$line"
    hasnt "[$p] strict: the detail names no verb" "sx:v" "$line"
    code "[$p] strict: the object remains" 200 "${AH[@]}" "$B/act/$p/sx"
    code "[$p] strict: the verb remains" 200 "${AH[@]}" "$B/act/$p/sx:v/code"
    code "[$p] create $p/notes (the strict deploy gate wants the root)" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$OPEN"'}' "$B/act/$p/notes"
    code "[$p] deploy $p/notes/{id}:archive" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
      "$B/act/modules?verb=$p/notes/%7Bid%7D:archive&kind=action&exec=public&object=allow&$WALL"
    put "$A" "$p/notes/42" '{"a":"1",'"$OPEN"'}' >/dev/null
    eq "[$p] strict: a record under a pattern deletes" "ok" "$(probe "$A" "$p/home" "delat $p/notes/42")"
    code "[$p] strict: and the pattern verb remains" 200 "${AH[@]}" "$B/act/$p/notes/%7Bid%7D:archive/code"
  else
    eq "[$p] implicit: delat succeeds with a bound verb" "ok" "$(probe "$A" "$p/home" "delat $p/sx")"
    code "[$p] implicit: the object is gone" 404 "${AH[@]}" "$B/act/$p/sx"
  fi

  say "[$p] the shared state of a verb bound to the deleted object ($binding)"
  shared_verb() { # shared_verb: deploy $p/shd:wrun and declare its shared cnt
    code "[$p] deploy $p/shd:wrun" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
      "$B/act/modules?verb=$p/shd:wrun&kind=action&exec=public&object=allow&$WALL"
    code "[$p] $p/shd:wrun declares the shared cnt" 204 "${AH[@]}" -X PUT -H "$JA" \
      -d '{"dataProperties":[{"name":"cnt","scope":"shared","acl":{"read":["public"],"write":["public"]}}]}' "$B/act/$p/shd:wrun/props"
  }
  put "$A" "$p/shd" '{"a":"1",'"$OPEN"'}' >/dev/null
  shared_verb
  eq "[$p] the verb stores its shared cnt" "ok" "$(probe "$A" "$p/shd" "set cnt 5")"
  eq "[$p] control: and reads it back" "5" "$(probe "$A" "$p/shd" "get cnt")"
  code "[$p] the data plane deletes $p/shd" 204 "${AH[@]}" -X DELETE "$B/act/$p/shd"
  code "[$p] $p/shd is created again" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"a":"1",'"$OPEN"'}' "$B/act/$p/shd"
  if [ "$binding" = strict ]; then
    shared_verb
    eq "[$p] strict: the verb went with the object, and so did its shared state" "<none>" "$(probe "$A" "$p/shd" "get cnt")"
    pattern_verb() { # pattern_verb: deploy $p/shp/{id}:wrun and declare its shared cnt
      code "[$p] deploy $p/shp/{id}:wrun" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
        "$B/act/modules?verb=$p/shp/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"
      code "[$p] $p/shp/{id}:wrun declares the shared cnt" 204 "${AH[@]}" -X PUT -H "$JA" \
        -d '{"dataProperties":[{"name":"cnt","scope":"shared","acl":{"read":["public"],"write":["public"]}}]}' "$B/act/$p/shp/%7Bid%7D:wrun/props"
    }
    put "$A" "$p/shp" '{"a":"1",'"$OPEN"'}' >/dev/null
    pattern_verb
    put "$A" "$p/shp/1" '{"a":"1",'"$OPEN"'}' >/dev/null
    eq "[$p] strict: the pattern's verb stores its shared cnt" "ok" "$(probe "$A" "$p/shp/1" "set cnt 5")"
    code "[$p] strict: a stored object holds the shared cnt's rule" 409 "${AH[@]}" -X DELETE "$B/act/$p/shp/%7Bid%7D:wrun/code"
    curl -gs -o /dev/null "${AH[@]}" -X DELETE "$B/act/$p/shp/1"
    code "[$p] strict: that verb is removed" 204 "${AH[@]}" -X DELETE "$B/act/$p/shp/%7Bid%7D:wrun/code"
    put "$A" "$p/shp/1" '{"a":"1",'"$OPEN"'}' >/dev/null
    pattern_verb
    eq "[$p] strict: control: removing the verb alone keeps the state" "5" "$(probe "$A" "$p/shp/1" "get cnt")"
    curl -gs -o /dev/null "${AH[@]}" -X DELETE "$B/act/$p/shp/1"
    code "[$p] strict: the verb is removed again" 204 "${AH[@]}" -X DELETE "$B/act/$p/shp/%7Bid%7D:wrun/code"
    put "$A" "$p/shp/1" '{"a":"1",'"$OPEN"'}' >/dev/null
    eq "[$p] strict: a verb deletes $p/shp" "ok" "$(probe "$A" "$p/home" "delat $p/shp")"
    code "[$p] $p/shp is created again" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"a":"1",'"$OPEN"'}' "$B/act/$p/shp"
    pattern_verb
    eq "[$p] strict: the delete cleared the state a removed verb left at the pattern" "<none>" "$(probe "$A" "$p/shp/1" "get cnt")"
  else
    eq "[$p] implicit: the verb stayed, and so did its shared state" "5" "$(probe "$A" "$p/shd" "get cnt")"
    eq "[$p] implicit: a verb deletes $p/shd" "ok" "$(probe "$A" "$p/home" "delat $p/shd")"
    code "[$p] $p/shd is created once more" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"a":"1",'"$OPEN"'}' "$B/act/$p/shd"
    eq "[$p] implicit: the shared state outlives a verb's delete too" "5" "$(probe "$A" "$p/shd" "get cnt")"
    eq "[$p] implicit: a frame deletes its object, then writes the shared cnt" "ok${NL}ok" "$(probe "$A" "$p/shd" "del${NL}set cnt 7")"
    code "[$p] $p/shd is created a last time" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"a":"1",'"$OPEN"'}' "$B/act/$p/shd"
    eq "[$p] implicit: that write is kept" "7" "$(probe "$A" "$p/shd" "get cnt")"
  fi

  say "[$p] governing anchor"
  put "$A" "$p/anc" '{"k":"v",'"$ANCHOR"'}' >/dev/null
  put "$A" "$p/anc/kid" '{"k":"v"}' >/dev/null
  has "[$p] a governed descendant refuses delat" "ERR:governing-anchor" "$(probe "$A" "$p/home" "delat $p/anc")"
  code "[$p] the data plane refuses alike" 409 "${AH[@]}" -X DELETE "$B/act/$p/anc"
  code "[$p] nothing was removed" 200 "${AH[@]}" "$B/act/$p/anc"
  put "$A" "$p/anc2" '{"k":"v",'"$ANCHOR"'}' >/dev/null
  eq "[$p] a marked anchor with nothing below deletes" "ok" "$(probe "$A" "$p/home" "delat $p/anc2")"
  code "[$p] ...and is gone" 404 "${AH[@]}" "$B/act/$p/anc2"

  say "[$p] one onDelete event"
  put "$A" "$p/ev" '{"a":"1",'"$OPEN"'}' >/dev/null
  curl -gsN -H "Authorization: Bearer $A" -H 'Accept: text/event-stream' --max-time 6 "$B/act/$p/ev" >"$RUN_DIR/sse-$p.txt" 2>/dev/null &
  sse=$!
  sleep 1
  probe "$A" "$p/home" "delat $p/ev" >/dev/null
  wait "$sse" 2>/dev/null
  eq "[$p] a subscriber sees exactly one onDelete" "1" "$(grep -c '^event: onDelete' "$RUN_DIR/sse-$p.txt")"

  say "[$p] children then their marked anchor, in one run"
  put "$A" "$p/cta" '{"k":"v",'"$ANCHOR"'}' >/dev/null
  put "$A" "$p/cta/k1" '{"k":"v"}' >/dev/null
  put "$A" "$p/cta/k2" '{"k":"v"}' >/dev/null
  curl -gsN -H "Authorization: Bearer $A" -H 'Accept: text/event-stream' --max-time 6 "$B/act/$p/cta/k1" >"$RUN_DIR/sse-$p-k1.txt" 2>/dev/null &
  sse_k1=$!
  curl -gsN -H "Authorization: Bearer $A" -H 'Accept: text/event-stream' --max-time 6 "$B/act/$p/cta/k2" >"$RUN_DIR/sse-$p-k2.txt" 2>/dev/null &
  sse_k2=$!
  sleep 1
  eq "[$p] children then anchor all delete" "ok${NL}ok${NL}ok" "$(probe "$A" "$p/home" "delat $p/cta/k1${NL}delat $p/cta/k2${NL}delat $p/cta")"
  wait "$sse_k1" "$sse_k2" 2>/dev/null
  for k in k1 k2; do
    eq "[$p] a subscriber on $k sees exactly one onDelete" "1" "$(grep -c '^event: onDelete' "$RUN_DIR/sse-$p-$k.txt")"
    eq "[$p] ...and no gap" "0" "$(grep -c '^event: gap' "$RUN_DIR/sse-$p-$k.txt")"
  done
  case "$p" in
    iso*|pg-iso*)
      put "$A" "$p/cta" '{"k":"again","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' >/dev/null
      put "$A" "$p/cta/k1" '{"k":"again"}' >/dev/null
      replay="$(curl -gsN -m 3 -H "Authorization: Bearer $B2" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/$p/cta/k1" 2>/dev/null || true)"
      hasnt "[$p] a re-creator's replay holds nothing of the deleted incarnation" "event: onDelete" "$replay"
      ;;
  esac

  # A deleted child's onDelete reaches only those its delete's read set admits: bob lost read before the delete.
  say "[$p] a deleted child's onDelete skips a reader who lost access"
  put "$A" "$p/gcta" '{"k":"v",'"$ANCHOR"'}' >/dev/null
  put "$A" "$p/gcta/k3" '{"k":"v","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}' >/dev/null
  curl -gsN -D "$RUN_DIR/sse-$p-ga.hdr" -H "Authorization: Bearer $A" -H 'Accept: text/event-stream' --max-time 10 "$B/act/$p/gcta/k3" >"$RUN_DIR/sse-$p-ga.txt" 2>/dev/null &
  sse_ga=$!
  curl -gsN -D "$RUN_DIR/sse-$p-gb.hdr" -H "Authorization: Bearer $B2" -H 'Accept: text/event-stream' --max-time 10 "$B/act/$p/gcta/k3" >"$RUN_DIR/sse-$p-gb.txt" 2>/dev/null &
  sse_gb=$!
  # The response headers follow the subscribe, so an event published after them reaches the stream.
  wait_line '^HTTP/.* 200' "$RUN_DIR/sse-$p-ga.hdr"
  wait_line '^HTTP/.* 200' "$RUN_DIR/sse-$p-gb.hdr"
  put "$A" "$p/gcta/k3" '{"k":"w","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}' >/dev/null
  # Delivered before the policy narrows, or the read gate withholds it.
  wait_line '^event: onChange' "$RUN_DIR/sse-$p-gb.txt"
  put "$A" "$p/gcta/k3" '{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' >/dev/null
  eq "[$p] child then anchor delete" "ok${NL}ok" "$(probe "$A" "$p/home" "delat $p/gcta/k3${NL}delat $p/gcta")"
  wait "$sse_ga" "$sse_gb" 2>/dev/null
  eq "[$p] the owner's stream sees one onDelete" "1" "$(grep -c '^event: onDelete' "$RUN_DIR/sse-$p-ga.txt")"
  eq "[$p] ...and no gap" "0" "$(grep -c '^event: gap' "$RUN_DIR/sse-$p-ga.txt")"
  eq "[$p] control: the other reader's stream was live" "1" "$(grep -c '^event: onChange' "$RUN_DIR/sse-$p-gb.txt")"
  eq "[$p] a reader who lost access gets no onDelete" "0" "$(grep -c '^event: onDelete' "$RUN_DIR/sse-$p-gb.txt")"
  eq "[$p] ...and no gap" "0" "$(grep -c '^event: gap' "$RUN_DIR/sse-$p-gb.txt")"

  if [ "$HAVE_JS" = 1 ]; then
    say "[$p] onDelete hook fires once"
    put "$A" "$p/hits" '{"n":"0","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' >/dev/null
    code "[$p] deploy the onDelete hook" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' \
      --data-binary 'function invoke(i){ var n=Number(obj.getAt("'"$p"'/hits","n")||"0")+1; obj.setAt("'"$p"'/hits","n",String(n)); return "ran"; }' \
      "$B/act/modules?verb=$p/%7Bid%7D:onDelete&kind=action&lang=text/javascript&exec=public&object=allow&$WALL"
    put "$A" "$p/hk" '{"a":"1",'"$OPEN"'}' >/dev/null
    probe "$A" "$p/home" "delat $p/hk" >/dev/null
    sleep 1
    body "[$p] the hook ran once" '"n":"1"' "${AH[@]}" "$B/act/$p/hits"
  else
    skip "[$p] onDelete hook: JS runner not built (scripts/build-js-runner.sh)"
  fi

  say "[$p] remove-bytes"
  code "[$p] binary PUT" 201 "${AH[@]}" -X PUT -H 'Content-Type: image/png' --data-binary 'png-bytes' "$B/act/$p/bin"
  eq "[$p] served as the stored type" "image/png" "$(ctype_of "${AH[@]}" "$B/act/$p/bin")"
  eq "[$p] rmb succeeds" "ok" "$(probe "$A" "$p/bin" "rmb")"
  has "[$p] GET serves JSON again" "application/json" "$(ctype_of "${AH[@]}" "$B/act/$p/bin")"
  code "[$p] the owner is kept: bob may not write it" 403 "${BH[@]}" -X PUT -H "$JA" -d '{"z":"1"}' "$B/act/$p/bin"
  put "$A" "$p/nobin" '{"a":"1",'"$OPEN"'}' >/dev/null
  e0="$(etag_of "${AH[@]}" "$B/act/$p/nobin")"
  eq "[$p] rmb with no blob succeeds" "ok" "$(probe "$A" "$p/nobin" "rmb")"
  e1="$(etag_of "${AH[@]}" "$B/act/$p/nobin")"
  eq "[$p] ...and leaves the ETag" "$e0" "$e1"
  put "$A" "$p/hid-bin" '{"a":"1",'"$OWNONLY"'}' >/dev/null
  hid="$(probe "$B2" "$p/home" "rmbat $p/hid-bin")"
  abs="$(probe "$B2" "$p/home" "rmbat $p/free-bin")"
  has "[$p] rmbat of a free path is not-found" "ERR:not-found" "$abs"
  eq "[$p] rmbat answers a non-reader as it does a free path" "${abs//$p\/free-bin/<P>}" "${hid//$p\/hid-bin/<P>}"
}

# restart_keep ENV...: a host over the SAME data dir (start_host wipes it), so the durable event log survives.
restart_keep() {
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >>"$LOG" 2>&1 &
  HOST=$!
  test_host_adopt "$HOST" "$RESTACT_TEST_PORT" 2>/dev/null || true
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to restart (see $LOG)"; return 1
}

# kill_switch_verb_checks LABEL ENV...: a verb's delete made while RESTACT_DISABLE_EVENTS is set still records its
# boundary when the parent's event log is durable (ADR-0156), in process and under isolation alike, so a later
# owner's replay holds nothing of the earlier one's.
kill_switch_verb_checks() {
  local p="$1" A M out; shift
  A="$(mint alice)"; M="$(mint mallory)"
  local AH=(-H "Authorization: Bearer $A") MH=(-H "Authorization: Bearer $M")
  local PUBW='"$policy":{"read":["public"],"write":["public"],"delete":["owner"]}'
  local BASE=(RESTACT_CONSISTENCY=conditional RESTACT_OBJECT_BINDING=implicit RESTACT_DURABLE_EVENTS=1)
  say "[$p] a verb delete under RESTACT_DISABLE_EVENTS still records its boundary (durable log)"
  start_host "${BASE[@]}" "$@" || return 1
  code "[$p] seed root ksw" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$PUBW"'}' "$B/act/ksw"
  code "[$p] deploy the probe" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
    "$B/act/modules?verb=ksw/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"
  code "[$p] seed ksw/home" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$PUBW"'}' "$B/act/ksw/home"
  code "[$p] alice creates ksw/x (events on)" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"k":"v",'"$OWNONLY"'}' "$B/act/ksw/x"
  restart_keep "${BASE[@]}" RESTACT_DISABLE_EVENTS=1 "$@" || return 1
  eq "[$p] alice's verb deletes ksw/x (events disabled)" "ok" "$(probe "$A" ksw/home "delat ksw/x")"
  code "[$p] mallory re-creates ksw/x (events disabled)" 201 "${MH[@]}" -X PUT -H "$JA" -d '{"k":"mine"}' "$B/act/ksw/x"
  restart_keep "${BASE[@]}" "$@" || return 1
  code "[$p] mallory updates ksw/x (events on)" 204 "${MH[@]}" -X PUT -H "$JA" -d '{"k":"mine2"}' "$B/act/ksw/x"
  out="$(curl -gsN -m 3 "${MH[@]}" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/ksw/x" 2>/dev/null || true)"
  has "[$p] control: mallory's replay shows her own onChange" "event: onChange" "$out"
  hasnt "[$p] nothing of alice's reached mallory's replay" "alice" "$out"
  hasnt "[$p] alice's onDelete is not in mallory's replay" "event: onDelete" "$out"
  stop_host
}

# repeated_delete_checks LABEL ENV...: under strict binding a DELETE of a path with no object removes the verbs left
# there, for a caller who may manage them. An implicit-binding host over the same data leaves the object's verb behind.
repeated_delete_checks() {
  local p="$1" A M; shift
  A="$(mint alice)"; M="$(mint mallory)"
  local AH=(-H "Authorization: Bearer $A") MH=(-H "Authorization: Bearer $M")
  local BASE=(RESTACT_CONSISTENCY=conditional)
  say "[$p] a repeated DELETE at a path with no object"
  start_host "${BASE[@]}" RESTACT_OBJECT_BINDING=strict "$@" || return 1
  code "[$p] seed rdel" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$OPEN"'}' "$B/act/rdel"
  code "[$p] deploy rdel:wrun" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
    "$B/act/modules?verb=rdel:wrun&kind=action&exec=public&object=allow&$WALL"
  restart_keep "${BASE[@]}" RESTACT_OBJECT_BINDING=implicit "$@" || return 1
  code "[$p] an implicit-binding delete removes the object" 204 "${AH[@]}" -X DELETE "$B/act/rdel"
  code "[$p] ...and leaves its verb" 200 "${AH[@]}" "$B/act/rdel:wrun/code"
  restart_keep "${BASE[@]}" RESTACT_OBJECT_BINDING=strict "$@" || return 1
  code "[$p] a caller who does not manage the verb gets not-found" 404 "${MH[@]}" -X DELETE "$B/act/rdel"
  code "[$p] ...and the verb stands" 200 "${AH[@]}" "$B/act/rdel:wrun/code"
  code "[$p] the manager's DELETE succeeds" 204 "${AH[@]}" -X DELETE "$B/act/rdel"
  code "[$p] ...and the verb is gone" 404 "${AH[@]}" "$B/act/rdel:wrun/code"
  code "[$p] a further DELETE is not-found" 404 "${AH[@]}" -X DELETE "$B/act/rdel"
  stop_host
}

# ledger_probe TOKEN OBJECT: as probe, with the script on stdin (a script may be larger than one argument).
ledger_probe() { curl -gs -X POST -H "Authorization: Bearer $1" -H 'Content-Type: text/plain' --data-binary @- "$B/act/$2:wrun"; }

# ledger_checks LABEL LEVEL ENV...: the tree's in-flight blob ledger over HTTP. Every script commits 70 bytes in a
# child, removes them in a second child and writes 70 more: 70 still pinned + 70 > 100, so the last line is quota.
ledger_checks() {
  local p="$1" level="$2" A out x op child fill70 fsize_kib=256; shift 2
  local BASE=(RESTACT_CONSISTENCY="$level" RESTACT_OBJECT_BINDING=implicit RESTACT_DEMO_NATIVE=1 RESTACT_QUOTA_STORAGE_BYTES=100)
  A="$(mint alice)"
  local AH=(-H "Authorization: Bearer $A")
  fill70="$(printf 'z%.0s' $(seq 1 69))"
  say "=== leg: $p (blob ledger, $level) ==="
  start_host "${BASE[@]}" "$@" || return 1
  code "[$p] seed root led" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$OPEN"'}' "$B/act/led"
  code "[$p] deploy the parent led/{id}:wrun" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
    "$B/act/modules?verb=led/%7Bid%7D:wrun&kind=action&exec=public&object=allow&calls=*:wrun2,*:act&$WALL"
  # late/{id} carries the demo native `act`; the wasm child beside it writes the bytes and is the control.
  for x in led late; do
    code "[$p] deploy the child $x/{id}:wrun2" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" \
      "$B/act/modules?verb=$x/%7Bid%7D:wrun2&kind=action&exec=public&object=allow&$WALL"
  done
  for x in led/home led/third led/s1; do
    code "[$p] seed $x" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$OPEN"'}' "$B/act/$x"
  done

  for op in "wasm del" "native delete" "wasm rmb" "native remove_bytes"; do
    child="${op%% *}"; op="${op#* }"; x="late/$child-$op"
    code "[$p] seed $x" 201 "${AH[@]}" -X PUT -H "$JA" -d '{"x":"1",'"$OPEN"'}' "$B/act/$x"
    if [ "$child" = native ]; then out="call $x:act {\"op\":\"$op\"}"; else out="call $x:wrun2 $op"; fi
    out="$(probe "$A" led/home "call $x:wrun2 setb text/plain a$fill70${NL}$out${NL}setbat led/third text/plain b$fill70")"
    eq "[$p] control: the child committed 70 bytes ($child $op)" "ok" "$(printf '%s\n' "$out" | sed -n 1p)"
    if [ "$child" = native ]; then
      eq "[$p] control: the $child child's $op succeeded" '{"done":true}' "$(printf '%s\n' "$out" | sed -n 2p)"
    else
      eq "[$p] control: the $child child's $op succeeded" "ok" "$(printf '%s\n' "$out" | sed -n 2p)"
    fi
    case "$op" in
      del*) code "[$p] control: $x is gone" 404 "${AH[@]}" "$B/act/$x" ;;
      *) has "[$p] control: $x serves JSON again" "application/json" "$(ctype_of "${AH[@]}" "$B/act/$x")" ;;
    esac
    has "[$p] bytes the tree committed stay charged after a $child $op" "ERR:quota" "$(printf '%s\n' "$out" | sed -n 3p)"
    # A wrongly admitted write must not weigh on the next cell.
    eq "[$p] cleanup: led/third holds no bytes" "ok" "$(probe "$A" led/home "rmbat led/third")"
  done

  if [ "$level" = conditional ] && [[ "$*" == *RESTACT_DATABASE_URL=* ]]; then
    skip "[$p] delete then failed shared write: the fault is a file-size limit, which PostgreSQL rows do not meet"
  elif [ "$level" = conditional ]; then
    say "[$p] a bound delete commits, then the same frame's shared write fails"
    code "[$p] led/{id}:wrun2 declares the shared cnt" 204 "${AH[@]}" -X PUT -H "$JA" \
      -d '{"dataProperties":[{"name":"cnt","scope":"shared","acl":{"read":["public"],"write":["public"]}}]}' "$B/act/led/%7Bid%7D:wrun2/props"
    # A file-size limit fails only the write of the big shared row: the delete and the small rows fit, and unlike an
    # unwritable directory it holds for root too. SIGXFSZ is ignored so the write returns an error.
    # shellcheck disable=SC2016  # expanded by the inner bash
    restart_keep "${BASE[@]}" "$@" bash -c 'trap "" XFSZ; ulimit -f "$1" || exit 1; exec "$2"' fsize "$fsize_kib" || return 1
    out="$( { printf 'call led/s1:wrun2 setb text/plain a%s\ncall led/s1:wrun2 set cnt ' "$fill70"
              head -c $((fsize_kib * 1024 + 65536)) /dev/zero | tr '\0' 'v'
              printf ';;del\nsetbat led/third text/plain b%s' "$fill70"; } | ledger_probe "$A" led/home)"
    eq "[$p] control: the child committed 70 bytes" "ok" "$(printf '%s\n' "$out" | sed -n 1p | cut -c1-200)"
    has "[$p] the child fails on its shared write" "ERR:unavailable" "$(printf '%s\n' "$out" | sed -n 2p | cut -c1-200)"
    if grep -q "object-data persist failed for '@shared/led/{id}'" "$LOG"; then ok "[$p] the fault fired on the shared row"
    else bad "[$p] no failed write of the shared row in $LOG"; fi
    code "[$p] control: the delete had committed" 404 "${AH[@]}" "$B/act/led/s1"
    has "[$p] the committed bytes stay charged after the failed merge" "ERR:quota" "$(printf '%s\n' "$out" | sed -n 3p | cut -c1-200)"
  fi
  stop_host
}

run_leg() { # run_leg LABEL LEVEL BINDING ENV...
  local label="$1" level="$2" binding="$3"; shift 3
  say "=== leg: $label ==="
  start_host RESTACT_CONSISTENCY="$level" RESTACT_OBJECT_BINDING="$binding" "$@" || return 1
  delete_matrix "$label" "$level" "$binding"
  stop_host
}

run_leg "inproc-implicit"  conditional        implicit
run_leg "inproc-strict"    conditional        strict
run_leg "inproc-atomic"    atomic-invocation  implicit
run_leg "iso-implicit"     conditional        implicit RESTACT_ISOLATION=process
run_leg "iso-strict"       conditional        strict   RESTACT_ISOLATION=process
run_leg "iso-atomic"       atomic-invocation  implicit RESTACT_ISOLATION=process
kill_switch_verb_checks "kill-inproc"
kill_switch_verb_checks "kill-iso" RESTACT_ISOLATION=process
repeated_delete_checks "repeat-inproc"
repeated_delete_checks "repeat-iso" RESTACT_ISOLATION=process
ledger_checks "ledger-inproc"        conditional
ledger_checks "ledger-inproc-atomic" atomic-invocation
ledger_checks "ledger-iso"           conditional       RESTACT_ISOLATION=process
ledger_checks "ledger-iso-atomic"    atomic-invocation RESTACT_ISOLATION=process
if [ -n "$PG_ADMIN_URL" ]; then
  pg_fresh_db || { echo "create database failed"; exit 2; }
  # The server may offer no TLS: the loopback opt-out is the host's own switch for that.
  run_leg "pg-implicit" conditional implicit RESTACT_PG_ALLOW_PLAINTEXT=1 RESTACT_DATABASE_URL="$PG_URL"
  pg_fresh_db || { echo "create database failed"; exit 2; }
  run_leg "pg-iso" conditional implicit RESTACT_ISOLATION=process RESTACT_PG_ALLOW_PLAINTEXT=1 RESTACT_DATABASE_URL="$PG_URL"
  pg_fresh_db || { echo "create database failed"; exit 2; }
  ledger_checks "ledger-pg" conditional RESTACT_PG_ALLOW_PLAINTEXT=1 RESTACT_DATABASE_URL="$PG_URL"
else
  skip "PostgreSQL leg: RESTACT_DATABASE_URL is not set"
fi

say "Results: $PASS passed, $FAIL failed, $SKIPPED skipped ($((PASS+FAIL)) cells)"
[ "$FAIL" -eq 0 ] || exit 1
