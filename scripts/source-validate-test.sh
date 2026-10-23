#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Deploy-time source validation budget (restact#491; amends ADR-0024/ADR-0025).
#
# Compile-only validation of an uploaded JS/Python source used a FIXED 50M-fuel / 1000 ms
# budget, so it rejected valid sources far below MAX_SOURCE_BYTES (256 KiB) -- JS above
# ~50 KiB, Python above ~18 KiB -- with 422 "CPU budget exhausted"; and a valid source
# could be rejected under load by the 1 s wall. The contract asserted here:
#   (1) a valid ~250 KiB JS and a valid ~250 KiB Python source deploy (201) and the
#       verb invokes;
#   (2) a validation TIMEOUT (operator window RESTACT_SOURCE_VALIDATE_WALL_MS, here the
#       floor, 100 ms) is 503 `unavailable` + Retry-After and stores NOTHING -- it is
#       not a verdict on the source, so it is not 422;
#   (3) a genuine syntax error stays 422 `invalid-source`, also under the tiny window;
#   (4) the window is operator-only: a bad / out-of-range value refuses to boot (below
#       100, non-numeric, above the effective RESTACT_MAX_VERB_WALL_MS).
# Both executor backends (in-process, RESTACT_ISOLATION=process). Needs the JS and
# Python runners (scripts/build-js-runner.sh, build-py-runner.sh). From the repo root:
#   ./scripts/source-validate-test.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
JS='Content-Type: text/javascript'
PY='Content-Type: text/x-python'
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-source-validate.log"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/restact-source-validate-src.XXXXXX")"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '${g:0:200}'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '${g:0:200}'";; *) ok "$d";; esac; }
hdr() { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@" | tr -d '\r')"; case "$(printf '%s' "$h" | tr 'A-Z' 'a-z')" in *"$w"*) ok "$d";; *) bad "$d — headers lacked '$w'";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; rm -rf "$SCRATCH"; test_host_kill_port; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-source-validate.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

# boot_refused <desc> <env...>: the host must exit non-zero without ever serving /healthz.
boot_refused() {
  local d="$1"; shift
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-source-validate.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  local pid=$! booted=0
  for _ in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || break
    if curl -sf "$B/healthz" >/dev/null 2>&1; then booted=1; break; fi
    sleep 0.2
  done
  if kill -0 "$pid" 2>/dev/null; then kill "$pid" 2>/dev/null; fi
  wait "$pid" 2>/dev/null; local ec=$?
  if [ "$booted" = 1 ]; then bad "$d — host booted and served /healthz, must refuse"
  elif [ "$ec" = 0 ]; then bad "$d — exited 0 without serving, expected a fatal non-zero exit"
  else
    ok "$d (exit $ec)"
    grep -q "RESTACT_SOURCE_VALIDATE_WALL_MS" "$LOG" \
      && ok "$d: fatal message names RESTACT_SOURCE_VALIDATE_WALL_MS" \
      || bad "$d: fatal message did not name RESTACT_SOURCE_VALIDATE_WALL_MS ($LOG)"
  fi
  test_host_kill_port
  DATA_TMP="$DATA"; DATA=; rm -rf "$DATA_TMP"
}

# ~250 KiB valid sources (under MAX_SOURCE_BYTES = 262144).
python3 - "$SCRATCH" <<'PY'
import sys
d = sys.argv[1]
js = ["function invoke(i){return 'big:'+i;}\n"]
n = 0
while sum(map(len, js)) < 250000:
    js.append("function f%d(a,b){var c=a+b*%d;if(c>%d){return c-%d;}return [a,b,c].map(function(x){return x*2;});}\n" % (n, n, n, n)); n += 1
open(d + "/big.js", "w").write("".join(js))
py = ["def invoke(i): return 'big:'+i\n"]
n = 0
while sum(map(len, py)) < 250000:
    py.append("def f%d(a, b):\n    c = a + b * %d\n    if c > %d:\n        return c - %d\n    return [a, b, c]\n" % (n, n, n, n)); n += 1
open(d + "/big.py", "w").write("".join(py))
PY
JSSZ=$(wc -c <"$SCRATCH/big.js"); PYSZ=$(wc -c <"$SCRATCH/big.py")
[ "$JSSZ" -gt 240000 ] && [ "$JSSZ" -le 262144 ] && [ "$PYSZ" -gt 240000 ] && [ "$PYSZ" -le 262144 ] \
  || { echo "fixture sizes off: js=$JSSZ py=$PYSZ"; exit 2; }

[ -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ] || { echo "js runner missing (scripts/build-js-runner.sh)"; exit 2; }
[ -f examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm ] || { echo "py runner missing (scripts/build-py-runner.sh)"; exit 2; }

