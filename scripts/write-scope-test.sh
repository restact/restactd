#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Invocation write scope (ADR-0187, issue #1847, feature invocation-write-scope): a caller bounds what one request may
# write with the Restact-Write-Scope header. B deploys a public action that writes wherever its input says; A invokes it
# with a scope that excludes the target, and the write is refused 403 forbidden before stored state is read.
#
# Runs WITHOUT the discovery gate and asserts the behaviour directly. On each backend (in-process and
# RESTACT_ISOLATION=process) and under RESTACT_CONSISTENCY=atomic-invocation it covers: the six two-user rows, the
# segment boundary, one answer whatever is at the target, none, the 400 cases, the echo and Vary, a function, the
# request's own PUT and DELETE, a composed frame, runs_as=owner (own, another owner's, and composed), and then runs the
# conformance group OPT/WSCOPE-* (gated on the advertised token) for one cell per write function. On the two plain legs it
# also covers an async operation keeping its scope, an Idempotency-Key replay echoing the original's scope, /mcp
# (invoke_verb reads the field, another tool refuses it 400), and a typed connector call refused unless the caller owns it.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init write-scope; LOG="$RUN_DIR/host.log"
HDR="$RUN_DIR/resp.hdr"; BODYF="$RUN_DIR/resp.body"; CONF_OUT="$RUN_DIR/conformance.out"
PROBE=examples/obj-probe-wscope-sdk/target/wasm32-wasip2/release/obj_probe_wscope_sdk.wasm
PROBE_EVENT=examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm   # the publish cell's probe (imports event)
BYTES=examples/bytes-sdk/target/wasm32-wasip2/release/bytes_sdk.wasm
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
SECRET="write-scope-test-secret-$$-padding-to-32-bytes"
FIELD=Restact-Write-Scope
# A composer: the first word of its input is the route to compose, the rest is that call's input. The script tier holds the
# object capability, so the composed leaf keeps its own.
COMPOSER='function invoke(i){ var w = i.split(" "); return compose(w[0], w.slice(1).join(" ")); }'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
# mint <sub>: an HS256 bearer. Both users carry identity:disclose so set-subject is not refused for want of consent (ADR-0181).
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp,\"scope\":\"identity:disclose\"}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
A="$(mint alice)"; BT="$(mint bob)"
AH="Authorization: Bearer $A"; BH="Authorization: Bearer $BT"
JA='Content-Type: application/json'

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; [ -n "${ORIGIN_PID:-}" ] && kill "$ORIGIN_PID" 2>/dev/null; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() { # [KEY=VAL...]
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-write-scope.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$SECRET" RESTACT_MCP=1 \
    RESTACT_JS_RUNNER_WASM="$JS_RUNNER" \
    RESTACT_MAX_INFLIGHT_ANONYMOUS=off RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL=off "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; kill -0 "$HOST" 2>/dev/null || break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# req <curl args...>: ST = status, BODY = body, headers in $HDR.
ST=; BODY=
req() { ST="$(curl -gs -o "$BODYF" -D "$HDR" -w '%{http_code}' "$@")"; BODY="$(cat "$BODYF")"; }
echo_of() { tr -d '\r' <"$HDR" | grep -i "^$FIELD:" | sed -E 's/^[^:]*: *//' | paste -sd, - ; }
hdr_has() { tr -d '\r' <"$HDR" | grep -qi "^$1:"; }
# want_forbidden <label>: the last answer is a 403 forbidden.
want_forbidden() {
  case "$ST:$BODY" in 403:*'"restact_code":"forbidden"'*) ok "$1 -> 403 forbidden" ;; *) bad "$1: wanted 403 forbidden, got $ST $BODY" ;; esac
}
want_status() { [ "$ST" = "$2" ] && ok "$1 -> $2" || bad "$1: wanted $2, got $ST $BODY"; }
want_2xx() { case "$ST" in 2??) ok "$1 -> $ST" ;; *) bad "$1: wanted 2xx, got $ST $BODY" ;; esac; }
want_400() {
  if [ "$ST" = 400 ] && printf '%s' "$BODY" | grep -q '"restact_code":"invalid-input"'; then ok "$1 -> 400 invalid-input"; else bad "$1: wanted 400 invalid-input, got $ST $BODY"; fi
  if hdr_has "$FIELD"; then bad "$1: the 400 carries $FIELD"; else ok "$1: the 400 carries no $FIELD"; fi
}
get_has()  { local b; b="$(curl -gs -H "$2" "$B/v1/$3")"; case "$b" in *"$4"*) ok "$1" ;; *) bad "$1: GET $3 lacks $4: $b" ;; esac; }
get_lacks() { local b; b="$(curl -gs -H "$2" "$B/v1/$3")"; case "$b" in *"$4"*) bad "$1: GET $3 holds $4: $b" ;; *) ok "$1" ;; esac; }
get_404()  { local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$2" "$B/v1/$3")"; [ "$c" = 404 ] && ok "$1" || bad "$1: GET $3 wanted 404, got $c"; }
put_obj()  { local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$1" -X PUT -H "$JA" -d "$3" "$B/v1/$2")"; case "$c" in 20?) : ;; *) bad "seed $2 -> $c" ;; esac; }
# dep <wasm|js> <auth-header> <verb> <kind> <file-or-source> [extra query]
dep() {
  local t="$1" ah="$2" verb="$3" kind="$4" src="$5" extra="${6:-}" c
  if [ "$t" = wasm ]; then
    c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$ah" -X POST -H 'Content-Type: application/wasm' --data-binary @"$src" "$B/v1/modules?verb=$verb&kind=$kind&exec=public&object=allow&$WALL$extra")"
  else
    c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$ah" -X POST -H 'Content-Type: text/javascript' --data-binary "$src" "$B/v1/modules?verb=$verb&kind=$kind&lang=text/javascript&exec=public&object=allow&$WALL$extra")"
  fi
  case "$c" in 20?) : ;; *) bad "deploy $verb ($t $kind) -> $c" ;; esac
}
# act <auth-header> <route> <input> [scope-value]: POST text; the scope header is sent only when a fourth word is given.
act() { local ah="$1" route="$2" input="$3"; shift 3
  if [ $# -gt 0 ]; then req -H "$ah" -H "$FIELD: $1" -X POST -H 'Content-Type: text/plain' --data-binary "$input" "$B/v1/$route"
  else req -H "$ah" -X POST -H 'Content-Type: text/plain' --data-binary "$input" "$B/v1/$route"; fi; }

fixtures_ok() {
  local f miss=
  for f in "$PROBE" "$PROBE_EVENT" "$BYTES"; do [ -f "$f" ] || miss="$miss $f"; done
  [ -z "$miss" ] || { bad "fixtures are not built:$miss (scripts/build-examples.sh)"; return 1; }
}

# The direct cells, on whichever backend and consistency level the host was started with.
matrix() {
  local p="$1" P="ws$1"
  say "[$p] the six two-user rows"
  dep wasm "$BH" "$P-row:act" action "$PROBE"
  put_obj "$AH" "$P/a-own" '{"k":"orig"}'
  put_obj "$BH" "$P/b-default" '{"k":"orig"}'
  put_obj "$BH" "$P/b-private" '{"k":"orig","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}'
  put_obj "$BH" "$P/b-open" '{"k":"orig","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}'
  # Control (no scope): the baseline each row differs from, so a refusal is the scope's and not the host's own.
  act "$AH" "$P-row:act" "setat $P/a-own ctl 1";        want_2xx "[$p] baseline: the caller's own object"
  act "$AH" "$P-row:act" "setat $P/b-default k x";      want_status "[$p] baseline: another's default-policy object" 403
  act "$AH" "$P-row:act" "setat $P/b-private k x";      want_status "[$p] baseline: another's private object" 404
  act "$AH" "$P-row:act" "setat $P/b-open ctl 1";       want_2xx "[$p] baseline: another's public-write object"
  act "$AH" "$P-row:act" "setat $P/a-own \$policy x";   want_status "[$p] baseline: a \$policy member" 403
  act "$AH" "$P-row:act" "setat $P/baseline-new k 1";   want_2xx "[$p] baseline: a path nobody wrote"
  local S='"elsewhere/x"'
  act "$AH" "$P-row:act" "setat $P/a-own k changed" "$S";      want_forbidden "[$p] scoped: the caller's own object"
  act "$AH" "$P-row:act" "setat $P/b-default k changed" "$S";  want_forbidden "[$p] scoped: another's default-policy object"
  act "$AH" "$P-row:act" "setat $P/b-private k changed" "$S";  want_forbidden "[$p] scoped: another's private object"
  act "$AH" "$P-row:act" "setat $P/b-open k changed" "$S";     want_forbidden "[$p] scoped: another's public-write object"
  act "$AH" "$P-row:act" "setat $P/a-own \$policy x" "$S";     want_forbidden "[$p] scoped: a \$policy member"
  act "$AH" "$P-row:act" "setat $P/never-new k 1" "$S";        want_forbidden "[$p] scoped: a path nobody wrote"
  get_has   "[$p] ...the caller's own object is unchanged" "$AH" "$P/a-own" '"k":"orig"'
  get_has   "[$p] ...the open object is unchanged" "$BH" "$P/b-open" '"k":"orig"'
  get_404   "[$p] ...the refused creation left no object" "$AH" "$P/never-new"
  hdr_has "$FIELD" && ok "[$p] the refusal carries $FIELD" || bad "[$p] the 403 refusal carries no $FIELD"

  say "[$p] inside the scope, and the segment boundary"
  act "$AH" "$P-row:act" "setat $P/a-own k inside" "\"$P/a-own\"";  want_2xx "[$p] a target equal to the member"
  get_has "[$p] ...it landed" "$AH" "$P/a-own" '"k":"inside"'
  act "$AH" "$P-row:act" "setat $P/a-own/child k c" "\"$P/a-own\"";  want_2xx "[$p] a descendant of the member"
  act "$AH" "$P-row:act" "setat $P/a-own k x" "\"$P/a-ow\"";  want_forbidden "[$p] a member that is only a string prefix"
  act "$AH" "$P-row:act" "setat $P/a-own k x" "\"elsewhere/x\", \"$P/a-own\"";  want_2xx "[$p] the second of two members"

  say "[$p] one answer whatever is at the target"
  local b1 b2 b3
  act "$AH" "$P-row:act" "setat $P/a-own k 2" "$S";    b1="${BODY//$P\/a-own/T}"
  act "$AH" "$P-row:act" "setat $P/b-private k 2" "$S"; b2="${BODY//$P\/b-private/T}"
  act "$AH" "$P-row:act" "setat $P/never-new k 2" "$S"; b3="${BODY//$P\/never-new/T}"
  [ "$b1" = "$b2" ] && [ "$b2" = "$b3" ] && ok "[$p] the refusal body is the same for an own, a private and an absent target" || bad "[$p] refusal bodies differ: [$b1] [$b2] [$b3]"

  say "[$p] none"
  act "$AH" "$P-row:act" "setat $P/a-own k n" none;  want_forbidden "[$p] none refuses a write to the caller's own object"
  get_lacks "[$p] ...and nothing was written" "$AH" "$P/a-own" '"k":"n"'
  act "$AH" "$P-row:act" "getat $P/a-own k" none;  want_2xx "[$p] none admits a read"
  [ "$(echo_of)" = none ] && ok "[$p] ...and echoes none" || bad "[$p] none echoed as '$(echo_of)'"

  say "[$p] malformed values: 400, nothing runs"
  local v
  for v in '"a" "b"' 'bare' 'none, "a"' '"a";x=1' 'none;x=1' '("a" "b")' '"/leading"' "\"$P/a-own:act\"" "\"$P/{id}\"" "\"$P/../x\"" '""'; do
    act "$AH" "$P-row:act" "setat $P/never-400 k 1" "$v"; want_400 "[$p] value [$v]"
  done
  req -H "$AH" -H "$FIELD;" -X POST -H 'Content-Type: text/plain' --data-binary "setat $P/never-400 k 1" "$B/v1/$P-row:act"; want_400 "[$p] an empty value"
  get_404 "[$p] ...no malformed value wrote anything" "$AH" "$P/never-400"
  local many; many="$(for i in $(seq 1 17); do printf '"%s/m%s", ' "$P" "$i"; done)"; many="${many%, }"
  act "$AH" "$P-row:act" "setat $P/never-400 k 1" "$many"; want_400 "[$p] 17 members"
  local ok16; ok16="$(for i in $(seq 1 15); do printf '"%s/m%s", ' "$P" "$i"; done)\"$P/never-400\""
  act "$AH" "$P-row:act" "setat $P/never-400 k 1" "$ok16"; want_2xx "[$p] 16 members are accepted"
  req -H "$AH" -H "$FIELD: \"$P\"" "$B/v1/$P-row:act/props"; want_400 "[$p] the field on a verb-property route"
  req -H "$AH" -H "$FIELD: \"$P\"" "$B/v1/$P-row:act/policy"; want_400 "[$p] the field on the policy route"

  say "[$p] the echo, Vary, and a function"
  S="\"$P/a-own\", \"$P/b-open\""
  act "$AH" "$P-row:act" "getat $P/a-own k" "$S"
  [ "$(echo_of | tr -d ' ')" = "$(printf '%s' "$S" | tr -d ' ')" ] && ok "[$p] a verb answer echoes the scope" || bad "[$p] a verb answer echoed '$(echo_of)'"
  act "$AH" "$P-row:act" "getat $P/a-own k"
  hdr_has "$FIELD" && bad "[$p] an unscoped answer carries $FIELD" || ok "[$p] an unscoped answer carries no $FIELD"
  req -H "$AH" -H "$FIELD: $S" "$B/v1/$P/a-own"
  [ "$(echo_of | tr -d ' ')" = "$(printf '%s' "$S" | tr -d ' ')" ] && ok "[$p] an object GET echoes the scope" || bad "[$p] an object GET echoed '$(echo_of)'"
  tr -d '\r' <"$HDR" | grep -i '^vary:' | grep -qi "$FIELD" && ok "[$p] ...and varies on it" || bad "[$p] a cacheable GET that carries $FIELD lacks Vary: $FIELD"
  req -H "$AH" -H "$FIELD: \"$P/zzz\"" "$B/v1/$P/never-there"
  [ "$ST" = 404 ] && [ -n "$(echo_of)" ] && ok "[$p] a 404 to a scoped request carries the field" || bad "[$p] 404 scoped: status $ST echo '$(echo_of)'"
  dep wasm "$BH" "$P-fn:fn" function "$PROBE"
  req -H "$AH" -H "$FIELD: $S" "$B/v1/$P-fn:fn?input=anon"
  [ "$ST" = 200 ] && [ -n "$(echo_of)" ] && ok "[$p] a function accepts the field and echoes it" || bad "[$p] function: status $ST echo '$(echo_of)'"

  say "[$p] the request's own write"
  put_obj "$AH" "$P/own-put" '{"k":"orig"}'
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -X PUT -H "$JA" -d '{"k":"new"}' "$B/v1/$P/own-put";  want_forbidden "[$p] a PUT outside the scope"
  get_has "[$p] ...the object is unchanged" "$AH" "$P/own-put" '"k":"orig"'
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -X PUT -H "$JA" -d '{"k":"1"}' "$B/v1/$P/own-put-new";  want_forbidden "[$p] a creating PUT outside the scope"
  get_404 "[$p] ...nothing was created" "$AH" "$P/own-put-new"
  req -H "$AH" -H "$FIELD: \"$P/own-put\"" -X PUT -H "$JA" -d '{"k":"new"}' "$B/v1/$P/own-put";  want_2xx "[$p] a PUT inside the scope"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -X DELETE "$B/v1/$P/own-put";  want_forbidden "[$p] a DELETE outside the scope"
  get_has "[$p] ...the object survives" "$AH" "$P/own-put" '"k":"new"'
  req -H "$AH" -H "$FIELD: \"$P/own-put\"" -X DELETE "$B/v1/$P/own-put";  want_2xx "[$p] a DELETE inside the scope"
  get_404 "[$p] ...and it is gone" "$AH" "$P/own-put"

  say "[$p] composed frames and runs_as=owner"
  put_obj "$AH" "$P/comp" '{"seed":"1"}'
  dep wasm "$BH" "$P-leaf:act" action "$PROBE"
  if [ -f "$JS_RUNNER" ]; then
    dep js "$BH" "$P-go:act" action "$COMPOSER" "&calls=$P-leaf:act"
    act "$AH" "$P-go:act" "$P-leaf:act setat $P/comp k v" "\"elsewhere/x\""; want_forbidden "[$p] a composed frame is bound"
    get_lacks "[$p] ...the composed write did not land" "$AH" "$P/comp" '"k":"v"'
    act "$AH" "$P-go:act" "$P-leaf:act setat $P/comp k v" "\"$P/comp\""; want_2xx "[$p] a composed write inside the scope"
  elif [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "[$p] $JS_RUNNER missing but the JS tier is required"; fi
  dep wasm "$AH" "$P-own:act" action "$PROBE" "&runs_as=owner"
  act "$AH" "$P-own:act" "setat $P/comp own1 v" "\"elsewhere/x\""; want_forbidden "[$p] a runs_as=owner frame whose owner is the caller is bound"
  get_lacks "[$p] ...its write did not land" "$AH" "$P/comp" '"own1"'
  act "$AH" "$P-own:act" "setat $P/comp own2 v" "\"$P/comp\""; want_2xx "[$p] ...and writes inside the scope"
  dep wasm "$BH" "$P-bro:act" action "$PROBE" "&runs_as=owner"
  put_obj "$BH" "$P/theirs" '{"seed":"1"}'
  act "$AH" "$P-bro:act" "setat $P/theirs ctl 1";  want_2xx "[$p] control: another owner's runs_as=owner verb runs with no scope"
  act "$AH" "$P-bro:act" "setat $P/theirs k1 v" "\"$P/theirs\"";  want_forbidden "[$p] entering another owner's runs_as=owner verb is refused, even for a target inside the scope"
  get_lacks "[$p] ...and the owner's write did not happen" "$BH" "$P/theirs" '"k1"'
  if [ -f "$JS_RUNNER" ]; then
    dep js "$AH" "$P-bgo:act" action "$COMPOSER" "&calls=$P-bro:act"
    act "$AH" "$P-bgo:act" "$P-bro:act setat $P/theirs k2 v" "\"$P/theirs\"";  want_forbidden "[$p] ...the same when composed"
    get_lacks "[$p] ...composed refusal wrote nothing" "$BH" "$P/theirs" '"k2"'
  fi
}

# The conformance group, gated on the advertised token: one cell per write function, both user rows, the 400 cases.
conformance_group() {
  local p="$1" rc n
  [ -x ./target/debug/restact-conformance ] || { bad "[$p] ./target/debug/restact-conformance is not built"; return; }
  RESTACT_BASE_URL="http://$B" RESTACT_CONFORMANCE_TOKEN="$A" RESTACT_TOKEN_ALICE="$A" RESTACT_TOKEN_BOB="$BT" \
    RESTACT_FIX_OBJPROBE="$PROBE" RESTACT_FIX_OBJPROBE_EVENT="$PROBE_EVENT" RESTACT_FIX_BYTES="$BYTES" \
    RESTACT_CONFORMANCE_ONLY=OPT/WSCOPE RESTACT_CONFORMANCE_NO_SETUP=1 \
    ./target/debug/restact-conformance >"$CONF_OUT" 2>&1; rc=$?
  sed -i.bak 's/\x1b\[[0-9;]*m//g' "$CONF_OUT"; rm -f "$CONF_OUT.bak"
  n="$(grep -cE '^ +(PASS|FAIL) OPT/WSCOPE-' "$CONF_OUT")"
  # A run that executed nothing proves nothing: the group must really run its cells, not skip on a missing token.
  [ "$n" -ge 20 ] && ok "[$p] the conformance group ran $n cells" || bad "[$p] the conformance group ran only $n cells"
  if [ "$rc" = 0 ]; then ok "[$p] every OPT/WSCOPE conformance cell passes"; else bad "[$p] OPT/WSCOPE conformance cells failed:"; grep -E '^ +FAIL ' "$CONF_OUT" | cut -c1-300; fi
}

mcp() { # <tool> <args-json> [scope-value]: the JSON-RPC answer in BODY, headers in $HDR
  local extra=()
  [ $# -ge 3 ] && extra=(-H "$FIELD: $3")
  req -H "$AH" -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' "${extra[@]}" \
    -X POST -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}" "$B/mcp"
}

# await_op <location>: poll an operation until done (up to 15 s); the final body is in BODY.
await_op() {
  local loc="$1" i
  for i in $(seq 1 75); do
    BODY="$(curl -gs -H "$AH" "$B$loc")"
    case "$BODY" in *'"done":true'*) return 0 ;; esac
    sleep 0.2
  done
  return 1
}

# The cells that need more than a request and its answer.
extras() {
  local p="$1" P="ws$1x" loc S
  dep wasm "$BH" "$P-x:act" action "$PROBE"
  put_obj "$AH" "$P/async-t" '{"seed":"1"}'
  put_obj "$AH" "$P/async-ok" '{"seed":"1"}'

  say "[$p] an asynchronous operation keeps its scope"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -H 'Prefer: respond-async' -X POST --data-binary "setat $P/async-t k v" "$B/v1/$P-x:act"
  if [ "$ST" = 202 ]; then
    ok "[$p] a scoped respond-async start is 202"
    [ -n "$(echo_of)" ] && ok "[$p] ...and the 202 carries the field" || bad "[$p] the 202 carries no $FIELD"
    loc="$(tr -d '\r' <"$HDR" | grep -i '^location:' | sed -E 's/^[^:]*: *//')"
    if await_op "$loc"; then
      case "$BODY" in *forbidden*) ok "[$p] the operation ended refused: forbidden" ;; *) bad "[$p] the operation did not end forbidden: $BODY" ;; esac
    else bad "[$p] the operation did not finish: $BODY"; fi
    get_lacks "[$p] ...and its write never landed" "$AH" "$P/async-t" '"k":"v"'
  else bad "[$p] a scoped respond-async start: wanted 202, got $ST $BODY"; fi
  req -H "$AH" -H "$FIELD: \"$P/async-ok\"" -H 'Prefer: respond-async' -X POST --data-binary "setat $P/async-ok k v" "$B/v1/$P-x:act"
  loc="$(tr -d '\r' <"$HDR" | grep -i '^location:' | sed -E 's/^[^:]*: *//')"
  if [ -n "$loc" ] && await_op "$loc"; then get_has "[$p] an operation writes inside its scope" "$AH" "$P/async-ok" '"k":"v"'; else bad "[$p] the in-scope operation did not run: $ST $BODY"; fi

  say "[$p] an Idempotency-Key replay carries the original's scope"
  S="\"$P/idem-t\""
  req -H "$AH" -H "$FIELD: $S" -H 'Idempotency-Key: ws-idem-1' -X POST --data-binary "setat $P/idem-t k 1" "$B/v1/$P-x:act"
  want_2xx "[$p] the keyed call"
  [ "$(echo_of)" = "$S" ] && ok "[$p] ...echoes its scope" || bad "[$p] the keyed call echoed '$(echo_of)'"
  req -H "$AH" -H 'Idempotency-Key: ws-idem-1' -X POST --data-binary "setat $P/idem-t k 1" "$B/v1/$P-x:act"
  want_2xx "[$p] the replay"
  [ "$(echo_of)" = "$S" ] && ok "[$p] ...carries the scope the original ran under" || bad "[$p] the replay echoed '$(echo_of)' (wanted $S)"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -H 'Idempotency-Key: ws-idem-1' -X POST --data-binary "setat $P/idem-t k 1" "$B/v1/$P-x:act"
  want_2xx "[$p] the replay under a different scope"
  [ "$(echo_of)" = "$S" ] && ok "[$p] ...still carries the original's scope" || bad "[$p] the replay under another scope echoed '$(echo_of)' (wanted $S)"
  req -H "$AH" -H 'Idempotency-Key: ws-idem-2' -X POST --data-binary "setat $P/idem-u k 1" "$B/v1/$P-x:act"
  want_2xx "[$p] an unscoped keyed call"
  [ -z "$(echo_of)" ] && ok "[$p] ...echoes no scope" || bad "[$p] the unscoped keyed call echoed '$(echo_of)'"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -H 'Idempotency-Key: ws-idem-2' -X POST --data-binary "setat $P/idem-u k 1" "$B/v1/$P-x:act"
  want_2xx "[$p] the unscoped original's replay sent with a scope"
  [ -z "$(echo_of)" ] && ok "[$p] ...carries no scope field" || bad "[$p] an unscoped original's replay echoed '$(echo_of)'"

  say "[$p] /mcp: invoke_verb reads the field, another tool refuses it"
  put_obj "$AH" "$P/mcp-t" '{"seed":"1"}'
  # The facet hands a verb its JSON input as text, so the verb here reads the target path from an object.
  dep js "$BH" "$P-mcp:act" action 'function invoke(i){ var o = JSON.parse(i); obj.setAt(o.path, "k", "v"); return "ok"; }'
  mcp invoke_verb "{\"route\":\"$P-mcp:act\",\"input\":{\"path\":\"$P/mcp-t\"}}" '"elsewhere/x"'
  case "$BODY" in *'"isError":true'*403*|*403*'"isError":true'*) ok "[$p] invoke_verb under a scope that excludes the target is a tool error carrying 403" ;; *) bad "[$p] invoke_verb scoped: $BODY" ;; esac
  [ -n "$(echo_of)" ] && ok "[$p] ...and the HTTP response carries the field" || bad "[$p] the /mcp response carries no $FIELD"
  get_lacks "[$p] ...the write did not land" "$AH" "$P/mcp-t" '"k":"v"'
  mcp invoke_verb "{\"route\":\"$P-mcp:act\",\"input\":{\"path\":\"$P/mcp-t\"}}" "\"$P/mcp-t\""
  case "$BODY" in *'"isError":false'*) ok "[$p] invoke_verb inside the scope runs" ;; *) bad "[$p] invoke_verb inside the scope: $BODY" ;; esac
  get_has "[$p] ...and its write landed" "$AH" "$P/mcp-t" '"k":"v"'
  mcp list_verbs '{}' '"elsewhere/x"'
  case "$BODY" in *'"isError":true'*400*|*400*'"isError":true'*) ok "[$p] another tool with the field is a tool error carrying a 400" ;; *) bad "[$p] list_verbs with the field: $BODY" ;; esac
  mcp list_verbs '{}'
  case "$BODY" in *'"isError":true'*) bad "[$p] list_verbs without the field is a tool error: $BODY" ;; *) ok "[$p] control: the same tool without the field works" ;; esac
}

