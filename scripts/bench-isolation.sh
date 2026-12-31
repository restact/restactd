#!/usr/bin/env bash
# Informational benchmark of isolated (RESTACT_ISOLATION=process) invocation against deployment and
# object cardinality (restactd#1798). NOT a pass/fail test and never run in CI.
#
# A point is one host boot over one seeded store. Per point it reports boot time, seeding time (kept out
# of the measurement), isolated-invocation p50/p99 latency and throughput at a fixed small concurrency,
# the parent's RSS, the peak RSS of each worker, and the p50/p99 of every phase of a worker's life
# (RESTACT_WORKER_PHASE_TIMING, INFO events on restact.phase; host/src/phase_timing.rs). Axes, each from the
# baseline of one verb, one digest and no objects:
#   verbs    N routes sharing one component digest
#   digests  N routes with N distinct digests (a custom section appended to one real component, so no
#            build per digest); compare with the verbs point of the same N
#   objects  N objects in the store, seeded as the store writes them (below); the default verb uses none, so its worker
#            skips the object index (set BENCH_WASM to a component that imports the object interface to include it)
#   corner   the largest verb count, digest count and object count together
# on the filesystem store (backend fs) and, with BENCH_BACKENDS="fs pg", PostgreSQL (backend pg), so a
# cost can be attributed to the filesystem store or to the isolation boundary.
#
# Seeding writes what the store writes, never another format: filesystem points copy a template data
# directory created by a booted host, then add deployments.json records, blobs, blob-refs, state files,
# objects.log (a base of 1,000-path lines, then one-path lines up to just under the fold threshold, the worst
# that creates alone leave) and object-counts.json; PostgreSQL points copy a template database and INSERT the same
# rows by SQL. Every point then invokes its last seeded route and reads its last seeded object, and a
# point where either fails is recorded as not measured.
#
# Every point runs warm: seeding leaves the store in the page cache, so the filesystem numbers are not a cold
# start after a reboot. A phase line that reaches stderr corrupted is dropped and counted (lines_dropped).
#
# Linux only: RSS comes from /proc, the storage class from /sys. Needs bash, python3, curl; the
# PostgreSQL leg needs docker and a host built with `--features postgres` (BENCH_PG_BIN).
#
# Usage:  ./scripts/bench-isolation.sh RESULTS_DIR
# Env:    BENCH_AXES="verbs digests objects corner"   axes to run
#         BENCH_BACKENDS="fs"                         "fs", "pg" or "fs pg"
#         BENCH_VERBS="1 100 1000 10000"  BENCH_DIGESTS="100 1000 10000"  BENCH_OBJECTS="0 10000 100000 1000000"
#         BENCH_CORNER="10000 10000 1000000"          verbs, digests, objects
#         BENCH_REQUESTS=200 BENCH_WARMUP=8 BENCH_CONC=4 BENCH_MAX_SECONDS=120   load per point
#         BENCH_PORT=9250 BENCH_PG_PORT=5445          the host's port, the PostgreSQL container's host port
#         BENCH_WORKDIR=<dir>   data dirs (default target/bench-isolation under the checkout; never put big ones in /tmp)
#         BENCH_BIN=<restactd>  the host (default target/release/restactd, else target/debug/restactd)
#         BENCH_PG_BIN=<restactd built --features postgres>
#         BENCH_WASM=<component>  the verb every route runs (default examples/word-count-sdk, build it first)
#         BENCH_KEEP=1          keep each point's data dir and host log
#         BENCH_STORE=<dir>     seed each point once and reuse it: filesystem points keep their store under <dir>,
#                               PostgreSQL points keep their database in the docker volume the script names; a later
#                               run with the same <dir> measures the stored point without seeding it again. Unset
#                               (the default), every point is seeded into a temporary store and deleted after.
#                               A reused store can start colder than a fresh seed; the warm-up absorbs most of it.
#                               Remove a store with rm -rf <dir> and docker volume rm <the volume the script printed>.
#         BENCH_SEED_ONLY=1     with BENCH_STORE, seed the points and stop without measuring, so a large seed can
#                               run outside a quiet window and the measured runs inside it
# Output: RESULTS_DIR/points.jsonl (one JSON line per point), summary.txt, env.json.
# One axis alone, for example the distinct-digest axis, on the filesystem store and then on both stores:
#   BENCH_AXES=digests ./scripts/bench-isolation.sh target/bench-digests
#   BENCH_AXES=digests BENCH_BACKENDS="fs pg" BENCH_PG_BIN=target/pg/release/restactd ./scripts/bench-isolation.sh target/bench-digests
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
HELPER="$ROOT/scripts/lib/bench_isolation.py"
PY() { python3 -I "$HELPER" "$@"; }

