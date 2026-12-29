#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The deploy path compiles an uploaded component in a child process under a memory ceiling and a CPU limit,
# through a scheduler: slots are leases that outlive the request, each principal queues on its own, a refusal
# that ran no compile is free, a cache hit is never queued, and a probe failure refuses boot.
#
# Rows, each on the in-process and the process-isolation backend unless noted:
#   host A      lowered limits (384 MiB, 10 s): every shape from scripts/fixtures/compile_ceiling_shapes.py answers
#               201 or a 400 naming the limit, leaves no child and no cache entry when refused, and the host's own
#               peak memory shows it held no compile's memory
#   cpu         2 s of CPU and 4096 MiB, more memory than the shape's whole compile needs: the slow shape answers 400 naming
#               the CPU limit and its value, and leaves no child and no cache entry
#   host B      the defaults: both runners register, the demo and a JS verb deploy, the boot line names the limits
#   ceiling     a deploy charged over the loaded-component ceiling is 400 invalid-component with D8's detail and no
#               cache entry and one host-log line naming the reason, digest prefix, charge and ceiling (never the
#               verb), which neither the 201 nor a repeat refusal adds to; one charged 2 MiB under it deploys 201
#               (padded demo, both backends)
#   loaded      at the floor bound (RESTACT_LOADED_COMPONENTS_MAX_BYTES=134217728) three shapes each charged under the
#               ceiling, called in rotation three times: every call 200, no busy 503, and in-process the debug log shows
#               the eviction lines (ADR-0168 D8, B4); under isolation each worker loads one
#   deadline    a 504 at the request deadline leaves no child
#   queue       per-principal queues, the open host's shared queue, a refused deploy answered from memory, the charge,
#               contention being free, abandoned requests, and cache hits that never stall the host
#   property    code replace and rollback of a Wasm verb wait for a compile slot like a deploy (the write is still pending
#               while another principal's compile holds it, and only one child runs), a policy write on a cached verb
#               takes no slot, and an abandoned write leaves no child
#               twelve code replaces from one principal queue, 429 and never run past the concurrency; policy writes and
#               a rollback with the cache off wait without holding the verb key (in-process only: isolation needs the cache)
#   reset       POST /admin/reset takes a priority slot before it wipes: it answers only after the running compile
#               ends, never runs a compile beside it, wipes nothing while it waits, and brings the runners back; at the
#               defaults (cache off, examples on, in-process only) it answers 200 and every built-in answers, also under a
#               100 ms RESTACT_SOURCE_VALIDATE_WALL_MS (the examples are trusted, the window guards uploads); the request
#               timeout does not cut it; with no slot in one backstop it answers 503 and changes nothing
#   charge      the charge and contention rows again on PostgreSQL, where the debit is a database write. Only
#               RESTACT_DATABASE_URL names the database, and only this leg passes it to a host; scripts/postgres-test.sh
#               runs the leg alone (RESTACT_COMPILE_CEILING_PG_ONLY=1) on a binary built with `--features postgres`
#   probe       once: a failed probe refuses boot; the override boots only for the two platform checks, and never past a
#               broken probe (a success the child cannot prove it made)
#   isolation   once: RESTACT_ISOLATION=process with the compile cache off refuses boot
#   lazy        a stored component's first use compiles in the child (in-process only): over the ceiling it answers 500
#               with the stored-component detail and a second use spawns nothing; a cached verb answers while another
#               sha's first use is parked in its hand-off
#   isolation compile  (process backend only; a PostgreSQL leg too) a worker's first use of a stored component whose cache
#               entry is gone is compiled by the PARENT, in a compile child that is the parent's child (no worker has a
#               child), while a slot file under the cache root's slots/<instance>/ is locked by the parent, and the entry
#               comes back; four workers asking for the same cold component cause one compile; a boot removes a dead
#               host's slot directories and leaves a live or a fresh one's
#   isolation busy  a cold component that finds the only compile slot taken answers 503 with Retry-After under isolation
#   isolation 500  a stored component that breaches a lowered ceiling answers 500 with the stored-component detail under
#               isolation, the parent remembers the refusal, and a second use spawns no compile child
#   core dumps  no core file, no coredumpctl entry, and a compile child that is not dumpable (its /proc/<pid>/environ is root's)
# The probe rows use RESTACT_TEST_COMPILE_PROBE_FAIL, the hit row RESTACT_TEST_COMPILE_HIT_PAUSE_DIR and the refused-reset
# row RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR, which only a debug binary has. Fixture shapes and the figures they come from: the header of the generator.
set -u
# Only the PostgreSQL leg may reach the database: every other host runs on its own store.
PG_URL="${RESTACT_DATABASE_URL:-}"; unset RESTACT_DATABASE_URL
PG_ONLY="${RESTACT_COMPILE_CEILING_PG_ONLY:-}"
# RESTACT_COMPILE_CEILING_ROWS="property reset" runs only the named rows (default: all of them); `probe` is the run-once boot probe row.
ROWS="${RESTACT_COMPILE_CEILING_ROWS:-}"
want() { [ -z "$ROWS" ] || case " $ROWS " in *" $1 "*) return 0;; *) return 1;; esac; }
# RESTACT_COMPILE_CEILING_BACKENDS="inproc" or "process" runs one backend's rows (default both), so CI can run the suite as
# two lane entries; the run-once probe and isolation rows go with process, the PostgreSQL leg with inproc.
BACKENDS="${RESTACT_COMPILE_CEILING_BACKENDS:-inproc process}"
n_backends=0; for b in $BACKENDS; do n_backends=$((n_backends+1)); done
[ "$n_backends" -gt 0 ] || { echo "RESTACT_COMPILE_CEILING_BACKENDS names no backend (want inproc and/or process)"; exit 2; }
for b in $BACKENDS; do case "$b" in inproc|process) ;; *) echo "RESTACT_COMPILE_CEILING_BACKENDS: unknown backend '$b' (want inproc and/or process)"; exit 2;; esac; done
backend() { case " $BACKENDS " in *" $1 "*) return 0;; *) return 1;; esac; }
[ -n "$PG_ONLY" ] && ! backend inproc && { echo "RESTACT_COMPILE_CEILING_PG_ONLY runs with the inproc backend; RESTACT_COMPILE_CEILING_BACKENDS leaves it out"; exit 2; }

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

run_dir_init compile-ceiling
LOG="$RUN_DIR/host.log"
BIN="$ROOT/target/debug/restactd"
GEN="$ROOT/scripts/fixtures/compile_ceiling_shapes.py"
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
ALT=examples/render-html/target/wasm32-wasip1/release/render_html.wasm
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
SECRET="test-secret-$$-padding-to-32-bytes"
B=localhost:$RESTACT_TEST_PORT
WASMH='Content-Type: application/wasm'
FX="$RUN_DIR/fx"; mkdir -p "$FX" "$RUN_DIR/cwd"
PASS=0; FAIL=0; HOST=; SEQ=0

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
charge_lines() { grep -cE "$1" "$LOG"; } # charge_lines PATTERN: how many host-log lines match
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; }; test_host_kill_port; return 0; }
# The run dir holds several hundred MB of caches, so it goes on every exit path; a failure prints the host log's tail first.
cleanup() { local rc=$?; stop_host; [ "$rc" -ne 0 ] && [ -f "$LOG" ] && { echo "last host log lines:" >&2; tail -20 "$LOG" >&2; }; run_dir_finish 0; }
trap cleanup EXIT
for t in python3 curl openssl; do command -v $t >/dev/null 2>&1 || { echo "this test needs $t"; exit 2; }; done
for f in "$DEMO" "$ALT" "$JS_RUNNER"; do
  [ -n "$PG_ONLY" ] && [ "$f" != "$DEMO" ] && continue  # the PG leg's isolation row deploys only the demo
  [ -f "$f" ] || { echo "this test needs $f; run scripts/build-examples.sh and scripts/build-js-runner.sh"; exit 2; }
