#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Lent authority (restactd#2137): a frame that runs with an authority its request did not bring (below a runs_as=owner
# switch, below a lifecycle hook's root, in a schedule or subscription firing) runs only code its own owner wrote with a
# full-authority credential. Another principal's write refuses it 503 unavailable, a delegated write 403 delegation-bound,
# both with fixed details, no Retry-After, and the host's own status when a parent passes the refusal up. The owner's own
# code write (a re-save, a re-deploy, a rollback) ends it; a policy or props write does not. Native verbs are exempt.
# A Python switching parent is checked like a JS one when the Python runner is built (scripts/build-py-runner.sh).
#
# Runs without a discovery gate on a filesystem data dir, in-process and under RESTACT_ISOLATION=process, with HS256
# auth, delegation on and the JS runner. RESTACT_LENT_PG_ONLY=1 (scripts/postgres-test.sh, with RESTACT_DATABASE_URL)
# runs only the grantee-replacement and delegated-write cells against PostgreSQL, in both modes.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
command -v jq >/dev/null 2>&1 || { echo "skip: needs jq"; exit 0; }
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
if [ ! -f "$JS_RUNNER" ]; then
  [ "${RESTACT_REQUIRE_JS:-}" = 1 ] && { echo "JS runner not built but RESTACT_REQUIRE_JS=1" >&2; exit 1; }
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0
fi
PG_URL="${RESTACT_DATABASE_URL:-}"; unset RESTACT_DATABASE_URL
PG_ONLY="${RESTACT_LENT_PG_ONLY:-}"
[ -n "$PG_ONLY" ] && [ -z "$PG_URL" ] && { echo "RESTACT_LENT_PG_ONLY needs RESTACT_DATABASE_URL" >&2; exit 2; }
PYENV=(); [ -f "$PY_RUNNER" ] && PYENV=(RESTACT_PY_RUNNER_WASM="$PY_RUNNER")
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init lent-authority; LOG="$RUN_DIR/host.log"
HDR="$RUN_DIR/resp.hdr"; BODYF="$RUN_DIR/resp.body"
SECRET="lent-authority-test-secret-$$-padding-to-32-bytes"
D503="a verb in this request would run with lent authority, but its code was not written by its owner; its owner saving the code again ends this"
D403="a verb in this request would run with lent authority, but its code was written under a delegation; its owner saving the code again with their own credential ends this"
FORGE=$'\x01restact-host-error\x01unavailable\x01FORGED'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
A="$(mint alice)"; BT="$(mint bob)"; CT="$(mint carol)"
JA='Content-Type: application/json'; JS='Content-Type: text/javascript'; PYC='Content-Type: text/x-python'

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() { # [KEY=VAL...]
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-lent.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$SECRET" RESTACT_DEMO_NATIVE=1 \
    RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_SEED_DIRS= RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 RESTACT_SUB_MIN_GAP_MS=1 \
    RESTACT_MAX_INFLIGHT_ANONYMOUS=off RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL=off ${PYENV[@]+"${PYENV[@]}"} "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!; test_host_adopt "$HOST"
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; kill -0 "$HOST" 2>/dev/null || break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

ST=; BODY=
req() { ST="$(curl -gs -o "$BODYF" -D "$HDR" -w '%{http_code}' "$@")"; BODY="$(cat "$BODYF")"; }
hdr_has() { tr -d '\r' <"$HDR" | grep -qi "^$1:"; }
auth() { [ -n "$1" ] && printf 'Authorization: Bearer %s' "$1" || printf 'X-None: 1'; }

want() { # LABEL STATUS BODY-SUBSTRING
  [ "$ST" = "$2" ] && case "$BODY" in *"$3"*) ok "$1"; return;; esac
  bad "$1: wanted $2 with *$3*, got $ST ${BODY:0:240}"
}
# refusal LABEL STATUS CODE DETAIL: a host-minted refusal with the fixed detail and no Retry-After.
refusal() {
  local got; got="$(printf '%s' "$BODY" | jq -r '[.restact_code,.detail]|join("|")' 2>/dev/null)"
  if [ "$ST" = "$2" ] && [ "$got" = "$3|$4" ]; then ok "$1 -> $2 $3, fixed detail"; else bad "$1: wanted $2 $3 with the fixed detail, got $ST ${BODY:0:300}"; fi
  if hdr_has retry-after; then bad "$1: a refusal only the owner ends carries Retry-After"; else ok "$1: no Retry-After"; fi
}
r503() { refusal "$1" 503 unavailable "$D503"; }
r403() { refusal "$1" 403 delegation-bound "$D403"; }

