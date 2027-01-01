#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Who may publish to a topic (ADR-0223, restactd#2670): the publish list of an object's $policy, and the host's default
# where there is none. A publish is judged on the principal its frame runs as and on who wrote the running code.
#
# Each refused publish is checked on both sides: the answer the verb gets, and that a subscriber's replay does not hold
# it. Each replay read also holds an admitted publish, so a dead stream cannot pass. The main cases run on the durable
# store in-process and under RESTACT_ISOLATION=process; the default list has its own hosts, because only a real worker
# shows that RESTACT_EVENT_PUBLISH_DEFAULT reaches it. A $policy the host cannot read has no HTTP path; the Rust tests
# hold that answer.
#
# Needs both runners (scripts/build-js-runner.sh, scripts/build-py-runner.sh), openssl and jq. With RESTACT_REQUIRE_JS=1
# or RESTACT_REQUIRE_PY=1 a missing runner is a failure.
set -u
unset RESTACT_DATABASE_URL RESTACT_ISOLATION # every host here is on the filesystem store and names its own isolation

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
# Another session's host is never reused or stopped: this suite only stops the pids it started.
test_host_port_in_use "$RESTACT_TEST_PORT" && { echo "error: port $RESTACT_TEST_PORT is in use; pick a free RESTACT_TEST_PORT" >&2; exit 2; }
WALL=wall_ms=30000
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
for need in "$JS_RUNNER" "$PY_RUNNER"; do
  [ -f "$need" ] && continue
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] || [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then echo "FAIL: runner missing: $need" >&2; exit 2; fi
  echo "skip: runner not built: $need"; exit 0
done
for need in openssl jq; do
  command -v "$need" >/dev/null 2>&1 || { echo "FAIL: this suite needs $need" >&2; exit 2; }
done
# The number of rows a full run prints; a case that stops early fails the run.
WANT_ROWS=687
PASS=0; FAIL=0; HOST=; DATA=; AUTH=1; STREAM=; run_dir_init publish-policy; LOG="$RUN_DIR/host.log"
HDR="$RUN_DIR/resp.hdr"; BODYF="$RUN_DIR/resp.body"; MARKS="$RUN_DIR/marks"; mkdir -p "$MARKS"
SECRET="publish-policy-test-secret-$$-padding-to-32-bytes"
REFUSED="may not publish to this topic"
JA='Content-Type: application/json'; JS='Content-Type: text/javascript'; PYC='Content-Type: text/x-python'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
# A fixture step that failed: no row of its own when it works.
broken() { bad "fixture: $*"; }
eq()  { [ "$2" = "$3" ] && ok "$1" || bad "$1 - wanted '$2', got '${3:0:300}'"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local exp h p sig; exp=$(( $(date +%s) + 3600 )) # SUB [EXTRA-CLAIMS]
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$1\",\"exp\":$exp${2:-}}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
# ops deploys the application; mia and noa are its members, and mia is in the group team. agt acts for ops by grant.
OPS="$(mint ops)"; MIA="$(mint mia ',"groups":["team"]')"; NOA="$(mint noa)"; AGT="$(mint agt)"; ADM="$(mint op)"

stop_stream() { [ -n "$STREAM" ] && { kill "$STREAM" 2>/dev/null; wait "$STREAM" 2>/dev/null; }; STREAM=; }
stop_host() { stop_stream; [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

spawn_host() { # [KEY=VAL...]: on a fresh data directory
  stop_host
  test_host_port_in_use "$RESTACT_TEST_PORT" && { bad "something already listens on $B; refusing to use it"; return 1; }
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-pubpol.XXXXXX")" || { echo "mktemp failed" >&2; exit 2; }
  local sign=(); [ "$AUTH" = 1 ] && sign=(RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_REOWN=sub:op)
  # The long gap makes one firing per subscription: an event that wrongly took the slot would hold up the next one.
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_NATIVE=1 RESTACT_POLICY_INHERITANCE=1 \
    RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" RESTACT_SEED_DIRS= \
    RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 RESTACT_SUB_MIN_GAP_MS=60000 RESTACT_MAX_INFLIGHT_ANONYMOUS=off \
    RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL=off ${sign[@]+"${sign[@]}"} "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!; test_host_adopt "$HOST"
}
start_host() {
  spawn_host "$@" || return 1
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; kill -0 "$HOST" 2>/dev/null || break; sleep 0.1; done
  bad "host failed to start: $(tail -3 "$LOG" | tr '\n' '|' | cut -c1-300)"; return 1
}

# ---- requests ------------------------------------------------------------------------------------
ST=; BODY=
req() { ST="$(curl -gs -o "$BODYF" -D "$HDR" -w '%{http_code}' "$@")"; BODY="$(cat "$BODYF" 2>/dev/null)"; }
auth() { [ -n "$1" ] && printf 'Authorization: Bearer %s' "$1" || printf 'X-None: 1'; }
dep() { # TOKEN ROUTE EXTRA SRC: an action anyone may run, with the event grant
  req -H "$(auth "$1")" -X POST -H "$JS" --data-binary "$4" \
    "$B/act/modules?verb=$2&lang=text/javascript&$WALL&exec=public&kind=action&event=allow&$3"
  [ "$ST" = 201 ] || broken "deploy $2 -> $ST ${BODY:0:200}"
}
putcode() { # TOKEN ROUTE SRC
  req -H "$(auth "$1")" -X PUT -H "$JS" --data-binary "$3" "$B/act/$2/code"
  case "$ST" in 2??) : ;; *) broken "PUT $2/code -> $ST ${BODY:0:200}" ;; esac
}
resave() { # TOKEN ROUTE: the current code, written back unchanged
  local cur; cur="$(curl -gs -H "$(auth "$1")" "$B/act/$2/code")"
  case "$cur" in *"function invoke"*) putcode "$1" "$2" "$cur" ;; *) broken "GET $2/code: ${cur:0:120}" ;; esac
}
share() { # OWNER ROUTE SUB: a write grant on the verb
  local pol; pol="$(curl -gs -H "$(auth "$1")" "$B/act/$2/policy" | jq -c --arg s "sub:$3" '.write=["owner",$s]')"
  req -H "$(auth "$1")" -X PUT -H "$JA" --data-binary "$pol" "$B/act/$2/policy"
  [ "$ST" = 204 ] || broken "share $2 -> $ST ${BODY:0:160}"
}
put() { # TOKEN PATH BODY
  req -H "$(auth "$1")" -X PUT -H "$JA" -d "$3" "$B/act/$2"
  case "$ST" in 201|204) : ;; *) broken "PUT $2 -> $ST ${BODY:0:200}" ;; esac
}
plain() { put "$1" "$2" '{"k":"v"}'; } # no $policy at all
topic() { # TOKEN PATH PUBLISH-LIST|- [READ-LIST] [EXTRA]: a $policy, "-" leaves the publish list out
  local pub=; [ "$3" = - ] || pub="\"publish\":$3,"
  put "$1" "$2" "{\"k\":\"v\",\"\$policy\":{${5:-}$pub\"read\":${4:-[\"public\"]},\"write\":[\"owner\"],\"delete\":[\"owner\"]}}"
}
prop() { curl -gs -H "$(auth "$1")" "$B/act/$2" | jq -r --arg k "$3" '.[$k] // ""' 2>/dev/null; }
wait_prop() { # TOKEN PATH KEY: up to 10 s for a value
  local v=; for _ in $(seq 1 50); do v="$(prop "$1" "$2" "$3")"; [ -n "$v" ] && break; sleep 0.2; done; printf '%s' "$v"; }
