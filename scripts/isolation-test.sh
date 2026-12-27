#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_seed_default; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Phase 4 (pulled forward) — process-isolation backend test (ADR-0019).
#
# Runs the host with RESTACT_ISOLATION=process: every invocation executes in a
# fresh worker SUBPROCESS that opens the shared durable store. Verifies that
# invocation, composition, resource limits, and error-code fidelity all work
# across the process boundary (the worker maps errors; the parent honors them).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
SUM=examples/summarize/target/wasm32-wasip1/release/summarize.wasm
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-iso.XXXXXX")"
run_dir_init isolation
LOG="$RUN_DIR/host.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { local rc=$?; [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# A miss names curl's exit code, status and elapsed time, so an empty body says whether the host refused (curl 7),
# timed out (28), dropped the connection (52/56) or answered empty.
body() {
  local d="$1" w="$2"; shift 2; local out rc g meta
  out="$(curl -gs -m 300 -w '\n%{http_code} %{time_total}' "$@")"; rc=$?; g="${out%$'\n'*}"; meta="${out##*$'\n'}"
  case "$g" in *"$w"*) ok "$d (got: $g)";; *) bad "$d — wanted *$w*, got '$g' (curl exit $rc, HTTP ${meta% *} after ${meta#* }s)";; esac
}
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
for g in demo word-count summarize; do
  build_guest component "$g" || { echo "$g build failed"; exit 2; }
done
build_guest sdk obj-probe-sdk || { echo "obj-probe-sdk build failed"; exit 2; }

say "Start host with process isolation (data dir $DATA)"
RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" \
  ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
grep -q 'per-request worker process' "$LOG" && ok "host enabled per-request worker isolation" || bad "isolation not enabled (see $LOG)"

say "Invocation + composition run in the worker subprocess"
code "upload docs:wordCount (function)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=docs:wordCount&kind=function&$WALL"
body "GET wordCount -> 3 (in worker)" "3" -X GET --data-binary 'alpha beta gamma' "$B/act/docs:wordCount"
code "upload docs:summarize (composes)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$SUM" "$B/act/modules?verb=docs:summarize&kind=action&calls=docs:wordCount&$WALL"
body "summarize composes wordCount (whole tree in worker)" "summary (3 words)" -X POST --data-binary 'alpha beta gamma' "$B/act/docs:summarize"

say "Hook names (#1092): the kind rule holds under process isolation"
code "onFoo as a function -> 400"        400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC"   "$B/act/modules?verb=hk1092:onFoo&kind=function&$WALL"
body "onFoo function refusal says action" "action" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=hk1092:onFoo&kind=function&$WALL"
code "onFoo as an action -> 201"         201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hk1092:onFoo&kind=action&$WALL"
code "online as a function -> 201"       201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC"   "$B/act/modules?verb=hk1092:online&kind=function&$WALL"
body "a misspelt kind is refused, naming the parameter" '"parameter":"kind"' -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hk1092:typo&kind=functoin&$WALL"
code "a misspelt kind -> 400"            400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hk1092:typo&kind=functoin&$WALL"
code "the misspelt-kind deploy left nothing" 404 "$B/act/hk1092:typo/meta"
code "control: a deployed verb has a meta" 200 "$B/act/hk1092:online/meta"
body "online runs in the worker"         "3" -X GET --data-binary 'alpha beta gamma' "$B/act/hk1092:online"
# ?input= reaches a function in the worker (query-input is a core token).
body "?input= feeds a function in the worker" "3" -X GET "$B/act/hk1092:online?input=alpha%20beta%20gamma"

