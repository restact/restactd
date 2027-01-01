#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
. "$(dirname "${BASH_SOURCE[0]}")/lib/pg-db.sh"
# HTTP-shaped verbs (ADR-0161) wired through serve(), on both executor backends (in-process and
# RESTACT_ISOLATION=process):
#   (1) Request-header ceiling & access (JS): boot refusal with trusted identity header, deploy refusal
#       when unset, declared header read/trimmed/absent, undeclared 422, repeated/non-ASCII 400, composed
#       child/hook/accessor see none, stored header dropped from ceiling -> 501, default ceiling;
#   (2) Core open-host HTTP verb matrix (shared host per backend):
#       - Composition + schedules + subscriptions + lifecycle hooks (Python handle);
#       - Probe verb (examples/http-probe + http-probe-gated): 201+Location, 303+grant/no-grant 500,
#         >=400 discards writes & suppresses events;
#       - Script `handle` (JS + Python): unknown key, megabyte key bounded detail, caught refused setter
#         still 500, returned status replaces setter, undefined/None leaves setter;
#       - SDK HTTP verb (examples/http-sdk): deploy http=true -> 201, omit http=true -> 400, plus switch-off
#         403 disallowed-import & 400 invalid-input;
#   (3) Idempotency-Key claim fate for HTTP verbs (HS256 auth, clock-probe-sdk + http-probe):
#       disconnect mid-run -> 409 then replay, error releases claim, keyed 201 replays status/header/body,
#       other caller own run, keyed 4xx released, SIGKILLed worker keeps 409 (isolation), wall-limit stop
#       near worker deadline releases key (isolation). Supports optional RESTACT_DATABASE_URL;
#   (4) Object deletes from a JS and a Python HTTP verb under atomic-invocation (delete-at and remove-bytes-at commit
#       with the frame; a status of 400 or more keeps the object).
#   (5) Declared query parameters (restactd#2206): request.query/queryAll reads, the core refusal of an undeclared
#       name on every verb call, '*', deploy refusals, ordering against execute/kind/quota/keys/async, handlers off.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
HPROBE=examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm
HPROBE_GATED=examples/http-probe-gated/target/wasm32-wasip1/release/http_probe_gated.wasm
HTTP_SDK=examples/http-sdk/target/wasm32-wasip2/release/http_sdk.wasm
CLOCK=examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
JA='Content-Type: application/json'
PY='Content-Type: text/x-python'
HANDLE='function handle(i){ return {status: 201, body: "ok"}; }'
DETAIL="not in this server's request-header allowlist"
SECRET="edge-test-secret-$$-padding-to-32-bytes"
# RESTACT_DATABASE_URL (an admin URL on a PostgreSQL server) moves the edge legs to PostgreSQL. It is taken out of the
# environment so every other host start stays on its data directory.
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"; PG_PREFIX=ve; unset RESTACT_DATABASE_URL
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init http-verbs; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d: wanted $w, got $c"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() {
  local h p sig exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$1\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup()   { local rc=$?; stop_host; pg_drop_db; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

have_py=1; have_js=1
if [ ! -f "$PY_RUNNER" ]; then
  [ "${RESTACT_REQUIRE_PY:-0}" = 1 ] && { echo "RESTACT_REQUIRE_PY=1 but the Python runner is unavailable ($PY_RUNNER)"; exit 2; }
  echo "skip: Python runner not built (scripts/build-py-runner.sh)"; have_py=0
fi
if [ ! -f "$JS_RUNNER" ]; then
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "FAIL: JS runner not built ($JS_RUNNER) but RESTACT_REQUIRE_JS=1: scripts/build-js-runner.sh" >&2; exit 1; fi
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; have_js=0
fi

say "Build host + guests"
if [ -n "$PG_ADMIN_URL" ]; then
  command -v docker >/dev/null 2>&1 || command -v psql >/dev/null 2>&1 || { echo "RESTACT_DATABASE_URL is set but neither psql nor docker is available"; exit 2; }
  cargo build -p restactd --features postgres >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
else
  cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
fi
build_guest component http-probe || { echo "http-probe build failed"; exit 2; }
build_guest component http-probe-gated || { echo "http-probe-gated build failed"; exit 2; }
build_guest sdk http-sdk || { echo "http-sdk build failed"; exit 2; }
build_guest sdk clock-probe-sdk || { echo "clock-probe-sdk build failed"; exit 2; }
[ -f "$HTTP_SDK" ] || { echo "FAIL no component at $HTTP_SDK"; exit 1; }

fresh_data() { [ -n "$DATA" ] && rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-http-verbs.XXXXXX")"; }

start_host_idhdr() { # start_host_idhdr KEY=VAL...
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=on RESTACT_OBJECT_BINDING=implicit RESTACT_TRUSTED_IDENTITY_HEADER=X-Remote-User "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

start_host() { # start_host [KEY=VAL...]
  stop_host
  fresh_data
  env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_PY_RUNNER_WASM="$PY_RUNNER" RESTACT_OBJECT_BINDING=implicit \
      RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

start_host_edge() { # start_host_edge KEY=VAL...
  stop_host
  local store=()
  [ -n "$PG_ADMIN_URL" ] && { pg_fresh_db || { bad "could not create a database"; return 1; }; store=(RESTACT_DATABASE_URL="$PG_URL" RESTACT_PG_ALLOW_PLAINTEXT=1); }
  env "${store[@]}" RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit \
      RESTACT_WORKER_TIMEOUT_MS=60000 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

deploy_js() {
  curl -gs -w '\n%{http_code}' -X POST -H 'X-Remote-User: alice' -H 'Content-Type: text/javascript' --data-binary "$HANDLE" \
    "$B/act/modules?verb=$1&kind=action&lang=text/javascript&http=true&exec=public&wall_ms=30000$2"
}
deploy_src() {
  curl -gs -w '\n%{http_code}' -X POST -H 'X-Remote-User: alice' -H 'Content-Type: text/javascript' --data-binary "$4" \
    "$B/act/modules?verb=$1&kind=$2&lang=text/javascript&http=true&exec=public&wall_ms=30000$3"
}
call() { local m="$1" u="$2"; shift 2; curl -gs -w '\n%{http_code}' -X "$m" -H 'X-Remote-User: alice' -H 'Content-Type: application/json' "$@" "$B$u"; }
status_of() { printf '%s' "${1##*$'\n'}"; }
body_of() { printf '%s' "${1%$'\n'*}"; }

expect() { # expect <label> <want status> <want substring or ''> <not-substring or ''> <response>
  local s; s="$(status_of "$5")"
  [ "$s" = "$2" ] && ok "$1 ($s)" || bad "$1: wanted $2, got '$5'"
  [ -z "$3" ] || { case "$5" in *"$3"*) ok "$1: carries '$3'";; *) bad "$1: wanted *$3* in '$5'";; esac; }
  [ -z "$4" ] || { case "$5" in *"$4"*) bad "$1: must not carry '$4': '$5'";; *) ok "$1: does not carry '$4'";; esac; }
}

# ---- (1) Request-header ceiling & access --------------------------------------------------------
request_and_ceiling_matrix() { # request_and_ceiling_matrix <label> [KEY=VAL...]
  local p="$1"; shift
  say "[$p] request header access + ceiling enforcement"
  fresh_data
  start_host_idhdr RESTACT_VERB_HTTP_REQUEST_HEADERS=x-custom "$@" || return 1
  local r hdl
  hdl='function handle(i){ return {body: "ev=" + request.header("x-github-event")}; }'
  r="$(deploy_src hdr:read action '&request_headers=x-github-event' "$hdl")"; expect "[$p] deploy a verb declaring x-github-event" 201 '' '' "$r"
  r="$(call POST /act/hdr:read -H 'x-github-event:  push ' -d '{}')"; expect "[$p] a declared x-github-event is read, trimmed" 200 'ev=push' '' "$r"
  r="$(call POST /act/hdr:read -d '{}')"; expect "[$p] a declared field the request lacks is none" 200 'ev=null' '' "$r"

  r="$(deploy_src hdr:undeclared action '&request_headers=x-github-event' 'function handle(i){ request.header("accept"); return {body: "unreached"}; }')"
  expect "[$p] deploy the undeclared-name verb" 201 '' '' "$r"
  r="$(call POST /act/hdr:undeclared -H 'Accept: text/x-secret-accept' -d '{}')"
  expect "[$p] an undeclared accept is invalid-input naming request_headers" 422 'request_headers' 'x-secret-accept' "$r"
  case "$r" in *unreached*) bad "[$p] the verb ran past the refused call";; *) ok "[$p] the verb did not run past the refused call";; esac

  r="$(call POST /act/hdr:read -H 'x-github-event: push' -H 'x-github-event: ping' -d '{}')"
  expect "[$p] x-github-event sent twice is 400" 400 '' 'ev=' "$r"
  r="$(call POST /act/hdr:read -H $'x-github-event: pu\x80sh' -d '{}')"
  expect "[$p] a value with byte 0x80 is 400" 400 '' 'ev=' "$r"
  r="$(call POST /act/hdr:read -H $'x-other: a\x80b' -H 'x-github-event: push' -d '{}')"
  expect "[$p] control: the same byte in an undeclared field is ignored" 200 'ev=push' '' "$r"

  r="$(deploy_src hdr:child function '&request_headers=x-github-event' 'function handle(i){ return {body: String(request.header("x-github-event"))}; } function invoke(i){ return String(request.header("x-github-event")); }')"
  expect "[$p] deploy the child" 201 '' '' "$r"
  r="$(deploy_src hdr:parent action '&request_headers=x-github-event&calls=hdr:child' 'function handle(i){ return {body: "p=" + request.header("x-github-event") + ";c=" + compose("hdr:child", "")}; }')"
  expect "[$p] deploy the parent" 201 '' '' "$r"
  r="$(call POST /act/hdr:parent -H 'x-github-event: push' -d '{}')"
  expect "[$p] the root frame reads the value" 200 'p=push' '' "$r"
  case "${r#*;c=}" in *null*) ok "[$p] the composed child reads none";; *) bad "[$p] the composed child must read none: '$r'";; esac
  case "${r#*;c=}" in *push*) bad "[$p] the composed child saw the request's value: '$r'";; *) ok "[$p] the child never saw the value";; esac

  r="$(deploy_src 'hk/%7Bid%7D:onCreate' action '&request_headers=x-github-event&object=allow' 'function invoke(i){ var v; try { v = String(request.header("x-github-event")); } catch (e) { v = "ERR"; } obj.setAt("hooklog", "seen", v); return "ok"; }')"
  expect "[$p] deploy the hook" 201 '' '' "$r"
  r="$(deploy_src hdr:writer action '&request_headers=x-github-event&object=allow' 'function handle(i){ obj.setAt("hk/w1", "k", "v"); return {body: "self=" + request.header("x-github-event")}; }')"
  expect "[$p] deploy the writer" 201 '' '' "$r"
  r="$(call POST /act/hdr:writer -H 'x-github-event: push' -d '{}')"
  expect "[$p] the writer reads the value" 200 'self=push' '' "$r"
  r="$(call GET /act/hooklog)"
  expect "[$p] the hook ran (the intercept fired) and read none" 200 'null' 'push' "$r"

  r="$(deploy_src 'acc/%7Bid%7D:update' action '&request_headers=x-github-event' 'function handle(i){ return {body: "acc=" + request.header("x-github-event")}; }')"
  expect "[$p] deploy the HTTP accessor" 201 '' '' "$r"
  r="$(call PUT /act/acc/1 -H 'x-github-event: push' -d '{"k":"v"}')"
  expect "[$p] an accessor reads none on a PUT carrying the field" 200 'acc=null' 'push' "$r"

  r="$(deploy_src hdr:custom action '&request_headers=x-custom' 'function handle(i){ return {body: "c=" + request.header("x-custom")}; }')"
  expect "[$p] deploy a verb declaring x-custom (the ceiling holds it)" 201 '' '' "$r"
  r="$(call POST /act/hdr:custom -H 'x-custom: v1' -d '{}')"; expect "[$p] control: x-custom is read while the ceiling holds it" 200 'c=v1' '' "$r"

  # Restart without RESTACT_VERB_HTTP_REQUEST_HEADERS: tests both dropped-header 501 AND default ceiling/identity-header refusal.
  start_host_idhdr "$@" || return 1
  r="$(call POST /act/hdr:custom -H 'x-custom: v-secret' -d '{}')"
  expect "[$p] after a restart without x-custom in the ceiling the verb is 501 naming it" 501 'x-custom' 'v-secret' "$r"
  case "$r" in *RESTACT_VERB_HTTP_REQUEST_HEADERS*) ok "[$p] the 501 names the variable";; *) bad "[$p] the 501 must name RESTACT_VERB_HTTP_REQUEST_HEADERS: '$r'";; esac
  if grep -E 'warning:' "$LOG" | grep 'x-custom' | grep -q 'hdr:custom'; then ok "[$p] the boot warning names the verb and x-custom"; else bad "[$p] no boot 'warning:' line naming hdr:custom and x-custom in $LOG"; fi

  local s
  r="$(deploy_js ok:plain '')"; s="${r##*$'\n'}"
  [ "$s" = 201 ] && ok "[$p] control: an HTTP script verb deploys ($s)" || bad "[$p] control: the script verb should deploy, got '$r'"
  r="$(deploy_js ok:hdr '&request_headers=x-remote-user')"; s="${r##*$'\n'}"
  [ "$s" = 400 ] && ok "[$p] request_headers=x-remote-user -> 400" || bad "[$p] request_headers=x-remote-user: wanted 400, got '$r'"
  case "$r" in *"$DETAIL"*) ok "[$p] the detail is the shared allowlist sentence";; *) bad "[$p] the 400 does not carry '$DETAIL': $r";; esac
  r="$(deploy_js ok:accept '&request_headers=accept')"; s="${r##*$'\n'}"
  [ "$s" = 201 ] && ok "[$p] control: a default-ceiling header deploys ($s)" || bad "[$p] control: request_headers=accept should deploy, got '$r'"

  r="$(deploy_src hdr:stripe action '&request_headers=stripe-signature' 'function handle(i){ return {body: "s=" + request.header("stripe-signature")}; }')"
  expect "[$p] deploy a verb declaring stripe-signature" 201 '' '' "$r"
  r="$(call POST /act/hdr:stripe -H 'stripe-signature: t=1,v1=abc' -d '{}')"
  expect "[$p] with only the switch on a declared stripe-signature is read" 200 's=t=1,v1=abc' '' "$r"
  stop_host
}

