#!/usr/bin/env bash
# ADR-0050 — active-active PostgreSQL backend test.
#
# Runs TWO host instances (nodes A:$RESTACT_TEST_PORT and B:$RESTACT_TEST_PORT+1; 8080/8081 by default) against ONE PostgreSQL, and
# proves the cross-node guarantees the in-memory backend can't give: shared state,
# no lost updates under concurrent writers, cross-node idempotency replay, async-op
# visibility, cross-node SSE, and a cluster-wide (not per-node) quota.
#
# PostgreSQL: set RESTACT_DATABASE_URL to use an existing server (CI service
# container); the suite EMPTIES the database it names between phases, so point it only at a
# disposable one. Otherwise this `docker run`s a throwaway `postgres:16` and removes it.
# Needs: cargo (build with --features postgres), curl, python3, and — unless
# RESTACT_DATABASE_URL is set — docker.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

# One directory per run: concurrent suites on one machine must not share log or scratch files.
RUN_DIR=$(mktemp -d "${TMPDIR:-/tmp}/restact-pg.XXXXXX") || exit 2
LOGA="$RUN_DIR/A.log"
LOGB="$RUN_DIR/B.log"
PASS=0
FAIL=0
. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)
test_host_seed_default
PORT_A="$RESTACT_TEST_PORT"; PORT_B="${RESTACT_TEST_PORT_B:-$((RESTACT_TEST_PORT + 1))}"
test_host_preflight "$PORT_A"; test_host_preflight "$PORT_B"
A=127.0.0.1:$PORT_A
B=127.0.0.1:$PORT_B
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
SECRET="restact-pg-test-secret-padding-to-32-bytes"
PG_CONTAINER=""
PHASE_C_DATA=""
# The throwaway postgres:16 offers no TLS; the host now refuses a plaintext/downgradeable
# DB connection unless this loopback/dev opt-out is set (review SEC-H1). Inherited by every
# host the start_* helpers spawn.
export RESTACT_PG_ALLOW_PLAINTEXT=1

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

# Bounded polls (restact#368, #364). A wait on something OBSERVABLE (cross-node propagation, a
# stream's first event, a node becoming ready) retries the real check until it holds or POLL_CAP
# seconds pass, so a slow runner costs time and not a false FAIL, and a fast one costs nothing.
# Waits that ARE the measurement (a quiet window proving nothing else fires, a schedule counted
# over a fixed interval, a restart-replay drain) stay plain sleeps.
POLL_CAP=15   # seconds; a monotonic deadline (mono_s): a poll is bounded at POLL_CAP plus one attempt
# poll_eq WANT CMD [ARGS...]: run CMD until its stdout equals WANT; POLL_GOT holds the last value.
poll_eq() {
  local want="$1" end=$(( $(mono_s) + POLL_CAP )); shift
  POLL_GOT=""
  while :; do
    POLL_GOT=$("$@" 2>/dev/null)
    [ "$POLL_GOT" = "$want" ] && return 0
    [ "$(mono_s)" -ge "$end" ] && return 1
    sleep 0.2
  done
}
# poll_ge MIN CMD [ARGS...]: run CMD until its stdout is an integer >= MIN.
poll_ge() {
  local min="$1" end=$(( $(mono_s) + POLL_CAP )); shift
  POLL_GOT=""
  while :; do
    POLL_GOT=$("$@" 2>/dev/null)
    case "$POLL_GOT" in ''|*[!0-9]*) ;; *) [ "$POLL_GOT" -ge "$min" ] && return 0;; esac
    [ "$(mono_s)" -ge "$end" ] && return 1
    sleep 0.2
  done
}
# poll_file_has FILE PATTERN: wait until a capture file contains PATTERN (grep -a).
poll_file_has() {
  local end=$(( $(mono_s) + POLL_CAP ))
  while :; do
    grep -aq "$2" "$1" 2>/dev/null && return 0
    [ "$(mono_s)" -ge "$end" ] && return 1
    sleep 0.2
  done
}
# The bound of one request. The host lets one store call wait RESTACT_PG_OP_TIMEOUT_MS (35 s by default), on a
# stalled disk or a lock, so a shorter bound reports one slow commit as no answer (restactd#1639).
REQ_MAX=45
STREAM_MAX=120   # an SSE stream outlives the requests made while it is open; each is killed when its checks end
# req_note RC SECONDS CODE: on stderr, why a request got no status (curl exit 28 = timeout, 7 = refused, 56 = reset) and,
# after a timeout, what the database's busy sessions wait on; or that an answered one was slow, which no check fails on.
req_note() {
  local took="${2%%[.,]*}"
  if [ "$1" != 0 ]; then
    echo "  curl exit $1 after ${took}s at $(date -u +%H:%M:%S)Z (HTTP $3)" >&2
  elif [ "${took:-0}" -ge 10 ]; then
    echo "  slow answer: ${took}s at $(date -u +%H:%M:%S)Z (HTTP $3)" >&2
  fi
  [ "$1" != 28 ] || PG_SQL_LIMIT=5 pg_sql "SELECT '  busy: ' || concat_ws(' ', state, wait_event_type, wait_event, now() - query_start, left(query, 80)) FROM pg_stat_activity WHERE datname = current_database() AND state <> 'idle' AND pid <> pg_backend_pid()" >&2
}
code_of() { # CURL_ARGS... -> the status
  local c rc
  c=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code} %{time_total}' "$@"); rc=$?
  req_note "$rc" "${c#* }" "${c% *}"
  printf '%s' "${c% *}"
}
# hreq CURL_ARGS...: run curl keeping the status (HCODE), the body (HBODY) and curl's own exit code
# (HRC: 28 = timeout, 7 = refused) so a setup step that fails says why instead of being discarded (restact#398).
hreq() {
  local out took; out=$(curl -s -m $REQ_MAX -w '\n%{http_code} %{time_total}' "$@"); HRC=$?
  HCODE=${out##*$'\n'}; HBODY=${out%$'\n'*}; took=${HCODE#* }; HCODE=${HCODE% *}
  req_note "$HRC" "$took" "$HCODE"
}
# setup_ok LABEL: after hreq, FAIL (curl exit, code, one-line body) unless curl succeeded AND the status was 2xx.
setup_ok() {
  local b; b=$(printf '%s' "$HBODY" | tr '\n\r' '  ' | cut -c1-300)
  [ "$HRC" = 0 ] && case "$HCODE" in 2??) return 0;; esac
  bad "$1: curl=$HRC HTTP $HCODE body='$b'"; return 1
}
# Nodes settled: the DB-aware /readyz answers 200 on every node named (replaces "sleep 1 to warm").
nodes_ready() {
  local n
  for n in "$@"; do
    poll_eq 200 code_of "$n/readyz" || {
      echo "node $n not ready after ${POLL_CAP}s (last /readyz='$POLL_GOT'); log:"
      if [ "$n" = "$B" ]; then tail -20 "$LOGB"; else tail -20 "$LOGA"; fi 2>/dev/null
      return 1
    }
  done
}
# Both node ports free again after stop_hosts (replaces a fixed "sleep 1" before re-binding).
ports_free() {
  local i
  for i in $(seq 1 50); do
    test_host_port_in_use "$PORT_A" || test_host_port_in_use "$PORT_B" || return 0
    sleep 0.1
  done
  return 1
}

# Stop any running host(s). Under RESTACT_TEST_GRACEFUL (set by the coverage harness,
# scripts/coverage-functional.sh) send SIGTERM and wait for the host to drain + exit, so an
# INSTRUMENTED binary flushes its coverage counters — a SIGKILL'd process writes a 0-byte
# profraw, which is why functional coverage of pg/*.rs would otherwise read 0%. Any host
# that doesn't exit in the grace window is SIGKILLed anyway, so a wedged host can't stall
# the suite. Normal/CI runs (flag unset) go straight to SIGKILL, unchanged.
PG_PIDS=()   # every host PID we started (a booting/draining host is not listening yet)
stop_hosts() {
  local p
  # By PID first (covers a host that is booting or draining and so holds no listener), then by
  # port as a backstop. Never by binary-path pattern (restact#300).
  if [ -n "${RESTACT_TEST_GRACEFUL:-}" ]; then
    for p in ${PG_PIDS[@]+"${PG_PIDS[@]}"}; do kill -TERM "$p" 2>/dev/null; done
    test_host_kill_port "$PORT_A"; test_host_kill_port "$PORT_B"
    for _ in $(seq 1 30); do
      for p in ${PG_PIDS[@]+"${PG_PIDS[@]}"}; do kill -0 "$p" 2>/dev/null && { sleep 0.1; continue 2; }; done
      break
    done
  fi
  for p in ${PG_PIDS[@]+"${PG_PIDS[@]}"}; do kill -KILL "$p" 2>/dev/null; done
  PG_PIDS=()
  test_host_kill_port "$PORT_A" 'restactd*' KILL; test_host_kill_port "$PORT_B" 'restactd*' KILL
}

cleanup() {
  stop_hosts
  [ -n "$PHASE_C_DATA" ] && rm -rf "$PHASE_C_DATA"
  [ -n "$PG_CONTAINER" ] && docker rm -f "$PG_CONTAINER" >/dev/null 2>&1
  if [ "${FAIL:-0}" -gt 0 ]; then echo "logs kept in $RUN_DIR"; else rm -rf "$RUN_DIR"; fi
}
trap cleanup EXIT

# --- PostgreSQL ----------------------------------------------------------------
if [ -z "${RESTACT_DATABASE_URL:-}" ]; then
  command -v docker >/dev/null 2>&1 || { echo "docker not found and RESTACT_DATABASE_URL unset"; exit 2; }
  PG_CONTAINER="restact-pg-test-$$"
  say "Starting throwaway postgres:16 ($PG_CONTAINER)"
  docker run -d --name "$PG_CONTAINER" -e POSTGRES_PASSWORD=restact -e POSTGRES_DB=restact \
    -p "127.0.0.1:${RESTACT_PG_TEST_PORT:-5433}:5432" postgres:16@sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084 >/dev/null || { echo "failed to start postgres"; exit 2; }
  for _ in $(seq 1 60); do docker exec "$PG_CONTAINER" pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1 && break; sleep 1; done
  export RESTACT_DATABASE_URL="postgres://postgres:restact@127.0.0.1:${RESTACT_PG_TEST_PORT:-5433}/restact"
fi
say "Database: $RESTACT_DATABASE_URL"

# Empty the database between phases, over pg_sql: our own container, or CI's service container.
truncate_all() {
  local out
  if [ -z "$PG_CONTAINER" ] && ! command -v psql >/dev/null 2>&1 && ! command -v docker >/dev/null 2>&1; then
    echo "truncate_all: no psql and no docker, the database is not emptied" >&2
    return 0
  fi
  # blob_refs and blob_pins join the list once their migration has run, in the same statement so a
  # foreign key between them and `blobs` cannot refuse the truncate.
  out=$(pg_sql \
    "BEGIN; SELECT 1 FROM event_log_ledger FOR UPDATE; \
     DO \$\$ DECLARE t text := 'blobs, deployments, object_attrs, registrations, idempotency, operations, quota_usage, event_log, event_prune_marks, subscription_cursors'; \
     BEGIN IF to_regclass('blob_refs') IS NOT NULL AND to_regclass('blob_pins') IS NOT NULL THEN t := t || ', blob_refs, blob_pins'; END IF; IF to_regclass('refused_subjects') IS NOT NULL THEN t := t || ', refused_subjects'; END IF; EXECUTE 'TRUNCATE ' || t; END \$\$; \
     UPDATE event_log_ledger SET bytes = 0, n_rows = 0, n_marks = 0, trimmed_to = 0, marks_floor = 0; COMMIT;") && return 0
  # A database no host has booted against has no ledger yet and nothing to empty.
  case "$out" in *'"event_log_ledger" does not exist'*) return 0 ;; esac
  echo "truncate_all failed: $out" >&2
  exit 2
}

# Without a container of our own (CI's service container), a psql on PATH or, failing that, the
# postgres:16 image's psql on the host network reaches the same RESTACT_DATABASE_URL.
pg_sql() { # one SQL statement -> stdout, unaligned; PG_SQL_LIMIT=<seconds> bounds the call
  local lim=(); [ -z "${PG_SQL_LIMIT:-}" ] || lim=(timeout -k 2 "$PG_SQL_LIMIT")
  if [ -n "$PG_CONTAINER" ]; then
    ${lim[@]+"${lim[@]}"} docker exec "$PG_CONTAINER" psql -U postgres -d restact -tAc "$1" 2>&1
  elif command -v psql >/dev/null 2>&1; then
    ${lim[@]+"${lim[@]}"} psql "$RESTACT_DATABASE_URL" -tAc "$1" 2>&1
  else
    ${lim[@]+"${lim[@]}"} docker run --rm --network host postgres:16@sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084 psql "$RESTACT_DATABASE_URL" -tAc "$1" 2>&1
  fi
}
mint() { # $1 = subject -> HS256 JWT signed with $SECRET
  python3 - "$1" "$SECRET" <<'PY'
import hmac,hashlib,base64,json,sys,time
b=lambda x: base64.urlsafe_b64encode(x).rstrip(b'=').decode()
h=b(json.dumps({"alg":"HS256","typ":"JWT"},separators=(',',':')).encode())
p=b(json.dumps({"sub":sys.argv[1],"exp":int(time.time())+86400},separators=(',',':')).encode())
s=b(hmac.new(sys.argv[2].encode(),(h+'.'+p).encode(),hashlib.sha256).digest())
print(f"{h}.{p}.{s}")
PY
}

# Every host below signs tokens, so it would default to strict object binding (restact#282) and
# refuse the phases' deploys onto not-yet-existing objects (409). These phases test the store and
# propagation, not binding, and some assert an object stays ABSENT (Phase E's `bank`), so creating
# the objects first would change what they test: pin implicit (restact#282).
start_two() { # $1... extra env for both hosts
  # Stop prior hosts BY PORT (gracefully under coverage, see stop_hosts) — a
  # wedged host can survive and hold node A's port, so the new node A fails to bind and requests
  # hit a stale binary.
  stop_hosts
  ports_free || echo "warning: node ports still held after stop_hosts"
  env "$@" RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_BIND="$A" ./target/debug/restactd >"$LOGA" 2>&1 &
  local ha=$!; PG_PIDS+=("$ha")
  env "$@" ${PG_B_URL:+RESTACT_DATABASE_URL="$PG_B_URL"} RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_BIND="$B" ./target/debug/restactd >"$LOGB" 2>&1 &
  local hb=$!; PG_PIDS+=("$hb")
  # Disown so bash doesn't print "Killed: 9" job-control noise when they're later
  # replaced/cleaned (they're killed by port, not job control).
  disown "$ha" "$hb" 2>/dev/null || true
  for _ in $(seq 1 3000); do
    curl -sf "$A/healthz" >/dev/null 2>&1 && curl -sf "$B/healthz" >/dev/null 2>&1 && { nodes_ready "$A" "$B"; return; }
    sleep 0.1
  done
  echo "hosts did not start; logs:"; tail -n 20 "$LOGA" "$LOGB"; return 1
}

start_one() { # $1... extra env for the single node (A) — used for the isolation phase
  stop_hosts
  ports_free || echo "warning: node ports still held after stop_hosts"
  env "$@" RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_BIND="$A" ./target/debug/restactd >"$LOGA" 2>&1 &
  local ha=$!; PG_PIDS+=("$ha")
  disown "$ha" 2>/dev/null || true
  for _ in $(seq 1 3000); do
    curl -sf "$A/healthz" >/dev/null 2>&1 && { nodes_ready "$A"; return; }
    sleep 0.1
  done
  echo "host did not start; log:"; tail -20 "$LOGA"; return 1
}

say "Building host (--features postgres)"
# RESTACT_SKIP_BUILD lets scripts/coverage-functional.sh pre-build ONE instrumented host
# (with the postgres feature) and have this suite reuse it rather than rebuild.
if [ -z "${RESTACT_SKIP_BUILD:-}" ]; then
  cargo build -p restactd --features postgres >/dev/null 2>&1 || { echo "build failed"; exit 2; }
fi
ALICE=$(mint alice); BOB=$(mint bob); CHARLIE=$(mint charlie)

# ============================================================================
say "Phase A: shared state / lost-update / idempotency / async / SSE (uncapped)"
truncate_all
start_two || exit 2

# 1. Shared state: write on A, read on B.
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
  -d '{"hello":"world"}' "$A/act/shared/obj" >/dev/null
got=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/shared/obj")
case "$got" in *'"hello":"world"'*) ok "object written on A is readable on B ($got)";; *) bad "shared state: B got '$got'";; esac

# 2. No lost update: 20 concurrent distinct-field PUTs split A/B to ONE object.
# NB: this is a probabilistic concurrency STRESS check (curls are backgrounded with
# no hard barrier, so true overlap isn't guaranteed) — the actual cross-node
# lost-update guarantee is the advisory lock in `with_locks`, asserted here by the
# final field count. NB: `wait` ONLY on the burst PIDs — a bare `wait` would also wait
# on the two never-exiting host background jobs and block forever.
burst_pids=""
for i in $(seq 1 10); do
  curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d "{\"a$i\":\"$i\"}" "$A/act/race/1" -o /dev/null &
  burst_pids="$burst_pids $!"
  curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d "{\"b$i\":\"$i\"}" "$B/act/race/1" -o /dev/null &
  burst_pids="$burst_pids $!"
done
# shellcheck disable=SC2086
wait $burst_pids
n=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/race/1" | python3 -c "import sys,json;print(len(json.load(sys.stdin)))" 2>/dev/null)
[ "$n" = "20" ] && ok "20 concurrent cross-node writes: all 20 fields present (no lost update)" || bad "lost update: $n/20 fields survived"

# 2b. Create-only PUT cross-node (restact#182): 8 racing `If-None-Match: *` first-creates on
# ONE path, alternating nodes, resolve to exactly one 201 and seven 412s -- the check and the
# write share the advisory lock, so two nodes cannot both see the object absent.
codir=$(mktemp -d "${TMPDIR:-/tmp}/restact-pg-co.XXXXXX")
co_pids=""
for i in $(seq 1 8); do
  if [ $((i % 2)) -eq 0 ]; then conode="$A"; else conode="$B"; fi
  curl -s -m $REQ_MAX -o /dev/null -w "%{http_code}" -X PUT -H "Authorization: Bearer $ALICE" \
    -H 'content-type: application/json' -H 'If-None-Match: *' -d "{\"writer\":\"w$i\"}" \
    "$conode/act/co182/race" >"$codir/$i" &
  co_pids="$co_pids $!"
done
# shellcheck disable=SC2086
wait $co_pids
cwin=0; cref=0
for i in $(seq 1 8); do
  cc=$(cat "$codir/$i" 2>/dev/null)
  case "$cc" in 201) cwin=$((cwin+1));; 412) cref=$((cref+1));; esac
done
rm -rf "$codir"
[ "$cwin" = "1" ] && [ "$cref" = "7" ] \
  && ok "8 racing cross-node create-only PUTs: one 201, seven 412" \
  || bad "cross-node create-only race: got ${cwin}x201, ${cref}x412 (want 1x201 + 7x412)"

# 3. Idempotency replay cross-node: key on A, repeat on B -> replay (side effect once).
r1=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: ik1" "$A/act/counters/idem:increment")
r2=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: ik1" "$B/act/counters/idem:increment")
c=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/counters/idem")
if [ "$r1" = "$r2" ] && printf '%s' "$c" | grep -q '"1"'; then
  ok "Idempotency-Key claimed on A replays on B; side effect ran once ($r1 == $r2, count=$c)"
else bad "idempotency: A=$r1 B=$r2 count=$c (expected equal + count 1)"; fi

# 3a. Concurrent idempotency across nodes: each key goes to both nodes at once, several times. Each key's counter
# must end at 1 and every answer must be the one result (200) or an in-flight refusal (409). A probabilistic smoke
# check: two overlapping runs that both store 1 look the same, so the Rust claim tests carry the proof.
# The burst is past one caller's share of a node's claim capacity, so a call may answer 429 + Retry-After: 1
# (nothing was claimed); it is re-sent once after that second and its final answer is the one judged.
irdir="$RUN_DIR/idemrace"; mkdir -p "$irdir"
idemrace_send() { # <out file> <url> <key>
  local out="$1" url="$2" key="$3"
  for _ in 1 2; do
    curl -s -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: $key" \
      -w '\n%{http_code}' "$url" >"$out" 2>/dev/null
    [ "$(tail -n1 "$out")" = 429 ] || break
    sleep 1
  done
}
ir_pids=""
for k in $(seq 1 12); do
  for n in A B; do
    base="$A"; [ "$n" = B ] && base="$B"
    for j in 1 2 3; do
      idemrace_send "$irdir/$k.$n.$j" "$base/act/counters/idemrace-$k:increment" "idemrace-$k" &
      ir_pids="$ir_pids $!"
    done
  done
done
# shellcheck disable=SC2086
wait $ir_pids
ir_bad=""
for k in $(seq 1 12); do
  c=$(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/counters/idemrace-$k")
  ok200=0; other=0; bodies=""
  for f in "$irdir/$k."*; do
    code=$(tail -n1 "$f"); body=$(sed '$d' "$f")
    case "$code" in
      200) ok200=$((ok200+1)); bodies="$bodies
$body";;
      409) case "$body" in *'"restact_code":"request-in-flight"'*) ;; *) other=$((other+1)); bodies="$bodies
$body";; esac ;;
      *) other=$((other+1));;
    esac
  done
  nb=$(printf '%s\n' "$bodies" | sed '/^$/d' | sort -u | wc -l)
  printf '%s' "$c" | grep -q '"1"' && [ "$other" = 0 ] && [ "$nb" -le 1 ] \
    || ir_bad="$ir_bad idemrace-$k(count=$c,non200/409=$other,distinct-bodies=$nb,200s=$ok200)"
done
[ -z "$ir_bad" ] \
  && ok "6 concurrent keyed POSTs across both nodes x 12 keys: each counter ends at 1, every answer is the one result or 409" \
  || bad "concurrent cross-node idempotency left a counter off 1 or answered oddly:$ir_bad"

# 3b. An over-long Idempotency-Key (the cap is 255 bytes) is refused 400 before the shared claim
# table is touched, on either node; the 255-byte key is the positive control.
ik255=$(printf 'k%.0s' $(seq 1 255)); ik256="${ik255}k"
for n in "$A" "$B"; do
  ic=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: $ik256" "$n/act/counters/idem:increment")
  [ "$ic" = "400" ] && ok "256-byte Idempotency-Key refused 400 on $n" || bad "256-byte Idempotency-Key on $n: HTTP $ic (want 400)"
done
c=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/counters/idem")
printf '%s' "$c" | grep -q '"1"' && ok "the refused keys ran no verb (count still 1)" || bad "refused keys changed the counter: $c"
ic=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: $ik255" "$A/act/counters/idem:increment")
[ "$ic" = "200" ] && ok "255-byte Idempotency-Key accepted" || bad "255-byte Idempotency-Key: HTTP $ic (want 200)"

# 3c. A claim the database cannot take runs nothing and is 503 unavailable + Retry-After, not an in-flight answer.
pg_sql "ALTER TABLE idempotency RENAME TO idempotency_away" >/dev/null
dbe=$(curl -si -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: ik-dberr" "$A/act/counters/idem:increment" | tr -d '\r')
pg_sql "ALTER TABLE idempotency_away RENAME TO idempotency" >/dev/null
case "$dbe" in "HTTP/1.1 503"*'"restact_code":"unavailable"'*) ok "a claim on a failing database is 503 unavailable";; *) bad "claim on a failing database: $(printf '%s' "$dbe" | head -c 500) (want 503 unavailable)";; esac
printf '%s\n' "$dbe" | grep -qix 'retry-after: 1' && ok "... with Retry-After: 1" || bad "claim on a failing database: no Retry-After: 1"
c=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/counters/idem")
printf '%s' "$c" | grep -q '"2"' && ok "... and ran nothing" || bad "claim on a failing database changed the counter: $c (want 2)"

# 4. Async op cross-node: start on A, poll on B (owner-scoped).
acc=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H "Prefer: respond-async" "$A/act/counters/async:increment")
opid=$(printf '%s' "$acc" | python3 -c "import sys,json;print(json.load(sys.stdin).get('name','').rpartition('/')[2])" 2>/dev/null)
poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/operations/$opid"; pa=$POLL_GOT
pb=$(curl -s -m $REQ_MAX -o /dev/null -w "%{http_code}" -H "Authorization: Bearer $BOB" "$B/operations/$opid")
{ [ "$pa" = "200" ] && [ "$pb" = "404" ]; } && ok "async op started on A: alice polls on B (200), bob denied (404)" || bad "async cross-node: alice=$pa bob=$pb (want 200/404)"

