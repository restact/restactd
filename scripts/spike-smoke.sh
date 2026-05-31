#!/usr/bin/env bash
# REST/ACT Phase 1 spike — adversarial exit-criteria smoke test.
#
# Builds the host + example guests, starts the host, and asserts the security
# spine contains hostile input. Exits non-zero if any check fails.
#
# Run from the repo root:  ./scripts/spike-smoke.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
NET=examples/netizen/target/wasm32-wasip2/release/netizen.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
SUM=examples/summarize/target/wasm32-wasip1/release/summarize.wasm
PASS=0
FAIL=0

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

# check_body <desc> <expected-substring> <curl-args...>
check_body() {
  local desc="$1" want="$2"; shift 2
  # -g (globoff): keep curl from glob-expanding the `{id}` in bound-verb routes.
  local got; got="$(curl -gs "$@")"
  case "$got" in
    *"$want"*) ok "$desc (got: $got)" ;;
    *)         bad "$desc — wanted '*$want*', got '$got'" ;;
  esac
}

# check_code <desc> <expected-code> <curl-args...>
check_code() {
  local desc="$1" want="$2"; shift 2
  local code; code="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"
  if [ "$code" = "$want" ]; then ok "$desc (HTTP $code)"; else bad "$desc — wanted HTTP $want, got $code"; fi
}

# check_header <desc> <substring> <curl-args...> — asserts a response header
# (dumped with -D -) contains <substring>.
check_header() {
  local desc="$1" want="$2"; shift 2
  local hdrs; hdrs="$(curl -gs -o /dev/null -D - "$@")"
  case "$hdrs" in
    *"$want"*) ok "$desc" ;;
    *)         bad "$desc — headers lacked '$want'" ;;
  esac
}

say "Building host + guests"
cargo build -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }
( cd examples/netizen && cargo component build --release --target wasm32-wasip2 >/dev/null 2>&1 ) || { echo "netizen build failed"; exit 2; }
( cd examples/word-count && cargo component build --release >/dev/null 2>&1 ) || { echo "word-count build failed"; exit 2; }
( cd examples/summarize && cargo component build --release >/dev/null 2>&1 ) || { echo "summarize build failed"; exit 2; }

say "Starting host"
LOG="${TMPDIR:-/tmp}/restact-spike.log"
./target/debug/restact-host >"$LOG" 2>&1 &
HOST=$!
trap 'kill $HOST 2>/dev/null' EXIT
for _ in $(seq 1 80); do curl -sf localhost:8080/healthz >/dev/null 2>&1 && break; sleep 0.1; done

B=localhost:8080
say "Core invocation"
check_body "health"                 "ok"   "$B/healthz"
# NOTE: the spike matches exact routes (no `{id}` patterns yet), so we use a
# registered route. Bound-verb pattern matching + GET-functions are Phase 4.
check_body "word count == 4"        "4"    -X POST --data-binary 'count w x y z' "$B/v1/demo:run"
check_body "echo round-trip"        "ok"   -X POST --data-binary 'echo ok' "$B/v1/demo:run"

say "Sandbox + resource limits"
check_code "memory bomb denied"     507    -X POST --data-binary 'grow 100'  "$B/v1/demo:run"
check_code "infinite loop (fuel)"   429    -X POST --data-binary 'loop'      "$B/v1/demo:run"

say "URL grammar / routing"
check_code "missing :verb"          400    -X POST --data-binary x "$B/v1/nocolon"
check_code "unknown verb"           404    -X POST --data-binary x "$B/v1/no:such"

say "Upload pipeline (untrusted code)"
check_code "upload demo -> text:wc" 201    -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=text:wc"
check_body "uploaded verb runs"     "5"    -X POST --data-binary 'count a b c d e' "$B/v1/text:wc"
check_code "wasi:sockets rejected"  403    -X POST --data-binary @"$NET"  "$B/v1/modules?verb=evil:net"