say "restact-sdk object + event worlds run in the worker (obj-probe-sdk)"
OPS=examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm
code "upload ops/{id}:probe (SDK, object+event)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OPS" "$B/act/modules?verb=ops/{id}:probe&kind=action&event=allow&$WALL"
body "SDK set this (in worker)"            "ok"    -X POST --data-binary 'set greeting hello' "$B/act/ops/1:probe"
body "SDK get this persists across workers" "hello" -X POST --data-binary 'get greeting' "$B/act/ops/1:probe"
body "SDK get-at another object"           "hello" -X POST --data-binary 'getat ops/1 greeting' "$B/act/ops/2:probe"
body "SDK self path is the concrete one"   "ops/1"  -X POST --data-binary 'path' "$B/act/ops/1:probe"
body "SDK caller identity (anonymous)"     "true"  -X POST --data-binary 'anon' "$B/act/ops/1:probe"
code "SDK publish -> 200 (in worker)"      200     -X POST --data-binary 'publish ops/1 pinged {"sdk":1}' "$B/act/ops/1:probe"
body "worker publish reached the parent's replay ring (event name)" "event: pinged" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/act/ops/1"
body "worker publish reached the parent's replay ring (payload)"    '"verb":"ops/{id}:probe"},"sdk":1}' -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/act/ops/1"

say "Limits + error-code fidelity cross the process boundary"
code "memory bomb denied (507) via worker" 507 -X POST --data-binary 'grow 100' "$B/act/demo:run"
code "infinite loop (fuel 429) via worker"  429 -X POST --data-binary 'loop'     "$B/act/demo:run"
code "upload loopy:a"                        201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=loopy:a&kind=action&calls=loopy:a&$WALL"
body "cycle detected (508 code) via worker" "composition-cycle" -X POST --data-binary 'call loopy:a echo hi' "$B/act/loopy:a"

say "SEC-H2: per-tenant FUEL quota is enforced across the worker boundary"
# Restart (verbs persist in the durable store) with a tiny cumulative fuel cap.
# The worker must report the fuel its tree consumed back to the parent; with the
# old behavior (debit 0) the cap would never trip and the 2nd call would be 200.
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_QUOTA_FUEL=1 \
  ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
code "1st call under fuel cap=1 -> 200"             200 -X GET --data-binary 'alpha beta gamma' "$B/act/docs:wordCount"
code "worker-reported fuel debited; 2nd call -> 429" 429 -X GET --data-binary 'alpha beta gamma' "$B/act/docs:wordCount"

