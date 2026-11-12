#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The Idempotency-Key claim's fate for an HTTP verb (ADR-0161 D14, D21), end to end on a durable data
# directory, in-process and under RESTACT_ISOLATION=process.
#
#   (1) a client that disconnects mid-run and resends is refused 409 while the verb runs;
#   (2) after the commit a resend gets the stored response,;
#   (3) an error result releases the claim, so the resend runs;
#   (4) a worker killed at its deadline (isolation only) is an unknown outcome: the key stays
#       accepted, so the resend does not run the verb a second time.
# The verb is examples/clock-probe-sdk's sleeper declared http=true, so the parked window is a fixed wall
# time. Each held cell asserts the 409 it depends on. The write-count and status cells need the probe,
# which deploy refuses until the request/response imports are allowed: they are in-crate
# (wasm_exec/http_edge_tests.rs).
#
# PAUSED until the isolation carry lands: an isolated worker answers 200 with no header fields, so the
# status and header cells (an action's 201 with Location, a stored non-200 replay) run in-process only.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

CLOCK=examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm
B=localhost:$RESTACT_TEST_PORT
SECRET="edge-test-secret-$$-padding-to-32-bytes"
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init http-verb-edge; LOG="$RUN_DIR/host.log"
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
paused() { printf '  \033[33mPAUSED\033[0m %s\n' "$*"; }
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

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() { # start_host KEY=VAL...
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit \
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

  if [ -n "$iso" ]; then
    say "[$p] a worker killed at its deadline is an unknown outcome: the key stays accepted"
    start_host RESTACT_ISOLATION=process RESTACT_WORKER_TIMEOUT_MS=1500 "$@" || return 1
    r="$(run "$A" kk 9000)"
    [ "$(status_of "$r")" -ge 400 ] && ok "[$p] control: the run was killed at the deadline ($(status_of "$r"))" || bad "[$p] control: wanted the deadline kill, got '$r'"
    r="$(run "$A" kk 10)"
    [ "$(status_of "$r")" -ge 400 ] && ok "[$p] the resend did not run the verb again ($(status_of "$r"))" || bad "[$p] the resend ran after an unknown outcome: '$r'"
    paused "[$p] an action's 201 with Location, and a stored non-200 replay, need the isolation carry"
  fi
}

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest sdk clock-probe-sdk || { echo "clock-probe-sdk build failed"; exit 2; }

matrix in-proc ""
matrix iso 1
say "PostgreSQL leg: not wired in this script (RESTACT_DATABASE_URL ${PG_ADMIN_URL:+set}${PG_ADMIN_URL:-unset})"

echo; echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
