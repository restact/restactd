#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The Idempotency-Key claim's fate for an HTTP verb (ADR-0161 D14, D21), end to end on a durable data
# directory, in-process and under RESTACT_ISOLATION=process.
#
#   (1) a client that disconnects mid-run and resends is refused 409 while the verb runs;
#   (2) after the commit a resend gets the stored response;
#   (3) an error result releases the claim, so the resend runs;
#   (4) a worker lost with no decodable reply (isolation only, SIGKILLed) is an unknown outcome: the key
#       stays accepted, so the resend answers 409 and does not run the verb a second time;
#   (5) a verb's own wall-limit stop near the worker deadline is an error return and releases the key.
# RESTACT_DATABASE_URL runs the same cells over PostgreSQL.
# The verb is examples/clock-probe-sdk's sleeper declared http=true, so the parked window is a fixed wall
# time. Each held cell asserts the 409 it depends on.
#   (6) the probe verb (examples/http-probe): a keyed 201 replays its stored status, header and body to the same
#       caller and runs no code again, another caller's use of the key is its own run, and a keyed 4xx is not
#       stored, so the resend runs. In-process and under isolation (the write-count cells of the in-crate suite,
#       wasm_exec/http_edge_tests.rs, only reach the in-process executor).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

CLOCK=examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm
HPROBE=examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm
B=localhost:$RESTACT_TEST_PORT
SECRET="edge-test-secret-$$-padding-to-32-bytes"
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init http-verb-edge; LOG="$RUN_DIR/host.log"
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"; PG_DB=; PG_N=0

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d: wanted $w, got $c"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() {
  local h p sig exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$1\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }

