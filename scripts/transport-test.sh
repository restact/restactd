#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Host allowlist + cross-origin checks + non-loopback bind interlock (ADR-0117;
# restact#324 DNS rebinding, restact#215 part b CSRF).
#
# Asserts, on BOTH executor backends (in-process and RESTACT_ISOLATION=process):
#   (1) a forged Host is refused (403 forbidden); /healthz is exempt; 127.0.0.1 is admitted;
#   (2) a cross-site unsafe request (text/plain POST) is refused and has no side effect,
#       while the same request marked same-origin works;
#   (3) /mcp refuses a forged Host and a foreign Origin, and answers a plain initialize;
#   (4) the #215(b) exploit: a cross-site unsafe request carrying the identity header a
#       cookie-session proxy would forward is refused, same-origin passes.
# Then the boot cells (one backend): a non-loopback bind without RESTACT_ALLOWED_HOSTS is
# fatal within 15 s and never listens, and so is one with the list but no authentication
# (restactd#998); with the list and a JWT secret it boots, and with the list and
# RESTACT_ALLOW_UNAUTHENTICATED_BIND it boots with a warning; a bad list entry is fatal;
# a lone `*` boots with a warning.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

PORT=$RESTACT_TEST_PORT
B=localhost:$PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-transport.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port "$PORT"; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-transport.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

