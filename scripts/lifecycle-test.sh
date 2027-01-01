#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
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
PROBE=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
SECRET="lifecycle-hs256-secret-0123456789abcdef-0123456789"
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init lifecycle; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh data dir per start so the object index
# (and any hooklog) is clean.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-lifecycle.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

# deploy the three hooks on widget/{id} (all actions).
deploy_hooks() {
  local p="$1"
  code "[$p] deploy widget/{id}:onCreate" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=widget/%7Bid%7D:onCreate&kind=action&object=allow&$WALL"
  code "[$p] deploy widget/{id}:onChange" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=widget/%7Bid%7D:onChange&kind=action&object=allow&$WALL"
  code "[$p] deploy widget/{id}:onDelete" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=widget/%7Bid%7D:onDelete&kind=action&object=allow&$WALL"
}

# firing_checks <label> — onCreate/onChange/onDelete observable via the hooklog.
firing_checks() {
  local p="$1"
  deploy_hooks "$p"
  code "[$p] first PUT widget/1 -> 201"   201 -X PUT -H "$JA" -d '{"color":"red"}' "$B/act/widget/1"
  body "[$p] onCreate fired"              "onCreate" -X GET "$B/act/hooklog"
  body "[$p] onCreate carries path"       "widget/1" -X GET "$B/act/hooklog"
  code "[$p] re-PUT widget/1 -> 204"      204 -X PUT -H "$JA" -d '{"color":"blue"}' "$B/act/widget/1"
  body "[$p] onChange fired on re-PUT"    "onChange" -X GET "$B/act/hooklog"
  code "[$p] DELETE widget/1 -> 204"      204 -X DELETE "$B/act/widget/1"
  body "[$p] onDelete fired on delete"    "onDelete" -X GET "$B/act/hooklog"
}

# binary_checks <label> — a binary write is an object write (ADR-0157, restactd#1099): the data-plane PUT and a verb's
# set-bytes / set-bytes-at fire the same hooks a JSON write does, with the plain payload. The hooklog keeps only
# the LAST event, so each step is checked straight after its write against the previous step's different event.
# Needs firing_checks' hooks (deployed) on the same host.
binary_checks() {
  local p="$1" HL="$B/act/hooklog" before n
  code "[$p] deploy widget/{id}:probe (obj-probe)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$PROBE" "$B/act/modules?verb=widget/%7Bid%7D:probe&kind=action&exec=public&object=allow&$WALL"
  code "[$p] binary PUT widget/bin -> 201" 201 -X PUT -H 'Content-Type: image/png' --data-binary 'PNGDATA-one' "$B/act/widget/bin"
  body "[$p] a binary create fires onCreate" '\"event\":\"onCreate\"' "$HL"
  body "[$p] ... for the object" 'widget/bin' "$HL"
  nbody "[$p] the hook input has no \$blob member" '$blob' "$HL"
  code "[$p] binary re-PUT (different bytes) -> 204" 204 -X PUT -H 'Content-Type: image/png' --data-binary 'PNGDATA-two' "$B/act/widget/bin"
  body "[$p] a binary overwrite fires onChange" '\"event\":\"onChange\"' "$HL"
  body "[$p] ... for the object" 'widget/bin' "$HL"
  # An identical overwrite still fires: the previous write was a different object's onCreate, so only a firing changes the log.
  code "[$p] binary PUT widget/same -> 201" 201 -X PUT -H 'Content-Type: image/png' --data-binary 'PNGDATA-same' "$B/act/widget/same"
  body "[$p] control: widget/same's create is the log's last event" 'widget/same' "$HL"
  code "[$p] identical binary re-PUT widget/same -> 204" 204 -X PUT -H 'Content-Type: image/png' --data-binary 'PNGDATA-same' "$B/act/widget/same"
  body "[$p] an identical overwrite fires onChange" '\"event\":\"onChange\",\"object\":\"widget/same' "$HL"
  code "[$p] DELETE widget/bin -> 204" 204 -X DELETE "$B/act/widget/bin"
  body "[$p] pins: deleting a binary object fires onDelete" '\"event\":\"onDelete\",\"object\":\"widget/bin' "$HL"
  code "[$p] binary re-create widget/bin -> 201" 201 -X PUT -H 'Content-Type: image/png' --data-binary 'PNGDATA-three' "$B/act/widget/bin"
  body "[$p] a binary re-creation fires onCreate again" '\"event\":\"onCreate\",\"object\":\"widget/bin' "$HL"

  # A write refused before it commits fires nothing: the log's last event does not move.
  before="$(curl -gs "$HL")"
  code "[$p] a body with no Content-Type is refused (415)" 415 -X PUT -H 'Content-Type:' --data-binary 'PNGDATA-x' "$B/act/widget/bin"
  code "[$p] a null \$blob member is refused (400)" 400 -X PUT -H "$JA" -d '{"$blob":null}' "$B/act/widget/bin"
  [ "$(curl -gs "$HL")" = "$before" ] && ok "[$p] refused writes fired no hook" || bad "[$p] a refused write moved the hooklog"

  # A verb frame doing set + set-bytes on its bound object: one reaction (the stream has exactly one onChange).
  code "[$p] PUT widget/vb (JSON) -> 201" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/widget/vb"
  body "[$p] the verb frame" 'ok' -X POST --data-binary $'multi\nset k v\nsetbytes image/png via-verb' "$B/act/widget/vb:probe"
  body "[$p] a verb's set + set-bytes fires the onChange hook" '\"event\":\"onChange\",\"object\":\"widget/vb' "$HL"
  n="$(curl -gsN -m 2 -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/widget/vb" 2>/dev/null | grep -c '^event: onChange')"
  [ "$n" = 1 ] && ok "[$p] the frame's whole write set published exactly one onChange" || bad "[$p] the frame published $n onChange events (wanted 1)"

  # set-bytes-at on another object.
  code "[$p] PUT widget/vf (JSON) -> 201" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/widget/vf"
  body "[$p] control: widget/vf's create is the log's last event" 'widget/vf' "$HL"
  body "[$p] the verb's set-bytes-at" 'ok' -X POST --data-binary 'setbytesat widget/vf image/png via-verb-at' "$B/act/widget/vb:probe"
  body "[$p] a verb's set-bytes-at fires the onChange hook" '\"event\":\"onChange\",\"object\":\"widget/vf' "$HL"
}

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }
build_guest component lifecycle-hook || { echo "lifecycle-hook build failed"; exit 2; }
build_guest component obj-probe || { echo "obj-probe build failed"; exit 2; }

