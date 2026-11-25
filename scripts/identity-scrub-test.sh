#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Refusal details name no principal (restactd#1495, the refusal-detail scrub).
#
# A verb that provokes a refusal it knows will happen reads the host's message, so a message naming the
# CALLER's subject would tell a verb with only `object` or `compose` who is calling it, which the
# pairwise-identity design forbids. Details name the path, property or route, never a principal;
# HTTP clients get the same text. Logs and audit lines keep the subject.
#
# This black-box suite starts its own HS256 host and calls as the marker subject `zzmark1495`:
#   (1) JS probe verbs provoke every refusal a verb can reach (foreign set-at, get-at, a property ACL,
#       a reserved `$policy` write, a governed prefix, remove-at, set-at-if, query, a compose execute
#       refusal, a callee's refusal relayed through compose, a runs-as-owner caller's refusal, and the
#       bound set/remove, including a declared property under an object grant) and return each `code` and `message`;
#   (2) a Python probe repeats the object refusals (the py runner maps errors separately);
#   (3) each refusal is asserted PROVOKED (the expected code came back), so the suite cannot pass
#       by provoking nothing;
#   (4) neither the caller, the fixtures' owner nor the other owner appears in any returned code or
#       message, nor in the HTTP error body of a direct data-plane, management or
#       registration-cap refusal by the same caller;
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
ACT=zzactor1495      # the actor of a delegation grant by the marker subject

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
  launch_host "$@"
}
# launch_host [KEY=VAL...]: a host on the current data directory.
launch_host() {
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
  declo:  R(function(){ obj.setAt("fp/1","pk","v"); }),
  policy: R(function(){ obj.setAt("pw/1","$policy",JSON.stringify({read:["public"]})); }),
  gov:    R(function(){ obj.setAt("gv/new","k","v"); }),
  rmat:   R(function(){ obj.removeAt("fw/1","k"); }),
  cas:    R(function(){ obj.setAtIf("fw/1","k","v",null); }),
  query:  R(function(){ var q=obj.query({prefix:"hid/",limit:5}); if (q.objects.length) throw new Error("listed"); }),
  comp:   R(function(){ compose("ex/1:locked",""); }),
  relay:  R(function(){ compose("cal:inner",""); }),
  owner:  R(function(){ compose("ro/1:outer",""); }),
  rsv1:   R(function(){ obj.setAt("tokens/grants/x","k","v"); }),
  rsv2:   R(function(){ obj.setAt("tokens/exchange/y","k","v"); }),
  rsvat:  R(function(){ obj.setAtIf("tokens/grants/x","k","v",null); })
}); }'
# Bound to fw/1: the caller reads it and may not write it.
JS_BOUND="$JS_HEAD"'
function invoke(i){ return JSON.stringify({
  set:    R(function(){ obj.set("k","v"); }),
  remove: R(function(){ obj.remove("k"); }),
  cas:    R(function(){ obj.setAtIf("fw/1","k","v",null); })
}); }'
# Bound to dd/1 (the caller may write the object, not the declared property `doc`) and to fp/1 (the caller may
# write neither the object nor its declared property `pk`).
JS_BDD="$JS_HEAD"'
function invoke(i){ return JSON.stringify({ set: R(function(){ obj.set("doc","x"); }) }); }'
JS_BFP="$JS_HEAD"'
function invoke(i){ return JSON.stringify({ set: R(function(){ obj.set("pk","v"); }) }); }'
# The relayed refusal: this callee runs as the caller and is refused, and the composing probe sees the message.
JS_INNER='function invoke(i){ obj.setAt("fw/1","k","v"); return "wrote"; }'
# A runs-as-owner verb composes into a verb whose execute policy excludes its owner.
JS_RO='function invoke(i){ return compose("ex2/1:other",""); }'
JS_NOP='function invoke(i){ return "ok"; }'
# Composes into a verb bound at a reserved delegation path, whose bound set is refused as a policy denial.
JS_RV='function invoke(i){ return compose("tokens/grants/x:probe",""); }'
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
# clean <label> <text>: no principal of the suite appears: not the caller, the fixtures' owner or the other owner.
# (The actor of a delegation grant is checked by name in delegated_frame.)
clean() {
  local who
  for who in "$MARK" "$OWN" "$OTH"; do
    case "$2" in *"$who"*) bad "$1 leaks '$who': $2"; return;; esac
  done
  ok "$1 names no principal"
}

