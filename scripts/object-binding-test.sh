#!/usr/bin/env bash
# Object-binding modes (ADR-0030) — server-configurable verb↔object coupling.
#
# For each mode (implicit / auto-create / strict) this starts its own host over a
# durable store and asserts two things:
#   (1) the deploy-time gate + object DELETE behave per mode, and
#   (2) core functionality (deploy+invoke, data-plane CRUD incl. DELETE, and the
#       bootstrapped docs:renderHTML when built) still works in that mode.
# Then it runs the whole matrix once more under process isolation (ADR-0019) for
# executor-backend parity — the gate + cascade run parent-side, the invoke in a
# worker. Builds + starts its own host; skips renderHTML if the renderer is absent.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(ls -d "$HOME"/.rustup/toolchains/stable-*/bin 2>/dev/null | head -1)"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
RENDER=examples/render-html/target/wasm32-wasip1/release/render_html.wasm
B=localhost:8080
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-objbind.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
hdr()  { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@")"; case "$h" in *"$w"*) ok "$d";; *) bad "$d — wanted header *$w*";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

# start_host <mode> [extra KEY=VAL env...] — fresh data dir per start so the index
# is clean. Returns non-zero (and records a fail) if the host never answers.
start_host() {
  local mode="$1"; shift
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-objbind.XXXXXX")"
  env RESTACT_OBJECT_BINDING="$mode" RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
      RESTACT_RENDER_WASM="$RENDER" "$@" \
      ./target/debug/restact-host >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (mode=$mode; see $LOG)"; return 1
}

# gate_checks <mode> — the mode-specific deploy-gate + DELETE-cascade assertions.
gate_checks() {
  local m="$1"
  body "[$m] discovery advertises objectBinding=$m" "\"objectBinding\":\"$m\"" -X GET "$B/.well-known/restact"
  body "[$m] discovery advertises object-binding feature" '"object-binding"' -X GET "$B/.well-known/restact"
  case "$m" in
    implicit)
      code "[$m] deploy on missing object -> 201" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=zzz:yyy&kind=action"
      code "[$m] GET zzz -> 404 (no auto-create)" 404 -X GET "$B/v1/zzz"
      # Implicit DELETE removes data only — a verb on the object survives.
      code "[$m] PUT zzz data -> 204"             204 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/zzz"
      code "[$m] DELETE zzz -> 204"               204 -X DELETE "$B/v1/zzz"
      code "[$m] GET zzz -> 404 after delete"     404 -X GET "$B/v1/zzz"
      code "[$m] verb zzz:yyy survives delete"    200 -X GET "$B/v1/zzz:yyy/code"
      ;;
    auto-create)
      code "[$m] deploy on missing object -> 201" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=aaa:do&kind=action"
      code "[$m] GET aaa -> 200 (materialized)"   200 -X GET "$B/v1/aaa"
      body "[$m] aaa is listed in GET /v1"        '"aaa"' -X GET "$B/v1"
      # Coupled DELETE cascades to the bound verb.
      code "[$m] DELETE aaa -> 204"               204 -X DELETE "$B/v1/aaa"
      code "[$m] GET aaa -> 404 after delete"     404 -X GET "$B/v1/aaa"
      code "[$m] verb aaa:do cascade-deleted"     404 -X GET "$B/v1/aaa:do/code"
      ;;
    strict)
      code "[$m] deploy on missing object -> 409" 409 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=sss:do&kind=action"
      body "[$m] 409 carries object-binding code" "object-binding" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=sss:do&kind=action"
      code "[$m] create object first -> 204"      204 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/sss"
      code "[$m] deploy now succeeds -> 201"      201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=sss:do&kind=action"
      code "[$m] re-deploy still 201"             201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=sss:do&kind=action"
      code "[$m] second verb on same object 201"  201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=sss:two&kind=action"
      code "[$m] unbound verb is exempt -> 201"   201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=:bulk&kind=action"
      ;;
  esac
}

# core_smoke <mode> — mode-agnostic "the rest still works" checks. Pre-creates the
# verb's backing object so the deploy also passes under strict.
core_smoke() {
  local m="$1"
  code "[$m] create backing object"     204 -X PUT -H "$JA" -d '{"seed":"1"}' "$B/v1/core"
  code "[$m] deploy core:echo (action)" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=core:echo&kind=action"
  body "[$m] invoke core:echo"          "hi" -X POST --data-binary 'echo hi' "$B/v1/core:echo"
  code "[$m] data-plane PUT -> 204"     204 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/cobj"
  body "[$m] data-plane GET"            '"k"' -X GET "$B/v1/cobj"
  code "[$m] data-plane DELETE -> 204"  204 -X DELETE "$B/v1/cobj"
  code "[$m] GET deleted -> 404"        404 -X GET "$B/v1/cobj"
  if curl -gs "$B/.well-known/restact" | grep -q 'docs:renderHTML'; then
    hdr  "[$m] renderHTML is text/html" "text/html" -X GET "$B/v1/docs/architecture:renderHTML"
    body "[$m] renderHTML produces h1"  "<h1" -X GET "$B/v1/docs/architecture:renderHTML"
  else
    echo "  (skip) [$m] docs:renderHTML not bootstrapped (renderer/docs unavailable)"
  fi
}

say "Build host + guests"
cargo build -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }
( cd examples/render-html && cargo component build --release >/dev/null 2>&1 ) || echo "  (warn) render-html build failed — renderHTML checks will skip"

for mode in implicit auto-create strict; do
  say "Mode: $mode (in-process backend)"
  start_host "$mode" || continue
  gate_checks "$mode"
  core_smoke "$mode"
done

say "auto-create object minting is quota-bounded (SEC-3 / R-1)"
# Every deploy is metered against the per-tenant call quota (MOD-D1); a deploy that
# also MINTS a new object (auto-create) is no exception — it costs exactly one call
# (no double-charge for the mint), so objects can't be squatted unbounded even via
# valid components. QUOTA_CALLS=2 → 2 deploys, then 429.
start_host auto-create RESTACT_QUOTA_CALLS=2 || true
code "[quota] mint o1 (1st) -> 201" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=o1:v&kind=action"
code "[quota] mint o2 (2nd) -> 201" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=o2:v&kind=action"
code "[quota] mint o3 over quota -> 429" 429 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=o3:v&kind=action"
code "[quota] o3 object NOT minted -> 404" 404 -X GET "$B/v1/o3"
# Over quota, even a re-deploy onto an existing object is refused — MOD-D1 meters every
# deploy, not just object mints.
code "[quota] re-deploy over quota -> 429" 429 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=o1:v2&kind=action"

say "Parity: the same matrix under process isolation (ADR-0019)"
for mode in implicit auto-create strict; do
  say "Mode: $mode (process isolation)"
  start_host "$mode" RESTACT_ISOLATION=process || continue
  grep -q 'per-request worker process' "$LOG" && ok "[$mode/iso] worker isolation enabled" || bad "[$mode/iso] isolation not enabled (see $LOG)"
  gate_checks "$mode"
  core_smoke "$mode"   # the invoke here runs in a worker subprocess
done

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