say "In-process backend: firing + deploy gate + best-effort + discovery"
start_host || exit 1
firing_checks "in-proc"
binary_checks "in-proc"

# Deploy-time kind gate: a hook deployed as a function is refused.
code "[gate] onChange as function -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=widget:onChange&kind=function&$WALL"
body "[gate] error says must be an action" "must be an action" -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=widget:onChange&kind=function&$WALL"

# Best-effort: a hook whose object capability is withheld errors, but the PUT is
# kept (the hook's set-at to its log object is forbidden, so no log is written).
code "[besteffort] deploy flaky/{id}:onCreate (object=deny)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=flaky/%7Bid%7D:onCreate&kind=action&object=deny&$WALL"
code "[besteffort] PUT flaky/1 still -> 201" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/flaky/1"
body "[besteffort] mutation kept"            '"k"' -X GET "$B/act/flaky/1"

# Discovery advertises the feature, the service flag, and the hook verb's role.
body "[disc] feature lifecycle-hooks"  '"lifecycle-hooks"' -X GET "$B/.well-known/restact"
body "[disc] service.lifecycleHooks"   '"lifecycleHooks":true' -X GET "$B/.well-known/restact"
body "[disc] hook verb role"           '"role":"lifecycle-hook"' -X GET "$B/.well-known/restact"

say "RESTACT_LIFECYCLE_HOOKS=off makes a deployed hook inert + omits the feature"
start_host RESTACT_LIFECYCLE_HOOKS=off || exit 1
code "[off] deploy widget/{id}:onCreate -> 201" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=widget/%7Bid%7D:onCreate&kind=action&object=allow&$WALL"
code "[off] PUT widget/1 -> 201"                201 -X PUT -H "$JA" -d '{"color":"red"}' "$B/act/widget/1"
code "[off] hook inert: GET hooklog -> 404"     404 -X GET "$B/act/hooklog"
# off disables AUTO-firing, NOT direct invocation: the hook is still a plain action.
code "[off] direct POST widget/1:onCreate -> 200" 200 -X POST --data-binary 'onCreate' "$B/act/widget/1:onCreate"
body "[off] direct invocation wrote the log"      "onCreate" -X GET "$B/act/hooklog"
nbody "[off] feature omitted"  "lifecycle-hooks" -X GET "$B/.well-known/restact"
body  "[off] service flag false" '"lifecycleHooks":false' -X GET "$B/.well-known/restact"

say "onDelete after a coupled-mode cascade: an {id} hook survives + fires (ADR-0030 × ADR-0035)"
# In a coupled binding mode, DELETE cascades the object's EXACT-path verbs + state.
# A hook bound to the {id} pattern (not the exact path) survives the cascade and
# still fires onDelete; an exactly-bound hook would have been removed first.
start_host RESTACT_OBJECT_BINDING=strict || exit 1
code "[cascade] create gear"                      201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/gear"
code "[cascade] create gear/5"                    201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/gear/5"
code "[cascade] deploy gear/{id}:onDelete" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=gear/%7Bid%7D:onDelete&kind=action&object=allow&$WALL"
code "[cascade] deploy gear/5:probe exact" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=gear/5:probe&kind=action&$WALL"
code "[cascade] GET gear/5 -> 200"              200 -X GET "$B/act/gear/5"
code "[cascade] DELETE gear/5 -> 204"             204 -X DELETE "$B/act/gear/5"
code "[cascade] gear/5:probe cascade-deleted"     404 -X GET "$B/act/gear/5:probe/code"
body "[cascade] {id} onDelete still fired"        "onDelete" -X GET "$B/act/hooklog"

