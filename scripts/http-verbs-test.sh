#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# HTTP-shaped verbs (ADR-0161) wired through serve(), in-process and under RESTACT_ISOLATION=process:
#   (1) a boot with RESTACT_TRUSTED_IDENTITY_HEADER and the same name in RESTACT_VERB_HTTP_REQUEST_HEADERS
#       is refused, and the refusal names the variable (a client could otherwise forge the identity);
#   (2) with the ceiling unset, a deploy declaring request_headers=x-remote-user (the trusted identity
#       header) answers 400 with the shared "not in this server's request-header allowlist" detail;
#   (3) controls: a header on the ceiling deploys (201), so the 400 is the ceiling's.
# The verbs are JavaScript, which deploys without the request/response imports deploy refuses until the
# handler token is advertised; the probe cells (status, Location, 4xx discard, event drop) run in-crate
# on both backends (wasm_exec/http_isolation_tests.rs).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init http-verbs; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
HANDLE='function handle(i){ return {status: 201, body: "ok"}; }'
DETAIL="not in this server's request-header allowlist"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

fresh_data() { [ -n "$DATA" ] && rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-http-verbs.XXXXXX")"; }

start_host() { # start_host KEY=VAL...
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=on RESTACT_OBJECT_BINDING=implicit RESTACT_TRUSTED_IDENTITY_HEADER=X-Remote-User "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

deploy() { # deploy <verb> <extra query> -> body, newline, status
  curl -gs -w '\n%{http_code}' -X POST -H 'X-Remote-User: alice' -H 'Content-Type: text/javascript' --data-binary "$HANDLE" \
    "$B/v1/modules?verb=$1&kind=action&lang=text/javascript&http=true&exec=public&wall_ms=30000$2"
}

matrix() { # matrix <label> [KEY=VAL...]
  local p="$1"; shift
  say "[$p] the identity header may not be on the ceiling"
  fresh_data
  local rc out
  out="$(env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS=on RESTACT_TRUSTED_IDENTITY_HEADER=X-Remote-User \
    RESTACT_VERB_HTTP_REQUEST_HEADERS=x-remote-user "$@" timeout 30 ./target/debug/restactd 2>&1 </dev/null)"; rc=$?
  [ "$rc" -ne 0 ] && [ "$rc" -ne 124 ] && ok "[$p] the boot is refused (exit $rc)" || bad "[$p] a boot naming the identity header on the ceiling must refuse, exit $rc: $out"
  case "$out" in *RESTACT_VERB_HTTP_REQUEST_HEADERS*) ok "[$p] the refusal names the variable";; *) bad "[$p] the refusal does not name RESTACT_VERB_HTTP_REQUEST_HEADERS: $out";; esac

  say "[$p] with the ceiling unset a verb may not declare the identity header"
  fresh_data
  start_host "$@" || return 1
  local r s
  r="$(deploy ok:plain '')"; s="${r##*$'\n'}"
  [ "$s" = 201 ] && ok "[$p] control: an HTTP script verb deploys ($s)" || bad "[$p] control: the script verb should deploy, got '$r'"
  r="$(deploy ok:hdr '&request_headers=x-remote-user')"; s="${r##*$'\n'}"
  [ "$s" = 400 ] && ok "[$p] request_headers=x-remote-user -> 400" || bad "[$p] request_headers=x-remote-user: wanted 400, got '$r'"
  case "$r" in *"$DETAIL"*) ok "[$p] the detail is the shared allowlist sentence";; *) bad "[$p] the 400 does not carry '$DETAIL': $r";; esac
  r="$(deploy ok:accept '&request_headers=accept')"; s="${r##*$'\n'}"
  [ "$s" = 201 ] && ok "[$p] control: a default-ceiling header deploys ($s)" || bad "[$p] control: request_headers=accept should deploy, got '$r'"
  stop_host
}

if [ ! -f "$JS_RUNNER" ]; then
  # RESTACT_REQUIRE_JS=1 (CI) turns a missing runner into a failure, not a skip.
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "FAIL: JS runner not built ($JS_RUNNER) but RESTACT_REQUIRE_JS=1: scripts/build-js-runner.sh" >&2; exit 1; fi
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0
fi
say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

matrix in-proc
matrix iso RESTACT_ISOLATION=process

echo; echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
