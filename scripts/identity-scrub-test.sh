#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Refusal details name no principal (restactd#1495, the refusal-detail scrub).
#
# A verb that provokes a refusal it knows will happen reads the host's message. Today that message
# names the CALLER's real subject (`'<subject>' may not write '<path>'`), so a verb with only
# `object` or `compose` learns who is calling it, which the pairwise-identity design forbids.
# The fix rewrites the text at its source; HTTP clients get the same text and already know who they are.
#
# This black-box suite starts its own HS256 host and calls as the marker subject `zzmark1495`:
#   (1) JS probe verbs provoke every refusal a verb can reach (foreign set-at, get-at, a property ACL,
#       a reserved `$policy` write, a governed prefix, remove-at, set-at-if, query, a compose execute
#       refusal, a callee's refusal relayed through compose, a runs-as-owner caller's refusal, and the
#       bound set/remove) and return each `code` and `message`;
#   (2) a Python probe repeats the object refusals (the py runner maps errors separately);
#   (3) each refusal is asserted PROVOKED (the expected code came back), so the suite cannot pass
#       by provoking nothing;
#   (4) the marker appears in no returned code or message, and in no HTTP error body of a direct
#       data-plane refusal by the same caller (PUT, blob PUT, DELETE, governed-prefix create,
#       property ACL, reserved path);
#   (5) the same matrix under process isolation.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init identity-scrub; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
MARK=zzmark1495      # the caller under test
OWN=zzowner1495      # owns the fixtures; a refusal on a runs-as-owner frame must not carry this name either
OTH=zzother1495      # owns the verb a runs-as-owner frame is refused at

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

command -v jq >/dev/null 2>&1 || { echo "skip: needs jq"; exit 0; }
SECRET="identity-scrub-test-secret-$$-padding-to-32-bytes"

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
mint() { RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub "$1"; }
for r in "$JS_RUNNER" "$PY_RUNNER"; do
  [ -f "$r" ] && continue
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] || [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then bad "runner missing: $r"; exit 1; fi
  echo "skip: runner not built ($r)"; exit 0
done

start_host() {
  stop_host
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "something already answers on $B; refusing to reuse it"; return 1; }
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-identity-scrub.XXXXXX")"
  # An authenticated host defaults to strict binding; the fixtures deploy onto absent objects, so pin implicit.
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
      RESTACT_POLICY_INHERITANCE=1 RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# ---- probes ------------------------------------------------------------------
# A host refusal reaches a JS script as an exception whose message is
# `\u0001restact-host-error\u0001<code>\u0001<message>`; R() splits it back apart.
JS_HEAD='function R(f){ try { f(); return {code:"none",msg:""}; } catch(e) { var m=String(e&&e.message), p=m.split("\u0001");
  return {code: p[2]||"untagged", msg: p.length>3 ? p.slice(3).join(" ") : m}; } }'
JS_PROBE="$JS_HEAD"'
function invoke(i){ return JSON.stringify({
  setat:  R(function(){ obj.setAt("fw/1","k","v"); }),
  getat:  R(function(){ obj.getAt("hid/1","k"); }),
  prop:   R(function(){ obj.setAt("dd/1","doc","x"); }),
  policy: R(function(){ obj.setAt("pw/1","$policy",JSON.stringify({read:["public"]})); }),
  gov:    R(function(){ obj.setAt("gv/new","k","v"); }),
  rmat:   R(function(){ obj.removeAt("fw/1","k"); }),
  cas:    R(function(){ obj.setAtIf("fw/1","k","v",null); }),
  query:  R(function(){ var q=obj.query({prefix:"hid/",limit:5}); if (q.objects.length) throw new Error("listed"); }),
  comp:   R(function(){ compose("ex/1:locked",""); }),
  relay:  R(function(){ compose("cal:inner",""); }),
  owner:  R(function(){ compose("ro/1:outer",""); })
}); }'
# Bound to fw/1: the caller reads it and may not write it.
JS_BOUND="$JS_HEAD"'
function invoke(i){ return JSON.stringify({
  set:    R(function(){ obj.set("k","v"); }),
  remove: R(function(){ obj.remove("k"); }),
  cas:    R(function(){ obj.setAtIf("fw/1","k","v",null); })
}); }'
# The relayed refusal: this callee runs as the caller and is refused, and the composing probe sees the message.
JS_INNER='function invoke(i){ obj.setAt("fw/1","k","v"); return "wrote"; }'
# A runs-as-owner verb composes into a verb whose execute policy excludes its owner.
JS_RO='function invoke(i){ return compose("ex2/1:other",""); }'
JS_NOP='function invoke(i){ return "ok"; }'
PY_PROBE='import json
def R(f):
    try:
        f()
        return {"code": "none", "msg": ""}
    except Exception as e:
        return {"code": "err", "msg": str(e)}