say "Parity: firing matrix under process isolation (ADR-0019)"
start_host RESTACT_ISOLATION=process || exit 1
grep -q 'per-request worker process' "$LOG" && ok "[iso] worker isolation enabled" || bad "[iso] isolation not enabled (see $LOG)"
firing_checks "iso"   # the hook invoke runs in a worker subprocess
binary_checks "iso"

# --- A hook its registrant cannot read is skipped (hook read gate) ---------------
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }

# gate_checks <label> <via>: bob registers the three widget hooks; alice writes an open object
# (control: every event reaches bob's hooklog) and an object whose $policy reads only its owner
# (bob is not the owner, so none of its events may reach bob's hooklog). <via> is "plane" (data-plane
# PUT/DELETE) or "verb" (alice's verb writes through the object capability's set-at).
gate_checks() {
  local p="$1" via="$2" A B
  A="Authorization: Bearer $(mint alice)"; B="Authorization: Bearer $(mint bob)"
  local pol='{"read":["owner"],"write":["owner"],"delete":["owner"]}'
  for h in onCreate onChange onDelete; do
    code "[$p] bob deploys widget/{id}:$h" 201 -X POST -H "$B" -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "${B_URL}/act/modules?verb=widget/%7Bid%7D:$h&kind=action&object=allow&$WALL"
  done
  # The hooklog keeps only the LAST event, so each step checks it straight after the write: a
  # readable object's step must land in it (control), an unreadable one's must not.
  local HL="${B_URL}/act/hooklog" mark=0
  if [ "$via" = verb ]; then
    code "[$p] alice deploys the writer verb" 201 -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary @"$PROBE" "${B_URL}/act/modules?verb=poke:probe&kind=action&exec=public&object=allow&$WALL"
    code "[$p] alice creates widget/open" 201 -X PUT -H "$A" -H "$JA" -d '{"color":"red","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "${B_URL}/act/widget/open"
    code "[$p] alice creates widget/closed (owner-only read)" 201 -X PUT -H "$A" -H "$JA" -d "{\"color\":\"red\",\"\$policy\":$pol}" "${B_URL}/act/widget/closed"
    code "[$p] verb set-at widget/open -> 200" 200 -X POST -H "$A" --data-binary 'setat widget/open color blue' "${B_URL}/act/poke:probe"
    body "[$p] control: the verb's write to the open object reached bob's hooklog" '"event\":\"onChange\",\"object\":\"widget/open' -H "$B" "$HL"
    # In the verb leg only the capability write (made inside the worker) may satisfy the stderr
    # checks below: the parent's own data-plane PUT of widget/closed above also logs a skip.
    mark=$(wc -l < "$LOG")
    code "[$p] verb set-at widget/closed -> 200" 200 -X POST -H "$A" --data-binary 'setat widget/closed color blue' "${B_URL}/act/poke:probe"
    nbody "[$p] the verb's write to the closed object did not reach bob's hooklog" "widget/closed" -H "$B" "$HL"
  else
    code "[$p] alice creates widget/open" 201 -X PUT -H "$A" -H "$JA" -d '{"color":"red","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "${B_URL}/act/widget/open"
    body "[$p] control: onCreate of the open object reached bob's hooklog" "widget/open" -H "$B" "$HL"
    code "[$p] alice re-PUTs widget/open" 204 -X PUT -H "$A" -H "$JA" -d '{"color":"blue"}' "${B_URL}/act/widget/open"
    body "[$p] control: onChange of the open object reached bob's hooklog" '"onChange' -H "$B" "$HL"
    code "[$p] alice creates widget/closed (owner-only read)" 201 -X PUT -H "$A" -H "$JA" -d "{\"color\":\"red\",\"\$policy\":$pol}" "${B_URL}/act/widget/closed"
    nbody "[$p] onCreate of the closed object did not reach bob's hooklog" "widget/closed" -H "$B" "$HL"
    code "[$p] alice re-PUTs widget/closed" 204 -X PUT -H "$A" -H "$JA" -d "{\"color\":\"blue\",\"\$policy\":$pol}" "${B_URL}/act/widget/closed"
    nbody "[$p] onChange of the closed object did not reach bob's hooklog" "widget/closed" -H "$B" "$HL"
    code "[$p] alice deletes widget/closed" 204 -X DELETE -H "$A" "${B_URL}/act/widget/closed"
    nbody "[$p] onDelete of the closed object did not reach bob's hooklog" "widget/closed" -H "$B" "$HL"
    code "[$p] alice deletes widget/open" 204 -X DELETE -H "$A" "${B_URL}/act/widget/open"
    body "[$p] control: onDelete of the open object reached bob's hooklog" "onDelete" -H "$B" "$HL"
  fi
  # The host's stderr carries the operator line for the skip, and never the object's path.
  tail -n +$((mark + 1)) "$LOG" | grep -q 'not fired: registrant .bob. cannot read the object, reason=not-readable' \
    && ok "[$p] stderr has the not-readable line" || bad "[$p] stderr lacks the not-readable line (see $LOG)"
  if tail -n +$((mark + 1)) "$LOG" | grep 'not-readable' | grep -q 'widget/closed'; then bad "[$p] the not-readable line names the object path"; else ok "[$p] the not-readable line does not name the object"; fi
}