# ---- (2) Open-host combined matrix (composition/registrations/hooks + http-probe + handle + http-sdk) ---
dep() { local d="$1" verb="$2" kind="$3" src="$4"; shift 4; code "$d" 201 -X POST -H "$PY" --data-binary "$src" "$B/act/modules?verb=$verb&kind=$kind&lang=text/x-python&$WALL$*"; }
answering() { printf "def handle(i):\n    return {'status': %s, 'body': 'kid-body'}\n" "$1"; }
caller_of() { printf "def invoke(i):\n    try:\n        return 'OK:' + compose('%s', '')\n    except Exception as e:\n        return 'ERR:' + str(e)\n" "$1"; }
wait_outcome() {
  local out=
  for _ in $(seq 1 80); do
    out="$(curl -gs "$B/act/$1/$2")"
    case "$out" in *'"lastOutcome"'*) break;; esac
    sleep 0.5
  done
  printf '%s' "$out"
}
expect_failed() {
  case "$2" in *'"lastOutcome":"error"'*) ok "$1 is a failed firing";; *) bad "$1 is not a failed firing: $2";; esac
  case "$2" in *"\"code\":\"$3\""*) ok "$1 records $3";; *) bad "$1 does not record $3: $2";; esac
}
pdep_with() { local w="$1" d="$2" verb="$3" kind="$4"; shift 4; code "$d" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$w" "$B/act/modules?verb=$verb&kind=$kind&http=true$*"; }
pdep() { pdep_with "$HPROBE" "$@"; }
pcall() { local r="$1" ops="$2"; shift 2; curl -gs -w '\n%{http_code}' -X POST -H "$JA" --data-binary "$ops" "$@" "$B/act/$r"; }
pbody() { printf '%s' "${1%$'\n'*}"; }
hdep() { code "$1" 201 -X POST -H "Content-Type: $3" --data-binary "$5" "$B/act/modules?verb=$2&kind=action&lang=$4&http=true&exec=public&$WALL"; }
deploy_sdk() { curl -gs -w ' %{http_code}' -X POST -H 'Content-Type: application/wasm' --data-binary @"$HTTP_SDK" "$B/act/modules?verb=$1&kind=action&exec=public&wall_ms=30000$2"; }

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
  say "[$p] $t handle: bad return, caught setter, returned member over setter"
  hdep "[$p/$t] deploy the unknown-key handle" "h$t-bad:act" "$mt" "$lang" "$bad_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/h$t-bad:act")"
  expect "[$p/$t] an unknown key (statusCode) is a 500 invalid-verb-response" 500 'invalid-verb-response' '' "$r"
  case "$r" in *statusCode*) ok "[$p/$t] the detail names the key";; *) bad "[$p/$t] the detail does not name statusCode: $r";; esac
  hdep "[$p/$t] deploy the oversized-key handle" "h$t-big:act" "$mt" "$lang" "$big_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/h$t-big:act")"
  expect "[$p/$t] a megabyte key is a 500 invalid-verb-response" 500 'invalid-verb-response' '' "$r"
  [ "${#r}" -lt 1000 ] && ok "[$p/$t] the detail is bounded (${#r} bytes)" || bad "[$p/$t] the detail echoes the key: ${#r} bytes"
  hdep "[$p/$t] deploy the caught-setter handle" "h$t-caught:act" "$mt" "$lang" "$caught_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/h$t-caught:act")"
  expect "[$p/$t] a caught refused setter is still a 500" 500 'invalid-verb-response' 'carried-on' "$r"
  hdep "[$p/$t] deploy the replace handle" "h$t-rep:act" "$mt" "$lang" "$replace_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/h$t-rep:act")"
  expect "[$p/$t] a returned status replaces the setter's 202" 201 '' '' "$r"
  hdep "[$p/$t] deploy the undefined-status handle" "h$t-undef:act" "$mt" "$lang" "$undef_src"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/h$t-undef:act")"
  expect "[$p/$t] a returned undefined/None status leaves the setter's 202" 202 '' '' "$r"
  if [ "$t" = js ]; then
    # Only the JavaScript runner mints a limit code of its own.
    local oom_src='function handle(i){ try { response.setStatus(401); } catch (e) {} function r(n){ return r(n+1) + 1; } return r(0); }'
    hdep "[$p/$t] deploy the handle that overflows its stack after a refused setter" "h$t-oom:act" "$mt" "$lang" "$oom_src"
    r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/h$t-oom:act")"
    expect "[$p/$t] the runner's memory-limit outlives a refused setter" 507 'memory-limit' 'invalid-verb-response' "$r"
  fi
}

# update-at (feature object-update) is held in an HTTP verb's frame like set-at; update-at-if is refused there as
# set-at-if is. A verb outside an HTTP call tree swaps with it.
update_cells() { # update_cells <label> <tier: js|py>
  local p="$1" t="$2" mt src child r o
  if [ "$t" = js ]; then
    mt=text/javascript
    src='function handle(i){ const [m, p, s, v] = String(i).split(" "); let out = "ok"; try { if (m === "at") obj.updateAt(p, "k", v); else if (m === "if") obj.updateAtIf(p, "k", v, "v"); else obj.setAtIf(p, "k", v, "v"); } catch (e) { out = String(e); } return {status: Number(s), body: out}; }'
    child='function invoke(i){ try { obj.updateAtIf(String(i), "k", "child", "v"); } catch (e) { return String(e); } return "ok"; }'
  else
    mt=text/x-python
    src=$'def handle(i):\n    m, p, s, v = i.split(" ")\n    out = "ok"\n    try:\n        if m == "at":\n            obj.update_at(p, "k", v)\n        elif m == "if":\n            obj.update_at_if(p, "k", v, "v")\n        else:\n            obj.set_at_if(p, "k", v, "v")\n    except Exception as e:\n        out = str(e)\n    return {"status": int(s), "body": out}\n'
    child=$'def invoke(i):\n    try:\n        obj.update_at_if(i, "k", "child", "v")\n    except Exception as e:\n        return str(e)\n    return "ok"\n'
  fi
  say "[$p] $t handle: update-at commits with the frame, update-at-if is refused"
  hdep "[$p/$t] deploy the updating handle" "up$t:act" "$mt" "$mt" "$src"
  o="up/$t-$p"
  code "[$p/$t] seed $o" 201 -X PUT -H "$JA" -d '{"k":"v","other":"o"}' "$B/act/$o"
  ur() { curl -gs -w '\n%{http_code}' -X POST --data-binary "$1" "$B/act/up$t:act"; }
  r="$(ur "at $o 409 discarded")"; expect "[$p/$t] a 409 handle keeps its status" 409 ok '' "$r"
  r="$(curl -gs "$B/act/$o")"; case "$r" in *'"k":"v"'*) ok "[$p/$t] the 409 discarded the update";; *) bad "[$p/$t] the 409 left: $r";; esac
  r="$(ur "at $o 200 held")"; expect "[$p/$t] a 200 handle answers 200" 200 ok '' "$r"
  r="$(curl -gs "$B/act/$o")"
  case "$r" in *'"k":"held"'*) ok "[$p/$t] the 200 committed the update";; *) bad "[$p/$t] after the 200: $r";; esac
  case "$r" in *'"other":"o"'*) ok "[$p/$t] the update kept the other property";; *) bad "[$p/$t] the other property is gone: $r";; esac
  r="$(ur "at $o-absent 200 x")"; expect "[$p/$t] update-at on an absent object is not-found" 200 not-found '' "$r"
  code "[$p/$t] and creates nothing" 404 "$B/act/$o-absent"
  code "[$p/$t] seed $o-c" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$o-c"
  r="$(ur "cas $o-c 200 swapped")"; expect "[$p/$t] control: set-at-if is refused in an HTTP verb" 200 unsupported-consistency '' "$r"
  r="$(ur "if $o-c 200 swapped")"; expect "[$p/$t] update-at-if is refused in an HTTP verb" 200 unsupported-consistency '' "$r"
  code "[$p/$t] deploy the plain updater" 201 -X POST -H "Content-Type: $mt" --data-binary "$child" "$B/act/modules?verb=uc$t:run&kind=action&lang=$mt&exec=public&$WALL"
  r="$(curl -gs "$B/act/$o-c")"; case "$r" in *'"k":"v"'*) ok "[$p/$t] the refused swaps wrote nothing";; *) bad "[$p/$t] a refused swap wrote: $r";; esac
  r="$(curl -gs -X POST --data-binary "$o-c" "$B/act/uc$t:run")"
  case "$r" in ok|'"ok"') ok "[$p/$t] control: a plain verb swaps with update-at-if";; *) bad "[$p/$t] control: wanted ok, got '$r'";; esac
  r="$(curl -gs "$B/act/$o-c")"; case "$r" in *'"k":"child"'*) ok "[$p/$t] control: the swap is stored";; *) bad "[$p/$t] control: not stored: $r";; esac
}

# remove-at-if (feature object-remove-if) is refused in an HTTP verb's frame, and an HTTP verb cannot require it.
remove_if_cells() { # remove_if_cells <label> <tier: js|py>
  local p="$1" t="$2" mt src child r o
  if [ "$t" = js ]; then
    mt=text/javascript
    src='function handle(i){ let out = "ok"; try { obj.removeAtIf(String(i), "k", "v"); } catch (e) { out = String(e); } return {status: 200, body: out}; }'
    child='function invoke(i){ try { obj.removeAtIf(String(i), "k", "v"); } catch (e) { return String(e); } return "ok"; }'
  else
    mt=text/x-python
    src=$'def handle(i):\n    out = "ok"\n    try:\n        obj.remove_at_if(i, "k", "v")\n    except Exception as e:\n        out = str(e)\n    return {"status": 200, "body": out}\n'
    child=$'def invoke(i):\n    try:\n        obj.remove_at_if(i, "k", "v")\n    except Exception as e:\n        return str(e)\n    return "ok"\n'
  fi
  say "[$p] $t handle: remove-at-if is refused"
  hdep "[$p/$t] deploy the removing handle" "rm$t:act" "$mt" "$mt" "$src"
  o="rmif/$t-$p"
  code "[$p/$t] seed $o" 201 -X PUT -H "$JA" -d '{"k":"v","other":"o"}' "$B/act/$o"
  r="$(curl -gs -w '\n%{http_code}' -X POST --data-binary "$o" "$B/act/rm$t:act")"
  expect "[$p/$t] remove-at-if is refused in an HTTP verb" 200 unsupported-consistency '' "$r"
  r="$(curl -gs "$B/act/$o")"; case "$r" in *'"k":"v"'*) ok "[$p/$t] the refused removal removed nothing";; *) bad "[$p/$t] a refused removal wrote: $r";; esac
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Content-Type: $mt" --data-binary "$src" "$B/act/modules?verb=rh$t:act&kind=action&lang=$mt&exec=public&http=true&requires=object-remove-if&$WALL")"
  expect "[$p/$t] an HTTP verb cannot require object-remove-if" 400 object-remove-if '' "$r"
  code "[$p/$t] deploy the plain remover" 201 -X POST -H "Content-Type: $mt" --data-binary "$child" "$B/act/modules?verb=rc$t:run&kind=action&lang=$mt&exec=public&requires=object-remove-if&$WALL"
  r="$(curl -gs -X POST --data-binary "$o" "$B/act/rc$t:run")"
  case "$r" in ok|'"ok"') ok "[$p/$t] control: a plain verb removes with remove-at-if";; *) bad "[$p/$t] control: wanted ok, got '$r'";; esac
  r="$(curl -gs "$B/act/$o")"; case "$r" in *'"k"'*) bad "[$p/$t] control: not removed: $r";; *'"other":"o"'*) ok "[$p/$t] control: the removal is stored";; *) bad "[$p/$t] control: unexpected record $r";; esac
}