say "ADR-0119, ADR-0180: the parent alone writes the verified compile cache; workers fetch entries over the artifact channel"
# A fresh cache root, and a HOME whose wasmtime config tries to redirect wasmtime's own cache:
# the host must ignore it (D1) and use ONLY RESTACT_COMPILE_CACHE_DIR.
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
CCBASE="$(mktemp -d "${TMPDIR:-/tmp}/restact-cc.XXXXXX")"
CC="$CCBASE/cc"; FAKEHOME="$CCBASE/home"; WT="$CCBASE/wasmtime-redirect"
mkdir -p "$FAKEHOME/.config/wasmtime"
printf '[cache]\nenabled = true\ndirectory = "%s"\n' "$WT" >"$FAKEHOME/.config/wasmtime/config.toml"
CC_STARTS=0
cc_start() {
  # Each start truncates $LOG, so the previous host's log is kept beside it: a host that died after it was healthy
  # left its last lines there. The run directory is kept when the suite fails.
  if [ -s "$LOG" ]; then CC_STARTS=$((CC_STARTS + 1)); cp "$LOG" "$RUN_DIR/host.before-cc-start-$CC_STARTS.log"; fi
  HOME="$FAKEHOME" RESTACT_COMPILE_CACHE_DIR="$CC" RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  local t0 st ended=running gone=0; t0=$(mono_s)
  for _ in $(seq 1 3000); do
    curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0
    # Gone twice running (one failed ps is not proof): waiting longer tells nothing more.
    if test_host_running "$HOST"; then gone=0; else gone=$((gone + 1)); [ "$gone" -ge 2 ] && break; fi
    sleep 0.1
  done
  # A dead child stays a zombie (kill -0 still succeeds) until it is waited for; its status says how it ended.
  if ! test_host_running "$HOST"; then
    wait "$HOST"; st=$?
    if [ "$st" -gt 128 ]; then ended="ended with status $st: killed by SIG$(kill -l $((st - 128)) 2>/dev/null || echo "?") (or exited $st)"
    else ended="exited with code $st"; fi
  fi
  # Not a verdict by itself (the cells that follow fail), but the reason they fail.
  echo "  note: the host was not healthy $(($(mono_s) - t0))s after start ($ended); its log ends:"
  # The first panic or fatal line too: under RUST_BACKTRACE the tail can be all backtrace.
  { grep -m 3 -A 1 -E 'panicked at|fatal' "$LOG"; tail -n 8 "$LOG"; } | sed 's/^/    | /'
  # Which restactd processes exist and what they wait in, and who holds the data-dir lock or the cache: a boot that
  # exited ("is in use") reads differently from one stuck in a compile child. A non-dumpable pid hides its fds and
  # wchan, so RESTACT_PARENT_DUMPABLE=1 makes this complete.
  ps -eo pid,ppid,stat,etime,wchan:30,args 2>/dev/null \
    | awk -v h="$HOST" 'NR == 1 || $1 == h || $2 == h || k[$2] { k[$1] = ($1 == h || $2 == h || k[$2]); print }' | sed 's/^/    ps | /'
  command -v lsof >/dev/null 2>&1 && lsof +D "$DATA/locks" +D "$CC" 2>/dev/null | sed 's/^/    lsof | /'
  return 0
}
cc_entries() { find "$CC/v1" -name '*.cwasm' 2>/dev/null | sort; }
trap 'cleanup; rm -rf "$CCBASE"' EXIT
cc_start
JSV='function invoke(i){ return "cc:" + i; }'
code "upload a JavaScript verb (interpreted by the shared runner component)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$JSV" "$B/act/modules?verb=cc:js&kind=action&lang=text/javascript&$WALL"
body "JS verb invoked in a worker (1st, served from an entry the parent wrote)" "cc:one" -X POST --data-binary 'one' "$B/act/cc:js"
body "JS verb invoked in a worker (2nd)" "cc:two" -X POST --data-binary 'two' "$B/act/cc:js"
[ "$(file_mode "$CC")" = 700 ] && ok "cache root is mode 0700" || bad "cache root mode is $(file_mode "$CC" 2>/dev/null) (want 700)"
[ "$(file_mode "$CC/key" 2>/dev/null) $(file_size "$CC/key" 2>/dev/null)" = "600 32" ] && ok "default key is 0600, 32 bytes" || bad "default key is '$(file_mode "$CC/key" 2>/dev/null) $(file_size "$CC/key" 2>/dev/null)' (want '600 32')"
N="$(cc_entries | wc -l | tr -d ' ')"
[ "$N" -ge 1 ] && ok "compiled components were cached under RESTACT_COMPILE_CACHE_DIR ($N entries)" || bad "no *.cwasm under $CC/v1 (the cache is not host-owned yet)"
BADMODE="$(cc_entries | while read -r f; do [ "$(file_mode "$f")" = 600 ] || echo "$f"; done)"
[ -z "$BADMODE" ] && ok "every entry is mode 0600" || bad "entries with a loose mode: $BADMODE"
CC_KEY_SUM="$(sha256sum "$CC/key" 2>/dev/null | cut -d' ' -f1)"
[ -z "$(ls -A "$WT" 2>/dev/null)" ] && ok "wasmtime's config-file cache redirection has no effect" || bad "wasmtime wrote its own cache into $WT"
[ ! -e "$FAKEHOME/.cache/wasmtime" ] && ok "nothing in ~/.cache/wasmtime" || bad "wasmtime's per-user cache was used"

