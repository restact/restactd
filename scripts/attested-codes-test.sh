#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Only the host attests host codes. A verb that returns (Wasm) or forges (JS, Python) a reserved
# error code must not get the host's status or headers: no 401 + WWW-Authenticate, no 429 +
# Retry-After, nothing but the verb's own error. Only invalid-input, forbidden, not-found and
# conflict may be raised by a verb; any other reserved code answers 422 invalid-input and names
# the attempted code in its detail. The host's own refusals keep their status and headers.
# Once in-process and once under RESTACT_ISOLATION=process.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init attested; LOG="$RUN_DIR/host.log"
HDR="$RUN_DIR/restact-attested.$$.hdr"
PROBE=examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
SECRET="attested-test-secret-$$-padding-to-32-bytes"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() { # [KEY=VAL...]
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-attested.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
    RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

AH="Authorization: Bearer $(mint alice)"
JA='Content-Type: application/json'

# Reserved codes a verb may not raise. Each is a host-attested status or header source.
RESERVED="unauthorized quota cpu-budget timeout unavailable memory-limit composition-cycle unsupported-feature egress-denied secret-denied object-too-large precondition-failed property-final forbidden-side-effect internal invalid-component payload-too-large invalid-source application-error invalid-verb-response signature-invalid"

# call_raise <label> <verb-url> <input> <code>: POST, then assert the answer is the verb's own
# error. The headers land in $HDR and the body in $BODY.
BODY=
call_raise() { # label url input code
  local label="$1" url="$2" input="$3" code="$4" st
  BODY="$(curl -gs -D "$HDR" -X POST -H "$AH" -H 'Content-Type: text/plain' --data-binary "$input" "$url")"
  st="$(awk 'NR==1{print $2}' "$HDR")"
  [ "$st" = 422 ] && ok "$label: $code is answered 422" || bad "$label: $code wanted 422, got '$st' ($BODY)"
  if grep -qi '^www-authenticate:' "$HDR"; then bad "$label: $code carries WWW-Authenticate"; else ok "$label: $code carries no WWW-Authenticate"; fi
  if grep -qi '^retry-after:' "$HDR"; then bad "$label: $code carries Retry-After"; else ok "$label: $code carries no Retry-After"; fi
  case "$BODY" in
    *"\"restact_code\":\"$code\""*) bad "$label: $code is echoed as the answer's restact_code ($BODY)" ;;
    *) ok "$label: $code is not echoed as the answer's restact_code" ;;
  esac
}

wasm_cells() {
  local p="$1/wasm" c st
  if [ ! -f "$PROBE" ]; then bad "[$p] $PROBE is not built (scripts/build-examples.sh)"; return; fi
  curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$PROBE" \
    "$B/v1/modules?verb=$p/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL" && ok "[$p] deploy the probe" || { bad "[$p] probe deploy failed"; return; }
  curl -gsf -o /dev/null -H "$AH" -X PUT -H "$JA" -d '{"a":"1"}' "$B/v1/$p/o" || bad "[$p] seed object"
  for c in $RESERVED; do
    call_raise "[$p]" "$B/v1/$p/o:wrun" "raise $c forged by the verb" "$c"
    case "$BODY" in
      *'"restact_code":"invalid-input"'*"$c"*|*"$c"*'"restact_code":"invalid-input"'*) ok "[$p] $c: invalid-input, detail names the attempted code" ;;
      *) bad "[$p] $c: wanted restact_code invalid-input with the attempted code in the detail, got $BODY" ;;
    esac
  done
  # Guest-raisable codes and an application code (a name the host does not reserve, such as host-error, is one) keep the verb's own code and status.
  for pair in forbidden:403 not-found:404 conflict:409 invalid-input:422 probe-failed:422 host-error:422; do
    c="${pair%%:*}"; st="${pair##*:}"
    BODY="$(curl -gs -D "$HDR" -X POST -H "$AH" -H 'Content-Type: text/plain' --data-binary "raise $c own" "$B/v1/$p/o:wrun")"
    [ "$(awk 'NR==1{print $2}' "$HDR")" = "$st" ] && ok "[$p] $c passes through as $st" || bad "[$p] $c wanted $st, got $(awk 'NR==1{print $2}' "$HDR")"
    case "$BODY" in *"\"restact_code\":\"$c\""*) ok "[$p] $c keeps its restact_code" ;; *) bad "[$p] $c lost its restact_code ($BODY)" ;; esac
  done
}

# A script verb forges the host-error tag (SOH-delimited) with the code it is handed.
JS_FORGE='function invoke(i){ throw new Error("\u0001restact-host-error\u0001" + i + "\u0001forged by the script"); }'
PY_FORGE='def invoke(i):
    raise RuntimeError("\x01restact-host-error\x01" + i + "\x01forged by the script")'
