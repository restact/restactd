#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Lifecycle hooks (ADR-0035 + ADR-0039) — a data-plane mutation fires the bound
# object's onCreate/onChange/onDelete hook verb (an action, run under REGISTRANT
# authority — as the hook's owner, not the triggering caller; synchronous +
# best-effort).
#
# Starts its own host over a durable store and asserts:
#   (1) onCreate fires on first PUT, onChange on a re-PUT, onDelete on DELETE;
#   (2) a hook deployed as a function is refused at deploy (must be an action);
#   (3) a failing hook (object capability withheld) still keeps the mutation;
#   (4) discovery advertises the feature + the hook verb's role; and
#   (5) RESTACT_LIFECYCLE_HOOKS=off makes a deployed hook inert + omits the feature.
# Then it runs the firing matrix once more under process isolation (ADR-0019) for
# executor-backend parity. Builds + starts its own host.
#
# The example hook records each event payload on a SEPARATE `hooklog` object (via
# the object capability's set-at), so the firing is observable over plain REST.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
HOOK=examples/lifecycle-hook/target/wasm32-wasip1/release/lifecycle_hook.wasm
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-lifecycle.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh data dir per start so the object index
# (and any hooklog) is clean.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-lifecycle.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

# deploy the three hooks on widget/{id} (all actions).
deploy_hooks() {
  local p="$1"
  code "[$p] deploy widget/{id}:onCreate" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=widget/%7Bid%7D:onCreate&kind=action&object=allow&$WALL"
  code "[$p] deploy widget/{id}:onChange" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=widget/%7Bid%7D:onChange&kind=action&object=allow&$WALL"
  code "[$p] deploy widget/{id}:onDelete" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=widget/%7Bid%7D:onDelete&kind=action&object=allow&$WALL"
}

# firing_checks <label> — onCreate/onChange/onDelete observable via the hooklog.
firing_checks() {
  local p="$1"
  deploy_hooks "$p"
  code "[$p] first PUT widget/1 -> 204"   204 -X PUT -H "$JA" -d '{"color":"red"}' "$B/v1/widget/1"
  body "[$p] onCreate fired"              "onCreate" -X GET "$B/v1/hooklog"
  body "[$p] onCreate carries path"       "widget/1" -X GET "$B/v1/hooklog"
  code "[$p] re-PUT widget/1 -> 204"      204 -X PUT -H "$JA" -d '{"color":"blue"}' "$B/v1/widget/1"
  body "[$p] onChange fired on re-PUT"    "onChange" -X GET "$B/v1/hooklog"
  code "[$p] DELETE widget/1 -> 204"      204 -X DELETE "$B/v1/widget/1"
  body "[$p] onDelete fired on delete"    "onDelete" -X GET "$B/v1/hooklog"
}

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }
( cd examples/lifecycle-hook && cargo component build --release >/dev/null 2>&1 ) || { echo "lifecycle-hook build failed"; exit 2; }

say "In-process backend: firing + deploy gate + best-effort + discovery"
start_host || exit 1
firing_checks "in-proc"

# Deploy-time kind gate: a hook deployed as a function is refused.
code "[gate] onChange as function -> 400" 400 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=widget:onChange&kind=function&$WALL"
body "[gate] error says must be an action" "must be an action" -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=widget:onChange&kind=function&$WALL"

# Best-effort: a hook whose object capability is withheld errors, but the PUT is
# kept (the hook's set-at to its log object is forbidden, so no log is written).
code "[besteffort] deploy flaky/{id}:onCreate (object=deny)" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=flaky/%7Bid%7D:onCreate&kind=action&object=deny&$WALL"
code "[besteffort] PUT flaky/1 still -> 204" 204 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/flaky/1"
body "[besteffort] mutation kept"            '"k"' -X GET "$B/v1/flaky/1"

# Discovery advertises the feature, the service flag, and the hook verb's role.
body "[disc] feature lifecycle-hooks"  '"lifecycle-hooks"' -X GET "$B/.well-known/restact"
body "[disc] service.lifecycleHooks"   '"lifecycleHooks":true' -X GET "$B/.well-known/restact"
body "[disc] hook verb role"           '"role":"lifecycle-hook"' -X GET "$B/.well-known/restact"

say "RESTACT_LIFECYCLE_HOOKS=off makes a deployed hook inert + omits the feature"
start_host RESTACT_LIFECYCLE_HOOKS=off || exit 1
code "[off] deploy widget/{id}:onCreate -> 201" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=widget/%7Bid%7D:onCreate&kind=action&object=allow&$WALL"
code "[off] PUT widget/1 -> 204"                204 -X PUT -H "$JA" -d '{"color":"red"}' "$B/v1/widget/1"
code "[off] hook inert: GET hooklog -> 404"     404 -X GET "$B/v1/hooklog"
# off disables AUTO-firing, NOT direct invocation: the hook is still a plain action.
code "[off] direct POST widget/1:onCreate -> 200" 200 -X POST --data-binary 'onCreate' "$B/v1/widget/1:onCreate"
body "[off] direct invocation wrote the log"      "onCreate" -X GET "$B/v1/hooklog"
nbody "[off] feature omitted"  "lifecycle-hooks" -X GET "$B/.well-known/restact"
body  "[off] service flag false" '"lifecycleHooks":false' -X GET "$B/.well-known/restact"

say "onDelete after a coupled-mode cascade: an {id} hook survives + fires (ADR-0030 × ADR-0035)"
# In a coupled binding mode, DELETE cascades the object's EXACT-path verbs + state.
# A hook bound to the {id} pattern (not the exact path) survives the cascade and
# still fires onDelete; an exactly-bound hook would have been removed first.
start_host RESTACT_OBJECT_BINDING=auto-create || exit 1
code "[cascade] deploy gear/{id}:onDelete (auto-creates gear)" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=gear/%7Bid%7D:onDelete&kind=action&object=allow&$WALL"
code "[cascade] deploy gear/5:probe exact (auto-creates gear/5)" 201 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=gear/5:probe&kind=action&$WALL"
code "[cascade] GET gear/5 -> 200 (materialized)" 200 -X GET "$B/v1/gear/5"
code "[cascade] DELETE gear/5 -> 204"             204 -X DELETE "$B/v1/gear/5"
code "[cascade] gear/5:probe cascade-deleted"     404 -X GET "$B/v1/gear/5:probe/code"
body "[cascade] {id} onDelete still fired"        "onDelete" -X GET "$B/v1/hooklog"

say "Parity: firing matrix under process isolation (ADR-0019)"
start_host RESTACT_ISOLATION=process || exit 1
grep -q 'per-request worker process' "$LOG" && ok "[iso] worker isolation enabled" || bad "[iso] isolation not enabled (see $LOG)"
firing_checks "iso"   # the hook invoke runs in a worker subprocess

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