reown() { # FROM TO PATH
  req -H "$(auth "$ADM")" -X POST -H "$JA" -d "{\"from\":\"$1\",\"to\":\"$2\",\"path\":\"$3\",\"subtree\":false}" "$B/admin/reown"
  [ "$ST" = 200 ] || broken "reown $3 -> $ST ${BODY:0:200}"
}
delegate() { # a delegated credential of ops held by agt: DT
  local g x id; g="$(curl -gs -X POST -H "$(auth "$OPS")" -H "$JA" --data '{"actor":"agt"}' "$B/act/tokens/grants")"
  id="$(printf '%s' "$g" | jq -r .id)"
  curl -gs -o /dev/null -X PATCH -H "$(auth "$OPS")" -H "$JA" --data '{"read_only":false}' "$B/act/tokens/grants/$id"
  x="$(curl -gs -X POST -H 'Content-Type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
    --data-urlencode "subject_token=$id" --data-urlencode 'subject_token_type=urn:restact:params:oauth:token-type:grant' \
    --data-urlencode "actor_token=$AGT" --data-urlencode 'actor_token_type=urn:ietf:params:oauth:token-type:access_token' \
    "$B/act/tokens/exchange")"
  DT="$(printf '%s' "$x" | jq -r '.access_token // ""')"
  [ -n "$DT" ] || broken "no delegated credential"
}

# ---- verbs ---------------------------------------------------------------------------------------
# Every publisher takes {"t": topic, "n": name, "d": data, "r": a route to compose}.
PUB='function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }'
VIA='function invoke(i){ return compose(JSON.parse(i).r, i); }'
WHY='function why(e){ return String(e && e.message || e).indexOf("forbidden") >= 0 ? "forbidden" : "other"; }'
CATCH="$WHY"' function invoke(i){ var a = JSON.parse(i); try { publish(a.t, a.n, a.d); } catch (e) { return "caught:" + why(e); } return "ok"; }'
PYCATCH='import json

def invoke(i):
    a = json.loads(i)
    try:
        publish(a["t"], a["n"], a["d"])
    except Exception as e:
        return "caught:forbidden" if "forbidden" in str(e) else "caught:other"
    return "ok"
'
# tries REC KEY TOPIC MARK [TOPIC MARK...]: publish to each topic and store the outcomes on REC, for a frame no caller reads.
tries() {
  local rec="$1" key="$2" list=; shift 2
  while [ $# -gt 0 ]; do list="${list}[\"$1\",\"$2\"],"; shift 2; done
  printf '%s function invoke(i){ var r = [%s].map(function(x){ try { publish(x[0], "note", JSON.stringify({m: x[1]})); return "ok"; } catch (e) { return why(e); } }); obj.setAt("%s", "%s", r.join(",")); return "ok"; }' \
    "$WHY" "${list%,}" "$rec" "$key"
}

# ---- publishes and what they leave ---------------------------------------------------------------
N=0; MK=
mark() { N=$((N+1)); MK="mk$N."; printf '%s %s %s\n' "$1" "$MK" "$3" >>"$MARKS/${2//\//_}"; } # adm|ref TOPIC LABEL
pubas() { # TOKEN ROUTE TOPIC MARK [COMPOSED-ROUTE] [EVENT]
  req -H "$(auth "$1")" -X POST -H "$JA" \
    -d "{\"t\":\"$3\",\"n\":\"${6:-note}\",\"d\":\"{\\\"m\\\":\\\"$4\\\"}\",\"r\":\"${5:-}\"}" "$B/act/$2"
}
admit() { # LABEL TOKEN ROUTE TOPIC [COMPOSED-ROUTE] [EVENT]
  mark adm "$4" "$1"; pubas "$2" "$3" "$4" "$MK" "${5:-}" "${6:-}"
  [ "$ST" = 200 ] && ok "$1: admitted" || bad "$1: wanted 200, got $ST ${BODY:0:240}"
}
refuse() { # LABEL TOKEN ROUTE TOPIC [COMPOSED-ROUTE] [EVENT]
  local got
  mark ref "$4" "$1"; pubas "$2" "$3" "$4" "$MK" "${5:-}" "${6:-}"
  got="$ST $(printf '%s' "$BODY" | jq -r '[.restact_code,.detail]|join("|")' 2>/dev/null)"
  [ "$got" = "403 forbidden|$REFUSED" ] && ok "$1: refused" || bad "$1: wanted 403 forbidden with the fixed detail, got $ST ${BODY:0:240}"
}
# sse TOKEN TOPIC MARK: the replay up to the frame that holds MARK, or what came within 10 s.
sse() {
  local pid; : >"$RUN_DIR/replay"
  curl -gsN --max-time 15 -H "$(auth "$1")" -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/$2" >"$RUN_DIR/replay" 2>/dev/null &
  pid=$!
  for _ in $(seq 1 100); do grep -qF "$3" "$RUN_DIR/replay" && { sleep 0.1; break; }; sleep 0.1; done
  kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
  cat "$RUN_DIR/replay"
}
idof() { printf '%s' "$1" | awk -v m="$2" 'BEGIN{RS="";FS="\n"} index($0,m){for(i=1;i<=NF;i++) if($i ~ /^id: /){sub(/^id: /,"",$i); print $i; exit}}'; }
# forget TOPIC: drop its marks. A publish to a path with nothing stored, or before the object is saved, reaches no one
# whatever was decided (ADR-0223 D6), so only the verb's answer counts there.
forget() { rm -f "$MARKS/${1//\//_}"; }
# trace LABEL READER TOPIC [TOKEN ROUTE]: one row for the admitted publishes since the last trace, one for each refused one.
# TOKEN and ROUTE make a closing publish: a refused one is shown absent only by an admitted one that arrives after it.
trace() {
  local f="$MARKS/${3//\//_}" out kind m what last='' lastkind='' missing='' proof=0
  if [ $# -gt 3 ]; then mark adm "$3" "the closing publish"; pubas "$4" "$5" "$3" "$MK"; fi
  [ -f "$f" ] || { bad "$1: nothing was published to $3"; return; }
  while read -r kind m what; do lastkind="$kind"; last="$m"; done <"$f"
  out="$(sse "$2" "$3" "$last")"
  while read -r kind m what; do
    [ "$kind" = adm ] || continue
    case "$out" in *"$m"*) : ;; *) missing="$missing [$what]" ;; esac
  done <"$f"
  if [ "$lastkind" != adm ]; then bad "$1: no admitted publish follows the refused ones"
  else
    case "$out" in *"$last"*) proof=1 ;; esac
    [ -z "$missing" ] && ok "$1: what was admitted replays" || bad "$1: not replayed:$missing"
  fi
  while read -r kind m what; do
    [ "$kind" = ref ] || continue
    if [ "$proof" = 0 ]; then bad "$what: no later event arrived, so its absence shows nothing"; continue; fi
    case "$out" in *"$m"*) bad "$what: a subscriber got the refused publish" ;; *) ok "$what: nothing reached a subscriber" ;; esac
  done <"$f"
  rm -f "$f"
}

# app P: the application's verbs and one of each member's.
app() {
  local p="$1"
  plain "$OPS" "$p-rooms"; plain "$OPS" "$p-rooms/1"
  dep "$OPS" "$p-rooms/{id}:say" "" "$PUB"
  dep "$OPS" "$p-rooms/{id}:relay" "" "$PUB"
  dep "$MIA" "$p-mia:say" "" "$PUB"
}