# 4b. Idempotency-Key on the async path, cross-node: the repeat on B replays A's 202 (same Location and
# body) and the verb ran once.
ar1=$(curl -si -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-pg' "$A/act/counters/aidem:increment" | tr -d '\r')
ar2=$(curl -si -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-pg' "$B/act/counters/aidem:increment" | tr -d '\r')
al1=$(printf '%s' "$ar1" | sed -n 's/^[Ll]ocation: *//p'); al2=$(printf '%s' "$ar2" | sed -n 's/^[Ll]ocation: *//p')
case "$ar1" in HTTP/*" 202"*) ok "keyed async POST on A -> 202" ;; *) bad "keyed async POST on A: $(printf '%s' "$ar1" | head -1)" ;; esac
case "$ar2" in HTTP/*" 202"*) ok "keyed async repeat on B -> 202" ;; *) bad "keyed async repeat on B: $(printf '%s' "$ar2" | head -1)" ;; esac
{ [ -n "$al1" ] && [ "$al1" = "$al2" ]; } && ok "the repeat on B names A's operation ($al1)" || bad "async replay across nodes: A=$al1 B=$al2"
[ "$(printf '%s' "$ar1" | tail -1)" = "$(printf '%s' "$ar2" | tail -1)" ] && ok "the replayed 202 body equals the original" || bad "async replay body differs"
# Wait for the operation to settle (then any second run would have landed) before reading the counter.
poll_eq 1 sh -c "curl -s -m $REQ_MAX -H 'Authorization: Bearer $ALICE' '$B$al1' | grep -cE '\"done\": ?true'" && ok "the keyed async operation settled" || bad "the keyed async operation never settled"
c=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/counters/aidem")
printf '%s' "$c" | grep -q '"1"' && ok "the async side effect ran once across the repeat (count=$c)" || bad "async keyed repeat ran the verb again: count=$c (want 1)"
# A non-ASCII key is refused on either node before the shared claim table is touched.
for n in "$A" "$B"; do
  ic=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H $'Idempotency-Key: caf\303\251-1' "$n/act/counters/idem:increment")
  [ "$ic" = "400" ] && ok "non-ASCII Idempotency-Key refused 400 on $n" || bad "non-ASCII Idempotency-Key on $n: HTTP $ic (want 400)"
done
c=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/counters/idem")
# The accepted 255-byte key above ran once, so the counter stands at 2; the refusals add nothing.
printf '%s' "$c" | grep -q '"2"' && ok "the non-ASCII keys ran no verb (count still 2)" || bad "non-ASCII keys changed the counter: $c"

# 5. Cross-node SSE: create the topic on A (so the bare-object SSE GET streams), then
# subscribe on B and publish again on A — B sees the onCreate via shared-event_log
# replay AND the live onChange via NOTIFY/LISTEN.
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d '{"k":"v"}' "$A/act/room/9" -o /dev/null
# The topic is visible on B (the bare-object SSE GET streams only an existing object).
poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/room/9" \
  || bad "cross-node SSE setup: room/9 not visible on B (last HTTP '$POLL_GOT')"
SSEF="$RUN_DIR/sse.txt"; : > "$SSEF"
( curl -N -s -m $STREAM_MAX -H "Authorization: Bearer $ALICE" -H "Accept: text/event-stream" "$B/act/room/9" > "$SSEF" ) &
sse=$!
# B's stream is established once the shared-log REPLAY (onCreate) arrives; only then publish, so
# the second write is the LIVE event. Then wait for that onChange instead of a fixed window.
poll_file_has "$SSEF" "^event: onCreate"
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d '{"k":"v2"}' "$A/act/room/9" -o /dev/null
poll_file_has "$SSEF" "^event: onChange"
kill "$sse" 2>/dev/null; wait "$sse" 2>/dev/null
nev=$(grep -ac '^event:' "$SSEF")
# Strengthened (review E): assert BOTH cross-node delivery paths by event NAME, not just
# that *some* event arrived — onCreate proves the shared-event_log REPLAY (the first PUT,
# published before B subscribed) and onChange proves LIVE NOTIFY/LISTEN delivery (the
# second PUT, after B subscribed). A shallow "≥1 event line" check would pass even if the
# live path were broken and only the replay arrived.
if grep -aq "^event: onCreate" "$SSEF" && grep -aq "^event: onChange" "$SSEF"; then
  ok "cross-node SSE on B: replayed onCreate + live onChange from A ($nev event line(s))"
else bad "cross-node SSE: want both onCreate (replay) + onChange (live); got $nev line(s): $(grep -a '^event:' "$SSEF" | tr '\n' ' ')"; fi

# 5b. restact#983: SSE replay does not cross an object's deletion on the shared event_log. Alice's private
# object is written and deleted via A; mallory re-creates the path via B and subscribes on B (no cursor).
MALLORY=$(mint mallory)
PGPOL='{"read":["owner"],"write":["owner"],"delete":["owner"]}'
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d "{\"k\":\"v\",\"\$policy\":$PGPOL}" "$A/act/rooms983/r1" -o /dev/null
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d "{\"k\":\"v2\",\"\$policy\":$PGPOL}" "$A/act/rooms983/r1" -o /dev/null
c=$(code_of -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/rooms983/r1"); [ "$c" = 204 ] || bad "983: alice's delete returned HTTP $c"
poll_eq 404 code_of -H "Authorization: Bearer $ALICE" "$B/act/rooms983/r1" || bad "983: the delete is not visible on B (last HTTP '$POLL_GOT')"
c=$(code_of -X PUT -H "Authorization: Bearer $MALLORY" -H 'content-type: application/json' -d '{"k":"mine"}' "$B/act/rooms983/r1"); [ "$c" = 201 ] || bad "983: mallory's re-create returned HTTP $c"
for cur in none 0; do
  if [ "$cur" = none ]; then o983=$(curl -gsN -m 3 -H "Authorization: Bearer $MALLORY" -H 'Accept: text/event-stream' "$B/act/rooms983/r1" 2>/dev/null || true)
  else o983=$(curl -gsN -m 3 -H "Authorization: Bearer $MALLORY" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/rooms983/r1" 2>/dev/null || true); fi
  case "$o983" in *"event: onCreate"*) ok "983 ($cur): mallory's replay on B shows her own onCreate";; *) bad "983 ($cur): no onCreate on mallory's stream (got: $o983)";; esac
  case "$o983" in *alice*|*"event: onDelete"*|*"event: onChange"*) bad "983 ($cur): an earlier incarnation's event crossed the deletion (got: $o983)";; *) ok "983 ($cur): nothing of alice's incarnation (subject, onChange, onDelete) in mallory's replay";; esac
done

# 6a. Anonymous callers and async operations on the shared store (#980). With auth configured
# every anonymous caller shares one owner namespace; the rules (list empty, GET 404, DELETE 401
# before the id lookup, respond-async ignored) must hold on the PostgreSQL op_list/op_get/op_cancel
# paths too, cross-node. Probes alice's live op from test 4 and an anonymous-OWNED row seeded
# straight into the table (what a pre-auth database or a no-auth peer node would hold), so the
# list and GET gates, not an empty table, are what keep it from anonymous callers.
if [ -n "$opid" ]; then
  anon_seed="op-0-anonseed"
  pg_sql "INSERT INTO operations (id, owner, done, result, created_at) VALUES ('$anon_seed','anonymous',true,'leak'::bytea,extract(epoch from now())::bigint)" >/dev/null
  seeded=$(pg_sql "SELECT count(*) FROM operations WHERE owner='anonymous'")
  [ "$seeded" = "1" ] && ok "seeded one anonymous-owned operation row" || bad "seeding the anonymous operation row: count=$seeded (want 1)"
  anon_l=$(curl -s -m $REQ_MAX "$B/operations" | tr -d ' \n')
  [ "$anon_l" = '{"operations":[]}' ] && ok "anonymous op_list on B is empty (alice's op and the anonymous-owned row both withheld)" || bad "anonymous op_list on B: '$anon_l' (want {\"operations\":[]})"
  ag=$(code_of "$B/operations/$opid")
  [ "$ag" = "404" ] && ok "anonymous op_get on B of alice's op -> 404" || bad "anonymous op_get on B: $ag (want 404)"
  ags=$(code_of "$B/operations/$anon_seed")
  [ "$ags" = "404" ] && ok "anonymous op_get on B of the anonymous-owned row -> 404" || bad "anonymous op_get of the anonymous-owned row: $ags (want 404)"
  adr=$(code_of -X DELETE "$B/operations/$opid"); adf=$(code_of -X DELETE "$B/operations/op-9999-nope"); ads=$(code_of -X DELETE "$B/operations/$anon_seed")
  { [ "$adr" = "401" ] && [ "$adf" = "401" ] && [ "$ads" = "401" ]; } && ok "anonymous op_cancel on B -> 401 for a real, a made-up and the anonymous-owned id" || bad "anonymous op_cancel on B: real=$adr made-up=$adf anon-owned=$ads (want 401 x3)"
  # An anonymous respond-async runs sync (200, no Location) and creates no shared-store operation.
  c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "ok"; }' \
    "$A/act/modules?verb=anonops:run&kind=action&lang=text/javascript&exec=public&$WALL")
  [ "$c" = 201 ] && ok "deploy anonops:run on A ($c)" || bad "deploy anonops:run: HTTP $c (want 201)"
  anon_h=$(curl -gs -m $REQ_MAX -D - -o /dev/null -X POST -H "Prefer: respond-async" --data-binary x "$A/act/anonops:run" | tr -d '\r')
  case "$(printf '%s' "$anon_h" | head -1)" in *" 200"*) ok "anonymous respond-async on A runs sync (200)";; *) bad "anonymous respond-async on A wanted 200, got: $(printf '%s' "$anon_h" | head -1)";; esac
  printf '%s' "$anon_h" | grep -qi '^location:' && bad "anonymous respond-async on A returned a Location" || ok "anonymous respond-async on A has no Location"
  n=$(pg_sql "SELECT count(*) FROM operations WHERE owner='anonymous'")
  [ "$n" = "1" ] && ok "the operations table holds only the seeded anonymous row (respond-async created none)" || bad "anonymous operation rows: $n (want 1, the seeded one)"
  pg_sql "DELETE FROM operations WHERE id='$anon_seed'" >/dev/null
  anon_l=$(curl -s -m $REQ_MAX "$B/operations" | tr -d ' \n')
  [ "$anon_l" = '{"operations":[]}' ] && ok "anonymous op_list on B still empty after an anonymous respond-async" || bad "anonymous op_list after anonymous respond-async: '$anon_l'"
fi

# 6. Async op LIST + CANCEL cross-node (review E): reuse the op started on A in test 4.
# op_list on B is owner-scoped (alice sees the op, bob doesn't); op_cancel on B routes to
# the shared row and is owner-scoped (bob 404, alice 200) — the cross-node analogue of the
# in-process owner-scoping unit tests, which only the integration suite can exercise.
if [ -n "$opid" ]; then
  la=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/operations" | python3 -c "import sys,json;print(sum(1 for o in json.load(sys.stdin).get('operations',[]) if o.get('name','').endswith('$opid')))" 2>/dev/null || echo 0)
  lb=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $BOB" "$B/operations" | python3 -c "import sys,json;print(len(json.load(sys.stdin).get('operations',[])))" 2>/dev/null || echo 0)
  { [ "$la" = "1" ] && [ "$lb" = "0" ]; } && ok "op_list on B is owner-scoped (alice sees the A-started op, bob sees none)" || bad "op_list cross-node: alice=$la (want 1) bob=$lb (want 0)"
  cb=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $BOB" "$B/operations/$opid")
  ca=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $ALICE" "$B/operations/$opid")
  { [ "$cb" = "404" ] && [ "$ca" = "200" ]; } && ok "op_cancel on B is owner-scoped cross-node (bob 404, alice 200)" || bad "op_cancel cross-node: bob=$cb (want 404) alice=$ca (want 200)"
  # #1025: a cancelled op's stored error is the same full problem value the in-memory backend
  # stores (problem_value(200, "cancelled", ...)). Test 4's op has long settled, and a cancel
  # leaves a done op alone, so seed an in-flight row with the same owner, cancel it on B and
  # read the shared row back.
  cseed="op-0-cancelseed"
  pg_sql "DELETE FROM operations WHERE id='$cseed'" >/dev/null   # a row left by an aborted run would already be done
  pg_sql "INSERT INTO operations (id, owner, done, created_at) SELECT '$cseed', owner, false, extract(epoch from now())::bigint FROM operations WHERE id='$opid'" >/dev/null
  cc=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $ALICE" "$B/operations/$cseed")
  [ "$cc" = "200" ] && ok "alice cancels the seeded in-flight op on B (200)" || bad "cancel of the seeded in-flight op on B: $cc (want 200)"
  cerr=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/operations/$cseed" | python3 -c '
import sys, json
e = json.load(sys.stdin).get("error") or {}
print(",".join(sorted(e)), e.get("type"), e.get("title"), e.get("status"), e.get("detail"), e.get("restact_code"))' 2>/dev/null)
  cwant="detail,restact_code,restact_verb,status,title,type about:blank OK 200 operation cancellation requested cancelled"
  [ "$cerr" = "$cwant" ] && ok "cancelled op error on B carries the full problem members" || bad "cancelled op error shape on B: '$cerr' (want '$cwant')"
  pg_sql "DELETE FROM operations WHERE id='$cseed'" >/dev/null
else
  bad "async op LIST/CANCEL: no op id captured in test 4"
fi

# 7. A failed operation's text (ADR-0214) is stored with the operation and tested on the node that reads it,
# which never ran the verb. Needs the JS runner.
if [ ! -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
  if [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "JS runner not built but RESTACT_REQUIRE_JS=1"
  else echo "  (skip) JS runner not built (scripts/build-js-runner.sh)"; fi
else
  curl -sf -m $REQ_MAX -o /dev/null -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ throw new Error("pg-op-runtime-text"); }' \
    "$A/act/modules?verb=pgfail:run&kind=action&lang=text/javascript&exec=public&wall_ms=30000" || bad "deploy pgfail:run"
  fop=$(curl -gs -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" -H 'Prefer: respond-async' --data-binary x "$A/act/pgfail:run" \
    | python3 -c 'import sys,json; print(json.load(sys.stdin).get("name") or "")' 2>/dev/null)
  fop_member() { # <node> -> the message of the operation's member, if it has one
    curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$1/$fop" \
      | python3 -c 'import sys,json; o=json.load(sys.stdin); print("done", (o["error"].get("restact_failure") or {}).get("message") or "")' 2>/dev/null
  }
  for _ in $(seq 1 100); do case "$(fop_member "$A")" in done*) break ;; esac; sleep 0.1; done
  got=$(fop_member "$B")
  case "$got" in *pg-op-runtime-text*) ok "node B shows the owner the failed operation's text" ;; *) bad "node B: no member on the failed operation: $got" ;; esac
  got=$(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/operations" | python3 -c 'import sys,json
print(*[o["error"].get("restact_failure",{}).get("message","") for o in json.load(sys.stdin)["operations"] if o["name"]==sys.argv[1]])' "$fop" 2>/dev/null)
  case "$got" in *pg-op-runtime-text*) ok "node B's listing carries it too" ;; *) bad "node B listing: no member: $got" ;; esac
  n=$(pg_sql "SELECT count(*) FROM operations WHERE id='${fop#operations/}' AND failure::text LIKE '%pg-op-runtime-text%' AND error::text NOT LIKE '%pg-op-runtime-text%'")
  [ "$n" = 1 ] && ok "the text is stored beside the problem, not in it" || bad "stored operation row: $n"
  # Replaced on node B: node A stops describing it.
  curl -sf -m $REQ_MAX -o /dev/null -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ return 1; }' "$B/act/pgfail:run/code" || bad "replace pgfail:run on B"
  got=$(fop_member "$A")
  [ "$got" = "done " ] && ok "code replaced on B: node A shows no member" || bad "after replacement on B, A answered: $got"
fi

# ============================================================================
say "Phase B: cluster-wide quota (cap=5; uses subject 'charlie')"
truncate_all
start_two RESTACT_QUOTA_CALLS=5 || exit 2
okc=0; den=0
for _ in 1 2 3 4; do
  [ "$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $CHARLIE" "$A/act/whoami:me")" = "200" ] && okc=$((okc+1)) || den=$((den+1))
  [ "$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $CHARLIE" "$B/act/whoami:me")" = "200" ] && okc=$((okc+1)) || den=$((den+1))
done
# Shared cap=5: ~5 succeed cluster-wide, the rest 429. Per-node would be all 8 ok.
{ [ "$okc" -le 6 ] && [ "$den" -ge 2 ]; } && ok "quota is cluster-wide: $okc ok / $den denied of 8 (per-node would be 8/0)" || bad "quota not shared: $okc ok / $den denied of 8"

# Windowed variant (ADR-0057): the rollover is judged by the DB clock, so a tenant
# tripped cluster-wide recovers on EVERY node once the window elapses — no restart.
say "Phase B2: windowed cluster-wide quota (cap=2, window=3s; fresh subject 'dora')"
truncate_all
DORA=$(mint dora)
start_two RESTACT_QUOTA_CALLS=2 RESTACT_QUOTA_WINDOW_SECS=3 || exit 2
w1=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $DORA" "$A/act/whoami:me")
w2=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $DORA" "$A/act/whoami:me")
w3=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $DORA" "$B/act/whoami:me")
{ [ "$w1" = "200" ] && [ "$w2" = "200" ] && [ "$w3" = "429" ]; } \
  && ok "windowed cap trips cluster-wide (A:$w1 A:$w2 B:$w3)" \
  || bad "windowed trip: want 200/200/429, got A:$w1 A:$w2 B:$w3"
# ADR-0057 signaling on PG: the 429's Retry-After is the DB-clock remaining window.
wra=$(curl -si -m $REQ_MAX -H "Authorization: Bearer $DORA" "$B/act/whoami:me" | tr -d '\r' | awk -F': ' 'tolower($1)=="retry-after"{print $2}')
case "$wra" in
  1|2|3) ok "windowed 429 Retry-After is DB-clock window-aware ($wra s <= 3s window)" ;;
  *) bad "windowed 429 Retry-After: want 1..3, got '$wra'" ;;
esac
POLL_CAP=5 poll_eq 200 code_of -H "Authorization: Bearer $DORA" "$B/act/whoami:me"; w4=$POLL_GOT
[ "$w4" = "200" ] && ok "window elapsed -> recovered on the other node (B:$w4)" \
  || bad "windowed recovery: want 200 on B after the window, got $w4"

# alice's pairwise identifier under the shared PG key, read once here and compared in Phase C and Phase L2
# (the keys table is not truncated between phases; ADR-0173 D3).
SUBJ_PY='import sys,json; print(json.load(sys.stdin).get("subject") or "")'
pwA=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/whoami:me" | python3 -c "$SUBJ_PY" 2>/dev/null)
[[ "$pwA" =~ ^[A-Za-z0-9_-]{43}$ ]] && ok "node A reads alice as a pairwise identifier" || bad "node A read '$pwA'"

# ============================================================================
# Phase C: process isolation (ADR-0019) ON the PostgreSQL backend (ADR-0050 Phase 8).
# A SINGLE node with RESTACT_ISOLATION=process and a (decoy) data dir: every invocation runs
# in a worker subprocess that reaches the verbs through the SHARED database (inheriting
# RESTACT_DATABASE_URL), so a worker's object-capability write commits to PG (advisory-
# lock serialized) and is visible to the parent — the FsStore worker's per-process locks
# are replaced by the cluster-wide ones for free.
say "Phase C: process isolation on the PG backend (single node, a data dir set; ADR-0050 Phase 8)"
truncate_all
# The image sets RESTACT_DATA_DIR=/data: a data dir must NOT make the worker leave PG (restact#255).
PHASE_C_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-pg-c.XXXXXX")"
start_one RESTACT_ISOLATION=process RESTACT_DATA_DIR="$PHASE_C_DATA" || exit 2

# The startup line must announce the PG-backed worker path (not the old "not supported").
if grep -q "postgresql-backed" "$LOGA"; then
  ok "host selected the postgresql-backed isolation worker path"
else bad "isolation worker did not select the PG path; log:"; tail -5 "$LOGA"; fi

# A worker runs a verb loaded from PG blobs (the JS runner + script, in the subprocess):
# whoami:me is a function, so this also exercises the GET + identity-capability path.
who=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/whoami:me")
# The verb reads alice as a pairwise identifier, never her name (ADR-0173 D4); the shared PG key makes it the
# one Phase B2 read, and another caller reads a different one.
subj() { printf '%s' "$1" | python3 -c 'import sys,json; print(json.load(sys.stdin).get("subject") or "")' 2>/dev/null; }
whosub=$(subj "$who")
whoC=$(subj "$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $CHARLIE" "$A/act/whoami:me")")
[[ "$whosub" =~ ^[A-Za-z0-9_-]{43}$ ]] && ok "worker ran a verb from PG (whoami:me -> $who)" || bad "worker invoke: got '$who'"
[ -n "$whosub" ] && [ "$whosub" = "$pwA" ] && ok "the isolation parent (decoy data dir) uses the shared PG key: alice reads as on the non-isolated nodes" || bad "isolated read '$whosub', non-isolated '$pwA'"
[ -n "$whoC" ] && [ "$whoC" != "$whosub" ] && ok "another caller reads a different identifier" || bad "charlie read '$whoC', alice '$whosub'"

# A worker OBJECT-CAPABILITY write persists to the shared PG store: two separate worker
# subprocesses each obj.get -> obj.set the counter, so 1 then 2 proves durable
# read-your-writes THROUGH Postgres (a fresh worker re-reads the prior count from PG).
w1=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" "$A/act/counters/iso:increment")
w2=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" "$A/act/counters/iso:increment")
seen=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/counters/iso")
if printf '%s' "$w1" | grep -q '"count":1' && printf '%s' "$w2" | grep -q '"count":2' && printf '%s' "$seen" | grep -q '"2"'; then
  ok "worker object.set committed to PG and the parent reads it back ($w1 -> $w2, stored=$seen)"
else bad "worker object write: incr1=$w1 incr2=$w2 stored=$seen (want count 1,2 / stored 2)"; fi

# Worker-published events are captured and republished to the parent's SSE bus.
SSEC="$RUN_DIR/iso-sse.txt"
: > "$SSEC"
( curl -N -s -m $STREAM_MAX -H "Authorization: Bearer $ALICE" -H "Accept: text/event-stream" "$A/act/counters/iso" > "$SSEC" ) &
ssec=$!
# The counter already exists, so a connected stream replays its retained event(s) at once; that
# first event proves the subscription is up. Then the increment's event must arrive on top of it.
poll_file_has "$SSEC" "^event:"
# Settle the replay count: retained events can arrive in separate writes, so take `base` only
# once two reads 0.4 s apart agree, else a late replayed event would pass for the increment's.
base=-1; cur=$(grep -ac '^event:' "$SSEC")
while [ "$cur" != "$base" ]; do base=$cur; sleep 0.4; cur=$(grep -ac '^event:' "$SSEC"); done
curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" "$A/act/counters/iso:increment" -o /dev/null
for _ in $(seq 1 $((POLL_CAP * 5))); do [ "$(grep -ac '^event:' "$SSEC")" -gt "$base" ] && break; sleep 0.2; done
kill "$ssec" 2>/dev/null; wait "$ssec" 2>/dev/null
nsse=$(grep -ac '^event:' "$SSEC")
if [ "$nsse" -gt "$base" ]; then
  ok "worker-published events reach the parent's SSE bus ($nsse event line(s), $base before the increment)"
else bad "isolation SSE: the increment's event never reached the parent ($nsse event line(s), $base before it)"; fi

# Phase C2: a database password that lives only in `~/.pgpass`. A confined worker holds no HOME, so the
# host hands it the resolved file as PGPASSFILE; without it the worker cannot authenticate and the verb fails.
say "Phase C2: process isolation, confinement required, the password only in ~/.pgpass"
truncate_all
PGPASS_HOME="$(mktemp -d "${TMPDIR:-/tmp}/restact-pg-home.XXXXXX")"
# The password-free URL and the .pgpass line (host:port:db:user:password, `:` and `\\` escaped) come from the suite's URL.
PGPASS_URL=$(python3 - "$RESTACT_DATABASE_URL" "$PGPASS_HOME/.pgpass" <<'PY'
import sys, urllib.parse as up
u = up.urlsplit(sys.argv[1])
esc = lambda x: (x or "*").replace("\\", "\\\\").replace(":", "\\:")
user, host, port = up.unquote(u.username or ""), u.hostname or "localhost", u.port or 5432
open(sys.argv[2], "w").write(":".join([esc(host), str(port), esc(u.path.lstrip("/")), esc(user), esc(up.unquote(u.password or ""))]) + "\n")
netloc = "%s@%s:%d" % (up.quote(user, safe=""), "[%s]" % host if ":" in host else host, port)
print(up.urlunsplit((u.scheme, netloc, u.path, u.query, "")))
PY
)
chmod 600 "$PGPASS_HOME/.pgpass"
# One boot for both C2 legs, so the home directory is the only difference between them. The caller's PGPASSWORD and
# PGPASSFILE are dropped so they cannot stand in for the password the leg says lives only in ~/.pgpass.
c2_spawn() { # $1 = the host's HOME
  stop_hosts
  ports_free || echo "warning: node ports still held after stop_hosts"
  env -u PGPASSWORD -u PGPASSFILE RESTACT_ISOLATION=process RESTACT_WORKER_CONFINEMENT=required RESTACT_DATA_DIR="$PHASE_C_DATA" \
    RESTACT_DATABASE_URL="$PGPASS_URL" HOME="$1" RESTACT_PG_CONNECT_ATTEMPTS=1 RESTACT_PG_CONNECT_TIMEOUT_SECS=10 \
    RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_BIND="$A" ./target/debug/restactd >"$LOGA" 2>&1 &
  C2_PID=$!; PG_PIDS+=("$C2_PID"); disown "$C2_PID" 2>/dev/null || true
}
if printf '%s' "$PGPASS_URL" | python3 -c 'import sys,urllib.parse as up; sys.exit(0 if up.urlsplit(sys.stdin.read()).password is None else 1)'; then
  c2_spawn "$PGPASS_HOME"
  c2_up=""
  for _ in $(seq 1 3000); do
    kill -0 "$C2_PID" 2>/dev/null || break
    curl -sf "$A/healthz" >/dev/null 2>&1 && { c2_up=1; break; }
    sleep 0.1
  done
  [ -n "$c2_up" ] && nodes_ready "$A" || { echo "host did not start; log:"; tail -20 "$LOGA"; exit 2; }
  p1=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" "$A/act/counters/pgpass:increment")
  p2=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" "$A/act/counters/pgpass:increment")
  if printf '%s' "$p1" | grep -q '"count":1' && printf '%s' "$p2" | grep -q '"count":2'; then
    ok "a confined worker authenticated from ~/.pgpass alone ($p1 -> $p2)"
  else bad "a confined worker could not use ~/.pgpass: $p1 / $p2; log:"; tail -5 "$LOGA"; fi
  # Negative control: the same boot with an empty home. The URL names no password, so the leg above passed only
  # because of the `.pgpass` under HOME; without one the host must not authenticate, and its own log must say why.
  say "Phase C2 control: the same boot with no ~/.pgpass"
  NOPASS_HOME="$(mktemp -d "${TMPDIR:-/tmp}/restact-pg-nohome.XXXXXX")"
  stop_hosts
  # Wait for the first host to exit, so its log is not truncated under it and its port is free for the control.
  for _ in $(seq 1 100); do kill -0 "$C2_PID" 2>/dev/null || break; sleep 0.1; done
  c2_spawn "$NOPASS_HOME"
  np_up=""
  for _ in $(seq 1 600); do
    kill -0 "$C2_PID" 2>/dev/null || break
    curl -sf "$A/healthz" >/dev/null 2>&1 && { np_up=1; break; }
    sleep 0.1
  done
  np_out=""
  if [ -n "$np_up" ]; then
    nodes_ready "$A"
    np_out=$(curl -sf -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" "$A/act/counters/pgpass:increment")
  fi
  np_auth=$(grep -a 'cannot connect to RESTACT_DATABASE_URL: error returned from database: password authentication failed' "$LOGA" | head -1)
  if [ -n "$np_out" ]; then bad "the control authenticated with no ~/.pgpass, so the leg above proves nothing: $np_out"
  elif [ -n "$np_auth" ]; then ok "without a ~/.pgpass the same boot is refused by the database (host up: ${np_up:-no}): $np_auth"
  else bad "the control did not authenticate, but its log shows no authentication failure (host up: ${np_up:-no}); log:"; tail -10 "$LOGA"; fi
  rm -rf "$NOPASS_HOME"
else bad "Phase C2 could not build a password-free URL"; fi
rm -rf "$PGPASS_HOME"

# ============================================================================
# Phase D: cross-node CONTROL-PLANE propagation (ADR-0050). Each node builds its
# in-memory registry once at startup; a runtime deploy/remove on one node must reach
# the others. Node A deploys a brand-new verb → `NOTIFY restact_deployments` → node B's
# deployment LISTEN loop reloads that route from the shared store, so the verb becomes
# invokable on B without a restart; a remove on A propagates the same way.
say "Phase D: cross-node verb-registry propagation (deploy on A, invoke on B; ADR-0050)"
truncate_all
start_two || exit 2

# Deploy a fresh JS verb on node A (a deploy NEITHER node had at startup).
dep=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" \
  -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){return "xn:"+i;}' \
  "$A/act/modules?verb=xnode:echo&kind=function&lang=text/javascript&$WALL")
[ "$dep" = "201" ] && ok "deployed xnode:echo on node A (HTTP $dep)" || bad "deploy on A returned $dep"

# Give the NOTIFY → LISTEN → reload a moment, then invoke on node B.
ok_b=""
for _ in $(seq 1 50); do
  body=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/xnode:echo" 2>/dev/null)
  case "$body" in *"xn:"*) ok_b=1; break;; esac
  sleep 0.2
done
[ -n "$ok_b" ] && ok "verb deployed on A is invokable on B after propagation ($body)" \
  || bad "cross-node deploy: B never saw xnode:echo (last body='$body')"

# Remove on A → the removal propagates → B no longer resolves it (405/404, not 200).
hreq -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/xnode:echo/code"
setup_ok "Phase D setup: DELETE xnode:echo/code on A"
gone=""
for _ in $(seq 1 50); do
  c=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/xnode:echo")
  case "$c" in 404|405) gone=1; break;; esac
  sleep 0.2
done
[ -n "$gone" ] && ok "verb removed on A becomes unresolvable on B after propagation (HTTP $c)" \
  || bad "cross-node remove: B still resolved xnode:echo (HTTP $c)"

# restact#204: create-only deploy and verb policy writes are atomic ACROSS nodes. The per-node
# serialization used to decide on each node's own (stale) registry, so two nodes both answered 201.
# Both nodes are live and unsynchronised here (no sleep between the two requests).
say "Phase D: create-only deploy and policy write are cluster-wide atomic (restact#204)"
RACE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/restact-pg-race.XXXXXX")
for i in $(seq 1 10); do
  race_pids=()
  for n in A B; do
    base=$A; [ "$n" = B ] && base=$B
    ( curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" \
        -H 'If-None-Match: *' -H 'Content-Type: text/javascript' --data-binary "function invoke(i){return \"co$n\";}" \
        "$base/act/modules?verb=cohort$i:go&kind=function&lang=text/javascript&$WALL" >"$RACE_DIR/code-$i-$n" ) &
    race_pids+=($!)
  done
  wait "${race_pids[@]}"
done
co_bad=0
for i in $(seq 1 10); do
  ca=$(cat "$RACE_DIR/code-$i-A" 2>/dev/null); cb=$(cat "$RACE_DIR/code-$i-B" 2>/dev/null)
  case "$ca $cb" in "201 412"|"412 201") ;; *) co_bad=$((co_bad+1)); echo "    route cohort$i:go -> A=$ca B=$cb (want one 201 and one 412)";; esac
done
[ "$co_bad" = 0 ] && ok "10 concurrent create-only deploys over two nodes: exactly one 201 and one 412 per route" \
  || bad "create-only: $co_bad of 10 routes did not get exactly one 201 and one 412"

# Policy write on B racing an owner re-upload on A: neither write may be lost.
pol_bad=0
for i in $(seq 1 5); do
  hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){return "v1";}' "$A/act/modules?verb=polrace$i:go&kind=function&lang=text/javascript&$WALL"
  setup_ok "Phase D policy setup: deploy polrace$i:go" || { pol_bad=$((pol_bad+1)); continue; }
  poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/polrace$i:go/code" || { bad "polrace$i:go did not propagate to B"; pol_bad=$((pol_bad+1)); continue; }
  ( curl -s -m $REQ_MAX -o /dev/null -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
      --data-binary 'function invoke(i){return "v2";}' "$A/act/modules?verb=polrace$i:go&kind=function&lang=text/javascript&$WALL" ) &
  race_a=$!
  ( curl -s -m $REQ_MAX -o /dev/null -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
      -d '{"execute":"public"}' "$B/act/polrace$i:go/policy" ) &
  race_b=$!
  wait "$race_a" "$race_b"
  # Each node's registry converges on the committed record through the LISTEN loop, so poll (up to
  # POLL_CAP) until the code is v2 and the policy is public before judging a lost write.
  for node in "$A" "$B"; do
    end=$(( $(mono_s) + POLL_CAP ))
    while :; do
      code=$(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$node/act/polrace$i:go/code")
      pol=$(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$node/act/polrace$i:go/policy")
      case "$code" in *v2*) case "$pol" in *public*) break;; esac;; esac
      [ "$(mono_s)" -ge "$end" ] && break
      sleep 0.2
    done
    case "$code" in *v2*) ;; *) pol_bad=$((pol_bad+1)); echo "    polrace$i on $node: re-upload lost (code='$code')";; esac
    case "$pol" in *public*) ;; *) pol_bad=$((pol_bad+1)); echo "    polrace$i on $node: policy write lost (policy='$pol')";; esac
  done
done
[ "$pol_bad" = 0 ] && ok "policy PUT on B racing a re-upload on A: neither write lost, on both nodes" \
  || bad "policy/re-upload race lost a write ($pol_bad finding(s))"

# restact#1168: two verbs on one object (`propsN:a` via A, `propsN:b` via B) declaring the same data
# property at once: the per-object-pattern props: lock plus the store-backed check admit exactly one.
props_bad=0
for i in $(seq 1 10); do
  for v in a b; do
    hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
      --data-binary 'function invoke(i){return "p";}' "$A/act/modules?verb=props$i:$v&kind=function&lang=text/javascript&$WALL"
    setup_ok "Phase D props setup: deploy props$i:$v" || { props_bad=$((props_bad+1)); continue 2; }
  done
  for v in a b; do
    poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/props$i:$v/code" || { bad "props$i:$v did not propagate to B"; props_bad=$((props_bad+1)); continue 2; }
  done
  ( curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
      -d '{"dataProperties":[{"name":"count"}]}' "$A/act/props$i:a/props" >"$RACE_DIR/props-$i-A" ) &
  race_a=$!
  ( curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
      -d '{"dataProperties":[{"name":"count"}]}' "$B/act/props$i:b/props" >"$RACE_DIR/props-$i-B" ) &
  race_b=$!
  wait "$race_a" "$race_b"
  pa=$(cat "$RACE_DIR/props-$i-A" 2>/dev/null); pb=$(cat "$RACE_DIR/props-$i-B" 2>/dev/null)
  case "$pa $pb" in "204 409"|"409 204") ;; *) props_bad=$((props_bad+1)); echo "    object props$i -> A(props$i:a)=$pa B(props$i:b)=$pb (want one 204 and one 409)";; esac
done
[ "$props_bad" = 0 ] && ok "D/props: 10 concurrent same-name property declarations across two nodes: exactly one 204 and one 409 per object" \
  || bad "D/props: $props_bad of 10 objects did not get exactly one 204 and one 409"
rm -rf "$RACE_DIR"

# ADR-0238: a maxBytes declared on A is refused there, and on B once B has loaded the declaration.
mb_put() { # mb_put <node label> <base>
  hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -d '{"title":"abcde"}' "$2/act/xmb/o"
  case "$HRC $HCODE $HBODY" in
    "0 413 "*'"restact_code":"object-too-large"'*) ok "D/maxBytes: node $1 refuses a value over the limit (413 object-too-large)" ;;
    *) bad "D/maxBytes: node $1: wanted 413 object-too-large, got curl=$HRC HTTP $HCODE body='$(printf '%s' "$HBODY" | tr '\n\r' '  ' | cut -c1-300)'" ;;
  esac
  hreq -H "Authorization: Bearer $ALICE" "$2/act/xmb/o"
  case "$HBODY" in *'"title":"old"'*) ok "D/maxBytes: node $1 still holds the old value" ;; *) bad "D/maxBytes: node $1 does not hold the old value (HTTP $HCODE)" ;; esac
}
b_sees_limit() { curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/xmb/%7Bid%7D:write/props" | grep -q '"maxBytes":4' && echo yes; }
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){return "p";}' "$A/act/modules?verb=xmb/%7Bid%7D:write&kind=action&lang=text/javascript&$WALL"
if setup_ok "D/maxBytes setup: deploy xmb/{id}:write"; then
  poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/xmb/%7Bid%7D:write/code" || bad "D/maxBytes: xmb/{id}:write did not propagate to B"
  hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -d '{"title":"old"}' "$A/act/xmb/o"
  setup_ok "D/maxBytes setup: seed xmb/o"
  hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
    -d '{"dataProperties":[{"name":"title","maxBytes":4}]}' "$A/act/xmb/%7Bid%7D:write/props"
  if setup_ok "D/maxBytes: node A accepts the declaration"; then
    ok "D/maxBytes: node A accepts the declaration (HTTP $HCODE)"
    mb_put A "$A"
    # Polled on the declaration, not with writes: a node that has not loaded it would store the value.
    if poll_eq yes b_sees_limit; then mb_put B "$B"; else bad "D/maxBytes: node B never showed the declared limit"; fi
  fi
fi

# ============================================================================
# Phase E: atomic-invocation over PG (review TEST-C1 — the C1 fix's only coverage).
# Under RESTACT_CONSISTENCY=atomic-invocation a verb's whole write set (its bound object
# + a foreign set-at) commits via PgStore::put_attrs_batch in ONE transaction. A trap
# discards the WHOLE set; success commits it atomically — and a reader on the OTHER node
# sees all-or-nothing, never a torn subset (the cross-node isolation the per-key
# autocommit path lacked). Invocations on A; reads on B (shared object_attrs).
say "Phase E: atomic-invocation over PG — whole write set commits/discards atomically (TEST-C1)"
truncate_all
start_two RESTACT_CONSISTENCY=atomic-invocation || exit 2
TRADE='function invoke(i){ obj.set("gold","10"); obj.setAt("vault/1","holder","alice"); if(String(i)==="boom") throw new Error("abort"); return obj.getAt("vault/1","holder")||"none"; }'
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
  --data-binary "$TRADE" "$A/act/modules?verb=bank:trade&kind=action&lang=text/javascript&$WALL"
setup_ok "Phase E setup: deploy bank:trade" || exit 2
# Trap on A → NEITHER key exists on B (atomic discard of the whole set). The trap invoke is
# EXPECTED to fail (the verb throws), so assert it did not succeed rather than that it is 2xx.
hreq -X POST -H "Authorization: Bearer $ALICE" --data-binary 'boom' "$A/act/bank:trade"
# Require that the verb RAN and threw (script-error), not merely a non-2xx (000, 401, 429 ...).
if [ "$HRC" != 0 ] || ! printf '%s' "$HBODY" | grep -q 'script-error'; then
  bad "Phase E setup: trap invoke did not reach the verb: curl=$HRC HTTP $HCODE body='$(printf '%s' "$HBODY" | tr '\n\r' '  ' | cut -c1-300)'"; exit 2
fi
bcode=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/bank")
vcode=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/vault/1")
{ [ "$bcode" = "404" ] && [ "$vcode" = "404" ]; } \
  && ok "atomic discard on trap: B sees neither key (bank=$bcode vault=$vcode)" \
  || bad "atomic discard: bank=$bcode vault=$vcode (want 404/404)"
# Success on A → BOTH keys visible TOGETHER on B (one transaction, no torn subset).
hreq -X POST -H "Authorization: Bearer $ALICE" --data-binary 'ok' "$A/act/bank:trade"
setup_ok "Phase E setup: invoke bank:trade" || exit 2
bankb=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/bank")
vaultb=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/vault/1")
if printf '%s' "$bankb" | grep -q '"gold":"10"' && printf '%s' "$vaultb" | grep -q '"holder":"alice"'; then
  ok "atomic commit: both keys committed together, visible on B (bank=$bankb vault=$vaultb)"
else bad "atomic commit: bank=$bankb vault=$vaultb (want gold:10 + holder:alice)"; fi

# Each verb of a call tree commits or discards its own writes, on both executor backends: calls on A, reads on B.
# tree:catch returns the code it caught, since a refused call would leave the same objects as a callee that failed.
tree_deploy() { # tree_deploy LABEL VERB SOURCE [EXTRA_QUERY]
  hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$3" \
    "$A/act/modules?verb=$2&kind=action&lang=text/javascript&$WALL${4:-}"
  setup_ok "[$1] Phase E setup: deploy $2" || exit 2
}
tree_reads() { # tree_reads LABEL WHAT OBJECT WANT
  local g; g=$(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/$3")
  case "$g" in *"\"v\":\"$4\""*) ok "[$1] $2";; *) bad "[$1] $2: $3 is '$g' (want v:$4)";; esac
}
for mode in "" "RESTACT_ISOLATION=process"; do
  lbl="${mode:-in-process}"
  if [ -n "$mode" ]; then truncate_all; start_two "$mode" RESTACT_CONSISTENCY=atomic-invocation || exit 2; fi
  for o in caller-discarded callee-kept caller-kept callee-discarded; do
    hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{"v":"old"}' "$A/act/tree/$o"
    setup_ok "[$lbl] Phase E setup: create tree/$o" || exit 2
  done
  tree_deploy "$lbl" tree:kid 'function invoke(i){ obj.setAt("tree/callee-kept","v","new"); return "ok"; }'
  tree_deploy "$lbl" tree:kidfail 'function invoke(i){ obj.setAt("tree/callee-discarded","v","new"); throw new Error("callee"); }'
  tree_deploy "$lbl" tree:top 'function invoke(i){ obj.setAt("tree/caller-discarded","v","new"); compose("tree:kid",""); throw new Error("after " + obj.getAt("tree/callee-kept","v")); }' '&calls=tree:kid'
  tree_deploy "$lbl" tree:catch 'function invoke(i){ obj.setAt("tree/caller-kept","v","new"); try { compose("tree:kidfail",""); return "no-error"; } catch(e){ return String(e.message).split("\x01")[2]; } }' '&calls=tree:kidfail'
  hreq -X POST -H "Authorization: Bearer $ALICE" --data-binary 'go' "$A/act/tree:top"
  case "$HBODY" in *"after new"*) ok "[$lbl] the caller fails after its callee committed";; *) bad "[$lbl] tree:top: curl=$HRC HTTP $HCODE body='$HBODY'";; esac
  tree_reads "$lbl" "the failed caller's own write is discarded" tree/caller-discarded old
  tree_reads "$lbl" "the callee's write outlives its caller's failure" tree/callee-kept new
  hreq -X POST -H "Authorization: Bearer $ALICE" --data-binary 'go' "$A/act/tree:catch"
  [ "$HBODY" = script-error ] && ok "[$lbl] the caller catches its callee's failure" || bad "[$lbl] tree:catch: curl=$HRC HTTP $HCODE body='$HBODY'"
  tree_reads "$lbl" "the surviving caller's write is committed" tree/caller-kept new
  tree_reads "$lbl" "the failed callee's write is discarded" tree/callee-discarded old
  # A verb's events go out with its commit: a stream on B has none of the failed call's and both of the good one's.
  hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{"v":"1"}' "$A/act/held/topic"
  setup_ok "[$lbl] Phase E setup: create held/topic" || exit 2
  tree_deploy "$lbl" held:run 'function invoke(i){ publish("held/topic", String(i)==="boom" ? "lost" : "first"); obj.setAt("held/row","v",String(i)); publish("held/topic", String(i)==="boom" ? "lost" : "second"); if(String(i)==="boom") throw new Error("abort"); return "ok"; }' '&event=allow'
  hreq -X POST -H "Authorization: Bearer $ALICE" --data-binary 'boom' "$A/act/held:run"
  case "$HBODY" in *script-error*) ok "[$lbl] the failing verb reached its error";; *) bad "[$lbl] held:run boom: curl=$HRC HTTP $HCODE body='$HBODY'";; esac
  hreq -X POST -H "Authorization: Bearer $ALICE" --data-binary 'go' "$A/act/held:run"
  setup_ok "[$lbl] Phase E setup: invoke held:run" || exit 2
  held=""
  for _ in 1 2 3; do
    held=$(curl -sN -m 5 -H "Authorization: Bearer $ALICE" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/held/topic" \
      | sed -n 's/^event: *//p' | tr -d '\r' | grep -v '^on' | tr '\n' ' ')
    case "$held" in *second*) break ;; esac
  done
  [ "$held" = "first second " ] && ok "[$lbl] only the good verb's events went out, in order" || bad "[$lbl] the topic's events on B are '$held' (want 'first second ')"
done

# ============================================================================
# Phase F: DB-aware readiness probe (review 4B-H3). /readyz pings the store (SELECT 1 on
# PG), so an orchestrator drains a node whose DB link is down instead of fail-opening.
say "Phase F: DB-aware readiness probe (4B-H3)"
rc=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' "$A/readyz")
[ "$rc" = "200" ] && ok "/readyz returns 200 when the DB is reachable" || bad "/readyz returned $rc (want 200)"

# ============================================================================
# Phase G: a schedule fires ONCE cluster-wide, not once per node (review TEST-H3). The
# due-based CAS in claim_schedule arbitrates; the registration reconcile loop makes the
# schedule known on both nodes. ~once/interval over the window; per-node double-firing
# would roughly double the count.
say "Phase G: schedule fires once cluster-wide (TEST-H3)"
truncate_all
start_two RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 || exit 2
TICK='function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); if (!obj.get("first")) obj.set("first", String(i)); obj.set("due", String(i)); return String(n); }'
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
  --data-binary "$TICK" "$A/act/modules?verb=sch:tick&kind=action&lang=text/javascript&$WALL"
setup_ok "Phase G setup: deploy sch:tick" || exit 2
# The target is deployed on BOTH nodes before registering, so both could fire it (the dedup is real).
poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/sch:tick/code" \
  || bad "schedule setup: sch:tick did not propagate to B (last HTTP '$POLL_GOT')"
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"target":"sch:tick","intervalSeconds":1}' "$A/act/schedules"
setup_ok "Phase G setup: register schedule" || exit 2
sreg=$HBODY
sid=$(printf '%s' "$sreg" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
# Tightened (review E): an 8s window at interval=1 fires ~8× single cluster-wide; per-node
# double-firing would be ~16×. The bound [4,12] = below 1.5× the window, so it cleanly
# distinguishes single-fire (passes) from per-node doubling (~16, fails), while the lower
# bound 4 also rejects a schedule that barely fired (the old [2,7] passed at just 2).
sleep 8
n=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/sch" \
  | python3 -c "import sys,json;print(int(json.load(sys.stdin).get('count','0')))" 2>/dev/null || echo 0)
{ [ "$n" -ge 4 ] && [ "$n" -le 12 ]; } \
  && ok "schedule fired ~once/interval cluster-wide over 8s (count=$n; per-node doubling ~16 would fail)" \
  || bad "schedule fire count=$n (want 4..12 single-fire; per-node double-firing ~16 would exceed)"
# The first firing's dueAt comes from the row the claim replaced, whichever node won it: exactly creation
# plus one interval, and not after firedAt (the first input is kept, so a slow later firing cannot skew it).
screated=$(printf '%s' "$sreg" | python3 -c "import sys,json;print(json.load(sys.stdin).get('createdAt',''))" 2>/dev/null)
dchk=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/sch" \
  | CREATED="$screated" python3 -c "import os,sys,json;d=json.loads(json.load(sys.stdin).get('first','{}'));print('ok' if d['dueAt'] == int(os.environ['CREATED'])+1 and d['dueAt'] <= d['firedAt'] else 'bad %s' % d)" 2>/dev/null || echo "bad: unreadable")
[ "$dchk" = "ok" ] && ok "the first firing's dueAt is creation plus the interval, not after firedAt" \
  || bad "firing input dueAt: $dchk"
# lastFiredAt on node B comes from the store's `last_fired` column. B's copy changes only on a reload,
# and a registration NOTIFY triggers one, so register a 1 h schedule on A: once it shows on B, B has
# reloaded every row, the fired one (carrying its column value) and the new one (never fired).
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"target":"sch:tick","intervalSeconds":3600}' "$A/act/schedules"
setup_ok "Phase G setup: register a 1 h schedule" || exit 2
sid_long=$(printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/schedules/$sid_long" \
  || bad "the 1 h schedule did not reach node B (last HTTP '$POLL_GOT')"
lchk=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/schedules/$sid" \
  | python3 -c "import sys,json;print('ok' if json.load(sys.stdin).get('lastFiredAt') else 'missing')" 2>/dev/null || echo "bad: unreadable")
[ "$lchk" = "ok" ] && ok "a fired schedule carries lastFiredAt on node B" || bad "lastFiredAt on B after firing: $lchk"
lnone=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/schedules/$sid_long" \
  | python3 -c "import sys,json;print('ok' if 'lastFiredAt' not in json.load(sys.stdin) else 'present')" 2>/dev/null || echo "bad: unreadable")
[ "$lnone" = "ok" ] && ok "a schedule that has not fired has no lastFiredAt on node B" || bad "lastFiredAt before any firing: $lnone"
hreq -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/schedules/$sid_long" >/dev/null 2>&1
# Registration read plane (review E): the schedule is listable on A and fetchable by id on
# B (list_schedules / schedule_item), and a DELETE on A removes it cluster-wide
# (delete_registration + the registration NOTIFY reconcile).
slist=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/schedules" \
  | python3 -c "import sys,json;print(sum(1 for r in json.load(sys.stdin).get('schedules',[]) if r.get('id')=='$sid'))" 2>/dev/null || echo 0)
sitem=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/schedules/$sid")
{ [ "$slist" = "1" ] && [ "$sitem" = "200" ]; } \
  && ok "schedule is listable on A + fetchable by id on B (list=$slist item=$sitem)" \
  || bad "schedule list/item: list=$slist (want 1) item=$sitem (want 200)"
sdel=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/schedules/$sid")
sgone=""
for _ in $(seq 1 50); do
  c=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/schedules/$sid")
  [ "$c" = "404" ] && { sgone=1; break; }; sleep 0.2
done
{ [ "$sdel" = "204" ] && [ -n "$sgone" ]; } \
  && ok "schedule DELETE on A removes it cluster-wide (delete=$sdel, B=404)" \
  || bad "schedule delete: del=$sdel (want 204) gone=$sgone"

# ============================================================================
# Phase H: a subscription fires ONCE cluster-wide per event, not once per node (review E —
# the claim_subscription_fire dedup, previously untested). Every node receives every event
# via NOTIFY/LISTEN, so without the (sub,event) claim BOTH nodes would fire the target.
# Deploy the target + register the subscription on A, wait until BOTH propagate to B, then
# publish exactly ONE matching event and assert the target ran exactly ONCE cluster-wide.
say "Phase H: subscription fires once cluster-wide per event (claim_subscription_fire dedup)"
truncate_all
start_two RESTACT_SUB_MIN_GAP_MS=1 || exit 2
# A counter-increment action bound to object `subcount` — the subscription target.
BUMP='function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }'
hsetup=1
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
  --data-binary "$BUMP" "$A/act/modules?verb=subcount:bump&kind=action&lang=text/javascript&$WALL"
setup_ok "Phase H setup: subcount:bump deploy" || hsetup=""
# ADR-0110: a subscription binds an EXISTING, readable topic object, so `bell/1` is created
# FIRST and the single event under test is its next write (an onChange).
if [ -n "$hsetup" ]; then
  hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
    -d '{"k":"v0"}' "$A/act/bell/1"
  setup_ok "Phase H setup: bell/1 PUT" || hsetup=""
fi
subid=""
if [ -n "$hsetup" ]; then
  hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
    -d '{"target":"subcount:bump","topic":"bell/1","event":"onChange"}' "$A/act/subscriptions"
  subid=$(printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
  if [ -z "$subid" ]; then
    bad "Phase H setup: subscription registration returned no id: curl=$HRC HTTP $HCODE body='$(printf '%s' "$HBODY" | tr '\n\r' '  ' | cut -c1-300)'"; hsetup=""
  fi
fi
# Wait until BOTH the target verb AND the subscription have propagated to B, so the dedup
# is genuinely exercised (both nodes hold the subscription and can run the target — either
# could win the claim). Without this the test could pass trivially (only A ever fires).
# A failed setup above is already one FAIL; the dependent assertions are skipped, not cascaded.
subready() {
  local vc sc
  vc=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/subcount:bump/code")
  sc=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/subscriptions" | python3 -c "import sys,json;print(sum(1 for r in json.load(sys.stdin).get('subscriptions',[]) if r.get('target')=='subcount:bump'))" 2>/dev/null || echo 0)
  if [ "$vc" = "200" ] && [ "${sc:-0}" -ge 1 ] 2>/dev/null; then echo ready; else echo "verb=$vc sub=$sc"; fi
}
subcnt() { curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/subcount" \
  | python3 -c "import sys,json;print(int(json.load(sys.stdin).get('count','0')))" 2>/dev/null || echo 0; }
if [ -n "$hsetup" ]; then
  if poll_eq ready subready; then
    # Publish exactly ONE matching event: rewrite bell/1 (one onChange on topic bell/1).
    hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
      -d '{"k":"v"}' "$A/act/bell/1"
    if setup_ok "Phase H setup: bell/1 event PUT"; then
      poll_ge 1 subcnt   # the fire has landed; the fixed wait below is the quiet window for a (wrong) second fire
      sleep 2
      n=$(subcnt)
      [ "$n" = "1" ] && ok "one event fired the subscription exactly once cluster-wide (count=$n)" \
        || bad "subscription single-fire: count=$n (want 1; 2 = both nodes fired = broken dedup; 0 = never fired)"
    fi
  else
    bad "subscription single-fire setup: verb/subscription did not propagate to B within ${POLL_CAP}s (last: $POLL_GOT)"
  fi
  # Subscription read plane (review E): fetchable by id on B (subscription_item) + DELETE on A.
  subitem=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/subscriptions/$subid")
  subdel=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/subscriptions/$subid")
  { [ "$subitem" = "200" ] && [ "$subdel" = "204" ]; } \
    && ok "subscription fetchable by id on B + DELETE on A (item=$subitem del=$subdel)" \
    || bad "subscription item/delete: item=$subitem (want 200) del=$subdel (want 204)"
fi

# ADR-0110: the read gate on a multi-node host. bob subscribes on node A to a topic alice
# lets him read; alice revokes and writes on node B (that write is the probe event, because
# the gate reads state AFTER the write). Every node skips it, so bob's counter is unchanged;
# the re-grant write then delivers exactly ONCE cluster-wide -- one node's skip never
# consumed the cross-node claim or the min gap.
say "Phase H2 (ADR-0110): the read gate skips per node and never consumes the claim"
# The subscription filters on `onChange`: bell/2's own `onCreate` reaches each node through the
# asynchronous PostgreSQL LISTEN fan-out and can arrive AFTER the registration below, so an
# unfiltered subscription races it (a delivery that is correct, but not the probe under test).
BH="Authorization: Bearer $BOB"; AH="Authorization: Bearer $ALICE"
hreq -X POST -H "$BH" -H 'Content-Type: text/javascript' \
  --data-binary "$BUMP" "$A/act/modules?verb=subbob:bump&kind=action&lang=text/javascript&$WALL"
setup_ok "H2 setup: subbob:bump deploy"
hreq -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"v":"0","$policy":{"read":["owner","sub:bob"]}}' "$A/act/bell/2"
setup_ok "H2 setup: bell/2 PUT"
bsub=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "$BH" -H 'Content-Type: application/json' \
  -d '{"target":"subbob:bump","topic":"bell/2","event":"onChange"}' "$A/act/subscriptions")
[ "$bsub" = "201" ] && ok "bob registers on a topic alice lets him read (201)" || bad "bob's readable registration: $bsub (want 201)"
bunread=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "$BH" -H 'Content-Type: application/json' \
  -d '{"target":"subbob:bump","topic":"bell/never"}' "$A/act/subscriptions")