# A worker holds no cache root, so a miss it causes is the parent's to compile and store; the worker only receives the
# sealed entry. The JS runner is pinned in the parent's memory, so the cell uses an unpinned Wasm verb.
say "ADR-0180: a worker-driven cold miss is compiled and stored by the parent"
code "upload an unpinned Wasm verb" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=cc:wasm&kind=action&$WALL"
code "the Wasm verb runs in a worker (1st)" 200 -X POST --data-binary 'echo hi' "$B/act/cc:wasm"
WASM_ENTRY="$(find "$CC/v1" -name "$(sha256sum "$DEMO" | cut -d' ' -f1).cwasm" 2>/dev/null | head -1)"
[ -n "$WASM_ENTRY" ] && ok "the Wasm verb's entry is in the cache" || bad "no cache entry for the Wasm verb"
cc_ids() { find "$CC/v1" -name '*.cwasm' -printf '%p %i\n' 2>/dev/null | sort | grep -vF "${WASM_ENTRY:-/none} "; }
OTHERS_BEFORE="$(cc_ids)"
[ -n "$OTHERS_BEFORE" ] && ok "fixture: the runners' entries exist to compare ($(echo "$OTHERS_BEFORE" | wc -l | tr -d ' '))" || bad "fixture: no entry besides the Wasm verb's, so the untouched check below would prove nothing"
[ -n "$WASM_ENTRY" ] && rm -f "$WASM_ENTRY"
[ -z "$WASM_ENTRY" ] || [ ! -e "$WASM_ENTRY" ] && ok "fixture: only that entry was deleted under the running host" || bad "fixture: the entry is still there"
code "the Wasm verb answers after its entry vanished (a worker asked the parent)" 200 -X POST --data-binary 'echo hi' "$B/act/cc:wasm"
[ -n "$WASM_ENTRY" ] && [ -f "$WASM_ENTRY" ] && ok "the parent stored the entry the worker asked for" || bad "the entry did not come back after a worker-driven miss"
[ "$(file_mode "$WASM_ENTRY" 2>/dev/null)" = 600 ] && ok "the entry the parent stored is mode 0600" || bad "the stored entry's mode is '$(file_mode "$WASM_ENTRY" 2>/dev/null)' (want 600)"
OTHERS_AFTER="$(cc_ids)"
# Path and inode: a parent that rewrote an entry with the same bytes still replaces its inode.
[ "$OTHERS_BEFORE" = "$OTHERS_AFTER" ] && ok "the runners' entries are untouched (same paths and inodes)" || bad "other entries changed during the miss"
[ "$(sha256sum "$CC/key" | cut -d' ' -f1)" = "$CC_KEY_SUM" ] && ok "the key is unchanged by the miss" || bad "the cache key changed under a running host"

say "ADR-0119 D5: corrupt every entry; the worker still answers and the entries heal"
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
BEFORE="$(cc_entries | xargs sha256sum 2>/dev/null)"
for f in $(cc_entries); do printf 'garbage' | dd of="$f" bs=1 seek=40 conv=notrunc 2>/dev/null; done
CORRUPT="$(cc_entries | xargs sha256sum 2>/dev/null)"
WASM_CORRUPT="$(sha256sum "$WASM_ENTRY" 2>/dev/null | cut -d' ' -f1)"
[ "$BEFORE" != "$CORRUPT" ] && ok "fixture: every entry was altered" || bad "fixture: the corruption changed nothing"
cc_start
body "JS verb still correct over corrupt entries" "cc:three" -X POST --data-binary 'three' "$B/act/cc:js"
code "the Wasm verb still answers over its corrupt entry (the parent recompiles for the worker)" 200 -X POST --data-binary 'echo hi' "$B/act/cc:wasm"
[ -f "$WASM_ENTRY" ] && [ "$(sha256sum "$WASM_ENTRY" | cut -d' ' -f1)" != "$WASM_CORRUPT" ] && [ "$(file_mode "$WASM_ENTRY")" = 600 ] \
  && ok "the Wasm verb's corrupt entry was rewritten, mode 0600" || bad "the Wasm verb's corrupt entry was not healed"
grep -qiE 'compile cache.*(fail|reject|invalid|verif|mismatch)|(fail|reject|invalid|verif|mismatch).*compile cache' "$LOG" \
  && ok "the host logged a warning about a failed cache check" || bad "no 'compile cache' check-failure warning in $LOG"