dep() { # TOKEN ROUTE KIND-AND-EXTRA SRC
  local ex=exec=public; case "$3" in *exec=*) ex= ;; esac
  req -H "$(auth "$1")" -X POST -H "$JS" --data-binary "$4" "$B/v1/modules?verb=$2&lang=text/javascript&$WALL&$ex&$3"
  case "$ST" in 201) : ;; *) bad "deploy $2 ($3) -> $ST ${BODY:0:200}" ;; esac
}
putcode() { # TOKEN ROUTE SRC
  req -H "$(auth "$1")" -X PUT -H "$JS" --data-binary "$3" "$B/v1/$2/code"
  case "$ST" in 2??) : ;; *) bad "PUT $2/code -> $ST ${BODY:0:200}" ;; esac
}
resave() { # TOKEN ROUTE: the current bytes, written back unchanged
  local cur; cur="$(curl -gs -H "$(auth "$1")" "$B/v1/$2/code")"
  case "$cur" in *"function invoke"*) putcode "$1" "$2" "$cur" ;; *) bad "GET $2/code returned no code: ${cur:0:120}" ;; esac
}
put_obj() { local seedbody='{"seed":"1"}'; curl -gs -o /dev/null -H "$(auth "$1")" -X PUT -H "$JA" -d "${3:-$seedbody}" "$B/v1/$2"; }
share() { # OWNER-TOKEN ROUTE SUB: add a write share, leaving the rest of the policy
  local pol; pol="$(curl -gs -H "$(auth "$1")" "$B/v1/$2/policy" | jq -c --arg s "sub:$3" '.write=["owner",$s]')"
  req -H "$(auth "$1")" -X PUT -H "$JA" --data-binary "$pol" "$B/v1/$2/policy"
  [ "$ST" = 204 ] || bad "share $2 with $3 -> $ST ${BODY:0:160}"
}
callv() { req -H "$(auth "$1")" -X POST -H "$JA" -d '{}' "$B/v1/$2"; }
child_src() { printf 'function invoke(i){ obj.set("ran","%s"); return "%s"; }' "$1" "$1"; }
fn_src() { printf 'function invoke(i){ return "%s"; }' "$1"; }
pass_src() { printf 'function invoke(i){ return compose("%s",""); }' "$1"; }
prop() { curl -gs -H "$(auth "$1")" "$B/v1/$2" | jq -r --arg k "$3" '.[$k] // ""'; }

# A delegated token for alice's grant to actor bob: DT and GID.
delegate() {
  local g x; g="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" --data '{"actor":"bob"}' "$B/v1/tokens/grants")"
  GID="$(printf '%s' "$g" | jq -r .id)"
  curl -gs -o /dev/null -X PATCH -H "$(auth "$A")" -H "$JA" --data '{"read_only":false}' "$B/v1/tokens/grants/$GID"
  x="$(curl -gs -X POST -H 'Content-Type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
    --data-urlencode "subject_token=$GID" --data-urlencode 'subject_token_type=urn:restact:params:oauth:token-type:grant' \
    --data-urlencode "actor_token=$BT" --data-urlencode 'actor_token_type=urn:ietf:params:oauth:token-type:access_token' \
    "$B/v1/tokens/exchange")"
  DT="$(printf '%s' "$x" | jq -r .access_token)"
  [ -n "$DT" ] && [ "$DT" != null ] || bad "no delegated token: ${x:0:200}"
}

# world P: alice's runs_as=owner parent P-p:run composes her caller-run child P-c:run; bob may write the child.
world() {
  local p="$1"
  put_obj "$A" "$p-p"; put_obj "$A" "$p-c"
  dep "$A" "$p-c:run" "kind=action&exec=owner" "$(child_src alice-v1)"
  dep "$A" "$p-p:run" "kind=action&runs_as=owner&exec=public&calls=$p-c:run" "$(pass_src "$p-c:run")"
  share "$A" "$p-c:run" bob
}

c1_control() {
  local p="$1" who tok
  say "[$p] C1 control: an owner-written child runs for every caller"
  world "$p"
  for who in carol bob alice anonymous; do
    case "$who" in carol) tok="$CT";; bob) tok="$BT";; alice) tok="$A";; *) tok="";; esac
    callv "$tok" "$p-p:run"; want "[$p] $who calls the parent" 200 alice-v1
  done
  [ "$(prop "$A" "$p-c" ran)" = alice-v1 ] && ok "[$p] the child ran" || bad "[$p] the child left no marker"
}