[ "$bunread" = "404" ] && ok "registration on an absent topic is 404 on a PG host (got $bunread)" || bad "absent-topic registration: $bunread (want 404)"
ready=""
for _ in $(seq 1 50); do
  sc=$(curl -sf -m $REQ_MAX -H "$BH" "$B/act/subscriptions" | python3 -c "import sys,json;print(sum(1 for r in json.load(sys.stdin).get('subscriptions',[]) if r.get('target')=='subbob:bump'))" 2>/dev/null || echo 0)
  vc=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "$BH" "$B/act/subbob:bump/code")
  { [ "$sc" -ge 1 ] && [ "$vc" = "200" ]; } && { ready=1; break; }; sleep 0.2
done
[ -n "$ready" ] || bad "H2 setup: bob's subscription/verb did not propagate to B (sub=$sc verb=$vc)"
bcnt() { curl -sf -m $REQ_MAX -H "$BH" "$A/act/subbob" | python3 -c "import sys,json;print(int(json.load(sys.stdin).get('count','0')))" 2>/dev/null || echo 0; }
hreq -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"v":"1","$policy":{"read":["owner"]}}' "$B/act/bell/2"   # revoke; this write is the probe
h2rev=1; setup_ok "H2 setup: bell/2 revoke PUT" || h2rev=""
sleep 3
n=$(bcnt)
if [ -n "$h2rev" ]; then   # a lost probe write would make the count=0 check pass vacuously
  [ "$n" = "0" ] && ok "revoked: no node delivered (bob's count=$n)" || bad "revoked: bob's subscription delivered ($n; want 0)"
fi
curl -sf -m $REQ_MAX -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"v":"2","$policy":{"read":["owner","sub:bob"]}}' "$B/act/bell/2" -o /dev/null   # re-grant
n=0; for _ in $(seq 1 50); do n=$(bcnt); [ "$n" -ge 1 ] && break; sleep 0.2; done
sleep 2; n=$(bcnt)
[ "$n" = "1" ] && ok "re-granted: delivered exactly once cluster-wide (count=$n; the skip consumed no claim)" \
  || bad "re-granted: count=$n (want 1; 0 = a skip consumed the claim/gap, 2 = dedup broke)"

skiplines=$(cat "$LOGA" "$LOGB" 2>/dev/null | grep -c "delivery skipped by the read gate: registrant 'bob', reason=not-readable")
if [ -n "$h2rev" ]; then
  [ "$skiplines" = "1" ] && ok "the skip is logged exactly once across both nodes (only the claim winner logs)" \
    || bad "skip log lines across both nodes: $skiplines (want exactly 1)"
fi

# ADR-0159: the pre-delete read set crosses the PostgreSQL event transport, so the onDelete is decided
# by the gate on every node against the set the deleting node captured, and delivered exactly once.
DELBUMP='function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }'
hreq -X POST -H "$AH" -H 'Content-Type: text/javascript' \
  --data-binary "$DELBUMP" "$A/act/modules?verb=subdel:bump&kind=action&lang=text/javascript&$WALL"
setup_ok "H2 setup: subdel:bump deploy"
hreq -X PUT -H "$AH" -H 'content-type: application/json' -d '{"k":"v"}' "$A/act/bell/3"
setup_ok "H2 setup: bell/3 PUT"
dsub=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "$AH" -H 'Content-Type: application/json' \
  -d '{"target":"subdel:bump","topic":"bell/3","event":"onDelete"}' "$A/act/subscriptions")
[ "$dsub" = "201" ] && ok "alice registers an onDelete subscription on her own topic (201)" || bad "onDelete registration: $dsub (want 201)"
ready=""
for _ in $(seq 1 50); do
  sc=$(curl -sf -m $REQ_MAX -H "$AH" "$B/act/subscriptions" | python3 -c "import sys,json;print(sum(1 for r in json.load(sys.stdin).get('subscriptions',[]) if r.get('target')=='subdel:bump'))" 2>/dev/null || echo 0)
  [ "$sc" -ge 1 ] && { ready=1; break; }; sleep 0.2
done
[ -n "$ready" ] || bad "H2 setup: the onDelete subscription did not propagate to B"
hreq -X DELETE -H "$AH" "$A/act/bell/3"
hdel=1; setup_ok "H2 setup: bell/3 DELETE" || hdel=""
dcount() { curl -sf -m $REQ_MAX -H "$AH" "$A/act/subdel" | python3 -c "import sys,json;print(int(json.load(sys.stdin).get('count','0')))" 2>/dev/null || echo 0; }
if [ -n "$hdel" ]; then   # a lost DELETE would make the count checks meaningless
  poll_ge 1 dcount >/dev/null; sleep 2; dn=$(dcount)
  [ "$dn" = "1" ] && ok "onDelete is delivered exactly once cluster-wide over PostgreSQL (count=$dn)" || bad "onDelete count=$dn over PostgreSQL (want 1; 0 = the set did not cross the transport)"
  if grep -q 'reason=no-pre-delete-snapshot' "$LOGA" "$LOGB" 2>/dev/null; then
    bad "a node still withheld the onDelete as no-pre-delete-snapshot"
  else
    ok "no node logged reason=no-pre-delete-snapshot for the onDelete"
  fi
fi

# ADR-0159 negative: bob's subscription on alice's object is revoked BEFORE the delete; the set captured at
# the delete excludes him, so no node delivers the onDelete to bob, and the skip is logged once.
nlog4=$(cat "$LOGA" "$LOGB" 2>/dev/null | grep -c "registrant 'bob', reason=not-readable")
hreq -X POST -H "$BH" -H 'Content-Type: text/javascript' \
  --data-binary "$DELBUMP" "$A/act/modules?verb=subdelbob:bump&kind=action&lang=text/javascript&$WALL"
setup_ok "H2 setup: subdelbob:bump deploy"
hreq -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"k":"v","$policy":{"read":["owner","sub:bob"]}}' "$A/act/bell/4"
setup_ok "H2 setup: bell/4 PUT (bob may read)"
bsub=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "$BH" -H 'Content-Type: application/json' \
  -d '{"target":"subdelbob:bump","topic":"bell/4","event":"onDelete"}' "$A/act/subscriptions")
[ "$bsub" = "201" ] && ok "bob registers an onDelete subscription while he may read bell/4 (201)" || bad "bob's onDelete registration: $bsub (want 201)"
hreq -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"k":"v","$policy":{"read":["owner"]}}' "$A/act/bell/4"
rev4=1; setup_ok "H2 setup: bell/4 revoke PUT" || rev4=""
hreq -X DELETE -H "$AH" "$A/act/bell/4"
del4=1; setup_ok "H2 setup: bell/4 DELETE" || del4=""
sleep 3
if [ -n "$rev4" ] && [ -n "$del4" ]; then
  bn=$(curl -sf -m $REQ_MAX -H "$BH" "$A/act/subdelbob" | python3 -c "import sys,json;print(int(json.load(sys.stdin).get('count','0')))" 2>/dev/null || echo 0)
  [ "$bn" = "0" ] && ok "revoked before the delete: no node delivered the onDelete to bob (count=$bn)" || bad "bob received an onDelete after his read was revoked (count=$bn; want 0)"
  n4=$(cat "$LOGA" "$LOGB" 2>/dev/null | grep -c "registrant 'bob', reason=not-readable")
  [ "$n4" -eq $((nlog4 + 1)) ] && ok "the withheld delivery is logged once with reason=not-readable" || bad "not-readable lines for bob grew by $((n4 - nlog4)) over the delete (want 1; 0 = the gate did not decide it, e.g. no-pre-delete-snapshot)"
