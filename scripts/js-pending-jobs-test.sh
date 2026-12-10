#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Queued promise work in a JS verb (ADR-0024): invoke runs synchronously and the runner never runs the job queue, so a
# continuation queued by a .then, an await or queueMicrotask would be dropped with its writes while the call answered
# success. The call must end 422 script-error and the continuation's write must not land; a synchronous verb is
# unchanged, and a write made before the return follows the same rule as a thrown error. In-process, under
# RESTACT_ISOLATION=process, and under atomic-invocation (the writes of a failed call are discarded).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init js-pending-jobs; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
JS='Content-Type: text/javascript'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

if [ ! -f "$JS_RUNNER" ]; then
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "JS required but $JS_RUNNER is not built (scripts/build-js-runner.sh)"; exit 1; fi
  echo "skip: the JS runner is not built"; exit 0
fi

start_host() { # [KEY=VAL...]
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-js-pending.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
  curl -gs "$B/.well-known/restact" | grep -q 'text/javascript' || { bad "the JS tier is not up (see $LOG)"; return 1; }
}

# dep <verb> <source> [extra query]
dep() {
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H "$JS" --data-binary "$2" "$B/v1/modules?verb=$1&kind=action&lang=text/javascript&exec=public&object=allow&$WALL${3:-}")"
  case "$c" in 20?) : ;; *) bad "deploy $1 -> $c" ;; esac
}
ST=; BODY=
call() { BODY="$(curl -gs -w '\n%{http_code}' -X POST -H 'Content-Type: text/plain' --data-binary x "$B/v1/$1")"; ST="${BODY##*$'\n'}"; BODY="${BODY%$'\n'*}"; }
SENTENCE='invoke and handle run synchronously; this verb queued promise work the runner does not run'
want_refused() { # label route
  call "$2"
  if [ "$ST" = 422 ] && printf '%s' "$BODY" | grep -q '"restact_code":"script-error"' && printf '%s' "$BODY" | grep -qF "$SENTENCE"; then ok "$1 -> 422 script-error, the fixed sentence"; else bad "$1: wanted 422 script-error with the fixed sentence, got $ST $BODY"; fi
}
obj() { curl -gs "$B/v1/$1"; }
has()   { case "$(obj "$2")" in *"$3"*) ok "$1" ;; *) bad "$1: GET $2 lacks $3: $(obj "$2")" ;; esac; }
lacks() { case "$(obj "$2")" in *"$3"*) bad "$1: GET $2 holds $3: $(obj "$2")" ;; *) ok "$1" ;; esac; }

cells() {
  local p="$1" a b
  # Control: a verb of the same shape without queued work succeeds and its write lands, so the refusals below are the
  # queued promise work and not a broken fixture.
  dep "$p/{id}:sync" 'function invoke(i){ obj.set("ctl", 1); return "done"; }'
  call "$p/1:sync"
  if [ "$ST" = 200 ] && [ "$BODY" = done ]; then ok "[$p] synchronous verb answers 200"; else bad "[$p] synchronous control: $ST $BODY"; fi
  has "[$p] synchronous verb's write lands (the intercept path is live)" "$p/1" '"ctl":1'

  dep "$p/{id}:then" 'function invoke(i){ Promise.resolve().then(function(){ obj.set("late", 1); }); return "done"; }'
  want_refused "[$p] write inside .then" "$p/2:then"
  lacks "[$p] the .then write did not land" "$p/2" late

  dep "$p/{id}:micro" 'function invoke(i){ queueMicrotask(function(){ obj.set("late", 1); }); return "done"; }'
  want_refused "[$p] write inside queueMicrotask" "$p/3:micro"
  lacks "[$p] the queueMicrotask write did not land" "$p/3" late

  dep "$p/{id}:async" 'async function invoke(i){ await null; obj.set("late", 1); return "done"; }'
  want_refused "[$p] async invoke with await" "$p/4:async"
  lacks "[$p] the write after await did not land" "$p/4" late

  dep "$p/{id}:retp" 'function invoke(i){ return Promise.resolve("done"); }'
  want_refused "[$p] a returned promise" "$p/5:retp"

  dep "$p/{id}:fin" 'function invoke(i){ var r = new FinalizationRegistry(function(){ obj.set("late", 1); }); var t = {}; r.register(t, 1); t = null; return "done"; }'
  # A cleanup callback never makes a call fail: the runner keeps the registered target alive until the call ends.
  call "$p/8:fin"
  if [ "$ST" = 200 ] && [ "$BODY" = done ]; then ok "[$p] a FinalizationRegistry target dropped during the call answers 200"; else bad "[$p] FinalizationRegistry cell: $ST $BODY"; fi
  lacks "[$p] the cleanup callback never ran" "$p/8" late

  # An HTTP verb: the refusal is the same 422, and its pre-return write is discarded, as for a throw from handle.
  dep "$p/{id}:httpthen" 'function handle(i){ obj.set("pre", 1); Promise.resolve().then(function(){}); return { status: 200, body: "x" }; }' '&http=true'
  dep "$p/{id}:httpthrow" 'function handle(i){ obj.set("pre", 1); throw new Error("boom"); }' '&http=true'
  want_refused "[$p] http handle with a queued .then" "$p/9:httpthen"
  call "$p/10:httpthrow"
  [ "$ST" = 422 ] && ok "[$p] http throwing twin answers 422" || bad "[$p] http throwing twin: $ST $BODY"
  lacks "[$p] the http refusal's pre-return write was discarded" "$p/9" '"pre":1'
  lacks "[$p] the http throw's pre-return write was discarded" "$p/10" '"pre":1'

  # A write before the return does for a refusal whatever it does for a thrown error.
  dep "$p/{id}:thenpre" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){}); return "done"; }'
  dep "$p/{id}:throwpre" 'function invoke(i){ obj.set("pre", 1); throw new Error("boom"); }'
  want_refused "[$p] write then .then" "$p/6:thenpre"
  call "$p/7:throwpre"
  [ "$ST" = 422 ] && ok "[$p] throwing twin answers 422" || bad "[$p] throwing twin: $ST $BODY"
  case "$(obj "$p/6")" in *'"pre":1'*) a=lands ;; *) a=discarded ;; esac
  case "$(obj "$p/7")" in *'"pre":1'*) b=lands ;; *) b=discarded ;; esac
  [ "$a" = "$b" ] && ok "[$p] a pre-return write is $a for the refusal exactly as for a throw" || bad "[$p] refusal $a but throw $b"
}

say "In-process"
start_host || exit 1
cells inproc
say "Under process isolation"
start_host RESTACT_ISOLATION=process || exit 1
cells isolation
say "Under atomic-invocation (a refused call's writes are discarded)"
start_host RESTACT_CONSISTENCY=atomic-invocation || exit 1
cells atomic
dep "atomicpre/{id}:pre" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){}); return "done"; }'
want_refused "[atomic] write then .then" "atomicpre/1:pre"
lacks "[atomic] the pre-return write was discarded" "atomicpre/1" '"pre":1'

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
