#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Native verbs (ADR-0052) end-to-end over HTTP, on BOTH executor backends.
#
# Starts the host with RESTACT_DEMO_NATIVE=1, which registers the demo native verb
# `sys:objects` — a FUNCTION that lists the caller's readable object paths via the
# native `query` capability (run-as-caller). Asserts the native verb is advertised in
# discovery, dispatches over GET, returns the stored objects, and behaves identically
# under process isolation (the worker re-registers it via `configure_host`). Builds +
# starts its own host over a durable data dir (isolation needs one).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
B=localhost:$RESTACT_TEST_PORT
JA='Content-Type: application/json'
SECRET="native-secret-$$-padding-to-32-bytes"
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init native; LOG="$RUN_DIR/host.log"

# HS256 JWT minting (same secret the host validates), for the run-as-caller scoping run.
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
miss() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — did NOT want *$w*, got '$g'";; *) ok "$d";; esac; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
hdr()  { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@")"; case "$h" in *"$w"*) ok "$d";; *) bad "$d — wanted header *$w*";; esac; }
field() { printf '%s' "$1" | tr -d '\r' | awk -v n="$2:" 'tolower($1)==n{$1="";print substr($0,2)}'; }
varies() { field "$1" vary | tr 'A-Z, ' 'a-z\n\n' | grep -qx accept; }
nvary() { local d="$1"; shift; local h; h="$(curl -gs -o /dev/null -D - "$@")"; varies "$h" && bad "$d — got Vary: $(field "$h" vary)" || ok "$d"; }

# `sys:objects` negotiates on Accept: it varies on it, and the media type is part of its ETag.
vary_cells() { # vary_cells <label>
  local label="$1" A='Accept: application/activity+json' plain act again nm cross
  plain="$(curl -gs -o /dev/null -D - "$B/act/sys:objects")"
  act="$(curl -gs -o /dev/null -D - -H "$A" "$B/act/sys:objects")"
  varies "$plain" && ok "[$label] Vary lists Accept with no Accept sent" || bad "[$label] 200 with no Accept: Vary: $(field "$plain" vary)"
  varies "$act" && ok "[$label] Vary lists Accept on a negotiated 200" || bad "[$label] negotiated 200: Vary: $(field "$act" vary)"
  [ "$(field "$plain" etag)" != "$(field "$act" etag)" ] && ok "[$label] the two media types have different ETags" \
    || bad "[$label] same ETag for both media types: $(field "$act" etag)"
  cross="$(curl -gs -o /dev/null -w '%{http_code}' -H "$A" -H "If-None-Match: $(field "$plain" etag)" "$B/act/sys:objects")"
  [ "$cross" = 200 ] && ok "[$label] the other type's ETag does not match (200)" || bad "[$label] cross-type If-None-Match: wanted 200, got $cross"
  again="$(curl -gs -o /dev/null -D - -H "$A" -H "If-None-Match: $(field "$act" etag)" "$B/act/sys:objects")"
  nm="$(printf '%s' "$again" | head -1)"
  case "$nm" in *" 304"*) varies "$again" && ok "[$label] 304 lists Accept in Vary" || bad "[$label] 304: Vary: $(field "$again" vary)" ;; *) bad "[$label] own ETag: wanted 304, got $nm" ;; esac
  nvary "[$label] control: a verb that never read Accept does not vary on it" -H "$A" -X GET "$B/act/notes/5"
}