say "Routing & method taxonomy (function=GET, action=POST)"
check_code "upload text:wc2 (function)" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=text:wc2&kind=function"
check_body "GET a function works"    "3"    -X GET  --data-binary 'count a b c' "$B/v1/text:wc2"
check_code "POST a function -> 405"  405    -X POST --data-binary 'count a b c' "$B/v1/text:wc2"
check_code "GET an action  -> 405"   405    -X GET  --data-binary 'count a b c' "$B/v1/text:wc"
# Query-string function input (ADR-0021): browsers can't put a body on a GET, so
# `?input=` carries it; a present body still wins (a non-browser GET-with-body).
check_body "GET function reads ?input" "3" -X GET "$B/v1/text:wc2?input=count%20a%20b%20c"
check_body "body beats ?input"         "2" -X GET --data-binary 'count a b' "$B/v1/text:wc2?input=count%20a%20b%20c"
# Bound-verb {id} pattern matching: docs/{id}:wc matches docs/42:wc.
check_code "upload docs/{id}:wc (fn)" 201   -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=docs/{id}:wc&kind=function"
check_body "bound-verb {id} match"   "bound-ok" -X GET --data-binary 'echo bound-ok' "$B/v1/docs/42:wc"
# Ancestor resolution: ping defined on `docs`, invoked on `docs/42`.
check_code "upload docs:ping (fn)"   201    -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=docs:ping&kind=function"
check_body "ancestor resolution"     "ok"   -X GET  --data-binary 'echo ok' "$B/v1/docs/42:ping"
# Unbound verb at the service root (/:verb).
check_code "upload :bulkPing"        201    -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=:bulkPing"
check_body "unbound root verb"       "hey"  -X POST --data-binary 'echo hey' "$B/v1/:bulkPing"

say "Verb-property management plane (code/policy/meta; anonymous owner)"
check_code "upload mgmt:op (function)"   201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=mgmt:op&kind=function"
check_code "GET :verb/code -> 200"       200 -X GET "$B/v1/mgmt:op/code"
check_code "conditional GET (If-None-Match *) -> 304" 304 -X GET -H 'If-None-Match: *' "$B/v1/mgmt:op/code"
check_body "GET :verb/meta kind=function" "function" -X GET "$B/v1/mgmt:op/meta"
check_body "GET :verb/policy execute=public" "\"execute\":\"public\"" -X GET "$B/v1/mgmt:op/policy"
check_header "OPTIONS :verb/code Allow PUT" "PUT" -X OPTIONS "$B/v1/mgmt:op/code"
check_code "PUT code wrong type -> 415"  415 -X PUT -H 'Content-Type: text/plain' --data-binary 'x' "$B/v1/mgmt:op/code"
check_code "PUT code (anon owner) -> 204" 204 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/v1/mgmt:op/code"
# Policy parsing fails CLOSED: a valid visibility token applies, but an
# unrecognized one (a typo like "Owner"/"private") is a 400 — never silently
# coerced to public, which would open the verb up.
check_code "PUT policy valid (execute owner) -> 204" 204 -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"owner"}' "$B/v1/mgmt:op/policy"
check_code "PUT policy bad visibility -> 400 (fail-closed)" 400 -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"Owner"}' "$B/v1/mgmt:op/policy"
check_code "DELETE code -> 204"          204 -X DELETE "$B/v1/mgmt:op/code"
check_code "GET deleted verb code -> 404" 404 -X GET "$B/v1/mgmt:op/code"

say "Clean examples: word-count (function) + summarize (action composes it)"
check_code "upload docs:wordCount (function)" 201 -X POST --data-binary @"$WC" "$B/v1/modules?verb=docs:wordCount&kind=function"
check_body "wordCount counts 5"      "5"    -X GET --data-binary 'the quick brown fox jumps' "$B/v1/docs:wordCount"
check_code "upload docs:summarize (action, composes)" 201 -X POST --data-binary @"$SUM" "$B/v1/modules?verb=docs:summarize&calls=docs:wordCount"
check_body "summarize composes wordCount" "summary (5 words)" -X POST --data-binary 'the quick brown fox jumps' "$B/v1/docs:summarize"

say "Wall-clock epoch timeout (high fuel, short wall -> epoch fires before fuel)"
check_code "upload slow:op"         201    -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=slow:op&fuel=50000000000&wall_ms=500"
check_code "epoch deadline kills loop" 408 -X POST --data-binary 'loop'    "$B/v1/slow:op"