# ---- no list -------------------------------------------------------------------------------------
no_list() {
  local p="$1" t view
  say "[$p] an object with no publish list: its owner, and code its owner wrote"
  plain "$OPS" "$p-n1"; topic "$OPS" "$p-n2" -
  for t in "$p-n1" "$p-n2"; do
    admit  "[$p] $t: the owner through a member's verb" "$OPS" "$p-mia:say" "$t"
    admit  "[$p] $t: the owner's verb run by a member" "$MIA" "$p-rooms/1:say" "$t"
    admit  "[$p] $t: the owner's verb run without sign-in" "" "$p-rooms/1:say" "$t"
    refuse "[$p] $t: a member's verb run by that member" "$MIA" "$p-mia:say" "$t"
    refuse "[$p] $t: a member's verb run by another member" "$NOA" "$p-mia:say" "$t"
    refuse "[$p] $t: a member's verb run without sign-in" "" "$p-mia:say" "$t"
    trace  "[$p] $t" "$OPS" "$t" "$MIA" "$p-rooms/1:say"
  done
  view="$(curl -gs -H "$(auth "$OPS")" "$B/act/$p-n2?meta=policy" | jq -c .publish 2>/dev/null)"
  eq "[$p] the effective policy names the default" '["owner","code:owner"]' "$view"
  view="$(curl -gs -H "$(auth "$OPS")" "$B/act/$p-n2?meta=policy&raw=1" | jq -c '[has("read"),has("publish")]' 2>/dev/null)"
  eq "[$p] the raw policy leaves an unset list out" '[true,false]' "$view"
}

# ---- what a member with verbs of their own can try -----------------------------------------------
attempts() {
  local p="$1" t c n want id
  say "[$p] a member who deploys verbs, against the owner's code and against one verb of it"
  c="$p-c1"; n="$p-c2"
  topic "$OPS" "$c" '["code:owner"]'; topic "$OPS" "$n" "[{\"code\":\"owner\",\"verb\":\"$p-rooms/{id}:say\"}]"
  plain "$MIA" "$p-rooms/m1"; dep "$MIA" "$p-rooms/m1:say" "" "$PUB"
  dep "$MIA" "$p-mia:via" "calls=$p-rooms/1:say" "$VIA"
  dep "$OPS" "$p-rooms/{id}:run" "calls=$p-mia:say" "$VIA"
  dep "$MIA" "$p-mia:asowner" "runs_as=owner" "$PUB"
  dep "$MIA" "$p-mia:http" "http=true" 'function handle(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return {status: 200, body: "ok"}; }'
  for t in "$c" "$n"; do
    admit  "[$p] $t: the owner's verb" "$MIA" "$p-rooms/1:say" "$t"
    refuse "[$p] $t: a verb of the same name elsewhere" "$MIA" "$p-mia:say" "$t"
    refuse "[$p] $t: a definition that shadows the owner's" "$MIA" "$p-rooms/m1:say" "$t"
    refuse "[$p] $t: the owner running the shadow" "$OPS" "$p-rooms/m1:say" "$t"
    admit  "[$p] $t: a member's verb that composes the owner's" "$MIA" "$p-mia:via" "$t" "$p-rooms/1:say"
    refuse "[$p] $t: a member's verb the owner's verb composes" "$MIA" "$p-rooms/1:run" "$t" "$p-mia:say"
    refuse "[$p] $t: a member's runs_as=owner verb" "$MIA" "$p-mia:asowner" "$t"
    refuse "[$p] $t: a member's HTTP verb" "$MIA" "$p-mia:http" "$t"
  done
  admit  "[$p] another verb of the owner, where any of their code may" "$MIA" "$p-rooms/1:relay" "$c"
  refuse "[$p] another verb of the owner, where one is named" "$MIA" "$p-rooms/1:relay" "$n"

  # A frame no caller waits for: its verb stores what each publish answered. The first topic is the member's own.
  plain "$MIA" "$p-own"; plain "$MIA" "$p-res"; plain "$MIA" "$p-trig"
  local k args
  want="ok,forbidden,forbidden"
  for k in hook sched sub; do
    mark adm "$p-own" "[$p] a member's $k to their own topic"; args=("$p-own" "$MK")
    mark ref "$c" "[$p] $c: a member's $k"; args+=("$c" "$MK")
    mark ref "$n" "[$p] $n: a member's $k"; args+=("$n" "$MK")
    case "$k" in
      hook)  dep "$MIA" "$p-mh/{id}:onCreate" "" "$(tries "$p-res" "$k" "${args[@]}")"; plain "$MIA" "$p-mh/1" ;;
      sched) dep "$MIA" "$p-mia:tick" "" "$(tries "$p-res" "$k" "${args[@]}")"
             id="$(curl -gs -X POST -H "$(auth "$MIA")" -H "$JA" -d "{\"target\":\"$p-mia:tick\",\"intervalSeconds\":1}" "$B/act/schedules" | jq -r .id)" ;;
      sub)   dep "$MIA" "$p-mia:on" "" "$(tries "$p-res" "$k" "${args[@]}")"
             curl -gs -o /dev/null -X POST -H "$(auth "$MIA")" -H "$JA" -d "{\"topic\":\"$p-trig\",\"target\":\"$p-mia:on\",\"event\":\"note\"}" "$B/act/subscriptions"
             pubas "$MIA" "$p-mia:say" "$p-trig" go ;;
    esac
    eq "[$p] a member's $k publishes to their own topic only" "$want" "$(wait_prop "$MIA" "$p-res" "$k")"
    [ "$k" = sched ] && curl -gs -o /dev/null -X DELETE -H "$(auth "$MIA")" "$B/act/schedules/$id"
  done
  trace "[$p] a member's own topic" "$MIA" "$p-own"
  trace "[$p] $c" "$OPS" "$c" "$MIA" "$p-rooms/1:say"; trace "[$p] $n" "$OPS" "$n" "$MIA" "$p-rooms/1:say"
}

# ---- whose code it is ----------------------------------------------------------------------------
authorship() {
  local p="$1" t
  say "[$p] code another credential saved is not the owner's until the owner saves it"
  dep "$OPS" "$p-w:say" "" "$PUB"; share "$OPS" "$p-w:say" mia
  topic "$NOA" "$p-w1" '["code:sub:ops"]'; topic "$NOA" "$p-w2" "[{\"code\":\"sub:ops\",\"verb\":\"$p-w:say\"}]"
  for t in "$p-w1" "$p-w2"; do admit "[$p] $t: as its owner deployed it" "$MIA" "$p-w:say" "$t"; done
  putcode "$MIA" "$p-w:say" "$PUB"
  for t in "$p-w1" "$p-w2"; do
    refuse "[$p] $t: saved through a write grant" "$MIA" "$p-w:say" "$t"
    refuse "[$p] $t: the same, run by the verb's owner" "$OPS" "$p-w:say" "$t"
  done
  resave "$OPS" "$p-w:say"
  for t in "$p-w1" "$p-w2"; do admit "[$p] $t: saved again by its owner" "$MIA" "$p-w:say" "$t"; done
  delegate; putcode "$DT" "$p-w:say" "$PUB"
  for t in "$p-w1" "$p-w2"; do refuse "[$p] $t: saved with a delegated credential" "$MIA" "$p-w:say" "$t"; done
  resave "$OPS" "$p-w:say"
  for t in "$p-w1" "$p-w2"; do admit "[$p] $t: the owner's own save ends that" "$MIA" "$p-w:say" "$t"; trace "[$p] $t" "$NOA" "$t"; done

  say "[$p] a route its owner gave up"
  dep "$OPS" "$p-d:say" "" "$PUB"
  # sub:noa is there for the closing publish, once nobody's code matches the other entry.
  topic "$NOA" "$p-d1" '["code:sub:ops","sub:noa"]'; topic "$NOA" "$p-d2" "[{\"code\":\"sub:ops\",\"verb\":\"$p-d:say\"},\"sub:noa\"]"
  for t in "$p-d1" "$p-d2"; do admit "[$p] $t: before" "$MIA" "$p-d:say" "$t"; done
  req -H "$(auth "$OPS")" -X DELETE "$B/act/$p-d:say/code"
  case "$ST" in 2??) : ;; *) broken "delete $p-d:say -> $ST" ;; esac
  dep "$MIA" "$p-d:say" "" "$PUB"
  for t in "$p-d1" "$p-d2"; do refuse "[$p] $t: the route taken by a member" "$MIA" "$p-d:say" "$t"; trace "[$p] $t" "$NOA" "$t" "$NOA" "$p-mia:say"; done
}