done
[ -x "$BIN" ] || { echo "this test needs $BIN (cargo build -p restactd)"; exit 2; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

shape() { # shape <name> <seed> -> path of a fresh fixture file
  local out="$FX/$1.$2.wasm"
  [ -f "$out" ] || python3 -I "$GEN" "$1" "$out" "$2" || { echo "fixture generator failed for $1" >&2; exit 2; }
  printf '%s' "$out"
}

# start_host <data-tag> [KEY=VAL ...]: a host with its own data and cache dirs, cwd $RUN_DIR/cwd; the auth
# secret and the backend come from the globals AUTH (1 = HS256) and ISO (process or empty).
start_host() {
  shift
  stop_host
  # REUSE=1 restarts over the previous host's data and cache directories.
  if [ "${REUSE:-0}" != 1 ]; then SEQ=$((SEQ+1)); DATA="$RUN_DIR/data$SEQ"; CACHE="$RUN_DIR/cache$SEQ"; mkdir -p "$DATA"; fi
  local a=(); [ "${AUTH:-0}" = 1 ] && a=(RESTACT_JWT_SECRET="$SECRET")
  local i=(); [ -n "${ISO:-}" ] && i=(RESTACT_ISOLATION=process)
  local rt=() f2
  for f2 in "RESTACT_JS_RUNNER_WASM=$JS_RUNNER" "RESTACT_PY_RUNNER_WASM=$PY_RUNNER"; do
    [ -f "$ROOT/${f2#*=}" ] && rt+=("${f2%%=*}=$ROOT/${f2#*=}")
  done
  local db=(); [ "${PGLEG:-}" = 1 ] && db=(RESTACT_DATABASE_URL="$PG_URL")
  ( cd "$RUN_DIR/cwd" && exec env RESTACT_DATA_DIR="$DATA" RESTACT_COMPILE_CACHE_DIR="$CACHE" "${rt[@]}" RESTACT_SEED_DIRS= RESTACT_OBJECT_BINDING=implicit \
      RESTACT_MAX_WASM_INFLIGHT=64 "${a[@]}" "${i[@]}" "${db[@]}" "$@" "$BIN" ) >"$LOG" 2>&1 &
  HOST=$!
  local n
  for n in $(seq 1 600); do
    kill -0 "$HOST" 2>/dev/null || { HOST=; return 1; }
    curl -s -o /dev/null "$B/healthz" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# dep <file> <verb> [subject] [max-time]: POST the file; prints "<status> <seconds>", headers to $RUN_DIR/h.<verb>.
dep() {
  local file="$1" verb="$2" who="${3:-}" mt="${4:-120}" auth=()
  [ -n "$who" ] && auth=(-H "Authorization: Bearer $(mint "$who")")
  curl -gs -o "$RUN_DIR/b.$verb" -D "$RUN_DIR/h.$verb" -w '%{http_code} %{time_total}' --max-time "$mt" "${auth[@]}" -H "$WASMH" \
    --data-binary "@$file" "$B/act/modules?verb=$verb&kind=action&wall_ms=30000"
}
st() { printf '%s' "${1%% *}"; }
# answers <prefix> <name>...: each "<status> <seconds>" kept in $RUN_DIR/<prefix><name>, on one line, so a bad count names them.
answers() { local p="$1" n out=""; shift; for n in "$@"; do out="$out $n=$(2>/dev/null <"$RUN_DIR/$p$n" tr ' ' /)"; done; printf '%s' "${out# }"; }
body() { cat "$RUN_DIR/b.$1" 2>/dev/null; }
hdr() { tr -d '\r' <"$RUN_DIR/h.$1" 2>/dev/null; }

children() { pgrep -P "$HOST" 2>/dev/null | wc -l; }
cwasm_count() { find "$CACHE" -name '*.cwasm' 2>/dev/null | wc -l; }
entry_of() { # entry_of <file>: the cache entry for exactly these bytes, if any
  find "$CACHE" -name "$(sha256sum "$1" | cut -d' ' -f1).cwasm" 2>/dev/null | head -1
}
vmhwm_kib() { awk '/^VmHWM:/ {print $2}' "/proc/$HOST/status"; }
no_child_within() { # no_child_within <seconds>
  local end=$(( $(mono_s) + $1 ))
  while [ "$(children)" -gt 0 ] && [ "$(mono_s)" -lt "$end" ]; do sleep 0.1; done
  [ "$(children)" -eq 0 ]
}
# sample_children <file>: background sampler of the host's child count every 50 ms; writes the peak to <file>.
sample_children() {
  ( peak=0; while kill -0 "$HOST" 2>/dev/null && [ ! -e "$1.stop" ]; do
      n=$(pgrep -P "$HOST" 2>/dev/null | wc -l); [ "$n" -gt "$peak" ] && peak=$n; echo "$peak" >"$1"; sleep 0.05; done ) &
  SAMPLER=$!
}
stop_sampler() { touch "$1.stop"; wait "$SAMPLER" 2>/dev/null; rm -f "$1.stop"; }
line_has() { grep -qiE "$1" "$LOG"; }
no_core() { # no_core <label>: no core file under the host's cwd or data dir
  if find "$RUN_DIR/cwd" "$DATA" -name 'core*' -type f 2>/dev/null | grep -q .; then bad "$1 — a core file was written"; else ok "$1 — no core file in the working or data directory"; fi
}

COREDUMPS_BEFORE=0
command -v coredumpctl >/dev/null 2>&1 && COREDUMPS_BEFORE=$(coredumpctl list --no-pager 2>/dev/null | grep -c restactd)

# ----------------------------------------------------------------------------------------- host A
host_a() {
  say "host A${ISO:+ (isolation)}: lowered limits"
  AUTH=0
  start_host a RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 || { bad "host A did not boot"; tail -5 "$LOG"; return; }
  local mem=0 hwm0 entry_max=0 s r f t
  hwm0=$(vmhwm_kib)
  for s in img_100x1 tbl_100x1 live_16k_64k plive_12; do
    f=$(shape "$s" 1)
    r=$(dep "$f" "a${s//_/}:run"); t=${r#* }
    local bd; bd=$(body "a${s//_/}:run")
    if [ "$(st "$r")" = 201 ]; then
      ok "$s accepted (201 in ${t}s)"
      local e; e=$(entry_of "$f"); [ -n "$e" ] && { local sz; sz=$(stat -c %s "$e"); [ "$sz" -gt "$entry_max" ] && entry_max=$sz; }
    elif [ "$(st "$r")" = 400 ]; then
      # The fixtures export no verb, so a component that compiles in budget is refused 400 for its world.
      case "$bd" in
        *RESTACT_COMPILE_MAX_MEMORY_MB*) mem=$((mem+1)); ok "$s refused 400 for memory (${t}s)"
          [ -z "$(entry_of "$f")" ] && ok "$s refused for memory: no cache entry" || bad "$s refused for memory but a cache entry exists";;
        *RESTACT_COMPILE_CPU_SECONDS*) ok "$s refused 400 for CPU (${t}s)"
          [ -z "$(entry_of "$f")" ] && ok "$s refused for CPU: no cache entry" || bad "$s refused for CPU but a cache entry exists";;
        *"pooling allocator"*) ok "$s was refused on its shape (${t}s)"
          [ -z "$(entry_of "$f")" ] && ok "$s refused on its shape: no cache entry" || bad "$s refused on its shape but its artifact is in the cache";;
        *"verb world"*) ok "$s compiled in budget and was refused on its shape (${t}s)";;
        *) bad "$s refused 400 for an unexpected reason: $bd";;
      esac
    else
      bad "$s answered $(st "$r"), not 201 or 400: $bd"
    fi
    # Wall time runs past CPU time on a busy box; the host's bound is the 21 s backstop (ADR-0164 D3), refused by the status check above.
    awk -v t="$t" 'BEGIN{exit !(t<20)}' && ok "$s answered within 20 s" || bad "$s took ${t}s"
    no_child_within 2 && ok "$s: no compile child left" || bad "$s: a compile child is still running"
  done
  [ "$mem" -ge 1 ] && ok "at least one memory refusal ($mem)" || bad "no shape was refused for memory"
  local hwm1 grew; hwm1=$(vmhwm_kib); grew=$(( hwm1 - hwm0 ))
  [ "$grew" -lt $(( 150*1024 + 2*entry_max/1024 )) ] && ok "host VmHWM grew ${grew} KiB: the parent held no compile's memory (P4)" || bad "host VmHWM grew ${grew} KiB, past 150 MiB + 2 x $((entry_max/1024)) KiB"
  line_has 'compile ceiling: memory=384 MiB \(enforced\)' && ok "boot line names the lowered ceiling" || bad "no boot line 'compile ceiling: memory=384 MiB (enforced)'"
  no_core "host A"
  HITFILE=$DEMO
}

# -------------------------------------------------------------------------------------------- cpu
# Only the CPU limit is in reach: live_16k_64k peaks near 1.2 GiB of the 4096 and needs about 50 s of CPU.
cpu_row() {
  say "cpu${ISO:+ (isolation)}: a compile past the CPU limit is refused for CPU"
  AUTH=0
  start_host cpu RESTACT_COMPILE_MAX_MEMORY_MB=4096 RESTACT_COMPILE_CPU_SECONDS=2 || { bad "cpu host did not boot"; tail -5 "$LOG"; return; }
  line_has 'compile ceiling: memory=4096 MiB \(enforced\) cpu=2 s' && ok "boot line names both limits" || bad "no boot line 'compile ceiling: memory=4096 MiB (enforced) cpu=2 s'"
  local f r i; f=$(shape live_16k_64k 6)
  # 503 is a busy box, usually the wall-clock stop at 5 s with less than 2 s of CPU used, so ask again.
  for i in 1 2 3 4 5; do r=$(dep "$f" cpu:run); [ "$(st "$r")" = 503 ] || break; sleep 2; done
  [ "$(st "$r")" = 400 ] && body cpu:run | grep -qF 'more CPU time than this host allows (RESTACT_COMPILE_CPU_SECONDS = 2)' \
    && ok "live_16k_64k refused 400 for CPU, naming the limit (${r#* }s, attempt $i)" || bad "live_16k_64k was not refused for CPU: $r $(body cpu:run)"
  [ -z "$(entry_of "$f")" ] && ok "live_16k_64k refused for CPU: no cache entry" || bad "live_16k_64k refused for CPU but a cache entry exists"
  no_child_within 2 && ok "live_16k_64k: no compile child left" || bad "live_16k_64k: a compile child is still running"
  no_core "cpu"
}

# ----------------------------------------------------------------------------------------- host B
host_b() {
  say "host B${ISO:+ (isolation)}: defaults"
  AUTH=0
  start_host b || { bad "host B did not boot"; tail -5 "$LOG"; return; }
  line_has 'compile ceiling: memory=1024 MiB \(enforced\) cpu=30 s concurrency=1' && ok "boot line names the default limits" || bad "no boot line for the defaults"
  line_has 'oom_score_adj=applied' && ok "boot line: oom_score_adj=applied" || bad "boot line lacks oom_score_adj=applied"
  curl -s "$B/.well-known/restact" | grep -q 'text/javascript' && ok "the JS runner registered at the defaults" || bad "the JS runner did not register"
  [ -f "$PY_RUNNER" ] && { curl -s "$B/.well-known/restact" | grep -q 'text/x-python' && ok "the Python runner registered at the defaults" || bad "the Python runner did not register"; }
  [ "$(st "$(dep "$DEMO" hb:demo)")" = 201 ] && ok "the demo deploys 201 under the defaults" || bad "the demo did not deploy: $(body hb:demo)"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' -H 'Content-Type: text/javascript' --data-binary 'export default () => 1' "$B/act/modules?verb=hb:js&kind=action&lang=text/javascript")" = 201 ] && ok "a JS verb deploys 201" || bad "a JS verb did not deploy"
  no_core "host B"
}

# ------------------------------------------------------------------------------- the charge ceiling
# A deploy whose loaded-component charge exceeds the ceiling is a 400 invalid-component with the fixed detail and
# no cache entry; the same verb padded under it deploys 201. The pair is the demo component plus an unused
# core module of 32,000 (charged 2 MiB under the ceiling) or 33,000 (2 MiB over) distinct 16-parameter types.
ceiling_row() {
  say "ceiling${ISO:+ (isolation)}: a component charged over the loaded-component ceiling is refused"
  AUTH=0
  start_host cl || { bad "ceiling host did not boot"; tail -5 "$LOG"; return; }
  local under over r
  under="$FX/ceil_under.wasm"; over="$FX/ceil_over.wasm"
  CEILING_BASE="$DEMO" python3 -I "$GEN" padded "$under" 32000 && CEILING_BASE="$DEMO" python3 -I "$GEN" padded "$over" 33000 || { echo "fixture generator failed for padded" >&2; exit 2; }
  r=$(dep "$over" cl:over)
  if [ "$(st "$r")" = 400 ]; then
    ok "the over-ceiling shape answers 400"
    body cl:over | grep -q '"restact_code":"invalid-component"' && ok "its code is invalid-component" || bad "its code is not invalid-component: $(body cl:over)"
    body cl:over | grep -qF 'the compiled component needs more memory to keep loaded than this host allows (134217728 bytes)' && ok "it carries D8's detail naming the ceiling" || bad "no D8 detail: $(body cl:over)"
  else
    bad "the over-ceiling shape answered $(st "$r"), not 400: $(body cl:over)"
  fi
  [ -z "$(entry_of "$over")" ] && ok "the refused shape left no cache entry" || bad "the refused shape has a cache entry"
  # The host log names the refusal once: digest prefix, the reported charge and the ceiling, and never the verb name.
  local pat n charge
  pat="compile refused: class=refused reason=charge origin=deploy sha256=$(sha256sum "$over" | cut -c1-12) charge=[0-9]+ ceiling=134217728"
  n=$(charge_lines "$pat")
  [ "$n" -eq 1 ] && ok "the host log has exactly one deploy charge-refusal line" || bad "wanted one '$pat' line, found $n"
  charge=$(grep -E "$pat" "$LOG" | head -1 | sed -n 's/.* charge=\([0-9][0-9]*\) .*/\1/p')
  [ -n "$charge" ] && [ "$charge" -gt 134217728 ] && ok "the line's charge ($charge) is above the ceiling" || bad "the line's charge is missing or not above the ceiling: '$charge'"
  grep -E "$pat" "$LOG" | grep -q 'cl:over' && bad "the host log names the caller's verb (cl:over)" || ok "the host log never names the caller's verb"
  r=$(dep "$under" cl:under)
  [ "$(st "$r")" = 201 ] && ok "the shape charged under the ceiling deploys 201" || bad "the under-ceiling shape answered $(st "$r"), not 201: $(body cl:under)"
  [ "$(charge_lines "$pat")" -eq 1 ] && ok "the under-ceiling deploy added no charge-refusal line" || bad "the under-ceiling deploy changed the charge-refusal count to $(charge_lines "$pat")"
  r=$(dep "$over" cl:over)
  [ "$(st "$r")" = 400 ] && ok "a repeat of the over-ceiling shape answers 400 from the refusal cache" || bad "the repeat answered $(st "$r"), not 400"
  [ "$(charge_lines "$pat")" -eq 1 ] && ok "the repeat logged no second line" || bad "the repeat changed the charge-refusal count to $(charge_lines "$pat")"
  [ -n "$(entry_of "$under")" ] && ok "and its entry is cached, so the refusal was the charge's" || bad "the accepted shape has no cache entry"
  no_child_within 2 && ok "no compile child left" || bad "a compile child is still running"
}