c2_grantee() {
  local p="$1" who tok before
  say "[$p] C2/C19/C20 a write grantee's replacement is refused under the switch"
  world "$p"
  callv "$BT" "$p-p:run"; want "[$p] control before the replacement" 200 alice-v1
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  callv "$A" "$p-c:run"; want "[$p] control: alice's direct call runs the replacement" 200 bob-v2
  before="$(prop "$A" "$p-c" ran)"
  for who in carol bob alice anonymous; do
    case "$who" in carol) tok="$CT";; bob) tok="$BT";; alice) tok="$A";; *) tok="";; esac
    callv "$tok" "$p-p:run"; r503 "[$p] $who calls the parent over bob's code"
  done
  [ "$(prop "$A" "$p-c" ran)" = "$before" ] && ok "[$p] the replaced child did not run" || bad "[$p] the replaced child ran under the switch"
  callv "$CT" "$p-c:run"; [ "$ST" = 403 ] && ok "[$p] exec=owner still refuses a stranger directly" || bad "[$p] stranger direct call -> $ST"
}

c4_c5_resave() {
  local p="$1" pol first
  say "[$p] C4/C5 what ends the refusal"
  world "$p"
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  # The history lists superseded versions: alice's first is its only entry now.
  first="$(curl -gs -H "$(auth "$A")" "$B/v1/$p-c:run/history" | jq -c '.history[0] | {sha256} + (if .sourceSha256 then {sourceSha256, sourceMediaType} else {} end)')"
  callv "$A" "$p-p:run"; r503 "[$p] refused"
  pol="$(curl -gs -H "$(auth "$A")" "$B/v1/$p-c:run/policy")"
  req -H "$(auth "$A")" -X PUT -H "$JA" --data-binary "$pol" "$B/v1/$p-c:run/policy"
  callv "$A" "$p-p:run"; r503 "[$p] an unchanged policy write does not end it"
  req -H "$(auth "$A")" -X PUT -H "$JA" --data-binary '{"dataProperties":[{"name":"note","acl":{"read":["public"],"write":["owner"]}}]}' "$B/v1/$p-c:run/props"
  callv "$A" "$p-p:run"; r503 "[$p] a props write does not end it"
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  callv "$A" "$p-p:run"; r503 "[$p] the grantee re-saving his own bytes does not end it"
  resave "$A" "$p-c:run"
  callv "$CT" "$p-p:run"; want "[$p] the owner's re-save ends it" 200 bob-v2
  dep "$A" "$p-c:run" "kind=action&exec=owner" "$(child_src alice-v3)"; share "$A" "$p-c:run" bob
  callv "$CT" "$p-p:run"; want "[$p] a re-deploy runs" 200 alice-v3
  putcode "$BT" "$p-c:run" "$(child_src bob-v4)"
  callv "$CT" "$p-p:run"; r503 "[$p] another foreign write re-arms it"
  req -H "$(auth "$A")" -X POST -H "$JA" --data-binary "$first" "$B/v1/$p-c:run/rollback"
  [ "$ST" = 204 ] || bad "[$p] rollback -> $ST ${BODY:0:160}"
  callv "$CT" "$p-p:run"; want "[$p] the owner's rollback ends it" 200 "alice-"
}

c6_c7_delegated() {
  local p="$1" cur
  say "[$p] C6/C7 a delegated write is refused until the owner re-saves"
  world "$p"
  delegate
  putcode "$DT" "$p-c:run" "$(child_src agent-v2)"
  callv "$A" "$p-c:run"; want "[$p] control: a direct call runs the agent's code" 200 agent-v2
  callv "$CT" "$p-p:run"; r403 "[$p] grant live"
  cur="$(curl -gs -H "$(auth "$A")" "$B/v1/$p-c:run/code")"; putcode "$DT" "$p-c:run" "$cur"
  callv "$CT" "$p-p:run"; r403 "[$p] after a delegated re-save"
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/v1/tokens/grants/$GID"
  callv "$CT" "$p-p:run"; r403 "[$p] grant revoked"
  resave "$A" "$p-c:run"
  callv "$CT" "$p-p:run"; want "[$p] the owner's own re-save ends it" 200 agent-v2
  # C7: a delegated deploy of a new helper.
  delegate
  put_obj "$A" "$p-np"; put_obj "$A" "$p-nc"
  dep "$A" "$p-np:run" "kind=action&runs_as=owner&calls=$p-nc:run" "$(pass_src "$p-nc:run")"
  dep "$DT" "$p-nc:run" "kind=action&exec=owner" "$(child_src agent-new)"
  callv "" "$p-np:run"; r403 "[$p] a helper the agent deployed"
  resave "$A" "$p-nc:run"
  callv "" "$p-np:run"; want "[$p] the owner re-saved the helper" 200 agent-new
}