fi

# ADR-0110 (added after review): a delivery SKIPPED by the read gate takes the same claim a
# delivery takes (it advances the subscription's cursor, restact#683), so it is FINAL: a peer that
# evaluates the event later cannot deliver it. A restarted node's listener starts at the log head it
# read when it connected, so a restart re-reads nothing. This restart leg guards that start and the
# skip's claim together.
# The object is created WITH its policy in ONE PUT, and the subscription filters on `onChange`, so
# the setup events (the object's own `onCreate`, below the registration) are never candidates.
say "Phase H3 (ADR-0110): subscription skip is final across a node restart"
hreq -X POST -H "$BH" -H 'Content-Type: text/javascript' \
  --data-binary "$BUMP" "$A/act/modules?verb=subbob5:bump&kind=action&lang=text/javascript&$WALL"
setup_ok "H3 setup: subbob5:bump deploy"
hreq -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"v":"0","$policy":{"read":["owner","sub:bob"]}}' "$A/act/bell/5"
setup_ok "H3 setup: bell/5 PUT"
h3=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "$BH" -H 'Content-Type: application/json' \
  -d '{"target":"subbob5:bump","topic":"bell/5","event":"onChange"}' "$A/act/subscriptions")
[ "$h3" = "201" ] && ok "H3: bob registers on bell/5 (201)" || bad "H3 registration: $h3 (want 201)"
ready=""; dl=$(( $(mono_s) + POLL_CAP ))
while [ "$(mono_s)" -lt "$dl" ]; do
  sc=$(curl -sf -m $REQ_MAX -H "$BH" "$B/act/subscriptions" | python3 -c "import sys,json;print(sum(1 for r in json.load(sys.stdin).get('subscriptions',[]) if r.get('target')=='subbob5:bump'))" 2>/dev/null || echo 0)
  vc=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "$BH" "$B/act/subbob5:bump/code")
  { [ "$sc" -ge 1 ] && [ "$vc" = "200" ]; } && { ready=1; break; }; sleep 0.2
done
[ -n "$ready" ] || bad "H3 setup: bob's subscription/verb did not propagate to B"
h3n() { curl -sf -m $REQ_MAX -H "$BH" "$1/act/subbob5" | python3 -c "import sys,json;print(int(json.load(sys.stdin).get('count','0')))" 2>/dev/null || echo 0; }
hreq -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"v":"1","$policy":{"read":["owner"]}}' "$B/act/bell/5"   # revoke; this write is event E
h3rev=1; setup_ok "H3 setup: bell/5 revoke PUT (event E)" || h3rev=""
sleep 3
c=$(h3n "$A")
if [ -n "$h3rev" ]; then   # without E the two negative checks would pass vacuously
  [ "$c" = "0" ] && ok "H3: E was skipped and claimed (count=$c)" || bad "H3: E was delivered while revoked (count=$c; want 0)"
fi
curl -sf -m $REQ_MAX -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"v":"2","$policy":{"read":["owner","sub:bob"]}}' "$B/act/bell/5" -o /dev/null   # re-grant; itself an event
poll_ge 1 h3n "$A" \
  || bad "H3: the re-grant's delivery never landed (count='$POLL_GOT'; want >= 1)"   # c0 is the baseline the restart must not move
c0=$(h3n "$A")
# Restart BOTH nodes over the same database (restarting only A would need a per-node handle this
# script does not keep; both is stricter). Neither re-reads the log, so E must not come back.
start_two RESTACT_SUB_MIN_GAP_MS=1 || exit 2
sleep 6   # long enough for any (wrong) redelivery of E to land
c1=$(h3n "$A")
if [ -n "$h3rev" ]; then
  [ "$c1" = "$c0" ] && ok "H3: nothing was redelivered after the restart replay (count=$c1)" \
    || bad "H3: count $c0 -> $c1 after the restart (E was redelivered on replay)"
fi
curl -sf -m $REQ_MAX -X PUT -H "$AH" -H 'content-type: application/json' \
  -d '{"v":"3","$policy":{"read":["owner","sub:bob"]}}' "$A/act/bell/5" -o /dev/null   # positive control
c2=$c1; for _ in $(seq 1 50); do c2=$(h3n "$A"); [ "$c2" -gt "$c1" ] && break; sleep 0.2; done
[ "$c2" = "$((c1+1))" ] && ok "H3: the subscription is live after the restart (count=$c2)" \
  || bad "H3: positive control count=$c2 (want $((c1+1)))"
# Non-vacuity is proven by ATTACK, not by reading: with the listener's start at the log head
# reverted AND the skip's claim removed from the host temporarily, the c1 assertion above MUST fail
# (c0 -> c0+1). Either change alone is caught elsewhere (H6 and the claim unit test), so this leg
# only goes red when both are gone.

# ----------------------------------------------------------------------------
# restact#683: the PostgreSQL claim state is one cursor per subscription, created at the log head.
# Helpers shared by H4-H6: B holds the verb and the subscription; the counter is the verb's object.
h_ready() { # $1 = target verb: ready once node B holds the verb and a subscription for it
  local vc sc
  vc=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "$AH" "$B/act/$1/code")
  sc=$(curl -sf -m $REQ_MAX -H "$AH" "$B/act/subscriptions" | python3 -c "import sys,json;print(sum(1 for r in json.load(sys.stdin).get('subscriptions',[]) if r.get('target')=='$1'))" 2>/dev/null || echo 0)
  if [ "$vc" = "200" ] && [ "${sc:-0}" -ge 1 ] 2>/dev/null; then echo ready; else echo "verb=$vc sub=$sc"; fi
}
h_count() { # $1 = counter object
  curl -sf -m $REQ_MAX -H "$AH" "$A/act/$1" | python3 -c "import sys,json;print(int(json.load(sys.stdin).get('count','0')))" 2>/dev/null || echo 0
}
h_put() { # $1 = object path, $2 = body (default {"k":"v"}): alice writes it on node A
  local body=${2:-'{"k":"v"}'}
  hreq -X PUT -H "$AH" -H 'content-type: application/json' -d "$body" "$A/act/$1"
}
h_sub() { # $1 = target, $2 = topic, $3 = event: alice registers on A; prints the id
  hreq -X POST -H "$AH" -H 'Content-Type: application/json' \
    -d "{\"target\":\"$1\",\"topic\":\"$2\",\"event\":\"$3\"}" "$A/act/subscriptions"
  printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null
}

say "Phase H4 (restact#683): a subscription never receives an event published before it was registered, even through a restart"
truncate_all
start_two RESTACT_SUB_MIN_GAP_MS=1 || exit 2
hreq -X POST -H "$AH" -H 'Content-Type: text/javascript' \
  --data-binary "$BUMP" "$A/act/modules?verb=subpre:bump&kind=action&lang=text/javascript&$WALL"
h4=1; setup_ok "H4 setup: subpre:bump deploy" || h4=""
for i in 1 2 3; do   # one onCreate and two onChange, all BEFORE the registration
  [ -n "$h4" ] && { h_put pre/7 "{\"v\":\"$i\"}"; setup_ok "H4 setup: pre/7 PUT $i" || h4=""; }
done
if [ -n "$h4" ]; then
  h4id=$(h_sub subpre:bump pre/7 onChange)
  if [ -z "$h4id" ]; then bad "H4 setup: registration returned no id"; h4=""; fi
fi
if [ -n "$h4" ]; then
  if poll_eq ready h_ready subpre:bump; then
    start_two RESTACT_SUB_MIN_GAP_MS=1 || exit 2   # both nodes restart over the same database
    sleep 6   # long enough for a (wrong) delivery of the earlier events to land
    n=$(h_count subpre)
    [ "$n" = "0" ] && ok "H4: nothing published before the registration was delivered, through a restart (count=$n)" \
      || bad "H4: count=$n after a restart (want 0: an event from before the registration was delivered)"
    poll_eq ready h_ready subpre:bump >/dev/null
    h_put pre/7 '{"v":"4"}'   # positive control: an event after the registration fires it
    setup_ok "H4 setup: pre/7 control PUT" && { poll_ge 1 h_count subpre; sleep 1; n=$(h_count subpre)
      [ "$n" = "1" ] && ok "H4: a later event fires the subscription once (count=$n)" || bad "H4: positive control count=$n (want 1)"; }
  else
    bad "H4 setup: verb/subscription did not propagate to B within ${POLL_CAP}s (last: $POLL_GOT)"
  fi
fi

say "Phase H6 (restact#683, restact#220): a restart never delivers an event every node dropped"
truncate_all
start_two RESTACT_SUB_MIN_GAP_MS=60000 || exit 2
hreq -X POST -H "$AH" -H 'Content-Type: text/javascript' \
  --data-binary "$BUMP" "$A/act/modules?verb=subgap:bump&kind=action&lang=text/javascript&$WALL"
h6=1; setup_ok "H6 setup: subgap:bump deploy" || h6=""
[ -n "$h6" ] && { h_put gap/1 '{"v":"0"}'; setup_ok "H6 setup: gap/1 PUT" || h6=""; }
if [ -n "$h6" ]; then
  h6id=$(h_sub subgap:bump gap/1 onChange)
  if [ -z "$h6id" ]; then bad "H6 setup: registration returned no id"; h6=""; fi
fi
if [ -n "$h6" ]; then
  if poll_eq ready h_ready subgap:bump; then
    # Three quick writes under a one-minute min gap: the 1st fires on one node, the 2nd on the other
    # (the node that did not fire is not gap-blocked), and the 3rd falls inside BOTH nodes' gaps.
    for i in 1 2 3; do h_put gap/1 "{\"v\":\"w$i\"}"; setup_ok "H6 setup: gap/1 write $i" || h6=""; sleep 0.4; done
    sleep 3
    n=$(h_count subgap)
    if [ -n "$h6" ]; then
      [ "$n" = "2" ] && ok "H6: two of the three events fired, the third was dropped by both nodes (count=$n)" \
        || bad "H6 setup: count=$n before the restart (want 2: one fire per node, the third gap-dropped)"
      start_two RESTACT_SUB_MIN_GAP_MS=1 || exit 2
      sleep 6   # long enough for a (wrong) delivery of the dropped event to land
      n=$(h_count subgap)
      [ "$n" = "2" ] && ok "H6: the restart delivered nothing the nodes had dropped (count=$n)" \
        || bad "H6: count=$n after the restart (want 2: the dropped event was delivered late)"
      poll_eq ready h_ready subgap:bump >/dev/null
      h_put gap/1 '{"v":"w4"}'   # positive control
      setup_ok "H6 setup: control PUT" && { poll_ge 3 h_count subgap; sleep 1; n=$(h_count subgap)
        [ "$n" = "3" ] && ok "H6: a later event fires once (count=$n)" || bad "H6: positive control count=$n (want 3)"; }
    fi
  else
    bad "H6 setup: verb/subscription did not propagate to B within ${POLL_CAP}s (last: $POLL_GOT)"
  fi
fi

say "Phase H5 (restact#683): subscription claim state does not grow with events"
truncate_all
start_two RESTACT_SUB_MIN_GAP_MS=1 || exit 2
hreq -X POST -H "$AH" -H 'Content-Type: text/javascript' \
  --data-binary "$BUMP" "$A/act/modules?verb=subgrow:bump&kind=action&lang=text/javascript&$WALL"
h5=1; setup_ok "H5 setup: subgrow:bump deploy" || h5=""
[ -n "$h5" ] && { h_put grow/1 '{"v":"0"}'; setup_ok "H5 setup: grow/1 PUT" || h5=""; }
h5ids=""
if [ -n "$h5" ]; then
  for _ in 1 2 3 4; do
    id=$(h_sub subgrow:bump grow/1 onDelete)
    if [ -z "$id" ]; then bad "H5 setup: registration returned no id"; h5=""; break; fi
    h5ids="$h5ids '$id',"
  done
fi
if [ -n "$h5" ]; then
  poll_eq ready h_ready subgrow:bump >/dev/null
  for i in $(seq 1 100); do   # each DELETE is an onDelete event: a read-gate skip on every node
    curl -s -m $REQ_MAX -o /dev/null -X DELETE -H "$AH" "$A/act/grow/1"
    curl -s -m $REQ_MAX -o /dev/null -X PUT -H "$AH" -H 'content-type: application/json' -d '{"v":"x"}' "$A/act/grow/1"
  done
  sleep 3
  # Each delete's onDelete is delivered to the four subscriptions (the registrant reads the object), so the
  # counter moving proves the claim path ran; a withheld event would leave it at 0.
  poll_ge 4 h_count subgrow >/dev/null
  g5=$(h_count subgrow)
  [ "$g5" -ge 4 ] && ok "H5: the cycles produced onDelete deliveries (count=$g5), so the claim path ran" \
    || bad "H5: the cycles delivered nothing (count=$g5; the loop proved nothing)"
  mine=$(pg_sql "SELECT count(*) FROM subscription_cursors WHERE sub_id IN (${h5ids%,})")
  [ "$mine" = "4" ] && ok "H5: the four subscriptions hold four cursors after 100 cycles (count=$mine)" \
    || bad "H5: cursors for the four subscriptions: '$mine' (want 4)"
  tot=$(pg_sql "SELECT (SELECT count(*) FROM subscription_cursors) - (SELECT count(*) FROM registrations WHERE kind = 'subscription')")
  [ "$tot" = "0" ] && ok "H5: one cursor per subscription in the whole table (difference=$tot)" \
    || bad "H5: cursors minus subscriptions = '$tot' (want 0)"
  old=$(pg_sql "SELECT coalesce(to_regclass('subscription_fires')::text, '')")
  [ -z "$old" ] && ok "H5: no per-event marker table" || bad "H5: the per-event marker table is still there ('$old')"
fi

# ============================================================================
# Phase I: object collection listing + DELETE + idempotency-claim RELEASE (review E) —
# PgStore::list_objects / delete_attrs and PgSharedState::idem_release, none of which the
# other phases exercise.
say "Phase I: object listing + DELETE + idempotency release (list_objects/delete_attrs/idem_release)"
truncate_all
start_two || exit 2
# list_objects: an object written on A is enumerated by GET /act on B.
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
  -d '{"k":"v"}' "$A/act/widgets/1" -o /dev/null
lst=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act" \
  | python3 -c "import sys,json;print(sum(1 for o in json.load(sys.stdin).get('objects',[]) if o.get('path')=='widgets/1'))" 2>/dev/null || echo 0)
[ "$lst" = "1" ] && ok "object written on A is listed by GET /act on B (list_objects)" \
  || bad "object listing: widgets/1 not in B's GET /act ($lst)"
# delete_attrs: DELETE on A removes it cluster-wide.
hreq -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/widgets/1"
setup_ok "Phase I setup: DELETE widgets/1 on A"
wgone=""
for _ in $(seq 1 50); do
  c=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/widgets/1")
  [ "$c" = "404" ] && { wgone=1; break; }; sleep 0.2
done
[ -n "$wgone" ] && ok "DELETE /act/widgets/1 on A removes it cluster-wide (delete_attrs; B=404)" \
  || bad "object delete: B still resolves widgets/1"
# idem_release: a keyed action that TRAPS must RELEASE its claim, so a retry with the same
# key runs again (not a 409 'in progress'). A trapping JS action gives a deterministic error.
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ throw new Error("nope"); }' "$A/act/modules?verb=boom:go&kind=action&lang=text/javascript&$WALL"
boomok=1; setup_ok "Phase I setup: deploy boom:go" || boomok=""
if [ -n "$boomok" ]; then
  ir1=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: rel1" "$A/act/boom:go")
  ir2=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H "Idempotency-Key: rel1" "$A/act/boom:go")
  { [ "$ir2" != "409" ] && [ "$ir2" = "$ir1" ]; } \
    && ok "failed keyed action releases its idempotency claim; retry re-ran ($ir1 then $ir2, not 409=in-progress)" \
    || bad "idem_release: first=$ir1 retry=$ir2 (retry must re-run, not 409)"
fi

# ============================================================================
# Phase J: admin surfaces on PG (review E + B2) — the operator reset (wipe_all + the
# SharedState/Quota/RegState resets) and the checkpoint-discovery suppression that proves
# PgStore::supports_checkpoint() gates the advertised token.
say "Phase J: admin reset + checkpoint suppression (wipe_all/reset, supports_checkpoint; B2)"
truncate_all
start_two RESTACT_ADMIN_RESET=public RESTACT_ADMIN_CHECKPOINT=public || exit 2
# B2: even with RESTACT_ADMIN_CHECKPOINT set, discovery must NOT advertise admin-checkpoint
# on the PG backend (PgStore::supports_checkpoint() == false).
hascp=$(curl -sf -m $REQ_MAX "$A/.well-known/restact" \
  | python3 -c "import sys,json;print('admin-checkpoint' in json.load(sys.stdin)['service']['features'])" 2>/dev/null)
[ "$hascp" = "False" ] && ok "discovery omits admin-checkpoint on PG even when configured (B2; supports_checkpoint)" \
  || bad "checkpoint discovery: admin-checkpoint present=$hascp (want False on PG)"
# PgStore::checkpoint refuses → POST /admin/checkpoint is non-2xx.
cpc=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" "$A/admin/checkpoint")
case "$cpc" in 2*) bad "checkpoint on PG returned $cpc (want non-2xx — unsupported)";; *) ok "POST /admin/checkpoint refused on PG (HTTP $cpc; PgStore::checkpoint)";; esac
# Reset: state written on A is wiped cluster-wide (wipe_all + SharedState/Quota/RegState reset).
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
  -d '{"k":"v"}' "$A/act/gone/1" -o /dev/null
# The reset measured 2.6-8.3 s on a loaded box (the same with or without the readyz poll), mostly
# the post-reset bootstrap_all (restact#381), so it gets a generous cap: a 10 s curl timeout
# reported 000 for a reset that had run.
rcode=$(curl -s -m 60 -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" "$A/admin/reset")
rgone=""
for _ in $(seq 1 50); do
  c=$(curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act/gone/1")
  [ "$c" = "404" ] && { rgone=1; break; }; sleep 0.2
done
{ [ "$rcode" = "200" ] && [ -n "$rgone" ]; } \
  && ok "POST /admin/reset wipes tenant state cluster-wide (wipe_all; reset=$rcode, B=404)" \
  || bad "admin reset: code=$rcode (want 200) gone=$rgone"

# ============================================================================
# Phase K: the event_log is bounded on insert (restact#669), with per-topic prune marks.
# No prune tick is involved: the bound holds the instant a publish commits.
say "Phase K: the event_log is bounded on insert (EVENT_LOG_CAP, EVENT_LOG_MAX_BYTES, per-topic marks)"
truncate_all
start_two RESTACT_PG_EVENT_LOG_CAP=3 || exit 2
# 6 writes to one object -> 6 events (1 onCreate + 5 onChange), over the cap of 3.
for i in 1 2 3 4 5 6; do
  curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
    -d "{\"n\":\"$i\"}" "$A/act/kpr$$/1" -o /dev/null
done
# B replays exactly the newest 3 at once: no waiting for a tick (the default interval is 300 s).
PF="$RUN_DIR/prune-sse.txt"
sse_events() { : > "$PF"; ( curl -N -s -m 2 -H "Authorization: Bearer $ALICE" -H "Accept: text/event-stream" ${2:+-H "Last-Event-ID: $2"} "$B/act/$1" > "$PF" ) & wait $! 2>/dev/null; }
sse_events kpr$$/1
pev=$(grep -ac '^event:' "$PF")
[ "$pev" = 3 ] \
  && ok "the cap bounded the event_log on insert: B replays exactly $pev events (cap 3) with no prune tick" \
  || bad "bounded log: replay returned $pev events (want exactly 3); stream: $(grep -aE '^(event|id):' "$PF" | tr '\n' ' ')"
# A quiet topic whose own event was trimmed. Its cursor at that event gets no gap; one below it gets one gap with no count.
curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d '{"q":"1"}' "$A/act/kq$$/1" -o /dev/null
sse_events kq$$/1
QID=$(sed -n 's/^id: *//p' "$PF" | head -1)
for i in 1 2 3 4 5; do   # push the quiet topic's event out of the 3-row log
  curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
    -d "{\"n\":\"$i\"}" "$A/act/kpr$$/1" -o /dev/null
done
if [ -z "$QID" ]; then bad "quiet topic: no event id captured (the intercept did not fire; stream: $(head -c 200 "$PF" | tr "\n" " "))"; else
  sse_events kq$$/1 "$QID"
  g=$(grep -ac '^event: gap' "$PF")
  [ "$g" = 0 ] && ok "a resume at the quiet topic's own trimmed event gets no gap" || bad "quiet topic resume at its own event got $g gap frame(s) (want 0)"
  sse_events kq$$/1 "$((QID - 1))"
  g=$(grep -ac '^event: gap' "$PF"); m=$(grep -a -A1 '^event: gap' "$PF" | grep -aoE '"missed": *[0-9]+' | grep -oE '[0-9]+' | head -1)
  { [ "$g" = 1 ] && [ -z "$m" ]; } && ok "a cursor one below the trimmed event gets one gap that names no count" || bad "cursor below the mark: $g gap frame(s), missed='$m' (want 1, none)"
fi
# The host refuses to start on a bad bound and names the variable.
for kv in RESTACT_PG_EVENT_LOG_MAX_BYTES=1000 RESTACT_PG_EVENT_LOG_CAP=0; do
  stop_hosts; ports_free
  RESTACT_BIND="$A" env "$kv" RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd >"$LOGA" 2>&1 &
  hp=$!; PG_PIDS+=("$hp")
  rc=""; test_host_wait_exit "$hp" 60 curl -sf -m 2 "$A/healthz" && rc=$TEST_HOST_EXIT
  if [ -z "$rc" ]; then bad "$kv: $(test_host_not_refused "$LOGA")"; stop_hosts
  elif [ "$rc" != 0 ] && grep -aq "${kv%%=*}" "$LOGA"; then ok "$kv refused at boot (exit $rc, the message names the variable)"
  else bad "$kv: exit $rc, log: $(head -c 200 "$LOGA" | tr '\n' ' ')"; fi
done

# ============================================================================
# Phase K2 (restact#1020, ADR-0156): alice's events, her delete, then mallory's re-create and more writes than the
# cap, so alice's events, the onDelete and mallory's first events are all trimmed. The resume gap names no count
# (ADR-0169) and nothing of alice's.
say "Phase K2: the gap for the re-creator names no count and none of the earlier incarnation's events (ADR-0156)"
truncate_all
start_two RESTACT_PG_EVENT_LOG_CAP=6 || exit 2
KD="k2del$$/1"
KJ() { curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $1" -H 'content-type: application/json' -d "$2" "$A/act/$KD" -o /dev/null; }
KJ "$ALICE" '{"a":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' # mallory subscribes to it
PF="$RUN_DIR/restact-pg-k2-sse.txt"
sse_k2() { : > "$PF"; ( curl -N -s -m 2 -H "Authorization: Bearer $MALLORY" -H "Accept: text/event-stream" ${2:+-H "Last-Event-ID: $2"} "$B/act/$1" > "$PF" ) & wait $! 2>/dev/null; }
poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/$KD" >/dev/null
sse_k2 "$KD"
AID=$(sed -n 's/^id: *//p' "$PF" | head -1)
KJ "$ALICE" '{"a":"2"}'; KJ "$ALICE" '{"a":"3"}'
c=$(code_of -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/$KD"); [ "$c" = 204 ] || bad "K2: alice's delete returned HTTP $c"
c=$(code_of -X PUT -H "Authorization: Bearer $MALLORY" -H 'content-type: application/json' -d '{"m":"0"}' "$A/act/$KD"); [ "$c" = 201 ] || bad "K2: mallory's re-create returned HTTP $c"
for i in 1 2 3 4 5 6 7 8; do KJ "$MALLORY" "{\"m\":\"$i\"}"; done
if [ -z "$AID" ]; then bad "K2: no event id captured for alice's first event (the intercept did not fire; stream: $(head -c 200 "$PF" | tr '\n' ' '))"; else
  sse_k2 "$KD" "$AID"
  g=$(grep -ac '^event: gap' "$PF"); m=$(grep -a -A1 '^event: gap' "$PF" | grep -aoE '"missed": *[0-9]+' | grep -oE '[0-9]+' | head -1)
  { [ "$g" = 1 ] && [ -z "$m" ]; } && ok "K2: alice's cursor resumed by mallory gets one gap that names no count" \
    || bad "K2: $g gap frame(s), missed='$m' (want 1, none)"
  case "$(cat "$PF")" in *alice*|*"event: onDelete"*) bad "K2: the earlier incarnation's events reached mallory's resume (got: $(head -c 300 "$PF" | tr '\n' ' '))";; *) ok "K2: nothing of alice's incarnation (subject, onDelete) in mallory's resume";; esac
fi

# ============================================================================
say "Phase L: ordered/predicate/keyset query over PG (PgStore::query SQL override; ADR-0053)"
# `GET /act` only drives the prefix+path-ordered scan; the ordered-by-property, DESC,
# equality-predicate, and keyset-cursor SQL is reached via the native `sys:query`
# verb (RESTACT_DEMO_NATIVE), run AS the caller. Seed on A, query on B → the SQL
# override answers over the shared DB cross-node.
truncate_all
start_two RESTACT_DEMO_NATIVE=1 || exit 2
for kv in 'c 2026-03-03 note' 'a 2026-03-01 note' 'b 2026-03-02 reply'; do
  set -- $kv
  curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
    -d "{\"ts\":\"$2\",\"kind\":\"$3\"}" "$A/act/qfeed/$1" -o /dev/null
done
# sys:query is a function → GET ?input=<json>; tails the leaf path segments in order.
qB() { curl -gsf -m $REQ_MAX -G -H "Authorization: Bearer $ALICE" --data-urlencode "input=$1" "$B/act/sys:query" \
  | python3 -c "import sys,json;print(','.join(r['path'].split('/')[-1] for r in json.load(sys.stdin)['rows']))" 2>/dev/null; }

asc=$(qB '{"prefix":"qfeed/","orderBy":"ts"}')
[ "$asc" = "a,b,c" ] && ok "PG query orders ASC by a property (a,b,c)" || bad "PG ordered ASC wrong ($asc)"
desc=$(qB '{"prefix":"qfeed/","orderBy":"ts","descending":true}')
[ "$desc" = "c,b,a" ] && ok "PG query orders DESC by a property (c,b,a)" || bad "PG ordered DESC wrong ($desc)"
pred=$(qB '{"prefix":"qfeed/","orderBy":"ts","key":"kind","val":"note"}')
[ "$pred" = "a,c" ] && ok "PG query applies the equality predicate (a,c)" || bad "PG predicate wrong ($pred)"

# Keyset pagination: page 1 (limit 1) → 'a' + a next cursor; page 2 with that cursor →
# 'b' (the PG `(order,path) > (cursor)` keyset, not OFFSET).
p1=$(curl -gsf -m $REQ_MAX -G -H "Authorization: Bearer $ALICE" --data-urlencode 'input={"prefix":"qfeed/","orderBy":"ts","limit":1}' "$B/act/sys:query")
p1path=$(echo "$p1" | python3 -c "import sys,json;print(json.load(sys.stdin)['rows'][0]['path'].split('/')[-1])" 2>/dev/null)
# restact#291: the continuation is ONE sealed token string (`next`), threaded back as `cursor`.
cord=$(echo "$p1" | python3 -c "import sys,json;n=json.load(sys.stdin)['next'];print(n if isinstance(n,str) else '')" 2>/dev/null)
{ [ "$p1path" = "a" ] && [ -n "$cord" ]; } && ok "PG query page 1 (limit 1) → 'a' + sealed keyset token" || bad "PG keyset page1 wrong (path=$p1path next='$cord': want a string token)"
p2path=$(qB "{\"prefix\":\"qfeed/\",\"orderBy\":\"ts\",\"limit\":1,\"cursor\":\"$cord\"}")
[ "$p2path" = "b" ] && ok "PG query keyset cursor advances to 'b' (not OFFSET)" || bad "PG keyset page2 wrong ($p2path)"

# restact#456: GET /act takes a `prefix`; the page token is bound to it across nodes.
PT=$(curl -gs -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act?prefix=qfeed/&pageSize=1" \
  | sed -n 's/.*"nextPageToken":"\([^"]*\)".*/\1/p')
[ -n "$PT" ] && ok "node A issues a prefix=qfeed/ nextPageToken" || bad "node A issued no token for prefix=qfeed/&pageSize=1"
pb=$(curl -gs -m $REQ_MAX -w '\n%{http_code}' -H "Authorization: Bearer $ALICE" "$B/act?prefix=qfeed/&pageSize=1&pageToken=$PT")
pc=${pb##*$'\n'}
pp=$(printf '%s' "${pb%$'\n'*}" | python3 -c "import sys,json;print(','.join(o['path'] for o in json.load(sys.stdin)['objects']))" 2>/dev/null)
{ [ "$pc" = 200 ] && [ "$pp" = "qfeed/b" ]; } \
  && ok "the prefix token continues on B with the same prefix (200, next row qfeed/b)" \
  || bad "prefix token on B: HTTP $pc rows '$pp' (want 200, qfeed/b)"
c=$(code_of -H "Authorization: Bearer $ALICE" "$B/act?prefix=qcol/&pageSize=1&pageToken=$PT")
[ "$c" = 400 ] && ok "the same token presented with prefix=qcol/ is refused ($c)" || bad "prefix token with another prefix got HTTP $c (want 400)"

# restact#378: PostgreSQL orders by BYTES, not by the database collation. These four leaves
# sort differently under en_US.utf8 (ws-a, ws/A, ws/a, WS, case- and punctuation-blind).
for leaf in WS ws-a ws/A ws/a; do
  curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
    -d '{"ts":"1","kind":"x"}' "$A/act/qcol/$leaf" -o /dev/null
done
bytes=$(curl -gsf -m $REQ_MAX -G -H "Authorization: Bearer $ALICE" --data-urlencode 'input={"prefix":"qcol/"}' "$B/act/sys:query" \
  | python3 -c "import sys,json;print(','.join(r['path'][len('qcol/'):] for r in json.load(sys.stdin)['rows']))" 2>/dev/null)
[ "$bytes" = "WS,ws-a,ws/A,ws/a" ] \
  && ok "PG sys:query orders by bytes (WS, ws-a, ws/A, ws/a)" \
  || bad "PG sys:query byte order wrong ($bytes; want WS,ws-a,ws/A,ws/a)"

# ============================================================================
# Phase L2 (restact#291, ADR-0071 A4): the page-token key is ONE row in `host_keys`, created by
# whichever node boots first and loaded by every other, so a listing token or a `sys:query`
# cursor issued by node A is accepted by node B, a forged one is refused, and the key survives a
# restart of every node. Reuses Phase L's `qfeed/*` objects and its two native-verb nodes.
say "Phase L2: sealed page tokens across nodes (host_keys; restact#291)"
LT=$(curl -gs -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act?pageSize=1" | sed -n 's/.*"nextPageToken":"\([^"]*\)".*/\1/p')
[ -n "$LT" ] && ok "node A issues a listing nextPageToken" || bad "node A issued no nextPageToken"
c=$(code_of -H "Authorization: Bearer $ALICE" "$B/act?pageSize=1&pageToken=$LT")
[ "$c" = 200 ] && ok "a listing token issued by A is accepted by B ($c)" || bad "listing token from A refused by B (HTTP $c)"
c=$(code_of -H "Authorization: Bearer $ALICE" "$B/act?pageSize=1&pageToken=qfeed/a")
[ "$c" = 400 ] && ok "a forged listing token on B is refused ($c)" || bad "forged listing token on B got HTTP $c (want 400)"
QN=$(curl -gs -m $REQ_MAX -G -H "Authorization: Bearer $ALICE" --data-urlencode 'input={"prefix":"qfeed/","orderBy":"ts","limit":1}' "$A/act/sys:query" \
  | python3 -c "import sys,json;n=json.load(sys.stdin)['next'];print(n if isinstance(n,str) else '')" 2>/dev/null)
[ -n "$QN" ] && ok "node A issues a sys:query token" || bad "node A issued no sys:query token string"
q2=$(curl -gs -m $REQ_MAX -G -H "Authorization: Bearer $ALICE" --data-urlencode "input={\"prefix\":\"qfeed/\",\"orderBy\":\"ts\",\"limit\":1,\"cursor\":\"$QN\"}" "$B/act/sys:query" \
  | python3 -c "import sys,json;print(','.join(r['path'].split('/')[-1] for r in json.load(sys.stdin)['rows']))" 2>/dev/null)
[ "$q2" = "b" ] && ok "a sys:query token issued by A continues on B (-> 'b')" || bad "sys:query token from A on B returned '$q2' (want b)"
c=$(code_of -g -G -H "Authorization: Bearer $ALICE" --data-urlencode 'input={"prefix":"qfeed/","orderBy":"ts","limit":1,"cursor":"garbage"}' "$B/act/sys:query")
[ "$c" = 422 ] && ok "a forged sys:query cursor on B is refused ($c)" || bad "forged sys:query cursor on B got HTTP $c (want 422)"
hk() { # $1 = SQL -> scalar from the shared database (container psql, else a local psql, else empty)
  if [ -n "$PG_CONTAINER" ]; then docker exec "$PG_CONTAINER" psql -U postgres -d restact -tAc "$1" 2>/dev/null
  elif command -v psql >/dev/null 2>&1; then psql "$RESTACT_DATABASE_URL" -tAc "$1" 2>/dev/null
  else echo SKIP; fi
}
n=$(hk "SELECT string_agg(name, ',' ORDER BY name) FROM host_keys")
if [ "$n" = SKIP ]; then echo "  (skip) no psql available to inspect host_keys"
else
  [ "$n" = "identity,identity-id,page-token" ] && ok "host_keys holds exactly the identity, identity-id and page-token rows after two nodes booted" || bad "host_keys rows are '$n' (want identity,identity-id,page-token)"
  n=$(hk "SELECT count(*) FROM host_keys WHERE name = 'page-token' AND octet_length(key) = 32")
  [ "$n" = 1 ] && ok "the row is 'page-token' with a 32-byte key" || bad "no 32-byte 'page-token' row (count '$n')"
fi
start_two RESTACT_DEMO_NATIVE=1 || exit 2   # restart BOTH nodes, no truncate
for node in "$A" "$B"; do
  c=$(code_of -H "Authorization: Bearer $ALICE" "$node/act?pageSize=1&pageToken=$LT")
  [ "$c" = 200 ] && ok "the pre-restart listing token is accepted by $node after a full restart ($c)" || bad "pre-restart token refused by $node (HTTP $c)"
  pw=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$node/act/whoami:me" | python3 -c "$SUBJ_PY" 2>/dev/null)
  [ -n "$pwA" ] && [ "$pw" = "$pwA" ] && ok "$node reads alice as the same identifier after a full restart (shared key)" || bad "$node read '$pw', earlier '$pwA'"
done

# ============================================================================
# Phase M: ADR-0108 D7 (Task 10) — `readers:<path>` is evaluated LIVE against the SHARED
# store across nodes: bob's read grant is an OBJECT write (data plane, shared store, no per-node
# cache), so a grant/revoke/delete on A is seen by the next invoke on B. The verb's own POLICY
# (execute: readers:rdpg/ws) is control plane, which ADR-0050 makes eventually consistent: B reloads
# it via NOTIFY/LISTEN. The script therefore waits for B to hold that policy first (#364: until it
# does, B serves the born-owner-only policy and refuses bob whatever the object says), and only
# then asserts the data-plane grant, revoke and delete as single immediate reads. Needs
# RESTACT_DATABASE_URL (not runnable on a box whose node ports are taken; CI runs it).
say "Phase M: readers:<path> evaluated live across nodes (ADR-0108 D7)"
truncate_all
start_two || exit 2
rdput() { curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
  -d "{\"n\":\"1\",\"\$policy\":{\"read\":$1,\"write\":[\"owner\"],\"delete\":[\"owner\"]}}" "$A/act/rdpg/ws"; }
rdpost() { curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $2" --data-binary 'x' "$1/act/rdpg:run"; }
rdsetup=1
c=$(rdput '["owner"]'); case "$c" in 2??) ;; *) bad "Phase M setup: rdpg/ws PUT on A got HTTP $c (want 2xx)"; rdsetup="";; esac
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){return "ok";}' "$A/act/modules?verb=rdpg:run&kind=action&lang=text/javascript&$WALL"
setup_ok "Phase M setup: deploy rdpg:run on A" || rdsetup=""
[ "$HCODE" = 201 ] || { [ -z "$rdsetup" ] || bad "Phase M setup: deploy rdpg:run on A got HTTP $HCODE (want 201)"; rdsetup=""; }
hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' \
  -d '{"read":["owner"],"execute":["owner","readers:rdpg/ws"],"write":["owner"]}' "$A/act/rdpg:run/policy"
setup_ok "Phase M setup: PUT rdpg:run/policy on A" || rdsetup=""
# Wait for B to hold the verb's readers: policy (not merely the deploy: alice owns the verb and
# is admitted under the born-owner-only policy too, so an invoke by alice proves nothing).
rdpol() { curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/rdpg:run/policy" | grep -c 'readers:rdpg/ws'; }
if [ -z "$rdsetup" ]; then
  echo "Phase M: setup on A failed (see FAIL lines above); skipping the cross-node assertions"
elif ! poll_ge 1 rdpol; then
  bad "readers setup: B never held the readers:rdpg/ws execute policy (${POLL_CAP}s; last count '$POLL_GOT')"
  echo "  B GET /act/rdpg:run/policy: HTTP $(code_of -H "Authorization: Bearer $ALICE" "$B/act/rdpg:run/policy") body: $(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$B/act/rdpg:run/policy" | tr '\n' ' ' | cut -c1-400)"
  echo "  A GET /act/rdpg:run/policy: $(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/rdpg:run/policy" | tr '\n' ' ' | cut -c1-400)"
  for lg in "$LOGA" "$LOGB"; do
    echo "  $lg (NOTIFY|LISTEN|reload|reconcile|warn, last 20):"
    grep -aiE 'NOTIFY|LISTEN|reload|reconcile|warn' "$lg" 2>/dev/null | tail -20 | cut -c1-300 | sed 's/^/    /'
  done
  echo "Phase M: B never converged; skipping the cross-node assertions"
else
  c=$(rdpost "$B" "$BOB"); [ "$c" = "403" ] && ok "readers: non-member refused on node B ($c)" || bad "readers: non-member on B got $c (want 403)"
  # The object grant is data plane: B sees it on the very next invoke (single immediate read).
  c=$(rdput '["owner","sub:bob"]'); case "$c" in 2??) ;; *) bad "Phase M setup: grant PUT on A got HTTP $c (want 2xx)";; esac
  c=$(rdpost "$B" "$BOB"); [ "$c" = "200" ] && ok "readers: grant on A admits bob on B immediately ($c)" || bad "readers: grant on A, B got $c (want 200)"
  c=$(rdput '["owner"]'); case "$c" in 2??) ;; *) bad "Phase M setup: revoke PUT on A got HTTP $c (want 2xx)";; esac
  c=$(rdpost "$B" "$BOB"); [ "$c" = "403" ] && ok "readers: revoke on A refuses bob on B immediately ($c)" || bad "readers: revoke on A, B got $c (want 403)"
  rdok=1
  c=$(rdput '["owner","sub:bob"]'); case "$c" in 2??) ;; *) bad "Phase M setup: re-grant PUT on A got HTTP $c (want 2xx)"; rdok="";; esac
  hreq -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/rdpg/ws"
  setup_ok "Phase M setup: DELETE rdpg/ws on A" || rdok=""
  if [ -n "$rdok" ]; then
    c=$(rdpost "$B" "$BOB"); [ "$c" = "403" ] && ok "readers: object deleted on A fails closed on B ($c)" || bad "readers: deleted object, B got $c (want 403)"
  fi