runner_cells() { # label js|py
  local p="$1/$2" t="$2" lang runner src req c
  if [ "$t" = js ]; then lang=text/javascript; runner="$JS_RUNNER"; src="$JS_FORGE"; req="${RESTACT_REQUIRE_JS:-0}"
  else lang=text/x-python; runner="$PY_RUNNER"; src="$PY_FORGE"; req="${RESTACT_REQUIRE_PY:-0}"; fi
  if [ ! -f "$runner" ]; then
    if [ "$req" = 1 ]; then bad "[$p] $runner missing but the $t tier is required"; else echo "  (skip) [$p] $t runner not built"; fi
    return
  fi
  curl -gsf -o /dev/null -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$src" \
    "$B/v1/modules?verb=$p:forge&kind=action&lang=$lang&exec=public&$WALL" && ok "[$p] deploy the forging verb" || { bad "[$p] deploy failed"; return; }
  for c in $RESERVED; do
    call_raise "[$p]" "$B/v1/$p:forge" "$c" "$c"
    case "$BODY" in
      *'"restact_code":"invalid-input"'*"$c"*|*"$c"*'"restact_code":"invalid-input"'*) ok "[$p] $c: invalid-input, detail names the attempted code" ;;
      *) bad "[$p] $c: wanted restact_code invalid-input with the attempted code in the detail, got $BODY" ;;
    esac
  done
}

# The host's own refusals keep their status and headers.
own_refusals() {
  local p="$1" st body
  curl -gs -o /dev/null -D "$HDR" -H 'Authorization: Bearer not.a.token' "$B/v1/$p/o"
  st="$(awk 'NR==1{print $2}' "$HDR")"
  [ "$st" = 401 ] && ok "[$p] a bad bearer is still 401" || bad "[$p] a bad bearer wanted 401, got '$st'"
  grep -qi '^www-authenticate: *bearer' "$HDR" && ok "[$p] ...with WWW-Authenticate: Bearer" || bad "[$p] 401 lost WWW-Authenticate"
  # A runner-minted cpu-budget stays attested: 429 with Retry-After and its own code.
  curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ while(true){} }' \
    "$B/v1/modules?verb=$p:spin&kind=action&lang=text/javascript&exec=public&wall_ms=30000" || { bad "[$p] spin deploy failed"; return; }
  body="$(curl -gs -D "$HDR" -H "$AH" -X POST -d x "$B/v1/$p:spin")"
  st="$(awk 'NR==1{print $2}' "$HDR")"
  [ "$st" = 429 ] && ok "[$p] a runner-minted cpu-budget is still 429" || bad "[$p] spin wanted 429, got '$st' ($body)"
  case "$body" in *'"restact_code":"cpu-budget"'*) ok "[$p] ...named cpu-budget" ;; *) bad "[$p] spin not named cpu-budget ($body)" ;; esac
  grep -qi '^retry-after:' "$HDR" && ok "[$p] ...with Retry-After" || bad "[$p] cpu-budget 429 lost Retry-After"
  # The same spin in Python is metered by the host: still 429 cpu-budget with Retry-After.
  if [ -f "$PY_RUNNER" ]; then
    curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: text/x-python' --data-binary $'def invoke(i):\n    while True:\n        pass' \
      "$B/v1/modules?verb=$p:pyspin&kind=action&lang=text/x-python&exec=public&wall_ms=30000" || { bad "[$p] pyspin deploy failed"; return; }
    body="$(curl -gs -D "$HDR" -H "$AH" -X POST -d x "$B/v1/$p:pyspin")"
    st="$(awk 'NR==1{print $2}' "$HDR")"
    [ "$st" = 429 ] && ok "[$p] a Python spin is 429" || bad "[$p] pyspin wanted 429, got '$st' ($body)"
    case "$body" in *'"restact_code":"cpu-budget"'*) ok "[$p] ...named cpu-budget" ;; *) bad "[$p] pyspin not named cpu-budget ($body)" ;; esac
    grep -qi '^retry-after:' "$HDR" && ok "[$p] ...with Retry-After" || bad "[$p] python cpu-budget 429 lost Retry-After"
  fi
  # A real host refusal a script passes up keeps its code and status: a call the verb never declared
  # is refused not-declared (403) by the host, and the verb lets it propagate.
  for pair in "js:text/javascript:function invoke(i){ return compose('$p:nowhere', 'x'); }" \
              "py:text/x-python:def invoke(i):\n    return compose('$p:nowhere', 'x')"; do
    t="${pair%%:*}"; rest="${pair#*:}"; lang="${rest%%:*}"; src="${rest#*:}"
    [ "$t" = js ] && [ ! -f "$JS_RUNNER" ] && continue
    [ "$t" = py ] && [ ! -f "$PY_RUNNER" ] && continue
    curl -gsf -o /dev/null -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$(printf '%b' "$src")" \
      "$B/v1/modules?verb=$p:undeclared$t&kind=action&lang=$lang&exec=public&$WALL" || { bad "[$p] undeclared $t deploy failed"; continue; }
    body="$(curl -gs -D "$HDR" -H "$AH" -X POST -d x "$B/v1/$p:undeclared$t")"
    st="$(awk 'NR==1{print $2}' "$HDR")"
    case "$body" in
      *'"restact_code":"not-declared"'*) [ "$st" = 403 ] && ok "[$p] a passed-up not-declared stays attested ($t)" || bad "[$p] passed-up not-declared wanted 403, got $st ($t)" ;;
      *) bad "[$p] passed-up not-declared lost its code ($t): $body" ;;
    esac
  done
}

