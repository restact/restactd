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
#   (b) with the ceiling unset, a deploy declaring request_headers=x-remote-user answers 400 with the shared
#       "not in this server's request-header allowlist" detail;
#   (c) controls: a header on the ceiling deploys (201), so the 400 is the ceiling's.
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
[ "$have_py$have_js" = 00 ] && exit 0

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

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

matrix_ceiling() { # matrix <label> [KEY=VAL...]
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

printf '\n\033[1;34m==>\033[0m Results: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