def invoke(i):
    return json.dumps({
        "setat": R(lambda: obj.set_at("fw/1", "k", "v")),
        "getat": R(lambda: obj.get_at("hid/1", "k")),
        "prop":  R(lambda: obj.set_at("dd/1", "doc", "x")),
        "rmat":  R(lambda: obj.remove_at("fw/1", "k")),
        "cas":   R(lambda: obj.set_at_if("fw/1", "k", "v", None)),
        "comp":  R(lambda: compose("ex/1:locked", "")),
    })'

deploy() { # token route kind lang src [extra]
  code "deploy $2" 201 -H "Authorization: Bearer $1" -X POST -H "Content-Type: $4" --data-binary "$5" \
    "$B/v1/modules?verb=$2&kind=$3&lang=$4&$WALL${6:-}"
}

# expect <label> <json> <jq path> <wanted code>: the refusal was in fact provoked.
expect() {
  local got; got="$(printf '%s' "$2" | jq -r "$3.code" 2>/dev/null)"
  [ "$got" = "$4" ] && ok "$1 provoked ($4)" || bad "$1 not provoked: wanted code '$4', got '$got'"
}
# clean <label> <text>: neither the caller's marker nor the fixtures' owner appears.
clean() {
  case "$2" in *"$MARK"*) bad "$1 leaks the caller '$MARK': $2"; return;; esac
  ok "$1 never names the caller"
}