say "Composition"
check_body "1-level compose"        "via demo:other: hi"   -X POST --data-binary 'call demo:other echo hi' "$B/v1/demo:run"
check_code "upload wrap:a"          201    -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=wrap:a&calls=demo:run"
check_body "2-level compose"        "via demo:run: via demo:other: deep" -X POST --data-binary 'call demo:run call demo:other echo deep' "$B/v1/wrap:a"
# Composition errors must surface with the FROZEN restact_code + HTTP status
# (draft §Errors), even though they originate in a sub-invocation that
# round-trips through the guest: not-declared->403, cycle->508, sub-cpu->429.
check_body "undeclared call denied" "not-declared"         -X POST --data-binary 'call demo:run x' "$B/v1/demo:other"
check_code "undeclared -> 403"      403    -X POST --data-binary 'call demo:run x' "$B/v1/demo:other"
check_code "upload loopy:a"         201    -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=loopy:a&calls=loopy:a"
check_body "cycle code"             "composition-cycle"    -X POST --data-binary 'call loopy:a echo hi' "$B/v1/loopy:a"
check_code "cycle -> 508"           508    -X POST --data-binary 'call loopy:a echo hi' "$B/v1/loopy:a"
check_body "sub-verb CPU limit"     "cpu-budget"           -X POST --data-binary 'call demo:other loop' "$B/v1/demo:run"
check_code "sub-verb cpu -> 429"    429    -X POST --data-binary 'call demo:other loop' "$B/v1/demo:run"
# E-3 attenuation: a verb whose code imports compose but is GRANTED no compose
# (compose=deny) cannot compose, even though the call edge is declared.
check_code "upload noco:run (compose denied)" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=noco:run&calls=demo:other&compose=deny"
check_body "attenuated: compose not granted" "forbidden" -X POST --data-binary 'call demo:other echo hi' "$B/v1/noco:run"
check_code "attenuated -> 403"      403    -X POST --data-binary 'call demo:other echo hi' "$B/v1/noco:run"

say "Idempotency-Key (F-3: same key replays the original result)"
check_body "first key -> alpha"      "alpha" -X POST -H 'Idempotency-Key: K1' --data-binary 'echo alpha' "$B/v1/demo:run"
check_body "same key replays alpha"  "alpha" -X POST -H 'Idempotency-Key: K1' --data-binary 'echo beta' "$B/v1/demo:run"
check_body "new key -> gamma"        "gamma" -X POST -H 'Idempotency-Key: K2' --data-binary 'echo gamma' "$B/v1/demo:run"
# SEC-M1: the cache key is scoped to the route, so reusing K1 on a DIFFERENT
# route re-executes rather than replaying demo:run's 'alpha'.
check_body "same key, different route re-executes" "delta" -X POST -H 'Idempotency-Key: K1' --data-binary 'echo delta' "$B/v1/demo:other"

say "Asynchronous operations (F-4: Prefer: respond-async; AIP-151)"
check_code "async invoke -> 202"     202    -X POST -H 'Prefer: respond-async' --data-binary 'echo x' "$B/v1/demo:run"
LOC="$(curl -gs -o /dev/null -D - -X POST -H 'Prefer: respond-async' --data-binary 'echo polled' "$B/v1/demo:run" | tr -d '\r' | awk -F': ' 'tolower($1)=="location"{print $2}')"
[ -n "$LOC" ] && ok "202 carries Location: $LOC" || bad "no Location header"
done_body=""
for _ in $(seq 1 50); do
  done_body="$(curl -gs "$B$LOC")"
  case "$done_body" in *'"done":true'*) break ;; esac
  sleep 0.1
done
case "$done_body" in *'polled'*) ok "operation completed with result (got: $done_body)" ;; *) bad "operation did not complete: $done_body" ;; esac
check_code "GET unknown operation -> 404" 404 "$B/operations/op-nope"
CLOC="$(curl -gs -o /dev/null -D - -X POST -H 'Prefer: respond-async' --data-binary 'loop' "$B/v1/demo:run" | tr -d '\r' | awk -F': ' 'tolower($1)=="location"{print $2}')"
cancel_body="$(curl -gs -X DELETE "$B$CLOC")"
case "$cancel_body" in *cancel*) ok "DELETE operation -> cancellation (got: $cancel_body)" ;; *) bad "cancel failed: $cancel_body" ;; esac