# sse_replay_checks <label>: alice's private object is written and deleted, mallory re-creates the path; mallory's
# SSE replay (no cursor, Last-Event-ID: 0) must start at her own onCreate (restact#983). The control
# asserts the stream is live and shows mallory's onCreate, so an empty read cannot pass.
sse_replay_checks() {
  local p="$1" A M out
  A="Authorization: Bearer $(mint alice)"; M="Authorization: Bearer $(mint mallory)"
  local pol='{"read":["owner"],"write":["owner"],"delete":["owner"]}'
  code "[$p] alice creates rooms983/r1 (owner-only)" 201 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$pol}" "${B_URL}/act/rooms983/r1"
  code "[$p] alice re-PUTs rooms983/r1" 204 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v2\",\"\$policy\":$pol}" "${B_URL}/act/rooms983/r1"
  code "[$p] alice deletes rooms983/r1" 204 -X DELETE -H "$A" "${B_URL}/act/rooms983/r1"
  code "[$p] mallory re-creates rooms983/r1" 201 -X PUT -H "$M" -H "$JA" -d '{"k":"mine"}' "${B_URL}/act/rooms983/r1"
  for cur in none 0; do
    if [ "$cur" = none ]; then out="$(curl -gsN -m 3 -H "$M" -H 'Accept: text/event-stream' "${B_URL}/act/rooms983/r1" 2>/dev/null || true)"
    else out="$(curl -gsN -m 3 -H "$M" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "${B_URL}/act/rooms983/r1" 2>/dev/null || true)"; fi
    case "$out" in *"event: onCreate"*) ok "[$p] control ($cur): mallory's replay shows her own onCreate";; *) bad "[$p] control ($cur): no onCreate on the stream (got: $out)";; esac
    case "$out" in *alice*) bad "[$p] ($cur): alice's subject crossed the deletion (got: $out)";; *) ok "[$p] ($cur): nothing of alice's reached mallory's replay";; esac
    case "$out" in *"event: onDelete"*) bad "[$p] ($cur): alice's onDelete reached mallory's replay";; *) ok "[$p] ($cur): no onDelete in mallory's replay";; esac
    case "$out" in *"event: onChange"*) bad "[$p] ($cur): alice's onChange reached mallory's replay";; *) ok "[$p] ($cur): no onChange in mallory's replay";; esac
  done
  # Binary re-create: the non-JSON PUT publishes mallory's own onCreate, and alice's onDelete boundary separates
  # the two objects. The stream must open (200) and carry nothing of alice and no onDelete.
  code "[$p] alice creates rooms983/b (owner-only)" 201 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$pol}" "${B_URL}/act/rooms983/b"
  code "[$p] alice re-PUTs rooms983/b" 204 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v2\",\"\$policy\":$pol}" "${B_URL}/act/rooms983/b"
  code "[$p] alice deletes rooms983/b" 204 -X DELETE -H "$A" "${B_URL}/act/rooms983/b"
  code "[$p] mallory re-creates rooms983/b with a binary body" 201 -X PUT -H "$M" -H 'Content-Type: application/octet-stream' --data-binary 'xyz' "${B_URL}/act/rooms983/b"
  local sf hc
  sf="$(mktemp "${TMPDIR:-/tmp}/sse983.XXXXXX")"
  hc="$(curl -gsN -m 3 -o "$sf" -w '%{http_code}' -H "$M" -H 'Accept: text/event-stream' "${B_URL}/act/rooms983/b" 2>/dev/null || true)"
  out="$(cat "$sf")"; rm -f "$sf"
  case "$out" in *"event: onCreate"*) ok "[$p] binary re-create: mallory's own onCreate opens her replay";; *) bad "[$p] binary re-create: no onCreate for the new incarnation (got: $out)";; esac
  [ "$hc" = 200 ] && ok "[$p] binary re-create: mallory's stream opens (200)" || bad "[$p] binary re-create: stream answered '$hc' (want 200)"
  case "$out" in *alice*) bad "[$p] binary re-create: alice's subject crossed the deletion (got: $out)";; *) ok "[$p] binary re-create: nothing of alice's in the replay";; esac
  case "$out" in *"event: onDelete"*|*"event: onChange"*) bad "[$p] binary re-create: alice's lifecycle events reached the replay (got: $out)";; *) ok "[$p] binary re-create: no onDelete/onChange in the replay";; esac
}