fi

# ============================================================================
# Phase N: ADR-0126 (restact#559) — a script verb's binary read cap holds on PostgreSQL, where
# the blob and its `$blob-size` live in the shared store. One JavaScript verb reads a value of
# exactly 6,291,456 bytes (written through node A, read by a verb on node B) and is refused, with
# 507 memory-limit, one byte over. Needs the JS runner (skips when it is not built;
# RESTACT_REQUIRE_JS=1 makes that a failure) and RESTACT_DATABASE_URL like every phase here.
say "Phase N: script-verb binary read cap on PostgreSQL (ADR-0126)"
if [ ! -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
  if [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "JS runner not built but RESTACT_REQUIRE_JS=1"
  else echo "  (skip) JS runner not built (scripts/build-js-runner.sh)"; fi
else
  truncate_all
  start_two || exit 2
  CAP=6291456
  ncap="$RUN_DIR/restact-pg-cap.$$"; nover="$RUN_DIR/restact-pg-over.$$"
  head -c "$CAP" /dev/zero | LC_ALL=C tr '\0' '\253' > "$ncap"
  head -c $((CAP + 1)) /dev/zero | LC_ALL=C tr '\0' '\253' > "$nover"
  c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: image/png' --data-binary @"$ncap" "$A/act/media/atcap")
  [ "$c" = 201 ] && ok "PUT the at-cap blob on A ($c)" || bad "PUT at-cap blob: HTTP $c (want 201)"
  c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: image/png' --data-binary @"$nover" "$A/act/media/over")
  [ "$c" = 201 ] && ok "PUT the one-over blob on A ($c)" || bad "PUT one-over blob: HTTP $c (want 201)"
  rm -f "$ncap" "$nover"
  RDAT='function invoke(i){ var r = obj.getBytesAt(i); if (r === undefined) return "undefined"; return r.contentType + ":" + r.data.length; }'
  c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$RDAT" \
    "$A/act/modules?verb=tools:rdat&kind=action&lang=text/javascript&exec=public&$WALL")
  [ "$c" = 201 ] && ok "deploy tools:rdat on A ($c)" || bad "deploy tools:rdat: HTTP $c (want 201)"
  # The deploy reaches B through the control plane (eventually consistent): wait for it.
  rdat_b() { curl -s -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" --data-binary 'media/atcap' "$B/act/tools:rdat"; }
  poll_eq "image/png:$CAP" rdat_b && ok "node B: a script verb reads the at-cap value whole" \
    || bad "node B at-cap read: got '${POLL_GOT:0:200}' (want image/png:$CAP)"
  c=$(code_of -X POST -H "Authorization: Bearer $ALICE" --data-binary 'media/over' "$B/act/tools:rdat")
  [ "$c" = 507 ] && ok "node B: one byte over is refused 507 ($c)" || bad "node B one-over read: HTTP $c (want 507)"
  out=$(curl -s -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" --data-binary 'media/over' "$A/act/tools:rdat")
  case "$out" in *memory-limit*) ok "node A: the 507 names memory-limit" ;; *) bad "node A one-over body: ${out:0:300}" ;; esac
  case "$out" in *6291456*) ok "node A: the 507 names the limit" ;; *) bad "node A one-over body lacks the limit: ${out:0:300}" ;; esac
  case "$out" in *"compiled verb"*) ok "node A: the 507 points at compiled verbs" ;; *) bad "node A one-over body lacks the pointer: ${out:0:300}" ;; esac
fi

# ============================================================================
# Phase O: restact#311 — a verb's event is stamped with its route pattern, and the stamp travels in the data
# through the shared event_log: node B replays it byte for byte, and a restart of both nodes replays it again.
# A verb's attempt at a lifecycle name is refused. Runs in-process and under process isolation (the worker
# stamps; the parent republishes the stamped text). Needs the JS runner (RESTACT_REQUIRE_JS=1 makes a missing
# one a failure).
say "Phase O: the publisher stamp through the PostgreSQL event_log (restact#311)"
if [ ! -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
  if [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "JS runner not built but RESTACT_REQUIRE_JS=1"
  else echo "  (skip) JS runner not built (scripts/build-js-runner.sh)"; fi
else
  for mode in "" "RESTACT_ISOLATION=process"; do
    lbl="${mode:-in-process}"
    # Each pass uses its own object, topic and verb.
    o_pass=$(( ${o_pass:-0} + 1 )); T="evpg/t$o_pass"; V="evpgv$o_pass"
    truncate_all
    start_two $mode || exit 2
    PUBJS='function invoke(i){ var a = JSON.parse(i); publish("'"$T"'", a.n, a.d); return "ok"; }'
    c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -d '{"k":"v"}' "$A/act/$T")
    [ "$c" = 201 ] && ok "[$lbl] create $T on A" || bad "[$lbl] create $T: HTTP $c"
    c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$PUBJS" \
      "$A/act/modules?verb=$V:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL")
    [ "$c" = 201 ] && ok "[$lbl] deploy $V:pub" || bad "[$lbl] deploy $V:pub: HTTP $c"
    c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -d '{"n":"stamped","d":"{\"z\":1,\"n\":12345678901234567890}"}' "$A/act/$V:pub")
    [ "$c" = 200 ] && ok "[$lbl] publish a stamped event" || bad "[$lbl] publish: HTTP $c"
    c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -d '{"n":"onChange","d":"{}"}' "$A/act/$V:pub")
    [ "$c" = 403 ] && ok "[$lbl] a verb publishing onChange is refused" || bad "[$lbl] forged onChange: HTTP $c (want 403)"
    WANTD='data: {"$publisher":{"kind":"verb","verb":"'"$V"':pub"},"z":1,"n":12345678901234567890}'
    replay() { curl -sN -m 4 -H "Authorization: Bearer $ALICE" -H 'Accept: text/event-stream' "$1/act/$T" 2>/dev/null; }
    gotb=""; for _ in $(seq 1 20); do gotb=$(replay "$B"); case "$gotb" in *"event: stamped"*) break;; esac; sleep 0.3; done
    case "$gotb" in *"$WANTD"*) ok "[$lbl] node B replays the stamped bytes from event_log";; *) bad "[$lbl] node B replay lacks the stamp (got: ${gotb:0:400})";; esac
    case "$gotb" in *"event: onChange"*) { bad "[$lbl] a forged onChange is on the stream (got: ${gotb:0:600})"; tail -n 30 "$LOGA" "$LOGB"; };; *) ok "[$lbl] the refused onChange never reached event_log";; esac
    start_two $mode || exit 2
    gotr=""; for _ in $(seq 1 20); do gotr=$(replay "$A"); case "$gotr" in *"event: stamped"*) break;; esac; sleep 0.3; done
    case "$gotr" in *"$WANTD"*) ok "[$lbl] the stamped bytes survive a restart of both nodes";; *) bad "[$lbl] restart replay lacks the stamp (got: ${gotr:0:400})";; esac
  done
fi

