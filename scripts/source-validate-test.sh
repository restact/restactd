#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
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
#       not a verdict on the source, so it is not 422. Whether a real 250 KiB parse
#       outlasts 100 ms depends on the CPU, so every such case here accepts EITHER outcome
#       (success, or a well-formed 503 that changed nothing), judges it from ONE response,
#       and the summary says which branch each case took. The deterministic timeout
#       assertions (all four paths, both tiers, both backends) are the host tests in
#       host/src/tests/source_validate_budget_tests.rs, which shrink the window instead of racing it;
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
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init source-validate; LOG="$RUN_DIR/host.log"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/restact-source-validate-src.XXXXXX")"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '${g:0:200}'";; esac; }

# ---- single-response judging (restact#491) ------------------------------------------------
# req <curl args...>: ONE request; sets R_CODE, R_HDR (lowercased headers) and R_BODY from it.
req() {
  local out; out="$(mktemp "$SCRATCH/resp.XXXXXX")"
  R_CODE="$(curl -gs -o "$out" -D "$out.h" -w '%{http_code}' "$@")"
  R_HDR="$(tr -d '\r' <"$out.h" 2>/dev/null | tr 'A-Z' 'a-z')"; R_BODY="$(cat "$out")"
  rm -f "$out" "$out.h"
}
BRANCHES=()
# snap <route>: everything stored for a verb (policy, history, code), for a before/after compare.
snap() { local r="$1"; { curl -gs "$B/act/$r/policy"; echo; curl -gs "$B/act/$r/history"; echo; curl -gs "$B/act/$r/code" | sha256sum; } 2>&1; }
# judge <desc> <success-code> <snap-route|-> <before-snap> : judge the response held in R_*.
# Success passes. A 503 passes only with Retry-After, type `unavailable` in a non-empty body,
# and (when a route is given) an unchanged store. Anything else, 422 and 500 included, fails.
judge() {
  local d="$1" okc="$2" route="$3" before="$4"
  if [ "$R_CODE" = "$okc" ]; then
    ok "$d: succeeded in time ($R_CODE)"; BRANCHES+=("$d=success"); return
  fi
  if [ "$R_CODE" != 503 ]; then
    bad "$d — wanted $okc or 503, got $R_CODE: ${R_BODY:0:160}"; return
  fi
  local problems=""
  case "$R_HDR" in *"retry-after:"*) ;; *) problems="$problems no-Retry-After";; esac
  [ -n "$R_BODY" ] || problems="$problems empty-body"
  case "$R_BODY" in *unavailable*) ;; *) problems="$problems type-not-unavailable";; esac
  case "$R_BODY" in *"validation timed out"*) ;; *) problems="$problems not-the-validation-503";; esac
  case "$R_BODY" in *invalid-source*) problems="$problems invalid-source-verdict";; esac
  if [ "$route" != "-" ] && [ "$(snap "$route")" != "$before" ]; then problems="$problems store-changed"; fi
  if [ -z "$problems" ]; then ok "$d: timed out (503, Retry-After, unavailable, nothing changed)"; BRANCHES+=("$d=timeout")
  else bad "$d — a 503 must carry Retry-After, type unavailable, a body, and change nothing; got:$problems: ${R_BODY:0:160}"; fi
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; rm -rf "$SCRATCH"; test_host_kill_port; run_dir_finish "$rc"; }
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
  local pid=$! ec
  if ! test_host_wait_exit "$pid" 60 curl -sf -m 2 "$B/healthz"; then bad "$d — must refuse: $(test_host_not_refused "$LOG")"
  elif ec=$TEST_HOST_EXIT; [ "$ec" = 0 ]; then bad "$d — exited 0 without serving, expected a fatal non-zero exit"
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

M="$B/act/modules"
# The big verbs run (not just validate): a run re-parses the source, which costs more than
# the default per-verb run fuel (restact#491 follow-up), so the upload asks for fuel.
WALL="wall_ms=30000&fuel=3000000000"