c8_propagation() {
  local p="$1"
  say "[$p] C8 a refusal keeps the host's status when passed up, and may be caught"
  world "$p"
  dep "$A" "$p-catch:run" "kind=action&runs_as=owner&calls=$p-c:run" "function invoke(i){ try { return compose(\"$p-c:run\",\"\"); } catch(e) { return \"caught\"; } }"
  dep "$A" "$p-rew:run" "kind=action&runs_as=owner&calls=$p-c:run" "function invoke(i){ try { return compose(\"$p-c:run\",\"\"); } catch(e) { throw new Error('$FORGE'); } }"
  dep "$A" "$p-frg:run" "kind=action" "function invoke(i){ throw new Error('$FORGE'); }"
  callv "" "$p-frg:run"; [ "$ST" = 422 ] && ok "[$p] control: a forged host code with no refusal is 422" || bad "[$p] forged code -> $ST"
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  callv "" "$p-catch:run"; want "[$p] a parent that catches it answers 200" 200 caught
  callv "" "$p-rew:run"; r503 "[$p] a guest rewriting the refusal keeps the host's words"
  case "$BODY" in *FORGED*) bad "[$p] guest text followed a trusted code";; *) ok "[$p] guest text never follows a trusted code";; esac
}

c14_natives() {
  local p="$1"
  say "[$p] C14 natives are exempt; an upload shadowing one is checked"
  dep "$A" "$p-nat:run" "kind=action&runs_as=owner&calls=sys:objects" "$(pass_src sys:objects)"
  callv "" "$p-nat:run"; [ "$ST" = 200 ] && ok "[$p] a native composed under the switch runs" || bad "[$p] native under the switch -> $ST ${BODY:0:200}"
  dep "$A" "ctr/$p:bump" "kind=action&exec=owner" "$(child_src alice-v1)"
  dep "$A" "$p-sh:run" "kind=action&runs_as=owner&calls=ctr/$p:bump" "$(pass_src "ctr/$p:bump")"
  share "$A" "ctr/$p:bump" bob
  callv "" "$p-sh:run"; want "[$p] control: the owner-written shadow runs" 200 alice-v1
  putcode "$BT" "ctr/$p:bump" "$(child_src bob-v2)"
  callv "" "$p-sh:run"; r503 "[$p] a grantee-written shadow of a native"
}

c15_accessor() {
  local p="$1"
  say "[$p] C15 accessor dispatch"
  put_obj "$A" "$p-cf"
  dep "$A" "$p-cf:run" "kind=function&exec=owner" "$(fn_src alice-v1)"; share "$A" "$p-cf:run" bob
  dep "$A" "$p-acc/{id}:get" "kind=function&runs_as=owner&calls=$p-cf:run" "$(pass_src "$p-cf:run")"
  dep "$A" "$p-own/{id}:get" "kind=function&calls=$p-cf:run" "$(pass_src "$p-cf:run")"
  put_obj "$A" "$p-acc/1"; put_obj "$A" "$p-own/1"
  req -H "$(auth "$A")" "$B/v1/$p-acc/1"; want "[$p] control: the switching accessor" 200 alice-v1
  putcode "$BT" "$p-cf:run" "$(fn_src bob-v2)"
  req -H "$(auth "$A")" "$B/v1/$p-own/1"; want "[$p] a caller-run accessor is not lent" 200 bob-v2
  req -H "$(auth "$A")" "$B/v1/$p-acc/1"; r503 "[$p] the data-plane GET through a runs_as=owner accessor"
  resave "$A" "$p-cf:run"
  req -H "$(auth "$A")" "$B/v1/$p-acc/1"; want "[$p] re-saved" 200 bob-v2
}

