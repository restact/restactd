#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# The release gate (ADR-0161 D2) in real binaries. A release build, one without debug_assertions,
# refuses to start when an unfinished token's switch is on; a debug build honours the switch, which
# is how the black-box suites stage the feature.
#
# Cells:
#   (1) the debug host boots with each unfinished switch on (the control: the refusal below is the
#       build profile's, not a bad variable);
#   (2) the release host refuses a switch that is on while its readiness constant is false, with the
#       exact `fatal:` line, exit 1, and never listens; once a constant is true the release host boots
#       with that switch on instead;
#   (3) the release host boots with each switch off or unset, and `=off` is not refused;
#   (4) a bad value still names its variable (the refusal is not the gate's).
# RESTACT_RELEASE_BIN points at an already built release restactd (CI's built artifacts); unset, the
# suite builds `cargo build --release -p restactd` itself. A cell reads the line it expects from
# the process's stderr, so a rename of the gate's text breaks it loudly.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

PORT=$RESTACT_TEST_PORT
B=localhost:$PORT
PASS=0; FAIL=0; HOST=; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-release-gate.XXXXXX")"
LOG="$DATA/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port "$PORT"; }
cleanup()   { stop_host; rm -rf "$DATA"; }
trap cleanup EXIT

if ! command -v timeout >/dev/null 2>&1; then echo "FAIL: timeout(1) is needed"; exit 1; fi

say "building the debug and the release host"
cargo build -q -p restactd >"$DATA/build-debug.log" 2>&1 || { echo "FAIL: debug build (see $DATA/build-debug.log)"; tail -20 "$DATA/build-debug.log"; exit 1; }
DEBUG_BIN=./target/debug/restactd
if [ -n "${RESTACT_RELEASE_BIN:-}" ]; then
  REL_BIN="$RESTACT_RELEASE_BIN"
else
  cargo build -q --release -p restactd >"$DATA/build-release.log" 2>&1 || { echo "FAIL: release build (see $DATA/build-release.log)"; tail -20 "$DATA/build-release.log"; exit 1; }
  REL_BIN=./target/release/restactd
fi
[ -x "$REL_BIN" ] || { echo "FAIL: no release binary at $REL_BIN"; exit 1; }

# run_to_exit BIN VAR=VAL... : run the host with the variables, wait up to 20 s, print its output;
# sets RC (124 = still running at the deadline, i.e. it booted).
run_to_exit() {
  local bin="$1"; shift
  test_host_kill_port "$PORT"
  OUT="$(env RESTACT_DATA_DIR="$DATA/d" "$@" timeout 20 "$bin" 2>&1 </dev/null)"; RC=$?
  test_host_kill_port "$PORT"
}
fresh() { rm -rf "$DATA/d"; mkdir -p "$DATA/d"; }

HANDLERS_FATAL='fatal: RESTACT_VERB_HTTP_HANDLERS=on, but'
WEBHOOK_FATAL='fatal: RESTACT_WEBHOOK_VERIFICATION=on, but webhook verification is not finished in this release; unset the variable or set it to off'

say "(1) the debug host honours each unfinished switch"
for v in RESTACT_VERB_HTTP_HANDLERS RESTACT_WEBHOOK_VERIFICATION; do
  fresh
  stop_host
  env RESTACT_DATA_DIR="$DATA/d" "$v=on" "$DEBUG_BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  if curl -sf "$B/healthz" >/dev/null 2>&1; then ok "debug build boots with $v=on"; else bad "debug build did not boot with $v=on ($(grep -c . "$LOG") log lines)"; fi
  grep -q 'fatal:' "$LOG" && bad "debug build refused $v=on: $(grep 'fatal:' "$LOG" | head -1)"
  stop_host
done

say "(2) the release host refuses each unfinished switch"
# A token's refusal exists only while its readiness constant is false; a finished one boots with its switch on.
ready_of() { grep -E "const[[:space:]]+$1[[:space:]]*:[[:space:]]*bool" "$ROOT/host/src/http_verb/mod.rs" | grep -oE '(true|false)' | head -1; }
HANDLERS_READY="$(ready_of VERB_HTTP_HANDLER_READY)"
case "$HANDLERS_READY" in true|false) ;; *) bad "cannot read VERB_HTTP_HANDLER_READY from host/src/http_verb/mod.rs" ;; esac
if [ "$HANDLERS_READY" = true ]; then
  for form in on 1 true yes On; do
    fresh; stop_host
    env RESTACT_DATA_DIR="$DATA/d" "RESTACT_VERB_HTTP_HANDLERS=$form" "$REL_BIN" >"$LOG" 2>&1 &
    HOST=$!
    for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
    curl -sf "$B/healthz" >/dev/null 2>&1 && ok "release boots with RESTACT_VERB_HTTP_HANDLERS=$form" || bad "release did not boot with RESTACT_VERB_HTTP_HANDLERS=$form: $(tail -2 "$LOG")"
    grep -q 'fatal:' "$LOG" && bad "unexpected fatal with RESTACT_VERB_HTTP_HANDLERS=$form: $(grep 'fatal:' "$LOG" | head -1)"
    stop_host
  done