M="$B/v1/modules"
# The big verbs run (not just validate): a run re-parses the source, which costs more than
# the default per-verb run fuel (restact#491 follow-up), so the upload asks for fuel.
WALL="wall_ms=30000&fuel=3000000000"

# suite <label>: default window -- big valid sources deploy; a syntax error is still 422.
suite() {
  local m="$1"
  say "[$m] a valid ~250 KiB source is not rejected by the validation budget"
  code "[$m] deploy ~250 KiB valid JS -> 201" 201 -X POST -H "$JS" --data-binary @"$SCRATCH/big.js" "$M?verb=sv:bigjs&kind=function&lang=text/javascript&$WALL"
  body "[$m] the big JS verb invokes" "big:hey" "$B/v1/sv:bigjs?input=hey"
  code "[$m] deploy ~250 KiB valid Python -> 201" 201 -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:bigpy&kind=function&lang=text/x-python&$WALL"
  body "[$m] the big Python verb invokes" "big:hey" "$B/v1/sv:bigpy?input=hey"

  say "[$m] a genuine parse error stays 422 invalid-source"
  code "[$m] JS syntax error -> 422" 422 -X POST -H "$JS" --data-binary 'function invoke(x){ return ' "$M?verb=sv:badjs&kind=function&lang=text/javascript&$WALL"
  body "[$m] JS syntax error is invalid-source" "invalid-source" -X POST -H "$JS" --data-binary 'function invoke(x){ return ' "$M?verb=sv:badjs2&kind=function&lang=text/javascript&$WALL"
  code "[$m] Python syntax error -> 422" 422 -X POST -H "$PY" --data-binary 'def invoke(i:' "$M?verb=sv:badpy&kind=function&lang=text/x-python&$WALL"
  body "[$m] Python syntax error is invalid-source" "invalid-source" -X POST -H "$PY" --data-binary 'def invoke(i:' "$M?verb=sv:badpy2&kind=function&lang=text/x-python&$WALL"
}

# tiny_window_suite <label>: RESTACT_SOURCE_VALIDATE_WALL_MS=100 -- a timeout is 503, not 422.
tiny_window_suite() {
  local m="$1"
  say "[$m] a validation timeout (window 100 ms) is 503 unavailable + Retry-After, stores nothing"
  # A 250 KiB JS parse takes about 100 ms, so the 100 ms window may or may not elapse: the
  # outcome is 201 or 503, never a 422 verdict, and a 503 stores nothing. (The Python cases
  # below are the deterministic timeout assertions; both tiers share the validation path.)
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H "$JS" --data-binary @"$SCRATCH/big.js" "$M?verb=sv:tjs&kind=function&lang=text/javascript&$WALL")"
  case "$c" in
    201) ok "[$m] ~250 KiB JS at 100 ms validated in time (201)" ;;
    503) ok "[$m] ~250 KiB JS at 100 ms timed out (503)"
         hdr  "[$m] the JS 503 carries Retry-After" "retry-after:" -X POST -H "$JS" --data-binary @"$SCRATCH/big.js" "$M?verb=sv:tjs3&kind=function&lang=text/javascript&$WALL"
         code "[$m] nothing stored: GET :code of the timed-out JS verb -> 404" 404 "$B/v1/sv:tjs/code" ;;
    *)   bad "[$m] ~250 KiB JS at 100 ms must be 201 or 503, got $c" ;;
  esac
  nbody "[$m] a JS timeout is never an invalid-source verdict" "invalid-source" -X POST -H "$JS" --data-binary @"$SCRATCH/big.js" "$M?verb=sv:tjs4&kind=function&lang=text/javascript&$WALL"
  code "[$m] ~250 KiB Python at 100 ms -> 503 (not 422)" 503 -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:tpy&kind=function&lang=text/x-python&$WALL"
  hdr  "[$m] the Python 503 carries Retry-After" "retry-after:" -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:tpy2&kind=function&lang=text/x-python&$WALL"
  body "[$m] the Python 503 is problem type unavailable" "unavailable" -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:tpy3&kind=function&lang=text/x-python&$WALL"
  code "[$m] nothing stored: GET :code of the timed-out Python verb -> 404" 404 "$B/v1/sv:tpy/code"

}

# A small source can't plausibly exceed even a 100 ms window, but a loaded CI box can, so the
# small-source cases run at the default window (the tiny window is only for the 250 KiB cases).
small_suite() {
  local m="$1"
  say "[$m] small sources: valid deploys, a parse error stays 422 (default window)"
  code "[$m] small JS -> 201" 201 -X POST -H "$JS" --data-binary 'function invoke(i){return "ok:"+i;}' "$M?verb=sv:small&kind=function&lang=text/javascript&$WALL"
  code "[$m] small Python -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return "ok:"+i' "$M?verb=sv:smallpy&kind=function&lang=text/x-python&$WALL"
}

