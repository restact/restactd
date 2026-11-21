#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# HTTP-shaped verbs (ADR-0161) wired through serve(), on both executor backends (in-process and
# RESTACT_ISOLATION=process). Two groups share one host setup, port handling and cleanup.
#
# Request-header ceiling (JavaScript verbs; needs the JS runner, RESTACT_REQUIRE_JS=1 fails without it):
#   (a) a boot with RESTACT_TRUSTED_IDENTITY_HEADER and the same name in RESTACT_VERB_HTTP_REQUEST_HEADERS
#       is refused, and the refusal names the variable (a client could otherwise forge the identity);
#   (b) with the ceiling unset, a deploy declaring request_headers=x-remote-user (the trusted identity
#       header) answers 400 with the shared "not in this server's request-header allowlist" detail;
#   (c) controls: a header on the ceiling deploys (201), so the 400 is the ceiling's;
#   (d) request header access (ADR-0161 D12, D13): a declared field is read, an undeclared one is invalid-input
#       naming request_headers, a composed child, a lifecycle hook and an accessor see none, a repeated field or a
#       byte outside visible ASCII is 400, a stored name the ceiling dropped is 501, and the switch alone carries
#       the default ceiling. A stored record naming `cookie` or the OIDC token header cannot be produced by a deploy,
#       so those two cells run in-crate (wasm_exec/http_request_tests.rs).
# The verbs of (a) to (d) are JavaScript.
#
# The probe verb over HTTP (ADR-0161 D10, D13, D21; examples/http-probe), in-process and under isolation:
#   (e) the status and Location the verb sets reach the client (201, 303 under a grant);
#   (f) a status of 400 or more discards the write set, and a status below 400 commits it;
#   (g) a status of 400 or more publishes no event, and one below 400 does (the control);
#       (An Idempotency-Key replay needs a caller with an identity, so it is in http-verb-edge-test.sh.)
#
# A script verb's `handle` (ADR-0161 D9), JavaScript and Python, in-process and under isolation:
#   (i) a bad return (an unknown key such as `statusCode`) is a 500 invalid-verb-response with a bounded detail;
#   (j) a caught refused setter is still a 500;
#   (k) a returned member replaces an earlier setter's value;
#   (l) a returned undefined/None status leaves the setter's.
#
# What an HTTP verb's outcome means when another verb composes it and when a registration fires it
# (ADR-0161 D15), on both executor backends (in-process and RESTACT_ISOLATION=process).
#
#   (1) a composed HTTP function answering 400, 415, 422, 403, 404, 410 or 409 reaches its caller as the
#       draft's code (invalid-input, forbidden, not-found, conflict) with a message naming the status;
#       one answering below 400, and a 302 under a redirect grant, returns its body;
#   (2) a schedule or a subscription whose target answers 422 or 409 records a failed firing with the
#       mapped code; the same target answering 200 records ok (the control, which proves it fired);
#   (3) a lifecycle hook answering 422 is logged as not fired, and the write that fired it stands.
# The verbs are Python source verbs (a `handle` sets the status), so this suite needs the Python runner;
# RESTACT_REQUIRE_PY=1 turns its absence into a failure. Accessor dispatch is in accessor-test.sh.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
JA='Content-Type: application/json'
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
HANDLE='function handle(i){ return {status: 201, body: "ok"}; }'
DETAIL="not in this server's request-header allowlist"
PY='Content-Type: text/x-python'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init http-verbs; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d: wanted $w, got $c"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

have_py=1; have_js=1
if [ ! -f "$PY_RUNNER" ]; then
  [ "${RESTACT_REQUIRE_PY:-0}" = 1 ] && { echo "RESTACT_REQUIRE_PY=1 but the Python runner is unavailable ($PY_RUNNER)"; exit 2; }
  echo "skip: Python runner not built (scripts/build-py-runner.sh)"; have_py=0