# ------------------------------------------------------------------- the loaded-component bound
# At the floor (128 MiB, the ceiling) three padded shapes, each charged under it, cannot be kept loaded together:
# called in rotation every call is a reload. With the disk cache on a reload is an open, so every call answers 200 and
# none answers the busy 503. In-process the debug log names each eviction (ADR-0168 D8); under isolation each worker
# loads one component and the calls answer the same.
loaded_row() {
  say "loaded${ISO:+ (isolation)}: three components charged under the ceiling, called in rotation at the floor bound"
  AUTH=0
  start_host ld RESTACT_LOADED_COMPONENTS_MAX_BYTES=134217728 RESTACT_LOG='warn,restactd=debug,restact.=info' || { bad "loaded-bound host did not boot"; tail -5 "$LOG"; return; }
  local n i round r busy=0 notok=0 f
  for i in 0 1 2; do
    n=$((32000 + i)); f="$FX/ld$i.wasm"
    CEILING_BASE="$DEMO" python3 -I "$GEN" padded "$f" "$n" || { echo "fixture generator failed for padded" >&2; exit 2; }
    [ "$(st "$(dep "$f" "ld$i:run")")" = 201 ] && ok "shape $i (padded $n) deploys 201" || { bad "shape $i did not deploy: $(body "ld$i:run")"; return; }
  done
  for round in 1 2 3; do
    for i in 0 1 2; do
      r=$(curl -gs -o "$RUN_DIR/ld.body" -w '%{http_code}' --max-time 60 -X POST --data-binary 'echo hi' "$B/act/ld$i:run")
      [ "$r" = 503 ] && busy=$((busy+1))
      [ "$r" = 200 ] || { notok=$((notok+1)); echo "    round $round shape $i answered $r: $(cat "$RUN_DIR/ld.body")"; }
    done
  done
  [ "$notok" -eq 0 ] && ok "all nine calls answer 200" || bad "$notok of nine calls did not answer 200"
  [ "$busy" -eq 0 ] && ok "no call answered the busy 503 with the disk cache on" || bad "$busy calls answered 503"
  line_has 'loaded components: up to 134217728 bytes per process' && ok "the boot line names the floor bound that was in force" || bad "no boot line 'loaded components: up to 134217728 bytes per process'"
  if [ -z "${ISO:-}" ]; then
    # One of three is kept, so each call after the first evicts one; D8 logs each at debug, naming the loaded-component cache.
    local ev; ev=$(grep -ciE 'loaded.*evict|evict.*loaded' "$LOG")
    [ "$ev" -ge 6 ] && ok "the debug log shows the eviction lines ($ev)" || bad "wanted at least six eviction lines in the debug log, found $ev"
  fi
  no_child_within 2 && ok "no compile child left" || bad "a compile child is still running"
}

# ------------------------------------------------------------------------------------------ deadline
deadline_row() {
  say "deadline${ISO:+ (isolation)}: the request deadline kills the child"
  AUTH=0
  start_host d RESTACT_REQUEST_TIMEOUT_MS=3000 RESTACT_COMPILE_CPU_SECONDS=30 || { bad "deadline host did not boot"; return; }
  local r; r=$(dep "$(shape live_16k_64k 2)" d:live "" 20)
  local t=${r#* }
  [ "$(st "$r")" = 504 ] && awk -v t="$t" 'BEGIN{exit !(t>2.5 && t<4.5)}' && ok "a slow compile answers 504 at about 3 s (${t}s)" || bad "wanted 504 at ~3 s, got $r"
  no_child_within 1 && ok "no compile child 1 s after the 504" || bad "a compile child outlived the 504"
}

# --------------------------------------------------------------------------------------------- queue
queue_rows() {
  say "queue${ISO:+ (isolation)}: HS256, per-principal queues"
  AUTH=1; local i pids=() out
  # A request timeout of 300 s makes the wait window 290 s, so every queued compile (about 12 s each, six at most) starts inside it.
  # The clients outwait that window plus one compile: the sixth compile in line starts after five others, past curl's default under load.
  start_host qa RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_REQUEST_TIMEOUT_MS=300000 || { bad "queue host did not boot"; return; }
  for i in 1 2 3 4; do ( dep "$(shape live_16k_64k $((10+i)))" "qx$i:run" alice 310 >"$RUN_DIR/q.x$i" ) & pids+=($!); done; wait "${pids[@]}"; pids=()
  local n429=0; for i in 1 2 3 4; do [ "$(st "$(cat "$RUN_DIR/q.x$i")")" = 429 ] && n429=$((n429+1)); done
  [ "$n429" -eq 0 ] && ok "one principal's 4 concurrent compiles: none 429 (they queue)" || bad "$n429 of 4 concurrent deploys from one principal got 429 ($(answers q. x1 x2 x3 x4))"
  for i in 1 2 3; do ( dep "$(shape live_16k_64k $((20+i)))" "qa$i:run" alice 310 >"$RUN_DIR/q.a$i" ) & pids+=($!); ( dep "$(shape live_16k_64k $((30+i)))" "qb$i:run" bob 310 >"$RUN_DIR/q.b$i" ) & pids+=($!); done; wait "${pids[@]}"; pids=()
  local bad_n=0; for f in a1 a2 a3 b1 b2 b3; do case "$(st "$(cat "$RUN_DIR/q.$f")")" in 201|400) ;; *) bad_n=$((bad_n+1));; esac; done
  [ "$bad_n" -eq 0 ] && ok "two principals x 3 concurrent: none 429, all 201 or 400" || bad "$bad_n of 6 deploys from two principals answered something else ($(answers q. a1 a2 a3 b1 b2 b3))"
  # A second deploy of bytes the host refused is answered from memory.
  local tb; tb=$(shape tbl_100x1 5)
  out=$(dep "$tb" qt1:run alice); [ "$(st "$out")" = 400 ] || bad "tbl_100x1 was expected to be refused first: $out"
  out=$(dep "$tb" qt2:run alice)
  [ "$(st "$out")" = 400 ] && awk -v t="${out#* }" 'BEGIN{exit !(t<0.2)}' && ok "a second deploy of refused bytes answers 400 in under 200 ms (${out#* }s)" || bad "second deploy of refused bytes: $out"
  stop_host

  say "queue${ISO:+ (isolation)}: the open host's shared queue"
  AUTH=0
  # One compile runs, eight wait, and the host stops each at its wall-clock limit (21 s), so at 300 s all nine end inside
  # the 290 s wait window however slow the runner is. The clients outwait the request timeout.
  start_host qo RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_REQUEST_TIMEOUT_MS=300000 || { bad "open host did not boot"; return; }
  for i in $(seq 1 12); do ( dep "$(shape live_16k_64k $((40+i)))" "qo$i:run" "" 310 >"$RUN_DIR/q.o$i" ) & pids+=($!); done; wait "${pids[@]}"; pids=()
  local n=0 other=0; for i in $(seq 1 12); do
    case "$(st "$(cat "$RUN_DIR/q.o$i")")" in 429) n=$((n+1)); hdr "qo$i:run" | grep -qi '^retry-after:' || bad "a 429 without Retry-After";; 201|400|503) ;; *) other=$((other+1));; esac
  done
  [ "$n" -ge 3 ] && ok "open host: $n of 12 distinct slow deploys got 429 (the shared queue is full)" || bad "open host: only $n of 12 got 429"
  [ "$other" -eq 0 ] && ok "open host: every other deploy answered 201, 400 or 503" || bad "open host: $other deploys answered something else ($(answers q.o $(seq 1 12)))"

  say "queue${ISO:+ (isolation)}: abandoned requests"
  stop_host; AUTH=0
  start_host qab RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 || { bad "abandon host did not boot"; return; }
  sample_children "$RUN_DIR/peak"
  for i in $(seq 1 20); do dep "$(shape live_16k_64k $((60+i)))" "ab$i:run" "" 1 >/dev/null 2>&1; done
  sleep 1
  local left; left=$(children); stop_sampler "$RUN_DIR/peak"
  [ "$(cat "$RUN_DIR/peak" 2>/dev/null || echo 99)" -le 1 ] && ok "20 abandoned deploys never ran more than 1 compile child" || bad "peak compile children: $(cat "$RUN_DIR/peak")"
  [ "$left" -eq 0 ] && ok "no compile child 1 s after the loop" || bad "$left compile children outlived the abandoned requests"
  no_core "abandoned requests"
}

# --------------------------------------------------------------------------- a cache hit never stalls
hit_row() {
  say "queue${ISO:+ (isolation)}: cache hits do not stall the host"
  AUTH=0; local pause="$RUN_DIR/pause$SEQ" i pids=() n; mkdir -p "$pause"
  start_host hit RESTACT_TEST_COMPILE_HIT_PAUSE_DIR="$pause" || { bad "hit host did not boot"; return; }
  [ "$(st "$(dep "$HITFILE" hit0:run)")" = 201 ] && ok "the largest accepted shape deploys, so it is cached" || { bad "the shape did not deploy: $(body hit0:run)"; return; }
  n=$(( 2 * $(nproc) ))
  for i in $(seq 1 "$n"); do ( dep "$HITFILE" "hit$i:run" >"$RUN_DIR/hit.$i" ) & pids+=($!); done
  local t=0; while [ ! -e "$pause/reached" ] && [ $t -lt 100 ]; do sleep 0.1; t=$((t+1)); done
  [ -e "$pause/reached" ] && ok "the hook fired: a cache-hit open is parked" || { bad "RESTACT_TEST_COMPILE_HIT_PAUSE_DIR never fired; the row proves nothing"; touch "$pause/release"; wait "${pids[@]}"; return; }
  [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 1 "$B/healthz")" = 200 ] && ok "/healthz answers within 1 s while $n hits are parked" || bad "/healthz did not answer while the hits were parked"
  touch "$pause/release"; wait "${pids[@]}"
  local good=0; for i in $(seq 1 "$n"); do [ "$(st "$(cat "$RUN_DIR/hit.$i")")" = 201 ] && good=$((good+1)); done
  [ "$good" -eq "$n" ] && ok "every parked hit answered 201 once released" || bad "only $good of $n parked hits answered 201"
}

# req <method> <uri> <subject> <ctype> <file|-> [max-time]: one request with a bearer; prints "<status> <seconds>", body to $RUN_DIR/r.body.
req() {
  local m="$1" u="$2" who="$3" ct="$4" f="$5" mt="${6:-60}" data=()
  [ "$f" != - ] && data=(--data-binary "@$f")
  curl -gs -o "$RUN_DIR/r.body" -w '%{http_code} %{time_total}' --max-time "$mt" -X "$m" -H "Authorization: Bearer $(mint "$who")" -H "Content-Type: $ct" "${data[@]}" "$B$u"
}
# hold_slot <seed> <subject>: another principal's slow compile takes the one slot; sets SLOWPID to its curl and XPID
# to its compile child (the one pid that was not there before).
hold_slot() {
  local base; base=" $(pgrep -P "$HOST" 2>/dev/null | tr '\n' ' ') "
  ( dep "$(shape live_16k_64k "$1")" "hold$1:run" "$2" 60 >/dev/null 2>&1 ) &
  SLOWPID=$!; XPID=
  local t=0 c n
  while [ -z "$XPID" ] && [ $t -lt 100 ]; do
    n=0
    for c in $(pgrep -P "$HOST" 2>/dev/null); do case "$base" in *" $c "*) ;; *) XPID=$c; n=$((n+1));; esac; done
    [ "$n" -gt 1 ] && { bad "more than one new compile child while one write held the slot"; return 1; }
    [ -z "$XPID" ] && { sleep 0.1; t=$((t+1)); }
  done
  [ -n "$XPID" ]
}
# xavier's child is still this host's child (the ppid check guards against pid reuse).
xchild_alive() { kill -0 "$XPID" 2>/dev/null && [ "$(awk '{print $4}' "/proc/$XPID/stat" 2>/dev/null)" = "$HOST" ]; }
# release_slot: abandon xavier's request, then wait for that child (and only that one) to be gone.
release_slot() {
  pkill -P "$SLOWPID" curl 2>/dev/null; wait "$SLOWPID" 2>/dev/null
  local t=0; while xchild_alive && [ $t -lt 150 ]; do sleep 0.1; t=$((t+1)); done
  xchild_alive && bad "xavier's compile child outlived its request"
  return 0
}
is2xx() { case "$1" in 2??) return 0;; *) return 1;; esac; }
# pending_for <seconds> <pid>: still running after that long
pending_for() { sleep "$1"; kill -0 "$2" 2>/dev/null; }