# ============================================================================
# Phase 159 (ADR-0159): an onDelete reaches a peer node's SSE subscriber on the exact topic and on the subtree,
# gated by the read set the deleting node captured, on both executor backends. Streams open on B before A
# deletes, so the event can only arrive live through the transport. A principal who could read the object when
# its stream opened but lost the read before the delete gets nothing; one who kept it gets the event.
say "Phase 159: onDelete read set across nodes (SSE exact topic + subtree, storage, prune)"
q_put() { # NODE TOKEN PATH JSON
  curl -sf -m $REQ_MAX -X PUT -H "Authorization: Bearer $2" -H 'content-type: application/json' -d "$4" "$1/act/$3" -o /dev/null
}
for mode in "" "RESTACT_ISOLATION=process"; do
  lbl="${mode:-in-process}"
  q_pass=$(( ${q_pass:-0} + 1 )); D="belld$q_pass"; TR="bellt$q_pass"
  truncate_all
  start_two $mode || exit 2
  BOBT=$(mint bob)
  RB='"$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}'
  RO='"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}'
  q_put "$A" "$ALICE" "$D/1" "{\"k\":\"v\",\"m\":\"MK159${q_pass}a\",$RB}" || bad "[$lbl] 159 setup: PUT $D/1"
  q_put "$A" "$ALICE" "$D/2" "{\"k\":\"v\",\"m\":\"MK159${q_pass}b\",$RB}" || bad "[$lbl] 159 setup: PUT $D/2"
  q_put "$A" "$ALICE" "$TR" "{\"k\":\"anchor\",$RB}" || bad "[$lbl] 159 setup: PUT $TR anchor"
  for p in $D/1 $D/2 $TR; do
    poll_eq 200 code_of -H "Authorization: Bearer $BOBT" "$B/act/$p" || bad "[$lbl] 159 setup: bob cannot read $p on B (HTTP '$POLL_GOT')"
  done
  QA=$(mktemp "${TMPDIR:-/tmp}/pg159a.XXXXXX"); Q1=$(mktemp "${TMPDIR:-/tmp}/pg159b1.XXXXXX"); Q2=$(mktemp "${TMPDIR:-/tmp}/pg159b2.XXXXXX"); QT=$(mktemp "${TMPDIR:-/tmp}/pg159t.XXXXXX")
  QPIDS=()
  sse() { curl -gsN -m $STREAM_MAX -H "Authorization: Bearer $1" -H 'Accept: text/event-stream' "$B/act/$2" >"$3" 2>/dev/null & QPIDS+=($!); }
  sse "$ALICE" "$D/1" "$QA"; sse "$BOBT" "$D/1" "$Q1"; sse "$BOBT" "$D/2" "$Q2"; sse "$BOBT" "$TR?scope=subtree" "$QT"
  # An exact-topic stream is open once B has replayed the object's onCreate to it; the subtree stream has no replay, so it gets a settle.
  for f in "$QA" "$Q1" "$Q2"; do poll_file_has "$f" '^event: onCreate' || bad "[$lbl] 159: a stream on B never opened (got: $(tr '\n' ' ' <"$f" | cut -c1-200))"; done
  sleep 1.5
  # Exact topic: belld/2 is narrowed to owner-only before the delete; belld/1 stays readable to bob.
  q_put "$A" "$ALICE" "$D/2" "{\"k\":\"v2\",\"m\":\"MK159${q_pass}b\",$RO}" || bad "[$lbl] 159: narrowing $D/2 failed"
  for p in $D/2 $D/1; do
    c=$(code_of -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/$p"); [ "$c" = 204 ] || bad "[$lbl] 159: delete $p returned HTTP $c"
  done
  # Subtree: bellt/r stays readable to bob, bellt/p is owner-only. p is deleted first, so r's delivery means B drained p.
  q_put "$A" "$ALICE" "$TR/r" "{\"k\":\"v\",\"m\":\"MK159${q_pass}r\",$RB}" || bad "[$lbl] 159 setup: PUT $TR/r"
  q_put "$A" "$ALICE" "$TR/p" "{\"k\":\"v\",\"m\":\"MK159${q_pass}p\",$RO}" || bad "[$lbl] 159 setup: PUT $TR/p"
  sleep 1
  for p in $TR/p $TR/r; do
    c=$(code_of -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/$p"); [ "$c" = 204 ] || bad "[$lbl] 159: delete $p returned HTTP $c"
  done
  poll_file_has "$QA" '^event: onDelete' && ok "[$lbl] 159: alice's exact-topic stream on node B receives the onDelete" || bad "[$lbl] 159: no onDelete on alice's stream on B (got: $(tr '\n' ' ' <"$QA" | cut -c1-300))"
  poll_file_has "$Q1" '^event: onDelete' && ok "[$lbl] 159: bob's stream on a still-readable object on B receives the onDelete" || bad "[$lbl] 159: no onDelete on bob's stream of $D/1 on B (got: $(tr '\n' ' ' <"$Q1" | cut -c1-300))"
  # $D/1 was deleted after $D/2, so its arrival on bob's stream is the sentinel that B drained past $D/2.
  sleep 1
  grep -aq '^event: onDelete' "$Q2" && bad "[$lbl] 159: an onDelete reached bob's stream of $D/2 after his read was revoked" || ok "[$lbl] 159: bob's stream of $D/2 (read revoked before the delete) gets no onDelete"
  # The stream also gets r's onCreate live, so only an onDelete data line naming r proves the delete arrived.
  poll_ge 1 sh -c "grep -a '^data:' '$QT' | grep -F '\"onDelete\"' | grep -cF '\"$TR/r\"'" && ok "[$lbl] 159: bob's subtree stream on B sees the delete of the readable $TR/r" || bad "[$lbl] 159: no onDelete of $TR/r on bob's subtree stream (got: $(tr '\n' ' ' <"$QT" | cut -c1-300))"
  grep -aq "$TR/p" "$QT" && bad "[$lbl] 159: bob's subtree stream saw the owner-only $TR/p" || ok "[$lbl] 159: bob's subtree stream does not see the owner-only $TR/p"
  kill "${QPIDS[@]}" 2>/dev/null; wait "${QPIDS[@]}" 2>/dev/null; rm -f "$QA" "$Q1" "$Q2" "$QT"
  # Storage: the set is held only on onDelete rows, as atoms, never as object content and never in the event data.
  nset=$(pg_sql "SELECT count(*) FROM event_log WHERE pre_delete_read IS NOT NULL")
  [ "${nset:-0}" -gt 0 ] 2>/dev/null && ok "[$lbl] 159: onDelete rows hold a read set in event_log ($nset)" || bad "[$lbl] 159: no event_log row holds a read set ('$nset')"
  nother=$(pg_sql "SELECT count(*) FROM event_log WHERE name <> 'onDelete' AND pre_delete_read IS NOT NULL")
  [ "$nother" = "0" ] && ok "[$lbl] 159: no other event row holds a read set" || bad "[$lbl] 159: non-onDelete rows with a set: '$nother' (want 0)"
  natom=$(pg_sql "SELECT count(*) FROM event_log WHERE name = 'onDelete' AND topic LIKE '$D/%' AND pre_delete_read LIKE '%{\"t\":\"sub\",\"v\":\"alice\"}%'")
  [ "$natom" = "2" ] && ok "[$lbl] 159: each exact-topic onDelete stores its owner atom" || bad "[$lbl] 159: owner atoms stored on $D/*: '$natom' (want 2)"
  nleak=$(pg_sql "SELECT count(*) FROM event_log WHERE pre_delete_read LIKE '%MK159%'")
  [ "$nleak" = "0" ] && ok "[$lbl] 159: no stored read set holds a property value of a deleted object" || bad "[$lbl] 159: read sets holding object content: '$nleak' (want 0)"
  ndata=$(pg_sql "SELECT count(*) FROM event_log WHERE data LIKE '%\"t\":\"sub\"%' OR data LIKE '%MK159%'")
  [ "$ndata" = "0" ] && ok "[$lbl] 159: no event's data carries the set or object content" || bad "[$lbl] 159: event data leaking the set: '$ndata' (want 0)"
  # Prune: with a one-second retention the leader clears the stored sets; the rows stay.
  start_two $mode RESTACT_PG_RETENTION_SECS=1 RESTACT_PG_PRUNE_INTERVAL_SECS=1 || exit 2
  POLL_CAP=30 poll_eq 0 pg_sql "SELECT count(*) FROM event_log WHERE pre_delete_read IS NOT NULL" \
    && ok "[$lbl] 159: the prune tick clears the stored read sets" || bad "[$lbl] 159: read sets still stored after the retention ('$POLL_GOT')"
  nrows=$(pg_sql "SELECT count(*) FROM event_log WHERE name = 'onDelete' AND topic LIKE '$D/%'")
  [ "$nrows" = "2" ] && ok "[$lbl] 159: the cleared onDelete rows stay in the log" || bad "[$lbl] 159: onDelete rows left on $D/*: '$nrows' (want 2)"
done

# ============================================================================
# Phase P: every node converges on the stored verb registry, whatever happens to its LISTEN
# connection or to one notification (restact#580). A change that reaches the store without a
# notification the node receives (a NOTIFY sent while its listener was reconnecting, a failed
# pg_notify, a failed single-route reload) is modelled by editing the `deployments` row directly:
# no notification exists for it, so only a reconcile can bring a node to it. Node B runs with its
# own application_name so its LISTEN backend can be picked out in pg_stat_activity.
say "Phase P: nodes converge on the stored registry after a lost notification (restact#580)"
# bob invokes the (execute=public) function verb on a node; 200 = still allowed.
resync_code() { code_of -H "Authorization: Bearer $BOB" "$1/act/resync:echo"; }
not_200() { local c; c=$(resync_code "$1"); [ "$c" != 200 ] && echo ok || echo "$c"; }
if [ -z "$PG_CONTAINER" ] && ! command -v psql >/dev/null 2>&1 && ! command -v docker >/dev/null 2>&1; then
  bad "Phase P needs docker or psql on PATH to edit the store directly"
else
  PG_B_URL="${RESTACT_DATABASE_URL}$([[ $RESTACT_DATABASE_URL == *\?* ]] && echo '&' || echo '?')application_name=restact-pg-b"
  # Subcase 1 (reconnect): the periodic backstop is parked at an hour, so only the node noticing its
  # own LISTEN connection was re-established can heal it.
  for sub in reconnect periodic; do
    truncate_all
    if [ "$sub" = reconnect ]; then iv=3600; else iv=10; fi
    start_two RESTACT_PG_RESYNC_INTERVAL_SECS=$iv || exit 2
    hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
      --data-binary 'function invoke(i){return "rs:"+i;}' \
      "$A/act/modules?verb=resync:echo&kind=function&lang=text/javascript&exec=public&$WALL"
    setup_ok "Phase P ($sub) setup: deploy resync:echo on A" || continue
    poll_eq 200 resync_code "$B" || { bad "Phase P ($sub) setup: bob cannot invoke resync:echo on B (HTTP $POLL_GOT)"; continue; }
    ok "P/$sub: execute=public verb is invokable by bob on B"
    # B's listener is up and its start-up reconcile has run: a slow boot must not let that first
    # reconcile read the revoked row and heal the case for the wrong reason.
    listening() { pg_sql "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'restact-pg-b' AND query ILIKE 'LISTEN%restact_deployments%'"; }
    poll_ge 1 listening || { bad "P/$sub: node B never showed a LISTEN backend (got '$POLL_GOT')"; continue; }
    sleep 3
    # The revoke: reaches the store, sends no notification.
    n=$(pg_sql "UPDATE deployments SET record = jsonb_set(record, '{execute}', '[\"owner\"]') WHERE route = 'resync:echo'")
    [ "$n" = "UPDATE 1" ] && ok "P/$sub: execute grant revoked in the store ($n)" || { bad "P/$sub: store edit did not hit one row: '$n'"; continue; }
    if [ "${RESTACT_ISOLATION:-}" = process ]; then
      # Each request's worker reads the deployment from the store, so B enforces the stored revoke at
      # once and never lags it: assert that, and skip only the parent-convergence half, which has
      # no lag to heal.
      c=$(resync_code "$B")
      [ "$c" = 403 ] && ok "P/$sub: B's worker applied the stored revoke at once (HTTP $c)" \
        || bad "P/$sub: B's worker served bob HTTP $c after the store edit (want 403)"
      c=$(code_of -H "Authorization: Bearer $ALICE" "$B/act/resync:echo")
      [ "$c" = 200 ] && ok "P/$sub: the owner still invokes the verb on B (HTTP $c)" \
        || bad "P/$sub: the owner got HTTP $c on B (want 200)"
      echo "  (skip) P/$sub: parent-registry convergence; process isolation reads the store per request"
      continue
    fi
    # The edit sent no notification, so B has not applied it (this fails loudly if a later
    # change makes the edit notify, which would turn the case into a vacuous pass).
    sleep 1
    c=$(resync_code "$B")
    [ "$c" = 200 ] && ok "P/$sub: B has not applied the unnotified revoke yet (HTTP $c)" \
      || { [ "$sub" = reconnect ] && bad "P/$sub: B applied the revoke with no notification and no reconnect (HTTP $c); the case proves nothing"; }
    if [ "$sub" = reconnect ]; then
      killed=$(pg_sql "SELECT count(*) FROM (SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'restact-pg-b' AND query ILIKE 'LISTEN%restact_deployments%') t")
      [ "${killed:-0}" -ge 1 ] 2>/dev/null && ok "P/reconnect: terminated B's deployment LISTEN backend ($killed)" \
        || { bad "P/reconnect: found no LISTEN backend for node B to terminate (got '$killed')"; continue; }
    fi
    if poll_eq ok not_200 "$B"; then
      ok "P/$sub: B converged on the revoked execute grant (bob now HTTP $(resync_code "$B"))"
    else
      bad "P/$sub: B still serves bob after ${POLL_CAP}s (HTTP $(resync_code "$B")); a node must converge on the stored policy"
    fi
    # The owner keeps access: convergence applies the stored policy, it does not empty the registry.
    c=$(code_of -H "Authorization: Bearer $ALICE" "$B/act/resync:echo")
    [ "$c" = 200 ] && ok "P/$sub: the owner still invokes the verb on B after the reconcile (HTTP $c)" \
      || bad "P/$sub: the owner got HTTP $c on B (want 200): a reconcile dropped a stored verb"
  done
  PG_B_URL=""
fi

# ============================================================================
# Phase Q: every node converges on the stored schedules and subscriptions, whatever happens to its
# registration LISTEN connection or to one notification (restact#595). As in Phase P, a change that
# reaches the store with no notification is made by editing the `registrations` table directly:
# here a subscription and a schedule are removed and a subscription is added behind node B's back.
# Only a reconcile can bring B to it.
say "Phase Q: nodes converge on the stored registrations after a lost notification (restact#595)"
if [ -z "$PG_CONTAINER" ] && ! command -v psql >/dev/null 2>&1 && ! command -v docker >/dev/null 2>&1; then
  bad "Phase Q needs docker or psql on PATH to edit the store directly"
else
  PG_B_URL="${RESTACT_DATABASE_URL}$([[ $RESTACT_DATABASE_URL == *\?* ]] && echo '&' || echo '?')application_name=restact-pg-b"
  for sub in reconnect periodic; do
    truncate_all
    if [ "$sub" = reconnect ]; then iv=3600; else iv=10; fi
    start_two RESTACT_PG_RESYNC_INTERVAL_SECS=$iv || exit 2
    QH="Authorization: Bearer $ALICE"
    hreq -X POST -H "$QH" -H 'Content-Type: text/javascript' --data-binary "$BUMP" "$A/act/modules?verb=regq:bump&kind=action&lang=text/javascript&$WALL"
    setup_ok "Phase Q ($sub) setup: regq:bump deploy" || continue
    hreq -X PUT -H "$QH" -H 'content-type: application/json' -d '{"k":"v0"}' "$A/act/bellq/1"
    setup_ok "Phase Q ($sub) setup: bellq/1 PUT" || continue
    hreq -X POST -H "$QH" -H 'Content-Type: application/json' -d '{"target":"regq:bump","topic":"bellq/1","event":"onChange"}' "$A/act/subscriptions"
    setup_ok "Phase Q ($sub) setup: subscription" || continue
    qsub=$(printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
    hreq -X POST -H "$QH" -H 'Content-Type: application/json' -d '{"target":"regq:bump","intervalSeconds":3600}' "$A/act/schedules"
    setup_ok "Phase Q ($sub) setup: schedule" || continue
    qsch=$(printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
    [ -n "$qsub" ] && [ -n "$qsch" ] || { bad "Q ($sub) setup: no subscription id '$qsub' or schedule id '$qsch'"; continue; }
    qnew="q-added-$$-$sub"
    # B sees what A registered (the notified path works), and its registration LISTEN is up.
    seen() { # B's view: "<sub listed> <schedule listed> <added listed>"
      local s c
      s=$(curl -sf -m $REQ_MAX -H "$QH" "$B/act/subscriptions" | python3 -c "import sys,json;ids=[r.get('id') for r in json.load(sys.stdin).get('subscriptions',[])];print(('$qsub' in ids)+0,('$qnew' in ids)+0)" 2>/dev/null) || return 0
      c=$(curl -sf -m $REQ_MAX -H "$QH" "$B/act/schedules" | python3 -c "import sys,json;print((('$qsch') in [r.get('id') for r in json.load(sys.stdin).get('schedules',[])])+0)" 2>/dev/null) || return 0
      echo "${s% *} $c ${s#* }"
    }
    poll_eq "1 1 0" seen || { bad "Q ($sub) setup: B never listed A's subscription and schedule (got '$POLL_GOT')"; continue; }
    ok "P/Q/$sub: B lists the subscription and the schedule A registered"
    qlistening() { pg_sql "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'restact-pg-b' AND query ILIKE 'LISTEN%restact_registrations%'"; }
    poll_ge 1 qlistening || { bad "P/Q/$sub: node B never showed a registration LISTEN backend (got '$POLL_GOT')"; continue; }
    sleep 3
    # Behind B's back: add a subscription, drop the original subscription and the schedule. No NOTIFY.
    n=$(pg_sql "INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) SELECT '$qnew', jsonb_set(record, '{id}', '\"$qnew\"'), kind, interval_seconds, last_fired_unix FROM registrations WHERE id = '$qsub'")
    [ "$n" = "INSERT 0 1" ] && ok "P/Q/$sub: a subscription was added in the store ($n)" || { bad "P/Q/$sub: store insert did not add one row: '$n'"; continue; }
    n=$(pg_sql "DELETE FROM registrations WHERE id IN ('$qsub', '$qsch')")
    [ "$n" = "DELETE 2" ] && ok "P/Q/$sub: the subscription and the schedule were removed in the store ($n)" || { bad "P/Q/$sub: store delete did not remove two rows: '$n'"; continue; }
    # The edits sent no notification, so B has not applied them (fails loudly if a later change
    # makes the edit notify, which would turn the case into a vacuous pass).
    sleep 1
    got=$(seen)
    [ "$got" = "1 1 0" ] && ok "P/Q/$sub: B has not applied the unnotified edits yet ($got)" \
      || { [ "$sub" = reconnect ] && bad "P/Q/$sub: B applied the edits with no notification and no reconnect ($got); the case proves nothing"; }
    if [ "$sub" = reconnect ]; then
      killed=$(pg_sql "SELECT count(*) FROM (SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'restact-pg-b' AND query ILIKE 'LISTEN%restact_registrations%') t")
      [ "${killed:-0}" -ge 1 ] 2>/dev/null && ok "P/Q/reconnect: terminated B's registration LISTEN backend ($killed)" \
        || { bad "P/Q/reconnect: found no registration LISTEN backend for node B to terminate (got '$killed')"; continue; }
    fi
    if poll_eq "0 0 1" seen; then
      ok "P/Q/$sub: B converged on the stored registrations (subscription and schedule gone, the added one listed)"
    else
      bad "P/Q/$sub: B still serves '$(seen)' after ${POLL_CAP}s (sub, schedule, added); a node must converge on the stored registrations"
    fi
    c=$(code_of -H "$QH" "$B/act/schedules/$qsch")
    [ "$c" = 404 ] && ok "P/Q/$sub: the removed schedule is 404 on B" || bad "P/Q/$sub: the removed schedule answers HTTP $c on B (want 404)"
  done
  PG_B_URL=""
fi
# Phase R: the per-owner object-count cap holds across nodes (restact#391). Both nodes run with
# RESTACT_QUOTA_OBJECTS=3 over one database, so the count is the cluster's, not a node's, and of two
# creations racing for the last slot, one on each node, exactly one wins. The database is shared with
# CI's service container and never truncated here, so every principal and path carries this run's tag.
say "Phase R: object-count cap across nodes (RESTACT_QUOTA_OBJECTS=3; restact#391)"
RTAG="r$$x$(date +%s)"
RJ='Content-Type: application/json'
rput() { # rput <node> <subject> <path> -> status
  code_of -X PUT -H "Authorization: Bearer $(mint "$2")" -H "$RJ" -d '{"k":"v"}' "$1/act/$3"
}
start_two RESTACT_QUOTA_OBJECTS=3 || exit 2
RU0="oc$RTAG"
for n in 1 2; do
  c=$(rput "$A" "$RU0" "$RTAG/a$n"); [ "$c" = 201 ] && ok "R: node A creates object $n (HTTP $c)" || bad "R: node A creation $n: HTTP $c"
done
c=$(rput "$B" "$RU0" "$RTAG/b3"); [ "$c" = 201 ] && ok "R: node B creates the third object (HTTP $c)" || bad "R: node B creation: HTTP $c"
for node in "$A" "$B"; do
  r=$(curl -s -i -m $REQ_MAX -X PUT -H "Authorization: Bearer $(mint "$RU0")" -H "$RJ" -d '{"k":"v"}' "$node/act/$RTAG/over" | tr -d '\r')
  case "$r" in HTTP/*" 429"*) ok "R: the fourth creation on $node is 429";; *) bad "R: the fourth creation on $node: $(printf '%s' "$r" | head -1)";; esac
  case "$r" in *'"restact_code":"quota"'*) ok "R: ... with code quota";; *) bad "R: ... without the quota code: $(printf '%s' "$r" | tail -1)";; esac
  printf '%s' "$r" | grep -qi '^retry-after:' && bad "R: ... a Retry-After on $node" || ok "R: ... no Retry-After"
done
c=$(code_of -H "Authorization: Bearer $(mint "$RU0")" "$A/act/$RTAG/over"); [ "$c" = 404 ] && ok "R: the refused creation stored nothing" || bad "R: the refused creation left an object (HTTP $c)"
c=$(rput "$B" "$RU0" "$RTAG/a1"); [ "$c" = 204 ] && ok "R: an update at the cap is allowed (HTTP $c)" || bad "R: update at the cap: HTTP $c"
c=$(code_of -X DELETE -H "Authorization: Bearer $(mint "$RU0")" "$B/act/$RTAG/a1")
[ "$c" = 204 ] && ok "R: a delete on node B (HTTP $c)" || bad "R: delete on B: HTTP $c"
c=$(rput "$A" "$RU0" "$RTAG/again"); [ "$c" = 201 ] && ok "R: the freed slot is usable from node A (HTTP $c)" || bad "R: creation after the delete: HTTP $c"

# The race: a fresh owner at cap - 1, one creation sent to each node at once. Repeated, because a
# lucky ordering would pass once.
RACE_OK=0; RACE_BAD=0
for r in 1 2 3 4 5 6; do
  RU="ocr$r$RTAG"
  rput "$A" "$RU" "$RTAG/r$r/p1" >/dev/null; rput "$B" "$RU" "$RTAG/r$r/p2" >/dev/null
  fa="$(mktemp "${TMPDIR:-/tmp}/postgres-test.XXXXXX")"; fb="$(mktemp "${TMPDIR:-/tmp}/postgres-test.XXXXXX")"
  rput "$A" "$RU" "$RTAG/r$r/x" >"$fa" &
  pa=$!
  rput "$B" "$RU" "$RTAG/r$r/y" >"$fb" &
  pb=$!
  wait "$pa" "$pb"
  ca=$(cat "$fa"); cb=$(cat "$fb"); rm -f "$fa" "$fb"
  if { [ "$ca" = 201 ] && [ "$cb" = 429 ]; } || { [ "$ca" = 429 ] && [ "$cb" = 201 ]; }; then RACE_OK=$((RACE_OK+1)); else RACE_BAD=$((RACE_BAD+1)); echo "    race $r: A=$ca B=$cb"; fi
done
[ "$RACE_BAD" = 0 ] && ok "R: of two racing creations for the last slot exactly one wins, in all $RACE_OK rounds" \
  || bad "R: $RACE_BAD of 6 rounds did not end with exactly one winner and one 429"

# A swap beside the bound object's pending creation: the pending one holds a slot, and a swap on the bound
# object itself does not take a second.
if [ -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
  RSW='function invoke(i){ obj.set("k","v"); try { obj.setAtIf("'"$RTAG"'/sw-to/" + i,"k","s",undefined); return "swapped"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("quota") >= 0 ? "quota" : String(e && e.message)); } }'
  ROWN='function invoke(i){ if (i.indexOf("set-") === 0) obj.set("k","v"); obj.setAtIf(obj.path(),"q","s",undefined); return "swapped"; }'
  for v in go own; do
    case "$v" in go) src="$RSW" ;; own) src="$ROWN" ;; esac
    hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$src" \
      "$A/act/modules?verb=$RTAG/sw/%7Bid%7D:$v&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
    setup_ok "R: deploy $RTAG/sw/{id}:$v"
  done
  rsw_call() { # rsw_call <label> <subject> <id>:<verb> <input> <want-output>
    hreq -X POST -H "Authorization: Bearer $(mint "$2")" --data-binary "$4" "$A/act/$RTAG/sw/$3"
    [ "$HCODE" = 200 ] && case "$HBODY" in *"$5"*) ok "R: $1"; return ;; esac
    bad "R: $1: HTTP $HCODE body='$HBODY' (want 200 $5)"
  }
  rsw_has() { # rsw_has <label> <subject> <path> <want-member>
    hreq -H "Authorization: Bearer $(mint "$2")" "$A/act/$RTAG/$3"
    case "$HBODY" in *"$4"*) ok "R: $1" ;; *) bad "R: $1: HTTP $HCODE body='$HBODY' (want $4)" ;; esac
  }
  # Each subject holds two of its three slots first.
  for s in c s n; do
    for n in 1 2; do
      c=$(rput "$A" "sw$s$RTAG" "$RTAG/held/$s$n"); [ "$c" = 201 ] && ok "R: swap subject $s holds object $n" || bad "R: swap subject $s, object $n: HTTP $c"
    done
  done
  rsw_call "one slot left: a swap creating a second object is refused at the call" "swc$RTAG" c:go c caught:quota
  c=$(code_of -H "Authorization: Bearer $(mint "swc$RTAG")" "$A/act/$RTAG/sw-to/c")
  [ "$c" = 404 ] && ok "R: ... the swap stored nothing" || bad "R: the refused swap left an object (HTTP $c)"
  rsw_has "... and the bound object is stored" "swc$RTAG" sw/c '"k":"v"'
  rsw_call "one slot left: set then a swap on the bound object is admitted" "sws$RTAG" s:own set- swapped
  rsw_has "... the swapped member is stored" "sws$RTAG" sw/s '"q":"s"'
  rsw_has "... and the set one" "sws$RTAG" sw/s '"k":"v"'
  rsw_call "one slot left: a swap alone creates the bound object" "swn$RTAG" n:own swap swapped
  rsw_has "... which is stored" "swn$RTAG" sw/n '"q":"s"'

  # A bound write over a cap answers a caller who may not read the object as at an absent path. The verb
  # returns the code it caught, so the refusal is the call's own; raw-set leaves the refusal uncaught.
  RLIM='function invoke(i){ if (i === "raw-set") { obj.set("k","v"); return "stored"; } try {
    if (i === "set") obj.set("k","v");
    else if (i === "set-at") obj.setAt(obj.path(),"k","v");
    else if (i === "set-subject") obj.setSubject("k");
    else if (i === "big-set") obj.set("k","x".repeat(1048576));
    else if (i === "big-set-at") obj.setAt(obj.path(),"k","x".repeat(1048576));
    else { obj.set("k","x".repeat(Number(i.split(":")[1]))); obj.setSubject("sec"); }
    return "stored"; } catch(e){ return String(e && e.message).split("\x01")[2] || String(e); } }'
  rlim_cell() { # rlim_cell <label> <bearer> <seeder> <open-to> <input> <want-text> [status]
    local want="$6" st="${7:-200}" free got p what="$1: ${5%%:*}"
    RLN=$((RLN+1)); p="$RTAG/lim$RLM"
    hreq -X PUT -H "Authorization: Bearer $(mint "$3")" -H "$RJ" "$A/act/$p/h$RLN" \
      -d "{\"a\":\"1\",\"\$policy\":{\"read\":[\"owner\"],\"write\":[\"$4\"],\"delete\":[\"owner\"]}}"
    setup_ok "R: $what: seed the hidden object" || return
    hreq -H "Authorization: Bearer $2" "$A/act/$p/h$RLN"
    [ "$HCODE" = 404 ] && ok "R: $what: the caller cannot read it" || bad "R: $what: a read of the hidden object: HTTP $HCODE"
    hreq -X POST -H "Authorization: Bearer $2" --data-binary "$5" "$A/act/$p/a$RLN:lim"; free="$HCODE ${HBODY//a$RLN:/@:}"
    case "$st:$free" in "200:200 $want"|429:"429 "*"$want"*) ok "R: $what: the absent path is $want" ;; *) bad "R: $what: the absent path: '$free' (want $st $want)" ;; esac
    hreq -X POST -H "Authorization: Bearer $2" --data-binary "$5" "$A/act/$p/h$RLN:lim"; got="$HCODE ${HBODY//h$RLN:/@:}"
    [ "$got" = "$free" ] && ok "R: $what: the hidden object answers alike" || bad "R: $what: the hidden object: '$got', absent '$free'"
  }
  RLN=0
  for mode in "" "RESTACT_ISOLATION=process"; do
    lbl="${mode:-in-process}"; RLM=${mode:+i}
    if [ -n "$mode" ]; then start_two "$mode" RESTACT_QUOTA_OBJECTS=3 || exit 2; fi
    hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$RLIM" \
      "$A/act/modules?verb=$RTAG/lim$RLM/%7Bid%7D:lim&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
    setup_ok "R: [$lbl] deploy the capped writer"
    hreq -X PUT -H "Authorization: Bearer $ALICE" -H "$RJ" "$A/act/$RTAG/lim$RLM/%7Bid%7D:lim/props" \
      -d '{"dataProperties":[{"name":"sec","acl":{"read":["owner"],"write":["owner"]}}]}'
    setup_ok "R: [$lbl] declare sec, written by the owner"
    rlu="lim$RLM$RTAG"
    for n in 1 2 3; do
      c=$(rput "$A" "$rlu" "$RTAG/held$RLM/l$n"); [ "$c" = 201 ] && ok "R: [$lbl] the capped caller holds object $n" || bad "R: [$lbl] capped caller, object $n: HTTP $c"
    done
    rlt=$(RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub "$rlu" --scope identity:disclose)
    for op in set set-at set-subject; do rlim_cell "[$lbl] at the object limit" "$rlt" "own$op$RLM$RTAG" owner "$op" quota; done
    rlim_cell "[$lbl] at the object limit" "$rlt" "ownraw$RLM$RTAG" owner raw-set '"restact_code":"quota"' 429
    for op in big-set big-set-at; do rlim_cell "[$lbl] oversized" "$rlt" "own$op$RLM$RTAG" owner "$op" object-too-large; done
    # The subject is what brings this write over the 1 MiB cap: k alone fits, the 200-byte subject beside it does not.
    rlu="$(printf 'x%.0s' $(seq 1 200))lim$RLM$RTAG"
    rlt=$(RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub "$rlu" --scope identity:disclose)
    rlim_cell "[$lbl] oversized" "$rlt" "ownsub$RLM$RTAG" public "big-set-subject:$((1048576 - ${#rlu} - 100))" object-too-large
  done
elif [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "JS runner not built but RESTACT_REQUIRE_JS=1"
else echo "  (skip) JS runner not built: the swap cells of phase R"; fi
stop_hosts

# ============================================================================
# Phase R2 (restact#183, ADR-0152): the storage residency cap is cluster-wide. One owner fills the cap on
# node A, node B refuses a further object, a delete on B frees the bytes, and node A admits again.
say "Phase R2: storage residency cap across nodes (RESTACT_QUOTA_STORAGE_BYTES=100; restact#183)"
R2TAG="r2$$x$(date +%s)"
R2O="Content-Type: application/octet-stream"
R2F="$(mktemp "${TMPDIR:-/tmp}/postgres-test.XXXXXX")"
head -c 60 /dev/zero | tr '\0' 'a' > "$R2F"
r2put() { # r2put <node> <subject> <path> -> status
  code_of -X PUT -H "Authorization: Bearer $(mint "$2")" -H "$R2O" --data-binary @"$R2F" "$1/act/$3"
}
start_two RESTACT_QUOTA_STORAGE_BYTES=100 || exit 2
R2U="sq$R2TAG"
c=$(r2put "$A" "$R2U" "$R2TAG/a"); [ "$c" = 201 ] && ok "R2: node A stores 60 bytes (HTTP $c)" || bad "R2: node A store: HTTP $c"
c=$(r2put "$A" "$R2U" "$R2TAG/a"); [ "$c" = 204 ] && ok "R2: overwriting the held object on A fits (HTTP $c)" || bad "R2: overwrite on A: HTTP $c"
r=$(curl -s -i -m $REQ_MAX -X PUT -H "Authorization: Bearer $(mint "$R2U")" -H "$R2O" --data-binary @"$R2F" "$B/act/$R2TAG/b" | tr -d '\r')
case "$r" in HTTP/*" 429"*) ok "R2: a second object on node B is 429 (the holdings are cluster-wide)";; *) bad "R2: second object on B: $(printf '%s' "$r" | head -1)";; esac
case "$r" in *'"restact_code":"quota"'*) ok "R2: ... with code quota";; *) bad "R2: ... without the quota code: $(printf '%s' "$r" | tail -1)";; esac
case "$r" in *storage*) ok "R2: ... naming storage";; *) bad "R2: ... detail does not name storage";; esac
printf '%s' "$r" | grep -qi '^retry-after:' && bad "R2: ... a Retry-After" || ok "R2: ... no Retry-After"
c=$(code_of -H "Authorization: Bearer $(mint "$R2U")" "$A/act/$R2TAG/b"); [ "$c" = 404 ] && ok "R2: the refused object stored nothing" || bad "R2: the refused object exists (HTTP $c)"
c=$(code_of -X DELETE -H "Authorization: Bearer $(mint "$R2U")" "$B/act/$R2TAG/a"); [ "$c" = 204 ] && ok "R2: a delete on node B (HTTP $c)" || bad "R2: delete on B: HTTP $c"
c=$(r2put "$A" "$R2U" "$R2TAG/b"); [ "$c" = 201 ] && ok "R2: node A admits the freed bytes (HTTP $c)" || bad "R2: store on A after the delete: HTTP $c"
c=$(r2put "$B" "$R2U" "$R2TAG/c"); [ "$c" = 429 ] && ok "R2: ... and node B now sees them held (HTTP $c)" || bad "R2: store on B at the cap: HTTP $c"
rm -f "$R2F"
stop_hosts

# ============================================================================
# Phase S (restactd#863): U+0000 parity. PostgreSQL's text/jsonb cannot hold U+0000, so the host refuses
# it on every write surface, before any side effect, as 400 invalid-input (422 through a verb). Before the
# fix: a data-plane value or a %00 path was a 5xx, a verb's `set` answered 200 and the write was silently
# dropped, and an async operation whose error held U+0000 never settled.
say "Phase S: U+0000 is refused on every write surface (restactd#863)"
# Steps 4 and 5 deploy JS verbs; the rest need no runner and always run.
HAVE_JS=1
if [ ! -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
  HAVE_JS=
  if [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "JS runner not built but RESTACT_REQUIRE_JS=1"
  else echo "  (skip) JS runner not built: Phase S steps 4-5 skipped (scripts/build-js-runner.sh)"; fi
fi
{
  for mode in "" "RESTACT_ISOLATION=process"; do
    lbl="${mode:-in-process}"
    s_pass=$(( ${s_pass:-0} + 1 )); ST="nulpg$$x$(date +%s)p$s_pass"
    truncate_all
    start_two $mode || exit 2
    AH=(-H "Authorization: Bearer $ALICE"); SJ='Content-Type: application/json'
    # 1. a NUL value is a 400 (it was a store error), and the object stays absent
    c=$(code_of -X PUT "${AH[@]}" -H "$SJ" -d '{"k":"a\u0000b"}' "$A/act/$ST/v")
    [ "$c" = 400 ] && ok "[$lbl] S: a PUT with a U+0000 value is 400" || bad "[$lbl] S: NUL value PUT: HTTP $c (want 400)"
    c=$(code_of "${AH[@]}" "$A/act/$ST/v"); [ "$c" = 404 ] && ok "[$lbl] S: ... and the object stays absent" || bad "[$lbl] S: refused PUT left an object (HTTP $c)"
    # a NUL member name
    c=$(code_of -X PUT "${AH[@]}" -H "$SJ" -d '{"a\u0000b":"1"}' "$A/act/$ST/n")
    [ "$c" = 400 ] && ok "[$lbl] S: a PUT with a U+0000 member name is 400" || bad "[$lbl] S: NUL name PUT: HTTP $c (want 400)"
    # 2. a %00 path is a 400 on PUT and GET, on both nodes, not a 5xx
    for node in "$A" "$B"; do
      c=$(code_of -X PUT "${AH[@]}" -H "$SJ" -d '{"k":"v"}' "$node/act/$ST/a%00b")
      [ "$c" = 400 ] && ok "[$lbl] S: PUT /act/<obj>/a%00b is 400 on $node" || bad "[$lbl] S: %00 PUT on $node: HTTP $c (want 400)"
      c=$(code_of "${AH[@]}" "$node/act/$ST/a%00b")
      [ "$c" = 400 ] && ok "[$lbl] S: GET /act/<obj>/a%00b is 400 on $node" || bad "[$lbl] S: %00 GET on $node: HTTP $c (want 400)"
    done
    # 3. a deploy with a NUL description is a 400
    c=$(code_of -X POST "${AH[@]}" -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){return "ok"}' \
      "$A/act/modules?verb=$ST/dd:v&kind=action&lang=text/javascript&exec=public&description=a%00b&$WALL")
    [ "$c" = 400 ] && ok "[$lbl] S: a deploy with description=a%00b is 400" || bad "[$lbl] S: NUL description deploy: HTTP $c (want 400)"
    if [ -n "$HAVE_JS" ]; then
    # 4. the silent drop: a verb's set of a NUL value is 422 invalid-input and stores nothing
    SETJS='function invoke(i){ var a = JSON.parse(i); obj.set(a.k, a.v); return "ok"; }'
    c=$(code_of -X POST "${AH[@]}" -H 'Content-Type: text/javascript' --data-binary "$SETJS" \
      "$A/act/modules?verb=$ST/%7Bid%7D:setter&kind=action&lang=text/javascript&exec=public&object=allow&$WALL")
    [ "$c" = 201 ] && ok "[$lbl] S: deploy the setter verb" || bad "[$lbl] S: deploy setter: HTTP $c"
    c=$(code_of -X PUT "${AH[@]}" -H "$SJ" -d '{"x":"1"}' "$A/act/$ST/o1")
    [ "$c" = 201 ] && ok "[$lbl] S: create the bound object" || bad "[$lbl] S: create bound object: HTTP $c"
    r=$(curl -gs -m $REQ_MAX -w '\n%{http_code}' -X POST "${AH[@]}" -d '{"k":"kz","v":"a\u0000b"}' "$A/act/$ST/o1:setter")
    case "$r" in *$'\n'422) ok "[$lbl] S: a verb's set of a U+0000 value is 422 (it was 200, the write silently dropped)";; *) bad "[$lbl] S: NUL set via a verb: $(printf '%s' "$r" | tail -1) (want 422)";; esac
    case "$r" in *invalid-input*) ok "[$lbl] S: ... naming invalid-input";; *) bad "[$lbl] S: ... without invalid-input: $r";; esac
    got=$(curl -gs -m $REQ_MAX "${AH[@]}" "$A/act/$ST/o1")
    case "$got" in *'"kz"'*) bad "[$lbl] S: the refused verb write is stored: $got";; *) ok "[$lbl] S: ... and nothing named kz is stored";; esac
    # 5. an async operation whose error holds U+0000 settles (it stayed running forever). The JS runner
    #    carries the thrown message into the operation's detail, so this is the live PostgreSQL proof for
    #    C7 (op_settle writes operations.error jsonb).
    BOOMJS='function invoke(i){ throw new Error(JSON.parse(i).m); }'
    c=$(code_of -X POST "${AH[@]}" -H 'Content-Type: text/javascript' --data-binary "$BOOMJS" \
      "$A/act/modules?verb=$ST/%7Bid%7D:boom&kind=action&lang=text/javascript&exec=public&$WALL")
    [ "$c" = 201 ] && ok "[$lbl] S: deploy the throwing verb" || bad "[$lbl] S: deploy boom: HTTP $c"
    loc=$(curl -gs -m $REQ_MAX -D - -o /dev/null -X POST "${AH[@]}" -H 'Prefer: respond-async' -d '{"m":"a\u0000b"}' "$A/act/$ST/o1:boom" | tr -d '\r' | awk 'tolower($1)=="location:"{print $2}')
    if [ -z "$loc" ]; then bad "[$lbl] S: no operation Location from the async start"; else
      done_=""; for _ in $(seq 1 40); do op=$(curl -gs -m $REQ_MAX "${AH[@]}" "$A$loc"); case "$op" in *'"done":true'*) done_=1; break;; esac; sleep 0.25; done
      [ -n "$done_" ] && ok "[$lbl] S: an async operation whose error held U+0000 settles" || bad "[$lbl] S: the operation never settled (got: ${op:0:300})"
      case "$op" in *'\u0000'*) bad "[$lbl] S: the recorded error still holds U+0000: ${op:0:300}";; *) ok "[$lbl] S: ... and the recorded error holds no U+0000";; esac
    fi
    fi
    # 6. controls: other control characters, the text backslash-u0000, and a binary body with a 0x00 byte
    c=$(code_of -X PUT "${AH[@]}" -H "$SJ" -d '{"a":"x\u0001y","t":"\\u0000"}' "$A/act/$ST/ctl")
    [ "$c" = 201 ] && ok "[$lbl] S: control: U+0001 and the text backslash-u0000 are stored" || bad "[$lbl] S: control PUT: HTTP $c (want 201)"
    got=$(curl -gs -m $REQ_MAX "${AH[@]}" "$B/act/$ST/ctl")
    case "$got" in *'"t":"\\u0000"'*) ok "[$lbl] S: ... and read back from node B";; *) bad "[$lbl] S: control read-back: $got";; esac
    c=$(printf 'a\0b' | curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X PUT "${AH[@]}" -H 'Content-Type: application/octet-stream' --data-binary @- "$A/act/$ST/bin")
    [ "$c" = 201 ] && ok "[$lbl] S: control: a binary body with a 0x00 byte is stored" || bad "[$lbl] S: binary control PUT: HTTP $c (want 201)"
    n=$(curl -s -m $REQ_MAX "${AH[@]}" "$B/act/$ST/bin" | wc -c | tr -d ' ')
    [ "$n" = 3 ] && ok "[$lbl] S: ... and node B reads 3 bytes back" || bad "[$lbl] S: binary read-back is $n bytes (want 3)"
    stop_hosts
  done
}

# ============================================================================
# Phase P: restact#999 -- a binary value whose blob row is damaged answers 500, never 404. The row's
# bytes are replaced (they no longer hash to the key: an integrity fault) and then the row is deleted
# (a dangling `$blob` reference). Both are 500 on the HTTP GET and, with the JS runner built, on a
# script verb's get-bytes-at. Under isolation that read runs in the worker.
say "Phase P: a damaged blob row is a 500 on PostgreSQL (restact#999)"
for mode in "" "RESTACT_ISOLATION=process"; do
  lbl="${mode:-in-process}"
  truncate_all
  start_two $mode || exit 2
  printf 'PGBLOBDATA999' > "$RUN_DIR/restact-pg-999.$$"
  p999_sha=$(sha256sum "$RUN_DIR/restact-pg-999.$$" | cut -d' ' -f1)
  c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: image/png' --data-binary @"$RUN_DIR/restact-pg-999.$$" "$A/act/media/p999")
  [ "$c" = 201 ] && ok "[$lbl] P: PUT the binary value ($c)" || bad "[$lbl] P: PUT: HTTP $c (want 201)"
  c=$(code_of -H "Authorization: Bearer $ALICE" "$A/act/media/p999")
  [ "$c" = 200 ] && ok "[$lbl] P: control: the value reads ($c)" || bad "[$lbl] P: control GET: HTTP $c (want 200)"
  p999_js=
  if [ -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
    RDAT='function invoke(i){ var r = obj.getBytesAt(i); if (r === undefined) return "undefined"; return r.contentType + ":" + r.data.length; }'
    c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$RDAT" \
      "$A/act/modules?verb=tools:p999&kind=action&lang=text/javascript&exec=public&$WALL")
    [ "$c" = 201 ] && { p999_js=1; ok "[$lbl] P: deploy tools:p999 ($c)"; } || bad "[$lbl] P: deploy tools:p999: HTTP $c (want 201)"
  elif [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "JS runner not built but RESTACT_REQUIRE_JS=1"
  else echo "  (skip) JS runner not built: the get-bytes-at legs of phase P"; fi
  p999_read() { # <tag> <want>
    c=$(code_of -H "Authorization: Bearer $ALICE" "$A/act/media/p999")
    [ "$c" = "$2" ] && ok "[$lbl] P: $1: GET ($c)" || bad "[$lbl] P: $1: GET HTTP $c (want $2)"
    if [ -n "$p999_js" ]; then
      c=$(code_of -X POST -H "Authorization: Bearer $ALICE" --data-binary 'media/p999' "$A/act/tools:p999")
      [ "$c" = "$2" ] && ok "[$lbl] P: $1: script get-bytes-at ($c)" || bad "[$lbl] P: $1: script get-bytes-at HTTP $c (want $2)"
    fi
  }
  # A worker that cannot run answers 500 too, so the read must be seen to work on the healthy row first.
  if [ -n "$p999_js" ]; then
    got=$(curl -s -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" --data-binary 'media/p999' "$A/act/tools:p999")
    [ "$got" = "image/png:13" ] && ok "[$lbl] P: control: script get-bytes-at reads the value" || bad "[$lbl] P: control: script get-bytes-at: ${got:0:300} (want image/png:13)"
  fi
  n=$(pg_sql "UPDATE blobs SET bytes = 'x'::bytea WHERE sha256 = '$p999_sha'")
  case "$n" in "UPDATE 1") ok "[$lbl] P: the blob row's bytes replaced" ;; *) bad "[$lbl] P: could not damage the blob row: $n" ;; esac
  p999_read "corrupt row (bytes do not hash to the key)" 500
  n=$(pg_sql "DELETE FROM blobs WHERE sha256 = '$p999_sha'")
  case "$n" in "DELETE 1") ok "[$lbl] P: the blob row deleted" ;; *) bad "[$lbl] P: could not delete the blob row: $n" ;; esac
  p999_read "deleted row (dangling ref)" 500
  c=$(code_of -H "Authorization: Bearer $ALICE" "$A/act/media/p999-absent")
  [ "$c" = 404 ] && ok "[$lbl] P: an absent object stays 404 ($c)" || bad "[$lbl] P: absent GET: HTTP $c (want 404)"
  rm -f "$RUN_DIR/restact-pg-999.$$"
  stop_hosts
done

# ============================================================================
# Phase T: schedules and subscriptions record their last firing outcome across nodes (restact#1002).
# A failing schedule and a failing subscription show lastOutcome=error with a code from the fixed
# vocabulary on BOTH nodes, the streak counts once per firing (the claim winner writes, so two nodes do
# not double it), the guest's own message is in no column of the row, a row written before outcomes
# existed (no outcome members) still loads and renders, and an ok streak does not rewrite the row
# (xmin, which every UPDATE changes, stays put) while a failing one does.
say "Phase T: last firing outcome of schedules and subscriptions (restact#1002)"
if [ -z "$PG_CONTAINER" ] && ! command -v psql >/dev/null 2>&1 && ! command -v docker >/dev/null 2>&1; then
  bad "Phase T needs docker or psql on PATH to inspect the store directly"
else
  truncate_all
  start_two RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 RESTACT_SUB_MIN_GAP_MS=0 RESTACT_PG_RESYNC_INTERVAL_SECS=3 || exit 2
  TH="Authorization: Bearer $ALICE"
  TJ='Content-Type: application/json'
  deploy_t() { hreq -X POST -H "$TH" -H 'Content-Type: text/javascript' --data-binary "$2" "$A/act/modules?verb=$1&kind=action&lang=text/javascript&$WALL"; setup_ok "Phase T setup: deploy $1"; }
  deploy_t outt:boom 'function invoke(i){ throw new Error("SECRET-BOOM-TEXT-9c1e"); }' || exit 2
  deploy_t outt:fine 'function invoke(i){ return "ok"; }' || exit 2
  poll_eq 200 code_of -H "$TH" "$B/act/outt:boom/code" || bad "T setup: outt:boom did not propagate to B"
  poll_eq 200 code_of -H "$TH" "$B/act/outt:fine/code" || bad "T setup: outt:fine did not propagate to B"
  tjson() { curl -s -m $REQ_MAX -H "$TH" "$1" | python3 -c "import sys,json
v=json.load(sys.stdin)
print($2)" 2>/dev/null; }
  # A row written before outcomes existed: only the original members, inserted straight into the table.
  pg_sql "INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) VALUES ('sch-0-legacy', '{\"id\":\"sch-0-legacy\",\"kind\":\"schedule\",\"owner\":\"alice\",\"target\":\"outt:fine\",\"interval_seconds\":86400,\"created_at_unix\":1,\"last_fired_unix\":4000000000}', 'schedule', 86400, 4000000000)" >/dev/null
  poll_eq "schedule" tjson "$B/act/schedules/sch-0-legacy" "v['kind']" \
    && ok "T: a row from before outcomes loads and renders on node B" || bad "T: the legacy row is not served by node B (got '$POLL_GOT')"
  [ "$(tjson "$B/act/schedules/sch-0-legacy" "v.get('lastOutcome')")" = None ] \
    && ok "T: ... with no outcome yet" || bad "T: the legacy row shows an outcome it never had"

  hreq -X POST -H "$TH" -H "$TJ" -d '{"target":"outt:boom","intervalSeconds":1}' "$A/act/schedules"
  setup_ok "Phase T setup: failing schedule" || exit 2
  tsch=$(printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
  hreq -X PUT -H "$TH" -H "$TJ" -d '{"k":"0"}' "$A/act/bellt/1"; setup_ok "Phase T setup: bellt/1" || exit 2
  hreq -X PUT -H "$TH" -H "$TJ" -d '{"k":"0"}' "$A/act/bellt/2"; setup_ok "Phase T setup: bellt/2" || exit 2
  hreq -X POST -H "$TH" -H "$TJ" -d '{"target":"outt:boom","topic":"bellt/1","event":"onChange"}' "$A/act/subscriptions"
  setup_ok "Phase T setup: failing subscription" || exit 2
  tbad=$(printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
  hreq -X POST -H "$TH" -H "$TJ" -d '{"target":"outt:fine","topic":"bellt/2","event":"onChange"}' "$A/act/subscriptions"
  setup_ok "Phase T setup: ok subscription" || exit 2
  tok=$(printf '%s' "$HBODY" | python3 -c "import sys,json;print(json.load(sys.stdin).get('id',''))" 2>/dev/null)

  # The failing schedule: error on both nodes, a code from the vocabulary, a streak that counts once per firing.
  for n in "$A" "$B"; do
    poll_eq error tjson "$n/act/schedules/$tsch" "v.get('lastOutcome')" \
      && ok "T: the failing schedule shows lastOutcome=error on $n" || bad "T: node $n shows lastOutcome '$POLL_GOT' for the failing schedule"
  done
  code=$(tjson "$A/act/schedules/$tsch" "v['lastError']['code']")
  case "$code" in script-error) ok "T: lastError.code is from the fixed vocabulary ($code)";; *) bad "T: lastError.code is '$code'";; esac
  f1=$(tjson "$A/act/schedules/$tsch" "v['consecutiveFailures']"); sleep 4; f2=$(tjson "$A/act/schedules/$tsch" "v['consecutiveFailures']")
  d=$((f2 - f1))
  [ "$d" -ge 2 ] && [ "$d" -le 6 ] && ok "T: the streak counted once per firing cluster-wide ($f1 -> $f2 over 4s at a 1s interval)" \
    || bad "T: the streak went $f1 -> $f2 over 4s at a 1s interval (single-fire is ~4; ~8 means both nodes counted)"
  # Nothing of the guest's text is in any column of any row.
  n=$(pg_sql "SELECT count(*) FROM registrations r WHERE r::text LIKE '%SECRET-BOOM%'")
  [ "$n" = 0 ] && ok "T: the guest's message is in no column of the registrations table" || bad "T: the guest's message reached the registrations table (rows=$n)"

  # The failing subscription records on a delivery; the ok subscription records once and then stops writing.
  xmin() { pg_sql "SELECT xmin FROM registrations WHERE id = '$1'"; }
  put_t() { curl -s -m $REQ_MAX -o /dev/null -X PUT -H "$TH" -H "$TJ" -d "{\"k\":\"$2\"}" "$A/act/$1"; }
  put_t bellt/1 1; put_t bellt/2 1
  # Sample the baselines only once both first deliveries are recorded (never on a timer), so the later
  # comparison cannot race the delivery, the 3 s resync, or a slow runner: from here the ok row must
  # not change at all, and the failing row must change on every failure.
  poll_eq 1 tjson "$A/act/subscriptions/$tbad" "v.get('consecutiveFailures')" || bad "T: the first failed delivery was not recorded"
  poll_eq ok tjson "$A/act/subscriptions/$tok" "v.get('lastOutcome')" || bad "T: the first ok delivery was not recorded"
  xb1=$(xmin "$tbad"); xo1=$(xmin "$tok")
  for i in 2 3 4; do put_t bellt/1 $i; put_t bellt/2 $i; sleep 1.5; done
  poll_eq 4 tjson "$A/act/subscriptions/$tbad" "v['consecutiveFailures']" \
    && ok "T: the failing subscription counted its four failed deliveries" || bad "T: the failing subscription's streak is '$POLL_GOT' (want 4)"
  # Sampled after the fourth failure is confirmed, and after the later ok deliveries have had time to land.
  sleep 2
  xb2=$(xmin "$tbad"); xo2=$(xmin "$tok")
  [ "$xb1" != "$xb2" ] && ok "T: a failing subscription rewrites its row on every failure (xmin $xb1 -> $xb2)" || bad "T: the failing subscription's row never changed (xmin $xb1)"
  [ "$(tjson "$A/act/subscriptions/$tok" "v.get('lastOutcome')")" = ok ] && ok "T: the ok subscription shows lastOutcome=ok" || bad "T: the ok subscription shows '$(tjson "$A/act/subscriptions/$tok" "v.get('lastOutcome')")'"
  [ -n "$xo1" ] && [ "$xo1" = "$xo2" ] && ok "T: an ok streak did not rewrite the row (xmin stayed $xo1)" || bad "T: the ok subscription's row was rewritten during an ok streak (xmin $xo1 -> $xo2)"
  stop_hosts
fi

# ============================================================================
# Phase U: ADR-0148 (restact#252) -- the object ETag is keyed by the shared host key, so
# both nodes serve ONE tag for one object and caller; a `$policy` write on A changes the tag B
# serves, and the tag taken before it is refused (412) on B.
say "Phase U: the object ETag is one value across nodes and covers \$policy (ADR-0148)"
truncate_all
start_two || exit 2
tetag() { curl -gs -o /dev/null -D - -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$1/act/etag/pg" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}'; }
c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{"a":"1"}' "$A/act/etag/pg")
[ "$c" = 201 ] && ok "U: alice creates etag/pg on A ($c)" || bad "U: create: HTTP $c (want 201)"
TA=$(tetag "$A"); TB=$(tetag "$B")
[ -n "$TA" ] && [ "$TA" = "$TB" ] && ok "U: nodes A and B serve one tag ($TA)" || bad "U: tags differ across nodes (A='$TA' B='$TB')"
c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -H "If-Match: $TA" --data '{"a":"2"}' "$B/act/etag/pg")
[ "$c" = 204 ] && ok "U: B commits a PUT with A's tag ($c)" || bad "U: B refused A's tag (HTTP $c, want 204)"
TA=$(tetag "$A"); TB=$(tetag "$B")
[ -n "$TA" ] && [ "$TA" = "$TB" ] && ok "U: the nodes still agree after the write" || bad "U: tags differ after the write (A='$TA' B='$TB')"
c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$A/act/etag/pg")
[ "$c" = 204 ] && ok "U: a \$policy write on A ($c)" || bad "U: \$policy write: HTTP $c (want 204)"
TB2=$(tetag "$B")
[ -n "$TB2" ] && [ "$TB2" != "$TB" ] && ok "U: ADR-0148: B's tag changed after the \$policy write on A" || bad "U: ADR-0148: B's tag is unchanged by the \$policy write ($TB -> $TB2)"
c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -H "If-Match: $TB" --data '{"a":"3"}' "$B/act/etag/pg")
[ "$c" = 412 ] && ok "U: ADR-0148: A's pre-policy tag is 412 on B ($c)" || bad "U: ADR-0148: pre-policy tag on B: HTTP $c (want 412)"
stop_hosts

# ============================================================================
# Phase U: restact#1020 (ADR-0156 D3) -- a delete made by a node running with RESTACT_DISABLE_EVENTS still
# records its boundary in the shared event_log, so a re-creator's replay (on a node with events on) holds
# nothing of the earlier owner.
say "Phase U: a delete on an events-disabled node still records its boundary (restact#1020)"
truncate_all
MALLORY=$(mint mallory)
UPOL='{"read":["owner"],"write":["owner"],"delete":["owner"]}'
start_two || exit 2
c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d "{\"k\":\"v\",\"\$policy\":$UPOL}" "$A/act/rooms1020/x")
[ "$c" = 201 ] && ok "U: alice creates rooms1020/x with events on ($c)" || bad "U: create: HTTP $c (want 201)"
start_one RESTACT_DISABLE_EVENTS=1 || exit 2
c=$(code_of -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/rooms1020/x")
[ "$c" = 204 ] && ok "U: alice deletes on the events-disabled node ($c)" || bad "U: delete: HTTP $c (want 204)"
c=$(code_of -X PUT -H "Authorization: Bearer $MALLORY" -H 'content-type: application/json' -d '{"k":"mine"}' "$A/act/rooms1020/x")
[ "$c" = 201 ] && ok "U: mallory re-creates on the events-disabled node ($c)" || bad "U: re-create: HTTP $c (want 201)"
start_two || exit 2
c=$(code_of -X PUT -H "Authorization: Bearer $MALLORY" -H 'content-type: application/json' -d '{"k":"mine2"}' "$B/act/rooms1020/x")
[ "$c" = 204 ] && ok "U: mallory updates on an events-enabled node ($c)" || bad "U: update: HTTP $c (want 204)"
o1020=$(curl -gsN -m 3 -H "Authorization: Bearer $MALLORY" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/rooms1020/x" 2>/dev/null || true)
case "$o1020" in *"event: onChange"*) ok "U: control: mallory's replay shows her own onChange";; *) bad "U: control: no onChange on mallory's stream (got: $o1020)";; esac
case "$o1020" in *alice*|*"event: onDelete"*) bad "U: alice's incarnation crossed a delete made under the kill switch (got: $o1020)";; *) ok "U: nothing of alice's incarnation in mallory's replay";; esac
stop_hosts

# ============================================================================
# Phase V (restactd#722): a blob nothing references is deleted, on every path that drops the last
# reference, observed in the shared `blobs` table. Cross-node: written on A, dropped on B.
say "Phase V: orphaned blobs are reclaimed on PostgreSQL (restactd#722)"
truncate_all
TOP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
[ -f "$TOP" ] || TOP=
VTAG="t$$x$(date +%s)"
V_START=$(date +%s)   # wallclock-ok: compared with blob_pins.pinned_at, a database wall-clock timestamp
t_sha() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }
t_count() { pg_sql "SELECT count(*) FROM blobs WHERE sha256='$1'"; }
t_blob() { # <desc> <present|absent> <sha>
  local want=0 n; [ "$2" = present ] && want=1; n=$(t_count "$3")
  [ "$n" = "$want" ] && ok "V: $1" || bad "V: $1 (blobs rows for $3: '$n', want $want)"
}
# Both checks look at this phase's own `gct/` rows only.
t_closed() { # I1: no object this phase wrote names a blob that has no row
  local n; n=$(pg_sql "SELECT count(*) FROM object_attrs o WHERE o.object_path LIKE 'gct/%' AND o.attrs ? '\$blob' AND NOT EXISTS (SELECT 1 FROM blobs b WHERE b.sha256 = o.attrs->>'\$blob')")
  [ "$n" = 0 ] && ok "V: I1 $1: every stored reference has its blob row" || bad "V: I1 $1: $n reference(s) name an absent blob ($n)"
}
t_put() { # <node> <path> <bytes> -> status
  printf '%s' "$3" | curl -s -m $REQ_MAX -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: image/png' --data-binary @- "$1/act/$2"
}
start_two || exit 2
# V1: written on A, overwritten through B.
ta="t1-a-$VTAG"; tb="t1-b-$VTAG"
c=$(t_put "$A" "gct/t1" "$ta"); [ "$c" = 201 ] && ok "V1: PUT A on node A" || bad "V1: PUT A: HTTP $c"
t_blob "V1: A is stored" present "$(t_sha "$ta")"
c=$(t_put "$B" "gct/t1" "$tb"); case "$c" in 2??) ok "V1: PUT B on node B";; *) bad "V1: PUT B: HTTP $c";; esac
t_blob "V1: A is reclaimed by the overwrite through the other node" absent "$(t_sha "$ta")"
t_blob "V1: B is present" present "$(t_sha "$tb")"
got=$(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/gct/t1")
[ "$got" = "$tb" ] && ok "V1: node A serves B" || bad "V1: node A serves '$got'"
t_closed "after V1"
# V2: a delete through the other node.
c=$(code_of -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/gct/t1"); [ "$c" = 204 ] && ok "V2: DELETE on node A" || bad "V2: DELETE: HTTP $c"
t_blob "V2: B is reclaimed by the delete" absent "$(t_sha "$tb")"
# V3: dedup across two paths, one written on each node.
tc="t3-$VTAG"
t_put "$A" "gct/t3a" "$tc" >/dev/null; t_put "$B" "gct/t3b" "$tc" >/dev/null
code_of -X DELETE -H "Authorization: Bearer $ALICE" "$B/act/gct/t3a" >/dev/null
t_blob "V3: the shared blob stays while one path holds it" present "$(t_sha "$tc")"
got=$(curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/gct/t3b"); [ "$got" = "$tc" ] && ok "V3: the other path still serves it" || bad "V3: other path serves '$got'"
code_of -X DELETE -H "Authorization: Bearer $ALICE" "$A/act/gct/t3b" >/dev/null
t_blob "V3: the blob goes with the last reference" absent "$(t_sha "$tc")"
t_closed "after V3"
tprobe() { # <node> <verb> <body> -> response body
  curl -s -m $REQ_MAX -X POST -H "Authorization: Bearer $ALICE" --data-binary "$3" "$1/act/$2"
}
if [ -n "$TOP" ]; then
  for o in t4 t5 t6; do
    code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d '{"k":"v"}' "$A/act/gct/$o" >/dev/null
    c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/wasm' --data-binary @"$TOP" "$A/act/modules?verb=gct/$o:probe&kind=action&exec=public&$WALL")
    [ "$c" = 201 ] && ok "V: deploy gct/$o:probe" || bad "V: deploy gct/$o:probe: HTTP $c"
  done
  # V4: two set-bytes in one invocation keep the last.
  one="t4-one-$VTAG"; two="t4-two-$VTAG"
  r=$(tprobe "$A" "gct/t4:probe" $'multi\nsetbytes text/plain '"$one"$'\nsetbytes text/plain '"$two")
  [ "$r" = $'ok\nok' ] && ok "V4: the invocation succeeds" || bad "V4: invocation answered '$r'"
  t_blob "V4: the first write is reclaimed" absent "$(t_sha "$one")"
  t_blob "V4: the last write is present" present "$(t_sha "$two")"
  # V5: a trapped write is never committed, so it is reclaimed.
  trapped="t5-$VTAG"
  r=$(tprobe "$B" "gct/t5:probe" "setbytes-trap text/plain $trapped")
  case "$r" in *probe-trap*) ok "V5: the invocation ends in the probe's trap";; *) bad "V5: answered '$r'";; esac
  t_blob "V5: the trapped write is reclaimed" absent "$(t_sha "$trapped")"
  # V6: a data value byte-identical to a deployed component shares its blob; deleting the value keeps it.
  csha=$(sha256sum "$TOP" | cut -d' ' -f1)
  t_blob "V6: control: the component's blob is stored" present "$csha"
  c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/octet-stream' --data-binary @"$TOP" "$A/act/gct/t6v")
  [ "$c" = 201 ] && ok "V6: PUT the component's bytes as a value" || bad "V6: PUT: HTTP $c"
  code_of -X DELETE -H "Authorization: Bearer $ALICE" "$B/act/gct/t6v" >/dev/null
  t_blob "V6: the component's blob remains" present "$csha"
  c=$(code_of -X POST -H "Authorization: Bearer $ALICE" --data-binary 'bytes' "$A/act/gct/t6:probe")
  [ "$c" = 200 ] && ok "V6: the verb still invokes" || bad "V6: invoke: HTTP $c"
  t_closed "after V4-V6"
  # V8: shape lists a parent's direct children in byte order on PostgreSQL, through the real
  # binary and migrations. The grandchildren and the unrelated rows must not show.
  for o in '' /a '/a!' /b /B /a/x /a/y; do
    code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d '{"k":"v"}' "$A/act/gct/s8$o" >/dev/null
  done
  pg_sql "INSERT INTO object_attrs (object_path, attrs) SELECT 'gct/u8/' || n, '{}'::jsonb FROM generate_series(1, 2000) n ON CONFLICT DO NOTHING" >/dev/null
  # B sorts before a in byte order, after b under en_US.utf8.
  want='props=[k] children=[gct/s8/B,gct/s8/a,gct/s8/a!,gct/s8/b] verbs=[]'
  r=$(tprobe "$A" "gct/t6:probe" "shapeat gct/s8")
  [ "$r" = "$want" ] && ok "V8: shapeat lists the direct children in byte order" || bad "V8: shapeat answered '$r' (want '$want')"
  # A leaf the listing would have found by prefix, not by parent, must not appear.
  r=$(tprobe "$A" "gct/t6:probe" "shapeat gct/s8/a")
  case "$r" in *"children=[gct/s8/a/x,gct/s8/a/y]"*) ok "V8: a subtree lists its own children";; *) bad "V8: shapeat gct/s8/a answered '$r'";; esac
else
  echo "  (skip) obj-probe not built: V4-V6 and the isolation leg's verb cells"
fi
stop_hosts

# V7: the isolation leg. Workers write through their own PostgreSQL store; a worker killed at the
# deadline reports nothing, and the parent still reclaims what it wrote.
[ -n "$PHASE_C_DATA" ] || PHASE_C_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-pg-t.XXXXXX")"
if [ -n "$TOP" ]; then
  start_one RESTACT_ISOLATION=process RESTACT_DATA_DIR="$PHASE_C_DATA" RESTACT_WORKER_TIMEOUT_MS=6000 || exit 2
  for o in t7 t7s; do
    code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'content-type: application/json' -d '{"k":"v"}' "$A/act/gct/$o" >/dev/null
  done
  c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/wasm' --data-binary @"$TOP" "$A/act/modules?verb=gct/t7:probe&kind=action&exec=public&$WALL")
  [ "$c" = 201 ] && ok "V7: deploy gct/t7:probe" || bad "V7: deploy: HTTP $c"
  c=$(code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/wasm' --data-binary @"$TOP" "$A/act/modules?verb=gct/t7s:probe&kind=action&exec=public&wall_ms=120000&fuel=100000000000000")
  [ "$c" = 201 ] && ok "V7: deploy gct/t7s:probe" || bad "V7: deploy: HTTP $c"
  one="t7-one-$VTAG"; two="t7-two-$VTAG"
  r=$(tprobe "$A" "gct/t7:probe" $'multi\nsetbytes text/plain '"$one"$'\nsetbytes text/plain '"$two")
  [ "$r" = $'ok\nok' ] && ok "V7: the isolated invocation succeeds" || bad "V7: answered '$r'"
  t_blob "V7: the worker's superseded write is reclaimed" absent "$(t_sha "$one")"
  t_blob "V7: the committed write is present" present "$(t_sha "$two")"
  spin="t7-spin-$VTAG"; ssha=$(t_sha "$spin"); seen="$RUN_DIR/restact-pg-t7.seen.$$"; rm -f "$seen"
  ( for _ in $(seq 1 600); do [ "$(t_count "$ssha")" = 1 ] && { : > "$seen"; break; }; sleep 0.05; done ) &
  tw=$!
  c=$(curl -s -m 30 -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $ALICE" --data-binary "setbytes-spin text/plain $spin" "$A/act/gct/t7s:probe")
  [ "$c" = 504 ] && ok "V7: the spinning worker is killed at the deadline (504)" || bad "V7: spin answered HTTP $c (want 504)"
  kill "$tw" 2>/dev/null; wait "$tw" 2>/dev/null
  [ -f "$seen" ] && ok "V7: the worker wrote its blob before the kill" || bad "V7: the worker never wrote before the kill (vacuous)"
  rm -f "$seen"
  t_blob "V7: the killed worker's blob is reclaimed" absent "$ssha"
  r=$(tprobe "$A" "gct/t7:probe" "shapeat gct/s8")
  [ "$r" = "$want" ] && ok "V8: the isolated worker lists the same children" || bad "V8: isolated shapeat answered '$r' (want '$want')"
  t_closed "after V7"
  stop_hosts
fi
# The end of the section: nothing dangles and no pin outlives its invocation.
t_closed "at the end of the section"
n=$(pg_sql "SELECT count(*) FROM blob_pins WHERE pinned_at >= $V_START")
[ "$n" = 0 ] && ok "V: no pin made in this phase outlives its invocation" || bad "V: blob_pins holds '$n' pin(s) from this phase (want 0)"

# ============================================================================
# Phase W: the object path cap (1024 bytes) holds against PostgreSQL's index limits. A path at the cap
# is created, evented and deleted, for a plain object and for an anchor (an object with its own
# $policy, whose delete derives a longer replay-floor key); a path one byte over is a 400, never a 503.
say "Phase W: an object path of exactly 1024 bytes lives a full life on PostgreSQL; 1025 is a 400"
truncate_all
start_two || exit 2
wpath() { # wpath PREFIX LEN: an ASCII path of exactly LEN bytes (64-byte segments after a remainder-sized first one)
  local pre="$1" len="$2" rest full pad p i
  rest=$((len - ${#pre})); full=$((rest / 64)); pad=$((rest % 64))
  p="$pre"; for ((i = 0; i < pad; i++)); do p="${p}x"; done
  for ((i = 0; i < full; i++)); do p="$p/$(printf 'y%.0s' $(seq 1 63))"; done
  printf '%s' "$p"
}
WH=(-H "Authorization: Bearer $ALICE"); WJ='Content-Type: application/json'
WPOL='"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}'
for kind in plain anchor; do
  wp=$(wpath "wcap$$-$kind" 1024); body='{"k":"1"}'; [ "$kind" = anchor ] && body="{\"k\":\"1\",$WPOL}"
  c=$(code_of -X PUT "${WH[@]}" -H "$WJ" -d "$body" "$A/act/$wp")
  [ "$c" = 201 ] && ok "W: a 1024-byte $kind path is created (HTTP $c)" || bad "W: $kind create at 1024 bytes: HTTP $c (want 201)"
  # The topic is readable only while the object exists: subscribe from the first event on B, then change and delete.
  PF="$RUN_DIR/wcap.txt"; : > "$PF"
  ( curl -gN -s -m $STREAM_MAX "${WH[@]}" -H "Accept: text/event-stream" -H "Last-Event-ID: 0" "$B/act/$wp" > "$PF" ) & wr=$!
  sleep 0.5
  c=$(code_of -X PUT "${WH[@]}" -H "$WJ" -d '{"k":"2"}' "$B/act/$wp")
  [ "$c" = 204 ] && ok "W: ... and changed from node B (HTTP $c)" || bad "W: $kind change at 1024 bytes on B: HTTP $c (want 204)"
  # A stream that has not read its pre-delete events loses them once the delete reaches its node (ADR-0156 D6).
  poll_file_has "$PF" '^event: onChange' \
    || bad "W: $kind: B's stream showed no onChange within ${POLL_CAP}s of the change, so the delete would race it"
  c=$(code_of -X DELETE "${WH[@]}" "$A/act/$wp")
  [ "$c" = 204 ] && ok "W: ... and deleted (HTTP $c)" || bad "W: $kind delete at 1024 bytes: HTTP $c (want 204)"
  c=$(code_of "${WH[@]}" "$B/act/$wp")
  [ "$c" = 404 ] && ok "W: ... and gone on node B" || bad "W: $kind read after delete on B: HTTP $c (want 404)"
  poll_file_has "$PF" '^event: onDelete'   # the stream stays open after a delete, so stop it once the onDelete is in
  kill "$wr" 2>/dev/null; wait "$wr" 2>/dev/null
  for ev in onCreate onChange onDelete; do
    grep -aq "^event: $ev" "$PF" && ok "W: $kind: the $ev event is in the shared event_log" || bad "W: $kind: no $ev event for a 1024-byte topic (stream: $(head -c 200 "$PF" | tr '\n' ' '))"
  done
done
wl=$(wpath "wcap$$-over" 1025)
for node in "$A" "$B"; do
  r=$(curl -gs -m $REQ_MAX -w '\n%{http_code}' -X PUT "${WH[@]}" -H "$WJ" -d '{"k":"1"}' "$node/act/$wl")
  case "$r" in *$'\n'400) ok "W: a 1025-byte path is 400 on $node";; *) bad "W: 1025-byte PUT on $node: $(printf '%s' "$r" | tail -1) (want 400)";; esac
  case "$r" in *invalid-input*1024*|*1024*invalid-input*) ok "W: ... invalid-input naming the cap";; *) bad "W: refusal does not name invalid-input and 1024: ${r:0:200}";; esac
done
# A path that PostgreSQL's own index refused (3000 bytes) is the cap's 400 too, not a store fault.
wh="wcap$$-huge/$(head -c 20000 /dev/urandom | base64 -w0 | tr -dc 'a-z0-9' | head -c 3000 | fold -w 60 | paste -sd/)"   # incompressible: the index limit is on the compressed key
c=$(code_of -X PUT "${WH[@]}" -H "$WJ" -d '{"k":"1"}' "$A/act/$wh")
[ "$c" = 400 ] && ok "W: a 3000-byte path is 400, not a 503 (HTTP $c)" || bad "W: 3000-byte PUT: HTTP $c (want 400)"
n=$(pg_sql "SELECT count(*) FROM object_attrs WHERE object_path IN ('$wl','$wh')")
[ "$n" = 0 ] && ok "W: no row was stored for an over-cap path" || bad "W: object_attrs holds '$n' row(s) for an over-cap path"
stop_hosts

# ============================================================================
# Phase X: a verb management write is decided against the STORED registration, not the node's cached
# one (restact#204; the create-only race is Phase D). The resync backstop is parked at an hour, so only the
# code under test can bring a node up to date. A change that reaches the store without a
# notification (as in the restact#580 Phase P) leaves B stale; the write that follows must still see the store.
say "Phase X: verb management writes on a stale node read the store (restact#204)"
if [ ! -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
  if [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "Phase X: JS runner not built but RESTACT_REQUIRE_JS=1"
  else echo "  (skip) JS runner not built: Phase X"; fi
else
  truncate_all
  start_two RESTACT_PG_RESYNC_INTERVAL_SECS=3600 || exit 2
  x_deploy() { # NODE TOKEN ROUTE BODY [curl args...] -> HTTP status
    local node="$1" tok="$2" route="$3" body="$4"; shift 4
    code_of -X POST -H "Authorization: Bearer $tok" -H 'Content-Type: text/javascript' --data-binary "$body" "$@" \
      "$node/act/modules?verb=$route&kind=function&lang=text/javascript&$WALL"
  }
  x_policy_code() { code_of -H "Authorization: Bearer $ALICE" "$1/act/$2/policy"; }
  x_policy_body() { curl -s -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$1/act/$2/policy"; }
  x_policy_lists_bob() { x_policy_body "$1" "$2" | grep -q 'sub:bob' && echo yes || echo no; }

  # X/hijack: bob's write grant is revoked in the store with no notification; B still lists it.
  hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){return "own:"+i;}' "$A/act/modules?verb=t204own:echo&kind=function&lang=text/javascript&$WALL"
  setup_ok "X/hijack setup: deploy t204own:echo on A" || true
  hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
    --data-binary '{"write":["owner","sub:bob"]}' "$A/act/t204own:echo/policy"
  setup_ok "X/hijack setup: grant bob write on A" || true
  if poll_eq yes x_policy_lists_bob "$B" t204own:echo; then
    ok "X/hijack: B serves the write grant for bob"
    before=$(pg_sql "SELECT record->>'owner' || ' ' || (record->>'sha256') || ' ' || coalesce(record->>'source_sha256','') FROM deployments WHERE route = 't204own:echo'")
    n=$(pg_sql "UPDATE deployments SET record = jsonb_set(record,'{write}','[\"owner\"]') WHERE route = 't204own:echo'")
    [ "$n" = "UPDATE 1" ] && ok "X/hijack: bob's grant revoked in the store ($n)" || bad "X/hijack: store edit did not hit one row: '$n'"
    # No notification was sent, so B has not applied it (this fails loudly if the edit starts to
    # notify, which would turn the case into a vacuous pass).
    sleep 1
    [ "$(x_policy_lists_bob "$B" t204own:echo)" = yes ] && ok "X/hijack: B still lists bob's grant" \
      || bad "X/hijack: B applied the unnotified revoke; the case proves nothing"
    c=$(x_deploy "$B" "$BOB" t204own:echo 'function invoke(i){return "bob";}')
    [ "$c" = 403 ] && ok "X/hijack: bob's deploy on stale B is refused ($c)" || bad "X/hijack: bob's deploy on B: HTTP $c (want 403)"
    after=$(pg_sql "SELECT record->>'owner' || ' ' || (record->>'sha256') || ' ' || coalesce(record->>'source_sha256','') FROM deployments WHERE route = 't204own:echo'")
    [ "$after" = "$before" ] && ok "X/hijack: the stored owner, code and source are unchanged ($after)" \
      || bad "X/hijack: the stored row changed: '$before' -> '$after'"
  else
    bad "X/hijack setup: B never served bob's grant (got '$POLL_GOT')"
  fi

  # X/resurrect: the row is deleted in the store with no notification; B still serves the verb.
  hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){return "gone:"+i;}' "$A/act/modules?verb=t204gone:echo&kind=function&lang=text/javascript&$WALL"
  setup_ok "X/resurrect setup: deploy t204gone:echo on A" || true
  if poll_eq 200 x_policy_code "$B" t204gone:echo; then
    ok "X/resurrect: B serves t204gone:echo"
    n=$(pg_sql "DELETE FROM deployments WHERE route = 't204gone:echo'")
    [ "$n" = "DELETE 1" ] && ok "X/resurrect: the row deleted in the store ($n)" || bad "X/resurrect: store delete did not hit one row: '$n'"
    sleep 1
    c=$(x_policy_code "$B" t204gone:echo)
    [ "$c" = 200 ] && ok "X/resurrect: B still serves the deleted verb ($c)" \
      || bad "X/resurrect: B applied the unnotified delete ($c); the case proves nothing"
    c=$(code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
      --data-binary '{"execute":"public"}' "$B/act/t204gone:echo/policy")
    [ "$c" = 404 ] && ok "X/resurrect: PUT policy on stale B is 404" || bad "X/resurrect: PUT policy on B: HTTP $c (want 404)"
    cnt=$(pg_sql "SELECT count(*) FROM deployments WHERE route = 't204gone:echo'")
    [ "$cnt" = 0 ] && ok "X/resurrect: the deleted verb stays deleted" || bad "X/resurrect: $cnt rows for t204gone:echo (want 0)"
  else
    bad "X/resurrect setup: B never served t204gone:echo (got '$POLL_GOT')"
  fi
  stop_hosts
fi

# ============================================================================
say "Phase Y: webhook replay is shared across nodes (ADR-0161 D21)"
if [ ! -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ]; then
  if [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then bad "Phase Y: JS runner not built but RESTACT_REQUIRE_JS=1"
  else echo "  (skip) JS runner not built: Phase Y"; fi
else
  truncate_all
  Y_KEY="pg-webhook-key-padding-to-32-bytes-or-more"
  Y_SEC="$RUN_DIR/y-sec"; mkdir -p "$Y_SEC"; chmod 700 "$Y_SEC"; printf '{}' > "$Y_SEC/secrets.json"; chmod 600 "$Y_SEC/secrets.json"
  # One secrets file for both nodes: each resolves the key from it.
  start_two RESTACT_SECRETS_URL="file:$Y_SEC/secrets.json" \
    RESTACT_WEBHOOK_VERIFICATION=on RESTACT_VERB_HTTP_HANDLERS=on || exit 2
  y_sig() { printf 'sha256=%s' "$(openssl dgst -sha256 -hmac "$Y_KEY" "$1" | sed 's/^.*= //')"; }
  # y_deliver NODE ROUTE BODYFILE -> sets YS (status), YH (lowercased headers), YB (body)
  y_deliver() {
    local out; out=$(curl -gs -m $REQ_MAX -D "$RUN_DIR/y.h" -w '\n%{http_code}' -X POST -H 'Content-Type: application/json' \
      -H "x-hub-signature-256: $(y_sig "$3")" --data-binary @"$3" "$1/act/$2")
    YS=${out##*$'\n'}; YB=${out%$'\n'*}; YH=$(tr '[:upper:]' '[:lower:]' < "$RUN_DIR/y.h" | tr -d '\r')
  }
  y_deploy() { # ROUTE SOURCE [extra query] -> HTTP status, on node A
    code_of -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$2" \
      "$A/act/modules?verb=$1:recv&kind=action&exec=public&http=true&verify=github&verify_secret=ws/1/$1&lang=text/javascript&runs_as=owner&wall_ms=30000${3:-}"
  }
  y_secret() { # NAME: the key, listed for NAME:recv owned by alice, written through node A -> the status
    code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
      --data-binary "{\"value\":\"$Y_KEY\",\"verifiers\":[{\"route\":\"$1:recv\",\"owner\":\"alice\"}]}" "$A/secrets/ws/1/$1"
  }
  y_has_verb() { code_of -H "Authorization: Bearer $ALICE" "$B/act/$1:recv/policy"; }
  Y_RUN='function handle(i){ var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return {status: 200, body: "ran:" + n}; }'
  Y_SLOW='function handle(i){ for (;;) { if (String(obj.getAt(obj.path(), "release")) === "1") break; } obj.set("n", "1"); return {status: 200, body: "ran:1"}; }'

  c=$(y_secret ydone); case "$c" in 2??) ok "Phase Y setup: key written ($c)";; *) bad "Phase Y setup: PUT key: HTTP $c";; esac
  c=$(y_deploy ydone "$Y_RUN"); [ "$c" = 201 ] && ok "Phase Y setup: verb deployed ($c)" || bad "Phase Y setup: deploy: HTTP $c"
  poll_eq 200 y_has_verb ydone && ok "Phase Y: node B holds the verb" || bad "Phase Y: node B never held the verb ($POLL_GOT)"
  printf '{"pg":"accepted","run":"%s"}' "$$" > "$RUN_DIR/y.done"
  y_deliver "$A" ydone:recv "$RUN_DIR/y.done"
  [ "$YS" = 200 ] && ok "Phase Y: a github delivery on node A runs ($YS)" || bad "Phase Y: delivery on A: HTTP $YS $YB"
  y_deliver "$B" ydone:recv "$RUN_DIR/y.done"
  [ "$YS" = 200 ] && ok "Phase Y: the same delivery on node B answers 200" || bad "Phase Y: the same delivery on B: HTTP $YS $YB"
  case "$YH" in *'restact-webhook-replay: 1'*) ok "Phase Y: ... as a replay (accepted on A, replayed on B)";; *) bad "Phase Y: node B ran a delivery node A accepted (no Restact-Webhook-Replay: 1 in: $YH / $YB)";; esac
  [ -z "$YB" ] && ok "Phase Y: ... with an empty body" || bad "Phase Y: the replay's body must be empty, got '$YB'"
  n=$(curl -sf -m $REQ_MAX -H "Authorization: Bearer $ALICE" "$A/act/ydone" | sed -n 's/.*"n":"\{0,1\}\([0-9][0-9]*\).*/\1/p')
  [ "$n" = 1 ] && ok "Phase Y: the verb ran once across both nodes" || bad "Phase Y: the verb ran '$n' times (want 1)"

  c=$(y_secret yflight); case "$c" in 2??) ;; *) bad "Phase Y setup: PUT key yflight: HTTP $c";; esac
  c=$(y_deploy yflight "$Y_SLOW" '&fuel=100000000000'); [ "$c" = 201 ] && ok "Phase Y setup: the slow verb deployed ($c)" || bad "Phase Y setup: deploy slow: HTTP $c"
  poll_eq 200 y_has_verb yflight || bad "Phase Y: node B never held the slow verb ($POLL_GOT)"
  code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data-binary '{"release":"0"}' "$A/act/yflight" >/dev/null
  printf '{"pg":"flight","run":"%s"}' "$$" > "$RUN_DIR/y.flight"
  ( y_deliver "$A" yflight:recv "$RUN_DIR/y.flight"; printf '%s' "$YS" > "$RUN_DIR/y.first" ) &
  yfp=$!
  sleep 3
  [ ! -s "$RUN_DIR/y.first" ] && ok "Phase Y: the first delivery is still running on A (the hold is real)" || bad "Phase Y: the first delivery had already answered $(cat "$RUN_DIR/y.first"); the 409 proves nothing"
  y_deliver "$B" yflight:recv "$RUN_DIR/y.flight"
  [ "$YS" = 409 ] && ok "Phase Y: the same delivery on node B while A runs it is 409 ($YS)" || bad "Phase Y: the in-flight delivery on B: HTTP $YS $YB (want 409)"
  case "$YB" in *'"restact_code":"request-in-flight"'*) ok "Phase Y: ... as request-in-flight";; *) bad "Phase Y: the in-flight delivery's code: $YB (want request-in-flight)";; esac
  printf '%s\n' "$YH" | tr -d '\r' | grep -qix 'retry-after: 1' && ok "Phase Y: ... with Retry-After: 1" || bad "Phase Y: no Retry-After: 1 in: $YH"
  code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data-binary '{"release":"1"}' "$A/act/yflight" >/dev/null
  wait "$yfp"
  [ "$(cat "$RUN_DIR/y.first")" = 200 ] && ok "Phase Y: the first delivery commits once released" || bad "Phase Y: the first delivery answered '$(cat "$RUN_DIR/y.first")'"
  stop_hosts
