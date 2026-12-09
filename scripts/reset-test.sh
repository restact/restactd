#!/usr/bin/env bash
# Operator clean-reset (ADR-0047): `POST /admin/reset` returns a running host to
# its post-bootstrap state — equivalent to a restart over a fresh data dir,
# without restarting the process.
#
# Starts its own host (RESTACT_TEST_PORT, default 8085, so a dev host on 8080 is undisturbed) over a
# durable store and asserts:
#   (1) OFF by default: the route 404s (OPTIONS too) and discovery omits the token;
#   (2) configured `public` on an open host: discovery advertises `admin-reset`,
#       and a reset wipes a deployed JS verb, its object data, the object listing,
#       and the SSE replay ring — while the BOOTSTRAPPED verbs come back;
#   (3) a second reset over the clean host is idempotent (200);
#   (4) the wipe hit the DISK: a restart over the same data dir shows none of the
#       pre-reset state;
#   (5) with HS256 auth + `role:admin`: anonymous -> 401 (M3), wrong role -> 403,
#       admin -> 200;
#   (6) the wipe matrix again under process isolation (ADR-0019) for
#       executor-backend parity;
#   (7) with RESTACT_MAX_WASM_INFLIGHT=0 the reset cannot quiesce: 503, nothing wiped, both backends.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-8085}"   # own default so a dev host on 8080 is undisturbed
. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above); RESTACT_TEST_PORT, port-scoped cleanup (restact#300)
. ./scripts/lib/run-dir.sh
test_host_preflight
B=127.0.0.1:$RESTACT_TEST_PORT
curl -sf "$B/healthz" >/dev/null 2>&1 && { echo "error: a host already answers on :$RESTACT_TEST_PORT; pick a free RESTACT_TEST_PORT" >&2; exit 2; }
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
JS='Content-Type: text/javascript'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init reset; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
# bodyeq DESC WANT curl-args... — HTTP 2xx AND the body is exactly WANT (no substring match).
bodyeq() { local d="$1" w="$2"; shift 2; local o c g; o="$(curl -gs -w $'\n%{http_code}' "$@")"; c="${o##*$'\n'}"; g="${o%$'\n'*}"
  case "$c" in 2??) [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted exactly '$w', got '$g'";; *) bad "$d — wanted 2xx, got HTTP $c: '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh data dir.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-reset.XXXXXX")"
  start_host_same "$@"
}
# start_host_same [env...] — restart over the CURRENT data dir (persistence).
start_host_same() {
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_BIND="$B" "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

[ -x target/debug/restactd ] || { echo "build first: cargo build -p restactd" >&2; exit 1; }
[ -f "$JS_RUNNER" ] || { echo "JS runner missing ($JS_RUNNER) — build it: scripts/build-js-runner.sh" >&2; exit 1; }

COUNTER='function invoke(i){ var n = parseInt(obj.get("n")||"0",10)+1; obj.set("n", String(n)); return String(n); }'

# The wipe matrix, parameterized by backend label. Assumes a host started with
# RESTACT_ADMIN_RESET=public and no auth.
wipe_matrix() {
  local label="$1"
  body "[$label] discovery advertises admin-reset" 'admin-reset' "$B/.well-known/restact"
  code "[$label] deploy a JS counter" 201 -X POST -H "$JS" --data-binary "$COUNTER" \
    "$B/v1/modules?verb=ctr/1:bump&kind=action&lang=text/javascript&$WALL"
  bodyeq "[$label] counter increments" '1' -X POST "$B/v1/ctr/1:bump"
  body "[$label] object data exists" '"n"' "$B/v1/ctr/1"
  body "[$label] object listed" 'ctr/1' "$B/v1"
  # The verb's first obj.set auto-published onCreate to the topic's replay ring.
  body "[$label] SSE replay ring holds the event" 'onCreate' \
    -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/v1/ctr/1"
  body "[$label] reset returns {\"reset\":true}" '"reset":true' -X POST "$B/admin/reset"
  code "[$label] the deployed verb is gone" 404 -X POST "$B/v1/ctr/1:bump"
  code "[$label] the object data is gone" 404 "$B/v1/ctr/1"
  nbody "[$label] the object listing is clean" 'ctr/1' "$B/v1"
  nbody "[$label] the SSE replay ring is empty" 'onCreate' \
    -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/v1/ctr/1"
  # Post-bootstrap baseline restored: the bootstrapped demo verb answers again.
  body "[$label] bootstrapped demo:run survives (reseeded)" '4' \
    -X POST --data-binary 'count w x y z' "$B/v1/demo:run"
  # The JS tier is re-registered by the reset's bootstrap: deploy and invoke a JS verb again.
  code "[$label] a JS verb deploys after the reset" 201 -X POST -H "$JS" --data-binary "$COUNTER" \
    "$B/v1/modules?verb=ctr/1:bump&kind=action&lang=text/javascript&$WALL"
  bodyeq "[$label] the post-reset JS verb runs" '1' -X POST "$B/v1/ctr/1:bump"
  body "[$label] a second reset is idempotent" '"reset":true' -X POST "$B/admin/reset"
}

say "(1) default OFF: 404 + undiscovered"
start_host || exit 1
nbody "discovery omits admin-reset when unconfigured" 'admin-reset' "$B/.well-known/restact"
code "POST /admin/reset is 404 when unconfigured" 404 -X POST "$B/admin/reset"
code "OPTIONS /admin/reset is 404 when unconfigured" 404 -X OPTIONS "$B/admin/reset"
code "GET /admin/reset is 404 when unconfigured (route not revealed)" 404 "$B/admin/reset"
code "PUT /admin/reset is 404 when unconfigured (route not revealed)" 404 -X PUT "$B/admin/reset"

say "(2)+(3) open host, public matcher: the wipe matrix (in-process backend)"
start_host RESTACT_ADMIN_RESET=public || exit 1
wipe_matrix "in-process"

say "(4) the wipe hit the disk: a restart over the same data dir is clean"
# Leave one fresh post-reset object, restart, and verify pre-reset state stayed gone.
code "post-reset write lands" 201 -X PUT -H "$JA" --data-binary '{"alive":"yes"}' "$B/v1/fresh/1"
start_host_same RESTACT_ADMIN_RESET=public || exit 1
code "the pre-reset object stays gone across restart" 404 "$B/v1/ctr/1"
body "the post-reset object survived the restart" '"alive"' "$B/v1/fresh/1"

say "(5) auth gating: 401 / 403 / 200"
if command -v openssl >/dev/null 2>&1; then
  SECRET="reset-test-secret-padding-to-32-bytes"
  b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  mint() {  # mint <sub> <roles-json-or-empty>
    local sub="$1" roles="${2:-}" exp h p sig
    exp=$(( $(date +%s) + 3600 ))
    h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
    if [ -n "$roles" ]; then
      p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp,\"roles\":$roles}" | b64url)
    else
      p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
    fi
    sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
    printf '%s.%s.%s' "$h" "$p" "$sig"
  }
  ADMIN="$(mint root '["admin"]')"; USER="$(mint alice)"
  start_host RESTACT_ADMIN_RESET=role:admin RESTACT_JWT_SECRET="$SECRET" || exit 1
  body "configured+auth host advertises admin-reset" 'admin-reset' "$B/.well-known/restact"
  code "anonymous reset is 401 (M3)" 401 -X POST "$B/admin/reset"
  code "a non-matching principal is 403" 403 -X POST -H "Authorization: Bearer $USER" "$B/admin/reset"
  body "role:admin resets (200)" '"reset":true' -X POST -H "Authorization: Bearer $ADMIN" "$B/admin/reset"
else
  echo "  (skip) auth section — openssl unavailable"
fi

say "(6) the wipe matrix under process isolation (ADR-0019)"
start_host RESTACT_ADMIN_RESET=public RESTACT_ISOLATION=process || exit 1
wipe_matrix "process"

# A reset that cannot quiesce changes nothing: with the wasm in-flight cap off it refuses 503 and the state stays.
refusal_cell() {
  local label="$1"
  code "[$label] cap 0: a JS verb deploys" 201 -X POST -H "$JS" --data-binary "$COUNTER" \
    "$B/v1/modules?verb=ctr/1:bump&kind=action&lang=text/javascript&$WALL"
  bodyeq "[$label] cap 0: the counter increments" '1' -X POST "$B/v1/ctr/1:bump"
  code "[$label] cap 0: the reset refuses 503" 503 -X POST "$B/admin/reset"
  body "[$label] cap 0: the refusal says it changed nothing" 'changed nothing' -X POST "$B/admin/reset"
  bodyeq "[$label] cap 0: the verb and its object survive" '2' -X POST "$B/v1/ctr/1:bump"
}

say "(7) the wasm in-flight cap off: the reset refuses 503 and changes nothing, both backends"
start_host RESTACT_ADMIN_RESET=public RESTACT_MAX_WASM_INFLIGHT=0 || exit 1
refusal_cell "in-process"
start_host RESTACT_ADMIN_RESET=public RESTACT_MAX_WASM_INFLIGHT=0 RESTACT_ISOLATION=process || exit 1
refusal_cell "process"

say "summary"
printf '  %d passed, %d failed\n' "$PASS" "$FAIL"
exit $(( FAIL > 0 ))