else
fresh; run_to_exit "$REL_BIN" RESTACT_VERB_HTTP_HANDLERS=on
if [ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -qF "$HANDLERS_FATAL"; then ok "release refuses RESTACT_VERB_HTTP_HANDLERS=on, exit 1, fatal line"
else bad "RESTACT_VERB_HTTP_HANDLERS=on: wanted exit 1 and '$HANDLERS_FATAL...'; rc=$RC out: $(printf '%s' "$OUT" | tail -3)"; fi
printf '%s\n' "$OUT" | grep -F 'fatal:' | grep -qF 'not finished in this release; unset the variable or set it to off' \
  && ok "the handlers line says what to do" || bad "the handlers line lacks the remedy: $(printf '%s' "$OUT" | grep 'fatal:' | head -1)"
for form in 1 true yes On; do
  fresh; run_to_exit "$REL_BIN" "RESTACT_VERB_HTTP_HANDLERS=$form"
  [ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -qF "$HANDLERS_FATAL" && ok "release refuses RESTACT_VERB_HTTP_HANDLERS=$form" || bad "RESTACT_VERB_HTTP_HANDLERS=$form was not refused: rc=$RC"
done
# It never listens: nothing answers after the refusal.
curl -sf "$B/healthz" >/dev/null 2>&1 && bad "a host answers on :$PORT after the refusal" || ok "nothing listens after the refusal"
fi

# The webhook token's refusal exists only while its readiness constant is false.
WEBHOOK_READY="$(grep -E 'const[[:space:]]+WEBHOOK_VERIFICATION_READY[[:space:]]*:[[:space:]]*bool' "$ROOT/host/src/http_verb/mod.rs" | grep -oE '(true|false)' | head -1)"
case "$WEBHOOK_READY" in true|false) ;; *) bad "cannot read WEBHOOK_VERIFICATION_READY from host/src/http_verb/mod.rs" ;; esac
if [ "$WEBHOOK_READY" = true ]; then
  fresh; stop_host
  env RESTACT_DATA_DIR="$DATA/d" RESTACT_WEBHOOK_VERIFICATION=on "$REL_BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 && ok "release boots with RESTACT_WEBHOOK_VERIFICATION=on" || bad "release did not boot with RESTACT_WEBHOOK_VERIFICATION=on: $(tail -2 "$LOG")"
  grep -q 'fatal:' "$LOG" && bad "unexpected fatal with the webhook switch on: $(grep 'fatal:' "$LOG" | head -1)"
  stop_host
else
fresh; run_to_exit "$REL_BIN" RESTACT_WEBHOOK_VERIFICATION=on
if [ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -qF "$WEBHOOK_FATAL"; then ok "release refuses RESTACT_WEBHOOK_VERIFICATION=on with the exact line, exit 1"
else bad "RESTACT_WEBHOOK_VERIFICATION=on: wanted exit 1 and the exact line; rc=$RC out: $(printf '%s' "$OUT" | tail -3)"; fi

# The webhook switch is refused on its own, even when the first one is off or on.
fresh; run_to_exit "$REL_BIN" RESTACT_VERB_HTTP_HANDLERS=off RESTACT_WEBHOOK_VERIFICATION=on
[ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -qF "$WEBHOOK_FATAL" && ok "webhook on with handlers off is refused too" || bad "webhook on, handlers off: rc=$RC: $(printf '%s' "$OUT" | tail -2)"
fi

say "(3) the release host boots with each switch off or unset"
for envs in "" "RESTACT_VERB_HTTP_HANDLERS=off" "RESTACT_WEBHOOK_VERIFICATION=off" "RESTACT_VERB_HTTP_HANDLERS=0 RESTACT_WEBHOOK_VERIFICATION=0"; do
  fresh; stop_host
  # shellcheck disable=SC2086  # envs is a list of VAR=VAL words
  env RESTACT_DATA_DIR="$DATA/d" $envs "$REL_BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 && ok "release boots with [${envs:-nothing set}]" || bad "release did not boot with [${envs:-nothing set}]: $(tail -2 "$LOG")"
  grep -q 'fatal:' "$LOG" && bad "unexpected fatal with [${envs:-nothing set}]: $(grep 'fatal:' "$LOG" | head -1)"
  stop_host
done

say "(4) a bad value is refused for being bad, naming its variable"
fresh; run_to_exit "$REL_BIN" RESTACT_VERB_HTTP_HANDLERS=maybe
[ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -q 'RESTACT_VERB_HTTP_HANDLERS' && ! printf '%s\n' "$OUT" | grep -qF 'not finished in this release' \
  && ok "RESTACT_VERB_HTTP_HANDLERS=maybe: refused as a bad boolean, not as unfinished" || bad "bad boolean: rc=$RC: $(printf '%s' "$OUT" | tail -2)"

echo; echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