fi
if [ ! -f "$JS_RUNNER" ]; then
  # RESTACT_REQUIRE_JS=1 (CI) turns a missing runner into a failure, not a skip.
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "FAIL: JS runner not built ($JS_RUNNER) but RESTACT_REQUIRE_JS=1: scripts/build-js-runner.sh" >&2; exit 1; fi
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; have_js=0
fi

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component http-probe || { echo "http-probe build failed"; exit 2; }
build_guest component http-probe-gated || { echo "http-probe-gated build failed"; exit 2; }
HPROBE=examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm
HPROBE_GATED=examples/http-probe-gated/target/wasm32-wasip1/release/http_probe_gated.wasm   # also has publish (events)

fresh_data() { [ -n "$DATA" ] && rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-http-verbs.XXXXXX")"; }

start_host_idhdr() { # start_host KEY=VAL...
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=on RESTACT_OBJECT_BINDING=implicit RESTACT_TRUSTED_IDENTITY_HEADER=X-Remote-User "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

deploy_js() { # deploy <verb> <extra query> -> body, newline, status
  curl -gs -w '\n%{http_code}' -X POST -H 'X-Remote-User: alice' -H 'Content-Type: text/javascript' --data-binary "$HANDLE" \
    "$B/v1/modules?verb=$1&kind=action&lang=text/javascript&http=true&exec=public&wall_ms=30000$2"
}

deploy_src() { # deploy_src <verb> <kind> <extra query> <source> -> body, newline, status
  curl -gs -w '\n%{http_code}' -X POST -H 'X-Remote-User: alice' -H 'Content-Type: text/javascript' --data-binary "$4" \
    "$B/v1/modules?verb=$1&kind=$2&lang=text/javascript&http=true&exec=public&wall_ms=30000$3"
}

# call <method> <path> [curl args...] -> body, newline, status
call() { local m="$1" u="$2"; shift 2; curl -gs -w '\n%{http_code}' -X "$m" -H 'X-Remote-User: alice' -H 'Content-Type: application/json' "$@" "$B$u"; }
status_of() { printf '%s' "${1##*$'\n'}"; }

expect() { # expect <label> <want status> <want substring or ''> <not-substring or ''> <response>
  local s; s="$(status_of "$5")"
  [ "$s" = "$2" ] && ok "$1 ($s)" || bad "$1: wanted $2, got '$5'"
  [ -z "$3" ] || { case "$5" in *"$3"*) ok "$1: carries '$3'";; *) bad "$1: wanted *$3* in '$5'";; esac; }
  [ -z "$4" ] || { case "$5" in *"$4"*) bad "$1: must not carry '$4': '$5'";; *) ok "$1: does not carry '$4'";; esac; }
}