# sse_open <file> <who> <path>: a stream held in the background, returned once the server has answered, so a write
# made next is one it is subscribed for. Its pid is added to STREAMS.
sse_open() {
  : >"$1.h"; : >"$1"
  curl -gsN -m 60 -D "$1.h" -o "$1" -H "Authorization: Bearer $(mint "$2")" -H 'Accept: text/event-stream' "$B_URL/act/$3" 2>/dev/null &
  STREAMS="$STREAMS $!"
  for _ in $(seq 1 100); do grep -q '^HTTP/[^ ]* 200' "$1.h" && return 0; sleep 0.1; done
  return 1
}
# frames_reach <file> <event> <n>: waits (bounded) until the stream holds n frames of that event.
frames_reach() {
  for _ in $(seq 1 100); do [ "$(grep -c "^event: $2" "$1")" -ge "$3" ] && return 0; sleep 0.1; done
  return 1
}
# said <file> <pattern>: waits (bounded) until a data line of the stream matches.
said() {
  for _ in $(seq 1 100); do grep -q "^data: .*$2" "$1" && return 0; sleep 0.1; done
  return 1
}
# change_frame <file> <n>: the nth onChange frame, whole (a stream also opens with the setup's creations).
change_frame() { awk -v RS= -v n="$2" '/event: onChange/ && ++i == n' "$1"; }
change_data()  { change_frame "$1" "$2" | sed -n 's/^data: *//p'; }
frames_but_creations() { grep '^event: ' "$1" | grep -vc 'onCreate'; }
members_of() { printf '%s' "$1" | python3 -I -c 'import json,sys; print(" ".join(sorted(json.load(sys.stdin))))' 2>/dev/null; }

# hidden_write_checks <label>: a change event is about the object, not its properties (ADR-0236). ann's people/ann is
# public and `location` is declared as read by its owner and ops; sam is a signed-in stranger. <via> is "plane"
# (data-plane PUT) or "verb" (ann's verb writes `location` through the object capability's set-at).
hidden_write_checks() {
  local p="$1" via="$2" A S O d pub data sub c st j STREAMS='' only='["owner","sub:ops"]' place='Reykjavik-marker'
  A="Authorization: Bearer $(mint ann)"; S="Authorization: Bearer $(mint sam)"; O="Authorization: Bearer $(mint ops)"
  d="$RUN_DIR/hidden-$p"; mkdir -p "$d"
  pub='"$policy":{"read":["public"]}'
  code "[$p] ann deploys people/{id}:card" 201 -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B_URL/act/modules?verb=people/%7Bid%7D:card&kind=action&$WALL"
  c="$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "$A" -H "$JA" -d "{\"dataProperties\":[{\"name\":\"location\",\"acl\":{\"read\":$only}}]}" "$B_URL/act/people%2F%7Bid%7D:card/props")"
  case "$c" in 2??) ok "[$p] ann declares location ($c)";; *) bad "[$p] declare location: HTTP $c";; esac
  code "[$p] ann creates people" 201 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v\",$pub}" "$B_URL/act/people"
  code "[$p] ann creates people/ann" 201 -X PUT -H "$A" -H "$JA" -d "{\"name\":\"Ann\",\"location\":\"start\",\"\$policy\":{\"read\":[\"public\"],\"write\":[\"owner\",\"sub:ops\"]}}" "$B_URL/act/people/ann"
  st="$(curl -gs -H "$S" "$B_URL/act/people/ann")"; j="$(curl -gs -H "$O" "$B_URL/act/people/ann")"
  case "$st" in
    *location*) bad "[$p] control: sam reads location (got: $st)";;
    *'"name"'*) case "$j" in *location*) ok "[$p] control: ops reads location and sam does not";; *) bad "[$p] control: ops does not read location (got: $j)";; esac;;
    *) bad "[$p] control: sam does not read people/ann (got: $st)";;
  esac
  if [ "$via" = verb ]; then
    code "[$p] ann deploys the writer verb" 201 -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary @"$PROBE" "$B_URL/act/modules?verb=poke:probe&kind=action&exec=public&object=allow&$WALL"
  fi

  sse_open "$d/exact" sam people/ann && sse_open "$d/tree" sam 'people?scope=subtree' \
    && ok "[$p] sam's object and subtree streams are open" || bad "[$p] sam's streams did not open"
  if [ "$via" = verb ]; then
    code "[$p] ann's verb writes only location" 200 -X POST -H "$A" --data-binary "setat people/ann location $place" "$B_URL/act/poke:probe"
  else
    code "[$p] ann writes only location" 204 -X PUT -H "$A" -H "$JA" -d "{\"location\":\"$place\"}" "$B_URL/act/people/ann"
  fi
  frames_reach "$d/exact" onChange 1
  j="$(curl -gs -H "$S" "$B_URL/act/people/ann?meta=provenance")"
  case "$j" in *'"updated"'*'"ann"'*) ok "[$p] provenance names ann";; *) bad "[$p] provenance: $j";; esac
  case "$j" in ''|*location*|*"$place"*) bad "[$p] provenance is empty or names the property: $j";; *) ok "[$p] provenance names no property";; esac

  # The marker write is ops', so its frame is not one the location write could have made.
  code "[$p] ops writes a public property" 204 -X PUT -H "$O" -H "$JA" -d '{"name":"Ann again"}' "$B_URL/act/people/ann"
  said "$d/exact" '"subject":"ops"'; said "$d/tree" '"subject":"ops"'
  [ "$(frames_but_creations "$d/exact")" = 2 ] && [ "$(grep -c '^event: onChange' "$d/exact")" = 2 ] \
    && change_data "$d/exact" 1 | grep -q '"subject":"ann"' && change_data "$d/exact" 2 | grep -q '"subject":"ops"' \
    && ok "[$p] the location write is one onChange on sam's stream" || bad "[$p] sam's stream: $(cat "$d/exact")"
  data="$(change_data "$d/exact" 1)"
  [ "$(members_of "$data")" = '$publisher event object subject' ] \
    && ok "[$p] the payload members are \$publisher, event, object and subject" || bad "[$p] payload: $data"
  if [ ! -s "$d/exact" ] || [ ! -s "$d/tree" ]; then bad "[$p] a stream holds nothing"
  elif grep -qe location -e "$place" "$d/exact" "$d/tree"; then bad "[$p] a frame shows the property"
  else ok "[$p] no frame shows the property or its value"; fi
  sub="$(change_data "$d/tree" 1)"
  [ "$(frames_but_creations "$d/tree")" = 2 ] && [ -n "$sub" ] && [ "$sub" = "$data" ] && ! change_frame "$d/tree" 1 | grep -q '^id:' \
    && ok "[$p] the subtree stream has the same frame, without an id" || bad "[$p] subtree stream: $(cat "$d/tree")"

  # Data in an object of its own: that object's policy decides who gets its events and record.
  code "[$p] ann creates people/ann/position, closed" 201 -X PUT -H "$A" -H "$JA" -d "{\"at\":\"one\",\"\$policy\":{\"read\":$only,\"list\":$only}}" "$B_URL/act/people/ann/position"
  sse_open "$d/own" ops people/ann/position && sse_open "$d/ops" ops 'people?scope=subtree' \
    && ok "[$p] ops' streams are open" || bad "[$p] ops' streams did not open"
  code "[$p] ann writes people/ann/position" 204 -X PUT -H "$A" -H "$JA" -d '{"at":"two"}' "$B_URL/act/people/ann/position"
  code "[$p] sam gets no stream on position" 404 -H "$S" -H 'Accept: text/event-stream' -m 10 "$B_URL/act/people/ann/position"
  code "[$p] sam gets no provenance of position" 404 -H "$S" "$B_URL/act/people/ann/position?meta=provenance"
  code "[$p] ops gets position's provenance" 200 -H "$O" "$B_URL/act/people/ann/position?meta=provenance"
  frames_reach "$d/own" onChange 1 && ok "[$p] ops gets position's event" || bad "[$p] ops' stream: $(cat "$d/own")"
  frames_reach "$d/ops" onChange 1 && grep -q '"object":"people/ann/position"' "$d/ops" \
    && ok "[$p] ops' subtree stream gets it" || bad "[$p] ops' subtree stream: $(cat "$d/ops")"
  # Frames reach a stream in publish order, so once this later write is there, an earlier one would be too.
  code "[$p] ann writes people/ann again" 204 -X PUT -H "$A" -H "$JA" -d '{"name":"Ann later"}' "$B_URL/act/people/ann"
  for c in exact tree; do
    frames_reach "$d/$c" onChange 3 && [ "$(frames_but_creations "$d/$c")" = 3 ] && ! grep -q position "$d/$c" \
      && ok "[$p] sam's $c stream has the later write and nothing of position" || bad "[$p] sam's $c stream: $(cat "$d/$c")"
  done
  # shellcheck disable=SC2086  # one word per pid
  { kill $STREAMS; wait $STREAMS; } 2>/dev/null
}