# The postgres:16 image's psql on the host network is the fallback for a runner with no psql on PATH.
pg_sql() {
  if command -v psql >/dev/null 2>&1; then
    psql "$PG_ADMIN_URL" -tAc "$1" 2>&1
  else
    docker run --rm --network host postgres:16@sha256:1beaa3084eee2676f20a9cd9928f0bf2c5bf674f8e49f81017912183d377c61c psql "$PG_ADMIN_URL" -tAc "$1" 2>&1
  fi
}
pg_fresh_db() {
  local base="${PG_ADMIN_URL%%\?*}" q=''
  [ "$base" != "$PG_ADMIN_URL" ] && q="?${PG_ADMIN_URL#*\?}"
  [ -n "$PG_DB" ] && pg_sql "DROP DATABASE IF EXISTS $PG_DB WITH (FORCE)" >/dev/null
  PG_N=$((PG_N+1)); PG_DB="ve$$_$PG_N"
  pg_sql "CREATE DATABASE $PG_DB" >/dev/null || return 1
  PG_URL="${base%/*}/$PG_DB$q"
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup()   { local rc=$?; stop_host; [ -n "$PG_DB" ] && pg_sql "DROP DATABASE IF EXISTS $PG_DB WITH (FORCE)" >/dev/null; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() { # start_host KEY=VAL...
  stop_host
  local store=()
  # Each start is a fresh PostgreSQL database; the keys a phase uses are its own.
  [ -n "$PG_ADMIN_URL" ] && { pg_fresh_db || { bad "could not create a database"; return 1; }; store=(RESTACT_DATABASE_URL="$PG_URL" RESTACT_PG_ALLOW_PLAINTEXT=1); }
  env "${store[@]}" RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit \
      RESTACT_WORKER_TIMEOUT_MS=60000 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

run() { # run <token> <key> <ms> -> body, newline, status
  curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $1" -H "Idempotency-Key: $2" --data-binary "sleep:$3" "$B/v1/ik:sleep"
}
status_of() { printf '%s' "${1##*$'\n'}"; }
body_of() { printf '%s' "${1%$'\n'*}"; }

matrix() { # matrix <label> <iso> [KEY=VAL...]
  local p="$1" iso="$2"; shift 2
  rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-http-verb-edge.XXXXXX")"
  start_host ${iso:+RESTACT_ISOLATION=process} "$@" || return 1
  local A; A="$(mint alice)"
  code "[$p] deploy the sleeper as an HTTP action" 201 -X POST -H "Authorization: Bearer $A" --data-binary @"$CLOCK" "$B/v1/modules?verb=ik:sleep&kind=action&exec=public&http=true&wall_ms=30000"
  code "[$p] deploy a short-walled copy" 201 -X POST -H "Authorization: Bearer $A" --data-binary @"$CLOCK" "$B/v1/modules?verb=ik:short&kind=action&exec=public&http=true&wall_ms=300"

  say "[$p] a disconnect mid-run keeps the claim; the commit is then replayed"
  curl -gs -o /dev/null -m 0.4 -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: kd' --data-binary 'sleep:2000' "$B/v1/ik:sleep"
  local r i; r="$(run "$A" kd 10)"
  [ "$(status_of "$r")" = 409 ] && ok "[$p] a resend during the run -> 409" || bad "[$p] a resend during the run: wanted 409, got '$r'"
  for i in $(seq 1 100); do
    r="$(run "$A" kd 10)"
    [ "$(status_of "$r")" != 409 ] && break; sleep 0.2
  done
  [ "$(status_of "$r")" = 200 ] && [ "$(body_of "$r")" = slept:2000 ] && ok "[$p] the resend replays the stored response" || bad "[$p] wanted the stored slept:2000 (200), got '$r'"

  say "[$p] an error result releases the claim"
  r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: ke' --data-binary 'sleep:3000' "$B/v1/ik:short")"
  [ "$(status_of "$r")" -ge 400 ] && ok "[$p] control: the first run errors ($(status_of "$r"))" || bad "[$p] control: the first run should error, got '$r'"
  r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: ke' --data-binary 'sleep:10' "$B/v1/ik:short")"
  [ "$(status_of "$r")" = 200 ] && [ "$(body_of "$r")" = slept:10 ] && ok "[$p] the resend ran" || bad "[$p] the resend of an errored key: wanted a run, got '$r'"

  say "[$p] the probe: a keyed 201 replays status, header and body; a keyed 4xx is not stored"
  local B2 ops hdrs; B2="$(mint bob)"
  code "[$p] deploy the probe as an HTTP action" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$HPROBE" "$B/v1/modules?verb=pk:act&kind=action&exec=public&http=true"
  ops='[{"op":"set","value":"v1"},{"op":"set-status","value":201},{"op":"set-header","name":"Content-Language","value":"fr"},{"op":"body","value":"first"}]'
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/json' -H 'Idempotency-Key: pk1' --data-binary "$ops" "$B/v1/pk:act")"
  { [ "$(status_of "$r")" = 201 ] && [ "$(body_of "$r")" = first ]; } && ok "[$p] the first keyed call ran (201)" || bad "[$p] the first keyed call: wanted 201 first, got '$r'"
  ops='[{"op":"set","value":"v2"},{"op":"set-status","value":200},{"op":"body","value":"second"}]'
  hdrs="$(curl -gs -D - -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/json' -H 'Idempotency-Key: pk1' --data-binary "$ops" "$B/v1/pk:act")"
  case "$hdrs" in HTTP/*" 201"*) ok "[$p] the replay answers the stored 201";; *) bad "[$p] the replay must answer 201: $hdrs";; esac
  case "$hdrs" in *[Cc]ontent-[Ll]anguage:\ fr*) ok "[$p] the replay carries the stored header";; *) bad "[$p] the replay lost Content-Language: fr: $hdrs";; esac
  case "$hdrs" in *first*) ok "[$p] the replay carries the stored body";; *) bad "[$p] the replay lost its body: $hdrs";; esac
  case "$hdrs" in *second*) bad "[$p] the replay ran the verb again: $hdrs";; *) ok "[$p] the replay ran no code";; esac
  r="$(curl -gs -H "Authorization: Bearer $A" "$B/v1/pk")"
  case "$r" in *v1*) ok "[$p] exactly the first write is stored";; *) bad "[$p] the stored value is not v1 (the replay ran, or the first write did not commit): $r";; esac
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $B2" -H 'Content-Type: application/json' -H 'Idempotency-Key: pk1' --data-binary '[{"op":"set-status","value":202},{"op":"body","value":"bobs"}]' "$B/v1/pk:act")"
  { [ "$(status_of "$r")" = 202 ] && [ "$(body_of "$r")" = bobs ]; } && ok "[$p] another caller's use of the key is its own run" || bad "[$p] bob's call must run (202 bobs), got '$r'"
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/json' -H 'Idempotency-Key: pk2' --data-binary '[{"op":"set-status","value":409},{"op":"body","value":"refused"}]' "$B/v1/pk:act")"
  { [ "$(status_of "$r")" = 409 ] && [ "$(body_of "$r")" = refused ]; } && ok "[$p] a keyed 409 answers the verb's own status and body" || bad "[$p] a keyed 409: wanted 409 refused, got '$r'"
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/json' -H 'Idempotency-Key: pk2' --data-binary '[{"op":"set-status","value":201},{"op":"body","value":"ran"}]' "$B/v1/pk:act")"
  { [ "$(status_of "$r")" = 201 ] && [ "$(body_of "$r")" = ran ]; } && ok "[$p] the 409 released the key, so the resend ran" || bad "[$p] a 4xx must not be replayed; wanted 201 ran, got '$r'"

  if [ -n "$iso" ]; then
    say "[$p] a worker lost with no reply leaves the key accepted (SIGKILL, so nothing decodable)"
    start_host RESTACT_ISOLATION=process "$@" || return 1
    code "[$p] deploy the sleeper again" 201 -X POST -H "Authorization: Bearer $A" --data-binary @"$CLOCK" "$B/v1/modules?verb=ik:sleep&kind=action&exec=public&http=true&wall_ms=30000"
    run "$A" kk 20000 >"$RUN_DIR/kk.out" 2>&1 &
    local rp=$! w=
    for i in $(seq 1 100); do w="$(pgrep -P "$HOST" | head -1)"; [ -n "$w" ] && break; sleep 0.1; done
    [ -n "$w" ] && ok "[$p] control: a worker is running the verb (pid $w)" || bad "[$p] control: no worker child of the host appeared"
    [ -n "$w" ] && kill -9 "$w"
    wait "$rp"
    r="$(cat "$RUN_DIR/kk.out")"
    [ "$(status_of "$r")" -ge 400 ] && ok "[$p] control: the killed run answered an error ($(status_of "$r"))" || bad "[$p] control: wanted an error from the killed run, got '$r'"
    r="$(run "$A" kk 10)"
    [ "$(status_of "$r")" = 409 ] && ok "[$p] the resend is refused, not run again (409)" || bad "[$p] the resend of a lost run: wanted 409, got '$r'"
    printf '%s' "$(body_of "$r")" | grep -q 'lost before it answered' && ok "[$p] the refusal says the first request was lost" || bad "[$p] the 409 does not name a lost request: '$r'"
    r="$(run "$A" kk2 10)"
    [ "$(status_of "$r")" = 200 ] && ok "[$p] control: a new key runs" || bad "[$p] control: a new key should run, got '$r'"

    say "[$p] a wall-limit stop near the worker deadline releases the key, as in-process does"
    start_host RESTACT_ISOLATION=process RESTACT_WORKER_TIMEOUT_MS=3000 "$@" || return 1
    code "[$p] deploy a near-deadline copy" 201 -X POST -H "Authorization: Bearer $A" --data-binary @"$CLOCK" "$B/v1/modules?verb=ik:near&kind=action&exec=public&http=true&wall_ms=2700"
    r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: kn' --data-binary 'sleep:20000' "$B/v1/ik:near")"
    { [ "$(status_of "$r")" -ge 400 ] && [ "$(status_of "$r")" != 409 ]; } && ok "[$p] control: the run stopped on its limit ($(status_of "$r"))" || bad "[$p] control: wanted a limit stop, got '$r'"
    r="$(curl -gs -m 20 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: kn' --data-binary 'sleep:10' "$B/v1/ik:near")"
    { [ "$(status_of "$r")" = 200 ] && [ "$(body_of "$r")" = slept:10 ]; } && ok "[$p] the resend ran: the stop released the key" || bad "[$p] a limit stop must release the key, got '$r'"
  fi
}

say "Build host + guests"
if [ -n "$PG_ADMIN_URL" ]; then
  command -v docker >/dev/null 2>&1 || command -v psql >/dev/null 2>&1 || { echo "RESTACT_DATABASE_URL is set but neither psql nor docker is available"; exit 2; }
  cargo build -p restactd --features postgres >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
else
  cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
fi
build_guest sdk clock-probe-sdk || { echo "clock-probe-sdk build failed"; exit 2; }
build_guest component http-probe || { echo "http-probe build failed"; exit 2; }

matrix in-proc ""
matrix iso 1

echo; echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