AFTER="$(cc_entries | xargs sha256sum 2>/dev/null)"
[ "$AFTER" != "$CORRUPT" ] && ok "corrupt entries were overwritten" || bad "corrupt entries were left in place"
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
cc_start
body "after healing, a restart serves from the cache" "cc:four" -X POST --data-binary 'four' "$B/act/cc:js"
HEALED="$(cc_entries | xargs sha256sum 2>/dev/null)"
[ "$HEALED" = "$AFTER" ] && ok "healed entries are stable across a restart (hits do not rewrite)" || bad "entries changed again on a clean restart"
grep -qiE 'compile cache.*(fail|reject|invalid|verif|mismatch)' "$LOG" && bad "a clean restart still warned about the cache" || ok "no warning once the entries verify"

say "isolated call cost does not grow with the number of deployed verbs (restact#571)"
# Compared against this host's own baseline, so absolute machine speed and load cancel out.
# Latency alternates between two modes, so each side is the MIN of 5 samples; every sampled
# call must also return 200.
BADF="$(mktemp "${TMPDIR:-/tmp}/isolation-test.XXXXXX")"  # call_ms runs in a subshell, so a failure is recorded in a file
call_ms() {
  local out c t
  # curl's time_total is monotonic, so a wall-clock step cannot skew the sample.
  out=$(curl -gs -o /dev/null -w '%{http_code} %{time_total}' -X POST --data-binary 'x' "$B/act/cc:js"); c=${out%% *}; t=${out#* }
  [ "$c" = 200 ] || echo "$c" >> "$BADF"
  awk -v t="$t" 'BEGIN{printf "%d\n", t*1000}'
}
min5() { local m="" v; for _ in 1 2 3 4 5; do v=$(call_ms); { [ -z "$m" ] || [ "$v" -lt "$m" ]; } && m=$v; done; echo "$m"; }
call_ms >/dev/null  # one call before the baseline
BASE="$(min5)"
for i in $(seq 1 60); do
  c=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: text/javascript' --data-binary "function invoke(i){ return \"v$i\"; }" "$B/act/modules?verb=many:v$i&kind=action&lang=text/javascript&$WALL")
  [ "$c" = 201 ] || bad "setup: deploy of many:v$i answered $c, want 201"
done
code "the 60th extra script verb is deployed" 200 -X POST --data-binary 'x' "$B/act/many:v60"
MANY="$(min5)"
[ ! -s "$BADF" ] && ok "every sampled call returned 200" || bad "a sampled call did not return 200"
rm -f "$BADF"
[ "$MANY" -le $(( BASE * 2 + 100 )) ] && ok "call with 60 more verbs deployed ${MANY}ms vs ${BASE}ms before (within 2x)" \
  || bad "call with 60 more verbs deployed took ${MANY}ms vs ${BASE}ms before: cost grows with deployed verbs"

# ADR-0172, ADR-0180: the cache directory holds at most RESTACT_COMPILE_CACHE_MAX_BYTES while the host runs. The parent
# alone writes and evicts, also when per-request workers cause the misses. Runs once in-process and once isolated.
say "ADR-0172: the disk compile cache stays under its cap, in-process and under process isolation"
BBBASE="$(mktemp -d "${TMPDIR:-/tmp}/restact-bound.XXXXXX")"
trap 'cleanup; rm -rf "$CCBASE" "$BBBASE"' EXIT
bb_entries() { find "$BBCC/v1" -name '*.cwasm' 2>/dev/null | sort; }
# The directory's size the way the bound counts it: every entry rounded up to a whole 4 KiB block.
bb_sum() { find "$BBCC/v1" -name '*.cwasm' -printf '%s\n' 2>/dev/null | awk '{ s += int(($1 + 4095) / 4096) * 4096 } END { print s + 0 }'; }
bb_start() { # MODE [CAP [CPU_SECONDS]]
  # The cap boot sets a 5 s CPU limit: a lazy compile's priority slot wait is 2 x CPU + 1 s = 11 s, so the storm's
  # serialised compiles queue inside that wait instead of answering 503. The measuring boot keeps the default
  # limit, so a slow node cannot refuse a runner it compiles there.
  local -a e=(RESTACT_COMPILE_CACHE_DIR="$BBCC" RESTACT_DATA_DIR="$BBDATA" RESTACT_SEED_DIRS=)
  [ "$1" = process ] && e+=(RESTACT_ISOLATION=process)
  [ -n "${2:-}" ] && e+=(RESTACT_COMPILE_CACHE_MAX_BYTES="$2")
  [ -n "${3:-}" ] && e+=(RESTACT_COMPILE_CPU_SECONDS="$3")
  env "${e[@]}" ./target/debug/restactd >"$BBLOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
}
bb_stop() { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; }
# A unique trailing custom section makes each upload new bytes, so each deploy is a real compile.
bb_variant() { # N -> a copy of the demo component with a distinct trailing custom section
  local f="$BBBASE/variant-$1.wasm"
  cp "$DEMO" "$f"
  python3 -c 'import sys;n=sys.argv[1].encode();name=b"bound";body=bytes([len(name)])+name+n;sys.stdout.buffer.write(bytes([0,len(body)])+body)' "$1-$MODE" >>"$f"
  echo "$f"
}
# The earlier sections leave their host up on this port.
[ -n "$HOST" ] && bb_stop
for MODE in inproc process; do
  BBCC="$BBBASE/$MODE/cc"; BBDATA="$BBBASE/$MODE/data"; BBLOG="$RUN_DIR/bound-$MODE.log"
  mkdir -p "$BBDATA"
  say "  $MODE: boot with a fresh cache, record the runners' entries"
  bb_start "$MODE" 1073741824 # a roomy cap, so the measuring boot is not itself refused
  RUNNERS="$(bb_entries)"
  RUNNER_BYTES="$(bb_sum)"
  [ -n "$RUNNERS" ] && ok "$MODE: the runners' entries were written at boot ($(echo "$RUNNERS" | wc -l | tr -d ' ') entries, $RUNNER_BYTES bytes)" \
    || bad "$MODE: no entry after boot: the runner registration did not reach the cache"
  code "$MODE: deploy the measuring variant" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$(bb_variant 0)" "$B/act/modules?verb=bb:v0&kind=action&$WALL"
  VARIANT_FILE="$(comm -13 <(echo "$RUNNERS") <(bb_entries) | head -1)"
  [ -n "$VARIANT_FILE" ] && VARIANT_BYTES="$(( ( $(file_size "$VARIANT_FILE") + 4095 ) / 4096 * 4096 ))" || VARIANT_BYTES=0
  [ "$VARIANT_BYTES" -gt 0 ] && ok "$MODE: the variant's entry measures $VARIANT_BYTES bytes" || bad "$MODE: the variant wrote no entry"
  bb_stop

  CAP=$(( RUNNER_BYTES + 4 * VARIANT_BYTES ))
  say "  $MODE: restart under a cap of $CAP bytes (the runners plus four variants) and deploy twelve more"
  bb_start "$MODE" "$CAP" 5
  OVER=; GONE=; BADCODE=
  for i in $(seq 1 12); do
    c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/wasm' --data-binary @"$(bb_variant "$i")" "$B/act/modules?verb=bb:v$i&kind=action&$WALL")"
    [ "$c" = 201 ] || BADCODE="$BADCODE v$i:$c"
    [ "$(bb_sum)" -le "$CAP" ] || OVER="$OVER v$i:$(bb_sum)"
    for r in $RUNNERS; do [ -f "$r" ] || GONE="$GONE ${r##*/}"; done
  done
  [ -z "$BADCODE" ] && ok "$MODE: every deploy answered 201" || bad "$MODE: deploys that did not answer 201:$BADCODE"
  [ -z "$OVER" ] && ok "$MODE: the directory never passed the $CAP-byte cap during the deploys" || bad "$MODE: over the $CAP-byte cap after:$OVER"
  [ -z "$GONE" ] && ok "$MODE: the runners' entries were never evicted" || bad "$MODE: runner entries evicted:$GONE"

  say "  $MODE: invoke every variant (evicted ones are recompiled)"
  BADCODE=; OVER=
  for i in $(seq 0 12); do
    c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary 'echo hi' "$B/act/bb:v$i")"
    [ "$c" = 200 ] || BADCODE="$BADCODE v$i:$c"
    [ "$(bb_sum)" -le "$CAP" ] || OVER="$OVER v$i:$(bb_sum)"
  done
  [ -z "$BADCODE" ] && ok "$MODE: all thirteen variants answer 200" || bad "$MODE: variants that did not answer 200:$BADCODE"
  [ -z "$OVER" ] && ok "$MODE: the directory stayed under the cap while they ran" || bad "$MODE: over the $CAP-byte cap after:$OVER"

  # A storm of concurrent first uses, process mode only (in-process every variant is already in memory, so it has no
  # misses): each request is a worker asking the parent for an evicted entry, so the parent serialises the stores and
  # evictions and the directory never passes the cap.
  if [ "$MODE" = process ]; then
    say "  $MODE: a concurrent miss storm over the thirteen variants"
    STORM_BEFORE="$(find "$BBCC/v1" -name '*.cwasm' -printf '%p %i\n' 2>/dev/null | sort)"
    : >"$RUN_DIR/storm-$MODE.codes"
    STORM_T0=$(mono_s)
    SPIDS=()
    for _ in 1 2 3; do
      for i in $(seq 0 12); do
        ( curl -gs -m 120 -o /dev/null -w '%{http_code}\n' -X POST --data-binary 'echo hi' "$B/act/bb:v$i" >>"$RUN_DIR/storm-$MODE.codes" ) & SPIDS+=($!)
      done
    done
    OVER=; GONE=
    for _ in $(seq 1 3000); do
      alive=0; for p in "${SPIDS[@]}"; do kill -0 "$p" 2>/dev/null && alive=1; done
      [ "$alive" = 1 ] || break
      [ "$(bb_sum)" -le "$CAP" ] || OVER="$OVER $(bb_sum)"
      sleep 0.05
    done
    wait "${SPIDS[@]}"
    echo "  note: $MODE: the storm took $(($(mono_s) - STORM_T0)) s"
    BADCODE="$(grep -vcx 200 "$RUN_DIR/storm-$MODE.codes")"
    [ "$(wc -l <"$RUN_DIR/storm-$MODE.codes" | tr -d ' ')" = 39 ] && [ "$BADCODE" = 0 ] && ok "$MODE: all 39 concurrent calls answer 200" || bad "$MODE: storm answers: $(sort "$RUN_DIR/storm-$MODE.codes" | uniq -c | tr '\n' ' ')"
    [ -z "$OVER" ] && ok "$MODE: the directory stayed under the cap during the storm" || bad "$MODE: over the $CAP-byte cap during the storm:$OVER"
    [ "$STORM_BEFORE" != "$(find "$BBCC/v1" -name '*.cwasm' -printf '%p %i\n' 2>/dev/null | sort)" ] && ok "$MODE: the storm caused misses (entries were rewritten)" || bad "$MODE: no entry changed during the storm, so it had no misses"
    for r in $RUNNERS; do [ -f "$r" ] || GONE="$GONE ${r##*/}"; done
    [ -z "$GONE" ] && ok "$MODE: the runners' entries survived the storm" || bad "$MODE: runner entries evicted by the storm:$GONE"
  fi
  bb_stop
  grep -qE 'least recently used.*RESTACT_COMPILE_CACHE_MAX_BYTES' "$BBLOG" \
    && ok "$MODE: the log names the eviction and the variable" || bad "$MODE: no eviction line naming RESTACT_COMPILE_CACHE_MAX_BYTES in $BBLOG"
  LEFT="$(find "$BBCC/v1" -path '*/inflight/*' -type f 2>/dev/null | wc -l | tr -d ' ')"
  [ "$LEFT" = 0 ] && ok "$MODE: nothing is left in flight" || bad "$MODE: $LEFT files left in an inflight directory"