# A typed connector call is refused unless the connector's stored owner is the scoping caller, before anything is sent.
# The origin counts requests, so a refusal that still sent would show. Needs python3 and the JS runner.
connector_cells() {
  local p="$1" P="ws$1c" port hits0 S='"elsewhere/x"' ctl
  command -v python3 >/dev/null 2>&1 || { echo "  (skip) [$p] connector cells need python3"; return; }
  [ -f "$JS_RUNNER" ] || { [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && bad "[$p] $JS_RUNNER missing but the JS tier is required"; return; }
  local sec; sec="$(mktemp -d "${TMPDIR:-/tmp}/restact-write-scope-secrets.XXXXXX")"
  printf '{}' >"$sec/secrets.json"; chmod 600 "$sec/secrets.json"
  local origin_log="$RUN_DIR/origin.log"; : >"$origin_log"
  port="$(python3 - <<'PY'
import socket
info = socket.getaddrinfo("localhost", 0, type=socket.SOCK_STREAM)[0]
s = socket.socket(info[0]); s.bind(info[4]); print(s.getsockname()[1]); s.close()
PY
)"
  python3 -c '
import http.server, socketserver, socket, sys
log, port = sys.argv[1], int(sys.argv[2])
class H(http.server.BaseHTTPRequestHandler):
    def _go(self):
        open(log, "a").write(self.command + " " + self.path + "\n")
        body = b"{}"
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    do_GET = do_POST = _go
    def log_message(self, *a): pass
# Bind the family the host resolves localhost to first; the host refuses an address-literal destination.
info = socket.getaddrinfo("localhost", 0, type=socket.SOCK_STREAM)[0]
class S(socketserver.TCPServer):
    address_family = info[0]
    allow_reuse_address = True
    def verify_request(self, request, client_address):
        open(log, "a").write("connection\n")
        return True
S((info[4][0], port), H).serve_forever()
' "$origin_log" "$port" &
  ORIGIN_PID=$!
  sleep 0.5
  start_host RESTACT_EGRESS_ALLOW="localhost:$port" RESTACT_EGRESS_ALLOW_LOOPBACK=1 RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' \
    RESTACT_SECRETS_URL="file:$sec/secrets.json" RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' || return
  local who ah n
  for who in alice:1 bob:2; do
    ah="Authorization: Bearer $(mint "${who%%:*}")"; n="${who##*:}"
    put_obj "$ah" "ws/$n/budget/state" '{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]},"totals":"{\"periodStart\":\"0\",\"nextLedgerSeq\":\"1\"}"}'
    # Both connectors use alice's one secret: a secret another owner cannot read would refuse the call before the scope gate is reached.
    if [ "$n" = 1 ]; then
      curl -gs -o /dev/null -H "$ah" -X PUT -H "$JA" -d '{"value":"sk-test-0123456789-abcdef"}' "$B/v1/ws/1/secrets/key"
      curl -gs -o /dev/null -H "$ah" -X PUT -H "$JA" -d '{"connectors":"[\"ws/1/connectors/llm\",\"ws/2/connectors/llm\"]"}' "$B/v1/ws/1/secrets/key"
    fi
    req -H "$ah" -X PUT -H "$JA" -d "{\"\$policy\":{\"read\":[\"public\"],\"write\":[\"owner\"],\"delete\":[\"owner\"]},\"kind\":\"llm\",\"provider\":\"anthropic-messages/v1\",\"destination\":\"{\\\"host\\\":\\\"localhost\\\",\\\"port\\\":\\\"$port\\\",\\\"tls\\\":\\\"required\\\"}\",\"secretRefs\":\"[\\\"ws/1/secrets/key\\\"]\",\"models\":\"{\\\"default\\\":\\\"m\\\",\\\"allowed\\\":[\\\"m\\\"]}\",\"budget\":\"ws/$n/budget\"}" "$B/v1/ws/$n/connectors/llm"
    case "$ST" in 20?) ok "[$p] the connector ws/$n/connectors/llm exists" ;; *) bad "[$p] connector ws/$n/connectors/llm: $ST $BODY" ;; esac
  done
  dep js "$BH" "$P-llm:act" action 'function invoke(i){ var r = llm.complete({connector: i, messages: [{role: "user", content: "hi"}]}); return String(r.text); }'
  # Control: with no scope the caller reaches the other owner's connector (nothing refuses it); the answer is whatever the model call gives.
  act "$AH" "$P-llm:act" "ws/2/connectors/llm"; ctl="$ST"
  [ "$ctl" != 403 ] && ok "[$p] control: another owner's connector is reachable with no scope (status $ctl)" || bad "[$p] control: another owner's connector is already refused with no scope: $BODY"
  hits0="$(wc -l <"$origin_log")"
  [ "$hits0" -gt 0 ] && ok "[$p] control: the unscoped call reached the origin ($hits0 lines)" || bad "[$p] control: the unscoped call never reached the origin, so the cells below prove nothing"
  act "$AH" "$P-llm:act" "ws/2/connectors/llm" "$S"; want_forbidden "[$p] a call through another owner's connector under a scope"
  [ "$(wc -l <"$origin_log")" = "$hits0" ] && ok "[$p] ...and nothing was sent to its destination" || bad "[$p] the refused connector call still reached the origin"
  act "$AH" "$P-llm:act" "ws/1/connectors/llm"; ctl="$ST"
  act "$AH" "$P-llm:act" "ws/1/connectors/llm" "$S"
  [ "$ST" = "$ctl" ] && ok "[$p] the caller's own connector answers the same under a scope as without (status $ST)" || bad "[$p] the caller's own connector under a scope: $ST (unscoped $ctl): $BODY"
  [ "$ST" != 403 ] || bad "[$p] the caller's own connector was refused by the scope"
  kill "$ORIGIN_PID" 2>/dev/null; ORIGIN_PID=; rm -rf "$sec"
}