request_matrix() { # request_matrix <label> [KEY=VAL...]
  local p="$1"; shift
  say "[$p] request header access"
  fresh_data
  start_host_idhdr RESTACT_VERB_HTTP_REQUEST_HEADERS=x-custom "$@" || return 1
  local r hdl
  hdl='function handle(i){ return {body: "ev=" + request.header("x-github-event")}; }'
  r="$(deploy_src hdr:read action '&request_headers=x-github-event' "$hdl")"; expect "[$p] deploy a verb declaring x-github-event" 201 '' '' "$r"
  r="$(call POST /v1/hdr:read -H 'x-github-event:  push ' -d '{}')"; expect "[$p] a declared x-github-event is read, trimmed" 200 'ev=push' '' "$r"
  r="$(call POST /v1/hdr:read -d '{}')"; expect "[$p] a declared field the request lacks is none" 200 'ev=null' '' "$r"

  r="$(deploy_src hdr:undeclared action '&request_headers=x-github-event' 'function handle(i){ request.header("accept"); return {body: "unreached"}; }')"
  expect "[$p] deploy the undeclared-name verb" 201 '' '' "$r"
  r="$(call POST /v1/hdr:undeclared -H 'Accept: text/x-secret-accept' -d '{}')"
  expect "[$p] an undeclared accept is invalid-input naming request_headers" 422 'request_headers' 'x-secret-accept' "$r"
  case "$r" in *unreached*) bad "[$p] the verb ran past the refused call";; *) ok "[$p] the verb did not run past the refused call";; esac

  r="$(call POST /v1/hdr:read -H 'x-github-event: push' -H 'x-github-event: ping' -d '{}')"
  expect "[$p] x-github-event sent twice is 400" 400 '' 'ev=' "$r"
  r="$(call POST /v1/hdr:read -H $'x-github-event: pu\x80sh' -d '{}')"
  expect "[$p] a value with byte 0x80 is 400" 400 '' 'ev=' "$r"
  r="$(call POST /v1/hdr:read -H $'x-other: a\x80b' -H 'x-github-event: push' -d '{}')"
  expect "[$p] control: the same byte in an undeclared field is ignored" 200 'ev=push' '' "$r"

  # A composed child reads none, the root reads the value.
  r="$(deploy_src hdr:child function '&request_headers=x-github-event' 'function handle(i){ return {body: String(request.header("x-github-event"))}; } function invoke(i){ return String(request.header("x-github-event")); }')"
  expect "[$p] deploy the child" 201 '' '' "$r"
  r="$(deploy_src hdr:parent action '&request_headers=x-github-event&calls=hdr:child' 'function handle(i){ return {body: "p=" + request.header("x-github-event") + ";c=" + compose("hdr:child", "")}; }')"
  expect "[$p] deploy the parent" 201 '' '' "$r"
  r="$(call POST /v1/hdr:parent -H 'x-github-event: push' -d '{}')"
  expect "[$p] the root frame reads the value" 200 'p=push' '' "$r"
  case "${r#*;c=}" in *null*) ok "[$p] the composed child reads none";; *) bad "[$p] the composed child must read none: '$r'";; esac
  case "${r#*;c=}" in *push*) bad "[$p] the composed child saw the request's value: '$r'";; *) ok "[$p] the child never saw the value";; esac

  # A lifecycle hook that a write in the HTTP verb fires reads none.
  r="$(deploy_src 'hk/%7Bid%7D:onCreate' action '&request_headers=x-github-event&object=allow' 'function invoke(i){ var v; try { v = String(request.header("x-github-event")); } catch (e) { v = "ERR"; } obj.setAt("hooklog", "seen", v); return "ok"; }')"
  expect "[$p] deploy the hook" 201 '' '' "$r"
  r="$(deploy_src hdr:writer action '&request_headers=x-github-event&object=allow' 'function handle(i){ obj.setAt("hk/w1", "k", "v"); return {body: "self=" + request.header("x-github-event")}; }')"
  expect "[$p] deploy the writer" 201 '' '' "$r"
  r="$(call POST /v1/hdr:writer -H 'x-github-event: push' -d '{}')"
  expect "[$p] the writer reads the value" 200 'self=push' '' "$r"
  r="$(call GET /v1/hooklog)"
  expect "[$p] the hook ran (the intercept fired) and read none" 200 'null' 'push' "$r"

  # An HTTP accessor is not a route entry: a PUT carrying the field reaches it with no request fields.
  r="$(deploy_src 'acc/%7Bid%7D:update' action '&request_headers=x-github-event' 'function handle(i){ return {body: "acc=" + request.header("x-github-event")}; }')"
  expect "[$p] deploy the HTTP accessor" 201 '' '' "$r"
  r="$(call PUT /v1/acc/1 -H 'x-github-event: push' -d '{"k":"v"}')"
  expect "[$p] an accessor reads none on a PUT carrying the field" 200 'acc=null' 'push' "$r"

  # A stored name the ceiling no longer holds: restart without x-custom.
  r="$(deploy_src hdr:custom action '&request_headers=x-custom' 'function handle(i){ return {body: "c=" + request.header("x-custom")}; }')"
  expect "[$p] deploy a verb declaring x-custom (the ceiling holds it)" 201 '' '' "$r"
  r="$(call POST /v1/hdr:custom -H 'x-custom: v1' -d '{}')"; expect "[$p] control: x-custom is read while the ceiling holds it" 200 'c=v1' '' "$r"
  start_host_idhdr "$@" || return 1
  r="$(call POST /v1/hdr:custom -H 'x-custom: v-secret' -d '{}')"
  expect "[$p] after a restart without x-custom in the ceiling the verb is 501 naming it" 501 'x-custom' 'v-secret' "$r"
  case "$r" in *RESTACT_VERB_HTTP_REQUEST_HEADERS*) ok "[$p] the 501 names the variable";; *) bad "[$p] the 501 must name RESTACT_VERB_HTTP_REQUEST_HEADERS: '$r'";; esac
  if grep -E 'warning:' "$LOG" | grep 'x-custom' | grep -q 'hdr:custom'; then ok "[$p] the boot warning names the verb and x-custom"; else bad "[$p] no boot 'warning:' line naming hdr:custom and x-custom in $LOG"; fi

  # The switch alone carries the default ceiling: no ceiling variable is set.
  r="$(deploy_src hdr:stripe action '&request_headers=stripe-signature' 'function handle(i){ return {body: "s=" + request.header("stripe-signature")}; }')"
  expect "[$p] deploy a verb declaring stripe-signature" 201 '' '' "$r"
  r="$(call POST /v1/hdr:stripe -H 'stripe-signature: t=1,v1=abc' -d '{}')"
  expect "[$p] with only the switch on a declared stripe-signature is read" 200 's=t=1,v1=abc' '' "$r"
  stop_host
}