done

# A script runner whose registration is refused at boot stays registered from the store, with no compiled instance, so
# the bootstrap's example deploys reach the lazy compile on the boot path. That path must refuse or deploy, not die.
say "compile cache: a boot whose runner registration hits the compile CPU limit still starts and seeds the examples"
XSBASE="$(mktemp -d "${TMPDIR:-/tmp}/restact-xs.XXXXXX")"
trap 'cleanup; rm -rf "$CCBASE" "$BBBASE" "$XSBASE"' EXIT
XSDATA="$XSBASE/data"; mkdir -p "$XSDATA"
XSLOG="$RUN_DIR/boot-lazy.log"
PYRUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
xs_start() { # CACHE_DIR [CPU_SECONDS]
  local -a e=(RESTACT_COMPILE_CACHE_DIR="$1" RESTACT_DATA_DIR="$XSDATA" RESTACT_ISOLATION=process)
  [ -n "${2:-}" ] && e+=(RESTACT_COMPILE_CPU_SECONDS="$2")
  env "${e[@]}" ./target/debug/restactd >"$XSLOG" 2>&1 &
  HOST=$!
  XS_UP=0
  for _ in $(seq 1 3000); do
    curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && { XS_UP=1; break; }
    test_host_running "$HOST" || break
    sleep 0.1
  done
}
xs_stop() { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; }
[ -n "$HOST" ] && xs_stop
[ -f "$PYRUNNER" ] && ok "fixture: the Python runner is built" || bad "fixture: $PYRUNNER is missing (scripts/build-py-runner.sh), so the section cannot seed a stored runner"