c16_hooks() {
  local p="$1"
  say "[$p] C16 lifecycle hooks"
  world "$p"; put_obj "$A" "$p-m"
  dep "$A" "$p-hk/{id}:onCreate" "kind=action&calls=$p-c:run" "function invoke(i){ var r; try { r = compose(\"$p-c:run\",\"\"); } catch(e) { r = \"refused\"; } obj.setAt(\"$p-m\",\"r\",r); return \"ok\"; }"
  dep "$A" "$p-mk:go" "kind=action&runs_as=owner" "function invoke(i){ obj.setAt(\"$p-hk/3\",\"v\",\"1\"); return \"ok\"; }"
  req -H "$(auth "$A")" -X PUT -H "$JA" -d '{"v":"1"}' "$B/v1/$p-hk/1"; [ "$ST" = 201 ] || bad "[$p] create hk/1 -> $ST"
  [ "$(prop "$A" "$p-m" r)" = alice-v1 ] && ok "[$p] control: the hook composes alice's child" || bad "[$p] hook control: $(prop "$A" "$p-m" r)"
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  req -H "$(auth "$A")" -X PUT -H "$JA" -d '{"v":"1"}' "$B/v1/$p-hk/2"; [ "$ST" = 201 ] && ok "[$p] the write itself is not refused" || bad "[$p] create hk/2 -> $ST"
  [ "$(prop "$A" "$p-m" r)" = refused ] && ok "[$p] the hook's composed child is refused" || bad "[$p] hook composed the replaced child: $(prop "$A" "$p-m" r)"
  callv "$A" "$p-mk:go"
  [ "$(prop "$A" "$p-m" r)" = refused ] && ok "[$p] the same through a runs_as=owner verb's write" || bad "[$p] verb write: $(prop "$A" "$p-m" r)"
  resave "$A" "$p-c:run"
  req -H "$(auth "$A")" -X PUT -H "$JA" -d '{"v":"1"}' "$B/v1/$p-hk/4"
  [ "$(prop "$A" "$p-m" r)" = bob-v2 ] && ok "[$p] re-saved: the hook composes it again" || bad "[$p] after the re-save: $(prop "$A" "$p-m" r)"
}

# poll_until DESC CMD...: up to 10 s.
poll_until() { local d="$1"; shift; for _ in $(seq 1 50); do "$@" >/dev/null 2>&1 && { ok "$d"; return 0; }; sleep 0.2; done; bad "$d"; return 1; }
sched_field() { curl -gs -H "$(auth "$A")" "$B/v1/$1/$2" | jq -r "$3"; }
n_of() { prop "$A" "$1" n; }
is_outcome() { [ "$(sched_field "$1" "$2" .lastOutcome)" = "$3" ]; }
job_src() { printf 'function invoke(i){ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.set("v","%s"); return "%s"; }' "$1" "$1"; }

c17_firings() {
  local p="$1" sid n1 n2 uid
  say "[$p] C17 schedule and subscription firings"
  put_obj "$A" "$p-j"
  dep "$A" "$p-j:run" "kind=action&exec=owner" "$(job_src alice-v1)"; share "$A" "$p-j:run" bob
  sid="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"target\":\"$p-j:run\",\"intervalSeconds\":1}" "$B/v1/schedules" | jq -r .id)"
  poll_until "[$p] control: the schedule fires" is_outcome schedules "$sid" ok
  putcode "$BT" "$p-j:run" "$(job_src bob-v2)"
  poll_until "[$p] the replaced target's firing is an error" is_outcome schedules "$sid" error
  [ "$(sched_field schedules "$sid" .lastError.code)" = unavailable ] && ok "[$p] with code unavailable" || bad "[$p] lastError: $(sched_field schedules "$sid" .lastError)"
  n1="$(n_of "$p-j")"; sleep 3; n2="$(n_of "$p-j")"
  [ "$n1" = "$n2" ] && ok "[$p] the replaced target did not run" || bad "[$p] the target ran under the firing ($n1 -> $n2)"
  resave "$A" "$p-j:run"
  poll_until "[$p] re-saved: it fires again" is_outcome schedules "$sid" ok
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/v1/schedules/$sid"
  # A subscription whose publisher is bob.
  put_obj "$A" "$p-j2"; put_obj "$A" "$p-t"
  dep "$A" "$p-j2:run" "kind=action&exec=owner" "$(job_src alice-v1)"; share "$A" "$p-j2:run" bob
  uid="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"topic\":\"$p-t\",\"target\":\"$p-j2:run\"}" "$B/v1/subscriptions" | jq -r .id)"
  put_obj "$A" "$p-t" '{"v":"1"}'
  poll_until "[$p] control: the subscription fires" is_outcome subscriptions "$uid" ok
  putcode "$BT" "$p-j2:run" "$(job_src bob-v2)"
  put_obj "$A" "$p-t" '{"v":"2"}'
  poll_until "[$p] the replaced target's delivery is an error" is_outcome subscriptions "$uid" error
  [ "$(sched_field subscriptions "$uid" .lastError.code)" = unavailable ] && ok "[$p] with code unavailable" || bad "[$p] lastError: $(sched_field subscriptions "$uid" .lastError)"
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/v1/subscriptions/$uid"
  # A delegated write of the target: skipped as delegation-bound.
  put_obj "$A" "$p-j3"; dep "$A" "$p-j3:run" "kind=action&exec=owner" "$(job_src alice-v1)"
  sid="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"target\":\"$p-j3:run\",\"intervalSeconds\":1}" "$B/v1/schedules" | jq -r .id)"
  poll_until "[$p] control: it fires" is_outcome schedules "$sid" ok
  delegate; putcode "$DT" "$p-j3:run" "$(job_src agent-v2)"
  poll_until "[$p] a delegated write of the target is skipped" is_outcome schedules "$sid" skipped
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/v1/schedules/$sid"
}