ownership_moves() {
  local p="$1" t
  say "[$p] a topic and a verb moved to another owner"
  dep "$NOA" "$p-noa:say" "" "$PUB"
  topic "$OPS" "$p-o1" '["code:owner"]'
  admit  "[$p] the owner's code" "$MIA" "$p-rooms/1:say" "$p-o1"
  refuse "[$p] the next owner's code, before the move" "$MIA" "$p-noa:say" "$p-o1"
  trace  "[$p] before the topic moves" "$MIA" "$p-o1" "$MIA" "$p-rooms/1:say"
  reown ops noa "$p-o1"
  refuse "[$p] the old owner's code, after the move" "$MIA" "$p-rooms/1:say" "$p-o1"
  admit  "[$p] the new owner's code" "$MIA" "$p-noa:say" "$p-o1"
  trace  "[$p] after the topic moves" "$MIA" "$p-o1"

  plain "$OPS" "$p-ov"; dep "$OPS" "$p-ov:say" "" "$PUB"
  # sub:mia is there for the closing publish; noa makes every call that is judged.
  topic "$MIA" "$p-o2" '["code:sub:ops","sub:mia"]'; topic "$MIA" "$p-o3" '["code:sub:noa","sub:mia"]'
  topic "$MIA" "$p-o4" "[{\"code\":\"sub:ops\",\"verb\":\"$p-ov:say\"},\"sub:mia\"]"
  for t in "$p-o2" "$p-o4"; do admit "[$p] $t: the verb before it moves" "$NOA" "$p-ov:say" "$t"; done
  reown ops noa "$p-ov"
  for t in "$p-o2" "$p-o4"; do refuse "[$p] $t: the moved verb is not the old owner's" "$NOA" "$p-ov:say" "$t"; done
  refuse "[$p] $p-o3: nor the new owner's, who has not saved it" "$NOA" "$p-ov:say" "$p-o3"
  resave "$NOA" "$p-ov:say"
  admit  "[$p] $p-o3: the new owner's once saved" "$NOA" "$p-ov:say" "$p-o3"
  for t in "$p-o2" "$p-o3" "$p-o4"; do trace "[$p] $t" "$MIA" "$t" "$MIA" "$p-mia:say"; done
}

# ---- entries that name a route or a principal ----------------------------------------------------
named_entries() {
  local p="$1" q any t k
  say "[$p] an entry with a route names one definition by one author"
  q="$p-q1"; any="$p-q2"
  topic "$NOA" "$q" "[{\"code\":\"sub:ops\",\"verb\":\"$p-rooms/{id}:say\"}]"; topic "$NOA" "$any" '["code:sub:ops"]'
  plain "$OPS" "$p-rooms/42"; dep "$OPS" "$p-rooms/42:say" "" "$PUB"
  admit  "[$p] the definition, at an object of its own" "$MIA" "$p-rooms/1:say" "$q"
  admit  "[$p] the definition, at an object nobody stored" "$MIA" "$p-rooms/7:say" "$q"
  refuse "[$p] the author's other definition at one object" "$MIA" "$p-rooms/42:say" "$q"
  admit  "[$p] the same, where any of their code may" "$MIA" "$p-rooms/42:say" "$any"
  refuse "[$p] the topic's own owner, whom the list leaves out" "$NOA" "$p-noa:say" "$q"
  putcode "$OPS" "$p-rooms/%7Bid%7D:say" "$PUB"
  admit  "[$p] the definition after its author saves it again" "$MIA" "$p-rooms/1:say" "$q"
  dep "$OPS" "$p-halls/{room}:say" "" "$PUB"
  topic "$NOA" "$p-q3" "[{\"code\":\"sub:ops\",\"verb\":\"$p-halls/{id}:say\"}]"
  admit  "[$p] the name of a variable in the route does not matter" "$MIA" "$p-halls/1:say" "$p-q3"
  refuse "[$p] another definition on that topic" "$MIA" "$p-rooms/1:say" "$p-q3"
  refuse "[$p] a member's code where the author's may" "$MIA" "$p-mia:say" "$any"
  trace "[$p] $q" "$NOA" "$q" "$MIA" "$p-rooms/1:say"; trace "[$p] $any" "$NOA" "$any" "$MIA" "$p-rooms/1:say"
  trace "[$p] $p-q3" "$NOA" "$p-q3" "$MIA" "$p-halls/1:say"

  say "[$p] an entry with a principal wants the author's code run as that principal"
  t="$p-board"; k="$p-byops"
  topic "$OPS" "$t" '[{"code":"sub:ops","principal":"group:team"}]'; topic "$OPS" "$k" '[{"code":"sub:ops","principal":"sub:ops"}]'
  dep "$OPS" "$p-rooms/{id}:asops" "runs_as=owner" "$PUB"
  admit  "[$p] a team member through the author's verb" "$MIA" "$p-rooms/1:say" "$t"
  refuse "[$p] someone outside the team through it" "$NOA" "$p-rooms/1:say" "$t"
  refuse "[$p] a team member through their own verb" "$MIA" "$p-mia:say" "$t"
  refuse "[$p] a team member through a verb that runs as its owner" "$MIA" "$p-rooms/1:asops" "$t"
  admit  "[$p] that verb, where the owner is the principal" "$MIA" "$p-rooms/1:asops" "$k"
  refuse "[$p] a verb that runs as the member, there" "$MIA" "$p-rooms/1:say" "$k"
  # A hook and a firing run as whoever registered them, by subject alone, whoever caused them.
  local id sid args
  plain "$OPS" "$p-ores"; plain "$OPS" "$p-oh"
  for id in hook sched; do
    mark ref "$t" "[$p] the author's $id on the team's topic"; args=("$t" "$MK")
    mark adm "$k" "[$p] the author's $id on their own"; args+=("$k" "$MK")
    if [ "$id" = hook ]; then
      dep "$OPS" "$p-oh/{id}:onCreate" "" "$(tries "$p-ores" "$id" "${args[@]}")"
      topic "$MIA" "$p-oh/1" - # a hook runs only for an object its registrant may read
    else
      dep "$OPS" "$p-tick:go" "" "$(tries "$p-ores" "$id" "${args[@]}")"
      sid="$(curl -gs -X POST -H "$(auth "$OPS")" -H "$JA" -d "{\"target\":\"$p-tick:go\",\"intervalSeconds\":1}" "$B/act/schedules" | jq -r .id)"
    fi
    eq "[$p] the author's $id runs as the author, in no group" "forbidden,ok" "$(wait_prop "$OPS" "$p-ores" "$id")"
    [ "$id" = sched ] && curl -gs -o /dev/null -X DELETE -H "$(auth "$OPS")" "$B/act/schedules/$sid"
  done
  trace "[$p] $t" "$OPS" "$t" "$MIA" "$p-rooms/1:say"; trace "[$p] $k" "$OPS" "$k"
}