# ephemeral_cells <label>: events for the open streams only (ADR-0233), from the publisher probe on ptev/t.
ephemeral_cells() {
  local p="$1" live="$RUN_DIR/ephemeral-$1" sp r big row name data want out
  say "[$p] ephemeral events from an HTTP verb"
  curl -gsN --max-time 120 -D "$live.hdr" -H 'Accept: text/event-stream' "$B/act/ptev/t?ephemeral=1" >"$live" 2>/dev/null &
  sp=$!
  # The response head is sent once the stream is subscribed.
  for _ in $(seq 1 100); do grep -q '^HTTP/' "$live.hdr" 2>/dev/null && break; sleep 0.1; done
  grep -q '^HTTP/[0-9.]* 200' "$live.hdr" 2>/dev/null && ok "[$p] ?ephemeral=1 opens the stream" || bad "[$p] ?ephemeral=1 did not open a stream: $(head -1 "$live.hdr" 2>/dev/null)"
  r="$(pcall ptev:act '[{"op":"publish-ephemeral","topic":"ptev/t","name":"eph-dropped","data":"{}"},{"op":"set-status","value":409}]')"
  expect "[$p] a 409 after an ephemeral event" 409 '' 'ERR:' "$r"
  big="$(printf '%4096s' '' | tr ' ' x)"
  for row in 'eph-big|{\"m\":\"'"$big"'\"}|payload-too-large' 'gap|{}|forbidden' 'onDelete|{}|forbidden' '|{}|invalid-input' 'eph-list|[]|invalid-input'; do
    IFS='|' read -r name data want <<<"$row"
    r="$(pcall ptev:act "[{\"op\":\"publish-ephemeral\",\"topic\":\"ptev/t\",\"name\":\"$name\",\"data\":\"$data\"}]")"
    expect "[$p] ephemeral '$name' with ${#data} bytes is refused" 200 "ERR:$want" '' "$r"
  done
  r="$(pcall ptev:act '[{"op":"publish-ephemeral","topic":"ptev/nothing","name":"eph-nowhere","data":"{}"}]')"
  expect "[$p] an ephemeral event on a path with nothing stored is refused" 200 'ERR:forbidden' '' "$r"
  r="$(pcall ptev:act '[{"op":"publish-ephemeral","topic":"ptev/t","name":"eph-sent","data":"{}"},{"op":"set-status","value":202}]')"
  expect "[$p] control: a 202 after an ephemeral event" 202 '' 'ERR:' "$r"
  for _ in $(seq 1 100); do grep -q 'event: eph-sent' "$live" && break; sleep 0.1; done
  sleep 0.1; kill "$sp" 2>/dev/null; wait "$sp" 2>/dev/null
  out="$(cat "$live")"
  case "$out" in
    *'event: eph-sent'*)
      ok "[$p] control: a status below 400 sends its ephemeral event"
      case "$out" in *eph-dropped*) bad "[$p] a 409's ephemeral event was sent: $out";; *) ok "[$p] a status of 400 or more sends none";; esac
      case "$out" in *eph-big*|*eph-list*|*'event: gap'*|*'event: onDelete'*) bad "[$p] a refused ephemeral event was sent: ${out:0:400}";; *) ok "[$p] no refused one was sent";; esac ;;
    *) bad "[$p] control: the 202's ephemeral event did not arrive: ${out:0:400}"; bad "[$p] so nothing shows that the 409's was dropped"; bad "[$p] nor the refused ones" ;;
  esac
  r="$(printf '%s' "$out" | awk 'BEGIN{RS=""} /event: eph-sent/{print; exit}')"
  case "$r" in '') bad "[$p] no frame to look for an id in";; 'id:'*|*$'\nid:'*) bad "[$p] the ephemeral frame has an id: $r";; *) ok "[$p] the ephemeral frame has no id";; esac
  r="$(curl -gsN -m 3 -H 'Accept: text/event-stream' "$B/act/ptev/t?ephemeral=1" 2>/dev/null || true)"
  case "$r" in *eph-*) bad "[$p] an ephemeral event was replayed: $r";; *'event: kept'*) ok "[$p] a new stream replays the kept event only";; *) bad "[$p] the kept event did not replay: $r";; esac
}