# ------------------------------------------------------------------------------------- property writes
property_rows() {
  say "property${ISO:+ (isolation)}: code replace, rollback and a policy write compile like a deploy"
  AUTH=1; local r wp
  start_host pw RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_REQUEST_TIMEOUT_MS=60000 || { bad "property host did not boot"; return; }
  r=$(dep "$DEMO" pw:run alice); [ "$(st "$r")" = 201 ] || { bad "setup deploy: $r $(body pw:run)"; return; }
  r=$(req PUT /act/pw:run/code alice application/wasm "$ALT"); case "${r%% *}" in 2??) ;; *) bad "setup replace: $r $(cat "$RUN_DIR/r.body")"; return;; esac
  local old; old=$(sha256sum "$ALT" | cut -d' ' -f1)

  # A cache hit is never queued, so the entries the setup wrote go first: each write below is a miss.
  find "$CACHE" -name '*.cwasm' -delete
  # Code replace behind another principal's compile: it queues for the slot instead of compiling in the host.
  hold_slot 201 xavier && ok "xavier's slow compile holds the slot" || { bad "no compile child appeared"; return; }
  ( req PUT /act/pw:run/code alice application/wasm "$DEMO" 50 >"$RUN_DIR/pw.code" ) & wp=$!
  pending_for 3 "$wp" && ok "code replace is still waiting 3 s in, behind the held slot" || bad "code replace finished while another principal's compile held the slot: $(cat "$RUN_DIR/pw.code")"
  [ "$(children)" -le 1 ] && ok "only xavier's child is running: the write started none of its own" || bad "$(children) compile children while one holds the slot"
  [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 2 "$B/healthz")" = 200 ] && ok "the host answers while the write waits" || bad "/healthz did not answer while the write waited"
  # The slot passes from xavier's child to the write's own: the two never run together.
  sample_children "$RUN_DIR/peakh"
  release_slot
  wait "$wp" 2>/dev/null
  stop_sampler "$RUN_DIR/peakh"
  [ "$(cat "$RUN_DIR/peakh" 2>/dev/null || echo 99)" -le 1 ] && ok "the hand-off never ran two compile children" || bad "peak compile children across the hand-off: $(cat "$RUN_DIR/peakh")"
  no_child_within 15 && ok "no compile child once the write finished" || bad "the write's compile child outlived its request"
  is2xx "$(st "$(cat "$RUN_DIR/pw.code")")" && ok "once the slot frees the code replace succeeds" || bad "code replace after the slot freed: $(cat "$RUN_DIR/pw.code")"

  # Rollback to the earlier version (the alternate verb), which the live demo replaced.
  find "$CACHE" -name '*.cwasm' -delete
  hold_slot 202 xavier && ok "the slot is held again" || { bad "no compile child appeared"; return; }
  ( curl -gs -o "$RUN_DIR/r.body" -w '%{http_code} %{time_total}' --max-time 50 -X POST -H "Authorization: Bearer $(mint alice)" -H 'Content-Type: application/json' \
      --data "{\"sha256\":\"$old\"}" "$B/act/pw:run/rollback" >"$RUN_DIR/pw.rb" ) & wp=$!
  pending_for 3 "$wp" && ok "rollback is still waiting 3 s in, behind the held slot" || bad "rollback finished while another principal's compile held the slot: $(cat "$RUN_DIR/pw.rb")"
  sample_children "$RUN_DIR/peakh"
  release_slot
  wait "$wp" 2>/dev/null
  stop_sampler "$RUN_DIR/peakh"
  [ "$(cat "$RUN_DIR/peakh" 2>/dev/null || echo 99)" -le 1 ] && ok "the rollback's hand-off never ran two compile children" || bad "peak compile children across the rollback's hand-off: $(cat "$RUN_DIR/peakh")"
  no_child_within 15 && ok "no compile child once the rollback finished" || bad "the rollback's compile child outlived its request"
  is2xx "$(st "$(cat "$RUN_DIR/pw.rb")")" && ok "once the slot frees the rollback succeeds" || bad "rollback after the slot freed: $(cat "$RUN_DIR/pw.rb")"

  # A policy write on a verb whose code is cached needs no slot: it answers while xavier's compile still holds it. That
  # order is the proof, not a time: a write queued behind the slot could only answer once the child is gone.
  hold_slot 203 xavier && ok "the slot is held for the policy write" || { bad "no compile child appeared"; return; }
  printf '%s' '{"write":["owner"]}' >"$RUN_DIR/pol.json"
  r=$(req PUT /act/pw:run/policy alice application/json "$RUN_DIR/pol.json" 40)
  if ! is2xx "${r%% *}"; then bad "policy write beside a held slot: $r $(cat "$RUN_DIR/r.body")"
  elif xchild_alive; then ok "a policy write on cached code succeeds while the slot is held (${r#* }s)"
  else bad "the policy write answered only once the slot's compile was gone ($r)"; fi
  release_slot
  no_child_within 15 && ok "no compile child after the policy write's slot is released" || bad "a compile child outlived the policy write's slot"

  # Another principal may not replace the code: refused before any compile, no child.
  r=$(req PUT /act/pw:run/code mallory application/wasm "$ALT" 10)
  case "${r%% *}" in 401|403|404) ok "mallory's code replace is refused (${r%% *})"; no_child_within 1 && ok "and it started no compile child" || bad "a refused write started a child";; *) bad "mallory's code replace answered $r";; esac

  # Abandoned writes: each client gives up after a second.
  sample_children "$RUN_DIR/peakw"
  local i
  for i in $(seq 1 20); do req PUT /act/pw:run/code alice application/wasm "$(shape live_16k_64k $((210+i)))" 1 >/dev/null 2>&1; done
  sleep 1
  local left; left=$(children); stop_sampler "$RUN_DIR/peakw"
  [ "$(cat "$RUN_DIR/peakw" 2>/dev/null || echo 0)" -ge 1 ] && ok "the abandoned writes compiled in the child" || bad "no compile child ever ran for a code replace: it compiles in the host"
  [ "$(cat "$RUN_DIR/peakw" 2>/dev/null || echo 99)" -le 1 ] && ok "20 abandoned code replaces never ran more than 1 compile child" || bad "peak compile children: $(cat "$RUN_DIR/peakw")"
  [ "$left" -eq 0 ] && ok "no compile child 1 s after the last abandoned write" || bad "$left compile children outlived the abandoned writes"
  no_core "abandoned writes"
}

# ----------------------------------------------------------------------------------------- the reset
reset_rows() {
  say "reset${ISO:+ (isolation)}: the reset takes a priority slot before it wipes"
  AUTH=1; local r rp
  start_host rs RESTACT_ADMIN_RESET=sub:ops RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_REQUEST_TIMEOUT_MS=60000 || { bad "reset host did not boot"; return; }
  r=$(dep "$DEMO" rs:run alice); [ "$(st "$r")" = 201 ] || { bad "setup deploy: $r"; return; }
  printf '%s' '{"k":"v"}' >"$RUN_DIR/rsobj.json"
  r=$(req PUT /act/rsobj alice application/json "$RUN_DIR/rsobj.json"); is2xx "${r%% *}" || { bad "setup object write: $r"; return; }
  hold_slot 221 xavier && ok "xavier's slow compile holds the slot" || { bad "no compile child appeared"; return; }
  sample_children "$RUN_DIR/peakr"
  ( req POST /admin/reset ops application/json - 55 >"$RUN_DIR/rs.out" ) & rp=$!
  pending_for 3 "$rp" && ok "the reset is still waiting 3 s in, behind the running compile" || bad "the reset answered while a compile held the slot: $(cat "$RUN_DIR/rs.out")"
  # A read that takes no wasm permit: the reset's quiesce holds every permit, so an invocation or a data-plane read
  # would wait for the wipe.
  [ "$(curl -gs -o /dev/null -w '%{http_code}' --max-time 2 -H "Authorization: Bearer $(mint alice)" "$B/act/rs:run/meta")" = 200 ] && ok "nothing was wiped while the reset waits: the verb's meta still answers 200" || bad "the verb was wiped before the reset had its slot"
  release_slot
  wait "$rp" 2>/dev/null
  stop_sampler "$RUN_DIR/peakr"
  [ "$(st "$(cat "$RUN_DIR/rs.out")")" = 200 ] && ok "the reset succeeds once it has had its turn" || bad "reset after the slot freed: $(cat "$RUN_DIR/rs.out")"
  [ "$(cat "$RUN_DIR/peakr" 2>/dev/null || echo 99)" -le 1 ] && ok "no compile ran beside the running one: the reseed ran under the lease" || bad "peak compile children during the reset: $(cat "$RUN_DIR/peakr")"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' --max-time 5 -H "Authorization: Bearer $(mint alice)" "$B/act/rs:run/meta")" = 404 ] && ok "after the reset the deployed verb is gone" || bad "the deployed verb survived the reset"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' --max-time 5 -H "Authorization: Bearer $(mint alice)" "$B/act/rsobj")" = 404 ] && ok "after the reset the object is gone" || bad "the object survived the reset"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' --max-time 5 -H "Authorization: Bearer $(mint alice)" "$B/act/rs:run")" = 404 ] && ok "after the reset the verb no longer invokes" || bad "the deployed verb still invokes after the reset"
  curl -s "$B/.well-known/restact" | grep -q 'text/javascript' && ok "the JS runner is registered again after the reseed" || bad "the JS runner did not come back after the reset"
  r=$(curl -gs -o /dev/null -w '%{http_code}' -H 'Content-Type: text/javascript' -H "Authorization: Bearer $(mint alice)" --data-binary 'function invoke(i){return "x"}' "$B/act/modules?verb=rs2:run&kind=action&lang=text/javascript")
  [ "$r" = 201 ] && ok "a JS verb deploys after the reset" || bad "a JS verb did not deploy after the reset: $r"
  no_child_within 5 && ok "no compile child left" || bad "a compile child outlived the reset"
  no_core "reset"
}

# ----------------------------------------------------------------- property writes: bursts and no cache
property_burst_rows() {
  say "property${ISO:+ (isolation)}: twelve code replaces from one principal"
  AUTH=1; local i pids=() n429=0 other=0 s
  start_host pb RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_REQUEST_TIMEOUT_MS=300000 || { bad "burst host did not boot"; return; }
  for i in $(seq 1 12); do [ "$(st "$(dep "$DEMO" "pb$i:run" alice)")" = 201 ] || { bad "setup deploy pb$i: $(body "pb$i:run")"; return; }; done
  sample_children "$RUN_DIR/peakb"
  for i in $(seq 1 12); do ( req PUT "/act/pb$i:run/code" alice application/wasm "$(shape live_16k_64k $((300+i)))" 280 >"$RUN_DIR/pb.$i" ) & pids+=($!); done
  wait "${pids[@]}"; pids=()
  stop_sampler "$RUN_DIR/peakb"
  for i in $(seq 1 12); do
    s=$(st "$(cat "$RUN_DIR/pb.$i")")
    case "$s" in 429) n429=$((n429+1));; 200|201|204|400|503) ;; *) other=$((other+1));; esac
  done
  [ "$n429" -ge 3 ] && ok "$n429 of 12 concurrent code replaces from one principal got 429 (its queue is full)" || bad "only $n429 of 12 got 429"
  [ "$other" -eq 0 ] && ok "every other code replace answered 2xx, 400 or 503" || bad "$other code replaces answered something else"
  [ "$(cat "$RUN_DIR/peakb" 2>/dev/null || echo 99)" -le 1 ] && ok "the 12 never ran more than 1 compile child (the concurrency)" || bad "peak compile children: $(cat "$RUN_DIR/peakb")"
  no_child_within 15 && ok "no compile child once they ended" || bad "a compile child outlived the burst"
  no_core "code-replace burst"
}