# refused <desc> <name> curl-args: 400 invalid-input whose detail and errors[0] name the query parameter.
refused() {
  local d="$1" w="$2"; shift 2; local g c; g="$(curl -gs -w '\n%{http_code}' "$@")"; c="${g##*$'\n'}"; g="${g%$'\n'*}"
  if [ "$c" = 400 ] && printf '%s' "$g" | jq -e --arg n "$w" --arg q "'" '.restact_code == "invalid-input" and .errors[0].source.parameter == $n and (.detail | contains($q + $n + $q))' >/dev/null 2>&1
  then ok "$d (400 names $w)"; else bad "$d — wanted 400 naming '$w', got $c $g"; fi
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {  # start_host [extra KEY=VAL env...]
  stop_host; [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-native.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_NATIVE=1 "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

run_matrix() {  # run_matrix <label> [extra env...]
  local label="$1"; shift
  say "Native verbs — $label"
  start_host "$@" || return
  # The native verb is advertised in the discovery document like any verb.
  body "[$label] discovery advertises sys:objects" '"route":"sys:objects"' -X GET "$B/.well-known/restact"
  # Seed two objects via the data plane (anonymous-open: no auth configured). A
  # bare-object PUT that creates returns 201 Created.
  code "[$label] PUT rooms/1" 201 -X PUT -H "$JA" -d '{"name":"Hall"}' "$B/act/rooms/1"
  code "[$label] PUT rooms/2" 201 -X PUT -H "$JA" -d '{"name":"Den"}' "$B/act/rooms/2"
  # The native verb dispatches over GET and returns the stored object paths — proving
  # native dispatch + the native `query` capability (ACL-filtered as the caller).
  code "[$label] GET sys:objects" 200 -X GET "$B/act/sys:objects"
  body "[$label] sys:objects lists rooms/1" '"rooms/1"' -X GET "$B/act/sys:objects"
  body "[$label] sys:objects lists rooms/2" '"rooms/2"' -X GET "$B/act/sys:objects"
  # restactd#737 (ADR-0138): an undeployed route answers verb-not-deployed on a host with native verbs,
  # in both backends, while the registered native route never does (the control proves the cell can run).
  body "[$label] undeployed route: restact_code verb-not-deployed (GET)" '"restact_code":"verb-not-deployed"' -X GET "$B/act/sys:nosuchnative"
  body "[$label] undeployed route: restact_code verb-not-deployed (POST)" '"restact_code":"verb-not-deployed"' -X POST -d x "$B/act/rooms/1:nosuchnative"
  miss "[$label] a registered native verb never answers verb-not-deployed" 'verb-not-deployed' -X GET "$B/act/sys:objects"
  # Native ACCESSOR dispatch: a bare GET /act/notes/<id> resolves to the native
  # `notes/{id}:get` accessor, which echoes its bound object_path().
  body "[$label] native accessor dispatch (notes/{id}:get)" '"path":"notes/5"' -X GET "$B/act/notes/5"
  # The accessor sets no per-invocation Content-Type → falls back to deploy `produces`.
  hdr  "[$label] accessor Content-Type falls back to produces" "application/json" -X GET "$B/act/notes/5"
  # ADR-0216: a native accessor declares no parameters, so a function takes input only.
  body "[$label] native :get takes input" '"path":"notes/5"' -X GET "$B/act/notes/5?input=x"
  refused "[$label] native :get refuses zz" zz -X GET "$B/act/notes/5?zz=1"
  # ADR-0077 amendment 2 (the object-index cache's freshness bargain), end to end.
  # `GET /act` is served by the PARENT's own store — under isolation it is the ONE
  # index read that does not happen inside the worker — so listing it BEFORE the
  # worker creates `ctr/1` warms the parent's cached parse of `objects.json`. If the
  # generation stamp did not retire that parse on worker reap, the assertion below
  # would see a listing that predates the object (review OPS-1). Ordering matters:
  # this listing must stay ahead of the `ctr/1:bump` calls.
  miss "[$label] GET /act has no ctr/1 yet (warms the parent's index cache)" '"ctr/1"' -X GET "$B/act"
  # A native ACTION WRITES object data; the write persists — and under isolation the
  # worker writes to the SHARED store, which the parent's GET then reads back.
  body "[$label] native action bumps counter"             '"count":1' -X POST "$B/act/ctr/1:bump"
  body "[$label] native action accumulates (shared store)" '"count":2' -X POST "$B/act/ctr/1:bump"
  body "[$label] native write is visible to the data plane" '"count":"2"' -X GET "$B/act/ctr/1"
  body "[$label] parent GET /act lists the object the worker created" '"ctr/1"' -X GET "$B/act"
  # No upload writes a native's own route, and none overrides a native that did not opt in (ADR-0052).
  # The bodies are junk on purpose: the refusal comes before the body is read.
  W='Content-Type: application/wasm'
  body "[$label] a write at a native's own key is refused" 'provided by the server' -X POST -H "$W" --data-binary x "$B/act/modules?verb=notes/{id}:get&kind=function"
  code "[$label] a write at a native's own key is 403" 403 -X DELETE "$B/act/notes/{id}:get/code"
  body "[$label] a more specific upload over a deny native is refused" 'covers this route' -X POST -H "$W" --data-binary x "$B/act/modules?verb=notes/1:get&kind=function"
  body "[$label] a props write at a native's own key is refused" 'provided by the server' -X PUT -H 'Content-Type: application/json' --data-binary '{"dataProperties":[]}' "$B/act/notes/{id}:get/props"
  body "[$label] a rollback at a native's own key is refused" 'provided by the server' -X POST -H 'Content-Type: application/json' --data-binary '{"sha256":"x"}' "$B/act/notes/{id}:get/rollback"
  body "[$label] a policy write that would create a shadow is refused" 'covers this route' -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":["public"]}' "$B/act/notes/1:get/policy"
  code "[$label] the opted-in demo native admits a more specific upload (it reaches the body check)" 400 -X POST -H "$W" --data-binary x "$B/act/modules?verb=ctr/1:bump&kind=action"
  # restactd#1407: a native handler that returns past its wall limit answers 504 timeout and its buffered write is
  # dropped; the control (same verb, no sleep) answers 200 and the write lands, so the cell cannot pass vacuously.
  code "[$label] PUT late/2" 201 -X PUT -H "$JA" -d '{"title":"old"}' "$B/act/late/2"
  code "[$label] PUT late/3" 201 -X PUT -H "$JA" -d '{"title":"old"}' "$B/act/late/3"
  code "[$label] native action inside its wall answers 200" 200 -X POST -H "$JA" -d '{"op":"set","sleep_ms":0}' "$B/act/late/2:act"
  body "[$label] the in-time native write lands" '"title":"v"' -X GET "$B/act/late/2"
  code "[$label] native action past its wall answers 504" 504 -X POST -H "$JA" -d '{"op":"set","sleep_ms":1200}' "$B/act/late/3:act"
  body "[$label] the late native answer is restact_code timeout" '"restact_code":"timeout"' -X POST -H "$JA" -d '{"op":"set","sleep_ms":1200}' "$B/act/late/3:act"
  body "[$label] the late native write did not land" '"title":"old"' -X GET "$B/act/late/3"
  code "[$label] a native's own error after a swallowed late refusal answers 504" 504 -X POST -H "$JA" -d '{"op":"set_at","sleep_ms":1200,"swallow":true,"err":true}' "$B/act/late/3:act"
  # A late result is discarded whatever it is: an error with no refusal behind it is a timeout too, and the same error in time keeps its code.
  code "[$label] a native's own late error with no refusal answers 504" 504 -X POST -H "$JA" -d '{"op":"set","sleep_ms":1200,"err":true}' "$B/act/late/3:act"
  body "[$label] the late error's write did not land" '"title":"old"' -X GET "$B/act/late/3"
  code "[$label] the same native error inside its wall keeps its own status" 422 -X POST -H "$JA" -d '{"op":"none","sleep_ms":0,"err":true}' "$B/act/late/3:act"
  # A native is exempt from the memory and compute limits, so its descriptor carries the wall alone; an uploaded verb keeps all three.
  miss "[$label] a native descriptor omits maxComputeUnits" '"maxComputeUnits"' -X GET "$B/act/sys:objects/meta"
  miss "[$label] a native descriptor omits maxMemoryBytes" '"maxMemoryBytes"' -X GET "$B/act/sys:objects/meta"
  body "[$label] a native descriptor keeps maxDurationSeconds" '"maxDurationSeconds"' -X GET "$B/act/sys:objects/meta"
  # Phase 4: the native verb negotiates its Content-Type on Accept. (In-process only —
  # the request context does not cross to an isolation worker; there it falls back to
  # the default JSON, which is still a valid Content-Type, so assert negotiation only
  # for the in-process matrix.)
  if [ "$label" = "in-process" ]; then
    hdr "[$label] default Content-Type application/json" "application/json" -X GET "$B/act/sys:objects"
    hdr "[$label] Accept activity+json negotiated" "application/activity+json" \
        -X GET -H 'Accept: application/activity+json' "$B/act/sys:objects"
    vary_cells "$label"
  else
    # A worker is not given Accept, so nothing varies on it there.
    nvary "[$label] no Vary: Accept where Accept is not read" -X GET -H 'Accept: application/activity+json' "$B/act/sys:objects"
  fi
  # ADR-0052 Phase 2: the native `sys:query` FUNCTION exposes the ordered/predicate
  # query primitive (the cross-backend SQL is rigorously checked in postgres-test.sh;
  # here we confirm the verb is registered and returns ordered rows).
  body "[$label] native sys:query returns ordered rows" '"path":"rooms/' \
       -X GET -G --data-urlencode 'input={"prefix":"rooms/","orderBy":"name"}' "$B/act/sys:query"
  # restact#291 (ADR-0071 amendment): the native query cursor is a sealed token string, the
  # same as the verb tier's. `next` is a string; threading it back as `cursor` continues the
  # walk; a cursor the host did not issue fails the invocation 422 `invalid-input`.
  local nq out c nxt
  out="$(curl -gs -w '\n%{http_code}' -G --data-urlencode 'input={"prefix":"rooms/","cursor":"garbage"}' "$B/act/sys:query")"
  c="${out##*$'\n'}"
  case "$out" in
    *invalid-input*) [ "$c" = 422 ] && ok "[$label] native sys:query refuses a cursor it did not issue (422 invalid-input)" \
                       || bad "[$label] sys:query garbage cursor: wanted 422, got HTTP $c: $out";;
    *) bad "[$label] sys:query garbage cursor: wanted 422 invalid-input, got HTTP $c: $out";;
  esac
  # A prefix the object listing refuses (no trailing '/') fails the call too, with the rule text and
  # not the prefix value, rather than answering an empty page.
  out="$(curl -gs -w '\n%{http_code}' -G --data-urlencode 'input={"prefix":"zzleakroom"}' "$B/act/sys:query")"
  c="${out##*$'\n'}"
  case "$out" in
    *zzleakroom*) bad "[$label] sys:query bad prefix: the refusal echoes the prefix: $out";;
    *invalid-input*prefix*|*prefix*invalid-input*) [ "$c" = 422 ] && ok "[$label] native sys:query refuses a prefix without the trailing '/' (422 invalid-input)" \
                              || bad "[$label] sys:query bad prefix: wanted 422, got HTTP $c: $out";;
    *) bad "[$label] sys:query bad prefix: wanted 422 invalid-input, got HTTP $c: $out";;
  esac
  nq="$(curl -gs -G --data-urlencode 'input={"prefix":"rooms/","limit":1}' "$B/act/sys:query")"
  nxt="$(printf '%s' "$nq" | sed -n 's/.*"next":"\([^"]*\)".*/\1/p')"
  if [ -n "$nxt" ]; then ok "[$label] a limit:1 page returns a string next token"; else bad "[$label] sys:query next must be a string token, got: $nq"; fi
  body "[$label] threading next as cursor returns the second row" '"path":"rooms/2"' \
       -X GET -G --data-urlencode "input={\"prefix\":\"rooms/\",\"limit\":1,\"cursor\":\"$nxt\"}" "$B/act/sys:query"
  # ADR-0052 Phase 2: a CUSTOM ROUTE (non-/act) mounted via HostBuilder::register_route —
  # a WebFinger-style federation surface that reaches the Executor's data plane. Mounted
  # only in the parent's router, so it answers identically under both backends.
  code "[$label] custom route GET /.well-known/demo-webfinger" 200 \
       -X GET "$B/.well-known/demo-webfinger?resource=acct:alice@x"
  hdr  "[$label] custom route Content-Type (jrd+json)" "application/jrd+json" \
       -X GET "$B/.well-known/demo-webfinger?resource=acct:alice@x"
  body "[$label] custom route echoes resource + reads data plane" '"subject":"acct:alice@x"' \
       -X GET "$B/.well-known/demo-webfinger?resource=acct:alice@x"
  body "[$label] custom route reports object count via Executor" '"objectCount"' \
       -X GET "$B/.well-known/demo-webfinger?resource=x"
  code "[$label] custom route rejects the wrong method (405)" 405 \
       -X POST "$B/.well-known/demo-webfinger?resource=x"
}

# A separate run WITH HS256 auth: the native `query` capability is ACL-scoped to the
# AUTHENTICATED caller (run-as-caller) — the per-user property the platform depends on.
run_auth_scoping() {
  command -v openssl >/dev/null 2>&1 || { say "Run-as-caller scoping — SKIP (openssl unavailable)"; return; }
  say "Native verbs — run-as-caller scoping (HS256 auth)"
  start_host RESTACT_JWT_SECRET="$SECRET" || return
  local ALICE BOB; ALICE="$(mint alice)"; BOB="$(mint bob)"
  # alice (authenticated) creates a read-restricted object (only `sub:alice` may read).
  code "[auth] alice PUTs a read-restricted object" 201 \
       -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" \
       -d '{"$policy":{"read":["sub:alice"]},"name":"secret"}' "$B/act/items/alice"
  # alice's query (run as alice) sees her object; bob's + anonymous's do NOT — the
  # native verb scopes to the authenticated caller, end-to-end through the auth chain.
  body "[auth] alice's native query sees her object" '"items/alice"' \
       -H "Authorization: Bearer $ALICE" -X GET "$B/act/sys:objects"
  # The native reads what a guest reads (ADR-0173 D9): the response names alice by an identifier, never as `alice`.
  body "[auth] the native's subject field is present for alice" '"subject":"' \
       -H "Authorization: Bearer $ALICE" -X GET "$B/act/sys:objects"
  miss "[auth] sys:objects does not name alice" '"subject":"alice"' -H "Authorization: Bearer $ALICE" -X GET "$B/act/sys:objects"
  if curl -gs -H "Authorization: Bearer $BOB" "$B/act/sys:objects" | grep -q '"items/alice"'; then
    bad "[auth] bob's native query must NOT see alice's restricted object"
  else
    ok "[auth] bob's native query excludes alice's restricted object (run-as-caller)"
  fi
  if curl -gs "$B/act/sys:objects" | grep -q '"items/alice"'; then
    bad "[auth] anonymous native query must NOT see alice's restricted object"
  else
    ok "[auth] anonymous native query excludes alice's restricted object"
  fi
}

# A record stored at a native's exact key before the native was registered is dormant: the native answers, nothing
# lists or serves the record, no verb-management write reaches it, and it answers again on a host without the native.
restart_host() {  # restart_host <native 1|0> [extra env...] over the same data dir
  local nat="$1"; shift
  stop_host
  if [ "$nat" = 1 ]; then
    env RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_NATIVE=1 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  else
    env -u RESTACT_DEMO_NATIVE RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  fi
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to restart (see $LOG)"; return 1
}

run_dormant_record() {  # run_dormant_record <label> [extra env...]
  local label="$1"; shift
  local WC="examples/word-count/target/wasm32-wasip1/release/word_count.wasm" route='notes/{id}:get'
  command -v openssl >/dev/null 2>&1 || { say "Dormant record — $label — SKIP (openssl unavailable)"; return; }
  if [ ! -f "$WC" ]; then
    if [ "${RESTACT_REQUIRE_DEMO:-0}" = 1 ]; then bad "[$label] dormant record: $WC is not built"; else say "Dormant record — $label — SKIP ($WC not built)"; fi
    return
  fi
  say "Native verbs — a stored record at a native's key is dormant — $label"
  local ALICE A; ALICE="$(mint alice)"; A="Authorization: Bearer $ALICE"
  local env_=(RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ADMIN_RESET=sub:alice "$@")
  # Seed the record on a host that registers no native at the key.
  stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-native.XXXXXX")"
  restart_host 0 "${env_[@]}" || return
  code "[$label] alice deploys at the key before the native exists" 201 -X POST -H "$A" -H 'Content-Type: application/wasm' \
       --data-binary @"$WC" "$B/act/modules?verb=$route&kind=function&exec=public"
  body "[$label] control: without the native the record's history names alice" '"owner":"alice"' -H "$A" -X GET "$B/act/$route/history"

  restart_host 1 "${env_[@]}" || return
  body "[$label] with the native registered it answers at its key" '"path":"notes/5"' -X GET "$B/act/notes/5"
  local n
  n="$(curl -gs -H "$A" "$B/.well-known/restact" | python3 -c 'import json,sys; v=[e for e in json.load(sys.stdin)["verbs"] if e["route"]=="notes/{id}:get"]; print(len(v), str(v[0]["ownedByCaller"]).lower() if v else "none")')"
  if [ "$n" = "1 false" ]; then ok "[$label] discovery lists the route once, not owned by alice"; else bad "[$label] discovery: wanted '1 false', got '$n'"; fi
  for prop in history meta policy props code; do
    miss "[$label] GET :verb/$prop does not name the record's owner" 'alice' -H "$A" -X GET "$B/act/$route/$prop"
  done
  code "[$label] POST /act/modules at the key is 403" 403 -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=$route&kind=function"
  code "[$label] PUT :verb/code is 403" 403 -X PUT -H "$A" -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/$route/code"
  code "[$label] DELETE :verb/code is 403" 403 -X DELETE -H "$A" "$B/act/$route/code"
  code "[$label] PUT :verb/policy is 403" 403 -X PUT -H "$A" -H "$JA" -d '{"execute":["public"]}' "$B/act/$route/policy"

  restart_host 0 "${env_[@]}" || return
  body "[$label] without the native the record answers again" '"owner":"alice"' -H "$A" -X GET "$B/act/$route/history"

  # An operator reset wipes the record but not the native, so its key stays closed to a deployment.
  restart_host 1 "${env_[@]}" || return
  body "[$label] an operator reset succeeds" '"reset":true' -X POST -H "$A" "$B/admin/reset"
  body "[$label] after a reset the native still answers" '"path":"notes/5"' -X GET "$B/act/notes/5"
  code "[$label] after a reset a write at the native's key is 403" 403 -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=$route&kind=function"
  body "[$label] after a reset a shadowing write is refused" 'covers this route' -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=notes/1:get&kind=function"
}

cargo build -q -p restactd || { echo "build failed"; exit 1; }
run_matrix "in-process"
run_matrix "process-isolation" RESTACT_ISOLATION=process
run_auth_scoping
run_dormant_record "in-process"
run_dormant_record "process-isolation" RESTACT_ISOLATION=process

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