say "Hook read gate: a registrant that cannot read the object is skipped (HS256, in-process)"
B_URL="$B"
start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit || exit 1
gate_checks "gate-inproc" plane
say "SSE replay does not cross an object deletion (in-process)"
sse_replay_checks "sse-inproc"
say "A write of a property with a read list is an ordinary change event (in-process)"
hidden_write_checks "event-inproc" plane
say "Hook read gate: process isolation, data plane then a verb's capability write"
start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process || exit 1
gate_checks "gate-iso" plane
say "SSE replay does not cross an object deletion (process isolation)"
sse_replay_checks "sse-iso"
say "A write of a property with a read list is an ordinary change event (process isolation)"
hidden_write_checks "event-iso" plane
start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process || exit 1
gate_checks "gate-iso-verb" verb
say "The same change event when a verb in a worker makes the write (process isolation)"
start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process || exit 1
hidden_write_checks "event-iso-verb" verb

# restart_keep [KEY=VAL...]: a host over the SAME data dir (start_host wipes it), so the persisted event log survives.
restart_keep() {
  stop_host
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to restart (see $LOG)"; return 1
}

# kill_switch_floor_checks <label> [extra env...]: with the durable log on, a delete made while
# RESTACT_DISABLE_EVENTS is set must still record its boundary (restact#1020, ADR-0156 D3), so mallory's replay after
# events return holds nothing of alice's. The control proves the stream is live and shows mallory's own onCreate.
kill_switch_floor_checks() {
  local p="$1" A M out; shift
  A="Authorization: Bearer $(mint alice)"; M="Authorization: Bearer $(mint mallory)"
  local pol='{"read":["owner"],"write":["owner"],"delete":["owner"]}'
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_DURABLE_EVENTS=1 "$@" || return 1
  code "[$p] alice creates rooms1020/x (events on)" 201 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$pol}" "$B/act/rooms1020/x"
  restart_keep RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_DURABLE_EVENTS=1 RESTACT_DISABLE_EVENTS=1 "$@" || return 1
  code "[$p] alice deletes rooms1020/x (events disabled)" 204 -X DELETE -H "$A" "$B/act/rooms1020/x"
  code "[$p] mallory re-creates rooms1020/x (events disabled)" 201 -X PUT -H "$M" -H "$JA" -d '{"k":"mine"}' "$B/act/rooms1020/x"
  restart_keep RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_DURABLE_EVENTS=1 "$@" || return 1
  code "[$p] mallory updates rooms1020/x (events on)" 204 -X PUT -H "$M" -H "$JA" -d '{"k":"mine2"}' "$B/act/rooms1020/x"
  out="$(curl -gsN -m 3 -H "$M" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/rooms1020/x" 2>/dev/null || true)"
  case "$out" in *"event: onChange"*) ok "[$p] control: mallory's replay shows her own onChange";; *) bad "[$p] control: no onChange on the stream (got: $out)";; esac
  case "$out" in *alice*) bad "[$p] alice's subject crossed a delete made under the kill switch (got: $out)";; *) ok "[$p] nothing of alice's reached mallory's replay";; esac
  case "$out" in *"event: onDelete"*) bad "[$p] alice's onDelete reached mallory's replay";; *) ok "[$p] no onDelete in mallory's replay";; esac
}

