#!/usr/bin/env bash
# Informational benchmark of the invocation path. NOT a pass/fail test.
#
# Measures, on the machine it runs on:
#   1. per-call latency (p50/p99) and throughput of one POST action per tier (compiled Rust,
#      JavaScript, Python), in-process and under RESTACT_ISOLATION=process;
#   2. cold paths: the first call after a fresh upload, and the first call after a host restart,
#      with and without the compile cache;
#   3. host memory: idle RSS and peak RSS under N concurrent calls, so memory per concurrent call
#      can be derived (under process isolation the workers' RSS is added).
# Every verb does the same work: it counts the words of a short body.
#
# Needs `oha` (the load generator), `jq`, `curl` and `python3`. The JavaScript and Python tiers
# need their runner components (scripts/build-js-runner.sh, scripts/build-py-runner.sh, or
# RESTACT_JS_RUNNER_WASM / RESTACT_PY_RUNNER_WASM); a tier whose runner is missing is skipped.
#
# Usage:  ./scripts/bench-invoke.sh [requests] [concurrency] [runs]   (defaults 20000 8 3)
# Env:    BENCH_OUT=<file>   raw tab-separated results (default: a temp file, path printed)
#         BENCH_SKIP_BUILD=1 use the existing target/release/restactd
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
for t in oha jq curl python3; do
  command -v "$t" >/dev/null 2>&1 || { echo "this benchmark needs $t"; exit 2; }
done

N="${1:-20000}"
C="${2:-8}"
RUNS="${3:-3}"
WORK="$(mktemp -d)"
OUT="${BENCH_OUT:-$WORK/results.tsv}"
RUST_WASM=examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm
HOST_BIN=target/release/restactd
export RESTACT_JS_RUNNER_WASM="${RESTACT_JS_RUNNER_WASM:-$ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm}"
export RESTACT_PY_RUNNER_WASM="${RESTACT_PY_RUNNER_WASM:-$ROOT/examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"

if [ -z "${BENCH_SKIP_BUILD:-}" ]; then
  echo "building release host + Rust verb..."
  cargo build --release -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
  ( cd examples/word-count-sdk && cargo build --release --target wasm32-wasip2 >/dev/null 2>&1 ) \
    || { echo "verb build failed"; exit 2; }
fi

. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)
test_host_preflight
B="localhost:$RESTACT_TEST_PORT"
HOST=''
CACHE="$WORK/cache"
BODY="$WORK/body.txt"
printf 'the quick brown fox jumps over the lazy dog' > "$BODY"
printf 'section\tmode\tverb\trun\tmetric\tvalue\tload1\n' > "$OUT"

stop_host() {
  [ -n "$HOST" ] && kill "$HOST" 2>/dev/null && wait "$HOST" 2>/dev/null
  test_host_kill_port >/dev/null 2>&1
  HOST=''
}
trap 'stop_host; [ -z "${BENCH_OUT:-}" ] || rm -rf "$WORK"' EXIT