# The cache off needs the in-process backend: isolation refuses to boot without a cache.
property_nocache_rows() {
  [ -n "${ISO:-}" ] && return 0
  say "property: policy writes and a rollback with the compile cache off"
  AUTH=1; local i pids=() r old bad_n=0
  start_host pc RESTACT_COMPILE_CACHE_DIR=off RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_REQUEST_TIMEOUT_MS=60000 || { bad "cache-off host did not boot"; return; }
  r=$(dep "$DEMO" pc:run alice); [ "$(st "$r")" = 201 ] || { bad "setup deploy: $r $(body pc:run)"; return; }
  old=$(sha256sum "$DEMO" | cut -d' ' -f1)
  r=$(req PUT /act/pc:run/code alice application/wasm "$ALT"); is2xx "${r%% *}" || { bad "setup replace: $r $(cat "$RUN_DIR/r.body")"; return; }
  hold_slot 231 xavier && ok "xavier's slow compile holds the slot" || { bad "no compile child appeared"; return; }
  sample_children "$RUN_DIR/peakc"
  printf '%s' '{"write":["owner"]}' >"$RUN_DIR/pol.json"
  for i in 1 2 3 4 5 6; do ( req PUT /act/pc:run/policy alice application/json "$RUN_DIR/pol.json" 50 >"$RUN_DIR/pc.p$i" ) & pids+=($!); done
  ( curl -gs -o /dev/null -w '%{http_code}' --max-time 50 -X POST -H "Authorization: Bearer $(mint alice)" -H 'Content-Type: application/json' \
      --data "{\"sha256\":\"$old\"}" "$B/act/pc:run/rollback" >"$RUN_DIR/pc.rb" ) & pids+=($!)
  sleep 2
  # A waiting write holds neither the verb key nor the object lock, so a write that takes the key answers while they
  # still wait behind xavier's slot; one that waited for their key could only answer after the slot's child is gone.
  printf '%s' '{"dataProperties":[]}' >"$RUN_DIR/props.json"
  r=$(req PUT /act/pc:run/props alice application/json "$RUN_DIR/props.json" 40)
  if ! is2xx "${r%% *}"; then bad "PUT :verb/props beside the waiting writes: $r $(cat "$RUN_DIR/r.body")"
  elif xchild_alive; then ok "PUT :verb/props answers while 6 policy writes and a rollback wait behind the slot (${r#* }s)"
  else bad "PUT :verb/props answered only once the slot's compile was gone ($r)"; fi
  release_slot
  wait "${pids[@]}" 2>/dev/null
  stop_sampler "$RUN_DIR/peakc"
  for i in 1 2 3 4 5 6; do case "$(st "$(cat "$RUN_DIR/pc.p$i")")" in 2??|429|503) ;; *) bad_n=$((bad_n+1));; esac; done
  case "$(cat "$RUN_DIR/pc.rb")" in 2??|429|503) ;; *) bad_n=$((bad_n+1));; esac
  [ "$bad_n" -eq 0 ] && ok "every policy write and the rollback answered 2xx, 429 or 503" || bad "$bad_n of the 7 writes answered something else (rollback: $(cat "$RUN_DIR/pc.rb"))"
  [ "$(cat "$RUN_DIR/peakc" 2>/dev/null || echo 99)" -le 1 ] && ok "the writes never ran more than 1 compile child" || bad "peak compile children: $(cat "$RUN_DIR/peakc")"
  no_child_within 15 && ok "no compile child once they ended" || bad "a compile child outlived the writes"
}

# --------------------------------------------------------------------------- the reset, more rows
# seed_bundle: a temporary examples bundle (the demo, the $ALT renderer, the six playground scripts) whose
# directories are named by RESTACT_SEED_DIRS; the host runs from $RUN_DIR/cwd, so only absolute directories reach it.
# Copies, not links: a seed file may not leave its directory (ADR-0193).
seed_bundle() {
  SB="$RUN_DIR/seed"; rm -rf "$SB"; mkdir -p "$SB/examples/demo/target/wasm32-wasip1/release" "$SB/examples/render-html/target/wasm32-wasip1/release"
  cp "$ROOT/$DEMO" "$SB/examples/demo/target/wasm32-wasip1/release/demo.wasm"
  cp "$ROOT/$ALT" "$SB/examples/render-html/target/wasm32-wasip1/release/render_html.wasm"
  cp "$ROOT/examples/restact-seed.json" "$SB/examples/"
  mkdir -p "$SB/examples/playground"
  cp -R "$ROOT/examples/playground/examples" "$SB/examples/playground/examples"
}

# reset_smoke <label>: every built-in of the examples host answers its call.
reset_smoke() {
  local a=(-H "Authorization: Bearer $(mint alice)") out
  local code
  out=$(curl -gs --max-time 10 "${a[@]}" -X POST --data-binary 'count w x y z' "$B/act/demo:run"); [ "$out" = 4 ] && ok "$1: demo:run answers its call" || bad "$1: demo:run answered '$out'"
  # The status and a body head name what a missing example answered (404 is an undeployed verb).
  code=$(curl -gs -o "$RUN_DIR/smoke.body" -w '%{http_code}' --max-time 10 "${a[@]}" "$B/act/hello:greet")
  [ "$code" = 200 ] && ok "$1: the JS example answers" || bad "$1: hello:greet did not answer 200 (got $code: $(head -c 200 "$RUN_DIR/smoke.body"))"
  code=$(curl -gs -o "$RUN_DIR/smoke.body" -w '%{http_code}' --max-time 10 "${a[@]}" "$B/act/hello-py:greet")
  [ "$code" = 200 ] && ok "$1: the Python example answers" || bad "$1: hello-py:greet did not answer 200 (got $code: $(head -c 200 "$RUN_DIR/smoke.body"))"
}

# The examples are trusted files, so a validation window far below a slow node's compile time (the floor, 100 ms) must
# not leave one undeployed at boot or after a reset.
reset_tight_window_row() {
  [ -n "${ISO:-}" ] && return 0
  say "reset: built-in examples under a 100 ms source-validation window"
  AUTH=1; local r; seed_bundle
  start_host rw RESTACT_ADMIN_RESET=sub:ops RESTACT_SOURCE_VALIDATE_WALL_MS=100 RESTACT_COMPILE_CACHE_DIR=off RESTACT_SEED_DIRS="$SB/examples:$ROOT/docs" || { bad "tight-window host did not boot"; return; }
  reset_smoke "tight window, before any reset"
  r=$(req POST /admin/reset ops application/json - 300)
  [ "${r%% *}" = 200 ] && ok "the reset under the tight window answers 200 (${r#* }s)" || bad "reset under the tight window: $r $(cat "$RUN_DIR/r.body")"
  reset_smoke "tight window, after the reset"
}

# The defaults: the compile cache off, the examples on, neither the request timeout nor the CPU limit set. In-process
# only, since isolation needs the cache.
reset_default_rows() {
  [ -n "${ISO:-}" ] && return 0
  say "reset: at the defaults"
  AUTH=1; local r rp; seed_bundle
  start_host rd RESTACT_ADMIN_RESET=sub:ops RESTACT_COMPILE_CACHE_DIR=off RESTACT_SEED_DIRS="$SB/examples:$ROOT/docs" || { bad "defaults host did not boot"; return; }
  reset_smoke "before any reset"
  r=$(req POST /admin/reset ops application/json - 300)
  [ "${r%% *}" = 200 ] && ok "the reset at the defaults answers 200 (${r#* }s)" || bad "reset at the defaults: $r $(cat "$RUN_DIR/r.body")"
  reset_smoke "after the reset"
  hold_slot 241 xavier && ok "xavier's slow compile holds the slot" || { bad "no compile child appeared"; return; }
  ( req POST /admin/reset ops application/json - 300 >"$RUN_DIR/rd.out" ) & rp=$!
  pending_for 2 "$rp" && ok "the second reset waits behind the running compile" || bad "the second reset answered at once: $(cat "$RUN_DIR/rd.out")"
  wait "$rp" 2>/dev/null
  [ "$(st "$(cat "$RUN_DIR/rd.out")")" = 200 ] && ok "the second reset answers 200 once that compile ends, not 504" || bad "second reset: $(cat "$RUN_DIR/rd.out")"
  release_slot
  reset_smoke "after the second reset"
}