matrix_ceiling() { # matrix_ceiling <label> [KEY=VAL...]
  local p="$1"; shift
  say "[$p] the identity header may not be on the ceiling"
  fresh_data
  local rc out
  out="$(env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=on RESTACT_TRUSTED_IDENTITY_HEADER=X-Remote-User \
    RESTACT_VERB_HTTP_REQUEST_HEADERS=x-remote-user "$@" timeout 30 ./target/debug/restactd 2>&1 </dev/null)"; rc=$?
  [ "$rc" -ne 0 ] && [ "$rc" -ne 124 ] && ok "[$p] the boot is refused (exit $rc)" || bad "[$p] a boot naming the identity header on the ceiling must refuse, exit $rc: $out"
  case "$out" in *RESTACT_VERB_HTTP_REQUEST_HEADERS*) ok "[$p] the refusal names the variable";; *) bad "[$p] the refusal does not name RESTACT_VERB_HTTP_REQUEST_HEADERS: $out";; esac

  say "[$p] with the ceiling unset a verb may not declare the identity header"
  fresh_data
  start_host_idhdr "$@" || return 1
  local r s
  r="$(deploy_js ok:plain '')"; s="${r##*$'\n'}"
  [ "$s" = 201 ] && ok "[$p] control: an HTTP script verb deploys ($s)" || bad "[$p] control: the script verb should deploy, got '$r'"
  r="$(deploy_js ok:hdr '&request_headers=x-remote-user')"; s="${r##*$'\n'}"
  [ "$s" = 400 ] && ok "[$p] request_headers=x-remote-user -> 400" || bad "[$p] request_headers=x-remote-user: wanted 400, got '$r'"
  case "$r" in *"$DETAIL"*) ok "[$p] the detail is the shared allowlist sentence";; *) bad "[$p] the 400 does not carry '$DETAIL': $r";; esac
  r="$(deploy_js ok:accept '&request_headers=accept')"; s="${r##*$'\n'}"
  [ "$s" = 201 ] && ok "[$p] control: a default-ceiling header deploys ($s)" || bad "[$p] control: request_headers=accept should deploy, got '$r'"
  stop_host
}

start_host() { # start_host [KEY=VAL...]
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-http-verbs.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_PY_RUNNER_WASM="$PY_RUNNER" RESTACT_OBJECT_BINDING=implicit \
      RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

# dep <desc> <route> <kind> <source> [extra query]
dep() { local d="$1" verb="$2" kind="$3" src="$4"; shift 4; code "$d" 201 -X POST -H "$PY" --data-binary "$src" "$B/v1/modules?verb=$verb&kind=$kind&lang=text/x-python&$WALL$*"; }

# A handle that answers STATUS with a body.
answering() { printf "def handle(i):\n    return {'status': %s, 'body': 'kid-body'}\n" "$1"; }

# A caller of ROUTE that returns what the composed call returned, or the error it raised.
caller_of() { printf "def invoke(i):\n    try:\n        return 'OK:' + compose('%s', '')\n    except Exception as e:\n        return 'ERR:' + str(e)\n" "$1"; }

# wait_outcome <kind> <id> -> the record once it holds a lastOutcome
wait_outcome() {
  local out=
  for _ in $(seq 1 80); do
    out="$(curl -gs "$B/v1/$1/$2")"
    case "$out" in *'"lastOutcome"'*) break;; esac
    sleep 0.5
  done
  printf '%s' "$out"
}

