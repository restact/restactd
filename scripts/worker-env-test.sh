#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_seed_default; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# An isolation worker's environment is cleared and rebuilt from an allowlist.
# The parent holds secret-shaped canaries; the worker's own /proc/<pid>/environ, read while a
# verb runs in it, must carry none of them, and the settings a worker needs must still arrive.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-wenv.XXXXXX")"
run_dir_init worker-env
LOG="$RUN_DIR/host.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { local rc=$?; [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; rm -rf "$DATA" "$DATA.sec"; run_dir_finish "$rc"; }
trap cleanup EXIT

B=localhost:$RESTACT_TEST_PORT
SECRET="worker-env-secret-$$-padding-to-32-bytes"
b64() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
jwt() {
  local h p s
  h=$(printf '{"alg":"HS256","typ":"JWT"}' | b64)
  p=$(printf '{"sub":"%s","exp":%s}' "$1" "$(( $(date +%s) + 86400 ))" | b64)
  s=$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64)
  printf '%s.%s.%s' "$h" "$p" "$s"
}
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint a JWT"; exit 2; }
AH="Authorization: Bearer $(jwt alice)"
mkdir -p "$DATA.sec"; chmod 700 "$DATA.sec"; printf '{}' >"$DATA.sec/s.json"; chmod 600 "$DATA.sec/s.json"

say "Build host + demo guest"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }

say "Start a filesystem host with process isolation and a parent environment full of canaries"
# RESTACT_FUTURE_SECRET_TOKEN stands for any RESTACT_* name no allowlist entry names. The host runs with
# authentication, a secrets mount and egress, so their settings (RESTACT_JWT_SECRET, the RESTACT_OIDC_*
# set, RESTACT_SECRETS_URL, RESTACT_EGRESS_ALLOW) are real canaries. The settings from RUST_LOG down
# are ones a worker really reads, so a missing one means the allowlist dropped something it needs.
# RESTACT_PARENT_DUMPABLE=1 keeps the workers readable: a non-dumpable worker refuses its /proc/<pid>/environ to us.
AWS_SECRET_ACCESS_KEY=canary-aws FOO_TOKEN=canary-foo OIDC_CLIENT_SECRET=canary-oidc \
GITHUB_TOKEN=canary-gh SSH_AUTH_SOCK=/canary/agent.sock PGPASSWORD=canary-pg \
RESTACT_SECRETS_TOKEN_FILE=/canary/secrets-token RESTACT_FUTURE_SECRET_TOKEN=canary-future \
RESTACT_JWT_SECRET="$SECRET" RESTACT_OIDC_ISSUER=https://canary.example RESTACT_OIDC_AUDIENCE=canary-aud \
RESTACT_OIDC_JWKS_URL=http://127.0.0.1:1/canary-jwks \
RESTACT_SECRETS_URL="file:$DATA.sec/s.json" RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' \
RESTACT_EGRESS_ALLOW=example.com:443 RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' \
RUST_LOG=warn RUST_BACKTRACE=1 TZ=UTC RESTACT_CONSISTENCY=atomic-invocation RESTACT_MAX_BLOB_BYTES=1048576 \
RESTACT_GUEST_LOG_RATE_PER_SEC=21 RESTACT_MAX_VERB_MEMORY_MB=256 RESTACT_DEMO_NATIVE=1 \
RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_PARENT_DUMPABLE=1 \
  ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
grep -q 'per-request worker process' "$LOG" && ok "host enabled per-request worker isolation" || bad "isolation not enabled (see $LOG)"

say "A worker still serves with the rebuilt environment"
got="$(curl -gs -H "$AH" -X POST --data-binary 'echo hello' "$B/act/demo:run")"
case "$got" in *hello*) ok "demo:run echoes through a worker (got: $got)";; *) bad "worker invoke: got '$got'";; esac

say "Capture a live worker's environment (a verb that spins to its wall bound keeps it alive)"
# The default 200M fuel ends a spin in tens of milliseconds, before the capture below can read the worker, so the
# spin verb gets a fuel ceiling it cannot reach and a wall bound of its own, which outlasts the capture.
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
curl -gs -o /dev/null -H "$AH" -X PUT -H 'Content-Type: application/json' --data '{}' "$B/act/we"
dc="$(curl -gs -o "$RUN_DIR/deploy.out" -w '%{http_code}' -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=we:spin&kind=action&fuel=100000000000&wall_ms=8000")"
[ "$dc" = 201 ] && ok "deployed the spin verb (HTTP $dc)" || bad "deploy the spin verb: wanted 201, got $dc: $(cut -c1-300 "$RUN_DIR/deploy.out")"
ENVF="$RUN_DIR/worker.environ"; : >"$ENVF"
LOOPS=
for _ in 1 2 3; do
  curl -gs -o /dev/null -m 30 -H "$AH" -X POST --data-binary 'loop' "$B/act/we:spin" &
  LOOPS="$LOOPS $!"