# A 2 s request timeout does not cut the reset, though its wipe is parked for 4 s; a slow deploy on the same host is cut.
reset_timeout_row() {
  say "reset${ISO:+ (isolation)}: not cut by the request timeout"
  AUTH=1; local pause="$RUN_DIR/rpause$SEQ" r rp t=0 dt; mkdir -p "$pause"
  start_host rt RESTACT_ADMIN_RESET=sub:ops RESTACT_REQUEST_TIMEOUT_MS=2000 RESTACT_TEST_RESET_PAUSE_DIR="$pause" || { bad "timeout host did not boot"; return; }
  ( req POST /admin/reset ops application/json - 30 >"$RUN_DIR/rt.out" ) & rp=$!
  while [ ! -e "$pause/reached" ] && [ $t -lt 100 ]; do sleep 0.1; t=$((t+1)); done
  [ -e "$pause/reached" ] && ok "the reset is parked in its wipe" || { bad "RESTACT_TEST_RESET_PAUSE_DIR never fired; the row proves nothing"; touch "$pause/release"; wait "$rp"; return; }
  sleep 4
  kill -0 "$rp" 2>/dev/null && ok "the reset is still running 4 s in, past the 2 s request timeout" || bad "the reset was cut at the request timeout: $(cat "$RUN_DIR/rt.out")"
  touch "$pause/release"; wait "$rp" 2>/dev/null
  [ "$(st "$(cat "$RUN_DIR/rt.out")")" = 200 ] && ok "the reset answers 200 once released, not 504" || bad "the parked reset answered: $(cat "$RUN_DIR/rt.out")"
  r=$(dep "$(shape live_16k_64k 5)" rt:live alice 30); dt=${r#* }
  [ "$(st "$r")" = 504 ] && awk -v t="$dt" 'BEGIN{exit !(t>1.5 && t<3.5)}' && ok "a slow deploy on the same host still answers 504 at about 2 s (${dt}s)" || bad "slow deploy under the 2 s timeout: $r"
}

# Host A's limits (a 21 s backstop) and the debug-only hook that parks a driver's hand-off while it holds its lease.
reset_refused_row() {
  say "reset${ISO:+ (isolation)}: a refused reset changes nothing"
  AUTH=1; local pause="$RUN_DIR/hpause$SEQ" r dp t=0 start dt; mkdir -p "$pause"
  start_host rf RESTACT_ADMIN_RESET=sub:ops RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR="$pause" || { bad "refused-reset host did not boot"; return; }
  r=$(dep "$DEMO" rf:run alice); [ "$(st "$r")" = 201 ] || { bad "setup deploy: $r $(body rf:run)"; return; }
  printf '%s' '{"k":"v"}' >"$RUN_DIR/rfobj.json"
  r=$(req PUT /act/rfobj alice application/json "$RUN_DIR/rfobj.json"); is2xx "${r%% *}" || { bad "setup object write: $r"; return; }
  printf '\000\001not json\377' >"$RUN_DIR/rfblob.bin"
  r=$(req PUT /act/rfblob alice application/octet-stream "$RUN_DIR/rfblob.bin" 10); is2xx "${r%% *}" || { bad "setup blob write: $r"; return; }
  # The hook parks only once <dir>/arm exists, so the setup deploy above ran straight through.
  touch "$pause/arm"
  ( dep "$(shape honest 7)" rf:parked alice 120 >"$RUN_DIR/rf.dep" 2>&1 ) & dp=$!
  while [ ! -e "$pause/reached" ] && [ $t -lt 100 ]; do sleep 0.1; t=$((t+1)); done
  [ -e "$pause/reached" ] && ok "a deploy is parked in its hand-off, holding the slot" || { bad "RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR never fired; the row proves nothing"; touch "$pause/release"; wait "$dp"; return; }
  start=$(mono_ms)
  r=$(req POST /admin/reset ops application/json - 60); dt=$(awk -v a="$start" -v b="$(mono_ms)" 'BEGIN{printf "%.1f", (b-a)/1000}')
  [ "${r%% *}" = 503 ] && ok "the reset answers 503 with no slot" || bad "reset with the slot held: $r $(cat "$RUN_DIR/r.body")"
  awk -v t="$dt" 'BEGIN{exit !(t>19 && t<30)}' && ok "after about one backstop (${dt}s)" || bad "the refused reset took ${dt}s, not about 21 s"
  grep -q 'the host is busy compiling; the reset changed nothing; run it again' "$RUN_DIR/r.body" && ok "the body carries the reset's detail" || bad "the 503 body: $(cat "$RUN_DIR/r.body")"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' --max-time 5 -H "Authorization: Bearer $(mint alice)" "$B/act/rf:run/meta")" = 200 ] && ok "the verb is still there" || bad "the verb is gone after a refused reset"
  [ "$(curl -gs --max-time 5 -H "Authorization: Bearer $(mint alice)" "$B/act/rfobj" | grep -c '"v"')" = 1 ] && ok "the object is still there" || bad "the object is gone after a refused reset"
  curl -gs --max-time 5 -H "Authorization: Bearer $(mint alice)" "$B/act/rfblob" | cmp -s - "$RUN_DIR/rfblob.bin" && ok "the blob is still there, byte for byte" || bad "the blob changed after a refused reset"
  curl -s "$B/.well-known/restact" | grep -q 'text/javascript' && ok "the built-in JS tier still answers" || bad "the JS tier is gone after a refused reset"
  touch "$pause/release"; wait "$dp" 2>/dev/null
  r=$(req POST /admin/reset ops application/json - 120)
  [ "${r%% *}" = 200 ] && ok "after the pause is released the next reset answers 200" || bad "the next reset: $r $(cat "$RUN_DIR/r.body")"
}

# ------------------------------------------------------------------------------ the charge and R2
charge_rows() {
  say "charge${ISO:+ (isolation)}${PGLEG:+ (PostgreSQL)}: refusals are charged, contention is free"
  AUTH=1; local i r
  start_host ch RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_QUOTA_FUEL=150000000 || { bad "charge host did not boot"; return; }
  local tb; tb=$(shape tbl_100x1 7) got429=0
  for i in 1 2 3 4 5; do r=$(dep "$tb" "ch$i:run" "carol${PSUF:-}"); [ "$(st "$r")" = 429 ] && { got429=$i; break; }; [ "$(st "$r")" = 400 ] || bad "charge attempt $i: wanted 400 or 429, got $r"; done
  [ "$got429" -ge 2 ] && ok "memory refusals reach 429 quota after $((got429-1)) charged refusals" || bad "quota never reached (first 429 at attempt $got429)"
  stop_host

  AUTH=1
  start_host cf RESTACT_COMPILE_MAX_MEMORY_MB=384 RESTACT_COMPILE_CPU_SECONDS=10 RESTACT_REQUEST_TIMEOUT_MS=12000 RESTACT_QUOTA_FUEL=150000000 || { bad "contention host did not boot"; return; }
  local xp=()
  for i in 1 2 3; do ( dep "$(shape live_16k_64k $((80+i)))" "cx$i:run" "xavier${PSUF:-}" "" >/dev/null 2>&1 ) & xp+=($!); done
  sleep 1
  # Concurrent, so every wait (deadline 12 s minus CPU 10 s = 2 s) ends while xavier's first compile still holds the slot.
  local ok503=0 yp=()
  for i in 1 2 3 4 5 6; do ( dep "$(shape honest "$((90+i))")" "cy$i:run" "yolanda${PSUF:-}" 30 >"$RUN_DIR/q.y$i" ) & yp+=($!); done
  wait "${yp[@]}"
  for i in 1 2 3 4 5 6; do [ "$(st "$(cat "$RUN_DIR/q.y$i")")" = 503 ] && ok503=$((ok503+1)); done
  [ "$ok503" -eq 6 ] && ok "yolanda's 6 deploys behind xavier's slot each answered 503 (more than her quota allows)" || bad "$ok503 of 6 contended deploys answered 503"
  for i in "${xp[@]}"; do pkill -P "$i" curl 2>/dev/null; done; wait "${xp[@]}" 2>/dev/null
  no_child_within 3 || bad "xavier's children outlived his curls"
  r=$(dep "$(shape honest 99)" cy7:run "yolanda${PSUF:-}" 30)
  case "$(st "$r")" in 201|400) ok "once xavier stops, yolanda's deploy is not refused 429 or 503: contention was free";; *) bad "yolanda's deploy after the contention answered $r";; esac
}

# ----------------------------------------------------------------------------------- core dumps
core_rows() {
  say "core dumps${ISO:+ (isolation)}: a compile child is not dumpable"
  AUTH=0
  start_host cd RESTACT_COMPILE_CPU_SECONDS=30 || { bad "core host did not boot"; return; }
  # Under isolation the host already has a worker child; the compile child is the one that was not there before the deploy.
  local base; base=" $(pgrep -P "$HOST" | tr '\n' ' ') "
  ( dep "$(shape live_16k_64k 3)" cd:run "" 20 >/dev/null 2>&1 ) &
  local dp=$! p="" t=0 c
  while [ -z "$p" ] && [ $t -lt 100 ]; do
    for c in $(pgrep -P "$HOST"); do case "$base" in *" $c "*) ;; *) p=$c; break;; esac; done
    sleep 0.1; t=$((t+1))
  done
  if [ -z "$p" ]; then bad "no compile child appeared to inspect"; else
    # The child sets its limits and drops dumpable right after the exec, so retry for up to 10 s; a child that never does fails.
    # A not-dumpable process's /proc/<pid>/environ is root's; the pid directory itself stays the user's whatever the flag.
    local own="" lim=""
    for t in $(seq 1 100); do
      own=$(stat -c %u "/proc/$p/environ" 2>/dev/null); lim=$(awk '/^Max core file size/ {print $5}' "/proc/$p/limits" 2>/dev/null)
      [ "$own" = 0 ] && [ "$lim" = 1 ] && break
      sleep 0.1
    done
    [ "$own" = 0 ] && ok "the compile child's /proc/<pid>/environ is root's: it is not dumpable" || bad "the compile child is dumpable (its /proc/<pid>/environ is owned by uid ${own:-?})"
    [ "$lim" = 1 ] && ok "its core limit is 1" || bad "the compile child's RLIMIT_CORE is '${lim:-?}', not 1"
  fi
  pkill -P "$dp" curl 2>/dev/null; wait "$dp" 2>/dev/null
  no_core "compile child"
  if command -v coredumpctl >/dev/null 2>&1; then
    [ "$(coredumpctl list --no-pager 2>/dev/null | grep -c restactd)" -le "$COREDUMPS_BEFORE" ] && ok "coredumpctl shows nothing new for restactd" || bad "coredumpctl shows a new restactd dump"
  fi
}

# ------------------------------------------------------------------------------------------ probe
probe_boot() { # probe_boot <fail-kind> <override|none> -> 0 when the host boots
  AUTH=0; ISO=
  local ov=(); [ "$2" = override ] && ov=(RESTACT_COMPILE_ALLOW_UNENFORCED=1)
  start_host pr RESTACT_TEST_COMPILE_PROBE_FAIL="$1" "${ov[@]}"
}
probe_rows() {
  say "probe: a failed probe refuses boot; the override covers two checks"
  local t0 end
  t0=$(mono_s); probe_boot not-enforced none && bad "not-enforced without the override booted" || {
    [ $(( $(mono_s) - t0 )) -le 15 ] && ok "not-enforced: the host exits within 15 s" || bad "not-enforced: took too long to exit"
    grep -qi 'not enforced' "$LOG" && grep -q 'RESTACT_COMPILE_ALLOW_UNENFORCED' "$LOG" && ok "its output names the check and the override" || bad "output lacks the check or the override: $(tail -3 "$LOG")"
    test_host_port_in_use "$RESTACT_TEST_PORT" && bad "something listens after a refused boot" || ok "nothing listens on the port"; }
  stop_host
  probe_boot not-enforced override && {
    grep -qi 'NOT ENFORCED' "$LOG" && ok "override: the boot line says NOT ENFORCED" || bad "override: no NOT ENFORCED boot line"
    grep -qiE 'ERROR.*not enforced|not enforced.*override' "$LOG" && ok "override: an error-level warning names the check" || bad "override: no error-level warning"
    [ "$(st "$(dep "$DEMO" pr:demo)")" = 201 ] && ok "override: the demo deploys 201" || bad "override: the demo did not deploy"; } || bad "not-enforced with the override did not boot: $(tail -3 "$LOG")"
  stop_host
  probe_boot broken-probe override && bad "broken-probe with the override booted" || { grep -qi 'broken probe' "$LOG" && grep -qi 'does not cover' "$LOG" && ok "a broken probe refuses even with the override, and says it is not covered" || bad "broken-probe refusal lacks the check name or the 'does not cover' sentence: $(tail -3 "$LOG")"; }
  stop_host
  probe_boot could-not-commit override && { grep -qi 'could not commit' "$LOG" && ok "could-not-commit with the override boots, check named" || bad "could-not-commit boot does not name the check"; } || bad "could-not-commit with the override did not boot"
  stop_host
  probe_boot fingerprint override && bad "fingerprint with the override booted" || { grep -qi 'does not cover' "$LOG" && ok "fingerprint refuses even with the override, and says it is not covered" || bad "fingerprint refusal lacks the 'does not cover' sentence: $(tail -3 "$LOG")"; }
  stop_host
  probe_boot no-answer override && bad "no-answer with the override booted" || ok "no-answer refuses even with the override"
  stop_host
  AUTH=0; ISO=
  start_host pm RESTACT_COMPILE_ALLOW_UNENFORCED=maybe && bad "RESTACT_COMPILE_ALLOW_UNENFORCED=maybe booted" || { grep -q 'RESTACT_COMPILE_ALLOW_UNENFORCED' "$LOG" && ok "a malformed override refuses boot naming the variable" || bad "malformed override refusal does not name the variable"; }
  stop_host
}