JA='Content-Type: application/json'
MCP_INIT='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}'
mcp() { curl -gs -o /dev/null -w '%{http_code}' -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' --data "$MCP_INIT" "$@" "$B/mcp"; }
POKE='function invoke(i){ obj.setAt("witness/"+i, "saw", "1"); return "ok"; }'

csrf_matrix() {  # $1 label, $2... extra curl args (identity header etc.)
  local p="$1"; shift
  say "[$p] deploy a side-effecting action"
  code "[$p] deploy tx/{id}:poke" 201 "$@" -X POST -H 'Content-Type: text/javascript' --data-binary "$POKE" "$B/v1/modules?verb=tx/%7Bid%7D:poke&kind=action&lang=text/javascript&$WALL"
  say "[$p] cross-site unsafe request: refused, no side effect"
  code "[$p] cross-site text/plain POST -> 403" 403 "$@" -X POST -H 'Origin: http://evil.example' -H 'Sec-Fetch-Site: cross-site' -H 'Content-Type: text/plain' --data 'bad' "$B/v1/tx/a:poke"
  code "[$p] the refused POST left no witness" 404 "$@" "$B/v1/witness/bad"
  say "[$p] control: the same POST marked same-origin works"
  code "[$p] same-origin POST -> 200" 200 "$@" -X POST -H 'Origin: http://localhost' -H 'Sec-Fetch-Site: same-origin' -H 'Content-Type: text/plain' --data 'good' "$B/v1/tx/a:poke"
  code "[$p] the witness exists" 200 "$@" "$B/v1/witness/good"
}

matrix() {
  local p="$1"
  say "[$p] Host guard"
  code "[$p] forged Host -> 403" 403 -H 'Host: evil.example' "$B/v1"
  body "[$p] refusal is forbidden problem+json" '"restact_code":"forbidden"' -H 'Host: evil.example' "$B/v1"
  nbody "[$p] refusal does not echo the Host" 'evil.example' -H 'Host: evil.example' "$B/v1"
  code "[$p] /healthz exempt for a forged Host" 200 -H 'Host: evil.example' "$B/healthz"
  code "[$p] Host 127.0.0.1:1 admitted" 200 -H 'Host: 127.0.0.1:1' "$B/v1"
  csrf_matrix "$p"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "In-process backend"
start_host || exit 1
matrix inproc
stop_host

say "Process-isolation backend"
start_host RESTACT_ISOLATION=process || exit 1
matrix isolation
stop_host

for BE in inproc isolation; do
  say "[$BE] /mcp (RESTACT_MCP=1)"
  if [ "$BE" = isolation ]; then start_host RESTACT_MCP=1 RESTACT_ISOLATION=process || exit 1; else start_host RESTACT_MCP=1 || exit 1; fi
  [ "$(mcp -H 'Host: evil.example')" = 403 ] && ok "[$BE] /mcp forged Host -> 403" || bad "[$BE] /mcp forged Host not 403"
  [ "$(mcp -H 'Origin: http://evil.example')" = 403 ] && ok "[$BE] /mcp foreign Origin -> 403" || bad "[$BE] /mcp foreign Origin not 403"
  [ "$(mcp)" = 200 ] && ok "[$BE] /mcp plain initialize -> 200" || bad "[$BE] /mcp plain initialize not 200"
  stop_host

  say "[$BE] trusted identity header (the #215(b) cookie-session-proxy exploit)"
  if [ "$BE" = isolation ]; then start_host RESTACT_TRUSTED_IDENTITY_HEADER=X-User RESTACT_ISOLATION=process || exit 1; else start_host RESTACT_TRUSTED_IDENTITY_HEADER=X-User || exit 1; fi
  csrf_matrix "$BE+X-User" -H 'X-User: alice'
  stop_host
done

# ---- boot cells ---------------------------------------------------------------------------------
boot_fail() {  # $1 desc, $2 stderr needle, env assignments...
  local d="$1" needle="$2"; shift 2
  local out; out="$(mktemp "${TMPDIR:-/tmp}/restact-transport-boot.XXXXXX")"
  env -u RESTACT_ALLOWED_HOSTS -u RESTACT_CORS_ALLOW_ORIGIN -u RESTACT_JWT_SECRET -u RESTACT_OIDC_ISSUER \
    -u RESTACT_TRUSTED_IDENTITY_HEADER -u RESTACT_ALLOW_UNAUTHENTICATED_BIND RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$out" 2>&1 &
  local pid=$! t=0 listened=
  while kill -0 "$pid" 2>/dev/null && [ "$t" -lt 150 ]; do
    [ -n "$(test_host_listeners "$PORT")" ] && listened=1
    sleep 0.1; t=$((t+1))
  done
  if kill -0 "$pid" 2>/dev/null; then kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; test_host_kill_port "$PORT"; bad "$d — still running after 15 s"; rm -f "$out"; return; fi
  wait "$pid"; local rc=$?
  [ "$rc" != 0 ] && ok "$d — exited $rc" || bad "$d — exited 0"
  grep -q -- "$needle" "$out" && ok "$d — stderr names $needle" || bad "$d — stderr lacks $needle: $(tail -3 "$out")"
  [ -z "$listened" ] && ok "$d — never listened" || bad "$d — listened on :$PORT"
  rm -f "$out"
}

say "Boot cells"
boot_fail "non-loopback bind without RESTACT_ALLOWED_HOSTS" RESTACT_ALLOWED_HOSTS RESTACT_BIND=0.0.0.0:$PORT
boot_fail "non-loopback bind with no authentication" RESTACT_ALLOW_UNAUTHENTICATED_BIND RESTACT_BIND=0.0.0.0:$PORT RESTACT_ALLOWED_HOSTS=localhost
boot_fail "port in an allowlist entry" 'a.example:443' RESTACT_BIND=127.0.0.1:$PORT RESTACT_ALLOWED_HOSTS='a.example:443'

start_host RESTACT_BIND=0.0.0.0:$PORT RESTACT_ALLOWED_HOSTS=localhost RESTACT_JWT_SECRET=transport-test-secret-padding-to-32-bytes && {
  code "non-loopback bind with a list boots; localhost -> 200" 200 "$B/v1"
  code "...and another Host -> 403" 403 -H 'Host: other.example' "$B/v1"
}
stop_host

start_host RESTACT_BIND=0.0.0.0:$PORT RESTACT_ALLOWED_HOSTS=localhost RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 && {
  code "non-loopback bind with no authentication and the opt-out boots; localhost -> 200" 200 "$B/v1"
  grep -q 'RESTACT_ALLOW_UNAUTHENTICATED_BIND is set and no authentication is configured' "$LOG" \
    && ok "...and warns at boot" || bad "...and warns at boot: $(tail -3 "$LOG")"
}
stop_host

start_host RESTACT_ALLOWED_HOSTS='*' && {
  grep -q 'warning:.*\*\|warning:.*RESTACT_ALLOWED_HOSTS' "$LOG" && ok "RESTACT_ALLOWED_HOSTS=* warns at boot" || bad "no warning: line for * in $LOG"
  code "* admits a forged Host" 200 -H 'Host: evil.example' "$B/v1"
}
stop_host

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