load1() { cut -d' ' -f1 /proc/loadavg; }
rec() { printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5" "$6" "$(load1)" >> "$OUT"; }

# start_host MODE CACHE_DIR  (MODE: inproc|process; CACHE_DIR may be "off")
start_host() {
  local mode="$1" cache="$2"
  rm -rf "$WORK/data"; mkdir -p "$WORK/data"
  local env=(RESTACT_DATA_DIR="$WORK/data" RESTACT_COMPILE_CACHE_DIR="$cache" RESTACT_EXAMPLES=0)
  [ "$mode" = process ] && env+=(RESTACT_ISOLATION=process)
  env "${env[@]}" "$HOST_BIN" >"$WORK/host.log" 2>&1 &
  HOST=$!
  for _ in $(seq 1 600); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  echo "host did not start"; exit 2
}
# restart_host MODE CACHE_DIR: same data dir, so the deployed verbs survive
restart_host() {
  local mode="$1" cache="$2"
  stop_host
  local env=(RESTACT_DATA_DIR="$WORK/data" RESTACT_COMPILE_CACHE_DIR="$cache" RESTACT_EXAMPLES=0)
  [ "$mode" = process ] && env+=(RESTACT_ISOLATION=process)
  env "${env[@]}" "$HOST_BIN" >"$WORK/host.log" 2>&1 &
  HOST=$!
  for _ in $(seq 1 600); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  echo "host did not restart"; exit 2
}

JS_SRC='function invoke(input) { return String(input.trim().split(/\s+/).length); }'
PY_SRC='def invoke(input):
    return str(len(input.split()))'

# deploy VERB TIER [SUFFIX]: uploads the tier's source/component as an action; echoes the HTTP code
deploy() {
  local verb="$1" tier="$2" extra="${3:-}"
  case "$tier" in
    rust) cat "$RUST_WASM" ${extra:+"$extra"} > "$WORK/up.wasm"
          curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/wasm' \
            --data-binary @"$WORK/up.wasm" "$B/v1/modules?verb=$verb&kind=action" ;;
    js)   curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: text/javascript' \
            --data-binary "$JS_SRC$extra" "$B/v1/modules?verb=$verb&kind=action&lang=text/javascript" ;;
    py)   curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: text/x-python' \
            --data-binary "$PY_SRC$extra" "$B/v1/modules?verb=$verb&kind=action&lang=text/x-python" ;;
  esac
}
# now_ms: monotonic milliseconds with a fraction
now_ms() { python3 -c 'import time;print(f"{time.monotonic()*1000:.1f}")'; }
# call_ms VERB: one POST, wall milliseconds
call_ms() {
  curl -gs -o /dev/null -w '%{time_total}' -X POST -H 'Content-Type: application/octet-stream' \
    --data-binary @"$BODY" "$B/v1/$1" | awk '{printf "%.2f", $1*1000}'
}
rss_kb() { awk '/^VmRSS/{print $2}' "/proc/$1/status" 2>/dev/null; }
# tree_rss_kb: host plus every descendant (isolation workers)
tree_rss_kb() {
  local total=0 p kb
  for p in $HOST $(pgrep -P "$HOST" 2>/dev/null); do kb="$(rss_kb "$p")"; total=$((total + ${kb:-0})); done
  echo "$total"
}

TIERS=(rust)
[ -f "$RESTACT_JS_RUNNER_WASM" ] && TIERS+=(js) || echo "skip js: no runner at $RESTACT_JS_RUNNER_WASM"
[ -f "$RESTACT_PY_RUNNER_WASM" ] && TIERS+=(py) || echo "skip py: no runner at $RESTACT_PY_RUNNER_WASM"

# ---- 1. latency and throughput ------------------------------------------------------------------
for mode in inproc process; do
  echo "== latency/throughput: $mode, $N requests, concurrency $C, $RUNS runs"
  start_host "$mode" "$CACHE"
  for t in "${TIERS[@]}"; do
    code="$(deploy "bench:$t" "$t")"
    [ "$code" = 201 ] || { echo "deploy $t -> $code"; continue; }
    # warm up: touch the verb enough that pools and caches are in steady state
    oha -n 500 -c "$C" -m POST -T application/octet-stream -D "$BODY" --no-tui "http://$B/v1/bench:$t" >/dev/null 2>&1
    for r in $(seq 1 "$RUNS"); do
      J="$(oha -n "$N" -c "$C" -m POST -T application/octet-stream -D "$BODY" --no-tui --output-format json "http://$B/v1/bench:$t" 2>/dev/null)"
      ok="$(echo "$J" | jq -r '.statusCodeDistribution["200"] // 0')"
      rec lat "$mode" "$t" "$r" ok_of_n "$ok/$N"
      rec lat "$mode" "$t" "$r" p50_ms "$(echo "$J" | jq -r '.latencyPercentiles.p50 * 1000')"
      rec lat "$mode" "$t" "$r" p99_ms "$(echo "$J" | jq -r '.latencyPercentiles.p99 * 1000')"
      rec lat "$mode" "$t" "$r" rps "$(echo "$J" | jq -r '.summary.requestsPerSec')"
    done
  done
  stop_host
done

# ---- 2. cold paths ------------------------------------------------------------------------------
# A unique trailing custom section makes every upload new bytes (a new content hash), so the
# measurement is a real compile, not a repeat of one the host already holds.
custom_section() { # N -> wasm custom section named "bench" holding a distinct payload
  python3 -c 'import sys;n=sys.argv[1].encode();name=b"bench";body=bytes([len(name)])+name+n;sys.stdout.buffer.write(bytes([0,len(body)])+body)' "$1"
}
for mode in inproc process; do
  for cache in on off; do
    cdir="$WORK/cold-cache-$mode"; [ "$cache" = off ] && cdir=off
    rm -rf "$WORK/cold-cache-$mode"
    echo "== cold: $mode, compile cache $cache"
    start_host "$mode" "$cdir"
    for r in $(seq 1 "$RUNS"); do
      custom_section "$r-$mode-$cache" > "$WORK/suffix.bin"
      s="$(now_ms)"; code="$(deploy "cold:rust$r" rust "$WORK/suffix.bin")"; e="$(now_ms)"
      [ "$code" = 201 ] || echo "cold deploy rust -> $code"
      rec cold "$mode/$cache" rust "$r" upload_ms "$(awk -v a="$s" -v b="$e" 'BEGIN{printf "%.1f", b-a}')"
      rec cold "$mode/$cache" rust "$r" first_call_ms "$(call_ms "cold:rust$r")"
      rec cold "$mode/$cache" rust "$r" second_call_ms "$(call_ms "cold:rust$r")"
      for t in js py; do
        case " ${TIERS[*]} " in *" $t "*) ;; *) continue ;; esac
        cm='//'; [ "$t" = py ] && cm='#'
        s="$(now_ms)"; code="$(deploy "cold:$t$r" "$t" "