# One backend and consistency level: boot, then the direct cells and the conformance group.
all_legs() {
  local p="$1"; shift
  start_host "$@" || return 1
  fixtures_ok || return 1
  say "[$p] discovery"
  curl -gs "$B/.well-known/restact" | grep -q '"invocation-write-scope"' && ok "[$p] discovery advertises invocation-write-scope" || bad "[$p] discovery does not advertise invocation-write-scope"
  matrix "$p"
  conformance_group "$p"
}

[ -x ./target/debug/restactd ] || { echo "build first: cargo build -p restactd -p restact-conformance" >&2; exit 1; }

# RESTACT_WRITE_SCOPE_LEGS narrows a run to some of: inproc isolation atomic isoatomic.
leg() { case " ${RESTACT_WRITE_SCOPE_LEGS:-inproc isolation atomic isoatomic} " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }

if leg inproc; then
say "In-process"
# Connector cells run in-process only: the llm capability is refused under process isolation (ADR-0095 D7).
all_legs inproc && extras inproc && connector_cells inproc
fi
if leg isolation; then
say "Under process isolation"
all_legs isolation RESTACT_ISOLATION=process && extras isolation
fi
if leg atomic; then
say "Atomic invocation, in-process"
all_legs atomic RESTACT_CONSISTENCY=atomic-invocation
fi
if leg isoatomic; then
say "Atomic invocation, under process isolation"
all_legs isoatomic RESTACT_CONSISTENCY=atomic-invocation RESTACT_ISOLATION=process
fi

say "Results: $PASS passed, $FAIL failed"
# A run that asserted next to nothing (a leg that never booted) must not read as a pass.
[ "$PASS" -ge 200 ] || { echo "only $PASS assertions ran"; exit 1; }
[ "$FAIL" = 0 ] || exit 1
