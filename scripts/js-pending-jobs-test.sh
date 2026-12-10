#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Queued promise work in a JS verb (ADR-0024) runs inside the call: a .then, an await continuation, queueMicrotask and a
# FinalizationRegistry cleanup run to completion, an async entry's settled value is the answer, a rejection still unhandled when
# the queue empties, a job that throws and an entry promise that never settles end the call 422 script-error, and a stop (heap
# refusal) inside a job ends it with its own status and no write after it. A synchronous verb is unchanged. In-process, under
# RESTACT_ISOLATION=process, and under atomic-invocation (a job's write commits only with a call that succeeds).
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
REFUSAL_SENTENCE='queued promise work the runner does not run'
want_status() { # label route status code
  call "$2"
  if [ "$ST" = "$3" ] && printf '%s' "$BODY" | grep -q "\"restact_code\":\"$4\""; then ok "$1 -> $3 $4"; else bad "$1: wanted $3 $4, got $ST $BODY"; fi
}
want_422() { # label route: script-error, and never the refusal sentence
  want_status "$1" "$2" 422 script-error
  case "$BODY" in *"$REFUSAL_SENTENCE"*) bad "$1: answered the refusal sentence: $BODY" ;; *) ok "$1: not the refusal sentence" ;; esac
}
want_done() { # label route
  call "$2"
  if [ "$ST" = 200 ] && [ "$BODY" = done ]; then ok "$1 -> 200 done"; else bad "$1: wanted 200 done, got $ST $BODY"; fi
}
obj() { curl -gs "$B/v1/$1"; }
has()   { case "$(obj "$2")" in *"$3"*) ok "$1" ;; *) bad "$1: GET $2 lacks $3: $(obj "$2")" ;; esac; }
lacks() { case "$(obj "$2")" in *"$3"*) bad "$1: GET $2 holds $3: $(obj "$2")" ;; *) ok "$1" ;; esac; }