expect_failed() { # expect_failed <desc> <record> <code>
  case "$2" in *'"lastOutcome":"error"'*) ok "$1 is a failed firing";; *) bad "$1 is not a failed firing: $2";; esac
  case "$2" in *"\"code\":\"$3\""*) ok "$1 records $3";; *) bad "$1 does not record $3: $2";; esac
}

matrix() {
  local p="$1" iso="$2" kid st want out
  start_host ${iso:+RESTACT_ISOLATION=process} || return 1

  say "[$p] composition: an HTTP child's status of 400 or more is the table's error"
  for row in 400:invalid-input 415:invalid-input 422:invalid-input 403:forbidden 404:not-found 410:not-found 409:conflict; do
    st="${row%%:*}"; want="${row#*:}"
    dep "[$p] deploy the child answering $st" "cc$st:view" function "$(answering "$st")" '&exec=public&http=true'
    dep "[$p] deploy its caller" "cp$st:run" action "$(caller_of "cc$st:view")" "&exec=public&calls=cc$st:view"
    out="$(curl -gs -X POST --data x "$B/v1/cp$st:run")"
    case "$out" in ERR:*) ok "[$p] $st: the caller saw an error";; *) bad "[$p] $st: the caller did not see an error: $out";; esac
    case "$out" in *"$want"*) ok "[$p] $st maps to $want";; *) bad "[$p] $st: wanted $want in: $out";; esac
    case "$out" in *"$st"*) ok "[$p] $st: the message names the status";; *) bad "[$p] $st: the message does not name the status: $out";; esac
    case "$out" in *kid-body*) bad "[$p] $st: a failed child's body reached its caller: $out";; *) ok "[$p] $st: the failed child's body did not pass up";; esac
  done

  say "[$p] composition: below 400 the body is returned"
  dep "[$p] deploy the 200 child" 'cc200:view' function "$(answering 200)" '&exec=public&http=true'
  dep "[$p] deploy its caller" 'cp200:run' action "$(caller_of cc200:view)" '&exec=public&calls=cc200:view'
  out="$(curl -gs -X POST --data x "$B/v1/cp200:run")"
  [ "$out" = "OK:kid-body" ] && ok "[$p] control: a 200 child returns its body" || bad "[$p] control: wanted OK:kid-body, got $out"
  dep "[$p] deploy a redirecting child" 'cc302:view' function "def handle(i):
    return {'status': 302, 'headers': {'Location': '/elsewhere'}, 'body': 'moved'}" '&exec=public&http=true&redirects=same-origin'
  dep "[$p] deploy its caller" 'cp302:run' action "$(caller_of cc302:view)" '&exec=public&calls=cc302:view'
  out="$(curl -gs -X POST --data x "$B/v1/cp302:run")"
  [ "$out" = "OK:moved" ] && ok "[$p] a composed 302 returns its body as a success" || bad "[$p] a composed 302: wanted OK:moved, got $out"

  say "[$p] a schedule firing an HTTP verb"
  dep "[$p] deploy the 422 target" 'sc422:run' action "$(answering 422)" '&exec=public&http=true'
  dep "[$p] deploy the 200 target" 'sc200:run' action "$(answering 200)" '&exec=public&http=true'
  local sid
  sid="$(curl -gs -X POST -H "$JA" -d '{"target":"sc200:run","intervalSeconds":1}' "$B/v1/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$sid" ] && ok "[$p] the control schedule registers" || bad "[$p] the control schedule did not register"
  out="$(wait_outcome schedules "$sid")"
  case "$out" in *'"lastOutcome":"ok"'*) ok "[$p] control: a target answering 200 fired ok";; *) bad "[$p] control: the 200 target did not fire ok: $out";; esac
  curl -gs -X DELETE "$B/v1/schedules/$sid" >/dev/null
  sid="$(curl -gs -X POST -H "$JA" -d '{"target":"sc422:run","intervalSeconds":1}' "$B/v1/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$sid" ] && ok "[$p] the schedule on the 422 target registers" || bad "[$p] the 422 schedule did not register"
  expect_failed "[$p] a schedule whose target answers 422" "$(wait_outcome schedules "$sid")" invalid-input
  curl -gs -X DELETE "$B/v1/schedules/$sid" >/dev/null

  say "[$p] a subscription delivering to an HTTP verb"
  dep "[$p] deploy the 409 target" 'sb409:run' action "$(answering 409)" '&exec=public&http=true'
  code "[$p] seed the topic object" 201 -X PUT -H "$JA" -d '{"v":"0"}' "$B/v1/sbt/1"
  local subid
  subid="$(curl -gs -X POST -H "$JA" -d '{"target":"sb409:run","topic":"sbt/1"}' "$B/v1/subscriptions" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$subid" ] && ok "[$p] the subscription registers" || bad "[$p] the subscription did not register"
  code "[$p] a write publishes the event" 204 -X PUT -H "$JA" -d '{"v":"1"}' "$B/v1/sbt/1"
  expect_failed "[$p] a subscription whose target answers 409" "$(wait_outcome subscriptions "$subid")" conflict
  curl -gs -X DELETE "$B/v1/subscriptions/$subid" >/dev/null

  say "[$p] a lifecycle hook answering 422"
  dep "[$p] deploy hk/{id}:onCreate answering 422" 'hk/%7Bid%7D:onCreate' action "$(answering 422)" '&exec=public&http=true&object=allow'
  code "[$p] the write that fires it still succeeds" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/hk/1"
  local seen=
  for _ in $(seq 1 40); do
    grep -E '\[hook [^]]*onCreate\] not fired' "$LOG" 2>/dev/null | grep -q 'invalid-input' && { seen=1; break; }
    sleep 0.25
  done
  [ -n "$seen" ] && ok "[$p] the hook is logged as not fired with invalid-input" || bad "[$p] no 'not fired ... invalid-input' hook line in the host log"
  code "[$p] the write stands" 200 "$B/v1/hk/1"
}