# P6: the check reads the stored record, not the child's language, and the parent's language is no exemption.
p6_python_parent() {
  local p="$1"
  if [ ! -f "$PY_RUNNER" ]; then
    if [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then bad "[$p] P6: Python runner missing but RESTACT_REQUIRE_PY=1 (scripts/build-py-runner.sh)"
    else say "[$p] P6 skipped: Python runner not built (scripts/build-py-runner.sh)"; fi
    return 0
  fi
  say "[$p] P6 a Python runs_as=owner parent composing a grantee-written child"
  world "$p"
  req -H "$(auth "$A")" -X POST -H "$PYC" --data-binary "$(printf 'def invoke(i):\n    return compose("%s", "")' "$p-c:run")" \
    "$B/v1/modules?verb=$p-py:run&lang=text/x-python&$WALL&exec=public&kind=action&runs_as=owner&calls=$p-c:run"
  [ "$ST" = 201 ] || { bad "[$p] deploy the Python parent -> $ST ${BODY:0:200}"; return; }
  callv "" "$p-py:run"; want "[$p] control: the Python parent runs the owner-written child" 200 alice-v1
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  callv "" "$p-py:run"; r503 "[$p] the Python parent over bob's code"
}

c13_seeded() {
  local p="$1" sd="$RUN_DIR/seed-$p"; shift
  say "[$p] C13 a seeded (anonymous-owned) child is refused under a real owner's switch"
  mkdir -p "$sd"
  printf '%s' "$(fn_src seeded)" >"$sd/f.js"
  printf '%s' '{"restact_seed":1,"entries":[{"verb":"lentseed/x:run","module":"f.js","kind":"action","exec":"public"}]}' >"$sd/restact-seed.json"
  start_host "$@" RESTACT_SEED_DIRS="$sd" || return
  put_obj "$A" "$p-sp"
  dep "$A" "$p-sp:run" "kind=action&runs_as=owner&calls=lentseed/x:run" "$(pass_src lentseed/x:run)"
  callv "" "lentseed/x:run"; want "[$p] control: the seeded verb runs directly" 200 seeded
  callv "" "$p-sp:run"; r503 "[$p] the seeded verb under a real owner's switch"
}

[ -x ./target/debug/restactd ] || { echo "build first: cargo build -p restactd" >&2; exit 1; }

legs() { # LABEL [KEY=VAL...]
  local p="$1"; shift
  start_host "$@" || return 1
  if [ -n "$PG_ONLY" ]; then
    c2_grantee "$p"; c6_c7_delegated "$p"
    return 0
  fi
  c1_control "$p"; c2_grantee "$p"; c4_c5_resave "$p"; c6_c7_delegated "$p"; c8_propagation "$p"
  c14_natives "$p"; c15_accessor "$p"; c16_hooks "$p"; c17_firings "$p"; p6_python_parent "$p"; c13_seeded "$p" "$@"
}

if [ -n "$PG_ONLY" ]; then
  say "PostgreSQL, in-process";        legs lpg RESTACT_DATABASE_URL="$PG_URL"
  say "PostgreSQL, process isolation"; legs lpgi RESTACT_DATABASE_URL="$PG_URL" RESTACT_ISOLATION=process
else
  say "In-process";        legs linp
  say "Under process isolation"; legs liso RESTACT_ISOLATION=process
fi

say "Results: $PASS passed, $FAIL failed"
[ "$PASS" -ge 20 ] || { echo "only $PASS assertions ran"; exit 1; }
[ "$FAIL" = 0 ] || exit 1