cells() {
  local p="$1" a b
  # Control: a verb of the same shape without queued work succeeds and its write lands, so the cells below are about queued
  # promise work and not a broken fixture.
  dep "$p/{id}:sync" 'function invoke(i){ obj.set("ctl", 1); return "done"; }'
  want_done "[$p] synchronous verb" "$p/1:sync"
  has "[$p] synchronous verb's write lands (the intercept path is live)" "$p/1" '"ctl":1'

  # A queued job runs inside the call and its write lands.
  dep "$p/{id}:then" 'function invoke(i){ Promise.resolve().then(function(){ obj.set("late", 1); }); return "done"; }'
  want_done "[$p] write inside .then" "$p/2:then"
  has "[$p] the .then write landed" "$p/2" '"late":1'

  dep "$p/{id}:micro" 'function invoke(i){ queueMicrotask(function(){ obj.set("late", 1); }); return "done"; }'
  want_done "[$p] write inside queueMicrotask" "$p/3:micro"
  has "[$p] the queueMicrotask write landed" "$p/3" '"late":1'

  dep "$p/{id}:async" 'async function invoke(i){ await null; obj.set("late", 1); return "done"; }'
  want_done "[$p] async invoke with await" "$p/4:async"
  has "[$p] the write after await landed" "$p/4" '"late":1'

  dep "$p/{id}:retp" 'function invoke(i){ return Promise.resolve().then(function(){ return "done"; }); }'
  want_done "[$p] a returned promise answers its value" "$p/5:retp"

  dep "$p/{id}:fin" 'function invoke(i){ var r = new FinalizationRegistry(function(){ obj.set("late", 1); }); var t = {}; r.register(t, 1); t = null; return "done"; }'
  want_done "[$p] a FinalizationRegistry target dropped during the call" "$p/8:fin"
  has "[$p] the cleanup callback ran as a job and its write landed" "$p/8" '"late":1'

  # A rejection still unhandled when the queue empties, a job that throws, and a promise the entry returns that never settles fail the call.
  dep "$p/{id}:unh" 'function invoke(i){ Promise.reject(new Error("x")); return "done"; }'
  want_422 "[$p] an unhandled rejection" "$p/11:unh"
  dep "$p/{id}:jobthrow" 'function invoke(i){ queueMicrotask(function(){ throw new Error("x"); }); return "done"; }'
  want_422 "[$p] a queueMicrotask callback that throws" "$p/12:jobthrow"
  dep "$p/{id}:never" 'async function invoke(i){ await new Promise(function(){}); return "done"; }'
  want_422 "[$p] an entry promise that never settles" "$p/13:never"
  dep "$p/{id}:handled" 'function invoke(i){ var q = Promise.reject(new Error("x")); queueMicrotask(function(){ q.catch(function(){}); }); return "done"; }'
  want_done "[$p] a rejection handled before the queue empties" "$p/14:handled"

  # Work the top level queued runs before the entry, and a rejection it leaves unhandled when that queue empties fails the call
  # even when the entry would have handled it.
  dep "$p/{id}:toplevel" 'queueMicrotask(function(){ globalThis.ready = 1; }); function invoke(i){ if (globalThis.ready !== 1) return "early"; obj.set("tl", 1); return "done"; }'
  want_done "[$p] top-level work runs before the entry" "$p/17:toplevel"
  has "[$p] the entry saw the top-level job's effect" "$p/17" '"tl":1'
  dep "$p/{id}:toprej" 'Promise.reject(new Error("x")); function invoke(i){ return "done"; }'
  want_422 "[$p] a top-level rejection left unhandled" "$p/18:toprej"
  dep "$p/{id}:toplate" 'var init = (async function(){ throw new Error("init"); })(); async function invoke(i){ try { await init; } catch (e) { return "caught"; } }'
  want_422 "[$p] a top-level rejection only the entry handles" "$p/19:toplate"

  # Reading the answer is script too: work its toJSON or getter queues runs before the call answers, with the bytes already read kept.
  dep "$p/{id}:readjob" 'function invoke(i){ return { toJSON: function(){ queueMicrotask(function(){ obj.set("read", 1); }); return "done"; } }; }'
  call "$p/20:readjob"
  if [ "$ST" = 200 ] && [ "$BODY" = '"done"' ]; then ok "[$p] a read that queues a job answers its bytes"; else bad "[$p] read that queues a job: $ST $BODY"; fi
  has "[$p] the job the read queued ran and its write landed" "$p/20" '"read":1'
  dep "$p/{id}:readrej" 'function invoke(i){ return { toJSON: function(){ Promise.reject(new Error("x")); return "done"; } }; }'
  want_422 "[$p] a read that leaves a rejection unhandled" "$p/21:readrej"
  dep "$p/{id}:readthrow" 'function invoke(i){ return { toJSON: function(){ queueMicrotask(function(){ obj.set("read", 1); }); throw new Error("x"); } }; }'
  want_422 "[$p] a read that queues a job and then throws" "$p/22:readthrow"
  lacks "[$p] a read that throws runs no job it queued" "$p/22" '"read":1'
  dep "$p/{id}:readhandle" 'function handle(i){ return { status: 200, body: { toJSON: function(){ queueMicrotask(function(){ obj.set("read", 1); }); return "x"; } } }; }' '&http=true'
  call "$p/23:readhandle"
  if [ "$ST" = 200 ] && [ "$BODY" = '"x"' ]; then ok "[$p] an http handle's read that queues a job answers its bytes"; else bad "[$p] http handle read: $ST $BODY"; fi
  has "[$p] the job the http handle's read queued ran" "$p/23" '"read":1'

  # A stop inside a job: the stop's own status, and no write after it.
  dep "$p/{id}:refuse" 'function invoke(i){ Promise.resolve().then(function(){ try { new ArrayBuffer(1073741824); } catch (e) {} obj.set("after", 1); }); return "done"; }'
  want_status "[$p] a heap refusal inside a .then" "$p/15:refuse" 507 memory-limit
  lacks "[$p] no write after the refusal" "$p/15" after

  # An HTTP verb: a job's write lands, and a failing job's pre-return write follows the thrown-error rule.
  dep "$p/{id}:httpthen" 'async function handle(i){ await null; obj.set("late", 1); return { status: 200, body: "x" }; }' '&http=true'
  call "$p/9:httpthen"
  if [ "$ST" = 200 ] && [ "$BODY" = x ]; then ok "[$p] async http handle answers 200"; else bad "[$p] async http handle: $ST $BODY"; fi
  has "[$p] the http handle's write after await landed" "$p/9" '"late":1'
  dep "$p/{id}:httpthrow" 'function handle(i){ obj.set("pre", 1); throw new Error("boom"); }' '&http=true'
  dep "$p/{id}:httprej" 'function handle(i){ obj.set("pre", 1); Promise.reject(new Error("boom")); return { status: 200, body: "x" }; }' '&http=true'
  want_status "[$p] http throwing twin" "$p/10:httpthrow" 422 script-error
  want_422 "[$p] http handle with an unhandled rejection" "$p/16:httprej"
  lacks "[$p] the http throw's pre-return write was discarded" "$p/10" '"pre":1'
  lacks "[$p] the http rejection's pre-return write was discarded" "$p/16" '"pre":1'

  # A write before a failing job follows the rule for a thrown error, whatever it is.
  dep "$p/{id}:rejpre" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); Promise.reject(new Error("x")); }); return "done"; }'
  dep "$p/{id}:throwpre" 'function invoke(i){ obj.set("pre", 1); throw new Error("boom"); }'
  want_422 "[$p] write, then a job that leaves a rejection unhandled" "$p/6:rejpre"
  want_status "[$p] throwing twin" "$p/7:throwpre" 422 script-error
  case "$(obj "$p/6")" in *'"pre":1'*) a=lands ;; *) a=discarded ;; esac
  case "$(obj "$p/7")" in *'"pre":1'*) b=lands ;; *) b=discarded ;; esac
  [ "$a" = "$b" ] && ok "[$p] a pre-failure write is $a for the failing job exactly as for a throw" || bad "[$p] failing job $a but throw $b"
}