# suite <label>: default window -- big valid sources deploy; a syntax error is still 422.
suite() {
  local m="$1"
  say "[$m] a valid ~250 KiB source is not rejected by the validation budget"
  code "[$m] deploy ~250 KiB valid JS -> 201" 201 -X POST -H "$JS" --data-binary @"$SCRATCH/big.js" "$M?verb=sv:bigjs&kind=function&lang=text/javascript&$WALL"
  body "[$m] the big JS verb invokes" "big:hey" "$B/act/sv:bigjs?input=hey"
  code "[$m] deploy ~250 KiB valid Python -> 201" 201 -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:bigpy&kind=function&lang=text/x-python&$WALL"
  body "[$m] the big Python verb invokes" "big:hey" "$B/act/sv:bigpy?input=hey"

  say "[$m] a genuine parse error stays 422 invalid-source"
  code "[$m] JS syntax error -> 422" 422 -X POST -H "$JS" --data-binary 'function invoke(x){ return ' "$M?verb=sv:badjs&kind=function&lang=text/javascript&$WALL"
  body "[$m] JS syntax error is invalid-source" "invalid-source" -X POST -H "$JS" --data-binary 'function invoke(x){ return ' "$M?verb=sv:badjs2&kind=function&lang=text/javascript&$WALL"
  code "[$m] Python syntax error -> 422" 422 -X POST -H "$PY" --data-binary 'def invoke(i:' "$M?verb=sv:badpy&kind=function&lang=text/x-python&$WALL"
  body "[$m] Python syntax error is invalid-source" "invalid-source" -X POST -H "$PY" --data-binary 'def invoke(i:' "$M?verb=sv:badpy2&kind=function&lang=text/x-python&$WALL"
}