# A frame running under a delegated token carries the grantor as subject and the grantee as actor;
# a refusal a guest reads in it names neither. The default grant is read-only, then it is widened.
delegated_frame() { # marker-token p
  local MT="$1" p="$2" G GID X DT R actor_tok
  say "[$p] delegated frame: the grantor $MARK, the actor $ACT"
  actor_tok="$(mint "$ACT")"
  G="$(curl -gs -X POST -H "Authorization: Bearer $MT" -H 'Content-Type: application/json' --data "{\"actor\":\"$ACT\"}" "$B/v1/tokens/grants")"
  GID="$(printf '%s' "$G" | jq -r .id 2>/dev/null)"
  [ -n "$GID" ] && [ "$GID" != null ] && ok "[$p] grant created" || { bad "[$p] no grant: $G"; return; }
  code "[$p] widen the grant to read-write" 200 -X PATCH -H "Authorization: Bearer $MT" -H 'Content-Type: application/json' --data '{"read_only":false}' "$B/v1/tokens/grants/$GID"
  X="$(curl -gs -X POST -H 'Content-Type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
    --data-urlencode "subject_token=$GID" --data-urlencode 'subject_token_type=urn:restact:params:oauth:token-type:grant' \
    --data-urlencode "actor_token=$actor_tok" --data-urlencode 'actor_token_type=urn:ietf:params:oauth:token-type:access_token' \
    "$B/v1/tokens/exchange")"
  DT="$(printf '%s' "$X" | jq -r .access_token 2>/dev/null)"
  [ -n "$DT" ] && [ "$DT" != null ] && ok "[$p] delegated token minted" || { bad "[$p] no delegated token: $X"; return; }
  R="$(curl -gs -H "Authorization: Bearer $DT" -X POST "$B/v1/pr/1:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] the delegated probe did not return JSON: $R"; return; }
  expect "[$p] delegated foreign set-at" "$R" .setat forbidden
  expect "[$p] delegated property ACL"   "$R" .prop  forbidden
  expect "[$p] delegated compose execute" "$R" .comp forbidden
  expect "[$p] delegated reserved path"  "$R" .rsv1  forbidden
  clean "[$p] the delegated probe response" "$R"
  case "$R" in *"$ACT"*) bad "[$p] the delegated probe response names the actor '$ACT': $R";; *) ok "[$p] the delegated probe response never names the actor";; esac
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
  code "[$p] declare dd props" 204 "${O[@]}" -X PUT "${J[@]}" --data '{"dataProperties":[{"name":"editor","acl":{"read":["public"],"write":["public"]}},{"name":"doc","acl":{"read":["public"],"write":["prop:editor"]}}]}' "$B/v1/dd:decl/props"
  code "[$p] dd/1" 201 "${O[@]}" -X PUT "${J[@]}" --data "{\"editor\":\"$OWN\",\"\$policy\":{\"read\":[\"public\"],\"write\":[\"public\"]}}" "$B/v1/dd/1"
  code "[$p] fp/1 (owner-write, one declared property)" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"pk":"orig","$policy":{"read":["public"],"write":["owner"]}}' "$B/v1/fp/1"
  deploy "$OT" "fp:decl" action text/javascript "$JS_NOP" '&exec=public'
  code "[$p] declare fp props" 204 "${O[@]}" -X PUT "${J[@]}" --data '{"dataProperties":[{"name":"pk","acl":{"read":["public"],"write":["public"]}}]}' "$B/v1/fp:decl/props"
  deploy "$OT" "dd/{id}:bound" action text/javascript "$JS_BDD" '&exec=public'
  deploy "$OT" "fp/{id}:bound" action text/javascript "$JS_BFP" '&exec=public'
  deploy "$OT" "ex/{id}:locked" function text/javascript "$JS_NOP"          # execute defaults to owner-only
  deploy "$(mint "$OTH")" "ex2/{id}:other" function text/javascript "$JS_NOP"   # execute defaults to owner-only: the owner of ro is refused
  deploy "$OT" "cal:inner" action text/javascript "$JS_INNER" '&exec=public'
  deploy "$OT" "ro/{id}:outer" function text/javascript "$JS_RO" '&exec=public&runs_as=owner&calls=ex2/1:other'
  deploy "$OT" "pr/{id}:run" action text/javascript "$JS_PROBE" '&exec=public&calls=ex/1:locked,cal:inner,ro/1:outer'
  deploy "$OT" "fw/{id}:bound" action text/javascript "$JS_BOUND" '&exec=public'
  deploy "$OT" "tokens/grants/x:probe" action text/javascript "$JS_BOUND" '&exec=public'
  deploy "$OT" "rv:run" action text/javascript "$JS_RV" '&exec=public&calls=tokens/grants/x:probe'
  deploy "$OT" "pp/{id}:run" action text/x-python "$PY_PROBE" '&exec=public&calls=ex/1:locked'

  say "[$p] JS probe as $MARK: each refusal is provoked and none names the caller"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/pr/1:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] the probe did not return JSON: $R"; return; }
  expect "[$p] foreign set-at"        "$R" .setat  forbidden
  # A read the caller may not make answers absent, never a refusal; the fixture is proven unreadable below.
  expect "[$p] get-at without read answers absent, no refusal" "$R" .getat none
  code "[$p] control: hid/1 is unreadable to $MARK" 404 "${M[@]}" "$B/v1/hid/1"
  expect "[$p] property ACL"          "$R" .prop   forbidden
  expect "[$p] declared property under an object grant (set-at)" "$R" .declo forbidden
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
  expect "[$p] set-at into a reserved delegation path"    "$R" .rsv1  forbidden
  expect "[$p] set-at into the reserved exchange path"    "$R" .rsv2  forbidden
  expect "[$p] set-at-if into a reserved delegation path" "$R" .rsvat forbidden
  for k in setat getat prop declo policy gov rmat cas comp relay owner rsv1 rsv2 rsvat; do
    clean "[$p] JS $k message" "$(printf '%s' "$R" | jq -r ".$k.msg")"
  done
  # The runs-as-owner refusal names neither the owner nor the caller.
  case "$(printf '%s' "$R" | jq -r .owner.msg)" in *"$OWN"*) bad "[$p] the runs-as-owner refusal names the owner '$OWN'";; *) ok "[$p] the runs-as-owner refusal names no principal";; esac

  say "[$p] bound JS probe"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/fw/1:bound")"
  expect "[$p] bound set"    "$R" .set    forbidden
  expect "[$p] bound remove" "$R" .remove forbidden
  expect "[$p] bound set-at-if" "$R" .cas forbidden
  clean "[$p] the bound probe response" "$R"

  say "[$p] bound set of a declared property: the property ACL, then the object grant"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/dd/1:bound")"
  expect "[$p] bound set of a property whose ACL excludes the caller" "$R" .set forbidden
  clean "[$p] the bound property-ACL probe response" "$R"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/fp/1:bound")"
  expect "[$p] bound set of a declared property on an object the caller may not write" "$R" .set forbidden
  clean "[$p] the bound object-grant probe response" "$R"

  say "[$p] bound set on a reserved delegation path (reached through compose)"
  R="$(curl -gs "${M[@]}" -X POST "$B/v1/rv:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] the reserved-path probe did not return JSON: $R"; return; }
  expect "[$p] bound set at a reserved path" "$R" .set forbidden
  clean "[$p] the reserved-path probe response" "$R"
  case "$(printf '%s' "$R" | jq -r .set.msg)" in *reserved*) ok "[$p] the bound-set refusal is the reserved-path one";; *) bad "[$p] the bound set was refused for another reason: $(printf '%s' "$R" | jq -c .set)";; esac

  delegated_frame "$MT" "$p"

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
  hit "PUT fw/1 with \$owner"     403 "${M[@]}" -X PUT "${J[@]}" --data '{"$owner":"x"}' "$B/v1/fw/1"
  hit "PUT gv/new (governed)"    403 "${M[@]}" -X PUT "${J[@]}" --data '{"k":"x"}' "$B/v1/gv/new"
  hit "PUT fw/1 with no properties" 403 "${M[@]}" -X PUT "${J[@]}" --data '{}' "$B/v1/fw/1"
  hit "PUT fp/1 pk (declared, object grant)" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"pk":"x"}' "$B/v1/fp/1"
  hit "PUT dd/1 doc (prop ACL)" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"doc":"x"}' "$B/v1/dd/1"

  say "[$p] HTTP verb invocation, management and sub-token refusals: the body names no caller"
  hit "GET ex/1:locked (execute)"         403 "${M[@]}" "$B/v1/ex/1:locked"
  hit "POST modules over cal:inner"       403 "${M[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_NOP" "$B/v1/modules?verb=cal:inner&kind=action&lang=text/javascript&$WALL"
  hit "PUT cal:inner/policy (management)" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"execute":["public"]}' "$B/v1/cal:inner/policy"
  hit "POST tokens/sub for an unreadable prefix" 403 "${M[@]}" -X POST "${J[@]}" --data '{"prefix":"hid/1"}' "$B/v1/tokens/sub"

  say "[$p] the per-owner registration cap (1): the 429 body names no caller"
  code "[$p] first schedule is admitted" 201 "${M[@]}" -X POST "${J[@]}" --data '{"target":"cal:inner","intervalSeconds":3600}' "$B/v1/schedules"
  hit "POST schedules past the cap" 429 "${M[@]}" -X POST "${J[@]}" --data '{"target":"cal:inner","intervalSeconds":3600}' "$B/v1/schedules"
  code "[$p] first subscription is admitted" 201 "${M[@]}" -X POST "${J[@]}" --data '{"topic":"fw/1","target":"cal:inner"}' "$B/v1/subscriptions"
  hit "POST subscriptions past the cap" 429 "${M[@]}" -X POST "${J[@]}" --data '{"topic":"fw/1","target":"cal:inner"}' "$B/v1/subscriptions"
}