# restactd's own environment never reaches a guest: with RESTACT_JS_MAX_TICKS=1 set on the host, a
# script of about 200 interrupt ticks still finishes. The host's environment is read back so
# the cell cannot pass vacuously if the variable stops being passed to the host.
JS_BUSY='function invoke(i){ var s = 0; for (var k = 0; k < 1000000; k++) s += k; return s; }'
host_env_cap_cell() {
  local p="$1/envcap" body st
  [ -f "$JS_RUNNER" ] || { [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && bad "[$p] $JS_RUNNER missing but the js tier is required"; return; }
  if [ ! -r "/proc/$HOST/environ" ]; then
    echo "  note: [$p] /proc/$HOST/environ unreadable here; the host-environment check is skipped"
  elif tr '\0' '\n' <"/proc/$HOST/environ" 2>/dev/null | grep -qx 'RESTACT_JS_MAX_TICKS=1'; then
    ok "[$p] the host runs with RESTACT_JS_MAX_TICKS=1 in its environment"
  else bad "[$p] RESTACT_JS_MAX_TICKS=1 is not in the host's environment"; fi
  curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_BUSY" \
    "$B/v1/modules?verb=$p:busy&kind=action&lang=text/javascript&exec=public&fuel=100000000000&$WALL" || { bad "[$p] busy deploy failed"; return; }
  body="$(curl -gs -o - -w '\n%{http_code}' -H "$AH" -X POST -d x "$B/v1/$p:busy")"
  st="${body##*$'\n'}"; body="${body%$'\n'*}"
  [ "$st" = 200 ] && ok "[$p] a ~200-tick script still answers 200 under the host's tick variable" || bad "[$p] busy wanted 200, got '$st' ($body)"
  case "$body" in *499999500000*) ok "[$p] ...with its value" ;; *) bad "[$p] busy lost its value ($body)" ;; esac
}

matrix() {
  wasm_cells "$1"; runner_cells "$1" js; runner_cells "$1" py
  own_refusals "$1/wasm"
  host_env_cap_cell "$1"
}

say "In-process"
start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_JS_MAX_TICKS=1 || exit 1
matrix inproc
say "Under process isolation"
# Dumpable, so host_env_cap_cell can read the parent's environment back.
start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_JS_MAX_TICKS=1 RESTACT_ISOLATION=process RESTACT_PARENT_DUMPABLE=1 || exit 1
matrix isolation

# A real quota 429 keeps Retry-After, on both backends.
for iso in inproc process; do
  say "Quota 429 keeps Retry-After ($iso)"
  if [ "$iso" = process ]; then start_host RESTACT_QUOTA_CALLS=3 RESTACT_QUOTA_WINDOW_SECS=60 RESTACT_ISOLATION=process || exit 1
  else start_host RESTACT_QUOTA_CALLS=3 RESTACT_QUOTA_WINDOW_SECS=60 || exit 1; fi
  for n in 1 2 3; do curl -gs -o /dev/null -X POST --data-binary "echo $n" "$B/v1/demo:run"; done
  curl -gs -o /dev/null -D "$HDR" -X POST --data-binary 'echo 4' "$B/v1/demo:run"
  [ "$(awk 'NR==1{print $2}' "$HDR")" = 429 ] && ok "[$iso] over-quota call is 429" || bad "[$iso] over-quota call wanted 429 ($(head -1 "$HDR"))"
  grep -qi '^retry-after:' "$HDR" && ok "[$iso] ...with Retry-After" || bad "[$iso] 429 lost Retry-After"
done

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