# tiny_window_suite <label>: RESTACT_SOURCE_VALIDATE_WALL_MS=100. Whether a ~250 KiB parse
# outlasts 100 ms depends on the CPU (JS about 100 ms, Python 170-300 ms on pathfinder), so each
# case takes ONE response and accepts success or a well-formed 503 that stored nothing.
tiny_window_suite() {
  local m="$1" r
  say "[$m] a validation timeout (window 100 ms) is 201, or 503 unavailable + Retry-After storing nothing"
  req -X POST -H "$JS" --data-binary @"$SCRATCH/big.js" "$M?verb=sv:tjs&kind=function&lang=text/javascript&$WALL"
  judge "[$m] ~250 KiB JS at 100 ms" 201 - ""
  [ "$R_CODE" = 503 ] && code "[$m] nothing stored: GET :code of the timed-out JS verb -> 404" 404 "$B/act/sv:tjs/code"
  req -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:tpy&kind=function&lang=text/x-python&$WALL"
  judge "[$m] ~250 KiB Python at 100 ms" 201 - ""
  [ "$R_CODE" = 503 ] && code "[$m] nothing stored: GET :code of the timed-out Python verb -> 404" 404 "$B/act/sv:tpy/code"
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
# (PUT :policy, PUT :code, POST :rollback) either succeeds or, when validation times out, is a
# well-formed 503 that changes nothing (never a 422 or 500). The big verbs are deployed at the
# default window, then the host restarts on the same data dir with a 100 ms window.
write_timeouts() {
  local m="$1"; shift
  start_host "$@" || return
  code "[$m] deploy big Python (policy target) -> 201" 201 -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:pol&kind=function&lang=text/x-python&$WALL"
  code "[$m] deploy big Python v1 (rollback target) -> 201" 201 -X POST -H "$PY" --data-binary @"$SCRATCH/big.py" "$M?verb=sv:rb&kind=function&lang=text/x-python&$WALL"
  code "[$m] deploy small Python (PUT :code target) -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return "cd1"' "$M?verb=sv:cd&kind=function&lang=text/x-python&$WALL"
  code "[$m] deploy small v2 over it -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return "v2"' "$M?verb=sv:rb&kind=function&lang=text/x-python&$WALL"
  local runner_sha big_sha rb
  runner_sha="$(curl -gs "$B/act/sv:rb/history" | python3 -c 'import sys,json;print(json.load(sys.stdin)["sha256"])')"
  big_sha="$(sha256sum "$SCRATCH/big.py" | cut -d' ' -f1)"
  rb="{\"sha256\":\"$runner_sha\",\"sourceSha256\":\"$big_sha\",\"sourceMediaType\":\"text/x-python\"}"
  restart_keep RESTACT_SOURCE_VALIDATE_WALL_MS=100 "$@" || return
  local before
  before="$(snap sv:pol)"
  req -X PUT -H 'Content-Type: application/json' --data '{"execute":"public"}' "$B/act/sv:pol/policy"
  judge "[$m] PUT policy of a big source verb" 204 sv:pol "$before"
  # :code has its OWN verb: when it succeeds in time the big source becomes current and leaves
  # sv:rb's history, which the rollback below still needs to hold it.
  before="$(snap sv:cd)"
  req -X PUT -H "$PY" --data-binary @"$SCRATCH/big.py" "$B/act/sv:cd/code"
  judge "[$m] PUT :code with a big source" 204 sv:cd "$before"
  before="$(snap sv:rb)"
  req -X POST -H 'Content-Type: application/json' --data "$rb" "$B/act/sv:rb/rollback"
  judge "[$m] POST rollback to the big source" 204 sv:rb "$before"
}

# Boundary sources of exactly the size where the deploy warns about the run fuel: a source over the
# tier's threshold (Python 64 KiB, JavaScript 160 KiB), deployed without fuel=, may exhaust the default
# run fuel on every call. The padding is one trailing comment, so each source is valid and exact.
python3 - "$SCRATCH" <<'PY'
import sys
d = sys.argv[1]
def pad(head, n, mark):
    return head + mark + "x" * (n - len(head) - len(mark))
for name, head, mark, limit in (("js", "function invoke(i){return 'w';}\n", "//", 163840), ("py", "def invoke(i): return 'w'\n", "#", 65536)):
    for tag, n in (("at", limit), ("over", limit + 1), ("small", 200), ("half-at", limit // 2), ("half-over", limit // 2 + 1)):
        open("%s/warn-%s-%s" % (d, name, tag), "w").write(pad(head, n, mark))
PY

# fuel_warnings: how many entries of the response's "warnings" array (R_BODY) mention fuel.
fuel_warnings() { printf '%s' "$R_BODY" | python3 -c 'import json,sys; print(sum("fuel" in w for w in json.load(sys.stdin).get("warnings", [])))' 2>/dev/null || echo bad; }
# one_fuel_warning <desc>: R_CODE is 201 and exactly one warning mentions fuel, the size, "may" and the remedy.
one_fuel_warning() {
  local d="$1" size="$2"
  [ "$R_CODE" = 201 ] || { bad "$d: wanted 201, got $R_CODE: ${R_BODY:0:160}"; return; }
  [ "$(fuel_warnings)" = 1 ] || { bad "$d: wanted exactly one fuel warning, got: ${R_BODY:0:300}"; return; }
  local want
  for want in "$size" may "fuel="; do
    case "$R_BODY" in *"$want"*) ;; *) bad "$d: the warning must name '$want': ${R_BODY:0:300}"; return;; esac
  done
  ok "$d (201, one warning naming $size bytes, may, fuel=)"
}
# no_fuel_warning <desc>
no_fuel_warning() {
  local d="$1"
  [ "$R_CODE" = 201 ] || { bad "$d: wanted 201, got $R_CODE: ${R_BODY:0:160}"; return; }
  [ "$(fuel_warnings)" = 0 ] && ok "$d (201, no fuel warning)" || bad "$d: unexpected fuel warning: ${R_BODY:0:300}"
}

# warn_suite <label>: the deploy warns of a source big enough to exhaust the default run fuel.
warn_suite() {
  local m="$1" t lang ct limit
  M0="$B/act/modules"
  for t in js py; do
    if [ "$t" = js ]; then lang=text/javascript; ct="$JS"; limit=163840; else lang=text/x-python; ct="$PY"; limit=65536; fi
    say "[$m] $t: a source over $limit bytes deployed without fuel= warns that the run may exhaust the default fuel"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-over" "$M0?verb=wn:${t}over&kind=function&lang=$lang&wall_ms=30000"
    one_fuel_warning "[$m] $t over the threshold" "$((limit + 1))"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-at" "$M0?verb=wn:${t}at&kind=function&lang=$lang&wall_ms=30000"
    no_fuel_warning "[$m] $t exactly at the threshold ($limit bytes)"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-over" "$M0?verb=wn:${t}fuel&kind=function&lang=$lang&wall_ms=30000&fuel=3000000000"
    no_fuel_warning "[$m] $t over the threshold with fuel= is quiet"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-small" "$M0?verb=wn:${t}small&kind=function&lang=$lang&wall_ms=30000"
    no_fuel_warning "[$m] $t small source is quiet"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-small" "$M0?verb=wn:${t}repl&kind=function&lang=$lang&wall_ms=30000"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-over" "$M0?verb=wn:${t}repl&kind=function&lang=$lang&wall_ms=30000"
    one_fuel_warning "[$m] $t replacing a verb with a large source warns" "$((limit + 1))"
  done
}

# warn_scaled_suite <label>: on a host whose RESTACT_MAX_VERB_FUEL (100000000) halves the default run fuel, the
# size line halves too: a source over half the default threshold warns, naming the effective fuel and the line.
warn_scaled_suite() {
  local m="$1" t lang ct limit half
  M0="$B/act/modules"
  for t in js py; do
    if [ "$t" = js ]; then lang=text/javascript; ct="$JS"; limit=163840; else lang=text/x-python; ct="$PY"; limit=65536; fi
    half=$((limit / 2))
    say "[$m] $t: with the fuel ceiling halved, a source over $half bytes warns and names the effective fuel"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-half-over" "$M0?verb=wn:${t}hover&kind=function&lang=$lang&wall_ms=30000"
    one_fuel_warning "[$m] $t over half the threshold under a halved ceiling" "$((half + 1))"
    for want in 100000000 "over $half bytes"; do
      case "$R_BODY" in *"$want"*) ok "[$m] $t the warning names '$want'";; *) bad "[$m] $t the warning must name '$want': ${R_BODY:0:300}";; esac
    done
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-half-at" "$M0?verb=wn:${t}hat&kind=function&lang=$lang&wall_ms=30000"
    no_fuel_warning "[$m] $t exactly at half the threshold ($half bytes)"
    req -X POST -H "$ct" --data-binary @"$SCRATCH/warn-$t-half-over" "$M0?verb=wn:${t}hfuel&kind=function&lang=$lang&wall_ms=30000&fuel=3000000000"
    no_fuel_warning "[$m] $t over half the threshold with fuel= is quiet"
  done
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

say "Large-source deploy warning, in-process"
start_host && warn_suite "in-process"
say "Large-source deploy warning, process isolation"
start_host RESTACT_ISOLATION=process && warn_suite "process"

say "Large-source deploy warning under a halved fuel ceiling, in-process"
start_host RESTACT_MAX_VERB_FUEL=100000000 && warn_scaled_suite "in-process"
say "Large-source deploy warning under a halved fuel ceiling, process isolation"
start_host RESTACT_ISOLATION=process RESTACT_MAX_VERB_FUEL=100000000 && warn_scaled_suite "process"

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
echo "branches taken (timing-dependent cases): ${BRANCHES[*]:-none}"
if [ "$FAIL" -eq 0 ]; then
  printf '\033[32mALL %d PASSED\033[0m\n' "$PASS"; exit 0
else
  printf '\033[31m%d FAILED\033[0m (%d passed)\n' "$FAIL" "$PASS"; exit 1
fi