say "In-process"
start_host || exit 1
cells inproc
say "Under process isolation"
start_host RESTACT_ISOLATION=process || exit 1
cells isolation
say "Under atomic-invocation (a failed call's writes are discarded)"
start_host RESTACT_CONSISTENCY=atomic-invocation || exit 1
cells atomic
# Atomic: a job's write commits with a call that succeeds, and a call that fails in a job discards every write, the job's too.
dep "atomicok/{id}:ok" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); }); return "done"; }'
want_done "[atomic] a call whose job writes" "atomicok/1:ok"
has "[atomic] the entry's write committed" "atomicok/1" '"pre":1'
has "[atomic] the job's write committed with it" "atomicok/1" '"late":1'
dep "atomicfail/{id}:fail" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); Promise.reject(new Error("x")); }); return "done"; }'
want_422 "[atomic] a job leaves a rejection unhandled" "atomicfail/1:fail"
lacks "[atomic] the pre-return write was discarded" "atomicfail/1" '"pre":1'
lacks "[atomic] the job's write was discarded" "atomicfail/1" '"late":1'
dep "atomicstop/{id}:stop" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); try { new ArrayBuffer(1073741824); } catch (e) {} obj.set("after", 1); }); return "done"; }'
want_status "[atomic] a heap refusal in a job" "atomicstop/1:stop" 507 memory-limit
lacks "[atomic] nothing of the failed call committed" "atomicstop/1" '"pre":1'
lacks "[atomic] no write after the refusal" "atomicstop/1" after

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