fi

# ============================================================================
say "Phase Z: two nodes race a PUT of a secret at one ETag (ADR-0087)"
truncate_all
Z_SEC="$RUN_DIR/z-sec"; mkdir -p "$Z_SEC"; chmod 700 "$Z_SEC"; printf '{}' > "$Z_SEC/secrets.json"; chmod 600 "$Z_SEC/secrets.json"
# Both nodes use one secrets file on this machine, which is what the start-up warning asks for.
start_two RESTACT_SECRETS_URL="file:$Z_SEC/secrets.json" || exit 2
z_put() { # OUT NODE NAME VALUE [curl args...] -> OUT.h the header fields, OUT.s the status
  local out="$1" node="$2" name="$3" value="$4"; shift 4
  curl -s -m $REQ_MAX -D "$out.h" -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
    "$@" --data-binary "{\"value\":\"$value\"}" "$node/secrets/ws/1/$name" > "$out.s"
}
z_etag() { tr -d '\r' < "$1.h" | sed -n 's/^[Ee][Tt][Aa][Gg]: *//p'; }
z_bad=
for z in 1 2 3 4 5 6 7 8 9 10; do
  z_put "$RUN_DIR/z.0" "$A" "race$z" "sk-test-race-$z-0"; e=$(z_etag "$RUN_DIR/z.0")
  if [ "$(cat "$RUN_DIR/z.0.s")" != 201 ] || [ -z "$e" ]; then z_bad="round $z setup: $(cat "$RUN_DIR/z.0.s"), ETag '$e'"; break; fi
  z_put "$RUN_DIR/z.a" "$A" "race$z" "sk-test-race-$z-a" -H "If-Match: $e" &
  z_a=$!
  z_put "$RUN_DIR/z.b" "$B" "race$z" "sk-test-race-$z-b" -H "If-Match: $e" &
  z_b=$!
  wait "$z_a" "$z_b"
  sa=$(cat "$RUN_DIR/z.a.s"); sb=$(cat "$RUN_DIR/z.b.s")
  case "$sa $sb" in
    "200 412") won=a; lost=b ;;
    "412 200") won=b; lost=a ;;
    *) z_bad="round $z: A $sa, B $sb (want one 200 and one 412)"; break ;;
  esac
  # The file may hold a value raw or as base64.
  z_holds() { grep -qF -e "$1" -e "$(printf '%s' "$1" | openssl base64 -A)" "$Z_SEC/secrets.json"; }
  z_holds "sk-test-race-$z-$won" || { z_bad="round $z: the winner's value is not in the secrets file"; break; }
  z_holds "sk-test-race-$z-$lost" && { z_bad="round $z: the refused value is in the secrets file"; break; }
  # The stored version is the winner's, read through the node that did not necessarily serve it.
  z_put "$RUN_DIR/z.c" "$B" "race$z" "sk-test-race-$z-c" -H "If-Match: $(z_etag "$RUN_DIR/z.$won")"
  [ "$(cat "$RUN_DIR/z.c.s")" = 200 ] || { z_bad="round $z: the winner's ETag no longer matches: $(cat "$RUN_DIR/z.c.s")"; break; }