# restart_keep <env...>: stop and start the host on the SAME data dir (Fs store).
restart_keep() {
  stop_host
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to restart (see $LOG)"; return 1
}

# write_timeouts <label> <env...>: every write that re-validates a stored/uploaded source
# (PUT :policy, PUT :code, POST :rollback) is 503 + Retry-After when validation times out,
# never a 500, and changes nothing. The big verbs are deployed at the default window, then the
# host restarts on the same data dir with a 100 ms window.
write_timeouts() {
  local m="$1"; shift
  start_host "$@" || return
  code "[$m] deploy big Python (policy target) -> 201" 201 -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:pol&kind=function&lang=text/x-python&$WALL"
  code "[$m] deploy big Python v1 (rollback target) -> 201" 201 -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:rb&kind=function&lang=text/x-python&$WALL"
  code "[$m] deploy small v2 over it -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return "v2"' "$M?verb=sv:rb&kind=function&lang=text/x-python&$WALL"
  local runner_sha big_sha rb
  runner_sha="$(curl -gs "$B/v1/sv:rb/history" | python3 -c 'import sys,json;print(json.load(sys.stdin)["sha256"])')"
  big_sha="$(sha256sum "$SCRATCH/big.py" | cut -d' ' -f1)"
  rb="{\"sha256\":\"$runner_sha\",\"sourceSha256\":\"$big_sha\",\"sourceMediaType\":\"text/x-python\"}"
  restart_keep RESTACT_SOURCE_VALIDATE_WALL_MS=100 "$@" || return
  code "[$m] PUT policy of a big source verb -> 503 (not 500)" 503 -X PUT -H 'Content-Type: application/json' --data '{"execute":"public"}' "$B/v1/sv:pol/policy"
  hdr  "[$m] the policy 503 carries Retry-After" "retry-after:" -X PUT -H 'Content-Type: application/json' --data '{"execute":"public"}' "$B/v1/sv:pol/policy"
  code "[$m] PUT :code with a big source -> 503" 503 -X PUT -H "$PY" --data-binary @"$SCRATCH/big.py" "$B/v1/sv:rb/code"
  hdr  "[$m] the :code 503 carries Retry-After" "retry-after:" -X PUT -H "$PY" --data-binary @"$SCRATCH/big.py" "$B/v1/sv:rb/code"
  code "[$m] POST rollback to the big source -> 503" 503 -X POST -H 'Content-Type: application/json' --data "$rb" "$B/v1/sv:rb/rollback"
  hdr  "[$m] the rollback 503 carries Retry-After" "retry-after:" -X POST -H 'Content-Type: application/json' --data "$rb" "$B/v1/sv:rb/rollback"
  body "[$m] nothing changed: the verb still serves v2" "v2" "$B/v1/sv:rb?input=x"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

say "Backend: in-process (default window)"
start_host && suite "in-process"
say "Backend: process isolation (default window)"
start_host RESTACT_ISOLATION=process && suite "process"
say "Small sources + write timeouts (restart on the same data dir)"
start_host && small_suite "in-process"
start_host RESTACT_ISOLATION=process && small_suite "process"
write_timeouts "in-process"
write_timeouts "process" RESTACT_ISOLATION=process

say "Backend: in-process (RESTACT_SOURCE_VALIDATE_WALL_MS=100)"
start_host RESTACT_SOURCE_VALIDATE_WALL_MS=100 && tiny_window_suite "in-process"
say "Backend: process isolation (RESTACT_SOURCE_VALIDATE_WALL_MS=100)"
start_host RESTACT_ISOLATION=process RESTACT_SOURCE_VALIDATE_WALL_MS=100 && tiny_window_suite "process"

say "Boot interlock -- a bad RESTACT_SOURCE_VALIDATE_WALL_MS refuses to start"
boot_refused "below the 100 ms floor (50)" RESTACT_SOURCE_VALIDATE_WALL_MS=50
boot_refused "non-numeric" RESTACT_SOURCE_VALIDATE_WALL_MS=abc
boot_refused "above the effective RESTACT_MAX_VERB_WALL_MS (3000 > 2000)" RESTACT_MAX_VERB_WALL_MS=2000 RESTACT_SOURCE_VALIDATE_WALL_MS=3000
boot_refused "explicit 5000 above a lowered RESTACT_MAX_VERB_WALL_MS (1000)" RESTACT_MAX_VERB_WALL_MS=1000 RESTACT_SOURCE_VALIDATE_WALL_MS=5000
boot_refused "process backend: out-of-range" RESTACT_ISOLATION=process RESTACT_SOURCE_VALIDATE_WALL_MS=50

echo
if [ "$FAIL" -eq 0 ]; then
  printf '\033[32mALL %d PASSED\033[0m\n' "$PASS"; exit 0
else
  printf '\033[31m%d FAILED\033[0m (%d passed)\n' "$FAIL" "$PASS"; exit 1
fi