# ---- verbs that belong to nobody who signs in ----------------------------------------------------
native_and_seeded() {
  local p="$1" t=sd/room out
  # latef/1 is seeded, so the anonymous principal owns both it and the native verb: only the rule keeps them apart.
  say "[$p] a native verb is nobody's code"
  req -H "$(auth "$OPS")" -X POST -H "$JA" -d '{"op":"publish"}' "$B/act/late/1:act"
  eq "[$p] a native verb of the same owner as the topic" "403 $REFUSED" "$ST $(printf '%s' "$BODY" | jq -r .detail 2>/dev/null)"
  req -H "$(auth "")" -X POST -H "$JA" -d '{"op":"publish"}' "$B/act/late/1:act"
  eq "[$p] control: the same call by the topic's owner" 200 "$ST"
  # The native event has no mark, so the owner's next event ends the read and the ones before it are counted.
  pubas "" "$p-mia:say" latef/1 "after-native."
  out="$(sse "$OPS" latef/1 "after-native.")"
  case "$out" in *after-native.*) ok "[$p] the owner's next event arrives" ;; *) bad "[$p] the owner's next event did not arrive: $ST" ;; esac
  eq "[$p] of the two native publishes only the admitted one arrives" 1 "$(printf '%s\n' "$out" | grep -c '^event: ping')"

  say "[$p] a seeded verb is its topic owner's code while nobody replaced it"
  admit  "[$p] the seeded verb run by a member" "$MIA" "sd/x:pub" "$t"
  refuse "[$p] a member's verb on the seeded object" "$MIA" "$p-mia:say" "$t"
  refuse "[$p] the application's verb on the seeded object" "$MIA" "$p-rooms/1:say" "$t"
  trace  "[$p] the seeded object" "$MIA" "$t" "$MIA" "sd/x:pub"
  plain "$OPS" "$p-ns"
  refuse "[$p] the seeded verb on an object someone owns" "$MIA" "sd/x:pub" "$p-ns"
  admit  "[$p] control: the owner's verb there" "$MIA" "$p-rooms/1:say" "$p-ns"
  trace  "[$p] an object someone owns" "$OPS" "$p-ns"
}

# ---- paths with nothing stored, and anchors ------------------------------------------------------
nothing_stored() {
  local p="$1" t at; t="$p-e1"
  say "[$p] a path with nothing stored has no owner"
  refuse "[$p] whoever will own it" "$OPS" "$p-rooms/1:say" "$t"
  refuse "[$p] a member through the application's verb" "$MIA" "$p-rooms/1:say" "$t"
  refuse "[$p] a caller who did not sign in" "" "$p-rooms/1:say" "$t"
  forget "$t"; plain "$OPS" "$t"
  refuse "[$p] a member's own code once the object exists" "$MIA" "$p-mia:say" "$t"
  admit  "[$p] the same verb once the object exists" "$MIA" "$p-rooms/1:say" "$t"
  trace  "[$p] the path once it exists" "$OPS" "$t"

  say "[$p] an anchor governs the paths below it"
  topic "$OPS" "$p-an" - '["public"]' '"inherit":true,'
  t="$p-an/x"
  for at in "nothing stored" "the object stored"; do
    refuse "[$p] below an anchor without a list, $at: a member's own code" "$MIA" "$p-mia:say" "$t"
    admit  "[$p] $at: the anchor's owner" "$OPS" "$p-mia:say" "$t"
    admit  "[$p] $at: code the anchor's owner wrote" "$MIA" "$p-rooms/1:say" "$t"
    [ "$at" = "nothing stored" ] && { forget "$t"; plain "$OPS" "$t"; }
  done
  trace "[$p] a path below the anchor" "$OPS" "$t"
  topic "$OPS" "$p-ac" '["code:owner"]' '["public"]' '"inherit":true,'
  plain "$OPS" "$p-ac/in"; topic "$OPS" "$p-ac/own" -
  refuse "[$p] below an anchor with a list: the owner through a member's verb" "$OPS" "$p-mia:say" "$p-ac/in"
  admit  "[$p] below it: the owner's code" "$MIA" "$p-rooms/1:say" "$p-ac/in"
  admit  "[$p] an object with its own policy takes the host's default, not the anchor's list" "$OPS" "$p-mia:say" "$p-ac/own"
  refuse "[$p] and that default keeps a member's code out" "$MIA" "$p-mia:say" "$p-ac/own"
  trace "[$p] $p-ac/in" "$OPS" "$p-ac/in"; trace "[$p] $p-ac/own" "$OPS" "$p-ac/own" "$MIA" "$p-rooms/1:say"
}

# ---- objects a call just made --------------------------------------------------------------------
just_created() { # P composed|- : at atomic-invocation a composed frame shares the call's writes, so that case is left out
  local p="$1" t
  say "[$p] an object the running call makes belongs to its caller"
  dep "$NOA" "$p-noa:other" "" "$PUB"
  dep "$OPS" "$p-mk/{id}:make" "" 'function invoke(i){ var a = JSON.parse(i); obj.set("k", "v"); publish(a.t, a.n, a.d); return "ok"; }'
  dep "$OPS" "$p-mk/{id}:makeat" "" 'function invoke(i){ var a = JSON.parse(i); obj.setAt(a.t, "k", "v"); publish(a.t, a.n, a.d); return "ok"; }'
  dep "$OPS" "$p-mk/{id}:makehttp" "http=true" 'function handle(i){ var a = JSON.parse(i); obj.setAt(a.t, "k", "v"); publish(a.t, a.n, a.d); return {status: 200, body: "ok"}; }'
  admit "[$p] a verb that creates its own object" "$MIA" "$p-mk/b1:make" "$p-mk/b1"
  admit "[$p] a verb that creates another object" "$MIA" "$p-mk/b1:makeat" "$p-made/1"
  admit "[$p] an HTTP verb that creates another object" "$MIA" "$p-mk/b1:makehttp" "$p-made/2"
  # A buffered set is saved when the frame ends, after the event; at atomic-invocation setAt is buffered too.
  forget "$p-mk/b1"; [ "$2" = composed ] || forget "$p-made/1"
  for t in "$p-mk/b1" "$p-made/1" "$p-made/2"; do
    refuse "[$p] $t: someone else's verb right after" "$NOA" "$p-noa:other" "$t"
    admit  "[$p] $t: its owner, once it is saved" "$MIA" "$p-rooms/1:say" "$t"
    trace  "[$p] $t" "$MIA" "$t"
    eq "[$p] $t belongs to the caller" mia "$(curl -gs -H "$(auth "$MIA")" "$B/act/$t?meta=policy" | jq -r .owner 2>/dev/null)"
  done
  [ "$2" = composed ] || return 0
  dep "$OPS" "$p-mk/{id}:pair" "calls=$p-rooms/1:say" "$WHY"' function invoke(i){ var a = JSON.parse(i), r = "ok"; obj.set("k", "v"); try { compose(a.r, JSON.stringify({t: a.t, n: a.n, d: a.c})); } catch (e) { r = why(e); } publish(a.t, a.n, a.d); return "child:" + r; }'
  t="$p-mk/b2"
  req -H "$(auth "$MIA")" -X POST -H "$JA" \
    -d "{\"t\":\"$t\",\"n\":\"note\",\"d\":\"{}\",\"c\":\"{}\",\"r\":\"$p-rooms/1:say\"}" "$B/act/$t:pair"
  eq "[$p] the parent's unsaved object is not there for a verb it composes" "200 child:forbidden" "$ST $BODY"
  refuse "[$p] $t: someone else's verb once it is saved" "$NOA" "$p-noa:other" "$t"
  admit  "[$p] $t: the composed verb once it is saved" "$MIA" "$p-rooms/1:say" "$t"
  trace "[$p] $t" "$MIA" "$t"
}

