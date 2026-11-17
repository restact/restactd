#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# restact#1512 B1: an isolation worker's environment is cleared and rebuilt from an allowlist.
# The parent holds secret-shaped canaries; the worker's own /proc/<pid>/environ, read while a
# verb runs in it, must carry none of them, and the settings a worker needs must still arrive.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-wenv.XXXXXX")"
run_dir_init worker-env
LOG="$RUN_DIR/host.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { local rc=$?; [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

B=localhost:$RESTACT_TEST_PORT

say "Build host + demo guest"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }

say "Start a filesystem host with process isolation and a parent environment full of canaries"
# RESTACT_FUTURE_SECRET_TOKEN stands for any RESTACT_* name no allowlist entry names; the next four
# are settings a worker really reads, so a missing one means the allowlist dropped something it needs.
# RESTACT_PARENT_DUMPABLE=1 keeps workers dumpable, so /proc/<pid>/environ stays readable to this capture.
AWS_SECRET_ACCESS_KEY=canary-aws FOO_TOKEN=canary-foo OIDC_CLIENT_SECRET=canary-oidc \
GITHUB_TOKEN=canary-gh SSH_AUTH_SOCK=/canary/agent.sock PGPASSWORD=canary-pg \
RESTACT_SECRETS_TOKEN_FILE=/canary/secrets-token RESTACT_FUTURE_SECRET_TOKEN=canary-future \
RUST_LOG=warn TZ=UTC RESTACT_CONSISTENCY=atomic-invocation RESTACT_MAX_BLOB_BYTES=1048576 \
RESTACT_GUEST_LOG_RATE_PER_SEC=21 RESTACT_MAX_VERB_MEMORY_MB=256 \
RESTACT_PARENT_DUMPABLE=1 \
RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
  ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
grep -q 'per-request worker process' "$LOG" && ok "host enabled per-request worker isolation" || bad "isolation not enabled (see $LOG)"

say "A worker still serves with the rebuilt environment"
got="$(curl -gs -X POST --data-binary 'echo hello' "$B/v1/demo:run")"
case "$got" in *hello*) ok "demo:run echoes through a worker (got: $got)";; *) bad "worker invoke: got '$got'";; esac

say "Capture a live worker's environment (a fuel-burning verb keeps it alive)"
ENVF="$RUN_DIR/worker.environ"; : >"$ENVF"
LOOPS=
for _ in 1 2 3 4 5 6; do
  curl -gs -o /dev/null -m 60 -X POST --data-binary 'loop' "$B/v1/demo:run" &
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
wait $LOOPS 2>/dev/null
[ -s "$ENVF" ] && ok "captured a worker's environment ($(wc -l <"$ENVF" | tr -d ' ') variables)" \
  || bad "no worker environment captured: the checks below would be vacuous"

if [ -s "$ENVF" ]; then
  say "No canary and no unlisted variable reaches the worker"
  for v in AWS_SECRET_ACCESS_KEY FOO_TOKEN OIDC_CLIENT_SECRET GITHUB_TOKEN SSH_AUTH_SOCK PGPASSWORD \
           RESTACT_SECRETS_TOKEN_FILE RESTACT_FUTURE_SECRET_TOKEN RESTACT_ISOLATION RESTACT_DATABASE_URL RESTACT_PARENT_DUMPABLE; do
    grep -q "^$v=" "$ENVF" && bad "$v reached the worker" || ok "$v is absent from the worker"
  done
  stray="$(cut -d= -f1 "$ENVF" | grep -vE '^(RESTACT_[A-Z0-9_]+|RUST_LOG|RUST_BACKTRACE|TZ|SSL_CERT_FILE|SSL_CERT_DIR|TRACEPARENT)$' | tr '\n' ' ')"
  [ -z "$stray" ] && ok "every variable is on the allowlist" || bad "variables outside the allowlist: $stray"

  say "What the worker needs arrives"
  for kv in "RESTACT_WORKER=1" "RESTACT_DATA_DIR=$DATA" RUST_LOG=warn TZ=UTC RESTACT_CONSISTENCY=atomic-invocation \
            RESTACT_MAX_BLOB_BYTES=1048576 RESTACT_GUEST_LOG_RATE_PER_SEC=21 RESTACT_MAX_VERB_MEMORY_MB=256; do
    grep -qx "$kv" "$ENVF" && ok "$kv reaches the worker" || bad "$kv did not reach the worker"
  done
  for k in RESTACT_DELEGATION RESTACT_ANCESTRY_GUARD RESTACT_QUOTA_OBJECTS RESTACT_QUOTA_STORAGE_BYTES; do
    grep -q "^$k=" "$ENVF" && ok "$k is handed over" || bad "$k is not handed over"
  done
fi

echo; echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