# An existing object that lost its `$owner` (legacy data): a bound write under a governed anchor is refused
# without naming the caller. Only a store edit makes one, so the host is stopped while the record is rewritten.
legacy_cells() { # legacy_cells <label> [KEY=VAL...]: the flags the host was started with
  local p="$1" OT MT R; shift
  OT="$(mint "$OWN")"; MT="$(mint "$MARK")"
  say "[$p] an ownerless existing object under a governed anchor: the bound write names no caller"
  deploy "$OT" "gv/{id}:bound" action text/javascript "$JS_BOUND" '&exec=public'
  code "[$p] seed gv/legacy" 201 -H "Authorization: Bearer $OT" -X PUT -H 'Content-Type: application/json' --data '{"k":"x"}' "$B/v1/gv/legacy"
  stop_host
  python3 -I - "$DATA/store/state" gv/legacy <<'PY' || { bad "[$p] could not rewrite the stored record"; return 1; }
import hashlib, json, sys
state, path = sys.argv[1:3]
f = "%s/%s.json" % (state, hashlib.sha256(path.encode()).hexdigest())
d = json.load(open(f))
assert "$owner" in d, f
del d["$owner"]
json.dump(d, open(f, "w"))
PY
  launch_host "$@" || return 1
  R="$(curl -gs -H "Authorization: Bearer $MT" -X POST "$B/v1/gv/legacy:bound")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] the legacy probe did not return JSON: $R"; return; }
  expect "[$p] bound set on an ownerless existing object" "$R" .set forbidden
  clean "[$p] the legacy probe response" "$R"
}