# --------------------------------------------------------------------------------------- lazy compile
# A stored component's first use compiles in the child like a deploy does (ADR-0164). Under isolation the first use is
# the parent's compile for a worker's ask, which the isolation rows below cover, and isolation refuses a cache that is
# off, so these rows run in process only.
lazy_500_row() {
  local r
  r=$(curl -gs -o "$RUN_DIR/lz.body" -D "$RUN_DIR/lz.hdr" -w '%{http_code}' --max-time 60 -X POST --data-binary 'echo hi' "$B/act/lz:run")
  [ "$r" = 500 ] && ok "first use of the stored shape answers 500 at a 128 MiB ceiling" || bad "wanted 500, got $r: $(cat "$RUN_DIR/lz.body")"
  grep -q "the stored component could not be compiled within this host's compile limits" "$RUN_DIR/lz.body" && grep -q 'internal' "$RUN_DIR/lz.body" && ok "the body is internal with the stored-component detail" || bad "body lacks the stored-component detail: $(cat "$RUN_DIR/lz.body")"
  line_has 'compile refused: class=memory origin=lazy' && ok "the host log has the lazy refusal line" || bad "no 'compile refused: class=memory origin=lazy' line in the host log"
  sample_children "$RUN_DIR/lzpeak"
  r=$(curl -gs -o /dev/null -w '%{http_code}' --max-time 60 -X POST --data-binary 'echo hi' "$B/act/lz:run")
  sleep 0.3; stop_sampler "$RUN_DIR/lzpeak"
  [ "$r" = 500 ] && ok "the second use answers 500" || bad "second use answered $r"
  [ "$(cat "$RUN_DIR/lzpeak" 2>/dev/null || echo 99)" -eq 0 ] && ok "the second use spawned no compile child" || bad "the second use spawned a compile child"
  no_core "lazy refusal"
  stop_host
}

lazy_rows() {
  [ -z "${ISO:-}" ] || { echo "  note: lazy rows run in-process only (the isolation rows below cover a worker's ask)"; return; }
  say "lazy: a stored component over the ceiling answers 500 and is remembered"
  AUTH=0
  # The design's fixture is the demo at a 128 MiB ceiling. A deploy at that ceiling shows whether the demo breaches it.
  start_host lz RESTACT_COMPILE_MAX_MEMORY_MB=128 RESTACT_COMPILE_CACHE_DIR=off || { bad "lazy probe host did not boot"; return; }
  if [ "$(st "$(dep "$DEMO" lzprobe:run)")" = 201 ]; then
    echo "  note: the demo compiles inside 128 MiB, so no stored component here can breach the ceiling; the 500 row is covered by the unit cells"
    stop_host
  else
    stop_host
    start_host lz || { bad "lazy host did not boot"; return; }
    [ "$(st "$(dep "$DEMO" lz:run)")" = 201 ] || { bad "setup deploy of the demo: $(body lz:run)"; return; }
    stop_host
    REUSE=1 start_host lz RESTACT_COMPILE_MAX_MEMORY_MB=128 RESTACT_COMPILE_CACHE_DIR=off || { REUSE=; bad "lazy host did not restart"; return; }
    REUSE=
    lazy_500_row
  fi

  say "lazy: a cached verb answers while another sha's first use is compiling"
  local pause="$RUN_DIR/lzpause" pid code
  mkdir -p "$pause"
  start_host lh || { bad "lazy hold host did not boot"; return; }
  [ "$(st "$(dep "$DEMO" lh:a)")" = 201 ] && [ "$(st "$(dep "$ALT" lh:b)")" = 201 ] || { bad "setup deploys: $(body lh:a) $(body lh:b)"; return; }
  stop_host
  find "$CACHE" -name "$(sha256sum "$DEMO" | cut -d' ' -f1).cwasm" -delete
  [ -n "$(entry_of "$ALT")" ] || { bad "the second verb's cache entry is missing, so the row proves nothing"; return; }
  REUSE=1 start_host lh RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR="$pause" || { REUSE=; bad "lazy hold host did not restart"; return; }
  REUSE=
  touch "$pause/arm"
  ( curl -gs -o "$RUN_DIR/lh.a" -w '%{http_code}' --max-time 90 -X POST --data-binary 'echo hi' "$B/act/lh:a" >"$RUN_DIR/lh.a.code" ) & pid=$!
  local t=0; while [ ! -e "$pause/reached" ] && [ $t -lt 100 ]; do sleep 0.1; t=$((t+1)); done
  if [ -e "$pause/reached" ]; then
    ok "the hook fired: the first use's compile child is parked in its hand-off"
    code=$(curl -gs -o /dev/null -w '%{http_code}' --max-time 3 -X POST --data-binary 'x' "$B/act/lh:b")
    case "$code" in 2??|4??) ok "a cached verb answers ($code) while the other sha compiles";; *) bad "the cached verb answered '$code' while another sha's first use compiled";; esac
    [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 1 "$B/healthz")" = 200 ] && ok "/healthz answers while the compile is parked" || bad "/healthz did not answer"
  else
    bad "RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR never fired on a first use: the lazy compile is not in the child; the row proves nothing"
  fi
  touch "$pause/release"; wait "$pid"
  [ "$(cat "$RUN_DIR/lh.a.code" 2>/dev/null)" = 200 ] && ok "the parked first use answers 200 once released" || bad "the parked first use answered $(cat "$RUN_DIR/lh.a.code" 2>/dev/null)"
  stop_host
}