say "Declared data properties (ADR-0020: shared / instance / final)"
COUNTER=examples/as-build/counter.wasm
if [ ! -f "$COUNTER" ] && command -v npx >/dev/null 2>&1; then
  ./scripts/build-as-examples.sh >/dev/null 2>&1 || true
fi
if [ -f "$COUNTER" ]; then
  WA='Content-Type: application/wasm'; JA='Content-Type: application/json'
  # shared: one `count` across all {id} instances.
  check_code "deploy dp/{id}:bump (core)" 201 -X POST -H "$WA" --data-binary @"$COUNTER" "$B/v1/modules?verb=dp/{id}:bump&kind=action&lang=text/x-assemblyscript"
  check_code "declare count shared -> 204"  204 -X PUT -H "$JA" -d '[{"name":"count","scope":"shared"}]' "$B/v1/dp/{id}:bump/props"
  check_body "shared dp/1 -> count 1"       '"count":1' -X POST "$B/v1/dp/1:bump"
  check_body "shared dp/2 -> count 2 (shared across ids)" '"count":2' -X POST "$B/v1/dp/2:bump"
  # instance (undeclared): independent per id (regression).
  check_code "deploy dpi/{id}:bump (core)" 201 -X POST -H "$WA" --data-binary @"$COUNTER" "$B/v1/modules?verb=dpi/{id}:bump&kind=action&lang=text/x-assemblyscript"
  check_body "instance dpi/1 -> count 1"    '"count":1' -X POST "$B/v1/dpi/1:bump"
  check_body "instance dpi/2 -> count 1 (independent)" '"count":1' -X POST "$B/v1/dpi/2:bump"
  # final: a second write to a write-once property -> 409 property-final.
  check_code "deploy dpf/{id}:bump (core)" 201 -X POST -H "$WA" --data-binary @"$COUNTER" "$B/v1/modules?verb=dpf/{id}:bump&kind=action&lang=text/x-assemblyscript"
  check_code "declare count final -> 204"   204 -X PUT -H "$JA" -d '[{"name":"count","final":true}]' "$B/v1/dpf/{id}:bump/props"
  check_code "final 1st bump -> 200"        200 -X POST "$B/v1/dpf/3:bump"
  check_code "final 2nd bump -> 409"        409 -X POST "$B/v1/dpf/3:bump"
  check_body "final 2nd is property-final"  'property-final' -X POST "$B/v1/dpf/3:bump"
else
  echo "  (skip) data-properties — examples/as-build/counter.wasm unavailable (run scripts/build-as-examples.sh)"
fi

say "Discovery & OPTIONS"
check_body "discovery advertises composition" "composition" "$B/.well-known/restact"
check_body "discovery advertises data-properties" "data-properties" "$B/.well-known/restact"
# The discovery document must validate against the companion x-restact schema
# (serviceConfig + per-verb descriptors).
if command -v python3 >/dev/null 2>&1 && python3 -c 'import jsonschema, referencing' >/dev/null 2>&1; then
  if curl -gs "$B/.well-known/restact" | python3 openapi/scripts/check_discovery.py; then
    ok "discovery validates against x-restact schema"
  else
    bad "discovery failed x-restact schema validation"
  fi
else
  echo "  (skip) discovery schema check — python3 + jsonschema/referencing unavailable"
fi
# OPTIONS reports each verb's method (function=GET, action=POST).
check_code   "OPTIONS function -> 204"   204    -X OPTIONS "$B/v1/text:wc2"
check_header "OPTIONS function Allow GET" "GET"  -X OPTIONS "$B/v1/text:wc2"
check_code   "OPTIONS action -> 204"     204    -X OPTIONS "$B/v1/demo:run"
check_header "OPTIONS action Allow POST" "POST" -X OPTIONS "$B/v1/demo:run"
check_code   "OPTIONS unknown -> 404"    404    -X OPTIONS "$B/v1/no:such"

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