say "A delete under RESTACT_DISABLE_EVENTS still records its boundary in the durable log (in-process)"
kill_switch_floor_checks "kill-inproc"
say "A delete under RESTACT_DISABLE_EVENTS still records its boundary in the durable log (process isolation)"
kill_switch_floor_checks "kill-iso" RESTACT_ISOLATION=process

# gap_floor_checks <label> [extra env...]: alice's events, her delete, mallory's binary re-create (its onCreate, ADR-0157) and
# enough JSON writes to push the whole old incarnation out of a tiny ring. Resuming with alice's cursor, the stream
# carries one gap frame that names no count (ADR-0169) and nothing of alice's (ADR-0156 D2).
gap_floor_checks() {
  local p="$1" A M out n=25 kept missed gaps; shift
  A="Authorization: Bearer $(mint alice)"; M="Authorization: Bearer $(mint mallory)"
  local pol='{"read":["owner"],"write":["owner"],"delete":["owner"]}'
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_EVENT_RING_MAX_BYTES=2048 "$@" || return 1
  code "[$p] alice creates rooms1020/g" 201 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$pol}" "$B/act/rooms1020/g"
  for i in 1 2 3; do code "[$p] alice re-PUTs rooms1020/g ($i)" 204 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v$i\",\"\$policy\":$pol}" "$B/act/rooms1020/g"; done
  code "[$p] alice deletes rooms1020/g" 204 -X DELETE -H "$A" "$B/act/rooms1020/g"
  code "[$p] mallory re-creates rooms1020/g with a binary body" 201 -X PUT -H "$M" -H 'Content-Type: application/octet-stream' --data-binary 'xyz' "$B/act/rooms1020/g"
  for i in $(seq 1 "$n"); do curl -gs -o /dev/null -X PUT -H "$M" -H "$JA" -d "{\"k\":\"m$i\"}" "$B/act/rooms1020/g"; done
  out="$(curl -gsN -m 3 -H "$M" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 1' "$B/act/rooms1020/g" 2>/dev/null || true)"
  kept="$(printf '%s\n' "$out" | grep -c '^event: onChange' || true)"
  missed="$(printf '%s\n' "$out" | sed -n 's/.*"missed":\([0-9][0-9]*\).*/\1/p' | head -1)"
  [ "${kept:-0}" -gt 0 ] && [ "${kept:-0}" -lt "$n" ] && ok "[$p] control: the ring kept $kept of mallory's $n writes, so it evicted" || bad "[$p] control: ring kept '$kept' of $n (got: $out)"
  case "$out" in *alice*) bad "[$p] alice's subject crossed the deletion (got: $out)";; *) ok "[$p] nothing of alice's reached mallory's replay";; esac
  gaps="$(printf '%s\n' "$out" | grep -c '^event: gap' || true)"
  [ "${gaps:-0}" = 1 ] && ok "[$p] the resume got one gap frame" || bad "[$p] want one gap frame, got '$gaps' (got: $out)"
  [ -z "$missed" ] && ok "[$p] the gap names no count" || bad "[$p] gap missed='$missed', want none (got: $out)"
}

say "The gap frame names no count and excludes the earlier incarnation (in-process)"
gap_floor_checks "gap-inproc"
say "The gap frame names no count and excludes the earlier incarnation (process isolation)"
gap_floor_checks "gap-iso" RESTACT_ISOLATION=process