done
for _ in $(seq 1 1000); do
  for pid in $(pgrep -P "$HOST" 2>/dev/null); do
    if tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null | grep -q '^RESTACT_WORKER='; then
      tr '\0' '\n' <"/proc/$pid/environ" >"$ENVF" 2>/dev/null
    fi
  done
  [ -s "$ENVF" ] && break
  sleep 0.01
done
# shellcheck disable=SC2086
kill $LOOPS 2>/dev/null
# shellcheck disable=SC2086
wait $LOOPS 2>/dev/null
[ -s "$ENVF" ] && ok "captured a worker's environment ($(wc -l <"$ENVF" | tr -d ' ') variables)" \
  || bad "no worker environment captured: the checks below would be vacuous"

if [ -s "$ENVF" ]; then
  say "No canary and no unlisted variable reaches the worker"
  for v in AWS_SECRET_ACCESS_KEY FOO_TOKEN OIDC_CLIENT_SECRET GITHUB_TOKEN SSH_AUTH_SOCK PGPASSWORD \
           RESTACT_SECRETS_TOKEN_FILE RESTACT_FUTURE_SECRET_TOKEN RESTACT_ISOLATION RESTACT_DATABASE_URL \
           RESTACT_JWT_SECRET RESTACT_OIDC_ISSUER RESTACT_OIDC_AUDIENCE RESTACT_OIDC_JWKS_URL RESTACT_SECRETS_URL RESTACT_SECRETS_MOUNT \
           RESTACT_EGRESS_ALLOW RESTACT_EGRESS_CONNECTOR_PREFIX RESTACT_PARENT_DUMPABLE; do
    grep -q "^$v=" "$ENVF" && bad "$v reached the worker" || ok "$v is absent from the worker"
  done
  # The exact set a worker may hold: the names the host's allowlist passes through when the parent holds them
  # (read from the source, so a variable the CI runner or a developer's shell happens to set, RUST_BACKTRACE
  # or SSL_CERT_FILE say, is not a stray), plus what the host hands over itself. Any other name is a stray.
  INHERITED="$(awk '/^const WORKER_INHERITED: /{f=1;next} f{print; if (/\];/) exit}' host/src/process_exec.rs \
    | sed -nE 's/^ *"([A-Z0-9_]+)"[],].*/\1/p' | paste -sd'|' -)"
  # RUST_LOG proves the parse found the list; a PostgreSQL-only name proves it stopped at its end (a parse that ran on
  # into WORKER_INHERITED_PG would widen the stray check without failing).
  case "|$INHERITED|" in
    *'|RESTACT_DATABASE_URL|'*) bad "the WORKER_INHERITED parse ran past the list into the PostgreSQL names"; INHERITED='-';;
    *'|RUST_LOG|'*) ok "read the host's inherited-name allowlist from its source";;
    *) bad "could not read WORKER_INHERITED from host/src/process_exec.rs: the stray check would be wrong"; INHERITED='-';; esac
  ALLOWED='RESTACT_WORKER|RESTACT_DATA_DIR|RESTACT_DELEGATION|RESTACT_ANCESTRY_GUARD|RESTACT_OBJECT_BINDING|RESTACT_QUOTA_OBJECTS|RESTACT_QUOTA_STORAGE_BYTES|RESTACT_WORKER_DUMPABLE'
  ALLOWED="$ALLOWED|RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES|RESTACT_WASI_MAX_HANDLES|RESTACT_WASI_MAX_POLL_LIST|RESTACT_WASI_MAX_RANDOM_BYTES"
  ALLOWED="$ALLOWED|RESTACT_WASI_MAX_STREAM_WRITE_BYTES|RESTACT_WASM_MAX_TABLE_ELEMENTS|TRACEPARENT|$INHERITED"
  stray="$(cut -d= -f1 "$ENVF" | grep -vE "^($ALLOWED)\$" | tr '\n' ' ')"
  [ -z "$stray" ] && ok "every variable is on the allowlist" || bad "variables outside the allowlist: $stray"

  say "What the worker needs arrives"
  for kv in "RESTACT_WORKER=1" "RESTACT_DATA_DIR=$DATA" RUST_LOG=warn RUST_BACKTRACE=1 TZ=UTC RESTACT_CONSISTENCY=atomic-invocation \
            RESTACT_MAX_BLOB_BYTES=1048576 RESTACT_GUEST_LOG_RATE_PER_SEC=21 RESTACT_MAX_VERB_MEMORY_MB=256 RESTACT_DEMO_NATIVE=1 RESTACT_WORKER_DUMPABLE=1; do
    grep -qx "$kv" "$ENVF" && ok "$kv reaches the worker" || bad "$kv did not reach the worker"
  done
  for k in RESTACT_DELEGATION RESTACT_ANCESTRY_GUARD RESTACT_OBJECT_BINDING RESTACT_QUOTA_OBJECTS RESTACT_QUOTA_STORAGE_BYTES; do
    grep -q "^$k=" "$ENVF" && ok "$k is handed over" || bad "$k is not handed over"
  done
fi

echo; echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
