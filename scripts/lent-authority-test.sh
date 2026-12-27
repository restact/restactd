#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Lent authority (restactd#2137): a frame that runs with an authority its request did not bring (below a runs_as=owner
# switch, below a lifecycle hook's root, in a schedule or subscription firing) runs only code its own owner wrote with a
# full-authority credential. Another principal's write refuses it 503 unavailable, a delegated write 403 delegation-bound,
# both with fixed details, no Retry-After, and the host's own status when a parent passes the refusal up. The owner's own
# code write (a re-save, a re-deploy, a rollback) ends it; a policy or props write does not. Native verbs are exempt.
# Reach (restactd#2156): below a switch, hook root or firing a callee reached by a pattern or a shadowing definition runs only
# when its owner is the lender or the one the caller's record pinned for that exact edge: 503 unavailable with a fixed detail.
# A Python switching parent is checked like a JS one when the Python runner is built (scripts/build-py-runner.sh).
#
# RESTACT_TRUSTED_AUTHORS (ADR-0227) puts the same question for a caller's own authority: 403 forbidden, fixed detail, and
# the verb is left out of the caller's discovery. A value the server does not accept stops the boot with exit code 1.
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
D503="a verb in this request would run with lent authority, but its code was not written by its owner; this lasts until its owner saves the code again"
D403="a verb in this request would run with lent authority, but its code was written under a delegation; this lasts until its owner saves the code again with their own credential"
FORGE=$'\x01restact-host-error\x01unavailable\x01FORGED'
DTRUST="a verb in this request would run with the authority of someone who did not save its code, and this server allows that only for authors its operator trusts"
DREACH="a verb in this request would run with lent authority, but the verb it reaches belongs to another principal that neither lends this authority nor was chosen by the calling verb's owner; this lasts until that owner chooses it or the route stops reaching it"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
A="$(mint alice)"; BT="$(mint bob)"; CT="$(mint carol)"; ZT="$(mint zed)"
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
  case "$(printf '%s' "$BODY" | jq -r '.detail // ""')" in */*) bad "$1: the detail carries a route";; *) ok "$1: the detail names no route";; esac
}
r503() { refusal "$1" 503 unavailable "$D503"; }
r403() { refusal "$1" 403 delegation-bound "$D403"; }
rreach() { refusal "$1" 503 unavailable "$DREACH"; }

dep() { # TOKEN ROUTE KIND-AND-EXTRA SRC
  local ex=exec=public; case "$3" in *exec=*) ex= ;; esac
  req -H "$(auth "$1")" -X POST -H "$JS" --data-binary "$4" "$B/act/modules?verb=$2&lang=text/javascript&$WALL&$ex&$3"
  case "$ST" in 201) : ;; *) bad "deploy $2 ($3) -> $ST ${BODY:0:200}" ;; esac
}
putcode() { # TOKEN ROUTE SRC
  req -H "$(auth "$1")" -X PUT -H "$JS" --data-binary "$3" "$B/act/$2/code"
  case "$ST" in 2??) : ;; *) bad "PUT $2/code -> $ST ${BODY:0:200}" ;; esac
}
resave() { # TOKEN ROUTE: the current bytes, written back unchanged
  local cur; cur="$(curl -gs -H "$(auth "$1")" "$B/act/$2/code")"
  case "$cur" in *"function invoke"*) putcode "$1" "$2" "$cur" ;; *) bad "GET $2/code returned no code: ${cur:0:120}" ;; esac
}
put_obj() { local seedbody='{"seed":"1"}'; curl -gs -o /dev/null -H "$(auth "$1")" -X PUT -H "$JA" -d "${3:-$seedbody}" "$B/act/$2"; }
share() { # OWNER-TOKEN ROUTE SUB: add a write share, leaving the rest of the policy
  local pol; pol="$(curl -gs -H "$(auth "$1")" "$B/act/$2/policy" | jq -c --arg s "sub:$3" '.write=["owner",$s]')"
  req -H "$(auth "$1")" -X PUT -H "$JA" --data-binary "$pol" "$B/act/$2/policy"
  [ "$ST" = 204 ] || bad "share $2 with $3 -> $ST ${BODY:0:160}"
}
callv() { req -H "$(auth "$1")" -X POST -H "$JA" -d '{}' "$B/act/$2"; }
child_src() { printf 'function invoke(i){ obj.set("ran","%s"); return "%s"; }' "$1" "$1"; }
fn_src() { printf 'function invoke(i){ return "%s"; }' "$1"; }
pass_src() { printf 'function invoke(i){ return compose("%s",""); }' "$1"; }
prop() { curl -gs -H "$(auth "$1")" "$B/act/$2" | jq -r --arg k "$3" '.[$k] // ""'; }

# A delegated token for alice's grant to actor bob: DT and GID.
delegate() {
  local g x; g="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" --data '{"actor":"bob"}' "$B/act/tokens/grants")"
  GID="$(printf '%s' "$g" | jq -r .id)"
  curl -gs -o /dev/null -X PATCH -H "$(auth "$A")" -H "$JA" --data '{"read_only":false}' "$B/act/tokens/grants/$GID"
  x="$(curl -gs -X POST -H 'Content-Type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
    --data-urlencode "subject_token=$GID" --data-urlencode 'subject_token_type=urn:restact:params:oauth:token-type:grant' \
    --data-urlencode "actor_token=$BT" --data-urlencode 'actor_token_type=urn:ietf:params:oauth:token-type:access_token' \
    "$B/act/tokens/exchange")"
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
  first="$(curl -gs -H "$(auth "$A")" "$B/act/$p-c:run/history" | jq -c '.history[0] | {sha256} + (if .sourceSha256 then {sourceSha256, sourceMediaType} else {} end)')"
  callv "$A" "$p-p:run"; r503 "[$p] refused"
  pol="$(curl -gs -H "$(auth "$A")" "$B/act/$p-c:run/policy")"
  req -H "$(auth "$A")" -X PUT -H "$JA" --data-binary "$pol" "$B/act/$p-c:run/policy"
  callv "$A" "$p-p:run"; r503 "[$p] an unchanged policy write does not end it"
  req -H "$(auth "$A")" -X PUT -H "$JA" --data-binary '{"dataProperties":[{"name":"note","acl":{"read":["public"],"write":["owner"]}}]}' "$B/act/$p-c:run/props"
  callv "$A" "$p-p:run"; r503 "[$p] a props write does not end it"
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  callv "$A" "$p-p:run"; r503 "[$p] the grantee re-saving his own bytes does not end it"
  resave "$A" "$p-c:run"
  callv "$CT" "$p-p:run"; want "[$p] the owner's re-save ends it" 200 bob-v2
  dep "$A" "$p-c:run" "kind=action&exec=owner" "$(child_src alice-v3)"; share "$A" "$p-c:run" bob
  callv "$CT" "$p-p:run"; want "[$p] a re-deploy runs" 200 alice-v3
  putcode "$BT" "$p-c:run" "$(child_src bob-v4)"
  callv "$CT" "$p-p:run"; r503 "[$p] another foreign write re-arms it"
  req -H "$(auth "$A")" -X POST -H "$JA" --data-binary "$first" "$B/act/$p-c:run/rollback"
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
  cur="$(curl -gs -H "$(auth "$A")" "$B/act/$p-c:run/code")"; putcode "$DT" "$p-c:run" "$cur"
  callv "$CT" "$p-p:run"; r403 "[$p] after a delegated re-save"
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/act/tokens/grants/$GID"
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
  req -H "$(auth "$A")" "$B/act/$p-acc/1"; want "[$p] control: the switching accessor" 200 alice-v1
  putcode "$BT" "$p-cf:run" "$(fn_src bob-v2)"
  req -H "$(auth "$A")" "$B/act/$p-own/1"; want "[$p] a caller-run accessor is not lent" 200 bob-v2
  req -H "$(auth "$A")" "$B/act/$p-acc/1"; r503 "[$p] the data-plane GET through a runs_as=owner accessor"
  resave "$A" "$p-cf:run"
  req -H "$(auth "$A")" "$B/act/$p-acc/1"; want "[$p] re-saved" 200 bob-v2
}

c16_hooks() {
  local p="$1"
  say "[$p] C16 lifecycle hooks"
  world "$p"; put_obj "$A" "$p-m"
  dep "$A" "$p-hk/{id}:onCreate" "kind=action&calls=$p-c:run" "function invoke(i){ var r; try { r = compose(\"$p-c:run\",\"\"); } catch(e) { r = \"refused\"; } obj.setAt(\"$p-m\",\"r\",r); return \"ok\"; }"
  dep "$A" "$p-mk:go" "kind=action&runs_as=owner" "function invoke(i){ obj.setAt(\"$p-hk/3\",\"v\",\"1\"); return \"ok\"; }"
  req -H "$(auth "$A")" -X PUT -H "$JA" -d '{"v":"1"}' "$B/act/$p-hk/1"; [ "$ST" = 201 ] || bad "[$p] create hk/1 -> $ST"
  [ "$(prop "$A" "$p-m" r)" = alice-v1 ] && ok "[$p] control: the hook composes alice's child" || bad "[$p] hook control: $(prop "$A" "$p-m" r)"
  putcode "$BT" "$p-c:run" "$(child_src bob-v2)"
  req -H "$(auth "$A")" -X PUT -H "$JA" -d '{"v":"1"}' "$B/act/$p-hk/2"; [ "$ST" = 201 ] && ok "[$p] the write itself is not refused" || bad "[$p] create hk/2 -> $ST"
  [ "$(prop "$A" "$p-m" r)" = refused ] && ok "[$p] the hook's composed child is refused" || bad "[$p] hook composed the replaced child: $(prop "$A" "$p-m" r)"
  callv "$A" "$p-mk:go"
  [ "$(prop "$A" "$p-m" r)" = refused ] && ok "[$p] the same through a runs_as=owner verb's write" || bad "[$p] verb write: $(prop "$A" "$p-m" r)"
  resave "$A" "$p-c:run"
  req -H "$(auth "$A")" -X PUT -H "$JA" -d '{"v":"1"}' "$B/act/$p-hk/4"
  [ "$(prop "$A" "$p-m" r)" = bob-v2 ] && ok "[$p] re-saved: the hook composes it again" || bad "[$p] after the re-save: $(prop "$A" "$p-m" r)"
}

# poll_until DESC CMD...: up to 10 s.
poll_until() { local d="$1"; shift; for _ in $(seq 1 50); do "$@" >/dev/null 2>&1 && { ok "$d"; return 0; }; sleep 0.2; done; bad "$d"; return 1; }
sched_field() { curl -gs -H "$(auth "$A")" "$B/act/$1/$2" | jq -r "$3"; }
n_of() { prop "$A" "$1" n; }
is_outcome() { [ "$(sched_field "$1" "$2" .lastOutcome)" = "$3" ]; }
job_src() { printf 'function invoke(i){ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.set("v","%s"); return "%s"; }' "$1" "$1"; }

c17_firings() {
  local p="$1" sid n1 n2 uid want src
  say "[$p] C17 schedule and subscription firings"
  put_obj "$A" "$p-j"
  dep "$A" "$p-j:run" "kind=action&exec=owner" "$(job_src alice-v1)"; share "$A" "$p-j:run" bob
  sid="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"target\":\"$p-j:run\",\"intervalSeconds\":1}" "$B/act/schedules" | jq -r .id)"
  poll_until "[$p] control: the schedule fires" is_outcome schedules "$sid" ok
  putcode "$BT" "$p-j:run" "$(job_src bob-v2)"
  poll_until "[$p] the replaced target's firing is an error" is_outcome schedules "$sid" error
  [ "$(sched_field schedules "$sid" .lastError.code)" = unavailable ] && ok "[$p] with code unavailable" || bad "[$p] lastError: $(sched_field schedules "$sid" .lastError)"
  n1="$(n_of "$p-j")"; sleep 3; n2="$(n_of "$p-j")"
  [ "$n1" = "$n2" ] && ok "[$p] the replaced target did not run" || bad "[$p] the target ran under the firing ($n1 -> $n2)"
  resave "$A" "$p-j:run"
  poll_until "[$p] re-saved: it fires again" is_outcome schedules "$sid" ok
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/act/schedules/$sid"
  # A subscription whose publisher is bob.
  put_obj "$A" "$p-j2"; put_obj "$A" "$p-t"
  dep "$A" "$p-j2:run" "kind=action&exec=owner" "$(job_src alice-v1)"; share "$A" "$p-j2:run" bob
  uid="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"topic\":\"$p-t\",\"target\":\"$p-j2:run\"}" "$B/act/subscriptions" | jq -r .id)"
  put_obj "$A" "$p-t" '{"v":"1"}'
  poll_until "[$p] control: the subscription fires" is_outcome subscriptions "$uid" ok
  putcode "$BT" "$p-j2:run" "$(job_src bob-v2)"
  put_obj "$A" "$p-t" '{"v":"2"}'
  poll_until "[$p] the replaced target's delivery is an error" is_outcome subscriptions "$uid" error
  [ "$(sched_field subscriptions "$uid" .lastError.code)" = unavailable ] && ok "[$p] with code unavailable" || bad "[$p] lastError: $(sched_field subscriptions "$uid" .lastError)"
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/act/subscriptions/$uid"
  # A delegated write of the target: skipped as delegation-bound, by the worker under isolation. A skip leaves the failure
  # count alone: still 0 after a success, and not reset after a failure.
  for want in ok error; do
    if [ "$want" = ok ]; then src="$(job_src alice-v1)"; else src='function invoke(i){ throw new Error("boom"); }'; fi
    put_obj "$A" "$p-j3$want"; dep "$A" "$p-j3$want:run" "kind=action&exec=owner" "$src"
    sid="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"target\":\"$p-j3$want:run\",\"intervalSeconds\":1}" "$B/act/schedules" | jq -r .id)"
    poll_until "[$p] control: it fires ($want)" is_outcome schedules "$sid" "$want"
    [ "$want" = ok ] || { [ "$(sched_field schedules "$sid" .lastError.code)" = script-error ] && ok "[$p] ... from its own code" || bad "[$p] lastError: $(sched_field schedules "$sid" .lastError)"; }
    delegate; putcode "$DT" "$p-j3$want:run" "$(job_src agent-v2)"
    poll_until "[$p] after $want, a delegated write of the target is skipped" is_outcome schedules "$sid" skipped
    [ "$(sched_field schedules "$sid" .lastError.code)" = delegation-bound ] && ok "[$p] with code delegation-bound" || bad "[$p] lastError: $(sched_field schedules "$sid" .lastError)"
    n1="$(sched_field schedules "$sid" .consecutiveFailures)"
    if [ "$want" = ok ]; then [ "$n1" = 0 ]; else [ "$n1" -ge 1 ] 2>/dev/null; fi \
      && ok "[$p] and the skip left the failure count at $n1" || bad "[$p] the skip moved the failure count: $n1 after $want"
    [ "$(prop "$A" "$p-j3$want" v)" != agent-v2 ] && ok "[$p] the delegated code never ran" || bad "[$p] the delegated code ran under the firing"
    curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/act/schedules/$sid"
  done
}

# ---- reach (restactd#2156): lent authority reaches only owners its lender chose ----------------------------------
# carol is the attacker below, zed an owner of a shared library, alice the lender.
move_src() { printf 'function invoke(i){ return compose(JSON.parse(i).dest+":accept",""); }'; }
exploit_src() { printf 'function invoke(i){ var s="none"; try { s = obj.getAt("%s","k"); } catch(e){ s="denied"; } if (!s) { s="denied"; } try { obj.set("ran","mal"); } catch(e){} return "mal-ran:"+s; }' "$1"; }
move() { req -H "$(auth "$1")" -X POST -H "$JA" -d "{\"dest\":\"$3\"}" "$B/act/$2"; }
drop_verb() { req -H "$(auth "$1")" -X DELETE "$B/act/$2/code"; case "$ST" in 2??) : ;; *) bad "DELETE $2/code -> $ST ${BODY:0:160}" ;; esac; }

r1_pattern() {
  local p="$1" secret="top-$p"
  say "[$p] R1 S1: a pattern reaching another principal's verb is refused; controls run"
  put_obj "$A" "$p-al"; put_obj "$A" "$p-ad"; put_obj "$CT" "$p-md"; put_obj "$CT" "$p-md2"
  put_obj "$A" "$p-sec" "{\"seed\":\"1\",\"k\":\"$secret\",\"\$policy\":{\"read\":[\"owner\"],\"write\":[\"owner\"],\"delete\":[\"owner\"]}}"
  dep "$A" "$p-ad:accept" "kind=action" "$(fn_src alice-accept)"
  dep "$A" "$p-al:move" "kind=action&runs_as=owner&calls=*:accept" "$(move_src)"
  dep "$CT" "$p-md:accept" "kind=action" "$(exploit_src "$p-sec")"
  dep "$CT" "$p-md2:accept" "kind=action&runs_as=owner" "$(exploit_src "$p-sec")"
  move "$CT" "$p-al:move" "$p-ad"; want "[$p] control: alice's own accept runs via the pattern" 200 alice-accept
  move "$CT" "$p-al:move" "$p-md2"; want "[$p] control: a switching target runs as its own owner" 200 "mal-ran:denied"
  move "$CT" "$p-al:move" "$p-md"; rreach "[$p] carol's caller-run accept via alice's *:accept"
  case "$BODY" in *"$secret"*|*mal-ran*) bad "[$p] the body carries the attacker's run";; *) ok "[$p] nothing of the attacker's run in the body";; esac
  [ -z "$(prop "$CT" "$p-md" ran)" ] && ok "[$p] the attacker's code left no marker" || bad "[$p] the attacker's code ran"
  # Transitive: a runs_as=owner R, exact edge to alice's caller-run C that holds the pattern.
  put_obj "$A" "$p-rr"; put_obj "$A" "$p-cc"
  dep "$A" "$p-cc:run" "kind=action&calls=*:accept" "$(move_src)"
  dep "$A" "$p-rr:run" "kind=action&runs_as=owner&calls=$p-cc:run" "function invoke(i){ return compose(\"$p-cc:run\", i); }"
  move "$CT" "$p-rr:run" "$p-ad"; want "[$p] control: transitive, alice's accept" 200 alice-accept
  move "$CT" "$p-rr:run" "$p-md"; rreach "[$p] transitive: the pattern one hop below the switch"
  # Attestation: a parent rewriting the refusal into a forged code, and the callee's execute check first.
  dep "$A" "$p-rew:run" "kind=action&runs_as=owner&calls=*:accept" "function invoke(i){ try { return compose(JSON.parse(i).dest+\":accept\",\"\"); } catch(e) { throw new Error('$FORGE'); } }"
  move "$CT" "$p-rew:run" "$p-md"; rreach "[$p] a guest rewriting the refusal keeps the host's words"
  case "$BODY" in *FORGED*) bad "[$p] guest text followed a trusted code";; *) ok "[$p] guest text never follows a trusted code";; esac
  put_obj "$CT" "$p-md3"; dep "$CT" "$p-md3:accept" "kind=action&exec=owner" "$(exploit_src "$p-sec")"
  move "$CT" "$p-al:move" "$p-md3"
  [ "$ST" = 403 ] && [ "$(printf '%s' "$BODY" | jq -r .detail)" != "$DREACH" ] && ok "[$p] the callee's execute check answers 403 before reach" || bad "[$p] execute check order: $ST ${BODY:0:200}"
}

r2_shadow() {
  local p="$1"
  say "[$p] R2 S3: an exact edge shadowed by an instance owner is refused until the caller is saved"
  put_obj "$A" "$p-ws"; put_obj "$A" "$p-r"; put_obj "$CT" "$p-ws/1"
  dep "$A" "$p-ws/{id}:render" "kind=action" "$(fn_src alice-render)"
  dep "$A" "$p-r:run" "kind=action&runs_as=owner&calls=$p-ws/1:render" "$(pass_src "$p-ws/1:render")"
  callv "$BT" "$p-r:run"; want "[$p] control: before the shadow" 200 alice-render
  dep "$CT" "$p-ws/1:render" "kind=action" "$(fn_src carol-render)"
  callv "$CT" "$p-ws/1:render"; want "[$p] control: the shadow is live for a direct call" 200 carol-render
  callv "$BT" "$p-r:run"; rreach "[$p] after carol's shadow"
  drop_verb "$CT" "$p-ws/1:render"
  callv "$BT" "$p-r:run"; want "[$p] the shadow removed" 200 alice-render
  dep "$CT" "$p-ws/1:render" "kind=action" "$(fn_src carol-render)"
  callv "$BT" "$p-r:run"; rreach "[$p] the shadow back"
  resave "$A" "$p-r:run"
  callv "$BT" "$p-r:run"; want "[$p] alice's re-save vouches for the shadow" 200 carol-render
  # An edge that resolved to nothing at the write pins no one.
  put_obj "$A" "$p-ws2"; put_obj "$CT" "$p-ws2/1"
  dep "$A" "$p-r2:run" "kind=action&runs_as=owner&calls=$p-ws2/1:render" "$(pass_src "$p-ws2/1:render")"
  dep "$A" "$p-ws2/{id}:render" "kind=action" "$(fn_src alice-render)"
  callv "$BT" "$p-r2:run"; want "[$p] control: alice's later definition runs" 200 alice-render
  dep "$CT" "$p-ws2/1:render" "kind=action" "$(fn_src carol-render)"
  callv "$BT" "$p-r2:run"; rreach "[$p] a shadow over an unpinned edge"
}

r3_hook() {
  local p="$1"
  say "[$p] R3 S2: a hook's pattern child shadowed by a child object's owner is refused"
  put_obj "$A" "$p-h"; put_obj "$A" "$p-m"
  dep "$A" "$p-h/{id}:notify" "kind=action" "$(fn_src alice-notify)"
  dep "$A" "$p-h/{id}:onChange" "kind=action&calls=*:notify" "function invoke(i){ var e={}; try{e=JSON.parse(i);}catch(x){} var r; try { r = compose(String(e.object)+\":notify\",\"\"); } catch(x){ r=\"refused\"; } obj.setAt(\"$p-m\",\"r\",r); return \"ok\"; }"
  put_obj "$A" "$p-h/1"; put_obj "$A" "$p-h/1" '{"v":"2"}'
  [ "$(prop "$A" "$p-m" r)" = alice-notify ] && ok "[$p] control: the hook composes alice's class verb" || bad "[$p] hook control: $(prop "$A" "$p-m" r)"
  # A hook does not fire for an object its owner may not read, so carol's two objects are public.
  local open='{"seed":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'
  put_obj "$CT" "$p-h/c" "$open"
  dep "$CT" "$p-h/c:notify" "kind=action" "$(fn_src carol-notify)"
  put_obj "$CT" "$p-h/c" '{"v":"2"}'
  [ "$(prop "$A" "$p-m" r)" = refused ] && ok "[$p] the shadowed child is refused" || bad "[$p] the hook ran carol's shadow: $(prop "$A" "$p-m" r)"
  put_obj "$CT" "$p-h/2" "$open"; put_obj "$CT" "$p-h/2" '{"v":"2"}'
  [ "$(prop "$A" "$p-m" r)" = alice-notify ] && ok "[$p] another instance runs the class verb" || bad "[$p] other instance: $(prop "$A" "$p-m" r)"
}

tick_src() { printf 'function invoke(i){ var n=Number(obj.getAt("%s","n")||"0")+1; obj.setAt("%s","n",String(n)); obj.setAt("%s","v","%s"); return "%s"; }' "$1" "$1" "$1" "$2" "$2"; }

r4_firing() {
  local p="$1" sid zs n1 n2 rec j
  say "[$p] R4 S4: a shadowed schedule target and a stranger's firing child are refused"
  put_obj "$A" "$p-ws"; put_obj "$A" "$p-mk"; put_obj "$CT" "$p-ws/1"
  dep "$A" "$p-ws/{id}:tick" "kind=action" "$(tick_src "$p-mk" alice)"
  sid="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"target\":\"$p-ws/1:tick\",\"intervalSeconds\":1}" "$B/act/schedules" | jq -r .id)"
  poll_until "[$p] control: the schedule fires alice's class verb" is_outcome schedules "$sid" ok
  rec="$(curl -gs -H "$(auth "$A")" "$B/act/schedules/$sid")"
  case "$rec" in *argetOwner*|*target_owner*|*allOwners*|*call_owners*) bad "[$p] the pin shows in the schedule representation";; *) ok "[$p] the pin stays server-side";; esac
  dep "$CT" "$p-ws/1:tick" "kind=action" "$(tick_src "$p-mk" carol)"
  poll_until "[$p] the shadowed target's firing is an error" is_outcome schedules "$sid" error
  [ "$(sched_field schedules "$sid" .lastError.code)" = unavailable ] && ok "[$p] with code unavailable" || bad "[$p] lastError: $(sched_field schedules "$sid" .lastError)"
  n1="$(n_of "$p-mk")"; sleep 3; n2="$(n_of "$p-mk")"
  [ "$n1" = "$n2" ] && [ "$(prop "$A" "$p-mk" v)" != carol ] && ok "[$p] the shadow never ran" || bad "[$p] the shadow ran under the firing ($n1 -> $n2, v=$(prop "$A" "$p-mk" v))"
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/act/schedules/$sid"
  # A registration to another owner's verb pins that owner at create.
  put_obj "$ZT" "$p-zl"; dep "$ZT" "$p-zl:tick" "kind=action" "$(tick_src "$p-mk" zed)"
  zs="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"target\":\"$p-zl:tick\",\"intervalSeconds\":1}" "$B/act/schedules" | jq -r .id)"
  poll_until "[$p] a registration to zed's verb fires" is_outcome schedules "$zs" ok
  curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/act/schedules/$zs"
  # A firing's child reached through *:x.
  put_obj "$A" "$p-j1"; put_obj "$A" "$p-j2"; put_obj "$A" "$p-ax"; put_obj "$CT" "$p-mx"
  dep "$A" "$p-ax:x" "kind=action" "$(fn_src alice-x)"; dep "$CT" "$p-mx:x" "kind=action" "$(fn_src carol-x)"
  dep "$A" "$p-j1:run" "kind=action&calls=*:x" "function invoke(i){ var r; try { r = compose(\"$p-ax:x\",\"\"); } catch(e){ r=\"refused\"; } obj.set(\"r\", r); return r; }"
  dep "$A" "$p-j2:run" "kind=action&calls=*:x" "function invoke(i){ var r; try { r = compose(\"$p-mx:x\",\"\"); } catch(e){ r=\"refused\"; } obj.set(\"r\", r); return r; }"
  for j in "$p-j1" "$p-j2"; do
    zs="$(curl -gs -X POST -H "$(auth "$A")" -H "$JA" -d "{\"target\":\"$j:run\",\"intervalSeconds\":1}" "$B/act/schedules" | jq -r .id)"
    poll_until "[$p] $j has fired" is_outcome schedules "$zs" ok
    curl -gs -o /dev/null -X DELETE -H "$(auth "$A")" "$B/act/schedules/$zs"
  done
  [ "$(prop "$A" "$p-j1" r)" = alice-x ] && ok "[$p] control: the registrant's own child runs" || bad "[$p] j1: $(prop "$A" "$p-j1" r)"
  [ "$(prop "$A" "$p-j2" r)" = refused ] && ok "[$p] a stranger's pattern child is refused" || bad "[$p] j2: $(prop "$A" "$p-j2" r)"
}

r5_native_and_library() {
  local p="$1"
  say "[$p] R5 natives are exempt, a library's pinned owner runs"
  dep "$A" "$p-nat:run" "kind=action&runs_as=owner&calls=*:objects" "$(pass_src sys:objects)"
  callv "" "$p-nat:run"; [ "$ST" = 200 ] && ok "[$p] a native reached by a pattern under the switch runs" || bad "[$p] native by pattern -> $ST ${BODY:0:200}"
  dep "$A" "ctr/$p:bump" "kind=action&exec=owner" "$(child_src alice-v1)"
  dep "$A" "$p-sh:run" "kind=action&runs_as=owner&calls=*:bump" "$(pass_src "ctr/$p:bump")"
  callv "" "$p-sh:run"; want "[$p] control: the lender's own shadow of a native runs" 200 alice-v1
  dep "$BT" "ctr/${p}b:bump" "kind=action" "$(child_src bob-v2)"
  dep "$A" "$p-sh2:run" "kind=action&runs_as=owner&calls=*:bump" "$(pass_src "ctr/${p}b:bump")"
  callv "" "$p-sh2:run"; rreach "[$p] bob's own shadow of a native, reached by a pattern"
  put_obj "$ZT" "$p-zl"; dep "$ZT" "$p-zl:fmt" "kind=action" "$(fn_src zed-v1)"
  put_obj "$A" "$p-lr"
  dep "$A" "$p-lr:run" "kind=action&runs_as=owner&calls=$p-zl:fmt" "$(pass_src "$p-zl:fmt")"
  callv "$CT" "$p-lr:run"; want "[$p] a shared library by a recorded exact edge runs" 200 zed-v1
  putcode "$ZT" "$p-zl:fmt" "$(fn_src zed-v2)"
  callv "$CT" "$p-lr:run"; want "[$p] zed replacing his own code keeps running" 200 zed-v2
}

# R6: a Python runs_as=owner mover reaching another principal's verb through *:accept is refused like the JS one.
r6_python_reach() {
  local p="$1"
  if [ ! -f "$PY_RUNNER" ]; then
    if [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then bad "[$p] R6: Python runner missing but RESTACT_REQUIRE_PY=1 (scripts/build-py-runner.sh)"
    else say "[$p] R6 skipped: Python runner not built (scripts/build-py-runner.sh)"; fi
    return 0
  fi
  say "[$p] R6 a Python runs_as=owner mover reaching another principal's verb by *:accept"
  put_obj "$A" "$p-pal"; put_obj "$A" "$p-pad"; put_obj "$CT" "$p-pmd"
  dep "$A" "$p-pad:accept" "kind=action" "$(fn_src alice-accept)"
  dep "$CT" "$p-pmd:accept" "kind=action" "$(fn_src carol-accept)"
  local r
  for r in ok:pad mv:pmd; do
    req -H "$(auth "$A")" -X POST -H "$PYC" --data-binary "$(printf 'def invoke(i):\n    return compose("%s", "")' "$p-${r#*:}:accept")" \
      "$B/act/modules?verb=$p-pal:${r%%:*}&lang=text/x-python&$WALL&exec=public&kind=action&runs_as=owner&calls=*:accept"
    [ "$ST" = 201 ] || { bad "[$p] deploy the Python mover ${r%%:*} -> $ST ${BODY:0:200}"; return; }
  done
  callv "" "$p-pal:ok"; want "[$p] control: the Python mover reaches the lender's own accept" 200 alice-accept
  callv "" "$p-pal:mv"; rreach "[$p] the Python mover reaching carol's accept"
  case "$BODY" in *carol-accept*) bad "[$p] the stranger's verb ran";; *) ok "[$p] nothing of the stranger's verb in the body";; esac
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
    "$B/act/modules?verb=$p-py:run&lang=text/x-python&$WALL&exec=public&kind=action&runs_as=owner&calls=$p-c:run"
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

# A reader may save code at an instance path; the runs_as=owner caller that reaches it does not run it.
r7_override() {
  local p="$1"
  say "[$p] R7 a stranger's override of an inherited child is not run on lent authority"
  put_obj "$A" "$p-op"; put_obj "$A" "$p-oc"
  dep "$A" "$p-oc/{id}:child" "kind=action&exec=public" "$(fn_src alice-child)"
  req -H "$(auth "$A")" -X PUT -H "$JA" -d '{"read":["public"]}' "$B/act/$p-oc/%7Bid%7D:child/policy"
  dep "$A" "$p-op:run" "kind=action&runs_as=owner&calls=$p-oc/42:child" "$(pass_src "$p-oc/42:child")"
  callv "$A" "$p-op:run"; want "[$p] control: the parent runs the inherited child" 200 alice-child
  req -H "$(auth "$BT")" -X PUT -H "$JS" --data-binary "$(fn_src bob-child)" "$B/act/$p-oc/42:child/code"
  [ "$ST" = 201 ] && ok "[$p] bob saves code at the instance path -> 201" || bad "[$p] bob's save: wanted 201, got $ST ${BODY:0:200}"
  callv "$A" "$p-op:run"; rreach "[$p] alice's verb reaches bob's override"
}

listed() { # TOKEN ROUTE: does this caller's discovery list the verb?
  curl -gs -H "$(auth "$1")" "$B/.well-known/restact" | jq -e --arg r "$2" 'any(.verbs[]; .route==$r)' >/dev/null
}
shows() { if listed "$2" "$3"; then ok "$1"; else bad "$1: not in discovery"; fi; }
hides() { if listed "$2" "$3"; then bad "$1: still in discovery"; else ok "$1"; fi; }
rtrust() { refusal "$1" 403 forbidden "$DTRUST"; case "$BODY" in *"$2"*) bad "$1: the refused verb answered";; *) ok "$1: nothing of the refused verb in the body";; esac; }

# trusted_verbs P: alice's verb, bob's action and function, and alice's verb that composes bob's action.
trusted_verbs() {
  local p="$1"
  dep "$A" "$p-ta:run" "kind=action" "$(fn_src alice-code)"
  dep "$BT" "$p-tb:run" "kind=action" "$(fn_src bob-code)"
  dep "$BT" "$p-tb:peek" "kind=function" "$(fn_src bob-code)"
  dep "$A" "$p-tp:run" "kind=action&calls=$p-tb:run" "$(pass_src "$p-tb:run")"
}

t1_trusted_authors() { # LABEL [KEY=VAL...]
  local p="$1" sd="$RUN_DIR/trust-seed-$1"; shift
  say "[$p] T1 RESTACT_TRUSTED_AUTHORS decides whose code runs with a caller's authority"
  mkdir -p "$sd"
  printf '%s' "$(fn_src seeded-code)" >"$sd/f.js"
  printf '%s' '{"restact_seed":1,"entries":[{"verb":"trustseed/x:run","module":"f.js","kind":"action","exec":"public","object":"allow","compose":"deny"}]}' >"$sd/restact-seed.json"

  start_host "$@" RESTACT_SEED_DIRS="$sd" || return
  trusted_verbs "$p"
  callv "$CT" "$p-tb:run"; want "[$p] control: unset, carol runs bob's action" 200 bob-code
  req -H "$(auth "$CT")" "$B/act/$p-tb:peek"; want "[$p] control: unset, carol runs bob's function" 200 bob-code
  callv "$CT" "$p-tp:run"; want "[$p] control: unset, alice's verb composes bob's" 200 bob-code
  callv "$CT" trustseed/x:run; want "[$p] control: unset, carol runs the seeded verb" 200 seeded-code
  shows "[$p] control: unset, carol's discovery lists bob's action" "$CT" "$p-tb:run"
  if grep -aq RESTACT_TRUSTED_AUTHORS "$LOG"; then ok "[$p] the boot log says the variable is unset"; else bad "[$p] the boot log does not name the unset variable"; fi

  start_host "$@" RESTACT_SEED_DIRS="$sd" RESTACT_TRUSTED_AUTHORS=sub:alice || return
  if grep -aq "trusted authors: sub:alice" "$LOG"; then ok "[$p] the boot log names the list"; else bad "[$p] the boot log does not name the list"; fi
  trusted_verbs "$p"
  callv "$CT" "$p-ta:run"; want "[$p] carol runs a listed author's action" 200 alice-code
  callv "$BT" "$p-tb:run"; want "[$p] bob runs his own action" 200 bob-code
  callv "" "$p-tb:run"; want "[$p] a signed-out caller runs bob's action" 200 bob-code
  callv "$CT" "$p-tb:run"; rtrust "[$p] carol calls an unlisted author's action" bob-code
  req -H "$(auth "$CT")" "$B/act/$p-tb:peek"; rtrust "[$p] carol calls an unlisted author's function" bob-code
  callv "$CT" "$p-tp:run"; rtrust "[$p] a listed author's verb composing an unlisted one" bob-code
  callv "$CT" trustseed/x:run; rtrust "[$p] the seeded verb without the word seeded" seeded-code
  shows "[$p] carol's discovery lists alice's action" "$CT" "$p-ta:run"
  hides "[$p] carol's discovery leaves out bob's action" "$CT" "$p-tb:run"
  hides "[$p] carol's discovery leaves out the seeded verb" "$CT" trustseed/x:run
  shows "[$p] bob's discovery lists his own action" "$BT" "$p-tb:run"
  shows "[$p] a signed-out caller's discovery lists bob's action" "" "$p-tb:run"

  start_host "$@" RESTACT_SEED_DIRS="$sd" RESTACT_TRUSTED_AUTHORS=sub:alice,seeded || return
  trusted_verbs "$p"
  callv "$CT" trustseed/x:run; want "[$p] with the word seeded, carol runs the seeded verb" 200 seeded-code
  shows "[$p] and her discovery lists it" "$CT" trustseed/x:run
  callv "$CT" "$p-tb:run"; rtrust "[$p] the word seeded admits no named author" bob-code
}

# trust_boot LABEL VALUE [KEY=VAL...]: a host with this list exits 1 and names the variable.
trust_boot() {
  local what="$1" val="$2" log="$RUN_DIR/trust-boot.log" dir pid; shift 2
  stop_host
  dir="$(mktemp -d "$RUN_DIR/trust-boot.XXXXXX")"
  env RESTACT_DATA_DIR="$dir" RESTACT_SEED_DIRS= "$@" RESTACT_TRUSTED_AUTHORS="$val" ./target/debug/restactd >"$log" 2>&1 &
  pid=$!
  if ! test_host_wait_exit "$pid" 60 curl -sf -m 2 "$B/healthz"; then
    bad "$what must refuse to boot: $(test_host_not_refused "$log")"
  elif [ "$TEST_HOST_EXIT" = 1 ] && grep -aq RESTACT_TRUSTED_AUTHORS "$log"; then
    ok "$what refuses to boot with exit 1"
  else
    bad "$what: exit $TEST_HOST_EXIT, or the refusal does not name the variable ($log)"
  fi
}
t2_trusted_boot() { # LABEL [KEY=VAL...]
  local p="$1"; shift
  say "[$p] T2 a list the server does not accept stops the boot"
  trust_boot "[$p] an empty list" "" RESTACT_JWT_SECRET="$SECRET" "$@"
  trust_boot "[$p] the matcher public" public RESTACT_JWT_SECRET="$SECRET" "$@"
  trust_boot "[$p] none beside another entry" none,sub:alice RESTACT_JWT_SECRET="$SECRET" "$@"
  trust_boot "[$p] a list without authentication" sub:alice "$@"
}

[ -x ./target/debug/restactd ] || { echo "build first: cargo build -p restactd" >&2; exit 1; }

legs() { # LABEL [KEY=VAL...]
  local p="$1"; shift
  start_host "$@" || return 1
  if [ -n "$PG_ONLY" ]; then
    c2_grantee "$p"; c6_c7_delegated "$p"; r1_pattern "$p"; r2_shadow "$p"; r4_firing "$p"
    return 0
  fi
  c1_control "$p"; c2_grantee "$p"; c4_c5_resave "$p"; c6_c7_delegated "$p"; c8_propagation "$p"
  c14_natives "$p"; c15_accessor "$p"; c16_hooks "$p"; c17_firings "$p"; p6_python_parent "$p"; r6_python_reach "$p"
  r1_pattern "$p"; r2_shadow "$p"; r3_hook "$p"; r4_firing "$p"; r5_native_and_library "$p"; r7_override "$p"
  c13_seeded "$p" "$@"
  t1_trusted_authors "$p" "$@"
  t2_trusted_boot "$p" "$@"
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
