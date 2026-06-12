#!/usr/bin/env bash
# Atomic-invocation consistency (ADR-0013 level / ADR-0046, opt-in via
# RESTACT_CONSISTENCY=atomic-invocation): ALL the data one verb invocation
# mutates — its bound object's buffered writes AND its foreign `set-at` targets
# (buffered in this mode instead of committing mid-invocation) — commits on
# normal return and is DISCARDED in full on a trap.
#
# Starts its own host and asserts:
#   (1) the default host advertises `conditional` (no behavior change);
#   (2) under RESTACT_CONSISTENCY=atomic-invocation discovery advertises it;
#   (3) a trapping invocation discards its WHOLE write set (bound + foreign) —
#       neither object is created/half-written;
#   (4) a successful invocation commits the whole set, with in-flight
#       read-your-writes on the buffered foreign path;
#   (5) the same matrix under process isolation (the env reaches the worker).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(ls -d "$HOME"/.rustup/toolchains/stable-*/bin 2>/dev/null | head -1)"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:8080
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-atomic.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-atomic.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restact-host >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# The "trade": a bound write + a foreign set-at, then an optional abort.
TRADE='function invoke(i){ obj.set("gold","10"); obj.setAt("vault/1","holder","alice"); if(String(i)==="boom") throw new Error("abort"); return obj.getAt("vault/1","holder")||"none"; }'

# matrix <label> — the discard-on-trap / commit-on-success assertions.
matrix() {
  local p="$1"
  code "[$p] deploy bank:trade" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$TRADE" "$B/v1/modules?verb=bank:trade&kind=action&lang=text/javascript"
  # Trap → the whole write set is discarded: neither object exists.
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary 'boom' "$B/v1/bank:trade")"
  [ "$c" != "200" ] && ok "[$p] trapping invocation surfaces an error (HTTP $c)" || bad "[$p] trap must not return 200"
  code "[$p] bound write discarded with the trap (404)"   404 "$B/v1/bank"
  code "[$p] foreign write discarded with the trap (404)" 404 "$B/v1/vault/1"
  # Success → the whole set commits; the return value proves read-your-writes
  # on the buffered foreign path.
  body "[$p] success returns the buffered foreign read" "alice" -X POST --data-binary 'ok' "$B/v1/bank:trade"
  body "[$p] bound write committed"   '"gold":"10"'      "$B/v1/bank"
  body "[$p] foreign write committed" '"holder":"alice"' "$B/v1/vault/1"
}

say "Build host"
cargo build -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "Default host advertises conditional (no behavior change)"
start_host || exit 1
body "discovery advertises conditional" '"consistency":"conditional"' "$B/.well-known/restact"

say "Atomic-invocation, in-process backend"
start_host RESTACT_CONSISTENCY=atomic-invocation || exit 1
body "discovery advertises atomic-invocation" '"consistency":"atomic-invocation"' "$B/.well-known/restact"
matrix "inproc"

say "Atomic-invocation under process isolation (the env reaches the worker)"
start_host RESTACT_CONSISTENCY=atomic-invocation RESTACT_ISOLATION=process || exit 1
matrix "isolation"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