# republish_floor_checks <label> [extra env...]: a verb publishes on alice's object, then waits on a control object while
# alice deletes the object and mallory re-creates it (restact#1020, ADR-0156 D8). Whichever executor ran the verb,
# nothing the verb published may reach mallory, live or on replay. The verb reports it started and finished, so a verb
# that never ran, or never saw the release, cannot pass; mallory's own later write proves her stream is live.
republish_floor_checks() {
  local p="$1" A M out live pid done_ started=; shift
  A="Authorization: Bearer $(mint alice)"; M="Authorization: Bearer $(mint mallory)"
  local pol='{"read":["owner"],"write":["owner"],"delete":["owner"]}'
  local src='function invoke(i){ publish("rooms1020/h","worker-note","{\"m\":\"ALICE-VERB-EVENT\"}"); obj.setAt("ctl1020/started","v","1"); var e=Date.now()+40000; while(obj.getAt("ctl1020/go","v")!=="1" && Date.now()<e){} return obj.getAt("ctl1020/go","v")==="1" ? "released" : "timeout"; }'
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit "$@" || return 1
  code "[$p] alice creates rooms1020/h (owner-only)" 201 -X PUT -H "$A" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$pol}" "$B/act/rooms1020/h"
  code "[$p] alice creates the control objects" 201 -X PUT -H "$A" -H "$JA" -d '{"v":"0"}' "$B/act/ctl1020/started"
  code "[$p] alice creates ctl1020/go" 201 -X PUT -H "$A" -H "$JA" -d '{"v":"0"}' "$B/act/ctl1020/go"
  code "[$p] alice deploys the waiting verb" 201 -X POST -H "$A" -H 'Content-Type: text/javascript' --data-binary "$src" \
    "$B/act/modules?verb=rooms1020/%7Bid%7D:hold&event=allow&kind=action&lang=text/javascript&exec=public&object=allow&wall_ms=60000&fuel=100000000000"
  done_="$(mktemp "${TMPDIR:-/tmp}/rf1020.XXXXXX")"; live="$(mktemp "${TMPDIR:-/tmp}/rf1020l.XXXXXX")"
  curl -gs -m 55 -H "$A" -X POST -d x "$B/act/rooms1020/h:hold" >"$done_" 2>/dev/null &
  pid=$!
  for _ in $(seq 1 200); do
    started="$(curl -gs -H "$A" "$B/act/ctl1020/started")"
    case "$started" in *'"1"'*) break;; esac; sleep 0.1
  done
  case "$started" in *'"1"'*) ok "[$p] control: the verb is running (it published, then wrote ctl1020/started)";; *) bad "[$p] the verb never started (got: $started)";; esac
  code "[$p] alice deletes rooms1020/h while the verb runs" 204 -X DELETE -H "$A" "$B/act/rooms1020/h"
  code "[$p] mallory re-creates rooms1020/h" 201 -X PUT -H "$M" -H "$JA" -d '{"k":"mine"}' "$B/act/rooms1020/h"
  curl -gsN -m 30 -H "$M" -H 'Accept: text/event-stream' "$B/act/rooms1020/h" >"$live" 2>/dev/null &
  local lpid=$!
  sleep 1
  code "[$p] alice releases the verb" 204 -X PUT -H "$A" -H "$JA" -d '{"v":"1"}' "$B/act/ctl1020/go"
  wait "$pid" 2>/dev/null
  case "$(cat "$done_")" in *released*) ok "[$p] control: the verb saw the release and returned";; *) bad "[$p] the verb did not return released (got: $(cat "$done_"))";; esac
  code "[$p] mallory writes her own object" 204 -X PUT -H "$M" -H "$JA" -d '{"k":"mine2"}' "$B/act/rooms1020/h"
  # Frames reach one stream in publish order and a verb's events are published before its response, so her
  # own onChange means any verb frame is already in the file; the poll gives up after 10 s.
  for _ in $(seq 1 100); do grep -q '^event: onChange' "$live" && break; sleep 0.1; done
  kill "$lpid" 2>/dev/null; wait "$lpid" 2>/dev/null
  out="$(cat "$live")"
  case "$out" in *"event: onChange"*) ok "[$p] control: mallory's live stream shows her own onChange";; *) bad "[$p] control: no onChange on mallory's live stream (got: $out)";; esac
  case "$out" in *ALICE-VERB-EVENT*|*worker-note*) bad "[$p] the verb's pre-delete event reached mallory's live stream (got: $out)";; *) ok "[$p] nothing of the verb's reached mallory's live stream";; esac
  out="$(curl -gsN -m 3 -H "$M" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/rooms1020/h" 2>/dev/null || true)"
  case "$out" in *"event: onChange"*) ok "[$p] control: mallory's replay shows her own onChange";; *) bad "[$p] control: no onChange in the replay (got: $out)";; esac
  case "$out" in *ALICE-VERB-EVENT*|*worker-note*) bad "[$p] the verb's pre-delete event reached mallory's replay (got: $out)";; *) ok "[$p] nothing of the verb's in mallory's replay";; esac
  rm -f "$done_" "$live"
}

say "A verb's event from before a delete never reaches the re-creator (in-process)"
republish_floor_checks "repub-inproc"
say "A verb's event from before a delete never reaches the re-creator (process isolation)"
republish_floor_checks "repub-iso" RESTACT_ISOLATION=process

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