# ---- the probe verb over HTTP (e)-(g) ---------------------------------------------------------------

# pdep <desc> <route> <kind> <extra query>: upload the probe component as an HTTP verb; pdep_with <wasm> does the same with another component.
pdep_with() { local w="$1" d="$2" verb="$3" kind="$4"; shift 4; code "$d" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$w" "$B/v1/modules?verb=$verb&kind=$kind&http=true$*"; }
pdep() { pdep_with "$HPROBE" "$@"; }
# pcall <route> <ops json> [curl args] -> body, newline, status
pcall() { local r="$1" ops="$2"; shift 2; curl -gs -w '\n%{http_code}' -X POST -H "$JA" --data-binary "$ops" "$@" "$B/v1/$r"; }
pbody() { printf '%s' "${1%$'\n'*}"; }

probe_matrix() { # probe_matrix <label> <iso>
  local p="$1" iso="$2" r hdrs ops
  start_host ${iso:+RESTACT_ISOLATION=process} || return 1

  say "[$p] the status and Location the verb sets"
  pdep "[$p] deploy the probe action" 'pt:act' action '&exec=public&redirects=same-origin'
  ops='[{"op":"set-status","value":201},{"op":"set-header","name":"Location","value":"/pt/1"},{"op":"body","value":"made"}]'
  hdrs="$(curl -gs -D - -o /dev/null -X POST -H "$JA" --data-binary "$ops" "$B/v1/pt:act")"
  case "$hdrs" in HTTP/*" 201"*) ok "[$p] the verb's 201 is the response status";; *) bad "[$p] wanted 201, got: $hdrs";; esac
  case "$hdrs" in *[Ll]ocation:\ /pt/1*) ok "[$p] the verb's Location reaches the client";; *) bad "[$p] no Location: /pt/1 in: $hdrs";; esac
  r="$(pcall pt:act "$ops")"; [ "$(pbody "$r")" = made ] && ok "[$p] the verb's body is the response body" || bad "[$p] wanted body 'made', got '$r'"
  ops='[{"op":"set-status","value":303},{"op":"set-header","name":"Location","value":"/pt/2"}]'
  hdrs="$(curl -gs -D - -o /dev/null -X POST -H "$JA" --data-binary "$ops" "$B/v1/pt:act")"
  case "$hdrs" in HTTP/*" 303"*) ok "[$p] a 303 under a same-origin grant is served";; *) bad "[$p] wanted 303, got: $hdrs";; esac
  case "$hdrs" in *[Ll]ocation:\ /pt/2*) ok "[$p] the 303 carries its Location";; *) bad "[$p] no Location: /pt/2 in: $hdrs";; esac
  pdep "[$p] deploy a probe with no redirect grant" 'ptn:act' action '&exec=public'
  r="$(pcall ptn:act "$ops")"
  expect "[$p] a 303 without a grant is refused" 500 'invalid-verb-response' '' "$r"

  say "[$p] a status of 400 or more discards the write set"
  pdep "[$p] deploy the discard probe" 'ptdc:act' action '&exec=public'
  r="$(pcall ptdc:act '[{"op":"set","value":"committed-9"},{"op":"set-status","value":201}]')"
  expect "[$p] control: a 201 write answers 201" 201 '' '' "$r"
  r="$(curl -gs "$B/v1/ptdc")"
  case "$r" in *committed-9*) ok "[$p] control: a status below 400 commits the write";; *) bad "[$p] control: the 201 write is not stored (the intercept is vacuous): $r";; esac
  for st in 409 422; do
    r="$(pcall ptdc:act "[{\"op\":\"set\",\"value\":\"discarded-$st\"},{\"op\":\"set-status\",\"value\":$st},{\"op\":\"body\",\"value\":\"no\"}]")"
    expect "[$p] a write answering $st keeps the verb's status" "$st" '' '' "$r"
    [ "$(pbody "$r")" = no ] && ok "[$p] a write answering $st keeps the verb's body" || bad "[$p] a write answering $st lost the verb's body: $r"
    r="$(curl -gs "$B/v1/ptdc")"
    case "$r" in *"discarded-$st"*) bad "[$p] a $st left its write behind: $r";; *) ok "[$p] a $st discards the write set";; esac
  done

  say "[$p] a status of 400 or more publishes no event"
  code "[$p] create the topic object" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/ptev/t"
  pdep_with "$HPROBE_GATED" "[$p] deploy the publisher probe" 'ptev:act' action '&exec=public'
  r="$(pcall ptev:act '[{"op":"publish","topic":"ptev/t","name":"dropped","data":"{}"},{"op":"set-status","value":409}]')"
  expect "[$p] the 409 publisher answers 409" 409 '' '' "$r"
  r="$(pcall ptev:act '[{"op":"publish","topic":"ptev/t","name":"kept","data":"{}"},{"op":"set-status","value":200}]')"
  expect "[$p] control: the 200 publisher answers 200" 200 '' '' "$r"
  r="$(curl -gsN -m 3 -H 'Accept: text/event-stream' "$B/v1/ptev/t" 2>/dev/null || true)"
  case "$r" in *"event: kept"*) ok "[$p] control: a status below 400 publishes its event";; *) bad "[$p] control: the 200 event is not on the stream (the intercept is vacuous): $r";; esac
  case "$r" in *"event: dropped"*) bad "[$p] a 409's event reached the stream: $r";; *) ok "[$p] a status of 400 or more publishes no event";; esac

  stop_host
}

# ---- a script verb's `handle` (i)-(l) ---------------------------------------------------------------

# hdep <desc> <route> <media type> <lang> <source>
hdep() { code "$1" 201 -X POST -H "Content-Type: $3" --data-binary "$5" "$B/v1/modules?verb=$2&kind=action&lang=$4&http=true&exec=public&$WALL"; }

handle_cells() { # handle_cells <label> <tier: js|py>
  local p="$1" t="$2" r bad_src big_src caught_src replace_src undef_src
  if [ "$t" = js ]; then
    local mt=text/javascript
    bad_src='function handle(i){ return {statusCode: 201}; }'
    big_src="function handle(i){ return { ['k'.repeat(1000000)]: 1 }; }"
    caught_src="function handle(i){ try { response.setStatus(401); } catch (e) {} return {status: 200, body: 'carried-on'}; }"
    replace_src="function handle(i){ response.setStatus(202); return {status: 201, body: 'x'}; }"
    undef_src="function handle(i){ response.setStatus(202); return {status: undefined, body: 'x'}; }"
  else
    local mt=text/x-python
    bad_src=$'def handle(i):\n    return {\'statusCode\': 201}\n'
    big_src=$'def handle(i):\n    return {\'k\' * 1000000: 1}\n'
    caught_src=$'def handle(i):\n    try:\n        response.set_status(401)\n    except Exception:\n        pass\n    return {\'status\': 200, \'body\': \'carried-on\'}\n'
    replace_src=$'def handle(i):\n    response.set_status(202)\n    return {\'status\': 201, \'body\': \'x\'}\n'
    undef_src=$'def handle(i):\n    response.set_status(202)\n    return {\'status\': None, \'body\': \'x\'}\n'
  fi
  local lang="$mt"
  say "[$p] $t handle: a bad return, a caught setter, a returned member over a setter"
  hdep "[$p/$t] deploy the unknown-key handle" "h$t-bad:act" "$mt" "$lang" "$bad_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/v1/h$t-bad:act")"
  expect "[$p/$t] an unknown key (statusCode) is a 500 invalid-verb-response" 500 'invalid-verb-response' '' "$r"
  case "$r" in *statusCode*) ok "[$p/$t] the detail names the key";; *) bad "[$p/$t] the detail does not name statusCode: $r";; esac
  hdep "[$p/$t] deploy the oversized-key handle" "h$t-big:act" "$mt" "$lang" "$big_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/v1/h$t-big:act")"
  expect "[$p/$t] a megabyte key is a 500 invalid-verb-response" 500 'invalid-verb-response' '' "$r"
  [ "${#r}" -lt 1000 ] && ok "[$p/$t] the detail is bounded (${#r} bytes)" || bad "[$p/$t] the detail echoes the key: ${#r} bytes"
  hdep "[$p/$t] deploy the caught-setter handle" "h$t-caught:act" "$mt" "$lang" "$caught_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/v1/h$t-caught:act")"
  expect "[$p/$t] a caught refused setter is still a 500" 500 'invalid-verb-response' 'carried-on' "$r"
  hdep "[$p/$t] deploy the replace handle" "h$t-rep:act" "$mt" "$lang" "$replace_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/v1/h$t-rep:act")"
  expect "[$p/$t] a returned status replaces the setter's 202" 201 '' '' "$r"
  hdep "[$p/$t] deploy the undefined-status handle" "h$t-undef:act" "$mt" "$lang" "$undef_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/v1/h$t-undef:act")"
  expect "[$p/$t] a returned undefined/None status leaves the setter's 202" 202 '' '' "$r"
}

handle_matrix() { # handle_matrix <label> <iso>
  local p="$1" iso="$2"
  start_host ${iso:+RESTACT_ISOLATION=process} || return 1
  [ "$have_js" = 1 ] && handle_cells "$p" js
  [ "$have_py" = 1 ] && handle_cells "$p" py
  stop_host
}

if [ "$have_js" = 1 ]; then
  say "Request-header ceiling: in-process"
  matrix_ceiling in-proc
  say "Request-header ceiling: process isolation"
  matrix_ceiling iso RESTACT_ISOLATION=process
fi
if [ "$have_py" = 1 ]; then
  say "Backend: in-process"
  matrix inproc ""
  say "Backend: process isolation"
  matrix process 1
fi

if [ "$have_js" = 1 ]; then
  say "Request header access: in-process"
  request_matrix in-proc
  say "Request header access: process isolation"
  request_matrix iso RESTACT_ISOLATION=process
fi
say "Probe verb over HTTP: in-process"
probe_matrix probe-inproc ""
say "Probe verb over HTTP: process isolation"
probe_matrix probe-iso 1
say "Script handle: in-process"
handle_matrix handle-inproc ""
say "Script handle: process isolation"
handle_matrix handle-iso 1
printf '\n\033[1;34m==>\033[0m Results: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