[ $# -eq 1 ] || { awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; exit 2; }
RESULTS="$1"
mkdir -p "$RESULTS" || exit 2
RESULTS="$(cd "$RESULTS" && pwd)"
for t in python3 curl; do command -v "$t" >/dev/null 2>&1 || { echo "this benchmark needs $t"; exit 2; }; done

AXES="${BENCH_AXES:-verbs digests objects corner}"
BACKENDS="${BENCH_BACKENDS:-fs}"
VERBS="${BENCH_VERBS:-1 100 1000 10000}"
DIGESTS="${BENCH_DIGESTS:-100 1000 10000}"
OBJECTS="${BENCH_OBJECTS:-0 10000 100000 1000000}"
CORNER="${BENCH_CORNER:-10000 10000 1000000}"
REQUESTS="${BENCH_REQUESTS:-200}"
WARMUP="${BENCH_WARMUP:-8}"
CONC="${BENCH_CONC:-4}"
MAX_SECONDS="${BENCH_MAX_SECONDS:-120}"
PORT="${BENCH_PORT:-9250}"
PG_PORT="${BENCH_PG_PORT:-5445}"
WORK="${BENCH_WORKDIR:-$ROOT/target/bench-isolation}"
WASM="${BENCH_WASM:-$ROOT/examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm}"
if [ -n "${BENCH_BIN:-}" ]; then BIN="$BENCH_BIN"
elif [ -x "$ROOT/target/release/restactd" ]; then BIN="$ROOT/target/release/restactd"
else BIN="$ROOT/target/debug/restactd"; fi
PG_BIN="${BENCH_PG_BIN:-}"
STORE="${BENCH_STORE:-}"
SEED_ONLY="${BENCH_SEED_ONLY:-}"
PG_IMAGE='postgres:16@sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084'

[ -x "$BIN" ] || { echo "no host binary at $BIN (cargo build --release -p restactd, or set BENCH_BIN)"; exit 2; }
[ -f "$WASM" ] || { echo "no component at $WASM (cd examples/word-count-sdk && cargo build --release --target wasm32-wasip2, or set BENCH_WASM)"; exit 2; }
case "$WORK" in /tmp|/tmp/*) echo "BENCH_WORKDIR must not be under /tmp (the per-user quota is small): $WORK"; exit 2 ;; esac
[ -z "$SEED_ONLY" ] || [ -n "$STORE" ] || { echo "BENCH_SEED_ONLY needs BENCH_STORE"; exit 2; }
PG_VOLUME=''
if [ -n "$STORE" ]; then
  case "$STORE" in /tmp|/tmp/*) echo "BENCH_STORE must not be under /tmp (the per-user quota is small): $STORE"; exit 2 ;; esac
  mkdir -p "$STORE" || exit 2
  STORE="$(cd "$STORE" && pwd)"
  # One volume per store directory, so two stores never share a database cluster.
  PG_VOLUME="restact-bench-store-$(printf '%s' "$STORE" | sha256sum | cut -c1-12)"
fi
case " $BACKENDS " in *" pg "*)
  [ -x "$PG_BIN" ] || { echo "the pg backend needs BENCH_PG_BIN (a restactd built with --features postgres)"; exit 2; }
  command -v docker >/dev/null 2>&1 || { echo "the pg backend needs docker"; exit 2; } ;;
esac
port_in_use() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
port_in_use "$PORT" && { echo "port $PORT is already in use; set BENCH_PORT"; exit 2; }
mkdir -p "$WORK" || exit 2
WORK="$(cd "$WORK" && pwd)"
RUN="$(mktemp -d "$WORK/run.XXXXXX")" || exit 2

HOST=''
PG_CONTAINER=''
CACHE_ROOT="$RUN/cc"
: > "$RESULTS/points.jsonl"

stop_host() {
  [ -n "$HOST" ] || return 0
  kill "$HOST" 2>/dev/null
  local i=0
  while kill -0 "$HOST" 2>/dev/null && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i + 1)); done
  kill -9 "$HOST" 2>/dev/null
  wait "$HOST" 2>/dev/null
  HOST=''
}
cleanup() {
  stop_host
  [ -n "$PG_CONTAINER" ] && docker rm -f "$PG_CONTAINER" >/dev/null 2>&1
  if [ -z "${BENCH_KEEP:-}" ] && [ -d "$RUN" ]; then rm -rf -- "$RUN"; fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

say() { echo "[bench-isolation] $*" >&2; }

# start_host BIN DATA_DIR|"" DATABASE_URL|"" LOGPREFIX [process|inproc]
start_host() {
  local bin="$1" data="$2" url="$3" log="$4" iso="${5:-process}"
  local cc
  cc="$CACHE_ROOT/$(basename "$log")"
  rm -rf -- "$cc"; mkdir -p "$cc"
  local envs
  envs=("RESTACT_BIND=127.0.0.1:$PORT" "RESTACT_WORKER_PHASE_TIMING=1" "RESTACT_COMPILE_CACHE_DIR=$cc")
  [ "$iso" = process ] && envs+=("RESTACT_ISOLATION=process")
  # The phase lines are INFO events on restact.phase; an inherited narrower filter must still admit them.
  [ -n "${RESTACT_LOG:-}" ] && envs+=("RESTACT_LOG=$RESTACT_LOG,restact.phase=info")
  if [ -n "$url" ]; then envs+=("RESTACT_DATABASE_URL=$url" "RESTACT_PG_ALLOW_PLAINTEXT=1"); else envs+=("RESTACT_DATA_DIR=$data"); fi
  env "${envs[@]}" "$bin" >"$log.out" 2>"$log.err" &
  HOST=$!
}

# wait_ready T0 -> JSON, nonzero when the host did not come up
wait_ready() { PY wait-ready --port "$PORT" --t0 "$1" --pid "$HOST" --timeout "${BENCH_BOOT_TIMEOUT:-1800}"; }

deploy_base() {
  curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/wasm' --data-binary "@$WASM" \
    "http://127.0.0.1:$PORT/act/modules?verb=bench:a&kind=action"
}

# A host that has booted once on an empty store: its identity key, format file and one deployed verb.
make_fs_template() {
  local data="$RUN/template/data"
  mkdir -p "$data"
  start_host "$BIN" "$data" "" "$RUN/template" inproc
  wait_ready "$(PY now)" >/dev/null || { echo "template host did not start"; sed -n '1,20p' "$RUN/template.err"; exit 2; }
  [ "$(deploy_base)" = 201 ] || { echo "the base verb did not deploy"; exit 2; }
  stop_host
}

pg_sql() { docker exec -i -e PGOPTIONS="-c client_min_messages=warning" "$PG_CONTAINER" psql -U postgres -v ON_ERROR_STOP=1 -q -At "$@"; }

make_pg_template() {
  PG_CONTAINER="restact-bench-pg-$$"
  say "starting $PG_CONTAINER on 127.0.0.1:$PG_PORT"
  local vol=()
  [ -z "$PG_VOLUME" ] || { vol=(-v "$PG_VOLUME:/var/lib/postgresql/data"); say "PostgreSQL store: docker volume $PG_VOLUME"; }
  docker run -d --name "$PG_CONTAINER" -e POSTGRES_PASSWORD=restact -p "127.0.0.1:$PG_PORT:5432" "${vol[@]}" "$PG_IMAGE" >/dev/null \
    || { echo "could not start postgres"; exit 2; }
  local i
  # Over TCP: the unix socket answers while initdb's temporary server runs, and that server then shuts down.
  for i in $(seq 1 60); do docker exec "$PG_CONTAINER" pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1 && break; sleep 1; done
  # A reused volume already holds the template.
  [ "$(pg_sql -d postgres -c "SELECT count(*) FROM pg_database WHERE datname = 'bench_tmpl'")" = 1 ] && return 0
  pg_sql -c 'CREATE DATABASE bench_tmpl' >/dev/null || exit 2
  start_host "$PG_BIN" "" "$(pg_url bench_tmpl)" "$RUN/pgtemplate" inproc
  wait_ready "$(PY now)" >/dev/null || { echo "pg template host did not start"; sed -n '1,20p' "$RUN/pgtemplate.err"; exit 2; }
  [ "$(deploy_base)" = 201 ] || { echo "the base verb did not deploy on postgres"; exit 2; }
  stop_host
  for i in $(seq 1 30); do
    [ "$(pg_sql -d postgres -c "SELECT count(*) FROM pg_stat_activity WHERE datname = 'bench_tmpl'")" = 0 ] && break
    sleep 1
  done
}
pg_url() { echo "postgres://postgres:restact@127.0.0.1:$PG_PORT/$1?sslmode=disable"; }

# run_point AXIS BACKEND VERBS DIGESTS OBJECTS
run_point() {
  local axis="$1" backend="$2" verbs="$3" digests="$4" objects="$5"
  local label="$axis-$backend-v$verbs-d$digests-o$objects"
  local pdir="$RUN/p-$label" bin="$BIN" data='' url='' db=''
  say "point $label"
  mkdir -p "$pdir" || exit 2
  local t0 t1 seed seed_s=0 ok=1 why='' sdir='' reused=false
  # With BENCH_STORE a point's store outlives the run; its seed.json marks a finished seed.
  [ -z "$STORE" ] || sdir="$STORE/$backend-v$verbs-d$digests-o$objects"
  t0="$(PY now)"
  if [ "$backend" = fs ]; then
    if [ -n "$sdir" ]; then data="$sdir/data"; else data="$pdir/data"; fi
    if [ -n "$sdir" ] && [ -f "$sdir/seed.json" ]; then
      seed="$(cat "$sdir/seed.json")"; reused=true
    else
      rm -rf -- "$data"
      mkdir -p "$data" && cp -R "$RUN/template/data/." "$data/" || exit 2
      seed="$(PY seed-fs --data "$data" --verbs "$verbs" --digests "$digests" --objects "$objects")" || { seed='{}'; ok=0; why=seed; }
    fi
  else
    bin="$PG_BIN"
    if [ -n "$sdir" ]; then db="bench_s_${verbs}_${digests}_${objects}"; else db="bench_p"; fi
    url="$(pg_url "$db")"
    if [ -n "$sdir" ] && [ -f "$sdir/seed.json" ] \
      && [ "$(pg_sql -d postgres -c "SELECT count(*) FROM pg_database WHERE datname = '$db'")" = 1 ]; then
      seed="$(cat "$sdir/seed.json")"; reused=true
    else
      pg_sql -d postgres -c "DROP DATABASE IF EXISTS $db" -c "CREATE DATABASE $db TEMPLATE bench_tmpl" >/dev/null || exit 2
      seed="$(PY seed-pg --container "$PG_CONTAINER" --db "$db" --verbs "$verbs" --digests "$digests" --objects "$objects")" || { seed='{}'; ok=0; why=seed; }
    fi
  fi
  if [ -n "$sdir" ] && [ "$ok" = 1 ] && [ "$reused" = false ]; then
    mkdir -p "$sdir" && printf '%s\n' "$seed" > "$sdir/seed.json" || exit 2
  fi
  t1="$(PY now)"
  if [ -n "$SEED_ONLY" ]; then
    say "  seeded into $sdir (reused=$reused)"
    return 0
  fi
  seed_s="$(python3 -I -c "print(round($t1 - $t0, 3))")"
  local boot_json='{}' load_json='{}' phases_json='{}' rss_json='{}' boot_rss_json='{}' cold_ms=''
  if [ "$ok" = 1 ]; then
    start_host "$bin" "$data" "$url" "$pdir/host" process
    boot_json="$(wait_ready "$(PY now)")" || { ok=0; why="boot: $(PY get --json "$boot_json" why)"; }
  fi
  local last="bench:a"
  [ "$verbs" -gt 1 ] && last="bench:v$((verbs - 1))"
  if [ "$ok" = 1 ]; then
    boot_rss_json="$(PY rss --pid "$HOST")"
    local c code
    c="$(curl -gs -o /dev/null -w '%{http_code} %{time_total}' --max-time 900 -X POST -H 'Content-Type: text/plain' -d 'a b c' "http://127.0.0.1:$PORT/act/$last")"
    code="${c%% *}"; cold_ms="$(python3 -I -c "print(round(float('${c##* }') * 1000, 1))")"
    [ "$code" = 200 ] || { ok=0; why="last route answered $code"; }
    if [ "$ok" = 1 ] && [ "$objects" -gt 0 ]; then
      code="$(curl -gs -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/act/things/o$((objects - 1))")"
      [ "$code" = 200 ] || { ok=0; why="last object answered $code"; }
    fi
  fi
  if [ "$ok" = 1 ]; then
    local offset
    # The warmup runs inside `load`, so mark the log at the start and take every line after it: the
    # warmup's workers are in the phase table, as the first calls of a real host are.
    offset="$(wc -c < "$pdir/host.err" | tr -d ' ')"
    load_json="$(PY load --port "$PORT" --path /act/bench:a --requests "$REQUESTS" --warmup "$WARMUP" --conc "$CONC" --max-seconds "$MAX_SECONDS")"
    rss_json="$(PY rss --pid "$HOST")"
    phases_json="$(PY phases --log "$pdir/host.err" --offset "$offset")"
  fi
  stop_host
  local data_mb=''
  if [ "$backend" = fs ]; then data_mb="$(du -sm "$data" 2>/dev/null | cut -f1)"
  else data_mb="$(( $(pg_sql -d postgres -c "SELECT pg_database_size('$db')") / 1048576 ))"; fi
  local rss_merge
  rss_merge="$(python3 -I -c "
import json,sys
b=json.loads(sys.argv[1]); a=json.loads(sys.argv[2])
print(json.dumps({'boot_rss_kb': b.get('parent_rss_kb'), **a}))" "$boot_rss_json" "$rss_json")"
  PY record --file "$RESULTS/points.jsonl" --merge "$seed" --merge "$boot_json" --merge "$load_json" --merge "$phases_json" --merge "$rss_merge" \
    "axis=\"$axis\"" "backend=\"$backend\"" "verbs=$verbs" "digests=$digests" "objects=$objects" "seed_s=$seed_s" \
    "data_mb=${data_mb:-null}" "cold_call_ms=${cold_ms:-null}" "seed_reused=$reused" "measured=$([ "$ok" = 1 ] && echo true || echo false)" "why=\"$why\""
  if [ "$ok" != 1 ]; then say "  not measured: $why"; fi
  if [ -n "${BENCH_KEEP:-}" ]; then :; else
    case "$pdir" in "$RUN"/p-*) rm -rf -- "$pdir" ;; esac
    # A BENCH_STORE point keeps its database for the next run.
    [ -z "$db" ] || [ -n "$sdir" ] || pg_sql -d postgres -c "DROP DATABASE IF EXISTS $db" >/dev/null 2>&1
  fi
}

# Header: what the numbers were taken on. No host names.
PY env --path "$WORK" --repo "$ROOT" --binary "$BIN" > "$RESULTS/env.json"
say "host binary: $BIN"
case "$BIN" in */release/*) ;; *) say "this is not a release build; the latencies are not representative" ;; esac
say "env: $(cat "$RESULTS/env.json")"

make_fs_template
case " $BACKENDS " in *" pg "*) make_pg_template ;; esac

for backend in $BACKENDS; do
  for axis in $AXES; do
    case "$axis" in
      verbs) for n in $VERBS; do run_point verbs "$backend" "$n" 1 0; done ;;
      digests) for n in $DIGESTS; do run_point digests "$backend" "$n" "$n" 0; done ;;
      objects) for n in $OBJECTS; do run_point objects "$backend" 1 1 "$n"; done ;;
      corner) read -r cv cd co <<< "$CORNER"; run_point corner "$backend" "$cv" "$cd" "$co" ;;
      *) echo "unknown axis $axis"; exit 2 ;;
    esac
  done
done

if [ -n "$SEED_ONLY" ]; then
  echo "seeded under $STORE${PG_VOLUME:+ and docker volume $PG_VOLUME}; nothing was measured"
  exit 0
fi
PY table --file "$RESULTS/points.jsonl" > "$RESULTS/summary.txt"
cat "$RESULTS/summary.txt"
echo
echo "results: $RESULTS/points.jsonl  $RESULTS/summary.txt  $RESULTS/env.json"