# ----------------------------------------------------------- isolation: the parent compiles for its workers
# Under isolation a worker holds no cache root and compiles nothing: it asks the parent for each component over the
# artifact channel, and the parent compiles a miss in the memory-capped child inside its own slot pool, whose lock files
# sit under the cache root (ADR-0164 D4, ADR-0180). RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR parks the compile child's
# hand-off in the parent, so a row can look at the process tree and the lock while it is held; if it never fires, the
# parent did not compile.
slot_locked() { # slot_locked: some slots/<instance>/compile-*.lock under $CACHE is held by another descriptor
  local f
  for f in "$CACHE"/slots/*/compile-*.lock; do [ -e "$f" ] && ! flock -n "$f" true 2>/dev/null && return 0; done
  return 1
}
slot_holder_pids() { # the pids /proc/locks names as holding a slot file under $CACHE
  local f ino
  for f in "$CACHE"/slots/*/compile-*.lock; do
    [ -e "$f" ] || continue
    ino=$(stat -c %i "$f"); test_host_lock_rows | awk -v i=":$ino " 'index($0, i) { print $5 }'
  done
}
grandchildren() { # the children of the host's children: always none, since the parent compiles
  local w n=0
  for w in $(pgrep -P "$HOST" 2>/dev/null); do n=$((n + $(pgrep -P "$w" 2>/dev/null | wc -l))); done
  echo "$n"
}
iso_compile_rows() {
  [ -n "${ISO:-}" ] || return 0
  say "isolation: the parent alone compiles a worker's cold component, in its own compile child under its own slot files${PGLEG:+ (PostgreSQL)}"
  AUTH=0
  local pause pid t=0 tag="ic${PGLEG:+pg}"
  start_host "$tag" || { bad "isolation compile host did not boot: $(tail -3 "$LOG")"; return; }
  pause="$CACHE/ispause${PGLEG:+pg}"; mkdir -p "$pause"; rm -f "${pause:?}"/*
  [ "$(st "$(dep "$DEMO" "$tag:run")")" = 201 ] || { bad "setup deploy of the demo: $(body "$tag:run")"; return; }
  [ -n "$(entry_of "$DEMO")" ] || { bad "the deploy left no cache entry, so the row proves nothing"; return; }
  stop_host
  find "$CACHE" -name "$(sha256sum "$DEMO" | cut -d' ' -f1).cwasm" -delete
  [ -z "$(entry_of "$DEMO")" ] || { bad "could not delete the demo's cache entry"; return; }
  REUSE=1 start_host "$tag" RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR="$pause" || { REUSE=; bad "isolation compile host did not restart"; return; }
  REUSE=
  touch "$pause/arm"
  ( curl -gs -o "$RUN_DIR/ic.body" -w '%{http_code}' --max-time 90 -X POST --data-binary 'echo hi' "$B/act/$tag:run" >"$RUN_DIR/ic.code" ) & pid=$!
  while [ ! -e "$pause/reached" ] && [ $t -lt 100 ]; do sleep 0.1; t=$((t+1)); done
  if [ -e "$pause/reached" ]; then
    ok "the hook fired: the parent's compile child is parked in its hand-off"
    # The worker waits on the parent's reply, so the host has two children (the worker and its compile child) and the
    # worker has none: had the worker compiled, the host would have one child and the worker one.
    local n; for n in $(seq 1 50); do [ "$(children)" -ge 2 ] && break; sleep 0.1; done
    [ "$(grandchildren)" -eq 0 ] && ok "no worker has a child" || bad "a worker has a child: it compiled in its own process"
    [ "$(children)" -ge 2 ] && ok "the host has a worker and, beside it, the compile child" || bad "the host has $(children) children while the hand-off is parked (want a worker and a compile child)"
    # The restart reuses the cache root, so the first boot's instance is still there: exited, but under the
    # sweep's 60 s age, so kept. Pick the instance whose alive lock the live host holds.
    local inst="" d
    for d in "$CACHE"/slots/*/; do
      d=${d%/}; [ -f "$d/alive" ] && ! flock -n "$d/alive" true 2>/dev/null && { inst=${d##*/}; break; }
    done
    [ -n "$inst" ] && ok "the host made its instance directory under the cache root's slots/ and holds its alive lock" || bad "no $CACHE/slots/<instance>/alive is locked by the live host"
    slot_locked && ok "a compile slot file is locked while the child compiles" || bad "no slot file under $CACHE/slots is locked while the parent's compile child runs"
    # A flock's pid in /proc/locks names the process that took the lock, so this proves the parent took the slot and no worker did.
    [ "$(slot_holder_pids | sort -u)" = "$HOST" ] && ok "the slot is held by the parent itself" || bad "the slot is held by '$(slot_holder_pids | sort -u | tr '\n' ' ')', not the parent ($HOST)"
  else
    bad "RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR never fired under isolation: the parent did not compile the stored component in its compile child"
  fi
  touch "$pause/release"; wait "$pid"
  [ "$(cat "$RUN_DIR/ic.code" 2>/dev/null)" = 200 ] && ok "the invocation answers 200 once the compile ends" || bad "the invocation answered $(cat "$RUN_DIR/ic.code" 2>/dev/null): $(cat "$RUN_DIR/ic.body" 2>/dev/null)"
  [ -n "$(entry_of "$DEMO")" ] && ok "the cache entry came back" || bad "the parent's compile left no cache entry"
  slot_locked && bad "a slot file is still locked after the compile" || ok "the slot is free again"
  no_core "isolation compile"
  stop_host
}

# Four workers ask for one cold component at once: the parent compiles it once and answers the rest from the entry it
# stored. The hook stays armed and released, and writes `reached` at every hand-off, so a second compile would bring
# the file back after it is removed.
iso_once_row() {
  [ -n "${ISO:-}" ] || return 0
  say "isolation: four workers asking for one cold component cause one compile${PGLEG:+ (PostgreSQL)}"
  AUTH=0
  local pause pid t=0 tag="io${PGLEG:+pg}" pids=() i
  start_host "$tag" || { bad "one-compile host did not boot: $(tail -3 "$LOG")"; return; }
  pause="$CACHE/oncepause${PGLEG:+pg}"; mkdir -p "$pause"; rm -f "${pause:?}"/*
  [ "$(st "$(dep "$DEMO" "$tag:run")")" = 201 ] || { bad "setup deploy of the demo: $(body "$tag:run")"; return; }
  stop_host
  find "$CACHE" -name "$(sha256sum "$DEMO" | cut -d' ' -f1).cwasm" -delete
  [ -z "$(entry_of "$DEMO")" ] || { bad "could not delete the demo's cache entry"; return; }
  REUSE=1 start_host "$tag" RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR="$pause" || { REUSE=; bad "one-compile host did not restart"; return; }
  REUSE=
  touch "$pause/arm"
  for i in 1 2 3 4; do
    ( curl -gs -o /dev/null -w '%{http_code}' --max-time 90 -X POST --data-binary 'echo hi' "$B/act/$tag:run" >"$RUN_DIR/io.code.$i" ) & pids+=($!)
  done
  while [ ! -e "$pause/reached" ] && [ $t -lt 100 ]; do sleep 0.1; t=$((t+1)); done
  if [ -e "$pause/reached" ]; then
    ok "the hook fired: the parent's one compile is parked"
    sleep 1
    [ "$(grandchildren)" -eq 0 ] && ok "no worker has a compile child while four ask" || bad "a compile child sits under a worker"
    local n; for n in $(seq 1 100); do [ "$(children)" -ge 5 ] && break; sleep 0.1; done
    sleep 0.5
    [ "$(children)" -eq 5 ] && ok "four workers and exactly one compile child" || bad "$(children) children of the host (want four workers and one compile child)"
    rm -f "$pause/reached"
  else
    bad "RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR never fired: the row proves nothing"
  fi
  touch "$pause/release"
  for pid in "${pids[@]}"; do wait "$pid"; done
  local good=0; for i in 1 2 3 4; do [ "$(cat "$RUN_DIR/io.code.$i" 2>/dev/null)" = 200 ] && good=$((good+1)); done
  [ "$good" -eq 4 ] && ok "all four invocations answer 200" || bad "only $good of four invocations answered 200"
  [ ! -e "$pause/reached" ] && ok "no second compile reached the hand-off after the first" || bad "a second compile ran for a component the first had stored"
  [ -n "$(entry_of "$DEMO")" ] && ok "the entry is stored" || bad "the compile left no cache entry"
  no_core "isolation one compile"
  stop_host
}

# A boot sweeps the slot directories of a host that has exited, and only those: a live host's alive lock is
# held, a freshly opened alive file is under 60 s old.
iso_sweep_row() {
  [ -n "${ISO:-}" ] || return 0
  [ -z "${PGLEG:-}" ] || return 0
  say "isolation: a boot sweeps a dead host's slot directory and spares a live or a fresh one's"
  AUTH=0
  start_host sw || { bad "sweep host did not boot"; return; }
  stop_host
  local d id holder=
  for id in dead live fresh; do
    d=$(printf '%s' "$id" | sha256sum | cut -c1-32)
    mkdir -p "$CACHE/slots/$d"; : >"$CACHE/slots/$d/compile-0.lock"; : >"$CACHE/slots/$d/alive"
    eval "D_$id=$d"
    [ "$id" = fresh ] || touch -d '3 minutes ago' "$CACHE/slots/$d/alive"
  done
  # The lock is taken on a descriptor and sleep replaces the subshell, so $holder is the lock holder itself and the kill
  # below frees it; `flock FILE sleep` would leave its sleep child holding the lock and stdout after the kill.
  ( exec 9<"$CACHE/slots/$D_live/alive"; flock -x 9; exec sleep 120 ) & holder=$!
  sleep 0.5
  REUSE=1 start_host sw || { REUSE=; kill "$holder" 2>/dev/null; bad "sweep host did not restart"; return; }
  REUSE=
  [ ! -e "$CACHE/slots/$D_dead" ] && ok "a dead host's slot directory is gone" || bad "the dead host's directories survived the boot"
  [ -f "$CACHE/slots/$D_live/compile-0.lock" ] && ok "a live host's slot directory is untouched" || bad "a live host's directories were removed"
  [ -f "$CACHE/slots/$D_fresh/compile-0.lock" ] && ok "a fresh alive file's slot directory is untouched" || bad "a fresh host's directories were removed"
  [ "$(ls "$CACHE/slots" | wc -l)" -ge 4 ] && ok "the booting host made its own instance beside them" || bad "no instance directory for the booting host"
  kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null
  stop_host
}


# One cold component's compile is parked in the only slot, so another cold component's call is refused as busy. The
# refusal happens in the parent and the worker answers it, so its Retry-After has to cross the worker's reply (ADR-0164 D4).
iso_busy_row() {
  [ -n "${ISO:-}" ] || return 0
  [ -z "${PGLEG:-}" ] || return 0
  say "isolation: a cold component that finds no compile slot answers 503 with Retry-After"
  AUTH=0
  local pause pid t=0 r f
  start_host ib || { bad "busy host did not boot: $(tail -3 "$LOG")"; return; }
  pause="$CACHE/busypause"; mkdir -p "$pause"
  [ "$(st "$(dep "$DEMO" ib:a)")" = 201 ] && [ "$(st "$(dep "$ALT" ib:b)")" = 201 ] || { bad "setup deploys: $(body ib:a) $(body ib:b)"; return; }
  stop_host
  for f in "$DEMO" "$ALT"; do
    find "$CACHE" -name "$(sha256sum "$f" | cut -d' ' -f1).cwasm" -delete
    [ -z "$(entry_of "$f")" ] || { bad "could not delete a cache entry"; return; }
  done
  REUSE=1 start_host ib RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR="$pause" || { REUSE=; bad "busy host did not restart"; return; }
  REUSE=
  touch "$pause/arm"
  ( curl -gs -o /dev/null -w '%{http_code}' --max-time 90 -X POST --data-binary 'echo hi' "$B/act/ib:a" >"$RUN_DIR/ib.a.code" ) & pid=$!
  while [ ! -e "$pause/reached" ] && [ $t -lt 100 ]; do sleep 0.1; t=$((t+1)); done
  if [ -e "$pause/reached" ]; then
    r=$(curl -gs -o "$RUN_DIR/ib.body" -D "$RUN_DIR/ib.hdr" -w '%{http_code}' --max-time 60 -X POST --data-binary 'x' "$B/act/ib:b")
    [ "$r" = 503 ] && grep -q 'the host is busy compiling; retry later' "$RUN_DIR/ib.body" && ok "the second cold component answers the busy 503" || bad "wanted the busy 503, got $r: $(cat "$RUN_DIR/ib.body")"
    tr -d '\r' <"$RUN_DIR/ib.hdr" | grep -qiE '^retry-after: [1-9][0-9]*$' && ok "the busy 503 carries Retry-After" || bad "the busy 503 has no Retry-After"
  else
    bad "RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR never fired: the row proves nothing"
  fi
  touch "$pause/release"; wait "$pid"
  [ "$(cat "$RUN_DIR/ib.a.code" 2>/dev/null)" = 200 ] && ok "the parked call answers 200 once released" || bad "the parked call answered $(cat "$RUN_DIR/ib.a.code" 2>/dev/null)"
  no_core "isolation busy"
  stop_host
}

# A stored component that breaches a lowered ceiling. rr2's shapes never reach storage (a deploy needs an `invoke` export),
# and the demo compiles inside the 128 MiB floor. verb_live_4k is a real verb that carries one function costly to compile:
# it deploys at the default ceiling and breaches 128 MiB. Staged under isolation: deploy at the defaults, restart at 128 MiB
# with the cache entry gone (isolation needs the cache on, so the entry is deleted, not the cache turned off), invoke.
iso_500_row() {
  [ -n "${ISO:-}" ] || return 0
  [ -z "${PGLEG:-}" ] || return 0
  say "isolation: a stored component that breaches the ceiling answers 500 from a worker, and a second use spawns no child"
  AUTH=0
  local f; f="$(shape verb_live_4k 7)"
  start_host i5 || { bad "500 row host did not boot"; return; }
  [ "$(st "$(dep "$f" i5:run)")" = 201 ] || { bad "the verb did not deploy at the default ceiling, so the row stages nothing: $(body i5:run)"; return; }
  stop_host
  find "$CACHE" -name "$(sha256sum "$f" | cut -d' ' -f1).cwasm" -delete
  [ -z "$(entry_of "$f")" ] || { bad "could not delete the verb's cache entry"; return; }
  REUSE=1 start_host i5 RESTACT_COMPILE_MAX_MEMORY_MB=128 || { REUSE=; bad "500 row host did not restart"; return; }
  REUSE=
  local r; r=$(curl -gs -o "$RUN_DIR/i5.body" -w '%{http_code}' --max-time 60 -X POST --data-binary 'echo hi' "$B/act/i5:run")
  [ "$r" = 500 ] && ok "first use answers 500 at a 128 MiB ceiling" || bad "wanted 500, got $r: $(cat "$RUN_DIR/i5.body")"
  grep -q "the stored component could not be compiled within this host's compile limits" "$RUN_DIR/i5.body" && grep -q 'internal' "$RUN_DIR/i5.body" && ok "the body is internal with the stored-component detail" || bad "body lacks the stored-component detail: $(cat "$RUN_DIR/i5.body")"
  [ -z "$(entry_of "$f")" ] && ok "a refused compile left no cache entry" || bad "a cache entry exists for the refused component"
  local peak=0 n pid
  # The compile child is the parent's: beside the one worker a second child is a compile, and a worker's child never exists.
  ( for _ in $(seq 1 100); do n=$(children); [ "$(grandchildren)" -gt 0 ] && n=99; [ "$n" -gt "$peak" ] && peak=$n; echo "$peak" >"$RUN_DIR/i5.peak"; sleep 0.05; done ) & pid=$!
  r=$(curl -gs -o /dev/null -w '%{http_code}' --max-time 60 -X POST --data-binary 'echo hi' "$B/act/i5:run")
  wait "$pid"
  [ "$r" = 500 ] && ok "the second use answers 500" || bad "second use answered $r"
  [ "$(cat "$RUN_DIR/i5.peak" 2>/dev/null || echo 99)" -le 1 ] && ok "the second use spawned no compile child (the parent remembered the refusal)" || bad "the second use spawned a compile child"
  [ "$(grep -c 'compile refused: class=memory origin=lazy' "$LOG")" = 1 ] && ok "the parent compiled and refused once: one refusal line after two uses" || bad "want one 'compile refused: class=memory origin=lazy' line, found $(grep -c 'compile refused: class=memory origin=lazy' "$LOG")"
  no_core "isolation 500"
  stop_host
}

# ---------------------------------------------------------------------- isolation needs the cache
isolation_row() {
  say "isolation: the compile cache is required"
  AUTH=0; ISO=process
  start_host iso RESTACT_COMPILE_CACHE_DIR=off && bad "isolation with the compile cache off booted" || {
    grep -q 'RESTACT_ISOLATION' "$LOG" && grep -q 'RESTACT_COMPILE_CACHE_DIR' "$LOG" && ok "refused at boot, naming RESTACT_ISOLATION and RESTACT_COMPILE_CACHE_DIR" || bad "refusal does not name both variables: $(tail -3 "$LOG")"
    test_host_port_in_use "$RESTACT_TEST_PORT" && bad "something listens after the refusal" || ok "nothing listens on the port"; }
  ISO=
  stop_host
}

if [ -z "$PG_ONLY" ]; then
  for ISO in "" process; do
    backend "${ISO:-inproc}" || continue
    want host_a && { host_a; hit_row; }
    want cpu && cpu_row
    want host_b && host_b
    want ceiling && ceiling_row
    want loaded && loaded_row
    want deadline && deadline_row
    want queue && queue_rows
    want property && { property_rows; property_burst_rows; property_nocache_rows; }
    want reset && { reset_rows; reset_default_rows; reset_tight_window_row; reset_timeout_row; reset_refused_row; }
    want charge && charge_rows
    want core && core_rows
    want lazy && lazy_rows
    want isocompile && { iso_compile_rows; iso_once_row; iso_sweep_row; iso_busy_row; iso_500_row; }
  done
  ISO=
  if backend process; then
    { [ -z "$ROWS" ] || want probe; } && probe_rows
    [ -z "$ROWS" ] && isolation_row
  fi
fi
if [ -n "$PG_URL" ] && ! backend inproc; then
  : # the inproc entry runs the PostgreSQL leg
elif [ -n "$PG_URL" ]; then
  PGLEG=1; PSUF="pg$$"; ISO=; charge_rows
  ISO=process; want isocompile && { iso_compile_rows; iso_once_row; }; ISO=
  PGLEG=; PSUF=
else
  [ -n "$PG_ONLY" ] && { echo "RESTACT_COMPILE_CEILING_PG_ONLY needs RESTACT_DATABASE_URL"; exit 2; }
  echo "  note: RESTACT_DATABASE_URL is unset, so the PostgreSQL charge leg did not run (scripts/postgres-test.sh runs it)"
fi
stop_host

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