done
[ -z "$z_bad" ] && ok "Phase Z: ten races, each one 200 and one 412, and only the winner's value and version stored" || bad "Phase Z: $z_bad"
stop_hosts

# ============================================================================
# The deploy path's compile charge is a database write here, and it must land without blocking a runtime worker.
say "Phase: the compile ceiling's charge rows against this database (compile-ceiling-test.sh)"
truncate_all
stop_hosts
if RESTACT_COMPILE_CEILING_PG_ONLY=1 RESTACT_TEST_PORT="$PORT_A" ./scripts/compile-ceiling-test.sh; then
  ok "compile-ceiling charge rows on PostgreSQL"
else
  bad "compile-ceiling charge rows on PostgreSQL (see its output above)"
fi

# ============================================================================
# Lent authority (restactd#2137): the grantee-replacement and delegated-write cells against this database, in both modes.
say "Phase: lent authority against this database (lent-authority-test.sh)"
truncate_all
stop_hosts
if RESTACT_LENT_PG_ONLY=1 RESTACT_REQUIRE_JS=1 RESTACT_DATABASE_URL="$RESTACT_DATABASE_URL" RESTACT_TEST_PORT="$PORT_A" ./scripts/lent-authority-test.sh; then
  ok "lent authority on PostgreSQL"
else
  bad "lent authority on PostgreSQL (see its output above)"
fi

# ============================================================================
# Refused subjects (ADR-0225): the cells the store takes part in, and two servers behind one command, in both modes.
say "Phase: refused subjects against this database (refuse-subject-test.sh)"
truncate_all
stop_hosts
if RESTACT_REFUSE_PG_ONLY=1 RESTACT_REQUIRE_JS=1 RESTACT_DATABASE_URL="$RESTACT_DATABASE_URL" RESTACT_TEST_PORT="$PORT_A" RESTACT_TEST_PORT_B="$PORT_B" ./scripts/refuse-subject-test.sh; then
  ok "refused subjects on PostgreSQL"
else
  bad "refused subjects on PostgreSQL (see its output above)"
fi

# ============================================================================
# A write of a property with a read list is an ordinary change event (ADR-0236): written on A, read on B, whose
# replay is a query of the shared event_log.
say "Phase: the change event of a property with a read list, live and replayed"
truncate_all
start_two || exit 2
SAM=$(mint sam); OPS=$(mint ops)
hw="$RUN_DIR/hw"; mkdir -p "$hw"
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/wasm' \
  --data-binary @examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm "$A/act/modules?verb=hwpeople/%7Bid%7D:card&kind=action&$WALL"
setup_ok "change-event phase setup: deploy hwpeople/{id}:card" || exit 2
hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"dataProperties":[{"name":"location","acl":{"read":["owner","sub:ops"]}}]}' "$A/act/hwpeople%2F%7Bid%7D:card/props"
setup_ok "change-event phase setup: declare location" || exit 2
hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"name":"Ann","location":"start","$policy":{"read":["public"],"write":["owner","sub:ops"]}}' "$A/act/hwpeople/ann"
setup_ok "change-event phase setup: create hwpeople/ann" || exit 2
hw_sees() { case "$(curl -gs -m $REQ_MAX -H "Authorization: Bearer $1" "$B/act/hwpeople/ann")" in *location*) echo yes;; *'"name"'*) echo no;; esac; }
poll_eq no hw_sees "$SAM"; hws=$POLL_GOT
[ "$hws" = no ] && [ "$(hw_sees "$OPS")" = yes ] && ok "control: on B ops reads location and sam does not" || bad "control: sam='$hws' ops='$(hw_sees "$OPS")' (want no, yes)"
hw_count() { grep -c '^event: onChange' "$1"; }
# The nth onChange frame of a stream, which also opens with the object's creation.
hw_frame() { awk -v RS= -v n="$2" '/event: onChange/ && ++i == n' "$1"; }
curl -gsN -m $STREAM_MAX -D "$hw/h" -o "$hw/live" -H "Authorization: Bearer $SAM" -H 'Accept: text/event-stream' "$B/act/hwpeople/ann" & hwl=$!
poll_eq 1 grep -c '^HTTP/[^ ]* 200' "$hw/h" || bad "sam's stream on B did not open"
code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -d '{"name":"Ann before"}' "$A/act/hwpeople/ann" >/dev/null
poll_eq 1 hw_count "$hw/live"
cur=$(hw_frame "$hw/live" 1 | sed -n 's/^id: *//p')
code_of -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -d '{"location":"Reykjavik-marker"}' "$A/act/hwpeople/ann" >/dev/null
poll_eq 2 hw_count "$hw/live"
# The marker write is ops', so its frame is not one the location write could have made.
code_of -X PUT -H "Authorization: Bearer $OPS" -H 'Content-Type: application/json' -d '{"name":"Ann after"}' "$A/act/hwpeople/ann" >/dev/null
hw_marked() { grep -q '^data: .*"subject":"ops"' "$1" && echo yes || echo no; }
poll_eq yes hw_marked "$hw/live"
[ "$(grep '^event: ' "$hw/live" | grep -vc onCreate)" = 3 ] && [ "$(hw_count "$hw/live")" = 3 ] \
  && hw_frame "$hw/live" 2 | grep -q '"subject":"alice"' && hw_frame "$hw/live" 3 | grep -q '"subject":"ops"' \
  && ok "the location write is one onChange on sam's stream on B" || bad "sam's stream on B: $(cat "$hw/live")"
hwd=$(hw_frame "$hw/live" 2 | sed -n 's/^data: *//p')
hwm=$(printf '%s' "$hwd" | python3 -c 'import json,sys; print(" ".join(sorted(json.load(sys.stdin))))' 2>/dev/null)
[ "$hwm" = '$publisher event object subject' ] && ok "the payload members are \$publisher, event, object and subject" || bad "payload: $hwd"
if [ ! -s "$hw/live" ]; then bad "the live stream holds nothing"
elif grep -qe location -e Reykjavik "$hw/live"; then bad "a frame shows the property"
else ok "no frame shows the property or its value"; fi
kill "$hwl" 2>/dev/null; wait "$hwl" 2>/dev/null
curl -gsN -m $STREAM_MAX -o "$hw/replay" -H "Authorization: Bearer $SAM" -H 'Accept: text/event-stream' -H "Last-Event-ID: ${cur:-0}" "$B/act/hwpeople/ann" & hwl=$!
poll_eq yes hw_marked "$hw/replay"
hwr=$(hw_frame "$hw/replay" 1)
[ -n "$cur" ] && [ -n "$hwd" ] && [ "$(hw_count "$hw/replay")" = 2 ] && [ "$hwr" = "$(hw_frame "$hw/live" 2)" ] \
  && ok "a replay from before the write holds the same frame, once" || bad "replay from '$cur': $(cat "$hw/replay")"
if [ ! -s "$hw/replay" ]; then bad "the replay holds nothing"
elif grep -qe location -e Reykjavik "$hw/replay"; then bad "the replay shows the property"
else ok "the replay shows neither the property nor its value"; fi
kill "$hwl" 2>/dev/null; wait "$hwl" 2>/dev/null
stop_hosts

# ============================================================================
# An operator's object write asks before it runs another's accessor (ADR-0031): alice deploys on A, B answers.
say "Phase: an operator's object write over another's accessor"
truncate_all
start_two RESTACT_ADMIN_REOWN=sub:op || exit 2
OPTOK=$(mint op)
hreq -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"k":"0","$policy":{"read":["public"],"write":["owner","sub:op"],"delete":["owner","sub:op"]}}' "$A/act/opw/1"
setup_ok "operator phase setup: alice creates opw/1" || exit 2
hreq -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/wasm' \
  --data-binary @examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm "$A/act/modules?verb=opw/1:delete&kind=action&$WALL"
setup_ok "operator phase setup: alice deploys opw/1:delete" || exit 2
poll_eq 200 code_of -H "Authorization: Bearer $ALICE" "$B/act/opw/1:delete/code" \
  || bad "operator phase setup: opw/1:delete did not reach B (last HTTP '$POLL_GOT')"
hreq -X DELETE -H "Authorization: Bearer $OPTOK" "$B/act/opw/1"
case "$HCODE $HBODY" in "403 "*opw/1:delete*) ok "operator DELETE over alice's :delete is refused and names it";; *) bad "operator DELETE: HTTP $HCODE $HBODY (want 403 naming opw/1:delete)";; esac
c=$(code_of -H "Authorization: Bearer $ALICE" "$A/act/opw/1")
[ "$c" = 200 ] && ok "the object stands" || bad "the refused DELETE: object read is $c (want 200)"
c=$(code_of -X DELETE -H "Authorization: Bearer $OPTOK" -H 'X-Restact-Operator-Exempt: skip-accessor' "$B/act/opw/1")
[ "$c" = 204 ] && ok "skip-accessor deletes the stored object" || bad "skip-accessor DELETE: HTTP $c (want 204)"
c=$(code_of -H "Authorization: Bearer $ALICE" "$A/act/opw/1")
[ "$c" = 404 ] && ok "the object is gone on A" || bad "after skip-accessor DELETE: object read is $c (want 404)"
stop_hosts

# ============================================================================
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