# ---- a refused publish leaves no trace -----------------------------------------------------------
live_has() { for _ in $(seq 1 50); do grep -qF "$1" "$RUN_DIR/live" 2>/dev/null && return 0; sleep 0.2; done; return 1; }
span() { # STREAM FROM-MARK TO-MARK: how far apart their ids are
  local a b; a="$(idof "$1" "$2")"; b="$(idof "$1" "$3")"
  [ -n "$a" ] && [ -n "$b" ] && echo "$((b - a))"
}
no_trace() { # P in-process|isolated
  local p="$1" t out a b c r want up=0
  say "[$p] a refused publish changes no ring, number, stream or subscription"
  t="$p-t1"; topic "$OPS" "$t" '["code:owner"]'
  dep "$MIA" "$p-mia:quiet" "" 'function invoke(i){ return "ok"; }'
  : >"$RUN_DIR/live"
  curl -gsN --max-time 120 -H "$(auth "$NOA")" -H 'Accept: text/event-stream' "$B/act/$t" >"$RUN_DIR/live" 2>/dev/null &
  STREAM=$!
  for _ in $(seq 1 20); do
    pubas "$MIA" "$p-rooms/1:say" "$t" warm.
    for _ in 1 2 3 4 5; do grep -q 'warm\.' "$RUN_DIR/live" && { up=1; break 2; }; sleep 0.1; done
  done
  eq "[$p] the live stream is open" 1 "$up"
  admit  "[$p] one before" "$MIA" "$p-rooms/1:say" "$t"; a="$MK"
  refuse "[$p] a member's code" "$MIA" "$p-mia:say" "$t"; r="$MK"
  refuse "[$p] and again" "$NOA" "$p-mia:say" "$t"
  admit  "[$p] one after" "$MIA" "$p-rooms/1:say" "$t"; b="$MK"
  live_has "$b" && ok "[$p] the live stream gets the one after" || bad "[$p] the live stream did not get the admitted event"
  grep -qF "$r" "$RUN_DIR/live" && bad "[$p] the live stream got the refused event" || ok "[$p] the live stream got nothing between"
  stop_stream
  # Each worker run reserves a number of its own, so there the measure is the same two calls to a verb that publishes nothing.
  pubas "$MIA" "$p-mia:quiet" "$t" none; pubas "$NOA" "$p-mia:quiet" "$t" none
  admit  "[$p] one after two calls that publish nothing" "$MIA" "$p-rooms/1:say" "$t"; c="$MK"
  out="$(sse "$OPS" "$t" "$c")"
  want=1; [ "$2" = isolated ] && want="$(span "$out" "$b" "$c")"
  eq "[$p] a refused publish takes no number" "${want:-an id for each event}" "$(span "$out" "$a" "$b")"
  trace "[$p] $t" "$OPS" "$t"

  # The host's gap between two firings is a minute here, so an event that took the firing would hide the real one.
  t="$p-t2"; topic "$OPS" "$t" '["code:owner"]'; plain "$OPS" "$p-seen"
  dep "$OPS" "$p-seen:on" "" 'function invoke(i){ obj.set("got", (obj.get("got") || "") + i); return "ok"; }'
  curl -gs -o /dev/null -X POST -H "$(auth "$OPS")" -H "$JA" -d "{\"topic\":\"$t\",\"target\":\"$p-seen:on\",\"event\":\"note\"}" "$B/act/subscriptions"
  refuse "[$p] a forged event a subscribed verb would repeat" "$MIA" "$p-mia:say" "$t"; r="$MK"
  admit  "[$p] the real event" "$MIA" "$p-rooms/1:say" "$t"; a="$MK"
  out="$(wait_prop "$OPS" "$p-seen" got)"
  case "$out" in *"$a"*) ok "[$p] the subscribed verb runs for the real event at once" ;; *) bad "[$p] the subscribed verb did not see the real event: ${out:0:200}" ;; esac
  case "$out" in *"$r"*) bad "[$p] the subscribed verb ran for the forged event" ;; *) ok "[$p] the subscribed verb never ran for the forged one" ;; esac
  trace "[$p] $t" "$OPS" "$t"
}

# ---- what a refused publish answers --------------------------------------------------------------
answer() { pubas "$1" "$2" "$3" "$4"; printf '%s %s' "$ST" "$BODY" | sed "s#$3#<topic>#g"; }
answers() {
  local p="$1" stored empty
  say "[$p] a caller who may not read an object learns nothing from a refusal"
  topic "$OPS" "$p-h1" '["code:owner"]' '["owner"]'
  mark ref "$p-h1" "[$p] a hidden object"
  stored="$(answer "$MIA" "$p-mia:say" "$p-h1" "$MK")"; empty="$(answer "$MIA" "$p-mia:say" "$p-h0" "$MK")"
  eq "[$p] a hidden object answers as an empty path does" "$empty" "$stored"
  case "$stored" in "403 "*'"forbidden"'*) ok "[$p] which is forbidden" ;; *) bad "[$p] wanted forbidden, got ${stored:0:240}" ;; esac
  admit "[$p] control: the owner's code on the hidden object" "$MIA" "$p-rooms/1:say" "$p-h1"
  trace "[$p] $p-h1" "$OPS" "$p-h1"
  topic "$OPS" "$p-ha" '["code:owner"]' '["owner"]' '"inherit":true,'; plain "$OPS" "$p-ha/x"
  mark ref "$p-ha/x" "[$p] an object below an anchor the caller may not read"
  stored="$(answer "$MIA" "$p-mia:say" "$p-ha/x" "$MK")"; empty="$(answer "$MIA" "$p-mia:say" "$p-ha/y" "$MK")"
  eq "[$p] below an unreadable anchor the two answers are the same" "$empty" "$stored"
  case "$stored" in "404 "*'"not-found"'*) ok "[$p] and are not-found" ;; *) bad "[$p] wanted not-found, got ${stored:0:240}" ;; esac
  admit "[$p] control: the owner's code below that anchor" "$MIA" "$p-rooms/1:say" "$p-ha/x"
  trace "[$p] $p-ha/x" "$OPS" "$p-ha/x"
}

# ---- a chat --------------------------------------------------------------------------------------
chat() {
  local p="$1" lang room inbox new; room="$p-chat/main"; inbox="$p-inbox/noa"; new="$p-chat/new"
  say "[$p] a member's own verb cannot speak in the application's rooms"
  topic "$OPS" "$room" '["code:owner"]'; topic "$OPS" "$inbox" '["code:owner"]' '["owner","sub:noa"]'
  admit  "[$p] a message through the application" "$MIA" "$p-rooms/1:say" "$room" "" message
  refuse "[$p] a forged message" "$MIA" "$p-mia:say" "$room" "" message
  refuse "[$p] a forged arrival" "$MIA" "$p-mia:say" "$room" "" arrived
  admit  "[$p] a private message through the application" "$MIA" "$p-rooms/1:say" "$inbox" "" message
  refuse "[$p] a forged private message" "$MIA" "$p-mia:say" "$inbox" "" message
  trace  "[$p] the inbox its member reads" "$NOA" "$inbox" "$MIA" "$p-rooms/1:say"
  dep "$OPS" "$p-chat:open" "" 'function invoke(i){ var a = JSON.parse(i); obj.setAt(a.t, "k", "v"); publish(a.t, a.n, a.d); return "ok"; }'
  admit  "[$p] a room the application opens and speaks in" "$OPS" "$p-chat:open" "$new" "" message
  refuse "[$p] a forged message in the room made a moment before" "$MIA" "$p-mia:say" "$new" "" message
  # The room stores no policy, so only its owner reads it.
  trace  "[$p] the new room" "$OPS" "$new" "$MIA" "$p-rooms/1:say"
  dep "$MIA" "$p-mia:js" "" "$CATCH"
  req -H "$(auth "$MIA")" -X POST -H "$PYC" --data-binary "$PYCATCH" \
    "$B/act/modules?verb=$p-mia:py&lang=text/x-python&$WALL&exec=public&kind=action&event=allow"
  [ "$ST" = 201 ] || broken "deploy $p-mia:py -> $ST ${BODY:0:200}"
  for lang in js py; do
    mark ref "$room" "[$p] a forging $lang verb that catches the refusal"
    pubas "$MIA" "$p-mia:$lang" "$room" "$MK" "" message
    eq "[$p] a $lang verb can catch the refusal" "200 caught:forbidden" "$ST $BODY"
    plain "$MIA" "$p-$lang"; mark adm "$p-$lang" "[$p] the $lang verb on its owner's topic"
    pubas "$MIA" "$p-mia:$lang" "$p-$lang" "$MK"
    eq "[$p] control: the $lang verb publishes on its owner's topic" "200 ok" "$ST $BODY"
    trace "[$p] $p-$lang" "$MIA" "$p-$lang"
  done
  trace "[$p] the room" "$NOA" "$room" "$MIA" "$p-rooms/1:say"
}