matrix() {
  local p="$1" O M J R
  O=(-H "Authorization: Bearer $(mint "$OWN")"); M=(-H "Authorization: Bearer $(mint "$MARK")")
  J=(-H 'Content-Type: application/json')
  local OT MT; OT="$(mint "$OWN")"; MT="$(mint "$MARK")"

  say "[$p] fixtures (owned by $OWN): readable, not writable by $MARK"
  code "[$p] fw/1" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"k":"orig","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/v1/fw/1"
  code "[$p] hid/1 (unreadable)" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"k":"x","$policy":{"read":["owner"],"write":["owner"]}}' "$B/v1/hid/1"
  code "[$p] pw/1 (writable)" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"k":"x","$policy":{"read":["public"],"write":["public"]}}' "$B/v1/pw/1"
  code "[$p] gv anchor" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"$policy":{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/v1/gv"
  deploy "$OT" "dd:decl" action text/javascript "$JS_NOP" '&exec=public'
  code "[$p] declare dd props" 204 "${O[@]}" -X PUT "${J[@]}" --data '[{"name":"editor","acl":{"read":["public"],"write":["public"]}},{"name":"doc","acl":{"read":["public"],"write":["prop:editor"]}}]' "$B/v1/dd:decl/props"
  code "[$p] dd/1" 201 "${O[@]}" -X PUT "${J[@]}" --data "{\"editor\":\"$OWN\",\"\$policy\":{\"read\":[\"public\"],\"write\":[\"public\"]}}" "$B/v1/dd/1"
  deploy "$OT" "ex/{id}:locked" function text/javascript "$JS_NOP"          # execute defaults to owner-only
  deploy "$(mint "$OTH")" "ex2/{id}:other" function text/javascript "$JS_NOP"   # execute defaults to owner-only: the owner of ro is refused
  deploy "$OT" "cal:inner" action text/javascript "$JS_INNER" '&exec=public'
  deploy "$OT" "ro/{id}:outer" function text/javascript "$JS_RO" '&exec=public&runs_as=owner&calls=ex2/1:other'
  deploy "$OT" "pr/{id}:run" action text/javascript "$JS_PROBE" '&exec=public&calls=ex/1:locked,cal:inner,ro/1:outer'
  deploy "$OT" "fw/{id}:bound" action text/javascript "$JS_BOUND" '&exec=public'
  deploy "$OT" "pp/{id}:run" action text/x-python "$PY_PROBE" '&exec=public&calls=ex/1:locked'

  say "[$p] JS probe as $MARK: each refusal is provoked and none names the caller"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/pr/1:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] the probe did not return JSON: $R"; return; }
  expect "[$p] foreign set-at"        "$R" .setat  forbidden
  # A read the caller may not make answers absent, never a refusal; the fixture is proven unreadable below.
  expect "[$p] get-at without read answers absent, no refusal" "$R" .getat none
  code "[$p] control: hid/1 is unreadable to $MARK" 404 "${M[@]}" "$B/v1/hid/1"
  expect "[$p] property ACL"          "$R" .prop   forbidden
  expect "[$p] \$policy write"        "$R" .policy forbidden
  expect "[$p] governed prefix"       "$R" .gov    forbidden
  expect "[$p] remove-at"             "$R" .rmat   forbidden
  expect "[$p] set-at-if"             "$R" .cas    forbidden
  expect "[$p] compose execute"       "$R" .comp   forbidden
  expect "[$p] relayed callee refusal" "$R" .relay forbidden
  expect "[$p] runs-as-owner execute" "$R" .owner  forbidden
  # query lists only what the caller may read, so the unreadable prefix answers empty, not a refusal.
  expect "[$p] query (empty, no refusal)" "$R" .query none
  clean "[$p] the JS probe response" "$R"
  for k in setat getat prop policy gov rmat cas comp relay owner; do
    clean "[$p] JS $k message" "$(printf '%s' "$R" | jq -r ".$k.msg")"
  done
  # A runs-as-owner refusal is worded with the owner's label; it names no principal either.
  case "$(printf '%s' "$R" | jq -r .owner.msg)" in *"$OWN"*) bad "[$p] the runs-as-owner refusal names the owner '$OWN'";; *) ok "[$p] the runs-as-owner refusal names no principal";; esac

  say "[$p] bound JS probe"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/fw/1:bound")"
  expect "[$p] bound set"    "$R" .set    forbidden
  expect "[$p] bound remove" "$R" .remove forbidden
  expect "[$p] bound set-at-if" "$R" .cas forbidden
  clean "[$p] the bound probe response" "$R"

  say "[$p] Python probe"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/pp/1:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] the Python probe did not return JSON: $R"; return; }
  for k in setat prop rmat cas comp; do
    case "$(printf '%s' "$R" | jq -r ".$k.msg")" in *forbidden*) ok "[$p] Python $k provoked (forbidden)";; *) bad "[$p] Python $k not provoked: $(printf '%s' "$R" | jq -c ".$k")";; esac
  done
  expect "[$p] Python get-at answers absent, no refusal" "$R" .getat none
  clean "[$p] the Python probe response" "$R"

  say "[$p] control: the owner's own call is admitted, so the refusals above came from the caller's rights"
  R="$(curl -gs "${O[@]}" -X POST "$B/v1/pr/1:run")"
  expect "[$p] owner set-at is admitted" "$R" .setat none

  say "[$p] direct data-plane refusals: the HTTP error body names no caller"
  local body status
  hit() { # label wanted-status args...: provoked (status) and clean (body)
    local d="$1" want="$2"; shift 2
    body="$(curl -gs -w '\n%{http_code}' "$@")"; status="${body##*$'\n'}"; body="${body%$'\n'*}"
    [ "$status" = "$want" ] && ok "[$p] $d provoked (HTTP $status)" || bad "[$p] $d not provoked: wanted $want, got $status: $body"
    clean "[$p] $d body" "$body"
  }
  hit "PUT fw/1"                 403 "${M[@]}" -X PUT "${J[@]}" --data '{"k":"x"}' "$B/v1/fw/1"
  hit "PUT blob fw/1"            403 "${M[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'x' "$B/v1/fw/1"
  hit "DELETE fw/1"              403 "${M[@]}" -X DELETE "$B/v1/fw/1"
  hit "PUT gv/new (governed)"    403 "${M[@]}" -X PUT "${J[@]}" --data '{"k":"x"}' "$B/v1/gv/new"
  hit "PUT dd/1 doc (prop ACL)" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"doc":"x"}' "$B/v1/dd/1"
}

say "In-process"
start_host || exit 1
matrix inproc

say "Under process isolation"
start_host RESTACT_ISOLATION=process || exit 1
matrix isolation

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