open_matrix() { # open_matrix <label> <iso>
  local p="$1" iso="$2" st want out r hdrs ops sid subid seen
  start_host ${iso:+RESTACT_ISOLATION=process} || return 1

  # --- Python composition, schedules, subscriptions, lifecycle hooks ---
  if [ "$have_py" = 1 ]; then
    say "[$p] composition: an HTTP child's status of 400 or more is the table's error"
    for row in 400:invalid-input 415:invalid-input 422:invalid-input 403:forbidden 404:not-found 410:not-found 409:conflict; do
      st="${row%%:*}"; want="${row#*:}"
      dep "[$p] deploy the child answering $st" "cc$st:view" function "$(answering "$st")" '&exec=public&http=true'
      dep "[$p] deploy its caller" "cp$st:run" action "$(caller_of "cc$st:view")" "&exec=public&calls=cc$st:view"
      out="$(curl -gs -X POST --data x "$B/act/cp$st:run")"
      case "$out" in ERR:*) ok "[$p] $st: the caller saw an error";; *) bad "[$p] $st: the caller did not see an error: $out";; esac
      case "$out" in *"$want"*) ok "[$p] $st maps to $want";; *) bad "[$p] $st: wanted $want in: $out";; esac
      case "$out" in *"$st"*) ok "[$p] $st: the message names the status";; *) bad "[$p] $st: the message does not name the status: $out";; esac
      case "$out" in *kid-body*) bad "[$p] $st: a failed child's body reached its caller: $out";; *) ok "[$p] $st: the failed child's body did not pass up";; esac
    done

    say "[$p] composition: below 400 the body is returned"
    dep "[$p] deploy the 200 child" 'cc200:view' function "$(answering 200)" '&exec=public&http=true'
    dep "[$p] deploy its caller" 'cp200:run' action "$(caller_of cc200:view)" '&exec=public&calls=cc200:view'
    out="$(curl -gs -X POST --data x "$B/act/cp200:run")"
    [ "$out" = "OK:kid-body" ] && ok "[$p] control: a 200 child returns its body" || bad "[$p] control: wanted OK:kid-body, got $out"
    dep "[$p] deploy a redirecting child" 'cc302:view' function "def handle(i):
    return {'status': 302, 'headers': {'Location': '/elsewhere'}, 'body': 'moved'}" '&exec=public&http=true&redirects=same-origin'
    dep "[$p] deploy its caller" 'cp302:run' action "$(caller_of cc302:view)" '&exec=public&calls=cc302:view'
    out="$(curl -gs -X POST --data x "$B/act/cp302:run")"
    [ "$out" = "OK:moved" ] && ok "[$p] a composed 302 returns its body as a success" || bad "[$p] a composed 302: wanted OK:moved, got $out"

    say "[$p] a schedule firing an HTTP verb"
    dep "[$p] deploy the 422 target" 'sc422:run' action "$(answering 422)" '&exec=public&http=true'
    dep "[$p] deploy the 200 target" 'sc200:run' action "$(answering 200)" '&exec=public&http=true'
    sid="$(curl -gs -X POST -H "$JA" -d '{"target":"sc200:run","intervalSeconds":1}' "$B/act/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
    [ -n "$sid" ] && ok "[$p] the control schedule registers" || bad "[$p] the control schedule did not register"
    out="$(wait_outcome schedules "$sid")"
    case "$out" in *'"lastOutcome":"ok"'*) ok "[$p] control: a target answering 200 fired ok";; *) bad "[$p] control: the 200 target did not fire ok: $out";; esac
    curl -gs -X DELETE "$B/act/schedules/$sid" >/dev/null
    sid="$(curl -gs -X POST -H "$JA" -d '{"target":"sc422:run","intervalSeconds":1}' "$B/act/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
    [ -n "$sid" ] && ok "[$p] the schedule on the 422 target registers" || bad "[$p] the 422 schedule did not register"
    expect_failed "[$p] a schedule whose target answers 422" "$(wait_outcome schedules "$sid")" invalid-input
    curl -gs -X DELETE "$B/act/schedules/$sid" >/dev/null

    say "[$p] a subscription delivering to an HTTP verb"
    dep "[$p] deploy the 409 target" 'sb409:run' action "$(answering 409)" '&exec=public&http=true'
    code "[$p] seed the topic object" 201 -X PUT -H "$JA" -d '{"v":"0"}' "$B/act/sbt/1"
    subid="$(curl -gs -X POST -H "$JA" -d '{"target":"sb409:run","topic":"sbt/1"}' "$B/act/subscriptions" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
    [ -n "$subid" ] && ok "[$p] the subscription registers" || bad "[$p] the subscription did not register"
    code "[$p] a write publishes the event" 204 -X PUT -H "$JA" -d '{"v":"1"}' "$B/act/sbt/1"
    expect_failed "[$p] a subscription whose target answers 409" "$(wait_outcome subscriptions "$subid")" conflict
    curl -gs -X DELETE "$B/act/subscriptions/$subid" >/dev/null

    say "[$p] a lifecycle hook answering 422"
    dep "[$p] deploy hk/{id}:onCreate answering 422" 'hk/%7Bid%7D:onCreate' action "$(answering 422)" '&exec=public&http=true&object=allow'
    code "[$p] the write that fires it still succeeds" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/hk/1"
    seen=
    for _ in $(seq 1 40); do
      grep -E '\[hook [^]]*onCreate\] not fired' "$LOG" 2>/dev/null | grep -q 'invalid-input' && { seen=1; break; }
      sleep 0.25
    done
    [ -n "$seen" ] && ok "[$p] the hook is logged as not fired with invalid-input" || bad "[$p] no 'not fired ... invalid-input' hook line in the host log"
    code "[$p] the write stands" 200 "$B/act/hk/1"
  fi

  # --- Probe verb over HTTP ---
  say "[$p] probe verb: status, Location, >=400 discard, events"
  pdep "[$p] deploy the probe action" 'pt:act' action '&exec=public&redirects=same-origin'
  ops='[{"op":"set-status","value":201},{"op":"set-header","name":"Location","value":"/pt/1"},{"op":"body","value":"made"}]'
  hdrs="$(curl -gs -D - -o /dev/null -X POST -H "$JA" --data-binary "$ops" "$B/act/pt:act")"
  case "$hdrs" in HTTP/*" 201"*) ok "[$p] the verb's 201 is the response status";; *) bad "[$p] wanted 201, got: $hdrs";; esac
  case "$hdrs" in *[Ll]ocation:\ /pt/1*) ok "[$p] the verb's Location reaches the client";; *) bad "[$p] no Location: /pt/1 in: $hdrs";; esac
  r="$(pcall pt:act "$ops")"; [ "$(pbody "$r")" = made ] && ok "[$p] the verb's body is the response body" || bad "[$p] wanted body 'made', got '$r'"
  ops='[{"op":"set-status","value":303},{"op":"set-header","name":"Location","value":"/pt/2"}]'
  hdrs="$(curl -gs -D - -o /dev/null -X POST -H "$JA" --data-binary "$ops" "$B/act/pt:act")"
  case "$hdrs" in HTTP/*" 303"*) ok "[$p] a 303 under a same-origin grant is served";; *) bad "[$p] wanted 303, got: $hdrs";; esac
  case "$hdrs" in *[Ll]ocation:\ /pt/2*) ok "[$p] the 303 carries its Location";; *) bad "[$p] no Location: /pt/2 in: $hdrs";; esac
  pdep "[$p] deploy a probe with no redirect grant" 'ptn:act' action '&exec=public'
  r="$(pcall ptn:act "$ops")"
  expect "[$p] a 303 without a grant is refused" 500 'invalid-verb-response' '' "$r"

  pdep "[$p] deploy the discard probe" 'ptdc:act' action '&exec=public'
  r="$(pcall ptdc:act '[{"op":"set","value":"committed-9"},{"op":"set-status","value":201}]')"
  expect "[$p] control: a 201 write answers 201" 201 '' '' "$r"
  r="$(curl -gs "$B/act/ptdc")"
  case "$r" in *committed-9*) ok "[$p] control: a status below 400 commits the write";; *) bad "[$p] control: the 201 write is not stored (the intercept is vacuous): $r";; esac
  for st in 409 422; do
    r="$(pcall ptdc:act "[{\"op\":\"set\",\"value\":\"discarded-$st\"},{\"op\":\"set-status\",\"value\":$st},{\"op\":\"body\",\"value\":\"no\"}]")"
    expect "[$p] a write answering $st keeps the verb's status" "$st" '' '' "$r"
    [ "$(pbody "$r")" = no ] && ok "[$p] a write answering $st keeps the verb's body" || bad "[$p] a write answering $st lost the verb's body: $r"
    r="$(curl -gs "$B/act/ptdc")"
    case "$r" in *"discarded-$st"*) bad "[$p] a $st left its write behind: $r";; *) ok "[$p] a $st discards the write set";; esac
  done

  code "[$p] create the topic object" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ptev/t"
  pdep_with "$HPROBE_GATED" "[$p] deploy the publisher probe" 'ptev:act' action '&exec=public&event=allow'
  r="$(pcall ptev:act '[{"op":"publish","topic":"ptev/t","name":"dropped","data":"{}"},{"op":"set-status","value":409}]')"
  expect "[$p] the 409 publisher answers 409" 409 '' '' "$r"
  r="$(pcall ptev:act '[{"op":"publish","topic":"ptev/t","name":"kept","data":"{}"},{"op":"set-status","value":200}]')"
  expect "[$p] control: the 200 publisher answers 200" 200 '' '' "$r"
  r="$(curl -gsN -m 3 -H 'Accept: text/event-stream' "$B/act/ptev/t" 2>/dev/null || true)"
  case "$r" in *"event: kept"*) ok "[$p] control: a status below 400 publishes its event";; *) bad "[$p] control: the 200 event is not on the stream (the intercept is vacuous): $r";; esac
  case "$r" in *"event: dropped"*) bad "[$p] a 409's event reached the stream: $r";; *) ok "[$p] a status of 400 or more publishes no event";; esac
  ephemeral_cells "$p"

  # --- Script `handle` (JS + Python) ---
  [ "$have_js" = 1 ] && handle_cells "$p" js
  [ "$have_py" = 1 ] && handle_cells "$p" py
  [ "$have_js" = 1 ] && update_cells "$p" js
  [ "$have_py" = 1 ] && update_cells "$p" py
  [ "$have_js" = 1 ] && remove_if_cells "$p" js
  [ "$have_py" = 1 ] && remove_if_cells "$p" py

  # --- SDK HTTP verb (examples/http-sdk) ---
  say "[$p] examples/http-sdk (switch on)"
  out="$(deploy_sdk hs:make '&http=true&produces=text/plain')"
  case "$out" in *' 201') ok "[$p] http-sdk switch on: deploy http=true -> 201";; *) bad "[$p] http-sdk switch on: deploy wanted 201, got $out";; esac
  hdrs="$(curl -gsi -X POST --data-binary 'x' "$B/act/hs:make")"
  case "$hdrs" in HTTP/*' 201'*) ok "[$p] http-sdk POST hs:make answers 201";; *) bad "[$p] http-sdk POST hs:make wanted 201, got: $(echo "$hdrs" | head -1)";; esac
  out="$(deploy_sdk hs:plain '')"
  case "$out" in *"'http'"*invalid-input*' 400'|*'(http=true)'*invalid-input*' 400') ok "[$p] http-sdk without http=true is refused 400 invalid-input naming http";; *) bad "[$p] http-sdk without http=true: wanted 400 invalid-input naming http, got $out";; esac
  hdrs="$(curl -gsi -X POST --data-binary 'x' "$B/act/hs:plain")"
  case "$hdrs" in HTTP/*' 201'*) bad "[$p] undeclared hs:plain answered 201";; *) ok "[$p] undeclared hs:plain does not answer 201";; esac

  stop_host
}

# ---- (3) Idempotency-Key claim fate for HTTP verbs ----------------------------------------------
edge_run() { curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $1" -H "Idempotency-Key: $2" --data-binary "sleep:$3" "$B/act/ik:sleep"; }

edge_matrix() { # edge_matrix <label> <iso> [KEY=VAL...]
  local p="$1" iso="$2"; shift 2
  fresh_data
  start_host_edge ${iso:+RESTACT_ISOLATION=process} "$@" || return 1
  local A; A="$(mint alice)"
  code "[$p] deploy the sleeper as an HTTP action" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=ik:sleep&kind=action&exec=public&http=true&wall_ms=30000"
  code "[$p] deploy a short-walled copy" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=ik:short&kind=action&exec=public&http=true&wall_ms=300"

  say "[$p] disconnect mid-run keeps claim; commit is then replayed"
  curl -gs -o /dev/null -m 0.4 -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: kd' --data-binary 'sleep:2000' "$B/act/ik:sleep"
  local r i; r="$(edge_run "$A" kd 10)"
  [ "$(status_of "$r")" = 409 ] && ok "[$p] a resend during the run -> 409" || bad "[$p] a resend during the run: wanted 409, got '$r'"
  for i in $(seq 1 100); do
    r="$(edge_run "$A" kd 10)"
    [ "$(status_of "$r")" != 409 ] && break; sleep 0.2
  done
  [ "$(status_of "$r")" = 200 ] && [ "$(body_of "$r")" = slept:2000 ] && ok "[$p] the resend replays the stored response" || bad "[$p] wanted the stored slept:2000 (200), got '$r'"

  say "[$p] an error result releases the claim"
  r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: ke' --data-binary 'sleep:3000' "$B/act/ik:short")"
  [ "$(status_of "$r")" -ge 400 ] && ok "[$p] control: the first run errors ($(status_of "$r"))" || bad "[$p] control: the first run should error, got '$r'"
  r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: ke' --data-binary 'sleep:10' "$B/act/ik:short")"
  [ "$(status_of "$r")" = 200 ] && [ "$(body_of "$r")" = slept:10 ] && ok "[$p] the resend ran" || bad "[$p] the resend of an errored key: wanted a run, got '$r'"

  say "[$p] keyed http-probe: 201 replays status/header/body; 4xx is not stored"
  local B2 ops hdrs; B2="$(mint bob)"
  code "[$p] deploy the probe as an HTTP action" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$HPROBE" "$B/act/modules?verb=pk:act&kind=action&exec=public&http=true"
  ops='[{"op":"set","value":"v1"},{"op":"set-status","value":201},{"op":"set-header","name":"Content-Language","value":"fr"},{"op":"body","value":"first"}]'
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H "$JA" -H 'Idempotency-Key: pk1' --data-binary "$ops" "$B/act/pk:act")"
  { [ "$(status_of "$r")" = 201 ] && [ "$(body_of "$r")" = first ]; } && ok "[$p] the first keyed call ran (201)" || bad "[$p] the first keyed call: wanted 201 first, got '$r'"
  ops='[{"op":"set","value":"v2"},{"op":"set-status","value":200},{"op":"body","value":"second"}]'
  hdrs="$(curl -gs -D - -X POST -H "Authorization: Bearer $A" -H "$JA" -H 'Idempotency-Key: pk1' --data-binary "$ops" "$B/act/pk:act")"
  case "$hdrs" in HTTP/*" 201"*) ok "[$p] the replay answers the stored 201";; *) bad "[$p] the replay must answer 201: $hdrs";; esac
  case "$hdrs" in *[Cc]ontent-[Ll]anguage:\ fr*) ok "[$p] the replay carries the stored header";; *) bad "[$p] the replay lost Content-Language: fr: $hdrs";; esac
  case "$hdrs" in *first*) ok "[$p] the replay carries the stored body";; *) bad "[$p] the replay lost its body: $hdrs";; esac
  case "$hdrs" in *second*) bad "[$p] the replay ran the verb again: $hdrs";; *) ok "[$p] the replay ran no code";; esac
  r="$(curl -gs -H "Authorization: Bearer $A" "$B/act/pk")"
  case "$r" in *v1*) ok "[$p] exactly the first write is stored";; *) bad "[$p] the stored value is not v1: $r";; esac
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $B2" -H "$JA" -H 'Idempotency-Key: pk1' --data-binary '[{"op":"set-status","value":202},{"op":"body","value":"bobs"}]' "$B/act/pk:act")"
  { [ "$(status_of "$r")" = 202 ] && [ "$(body_of "$r")" = bobs ]; } && ok "[$p] another caller's use of the key is its own run" || bad "[$p] bob's call must run (202 bobs), got '$r'"
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H "$JA" -H 'Idempotency-Key: pk2' --data-binary '[{"op":"set-status","value":409},{"op":"body","value":"refused"}]' "$B/act/pk:act")"
  { [ "$(status_of "$r")" = 409 ] && [ "$(body_of "$r")" = refused ]; } && ok "[$p] a keyed 409 answers the verb's own status and body" || bad "[$p] a keyed 409: wanted 409 refused, got '$r'"
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H "$JA" -H 'Idempotency-Key: pk2' --data-binary '[{"op":"set-status","value":201},{"op":"body","value":"ran"}]' "$B/act/pk:act")"
  { [ "$(status_of "$r")" = 201 ] && [ "$(body_of "$r")" = ran ]; } && ok "[$p] the 409 released the key, so the resend ran" || bad "[$p] a 4xx must not be replayed; wanted 201 ran, got '$r'"

  if [ -n "$iso" ]; then
    say "[$p] a worker lost with no reply leaves the key accepted (SIGKILL)"
    start_host_edge RESTACT_ISOLATION=process "$@" || return 1
    code "[$p] deploy the sleeper again" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=ik:sleep&kind=action&exec=public&http=true&wall_ms=30000"
    edge_run "$A" kk 20000 >"$RUN_DIR/kk.out" 2>&1 &
    local rp=$! w=
    for i in $(seq 1 100); do w="$(pgrep -P "$HOST" | head -1)"; [ -n "$w" ] && break; sleep 0.1; done
    [ -n "$w" ] && ok "[$p] control: a worker is running the verb (pid $w)" || bad "[$p] control: no worker child of the host appeared"
    [ -n "$w" ] && kill -9 "$w"
    wait "$rp"
    r="$(cat "$RUN_DIR/kk.out")"
    [ "$(status_of "$r")" -ge 400 ] && ok "[$p] control: the killed run answered an error ($(status_of "$r"))" || bad "[$p] control: wanted an error from the killed run, got '$r'"
    r="$(edge_run "$A" kk 10)"
    [ "$(status_of "$r")" = 409 ] && ok "[$p] the resend is refused, not run again (409)" || bad "[$p] the resend of a lost run: wanted 409, got '$r'"
    printf '%s' "$(body_of "$r")" | grep -q 'lost before it answered' && ok "[$p] the refusal says the first request was lost" || bad "[$p] the 409 does not name a lost request: '$r'"
    r="$(edge_run "$A" kk2 10)"
    [ "$(status_of "$r")" = 200 ] && ok "[$p] control: a new key runs" || bad "[$p] control: a new key should run, got '$r'"

    say "[$p] a wall-limit stop near the worker deadline releases the key"
    start_host_edge RESTACT_ISOLATION=process RESTACT_WORKER_TIMEOUT_MS=3000 "$@" || return 1
    code "[$p] deploy a near-deadline copy" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=ik:near&kind=action&exec=public&http=true&wall_ms=2700"
    r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: kn' --data-binary 'sleep:20000' "$B/act/ik:near")"
    { [ "$(status_of "$r")" -ge 400 ] && [ "$(status_of "$r")" != 409 ]; } && ok "[$p] control: the run stopped on its limit ($(status_of "$r"))" || bad "[$p] control: wanted a limit stop, got '$r'"
    r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: kn' --data-binary 'sleep:10' "$B/act/ik:near")"
    { [ "$(status_of "$r")" = 200 ] && [ "$(body_of "$r")" = slept:10 ]; } && ok "[$p] the resend ran: the stop released the key" || bad "[$p] a limit stop must release the key, got '$r'"
  fi
  stop_host
}

# ---- (4) Object deletes from an HTTP verb's frame ---------------------------------------------------
# Under atomic-invocation a delete-at and a remove-bytes-at commit with the frame, so a status of 400 or more keeps the object.
delete_cells() { # delete_cells <label> <tier: js|py>
  local p="$1" t="$2" mt src r
  if [ "$t" = js ]; then
    mt=text/javascript
    src='function handle(i){ const [m, p, s] = String(i).split(" "); if (m === "del") obj.deleteAt(p); else obj.removeBytesAt(p); return {status: Number(s), body: "handled"}; }'
  else
    mt=text/x-python
    src=$'def handle(i):\n    m, p, s = i.split(" ")\n    if m == "del":\n        obj.delete_at(p)\n    else:\n        obj.remove_bytes_at(p)\n    return {"status": int(s), "body": "handled"}\n'
  fi
  say "[$p] $t handle: delete-at and remove-bytes-at commit with the frame"
  hdep "[$p/$t] deploy the deleting handle" "dl$t:act" "$mt" "$mt" "$src"
  code "[$p/$t] seed dl/$t-a" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/dl/$t-a"
  code "[$p/$t] seed dl/$t-b" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/dl/$t-b"
  r="$(curl -gs -w '\n%{http_code}' -X POST --data-binary "del dl/$t-b 409" "$B/act/dl$t:act")"
  expect "[$p/$t] a 409 handle keeps its status" 409 handled '' "$r"
  code "[$p/$t] the 409 discarded the delete: the object stands" 200 "$B/act/dl/$t-b"
  r="$(curl -gs -w '\n%{http_code}' -X POST --data-binary "del dl/$t-a 200" "$B/act/dl$t:act")"
  expect "[$p/$t] a 200 handle answers 200" 200 handled '' "$r"
  code "[$p/$t] the 200 committed the delete" 404 "$B/act/dl/$t-a"
  code "[$p/$t] seed the binary dl/$t-c" 201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'raw-bytes' "$B/act/dl/$t-c"
  r="$(curl -gs -w '\n%{http_code}' -X POST --data-binary "rmb dl/$t-c 409" "$B/act/dl$t:act")"
  expect "[$p/$t] a 409 remove-bytes handle keeps its status" 409 handled '' "$r"
  [ "$(curl -gs "$B/act/dl/$t-c")" = raw-bytes ] && ok "[$p/$t] the 409 discarded the byte removal" || bad "[$p/$t] the bytes did not survive a 409"
  r="$(curl -gs -w '\n%{http_code}' -X POST --data-binary "rmb dl/$t-c 200" "$B/act/dl$t:act")"
  expect "[$p/$t] a 200 remove-bytes handle answers 200" 200 handled '' "$r"
  r="$(curl -gs -w '\n%{http_code} %{content_type}' "$B/act/dl/$t-c")"
  case "$r" in
    *raw-bytes*) bad "[$p/$t] the 200 did not remove the bytes";;
    *$'\n'"200 application/json"*) ok "[$p/$t] the 200 committed the byte removal: the object serves JSON again";;
    *) bad "[$p/$t] after the 200 wanted 200 application/json, got '$r'";;
  esac
}
delete_matrix() { # delete_matrix <label> <iso>
  local p="$1" iso="$2"
  start_host RESTACT_CONSISTENCY=atomic-invocation ${iso:+RESTACT_ISOLATION=process} || return 1
  [ "$have_js" = 1 ] && delete_cells "$p" js
  [ "$have_py" = 1 ] && delete_cells "$p" py
  stop_host
}

# ---- (5) Declared query parameters (restactd#2206) ----------------------------------------------
# The core rule: a verb call carries only declared names (plus input on a function); an HTTP verb declares them in
# request_query and reads them with request.query / queryAll.
qdep() { # qdep <verb> <kind> <extra deploy query> <js source>: an HTTP script verb, public
  deploy_src "$1" "$2" "$3" "$4"
}
qndep() { # qndep <verb> <kind> <extra>: a non-HTTP JS verb (no http=true), public
  curl -gs -w '\n%{http_code}' -X POST -H 'X-Remote-User: alice' -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "ran"; }' \
    "$B/act/modules?verb=$1&kind=$2&lang=text/javascript&exec=public&wall_ms=30000$3"
}
has() { case "$3" in *"$2"*) ok "$1";; *) bad "$1: wanted *$2* in '$3'";; esac; }
lacks() { case "$3" in *"$2"*) bad "$1: must not carry '$2': '$3'";; *) ok "$1";; esac; }

query_matrix() { # query_matrix <label> [KEY=VAL...]
  local p="$1"; shift
  say "[$p] declared query parameters: reads, refusals, deploy"
  fresh_data
  start_host_idhdr "$@" || return 1
  local r
  local rd='function handle(i){ return {body: "t=" + request.query("tag") + ";all=" + JSON.stringify(request.queryAll("tag"))}; }'
  r="$(qdep q:read action '&request_query=tag,n' "$rd")"; expect "[$p] deploy a verb declaring tag and n" 201 '' '' "$r"
  r="$(call POST '/act/q:read?tag=a&tag=b' -d '{}')"; expect "[$p] a repeated declared parameter: query is the first, queryAll every value in order" 200 't=a;all=["a","b"]' '' "$r"
  r="$(call POST '/act/q:read' -d '{}')"; expect "[$p] a declared parameter the request lacks is null and []" 200 't=null;all=[]' '' "$r"
  r="$(call POST '/act/q:read?tag=a+b%20c' -d '{}')"; expect "[$p] + and %20 decode to spaces" 200 't=a b c' '' "$r"
  r="$(call POST '/act/q:read?tag' -d '{}')"; expect "[$p] a bare declared name is the empty string" 200 't=;all=[""]' '' "$r"
  r="$(call POST '/act/q:read?tag=a&&n=1&' -d '{}')"; expect "[$p] empty segments are skipped" 200 't=a' '' "$r"

  r="$(call POST '/act/q:read?zz=1' -d '{}')"
  expect "[$p] an undeclared parameter is 400" 400 "query parameter 'zz' is not declared in this verb's request_query" 't=' "$r"
  has "[$p] ... naming the parameter as the problem's source" '"parameter":"zz"' "$r"
  r="$(call POST '/act/q:read?tag=a&zz=1' -d '{}')"; expect "[$p] a declared name beside an undeclared one is still 400" 400 "'zz'" 't=a' "$r"
  r="$(call POST '/act/q:read?tag=a&Tag=b' -d '{}')"; expect "[$p] names are case-sensitive: Tag is undeclared" 400 "'Tag'" '' "$r"
  r="$(call POST '/act/q:read?_x=1' -d '{}')"; expect "[$p] a _ name is 400" 400 "reserved for the protocol" 't=' "$r"
  r="$(call POST '/act/q:read?%5Fx=1' -d '{}')"; expect "[$p] an escaped _ name is the same refusal" 400 "reserved for the protocol" '' "$r"
  r="$(call POST '/act/q:read?access_token=sekrit-value' -d '{}')"; expect "[$p] access_token is 400 and is never echoed" 400 'Authorization header' 'sekrit-value' "$r"
  r="$(call POST '/act/q:read?input=x' -d '{}')"; expect "[$p] input on an action is 400" 400 "'input' is refused on an action" '' "$r"
  r="$(call POST '/act/q:read?tag=%FF' -d '{}')"; expect "[$p] a declared value that is not UTF-8 is 400" 400 'not UTF-8' 't=' "$r"
  r="$(call POST '/act/q:read?%FF=1' -d '{}')"; expect "[$p] a name that is not UTF-8 is undeclared" 400 'not declared' '' "$r"

  # The verb must not run when the call is refused: a counter the verb bumps.
  r="$(qdep qb:bump action '&request_query=tag' 'function handle(i){ var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return {body: "n=" + n}; }')"
  expect "[$p] deploy the counter" 201 '' '' "$r"
  r="$(call POST '/act/qb:bump?tag=a' -d '{}')"; expect "[$p] control: a declared call runs the counter" 200 'n=1' '' "$r"
  r="$(call POST '/act/qb:bump?zz=1' -d '{}')"; expect "[$p] an undeclared call is refused" 400 '' 'n=' "$r"
  r="$(call POST '/act/qb:bump' -d '{}')"; expect "[$p] the refused call did not run: the next call is n=2" 200 'n=2' '' "$r"

  # A function reads input from the query, never POST; the kind answer comes before the parameter one.
  r="$(qdep q:fn function '&request_query=tag' 'function handle(i){ return {body: "f=" + request.query("tag") + ";i=" + i}; } function invoke(i){ return "x"; }')"
  expect "[$p] deploy the function" 201 '' '' "$r"
  r="$(call GET '/act/q:fn?tag=x&input=hi')"; expect "[$p] a function takes input beside a declared name" 200 'f=x' '' "$r"
  r="$(call GET '/act/q:fn?input=hi&zz=1')"; expect "[$p] ... and an undeclared name is 400 on a function" 400 "'zz'" '' "$r"
  r="$(call POST '/act/q:fn?zz=1' -d '{}')"; expect "[$p] a POST to a function is 405, not 400" 405 '' '' "$r"

  # '*' accepts and drops; the verb still cannot read what it dropped.
  r="$(qdep q:any action '&request_query=tag,*' 'function handle(i){ return {body: "t=" + request.query("tag")}; }')"; expect "[$p] deploy a verb declaring tag and *" 201 '' '' "$r"
  r="$(call POST '/act/q:any?tag=a&zz=1&yy=%FF' -d '{}')"; expect "[$p] * drops undeclared names, whatever their bytes" 200 't=a' '' "$r"
  r="$(call POST '/act/q:any?_x=1' -d '{}')"; expect "[$p] * does not admit a _ name" 400 'reserved for the protocol' '' "$r"
  r="$(call POST '/act/q:any?input=1' -d '{}')"; expect "[$p] * does not admit input on an action" 400 "'input'" '' "$r"
  r="$(call POST '/act/q:any?tag=%FF' -d '{}')"; expect "[$p] * does not excuse a declared non-UTF-8 value" 400 'not UTF-8' '' "$r"
  r="$(qdep q:peek action '&request_query=*' 'function handle(i){ return {body: "saw=" + request.query("zz")}; }')"; expect "[$p] deploy a * verb that reads a dropped name" 201 '' '' "$r"
  r="$(call POST '/act/q:peek?zz=1' -d '{}')"; expect "[$p] reading a name the verb did not declare is an error naming request_query" 422 'request_query' 'saw=' "$r"

  # Frames other than the root see none.
  r="$(qdep q:child function '&request_query=tag' 'function handle(i){ return {body: String(request.query("tag"))}; } function invoke(i){ return String(request.query("tag")); }')"; expect "[$p] deploy the child" 201 '' '' "$r"
  r="$(qdep q:parent action '&request_query=tag&calls=q:child' 'function handle(i){ return {body: "p=" + request.query("tag") + ";c=" + compose("q:child", "")}; }')"; expect "[$p] deploy the parent" 201 '' '' "$r"
  r="$(call POST '/act/q:parent?tag=x' -d '{}')"; expect "[$p] the root frame reads the value" 200 'p=x' '' "$r"
  case "$r" in *';c=x'*) bad "[$p] the composed child saw the request's parameter: $r";; *';c=null'*) ok "[$p] the composed child reads none";; *) bad "[$p] unexpected parent answer: $r";; esac

  # A bare path dispatched to an HTTP accessor reads its declared parameter.
  r="$(qdep 'qacc/%7Bid%7D:update' action '&request_query=tag' 'function handle(i){ return {body: "acc=" + request.query("tag")}; }')"; expect "[$p] deploy the HTTP accessor" 201 '' '' "$r"
  r="$(call PUT '/act/qacc/1?tag=v' -d '{"k":"v"}')"; expect "[$p] the accessor reads its declared parameter" 200 'acc=v' '' "$r"

  # Accessor cells (ADR-0216): the accessor's own declaration decides what a bare path takes.
  local g='function handle(i){ return {body: "g=" + request.query("tag") + ";all=" + JSON.stringify(request.queryAll("tag"))}; }'
  r="$(qdep 'qg/%7Bid%7D:get' function '&request_query=tag' "$g function invoke(i){ return 'x'; }")"; expect "[$p] deploy an HTTP :get accessor" 201 '' '' "$r"
  r="$(call GET '/act/qg/1?tag=a&tag=b')"; expect "[$p] :get reads every declared value" 200 'all=["a","b"]' '' "$r"
  r="$(call GET '/act/qg/1?tag=a&zz=1')"; expect "[$p] :get refuses an undeclared name" 400 "'zz'" 'g=a' "$r"
  r="$(call GET '/act/qg/1?tag=%FF')"; expect "[$p] :get refuses a declared value that is not UTF-8" 400 "'tag'" 'g=' "$r"
  r="$(qdep 'ql2/%7Bid%7D:list' function '&request_query=pageSize,pageToken' 'function handle(i){ return {body: "s=" + request.query("pageSize") + ";t=" + request.query("pageToken")}; } function invoke(i){ return "x"; }')"; expect "[$p] deploy an HTTP :list accessor" 201 '' '' "$r"
  r="$(call GET '/act/ql2/1?pageSize=5&pageToken=t')"; expect "[$p] :list reads the listing names it declares" 200 's=5;t=t' '' "$r"
  r="$(qdep 'qs/%7Bid%7D:get' function '&request_query=*' 'function handle(i){ return {body: "saw=" + request.query("zz")}; } function invoke(i){ return "x"; }')"; expect "[$p] deploy a * :get accessor" 201 '' '' "$r"
  r="$(call GET '/act/qs/1?zz=1&raw=1')"; expect "[$p] * drops names, and reading one is an error inside the verb" 422 'request_query' 'saw=' "$r"
  r="$(call GET '/act/qs/1?_x=1')"; expect "[$p] * does not admit a _ name on a bare path" 400 'reserved for the protocol' '' "$r"
  r="$(call GET '/act/qs/1?meta=policy')"; expect "[$p] meta is the facet, not the accessor" 404 '' 'saw=' "$r"
  r="$(qdep 'qu2/%7Bid%7D:update' action '&request_query=*' 'function handle(i){ return {body: "wrote"}; }')"; expect "[$p] deploy a * :update accessor" 201 '' '' "$r"
  r="$(call PUT '/act/qu2/1?zz=1' -d '{"k":"v"}')"; expect "[$p] * drops an unknown name on a write" 200 'wrote' '' "$r"
  r="$(call PUT '/act/qu2/1?input=x' -d '{"k":"v"}')"; expect "[$p] * does not admit input on a write" 400 "'input'" 'wrote' "$r"

  # Deployment.
  r="$(qndep q:plain action '&request_query=tag')"; expect "[$p] request_query without http=true is 400" 400 'request_query' '' "$r"
  r="$(qdep q:d1 action '&request_query=input' "$HANDLE")"; expect "[$p] declaring input is 400" 400 'cannot be declared' '' "$r"
  r="$(qdep q:d2 action '&request_query=_x' "$HANDLE")"; expect "[$p] declaring a _ name is 400" 400 'cannot be declared' '' "$r"
  r="$(qdep q:d3 action '&request_query=access_token' "$HANDLE")"; expect "[$p] declaring access_token is 400" 400 'cannot be declared' '' "$r"
  r="$(qdep q:d4 action '&request_query=a,,b' "$HANDLE")"; expect "[$p] an empty entry is 400" 400 'unreserved characters' '' "$r"
  r="$(qdep q:d5 action '&request_query=a%20b' "$HANDLE")"; expect "[$p] a name with a space is 400" 400 'unreserved characters' '' "$r"
  r="$(qdep q:d6 action '&request_query=p1,p2,p3,p4,p5,p6,p7,p8,p9,p10,p11,p12,p13,p14,p15,p16,p17' "$HANDLE")"; expect "[$p] 17 names is 400" 400 'more than 16' '' "$r"
  r="$(qdep q:d7 action '&request_query=p1,p2,p3,p4,p5,p6,p7,p8,p9,p10,p11,p12,p13,p14,p15,p16,*' "$HANDLE")"; expect "[$p] 16 names and the star deploy" 201 '' '' "$r"
  r="$(qdep q:d8 action '&request_query=%20tag%20,tag,*,*' "$HANDLE")"; expect "[$p] trimmed duplicates deploy" 201 '' '' "$r"
  r="$(qdep q:d9 action '&request_query=' "$HANDLE")"; expect "[$p] an empty value declares none" 201 '' '' "$r"
  r="$(qdep 'qacc2/%7Bid%7D:update' action '&request_query=meta' "$HANDLE")"; expect "[$p] an accessor verb cannot declare a pre-dispatch name" 400 'accessor verb' '' "$r"
  r="$(qdep 'qacc2/%7Bid%7D:update' action '&request_query=prefix' "$HANDLE")"; expect "[$p] ... but can declare a listing name" 201 '' '' "$r"
  r="$(qdep q:h1 function '&produces=text/html&request_query=tag' 'function handle(i){ return {body: "x"}; } function invoke(i){ return "x"; }')"
  expect "[$p] a text/html function without * deploys" 201 "request_query holds no '*'" '' "$r"
  r="$(qdep q:h2 function '&produces=text/html&request_query=tag,*' 'function handle(i){ return {body: "x"}; } function invoke(i){ return "x"; }')"
  expect "[$p] ... and with * it carries no advisory" 201 '' "request_query holds no" "$r"

  # Discovery.
  r="$(call GET /.well-known/restact | tr -d ' \n')"
  has "[$p] discovery advertises verb-http-query" '"verb-http-query"' "$r"
  has "[$p] q:read lists its names" '"requestQuery":["tag","n"]' "$r"
  has "[$p] q:any lists the star last" '"requestQuery":["tag","*"]' "$r"
  stop_host
}

query_order_matrix() { # query_order_matrix <label> <iso>: HS256, two principals
  local p="$1" iso="$2" r a b A Bo i seen
  say "[$p] declared query parameters: ordering against execute, kind, keys, async and quota"
  fresh_data
  start_host_edge ${iso:+RESTACT_ISOLATION=process} || return 1
  A="$(mint alice)"; Bo="$(mint bob)"
  odep() { curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "ran"; }' "$B/act/modules?verb=$1&kind=$2&lang=text/javascript&wall_ms=30000$3"; }
  oc() { curl -gs -w '\n%{http_code}' -X "$2" -H "Authorization: Bearer $1" "${@:4}" "$B$3"; }
  ohdep() { curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Content-Type: text/javascript' --data-binary "$4" "$B/act/modules?verb=$1&kind=$2&lang=text/javascript&http=true&wall_ms=30000$3"; }
  r="$(odep pv:fn function '')"; expect "[$p] deploy alice's private function" 201 '' '' "$r"
  r="$(oc "$A" GET /act/pv:fn)"; expect "[$p] control: alice runs it" 200 'ran' '' "$r"
  a="$(oc "$Bo" GET /act/pv:fn)"; b="$(oc "$Bo" GET '/act/pv:fn?zz=1')"
  case "$(status_of "$a")" in 400) bad "[$p] control: bob must be refused, got 400";; 2??) bad "[$p] control: bob must not run alice's verb: $a";; *) ok "[$p] control: bob is refused ($(status_of "$a"))";; esac
  [ "$a" = "$b" ] && ok "[$p] a caller who may not execute gets the identical answer with an undeclared parameter" || bad "[$p] execute-denied answers differ: '$a' vs '$b'"
  b="$(oc "$Bo" GET '/act/pv:fn?input=x&zz=1')"
  [ "$a" = "$b" ] && ok "[$p] ... also with input beside it" || bad "[$p] execute-denied answer changed with input and an undeclared name: '$a' vs '$b'"
  a="$(oc "$A" POST /act/pv:fn -d x)"; b="$(oc "$A" POST '/act/pv:fn?zz=1' -d x)"
  expect "[$p] control: a POST to a function is 405" 405 '' '' "$a"
  [ "$a" = "$b" ] && ok "[$p] ... and the same with an undeclared parameter, not 400" || bad "[$p] the 405 changed with the parameter: '$a' vs '$b'"

  r="$(odep kq:act action '&exec=public')"; expect "[$p] deploy a public non-HTTP action" 201 '' '' "$r"
  a="$(oc "$A" POST /act/kq:act -H 'Idempotency-Key: k1' -d x)"; expect "[$p] a keyed call runs" 200 'ran' '' "$a"
  b="$(oc "$A" POST '/act/kq:act?zz=1' -H 'Idempotency-Key: k1' -d x)"; expect "[$p] the key's replay with an added parameter is 400, not the stored answer" 400 "'zz'" 'ran' "$b"
  b="$(oc "$A" POST /act/kq:act -H 'Idempotency-Key: k1' -d x)"; expect "[$p] control: the same key without the parameter is the replay" 200 'ran' '' "$b"
  a="$(oc "$A" POST /act/kq:act -H 'Prefer: respond-async' -d x)"; expect "[$p] control: respond-async starts an operation" 202 '' '' "$a"
  # Names only: the control operation may finish between the two reads, which changes its entry but not the list of names.
  opnames() { oc "$A" GET /operations | grep -oE '"name": *"operations/[^"]+"' | sort; }
  seen="$(opnames)"; [ -n "$seen" ] && ok "[$p] ... which the operation list names" || bad "[$p] the control operation is not in the list"
  b="$(oc "$A" POST '/act/kq:act?zz=1' -H 'Prefer: respond-async' -d x)"; expect "[$p] respond-async with an undeclared parameter is a synchronous 400" 400 "'zz'" '' "$b"
  r="$(opnames)"; [ "$r" = "$seen" ] && ok "[$p] ... and created no operation" || bad "[$p] the refused async start changed the operation list: '$seen' vs '$r'"

  # The same answers for an HTTP verb: private HTTP function and action, a public HTTP action, a bare-path accessor.
  r="$(ohdep ph:fn function '' 'function handle(i){ return {body: "hf"}; } function invoke(i){ return "hf"; }')"; expect "[$p] deploy alice's private HTTP function" 201 '' '' "$r"
  r="$(ohdep ph:act action '' 'function handle(i){ return {body: "ha"}; }')"; expect "[$p] deploy alice's private HTTP action" 201 '' '' "$r"
  r="$(oc "$A" GET /act/ph:fn)"; expect "[$p] control: alice runs the HTTP function" 200 'hf' '' "$r"
  a="$(oc "$Bo" GET /act/ph:fn)"; b="$(oc "$Bo" GET '/act/ph:fn?zz=1')"
  case "$(status_of "$a")" in 400|2??) bad "[$p] control: bob must be refused by the HTTP function, got $a";; *) ok "[$p] control: bob is refused by the HTTP function ($(status_of "$a"))";; esac
  [ "$a" = "$b" ] && ok "[$p] an HTTP function: execute-denied answer is the same with an undeclared parameter" || bad "[$p] HTTP function execute-denied answers differ: '$a' vs '$b'"
  a="$(oc "$Bo" POST /act/ph:act -d x)"; b="$(oc "$Bo" POST '/act/ph:act?zz=1' -d x)"
  case "$(status_of "$a")" in 400|2??) bad "[$p] control: bob must be refused by the HTTP action, got $a";; *) ok "[$p] control: bob is refused by the HTTP action ($(status_of "$a"))";; esac
  [ "$a" = "$b" ] && ok "[$p] an HTTP action: execute-denied answer is the same with an undeclared parameter" || bad "[$p] HTTP action execute-denied answers differ: '$a' vs '$b'"

  r="$(ohdep kq:hact action '&exec=public' 'function handle(i){ return {body: "kh"}; }')"; expect "[$p] deploy a public HTTP action" 201 '' '' "$r"
  a="$(oc "$A" POST /act/kq:hact -H 'Idempotency-Key: h1' -d x)"; expect "[$p] a keyed HTTP call runs" 200 'kh' '' "$a"
  b="$(oc "$A" POST '/act/kq:hact?zz=1' -H 'Idempotency-Key: h1' -d x)"; expect "[$p] the HTTP key's replay with an added parameter is 400, not the stored answer" 400 "'zz'" 'kh' "$b"
  b="$(oc "$A" POST /act/kq:hact -H 'Idempotency-Key: h1' -d x)"; expect "[$p] control: the same HTTP key without the parameter is the replay" 200 'kh' '' "$b"

  # A bare path dispatched to an HTTP accessor refuses an undeclared name, keyed or not (ADR-0216).
  r="$(ohdep 'qacc/%7Bid%7D:update' action '&exec=public' 'function handle(i){ return {body: "acc"}; }')"; expect "[$p] deploy an HTTP accessor that declares nothing" 201 '' '' "$r"
  r="$(oc "$A" PUT /act/qacc/1 -H 'Content-Type: application/json' -d '{"k":"v"}')"; expect "[$p] control: an accessor write with no parameter runs" 200 'acc' '' "$r"
  r="$(oc "$A" PUT '/act/qacc/1?zz=1' -H 'Content-Type: application/json' -d '{"k":"v"}')"; expect "[$p] an unkeyed accessor write with an undeclared name is 400" 400 "'zz'" '' "$r"
  r="$(oc "$A" PUT '/act/qacc/1?zz=1' -H 'Content-Type: application/json' -H 'Idempotency-Key: a1' -d '{"k":"v"}')"; expect "[$p] ... and the keyed one" 400 "'zz'" '' "$r"
  r="$(oc "$A" PUT '/act/qacc/1?input=x' -H 'Content-Type: application/json' -d '{"k":"v"}')"; expect "[$p] an unkeyed accessor write with ?input=x is 400" 400 "'input'" '' "$r"
  r="$(oc "$A" PUT '/act/qacc/1?input=x' -H 'Content-Type: application/json' -H 'Idempotency-Key: a2' -d '{"k":"v"}')"; expect "[$p] ... and the keyed one" 400 "'input'" '' "$r"

  # A refused call claims no key, and a replay is not served to one that adds a parameter.
  r="$(odep 'kc/%7Bid%7D:create' action '&exec=public')"; expect "[$p] deploy a plain :create accessor" 201 '' '' "$r"
  r="$(ohdep 'kh/%7Bid%7D:create' action '&exec=public' 'function handle(i){ return {body: "made"}; }')"; expect "[$p] deploy an HTTP :create accessor" 201 '' '' "$r"
  local obj out
  for obj in kc:ran kh:made; do
    out="${obj#*:}"; obj="${obj%:*}"
    r="$(oc "$A" POST "/act/$obj/1?zz=1" -H "Idempotency-Key: c-$obj-0" -d x)"; expect "[$p] a refused keyed :create on $obj is 400" 400 "'zz'" "$out" "$r"
    r="$(oc "$A" POST "/act/$obj/1" -H "Idempotency-Key: c-$obj-0" -d y)"; expect "[$p] ... and claimed nothing: the key is free for another body" 200 "$out" '' "$r"
    r="$(oc "$A" POST "/act/$obj/1" -H "Idempotency-Key: c-$obj-1" -d x)"; expect "[$p] a keyed :create on $obj runs" 200 "$out" '' "$r"
    r="$(oc "$A" POST "/act/$obj/1?zz=1" -H "Idempotency-Key: c-$obj-1" -d x)"; expect "[$p] its replay with an added parameter is 400, not the stored answer" 400 "'zz'" "$out" "$r"
    r="$(oc "$A" POST "/act/$obj/1" -H "Idempotency-Key: c-$obj-1" -d x)"; expect "[$p] control: the replay without it is the stored answer" 200 "$out" '' "$r"
  done

  # A caller who may not execute learns nothing from a parameter.
  r="$(odep 'kp/%7Bid%7D:get' function '')"; expect "[$p] deploy alice's private :get accessor" 201 '' '' "$r"
  a="$(oc "$Bo" GET /act/kp/1)"; b="$(oc "$Bo" GET '/act/kp/1?zz=1')"
  case "$(status_of "$a")" in 2??|400) bad "[$p] control: bob must be refused: $a";; *) ok "[$p] control: bob is refused the accessor ($(status_of "$a"))";; esac
  [ "$a" = "$b" ] && ok "[$p] the execute refusal is the same with an undeclared parameter" || bad "[$p] accessor execute-refused answers differ: '$a' vs '$b'"
  stop_host

  fresh_data
  start_host_edge ${iso:+RESTACT_ISOLATION=process} RESTACT_QUOTA_CALLS=6 || return 1
  r="$(odep qq:act action '&exec=public')"; expect "[$p] deploy under a calls quota of 6" 201 '' '' "$r"
  r="$(ohdep qq:hact action '&exec=public' 'function handle(i){ return {body: "qh"}; }')"; expect "[$p] ... and an HTTP action" 201 '' '' "$r"
  r="$(odep 'qq/%7Bid%7D:get' function '&exec=public')"; expect "[$p] ... and a :get accessor" 201 '' '' "$r"
  seen=0
  for i in $(seq 1 14); do
    r="$(oc "$A" POST /act/qq:act -d x)"
    [ "$(status_of "$r")" = 429 ] && { seen=1; break; }
  done
  [ "$seen" = 1 ] && ok "[$p] control: the quota is exhausted (429 after $i calls)" || bad "[$p] control: the quota never tripped"
  r="$(oc "$A" POST '/act/qq:act?zz=1' -d x)"; expect "[$p] an exhausted per-tenant quota is 429, not 400" 429 '' '' "$r"
  r="$(oc "$A" POST '/act/qq:hact?zz=1' -d x)"; expect "[$p] ... for an HTTP action too" 429 '' '' "$r"
  r="$(oc "$A" GET /act/qq/1)"; expect "[$p] ... the same for an accessor on a bare path with no parameter" 429 '' '' "$r"
  r="$(oc "$A" GET '/act/qq/1?zz=1')"; expect "[$p] ... and for an accessor on a bare path" 429 '' '' "$r"
  stop_host
}

query_held() { # query_held <label> [KEY=VAL...]: a deployed HTTP verb the host no longer serves
  local p="$1" r; shift
  say "[$p] declared query parameters: a held verb"
  fresh_data
  start_host_idhdr "$@" || return 1
  r="$(qdep hv:act action '&request_query=tag' 'function handle(i){ return {body: "ran"}; }')"; expect "[$p] deploy an HTTP action declaring tag" 201 '' '' "$r"
  r="$(call POST '/act/hv:act?tag=a' -d '{}')"; expect "[$p] control: it runs while handlers are on" 200 'ran' '' "$r"
  start_host_idhdr RESTACT_VERB_HTTP_HANDLERS=0 "$@" || return 1
  r="$(call POST /act/hv:act -d '{}')"; expect "[$p] held: 501 without a parameter" 501 'verb-http' 'ran' "$r"
  r="$(call POST '/act/hv:act?zz=1' -d '{}')"; expect "[$p] held: 501 with an added parameter, not 400" 501 'verb-http' 'ran' "$r"
  r="$(call POST '/act/hv:act?tag=a' -d '{}')"; expect "[$p] held: 501 with a declared parameter" 501 'verb-http' 'ran' "$r"
  stop_host
}

query_py_matrix() { # query_py_matrix <label> <iso>
  local p="$1" iso="$2" r
  say "[$p] declared query parameters: Python reads"
  start_host ${iso:+RESTACT_ISOLATION=process} || return 1
  pydep() { curl -gs -w '\n%{http_code}' -X POST -H "$PY" --data-binary "$3" "$B/act/modules?verb=$1&kind=action&lang=text/x-python&http=true&exec=public&$WALL$2"; }
  r="$(pydep qp:read '&request_query=tag' $'def handle(i):\n    return {\'body\': \'a=%s;all=%s\' % (request.query(\'tag\'), request.query_all(\'tag\'))}\n')"; expect "[$p] deploy the Python reader" 201 '' '' "$r"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/qp:read?tag=a&tag=b")"; expect "[$p] query and query_all" 200 "a=a;all=['a', 'b']" '' "$r"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/qp:read")"; expect "[$p] absent is None and []" 200 'a=None;all=[]' '' "$r"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/qp:read?zz=1")"; expect "[$p] an undeclared parameter is 400" 400 "'zz'" 'a=' "$r"
  r="$(pydep qp:peek '&request_query=tag' $'def handle(i):\n    return {\'body\': \'saw=%s\' % request.query(\'zz\')}\n')"; expect "[$p] deploy the undeclared reader" 201 '' '' "$r"
  r="$(curl -gs -w '\n%{http_code}' -X POST -d x "$B/act/qp:peek?tag=1")"; expect "[$p] an undeclared read is an error naming request_query" 422 'request_query' 'saw=' "$r"
  stop_host
}

query_off() { # query_off <label> [KEY=VAL...]: handlers off
  local p="$1" r; shift
  say "[$p] declared query parameters: handlers off"
  start_host RESTACT_VERB_HTTP_HANDLERS=0 "$@" || return 1
  r="$(qndep off:fn function '')"; expect "[$p] deploy a plain function" 201 '' '' "$r"
  r="$(call GET '/act/off:fn?input=x')"; expect "[$p] control: input is read" 200 'ran' '' "$r"
  r="$(call GET '/act/off:fn?zz=1')"; expect "[$p] the core refusal holds with handlers off" 400 "'zz'" 'ran' "$r"
  has "[$p] ... naming a verb that declares no query parameters" 'declares no query parameters' "$r"
  r="$(call GET '/act/off:fn?_x=1')"; expect "[$p] a _ name too" 400 'reserved for the protocol' '' "$r"
  r="$(qndep off:two function '&request_query=tag')"; expect "[$p] request_query is an unknown parameter naming its token" 400 'verb-http-query' '' "$r"
  r="$(call GET /.well-known/restact | tr -d ' \n')"; lacks "[$p] discovery does not advertise verb-http-query" '"verb-http-query"' "$r"
  stop_host
}

# ---- (6) Relative Location (verb-relative-location) and the API root (host-api-root) --------------------
deploy_plain() { # deploy_plain <verb> <kind> <query> <src>: a JavaScript verb without http=true
  curl -gs -w '\n%{http_code}' -X POST -H 'X-Remote-User: alice' -H 'Content-Type: text/javascript' --data-binary "$4" \
    "$B/act/modules?verb=$1&kind=$2&lang=text/javascript&exec=public&wall_ms=30000$3"
}
reads_root() { # reads_root <label> <want body> <response>: 200 and exactly that body, bare or as a JSON string
  local b; b="$(body_of "$3")"; b="${b#\"}"; b="${b%\"}"
  { [ "$(status_of "$3")" = 200 ] && [ "$b" = "$2" ]; } && ok "$1" || bad "$1: wanted 200 '$2', got '$3'"
}
loc_header() { # loc_header <route> [curl args]: the Location header the verb's response carries, empty when none
  curl -gs -D - -o /dev/null -X POST -H 'Content-Type: application/json' "$@" -d '{}' "$B/act/$1" | tr -d '\r' | sed -n 's/^[Ll]ocation: //p'
}

relative_location_matrix() { # relative_location_matrix <label> [KEY=VAL...]
  local p="$1"; shift
  say "[$p] relative Location (form 3) and apiRoot()"
  start_host "$@" || return 1
  local r h disc
  disc="$(curl -gs "$B/.well-known/restact")"
  case "$disc" in *'"verb-relative-location"'*) ok "[$p] discovery advertises verb-relative-location";; *) bad "[$p] discovery lacks verb-relative-location";; esac
  case "$disc" in *'"host-api-root"'*) ok "[$p] discovery advertises host-api-root";; *) bad "[$p] discovery lacks host-api-root";; esac
  case "$disc" in *'"request-api-root"'*) bad "[$p] discovery still advertises request-api-root";; *) ok "[$p] discovery does not advertise request-api-root";; esac

  local v want n=0
  for row in 'orders/17|/act/orders/17' './orders:view|/act/orders:view' '../../x|/x' 'evil.example/x|/act/evil.example/x'; do
    v="${row%%|*}"; want="${row#*|}"; n=$((n+1))
    r="$(deploy_src "rl$n:make" action '&request_query=q' "function handle(i){ return {status: 201, headers: {Location: '$v'}, body: 'ok'}; }")"
    expect "[$p] deploy the verb sending Location $v" 201 '' '' "$r"
    h="$(loc_header "rl$n:make")"
    [ "$h" = "$want" ] && ok "[$p] Location $v is sent resolved as $want" || bad "[$p] Location $v: wanted '$want', got '$h'"
  done
  r="$(curl -gs -D - -o /dev/null -X POST -H "$JA" -d '{}' "$B/act/rl1:make?q=1" | tr -d '\r' | sed -n 's/^[Ll]ocation: //p')"
  [ "$r" = "/act/orders/17" ] && ok "[$p] the request's query does not leak into a path-relative value" || bad "[$p] query case: got '$r'"
  r="$(deploy_src rlfrag:make action '&request_query=q' "function handle(i){ return {status: 201, headers: {Location: '#f'}}; }")"
  expect "[$p] deploy the fragment-only verb" 201 '' '' "$r"
  r="$(curl -gs -D - -o /dev/null -X POST -H "$JA" -d '{}' "$B/act/rlfrag:make?q=1" | tr -d '\r' | sed -n 's/^[Ll]ocation: //p')"
  [ "$r" = "/act/rlfrag:make?q=1#f" ] && ok "[$p] a bare fragment keeps the request's query" || bad "[$p] fragment case: got '$r'"

  # A request target may hold what a URL path or query admits but the text rules of form 1 refuse (an encoded
  # slash in an object path, brackets, a bar or braces in the query): both backends send the same value and
  # raise no worker-integrity breach.
  r="$(deploy_src a/b/c:place action '' "function handle(i){ return {status: 201, headers: {Location: 'x'}, body: 'ok'}; }")"
  expect "[$p] deploy the encoded-path verb" 201 '' '' "$r"
  r="$(deploy_src a/b/f:place action '&request_query=q' "function handle(i){ return {status: 201, headers: {Location: '#f'}, body: 'ok'}; }")"
  expect "[$p] deploy the fragment verb at a deep path" 201 '' '' "$r"
  r="$(deploy_src a/b/q:place action '&request_query=q' "function handle(i){ return {status: 201, headers: {Location: '?z=1'}, body: 'ok'}; }")"
  expect "[$p] deploy the query-only verb" 201 '' '' "$r"
  for row in '/act/a%2Fb/c:place => /act/a%2Fb/x' '/act/a/b/f:place?q=[1] => /act/a/b/f:place?q=[1]#f' \
             '/act/a/b/f:place?q=x|y => /act/a/b/f:place?q=x|y#f' '/act/a/b/f:place?q={1} => /act/a/b/f:place?q={1}#f' \
             '/act/a/b/q:place?q=[1] => /act/a/b/q:place?z=1'; do
    v="${row%% => *}"; want="${row#* => }"
    r="$(curl -gs -D - -o /dev/null -w 'CODE=%{http_code}' -X POST -H "$JA" -d '{}' "$B$v" | tr -d '\r')"
    case "$r" in *CODE=201) ok "[$p] POST $v answers 201";; *) bad "[$p] POST $v: wanted 201, got '$r'";; esac
    h="$(printf '%s' "$r" | sed -n 's/^[Ll]ocation: //p')"
    [ "$h" = "$want" ] && ok "[$p] POST $v sends $want" || bad "[$p] POST $v: wanted '$want', got '$h'"
  done
  # An accessor root has no request of its own to resolve against, so the base is its route, percent-encoded.
  r="$(deploy_src 'q%3Fx/items:create' action '' "function handle(i){ return {status: 201, headers: {Location: 'n1'}, body: 'ok'}; }")"
  expect "[$p] deploy the :create accessor under an object path holding a '?'" 201 '' '' "$r"
  r="$(curl -gs -D - -o /dev/null -w 'CODE=%{http_code}' -X POST -H "$JA" -d '{}' "$B/act/q%3Fx/items" | tr -d '\r')"
  case "$r" in *CODE=201) ok "[$p] POST /act/q%3Fx/items answers 201";; *) bad "[$p] POST /act/q%3Fx/items: wanted 201, got '$r'";; esac
  h="$(printf '%s' "$r" | sed -n 's/^[Ll]ocation: //p')"
  [ "$h" = "/act/q%3Fx/n1" ] && ok "[$p] the :create accessor sends /act/q%3Fx/n1" || bad "[$p] the :create accessor: wanted '/act/q%3Fx/n1', got '$h'"
  [ "$(grep -c 'worker-integrity' "$LOG")" = 0 ] && ok "[$p] no worker-integrity breach was logged" || bad "[$p] a worker-integrity breach was logged"

  # The refusals: a 500 invalid-verb-response and no Location on the wire.
  n=0
  for v in 'orders:view' '..//evil.example/' '../..//evil.example/' '.\\\\evil.example/' '%2F%2Fevil.example/' 'a%5Cb' 'a b'; do
    n=$((n+1))
    r="$(deploy_src "rr$n:make" action '' "function handle(i){ return {status: 201, headers: {Location: '$v'}}; }")"
    expect "[$p] deploy the verb sending the hazard '$v'" 201 '' '' "$r"
    r="$(call POST "/act/rr$n:make" -d '{}')"
    expect "[$p] the hazard '$v' is refused" 500 'invalid-verb-response' 'evil.example/' "$r"
    h="$(loc_header "rr$n:make")"
    [ -z "$h" ] && ok "[$p] the hazard '$v' sent no Location" || bad "[$p] the hazard '$v' was sent as '$h'"
    [ "$v" = 'orders:view' ] && case "$r" in *'./'*) ok "[$p] the colon refusal names the ./ form";; *) bad "[$p] the colon refusal must name ./: $r";; esac
  done
  r="$(deploy_src rl303:make action '&redirects=none' "function handle(i){ return {status: 303, headers: {Location: 'x'}}; }")"
  expect "[$p] deploy a 303 with relative Location and no grant" 201 '' '' "$r"
  r="$(call POST /act/rl303:make -d '{}')"
  expect "[$p] a relative Location does not stand in for the redirect grant" 500 'invalid-verb-response' '' "$r"
  r="$(deploy_src rl303s:make action '&redirects=same-origin' "function handle(i){ return {status: 303, headers: {Location: 'x'}}; }")"
  expect "[$p] deploy the same-origin 303" 201 '' '' "$r"
  h="$(loc_header rl303s:make)"
  [ "$h" = "/act/x" ] && ok "[$p] a same-origin 303 sends the resolved value" || bad "[$p] 303: wanted /act/x, got '$h'"

  # apiRoot(): /act in every verb, with no http=true. deploy_src always sends http=true, so these state their own query.
  r="$(deploy_plain ar:kid function '' 'function invoke(i){ return apiRoot(); }')"
  expect "[$p] deploy the api-root function" 201 '' '' "$r"
  r="$(call GET /act/ar:kid)"
  reads_root "[$p] a function called with GET reads /act" '/act' "$r"
  r="$(deploy_plain ar:act action '' 'function invoke(i){ return apiRoot(); }')"
  expect "[$p] deploy the api-root action" 201 '' '' "$r"
  r="$(call POST /act/ar:act -d '{}')"
  reads_root "[$p] an action reads /act" '/act' "$r"
  r="$(deploy_plain ar:parent action '&calls=ar:kid' "function invoke(i){ return 'p=' + apiRoot() + ';c=' + compose('ar:kid', ''); }")"
  expect "[$p] deploy the api-root parent" 201 '' '' "$r"
  r="$(call POST /act/ar:parent -d '{}')"
  reads_root "[$p] a parent and its composed child read /act" 'p=/act;c=/act' "$r"
  r="$(deploy_src ar:root action '&calls=ar:kid' "function handle(i){ return {body: 'p=' + apiRoot() + ';c=' + compose('ar:kid', '')}; }")"
  expect "[$p] deploy the api-root HTTP root" 201 '' '' "$r"
  r="$(call POST /act/ar:root -d '{}')"
  reads_root "[$p] an HTTP verb and its child read /act" 'p=/act;c=/act' "$r"

  r="$(deploy_plain 'arh/%7Bid%7D:onCreate' action '&object=allow' "function invoke(i){ obj.setAt('arhlog', 'seen', apiRoot()); return 'ok'; }")"
  expect "[$p] deploy the hook that reads the root" 201 '' '' "$r"
  code "[$p] create the hook's log object" 201 -X PUT -H "$JA" -d '{"seen":"none"}' "$B/act/arhlog"
  code "[$p] the write that fires the hook" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/arh/1"
  r="$(call GET /act/arhlog)"
  expect "[$p] a verb run by a hook reads /act (the hook ran)" 200 '"seen":"/act"' '"none"' "$r"

  r="$(deploy_plain ars:tick action '&object=allow' "function invoke(i){ obj.set('seen', apiRoot()); return 'ok'; }")"
  expect "[$p] deploy the scheduled verb" 201 '' '' "$r"
  local sid out
  sid="$(curl -gs -X POST -H "$JA" -d '{"target":"ars:tick","intervalSeconds":1}' "$B/act/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$sid" ] && ok "[$p] the schedule registers" || bad "[$p] the schedule did not register"
  out="$(wait_outcome schedules "$sid")"
  case "$out" in *'"lastOutcome":"ok"'*) ok "[$p] the schedule fired ok";; *) bad "[$p] the schedule did not fire ok: $out";; esac
  r="$(call GET /act/ars)"
  expect "[$p] a verb run by a schedule reads /act" 200 '"seen":"/act"' '' "$r"
  curl -gs -X DELETE "$B/act/schedules/$sid" >/dev/null

  # `request` has no apiRoot: calling it is an ordinary script error.
  r="$(deploy_plain ar:old action '' 'function invoke(i){ request.apiRoot(); return "RAN_OK"; }')"
  expect "[$p] deploy the verb calling request.apiRoot()" 201 '' '' "$r"
  r="$(call POST /act/ar:old -d '{}')"
  expect "[$p] request.apiRoot() is a script error" 422 'script-error' 'RAN_OK' "$r"

  if [ "$have_py" = 1 ]; then
    dep "[$p] deploy the Python api-root function" 'arpy:view' function "def invoke(i):
    return api_root()" '&exec=public'
    r="$(call GET /act/arpy:view)"
    reads_root "[$p] a Python verb reads /act" '/act' "$r"
  fi
  stop_host
}

api_root_off() { # api_root_off <label> [KEY=VAL...]: the HTTP switch takes neither the token nor the function
  local p="$1"; shift
  say "[$p] the API root with HTTP verbs off"
  start_host RESTACT_VERB_HTTP_HANDLERS=0 "$@" || return 1
  local r disc
  disc="$(curl -gs "$B/.well-known/restact")"
  case "$disc" in *'"verb-http-handler"'*) bad "[$p] the switch is off but verb-http-handler is advertised";; *) ok "[$p] control: verb-http-handler is not advertised";; esac
  case "$disc" in *'"host-api-root"'*) ok "[$p] host-api-root is advertised with HTTP verbs off";; *) bad "[$p] discovery lacks host-api-root with HTTP verbs off";; esac
  r="$(deploy_plain ar:off function '' 'function invoke(i){ return apiRoot(); }')"
  expect "[$p] deploy a plain api-root function" 201 '' '' "$r"
  r="$(call GET /act/ar:off)"
  reads_root "[$p] a plain script reads /act with HTTP verbs off" '/act' "$r"
  stop_host
}

# ---- (7) HEAD and Content-Length on a bodyless status ----------------------------------------------
# A 204 carries no Content-Length (RFC 9110 8.6); a 304 none but the 200's; HEAD of a 200 or a problem, the GET's.
lengths() { # lengths <GET|HEAD> <path> [curl args]: "<status> <content-length values>" as sent
  local m=(); [ "$1" = HEAD ] && m=(-I); local u="$B$2"; shift 2
  curl -gs "${m[@]}" -D - -o /dev/null "$@" "$u" | tr -d '\r' | awk '/^HTTP/{s=$2} tolower($1)=="content-length:"{l=l" "$2} END{print s l}'
}
head_length_matrix() { # head_length_matrix <label> [KEY=VAL...]
  local p="$1"; shift
  say "[$p] HEAD and Content-Length"
  start_host "$@" || return 1
  local g h tag len m path
  code "[$p] deploy the 204 function" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "function handle(i){ return {status: 204}; }" "$B/act/modules?verb=hl:none&kind=function&lang=text/javascript&http=true&exec=public&$WALL"
  code "[$p] deploy the 200 function" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "function handle(i){ return {status: 200, body: 'hello'}; }" "$B/act/modules?verb=hl:some&kind=function&lang=text/javascript&http=true&exec=public&$WALL"
  code "[$p] store an object" 201 -X PUT -H "$JA" -d '{"v":"1"}' "$B/act/hl/1"
  for m in GET HEAD; do
    g="$(lengths $m /act/hl:none)"
    [ "$g" = 204 ] && ok "[$p] $m of a 204 sends no Content-Length" || bad "[$p] $m of a 204: wanted '204', got '$g'"
  done
  for path in /act/hl/1 /act/hl:some /act/hl/absent; do
    g="$(lengths GET $path)"; h="$(lengths HEAD $path)"
    len="${g#* }"
    [ "$g" != "$len" ] && [ "$g" = "$h" ] && ok "[$p] HEAD $path names the GET's length ($h)" || bad "[$p] $path: GET '$g', HEAD '$h'"
  done
  for path in /act/hl/1 /act/hl:some; do
    tag="$(curl -gs -o /dev/null -D - "$B$path" | tr -d '\r' | sed -n 's/^[Ee][Tt][Aa][Gg]: //p')"
    [ -n "$tag" ] || { bad "[$p] $path sent no ETag"; continue; }
    len="$(lengths GET $path)"; len="${len#* }"
    for m in GET HEAD; do
      g="$(lengths $m $path -H "If-None-Match: $tag")"
      case "$g" in 304|"304 $len") ok "[$p] $m $path 304 names no other length ($g)";; *) bad "[$p] $m $path: wanted '304' or '304 $len', got '$g'";; esac
    done
  done
  stop_host
}

# ---- Run all groups -----------------------------------------------------------------------------
say "Boot refusal (parent-side, once) and the http-sdk switch-off refusals (both backends)"
fresh_data
out="$(env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=on RESTACT_TRUSTED_IDENTITY_HEADER=X-Remote-User \
  RESTACT_VERB_HTTP_REQUEST_HEADERS=x-remote-user timeout 30 ./target/debug/restactd 2>&1 </dev/null)"; rc=$?
[ "$rc" -ne 0 ] && [ "$rc" -ne 124 ] && ok "[boot] identity header on ceiling refuses boot (exit $rc)" || bad "[boot] identity header on ceiling must refuse, exit $rc: $out"
case "$out" in *RESTACT_VERB_HTTP_REQUEST_HEADERS*) ok "[boot] the refusal names RESTACT_VERB_HTTP_REQUEST_HEADERS";; *) bad "[boot] refusal lacks RESTACT_VERB_HTTP_REQUEST_HEADERS: $out";; esac

http_sdk_off() { # http_sdk_off <label> [KEY=VAL...]
  local lab="$1"; shift
  start_host RESTACT_VERB_HTTP_HANDLERS=0 "$@" && {
    out="$(deploy_sdk hs:make '')"
    case "$out" in *' 403') ok "[http-sdk/off/$lab] switch off: component refused 403 at deploy";; *) bad "[http-sdk/off/$lab] wanted 403, got $out";; esac
    case "$out" in *disallowed-import*) ok "[http-sdk/off/$lab] ... as disallowed-import";; *) bad "[http-sdk/off/$lab] refusal not disallowed-import: $out";; esac
    case "$out" in *rest-act:plugin/request*|*rest-act:plugin/response*) ok "[http-sdk/off/$lab] ... naming request/response import";; *) bad "[http-sdk/off/$lab] refusal names neither request nor response: $out";; esac
    out="$(deploy_sdk hs:make '&http=true&produces=text/plain')"
    case "$out" in *"'http'"*invalid-input*' 400') ok "[http-sdk/off/$lab] switch off: http=true refused 400 invalid-input naming 'http'";; *) bad "[http-sdk/off/$lab] http=true wanted 400 invalid-input naming 'http', got $out";; esac
    stop_host
  }
}
http_sdk_off in-process
http_sdk_off process RESTACT_ISOLATION=process

say "Open-host HTTP verbs matrix: in-process"
open_matrix inproc ""
say "Open-host HTTP verbs matrix: process isolation"
open_matrix process 1

say "Object deletes from an HTTP verb: in-process"
delete_matrix del-inproc ""
say "Object deletes from an HTTP verb: process isolation"
delete_matrix del-process 1

if [ "$have_js" = 1 ]; then
  say "Request header access & ceiling: in-process"
  request_and_ceiling_matrix in-proc
  say "Request header access & ceiling: process isolation"
  request_and_ceiling_matrix iso RESTACT_ISOLATION=process
  head_length_matrix head-inproc
  head_length_matrix head-iso RESTACT_ISOLATION=process
  say "Relative Location and API root: in-process"
  relative_location_matrix in-proc
  say "Relative Location and API root: process isolation"
  relative_location_matrix iso RESTACT_ISOLATION=process
  api_root_off off-inproc
  api_root_off off-iso RESTACT_ISOLATION=process
fi

if command -v openssl >/dev/null 2>&1; then
  say "Idempotency-Key claim fate: in-process"
  edge_matrix edge-inproc ""
  say "Idempotency-Key claim fate: process isolation"
  edge_matrix edge-iso 1
else
  echo "  (skip) edge_matrix needs openssl to mint JWTs"
fi

if [ "$have_js" = 1 ]; then
  say "Declared query parameters: in-process"
  query_matrix q-inproc
  say "Declared query parameters: process isolation"
  query_matrix q-iso RESTACT_ISOLATION=process
  query_off q-off-inproc
  query_off q-off-iso RESTACT_ISOLATION=process
  query_held q-held-inproc
  query_held q-held-iso RESTACT_ISOLATION=process
  if command -v openssl >/dev/null 2>&1; then
    query_order_matrix q-order-inproc ""
    query_order_matrix q-order-iso 1
  else
    echo "  (skip) query_order_matrix needs openssl to mint JWTs"
  fi
fi
if [ "$have_py" = 1 ]; then
  query_py_matrix q-py-inproc ""
  query_py_matrix q-py-iso 1
fi

printf '\n\033[1;34m==>\033[0m Results: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