# ---- events for the open streams only (ADR-0233) --------------------------------------------------
EPH='function invoke(i){ var a = JSON.parse(i); publishEphemeral(a.t, a.n, a.d); return "ok"; }'
EPHHTTP='function handle(i){ var a = JSON.parse(i); publishEphemeral(a.t, a.n, a.d); return {status: 200, body: "ok"}; }'
EPHJS="$WHY"' function invoke(i){ var a = JSON.parse(i); try { publishEphemeral(a.t, a.n, a.d); } catch (e) { return "caught:" + why(e); } return "ok"; }'
EPHPY="$(printf '%s' "$PYCATCH" | sed 's/publish(/publish_ephemeral(/')"$'\n'
frame_of() { awk -v m="$1" 'BEGIN{RS=""} index($0,m){print; exit}' "$RUN_DIR/live"; } # MARK: its frame on the live stream
ephemeral() { # the live stream is the only witness: a refused event is shown absent by a later one that arrives
  local p="$1" t lang who tok up=0 refs='' got='' e f k out
  say "[$p] an ephemeral event meets the same publish list"
  t="$p-e1"; topic "$OPS" "$t" '["code:owner"]'
  dep "$OPS" "$p-rooms/{id}:type" "" "$EPH"; dep "$MIA" "$p-mia:type" "" "$EPH"; dep "$MIA" "$p-mia:typehttp" "http=true" "$EPHHTTP"
  for who in ops mia; do
    tok="$OPS"; [ "$who" = mia ] && tok="$MIA"
    dep "$tok" "$p-$who:ejs" "" "$EPHJS"
    req -H "$(auth "$tok")" -X POST -H "$PYC" --data-binary "$EPHPY" \
      "$B/act/modules?verb=$p-$who:epy&lang=text/x-python&$WALL&exec=public&kind=action&event=allow"
    [ "$ST" = 201 ] || broken "deploy $p-$who:epy -> $ST ${BODY:0:200}"
  done
  : >"$RUN_DIR/live"
  curl -gsN --max-time 120 -H "$(auth "$NOA")" -H 'Accept: text/event-stream' "$B/act/$t?ephemeral=1" >"$RUN_DIR/live" 2>/dev/null &
  STREAM=$!
  for _ in $(seq 1 20); do
    pubas "$MIA" "$p-rooms/1:type" "$t" warm.
    for _ in 1 2 3 4 5; do grep -q 'warm\.' "$RUN_DIR/live" && { up=1; break 2; }; sleep 0.1; done
  done
  eq "[$p] the stream that asked hears the owner's verb" 1 "$up"
  refuse "[$p] ephemeral: a member's verb" "$MIA" "$p-mia:type" "$t"; refs="$refs $MK"
  refuse "[$p] ephemeral: the owner through a member's verb" "$OPS" "$p-mia:type" "$t"; refs="$refs $MK"
  refuse "[$p] ephemeral: a member's verb run without sign-in" "" "$p-mia:type" "$t"; refs="$refs $MK"
  refuse "[$p] ephemeral: a member's HTTP verb" "$MIA" "$p-mia:typehttp" "$t"; refs="$refs $MK"
  for lang in js py; do
    mark ref "$t" "$lang"; refs="$refs $MK"; pubas "$MIA" "$p-mia:e$lang" "$t" "$MK"
    eq "[$p] ephemeral: a $lang verb can catch the refusal" "200 caught:forbidden" "$ST $BODY"
  done
  for lang in js py; do
    mark adm "$t" "$lang"; e="$MK"; pubas "$NOA" "$p-ops:e$lang" "$t" "$MK"
    eq "[$p] ephemeral: the owner's $lang verb run by another" "200 ok" "$ST $BODY"
    live_has "$e" && ok "[$p] ephemeral: the $lang event arrives" || bad "[$p] ephemeral: the $lang event did not arrive"
  done
  admit "[$p] ephemeral: the owner's verb run without sign-in" "" "$p-rooms/1:type" "$t"
  live_has "$MK" && ok "[$p] ephemeral: and it arrives last" || bad "[$p] ephemeral: the closing event did not arrive"
  for f in $refs; do grep -qF "$f" "$RUN_DIR/live" && got="$got $f"; done
  live_has "$MK" && eq "[$p] ephemeral: no refused event reached the stream" "" "$got" || bad "[$p] ephemeral: no later event, so the absence shows nothing"
  f="$(frame_of "$e")"
  case "$f" in 'id:'*|*$'\nid:'*|'') bad "[$p] ephemeral: wanted a frame without an id, got '$f'" ;; *) ok "[$p] ephemeral: the frame has no id" ;; esac
  case "$f" in *'"$publisher":{"kind":"verb","verb":"'"$p-ops:epy"'"}'*) ok "[$p] ephemeral: the frame names its publisher" ;; *) bad "[$p] ephemeral: no publisher in '$f'" ;; esac
  stop_stream; forget "$t"
  admit "[$p] a kept event behind them" "$MIA" "$p-rooms/1:say" "$t"; k="$MK"
  out="$(sse "$OPS" "$t?ephemeral=1" "$k")"
  case "$out" in *"$k"*) ok "[$p] the kept event replays" ;; *) bad "[$p] the kept event does not replay" ;; esac
  case "$out" in *warm.*|*"$e"*) bad "[$p] an ephemeral event was replayed" ;; *"$k"*) ok "[$p] no ephemeral event does" ;; *) bad "[$p] nothing replayed, so the absence shows nothing" ;; esac
  forget "$t"
}