# A raised limit, so a loaded node cannot fail the seeding boot the way the next boot is made to fail.
xs_start "$XSBASE/cc-seed" 120
[ "$XS_UP" = 1 ] && ok "seeding boot is healthy at a raised compile limit" || bad "seeding boot is not healthy (log: $XSLOG)"
grep -q '^seed: .*/examples: verbs .*hello-py:greet' "$XSLOG" && ok "seeding boot: the Python examples are deployed" || bad "seeding boot: no seed summary line naming the Python examples"
xs_stop
cp "$XSLOG" "$RUN_DIR/boot-lazy-seed.log"

# An empty cache and a 1 s limit: the runners cannot be compiled again, so the stored runners stay, and the example deploys need a compile.
xs_start "$XSBASE/cc-empty" 1
[ "$XS_UP" = 1 ] && ok "the host starts with an empty compile cache and a 1 s compile CPU limit" || bad "the host did not become healthy (log: $XSLOG)"
! grep -q 'panicked' "$XSLOG" && ok "the boot log has no panic" || { bad "the boot panicked: $(grep -m1 -A1 panicked "$XSLOG" | tr '\n' ' ')"; }
# Without these the cells below pass on a host that never reached the lazy compile.
# Under load the wall-clock backstop can stop the child before the CPU limit does; either leaves the runner unregistered.
grep -qE 'hit the compile CPU limit|stopped at the compile wall-clock limit' "$XSLOG" && ok "fixture: a runner's registration hit the 1 s compile limit" || bad "fixture: no runner hit a compile limit, so the lazy path was not reached"
grep -q 'origin=lazy' "$XSLOG" && ok "fixture: a lazy compile was attempted and refused" || bad "fixture: no 'origin=lazy' refusal, so the lazy path was not reached"
grep -q 'stored runner kept' "$XSLOG" && ok "fixture: a stored runner was kept" || bad "fixture: no 'stored runner kept' line"
xs_seeded() { # ROUTE: deployed (the examples summary line) or named in a seed warning
  grep '^seed: .*/examples: verbs ' "$XSLOG" | grep -qF "$1" || grep '^warning: seed: ' "$XSLOG" | grep -qF "($1)"
}
for ROUTE in 'hello-py:greet' 'whoami-py:me' 'counters-py/{id}:increment'; do
  xs_seeded "$ROUTE" && ok "Python example $ROUTE deployed or is named in a warning" || bad "Python example $ROUTE is neither deployed nor named in a warning"
done
for ROUTE in 'hello:greet' 'whoami:me' 'counters/{id}:increment'; do
  xs_seeded "$ROUTE" && ok "JavaScript example $ROUTE deployed or is named in a warning" || bad "JavaScript example $ROUTE is neither deployed nor named in a warning"
done
code "the host serves after the degraded boot" 200 -X GET "$B/act"
xs_stop

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