# Strict binding refuses a deploy onto an existing object the caller reads but does not own.
strict_binding() {
  local body status
  say "[strict] a deploy onto a foreign readable object: the HTTP body names no caller"
  start_host RESTACT_OBJECT_BINDING=strict || return
  curl -gs -o /dev/null -X PUT -H "Authorization: Bearer $(mint "$OWN")" -H 'Content-Type: application/json' \
    --data '{"k":"x","$policy":{"read":["public"],"write":["owner"]}}' "$B/v1/anch"
  body="$(curl -gs -w '\n%{http_code}' -H "Authorization: Bearer $(mint "$MARK")" -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$JS_NOP" "$B/v1/modules?verb=anch:mine&kind=action&lang=text/javascript&$WALL")"
  status="${body##*$'\n'}"; body="${body%$'\n'*}"
  [ "$status" = 403 ] && ok "[strict] deploy onto anch provoked (HTTP 403)" || bad "[strict] deploy onto anch not provoked: wanted 403, got $status: $body"
  clean "[strict] deploy onto anch body" "$body"
}

say "In-process"
start_host RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1 || exit 1
matrix inproc
legacy_cells inproc RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1

say "Under process isolation"
start_host RESTACT_ISOLATION=process RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1 || exit 1
matrix isolation
legacy_cells isolation RESTACT_ISOLATION=process RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1

strict_binding

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