# ---- the host's default --------------------------------------------------------------------------
default_author() { # P: RESTACT_EVENT_PUBLISH_DEFAULT=code:sub:ops and an 8 KiB event budget for one call
  local p="$1" t
  say "[$p] a default of one author, wherever an object says nothing"
  app "$p"
  plain "$MIA" "$p-v1"; topic "$MIA" "$p-v2" -; topic "$MIA" "$p-v3" '["public"]'
  topic "$MIA" "$p-va" - '["public"]' '"inherit":true,'
  for t in "$p-v1" "$p-v2" "$p-va/x" "$p-v0"; do
    admit  "[$p] $t: the application's verb" "$NOA" "$p-rooms/1:say" "$t"
    refuse "[$p] $t: the object's owner through their own verb" "$MIA" "$p-mia:say" "$t"
    case "$t" in "$p-va/x"|"$p-v0")
      forget "$t"; plain "$MIA" "$t"
      admit  "[$p] $t, stored: the application's verb" "$NOA" "$p-rooms/1:say" "$t"
      refuse "[$p] $t, stored: its owner through their own verb" "$MIA" "$p-mia:say" "$t" ;;
    esac
    trace  "[$p] $t" "$MIA" "$t" "$MIA" "$p-rooms/1:say"
  done
  admit "[$p] a list of public opens one object" "$NOA" "$p-mia:say" "$p-v3"; trace "[$p] $p-v3" "$MIA" "$p-v3"
  eq "[$p] an owner reads the default back" '["code:sub:ops"]' "$(curl -gs -H "$(auth "$MIA")" "$B/act/$p-v2?meta=policy" | jq -c .publish 2>/dev/null)"

  # Sixteen events of 1 KiB pass the budget. Refused ones do not count, so the caller's own event still fits.
  dep "$MIA" "$p-mia:burst" "" 'function invoke(i){ var a = JSON.parse(i), s = 0, d = JSON.stringify({m: new Array(1024).join("x")}); for (var n = 0; n < 16; n++) { try { publish(a.t, "bulk", d); s++; } catch (e) {} } publish(a.r, a.n, a.d); return "sent:" + s; }'
  mark adm "$p-v3" "[$p] the event after a burst of refused ones"
  pubas "$MIA" "$p-mia:burst" "$p-v1" "$MK" "$p-v3"
  eq "[$p] refused events do not use up the call's event budget" "200 sent:0" "$ST $BODY"
  trace "[$p] after the burst" "$MIA" "$p-v3"
  topic "$MIA" "$p-v4" '["public"]'
  pubas "$MIA" "$p-mia:burst" "$p-v4" over "$p-v4"
  case "$ST $BODY" in "200 sent:16"|"200 sent:0") bad "[$p] control: admitted events met no budget: $BODY" ;;
    "200 sent:"*) ok "[$p] control: admitted ones do" ;; *) bad "[$p] control: $ST ${BODY:0:200}" ;; esac
}
default_list() { # P: a JSON default that names a verb
  local p="$1" t; t="$p-j1"
  say "[$p] a default written as JSON may name a verb"
  plain "$OPS" rooms; dep "$OPS" "rooms/{id}:say" "" "$PUB"; dep "$OPS" "rooms/{id}:relay" "" "$PUB"; dep "$NOA" "$p-noa:say" "" "$PUB"
  plain "$MIA" "$t"
  admit  "[$p] the owner through anyone's verb" "$MIA" "$p-noa:say" "$t"
  admit  "[$p] the named verb" "$NOA" "rooms/1:say" "$t"
  refuse "[$p] another verb of that author" "$NOA" "rooms/1:relay" "$t"
  trace  "[$p] $t" "$MIA" "$t" "$NOA" "rooms/1:say"
}
default_public() { # P
  local p="$1" t; t="$p-p0"
  say "[$p] a default of public leaves a topic open until its owner sets a list"
  app "$p"
  admit  "[$p] anyone, on a path with nothing stored" "$NOA" "$p-mia:say" "$t"
  forget "$t"; plain "$OPS" "$t"; admit "[$p] anyone, once it is stored" "$NOA" "$p-mia:say" "$t"
  trace  "[$p] $t" "$OPS" "$t"
  topic "$OPS" "$p-p1" '["code:owner"]'
  refuse "[$p] a list closes it" "$NOA" "$p-mia:say" "$p-p1"
  admit  "[$p] to all but the owner's code" "$NOA" "$p-rooms/1:say" "$p-p1"
  trace  "[$p] $p-p1" "$OPS" "$p-p1"
}

bad_default() { # LABEL VALUE
  spawn_host RESTACT_EVENT_PUBLISH_DEFAULT="$2" || return
  if test_host_wait_exit "$HOST" 60 curl -sf "$B/healthz" && [ "$TEST_HOST_EXIT" = 1 ] && grep -q RESTACT_EVENT_PUBLISH_DEFAULT "$LOG"; then
    ok "$1 stops the boot and names the variable"
  else bad "$1: wanted exit 1 naming the variable, got exit '$TEST_HOST_EXIT': $(test_host_not_refused "$LOG")"; fi
  HOST=
}

# ---- no sign-in ----------------------------------------------------------------------------------
no_sign_in() {
  local p="$1"
  say "[$p] without sign-in the anonymous owner's verbs count as the owner's"
  dep "" "$p-any:say" "" "$PUB"
  refuse "[$p] a path with nothing stored" "" "$p-any:say" "$p-a0"
  forget "$p-a0"; plain "" "$p-a0"
  admit  "[$p] the same call once the object exists" "" "$p-any:say" "$p-a0"
  trace  "[$p] $p-a0" "" "$p-a0"
  topic "" "$p-a1" '["code:owner"]'; topic "" "$p-a2" "[{\"code\":\"owner\",\"verb\":\"$p-any:other\"}]"
  dep "" "$p-any:other" "" "$PUB"
  admit  "[$p] code of the anonymous owner" "" "$p-any:say" "$p-a1"
  refuse "[$p] a verb the list does not name" "" "$p-any:say" "$p-a2"
  admit  "[$p] the one it names" "" "$p-any:other" "$p-a2"
  trace  "[$p] $p-a1" "" "$p-a1"; trace "[$p] $p-a2" "" "$p-a2"
}

# ---- run -----------------------------------------------------------------------------------------
say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed" >&2; exit 2; }
mkdir -p "$RUN_DIR/seed"
printf '%s' "$PUB" >"$RUN_DIR/seed/pub.js"
printf '%s' '{"restact_seed":1,"entries":[{"object":"sd/room","members":{"k":"v"}},{"object":"latef/1","members":{"k":"v"}},{"verb":"sd/x:pub","module":"pub.js","kind":"action","exec":"public","event":"allow"}]}' \
  >"$RUN_DIR/seed/restact-seed.json"

main_leg() { # P in-process|isolated [KEY=VAL...]
  local p="$1" mode="$2"; shift 2
  start_host RESTACT_SEED_DIRS="$RUN_DIR/seed" "$@" || return
  eq "[$p] discovery names the feature" true \
    "$(curl -gs "$B/.well-known/restact" | jq '[.. | strings] | index("event-publish-policy") != null' 2>/dev/null)"
  app "$p"
  no_list "$p"; attempts "$p"; authorship "$p"; ownership_moves "$p"; named_entries "$p"; native_and_seeded "$p"
  nothing_stored "$p"; just_created "$p" composed; no_trace "$p" "$mode"; answers "$p"; chat "$p"; ephemeral "$p"
}
small_legs() { # P [KEY=VAL...]
  local p="$1"; shift
  start_host RESTACT_CONSISTENCY=atomic-invocation "$@" && { app "$p-at"; just_created "$p-at" -; }
  start_host RESTACT_EVENT_PUBLISH_DEFAULT=code:sub:ops RESTACT_EVENT_RING_MAX_BYTES=8192 "$@" && default_author "$p-da"
  start_host RESTACT_EVENT_PUBLISH_DEFAULT='["owner",{"code":"sub:ops","verb":"rooms/{id}:say"}]' "$@" && default_list "$p-dl"
  start_host RESTACT_EVENT_PUBLISH_DEFAULT=public "$@" && default_public "$p-dp"
  AUTH=0; start_host "$@" && no_sign_in "$p-ns"; AUTH=1
}

say "In-process";              main_leg pin in-process; small_legs pin
say "Under process isolation"; main_leg pis isolated RESTACT_ISOLATION=process; small_legs pis RESTACT_ISOLATION=process

say "A default the host cannot read"
bad_default "an empty value" ''
bad_default "an empty list" '[]'
bad_default "code: with no author" 'owner,code:'
bad_default "an unknown matcher" 'owner,nobody'
bad_default "a route without its author" 'rooms/{id}:say'
bad_default "a list that is not closed" '["owner"'
bad_default "an entry object without code" '[{"verb":"rooms/{id}:say"}]'

stop_host
say "Results: $PASS passed, $FAIL failed"
[ "$((PASS + FAIL))" = "$WANT_ROWS" ] || { echo "$((PASS + FAIL)) rows ran, $WANT_ROWS expected" >&2; exit 1; }
[ "$FAIL" = 0 ] || exit 1