$cm $r $mode $cache")"; e="$(now_ms)"
        [ "$code" = 201 ] || echo "cold deploy $t -> $code"
        rec cold "$mode/$cache" "$t" "$r" upload_ms "$(awk -v a="$s" -v b="$e" 'BEGIN{printf "%.1f", b-a}')"
        rec cold "$mode/$cache" "$t" "$r" first_call_ms "$(call_ms "cold:$t$r")"
        rec cold "$mode/$cache" "$t" "$r" second_call_ms "$(call_ms "cold:$t$r")"
      done
    done
    # host restart: boot to healthy, then the first call of a stored verb
    for r in $(seq 1 "$RUNS"); do
      stop_host
      s="$(now_ms)"
      restart_host "$mode" "$cdir"
      e="$(now_ms)"
      rec cold "$mode/$cache" - "$r" restart_to_healthy_ms "$(awk -v a="$s" -v b="$e" 'BEGIN{printf "%.1f", b-a}')"
      for t in "${TIERS[@]}"; do
        rec cold "$mode/$cache" "$t" "$r" first_call_after_restart_ms "$(call_ms "cold:${t}1")"
      done
    done
    stop_host
  done
done

# ---- 3. memory ----------------------------------------------------------------------------------
# A fresh host per sample, because the host keeps what it grew to. Idle RSS is read after the verb
# is deployed and called once. Peak RSS is sampled every 20 ms while oha holds C connections open
# for 6 s; per-call memory is (peak at C - peak at 1) / (C - 1). Under process isolation the
# workers' RSS is added.
for mode in inproc process; do
  echo "== memory: $mode"
  start_host "$mode" "$CACHE"; sleep 1
  rec mem "$mode" - 1 bare_idle_rss_mb "$(awk -v k="$(tree_rss_kb)" 'BEGIN{printf "%.1f", k/1024}')"
  stop_host
  for t in "${TIERS[@]}"; do
    for conc in 1 8 64; do
      for r in $(seq 1 "$RUNS"); do
        start_host "$mode" "$CACHE"
        deploy "mem:$t" "$t" >/dev/null; call_ms "mem:$t" >/dev/null; sleep 1
        rec mem "$mode" "$t" "$r" "idle_rss_mb_c$conc" "$(awk -v k="$(tree_rss_kb)" 'BEGIN{printf "%.1f", k/1024}')"
        oha -z 6s -c "$conc" -m POST -T application/octet-stream -D "$BODY" --no-tui "http://$B/v1/mem:$t" >/dev/null 2>&1 &
        LG=$!
        sleep 1.5; peak=0
        while kill -0 "$LG" 2>/dev/null; do
          cur="$(tree_rss_kb)"; [ "$cur" -gt "$peak" ] && peak="$cur"; sleep 0.02
        done
        wait "$LG" 2>/dev/null
        rec mem "$mode" "$t" "$r" "peak_rss_mb_c$conc" "$(awk -v k="$peak" 'BEGIN{printf "%.1f", k/1024}')"
        stop_host
      done
    done
  done
done

echo "raw results: $OUT"
python3 - "$OUT" <<'PY'
import collections, statistics, sys
rows = [l.rstrip("\n").split("\t") for l in open(sys.argv[1])][1:]
g = collections.defaultdict(list)
for sec, mode, verb, run, metric, val, load in rows:
    try: v = (float(val), float(load))
    except ValueError: continue
    g[(sec, mode, verb, metric)].append(v)
print("section mode verb metric  median(n)  max-load1")
for k, v in g.items():
    print(*k, f"{statistics.median(x for x, _ in v):.2f}", f"({len(v)})", f"{max(l for _, l in v):.1f}")
PY
